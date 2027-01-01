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
//! Tree structure is shared by git object id: every unique `tree` object is
//! expanded once into an immutable [`TreeTemplate`] (`Arc`-shared between all
//! refs and paths that reference it), and per-path nodes are thin records that
//! reference a template and carry only path-, ref- and generation-specific
//! state (`NodeId`, `parent`, `mtime`, `version`). Blobs are read on demand.
//!
//! A snapshot is immutable within a generation; generations are ordered and a
//! new generation is published with a single pointer store while older
//! generations stay alive through `Arc` refcount for handles that still hold
//! their nodes. A `NodeId` is never reused for different content, within or
//! across generations.
//!
//! Both traversals — template building and namespace construction — are
//! iterative: a hostile repository can nest directories deeply, so recursion
//! depth never depends on repository content.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use arc_swap::{ArcSwap, ArcSwapOption};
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
const MAX_PATH_BYTES: usize = 1024;
/// Maximum number of generations linked through `prev`, current included.
// Used by model tests until namespace hot-swap (#3) publishes overlays in production.
#[cfg(test)]
const MAX_GENERATION_DEPTH: usize = 3;
/// Base-2 logarithm of the number of node slots in one slab segment.
const SLAB_SEGMENT_BITS: u32 = 13;
/// Number of node slots in one slab segment.
const SLAB_SEGMENT_SIZE: u64 = 1 << SLAB_SEGMENT_BITS;
/// Slab slots inspected for unreferenced entries per published generation.
#[cfg(test)]
const REAP_SLOTS_PER_GENERATION: usize = 4096;
/// Additional slab slots inspected per materialised child after building a directory.
const REAP_SLOTS_PER_CHILD: usize = 2;
/// Bytes of blob content the snapshot keeps in memory between reads.
const BLOB_CACHE_BYTES: usize = 64 << 20;
/// Largest blob a read materialises, in bytes.
const MAX_BLOB_BYTES: u64 = 64 << 20;
/// What a cached blob costs beyond its payload: the map entry, the `Arc` and the
/// least-recently-used queue slot.
const BLOB_ENTRY_OVERHEAD: usize = 96;
/// Most blobs the cache keeps, whatever their size.
const BLOB_CACHE_ENTRIES: usize = 1 << 16;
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

/// Immutable, `Arc`-shared representation of one git `tree` object.
struct TreeTemplate {
    /// Flat listing sorted by name bytes: serves `lookup` and `readdir`.
    entries: Box<[TemplateEntry]>,
    /// Hash of child names and child versions.
    version: u64,
}

/// One entry of a [`TreeTemplate`]: git-object and path-shape facts, no per-path state.
struct TemplateEntry {
    name: Box<str>,
    kind: NodeKind,
    mode: u32,
    size: u64,
    version: u64,
    body: TemplateBody,
}

/// Payload of a template entry: child template or backing blob object id.
enum TemplateBody {
    Dir(Arc<TreeTemplate>),
    Blob(ObjectId),
}

/// One listed child of a directory: name plus thin child node.
struct DirChild {
    name: Box<str>,
    node: Arc<Node>,
}

/// Thin per-path node; immutable once created.
struct Node {
    id: NodeId,
    parent: Option<NodeId>,
    mtime: Timestamp,
    version: u64,
    body: NodeBody,
}

/// Per-kind body of a thin node.
enum NodeBody {
    NsDir(NsDirBody),
    TreeDir(TreeDirBody),
    Blob {
        oid: ObjectId,
        size: u64,
        kind: NodeKind,
        mode: u32,
    },
}

/// A synthetic namespace directory with its fixed child list and version.
struct NsDirBody {
    ns: Ns,
    children: Vec<DirChild>,
    nlink: u32,
}

/// A git tree directory instance at a concrete path, backed by a shared template.
struct TreeDirBody {
    template: Arc<TreeTemplate>,
    /// Full namespace path length of this directory in bytes (`0` for `open_rev` root).
    path_len: usize,
    /// Link count derived from child directories that fit `MAX_PATH_BYTES` at `path_len`.
    nlink: u32,
    children: OnceLock<TreeChildren>,
}

impl TreeDirBody {
    /// A directory body whose `nlink` matches the children `materialize_children`
    /// will actually expose at `path_len`, computed once without materialising them.
    fn new(template: Arc<TreeTemplate>, path_len: usize) -> Self {
        let subdirs = template
            .entries
            .iter()
            .filter(|entry| matches!(entry.body, TemplateBody::Dir(_)))
            .filter(|entry| child_path_len(path_len, &entry.name) <= MAX_PATH_BYTES)
            .count() as u32;
        Self {
            template,
            path_len,
            nlink: 2u32.saturating_add(subdirs),
            children: OnceLock::new(),
        }
    }
}

/// Namespace path length of a child with `name` under a directory of `dir_path_len` bytes.
fn child_path_len(dir_path_len: usize, name: &str) -> usize {
    dir_path_len + 1 + name.len()
}

/// Lazily materialised thin children of one directory instance.
struct TreeChildren {
    entries: Vec<DirChild>,
}

impl Node {
    fn is_dir(&self) -> bool {
        matches!(self.body, NodeBody::NsDir(_) | NodeBody::TreeDir(_))
    }

    fn attr(&self, uid: u32, gid: u32) -> Attr {
        let (kind, size, mode, nlink) = match &self.body {
            NodeBody::NsDir(d) => (NodeKind::Dir, DIR_SIZE, DIR_MODE, d.nlink),
            NodeBody::TreeDir(d) => (NodeKind::Dir, DIR_SIZE, DIR_MODE, d.nlink),
            NodeBody::Blob {
                size, kind, mode, ..
            } => (*kind, *size, *mode, 1),
        };
        Attr {
            kind,
            size,
            mode,
            nlink,
            uid,
            gid,
            mtime: self.mtime,
            change: self.version,
        }
    }
}

/// One overlay generation of nodes: changes in `delta` override `prev`.
struct Generation {
    prev: Option<Arc<Generation>>,
    delta: HashMap<NodeId, Arc<Node>>,
}

impl Generation {
    /// Looks up `id` in `delta` first, then in the parent chain; never locks.
    fn get(&self, id: NodeId) -> Option<Arc<Node>> {
        let mut generation = self;
        loop {
            if let Some(node) = generation.delta.get(&id) {
                return Some(Arc::clone(node));
            }
            let prev = generation.prev.as_ref()?;
            generation = prev.as_ref();
        }
    }

    /// Number of generations linked together, including `self`.
    #[cfg(test)]
    fn chain_len(&self) -> usize {
        let mut len = 1;
        let mut generation = self;
        while let Some(prev) = &generation.prev {
            len += 1;
            generation = prev.as_ref();
        }
        len
    }
}

type SlabSegment = Arc<Vec<ArcSwapOption<Node>>>;

/// Lock-free cache of materialised thin template nodes, indexed by `NodeId`.
///
/// Readers load the segment vector pointer atomically and load an
/// `ArcSwapOption` slot: neither read path ever acquires a lock. Writers only
/// take `grow` to publish additional empty segments (a new vector of segment
/// pointers is stored in one atomic swap), never while reading git objects and
/// never in front of readers.
///
/// Ownership of live materialised nodes stays with their parent directory's
/// `OnceLock<TreeChildren>` (and thus with the generation keeping that parent
/// alive), not with the slab. `reap` clears slots whose node has no other strong
/// owner, freeing nodes — and the child nodes in their `OnceLock` — of
/// generations that are no longer referenced. Slot pointers themselves are a
/// compact fixed-size array indexed by monotonic `NodeId` (cleared slots cost a
/// null atomic pointer and are never reused for another node).
struct NodeSlab {
    segments: ArcSwap<Vec<SlabSegment>>,
    grow: Mutex<()>,
    reap_cursor: AtomicUsize,
}

impl NodeSlab {
    fn new() -> Self {
        Self {
            segments: ArcSwap::new(Arc::new(Vec::new())),
            grow: Mutex::new(()),
            reap_cursor: AtomicUsize::new(0),
        }
    }

    fn get(&self, id: NodeId) -> Option<Arc<Node>> {
        if id == ROOT {
            return None;
        }
        let idx = id - 1;
        // Never truncate to a smaller usize on 32-bit targets: a huge unknown id
        // must miss rather than alias an existing slot.
        let seg_idx = usize::try_from(idx / SLAB_SEGMENT_SIZE).ok()?;
        let offset = usize::try_from(idx % SLAB_SEGMENT_SIZE).ok()?;
        let segments = self.segments.load();
        segments.get(seg_idx)?.get(offset)?.load_full()
    }

    fn insert(&self, id: NodeId, node: Arc<Node>) {
        debug_assert!(id != ROOT, "ROOT lives in the generation table");
        let idx = id - 1;
        let seg_idx = (idx / SLAB_SEGMENT_SIZE) as usize;
        let offset = (idx % SLAB_SEGMENT_SIZE) as usize;

        let current = self.segments.load_full();
        if let Some(seg) = current.get(seg_idx) {
            seg[offset].store(Some(node));
            return;
        }

        let _guard = self.grow.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.segments.load_full();
        if seg_idx >= current.len() {
            let mut next: Vec<SlabSegment> = (*current).clone();
            while next.len() <= seg_idx {
                next.push(new_slab_segment());
            }
            self.segments.store(Arc::new(next));
        }
        let segments = self.segments.load_full();
        segments[seg_idx][offset].store(Some(node));
    }

    /// Clears up to `budget` slots (from the rolling cursor) that no other
    /// strong owner holds, returning how many slots were actually cleared.
    ///
    /// A borrowed `ArcSwap` `Guard` does not bump the strong count, so
    /// `strong_count == 1` means only this slot's `Arc` owns the node. Clearing
    /// with `swap(None)` (atomic exchange) counts each removal once even if two
    /// reapers race on the same slot; a concurrent reader that cloned the node
    /// from its guard keeps it alive through its own `Arc`. Because `NodeId`s
    /// are allocated in parent-before-child order, ascending slots drop
    /// parents before their children, cascading within one pass.
    fn reap(&self, budget: usize) -> usize {
        let segments = self.segments.load_full();
        let seg_size = SLAB_SEGMENT_SIZE as usize;
        let total = segments.len().saturating_mul(seg_size);
        if total == 0 || budget == 0 {
            return 0;
        }
        let step = budget.min(total);
        let start = self.reap_cursor.load(Ordering::Relaxed) % total;
        let mut removed = 0usize;
        for offset in 0..step {
            let index = (start + offset) % total;
            let slot = &segments[index / seg_size][index % seg_size];
            let guard = slot.load();
            let unowned = (*guard)
                .as_ref()
                .is_some_and(|node| Arc::strong_count(node) == 1);
            drop(guard);
            if unowned && slot.swap(None).is_some() {
                removed += 1;
            }
        }
        self.reap_cursor
            .store((start + step) % total, Ordering::Relaxed);
        removed
    }
}

fn new_slab_segment() -> SlabSegment {
    let slots: Vec<ArcSwapOption<Node>> = (0..SLAB_SEGMENT_SIZE as usize)
        .map(|_| ArcSwapOption::new(None))
        .collect();
    Arc::new(slots)
}

/// Loaded blobs, bounded in content bytes and in entry count.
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
    /// the cache afterwards.
    fn put(&mut self, oid: ObjectId, blob: Arc<Blob>) -> Arc<Blob> {
        if let Some(existing) = self.get(oid) {
            return existing;
        }
        let payload = usize::try_from(blob.len()).unwrap_or(usize::MAX);
        let charge = payload.saturating_add(BLOB_ENTRY_OVERHEAD);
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
/// Opening a snapshot pins refs and builds shared tree templates and thin
/// namespace/ref-root nodes; thin per-path nodes inside trees are materialised
/// from their in-memory templates on first access without reading git objects.
/// Every [`Vfs`] method pins one current generation for its node lookups, so a
/// single call never mixes nodes from two generations.
pub struct Snapshot {
    repo: Repository,
    epoch: u64,
    uid: u32,
    gid: u32,
    rev_dir: NodeId,
    generation: ArcSwap<Generation>,
    materialized: NodeSlab,
    next_id: AtomicU64,
    /// Number of distinct node ids in the node table (generation chain plus slab).
    node_count: AtomicU64,
    templates: RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
    /// Resolved `/rev` roots: holds the `Arc` so their slab entries (and their
    /// materialised `TreeChildren`) stay alive and never get reaped.
    rev_roots: RwLock<HashMap<ObjectId, Arc<Node>>>,
    blobs: Mutex<BlobCache>,
}

impl Snapshot {
    /// Opens the repository at `path` and pins its refs.
    ///
    /// A ref that cannot be represented is skipped rather than failing the
    /// whole open. A pinned tree that cannot be read fails the open.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotFound`] when `path` does not exist, with
    /// [`Error::NotSupported`] when the repository hashes objects with anything
    /// but SHA-1, and with [`Error::Io`] when the path is not a readable git
    /// repository or a tree of a pinned ref cannot be read.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        check_repo_path(path)?;
        let repo = Repository::open(path).map_err(open_error)?;
        let refs = repo.refs().map_err(git_error)?;
        let (uid, gid) = owner_ids(path);
        let epoch = epoch_of(&refs);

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

        let templates: RwLock<HashMap<ObjectId, Arc<TreeTemplate>>> = RwLock::new(HashMap::new());
        let mut builder = NamespaceBuilder::new(&templates);
        builder.build_namespace(&repo, &refs, &commits, mtime)?;
        let rev_dir = builder.rev_dir();
        builder.finalize_namespace();
        let next_id = builder.next_id;
        let out_nodes = builder.out_nodes;
        let node_count = out_nodes.len() as u64;

        Ok(Self {
            repo,
            epoch,
            uid,
            gid,
            rev_dir,
            generation: ArcSwap::new(Arc::new(Generation {
                prev: None,
                delta: out_nodes,
            })),
            materialized: NodeSlab::new(),
            next_id: AtomicU64::new(next_id),
            node_count: AtomicU64::new(node_count),
            templates,
            rev_roots: RwLock::new(HashMap::new()),
            blobs: Mutex::new(BlobCache::new()),
        })
    }

    /// Opens the repository at `path` and exposes the tree of `commit` directly
    /// as the root directory of the snapshot.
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
        check_repo_path(path)?;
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

        let templates: RwLock<HashMap<ObjectId, Arc<TreeTemplate>>> = RwLock::new(HashMap::new());
        let tree = tree_template(&repo, commit.tree, &templates)?;
        let root = Arc::new(Node {
            id: ROOT,
            parent: None,
            mtime,
            version: tree.version,
            body: NodeBody::TreeDir(TreeDirBody::new(tree, 0)),
        });
        let mut delta = HashMap::new();
        delta.insert(ROOT, root);

        Ok(Self {
            repo,
            epoch: oid_change(&commit.id),
            uid,
            gid,
            rev_dir: ROOT,
            generation: ArcSwap::new(Arc::new(Generation { prev: None, delta })),
            materialized: NodeSlab::new(),
            next_id: AtomicU64::new(1),
            node_count: AtomicU64::new(1),
            templates,
            rev_roots: RwLock::new(HashMap::new()),
            blobs: Mutex::new(BlobCache::new()),
        })
    }

    /// Identifier of this snapshot: a hash of the pinned refs.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Allocates the next `NodeId` from the monotonic counter. Never returns
    /// `ROOT` or `u64::MAX` and never wraps: once the counter reaches
    /// `u64::MAX` further calls panic instead of reusing a node id.
    fn alloc_id(&self) -> NodeId {
        loop {
            match self
                .next_id
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                }) {
                Ok(id) if id != ROOT && id != u64::MAX => return id,
                Ok(_) => continue,
                Err(_) => panic!("snapshot NodeId space exhausted"),
            }
        }
    }

    /// Finds `id` through `generation` when pinned to a specific generation, otherwise
    /// through the current generation, then through the materialised slab.
    /// Lock-free on every path.
    fn get_node_in(&self, generation: Option<&Arc<Generation>>, id: NodeId) -> Option<Arc<Node>> {
        if let Some(generation) = generation {
            if let Some(node) = generation.get(id) {
                return Some(node);
            }
        } else if let Some(node) = self.generation.load().get(id) {
            return Some(node);
        }
        self.materialized.get(id)
    }

    #[cfg(test)]
    fn get_node(&self, id: NodeId) -> Option<Arc<Node>> {
        self.get_node_in(None, id)
    }

    /// Publishes a new generation with `delta` over the previous generations in
    /// one atomic compare-and-swap loop, compacting by rebuilding once the chain
    /// would exceed [`MAX_GENERATION_DEPTH`]. Concurrent callers never lose a
    /// delta: on a lost compare-and-swap race the next state is rebuilt over the
    /// winning generation. `node_count` grows only by ids not already in the node
    /// table. Older `Arc<Generation>` handles keep their nodes alive. `/rev`
    /// roots do not use overlays, so production callers arrive with namespace
    /// hot-swap (#3); exercised by model tests until then.
    #[cfg(test)]
    fn install_generation(&self, delta: HashMap<NodeId, Arc<Node>>) {
        // Set on every attempt, so after `rcu` returns it holds the winning one.
        let added = Cell::new(0u64);
        self.generation.rcu(|current| {
            // Compaction never removes keys from the chain, so a node id missing
            // from `current` and from the slab is absent from the node table.
            added.set(
                delta
                    .keys()
                    .filter(|id| self.get_node_in(Some(current), **id).is_none())
                    .count() as u64,
            );
            if current.chain_len() + 1 > MAX_GENERATION_DEPTH {
                let mut chain: Vec<&Arc<Generation>> = Vec::new();
                let mut cursor = Some(current);
                while let Some(generation) = cursor {
                    chain.push(generation);
                    cursor = generation.prev.as_ref();
                }
                let mut flat = HashMap::new();
                for generation in chain.iter().rev() {
                    for (id, node) in &generation.delta {
                        flat.insert(*id, Arc::clone(node));
                    }
                }
                for (id, node) in &delta {
                    flat.insert(*id, Arc::clone(node));
                }
                Arc::new(Generation {
                    prev: None,
                    delta: flat,
                })
            } else {
                Arc::new(Generation {
                    prev: Some(Arc::clone(current)),
                    delta: delta.clone(),
                })
            }
        });
        self.node_count.fetch_add(added.get(), Ordering::Relaxed);
        self.reap_materialized(REAP_SLOTS_PER_GENERATION);
    }

    /// Reaps up to `budget` slab slots that no other strong owner holds and
    /// subtracts them from `node_count` so `total_files` reflects the distinct
    /// nodes currently present in the generation chain and the slab.
    fn reap_materialized(&self, budget: usize) {
        let removed = self.materialized.reap(budget);
        if removed > 0 {
            self.node_count.fetch_sub(removed as u64, Ordering::Relaxed);
        }
    }

    /// Template of `tree_oid`, shared by every caller through the snapshot cache.
    fn template(&self, tree_oid: ObjectId) -> Result<Arc<TreeTemplate>, Error> {
        tree_template(&self.repo, tree_oid, &self.templates)
    }

    /// Children of a `TreeDir` node, materialised once from the in-memory
    /// template and registered in the lock-free slab. No git object is read.
    fn tree_children<'n>(&self, node: &'n Node, dir: &'n TreeDirBody) -> &'n TreeChildren {
        dir.children
            .get_or_init(|| self.materialize_children(node.id, node.mtime, dir))
    }

    fn materialize_children(
        &self,
        dir_id: NodeId,
        mtime: Timestamp,
        dir: &TreeDirBody,
    ) -> TreeChildren {
        let mut entries = Vec::with_capacity(dir.template.entries.len());
        for entry in &dir.template.entries {
            let child_path_len = child_path_len(dir.path_len, &entry.name);
            if child_path_len > MAX_PATH_BYTES {
                continue;
            }
            let id = self.alloc_id();
            let body = match &entry.body {
                TemplateBody::Dir(template) => {
                    NodeBody::TreeDir(TreeDirBody::new(Arc::clone(template), child_path_len))
                }
                TemplateBody::Blob(oid) => NodeBody::Blob {
                    oid: *oid,
                    size: entry.size,
                    kind: entry.kind,
                    mode: entry.mode,
                },
            };
            let child = Arc::new(Node {
                id,
                parent: Some(dir_id),
                mtime,
                version: entry.version,
                body,
            });
            self.materialized.insert(id, Arc::clone(&child));
            self.node_count.fetch_add(1, Ordering::Relaxed);
            entries.push(DirChild {
                name: entry.name.clone(),
                node: child,
            });
        }
        self.reap_materialized(
            entries
                .len()
                .saturating_mul(REAP_SLOTS_PER_CHILD)
                .saturating_add(256),
        );
        TreeChildren { entries }
    }

    fn lookup_in(
        &self,
        generation: Option<&Arc<Generation>>,
        dir: NodeId,
        name: &str,
    ) -> Result<NodeId, Error> {
        let node = self.get_node_in(generation, dir).ok_or(Error::Stale)?;
        if !node.is_dir() {
            return Err(Error::NotDir);
        }
        check_name(name)?;
        match &node.body {
            NodeBody::NsDir(d) => {
                if let Ok(idx) = d
                    .children
                    .binary_search_by(|c| c.name.as_bytes().cmp(name.as_bytes()))
                {
                    return Ok(d.children[idx].node.id);
                }
                if d.ns == Ns::Rev {
                    return self.resolve_rev(name);
                }
                Err(Error::NotFound)
            }
            NodeBody::TreeDir(d) => {
                let children = self.tree_children(&node, d);
                children
                    .entries
                    .binary_search_by(|c| c.name.as_bytes().cmp(name.as_bytes()))
                    .map(|idx| children.entries[idx].node.id)
                    .map_err(|_| Error::NotFound)
            }
            NodeBody::Blob { .. } => Err(Error::NotDir),
        }
    }

    fn parent_in(
        &self,
        generation: Option<&Arc<Generation>>,
        node: NodeId,
    ) -> Result<NodeId, Error> {
        let node = self.get_node_in(generation, node).ok_or(Error::Stale)?;
        node.parent.ok_or(Error::NotFound)
    }

    fn getattr_in(
        &self,
        generation: Option<&Arc<Generation>>,
        node: NodeId,
    ) -> Result<Attr, Error> {
        self.get_node_in(generation, node)
            .map(|node| node.attr(self.uid, self.gid))
            .ok_or(Error::Stale)
    }

    fn readdir_in(
        &self,
        generation: Option<&Arc<Generation>>,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let node = self.get_node_in(generation, dir).ok_or(Error::Stale)?;
        if limit == 0 {
            if !node.is_dir() {
                return Err(Error::NotDir);
            }
            return Ok(Vec::new());
        }
        let children: &[DirChild] = match &node.body {
            NodeBody::NsDir(d) => &d.children,
            NodeBody::TreeDir(d) => &self.tree_children(&node, d).entries,
            NodeBody::Blob { .. } => return Err(Error::NotDir),
        };
        let start = match after {
            Some(after) => children.partition_point(|c| c.name.as_bytes() <= after.as_bytes()),
            None => 0,
        };
        let is_ns = matches!(node.body, NodeBody::NsDir(_));
        Ok(children
            .iter()
            .skip(start)
            .take(limit)
            .map(|child| {
                let child_node = if is_ns {
                    self.get_node_in(generation, child.node.id)
                        .unwrap_or_else(|| Arc::clone(&child.node))
                } else {
                    Arc::clone(&child.node)
                };
                DirEntry {
                    name: child.name.to_string(),
                    id: child_node.id,
                    attr: child_node.attr(self.uid, self.gid),
                }
            })
            .collect())
    }

    /// The content of the blob `oid`, served from the cache when it is there.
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

    fn read_in(
        &self,
        generation: Option<&Arc<Generation>>,
        node: NodeId,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, Error> {
        let (oid, size) = {
            let node = self.get_node_in(generation, node).ok_or(Error::Stale)?;
            match &node.body {
                NodeBody::Blob {
                    oid,
                    size,
                    kind: NodeKind::File,
                    ..
                } => (*oid, *size),
                NodeBody::Blob { .. } => return Err(Error::NotSupported),
                NodeBody::NsDir(_) | NodeBody::TreeDir(_) => return Err(Error::IsDir),
            }
        };
        if buf.is_empty() {
            return Ok(0);
        }
        let blob = self.blob(oid, size)?;
        Ok(blob.read_at(offset, buf))
    }

    fn readlink_in(
        &self,
        generation: Option<&Arc<Generation>>,
        node: NodeId,
    ) -> Result<String, Error> {
        let (oid, size) = {
            let node = self.get_node_in(generation, node).ok_or(Error::Stale)?;
            match &node.body {
                NodeBody::Blob {
                    oid,
                    size,
                    kind: NodeKind::Symlink,
                    ..
                } => (*oid, *size),
                _ => return Err(Error::NotSymlink),
            }
        };
        let blob = self.blob(oid, size)?;
        std::str::from_utf8(blob.as_slice())
            .map(str::to_owned)
            .map_err(|_| Error::Io)
    }

    /// Resolves the name of a commit under `/rev` without holding any lock
    /// across git object database reads. The resolved root is a snapshot-global
    /// node cached in `rev_roots` and registered in the slab cache, not a
    /// generation overlay: every generation view (current or pinned older)
    /// resolves the returned `NodeId` through the slab.
    fn resolve_rev(&self, name: &str) -> Result<NodeId, Error> {
        let oid = ObjectId::from_hex(name).map_err(rev_error)?;
        if let Some(id) = self.lock_rev_roots_read().get(&oid).map(|node| node.id) {
            return Ok(id);
        }
        let commit = self.repo.commit(oid).map_err(rev_error)?;
        let template = self.template(commit.tree)?;
        let mtime = Timestamp {
            secs: commit.time_secs,
            nanos: 0,
        };

        let mut rev_roots = self.lock_rev_roots_write();
        if let Some(node) = rev_roots.get(&oid) {
            return Ok(node.id);
        }
        let id = self.alloc_id();
        let root = Arc::new(Node {
            id,
            parent: Some(self.rev_dir),
            mtime,
            version: template.version,
            body: NodeBody::TreeDir(TreeDirBody::new(template, "/rev/".len() + name.len())),
        });
        self.materialized.insert(id, Arc::clone(&root));
        self.node_count.fetch_add(1, Ordering::Relaxed);
        rev_roots.insert(oid, root);
        Ok(id)
    }

    fn lock_rev_roots_read(&self) -> RwLockReadGuard<'_, HashMap<ObjectId, Arc<Node>>> {
        self.rev_roots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_rev_roots_write(&self) -> RwLockWriteGuard<'_, HashMap<ObjectId, Arc<Node>>> {
        self.rev_roots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Vfs for Snapshot {
    fn root(&self) -> NodeId {
        ROOT
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        let generation = self.generation.load_full();
        self.lookup_in(Some(&generation), dir, name)
    }

    fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
        let generation = self.generation.load_full();
        self.parent_in(Some(&generation), node)
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        let generation = self.generation.load_full();
        self.getattr_in(Some(&generation), node)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let generation = self.generation.load_full();
        self.readdir_in(Some(&generation), dir, after, limit)
    }

    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let generation = self.generation.load_full();
        self.read_in(Some(&generation), node, offset, buf)
    }

    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        let generation = self.generation.load_full();
        self.readlink_in(Some(&generation), node)
    }

    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: BLOCK_SIZE,
            total_bytes: REPORTED_CAPACITY,
            free_bytes: REPORTED_CAPACITY,
            total_files: self.node_count.load(Ordering::Relaxed),
            free_files: 0,
            name_max: NAME_MAX as u32,
            fsid: self.epoch,
        }
    }

    fn dir_version(&self, dir: NodeId) -> Option<u64> {
        let generation = self.generation.load_full();
        let node = self.get_node_in(Some(&generation), dir)?;
        node.is_dir().then_some(node.version)
    }
}

/// Temporary namespace directory used while building the initial generation.
struct TempNsDir {
    ns: Ns,
    mtime: Timestamp,
    parent: Option<NodeId>,
    children: BTreeMap<String, NodeId>,
}

/// Builds the initial namespace directories and ref-root nodes of a snapshot.
struct NamespaceBuilder<'a> {
    templates: &'a RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
    next_id: NodeId,
    temp_ns: HashMap<NodeId, TempNsDir>,
    out_nodes: HashMap<NodeId, Arc<Node>>,
}

impl<'a> NamespaceBuilder<'a> {
    fn new(templates: &'a RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>) -> Self {
        Self {
            templates,
            next_id: 1,
            temp_ns: HashMap::new(),
            out_nodes: HashMap::new(),
        }
    }

    fn alloc(&mut self) -> NodeId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn child_of(&self, dir: NodeId, name: &str) -> Option<NodeId> {
        self.temp_ns.get(&dir)?.children.get(name).copied()
    }

    fn rev_dir(&self) -> NodeId {
        self.temp_ns
            .iter()
            .find_map(|(id, dir)| (dir.ns == Ns::Rev).then_some(*id))
            .unwrap_or(ROOT)
    }

    fn build_namespace(
        &mut self,
        repo: &Repository,
        refs: &[RefEntry],
        commits: &HashMap<ObjectId, Commit>,
        mtime: Timestamp,
    ) -> Result<(), Error> {
        self.temp_ns.insert(
            ROOT,
            TempNsDir {
                ns: Ns::Root,
                mtime,
                parent: None,
                children: BTreeMap::new(),
            },
        );

        let mut spaces = [0u64; 4];
        for (slot, name, ns) in [
            (0, "heads", Ns::Space(RefSpace::Heads)),
            (1, "tags", Ns::Space(RefSpace::Tags)),
            (2, "remotes", Ns::Space(RefSpace::Remotes)),
            (3, "rev", Ns::Rev),
        ] {
            let id = self.alloc();
            self.temp_ns.insert(
                id,
                TempNsDir {
                    ns,
                    mtime,
                    parent: Some(ROOT),
                    children: BTreeMap::new(),
                },
            );
            self.temp_ns
                .get_mut(&ROOT)
                .expect("root exists")
                .children
                .insert(name.to_owned(), id);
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
                match self.bucket(dir, segment, mtime) {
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

            let tree = tree_template(repo, commit.tree, self.templates)?;
            let id = self.alloc();
            let node = Arc::new(Node {
                id,
                parent: Some(dir),
                mtime: ref_mtime,
                version: tree.version,
                body: NodeBody::TreeDir(TreeDirBody::new(tree, path.len())),
            });
            self.out_nodes.insert(id, node);
            self.temp_ns
                .get_mut(&dir)
                .expect("parent bucket exists")
                .children
                .insert(leaf.to_owned(), id);
        }
        Ok(())
    }

    fn bucket(&mut self, parent: NodeId, name: &str, mtime: Timestamp) -> Option<NodeId> {
        if let Some(id) = self.child_of(parent, name) {
            let is_bucket = self.temp_ns.get(&id).is_some_and(|d| d.ns == Ns::Bucket);
            return is_bucket.then_some(id);
        }
        let id = self.alloc();
        self.temp_ns.insert(
            id,
            TempNsDir {
                ns: Ns::Bucket,
                mtime,
                parent: Some(parent),
                children: BTreeMap::new(),
            },
        );
        self.temp_ns
            .get_mut(&parent)?
            .children
            .insert(name.to_owned(), id);
        Some(id)
    }

    /// Sets `version` (and from it `change`) and `nlink` of every synthetic
    /// namespace directory bottom-up from its actual children, producing the
    /// immutable `NsDir` nodes of the initial generation.
    fn finalize_namespace(&mut self) {
        let mut stack: Vec<(NodeId, bool)> = vec![(ROOT, false)];
        while let Some((id, finished)) = stack.pop() {
            if !self.temp_ns.contains_key(&id) {
                continue;
            }
            if !finished {
                stack.push((id, true));
                let child_ns: Vec<NodeId> = self.temp_ns[&id]
                    .children
                    .values()
                    .copied()
                    .filter(|child| self.temp_ns.contains_key(child))
                    .collect();
                for child in child_ns {
                    stack.push((child, false));
                }
                continue;
            }
            let temp = self.temp_ns.remove(&id).expect("checked above");
            let mut children: Vec<DirChild> = Vec::with_capacity(temp.children.len());
            let mut subdirs = 0u32;
            for (name, child_id) in temp.children {
                if let Some(child) = self.out_nodes.get(&child_id) {
                    if child.is_dir() {
                        subdirs = subdirs.saturating_add(1);
                    }
                    children.push(DirChild {
                        name: name.into_boxed_str(),
                        node: Arc::clone(child),
                    });
                }
            }
            let version = dir_version(children.iter().map(|c| (c.name.as_ref(), c.node.version)));
            let node = Arc::new(Node {
                id,
                parent: temp.parent,
                mtime: temp.mtime,
                version,
                body: NodeBody::NsDir(NsDirBody {
                    ns: temp.ns,
                    children,
                    nlink: 2u32.saturating_add(subdirs),
                }),
            });
            self.out_nodes.insert(id, node);
        }
    }
}

/// One frame of the iterative template builder.
struct TemplateFrame {
    oid: ObjectId,
    name: String,
    rel_len: usize,
    entries: Vec<TreeEntry>,
    next: usize,
    out: Vec<TemplateEntry>,
}

/// Builds or fetches the `Arc<TreeTemplate>` for `root_oid`, deduplicating every
/// git tree object through `cache`. Git objects are read without holding any
/// cache lock; cache insertion is a short map update.
fn tree_template(
    repo: &Repository,
    root_oid: ObjectId,
    cache: &RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
) -> Result<Arc<TreeTemplate>, Error> {
    if let Some(found) = lock_read_map(cache).get(&root_oid) {
        return Ok(Arc::clone(found));
    }

    let root_entries = repo.tree(root_oid).map_err(git_error)?;
    let mut stack = vec![TemplateFrame {
        oid: root_oid,
        name: String::new(),
        rel_len: 0,
        entries: root_entries,
        next: 0,
        out: Vec::new(),
    }];
    let mut sizes: HashMap<ObjectId, u64> = HashMap::new();
    let mut symlink_lens: HashMap<ObjectId, Option<u64>> = HashMap::new();

    loop {
        let is_done = stack
            .last()
            .is_some_and(|top| top.next >= top.entries.len());
        if is_done {
            let frame = stack.pop().expect("stack is not empty");
            let mut entries = frame.out;
            entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
            entries.dedup_by(|a, b| a.name == b.name);
            let version = dir_version(entries.iter().map(|e| (e.name.as_ref(), e.version)));
            let built = Arc::new(TreeTemplate {
                entries: entries.into_boxed_slice(),
                version,
            });
            let canonical = {
                let mut guard = lock_write_map(cache);
                Arc::clone(guard.entry(frame.oid).or_insert_with(|| Arc::clone(&built)))
            };
            match stack.last_mut() {
                Some(parent) => {
                    parent.out.push(TemplateEntry {
                        name: frame.name.into_boxed_str(),
                        kind: NodeKind::Dir,
                        mode: DIR_MODE,
                        size: DIR_SIZE,
                        version: canonical.version,
                        body: TemplateBody::Dir(canonical),
                    });
                    continue;
                }
                None => return Ok(canonical),
            }
        }

        let top = stack.last_mut().expect("stack is not empty");
        let entry = top.entries[top.next].clone();
        top.next += 1;
        if entry.kind == EntryKind::Gitlink {
            continue;
        }
        let Some(name) = usable_entry_name(&entry) else {
            continue;
        };
        let rel_len = top.rel_len + 1 + name.len();
        if rel_len > MAX_PATH_BYTES {
            continue;
        }

        match entry.kind {
            EntryKind::Dir => {
                let cached = lock_read_map(cache).get(&entry.id).cloned();
                if let Some(template) = cached {
                    top.out.push(TemplateEntry {
                        name: name.into(),
                        kind: NodeKind::Dir,
                        mode: DIR_MODE,
                        size: DIR_SIZE,
                        version: template.version,
                        body: TemplateBody::Dir(template),
                    });
                    continue;
                }
                let entries = repo.tree(entry.id).map_err(git_error)?;
                stack.push(TemplateFrame {
                    oid: entry.id,
                    name: name.to_owned(),
                    rel_len,
                    entries,
                    next: 0,
                    out: Vec::new(),
                });
            }
            EntryKind::File => {
                let size = match sizes.get(&entry.id) {
                    Some(size) => *size,
                    None => {
                        let size = repo.blob_size(entry.id).map_err(git_error)?;
                        sizes.insert(entry.id, size);
                        size
                    }
                };
                let mode = if entry.mode == EXEC_MODE {
                    EXEC_MODE
                } else {
                    FILE_MODE
                };
                top.out.push(TemplateEntry {
                    name: name.into(),
                    kind: NodeKind::File,
                    mode,
                    size,
                    version: entry_version(&entry.id, mode),
                    body: TemplateBody::Blob(entry.id),
                });
            }
            EntryKind::Symlink => {
                let target_len = match symlink_lens.get(&entry.id) {
                    Some(cached) => *cached,
                    None => {
                        let measured = symlink_target_len(repo, entry.id)?;
                        symlink_lens.insert(entry.id, measured);
                        measured
                    }
                };
                if let Some(size) = target_len {
                    top.out.push(TemplateEntry {
                        name: name.into(),
                        kind: NodeKind::Symlink,
                        mode: SYMLINK_MODE,
                        size,
                        version: entry_version(&entry.id, SYMLINK_MODE),
                        body: TemplateBody::Blob(entry.id),
                    });
                }
            }
            EntryKind::Gitlink => {}
        }
    }
}

/// Length of a usable symlink target, or `None` when the symlink cannot be
/// represented (over the size cap, empty or non-UTF-8 target).
fn symlink_target_len(repo: &Repository, oid: ObjectId) -> Result<Option<u64>, Error> {
    let size = repo.blob_size(oid).map_err(git_error)?;
    if size > MAX_BLOB_BYTES {
        return Ok(None);
    }
    let target = repo.blob(oid).map_err(git_error)?;
    let usable = std::str::from_utf8(target.as_slice()).is_ok_and(|t| !t.is_empty());
    Ok(usable.then(|| target.len()))
}

fn usable_entry_name(entry: &TreeEntry) -> Option<&str> {
    let name = std::str::from_utf8(&entry.name).ok()?;
    if !is_usable_name(name) || name == GIT_DIR_NAME {
        return None;
    }
    Some(name)
}

/// Computes a directory's `version` from its child names and child versions.
fn dir_version<'a>(children: impl Iterator<Item = (&'a str, u64)>) -> u64 {
    let mut hash = mix(FNV_OFFSET, b"gitmnt-dir-version");
    for (name, child_version) in children {
        hash = mix(hash, &(name.len() as u64).to_le_bytes());
        hash = mix(hash, name.as_bytes());
        hash = mix(hash, &child_version.to_le_bytes());
    }
    hash
}

/// Version of a non-directory entry derived from its object id and mode.
fn entry_version(oid: &ObjectId, mode: u32) -> u64 {
    mix(oid_change(oid), &mode.to_le_bytes())
}

fn lock_read_map<'a, K, V>(lock: &'a RwLock<HashMap<K, V>>) -> RwLockReadGuard<'a, HashMap<K, V>> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn lock_write_map<'a, K, V>(
    lock: &'a RwLock<HashMap<K, V>>,
) -> RwLockWriteGuard<'a, HashMap<K, V>> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn check_repo_path(path: &Path) -> Result<(), Error> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(Error::NotFound),
        Err(_) => Err(Error::Io),
    }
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

/// Whether `name` is a path component that can appear in the namespace.
fn is_usable_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && name.len() <= NAME_MAX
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
    mix(FNV_OFFSET, oid.as_bytes())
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
/// there is none.
fn snapshot_time(commits: &HashMap<ObjectId, Commit>) -> Timestamp {
    let secs = commits
        .values()
        .map(|commit| commit.time_secs)
        .max()
        .unwrap_or(0);
    Timestamp { secs, nanos: 0 }
}

/// The user and group id the snapshot reports.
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
fn git_error(err: gitmnt_git::Error) -> Error {
    match err {
        gitmnt_git::Error::UnsupportedHash => Error::NotSupported,
        _ => Error::Io,
    }
}

/// Maps an error of the git layer to the contract error of [`Snapshot::open`].
fn open_error(err: gitmnt_git::Error) -> Error {
    match err {
        gitmnt_git::Error::UnsupportedHash => Error::NotSupported,
        _ => Error::Io,
    }
}

/// Maps an error of the git layer to the contract error of `/rev/<sha>`.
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

#[cfg(test)]
mod model_tests {
    use super::*;
    use crate::invariants::{check_generation_invariants, check_invariants, check_invariants_at};
    use gitmnt_git::fixture::Fixture;

    struct GenerationView<'a> {
        snap: &'a Snapshot,
        generation: Arc<Generation>,
    }

    impl Vfs for GenerationView<'_> {
        fn root(&self) -> NodeId {
            ROOT
        }
        fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
            self.snap.parent_in(Some(&self.generation), node)
        }
        fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
            self.snap.lookup_in(Some(&self.generation), dir, name)
        }
        fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
            self.snap.getattr_in(Some(&self.generation), node)
        }
        fn readdir(
            &self,
            dir: NodeId,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Vec<DirEntry>, Error> {
            self.snap
                .readdir_in(Some(&self.generation), dir, after, limit)
        }
        fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
            self.snap.read_in(Some(&self.generation), node, offset, buf)
        }
        fn readlink(&self, node: NodeId) -> Result<String, Error> {
            self.snap.readlink_in(Some(&self.generation), node)
        }
        fn statfs(&self) -> StatFs {
            self.snap.statfs()
        }
        fn dir_version(&self, dir: NodeId) -> Option<u64> {
            let node = self.snap.get_node_in(Some(&self.generation), dir)?;
            node.is_dir().then_some(node.version)
        }
    }

    fn replace_child_in_ns(node: &Node, child_name: &str, new_child: &Arc<Node>) -> NsDirBody {
        let NodeBody::NsDir(old) = &node.body else {
            panic!("expected a namespace directory");
        };
        let mut children: Vec<DirChild> = old
            .children
            .iter()
            .map(|c| {
                if c.name.as_ref() == child_name {
                    DirChild {
                        name: c.name.clone(),
                        node: Arc::clone(new_child),
                    }
                } else {
                    DirChild {
                        name: c.name.clone(),
                        node: Arc::clone(&c.node),
                    }
                }
            })
            .collect();
        children.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let subdirs = children.iter().filter(|c| c.node.is_dir()).count() as u32;
        NsDirBody {
            ns: old.ns,
            children,
            nlink: 2u32.saturating_add(subdirs),
        }
    }

    fn ns_node(id: NodeId, parent: Option<NodeId>, mtime: Timestamp, body: NsDirBody) -> Arc<Node> {
        let version = dir_version(
            body.children
                .iter()
                .map(|c| (c.name.as_ref(), c.node.version)),
        );
        Arc::new(Node {
            id,
            parent,
            mtime,
            version,
            body: NodeBody::NsDir(body),
        })
    }

    fn some_real_file_entry(template: &TreeTemplate) -> TemplateEntry {
        for entry in &template.entries {
            if entry.kind == NodeKind::File {
                return TemplateEntry {
                    name: entry.name.clone(),
                    kind: entry.kind,
                    mode: entry.mode,
                    size: entry.size,
                    version: entry.version.wrapping_add(1),
                    body: match &entry.body {
                        TemplateBody::Blob(oid) => TemplateBody::Blob(*oid),
                        TemplateBody::Dir(t) => TemplateBody::Dir(Arc::clone(t)),
                    },
                };
            }
        }
        panic!("expected a regular file in template");
    }

    #[test]
    fn templates_are_shared_by_oid_across_paths() {
        let fixture = Fixture::new();
        let repo = Repository::open(fixture.repo_path()).expect("repo");
        let refs = repo.refs().expect("refs");
        assert!(refs.len() >= 2);
        // Pick two refs pointing at the same commit (heads/main and remotes/origin/main).
        let mut shared: Vec<&RefEntry> = Vec::new();
        for (i, a) in refs.iter().enumerate() {
            for b in &refs[i + 1..] {
                if a.space != b.space && a.commit == b.commit {
                    shared = vec![a, b];
                    break;
                }
            }
            if !shared.is_empty() {
                break;
            }
        }
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        if shared.len() == 2 {
            let a_root = walk_ref(&snap, shared[0]);
            let b_root = walk_ref(&snap, shared[1]);
            assert_ne!(a_root, b_root, "different paths have distinct NodeIds");
            let a_node = snap.get_node(a_root).unwrap();
            let b_node = snap.get_node(b_root).unwrap();
            let NodeBody::TreeDir(a_dir) = &a_node.body else {
                panic!("ref root is a TreeDir");
            };
            let NodeBody::TreeDir(b_dir) = &b_node.body else {
                panic!("ref root is a TreeDir");
            };
            assert!(
                Arc::ptr_eq(&a_dir.template, &b_dir.template),
                "identical git tree_oid shares one Arc<TreeTemplate>"
            );
        }

        let commit = repo.commit(refs[0].commit).unwrap();
        let t1 = tree_template(&repo, commit.tree, &snap.templates).unwrap();
        let t2 = tree_template(&repo, commit.tree, &snap.templates).unwrap();
        assert!(Arc::ptr_eq(&t1, &t2));
    }

    fn walk_ref(snap: &Snapshot, entry: &RefEntry) -> NodeId {
        let space = match entry.space {
            RefSpace::Heads => "heads",
            RefSpace::Tags => "tags",
            RefSpace::Remotes => "remotes",
        };
        let mut node = snap.lookup(snap.root(), space).unwrap();
        for seg in std::str::from_utf8(&entry.name).unwrap().split('/') {
            node = snap.lookup(node, seg).unwrap();
        }
        node
    }

    #[test]
    fn generation_overlay_keeps_old_nodes_and_directory_versions_track_children() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");

        let root = snap.root();
        let remotes = snap.lookup(root, "remotes").expect("remotes");
        let origin = snap.lookup(remotes, "origin").expect("origin");
        let old_main = snap.lookup(origin, "main").expect("old origin/main");
        let old_main_node = snap.get_node(old_main).unwrap();
        let old_main_attr = old_main_node.attr(snap.uid, snap.gid);
        let old_template = match &old_main_node.body {
            NodeBody::TreeDir(d) => Arc::clone(&d.template),
            _ => panic!("origin/main must be a git tree"),
        };

        // A small tree template with one real file entry whose version differs from the old tree's.
        let file_entry = some_real_file_entry(&old_template);
        let new_version = dir_version([(file_entry.name.as_ref(), file_entry.version)].into_iter());
        let small_template = Arc::new(TreeTemplate {
            entries: vec![file_entry].into_boxed_slice(),
            version: new_version,
        });

        let tags = snap.lookup(root, "tags").expect("tags");
        let tags_change_before = snap.getattr(tags).unwrap().change;

        let prev_gen = snap.generation.load_full();
        let new_leaf_id = snap.alloc_id();
        assert_ne!(new_leaf_id, old_main);
        let new_leaf = Arc::new(Node {
            id: new_leaf_id,
            parent: Some(origin),
            mtime: Timestamp {
                secs: 999,
                nanos: 0,
            },
            version: small_template.version,
            body: NodeBody::TreeDir(TreeDirBody::new(
                small_template,
                "/remotes/origin/main".len(),
            )),
        });

        let origin_node = snap.get_node(origin).unwrap();
        let new_origin = ns_node(
            origin,
            origin_node.parent,
            origin_node.mtime,
            replace_child_in_ns(&origin_node, "main", &new_leaf),
        );
        let remotes_node = snap.get_node(remotes).unwrap();
        let new_remotes = ns_node(
            remotes,
            remotes_node.parent,
            remotes_node.mtime,
            replace_child_in_ns(&remotes_node, "origin", &new_origin),
        );
        let root_node = snap.get_node(root).unwrap();
        let new_root_node = ns_node(
            ROOT,
            None,
            root_node.mtime,
            replace_child_in_ns(&root_node, "remotes", &new_remotes),
        );

        let root_change_before = snap.getattr(root).unwrap().change;
        let remotes_change_before = snap.getattr(remotes).unwrap().change;

        let mut delta = HashMap::new();
        delta.insert(new_leaf_id, Arc::clone(&new_leaf));
        delta.insert(origin, Arc::clone(&new_origin));
        delta.insert(remotes, Arc::clone(&new_remotes));
        delta.insert(ROOT, Arc::clone(&new_root_node));
        snap.install_generation(delta);

        let next_gen = snap.generation.load_full();
        let prev_view = GenerationView {
            snap: &snap,
            generation: Arc::clone(&prev_gen),
        };
        let next_view = GenerationView {
            snap: &snap,
            generation: Arc::clone(&next_gen),
        };

        assert_eq!(next_view.lookup(origin, "main"), Ok(new_leaf_id));
        assert_eq!(prev_view.lookup(origin, "main"), Ok(old_main));
        assert_eq!(next_view.getattr(old_main), Ok(old_main_attr));
        assert_ne!(snap.getattr(root).unwrap().change, root_change_before);
        assert_eq!(
            snap.dir_version(root),
            Some(snap.getattr(root).unwrap().change)
        );
        assert_ne!(snap.getattr(remotes).unwrap().change, remotes_change_before);
        assert_eq!(snap.getattr(tags).unwrap().change, tags_change_before);

        check_invariants(&snap).expect("invariants hold after swap");
        check_invariants_at(&next_view, new_leaf_id).expect("new subtree invariants");
        check_generation_invariants(&prev_view, &next_view).expect("cross-generation invariants");

        // Many further swaps compact the overlay chain; the pinned old generation stays alive.
        for _ in 0..12 {
            let mut extra_delta = HashMap::new();
            let extra_id = snap.alloc_id();
            extra_delta.insert(
                extra_id,
                Arc::new(Node {
                    id: extra_id,
                    parent: Some(root),
                    mtime: root_node.mtime,
                    version: 1,
                    body: NodeBody::NsDir(NsDirBody {
                        ns: Ns::Bucket,
                        children: Vec::new(),
                        nlink: 2,
                    }),
                }),
            );
            snap.install_generation(extra_delta);
            assert!(snap.generation.load().chain_len() <= MAX_GENERATION_DEPTH);
        }

        assert_eq!(prev_view.lookup(origin, "main"), Ok(old_main));
        assert_eq!(prev_view.getattr(old_main), Ok(old_main_attr));
        assert_eq!(snap.getattr(old_main), Ok(old_main_attr));
        check_invariants(&snap).expect("invariants hold after compaction");
        let final_view = GenerationView {
            snap: &snap,
            generation: snap.generation.load_full(),
        };
        check_generation_invariants(&prev_view, &final_view)
            .expect("cross-generation invariants after compaction");
    }

    fn first_file_node(snap: &Snapshot) -> NodeId {
        let heads = snap.lookup(snap.root(), "heads").unwrap();
        for e in snap.readdir(heads, None, usize::MAX).unwrap() {
            if let Ok(entries) = snap.readdir(e.id, None, usize::MAX)
                && let Some(f) = entries.into_iter().find(|e| e.attr.kind == NodeKind::File)
            {
                return f.id;
            }
        }
        panic!("fixture must have a file directly inside a branch");
    }

    #[test]
    fn cross_generation_checker_rejects_reused_file_node_id() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let prev_gen = snap.generation.load_full();
        let file_id = first_file_node(&snap);
        let file_node = snap.get_node(file_id).unwrap();

        let fake = Arc::new(Node {
            id: file_id,
            parent: file_node.parent,
            mtime: file_node.mtime,
            version: file_node.version.wrapping_add(12345),
            body: NodeBody::Blob {
                oid: ObjectId::from_hex("0000000000000000000000000000000000000002").unwrap(),
                size: file_node.attr(snap.uid, snap.gid).size + 1,
                kind: NodeKind::File,
                mode: FILE_MODE,
            },
        });
        let mut delta = HashMap::new();
        delta.insert(file_id, fake);
        let next_gen = Arc::new(Generation {
            prev: Some(prev_gen.clone()),
            delta,
        });

        let prev_view = GenerationView {
            snap: &snap,
            generation: prev_gen,
        };
        let next_view = GenerationView {
            snap: &snap,
            generation: next_gen,
        };
        assert!(check_generation_invariants(&prev_view, &next_view).is_err());
    }

    #[test]
    fn cross_generation_checker_rejects_change_mismatch() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let prev_gen = snap.generation.load_full();
        let root_node = snap.get_node(snap.root()).unwrap();
        let prev_view = GenerationView {
            snap: &snap,
            generation: Arc::clone(&prev_gen),
        };

        // 1. change changes while child set and child versions do not.
        let unchanged_body = unchanged_ns_body(&root_node);
        let root_with_new_version = Arc::new(Node {
            id: ROOT,
            parent: None,
            mtime: root_node.mtime,
            version: root_node.version.wrapping_add(1),
            body: NodeBody::NsDir(NsDirBody {
                ns: unchanged_body.ns,
                children: unchanged_body.children,
                nlink: unchanged_body.nlink,
            }),
        });
        let mut delta1 = HashMap::new();
        delta1.insert(ROOT, root_with_new_version);
        let next1 = GenerationView {
            snap: &snap,
            generation: Arc::new(Generation {
                prev: Some(Arc::clone(&prev_gen)),
                delta: delta1,
            }),
        };
        assert!(check_generation_invariants(&prev_view, &next1).is_err());

        // 2. child version changes (new child node with a different version) but change does not.
        let mut swapped_children = unchanged_ns_body(&root_node);
        swapped_children.children[0].node = Arc::new(Node {
            id: swapped_children.children[0].node.id.wrapping_add(1_000_000),
            parent: Some(ROOT),
            mtime: swapped_children.children[0].node.mtime,
            version: swapped_children.children[0].node.version.wrapping_add(7),
            body: NodeBody::NsDir(NsDirBody {
                ns: Ns::Bucket,
                children: Vec::new(),
                nlink: 2,
            }),
        });
        let stale_version_root =
            ns_node_with_fixed_version(ROOT, root_node.mtime, swapped_children, root_node.version);
        let mut delta2 = HashMap::new();
        delta2.insert(ROOT, stale_version_root);
        let next2 = GenerationView {
            snap: &snap,
            generation: Arc::new(Generation {
                prev: Some(prev_gen),
                delta: delta2,
            }),
        };
        assert!(check_generation_invariants(&prev_view, &next2).is_err());
    }

    fn unchanged_ns_body(node: &Node) -> NsDirBody {
        match &node.body {
            NodeBody::NsDir(d) => NsDirBody {
                ns: d.ns,
                children: d
                    .children
                    .iter()
                    .map(|c| DirChild {
                        name: c.name.clone(),
                        node: Arc::clone(&c.node),
                    })
                    .collect(),
                nlink: d.nlink,
            },
            _ => unreachable!(),
        }
    }

    fn ns_node_with_fixed_version(
        id: NodeId,
        mtime: Timestamp,
        body: NsDirBody,
        version: u64,
    ) -> Arc<Node> {
        Arc::new(Node {
            id,
            parent: None,
            mtime,
            version,
            body: NodeBody::NsDir(body),
        })
    }

    #[test]
    fn concurrent_swaps_and_materialization_keep_reads_consistent() {
        let fixture = Fixture::new();
        let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
        let root = snap.root();
        let head_hex = fixture.rev_parse("main");

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for i in 0..200 {
                    let mut delta = HashMap::new();
                    let extra = snap.alloc_id();
                    delta.insert(
                        extra,
                        Arc::new(Node {
                            id: extra,
                            parent: Some(root),
                            mtime: Timestamp { secs: i, nanos: 0 },
                            version: i as u64 + 1,
                            body: NodeBody::NsDir(NsDirBody {
                                ns: Ns::Bucket,
                                children: Vec::new(),
                                nlink: 2,
                            }),
                        }),
                    );
                    snap.install_generation(delta);
                    if i % 40 == 0 {
                        // Build a real /rev subtree concurrently with readers.
                        let _ = snap.lookup(snap.lookup(root, "rev").unwrap(), &head_hex);
                    }
                }
            });
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let heads = snap.lookup(root, "heads").unwrap();
                        for _ in 0..100 {
                            let entries = snap.readdir(heads, None, usize::MAX).unwrap();
                            for e in entries {
                                assert_eq!(snap.getattr(e.id).unwrap(), e.attr);
                                assert_eq!(snap.lookup(heads, &e.name).unwrap(), e.id);
                            }
                        }
                    })
                })
                .collect();
            writer.join().unwrap();
            for reader in readers {
                reader.join().unwrap();
            }
        });
        check_invariants(snap.as_ref()).expect("invariants after concurrent stress");
    }

    #[test]
    fn concurrent_generation_writers_do_not_lose_deltas() {
        const WRITERS: usize = 4;
        const PER_WRITER: usize = 100;

        let fixture = Fixture::new();
        let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
        let root = snap.root();
        let count_before = snap.node_count.load(Ordering::Relaxed);

        let shared_keys: Vec<NodeId> = (0..WRITERS).map(|_| snap.alloc_id()).collect();
        let allocated = Arc::new(Mutex::new(Vec::new()));

        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let snap = Arc::clone(&snap);
                    let allocated = Arc::clone(&allocated);
                    let shared_key = shared_keys[w];
                    scope.spawn(move || {
                        for i in 0..PER_WRITER {
                            let id = snap.alloc_id();
                            allocated.lock().unwrap().push(id);
                            let make_node = |id: NodeId, version: u64| {
                                Arc::new(Node {
                                    id,
                                    parent: Some(root),
                                    mtime: Timestamp { secs: 1, nanos: 0 },
                                    version,
                                    body: NodeBody::NsDir(NsDirBody {
                                        ns: Ns::Bucket,
                                        children: Vec::new(),
                                        nlink: 2,
                                    }),
                                })
                            };
                            let mut delta = HashMap::new();
                            delta.insert(id, make_node(id, 1));
                            delta.insert(shared_key, make_node(shared_key, i as u64 + 1));
                            snap.install_generation(delta);
                        }
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap();
            }
        });

        for id in allocated.lock().unwrap().iter() {
            assert_eq!(snap.get_node(*id).map(|node| node.id), Some(*id));
        }
        for key in shared_keys {
            assert!(snap.get_node(key).is_some());
        }
        assert_eq!(
            snap.node_count.load(Ordering::Relaxed) - count_before,
            (WRITERS * PER_WRITER + WRITERS) as u64
        );
        assert!(snap.generation.load().chain_len() <= MAX_GENERATION_DEPTH);
        check_invariants(snap.as_ref()).expect("invariants after concurrent writers");
    }

    #[test]
    fn readdir_reads_one_generation_during_concurrent_swaps() {
        const CHILDREN: usize = 256;
        const SWAPS: usize = 2000;

        let fixture = Fixture::new();
        let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
        let root = snap.root();
        let bucket_id = snap.alloc_id();
        let mtime = Timestamp { secs: 1, nanos: 0 };

        let child_ids: Vec<NodeId> = (0..CHILDREN).map(|_| snap.alloc_id()).collect();
        let delta_for = move |version: u64| {
            let mut delta = HashMap::new();
            let children: Vec<DirChild> = child_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| {
                    let node = Arc::new(Node {
                        id,
                        parent: Some(bucket_id),
                        mtime,
                        version,
                        body: NodeBody::NsDir(NsDirBody {
                            ns: Ns::Bucket,
                            children: Vec::new(),
                            nlink: 2,
                        }),
                    });
                    delta.insert(id, Arc::clone(&node));
                    DirChild {
                        name: format!("c{i:04}").into_boxed_str(),
                        node,
                    }
                })
                .collect();
            let bucket = ns_node(
                bucket_id,
                Some(root),
                mtime,
                NsDirBody {
                    ns: Ns::Bucket,
                    children,
                    nlink: 2u32.saturating_add(CHILDREN as u32),
                },
            );
            delta.insert(bucket_id, bucket);
            delta
        };

        snap.install_generation(delta_for(1));
        let stop = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for version in 2..=(SWAPS as u64) {
                    snap.install_generation(delta_for(version));
                }
                stop.store(true, Ordering::Relaxed);
            });
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        while !stop.load(Ordering::Relaxed) {
                            let entries = snap.readdir(bucket_id, None, usize::MAX).unwrap();
                            assert_eq!(entries.len(), CHILDREN);
                            assert!(
                                entries
                                    .iter()
                                    .all(|e| e.attr.change == entries[0].attr.change),
                                "readdir mixed child versions from different generations: {:?}",
                                entries.iter().map(|e| e.attr.change).collect::<Vec<_>>()
                            );
                        }
                    })
                })
                .collect();
            writer.join().unwrap();
            for reader in readers {
                reader.join().unwrap();
            }
        });
    }

    #[test]
    fn tree_dir_nlink_counts_only_children_that_fit_the_path_limit() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let mtime = Timestamp { secs: 1, nanos: 0 };

        let sub_template = Arc::new(TreeTemplate {
            entries: Box::new([]),
            version: 42,
        });
        let dir_entry = |name: &str| TemplateEntry {
            name: name.into(),
            kind: NodeKind::Dir,
            mode: DIR_MODE,
            size: DIR_SIZE,
            version: sub_template.version,
            body: TemplateBody::Dir(Arc::clone(&sub_template)),
        };
        let repo = Repository::open(fixture.repo_path()).expect("repo");
        let refs = repo.refs().expect("refs");
        let commit = repo.commit(refs[0].commit).expect("commit");
        let branch_template = tree_template(&repo, commit.tree, &snap.templates).expect("template");
        let mut file_entry = some_real_file_entry(&branch_template);
        file_entry.name = "f".into();

        let entries = vec![dir_entry("a"), file_entry, dir_entry("long_dir")];
        let template = Arc::new(TreeTemplate {
            version: dir_version(entries.iter().map(|e| (e.name.as_ref(), e.version))),
            entries: entries.into_boxed_slice(),
        });

        // At this path "a" fits within MAX_PATH_BYTES but "long_dir" does not.
        let path_len = MAX_PATH_BYTES - 6;
        let deep_id = snap.alloc_id();
        let deep_dir = Arc::new(Node {
            id: deep_id,
            parent: Some(snap.root()),
            mtime,
            version: template.version,
            body: NodeBody::TreeDir(TreeDirBody::new(Arc::clone(&template), path_len)),
        });
        let mut delta = HashMap::new();
        delta.insert(deep_id, deep_dir);
        snap.install_generation(delta);

        let before = snap.getattr(deep_id).unwrap();
        assert_eq!(before.nlink, 3, "only one subdir fits under MAX_PATH_BYTES");

        let listed = snap.readdir(deep_id, None, usize::MAX).unwrap();
        let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a", "f"]);
        assert_eq!(snap.getattr(deep_id).unwrap(), before);
        check_invariants_at(&snap, deep_id).expect("invariants on capped directory");

        // The same shared template at a shallower path exposes both subdirs.
        let shallow_id = snap.alloc_id();
        let shallow_dir = Arc::new(Node {
            id: shallow_id,
            parent: Some(snap.root()),
            mtime,
            version: template.version,
            body: NodeBody::TreeDir(TreeDirBody::new(template, 8)),
        });
        let mut delta = HashMap::new();
        delta.insert(shallow_id, shallow_dir);
        snap.install_generation(delta);
        assert_eq!(snap.getattr(shallow_id).unwrap().nlink, 4);
    }

    #[test]
    fn total_files_counts_distinct_nodes_across_overlays_and_materialization() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let root = snap.root();
        let mtime = Timestamp { secs: 1, nanos: 0 };

        let initial_total = snap.statfs().total_files;
        let root_node = snap.get_node(root).unwrap();
        for _ in 0..(MAX_GENERATION_DEPTH * 4) {
            let overlaid_root = ns_node(ROOT, None, root_node.mtime, unchanged_ns_body(&root_node));
            let mut delta = HashMap::new();
            delta.insert(ROOT, overlaid_root);
            snap.install_generation(delta);
        }
        assert_eq!(
            snap.statfs().total_files,
            initial_total,
            "re-installing an existing NodeId does not add a node"
        );

        // A new container id is counted once, even when overlaid and compacted many times.
        let extra_id = snap.alloc_id();
        for round in 0..(MAX_GENERATION_DEPTH * 4) {
            let extra = Arc::new(Node {
                id: extra_id,
                parent: Some(root),
                mtime,
                version: round as u64 + 1,
                body: NodeBody::NsDir(NsDirBody {
                    ns: Ns::Bucket,
                    children: Vec::new(),
                    nlink: 2,
                }),
            });
            let overlaid_root = ns_node(ROOT, None, root_node.mtime, unchanged_ns_body(&root_node));
            let mut delta = HashMap::new();
            delta.insert(ROOT, overlaid_root);
            delta.insert(extra_id, extra);
            snap.install_generation(delta);
            assert_eq!(snap.statfs().total_files, initial_total + 1);
        }

        // Materialising a git tree directory's children counts each new node once.
        let repo = Repository::open(fixture.repo_path()).expect("repo");
        let refs = repo.refs().expect("refs");
        let branch_root = walk_ref(&snap, &refs[0]);
        assert!(matches!(
            snap.get_node(branch_root).unwrap().body,
            NodeBody::TreeDir(_)
        ));
        let total_before_readdir = snap.statfs().total_files;
        let listed = snap.readdir(branch_root, None, usize::MAX).unwrap();
        assert_eq!(
            snap.statfs().total_files,
            total_before_readdir + listed.len() as u64
        );
        snap.readdir(branch_root, None, usize::MAX).unwrap();
        assert_eq!(
            snap.statfs().total_files,
            total_before_readdir + listed.len() as u64
        );
    }

    #[test]
    fn unreferenced_materialized_nodes_are_reclaimed_with_generations() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let repo = Repository::open(fixture.repo_path()).expect("repo");
        let refs = repo.refs().expect("refs");
        let mtime = Timestamp { secs: 1, nanos: 0 };
        let branch_id = walk_ref(&snap, &refs[0]);

        let listed = snap.readdir(branch_id, None, usize::MAX).unwrap();
        assert!(!listed.is_empty(), "fixture branch is not empty");
        let mut old_ids: Vec<NodeId> = listed.iter().map(|e| e.id).collect();
        let mut weak_nodes: Vec<std::sync::Weak<Node>> = old_ids
            .iter()
            .map(|&id| Arc::downgrade(&snap.get_node(id).unwrap()))
            .collect();
        if let Some(subdir) = listed.iter().find(|e| e.attr.kind == NodeKind::Dir) {
            let sub_listed = snap.readdir(subdir.id, None, usize::MAX).unwrap();
            for e in sub_listed {
                weak_nodes.push(Arc::downgrade(&snap.get_node(e.id).unwrap()));
                old_ids.push(e.id);
            }
        }
        assert!(old_ids.iter().all(|&id| snap.getattr(id).is_ok()));

        let prev_gen = snap.generation.load_full();

        let replacement = {
            let branch_node = snap.get_node(branch_id).unwrap();
            let (template, path_len, parent) = match &branch_node.body {
                NodeBody::TreeDir(d) => (Arc::clone(&d.template), d.path_len, branch_node.parent),
                _ => panic!("ref root must be a TreeDir"),
            };
            Arc::new(Node {
                id: branch_id,
                parent,
                mtime,
                version: template.version,
                body: NodeBody::TreeDir(TreeDirBody::new(template, path_len)),
            })
        };
        let mut delta = HashMap::new();
        delta.insert(branch_id, Arc::clone(&replacement));
        // Point every namespace ancestor at the replacement node too: `DirChild`
        // holds `Arc<Node>`, so only overlaying the whole root-to-leaf container
        // path detaches the old branch node from the current generation.
        let mut child = Arc::clone(&replacement);
        loop {
            let parent_id = child.parent.unwrap();
            let parent_node = snap.get_node(parent_id).unwrap();
            let (grand_parent, mtime_of_parent, child_name) = match &parent_node.body {
                NodeBody::NsDir(d) => (
                    parent_node.parent,
                    parent_node.mtime,
                    d.children
                        .iter()
                        .find(|c| c.node.id == child.id)
                        .expect("child listed in container")
                        .name
                        .clone(),
                ),
                _ => panic!("branch ancestor must be an NsDir"),
            };
            let new_parent = ns_node(
                parent_id,
                grand_parent,
                mtime_of_parent,
                replace_child_in_ns(&parent_node, &child_name, &child),
            );
            delta.insert(parent_id, Arc::clone(&new_parent));
            child = new_parent;
            if parent_id == ROOT {
                break;
            }
        }
        drop(child);
        drop(replacement);
        snap.install_generation(delta);
        assert_eq!(
            snap.readdir(branch_id, None, usize::MAX).unwrap().len(),
            listed.len()
        );

        let dummy_delta = |version: u64| {
            let id = snap.alloc_id();
            let node = Arc::new(Node {
                id,
                parent: Some(snap.root()),
                mtime,
                version,
                body: NodeBody::NsDir(NsDirBody {
                    ns: Ns::Bucket,
                    children: Vec::new(),
                    nlink: 2,
                }),
            });
            let mut delta = HashMap::new();
            delta.insert(id, node);
            delta
        };

        for round in 0..(MAX_GENERATION_DEPTH * 2 + 8) {
            snap.install_generation(dummy_delta(round as u64 + 1));
        }
        for &id in &old_ids {
            assert!(
                snap.get_node_in(Some(&prev_gen), id).is_some(),
                "nodes of a live pinned generation must stay resolvable"
            );
        }

        drop(prev_gen);
        for round in 0..2_000u64 {
            if weak_nodes.iter().all(|w| w.upgrade().is_none()) {
                break;
            }
            snap.install_generation(dummy_delta(round + 100));
        }

        assert!(
            weak_nodes.iter().all(|w| w.upgrade().is_none()),
            "nodes of a dropped generation must be freed, not kept alive by the slab"
        );
        for &id in &old_ids {
            assert_eq!(snap.getattr(id), Err(Error::Stale));
        }
        assert_eq!(
            snap.readdir(branch_id, None, usize::MAX).unwrap().len(),
            listed.len()
        );
    }

    #[test]
    fn alloc_id_never_wraps_to_root_or_hands_out_max() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");

        // Even a zero counter never hands out ROOT.
        snap.next_id.store(0, Ordering::Relaxed);
        assert_ne!(snap.alloc_id(), ROOT);

        // The last allocatable id is u64::MAX - 1; afterwards the counter
        // saturates at u64::MAX instead of wrapping around to 0.
        snap.next_id.store(u64::MAX - 1, Ordering::Relaxed);
        assert_eq!(snap.alloc_id(), u64::MAX - 1);
        let exhausted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| snap.alloc_id()));
        assert!(exhausted.is_err(), "exhausted NodeId space must not wrap");
        assert_eq!(snap.next_id.load(Ordering::Relaxed), u64::MAX);
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| snap.alloc_id()));
        assert!(again.is_err(), "counter stays saturated on further calls");
    }

    #[test]
    fn slab_rejects_ids_that_do_not_fit_segment_index_usize() {
        let slab = NodeSlab::new();
        let node = Arc::new(Node {
            id: 1,
            parent: Some(ROOT),
            mtime: Timestamp { secs: 1, nanos: 0 },
            version: 1,
            body: NodeBody::NsDir(NsDirBody {
                ns: Ns::Bucket,
                children: Vec::new(),
                nlink: 2,
            }),
        });
        slab.insert(1, node);
        assert!(slab.get(1).is_some());
        assert!(slab.get(ROOT).is_none());
        assert!(slab.get(u64::MAX).is_none());
        assert!(slab.get(SLAB_SEGMENT_SIZE + 1).is_none());
        // Would alias slot 0 if seg_idx were truncated to 32-bit usize.
        let wide = SLAB_SEGMENT_SIZE * (1u64 << 32) + 1;
        assert!(slab.get(wide).is_none());
    }

    #[test]
    fn rev_lookup_through_pinned_view_resolves_in_that_view() {
        let fixture = Fixture::new();
        let snap = Snapshot::open(fixture.repo_path()).expect("open");
        let hex = fixture.rev_parse("main");

        let prev_gen = snap.generation.load_full();
        let view = GenerationView {
            snap: &snap,
            generation: prev_gen,
        };

        let rev_dir = view.lookup(snap.root(), "rev").expect("rev dir");
        let rev_root = view
            .lookup(rev_dir, &hex)
            .expect("resolve /rev via pinned view");

        let attr = view
            .getattr(rev_root)
            .expect("rev root must resolve in the same view that looked it up");
        assert_eq!(attr.kind, NodeKind::Dir);
        let entries = view
            .readdir(rev_root, None, usize::MAX)
            .expect("readdir rev root");
        assert!(!entries.is_empty());
        for entry in &entries {
            assert_eq!(view.lookup(rev_root, &entry.name), Ok(entry.id));
            assert_eq!(view.getattr(entry.id).unwrap(), entry.attr);
        }
        assert_eq!(snap.getattr(rev_root).unwrap(), attr);

        // The /rev root stays alive across generation churn and compaction.
        for i in 0..(MAX_GENERATION_DEPTH * 3) {
            let _ = snap.lookup(snap.lookup(snap.root(), "rev").unwrap(), &hex);
            let extra_id = snap.alloc_id();
            let mut delta = HashMap::new();
            delta.insert(
                extra_id,
                Arc::new(Node {
                    id: extra_id,
                    parent: Some(snap.root()),
                    mtime: Timestamp {
                        secs: i as i64,
                        nanos: 0,
                    },
                    version: i as u64 + 1,
                    body: NodeBody::NsDir(NsDirBody {
                        ns: Ns::Bucket,
                        children: Vec::new(),
                        nlink: 2,
                    }),
                }),
            );
            snap.install_generation(delta);
        }
        assert_eq!(view.getattr(rev_root), Ok(attr));
        assert_eq!(snap.getattr(rev_root), Ok(attr));
    }
}
