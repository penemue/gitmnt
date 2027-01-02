//! Core of gitmnt: the filesystem contract exposed to transports.
//!
//! Nothing in this crate knows about NFS, FUSE or macOS: it defines node
//! identity, attributes, directory entries and the [`Vfs`] trait that every
//! transport talks to. The contract invariants are specified in the rustdoc of
//! [`Vfs`] and its types, summarised in `docs/architecture.md` §6 and checked by
//! [`invariants`].
//!
//! # Path names
//!
//! Names are the components git stores: they are exposed as UTF-8 strings. A
//! repository entry whose name is not valid UTF-8 cannot be represented by this
//! contract and is therefore not exposed: it is absent from `readdir` and
//! `lookup` fails with [`Error::NotFound`]. A single component is never empty,
//! never `.` or `..` and never contains `/`.

use std::fmt;

pub mod invariants;
pub mod snapshot;

#[cfg(feature = "test-support")]
pub mod testing;

pub use snapshot::Snapshot;

/// Identifier of a node within a snapshot.
///
/// [`ROOT`] is always the root; identifiers are unique within a snapshot and
/// never reused for a different object, within or across generations.
/// [`u64::MAX`] is reserved: it is never handed out, so a transport or a
/// checker can use it as a guaranteed-unknown identifier.
pub type NodeId = u64;

/// Identifier of the root directory.
pub const ROOT: NodeId = 0;

/// Longest single path component, in bytes.
pub const NAME_MAX: usize = 255;

/// Kind of a node.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum NodeKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link; its target is returned by [`Vfs::readlink`].
    Symlink,
}

/// An instant: seconds and nanoseconds since the Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Timestamp {
    /// Seconds since the Unix epoch.
    pub secs: i64,
    /// Nanoseconds within the second, `0..1_000_000_000`.
    pub nanos: u32,
}

/// Node attributes: the read-only part of `stat(2)`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Attr {
    /// Kind of the node; must agree with the file-type bits of [`Attr::mode`].
    pub kind: NodeKind,
    /// Size in bytes: file length, or the byte length of a symlink target.
    pub size: u64,
    /// POSIX mode: file type plus permission bits, e.g. `0o100644`.
    pub mode: u32,
    /// Number of hard links: `1` for files and symlinks, at least `2` for
    /// directories. Git stores no hard links, so a file never has more than
    /// one.
    pub nlink: u32,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Time of the pinned commit; `nanos` is always below one second.
    pub mtime: Timestamp,
    /// NFS change attribute: a 64-bit value that changes exactly when the
    /// content of the node changes.
    pub change: u64,
}

/// One entry returned by [`Vfs::readdir`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DirEntry {
    /// Name of the entry: one path component, never empty, `.`, `..` or
    /// containing `/`.
    pub name: String,
    /// Identifier of the entry; equals what [`Vfs::lookup`] returns for the
    /// same parent and name.
    pub id: NodeId,
    /// Attributes of the entry, identical to what `getattr(id)` returns.
    pub attr: Attr,
}

/// Aggregate statistics for `statfs(2)`.
///
/// The values are advisory: a read-only snapshot has no real capacity, but
/// IDEs and build tools do look at `free_bytes`. Two fields are not advisory:
/// [`StatFs::block_size`] is never zero and [`StatFs::name_max`] always equals
/// [`NAME_MAX`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StatFs {
    /// Preferred transfer/IO size in bytes; never zero.
    pub block_size: u32,
    /// Reported total capacity in bytes.
    pub total_bytes: u64,
    /// Reported free space in bytes.
    pub free_bytes: u64,
    /// Reported total number of files.
    pub total_files: u64,
    /// Reported number of free file slots.
    pub free_files: u64,
    /// Longest single path component the filesystem accepts; must equal
    /// [`NAME_MAX`].
    pub name_max: u32,
    /// Filesystem identifier, stable per snapshot.
    pub fsid: u64,
}

/// The single error type of the core; transports map it to their statuses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// No such node or name.
    NotFound,
    /// A component of the path is not a directory.
    NotDir,
    /// The node is a directory where a non-directory was expected.
    IsDir,
    /// The node is not a symbolic link.
    NotSymlink,
    /// A name is longer than [`NAME_MAX`].
    NameTooLong,
    /// The filesystem is read-only. [`Vfs`] has no mutating method, so this
    /// value is produced by transports, not by a [`Vfs`] implementation.
    ReadOnly,
    /// The node does not exist in this snapshot.
    Stale,
    /// The operation is not supported by this filesystem.
    NotSupported,
    /// An underlying I/O error.
    Io,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NotFound => "not found",
            Self::NotDir => "not a directory",
            Self::IsDir => "is a directory",
            Self::NotSymlink => "not a symbolic link",
            Self::NameTooLong => "name too long",
            Self::ReadOnly => "read-only filesystem",
            Self::Stale => "stale node",
            Self::NotSupported => "operation not supported",
            Self::Io => "I/O error",
        };
        f.write_str(text)
    }
}

impl std::error::Error for Error {}

/// The filesystem contract: everything a transport needs, nothing it does not.
///
/// All methods take `&self`: the content of a node never changes within its
/// generation, and node-table reads are lock-free and never hold a lock
/// across a read of git objects. Errors are the single [`Error`] type;
/// transports translate them.
///
/// # Errors common to every method
///
/// * A node identifier that this filesystem did not hand out — including
///   [`u64::MAX`] and any identifier of another snapshot — fails with
///   [`Error::Stale`] in every method that takes a [`NodeId`].
/// * A `name` argument is one path component. An empty name, `.`, `..` or a
///   name containing `/` is rejected with [`Error::NotFound`] — resolving
///   those is the transport's job. A name longer than [`NAME_MAX`] is rejected
///   with [`Error::NameTooLong`].
pub trait Vfs: Send + Sync {
    /// The root directory; must equal [`ROOT`].
    fn root(&self) -> NodeId;

    /// Resolve the parent directory of `node`.
    ///
    /// The default implementation returns [`Error::NotSupported`] so
    /// existing `Vfs` implementations need not implement it.
    ///
    /// # Errors
    ///
    /// Implementations should return [`Error::NotFound`] when `node` has no
    /// parent (for example the root directory), and [`Error::Stale`] when
    /// `node` is not a known node of this filesystem. The default body
    /// returns [`Error::NotSupported`] for every `node`.
    fn parent(&self, _node: NodeId) -> Result<NodeId, Error> {
        Err(Error::NotSupported)
    }

    /// Resolve one path component inside `dir`.
    ///
    /// `dir` must be a directory: a regular file fails with
    /// [`Error::NotDir`], and so does a symbolic link, which is never
    /// traversed implicitly. On success, the returned `NodeId` resolves via
    /// `getattr` on this same [`Vfs`] instance.
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error>;

    /// Attributes of `node`.
    fn getattr(&self, node: NodeId) -> Result<Attr, Error>;

    /// List a directory.
    ///
    /// Names are sorted by bytes, ascending, with no duplicates. With
    /// `after = Some(n)` only entries whose name is strictly greater than `n`
    /// (comparing bytes) are returned; with `after = None` the listing starts
    /// from the beginning. `after` is an opaque cursor: it need not be the
    /// name of an existing entry, need not be shorter than [`NAME_MAX`] and
    /// is never an error. At most `limit` entries are returned; `limit == 0`
    /// returns an empty vector, and any `usize` is a valid `limit` — including
    /// `usize::MAX`, so an implementation must not preallocate `limit` slots.
    /// A non-directory fails with [`Error::NotDir`].
    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error>;

    /// Read from a regular file.
    ///
    /// Only regular files can be read: a directory fails with
    /// [`Error::IsDir`], a symbolic link with [`Error::NotSupported`]. An
    /// implementation may cap the size of the file it materialises: a read
    /// past that cap fails with [`Error::NotSupported`]. The
    /// return value never exceeds `buf.len()`. Before the end of the file a
    /// non-empty `buf` is filled completely: `min(buf.len(), size - offset)`
    /// bytes, never `0`. An `offset` at or past the end of the file returns
    /// `Ok(0)`; the same holds for an empty `buf`.
    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error>;

    /// Target of a symbolic link; a file or directory fails with
    /// [`Error::NotSymlink`]. The target is never empty and its byte length
    /// equals [`Attr::size`].
    fn readlink(&self, node: NodeId) -> Result<String, Error>;

    /// Filesystem statistics for `statfs(2)`.
    fn statfs(&self) -> StatFs;

    /// Listing version of a directory, used by transports for readdir cookie
    /// verifiers.
    ///
    /// The default implementation returns `None` so existing `Vfs`
    /// implementations need not implement it; transports then fall back to a
    /// server-wide cookie verifier. When a directory's version is returned,
    /// it equals [`Attr::change`] derived from the same version and changes
    /// exactly when the directory's child set or a child's version changes.
    fn dir_version(&self, _dir: NodeId) -> Option<u64> {
        None
    }

    /// Pins the generation current right now for the whole duration of one
    /// multi-step client request (for example one NFS `COMPOUND` carrying
    /// several `LOOKUP` or `READDIR` operations).
    ///
    /// Every method on the returned [`Vfs`] reads that single generation: a
    /// concurrent generation swap never mixes two generations inside one
    /// listing, and handles issued from it stay resolvable. The default
    /// implementation returns `None`, which tells the caller to use the
    /// filesystem itself (correct for filesystems without live swaps): `None`
    /// means "call the receiver's own `Vfs` methods directly", so an already
    /// pinned view must override this method and return `Some` of a view on
    /// that same generation, never inherit the `None` default.
    fn generation_view(&self) -> Option<std::sync::Arc<dyn Vfs>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parent_returns_not_supported() {
        struct DefaultParentVfs;
        impl Vfs for DefaultParentVfs {
            fn root(&self) -> NodeId {
                ROOT
            }
            fn lookup(&self, _: NodeId, _: &str) -> Result<NodeId, Error> {
                Err(Error::NotFound)
            }
            fn getattr(&self, _: NodeId) -> Result<Attr, Error> {
                Err(Error::NotFound)
            }
            fn readdir(
                &self,
                _: NodeId,
                _: Option<&str>,
                _: usize,
            ) -> Result<Vec<DirEntry>, Error> {
                Err(Error::NotDir)
            }
            fn read(&self, _: NodeId, _: u64, _: &mut [u8]) -> Result<usize, Error> {
                Err(Error::IsDir)
            }
            fn readlink(&self, _: NodeId) -> Result<String, Error> {
                Err(Error::NotSymlink)
            }
            fn statfs(&self) -> StatFs {
                panic!("statfs not called")
            }
        }
        assert_eq!(DefaultParentVfs.parent(ROOT), Err(Error::NotSupported));
        assert_eq!(DefaultParentVfs.parent(42), Err(Error::NotSupported));
        assert_eq!(DefaultParentVfs.dir_version(ROOT), None);
    }

    #[test]
    fn root_is_zero_and_max_is_reserved() {
        assert_eq!(ROOT, 0);
        assert_ne!(ROOT, u64::MAX);
    }

    #[test]
    fn name_max_is_the_posix_limit() {
        assert_eq!(NAME_MAX, 255);
    }

    #[test]
    fn errors_render_their_kind() {
        assert_eq!(Error::NotFound.to_string(), "not found");
        assert_eq!(Error::NotDir.to_string(), "not a directory");
        assert_eq!(Error::IsDir.to_string(), "is a directory");
        assert_eq!(Error::NotSymlink.to_string(), "not a symbolic link");
        assert_eq!(Error::NameTooLong.to_string(), "name too long");
        assert_eq!(Error::ReadOnly.to_string(), "read-only filesystem");
        assert_eq!(Error::Stale.to_string(), "stale node");
        assert_eq!(Error::NotSupported.to_string(), "operation not supported");
        assert_eq!(Error::Io.to_string(), "I/O error");
    }

    #[test]
    fn error_implements_std_error() {
        fn assert_error<E: std::error::Error>() {}
        assert_error::<Error>();
    }

    #[test]
    fn timestamps_compare_by_value() {
        let a = Timestamp {
            secs: 1_700_000_000,
            nanos: 1,
        };
        assert_eq!(a, a);
        assert_ne!(
            a,
            Timestamp {
                secs: 1_700_000_000,
                nanos: 2
            }
        );
    }

    #[test]
    fn attributes_and_entries_compare_by_value() {
        let attr = Attr {
            kind: NodeKind::File,
            size: 3,
            mode: 0o100644,
            nlink: 1,
            uid: 501,
            gid: 20,
            mtime: Timestamp { secs: 0, nanos: 0 },
            change: 9,
        };
        let entry = DirEntry {
            name: "a".to_owned(),
            id: 1,
            attr,
        };
        assert_eq!(entry.clone(), entry);
        assert_ne!(NodeKind::File, NodeKind::Dir);
        assert_ne!(NodeKind::Dir, NodeKind::Symlink);
    }
}
