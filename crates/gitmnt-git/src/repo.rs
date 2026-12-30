//! Read access to a git repository: refs, commits, trees and blobs.

use std::path::Path;

use crate::{Error, ObjectId};

/// How many tag objects are followed before a chain is treated as broken.
///
/// A chain longer than this is either a cycle (which git forbids, but a crafted
/// repository can contain) or so unusual that skipping the ref is the right
/// answer for a filesystem listing.
const MAX_TAG_DEPTH: usize = 10;

/// The ref namespace an entry belongs to.
///
/// The three spaces mirror git's own refs layout, so branches and tags can never
/// collide in the filesystem namespace above.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum RefSpace {
    /// `refs/heads/` — local branches.
    Heads,
    /// `refs/tags/` — tags, lightweight and annotated alike.
    Tags,
    /// `refs/remotes/` — remote-tracking branches.
    Remotes,
}

impl RefSpace {
    /// The prefix of every ref in this space, e.g. `refs/heads/`.
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Heads => "refs/heads/",
            Self::Tags => "refs/tags/",
            Self::Remotes => "refs/remotes/",
        }
    }
}

/// A ref that points — directly or after peeling — at a commit.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RefEntry {
    /// The namespace the ref lives in.
    pub space: RefSpace,
    /// The name inside the namespace, as raw bytes: `main`, `fix/ui`, `origin/main`.
    ///
    /// A `/` in a name is meaningful: it makes nested directories in the
    /// namespace. A name is never empty, and no `/`-separated segment of it is
    /// empty or starts with a `.` (which also excludes `.` and `..`): a ref
    /// whose name would not be a usable path is skipped by
    /// [`Repository::refs`] instead of being listed here.
    pub name: Vec<u8>,
    /// The commit the ref peels to.
    pub commit: ObjectId,
}

/// A commit: its id, its tree and the time it was committed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Commit {
    /// Id of the commit object.
    pub id: ObjectId,
    /// Id of the root tree of the commit.
    pub tree: ObjectId,
    /// Committer time in seconds since the Unix epoch.
    pub time_secs: i64,
}

/// What a tree entry is, from its mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryKind {
    /// A regular file: mode `100644` or `100755`.
    File,
    /// A directory: mode `40000`.
    Dir,
    /// A symbolic link: mode `120000`.
    Symlink,
    /// A submodule: mode `160000`.
    Gitlink,
}

impl EntryKind {
    /// The canonical git mode of the entry, in octal.
    ///
    /// Git keeps only the file type and the executable bit, so the mode of a
    /// file is `0o100755` when it is executable and `0o100644` otherwise; the
    /// flag is ignored for directories, symlinks and gitlinks.
    ///
    /// The mode is git's own: it carries no permission bits. A filesystem layer
    /// that reports POSIX modes adds `0o444` to a file, `0o555` to a directory
    /// and so on.
    #[must_use]
    pub const fn canonical_mode(self, executable: bool) -> u32 {
        match self {
            Self::File if executable => 0o100_755,
            Self::File => 0o100_644,
            Self::Dir => 0o040_000,
            Self::Symlink => 0o120_000,
            Self::Gitlink => 0o160_000,
        }
    }
}

/// An entry of a git tree.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TreeEntry {
    /// The entry name as raw bytes, exactly as git stores it.
    pub name: Vec<u8>,
    /// Id of the object the entry points at.
    pub id: ObjectId,
    /// What the entry is.
    pub kind: EntryKind,
    /// The canonical git mode of the entry, in octal: [`EntryKind::canonical_mode`].
    pub mode: u32,
}

/// A blob loaded into memory.
///
/// A blob never changes, so one load serves every read: [`Blob::read_at`] slices
/// the bytes already in memory instead of going to the object database again.
/// The whole object is held, so [`Blob::len`] bytes of memory are in use for as
/// long as the value lives; a caller that cannot afford that for a huge file
/// checks the size with [`Repository::blob_size`] first.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Blob {
    data: Vec<u8>,
}

impl Blob {
    /// The length of the blob in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.data.len() as u64
    }

    /// Whether the blob is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The whole content.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.data
    }

    /// Copies at most `buf.len()` bytes of the blob, starting at `offset`, into
    /// `buf`.
    ///
    /// Returns the number of bytes copied: zero when `offset` is at or past the
    /// end of the blob, which is how a POSIX `read` signals end of file.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let Some(rest) = self.data.get(start..) else {
            return 0;
        };
        let count = rest.len().min(buf.len());
        buf[..count].copy_from_slice(&rest[..count]);
        count
    }
}

/// A git repository opened for reading.
///
/// A repository handle is `Send + Sync`, so the filesystem layer can read from
/// many threads at once: every operation builds a thread-local `gix` view of
/// the shared state.
pub struct Repository {
    inner: gix::ThreadSafeRepository,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository").finish_non_exhaustive()
    }
}

impl Repository {
    /// Opens the repository at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if `path` is not a git repository,
    /// [`Error::UnsupportedHash`] if the repository does not use SHA-1, and
    /// [`Error::Backend`] for other failures.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        if !looks_like_repository(path) {
            return Err(Error::NotFound);
        }
        let inner = gix::open(path).map_err(backend)?;
        if inner.object_hash() != gix::hash::Kind::Sha1 {
            return Err(Error::UnsupportedHash);
        }
        Ok(Self {
            inner: inner.into_sync(),
        })
    }

    /// Lists every branch, tag and remote-tracking branch that resolves to a
    /// commit.
    ///
    /// A ref that is symbolic (such as `refs/remotes/origin/HEAD`), that does
    /// not peel to a commit (a tag of a blob, a dangling ref in a partial clone)
    /// or that cannot be read at all is skipped: it has no commit to expose, and
    /// one unreadable ref must not fail the whole listing. A ref whose name
    /// cannot be a path component — see [`RefEntry::name`] — is skipped as well.
    /// The result is sorted by [`RefSpace`] and then by name bytes, which makes
    /// it deterministic.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Backend`] only when the ref store itself cannot be
    /// opened.
    pub fn refs(&self) -> Result<Vec<RefEntry>, Error> {
        let repo = self.inner.to_thread_local();
        let platform = repo.references().map_err(backend)?;
        let iter = platform.all().map_err(backend)?;
        let mut entries = Vec::new();
        for reference in iter {
            let Ok(reference) = reference else {
                continue;
            };
            let Some((space, name)) = split_ref_name(reference.name().as_bstr()) else {
                continue;
            };
            if !is_usable_ref_name(name) {
                continue;
            }
            let gix::refs::TargetRef::Object(id) = reference.target() else {
                continue;
            };
            let Ok(Some(commit)) = try_peel_to_commit(&repo, id) else {
                continue;
            };
            entries.push(RefEntry {
                space,
                name: name.to_vec(),
                commit,
            });
        }
        entries.sort_by(|left, right| {
            left.space
                .cmp(&right.space)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(entries)
    }

    /// Reads a commit: its tree and committer time.
    ///
    /// A tag object is not peeled: [`Error::NotACommit`] is returned for it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if there is no such object,
    /// [`Error::NotACommit`] if the object is not a commit and
    /// [`Error::MalformedCommit`] if its tree header or committer line cannot
    /// be parsed.
    pub fn commit(&self, id: ObjectId) -> Result<Commit, Error> {
        let repo = self.inner.to_thread_local();
        let object = find(&repo, id)?;
        let commit = object.try_into_commit().map_err(|_| Error::NotACommit)?;
        let tree = commit.tree_id().map_err(|_| Error::MalformedCommit)?;
        let committer = commit.committer().map_err(|_| Error::MalformedCommit)?;
        Ok(Commit {
            id,
            tree: ObjectId::from_bytes(tree.as_bytes())?,
            time_secs: committer
                .time()
                .map_err(|_| Error::MalformedCommit)?
                .seconds,
        })
    }

    /// Resolves a full hexadecimal commit id.
    ///
    /// Only full ids are accepted: an abbreviated id is ambiguous by nature and
    /// the filesystem namespace addresses commits by their full id. A tag object
    /// is not peeled.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedHash`] for a SHA-256 id,
    /// [`Error::InvalidObjectId`] when `hex` is not 40 lower-case hexadecimal
    /// digits, [`Error::NotFound`] when there is no such object,
    /// [`Error::NotACommit`] when the object is not a commit and
    /// [`Error::MalformedCommit`] when its tree header or committer line cannot
    /// be parsed.
    pub fn commit_by_hex(&self, hex: &str) -> Result<Commit, Error> {
        self.commit(ObjectId::from_hex(hex)?)
    }

    /// Resolves an abbreviated or full hexadecimal SHA-1 object id (7 to 40 hex
    /// digits, case-insensitive) to a commit, peeling annotated tags.
    ///
    /// The prefix must be unambiguous among all objects in the object database.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidObjectId`] when `prefix` is shorter than 7 or
    /// longer than 40 characters or contains non-hexadecimal characters,
    /// [`Error::NotFound`] when the prefix is unknown, ambiguous or resolves to
    /// a non-commit object, and [`Error::Backend`] on a storage failure.
    pub fn commit_by_prefix(&self, prefix: &str) -> Result<Commit, Error> {
        if !(7..=40).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::InvalidObjectId);
        }
        let repo = self.inner.to_thread_local();
        let spec = format!("{prefix}^{{commit}}");
        let id = repo
            .rev_parse_single(gix::bstr::BStr::new(spec.as_bytes()))
            .map_err(|_| Error::NotFound)?;
        let oid = ObjectId::from_hex(&id.to_string())?;
        self.commit(oid)
    }

    /// Lists the entries of a tree, in git's own order.
    ///
    /// Git orders directory entries as if their name ended with `/`, which is
    /// not bytewise order; callers that must be bytewise — the VFS `readdir`
    /// contract — sort the entries themselves.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if there is no such object,
    /// [`Error::NotATree`] if the object is not a tree and
    /// [`Error::MalformedTree`] if an entry has a mode no git tree may contain.
    pub fn tree(&self, id: ObjectId) -> Result<Vec<TreeEntry>, Error> {
        let repo = self.inner.to_thread_local();
        let object = find(&repo, id)?;
        let tree = object.try_into_tree().map_err(|_| Error::NotATree)?;
        let mut entries = Vec::new();
        for entry in tree.iter() {
            let entry = entry.map_err(backend)?;
            let mode = entry.mode();
            let (kind, executable) = match mode.value() & 0o170_000 {
                0o040_000 => (EntryKind::Dir, false),
                0o120_000 => (EntryKind::Symlink, false),
                0o160_000 => (EntryKind::Gitlink, false),
                0o100_000 => (EntryKind::File, mode.is_executable()),
                _ => return Err(Error::MalformedTree(format!("{:o}", mode.value()))),
            };
            entries.push(TreeEntry {
                name: entry.filename().to_vec(),
                id: ObjectId::from_bytes(entry.oid().as_bytes())?,
                kind,
                mode: kind.canonical_mode(executable),
            });
        }
        Ok(entries)
    }

    /// Loads a blob into memory.
    ///
    /// The blob is decompressed once; read its pieces with [`Blob::read_at`] so
    /// that paging a large file costs no further object-database lookups.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if there is no such object and
    /// [`Error::NotABlob`] if the object is not a blob.
    pub fn blob(&self, id: ObjectId) -> Result<Blob, Error> {
        let repo = self.inner.to_thread_local();
        let object = find(&repo, id)?;
        if object.kind != gix::object::Kind::Blob {
            return Err(Error::NotABlob);
        }
        // Detaching moves the decompressed bytes out of the object instead of
        // copying them, so a blob is loaded exactly once.
        Ok(Blob {
            data: object.detach().data,
        })
    }

    /// The size of a blob in bytes.
    ///
    /// The size comes from the object header, so the content does not have to
    /// be handed out to the caller; this is the cheap way to fill `st_size`
    /// before a file is ever opened. The object database may still have to
    /// inflate a delta to reach the header.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if there is no such object and
    /// [`Error::NotABlob`] if the object is not a blob.
    pub fn blob_size(&self, id: ObjectId) -> Result<u64, Error> {
        let repo = self.inner.to_thread_local();
        let header = repo
            .try_find_header(gix_id(id)?)
            .map_err(backend)?
            .ok_or(Error::NotFound)?;
        if header.kind() != gix::object::Kind::Blob {
            return Err(Error::NotABlob);
        }
        Ok(header.size())
    }
}

fn find(repo: &gix::Repository, id: ObjectId) -> Result<gix::Object<'_>, Error> {
    // `Repository::open` rejects non-SHA-1 repositories and `ObjectId` always
    // holds 20 bytes, so this conversion cannot panic.
    let object = repo.try_find_object(gix_id(id)?).map_err(backend)?;
    object.ok_or(Error::NotFound)
}

fn gix_id(id: ObjectId) -> Result<gix::ObjectId, Error> {
    gix::ObjectId::try_from(id.as_bytes()).map_err(|_| Error::InvalidObjectId)
}

/// Peels `id` to a commit, or reports `None` when it is not a commit and does
/// not peel to one.
///
/// Tag chains are followed by hand: `gix`'s own peeling treats a tag of a blob
/// or a tree as an error, while for a filesystem listing such a ref simply has
/// no commit to expose.
fn try_peel_to_commit(repo: &gix::Repository, id: &gix::oid) -> Result<Option<ObjectId>, Error> {
    let mut current = id.to_owned();
    // One more step than the depth bound: the last iteration inspects the object
    // the chain ends in, which has to be the commit itself.
    for _ in 0..=MAX_TAG_DEPTH {
        let Some(object) = repo.try_find_object(&*current).map_err(backend)? else {
            return Ok(None);
        };
        match object.kind {
            gix::object::Kind::Commit => {
                return Ok(Some(ObjectId::from_bytes(current.as_bytes())?));
            }
            gix::object::Kind::Tag => {
                let tag = object.try_into_tag().map_err(backend)?;
                current = tag.target_id().map_err(backend)?.detach();
            }
            gix::object::Kind::Blob | gix::object::Kind::Tree => return Ok(None),
        }
    }
    Ok(None)
}

/// A cheap check that `path` names a git repository, so that a missing or
/// unrelated directory is reported as [`Error::NotFound`] rather than as an
/// opaque backend failure.
///
/// A directory whose layout looks like a repository but which git cannot open —
/// a corrupt or incomplete one — is reported as [`Error::Backend`] by `open`.
fn looks_like_repository(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    // A non-bare repository has `.git` — a directory, or a file for worktrees
    // and submodules; a bare one has HEAD and objects at the top level.
    path.join(".git").exists() || (path.join("HEAD").is_file() && path.join("objects").is_dir())
}

fn split_ref_name(full: &gix::bstr::BStr) -> Option<(RefSpace, &gix::bstr::BStr)> {
    let spaces = [RefSpace::Heads, RefSpace::Tags, RefSpace::Remotes];
    spaces.into_iter().find_map(|space| {
        let name = full.strip_prefix(space.prefix().as_bytes())?;
        (!name.is_empty()).then(|| (space, gix::bstr::BStr::new(name)))
    })
}

/// Whether a ref name can be exposed as a path in the filesystem namespace.
///
/// Git forbids most of these shapes in a well-formed repository; the check
/// exists because `packed-refs` is a text file that a crafted repository can
/// fill with anything, and a name is used as a path by the layers above.
fn is_usable_ref_name(name: &gix::bstr::BStr) -> bool {
    const MAX_SEGMENT: usize = 255;
    let bytes: &[u8] = name.as_ref();
    !bytes.is_empty()
        && bytes.split(|byte| *byte == b'/').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with(b".")
                && segment.len() <= MAX_SEGMENT
                && !segment.contains(&0)
        })
}

fn backend(err: impl std::fmt::Display) -> Error {
    Error::Backend(err.to_string())
}
