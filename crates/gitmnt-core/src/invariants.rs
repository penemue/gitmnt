//! Executable form of the [`Vfs`] contract invariants.
//!
//! [`check_invariants`] walks a filesystem from the root and reports the first
//! violation of the contract described in `docs/architecture.md` §6. Every
//! [`Vfs`] implementation is expected to call it from its test suite.
//!
//! The checker reads only: it never mutates the filesystem. Files larger than
//! 64 KiB are checked by their head and tail, so walking a large repository
//! stays cheap.

use std::collections::BTreeMap;
use std::fmt;

use crate::{Attr, DirEntry, Error, NAME_MAX, NodeId, NodeKind, ROOT, Vfs};

/// Maximum directory nesting the checker walks into.
const MAX_DEPTH: usize = 1024;

/// Maximum number of nodes the checker visits, to bound a runaway tree.
const MAX_NODES: usize = 200_000;

/// Page size used when checking cursor paging.
const PAGE: usize = 2;

/// Largest file the checker reads in full, in bytes.
const FULL_READ_LIMIT: u64 = 64 * 1024;

/// Chunk size used when reading a file in full.
const CHUNK: usize = 8 * 1024;

/// Mixed head/tail window used to tie the content of a file to its size.
const WINDOW: usize = 16;

/// Default name of the missing-name probe; the checker appends `x` when the root
/// listing already contains it.
pub const MISSING: &str = "gitmnt-invariants-missing-probe";

/// A [`NodeId`] that was never handed out; [`u64::MAX`] is reserved for this.
pub const UNKNOWN_NODE: NodeId = u64::MAX;

/// A valid UTF-8 string that is longer than [`NAME_MAX`] and consists only of
/// the bytewise-largest code point, so it is greater than any valid name.
fn after_all() -> String {
    "\u{10FFFF}".repeat(NAME_MAX / 4 + 1)
}

/// The first contract violation found by [`check_invariants`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Violation {
    /// Path of the node the violation was found at (`/` for the root).
    pub path: String,
    /// What exactly is wrong.
    pub message: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for Violation {}

/// Walk `vfs` from the root and check the [`Vfs`] contract.
///
/// Returns the first violation found, or `Ok(())` when the whole tree obeys
/// the contract. The checker reads every directory, compares `readdir` against
/// `getattr` and `lookup`, pages through listings with the cursor, checks file
/// content against [`Attr::size`], and probes the documented error cases.
/// When `parent` is supported (does not answer [`Error::NotSupported`] to
/// everything), the checker also verifies `parent` of every listed entry
/// against the directory it was listed from, and probes `parent(root)`
/// ([`Error::NotFound`]) and `parent` of an unknown node ([`Error::Stale`]).
pub fn check_invariants<V: Vfs + ?Sized>(vfs: &V) -> Result<(), Violation> {
    Checker {
        vfs,
        seen: BTreeMap::new(),
        missing: Some(MISSING.to_owned()),
        max_nodes: MAX_NODES,
    }
    .run()
}

/// Walk the subtree rooted at `start` and check the [`Vfs`] contract on it.
///
/// This is [`check_invariants`] for a subtree the root does not list, such as
/// a `/rev/<sha>` directory: the checks are the same, except that the probes
/// which are about the root — the identity of `root()`, the missing-name probe
/// and the global error cases — are skipped, and the paths in a [`Violation`]
/// start at `/` instead of the real path of `start`.
///
/// Returns [`Violation`] when `start` is unknown or is not a directory.
pub fn check_invariants_at<V: Vfs + ?Sized>(vfs: &V, start: NodeId) -> Result<(), Violation> {
    Checker {
        vfs,
        seen: BTreeMap::new(),
        missing: None,
        max_nodes: MAX_NODES,
    }
    .run_at(start)
}

struct Checker<'a, V: Vfs + ?Sized> {
    vfs: &'a V,
    /// `NodeId` → path; catches an identifier reused for another object.
    seen: BTreeMap<NodeId, String>,
    /// A name that is absent from the root directory, or `None` when every
    /// candidate was taken.
    missing: Option<String>,
    max_nodes: usize,
}

impl<V: Vfs + ?Sized> Checker<'_, V> {
    fn run(&mut self) -> Result<(), Violation> {
        let root = self.vfs.root();
        if root != ROOT {
            return Err(fail(
                "/",
                format!("root() returned {root}, expected {ROOT}"),
            ));
        }
        let attr = self.attr(root, "/")?;
        if attr.kind != NodeKind::Dir {
            return Err(fail("/", "root is not a directory"));
        }
        self.check_attr_rules(&attr, "/")?;
        self.seen.insert(root, "/".to_owned());

        // The "missing" probe must really be absent, even if the tree happens
        // to contain an entry with the default probe name. The candidate is
        // kept within NAME_MAX; if every candidate is taken, the probe is
        // skipped.
        let entries = self
            .vfs
            .readdir(root, None, usize::MAX)
            .map_err(|e| fail("/", format!("readdir failed: {e}")))?;
        if let Some(probe) = self.missing.as_mut() {
            while probe.len() < NAME_MAX && entries.iter().any(|entry| &entry.name == probe) {
                probe.push('x');
            }
            if entries.iter().any(|entry| &entry.name == probe) {
                self.missing = None;
            }
        }

        self.check_globals(root)?;
        self.walk(root, "/", 0)
    }

    /// Walks the subtree of `start` without the probes that belong to the root.
    fn run_at(&mut self, start: NodeId) -> Result<(), Violation> {
        let attr = self.attr(start, "/")?;
        if attr.kind != NodeKind::Dir {
            return Err(fail("/", "the starting node is not a directory"));
        }
        self.check_attr_rules(&attr, "/")?;
        self.seen.insert(start, "/".to_owned());
        self.walk(start, "/", 0)
    }

    /// Checks that need nothing but the root node.
    fn check_globals(&self, root: NodeId) -> Result<(), Violation> {
        let mut buf = [0u8; 8];

        self.expect_error(
            "/",
            "getattr(unknown)",
            self.vfs.getattr(UNKNOWN_NODE),
            Error::Stale,
        )?;
        self.expect_error(
            "/",
            "lookup(unknown)",
            self.vfs.lookup(UNKNOWN_NODE, "x"),
            Error::Stale,
        )?;
        self.expect_error(
            "/",
            "readdir(unknown)",
            self.vfs.readdir(UNKNOWN_NODE, None, 1),
            Error::Stale,
        )?;
        self.expect_error(
            "/",
            "read(unknown)",
            self.vfs.read(UNKNOWN_NODE, 0, &mut buf),
            Error::Stale,
        )?;
        self.expect_error(
            "/",
            "readlink(unknown)",
            self.vfs.readlink(UNKNOWN_NODE),
            Error::Stale,
        )?;

        for name in ["", ".", "..", "a/b"] {
            self.expect_error(
                "/",
                &format!("lookup({name:?})"),
                self.vfs.lookup(root, name),
                Error::NotFound,
            )?;
        }

        let long = "x".repeat(NAME_MAX + 1);
        self.expect_error(
            "/",
            "lookup(long name)",
            self.vfs.lookup(root, &long),
            Error::NameTooLong,
        )?;

        if let Some(missing) = &self.missing {
            self.expect_error(
                "/",
                "lookup on missing name",
                self.vfs.lookup(root, missing),
                Error::NotFound,
            )?;
        }
        self.expect_error(
            "/",
            "readlink(root)",
            self.vfs.readlink(root),
            Error::NotSymlink,
        )?;
        self.expect_error(
            "/",
            "read(root)",
            self.vfs.read(root, 0, &mut buf),
            Error::IsDir,
        )?;

        match self.vfs.parent(root) {
            Err(Error::NotFound | Error::NotSupported) => {}
            Ok(p) => {
                return Err(fail(
                    "/",
                    format!("parent(root) returned {p}, expected NotFound"),
                ));
            }
            Err(e) => {
                return Err(fail(
                    "/",
                    format!("parent(root) returned {e}, expected NotFound"),
                ));
            }
        }
        match self.vfs.parent(UNKNOWN_NODE) {
            Err(Error::Stale | Error::NotSupported) => {}
            Ok(p) => {
                return Err(fail(
                    "/",
                    format!("parent(unknown) returned {p}, expected Stale"),
                ));
            }
            Err(e) => {
                return Err(fail(
                    "/",
                    format!("parent(unknown) returned {e}, expected Stale"),
                ));
            }
        }

        let stats = self.vfs.statfs();
        if stats.block_size == 0 {
            return Err(fail("/", "statfs().block_size is zero"));
        }
        if stats.name_max as usize != NAME_MAX {
            return Err(fail(
                "/",
                format!(
                    "statfs().name_max is {}, expected {NAME_MAX}",
                    stats.name_max
                ),
            ));
        }
        Ok(())
    }

    fn walk(&mut self, dir: NodeId, path: &str, depth: usize) -> Result<(), Violation> {
        if depth > MAX_DEPTH {
            return Err(fail(path, "directory nesting is too deep"));
        }

        let entries = self
            .vfs
            .readdir(dir, None, usize::MAX)
            .map_err(|e| fail(path, format!("readdir failed: {e}")))?;
        self.check_listing(path, &entries)?;
        self.check_paging(dir, path, &entries)?;

        let mut probe = [0u8; 8];
        self.expect_error(
            path,
            "read(dir)",
            self.vfs.read(dir, 0, &mut probe),
            Error::IsDir,
        )?;

        for entry in &entries {
            let child_path = join(path, &entry.name);
            self.check_entry(dir, entry, &child_path)?;
            match entry.attr.kind {
                NodeKind::Dir => self.walk(entry.id, &child_path, depth + 1)?,
                NodeKind::File => self.check_file(entry.id, &child_path)?,
                NodeKind::Symlink => self.check_symlink(entry.id, &entry.attr, &child_path)?,
            }
        }
        Ok(())
    }

    /// Names are sorted by bytes, unique, and valid single components.
    fn check_listing(&self, path: &str, entries: &[DirEntry]) -> Result<(), Violation> {
        for pair in entries.windows(2) {
            let (a, b) = (&pair[0].name, &pair[1].name);
            if a == b {
                return Err(fail(path, format!("duplicate name in readdir: {a:?}")));
            }
            if a.as_bytes() > b.as_bytes() {
                return Err(fail(
                    path,
                    format!("readdir is not sorted: {a:?} before {b:?}"),
                ));
            }
        }
        for entry in entries {
            let name = &entry.name;
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                return Err(fail(
                    path,
                    format!("invalid entry name in readdir: {name:?}"),
                ));
            }
            if name.len() > NAME_MAX {
                return Err(fail(
                    path,
                    format!("entry name is longer than NAME_MAX: {name:?}"),
                ));
            }
        }
        Ok(())
    }

    /// `limit == 0` yields nothing, a small limit yields a prefix, cursor paging
    /// reproduces the whole listing, and a cursor is an opaque string that need
    /// not name an existing entry.
    fn check_paging(&self, dir: NodeId, path: &str, entries: &[DirEntry]) -> Result<(), Violation> {
        let none = self.page(dir, path, None, 0)?;
        if !none.is_empty() {
            return Err(fail(path, "readdir with limit 0 returned entries"));
        }

        let one = self.page(dir, path, None, 1)?;
        if one.len() != entries.len().min(1) || one != entries[..one.len()] {
            return Err(fail(
                path,
                "readdir with limit 1 is not a prefix of the full listing",
            ));
        }

        let mut paged: Vec<DirEntry> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.page(dir, path, after.as_deref(), PAGE)?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|entry| entry.name.clone());
            paged.extend(page);
            if paged.len() > entries.len() {
                return Err(fail(
                    path,
                    "cursor paging returned more entries than readdir",
                ));
            }
        }
        if paged != entries {
            return Err(fail(
                path,
                "cursor paging does not reproduce the full readdir listing",
            ));
        }

        // Every name is greater than the empty string, so `after = ""` lists
        // everything.
        self.check_after(
            dir,
            path,
            "",
            entries,
            "readdir with an empty cursor is not the full listing",
        )?;

        // A cursor greater than every name yields nothing.
        let beyond = self.page(dir, path, Some(&after_all()), usize::MAX)?;
        if !beyond.is_empty() {
            return Err(fail(
                path,
                "readdir with a cursor above every name returned entries",
            ));
        }

        // A cursor that is not an existing name, sitting between two names.
        if let Some(first) = entries.first() {
            let probe = format!("{}\0", first.name);
            self.check_after(
                dir,
                path,
                &probe,
                entries,
                "readdir with a cursor that is not an entry name returned the wrong page",
            )?;
        }
        Ok(())
    }

    /// `readdir(dir, Some(after), usize::MAX)` must equal `entries` filtered to
    /// names strictly greater than `after`, bytewise.
    fn check_after(
        &self,
        dir: NodeId,
        path: &str,
        after: &str,
        entries: &[DirEntry],
        message: &str,
    ) -> Result<(), Violation> {
        let expected: Vec<DirEntry> = entries
            .iter()
            .filter(|entry| entry.name.as_bytes() > after.as_bytes())
            .cloned()
            .collect();
        let got = self.page(dir, path, Some(after), usize::MAX)?;
        if got != expected {
            return Err(fail(path, message));
        }
        Ok(())
    }

    fn page(
        &self,
        dir: NodeId,
        path: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Violation> {
        let page = self
            .vfs
            .readdir(dir, after, limit)
            .map_err(|e| fail(path, format!("readdir failed: {e}")))?;
        if page.len() > limit {
            return Err(fail(
                path,
                format!("readdir returned {} entries for limit {limit}", page.len()),
            ));
        }
        Ok(page)
    }

    fn check_entry(&mut self, dir: NodeId, entry: &DirEntry, path: &str) -> Result<(), Violation> {
        let id = self
            .vfs
            .lookup(dir, &entry.name)
            .map_err(|e| fail(path, format!("lookup failed: {e}")))?;

        if id != entry.id {
            return Err(fail(
                path,
                format!(
                    "readdir entry id {} differs from lookup {} for {:?}",
                    entry.id, id, entry.name
                ),
            ));
        }

        if let Some(previous) = self.seen.get(&id) {
            if previous != path {
                return Err(fail(
                    path,
                    format!("NodeId {id} is reused for another path (already {previous})"),
                ));
            }
        } else {
            self.seen.insert(id, path.to_owned());
        }
        if self.seen.len() > self.max_nodes {
            return Err(fail(
                path,
                format!(
                    "more than {} nodes reached; the tree looks runaway",
                    self.max_nodes
                ),
            ));
        }

        let attr = self.attr(id, path)?;
        if attr != entry.attr {
            return Err(fail(path, "readdir entry attributes differ from getattr"));
        }
        self.check_attr_rules(&attr, path)?;

        match self.vfs.parent(entry.id) {
            Ok(p) if p == dir => Ok(()),
            Ok(p) => Err(fail(path, format!("parent returned {p}, expected {dir}"))),
            Err(Error::NotSupported) => Ok(()),
            Err(e) => Err(fail(path, format!("parent failed: {e}"))),
        }
    }

    /// Rules that [`Checker::attr`] cannot state: link counts and the range of
    /// the nanosecond field.
    fn check_attr_rules(&self, attr: &Attr, path: &str) -> Result<(), Violation> {
        let expected_nlink = match attr.kind {
            NodeKind::File | NodeKind::Symlink => attr.nlink == 1,
            NodeKind::Dir => attr.nlink >= 2,
        };
        if !expected_nlink {
            return Err(fail(
                path,
                format!("nlink {} is invalid for {:?}", attr.nlink, attr.kind),
            ));
        }
        if attr.mtime.nanos >= 1_000_000_000 {
            return Err(fail(
                path,
                format!(
                    "mtime.nanos is {}, must be below one second",
                    attr.mtime.nanos
                ),
            ));
        }
        Ok(())
    }

    fn check_file(&self, file: NodeId, path: &str) -> Result<(), Violation> {
        self.expect_error(
            path,
            "readlink(file)",
            self.vfs.readlink(file),
            Error::NotSymlink,
        )?;
        self.expect_error(
            path,
            "lookup(file)",
            self.vfs.lookup(file, "x"),
            Error::NotDir,
        )?;
        self.expect_error(
            path,
            "readdir(file)",
            self.vfs.readdir(file, None, 1),
            Error::NotDir,
        )?;

        let size = self.attr(file, path)?.size;
        let mut buf = [0u8; WINDOW];
        let at_end = self
            .vfs
            .read(file, size, &mut buf)
            .map_err(|e| fail(path, format!("read at end failed: {e}")))?;
        if at_end != 0 {
            return Err(fail(path, "read at the end of file returned data"));
        }
        let past_end = self
            .vfs
            .read(file, size.saturating_add(1), &mut buf)
            .map_err(|e| fail(path, format!("read past end failed: {e}")))?;
        if past_end != 0 {
            return Err(fail(path, "read past the end of file returned data"));
        }
        let empty = self
            .vfs
            .read(file, 0, &mut [])
            .map_err(|e| fail(path, format!("read into an empty buffer failed: {e}")))?;
        if empty != 0 {
            return Err(fail(path, "read into an empty buffer returned data"));
        }

        // Two reads of the same range must agree, and never overrun the buffer.
        let mut first = [0u8; WINDOW];
        let mut second = [0u8; WINDOW];
        let n = self.read_checked(file, 0, &mut first, path)?;
        let m = self.read_checked(file, 0, &mut second, path)?;
        if n != m || first[..n] != second[..m] {
            return Err(fail(path, "two identical reads returned different data"));
        }
        let head = size.min(WINDOW as u64) as usize;
        if n != head {
            return Err(fail(
                path,
                format!("read at offset 0 returned {n} bytes, expected {head} for size {size}"),
            ));
        }

        // The tail ties the reported size to real content, for any file size.
        if size >= WINDOW as u64 {
            let mut tail = [0u8; WINDOW];
            let got = self.read_checked(file, size - WINDOW as u64, &mut tail, path)?;
            if got != WINDOW {
                return Err(fail(
                    path,
                    format!("read of the last {WINDOW} bytes returned {got} bytes"),
                ));
            }
        }

        if size > FULL_READ_LIMIT {
            return Ok(());
        }

        // Small files are read in full: the total must equal `size`, and
        // offset reads must agree with the whole-file content.
        let content = self.read_all(file, size, path)?;
        if size as usize >= WINDOW && content[..WINDOW] != first[..WINDOW] {
            return Err(fail(path, "a full read disagrees with a read at offset 0"));
        }
        if content.len() > WINDOW + 8 {
            let mut mid = [0u8; 8];
            let got = self.read_checked(file, WINDOW as u64, &mut mid, path)?;
            if got != mid.len() {
                return Err(fail(
                    path,
                    format!("read of 8 bytes in the middle of the file returned {got}"),
                ));
            }
            if mid != content[WINDOW..WINDOW + 8] {
                return Err(fail(
                    path,
                    "a read in the middle disagrees with a full read",
                ));
            }
        }
        Ok(())
    }

    /// Read a file from offset 0 until the end, and check the total against
    /// `size`.
    fn read_all(&self, file: NodeId, size: u64, path: &str) -> Result<Vec<u8>, Violation> {
        let mut content: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; CHUNK];
        let mut offset = 0u64;
        loop {
            let got = self
                .vfs
                .read(file, offset, &mut chunk)
                .map_err(|e| fail(path, format!("read failed: {e}")))?;
            if got > chunk.len() {
                return Err(fail(
                    path,
                    format!(
                        "read returned {got} bytes into a {} byte buffer",
                        chunk.len()
                    ),
                ));
            }
            if got == 0 {
                break;
            }
            content.extend_from_slice(&chunk[..got]);
            offset += got as u64;
            if content.len() as u64 > size {
                return Err(fail(
                    path,
                    format!("file content exceeds the reported size {size}"),
                ));
            }
        }
        if content.len() as u64 != size {
            return Err(fail(
                path,
                format!(
                    "file content is {} bytes, but the reported size is {size}",
                    content.len()
                ),
            ));
        }
        Ok(content)
    }

    /// A read whose result must not exceed the buffer length.
    fn read_checked(
        &self,
        file: NodeId,
        offset: u64,
        buf: &mut [u8],
        path: &str,
    ) -> Result<usize, Violation> {
        let got = self
            .vfs
            .read(file, offset, buf)
            .map_err(|e| fail(path, format!("read failed: {e}")))?;
        if got > buf.len() {
            return Err(fail(
                path,
                format!("read returned {got} bytes into a {} byte buffer", buf.len()),
            ));
        }
        Ok(got)
    }

    fn check_symlink(&self, link: NodeId, attr: &Attr, path: &str) -> Result<(), Violation> {
        let mut buf = [0u8; 8];
        self.expect_error(
            path,
            "read(symlink)",
            self.vfs.read(link, 0, &mut buf),
            Error::NotSupported,
        )?;
        self.expect_error(
            path,
            "readdir(symlink)",
            self.vfs.readdir(link, None, 1),
            Error::NotDir,
        )?;
        self.expect_error(
            path,
            "lookup(symlink)",
            self.vfs.lookup(link, "x"),
            Error::NotDir,
        )?;

        let target = self
            .vfs
            .readlink(link)
            .map_err(|e| fail(path, format!("readlink failed: {e}")))?;
        if target.is_empty() {
            return Err(fail(path, "symlink target is empty"));
        }
        if target.len() as u64 != attr.size {
            return Err(fail(
                path,
                format!(
                    "symlink size is {}, but the target is {} bytes",
                    attr.size,
                    target.len()
                ),
            ));
        }
        Ok(())
    }

    /// `getattr` plus the rule that `mode` file-type bits agree with `kind`.
    fn attr(&self, id: NodeId, path: &str) -> Result<Attr, Violation> {
        let attr = self
            .vfs
            .getattr(id)
            .map_err(|e| fail(path, format!("getattr failed: {e}")))?;
        match mode_kind(attr.mode) {
            Some(kind) if kind == attr.kind => Ok(attr),
            Some(kind) => Err(fail(
                path,
                format!(
                    "mode {:o} says {kind:?} but kind is {:?}",
                    attr.mode, attr.kind
                ),
            )),
            None => Err(fail(
                path,
                format!("mode {:o} has no file type bits", attr.mode),
            )),
        }
    }

    fn expect_error<T: fmt::Debug>(
        &self,
        path: &str,
        what: &str,
        result: Result<T, Error>,
        expected: Error,
    ) -> Result<(), Violation> {
        match result {
            Err(actual) if actual == expected => Ok(()),
            Err(actual) => Err(fail(
                path,
                format!("{what} returned {actual:?}, expected {expected:?}"),
            )),
            Ok(value) => Err(fail(
                path,
                format!("{what} succeeded with {value:?}, expected {expected:?}"),
            )),
        }
    }
}

/// Check invariants that relate an ordered pair of snapshot generations.
///
/// Given `prev` and `next` as `Vfs` views of an earlier and a later generation
/// of the same filesystem, checks that:
/// * a `NodeId` listed in `prev` never answers [`Error::Stale`] in `next` —
///   while the caller keeps `prev` alive, old handles must keep resolving in
///   `next`, even after the node stopped being reachable from `next`'s root;
/// * `NodeId`s are never reused for a different path or kind across
///   generations, and a non-directory `NodeId` never changes its attributes
///   (so its content and `change` never change behind a handle), even when
///   queried in `next` after the node stopped being reachable from `next`'s
///   root;
/// * a directory's `change` attribute (and its `dir_version` when exposed)
///   changes **if and only if** its child set or a child's version changes,
///   including synthetic namespace directories across a generation swap.
///
/// This checker never relaxes the first rule, so callers must pass a `next` that
/// still holds every node of `prev`. `/remotes` overlay compaction prunes
/// superseded `/remotes` nodes from the compacted generation (making them
/// `Stale` there while the pinned old generation keeps resolving them); once
/// that has happened, check the new view with [`check_invariants`] and old
/// subtrees with [`check_invariants_at`] instead of crossing the pruning.
///
/// Returns the first violation found.
pub fn check_generation_invariants<P: Vfs + ?Sized, N: Vfs + ?Sized>(
    prev: &P,
    next: &N,
) -> Result<(), Violation> {
    let prev_root = prev.root();
    let next_root = next.root();
    if prev_root != next_root {
        return Err(Violation {
            path: "/".to_owned(),
            message: format!("root changed across generations: {prev_root} -> {next_root}"),
        });
    }

    let prev_nodes = collect_generation(prev)?;
    let next_nodes = collect_generation(next)?;

    for (id, prev_entry) in &prev_nodes {
        let next_entry = match next_nodes.get(id) {
            Some(entry) => entry.clone(),
            None => match read_generation_node(next, *id, &prev_entry.path) {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    return Err(fail(
                        &prev_entry.path,
                        format!(
                            "NodeId {id} listed in an earlier generation answers Stale in a later generation"
                        ),
                    ));
                }
                Err(v) => return Err(v),
            },
        };
        check_node_transition(prev_entry, &next_entry, prev_entry.path.clone(), *id)?;
    }
    Ok(())
}

#[derive(Clone)]
struct GenerationNode {
    path: String,
    attr: Attr,
    version: Option<u64>,
    child_links: Vec<(String, NodeId, u64)>,
}

impl GenerationNode {
    fn child_versions(&self) -> Vec<(String, u64)> {
        let mut pairs: Vec<(String, u64)> = self
            .child_links
            .iter()
            .map(|(name, _, v)| (name.clone(), *v))
            .collect();
        pairs.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        pairs
    }
}

fn child_listing_version<V: Vfs + ?Sized>(vfs: &V, id: NodeId, change: u64) -> u64 {
    vfs.dir_version(id).unwrap_or(change)
}

fn read_generation_node<V: Vfs + ?Sized>(
    vfs: &V,
    id: NodeId,
    path: &str,
) -> Result<Option<GenerationNode>, Violation> {
    let attr = match vfs.getattr(id) {
        Ok(attr) => attr,
        Err(Error::Stale) => return Ok(None),
        Err(e) => {
            return Err(fail(
                path,
                format!("getattr of an earlier-generation node failed: {e}"),
            ));
        }
    };
    let version = vfs.dir_version(id);
    let mut child_links = Vec::new();
    if attr.kind == NodeKind::Dir {
        let entries = vfs.readdir(id, None, usize::MAX).map_err(|e| {
            fail(
                path,
                format!("readdir of an earlier-generation directory failed: {e}"),
            )
        })?;
        for entry in &entries {
            let v = child_listing_version(vfs, entry.id, entry.attr.change);
            child_links.push((entry.name.clone(), entry.id, v));
        }
    }
    Ok(Some(GenerationNode {
        path: path.to_owned(),
        attr,
        version,
        child_links,
    }))
}

fn collect_generation<V: Vfs + ?Sized>(
    vfs: &V,
) -> Result<BTreeMap<NodeId, GenerationNode>, Violation> {
    let root = vfs.root();
    let mut nodes = BTreeMap::new();
    let mut stack = vec![(root, "/".to_owned(), 0usize)];
    while let Some((id, path, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(fail(&path, "generation traversal depth exceeded"));
        }
        let Some(node) = read_generation_node(vfs, id, &path)? else {
            return Err(fail(&path, "listed node is Stale in its own generation"));
        };
        for (name, child_id, _) in &node.child_links {
            stack.push((*child_id, join(&path, name), depth + 1));
        }
        nodes.insert(id, node);
        if nodes.len() > MAX_NODES {
            return Err(fail(&path, "generation has too many nodes"));
        }
    }
    Ok(nodes)
}

fn check_node_transition(
    prev: &GenerationNode,
    next: &GenerationNode,
    path: String,
    id: NodeId,
) -> Result<(), Violation> {
    if prev.path != next.path {
        return Err(fail(
            &path,
            format!(
                "NodeId {id} reused across generations for paths {} and {}",
                prev.path, next.path
            ),
        ));
    }
    if prev.attr.kind != next.attr.kind {
        return Err(fail(
            &path,
            format!("NodeId {id} changed kind across generations"),
        ));
    }

    if prev.attr.kind != NodeKind::Dir {
        if prev.attr != next.attr {
            return Err(fail(
                &path,
                format!("NodeId {id} reused for different content across generations"),
            ));
        }
        return Ok(());
    }

    let stable_prev = (
        prev.attr.size,
        prev.attr.mode,
        prev.attr.uid,
        prev.attr.gid,
        prev.attr.mtime,
    );
    let stable_next = (
        next.attr.size,
        next.attr.mode,
        next.attr.uid,
        next.attr.gid,
        next.attr.mtime,
    );
    if stable_prev != stable_next {
        return Err(fail(
            &path,
            format!("directory NodeId {id} changed non-version attributes across generations"),
        ));
    }

    let change_changed = prev.attr.change != next.attr.change;
    let children_changed = prev.child_versions() != next.child_versions();
    if change_changed != children_changed {
        return Err(fail(
            &path,
            if change_changed {
                "directory change attribute changed although its child set and child versions did not"
            } else {
                "directory change attribute did not change although its child set or a child's version changed"
            },
        ));
    }

    if let (Some(prev_v), Some(next_v)) = (prev.version, next.version)
        && (prev_v != next_v) != change_changed
    {
        return Err(fail(
            &path,
            format!("dir_version of directory NodeId {id} disagrees with its change attribute"),
        ));
    }
    Ok(())
}

fn fail(path: &str, message: impl Into<String>) -> Violation {
    Violation {
        path: path.to_owned(),
        message: message.into(),
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn mode_kind(mode: u32) -> Option<NodeKind> {
    match mode & 0o170000 {
        0o040000 => Some(NodeKind::Dir),
        0o100000 => Some(NodeKind::File),
        0o120000 => Some(NodeKind::Symlink),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StatFs, testing::MemVfs};

    struct Lookup20(MemVfs);

    impl Vfs for Lookup20 {
        fn root(&self) -> NodeId {
            self.0.root()
        }

        fn lookup(&self, _dir: NodeId, _name: &str) -> Result<NodeId, Error> {
            Ok(20)
        }

        fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
            self.0.getattr(node)
        }

        fn readdir(
            &self,
            dir: NodeId,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Vec<DirEntry>, Error> {
            self.0.readdir(dir, after, limit)
        }

        fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
            self.0.read(node, offset, buf)
        }

        fn readlink(&self, node: NodeId) -> Result<String, Error> {
            self.0.readlink(node)
        }

        fn statfs(&self) -> StatFs {
            self.0.statfs()
        }
    }

    #[test]
    fn readdir_vs_lookup_id_mismatch_names_both_ids_in_order() {
        let mut inner = MemVfs::new();
        let real_id = inner.file(ROOT, "file", b"data");
        assert_ne!(real_id, 10);
        let entry = inner
            .readdir(ROOT, None, usize::MAX)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let entry = DirEntry { id: 10, ..entry };

        let vfs = Lookup20(inner);
        let mut checker = Checker {
            vfs: &vfs,
            seen: BTreeMap::new(),
            missing: None,
            max_nodes: MAX_NODES,
        };
        let violation = checker
            .check_entry(ROOT, &entry, "/file")
            .expect_err("mismatched ids must be reported");

        assert_eq!(violation.path, "/file");
        assert_eq!(
            violation.message,
            "readdir entry id 10 differs from lookup 20 for \"file\""
        );
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ParentMode {
        Correct,
        WrongChild,
        RootHasParent,
        UnknownNotFound,
    }

    struct WithParent {
        inner: MemVfs,
        parents: BTreeMap<NodeId, NodeId>,
        mode: ParentMode,
        wrong_node: NodeId,
    }

    impl WithParent {
        fn new(mode: ParentMode) -> Self {
            let mut inner = MemVfs::valid_tree();
            let sub = inner.dir(ROOT, "sub");
            let wrong_node = inner.file(sub, "child", b"data");
            let mut parents = BTreeMap::new();
            Self::collect(&inner, ROOT, &mut parents);
            Self {
                inner,
                parents,
                mode,
                wrong_node,
            }
        }

        fn collect(vfs: &MemVfs, dir: NodeId, out: &mut BTreeMap<NodeId, NodeId>) {
            for entry in vfs.readdir(dir, None, usize::MAX).unwrap() {
                out.insert(entry.id, dir);
                if entry.attr.kind == NodeKind::Dir {
                    Self::collect(vfs, entry.id, out);
                }
            }
        }
    }

    impl Vfs for WithParent {
        fn root(&self) -> NodeId {
            self.inner.root()
        }

        fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
            match self.mode {
                ParentMode::WrongChild if node == self.wrong_node => return Ok(ROOT),
                ParentMode::RootHasParent if node == ROOT => return Ok(ROOT),
                ParentMode::UnknownNotFound if node == UNKNOWN_NODE => {
                    return Err(Error::NotFound);
                }
                _ => {}
            }
            if node == ROOT {
                return Err(Error::NotFound);
            }
            match self.parents.get(&node) {
                Some(&p) => Ok(p),
                None => Err(Error::Stale),
            }
        }

        fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
            self.inner.lookup(dir, name)
        }

        fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
            self.inner.getattr(node)
        }

        fn readdir(
            &self,
            dir: NodeId,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Vec<DirEntry>, Error> {
            self.inner.readdir(dir, after, limit)
        }

        fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
            self.inner.read(node, offset, buf)
        }

        fn readlink(&self, node: NodeId) -> Result<String, Error> {
            self.inner.readlink(node)
        }

        fn statfs(&self) -> StatFs {
            self.inner.statfs()
        }
    }

    #[test]
    fn parent_correct_implementation_passes() {
        assert_eq!(
            check_invariants(&WithParent::new(ParentMode::Correct)),
            Ok(())
        );
    }

    #[test]
    fn parent_default_not_supported_passes() {
        let mut vfs = MemVfs::valid_tree();
        vfs.dir(ROOT, "extra");
        assert_eq!(check_invariants(&vfs), Ok(()));
    }

    #[test]
    fn parent_wrong_entry_parent_is_rejected() {
        let vfs = WithParent::new(ParentMode::WrongChild);
        let violation = check_invariants(&vfs).expect_err("wrong entry parent must fail");
        assert!(violation.message.contains("parent"), "{violation:?}");
        assert_eq!(violation.path, "/sub/child");
    }

    #[test]
    fn parent_of_root_returning_node_is_rejected() {
        let vfs = WithParent::new(ParentMode::RootHasParent);
        let violation = check_invariants(&vfs).expect_err("parent(root) must fail");
        assert!(violation.message.contains("parent(root)"), "{violation:?}");
    }

    #[test]
    fn parent_of_unknown_returning_not_found_is_rejected() {
        let vfs = WithParent::new(ParentMode::UnknownNotFound);
        let violation = check_invariants(&vfs).expect_err("parent(unknown) must fail");
        assert!(
            violation.message.contains("parent(unknown)"),
            "{violation:?}"
        );
    }

    #[test]
    fn max_nodes_allows_exact_limit_and_rejects_one_more() {
        const LIMIT: usize = 3;

        // `run` inserts the root into `seen`, so a tree of LIMIT total nodes
        // has LIMIT - 1 files under the root.
        let mut exact = MemVfs::new();
        for i in 0..(LIMIT - 1) {
            exact.file(ROOT, &format!("f{i}"), b"x");
        }
        let mut checker = Checker {
            vfs: &exact,
            seen: BTreeMap::new(),
            missing: None,
            max_nodes: LIMIT,
        };
        assert_eq!(checker.run(), Ok(()));

        let mut over = MemVfs::new();
        for i in 0..LIMIT {
            over.file(ROOT, &format!("f{i}"), b"x");
        }
        let mut checker = Checker {
            vfs: &over,
            seen: BTreeMap::new(),
            missing: None,
            max_nodes: LIMIT,
        };
        let violation = checker
            .run()
            .expect_err("N + 1 nodes must exceed the limit");
        assert_eq!(violation.path, format!("/f{}", LIMIT - 1));
        assert_eq!(
            violation.message,
            format!("more than {LIMIT} nodes reached; the tree looks runaway")
        );
    }
}
