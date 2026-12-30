//! The read-only snapshot: git refs exposed as a filesystem tree.
//!
//! A [`Snapshot`] pins every ref of a repository at open time and exposes the
//! repository under the namespace described in `docs/architecture.md` §8:
//!
//! ```text
//! /heads/<branch>/…    branches; a '/' in a branch name makes nested directories
//! /tags/<tag>/…
//! /remotes/<remote>/…
//! /rev/<sha>/…         any commit; the directory does not list but does resolve
//! ```
//!
//! The tree of every ref is built once, at open time; the tree of an arbitrary
//! commit is built the first time `/rev/<sha>` is looked up. Nothing ever
//! changes afterwards, so the content of a node is immutable — which is what
//! lets the higher layers cache without invalidation.
//!
//! A node identifier is a hash of the path of the node within the snapshot with
//! collision probing, so the same path yields the same identifier in every
//! process, and two files with identical content still get different
//! identifiers.
//!
//! Both traversals — a git tree and the synthetic namespace — are iterative:
//! a hostile repository can nest directories deeper than any stack allows, so
//! no recursion depth depends on repository content. Git trees are bounded by
//! the longest path a node may have instead.

use std::collections::{BTreeMap, Bound, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use gitmnt_git::{Blob, Commit, EntryKind, ObjectId, RefEntry, RefSpace, Repository, TreeEntry};

use crate::{Attr, DirEntry, Error, NAME_MAX, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs};

/// POSIX mode of a directory: `rwxr-xr-x`.
const DIR_MODE: u32 = 0o040_755;
/// POSIX mode of a regular file: `rw-r--r--`.
const FILE_MODE: u32 = 0o100_644;
/// POSIX mode of an executable file: `rwxr-xr-x`.
const EXEC_MODE: u32 = 0o100_755;
/// POSIX mode of a symbolic link: `rwxrwxrwx`.
const SYMLINK_MODE: u32 = 0o120_777;
/// Reported size of a directory; POSIX leaves it arbitrary.
const DIR_SIZE: u64 = 4096;
/// Reported `statfs(2)` block size; never zero.
const BLOCK_SIZE: u32 = 4096;
/// Reported capacity of the filesystem in bytes; advisory.
const REPORTED_CAPACITY: u64 = 1 << 40;
/// Longest path of a node built from a git tree, in bytes.
///
/// A tree nested deeper is not descended into; the bound is what keeps a
/// hostile repository from making the builder walk a path no lookup could ever
/// spell out.
const MAX_PATH_BYTES: usize = 1024;
/// Bytes of blob content the snapshot keeps in memory between reads.
const BLOB_CACHE_BYTES: usize = 64 << 20;
/// Largest blob a read materialises, in bytes.
///
/// A git blob is decompressed as a whole before a single byte of it can be
/// served, so the content of one file is the peak memory a read may cost. A
/// larger file is refused with [`Error::NotSupported`] rather than risking an
/// allocation of its size.
const MAX_BLOB_BYTES: u64 = 64 << 20;
/// What a cached blob costs beyond its payload: the map entry, the `Arc` and the
/// least-recently-used queue slot.
const BLOB_ENTRY_OVERHEAD: usize = 96;
/// Most blobs the cache keeps, whatever their size: bounds the overhead that
/// many small blobs would add to the payload bound.
const BLOB_CACHE_ENTRIES: usize = 1 << 16;
/// How many hash domains a `/rev` subtree may try before giving up on a
/// collision with the node table.
const REV_DOMAIN_ATTEMPTS: u64 = 8;
/// Name git reserves for its own directory; never exposed inside the mount.
const GIT_DIR_NAME: &str = ".git";
/// Offset basis of the 64-bit FNV-1a hash.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// Prime of the 64-bit FNV-1a hash.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A directory of the synthetic namespace, as opposed to a git tree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ns {
    /// The root: `heads`, `tags`, `remotes` and `rev`.
    Root,
    /// One of the three ref namespaces.
    Space(RefSpace),
    /// An intermediate directory created by a `/` in a ref name.
    Bucket,
    /// `/rev`, which resolves commit ids but lists nothing.
    Rev,
}

/// A directory node: its children and, for the synthetic namespace, its kind.
struct Dir {
    children: BTreeMap<String, NodeId>,
    ns: Option<Ns>,
}

/// What a node is, beyond its attributes.
enum Body {
    /// A directory.
    Dir(Dir),
    /// A regular file backed by a blob.
    File(ObjectId),
    /// A symbolic link backed by a blob holding the target.
    Symlink(ObjectId),
}

/// One node of the snapshot.
struct Node {
    attr: Attr,
    body: Body,
}

/// The mutable state of a snapshot: the node table and the resolved `/rev`
/// roots. Entries are added, never changed or removed.
struct State {
    nodes: HashMap<NodeId, Node>,
    /// Parent directory of every node except `ROOT`.
    parents: HashMap<NodeId, NodeId>,
    /// Commit id → node of the root directory of its tree, for `/rev/<sha>`.
    rev_roots: HashMap<ObjectId, NodeId>,
    /// Every identifier handed out so far, including the ones of nodes that
    /// are still being built: a probe must not reuse an identifier before the
    /// node it belongs to lands in `nodes`.
    reserved: HashSet<NodeId>,
}

/// Loaded blobs, bounded in content bytes and in entry count.
///
/// Lookups are constant time: the payload lives in a map and the order queue
/// holds `(stamp, oid)` pairs, where a stamp is the value of the monotonic
/// counter at the last access. A queue entry whose stamp is not the stamp of
/// the map entry is stale and skipped on eviction, which is how a hit moves an
/// entry to the recent end without touching its neighbours.
struct BlobCache {
    blobs: HashMap<ObjectId, CachedBlob>,
    /// Least recently used first; may hold stale entries.
    order: VecDeque<(u64, ObjectId)>,
    stamp: u64,
    bytes: usize,
}

/// One cached blob and what it costs.
struct CachedBlob {
    blob: Arc<Blob>,
    stamp: u64,
    charge: usize,
}

impl BlobCache {
    /// An empty cache.
    fn new() -> Self {
        Self {
            blobs: HashMap::new(),
            order: VecDeque::new(),
            stamp: 0,
            bytes: 0,
        }
    }

    /// The cached blob of `oid`, marked as the most recently used one.
    fn get(&mut self, oid: ObjectId) -> Option<Arc<Blob>> {
        let stamp = self.next_stamp();
        let entry = self.blobs.get_mut(&oid)?;
        entry.stamp = stamp;
        let blob = Arc::clone(&entry.blob);
        self.order.push_back((stamp, oid));
        self.compact();
        Some(blob)
    }

    /// Remembers `blob` as the content of `oid` and returns the blob that is in
    /// the cache afterwards: the cached one when another thread was first, so a
    /// race never leaves a duplicate entry behind.
    fn put(&mut self, oid: ObjectId, blob: Arc<Blob>) -> Arc<Blob> {
        if let Some(existing) = self.get(oid) {
            return existing;
        }
        let payload = usize::try_from(blob.len()).unwrap_or(usize::MAX);
        let charge = payload.saturating_add(BLOB_ENTRY_OVERHEAD);
        // A blob that alone fills the budget is served without being cached:
        // caching it would evict everything and still not fit, and a miss on
        // it costs exactly the same read as a hit that had to be re-read.
        if charge > BLOB_CACHE_BYTES {
            return blob;
        }
        while self.bytes.saturating_add(charge) > BLOB_CACHE_BYTES
            || self.blobs.len() >= BLOB_CACHE_ENTRIES
        {
            if !self.evict_one() {
                break;
            }
        }
        if self.bytes.saturating_add(charge) > BLOB_CACHE_BYTES {
            return blob;
        }
        let stamp = self.next_stamp();
        self.order.push_back((stamp, oid));
        self.bytes = self.bytes.saturating_add(charge);
        self.blobs.insert(
            oid,
            CachedBlob {
                blob: Arc::clone(&blob),
                stamp,
                charge,
            },
        );
        blob
    }

    /// The next value of the access counter.
    fn next_stamp(&mut self) -> u64 {
        self.stamp = self.stamp.wrapping_add(1);
        self.stamp
    }

    /// Drops the least recently used blob that is still live, if any.
    fn evict_one(&mut self) -> bool {
        while let Some((stamp, oid)) = self.order.pop_front() {
            let live = self
                .blobs
                .get(&oid)
                .is_some_and(|entry| entry.stamp == stamp);
            if !live {
                continue;
            }
            if let Some(entry) = self.blobs.remove(&oid) {
                self.bytes = self.bytes.saturating_sub(entry.charge);
            }
            return true;
        }
        false
    }

    /// Rebuilds the order queue once it carries too many stale entries.
    fn compact(&mut self) {
        if self.order.len() <= self.blobs.len().saturating_mul(4).saturating_add(1024) {
            return;
        }
        let mut live: Vec<(u64, ObjectId)> = self
            .blobs
            .iter()
            .map(|(oid, entry)| (entry.stamp, *oid))
            .collect();
        live.sort_unstable_by_key(|(stamp, _)| *stamp);
        self.order = live.into();
    }
}

/// A read-only snapshot of a git repository, exposed as a [`Vfs`].
///
/// Opening a snapshot reads the ref list and the trees of every ref; blobs are
/// read on demand. The snapshot is immutable, so a snapshot handle is `Send +
/// Sync` and reads run in parallel.
pub struct Snapshot {
    repo: Repository,
    epoch: u64,
    uid: u32,
    gid: u32,
    state: RwLock<State>,
    blobs: Mutex<BlobCache>,
    /// Serialises `/rev` subtree builds: one thread builds a commit, the rest
    /// wait here and then find the subtree it installed.
    rev: Mutex<()>,
}

impl Snapshot {
    /// Opens the repository at `path` and pins its refs.
    ///
    /// A ref that cannot be represented is skipped rather than failing the
    /// whole open: names that are not UTF-8, names with a path component that
    /// is not a usable path component, refs whose commit cannot be resolved,
    /// refs whose path is taken by another ref's tree (a ref name that is a
    /// prefix of another: the first in byte order wins), and refs whose path
    /// is longer than the limit a node may have. A pinned tree that cannot be
    /// read is not a per-ref problem and does fail the open.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotFound`] when `path` does not exist, with
    /// [`Error::NotSupported`] when the repository hashes objects with anything
    /// but SHA-1, and with [`Error::Io`] when the path is not a readable git
    /// repository or a tree of a pinned ref cannot be read.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        match std::fs::metadata(path) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::NotFound),
            Err(_) => return Err(Error::Io),
        }
        let repo = Repository::open(path).map_err(open_error)?;
        let refs = repo.refs().map_err(git_error)?;
        let (uid, gid) = owner_ids(path);
        let epoch = epoch_of(&refs);

        // Every ref commit is read once, for its time and its tree: the same
        // commit is often pointed at by several refs.
        let mut commits: HashMap<ObjectId, Commit> = HashMap::new();
        for entry in &refs {
            if commits.contains_key(&entry.commit) {
                continue;
            }
            if let Ok(commit) = repo.commit(entry.commit) {
                commits.insert(entry.commit, commit);
            }
        }
        let mtime = snapshot_time(&commits);

        let mut nodes = HashMap::new();
        let mut reserved = HashSet::new();
        let mut sizes = HashMap::new();
        {
            let mut builder = Builder {
                repo: &repo,
                nodes: &mut nodes,
                reserved: &mut reserved,
                sizes: &mut sizes,
                uid,
                gid,
                domain: 0,
            };
            builder.build_namespace(&refs, &commits, mtime)?;
            builder.finalize_namespace();
        }

        let parents = build_parent_map(&nodes);
        Ok(Self {
            repo,
            epoch,
            uid,
            gid,
            state: RwLock::new(State {
                nodes,
                parents,
                rev_roots: HashMap::new(),
                reserved,
            }),
            blobs: Mutex::new(BlobCache::new()),
            rev: Mutex::new(()),
        })
    }

    /// Opens the repository at `path` and exposes the tree of `commit` directly
    /// as the root directory of the snapshot.
    ///
    /// Unlike [`Snapshot::open`], no `/heads`, `/tags`, `/remotes` or `/rev`
    /// namespace directories are created: the root directory *is* the root
    /// tree of `commit` (`.git` entries, gitlinks and unrepresentable names
    /// are omitted just like in trees under refs). `commit` must be a commit
    /// object id (annotated tags must be peeled to their commit by the caller).
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotFound`] when `path` does not exist or `commit` is
    /// not a commit in the repository, with [`Error::NotSupported`] when the
    /// repository hashes objects with anything but SHA-1, and with
    /// [`Error::Io`] when `path` is not a readable git repository or the tree
    /// of `commit` cannot be read.
    pub fn open_rev(path: impl AsRef<Path>, commit: ObjectId) -> Result<Self, Error> {
        let path = path.as_ref();
        match std::fs::metadata(path) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Error::NotFound),
            Err(_) => return Err(Error::Io),
        }
        let repo = Repository::open(path).map_err(open_error)?;
        let commit = repo.commit(commit).map_err(|err| match err {
            gitmnt_git::Error::NotFound | gitmnt_git::Error::NotACommit => Error::NotFound,
            other => open_error(other),
        })?;
        let (uid, gid) = owner_ids(path);
        let mtime = Timestamp {
            secs: commit.time_secs,
            nanos: 0,
        };

        let mut nodes = HashMap::new();
        let mut reserved = HashSet::new();
        let mut sizes = HashMap::new();
        {
            let mut builder = Builder {
                repo: &repo,
                nodes: &mut nodes,
                reserved: &mut reserved,
                sizes: &mut sizes,
                uid,
                gid,
                domain: 0,
            };
            builder.build_tree_at(ROOT, commit.tree, "", mtime)?;
        }

        let parents = build_parent_map(&nodes);
        Ok(Self {
            repo,
            epoch: oid_change(&commit.id),
            uid,
            gid,
            state: RwLock::new(State {
                nodes,
                parents,
                rev_roots: HashMap::new(),
                reserved,
            }),
            blobs: Mutex::new(BlobCache::new()),
            rev: Mutex::new(()),
        })
    }

    /// Identifier of this snapshot: a hash of the pinned refs.
    ///
    /// Two snapshots of the same refs share the epoch; a ref that moves, appears
    /// or disappears changes it. Transports use it to tell handles of one
    /// snapshot from handles of another.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    fn lock_read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The content of the blob `oid`, served from the cache when it is there.
    ///
    /// `size` is the length of the blob as the node table knows it: a blob larger
    /// than [`MAX_BLOB_BYTES`] is refused before anything is allocated for it.
    /// The cache lock is never held across the read of the object database.
    fn blob(&self, oid: ObjectId, size: u64) -> Result<Arc<Blob>, Error> {
        if size > MAX_BLOB_BYTES {
            return Err(Error::NotSupported);
        }
        let cached = self
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(oid);
        if let Some(blob) = cached {
            return Ok(blob);
        }
        let blob = Arc::new(self.repo.blob(oid).map_err(git_error)?);
        Ok(self
            .blobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(oid, blob))
    }

    /// Resolves the name of a commit under `/rev`.
    ///
    /// The name must be a full lower-case hexadecimal SHA-1 commit id; anything
    /// else is [`Error::NotFound`], including a well-formed id of an object that
    /// is not a commit. A 64-digit SHA-256 id is [`Error::NotSupported`]: this
    /// snapshot reads SHA-1 repositories only. The subtree of the commit is built
    /// on first use, by one
    /// thread at a time; a build whose node identifiers collide with the node
    /// table is retried in another hash domain.
    fn resolve_rev(&self, name: &str) -> Result<NodeId, Error> {
        let oid = ObjectId::from_hex(name).map_err(rev_error)?;
        if let Some(id) = self.lock_read().rev_roots.get(&oid) {
            return Ok(*id);
        }
        let _build = self.rev.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = self.lock_read().rev_roots.get(&oid) {
            return Ok(*id);
        }
        let commit = self.repo.commit(oid).map_err(rev_error)?;
        let mtime = Timestamp {
            secs: commit.time_secs,
            nanos: 0,
        };
        let path = format!("/rev/{name}");

        let mut domain: u64 = 1;
        loop {
            // The subtree is built on the side under shared locks only: readers
            // run in parallel and the exclusive lock is held just long enough to
            // merge the finished nodes in.
            let mut nodes = HashMap::new();
            let mut reserved = HashSet::new();
            let mut sizes = HashMap::new();
            let id = {
                let mut builder = Builder {
                    repo: &self.repo,
                    nodes: &mut nodes,
                    reserved: &mut reserved,
                    sizes: &mut sizes,
                    uid: self.uid,
                    gid: self.gid,
                    domain,
                };
                builder.build_tree(commit.tree, &path, mtime)?
            };

            let mut state = self.lock_write();
            if let Some(existing) = state.rev_roots.get(&oid) {
                return Ok(*existing);
            }
            let collides = reserved
                .iter()
                .any(|candidate| state.nodes.contains_key(candidate));
            if collides {
                drop(state);
                if domain >= REV_DOMAIN_ATTEMPTS {
                    return Err(Error::Io);
                }
                domain = domain.saturating_add(1);
                continue;
            }
            let rev_ns_parent = state.nodes.iter().find_map(|(nid, n)| match &n.body {
                Body::Dir(d) if d.ns == Some(Ns::Rev) => Some(*nid),
                _ => None,
            });
            let new_parents = build_parent_map(&nodes);
            state.reserved.extend(reserved);
            state.nodes.extend(nodes);
            if let Some(rp) = rev_ns_parent {
                state.parents.insert(id, rp);
            }
            state.parents.extend(new_parents);
            state.rev_roots.insert(oid, id);
            return Ok(id);
        }
    }
}

impl Vfs for Snapshot {
    fn root(&self) -> NodeId {
        ROOT
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        let is_rev = {
            let state = self.lock_read();
            let node = state.nodes.get(&dir).ok_or(Error::Stale)?;
            let Body::Dir(node_dir) = &node.body else {
                return Err(Error::NotDir);
            };
            check_name(name)?;
            if let Some(id) = node_dir.children.get(name) {
                return Ok(*id);
            }
            node_dir.ns == Some(Ns::Rev)
        };
        if is_rev {
            return self.resolve_rev(name);
        }
        Err(Error::NotFound)
    }

    fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
        let state = self.lock_read();
        if !state.nodes.contains_key(&node) {
            return Err(Error::Stale);
        }
        state.parents.get(&node).copied().ok_or(Error::NotFound)
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        self.lock_read()
            .nodes
            .get(&node)
            .map(|node| node.attr)
            .ok_or(Error::Stale)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let state = self.lock_read();
        let node = state.nodes.get(&dir).ok_or(Error::Stale)?;
        let Body::Dir(node_dir) = &node.body else {
            return Err(Error::NotDir);
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bounds: (Bound<&str>, Bound<&str>) = match after {
            Some(after) => (Bound::Excluded(after), Bound::Unbounded),
            None => (Bound::Unbounded, Bound::Unbounded),
        };
        let children = node_dir.children.range::<str, _>(bounds);
        let mut entries = Vec::new();
        for (name, id) in children.take(limit) {
            let entry = state.nodes.get(id).ok_or(Error::Io)?;
            entries.push(DirEntry {
                name: name.clone(),
                id: *id,
                attr: entry.attr,
            });
        }
        Ok(entries)
    }

    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let (oid, size) = {
            let state = self.lock_read();
            let node = state.nodes.get(&node).ok_or(Error::Stale)?;
            match &node.body {
                Body::File(oid) => (*oid, node.attr.size),
                Body::Dir(_) => return Err(Error::IsDir),
                Body::Symlink(_) => return Err(Error::NotSupported),
            }
        };
        if buf.is_empty() {
            return Ok(0);
        }
        let blob = self.blob(oid, size)?;
        Ok(blob.read_at(offset, buf))
    }

    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        let (oid, size) = {
            let state = self.lock_read();
            let node = state.nodes.get(&node).ok_or(Error::Stale)?;
            match &node.body {
                Body::Symlink(oid) => (*oid, node.attr.size),
                _ => return Err(Error::NotSymlink),
            }
        };
        let blob = self.blob(oid, size)?;
        std::str::from_utf8(blob.as_slice())
            .map(str::to_owned)
            .map_err(|_| Error::Io)
    }

    fn statfs(&self) -> StatFs {
        let files = self.lock_read().nodes.len() as u64;
        StatFs {
            block_size: BLOCK_SIZE,
            total_bytes: REPORTED_CAPACITY,
            free_bytes: REPORTED_CAPACITY,
            total_files: files,
            // A read-only snapshot never allocates a node, so nothing is free.
            free_files: 0,
            name_max: NAME_MAX as u32,
            fsid: self.epoch,
        }
    }
}

/// Builds the node table of a snapshot.
struct Builder<'a> {
    repo: &'a Repository,
    nodes: &'a mut HashMap<NodeId, Node>,
    reserved: &'a mut HashSet<NodeId>,
    /// Size of every blob read so far, keyed by object id: a blob that many
    /// refs share is measured once, not once per ref.
    sizes: &'a mut HashMap<ObjectId, u64>,
    uid: u32,
    gid: u32,
    /// Mixed into every identifier the builder hands out, so a subtree built
    /// on the side can be moved into another hash domain when its identifiers
    /// collide with the node table.
    domain: u64,
}

impl Builder<'_> {
    /// Creates the root, the three ref namespaces and `/rev`, then adds every
    /// ref of `refs` with the tree of the commit it peels to.
    fn build_namespace(
        &mut self,
        refs: &[RefEntry],
        commits: &HashMap<ObjectId, Commit>,
        mtime: Timestamp,
    ) -> Result<(), Error> {
        let root = Dir {
            children: BTreeMap::new(),
            ns: Some(Ns::Root),
        };
        self.nodes.insert(
            ROOT,
            Node {
                attr: self.ns_attr(mtime, 0),
                body: Body::Dir(root),
            },
        );

        let mut spaces = [0u64; 4];
        for (slot, name, ns) in [
            (0, "heads", Ns::Space(RefSpace::Heads)),
            (1, "tags", Ns::Space(RefSpace::Tags)),
            (2, "remotes", Ns::Space(RefSpace::Remotes)),
            (3, "rev", Ns::Rev),
        ] {
            let id = self.alloc(&format!("/{name}"));
            let dir = Dir {
                children: BTreeMap::new(),
                ns: Some(ns),
            };
            self.nodes.insert(
                id,
                Node {
                    attr: self.ns_attr(mtime, 0),
                    body: Body::Dir(dir),
                },
            );
            self.insert_child(ROOT, name, id);
            spaces[slot] = id;
        }

        for entry in refs {
            let (space_id, space_name) = match entry.space {
                RefSpace::Heads => (spaces[0], "heads"),
                RefSpace::Tags => (spaces[1], "tags"),
                RefSpace::Remotes => (spaces[2], "remotes"),
            };
            let Ok(name) = std::str::from_utf8(&entry.name) else {
                continue;
            };
            let segments: Vec<&str> = name.split('/').collect();
            if segments.is_empty() || !segments.iter().all(|s| is_usable_name(s)) {
                continue;
            }
            let Some(commit) = commits.get(&entry.commit) else {
                continue;
            };
            let ref_mtime = Timestamp {
                secs: commit.time_secs,
                nanos: 0,
            };
            let mut dir = space_id;
            let mut path = format!("/{space_name}");
            let mut grafted = true;
            for segment in &segments[..segments.len() - 1] {
                path.push('/');
                path.push_str(segment);
                if path.len() > MAX_PATH_BYTES {
                    grafted = false;
                    break;
                }
                match self.bucket(dir, segment, &path, mtime) {
                    Some(next) => dir = next,
                    None => {
                        grafted = false;
                        break;
                    }
                }
            }
            if !grafted {
                continue;
            }
            let leaf = segments[segments.len() - 1];
            path.push('/');
            path.push_str(leaf);
            if path.len() > MAX_PATH_BYTES || self.child_of(dir, leaf).is_some() {
                continue;
            }
            let tree = self.build_tree(commit.tree, &path, ref_mtime)?;
            self.insert_child(dir, leaf, tree);
        }
        Ok(())
    }

    /// Returns the intermediate namespace directory `name` below `parent`,
    /// creating it when there is none yet.
    ///
    /// `None` means the name is already taken by something other than an
    /// intermediate directory — the tree of a ref whose name is a prefix of
    /// this one, for instance `heads/a` when `heads/a/b` is being placed. The
    /// ref is skipped rather than grafting its tree into another ref's tree;
    /// refs arrive in byte order, so the shorter name, or the first one with
    /// the same name, wins.
    fn bucket(
        &mut self,
        parent: NodeId,
        name: &str,
        path: &str,
        mtime: Timestamp,
    ) -> Option<NodeId> {
        if let Some(id) = self.child_of(parent, name) {
            let is_bucket = matches!(
                self.nodes.get(&id).map(|node| &node.body),
                Some(Body::Dir(dir)) if dir.ns == Some(Ns::Bucket)
            );
            return is_bucket.then_some(id);
        }
        let id = self.alloc(path);
        let dir = Dir {
            children: BTreeMap::new(),
            ns: Some(Ns::Bucket),
        };
        self.nodes.insert(
            id,
            Node {
                attr: self.ns_attr(mtime, 0),
                body: Body::Dir(dir),
            },
        );
        self.insert_child(parent, name, id);
        Some(id)
    }

    /// Builds the nodes of the git tree `oid` at `path`, without recursing.
    ///
    /// Entries that cannot be represented by the contract are skipped: names
    /// that are not valid UTF-8 or not usable path components, `.git` (the
    /// mount does not pretend to be a working copy), submodules (gitlinks),
    /// symlinks whose target is empty or not valid UTF-8, and entries whose
    /// path would exceed [`MAX_PATH_BYTES`]. The first of two entries with the
    /// same name wins.
    fn build_tree(
        &mut self,
        root_oid: ObjectId,
        root_path: &str,
        mtime: Timestamp,
    ) -> Result<NodeId, Error> {
        let root_id = self.alloc(root_path);
        self.build_tree_at(root_id, root_oid, root_path, mtime)
    }

    fn build_tree_at(
        &mut self,
        root_id: NodeId,
        root_oid: ObjectId,
        root_path: &str,
        mtime: Timestamp,
    ) -> Result<NodeId, Error> {
        /// One directory of a git tree whose entries are being turned into
        /// nodes; the frames of the directories still being built form a stack.
        struct Frame {
            id: NodeId,
            oid: ObjectId,
            path: String,
            name: String,
            entries: Vec<TreeEntry>,
            next: usize,
            children: BTreeMap<String, NodeId>,
            subdirs: u32,
        }
        let root_entries = self.repo.tree(root_oid).map_err(git_error)?;
        let mut stack = vec![Frame {
            id: root_id,
            oid: root_oid,
            path: root_path.to_owned(),
            name: String::new(),
            entries: root_entries,
            next: 0,
            children: BTreeMap::new(),
            subdirs: 0,
        }];

        while let Some(mut frame) = stack.pop() {
            if let Some(entry) = frame.entries.get(frame.next).cloned() {
                frame.next += 1;
                let Some(name) = entry_name(&entry, &frame.children) else {
                    stack.push(frame);
                    continue;
                };
                let child_path = format!("{}/{name}", frame.path);
                if child_path.len() > MAX_PATH_BYTES {
                    stack.push(frame);
                    continue;
                }
                match entry.kind {
                    EntryKind::Gitlink => {}
                    EntryKind::Dir => {
                        let id = self.alloc(&child_path);
                        let entries = self.repo.tree(entry.id).map_err(git_error)?;
                        stack.push(frame);
                        stack.push(Frame {
                            id,
                            oid: entry.id,
                            path: child_path,
                            name: name.to_owned(),
                            entries,
                            next: 0,
                            children: BTreeMap::new(),
                            subdirs: 0,
                        });
                        continue;
                    }
                    EntryKind::File => {
                        let size = self.blob_size(entry.id)?;
                        let mode = if entry.mode == EXEC_MODE {
                            EXEC_MODE
                        } else {
                            FILE_MODE
                        };
                        let id = self.alloc(&child_path);
                        let attr = Attr {
                            kind: NodeKind::File,
                            size,
                            mode,
                            nlink: 1,
                            uid: self.uid,
                            gid: self.gid,
                            mtime,
                            change: oid_change(&entry.id),
                        };
                        self.nodes.insert(
                            id,
                            Node {
                                attr,
                                body: Body::File(entry.id),
                            },
                        );
                        frame.children.insert(name.to_owned(), id);
                    }
                    EntryKind::Symlink => {
                        let size = self.blob_size(entry.id)?;
                        if size > MAX_BLOB_BYTES {
                            stack.push(frame);
                            continue;
                        }
                        let target = self.repo.blob(entry.id).map_err(git_error)?;
                        let usable = std::str::from_utf8(target.as_slice())
                            .is_ok_and(|target| !target.is_empty());
                        if usable {
                            let id = self.alloc(&child_path);
                            let attr = Attr {
                                kind: NodeKind::Symlink,
                                size: target.len(),
                                mode: SYMLINK_MODE,
                                nlink: 1,
                                uid: self.uid,
                                gid: self.gid,
                                mtime,
                                change: oid_change(&entry.id),
                            };
                            self.nodes.insert(
                                id,
                                Node {
                                    attr,
                                    body: Body::Symlink(entry.id),
                                },
                            );
                            frame.children.insert(name.to_owned(), id);
                        }
                    }
                }
                stack.push(frame);
                continue;
            }

            // Every entry of the directory is placed: emit it and link it into
            // its parent, if it has one.
            let attr = Attr {
                kind: NodeKind::Dir,
                size: DIR_SIZE,
                mode: DIR_MODE,
                nlink: 2u32.saturating_add(frame.subdirs),
                uid: self.uid,
                gid: self.gid,
                mtime,
                change: oid_change(&frame.oid),
            };
            self.nodes.insert(
                frame.id,
                Node {
                    attr,
                    body: Body::Dir(Dir {
                        children: frame.children,
                        ns: None,
                    }),
                },
            );
            match stack.last_mut() {
                Some(parent) => {
                    parent.children.insert(frame.name, frame.id);
                    parent.subdirs = parent.subdirs.saturating_add(1);
                }
                None => return Ok(frame.id),
            }
        }
        Ok(root_id)
    }

    /// Recomputes the `change` and `nlink` attributes of every namespace
    /// directory below [`ROOT`] from the children it ended up with, without
    /// recursing.
    ///
    /// Git tree directories keep the values derived from their tree oid; only
    /// the synthetic namespace needs this, because its children are added over
    /// the whole build.
    fn finalize_namespace(&mut self) {
        let mut stack: Vec<(NodeId, bool)> = vec![(ROOT, false)];
        while let Some((id, finished)) = stack.pop() {
            let Some(Body::Dir(dir)) = self.nodes.get(&id).map(|node| &node.body) else {
                continue;
            };
            if dir.ns.is_none() {
                continue;
            }
            let children: Vec<(String, NodeId)> = dir
                .children
                .iter()
                .map(|(name, child)| (name.clone(), *child))
                .collect();
            if !finished {
                stack.push((id, true));
                for (_, child) in &children {
                    let is_namespace = matches!(
                        self.nodes.get(child).map(|node| &node.body),
                        Some(Body::Dir(dir)) if dir.ns.is_some()
                    );
                    if is_namespace {
                        stack.push((*child, false));
                    }
                }
                continue;
            }
            let mut change = FNV_OFFSET;
            let mut subdirs: u32 = 0;
            for (name, child) in &children {
                let node = self.nodes.get(child);
                let child_change = node.map_or(0, |node| node.attr.change);
                if node.is_some_and(|node| matches!(node.body, Body::Dir(_))) {
                    subdirs = subdirs.saturating_add(1);
                }
                change = mix(change, name.as_bytes());
                change = mix(change, &child_change.to_le_bytes());
            }
            if let Some(Node { attr, .. }) = self.nodes.get_mut(&id) {
                attr.change = change;
                attr.nlink = 2u32.saturating_add(subdirs);
            }
        }
    }

    /// The size of the blob `oid`, measured once per snapshot.
    fn blob_size(&mut self, oid: ObjectId) -> Result<u64, Error> {
        if let Some(size) = self.sizes.get(&oid) {
            return Ok(*size);
        }
        let size = self.repo.blob_size(oid).map_err(git_error)?;
        self.sizes.insert(oid, size);
        Ok(size)
    }

    /// Attributes of a namespace directory before `finalize_namespace` sets
    /// `change` and `nlink`.
    fn ns_attr(&self, mtime: Timestamp, change: u64) -> Attr {
        Attr {
            kind: NodeKind::Dir,
            size: DIR_SIZE,
            mode: DIR_MODE,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            mtime,
            change,
        }
    }

    /// Allocates the identifier of `path`.
    ///
    /// The identifier is a hash of the path; a collision with an identifier
    /// already handed out is resolved by salted rehashing, so in practice the
    /// identifier depends on the path alone and the same path yields the same
    /// identifier in every snapshot of the same namespace. `ROOT` and
    /// `u64::MAX` are never handed out.
    fn alloc(&mut self, path: &str) -> NodeId {
        let mut salt: u64 = 0;
        loop {
            let id = path_hash(path.as_bytes(), salt ^ self.domain);
            if id != ROOT
                && id != u64::MAX
                && !self.reserved.contains(&id)
                && !self.nodes.contains_key(&id)
            {
                self.reserved.insert(id);
                return id;
            }
            salt = salt.wrapping_add(1);
        }
    }

    fn child_of(&self, dir: NodeId, name: &str) -> Option<NodeId> {
        match self.nodes.get(&dir).map(|node| &node.body) {
            Some(Body::Dir(dir)) => dir.children.get(name).copied(),
            _ => None,
        }
    }

    fn insert_child(&mut self, dir: NodeId, name: &str, id: NodeId) {
        if let Some(Node {
            body: Body::Dir(dir),
            ..
        }) = self.nodes.get_mut(&dir)
        {
            dir.children.insert(name.to_owned(), id);
        }
    }
}

/// The name a tree entry would get in its directory, or `None` when the entry
/// is not exposed: a name that is not valid UTF-8, not a usable path
/// component, `.git`, or a name already taken by an earlier entry.
fn entry_name<'entry>(
    entry: &'entry TreeEntry,
    children: &BTreeMap<String, NodeId>,
) -> Option<&'entry str> {
    let name = std::str::from_utf8(&entry.name).ok()?;
    if !is_usable_name(name) || name == GIT_DIR_NAME || children.contains_key(name) {
        return None;
    }
    Some(name)
}

/// Builds the child-to-parent map of all nodes in `nodes`.
fn build_parent_map(nodes: &HashMap<NodeId, Node>) -> HashMap<NodeId, NodeId> {
    let mut parents = HashMap::new();
    for (&pid, node) in nodes {
        if let Body::Dir(dir) = &node.body {
            for child in dir.children.values() {
                parents.insert(*child, pid);
            }
        }
    }
    parents
}

/// Rejects a `lookup` name the contract does not resolve.
fn check_name(name: &str) -> Result<(), Error> {
    if name.len() > NAME_MAX {
        return Err(Error::NameTooLong);
    }
    if !is_usable_name(name) {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// Whether `name` is a path component that can appear in the namespace: not
/// empty, not `.` or `..`, without a `/`, and not longer than [`NAME_MAX`].
fn is_usable_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && name.len() <= NAME_MAX
}

/// The 64-bit FNV-1a hash of `bytes`, salted by `salt`.
fn path_hash(bytes: &[u8], salt: u64) -> u64 {
    let mut hash = FNV_OFFSET ^ salt.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for &byte in bytes {
        hash = mix(hash, &[byte]);
    }
    hash
}

/// Feeds `bytes` into an FNV-1a hash.
fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// The `change` attribute of a node backed by the object `oid`.
fn oid_change(oid: &ObjectId) -> u64 {
    path_hash(oid.as_bytes(), 0)
}

/// The epoch of a snapshot: a hash of every pinned ref, with the length of
/// each field mixed in so two different ref sets cannot hash alike.
fn epoch_of(refs: &[RefEntry]) -> u64 {
    let mut hash = FNV_OFFSET;
    for entry in refs {
        let prefix = entry.space.prefix().as_bytes();
        hash = mix(hash, &(prefix.len() as u64).to_le_bytes());
        hash = mix(hash, prefix);
        hash = mix(hash, &(entry.name.len() as u64).to_le_bytes());
        hash = mix(hash, &entry.name);
        hash = mix(hash, entry.commit.as_bytes());
    }
    hash
}

/// The newest committer time among the pinned commits, or the Unix epoch when
/// there is none: the time every namespace directory reports.
fn snapshot_time(commits: &HashMap<ObjectId, Commit>) -> Timestamp {
    let secs = commits
        .values()
        .map(|commit| commit.time_secs)
        .max()
        .unwrap_or(0);
    Timestamp { secs, nanos: 0 }
}

/// The user and group id the snapshot reports: the owner of the repository
/// directory, which stands in for the server process.
#[cfg(unix)]
fn owner_ids(path: &Path) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt as _;

    match std::fs::metadata(path) {
        Ok(meta) => (meta.uid(), meta.gid()),
        Err(_) => (0, 0),
    }
}

/// The user and group id the snapshot reports; no owner ids off Unix.
#[cfg(not(unix))]
fn owner_ids(_path: &Path) -> (u32, u32) {
    (0, 0)
}

/// Maps an error of the git layer to the contract error of a read operation.
///
/// By the time a tree or a blob is read the repository is known to exist, so a
/// missing or unreadable object means it is damaged: [`Error::Io`]. A hash the
/// contract cannot represent is [`Error::NotSupported`].
fn git_error(err: gitmnt_git::Error) -> Error {
    match err {
        gitmnt_git::Error::UnsupportedHash => Error::NotSupported,
        _ => Error::Io,
    }
}

/// Maps an error of the git layer to the contract error of [`Snapshot::open`].
///
/// The existence of `path` is checked by the caller, so by the time the git
/// layer is asked, anything it reports means the path is there but is not a
/// usable repository: [`Error::Io`], or [`Error::NotSupported`] for an object
/// hash the contract does not cover.
fn open_error(err: gitmnt_git::Error) -> Error {
    match err {
        gitmnt_git::Error::UnsupportedHash => Error::NotSupported,
        _ => Error::Io,
    }
}

/// Maps an error of the git layer to the contract error of `/rev/<sha>`.
///
/// An object that is not a commit is not a commit id of this repository, so it
/// is simply not found under `/rev`.
fn rev_error(err: gitmnt_git::Error) -> Error {
    match err {
        gitmnt_git::Error::NotFound
        | gitmnt_git::Error::NotACommit
        | gitmnt_git::Error::InvalidObjectId => Error::NotFound,
        gitmnt_git::Error::UnsupportedHash => Error::NotSupported,
        _ => Error::Io,
    }
}

#[cfg(test)]
mod parent_tests {
    use super::*;
    use gitmnt_git::fixture::Fixture;

    #[test]
    fn snapshot_parent_resolves_dirs_files_and_errors() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open snapshot");
        let root = snap.root();
        assert_eq!(snap.parent(root), Err(Error::NotFound));

        let heads = snap.lookup(root, "heads").expect("heads dir");
        assert_eq!(snap.parent(heads), Ok(root));

        // Find a branch directory inside heads and a file inside that branch.
        let entries = snap.readdir(heads, None, 16).expect("list heads");
        let branch = entries
            .iter()
            .find(|e| e.attr.kind == NodeKind::Dir)
            .map(|e| e.id)
            .expect("a branch directory");
        assert_eq!(snap.parent(branch), Ok(heads));
        let children = snap.readdir(branch, None, 16).expect("list branch");
        if let Some(first) = children.first() {
            assert_eq!(snap.parent(first.id), Ok(branch));
        }

        assert_eq!(snap.parent(u64::MAX), Err(Error::Stale));
        assert_eq!(snap.parent(123_456_789_987_654), Err(Error::Stale));
    }
}
