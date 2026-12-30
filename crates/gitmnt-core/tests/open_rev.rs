//! Tests for `Snapshot::open_rev`: a single commit's tree mounted at root.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use gitmnt_core::invariants::{check_invariants, check_invariants_at};
use gitmnt_core::{Error, NAME_MAX, Snapshot, Vfs};
use gitmnt_git::fixture::{Fixture, git_command};
use gitmnt_git::{EntryKind, ObjectId, Repository};

fn hex_oid(hex: &str) -> ObjectId {
    ObjectId::from_hex(hex).expect("valid commit hex")
}

/// Matches `entry_name` in `Snapshot`'s tree builder at root: gitlinks skipped
/// (filtered by caller), `.git` exact name skipped, names must be non-empty,
/// not `.` or `..`, contain no `/`, fit `NAME_MAX` and the path byte bound.
/// Dotfiles such as `.gitignore` and `.github` are NOT excluded.
fn usable_root_entry(entry: &gitmnt_git::TreeEntry) -> bool {
    if entry.kind == EntryKind::Gitlink {
        return false;
    }
    std::str::from_utf8(&entry.name).is_ok_and(|name| {
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && name.len() <= NAME_MAX
            && name.len() < 1024
            && name != ".git"
    })
}

fn expected_root_names(repo: &Repository, tree: ObjectId) -> BTreeSet<String> {
    repo.tree(tree)
        .unwrap()
        .into_iter()
        .filter(usable_root_entry)
        .map(|entry| String::from_utf8(entry.name).unwrap())
        .collect()
}

fn read_node(snapshot: &Snapshot, node: gitmnt_core::NodeId) -> Vec<u8> {
    let size = snapshot.getattr(node).unwrap().size as usize;
    let mut out = vec![0u8; size];
    let mut filled = 0;
    while filled < size {
        let n = snapshot
            .read(node, filled as u64, &mut out[filled..])
            .unwrap();
        assert!(n > 0, "unexpected EOF reading blob");
        filled += n;
    }
    out
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output: std::process::Output = git_command(dir)
        .args(args)
        .output()
        .expect("run git command");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn open_rev_exposes_commit_tree_at_root_without_namespace() {
    let fixture = Fixture::new();
    let hex = fixture.rev_parse("HEAD~1");
    let oid = hex_oid(&hex);
    let snapshot = Snapshot::open_rev(fixture.repo_path(), oid).expect("open_rev");
    let repo = Repository::open(fixture.repo_path()).unwrap();
    let commit = repo.commit(oid).unwrap();

    let expected = expected_root_names(&repo, commit.tree);
    assert!(!expected.is_empty());

    let root = snapshot.root();
    let listed: BTreeSet<String> = snapshot
        .readdir(root, None, 10_000)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(listed, expected);
    assert_eq!(snapshot.parent(root), Err(Error::NotFound));

    // Synthetic namespace entries are not created at root when absent from git.
    for synthetic in ["heads", "tags", "remotes", "rev"] {
        if !expected.contains(synthetic) {
            assert!(
                matches!(snapshot.lookup(root, synthetic), Err(Error::NotFound)),
                "unexpected synthetic {synthetic} at root"
            );
        }
    }

    for entry in &snapshot.readdir(root, None, 10_000).unwrap() {
        assert_eq!(snapshot.lookup(root, &entry.name).unwrap(), entry.id);
        assert_eq!(snapshot.parent(entry.id).unwrap(), root);
    }

    assert_eq!(
        snapshot.epoch(),
        Snapshot::open_rev(fixture.repo_path(), oid)
            .unwrap()
            .epoch()
    );
    check_invariants(&snapshot).expect("open_rev root obeys VFS invariants");
}

#[test]
fn open_rev_with_dotfiles_and_real_heads_rev_directories() {
    let fixture = Fixture::new();
    let repo_dir = fixture.repo_path();

    fs::write(repo_dir.join(".gitignore"), b"target/\n").unwrap();
    fs::create_dir_all(repo_dir.join(".github/workflows")).unwrap();
    fs::write(
        repo_dir.join(".github/workflows/ci.yml"),
        b"name: ci\non: push\n",
    )
    .unwrap();
    fs::create_dir_all(repo_dir.join("heads")).unwrap();
    fs::write(repo_dir.join("heads/README.md"), b"real heads dir\n").unwrap();
    fs::create_dir_all(repo_dir.join("rev")).unwrap();
    fs::write(repo_dir.join("rev/note.txt"), b"real rev dir\n").unwrap();

    run_git(repo_dir, &["add", "-A"]);
    run_git(
        repo_dir,
        &["commit", "-q", "-m", "dotfiles and heads/rev dirs"],
    );
    let hex = run_git(repo_dir, &["rev-parse", "HEAD"]);
    let oid = hex_oid(&hex);

    let snapshot = Snapshot::open_rev(repo_dir, oid).expect("open_rev custom tree");
    check_invariants(&snapshot).expect("root invariants hold");

    let root = snapshot.root();
    assert_eq!(snapshot.parent(root), Err(Error::NotFound));

    for name in [".gitignore", ".github", "heads", "rev"] {
        assert!(
            snapshot.lookup(root, name).is_ok(),
            "missing {name} at root"
        );
    }

    let gitignore_id = snapshot.lookup(root, ".gitignore").unwrap();
    assert_eq!(read_node(&snapshot, gitignore_id), b"target/\n");

    let gh_dir = snapshot.lookup(root, ".github").unwrap();
    let workflows = snapshot.lookup(gh_dir, "workflows").unwrap();
    let ci = snapshot.lookup(workflows, "ci.yml").unwrap();
    assert_eq!(read_node(&snapshot, ci), b"name: ci\non: push\n");

    let heads_dir = snapshot.lookup(root, "heads").unwrap();
    let heads_readme = snapshot.lookup(heads_dir, "README.md").unwrap();
    assert_eq!(read_node(&snapshot, heads_readme), b"real heads dir\n");
    check_invariants_at(&snapshot, heads_dir).expect("real heads dir subtree invariants");

    let rev_dir = snapshot.lookup(root, "rev").unwrap();
    let rev_note = snapshot.lookup(rev_dir, "note.txt").unwrap();
    assert_eq!(read_node(&snapshot, rev_note), b"real rev dir\n");
    // `rev` is a normal listed directory here, not a hidden namespace entry.
    let root_names: BTreeSet<String> = snapshot
        .readdir(root, None, 10_000)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert!(root_names.contains("rev"));
    check_invariants_at(&snapshot, rev_dir).expect("real rev dir subtree invariants");

    // Regular namespace snapshot invariants also hold on this fixture.
    let ns_snapshot = Snapshot::open(repo_dir).expect("open namespace snapshot");
    check_invariants(&ns_snapshot).expect("namespace snapshot invariants hold");

    // Confirm no `.git` directory leaked into root.
    assert!(matches!(
        snapshot.lookup(root, ".git"),
        Err(Error::NotFound)
    ));
}

#[test]
fn open_rev_rejects_non_commit_and_missing_path() {
    let fixture = Fixture::new();
    let repo = Repository::open(fixture.repo_path()).unwrap();
    let refs = repo.refs().unwrap();
    let commit = repo.commit(refs[0].commit).unwrap();
    let blob_oid = repo
        .tree(commit.tree)
        .unwrap()
        .into_iter()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .id;

    assert!(matches!(
        Snapshot::open_rev(fixture.repo_path(), blob_oid),
        Err(Error::NotFound)
    ));

    let missing = fixture.repo_path().join("definitely-missing-subdir");
    assert!(matches!(
        Snapshot::open_rev(missing, commit.id),
        Err(Error::NotFound)
    ));
}
