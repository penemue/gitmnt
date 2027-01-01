use std::sync::{Arc, OnceLock};

use gitmnt_git::{ObjectId, RefSpace};

use crate::{Attr, NodeId, NodeKind, Timestamp};

use super::template::TreeTemplate;
use super::{DIR_MODE, DIR_SIZE, MAX_PATH_BYTES};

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

/// Payload of a template entry: child template or backing blob object id.
pub(super) enum TemplateBody {
    Dir(Arc<TreeTemplate>),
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

/// A git tree directory instance at a concrete path, backed by a shared template.
pub(super) struct TreeDirBody {
    pub(super) template: Arc<TreeTemplate>,
    /// Full namespace path length of this directory in bytes (`0` for `open_rev` root).
    pub(super) path_len: usize,
    /// Link count derived from child directories that fit `MAX_PATH_BYTES` at `path_len`.
    pub(super) nlink: u32,
    pub(super) children: OnceLock<TreeChildren>,
}

impl TreeDirBody {
    /// A directory body whose `nlink` matches the children `materialize_children`
    /// will actually expose at `path_len`, computed once without materialising them.
    pub(super) fn new(template: Arc<TreeTemplate>, path_len: usize) -> Self {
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

    pub(super) fn attr(&self, uid: u32, gid: u32) -> Attr {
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
