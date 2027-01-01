use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use gitmnt_git::{Commit, ObjectId, RefEntry, RefSpace, Repository};

use crate::{Error, NodeId, ROOT, Timestamp};

use super::MAX_PATH_BYTES;
use super::is_usable_name;
use super::model::{DirChild, Node, NodeBody, Ns, NsDirBody, TreeDirBody};
use super::template::{TreeTemplate, dir_version, tree_template};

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

    pub(super) fn rev_dir(&self) -> NodeId {
        self.temp_ns
            .iter()
            .find_map(|(id, dir)| (dir.ns == Ns::Rev).then_some(*id))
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
