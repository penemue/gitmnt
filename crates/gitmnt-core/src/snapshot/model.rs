use std::sync::{Arc, OnceLock};

use gitmnt_git::{ObjectId, RefSpace};

use crate::{NodeId, NodeKind, Timestamp};

/// A directory of the synthetic namespace, as opposed to a git tree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ns {
    /// The root: `heads`, `tags`, `remotes` and `rev`.
    Root,
    /// One of the three ref namespaces.
    Space(RefSpace),
    /// An intermediate directory created by a `/` in a ref name.
    Bucket,
    /// `/rev`, which resolves commit ids but lists nothing.
    Rev,
}

/// Payload of a template entry: child git `tree` oid or backing blob object id.
pub(super) enum TemplateBody {
    Dir(ObjectId),
    Blob(ObjectId),
}

/// One listed child of a directory: name plus thin child node.
pub(super) struct DirChild {
    pub(super) name: Box<str>,
    pub(super) node: Arc<Node>,
}

/// Thin per-path node; immutable once created.
pub(super) struct Node {
    pub(super) id: NodeId,
    pub(super) parent: Option<NodeId>,
    pub(super) mtime: Timestamp,
    pub(super) version: u64,
    pub(super) body: NodeBody,
}

/// Per-kind body of a thin node.
pub(super) enum NodeBody {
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
pub(super) struct NsDirBody {
    pub(super) ns: Ns,
    pub(super) children: Vec<DirChild>,
    pub(super) nlink: u32,
}

/// A git tree directory instance at a concrete path, backed lazily by a shared
/// shallow template of `tree_oid`.
pub(super) struct TreeDirBody {
    pub(super) tree_oid: ObjectId,
    /// Full namespace path length of this directory in bytes (`0` for `open_rev` root).
    pub(super) path_len: usize,
    /// Link count derived from child directories fitting `MAX_PATH_BYTES`;
    /// filled once the directory's shallow template is loaded.
    pub(super) nlink: OnceLock<u32>,
    pub(super) children: OnceLock<TreeChildren>,
}

impl TreeDirBody {
    pub(super) fn new(tree_oid: ObjectId, path_len: usize) -> Self {
        Self {
            tree_oid,
            path_len,
            nlink: OnceLock::new(),
            children: OnceLock::new(),
        }
    }
}

/// Namespace path length of a child with `name` under a directory of `dir_path_len` bytes.
pub(super) fn child_path_len(dir_path_len: usize, name: &str) -> usize {
    dir_path_len + 1 + name.len()
}

/// Lazily materialised thin children of one directory instance.
pub(super) struct TreeChildren {
    pub(super) entries: Vec<DirChild>,
}

impl Node {
    pub(super) fn is_dir(&self) -> bool {
        matches!(self.body, NodeBody::NsDir(_) | NodeBody::TreeDir(_))
    }
}
