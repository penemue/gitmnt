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
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use arc_swap::ArcSwap;
use gitmnt_git::{Blob, Commit, ObjectId, RefEntry, Repository};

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

use blob_cache::BlobCache;
use model::{
    DirChild, Node, NodeBody, Ns, TemplateBody, TreeChildren, TreeDirBody, child_path_len,
};
use namespace::NamespaceBuilder;
use slab::{Generation, NodeSlab};
use template::{TreeTemplate, mix, oid_change, tree_template};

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
