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
//! Tree structure is shared by git object id: each git `tree` object is parsed
//! lazily and shallowly (one tree object per template, never recursively) into
//! an immutable `TreeTemplate` shared between all refs and paths that reference
//! it. Per-path nodes are thin records carrying only path-, ref- and
//! generation-specific state (`NodeId`, `parent`, `mtime`, `version`) plus a
//! `tree_oid`. Opening a snapshot reads no tree objects at all; a directory's
//! template is loaded on first access, and file sizes / symlink target checks
//! for a directory are computed once on its first `lookup`/`readdir` and then
//! materialised into thin children. Blobs are read on demand.
//!
//! A snapshot is immutable within a generation; generations are ordered and a
//! new generation is published with a single pointer store while older
//! generations stay alive through `Arc` refcount for handles that still hold
//! their nodes. A `NodeId` is never reused for different content, within or
//! across generations.
//!
//! Namespace construction is iterative and template building reads one `tree`
//! object without recursing, so a hostile repository can nest directories
//! deeply while recursion depth never depends on repository content.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    Arc, Mutex, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
};

use arc_swap::ArcSwap;
use gitmnt_git::{Blob, Commit, ObjectId, RefEntry, RefSpace, Repository};

use crate::{Attr, DirEntry, Error, NAME_MAX, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs};

mod blob_cache;
mod model;
mod namespace;
mod slab;
mod template;

#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod parent_tests;
#[cfg(test)]
mod refresh_tests;

use blob_cache::BlobCache;
use model::{
    DirChild, Node, NodeBody, Ns, TemplateBody, TreeChildren, TreeDirBody, child_path_len,
};
use namespace::{NamespaceBuilder, build_remotes_delta};
use slab::{Generation, NodeSlab};
use template::{Enriched, TreeTemplate, mix, oid_change, tree_template, tree_version};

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
const MAX_GENERATION_DEPTH: usize = 3;
/// Base-2 logarithm of the number of node slots in one slab segment.
const SLAB_SEGMENT_BITS: u32 = 13;
/// Number of node slots in one slab segment.
const SLAB_SEGMENT_SIZE: u64 = 1 << SLAB_SEGMENT_BITS;
/// Slab slots inspected for unreferenced entries per published generation.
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

/// A read-only snapshot of a git repository, exposed as a [`Vfs`].
///
/// Opening a snapshot pins refs and builds only thin namespace and ref-root
/// nodes (without reading any git tree objects); a git tree's shallow template
/// is loaded on first access to its directory and its children are materialised
/// from that template on first `lookup`/`readdir`.
/// Every [`Vfs`] method pins one current generation for its node lookups, so a
/// single call never mixes nodes from two generations.
pub struct Snapshot {
    repo: ArcSwap<Repository>,
    epoch: u64,
    uid: u32,
    gid: u32,
    rev_dir: NodeId,
    remotes_dir: NodeId,
    has_remotes_ns: bool,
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
    remotes_tips: Mutex<HashMap<Vec<u8>, ObjectId>>,
    remotes_refresh_lock: Mutex<()>,
    self_ref: OnceLock<Weak<Snapshot>>,
}

impl Snapshot {
    /// Opens the repository at `path` and pins its refs.
    ///
    /// A ref that cannot be represented is skipped rather than failing the
    /// whole open. Git trees are read lazily, never during open.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotFound`] when `path` does not exist, with
    /// [`Error::NotSupported`] when the repository hashes objects with anything
    /// but SHA-1, and with [`Error::Io`] when the path is not a readable git
    /// repository. No git tree is read, so a missing or damaged `tree` object
    /// does not fail the open: it surfaces later as [`Error::Io`] from the
    /// first operation that needs that directory's tree.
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
        let mut builder = NamespaceBuilder::new();
        builder.build_namespace(&refs, &commits, mtime)?;
        let rev_dir = builder.rev_dir();
        let remotes_dir = builder.remotes_dir();
        builder.finalize_namespace();
        let next_id = builder.next_id;
        let out_nodes = builder.out_nodes;
        let node_count = out_nodes.len() as u64;
        let remotes_tips: HashMap<Vec<u8>, ObjectId> = refs
            .iter()
            .filter(|entry| entry.space == RefSpace::Remotes)
            .map(|entry| (entry.name.clone(), entry.commit))
            .collect();

        Ok(Self {
            repo: ArcSwap::new(Arc::new(repo)),
            epoch,
            uid,
            gid,
            rev_dir,
            remotes_dir,
            has_remotes_ns: true,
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
            remotes_tips: Mutex::new(remotes_tips),
            remotes_refresh_lock: Mutex::new(()),
            self_ref: OnceLock::new(),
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
    /// [`Error::Io`] when `path` is not a readable git repository. The tree of
    /// `commit` is read lazily on first access, so a missing or damaged root
    /// `tree` object does not fail the open: it surfaces later as [`Error::Io`]
    /// from the first operation that needs it.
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
        let root = Arc::new(Node {
            id: ROOT,
            parent: None,
            mtime,
            version: tree_version(commit.tree),
            body: NodeBody::TreeDir(TreeDirBody::new(commit.tree, 0)),
        });
        let mut delta = HashMap::new();
        delta.insert(ROOT, root);

        Ok(Self {
            repo: ArcSwap::new(Arc::new(repo)),
            epoch: oid_change(&commit.id),
            uid,
            gid,
            rev_dir: ROOT,
            remotes_dir: ROOT,
            has_remotes_ns: false,
            generation: ArcSwap::new(Arc::new(Generation { prev: None, delta })),
            materialized: NodeSlab::new(),
            next_id: AtomicU64::new(1),
            node_count: AtomicU64::new(1),
            templates,
            rev_roots: RwLock::new(HashMap::new()),
            blobs: Mutex::new(BlobCache::new()),
            remotes_tips: Mutex::new(HashMap::new()),
            remotes_refresh_lock: Mutex::new(()),
            self_ref: OnceLock::new(),
        })
    }

    /// Identifier of this snapshot: a hash of the pinned refs.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Binds the `Arc<Snapshot>` that owns this snapshot so [`Vfs::generation_view`]
    /// can hand out pinned generation handles. Called once by the mount owner
    /// before serving requests; idempotent.
    pub fn bind_arc(self: &Arc<Self>) {
        let _ = self.self_ref.set(Arc::downgrade(self));
    }

    /// Publishes remote-tracking refs fetched by the caller as a new generation
    /// that replaces only `/remotes`, after storing `repo` as the repository
    /// handle used for subsequent object database reads.
    ///
    /// Returns `Ok(false)` without touching the generation when the remote
    /// tips did not change or this is a `--rev` snapshot. Older generations
    /// stay reachable through `Arc<Generation>` and `PinnedSnapshot` views;
    /// unpinned lookups of superseded `/remotes` `NodeId`s keep resolving until
    /// compaction (`MAX_GENERATION_DEPTH` overlays) drops them from the current
    /// generation, after which they return `Stale`. `NodeId`s of moved branches
    /// are never reused for their new content.
    pub fn refresh_remotes(&self, repo: Repository) -> Result<bool, Error> {
        if !self.has_remotes_ns {
            return Ok(false);
        }
        let _guard = self
            .remotes_refresh_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let refs: Vec<RefEntry> = repo
            .refs()
            .map_err(git_error)?
            .into_iter()
            .filter(|entry| entry.space == RefSpace::Remotes)
            .collect();
        let new_tips: HashMap<Vec<u8>, ObjectId> = refs
            .iter()
            .map(|entry| (entry.name.clone(), entry.commit))
            .collect();
        if *self
            .remotes_tips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == new_tips
        {
            return Ok(false);
        }

        let current = self.generation.load_full();
        let delta = build_remotes_delta(self.remotes_dir, &current, &repo, &refs, &|| {
            self.alloc_id()
        })?;
        self.repo.store(Arc::new(repo));
        self.install_generation(delta);
        *self
            .remotes_tips
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = new_tips;
        Ok(true)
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
    /// table and shrinks by pruned ids absent from the slab. Compaction flattens
    /// the chain and drops superseded `/remotes` nodes no longer reachable from
    /// the new `/remotes` (all non-`/remotes` keys are kept), so unpinned lookups
    /// of those pruned ids return `Stale` while older `Arc<Generation>` handles
    /// and `PinnedSnapshot` views keep their nodes alive. `/rev` roots do not use
    /// overlays, so `/remotes` hot-swap (#3) is the production caller alongside
    /// model tests.
    fn install_generation(&self, delta: HashMap<NodeId, Arc<Node>>) {
        // Set on every attempt, so after `rcu` returns they hold the winning ones.
        let added = Cell::new(0u64);
        let removed = Cell::new(0u64);
        self.generation.rcu(|current| {
            // Non-pruned ids never disappear from the chain, so a delta id missing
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
                removed.set(self.prune_superseded_remotes(&mut flat));
                Arc::new(Generation {
                    prev: None,
                    delta: flat,
                })
            } else {
                removed.set(0);
                Arc::new(Generation {
                    prev: Some(Arc::clone(current)),
                    delta: delta.clone(),
                })
            }
        });
        self.node_count.fetch_add(added.get(), Ordering::Relaxed);
        self.node_count.fetch_sub(removed.get(), Ordering::Relaxed);
        self.reap_materialized(REAP_SLOTS_PER_GENERATION);
    }

    /// Removes superseded `/remotes` nodes (no longer reachable from the new
    /// `/remotes` root) from a compacted generation's `flat` map. Every non-`/remotes`
    /// key (`ROOT`, `/heads`, `/tags`, `/rev` and unrelated overlay nodes) and every
    /// live `/remotes` node is kept. Returns how many removed ids were not also
    /// present in the slab, so `node_count` can subtract them exactly.
    fn prune_superseded_remotes(&self, flat: &mut HashMap<NodeId, Arc<Node>>) -> u64 {
        if !self.has_remotes_ns || !flat.contains_key(&self.remotes_dir) {
            return 0;
        }
        let remotes_dir = self.remotes_dir;
        let mut live = HashSet::new();
        let mut stack = vec![remotes_dir];
        while let Some(id) = stack.pop() {
            let Some(node) = flat.get(&id) else {
                continue;
            };
            if !live.insert(id) {
                continue;
            }
            if let NodeBody::NsDir(dir) = &node.body {
                stack.extend(dir.children.iter().map(|c| c.node.id));
            }
        }

        // Candidate `/remotes` ids are those whose `parent` chain in `flat`
        // reaches `remotes_dir`; nodes parented directly at ROOT are outside it.
        let mut superseded = Vec::new();
        for (&id, node) in flat.iter() {
            if id == ROOT || id == remotes_dir || live.contains(&id) {
                continue;
            }
            let mut parent = node.parent;
            let mut steps = 0usize;
            loop {
                match parent {
                    Some(p) if p == remotes_dir => {
                        superseded.push(id);
                        break;
                    }
                    Some(p) if steps < flat.len() => {
                        steps += 1;
                        parent = flat.get(&p).and_then(|n| n.parent);
                    }
                    _ => break,
                }
            }
        }

        let mut removed = 0u64;
        for id in superseded {
            if flat.remove(&id).is_some() && self.materialized.get(id).is_none() {
                removed += 1;
            }
        }
        removed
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
        let repo = self.repo.load_full();
        tree_template(&repo, tree_oid, &self.templates)
    }

    /// Link count of a `TreeDir` node, computed once from the child directory
    /// names of its shallow template (without reading child trees or blobs).
    fn tree_nlink(&self, dir: &TreeDirBody) -> Result<u32, Error> {
        if let Some(nlink) = dir.nlink.get() {
            return Ok(*nlink);
        }
        let template = self.template(dir.tree_oid)?;
        let nlink = template.nlink_at(dir.path_len);
        let _ = dir.nlink.set(nlink);
        Ok(*dir.nlink.get().expect("nlink just initialized"))
    }

    /// `Attr` of a node; fills `TreeDir` link counts before formatting.
    fn node_attr(&self, node: &Node) -> Result<Attr, Error> {
        let (kind, size, mode, nlink) = match &node.body {
            NodeBody::NsDir(d) => (NodeKind::Dir, DIR_SIZE, DIR_MODE, d.nlink),
            NodeBody::TreeDir(d) => (NodeKind::Dir, DIR_SIZE, DIR_MODE, self.tree_nlink(d)?),
            NodeBody::Blob {
                size, kind, mode, ..
            } => (*kind, *size, *mode, 1),
        };
        Ok(Attr {
            kind,
            size,
            mode,
            nlink,
            uid: self.uid,
            gid: self.gid,
            mtime: node.mtime,
            change: node.version,
        })
    }

    /// Children of a `TreeDir` node, materialised once per directory instance
    /// from its shared shallow template (loaded lazily on first access). The
    /// first materialisation reads blob sizes and symlink targets of this one
    /// directory only; subsequent calls hit `OnceLock` without touching git.
    fn tree_children<'n>(
        &self,
        node: &'n Node,
        dir: &'n TreeDirBody,
    ) -> Result<&'n TreeChildren, Error> {
        if dir.children.get().is_none() {
            let template = self.template(dir.tree_oid)?;
            let repo = self.repo.load_full();
            let enriched = template.enriched(&repo)?;
            let built = self.materialize_children(node.id, node.mtime, dir, &template, enriched);
            let _ = dir.children.set(built);
        }
        Ok(dir.children.get().expect("children just initialized"))
    }

    fn materialize_children(
        &self,
        dir_id: NodeId,
        mtime: Timestamp,
        dir: &TreeDirBody,
        template: &TreeTemplate,
        enriched: &Enriched,
    ) -> TreeChildren {
        let mut entries = Vec::with_capacity(template.raw.len());
        for (entry, size) in template.listed(enriched) {
            let child_path_len = child_path_len(dir.path_len, &entry.name);
            if child_path_len > MAX_PATH_BYTES {
                continue;
            }
            let id = self.alloc_id();
            let body = match &entry.body {
                TemplateBody::Dir(tree_oid) => {
                    NodeBody::TreeDir(TreeDirBody::new(*tree_oid, child_path_len))
                }
                TemplateBody::Blob(oid) => NodeBody::Blob {
                    oid: *oid,
                    size,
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
                let children = self.tree_children(&node, d)?;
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
        let node = self.get_node_in(generation, node).ok_or(Error::Stale)?;
        self.node_attr(&node)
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
            NodeBody::TreeDir(d) => &self.tree_children(&node, d)?.entries,
            NodeBody::Blob { .. } => return Err(Error::NotDir),
        };
        let start = match after {
            Some(after) => children.partition_point(|c| c.name.as_bytes() <= after.as_bytes()),
            None => 0,
        };
        let is_ns = matches!(node.body, NodeBody::NsDir(_));
        children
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
                Ok(DirEntry {
                    name: child.name.to_string(),
                    id: child_node.id,
                    attr: self.node_attr(&child_node)?,
                })
            })
            .collect()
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
        let blob = Arc::new(self.repo.load().blob(oid).map_err(git_error)?);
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
        let commit = self.repo.load().commit(oid).map_err(rev_error)?;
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
            version: tree_version(commit.tree),
            body: NodeBody::TreeDir(TreeDirBody::new(commit.tree, "/rev/".len() + name.len())),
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

    fn generation_view(&self) -> Option<Arc<dyn Vfs>> {
        let snap = self.self_ref.get()?.upgrade()?;
        let generation = snap.generation.load_full();
        Some(Arc::new(PinnedSnapshot { snap, generation }))
    }
}

/// A [`Vfs`] view pinned to one `Arc<Generation>` of a [`Snapshot`]: every
/// method resolves nodes in that generation, never in a newer one.
struct PinnedSnapshot {
    snap: Arc<Snapshot>,
    generation: Arc<Generation>,
}

impl Vfs for PinnedSnapshot {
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
    fn generation_view(&self) -> Option<Arc<dyn Vfs>> {
        // Nested views must stay pinned to this view's generation, never `None`
        // (which tells callers to fall back to the live, unpinned filesystem).
        Some(Arc::new(PinnedSnapshot {
            snap: Arc::clone(&self.snap),
            generation: Arc::clone(&self.generation),
        }))
    }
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
