//! Tests for the `Vfs` contract checker.
//!
//! A tiny in-memory filesystem is a valid implementation, and wrappers break
//! one rule at a time to prove the checker catches it.

use gitmnt_core::invariants::{Violation, check_invariants};
use gitmnt_core::testing::MemVfs;
use gitmnt_core::{Attr, DirEntry, Error, NodeId, NodeKind, StatFs, Vfs};

#[test]
fn valid_tree_passes_checker() {
    let vfs = MemVfs::valid_tree();
    assert_eq!(check_invariants(&vfs), Ok(()));
}

#[test]
fn empty_tree_passes_checker() {
    let vfs = MemVfs::new();
    assert_eq!(check_invariants(&vfs), Ok(()));
}

#[test]
fn checker_accepts_a_trait_object() {
    let vfs = MemVfs::valid_tree();
    let dynamic: &dyn Vfs = &vfs;
    assert_eq!(check_invariants(dynamic), Ok(()));
}

/// A large file: the checker must still pass, reading only head and tail.
#[test]
fn large_file_passes_checker() {
    let mut vfs = MemVfs::new();
    vfs.file(gitmnt_core::ROOT, "big", &vec![7u8; 300 * 1024]);
    assert_eq!(check_invariants(&vfs), Ok(()));
}

/// A file name made of the bytewise-largest code points: the checker's
/// "cursor above everything" probe must still be greater than it.
#[test]
fn names_of_largest_code_points_pass_checker() {
    let mut vfs = MemVfs::new();
    let name = "\u{10FFFF}".repeat(63);
    assert!(name.len() <= gitmnt_core::NAME_MAX);
    vfs.file(gitmnt_core::ROOT, &name, b"x");
    assert_eq!(check_invariants(&vfs), Ok(()));
}

/// A tree that already contains the default missing-probe name must pass.
#[test]
fn a_tree_containing_the_probe_name_passes() {
    let mut vfs = MemVfs::new();
    vfs.file(
        gitmnt_core::ROOT,
        gitmnt_core::invariants::MISSING,
        b"probe-shaped name",
    );
    assert_eq!(check_invariants(&vfs), Ok(()));
}

/// A tree that occupies every candidate missing-probe name must still pass:
/// the probe is lengthened while it fits in a name, then dropped.
#[test]
fn a_tree_occupying_every_probe_candidate_passes() {
    let mut vfs = MemVfs::new();
    let base = gitmnt_core::invariants::MISSING;
    assert!(base.len() <= gitmnt_core::NAME_MAX);
    for extra in 0..=(gitmnt_core::NAME_MAX - base.len()) {
        let name = format!("{base}{}", "x".repeat(extra));
        vfs.file(gitmnt_core::ROOT, &name, b"taken");
    }
    assert_eq!(check_invariants(&vfs), Ok(()));
}

#[derive(Clone, Copy)]
enum Mode {
    Unsorted,
    WrongRoot,
    ReuseId,
    AttrMismatch,
    ResolveMissing,
    IgnoreLimit,
    IgnoreCursor,
    EmptyCursorIgnored,
    SymlinkSize,
    ReadAtEnd,
    EntryIdMismatch,
    Nlink,
    DirNlink,
    RootNanos,
    Nanos,
    StaleIgnored,
    LookupSymlink,
    SizeLie,
    ReadOverrun,
}

struct Broken {
    inner: MemVfs,
    mode: Mode,
}

impl Broken {
    fn new(mode: Mode) -> Self {
        Self {
            inner: MemVfs::valid_tree(),
            mode,
        }
    }

    /// Apply the attribute distortion of this mode, if any, to an attribute.
    fn distort(&self, attr: &mut Attr, node: Option<NodeId>) {
        match self.mode {
            Mode::Nlink => attr.nlink = 5,
            Mode::DirNlink if attr.kind == NodeKind::Dir => attr.nlink = 1,
            Mode::Nanos => attr.mtime.nanos = 2_000_000_000,
            Mode::SizeLie if node.is_some_and(|n| self.is_zzz(n)) => attr.size += 1,
            _ => {}
        }
    }

    fn is_zzz(&self, node: NodeId) -> bool {
        self.inner.getattr(node).is_ok_and(|_| {
            self.inner
                .lookup(gitmnt_core::ROOT, "zzz")
                .is_ok_and(|zzz| zzz == node)
        })
    }
}

impl Vfs for Broken {
    fn root(&self) -> NodeId {
        match self.mode {
            Mode::WrongRoot => 1,
            _ => self.inner.root(),
        }
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        match self.mode {
            Mode::ReuseId if name == "zzz" => self.inner.lookup(dir, "link"),
            Mode::ResolveMissing if name == gitmnt_core::invariants::MISSING => {
                Ok(self.inner.root())
            }
            Mode::LookupSymlink
                if self
                    .inner
                    .getattr(dir)
                    .is_ok_and(|a| a.kind == NodeKind::Symlink) =>
            {
                Ok(self.inner.root())
            }
            _ => self.inner.lookup(dir, name),
        }
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        if matches!(self.mode, Mode::StaleIgnored) && node == gitmnt_core::invariants::UNKNOWN_NODE
        {
            return self.inner.getattr(self.inner.root());
        }
        let mut attr = self.inner.getattr(node)?;
        if matches!(self.mode, Mode::RootNanos) && node == self.inner.root() {
            attr.mtime.nanos = 3_000_000_000;
        }
        self.distort(&mut attr, Some(node));
        Ok(attr)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let effective_after = match self.mode {
            Mode::IgnoreCursor => None,
            Mode::EmptyCursorIgnored if after == Some("") => return Ok(Vec::new()),
            _ => after,
        };
        let effective_limit = match self.mode {
            Mode::IgnoreLimit => usize::MAX,
            _ => limit,
        };
        let mut entries = self.inner.readdir(dir, effective_after, effective_limit)?;
        for entry in &mut entries {
            if let Mode::EntryIdMismatch = self.mode {
                entry.id = self.inner.root();
            }
            if let Mode::ReuseId = self.mode
                && entry.name == "zzz"
                && let Ok(link) = self.inner.lookup(dir, "link")
            {
                entry.id = link;
                entry.attr = self.inner.getattr(link)?;
            }
            let id = entry.id;
            self.distort(&mut entry.attr, Some(id));
        }
        match self.mode {
            Mode::Unsorted => entries.reverse(),
            Mode::AttrMismatch => {
                for entry in &mut entries {
                    entry.attr.size += 1;
                }
            }
            _ => {}
        }
        Ok(entries)
    }

    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        if matches!(self.mode, Mode::ReadAtEnd)
            && let Ok(attr) = self.inner.getattr(node)
            && attr.kind == NodeKind::File
            && offset == attr.size
            && !buf.is_empty()
        {
            buf[0] = b'x';
            return Ok(1);
        }
        if matches!(self.mode, Mode::ReadOverrun)
            && offset == 0
            && !buf.is_empty()
            && self.is_zzz(node)
        {
            return Ok(buf.len() + 1);
        }
        self.inner.read(node, offset, buf)
    }

    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        let target = self.inner.readlink(node)?;
        if matches!(self.mode, Mode::SymlinkSize) {
            return Ok(format!("{target}-extra"));
        }
        Ok(target)
    }

    fn statfs(&self) -> StatFs {
        self.inner.statfs()
    }
}

fn violation(mode: Mode) -> Violation {
    check_invariants(&Broken::new(mode)).expect_err("the broken filesystem must be rejected")
}

#[test]
fn unsorted_readdir_is_reported() {
    let v = violation(Mode::Unsorted);
    assert!(v.message.contains("not sorted"), "{v}");
}

#[test]
fn wrong_root_is_reported() {
    let v = violation(Mode::WrongRoot);
    assert!(v.message.contains("root()"), "{v}");
}

#[test]
fn reused_node_id_is_reported() {
    let v = violation(Mode::ReuseId);
    assert!(v.message.contains("reused"), "{v}");
}

#[test]
fn attr_mismatch_is_reported() {
    let v = violation(Mode::AttrMismatch);
    assert!(v.message.contains("differ from getattr"), "{v}");
}

#[test]
fn resolving_a_missing_name_is_reported() {
    let v = violation(Mode::ResolveMissing);
    assert!(v.message.contains("lookup on missing name"), "{v}");
}

#[test]
fn ignored_limit_is_reported() {
    let v = violation(Mode::IgnoreLimit);
    assert!(v.message.contains("for limit"), "{v}");
}

#[test]
fn ignored_cursor_is_reported() {
    let v = violation(Mode::IgnoreCursor);
    assert!(v.message.contains("cursor paging"), "{v}");
}

#[test]
fn ignored_empty_cursor_is_reported() {
    let v = violation(Mode::EmptyCursorIgnored);
    assert!(v.message.contains("empty cursor"), "{v}");
}

#[test]
fn wrong_symlink_size_is_reported() {
    let v = violation(Mode::SymlinkSize);
    assert!(v.message.contains("symlink size"), "{v}");
}

#[test]
fn read_at_end_is_reported() {
    let v = violation(Mode::ReadAtEnd);
    assert!(v.message.contains("end of file"), "{v}");
}

#[test]
fn entry_id_mismatch_is_reported() {
    let v = violation(Mode::EntryIdMismatch);
    assert!(v.message.contains("differs from lookup"), "{v}");
}

#[test]
fn invalid_nlink_is_reported() {
    let v = violation(Mode::Nlink);
    assert!(v.message.contains("nlink"), "{v}");
}

#[test]
fn out_of_range_nanos_are_reported() {
    let v = violation(Mode::Nanos);
    assert!(v.message.contains("nanos"), "{v}");
}

#[test]
fn a_directory_with_a_single_link_is_reported() {
    let v = violation(Mode::DirNlink);
    assert!(v.message.contains("nlink"), "{v}");
    assert!(v.message.contains("Dir"), "{v}");
}

#[test]
fn root_attributes_are_checked_too() {
    let v = violation(Mode::RootNanos);
    assert_eq!(v.path, "/");
    assert!(v.message.contains("nanos"), "{v}");
}

#[test]
fn accepting_an_unknown_node_is_reported() {
    let v = violation(Mode::StaleIgnored);
    assert!(v.message.contains("getattr(unknown)"), "{v}");
}

#[test]
fn looking_up_through_a_symlink_is_reported() {
    let v = violation(Mode::LookupSymlink);
    assert!(v.message.contains("lookup(symlink)"), "{v}");
}

#[test]
fn a_wrong_reported_size_is_reported() {
    let v = violation(Mode::SizeLie);
    assert!(v.message.contains("expected 5 for size 5"), "{v}");
}

#[test]
fn a_read_that_overruns_the_buffer_is_reported_not_a_panic() {
    let v = violation(Mode::ReadOverrun);
    assert!(v.message.contains("into a 16 byte buffer"), "{v}");
}

#[test]
fn violation_display_includes_path_and_message() {
    let v = Violation {
        path: "/src".to_owned(),
        message: "boom".to_owned(),
    };
    assert_eq!(v.to_string(), "/src: boom");
}

struct GenNode {
    attr: Attr,
    dir_version: Option<u64>,
    children: Vec<(String, NodeId)>,
}

struct GenTree {
    nodes: std::collections::BTreeMap<NodeId, GenNode>,
}

impl GenTree {
    fn from_nodes(nodes: Vec<(NodeId, GenNode)>) -> Self {
        Self {
            nodes: nodes.into_iter().collect(),
        }
    }

    fn file_node(change: u64) -> GenNode {
        GenNode {
            attr: Attr {
                kind: NodeKind::File,
                size: 4,
                mode: 0o100644,
                nlink: 1,
                uid: 1,
                gid: 1,
                mtime: gitmnt_core::Timestamp { secs: 10, nanos: 0 },
                change,
            },
            dir_version: None,
            children: Vec::new(),
        }
    }

    fn dir_node(version: u64, children: Vec<(&str, NodeId)>) -> GenNode {
        GenNode {
            attr: Attr {
                kind: NodeKind::Dir,
                size: 4096,
                mode: 0o40755,
                nlink: 2,
                uid: 1,
                gid: 1,
                mtime: gitmnt_core::Timestamp { secs: 10, nanos: 0 },
                change: version,
            },
            dir_version: Some(version),
            children: children
                .into_iter()
                .map(|(name, child)| (name.to_owned(), child))
                .collect(),
        }
    }
}

impl Vfs for GenTree {
    fn root(&self) -> NodeId {
        gitmnt_core::ROOT
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        self.readdir(dir, None, usize::MAX)?
            .into_iter()
            .find(|e| e.name == name)
            .map(|e| e.id)
            .ok_or(Error::NotFound)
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
    fn read(&self, _: NodeId, _: u64, _: &mut [u8]) -> Result<usize, Error> {
        Err(Error::NotSupported)
    }
    fn readlink(&self, _: NodeId) -> Result<String, Error> {
        Err(Error::NotSupported)
    }
    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: 4096,
            total_bytes: 4096,
            free_bytes: 4096,
            total_files: self.nodes.len() as u64,
            free_files: 0,
            name_max: gitmnt_core::NAME_MAX as u32,
            fsid: 1,
        }
    }
    fn dir_version(&self, dir: NodeId) -> Option<u64> {
        self.nodes.get(&dir)?.dir_version
    }
}

fn generation_pair() -> (GenTree, GenTree) {
    let prev = GenTree::from_nodes(vec![
        (0, GenTree::dir_node(201, vec![("sub", 1)])),
        (1, GenTree::dir_node(101, vec![("a", 2)])),
        (2, GenTree::file_node(22)),
    ]);
    let next = GenTree::from_nodes(vec![
        (0, GenTree::dir_node(202, vec![("sub", 1)])),
        (1, GenTree::dir_node(102, vec![("a", 3)])),
        (2, GenTree::file_node(22)),
        (3, GenTree::file_node(23)),
    ]);
    (prev, next)
}

#[test]
fn generation_checker_accepts_coherent_swap_and_old_handles() {
    let (prev, next) = generation_pair();
    assert_eq!(
        gitmnt_core::invariants::check_generation_invariants(&prev, &next),
        Ok(())
    );
    assert_eq!(next.getattr(2).unwrap().change, 22);
}

#[test]
fn generation_checker_rejects_stale_node_from_previous_generation() {
    let prev = generation_pair().0;
    // Coherent removal of child 2 (both directory versions updated), except
    // that NodeId 2 is forgotten altogether and answers Stale in next.
    let next = GenTree::from_nodes(vec![
        (0, GenTree::dir_node(203, vec![("sub", 1)])),
        (1, GenTree::dir_node(104, vec![])),
    ]);
    let violation = gitmnt_core::invariants::check_generation_invariants(&prev, &next)
        .expect_err("a node from prev answering Stale in next must be rejected");
    assert_eq!(violation.path, "/sub/a");
    assert!(
        violation.message.contains("Stale"),
        "unexpected message: {violation}"
    );
}

#[test]
fn generation_checker_rejects_node_id_reuse_and_missing_dir_change() {
    let prev = generation_pair().0;
    let bad_id = GenTree::from_nodes(vec![
        (0, GenTree::dir_node(202, vec![("sub", 1)])),
        (1, GenTree::dir_node(102, vec![("a", 2)])),
        (2, GenTree::file_node(23)),
    ]);
    assert!(gitmnt_core::invariants::check_generation_invariants(&prev, &bad_id).is_err());

    let bad_change = GenTree::from_nodes(vec![
        (0, GenTree::dir_node(201, vec![("sub", 1)])),
        (1, GenTree::dir_node(101, vec![("a", 3)])),
        (2, GenTree::file_node(22)),
        (3, GenTree::file_node(23)),
    ]);
    assert!(gitmnt_core::invariants::check_generation_invariants(&prev, &bad_change).is_err());
}
