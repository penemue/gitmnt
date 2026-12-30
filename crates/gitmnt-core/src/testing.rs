//! A tiny in-memory [`Vfs`] used as a test fixture.
//!
//! It obeys the contract of `docs/architecture.md` §6, which makes it both a
//! reference implementation of the trait and a fixture for the contract
//! checker. Later crates use it to test `Snapshot` and the transports without a
//! git repository.

use std::collections::BTreeMap;

use crate::{Attr, DirEntry, Error, NAME_MAX, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs};

/// Timestamp of every node in the fixture.
pub const MTIME: Timestamp = Timestamp {
    secs: 1_700_000_000,
    nanos: 0,
};

enum KindData {
    File(Vec<u8>),
    Dir,
    Symlink(String),
}

struct Node {
    attr: Attr,
    data: KindData,
    children: BTreeMap<String, NodeId>,
}

/// A minimal in-memory filesystem that obeys the [`Vfs`] contract.
pub struct MemVfs {
    nodes: BTreeMap<NodeId, Node>,
    next: NodeId,
}

impl Default for MemVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemVfs {
    /// An empty filesystem containing only the root directory.
    pub fn new() -> Self {
        let mut vfs = Self {
            nodes: BTreeMap::new(),
            next: 1,
        };
        vfs.nodes.insert(
            ROOT,
            Node {
                attr: Attr {
                    kind: NodeKind::Dir,
                    size: 0,
                    mode: 0o040755,
                    nlink: 2,
                    uid: 501,
                    gid: 20,
                    mtime: MTIME,
                    change: 1,
                },
                data: KindData::Dir,
                children: BTreeMap::new(),
            },
        );
        vfs
    }

    /// Add a directory under `parent` and return its identifier.
    ///
    /// Panics if `parent` does not exist or is not a directory.
    pub fn dir(&mut self, parent: NodeId, name: &str) -> NodeId {
        self.add(parent, name, KindData::Dir)
    }

    /// Add a regular file with `content` under `parent`.
    ///
    /// Panics if `parent` does not exist or is not a directory.
    pub fn file(&mut self, parent: NodeId, name: &str, content: &[u8]) -> NodeId {
        self.add(parent, name, KindData::File(content.to_vec()))
    }

    /// Add a symbolic link with `target` under `parent`.
    ///
    /// Panics if `parent` does not exist or is not a directory.
    pub fn symlink(&mut self, parent: NodeId, name: &str, target: &str) -> NodeId {
        self.add(parent, name, KindData::Symlink(target.to_owned()))
    }

    /// A fixture with nested directories, several files and a symlink.
    pub fn valid_tree() -> Self {
        let mut vfs = Self::new();
        let src = vfs.dir(ROOT, "src");
        vfs.file(src, "main.rs", b"fn main() {}\n");
        vfs.file(src, "empty.rs", b"");
        let nested = vfs.dir(src, "nested dir");
        vfs.file(nested, "файл.txt", b"unicode name");
        vfs.symlink(ROOT, "link", "src/main.rs");
        vfs.file(ROOT, "zzz", b"last");
        vfs
    }

    fn add(&mut self, parent: NodeId, name: &str, data: KindData) -> NodeId {
        let (kind, mode, nlink, size) = match &data {
            KindData::Dir => (NodeKind::Dir, 0o040755, 2, 0),
            KindData::File(bytes) => (NodeKind::File, 0o100644, 1, bytes.len() as u64),
            KindData::Symlink(target) => (NodeKind::Symlink, 0o120777, 1, target.len() as u64),
        };
        let id = self.next;
        self.next += 1;
        self.nodes.insert(
            id,
            Node {
                attr: Attr {
                    kind,
                    size,
                    mode,
                    nlink,
                    uid: 501,
                    gid: 20,
                    mtime: MTIME,
                    change: id,
                },
                data,
                children: BTreeMap::new(),
            },
        );
        let parent_node = self.nodes.get_mut(&parent).expect("parent exists");
        assert_eq!(
            parent_node.attr.kind,
            NodeKind::Dir,
            "parent must be a directory"
        );
        parent_node.children.insert(name.to_owned(), id);
        id
    }
}

impl Vfs for MemVfs {
    fn root(&self) -> NodeId {
        ROOT
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(Error::NotFound);
        }
        if name.len() > NAME_MAX {
            return Err(Error::NameTooLong);
        }
        let node = self.nodes.get(&dir).ok_or(Error::Stale)?;
        if node.attr.kind != NodeKind::Dir {
            return Err(Error::NotDir);
        }
        node.children.get(name).copied().ok_or(Error::NotFound)
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        self.nodes.get(&node).map(|n| n.attr).ok_or(Error::Stale)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let node = self.nodes.get(&dir).ok_or(Error::Stale)?;
        if node.attr.kind != NodeKind::Dir {
            return Err(Error::NotDir);
        }
        Ok(node
            .children
            .iter()
            .filter(|(name, _)| after.is_none_or(|a| name.as_str() > a))
            .take(limit)
            .map(|(name, id)| DirEntry {
                name: name.clone(),
                id: *id,
                attr: self.nodes[id].attr,
            })
            .collect())
    }

    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let node = self.nodes.get(&node).ok_or(Error::Stale)?;
        match &node.data {
            KindData::File(bytes) => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                if start >= bytes.len() {
                    return Ok(0);
                }
                let n = buf.len().min(bytes.len() - start);
                buf[..n].copy_from_slice(&bytes[start..start + n]);
                Ok(n)
            }
            KindData::Dir => Err(Error::IsDir),
            KindData::Symlink(_) => Err(Error::NotSupported),
        }
    }

    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        let node = self.nodes.get(&node).ok_or(Error::Stale)?;
        match &node.data {
            KindData::Symlink(target) => Ok(target.clone()),
            _ => Err(Error::NotSymlink),
        }
    }

    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: 4096,
            total_bytes: 1 << 30,
            free_bytes: 1 << 29,
            total_files: 1024,
            free_files: 512,
            name_max: NAME_MAX as u32,
            fsid: 7,
        }
    }
}
