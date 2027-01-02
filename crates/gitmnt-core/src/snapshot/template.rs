use std::collections::HashMap;
use std::sync::{Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use gitmnt_git::{EntryKind, ObjectId, Repository, TreeEntry};

use crate::{Error, NodeKind};

use super::model::{TemplateBody, child_path_len};
use super::{
    DIR_MODE, DIR_SIZE, EXEC_MODE, FILE_MODE, FNV_OFFSET, FNV_PRIME, GIT_DIR_NAME, MAX_BLOB_BYTES,
    MAX_PATH_BYTES, SYMLINK_MODE, git_error, is_usable_name,
};

/// Immutable, `Arc`-shared representation of one git `tree` object (shallow).
///
/// Building a template reads only `repo.tree(oid)`: no child tree is visited and
/// no `blob_size` or symlink blob is read. Blob facts are computed once on first
/// directory materialisation and cached in `enriched`, index-aligned with `raw`
/// so the shared entry names and kinds are not duplicated.
pub(super) struct TreeTemplate {
    /// Shallow entries sorted by name bytes: `Dir` bodies hold child `tree_oid`,
    /// `Blob` bodies hold the blob oid.
    pub(super) raw: Box<[TemplateEntry]>,
    /// Blob facts aligned with the indexes of `raw`, populated once on first
    /// directory materialisation.
    pub(super) enriched: OnceLock<Enriched>,
}

/// Blob facts of one git tree, aligned index-by-index with [`TreeTemplate::raw`].
pub(super) struct Enriched {
    /// Size of an exposed entry: `DIR_SIZE` for a directory, the blob length for
    /// a file, the validated target length for a symlink. `None` marks an entry
    /// the directory does not expose (a symlink whose target cannot be
    /// represented).
    sizes: Box<[Option<u64>]>,
}

impl TreeTemplate {
    /// Link count of a directory instance at `path_len` backed by this template,
    /// counting only child directories that fit `MAX_PATH_BYTES`.
    pub(super) fn nlink_at(&self, path_len: usize) -> u32 {
        let subdirs = self
            .raw
            .iter()
            .filter(|entry| matches!(entry.body, TemplateBody::Dir(_)))
            .filter(|entry| child_path_len(path_len, &entry.name) <= MAX_PATH_BYTES)
            .count() as u32;
        2u32.saturating_add(subdirs)
    }

    /// Blob facts of this one git tree, computed once on first call: each blob
    /// size and symlink target is read once per unique oid of the directory, and
    /// the template is shared by every path referencing its `tree_oid`, so one
    /// git tree is enriched at most once. Errors are not cached, so a later call
    /// may retry after a transient fault.
    pub(super) fn enriched(&self, repo: &Repository) -> Result<&Enriched, Error> {
        if let Some(enriched) = self.enriched.get() {
            return Ok(enriched);
        }
        let built = enrich_entries(repo, &self.raw)?;
        let _ = self.enriched.set(built);
        Ok(self.enriched.get().expect("enriched just initialized"))
    }

    /// Entries this directory exposes, in name-byte order, each paired with its
    /// size. One pass over `raw`, so the result stays sorted by name bytes (as
    /// `lookup` and `readdir` require) and skips the entries `enriched` does not
    /// expose.
    pub(super) fn listed<'a>(
        &'a self,
        enriched: &'a Enriched,
    ) -> impl Iterator<Item = (&'a TemplateEntry, u64)> + 'a {
        self.raw
            .iter()
            .zip(enriched.sizes.iter())
            .filter_map(|(entry, size)| size.map(|size| (entry, size)))
    }
}

/// One entry of a [`TreeTemplate`]: git-object and path-shape facts, no per-path state.
///
/// The entry carries no size: sizes are blob facts and live in [`Enriched`],
/// index-aligned with [`TreeTemplate::raw`].
pub(super) struct TemplateEntry {
    pub(super) name: Box<str>,
    pub(super) kind: NodeKind,
    pub(super) mode: u32,
    pub(super) version: u64,
    pub(super) body: TemplateBody,
}

/// Builds or fetches the shallow `Arc<TreeTemplate>` for `tree_oid`, deduplicating
/// git tree objects through `cache`. Only this single `tree` object is read; the
/// cache lock is not held across the object-database read.
pub(super) fn tree_template(
    repo: &Repository,
    tree_oid: ObjectId,
    cache: &RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
) -> Result<Arc<TreeTemplate>, Error> {
    if let Some(found) = lock_read_map(cache).get(&tree_oid) {
        return Ok(Arc::clone(found));
    }

    let tree_entries = repo.tree(tree_oid).map_err(git_error)?;
    let mut raw = Vec::with_capacity(tree_entries.len());
    for entry in &tree_entries {
        if entry.kind == EntryKind::Gitlink {
            continue;
        }
        let Some(name) = usable_entry_name(entry) else {
            continue;
        };
        let (kind, mode, version, body) = match entry.kind {
            EntryKind::Dir => (
                NodeKind::Dir,
                DIR_MODE,
                tree_version(entry.id),
                TemplateBody::Dir(entry.id),
            ),
            EntryKind::File => {
                let mode = if entry.mode == EXEC_MODE {
                    EXEC_MODE
                } else {
                    FILE_MODE
                };
                (
                    NodeKind::File,
                    mode,
                    entry_version(&entry.id, mode),
                    TemplateBody::Blob(entry.id),
                )
            }
            EntryKind::Symlink => (
                NodeKind::Symlink,
                SYMLINK_MODE,
                entry_version(&entry.id, SYMLINK_MODE),
                TemplateBody::Blob(entry.id),
            ),
            EntryKind::Gitlink => continue,
        };
        raw.push(TemplateEntry {
            name: name.into(),
            kind,
            mode,
            version,
            body,
        });
    }
    raw.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    raw.dedup_by(|a, b| a.name == b.name);

    let built = Arc::new(TreeTemplate {
        raw: raw.into_boxed_slice(),
        enriched: OnceLock::new(),
    });
    let canonical = {
        let mut guard = lock_write_map(cache);
        Arc::clone(guard.entry(tree_oid).or_insert_with(|| Arc::clone(&built)))
    };
    Ok(canonical)
}

/// Computes the blob facts of one directory from its shallow `raw` list, one
/// slot per `raw` entry in the same order. Blob sizes and symlink targets are
/// memoised within the directory, so a blob oid repeated by several entries is
/// read once (and the template cache makes the whole enrichment once per
/// `tree_oid`).
fn enrich_entries(repo: &Repository, raw: &[TemplateEntry]) -> Result<Enriched, Error> {
    let mut sizes = Vec::with_capacity(raw.len());
    let mut blob_sizes: HashMap<ObjectId, u64> = HashMap::new();
    let mut symlink_lens: HashMap<ObjectId, Option<u64>> = HashMap::new();
    for entry in raw {
        match &entry.body {
            TemplateBody::Dir(_) => sizes.push(Some(DIR_SIZE)),
            TemplateBody::Blob(oid) => match entry.kind {
                NodeKind::File => {
                    let size = match blob_sizes.get(oid) {
                        Some(size) => *size,
                        None => {
                            let size = repo.blob_size(*oid).map_err(git_error)?;
                            blob_sizes.insert(*oid, size);
                            size
                        }
                    };
                    sizes.push(Some(size));
                }
                NodeKind::Symlink => {
                    let len = match symlink_lens.get(oid) {
                        Some(len) => *len,
                        None => {
                            let len = symlink_target_len(repo, *oid)?;
                            symlink_lens.insert(*oid, len);
                            len
                        }
                    };
                    sizes.push(len);
                }
                NodeKind::Dir => unreachable!("dir template entry has a blob body"),
            },
        }
    }
    Ok(Enriched {
        sizes: sizes.into_boxed_slice(),
    })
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

/// Version of a git directory: a hash of its `tree` object id. Git's tree id
/// already commits to the full recursive contents of the directory, so a
/// directory's version changes iff its child set or any nested content changes.
pub(super) fn tree_version(tree_oid: ObjectId) -> u64 {
    oid_change(&tree_oid)
}

/// Computes a synthetic namespace directory's `version` from its child names
/// and child versions.
pub(super) fn dir_version<'a>(children: impl Iterator<Item = (&'a str, u64)>) -> u64 {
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

/// The `change` attribute of a node backed by the object `oid`.
pub(super) fn oid_change(oid: &ObjectId) -> u64 {
    mix(FNV_OFFSET, oid.as_bytes())
}

fn lock_read_map<'a, K, V>(lock: &'a RwLock<HashMap<K, V>>) -> RwLockReadGuard<'a, HashMap<K, V>> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn lock_write_map<'a, K, V>(
    lock: &'a RwLock<HashMap<K, V>>,
) -> RwLockWriteGuard<'a, HashMap<K, V>> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

/// Feeds `bytes` into an FNV-1a hash.
pub(super) fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}
