//! Tests of the read-only snapshot over a fixture repository.

use gitmnt_core::invariants::{check_invariants, check_invariants_at};
use gitmnt_core::{Error, NAME_MAX, NodeId, NodeKind, Snapshot, Timestamp, Vfs};
use gitmnt_git::fixture::{
    ANNOTATED_TAG, BINARY_CONTENT, BINARY_FILE, BRANCH_ONLY_CONTENT, BRANCH_ONLY_FILE, EMPTY_FILE,
    EXEC_CONTENT, EXEC_FILE, Fixture, GITLINK_PATH, HELLO_CONTENT, HELLO_FILE, LIGHTWEIGHT_TAG,
    MAIN_BRANCH, NESTED_BRANCH, NESTED_CONTENT, NESTED_FILE, SECOND_COMMIT_TIME, SECOND_CONTENT,
    SECOND_FILE, SYMLINK, UNICODE_FILE, git_command,
};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};

/// The snapshot under test and the fixture it was built from.
struct Case {
    fixture: Fixture,
    snapshot: Snapshot,
}

impl Case {
    fn new() -> Self {
        let fixture = Fixture::new();
        let snapshot = Snapshot::open(fixture.repo_path()).expect("open the snapshot");
        Self { fixture, snapshot }
    }

    /// Walks `/` + `components`, panicking with the component that failed.
    ///
    /// A component may itself contain `/` — repository paths keep their
    /// directory parts in one string, so such a component is split into the
    /// path components it stands for.
    fn at(&self, components: &[&str]) -> NodeId {
        let mut node = self.snapshot.root();
        for name in components.iter().flat_map(|part| part.split('/')) {
            node = self
                .snapshot
                .lookup(node, name)
                .unwrap_or_else(|err| panic!("lookup {name:?} failed: {err:?}"));
        }
        node
    }

    /// The names `dir` lists, in listing order.
    fn names(&self, dir: NodeId) -> Vec<String> {
        self.snapshot
            .readdir(dir, None, usize::MAX)
            .expect("list the directory")
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    /// The whole content of a regular file.
    fn read_all(&self, node: NodeId) -> Vec<u8> {
        let size = usize::try_from(self.snapshot.getattr(node).expect("stat").size).expect("size");
        let mut buf = vec![0u8; size];
        let read = self.snapshot.read(node, 0, &mut buf).expect("read");
        assert_eq!(read, size, "a full read returns the size of the file");
        buf
    }
}

#[test]
fn invariants_hold_on_the_fixture() {
    let case = Case::new();
    check_invariants(&case.snapshot).expect("the contract holds");

    // The checker must hold just as well after a `/rev` subtree was built —
    // both over the whole tree and inside the subtree the root does not list.
    let head = case.fixture.rev_parse("main");
    let rev = case.at(&["rev", &head]);
    check_invariants(&case.snapshot).expect("the contract still holds");
    check_invariants_at(&case.snapshot, rev).expect("the built /rev subtree obeys the contract");
}

#[test]
fn root_lists_the_four_namespaces() {
    let case = Case::new();
    assert_eq!(
        case.names(case.snapshot.root()),
        ["heads", "remotes", "rev", "tags"]
    );
    for name in ["heads", "remotes", "rev", "tags"] {
        let attr = case
            .snapshot
            .getattr(case.at(&[name]))
            .expect("stat a namespace");
        assert_eq!(attr.kind, NodeKind::Dir, "{name} is a directory");
        assert!(attr.nlink >= 2, "a directory has at least two links");
    }
}

#[test]
fn branch_names_with_a_slash_nest() {
    let case = Case::new();
    let heads = case.at(&["heads"]);
    assert_eq!(case.names(heads), ["fix", "main"]);

    let fix = case.at(&["heads", "fix"]);
    assert_eq!(case.names(fix), ["ui"]);

    let nested: Vec<&str> = NESTED_BRANCH.split('/').collect();
    let branch = case.at(&["heads", nested[0], nested[1]]);
    let names = case.names(branch);
    assert!(names.contains(&BRANCH_ONLY_FILE.to_owned()), "{names:?}");
    assert!(names.contains(&HELLO_FILE.to_owned()), "{names:?}");
    assert_eq!(
        case.read_all(case.at(&["heads", "fix", "ui", BRANCH_ONLY_FILE])),
        BRANCH_ONLY_CONTENT
    );

    // The nested branch was created from the first commit, so it has no file
    // that only the second commit of `main` added.
    assert!(!names.contains(&SECOND_FILE.to_owned()), "{names:?}");
}

#[test]
fn tags_resolve_annotated_and_lightweight() {
    let case = Case::new();
    let tags = case.at(&["tags"]);
    assert_eq!(case.names(tags), [ANNOTATED_TAG, LIGHTWEIGHT_TAG]);

    for tag in [ANNOTATED_TAG, LIGHTWEIGHT_TAG] {
        let tree = case.at(&["tags", tag]);
        assert!(case.names(tree).contains(&HELLO_FILE.to_owned()));
    }
}

#[test]
fn remotes_list_remote_branches_only() {
    let case = Case::new();
    let remotes = case.at(&["remotes"]);
    assert_eq!(case.names(remotes), ["origin"]);
    assert_eq!(case.names(case.at(&["remotes", "origin"])), ["main"]);

    // `origin/HEAD` is a symbolic ref: the git layer skips it, so the snapshot
    // never sees it.
    assert_eq!(
        case.snapshot
            .lookup(case.at(&["remotes", "origin"]), "HEAD"),
        Err(Error::NotFound)
    );
}

#[test]
fn rev_lists_nothing_but_resolves_a_commit() {
    let case = Case::new();
    let rev = case.at(&["rev"]);
    assert!(case.names(rev).is_empty(), "listing /rev is always empty");

    let head = case.fixture.rev_parse("main");
    let tree = case.at(&["rev", &head]);
    let names = case.names(tree);
    assert!(names.contains(&HELLO_FILE.to_owned()), "{names:?}");
    assert!(names.contains(&SECOND_FILE.to_owned()), "{names:?}");

    let attr = case
        .snapshot
        .getattr(case.at(&["rev", &head, SECOND_FILE]))
        .expect("stat a file of the commit");
    assert_eq!(
        attr.mtime,
        Timestamp {
            secs: SECOND_COMMIT_TIME,
            nanos: 0,
        }
    );
    assert_eq!(
        case.read_all(case.at(&["rev", &head, SECOND_FILE])),
        SECOND_CONTENT
    );
}

#[test]
fn rev_rejects_unknown_and_non_commit_names() {
    let case = Case::new();
    let rev = case.at(&["rev"]);

    let head = case.fixture.rev_parse("main");
    let tree = case.fixture.rev_parse("main^{tree}");

    for name in [
        "not-a-hash".to_owned(),
        head.to_uppercase(),
        format!("/{head}"),
        "0".repeat(40),
        tree,
    ] {
        assert_eq!(
            case.snapshot.lookup(rev, &name),
            Err(Error::NotFound),
            "{name:?} must not resolve"
        );
    }

    let sha256 = "0".repeat(64);
    assert_eq!(
        case.snapshot.lookup(rev, &sha256),
        Err(Error::NotSupported),
        "a SHA-256 object id is refused, not reported as missing"
    );
}

#[test]
fn file_attributes_come_from_the_tree() {
    let case = Case::new();
    let hello = case.at(&["heads", MAIN_BRANCH, HELLO_FILE]);
    let attr = case.snapshot.getattr(hello).expect("stat the file");

    assert_eq!(attr.kind, NodeKind::File);
    assert_eq!(attr.size, HELLO_CONTENT.len() as u64);
    assert_eq!(attr.mode, 0o100_644);
    assert_eq!(attr.nlink, 1);
    assert_eq!(
        attr.mtime,
        Timestamp {
            secs: SECOND_COMMIT_TIME,
            nanos: 0,
        },
        "a file reports the time of the commit its tree came from"
    );

    let empty = case.at(&["heads", MAIN_BRANCH, EMPTY_FILE]);
    assert_eq!(case.snapshot.getattr(empty).expect("stat").size, 0);
}

#[test]
fn executable_bit_is_kept() {
    let case = Case::new();
    let script: Vec<&str> = EXEC_FILE.split('/').collect();
    let run = case.at(&["heads", MAIN_BRANCH, script[0], script[1]]);
    let attr = case.snapshot.getattr(run).expect("stat the script");
    assert_eq!(attr.mode, 0o100_755);
    assert_eq!(case.read_all(run), EXEC_CONTENT);
}

#[test]
fn nested_file_is_readable_through_its_directory() {
    let case = Case::new();
    let nested = case.at(&["heads", MAIN_BRANCH, "dir", "nested.txt"]);
    assert_eq!(case.read_all(nested), NESTED_CONTENT);

    let dir = case.at(&["heads", MAIN_BRANCH, "dir"]);
    assert_eq!(case.names(dir), ["nested.txt"]);
    assert!(
        dir != nested,
        "a directory and its child are different nodes"
    );
}

#[test]
fn non_ascii_names_are_exposed_as_utf8() {
    let case = Case::new();
    let file = case.at(&["heads", MAIN_BRANCH, UNICODE_FILE]);
    assert_eq!(
        case.snapshot.getattr(file).expect("stat").kind,
        NodeKind::File
    );
}

#[test]
fn symlink_exposes_its_target() {
    let case = Case::new();
    let link = case.at(&["heads", MAIN_BRANCH, SYMLINK]);
    let attr = case.snapshot.getattr(link).expect("stat the link");

    assert_eq!(attr.kind, NodeKind::Symlink);
    assert_eq!(attr.mode, 0o120_777);
    assert_eq!(attr.size, HELLO_FILE.len() as u64);
    assert_eq!(
        case.snapshot.readlink(link).expect("read the link"),
        HELLO_FILE
    );
    assert_eq!(
        case.snapshot.read(link, 0, &mut [0u8; 4]),
        Err(Error::NotSupported)
    );
}

#[test]
fn submodules_are_not_exposed() {
    let case = Case::new();
    let branch = case.at(&["heads", "fix", "ui"]);
    assert!(
        !case.names(branch).contains(&GITLINK_PATH.to_owned()),
        "a gitlink is not a directory and not a file"
    );
    assert_eq!(
        case.snapshot.lookup(branch, GITLINK_PATH),
        Err(Error::NotFound)
    );
}

#[test]
fn read_returns_the_blob_bytes() {
    let case = Case::new();
    let hello = case.at(&["heads", MAIN_BRANCH, HELLO_FILE]);
    assert_eq!(case.read_all(hello), HELLO_CONTENT);

    let binary = case.at(&["heads", MAIN_BRANCH, BINARY_FILE]);
    assert_eq!(case.read_all(binary), BINARY_CONTENT);

    let empty = case.at(&["heads", MAIN_BRANCH, EMPTY_FILE]);
    let mut buf = [0u8; 8];
    assert_eq!(case.snapshot.read(empty, 0, &mut buf), Ok(0));
}

#[test]
fn read_honours_offset_and_length() {
    let case = Case::new();
    let hello = case.at(&["heads", MAIN_BRANCH, HELLO_FILE]);

    let mut buf = [0u8; 2];
    assert_eq!(case.snapshot.read(hello, 1, &mut buf), Ok(2));
    assert_eq!(&buf, b"el");

    // A short read at the tail returns only what is left.
    let mut tail = [0u8; 16];
    assert_eq!(case.snapshot.read(hello, 4, &mut tail), Ok(2));
    assert_eq!(&tail[..2], b"o\n");

    // An offset at or past the end returns nothing at all.
    assert_eq!(case.snapshot.read(hello, 6, &mut tail), Ok(0));
    assert_eq!(case.snapshot.read(hello, 99, &mut tail), Ok(0));

    // A zero-length buffer reads nothing, whatever the offset.
    assert_eq!(case.snapshot.read(hello, 0, &mut []), Ok(0));
}

#[test]
fn readdir_pages_with_a_cursor() {
    let case = Case::new();
    let root = case.snapshot.root();

    let first = case.snapshot.readdir(root, None, 2).expect("first page");
    assert_eq!(
        first.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["heads", "remotes"]
    );

    let cursor = first.last().expect("a full page").name.clone();
    let second = case
        .snapshot
        .readdir(root, Some(&cursor), 2)
        .expect("second page");
    assert_eq!(
        second.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["rev", "tags"]
    );

    let cursor = second.last().expect("a full page").name.clone();
    assert!(
        case.snapshot
            .readdir(root, Some(&cursor), 2)
            .expect("past the end")
            .is_empty()
    );

    assert!(
        case.snapshot
            .readdir(root, None, 0)
            .expect("a zero limit")
            .is_empty()
    );
}

#[test]
fn readdir_returns_ids_and_attributes_of_the_entries() {
    let case = Case::new();
    let heads = case.at(&["heads"]);
    for entry in case
        .snapshot
        .readdir(heads, None, usize::MAX)
        .expect("list")
    {
        assert_eq!(entry.attr.kind, NodeKind::Dir);
        assert!(entry.attr.nlink >= 2);
    }

    let main = case.at(&["heads", MAIN_BRANCH]);
    let entry = case
        .snapshot
        .readdir(main, None, usize::MAX)
        .expect("list")
        .into_iter()
        .find(|entry| entry.name == HELLO_FILE)
        .expect("the file is listed");
    assert_eq!(entry.attr, case.snapshot.getattr(entry.id).expect("stat"));
}

#[test]
fn node_ids_are_stable_across_snapshots() {
    let fixture = Fixture::new();
    let first = Snapshot::open(fixture.repo_path()).expect("open");
    let second = Snapshot::open(fixture.repo_path()).expect("reopen");

    assert_eq!(
        first.epoch(),
        second.epoch(),
        "the same refs give the same epoch"
    );

    for path in [
        vec!["heads", MAIN_BRANCH, HELLO_FILE],
        vec!["heads", "fix", "ui", BRANCH_ONLY_FILE],
        vec!["tags", ANNOTATED_TAG, NESTED_FILE],
        vec!["remotes", "origin", "main", SYMLINK],
    ] {
        let mut one = first.root();
        let mut two = second.root();
        for name in path.iter().flat_map(|part| part.split('/')) {
            one = first.lookup(one, name).expect("lookup in the first");
            two = second.lookup(two, name).expect("lookup in the second");
        }
        assert_eq!(one, two);
    }
}

#[test]
fn identical_content_at_different_paths_gets_different_nodes() {
    let case = Case::new();
    let in_main = case.at(&["heads", MAIN_BRANCH, HELLO_FILE]);
    let in_branch = case.at(&["heads", "fix", "ui", HELLO_FILE]);
    let in_tag = case.at(&["tags", ANNOTATED_TAG, HELLO_FILE]);

    assert_ne!(in_main, in_branch);
    assert_ne!(in_main, in_tag);
    assert_ne!(in_branch, in_tag);

    // Same content, same attributes except the change value, which comes from
    // the blob and is therefore shared.
    let main_attr = case.snapshot.getattr(in_main).expect("stat");
    let tag_attr = case.snapshot.getattr(in_tag).expect("stat");
    assert_eq!(main_attr.size, tag_attr.size);
    assert_eq!(main_attr.change, tag_attr.change);
}

#[test]
fn statfs_reports_the_contract_values() {
    let case = Case::new();
    let statfs = case.snapshot.statfs();

    assert_eq!(statfs.block_size, 4096);
    assert_eq!(statfs.name_max, NAME_MAX as u32);
    assert_eq!(statfs.fsid, case.snapshot.epoch());
    assert!(statfs.total_bytes > 0);
    assert!(statfs.total_files > 0);
    assert!(statfs.free_bytes <= statfs.total_bytes);
    assert!(statfs.free_files <= statfs.total_files);
}

#[test]
fn lookup_rejects_unusable_names() {
    let case = Case::new();
    let root = case.snapshot.root();

    for name in ["", ".", "..", "heads/main"] {
        assert_eq!(
            case.snapshot.lookup(root, name),
            Err(Error::NotFound),
            "{name:?} must not resolve"
        );
    }

    assert_eq!(
        case.snapshot.lookup(root, &"x".repeat(NAME_MAX + 1)),
        Err(Error::NameTooLong),
        "a name over the limit is reported as such"
    );
}

#[test]
fn unknown_nodes_are_stale() {
    let case = Case::new();
    let unknown = u64::MAX;

    assert_eq!(case.snapshot.getattr(unknown), Err(Error::Stale));
    assert_eq!(case.snapshot.lookup(unknown, "main"), Err(Error::Stale));
    assert_eq!(case.snapshot.readdir(unknown, None, 8), Err(Error::Stale));
    assert_eq!(
        case.snapshot.read(unknown, 0, &mut [0u8; 1]),
        Err(Error::Stale)
    );
    assert_eq!(case.snapshot.readlink(unknown), Err(Error::Stale));
}

#[test]
fn directories_and_regular_files_reject_the_wrong_operations() {
    let case = Case::new();
    let root = case.snapshot.root();
    let hello = case.at(&["heads", MAIN_BRANCH, HELLO_FILE]);

    assert_eq!(case.snapshot.readdir(hello, None, 8), Err(Error::NotDir));
    assert_eq!(case.snapshot.lookup(hello, "x"), Err(Error::NotDir));

    let mut buf = [0u8; 1];
    assert_eq!(case.snapshot.read(root, 0, &mut buf), Err(Error::IsDir));
}

#[test]
fn opening_a_missing_path_is_not_found() {
    let missing = std::env::temp_dir().join("gitmnt-core-no-such-repository");
    assert_eq!(Snapshot::open(&missing).err(), Some(Error::NotFound));
}

#[test]
fn opening_a_directory_that_is_not_a_repository_is_io() {
    let plain = std::env::temp_dir().join("gitmnt-core-plain-directory");
    std::fs::create_dir_all(&plain).expect("create a plain directory");
    assert_eq!(Snapshot::open(&plain).err(), Some(Error::Io));
    let _ = std::fs::remove_dir(&plain);
}

// --- Repositories built by hand, beyond the shared fixture -----------------

/// Walks `/` + `components` in `snapshot`, panicking on a failed lookup.
fn walk(snapshot: &Snapshot, components: &[&str]) -> NodeId {
    let mut node = snapshot.root();
    for name in components {
        node = snapshot
            .lookup(node, name)
            .unwrap_or_else(|err| panic!("lookup {name:?} failed: {err:?}"));
    }
    node
}

/// Runs `git` in `dir`, feeding `input` on stdin, and returns its stdout.
fn with_stdin(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = git_command(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child
        .stdin
        .as_mut()
        .expect("git stdin")
        .write_all(input)
        .expect("write to git");
    let output = child.wait_with_output().expect("wait for git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A throwaway repository in a temporary directory, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    /// Creates an empty repository whose `HEAD` points at an unborn `main`.
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("gitmnt-core-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        let scratch = Self { dir };
        scratch.git(&["init", "-q", "-b", "main", "."]);
        scratch
    }

    /// Runs `git` in the scratch repository and returns its trimmed stdout.
    fn git(&self, args: &[&str]) -> String {
        let output = git_command(&self.dir).args(args).output().expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Writes `content` as a blob and returns its object id.
    fn blob(&self, content: &[u8]) -> String {
        with_stdin(&self.dir, &["hash-object", "-w", "--stdin"], content)
    }

    /// Writes a raw tree object as given, malformed entries included, and
    /// returns its object id.
    ///
    /// `--literally` is what lets a repository hold the trees git itself would
    /// refuse to write, which is exactly what the snapshot has to survive.
    fn raw_tree(&self, entries: &[(&str, &[u8], &str)]) -> String {
        with_stdin(
            &self.dir,
            &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
            &tree_bytes(entries),
        )
    }

    /// Creates a commit with the given tree and returns its object id.
    fn commit(&self, tree: &str, message: &str) -> String {
        self.git(&["commit-tree", tree, "-m", message])
    }

    /// Points `refname` at `oid`.
    fn update_ref(&self, refname: &str, oid: &str) {
        self.git(&["update-ref", refname, oid]);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Serializes tree `entries` the way git stores them, sorted by name bytes.
fn tree_bytes(entries: &[(&str, &[u8], &str)]) -> Vec<u8> {
    let mut sorted: Vec<&(&str, &[u8], &str)> = entries.iter().collect();
    sorted.sort_by(|left, right| left.1.cmp(right.1));
    let mut tree = Vec::new();
    for (mode, name, oid) in sorted {
        tree.extend_from_slice(mode.as_bytes());
        tree.push(b' ');
        tree.extend_from_slice(name);
        tree.push(0);
        tree.extend_from_slice(&hex_to_oid(oid));
    }
    tree
}

/// Decodes a 40-digit hex object id into its raw bytes.
fn hex_to_oid(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len(), 40, "a sha1 object id is 40 hex digits");
    (0..20)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex digits"))
        .collect()
}

#[test]
fn an_empty_repository_has_namespaces_but_no_refs() {
    let scratch = Scratch::new("empty");
    let snapshot = Snapshot::open(&scratch.dir).expect("open the snapshot");
    check_invariants(&snapshot).expect("the contract holds");

    for space in ["heads", "tags", "remotes"] {
        let dir = walk(&snapshot, &[space]);
        let entries = snapshot.readdir(dir, None, usize::MAX).expect("list");
        assert!(
            entries.is_empty(),
            "{space} of an empty repository is empty"
        );
    }
    assert_eq!(
        snapshot.getattr(snapshot.root()).expect("stat").mtime,
        Timestamp { secs: 0, nanos: 0 },
        "with no commits the snapshot reports the zero time"
    );
    let again = Snapshot::open(&scratch.dir).expect("reopen the snapshot");
    assert_eq!(again.epoch(), snapshot.epoch());
}

#[test]
fn hostile_tree_entries_are_skipped_or_deduplicated() {
    let scratch = Scratch::new("hostile");
    let first = scratch.blob(b"first");
    let second = scratch.blob(b"second");
    let long = vec![b'x'; NAME_MAX + 1];
    let tree = scratch.raw_tree(&[
        ("100644", b"ok.txt", &first),
        ("100644", b"..", &first),
        ("100644", long.as_slice(), &first),
        ("100644", b"\xff\xfe", &first),
        ("100644", b"dup", &first),
        ("100644", b"dup", &second),
    ]);
    let commit = scratch.commit(&tree, "hostile");
    scratch.update_ref("refs/heads/main", &commit);

    let snapshot = Snapshot::open(&scratch.dir).expect("open the snapshot");
    check_invariants(&snapshot).expect("the contract holds");

    let dir = walk(&snapshot, &["heads", "main"]);
    let names: Vec<String> = snapshot
        .readdir(dir, None, usize::MAX)
        .expect("list")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        names,
        ["dup", "ok.txt"],
        "only usable, unique names survive"
    );

    let dup = snapshot.lookup(dir, "dup").expect("lookup dup");
    let size = usize::try_from(snapshot.getattr(dup).expect("stat").size).expect("size");
    let mut content = vec![0u8; size];
    let read = snapshot.read(dup, 0, &mut content).expect("read dup");
    assert_eq!(read, size);
    assert_eq!(content, b"first", "the first of two equal names wins");
}

#[test]
fn git_directory_entries_are_never_exposed() {
    let scratch = Scratch::new("gitdir");
    let content = scratch.blob(b"content");
    let inner = scratch.raw_tree(&[("100644", b".git", &content)]);
    let tree = scratch.raw_tree(&[
        ("100644", b".git", &content),
        ("100644", b"real.txt", &content),
        ("40000", b"sub", &inner),
    ]);
    let commit = scratch.commit(&tree, "git directories");
    scratch.update_ref("refs/heads/main", &commit);

    let snapshot = Snapshot::open(&scratch.dir).expect("open the snapshot");
    check_invariants(&snapshot).expect("the contract holds");

    let dir = walk(&snapshot, &["heads", "main"]);
    let names: Vec<String> = snapshot
        .readdir(dir, None, usize::MAX)
        .expect("list")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["real.txt", "sub"], ".git is hidden at the root");
    assert_eq!(
        snapshot.lookup(dir, ".git"),
        Err(Error::NotFound),
        ".git does not resolve"
    );

    let sub = snapshot.lookup(dir, "sub").expect("sub");
    let sub_names: Vec<String> = snapshot
        .readdir(sub, None, usize::MAX)
        .expect("list sub")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert!(sub_names.is_empty(), ".git is hidden in a nested tree");
}

#[test]
fn a_symlink_with_an_empty_target_is_skipped() {
    let scratch = Scratch::new("emptylink");
    let empty = scratch.blob(b"");
    let tree = scratch.raw_tree(&[("120000", b"emptylink", &empty)]);
    let commit = scratch.commit(&tree, "empty symlink target");
    scratch.update_ref("refs/heads/main", &commit);

    let snapshot = Snapshot::open(&scratch.dir).expect("open the snapshot");
    check_invariants(&snapshot).expect("the contract holds");

    let dir = walk(&snapshot, &["heads", "main"]);
    assert_eq!(
        snapshot.lookup(dir, "emptylink"),
        Err(Error::NotFound),
        "a link with an empty target cannot be represented and is skipped"
    );
}

#[test]
fn concurrent_rev_lookups_share_one_subtree() {
    let case = Case::new();
    let head = case.fixture.rev_parse("main");
    let snapshot = &case.snapshot;

    let ids: Vec<NodeId> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let rev = snapshot.lookup(snapshot.root(), "rev").expect("rev");
                    snapshot.lookup(rev, &head).expect("the commit under /rev")
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("join the lookup thread"))
            .collect()
    });

    assert!(
        ids.windows(2).all(|pair| pair[0] == pair[1]),
        "one commit has one node, whichever thread built it: {ids:?}"
    );
    check_invariants(snapshot).expect("the contract holds after concurrent lookups");
}

#[test]
fn a_ref_that_prefixes_another_ref_is_skipped() {
    // git refuses to create `refs/heads/a` and `refs/heads/a/b` together from
    // loose refs, so a hand-written `packed-refs` is how such a repository
    // reaches the snapshot — and the snapshot has to survive it.
    let scratch = Scratch::new("refprefix");
    let blob = scratch.blob(b"content");
    let tree = scratch.raw_tree(&[("100644", b"file.txt", &blob)]);
    let commit = scratch.commit(&tree, "prefix collision");
    scratch.update_ref("refs/heads/a", &commit);
    let packed = format!("{commit} refs/heads/a\n{commit} refs/heads/a/b\n");
    std::fs::write(scratch.dir.join(".git").join("packed-refs"), packed)
        .expect("write packed-refs");

    let snapshot = Snapshot::open(&scratch.dir).expect("open the snapshot");
    check_invariants(&snapshot).expect("the contract holds");

    let heads = walk(&snapshot, &["heads"]);
    let names: Vec<String> = snapshot
        .readdir(heads, None, usize::MAX)
        .expect("list heads")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["a"], "the longer name is skipped, the shorter wins");

    let a = snapshot.lookup(heads, "a").expect("heads/a");
    assert_eq!(
        snapshot.lookup(a, "b"),
        Err(Error::NotFound),
        "the skipped ref does not graft its tree into the winning one"
    );
}
