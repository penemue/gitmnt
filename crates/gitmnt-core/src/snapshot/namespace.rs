use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use gitmnt_git::{Commit, ObjectId, RefEntry, RefSpace, Repository};

use crate::{Error, NodeId, ROOT, Timestamp};

use super::MAX_PATH_BYTES;
use super::is_usable_name;
use super::model::{DirChild, Node, NodeBody, Ns, NsDirBody, TreeDirBody};
use super::template::{TreeTemplate, dir_version, tree_template};

enum ChildSlot {
    Dir(usize),
    Leaf(Arc<Node>),
}

struct NewBucket {
    id: NodeId,
    parent: Option<NodeId>,
    mtime: Timestamp,
    ns: Ns,
    children: BTreeMap<String, ChildSlot>,
}

/// Builds the overlay `delta` for `/remotes` from `refs` (`RefSpace::Remotes`).
///
/// Existing bucket directories keep their `NodeId`, `parent`, `mtime` and
/// namespace kind; moved/removed/added branches get new leaf `NodeId`s while
/// unchanged leaves keep their `Node` so sibling buckets' versions stay put.
pub(super) fn build_remotes_delta(
    remotes_dir: NodeId,
    current: &std::sync::Arc<super::slab::Generation>,
    repo: &Repository,
    refs: &[RefEntry],
    templates: &RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
    next_id: &dyn Fn() -> NodeId,
) -> Result<HashMap<NodeId, Arc<Node>>, Error> {
    let node_in = |id: NodeId| -> Option<Arc<Node>> { current.get(id) };

    let mut old_buckets: HashMap<NodeId, (Timestamp, Ns)> = HashMap::new();
    let mut old_child_buckets: HashMap<(NodeId, String), NodeId> = HashMap::new();
    let mut old_leaves: HashMap<(NodeId, String), Arc<Node>> = HashMap::new();
    let mut stack = vec![remotes_dir];
    while let Some(id) = stack.pop() {
        let Some(node) = node_in(id) else { continue };
        let NodeBody::NsDir(d) = &node.body else {
            continue;
        };
        old_buckets.insert(id, (node.mtime, d.ns));
        for child in &d.children {
            if let Some(child_node) = node_in(child.node.id) {
                if matches!(child_node.body, NodeBody::NsDir(_)) {
                    old_child_buckets.insert((id, child.name.to_string()), child_node.id);
                    stack.push(child_node.id);
                } else {
                    old_leaves.insert((id, child.name.to_string()), child_node);
                }
            }
        }
    }

    let mut commits: HashMap<ObjectId, Commit> = HashMap::new();
    for entry in refs {
        if !commits.contains_key(&entry.commit)
            && let Ok(commit) = repo.commit(entry.commit)
        {
            commits.insert(entry.commit, commit);
        }
    }

    let mut new_dirs = Vec::new();
    {
        let root_mtime = old_buckets
            .get(&remotes_dir)
            .map_or(Timestamp { secs: 0, nanos: 0 }, |v| v.0);
        new_dirs.push(NewBucket {
            id: remotes_dir,
            parent: Some(crate::ROOT),
            mtime: root_mtime,
            ns: Ns::Space(RefSpace::Remotes),
            children: BTreeMap::new(),
        });
    }

    for entry in refs {
        let Ok(name) = std::str::from_utf8(&entry.name) else {
            continue;
        };
        let segments: Vec<&str> = name.split('/').collect();
        if segments.is_empty() || !segments.iter().all(|s| is_usable_name(s)) {
            continue;
        }
        let Some(commit) = commits.get(&entry.commit).copied() else {
            continue;
        };

        let mut cur = 0usize;
        let mut path = "/remotes".to_owned();
        let mut grafted = true;
        for segment in &segments[..segments.len() - 1] {
            path.push('/');
            path.push_str(segment);
            if path.len() > MAX_PATH_BYTES {
                grafted = false;
                break;
            }
            if let Some(slot) = new_dirs[cur].children.get(*segment) {
                match slot {
                    ChildSlot::Dir(next) => cur = *next,
                    ChildSlot::Leaf(_) => {
                        grafted = false;
                        break;
                    }
                }
                continue;
            }
            let parent_id = new_dirs[cur].id;
            let existing = old_child_buckets
                .get(&(parent_id, (*segment).to_owned()))
                .and_then(|old_id| old_buckets.get_key_value(old_id).map(|(k, v)| (*k, *v)));
            let (id, mtime, ns) = match existing {
                Some((old_id, (mtime, ns))) => (old_id, mtime, ns),
                None => (next_id(), new_dirs[cur].mtime, Ns::Bucket),
            };
            let new_idx = new_dirs.len();
            new_dirs.push(NewBucket {
                id,
                parent: Some(parent_id),
                mtime,
                ns,
                children: BTreeMap::new(),
            });
            new_dirs[cur]
                .children
                .insert((*segment).to_owned(), ChildSlot::Dir(new_idx));
            cur = new_idx;
        }
        if !grafted {
            continue;
        }

        let leaf = segments[segments.len() - 1];
        path.push('/');
        path.push_str(leaf);
        if path.len() > MAX_PATH_BYTES || new_dirs[cur].children.contains_key(leaf) {
            continue;
        }

        let tree = tree_template(repo, commit.tree, templates)?;
        let ref_mtime = Timestamp {
            secs: commit.time_secs,
            nanos: 0,
        };
        let parent_id = new_dirs[cur].id;
        let reusable = old_leaves.get(&(parent_id, leaf.to_owned())).filter(|old| {
            old.version == tree.version
                && old.mtime == ref_mtime
                && matches!(old.body, NodeBody::TreeDir(_))
        });
        let leaf_node = match reusable {
            Some(old) => Arc::clone(old),
            None => Arc::new(Node {
                id: next_id(),
                parent: Some(parent_id),
                mtime: ref_mtime,
                version: tree.version,
                body: NodeBody::TreeDir(TreeDirBody::new(tree, path.len())),
            }),
        };
        new_dirs[cur]
            .children
            .insert(leaf.to_owned(), ChildSlot::Leaf(leaf_node));
    }

    let mut delta = HashMap::new();
    for dir in new_dirs.iter().rev() {
        let mut children = Vec::with_capacity(dir.children.len());
        let mut subdirs = 0u32;
        for (name, slot) in &dir.children {
            let child = match slot {
                ChildSlot::Dir(idx) => {
                    let id = new_dirs[*idx].id;
                    match delta.get(&id) {
                        Some(node) => Arc::clone(node),
                        None => continue,
                    }
                }
                ChildSlot::Leaf(node) => {
                    delta.insert(node.id, Arc::clone(node));
                    Arc::clone(node)
                }
            };
            if child.is_dir() {
                subdirs = subdirs.saturating_add(1);
            }
            children.push(DirChild {
                name: name.as_str().into(),
                node: child,
            });
        }
        let version = dir_version(children.iter().map(|c| (c.name.as_ref(), c.node.version)));
        delta.insert(
            dir.id,
            Arc::new(Node {
                id: dir.id,
                parent: dir.parent,
                mtime: dir.mtime,
                version,
                body: NodeBody::NsDir(NsDirBody {
                    ns: dir.ns,
                    children,
                    nlink: 2u32.saturating_add(subdirs),
                }),
            }),
        );
    }

    // The root's `version` (and `change`) hashes its children's versions, so
    // it must be rebuilt too when `/remotes`' version changed. Siblings keep
    // their exact nodes, ids and versions.
    if let Some(root_node) = node_in(crate::ROOT)
        && let NodeBody::NsDir(root_dir) = &root_node.body
    {
        let mut children = Vec::with_capacity(root_dir.children.len());
        let mut subdirs = 0u32;
        for child in &root_dir.children {
            let child_node = if child.node.id == remotes_dir {
                delta
                    .get(&remotes_dir)
                    .map(Arc::clone)
                    .unwrap_or_else(|| Arc::clone(&child.node))
            } else {
                node_in(child.node.id).unwrap_or_else(|| Arc::clone(&child.node))
            };
            if child_node.is_dir() {
                subdirs = subdirs.saturating_add(1);
            }
            children.push(DirChild {
                name: child.name.clone(),
                node: child_node,
            });
        }
        let version = dir_version(children.iter().map(|c| (c.name.as_ref(), c.node.version)));
        delta.insert(
            crate::ROOT,
            Arc::new(Node {
                id: crate::ROOT,
                parent: root_node.parent,
                mtime: root_node.mtime,
                version,
                body: NodeBody::NsDir(NsDirBody {
                    ns: root_dir.ns,
                    children,
                    nlink: 2u32.saturating_add(subdirs),
                }),
            }),
        );
    }
    Ok(delta)
}

/// Temporary namespace directory used while building the initial generation.
struct TempNsDir {
    ns: Ns,
    mtime: Timestamp,
    parent: Option<NodeId>,
    children: BTreeMap<String, NodeId>,
}

/// Builds the initial namespace directories and ref-root nodes of a snapshot.
pub(super) struct NamespaceBuilder<'a> {
    templates: &'a RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>,
    pub(super) next_id: NodeId,
    temp_ns: HashMap<NodeId, TempNsDir>,
    pub(super) out_nodes: HashMap<NodeId, Arc<Node>>,
}

impl<'a> NamespaceBuilder<'a> {
    pub(super) fn new(templates: &'a RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>) -> Self {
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

    /// Returns the `NodeId` of the `/rev` namespace directory, or `ROOT` when absent.
    pub(super) fn rev_dir(&self) -> NodeId {
        self.temp_ns
            .iter()
            .find_map(|(id, dir)| (dir.ns == Ns::Rev).then_some(*id))
            .unwrap_or(ROOT)
    }

    /// Returns the `NodeId` of the `/remotes` namespace directory, or `ROOT` when absent.
    pub(super) fn remotes_dir(&self) -> NodeId {
        self.temp_ns
            .iter()
            .find_map(|(id, dir)| (dir.ns == Ns::Space(RefSpace::Remotes)).then_some(*id))
            .unwrap_or(ROOT)
    }

    pub(super) fn build_namespace(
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
    pub(super) fn finalize_namespace(&mut self) {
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
