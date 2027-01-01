use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use gitmnt_git::{EntryKind, ObjectId, Repository, TreeEntry};

use crate::{Error, NodeKind};

use super::model::TemplateBody;
use super::{
    DIR_MODE, DIR_SIZE, EXEC_MODE, FILE_MODE, FNV_OFFSET, FNV_PRIME, GIT_DIR_NAME, MAX_BLOB_BYTES,
    MAX_PATH_BYTES, SYMLINK_MODE, git_error, is_usable_name,
};

/// Immutable, `Arc`-shared representation of one git `tree` object.
pub(super) struct TreeTemplate {
    /// Flat listing sorted by name bytes: serves `lookup` and `readdir`.
    pub(super) entries: Box<[TemplateEntry]>,
    /// Hash of child names and child versions.
    pub(super) version: u64,
}

/// One entry of a [`TreeTemplate`]: git-object and path-shape facts, no per-path state.
pub(super) struct TemplateEntry {
    pub(super) name: Box<str>,
    pub(super) kind: NodeKind,
    pub(super) mode: u32,
    pub(super) size: u64,
    pub(super) version: u64,
    pub(super) body: TemplateBody,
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
pub(super) fn tree_template(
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
