//! Hand-written command-line argument parsing (no external parser crate).
//!
//! Parsing is pure: it converts an iterator of [`OsString`] arguments into a
//! [`CliAction`] and performs no I/O. Paths are kept as [`PathBuf`] so non-UTF-8
//! repository and mountpoint paths work; `--rev` values and option names must be
//! valid UTF-8.
//!
//! Precedence rules (applied left to right):
//! - `unmount` is a subcommand only as the very first argument; otherwise the
//!   word `unmount` is an ordinary positional path.
//! - In general mode `-h`/`--help` and `-V`/`--version` take effect as soon as
//!   they are encountered before `--`, even after positional arguments; an
//!   error encountered *before* them (for example `--bogus --help`) still
//!   fails. Options (`--rev`, `--no-fetch`) may appear before, between or after
//!   positionals.
//! - `--` ends option processing: every later argument is positional.
//! - In `unmount` mode `-h`/`--help` is honored only when encountered before
//!   `--` and before any unknown option: `unmount --help extra` prints help,
//!   while `unmount --bogus --help` errors on `--bogus`.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// Short usage hint for mount mode, printed on argument errors.
pub(crate) const MOUNT_USAGE: &str = "Usage: gitmnt [OPTIONS] <REPO> <MOUNTPOINT>";
/// Short usage hint for `unmount`, printed on `unmount` argument errors.
pub(crate) const UNMOUNT_USAGE: &str = "Usage: gitmnt unmount <MOUNTPOINT>";

/// Topic of a `--help` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpTopic {
    General,
    Unmount,
}

/// Arguments for mounting a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountArgs {
    pub rev: Option<String>,
    pub no_fetch: bool,
    pub repo: PathBuf,
    pub mountpoint: PathBuf,
}

/// Arguments for the `unmount` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnmountArgs {
    pub mountpoint: PathBuf,
}

/// Result of successful command-line parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliAction {
    Mount(MountArgs),
    Unmount(UnmountArgs),
    Help(HelpTopic),
    Version,
}

/// Argument parsing error (maps to process exit code 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliError {
    pub message: String,
    pub unmount: bool,
}

impl CliError {
    fn general(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unmount: false,
        }
    }

    fn unmount(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unmount: true,
        }
    }

    /// Renders the full stderr message with a short usage hint.
    pub fn render(&self) -> String {
        let usage = if self.unmount {
            UNMOUNT_USAGE
        } else {
            MOUNT_USAGE
        };
        format!(
            "error: {}\n\n{usage}\n\nFor more information, try '--help'.\n",
            self.message
        )
    }
}

fn is_option(arg: &OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-'
}

fn display_os(arg: &OsStr) -> String {
    arg.to_string_lossy().into_owned()
}

fn parse_rev_value(value: &OsStr) -> Result<String, CliError> {
    if value.is_empty() {
        return Err(CliError::general(
            "option '--rev' requires a non-empty value",
        ));
    }
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| CliError::general("option '--rev' value must be valid UTF-8"))
}

/// Parses command-line arguments (excluding `argv[0]`).
///
/// # Errors
///
/// Returns [`CliError`] for unknown options, missing or extra positionals,
/// missing/empty/non-UTF-8 `--rev` values, or duplicate `--rev`.
pub(crate) fn parse_args<I>(args: I) -> Result<CliAction, CliError>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    if args.first().is_some_and(|arg| arg == "unmount") {
        return parse_unmount(&args[1..]);
    }

    let mut rev: Option<String> = None;
    let mut no_fetch = false;
    let mut positionals: Vec<PathBuf> = Vec::new();
    let mut options_done = false;
    let mut index = 0;

    while index < args.len() {
        let arg = &args[index];
        if options_done {
            positionals.push(PathBuf::from(arg));
            index += 1;
            continue;
        }
        if arg == "--" {
            options_done = true;
            index += 1;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(CliAction::Help(HelpTopic::General));
        }
        if arg == "-V" || arg == "--version" {
            return Ok(CliAction::Version);
        }
        if arg == "--no-fetch" {
            no_fetch = true;
            index += 1;
            continue;
        }
        if arg == "--rev" {
            if rev.is_some() {
                return Err(CliError::general("option '--rev' specified more than once"));
            }
            let Some(value) = args.get(index + 1) else {
                return Err(CliError::general("option '--rev' requires a value"));
            };
            rev = Some(parse_rev_value(value)?);
            index += 2;
            continue;
        }
        if let Some(rest) = arg.to_str().and_then(|s| s.strip_prefix("--rev=")) {
            if rev.is_some() {
                return Err(CliError::general("option '--rev' specified more than once"));
            }
            rev = Some(parse_rev_value(OsStr::new(rest))?);
            index += 1;
            continue;
        }
        if is_option(arg) {
            return Err(CliError::general(format!(
                "unknown option '{}'",
                display_os(arg)
            )));
        }
        positionals.push(PathBuf::from(arg));
        index += 1;
    }

    if positionals.is_empty() {
        return Err(CliError::general(
            "missing required argument <REPO> and <MOUNTPOINT>",
        ));
    }
    if positionals.len() == 1 {
        return Err(CliError::general("missing required argument <MOUNTPOINT>"));
    }
    if positionals.len() > 2 {
        return Err(CliError::general(format!(
            "unexpected extra argument '{}'",
            positionals[2].display()
        )));
    }

    Ok(CliAction::Mount(MountArgs {
        rev,
        no_fetch,
        repo: positionals.remove(0),
        mountpoint: positionals.remove(0),
    }))
}

fn parse_unmount(args: &[OsString]) -> Result<CliAction, CliError> {
    let mut positionals: Vec<PathBuf> = Vec::new();
    let mut options_done = false;
    for arg in args {
        if options_done {
            positionals.push(PathBuf::from(arg));
            continue;
        }
        if arg == "--" {
            options_done = true;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(CliAction::Help(HelpTopic::Unmount));
        }
        if is_option(arg) {
            return Err(CliError::unmount(format!(
                "unknown option '{}' for unmount",
                display_os(arg)
            )));
        }
        positionals.push(PathBuf::from(arg));
    }

    if positionals.is_empty() {
        return Err(CliError::unmount("missing required argument <MOUNTPOINT>"));
    }
    if positionals.len() > 1 {
        return Err(CliError::unmount(format!(
            "unexpected extra argument '{}' for unmount",
            positionals[1].display()
        )));
    }
    Ok(CliAction::Unmount(UnmountArgs {
        mountpoint: positionals.remove(0),
    }))
}

/// General `--help` text.
pub(crate) fn general_help() -> String {
    format!(
        "gitmnt {} — mount a git repository as a read-only filesystem over NFSv4.1\n\n\
Usage:\n  gitmnt [OPTIONS] <REPO> <MOUNTPOINT>\n  gitmnt unmount <MOUNTPOINT>\n\n\
Arguments:\n  <REPO>        Path to the git repository\n  <MOUNTPOINT>  Directory to mount the filesystem at\n\n\
Options:\n      --rev <REV>  Mount a single revision as the root instead of the refs namespace\n      --no-fetch   Disable background fetching of remote-tracking branches (and SIGHUP refresh); never touch refs on fetch\n  -h, --help       Print help\n  -V, --version    Print version\n\n\
<REV> forms:\n  Branch, tag or remote name (main, v1.0.0, origin/main), namespace-qualified name\n  (heads/main, tags/v1.0.0, remotes/origin/main), full refname (refs/heads/main),\n  or a commit SHA-1 (full 40 hex digits or an unambiguous 7..40-digit prefix,\n  case-insensitive). Refs are matched before short hex prefixes; a bare short\n  name prefers heads over tags over remotes; a 40-hex SHA wins over a 40-hex ref.\n\n\
Signals:\n  Ctrl-C (SIGINT) and SIGTERM unmount cleanly and exit. Pressing a shutdown signal\n  a second time forces immediate exit (code 130) without waiting for unmount;\n  recover afterwards with `gitmnt unmount <MOUNTPOINT>` if needed.\n  SIGHUP refreshes remote-tracking branches under /remotes in the background\n  without unmounting (no-op with --no-fetch); pinned views (--rev root, /rev/<sha>,\n  /heads, /tags) stay fixed. --rev and --no-fetch mounts never fetch.\n\n\
Subcommands:\n  unmount  Unmount a gitmnt volume at <MOUNTPOINT> (run `gitmnt unmount --help`)\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// `unmount --help` text.
pub(crate) fn unmount_help() -> String {
    format!("Unmount a gitmnt volume\n\n{UNMOUNT_USAGE}\n\nOptions:\n  -h, --help  Print help\n")
}

/// `--version` output line.
pub(crate) fn version_line() -> String {
    format!("gitmnt {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliAction, CliError> {
        parse_args(args.iter().map(OsString::from))
    }

    fn mount(args: &[&str]) -> MountArgs {
        match parse(args).unwrap() {
            CliAction::Mount(m) => m,
            other => panic!("expected mount, got {other:?}"),
        }
    }

    #[test]
    fn default_mount() {
        let m = mount(&["/repo", "/mnt"]);
        assert_eq!(m.rev, None);
        assert!(!m.no_fetch);
        assert_eq!(m.repo, PathBuf::from("/repo"));
        assert_eq!(m.mountpoint, PathBuf::from("/mnt"));
    }

    #[test]
    fn no_fetch_flag_positions_duplicates_and_with_rev() {
        for args in [
            &["--no-fetch", "/repo", "/mnt"][..],
            &["/repo", "--no-fetch", "/mnt"],
            &["/repo", "/mnt", "--no-fetch"],
            &["--no-fetch", "--no-fetch", "/repo", "/mnt"],
            &["--no-fetch", "--rev", "main", "/repo", "/mnt"],
            &["--rev", "main", "/repo", "/mnt", "--no-fetch"],
        ] {
            let m = mount(args);
            assert!(m.no_fetch, "--no-fetch not parsed in {args:?}");
            assert_eq!(m.repo, PathBuf::from("/repo"));
            assert_eq!(m.mountpoint, PathBuf::from("/mnt"));
        }
        assert!(mount(&["--rev", "main", "/repo", "/mnt", "--no-fetch"]).no_fetch);
        let with_rev = mount(&["--no-fetch", "--rev", "main", "/repo", "/mnt"]);
        assert_eq!(with_rev.rev.as_deref(), Some("main"));
    }

    #[test]
    fn rev_before_between_after_positionals() {
        for args in [
            &["--rev", "main", "/repo", "/mnt"][..],
            &["/repo", "--rev", "main", "/mnt"],
            &["/repo", "/mnt", "--rev", "main"],
        ] {
            let m = mount(args);
            assert_eq!(m.rev.as_deref(), Some("main"));
            assert_eq!(m.repo, PathBuf::from("/repo"));
            assert_eq!(m.mountpoint, PathBuf::from("/mnt"));
        }
    }

    #[test]
    fn rev_equals_form() {
        let m = mount(&["--rev=v1.2.3", "/repo", "/mnt"]);
        assert_eq!(m.rev.as_deref(), Some("v1.2.3"));
    }

    #[test]
    fn double_dash_ends_options() {
        let m = mount(&["--rev", "main", "--", "-repo", "--help"]);
        assert_eq!(m.rev.as_deref(), Some("main"));
        assert_eq!(m.repo, PathBuf::from("-repo"));
        assert_eq!(m.mountpoint, PathBuf::from("--help"));
    }

    #[test]
    fn single_dash_is_positional() {
        let m = mount(&["-", "/mnt"]);
        assert_eq!(m.repo, PathBuf::from("-"));
    }

    #[test]
    fn paths_with_spaces() {
        let m = mount(&["/tmp/my repo", "/tmp/mount point"]);
        assert_eq!(m.repo, PathBuf::from("/tmp/my repo"));
        assert_eq!(m.mountpoint, PathBuf::from("/tmp/mount point"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_supported() {
        use std::os::unix::ffi::OsStringExt;
        let repo = OsString::from_vec(b"/tmp/repo\xff".to_vec());
        let mp = OsString::from_vec(b"/tmp/mnt\xfe".to_vec());
        let action = parse_args([repo.clone(), mp.clone()]).unwrap();
        let CliAction::Mount(m) = action else {
            panic!("expected mount");
        };
        assert_eq!(m.repo.as_os_str(), repo.as_os_str());
        assert_eq!(m.mountpoint.as_os_str(), mp.as_os_str());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_rev_rejected() {
        use std::os::unix::ffi::OsStringExt;
        let err = parse_args([
            OsString::from("--rev"),
            OsString::from_vec(vec![0xff, 0xfe]),
            OsString::from("/r"),
            OsString::from("/m"),
        ])
        .unwrap_err();
        assert!(err.message.contains("UTF-8"));
        assert_eq!(err.render().matches("Usage:").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_unknown_flag_does_not_panic() {
        use std::os::unix::ffi::OsStringExt;
        let err = parse_args([
            OsString::from_vec(b"--bad\xff".to_vec()),
            OsString::from("/r"),
            OsString::from("/m"),
        ])
        .unwrap_err();
        assert!(err.message.contains("unknown option"));
    }

    #[test]
    fn help_and_version_variants() {
        assert_eq!(parse(&["-h"]), Ok(CliAction::Help(HelpTopic::General)));
        assert_eq!(parse(&["--help"]), Ok(CliAction::Help(HelpTopic::General)));
        assert_eq!(parse(&["-V"]), Ok(CliAction::Version));
        assert_eq!(parse(&["--version"]), Ok(CliAction::Version));
        assert_eq!(
            parse(&["/r", "/m", "--help"]),
            Ok(CliAction::Help(HelpTopic::General))
        );
        assert_eq!(parse(&["--version", "--help"]), Ok(CliAction::Version));
        assert_eq!(
            parse(&["--help", "--version"]),
            Ok(CliAction::Help(HelpTopic::General))
        );
        assert_eq!(
            parse(&["--", "--help", "/m"]),
            Ok(CliAction::Mount(MountArgs {
                rev: None,
                no_fetch: false,
                repo: PathBuf::from("--help"),
                mountpoint: PathBuf::from("/m"),
            }))
        );
        assert!(parse(&["--bogus", "--help"]).is_err());
    }

    #[test]
    fn unmount_parsing_and_precedence() {
        assert_eq!(
            parse(&["unmount", "/mnt"]),
            Ok(CliAction::Unmount(UnmountArgs {
                mountpoint: PathBuf::from("/mnt"),
            }))
        );
        assert_eq!(
            parse(&["unmount", "--help"]),
            Ok(CliAction::Help(HelpTopic::Unmount))
        );
        assert_eq!(
            parse(&["unmount", "extra", "-h"]),
            Ok(CliAction::Help(HelpTopic::Unmount))
        );
        let err = parse(&["unmount", "--bogus", "--help"]).unwrap_err();
        assert!(err.message.contains("--bogus"));
        assert_eq!(
            parse(&["unmount", "--", "--help"]),
            Ok(CliAction::Unmount(UnmountArgs {
                mountpoint: PathBuf::from("--help"),
            }))
        );
        assert_eq!(
            parse(&["unmount", "--", "-mnt"]),
            Ok(CliAction::Unmount(UnmountArgs {
                mountpoint: PathBuf::from("-mnt"),
            }))
        );
        // `unmount` is only a subcommand in first position.
        let m = mount(&["--rev", "main", "unmount", "/mnt"]);
        assert_eq!(m.repo, PathBuf::from("unmount"));

        for bad in [
            &["unmount"][..],
            &["unmount", "/a", "/b"],
            &["unmount", "--bogus"],
            &["unmount", "-x"],
        ] {
            let err = parse(bad).unwrap_err();
            assert!(err.unmount, "expected unmount error for {bad:?}");
            assert!(err.render().contains(UNMOUNT_USAGE));
        }
    }

    #[test]
    fn invalid_mount_arguments_exit_parse_errors() {
        for bad in [
            &[][..],
            &["/only-repo"],
            &["/a", "/b", "/c"],
            &["--bogus", "/a", "/b"],
            &["-x", "/a", "/b"],
            &["--rev"],
            &["/a", "/b", "--rev"],
            &["--rev", "", "/a", "/b"],
            &["--rev=", "/a", "/b"],
            &["--rev", "a", "--rev", "b", "/r", "/m"],
            &["--rev=a", "--rev=b", "/r", "/m"],
        ] {
            let err = parse(bad).unwrap_err();
            assert!(!err.unmount);
            assert!(!err.message.is_empty());
            assert!(err.render().contains("Usage:"));
            assert!(err.render().contains("--help"));
        }
    }

    #[test]
    fn help_and_version_texts() {
        let general = general_help();
        assert!(general.contains("Usage:"));
        assert!(general.contains("--rev"));
        assert!(general.contains("--no-fetch"));
        assert!(general.contains("unmount"));
        assert!(general.contains("<REPO>"));
        assert!(unmount_help().contains("gitmnt unmount <MOUNTPOINT>"));
        assert_eq!(
            version_line(),
            format!("gitmnt {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(general.contains("heads/main"));
        assert!(general.contains("7..40"));
        assert!(general.contains("code 130"));
        assert!(general.contains("gitmnt unmount <MOUNTPOINT>"));
    }
}
