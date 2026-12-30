//! macOS NetFS mounting for `gitmnt` (NFSv4.1 over loopback), with safe option/URL
//! construction and a single isolated FFI module.
//!
//! Evidence from `/System/Library/Filesystems/NetFSPlugins/nfs.bundle` and
//! `/sbin/mount_nfs` (macOS 27):
//! - NetFS's NFS plugin derives `URLOptions` itself from `CFURLCopyQueryString(url)`,
//!   splits the query on `'?'` and turns each token starting with `options=` into a
//!   separate `-o...` argument for `/sbin/mount_nfs` (which parses `,`-separated
//!   options inside each `-o` argument). Hence `options=` must prefix EVERY token
//!   and tokens must be joined with `'?'` (never `,`, which NetFS strips only once).
//! - `mount_nfs` defaults to trying NFSv3 first (which needs rpcbind/port 111 and
//!   the MOUNT protocol); `vers=4.1`, `proto=tcp` (or `proto=tcp6` for IPv6) and
//!   `port=<port>` via `options=` force NFSv4.1 over TCP on our ephemeral port
//!   without rpcbind, MOUNT, or NLM/statd. `port=` must be in `options=` because
//!   the plugin omits the URL port when formatting the `mount_nfs` URL.
//! - `-onolocks` is rejected by `mount_nfs` for NFSv4 (`EINVAL`), and `-ordonly`
//!   combined with `-osoft` is rejected too — so neither is emitted by default
//!   (`soft` is omitted entirely whenever `read_only` is set).
//! - `AlternatePort` (SInt32 `CFNumber`) is read by the plugin via `CFNumberGetValue`.

use std::fmt;
#[cfg(target_os = "macos")]
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod ffi;

/// `MNT_RDONLY` from `<sys/mount.h>`.
pub const MNT_RDONLY: i32 = 0x0000_0001;
/// `MNT_NOSUID` from `<sys/mount.h>`.
pub const MNT_NOSUID: i32 = 0x0000_0008;
/// `MNT_NODEV` from `<sys/mount.h>`.
pub const MNT_NODEV: i32 = 0x0000_0010;
/// `MNT_DONTBROWSE` from `<sys/mount.h>`.
pub const MNT_DONTBROWSE: i32 = 0x0010_0000;

const OPT_PREFIX: &str = "options=";

/// Pure, CoreFoundation-free representation of an option value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A `CFBoolean` value.
    Bool(bool),
    /// A 32-bit integer (`CFNumber` with `kCFNumberSInt32Type`).
    Int(i32),
    /// A UTF-8 string (`CFString`).
    Str(String),
}

/// Errors returned by mount and unmount operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountError {
    /// Port `0` was requested; the server port must be known and non-zero.
    InvalidPort,
    /// The mountpoint is not a directory, is blocked by a file, or cannot be created.
    InvalidMountpoint,
    /// The URL string could not be converted into a `CFURL`.
    InvalidUrl,
    /// `NetFSMountURLSync` failed and returned a non-zero errno-style status.
    NetFs {
        /// The non-zero status returned by NetFS.
        status: i32,
    },
    /// `diskutil unmount` exited unsuccessfully.
    UnmountFailed {
        /// Path passed to `diskutil`.
        path: PathBuf,
        /// Captured standard error (or stdout if stderr was empty).
        stderr: String,
    },
    /// Platform mounting is only supported on macOS.
    Unsupported,
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPort => write!(f, "invalid NFS port: port 0 is not allowed"),
            Self::InvalidMountpoint => {
                write!(
                    f,
                    "invalid mountpoint: path must be an existing or creatable directory"
                )
            }
            Self::InvalidUrl => write!(f, "failed to create CFURL/CFString from URL"),
            Self::NetFs { status } => write!(f, "NetFSMountURLSync failed with status {status}"),
            Self::UnmountFailed { path, stderr } => {
                write!(
                    f,
                    "diskutil unmount {} failed: {}",
                    path.display(),
                    stderr.trim()
                )
            }
            Self::Unsupported => write!(f, "NetFS mounting is only supported on macOS"),
        }
    }
}

impl std::error::Error for MountError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

/// Builder for [`MountSpec`] with documented defaults.
#[derive(Debug, Clone)]
pub struct MountBuilder {
    ip: IpAddr,
    port: u16,
    mountpoint: PathBuf,
    force_v4_1: bool,
    soft_mount: bool,
    at_mount_dir: bool,
    read_only: bool,
    no_suid: bool,
    no_dev: bool,
    dont_browse: bool,
    actimeo_secs: Option<u32>,
    allow_loopback: bool,
    force_new_session: bool,
    create_mountpoint: bool,
}

impl MountBuilder {
    /// Creates a builder for `ip:port`. Rejects `port == 0` with [`MountError::InvalidPort`].
    pub fn new(ip: IpAddr, port: u16, mountpoint: impl Into<PathBuf>) -> Result<Self, MountError> {
        if port == 0 {
            return Err(MountError::InvalidPort);
        }
        Ok(Self {
            ip,
            port,
            mountpoint: mountpoint.into(),
            force_v4_1: true,
            soft_mount: false,
            at_mount_dir: true,
            read_only: true,
            no_suid: true,
            no_dev: true,
            dont_browse: false,
            actimeo_secs: None,
            allow_loopback: true,
            force_new_session: true,
            create_mountpoint: true,
        })
    }

    /// Force `vers=4.1` in `options=` (default `true`).
    #[must_use]
    pub fn force_v4_1(mut self, on: bool) -> Self {
        self.force_v4_1 = on;
        self
    }

    /// Request soft mount semantics (default `false`; macOS rejects soft+rdonly): passes `options=soft` in the
    /// URL so `mount_nfs` receives `-osoft`, and also sets NetFS's `SoftMount` key
    /// (`kNetFSSoftMountKey`), which in NetFS's NFS plugin adds `-odeadtimeout=45`.
    #[must_use]
    pub fn soft_mount(mut self, on: bool) -> Self {
        self.soft_mount = on;
        self
    }

    /// Set `MountAtMountDir` mount option to mount strictly at the given path (default `true`).
    #[must_use]
    pub fn at_mount_dir(mut self, on: bool) -> Self {
        self.at_mount_dir = on;
        self
    }

    /// Set `MNT_RDONLY` in `MountFlags` (default `true`).
    #[must_use]
    pub fn read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }

    /// Set `MNT_NOSUID` in `MountFlags` (default `true`).
    #[must_use]
    pub fn no_suid(mut self, on: bool) -> Self {
        self.no_suid = on;
        self
    }

    /// Set `MNT_NODEV` in `MountFlags` (default `true`).
    #[must_use]
    pub fn no_dev(mut self, on: bool) -> Self {
        self.no_dev = on;
        self
    }

    /// Set `MNT_DONTBROWSE` in `MountFlags` (default `false`).
    #[must_use]
    pub fn dont_browse(mut self, on: bool) -> Self {
        self.dont_browse = on;
        self
    }

    /// Set `actimeo=<seconds>` in `options=` (default `None`; `mount_nfs` supports `actimeo`).
    #[must_use]
    pub fn actimeo_secs(mut self, secs: Option<u32>) -> Self {
        self.actimeo_secs = secs;
        self
    }

    /// Set `AllowLoopback` open option (default `true`; loopback mounts are required).
    #[must_use]
    pub fn allow_loopback(mut self, on: bool) -> Self {
        self.allow_loopback = on;
        self
    }

    /// Set `ForceNewSession` open option (default `true`).
    #[must_use]
    pub fn force_new_session(mut self, on: bool) -> Self {
        self.force_new_session = on;
        self
    }

    /// Create the mountpoint directory if missing during `mount` (default `true`).
    #[must_use]
    pub fn create_mountpoint(mut self, on: bool) -> Self {
        self.create_mountpoint = on;
        self
    }

    /// Builds the immutable, pure [`MountSpec`].
    pub fn build(self) -> Result<MountSpec, MountError> {
        if self.port == 0 {
            return Err(MountError::InvalidPort);
        }
        if self.mountpoint.as_os_str().is_empty() {
            return Err(MountError::InvalidMountpoint);
        }
        let mut mount_flags = 0i32;
        if self.read_only {
            mount_flags |= MNT_RDONLY;
        }
        if self.no_suid {
            mount_flags |= MNT_NOSUID;
        }
        if self.no_dev {
            mount_flags |= MNT_NODEV;
        }
        if self.dont_browse {
            mount_flags |= MNT_DONTBROWSE;
        }

        let mut nfs_opts: Vec<String> = Vec::new();
        if self.force_v4_1 {
            nfs_opts.push("vers=4.1".to_owned());
        }
        // `man mount_nfs`: `tcp` selects TCP over IPv4 while IPv6 requires `tcp6`.
        nfs_opts.push(
            match self.ip {
                IpAddr::V4(_) => "proto=tcp",
                IpAddr::V6(_) => "proto=tcp6",
            }
            .to_owned(),
        );
        // The NetFS nfs plugin builds `nfs://%s%s` WITHOUT a port for `mount_nfs`
        // (`AlternatePort` is used only for NetFS probing), so `port=` must travel
        // through `options=` to reach `mount_nfs` as `-oport=<port>`.
        nfs_opts.push(format!("port={}", self.port));
        // `/sbin/mount_nfs` rejects `-ordonly` together with `-osoft` (EINVAL),
        // so `soft` is never emitted on a read-only mount.
        let soft_effective = self.soft_mount && !self.read_only;
        if soft_effective {
            nfs_opts.push("soft".to_owned());
        }
        if let Some(secs) = self.actimeo_secs {
            nfs_opts.push(format!("actimeo={secs}"));
        }
        // NetFS's nfs plugin reads the URL query string (`URLOptions`), splits it
        // on '?' into tokens, and for each token beginning with `options=` builds
        // a separate `-o<rest>` argument for `/sbin/mount_nfs`. It therefore
        // requires `options=` on EVERY token and '?' separators.
        let url_options = nfs_opts
            .iter()
            .map(|o| format!("{OPT_PREFIX}{o}"))
            .collect::<Vec<_>>()
            .join("?");

        let host_str = match self.ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        let url = format!("nfs://{host_str}:{}/?{url_options}", self.port);

        // `UIOption` = `NoUI` (`kNAUIOptionKey`/`kNAUIOptionNoUI` in <NetFS/NetFS.h>)
        // suppresses interactive authentication dialogs in `NetFSMountURLSync`.
        let open_options = vec![
            ("AllowLoopback", Value::Bool(self.allow_loopback)),
            ("ForceNewSession", Value::Bool(self.force_new_session)),
            ("NoUserPreferences", Value::Bool(true)),
            ("AlternatePort", Value::Int(i32::from(self.port))),
            ("UIOption", Value::Str("NoUI".to_owned())),
        ];
        let mount_options = vec![
            ("MountFlags", Value::Int(mount_flags)),
            ("SoftMount", Value::Bool(soft_effective)),
            ("MountAtMountDir", Value::Bool(self.at_mount_dir)),
            ("NoUserPreferences", Value::Bool(true)),
        ];

        Ok(MountSpec {
            url,
            host: self.ip,
            port: self.port,
            mountpoint: self.mountpoint,
            create_mountpoint: self.create_mountpoint,
            open_options,
            mount_options,
        })
    }
}

/// Pure mount specification: URL plus ordered open/mount option pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountSpec {
    url: String,
    host: IpAddr,
    port: u16,
    mountpoint: PathBuf,
    create_mountpoint: bool,
    open_options: Vec<(&'static str, Value)>,
    mount_options: Vec<(&'static str, Value)>,
}

impl MountSpec {
    /// Starts a builder for IPv4 loopback `127.0.0.1`.
    ///
    /// # Errors
    /// Returns [`MountError::InvalidPort`] if `port == 0`.
    pub fn builder(port: u16, mountpoint: impl Into<PathBuf>) -> Result<MountBuilder, MountError> {
        MountBuilder::new(IpAddr::from([127, 0, 0, 1]), port, mountpoint)
    }

    /// Starts a builder for a specific `IpAddr` (IPv6 hosts use bracketed URL form).
    ///
    /// # Errors
    /// Returns [`MountError::InvalidPort`] if `port == 0`.
    pub fn builder_for(
        ip: IpAddr,
        port: u16,
        mountpoint: impl Into<PathBuf>,
    ) -> Result<MountBuilder, MountError> {
        MountBuilder::new(ip, port, mountpoint)
    }

    /// Builds a loopback `MountSpec` with default options.
    ///
    /// # Errors
    /// Returns [`MountError::InvalidPort`] if `port == 0`.
    pub fn nfs_loopback(port: u16, mountpoint: impl Into<PathBuf>) -> Result<Self, MountError> {
        Self::builder(port, mountpoint)?.build()
    }

    /// URL string passed to NetFS (e.g. `nfs://127.0.0.1:52566/?options=...`).
    #[must_use]
    pub fn url_string(&self) -> &str {
        &self.url
    }

    /// Requested mountpoint directory path (actual mounted paths come from NetFS).
    #[must_use]
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Server IP address.
    #[must_use]
    pub fn host(&self) -> IpAddr {
        self.host
    }

    /// Server TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Ordered `(key, value)` pairs for `open_options`.
    #[must_use]
    pub fn open_options(&self) -> &[(&'static str, Value)] {
        &self.open_options
    }

    /// Ordered `(key, value)` pairs for `mount_options`.
    #[must_use]
    pub fn mount_options(&self) -> &[(&'static str, Value)] {
        &self.mount_options
    }

    /// Mounts this specification via NetFS (macOS).
    ///
    /// # Errors
    /// Returns [`MountError::InvalidMountpoint`] if the directory check fails, or
    /// the underlying NetFS error on mount failure.
    pub fn mount(self) -> Result<MountedVolume, MountError> {
        mount(self)
    }
}

/// A mounted volume that unmounts best-effort on `Drop`.
///
/// Tracks the actual mountpoints reported by NetFS (which may differ from the
/// requested directory if NetFS already had the export mounted or mounted below
/// the requested directory). It never unmounts the requested directory unless
/// NetFS reported it as an actual mountpoint.
#[derive(Debug)]
pub struct MountedVolume {
    mountpoints: Vec<PathBuf>,
    requested_mountpoint: PathBuf,
    unmounted: bool,
}

impl MountedVolume {
    /// First actual mountpoint reported by NetFS, or the requested mountpoint if
    /// NetFS returned an empty mountpoints array.
    #[must_use]
    pub fn mountpoint(&self) -> &Path {
        self.mountpoints
            .first()
            .map_or(self.requested_mountpoint.as_path(), PathBuf::as_path)
    }

    /// All actual mountpoint paths reported by NetFS (possibly empty).
    ///
    /// When empty, unmounting is a no-op so an unrelated pre-existing volume at
    /// the requested path is never accidentally unmounted.
    #[must_use]
    pub fn mountpoints(&self) -> &[PathBuf] {
        &self.mountpoints
    }

    /// Unique mountpoints to unmount, in reverse order (last mounted first),
    /// drawn exclusively from the paths reported by NetFS.
    fn paths_to_unmount(&self) -> Vec<&Path> {
        let mut out: Vec<&Path> = Vec::new();
        for p in self.mountpoints.iter().rev() {
            let path = p.as_path();
            if !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// Marks the volume unmounted *before* attempting any unmounts, so neither an
    /// explicit `unmount` nor `Drop` retries failed unmounts afterwards. Attempts
    /// every target and returns the first error encountered, if any.
    fn perform_unmount<F>(&mut self, mut unmount_one: F) -> Result<(), MountError>
    where
        F: FnMut(&Path) -> Result<(), MountError>,
    {
        if self.unmounted {
            return Ok(());
        }
        let targets: Vec<PathBuf> = self
            .paths_to_unmount()
            .into_iter()
            .map(Path::to_path_buf)
            .collect();
        self.unmounted = true;
        let mut first_err = None;
        for target in &targets {
            if let Err(e) = unmount_one(target)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Explicitly unmounts all NetFS-reported mountpoints (in reverse mount order).
    ///
    /// Sets the internal unmounted flag *before* running `diskutil unmount`, so a
    /// failed explicit unmount is NOT silently retried when `self` drops.
    ///
    /// # Errors
    /// Returns the first [`MountError::UnmountFailed`] if any unmount fails (all
    /// targets are still attempted).
    pub fn unmount(mut self) -> Result<(), MountError> {
        self.perform_unmount(unmount_path)
    }
}

impl Drop for MountedVolume {
    fn drop(&mut self) {
        // Best-effort only, never panics; `unmount_path` returns errors by value and
        // `perform_unmount` ignores them here. Empty `mountpoints` => zero calls.
        let _ = self.perform_unmount(unmount_path);
    }
}

#[cfg(target_os = "macos")]
fn prepare_mountpoint(spec: &MountSpec) -> Result<(), MountError> {
    let mp = &spec.mountpoint;
    if mp.exists() {
        if !mp.is_dir() {
            return Err(MountError::InvalidMountpoint);
        }
        return Ok(());
    }
    if !spec.create_mountpoint {
        return Err(MountError::InvalidMountpoint);
    }
    fs::create_dir_all(mp).map_err(|_| MountError::InvalidMountpoint)
}

/// Mounts a [`MountSpec`] using NetFS on macOS.
///
/// On NetFS success, `mountpoints()` holds the actual POSIX mountpoint paths from
/// NetFS's returned array. If NetFS succeeds but returns a NULL or empty array,
/// `mount` still returns `Ok` with an empty `mountpoints()` slice and an empty
/// unmount target list — it never guesses a path to unmount (avoiding unmounting
/// an unrelated volume at the requested path).
///
/// # Errors
/// - [`MountError::Unsupported`] on non-macOS targets (returned before any directory creation).
/// - [`MountError::InvalidMountpoint`] if mountpoint preparation fails.
/// - [`MountError::NetFs`] or [`MountError::InvalidUrl`] from NetFS/CoreFoundation.
pub fn mount(spec: MountSpec) -> Result<MountedVolume, MountError> {
    #[cfg(target_os = "macos")]
    {
        prepare_mountpoint(&spec)?;
        let mountpoints = ffi::mount_url_sync(
            spec.url_string(),
            spec.mountpoint(),
            &spec.open_options,
            &spec.mount_options,
        )?;
        Ok(MountedVolume {
            mountpoints,
            requested_mountpoint: spec.mountpoint,
            unmounted: false,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = spec;
        Err(MountError::Unsupported)
    }
}

#[cfg(target_os = "macos")]
fn run_diskutil_unmount(path: &Path, force: bool) -> Result<(), MountError> {
    let mut cmd = Command::new("/usr/sbin/diskutil");
    cmd.arg("unmount");
    if force {
        cmd.arg("force");
    }
    // Output is captured, stdin is not used: non-interactive and non-panicking.
    let out = cmd
        .arg(path)
        .output()
        .map_err(|e| MountError::UnmountFailed {
            path: path.to_path_buf(),
            stderr: e.to_string(),
        })?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let stderr = if stderr.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            stderr
        };
        Err(MountError::UnmountFailed {
            path: path.to_path_buf(),
            stderr,
        })
    }
}

/// Unmounts the volume at `path` via `/usr/sbin/diskutil unmount <path>` (never forced).
///
/// # Errors
/// Returns [`MountError::UnmountFailed`] on non-zero exit or spawn failure.
/// On non-macOS targets returns [`MountError::Unsupported`].
pub fn unmount_path(path: &Path) -> Result<(), MountError> {
    unmount_path_with_force(path, false)
}

/// Unmounts `path`, passing `diskutil unmount force` only when `force` is `true`.
///
/// # Errors
/// Returns [`MountError::UnmountFailed`] on failure or [`MountError::Unsupported`] off macOS.
pub fn unmount_path_with_force(path: &Path, force: bool) -> Result<(), MountError> {
    #[cfg(target_os = "macos")]
    {
        run_diskutil_unmount(path, force)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, force);
        Err(MountError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn url_option_tokens(s: &MountSpec) -> Vec<&str> {
        let (_, query) = s.url_string().split_once('?').expect("URL has query");
        query.split('?').collect()
    }

    fn sample_volume(mountpoints: Vec<PathBuf>, requested: &str) -> MountedVolume {
        MountedVolume {
            mountpoints,
            requested_mountpoint: PathBuf::from(requested),
            unmounted: false,
        }
    }

    #[test]
    fn ipv4_loopback_url_and_root_export() {
        let s = MountSpec::nfs_loopback(52566, "/tmp/gitmnt-mnt").unwrap();
        assert!(s.url_string().starts_with("nfs://127.0.0.1:52566/?"));
        assert!(s.url_string().contains("vers=4.1"));
        assert!(!s.url_string().contains("?/?"));
        assert_eq!(s.mountpoint(), Path::new("/tmp/gitmnt-mnt"));
        assert_eq!(s.host(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(s.port(), 52566);
        let toks = url_option_tokens(&s);
        assert!(toks.contains(&"options=proto=tcp"));
        assert!(!toks.contains(&"options=proto=tcp6"));
    }

    #[test]
    fn ipv6_bracket_url_uses_tcp6_not_tcp() {
        let s = MountSpec::builder_for(IpAddr::V6(Ipv6Addr::LOCALHOST), 20490, "/tmp/m")
            .unwrap()
            .build()
            .unwrap();
        assert!(s.url_string().starts_with("nfs://[::1]:20490/?"));
        let toks = url_option_tokens(&s);
        assert!(toks.contains(&"options=proto=tcp6"));
        assert!(!toks.contains(&"options=proto=tcp"));
        assert!(s.url_string().contains("options=proto=tcp6?"));
        assert!(!s.url_string().contains("options=proto=tcp?"));
    }

    #[test]
    fn port_zero_rejected() {
        assert_eq!(
            MountSpec::builder(0, "/tmp/m").unwrap_err(),
            MountError::InvalidPort
        );
        assert_eq!(
            MountSpec::nfs_loopback(0, "/tmp/m").unwrap_err(),
            MountError::InvalidPort
        );
        assert_eq!(
            MountSpec::builder_for(IpAddr::V6(Ipv6Addr::LOCALHOST), 0, "/tmp/m").unwrap_err(),
            MountError::InvalidPort
        );
    }

    #[test]
    fn default_mount_flags_exact_integer() {
        let s = MountSpec::nfs_loopback(52566, "/tmp/m").unwrap();
        assert_eq!(s.mount_options()[0], ("MountFlags", Value::Int(0x19)));
    }

    #[test]
    fn mount_flags_all_sixteen_combinations() {
        for mask in 0u8..16 {
            let ro = mask & 1 != 0;
            let ns = mask & 2 != 0;
            let nd = mask & 4 != 0;
            let nb = mask & 8 != 0;
            let s = MountSpec::builder(1000, "/tmp/m")
                .unwrap()
                .read_only(ro)
                .no_suid(ns)
                .no_dev(nd)
                .dont_browse(nb)
                .build()
                .unwrap();
            let expected = (if ro { 0x1 } else { 0 })
                | (if ns { 0x8 } else { 0 })
                | (if nd { 0x10 } else { 0 })
                | (if nb { 0x10_0000 } else { 0 });
            assert_eq!(s.mount_options()[0], ("MountFlags", Value::Int(expected)));
        }
    }

    #[test]
    fn open_options_keys_values_order_and_noui() {
        let s = MountSpec::builder(52566, "/tmp/m")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            s.open_options(),
            &[
                ("AllowLoopback", Value::Bool(true)),
                ("ForceNewSession", Value::Bool(true)),
                ("NoUserPreferences", Value::Bool(true)),
                ("AlternatePort", Value::Int(52566)),
                ("UIOption", Value::Str("NoUI".to_owned())),
            ]
        );
        let s2 = MountSpec::builder(52566, "/tmp/m")
            .unwrap()
            .allow_loopback(false)
            .force_new_session(false)
            .build()
            .unwrap();
        assert_eq!(s2.open_options()[0].1, Value::Bool(false));
        assert_eq!(s2.open_options()[1].1, Value::Bool(false));
        assert!(
            s2.open_options()
                .contains(&("UIOption", Value::Str("NoUI".to_owned())))
        );
    }

    #[test]
    fn mount_options_have_no_url_options_and_no_strings() {
        let s = MountSpec::builder(52566, "/tmp/m")
            .unwrap()
            .soft_mount(false)
            .at_mount_dir(false)
            .build()
            .unwrap();
        assert_eq!(s.mount_options().len(), 4);
        assert_eq!(s.mount_options()[1], ("SoftMount", Value::Bool(false)));
        assert_eq!(
            s.mount_options()[2],
            ("MountAtMountDir", Value::Bool(false))
        );
        for (k, v) in s.mount_options() {
            assert_ne!(*k, "URLOptions", "URLOptions must not be in mount_options");
            assert!(!matches!(v, Value::Str(_)), "unexpected string option {k}");
        }
    }

    #[test]
    fn deterministic_option_order_and_spec_equality() {
        let a = MountSpec::builder(4000, "/tmp/x").unwrap().build().unwrap();
        let b = MountSpec::builder(4000, "/tmp/x").unwrap().build().unwrap();
        assert_eq!(a, b);
        assert_eq!(a.open_options(), b.open_options());
        assert_eq!(a.mount_options(), b.mount_options());
    }

    #[test]
    fn url_options_mechanism_v4_1_tcp_port_and_actimeo() {
        let s = MountSpec::nfs_loopback(52566, "/tmp/m").unwrap();
        let toks = url_option_tokens(&s);
        for tok in &toks {
            assert!(tok.starts_with("options="), "bad token {tok}");
        }
        assert!(toks.contains(&"options=vers=4.1"));
        assert!(toks.contains(&"options=proto=tcp"));
        assert!(!toks.contains(&"options=nolocks"));
        assert!(
            !toks.contains(&"options=soft"),
            "soft_mount defaults to false (incompatible with read-only mounts)"
        );
        assert!(!toks.iter().any(|t| t.contains("actimeo")));

        let s2 = MountSpec::builder(52566, "/tmp/m")
            .unwrap()
            .force_v4_1(false)
            .soft_mount(false)
            .actimeo_secs(Some(30))
            .build()
            .unwrap();
        let toks2 = url_option_tokens(&s2);
        assert!(!toks2.contains(&"options=vers=4.1"));
        assert!(!toks2.contains(&"options=soft"));
        assert!(toks2.contains(&"options=actimeo=30"));
    }

    #[test]
    fn create_mountpoint_default_true_and_empty_path_rejected() {
        let s = MountSpec::nfs_loopback(1234, "").unwrap_err();
        assert_eq!(s, MountError::InvalidMountpoint);
        assert!(
            MountSpec::nfs_loopback(1234, "/tmp/m")
                .unwrap()
                .create_mountpoint
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mount_rejects_file_mountpoint_without_calling_netfs() {
        let dir = std::env::temp_dir().join(format!("gitmnt-mount-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("not_a_dir");
        fs::write(&file, b"x").unwrap();
        let s = MountSpec::nfs_loopback(52566, &file).unwrap();
        assert_eq!(mount(s).unwrap_err(), MountError::InvalidMountpoint);
        fs::remove_file(&file).unwrap();
        let missing = dir.join("missing");
        let s2 = MountSpec::builder(52566, &missing)
            .unwrap()
            .create_mountpoint(false)
            .build()
            .unwrap();
        assert_eq!(mount(s2).unwrap_err(), MountError::InvalidMountpoint);
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn mountpoints_getters_and_fallback_to_requested() {
        let vol = sample_volume(
            vec![PathBuf::from("/tmp/m/sub1"), PathBuf::from("/tmp/m/sub2")],
            "/tmp/m",
        );
        assert_eq!(vol.mountpoint(), Path::new("/tmp/m/sub1"));
        assert_eq!(
            vol.mountpoints(),
            &[PathBuf::from("/tmp/m/sub1"), PathBuf::from("/tmp/m/sub2")]
        );

        let empty = sample_volume(Vec::new(), "/tmp/requested");
        assert_eq!(empty.mountpoint(), Path::new("/tmp/requested"));
        assert!(empty.mountpoints().is_empty());
        assert!(empty.paths_to_unmount().is_empty());
    }

    #[test]
    fn paths_to_unmount_unique_reverse_and_never_unrelated_requested() {
        let vol = sample_volume(
            vec![
                PathBuf::from("/mnt/a"),
                PathBuf::from("/mnt/b"),
                PathBuf::from("/mnt/c"),
                PathBuf::from("/mnt/b"),
            ],
            "/mnt/requested-unrelated",
        );
        let plan = vol.paths_to_unmount();
        assert_eq!(
            plan,
            vec![
                Path::new("/mnt/b"),
                Path::new("/mnt/c"),
                Path::new("/mnt/a")
            ]
        );
        assert!(!plan.contains(&Path::new("/mnt/requested-unrelated")));
    }

    #[test]
    fn empty_mountpoints_unmount_calls_nothing_and_succeeds() {
        let mut vol = sample_volume(Vec::new(), "/tmp/never-unmount-me");
        let mut calls = 0;
        let res = vol.perform_unmount(|_| {
            calls += 1;
            Err(MountError::InvalidMountpoint)
        });
        assert!(res.is_ok());
        assert_eq!(calls, 0);
        assert!(vol.unmounted);
        drop(vol); // Drop must also call nothing.
    }

    #[test]
    fn failed_explicit_unmount_sets_flag_and_drop_does_not_retry() {
        let mut vol = sample_volume(
            vec![PathBuf::from("/tmp/m1"), PathBuf::from("/tmp/m2")],
            "/tmp/req",
        );
        let mut attempted = Vec::new();
        let res = vol.perform_unmount(|p| {
            attempted.push(p.to_path_buf());
            if p == Path::new("/tmp/m2") {
                Err(MountError::UnmountFailed {
                    path: p.to_path_buf(),
                    stderr: "busy".to_owned(),
                })
            } else {
                Ok(())
            }
        });
        assert!(res.is_err(), "first error must be returned");
        // All targets attempted in reverse order (m2 then m1).
        assert_eq!(
            attempted,
            vec![PathBuf::from("/tmp/m2"), PathBuf::from("/tmp/m1")]
        );
        assert!(vol.unmounted, "unmounted flag set before unmount attempts");
        // Drop below must NOT invoke diskutil again (would fail if it tried to
        // unmount non-mounted /tmp/m2 or touch the system).
        drop(vol);
    }

    #[test]
    fn mount_error_display_and_std_error_impl() {
        fn assert_std_error<T: std::error::Error>() {}
        assert_std_error::<MountError>();
        let variants = [
            MountError::InvalidPort,
            MountError::InvalidMountpoint,
            MountError::InvalidUrl,
            MountError::NetFs { status: 60 },
            MountError::UnmountFailed {
                path: PathBuf::from("/tmp/nonmounted"),
                stderr: "diskutil failed".to_owned(),
            },
            MountError::Unsupported,
        ];
        for v in &variants {
            assert!(!v.to_string().is_empty());
            assert!(std::error::Error::source(v).is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ffi_symbols_link_without_mounting() {
        ffi::check_core_foundation_link().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unmount_path_on_non_mounted_temp_dir_fails_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("gitmnt-nonmounted-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let err = unmount_path(&dir).unwrap_err();
        match err {
            MountError::UnmountFailed { path, .. } => assert_eq!(path, dir),
            other => panic!("expected UnmountFailed, got {other:?}"),
        }
        fs::remove_dir(&dir).unwrap();
    }
}
