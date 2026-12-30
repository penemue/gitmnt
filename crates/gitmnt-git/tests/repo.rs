//! Integration tests of the git layer against the fixture repository.

use gitmnt_git::fixture::{
    ANNOTATED_TAG, BINARY_CONTENT, BINARY_FILE, BRANCH_ONLY_CONTENT, BRANCH_ONLY_FILE, EMPTY_FILE,
    EXEC_CONTENT, EXEC_FILE, FIRST_COMMIT_TIME, Fixture, GITLINK_PATH, HELLO_CONTENT, HELLO_FILE,
    LIGHTWEIGHT_TAG, MAIN_BRANCH, NESTED_BRANCH, NESTED_FILE, REMOTE_BRANCH, SECOND_COMMIT_TIME,
    SECOND_CONTENT, SECOND_FILE, SYMLINK, THIRD_COMMIT_TIME, UNICODE_FILE, git_command,
};
use gitmnt_git::{EntryKind, Error, ObjectId, RefSpace, Repository, TreeEntry};

fn open(fixture: &Fixture) -> Repository {
    Repository::open(fixture.repo_path()).expect("fixture repository opens")
}

fn oid(hex: &str) -> ObjectId {
    ObjectId::from_hex(hex).expect("valid hex id")
}

/// Looks an entry up by its raw name in a tree listing.
fn entry<'a>(entries: &'a [TreeEntry], name: &str) -> &'a TreeEntry {
    entries
        .iter()
        .find(|entry| entry.name == name.as_bytes())
        .unwrap_or_else(|| panic!("no tree entry named {name}"))
}

#[test]
fn open_rejects_a_directory_that_is_not_a_repository() {
    let dir = std::env::temp_dir().join(format!("gitmnt-not-a-repo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp directory");
    let result = Repository::open(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
}

#[test]
fn open_rejects_a_missing_path() {
    let path = std::env::temp_dir().join("gitmnt-definitely-missing-path");
    let result = Repository::open(&path);
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
}

#[test]
fn open_accepts_a_bare_repository() {
    let fixture = Fixture::new();
    let bare = std::env::temp_dir().join(format!("gitmnt-bare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bare);
    let status = git_command(fixture.repo_path())
        .args(["clone", "--bare", "--quiet", "."])
        .arg(&bare)
        .status()
        .expect("run git clone");
    assert!(status.success(), "git clone --bare failed");

    let repo = Repository::open(&bare);
    let _ = std::fs::remove_dir_all(&bare);
    assert!(repo.is_ok(), "{repo:?}");
}

#[test]
fn open_accepts_a_checkout_whose_git_is_a_file() {
    let fixture = Fixture::new();
    let linked = std::env::temp_dir().join(format!("gitmnt-linked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&linked);
    let status = git_command(fixture.repo_path())
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(&linked)
        .status()
        .expect("run git worktree add");
    assert!(status.success(), "git worktree add failed");
    assert!(
        linked.join(".git").is_file(),
        ".git is a file in a worktree"
    );

    let repo = Repository::open(&linked);
    let _ = std::fs::remove_dir_all(&linked);
    let repo = repo.expect("linked worktree opens");
    assert!(!repo.refs().expect("refs").is_empty());
}

#[test]
fn refs_lists_branches_tags_and_remotes_in_a_stable_order() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let refs = repo.refs().expect("refs");
    let listed: Vec<(RefSpace, &str, String)> = refs
        .iter()
        .map(|entry| {
            (
                entry.space,
                std::str::from_utf8(&entry.name).expect("utf-8 ref name"),
                entry.commit.to_hex(),
            )
        })
        .collect();

    let first = fixture.rev_parse("v1.0.0^{commit}");
    let second = fixture.rev_parse(MAIN_BRANCH);
    let third = fixture.rev_parse(NESTED_BRANCH);

    assert_eq!(
        listed,
        vec![
            (RefSpace::Heads, NESTED_BRANCH, third),
            (RefSpace::Heads, MAIN_BRANCH, second.clone()),
            (RefSpace::Tags, ANNOTATED_TAG, first.clone()),
            (RefSpace::Tags, LIGHTWEIGHT_TAG, second),
            (RefSpace::Remotes, REMOTE_BRANCH, first),
        ]
    );
}

#[test]
fn refs_skips_symbolic_refs() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let refs = repo.refs().expect("refs");
    assert!(
        refs.iter()
            .all(|entry| entry.name != b"origin/HEAD" && entry.name != b"HEAD"),
        "{refs:?}"
    );
}

#[test]
fn commit_reports_the_tree_and_the_committer_time() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let head = oid(&fixture.rev_parse(MAIN_BRANCH));
    let commit = repo.commit(head).expect("commit");

    assert_eq!(commit.id, head);
    assert_eq!(commit.tree, oid(&fixture.rev_parse("main^{tree}")));
    assert_eq!(commit.time_secs, SECOND_COMMIT_TIME);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    assert_eq!(
        repo.commit(first).expect("commit").time_secs,
        FIRST_COMMIT_TIME
    );

    let third = oid(&fixture.rev_parse(NESTED_BRANCH));
    assert_eq!(
        repo.commit(third).expect("commit").time_secs,
        THIRD_COMMIT_TIME
    );
}

#[test]
fn commit_by_hex_accepts_a_full_id_and_refs_peel_an_annotated_tag() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let second_hex = fixture.rev_parse(MAIN_BRANCH);
    let commit = repo.commit_by_hex(&second_hex).expect("commit");
    assert_eq!(commit.id, oid(&second_hex));

    // The tag object itself is not a commit, but `refs` peels it to the commit
    // it points at.
    let tag_hex = fixture.rev_parse(ANNOTATED_TAG);
    assert_ne!(tag_hex, fixture.rev_parse("v1.0.0^{commit}"));
    assert!(matches!(repo.commit(oid(&tag_hex)), Err(Error::NotACommit)));
    assert!(matches!(
        repo.commit_by_hex(&tag_hex),
        Err(Error::NotACommit)
    ));

    let annotated = repo
        .refs()
        .expect("refs")
        .into_iter()
        .find(|entry| entry.space == RefSpace::Tags && entry.name == ANNOTATED_TAG.as_bytes());
    assert_eq!(
        annotated.expect("annotated tag is listed").commit,
        oid(&fixture.rev_parse("v1.0.0^{commit}"))
    );
}

#[test]
fn commit_by_hex_reports_a_bad_or_missing_id() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    assert!(matches!(
        repo.commit_by_hex("not-hex"),
        Err(Error::InvalidObjectId)
    ));
    assert!(matches!(
        repo.commit_by_hex("abc"),
        Err(Error::InvalidObjectId)
    ));
    assert!(matches!(
        repo.commit_by_hex(&"0".repeat(40)),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        repo.commit_by_hex(&"0".repeat(64)),
        Err(Error::UnsupportedHash)
    ));
}

#[test]
fn tree_lists_entries_with_kinds_and_git_modes() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let entries = repo.tree(root).expect("tree");

    let names: Vec<String> = entries
        .iter()
        .map(|entry| String::from_utf8_lossy(&entry.name).into_owned())
        .collect();
    assert_eq!(
        names,
        vec![
            "bin",
            UNICODE_FILE,
            "dir",
            EMPTY_FILE,
            HELLO_FILE,
            SYMLINK,
            "space name.txt"
        ]
    );

    assert_eq!(entry(&entries, "bin").kind, EntryKind::Dir);
    assert_eq!(entry(&entries, "bin").mode, 0o040_000);
    assert_eq!(entry(&entries, "dir").kind, EntryKind::Dir);

    assert_eq!(entry(&entries, HELLO_FILE).kind, EntryKind::File);
    assert_eq!(entry(&entries, HELLO_FILE).mode, 0o100_644);
    assert_eq!(entry(&entries, EMPTY_FILE).mode, 0o100_644);
    assert_eq!(entry(&entries, UNICODE_FILE).kind, EntryKind::File);

    assert_eq!(entry(&entries, SYMLINK).kind, EntryKind::Symlink);
    assert_eq!(entry(&entries, SYMLINK).mode, 0o120_000);
}

#[test]
fn tree_marks_an_executable_file_with_the_executable_mode() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let root_entries = repo.tree(root).expect("root tree");
    let bin = repo.tree(entry(&root_entries, "bin").id).expect("bin tree");
    let script_name = EXEC_FILE.rsplit('/').next().expect("script name");
    let script = entry(&bin, script_name);

    assert_eq!(script.kind, EntryKind::File);
    assert_eq!(script.mode, 0o100_755);
}

#[test]
fn nested_tree_entries_are_reachable_through_the_parent() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let root_entries = repo.tree(root).expect("root tree");
    let dir = entry(&root_entries, "dir");
    assert_eq!(dir.kind, EntryKind::Dir);

    let nested = repo.tree(dir.id).expect("dir tree");
    assert_eq!(nested.len(), 1);
    let nested_name = NESTED_FILE.rsplit('/').next().expect("nested file name");
    assert_eq!(entry(&nested, nested_name).kind, EntryKind::File);
    assert_eq!(
        repo.blob(entry(&nested, nested_name).id)
            .expect("blob")
            .as_slice(),
        b"nested\n"
    );
}

#[test]
fn branches_differ_in_their_trees() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let main = oid(&fixture.rev_parse(MAIN_BRANCH));
    let main_root = repo.commit(main).expect("commit").tree;
    let main_entries = repo.tree(main_root).expect("main tree");
    assert!(
        main_entries
            .iter()
            .any(|entry| entry.name == SECOND_FILE.as_bytes())
    );
    assert!(
        main_entries
            .iter()
            .all(|entry| entry.name != BRANCH_ONLY_FILE.as_bytes())
    );

    let branch = oid(&fixture.rev_parse(NESTED_BRANCH));
    let branch_root = repo.commit(branch).expect("commit").tree;
    let branch_entries = repo.tree(branch_root).expect("branch tree");
    assert!(
        branch_entries
            .iter()
            .any(|entry| entry.name == BRANCH_ONLY_FILE.as_bytes())
    );
    assert!(
        branch_entries
            .iter()
            .all(|entry| entry.name != SECOND_FILE.as_bytes())
    );
}

#[test]
fn blob_returns_the_exact_content() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let entries = repo.tree(root).expect("tree");

    assert_eq!(
        repo.blob(entry(&entries, HELLO_FILE).id)
            .expect("hello")
            .as_slice(),
        HELLO_CONTENT
    );
    assert_eq!(
        repo.blob(entry(&entries, EMPTY_FILE).id)
            .expect("empty")
            .as_slice(),
        b""
    );

    let branch = oid(&fixture.rev_parse(NESTED_BRANCH));
    let branch_entries = repo
        .tree(repo.commit(branch).expect("commit").tree)
        .expect("branch tree");
    assert_eq!(
        repo.blob(entry(&branch_entries, BRANCH_ONLY_FILE).id)
            .expect("branch-only")
            .as_slice(),
        BRANCH_ONLY_CONTENT
    );

    let main = oid(&fixture.rev_parse(MAIN_BRANCH));
    let main_entries = repo
        .tree(repo.commit(main).expect("commit").tree)
        .expect("main tree");
    assert_eq!(
        repo.blob(entry(&main_entries, SECOND_FILE).id)
            .expect("second")
            .as_slice(),
        SECOND_CONTENT
    );
}

#[test]
fn blob_of_a_symlink_is_the_link_target() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let entries = repo.tree(root).expect("tree");

    assert_eq!(
        repo.blob(entry(&entries, SYMLINK).id)
            .expect("link")
            .as_slice(),
        HELLO_FILE.as_bytes()
    );
    let exec = repo
        .tree(entry(&entries, "bin").id)
        .and_then(|entries| repo.blob(entry(&entries, "run.sh").id))
        .expect("exec content");
    assert_eq!(exec.as_slice(), EXEC_CONTENT);
}

#[test]
fn object_kind_mismatches_are_reported() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let commit = oid(&fixture.rev_parse(MAIN_BRANCH));
    let tree = repo.commit(commit).expect("commit").tree;

    assert!(matches!(repo.tree(commit), Err(Error::NotATree)));
    assert!(matches!(repo.commit(tree), Err(Error::NotACommit)));
    assert!(matches!(repo.blob(tree), Err(Error::NotABlob)));

    let root_entries = repo.tree(tree).expect("tree");
    let blob = entry(&root_entries, HELLO_FILE).id;
    assert!(matches!(repo.tree(blob), Err(Error::NotATree)));
    assert!(matches!(repo.commit(blob), Err(Error::NotACommit)));
}

#[test]
fn missing_objects_are_reported_as_not_found() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let missing = oid(&"f".repeat(40));
    assert!(matches!(repo.commit(missing), Err(Error::NotFound)));
    assert!(matches!(repo.tree(missing), Err(Error::NotFound)));
    assert!(matches!(repo.blob(missing), Err(Error::NotFound)));
    assert!(matches!(repo.blob_size(missing), Err(Error::NotFound)));
}

#[test]
fn submodule_entries_are_reported_as_gitlinks() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let main_tree = repo
        .commit(oid(&fixture.rev_parse(MAIN_BRANCH)))
        .expect("commit")
        .tree;
    let branch_tree = repo
        .commit(oid(&fixture.rev_parse(NESTED_BRANCH)))
        .expect("commit")
        .tree;

    // Only the branch commit carries a submodule entry.
    let main_entries = repo.tree(main_tree).expect("main tree");
    assert!(main_entries.iter().all(|e| e.kind != EntryKind::Gitlink));

    let branch_entries = repo.tree(branch_tree).expect("branch tree");
    let gitlinks: Vec<_> = branch_entries
        .iter()
        .filter(|e| e.kind == EntryKind::Gitlink)
        .collect();
    assert_eq!(gitlinks.len(), 1, "exactly one gitlink in the fixture");
    assert_eq!(gitlinks[0].name, GITLINK_PATH.as_bytes());
    assert_eq!(
        gitlinks[0].id, first,
        "gitlink points at the recorded commit"
    );

    assert_eq!(EntryKind::Gitlink.canonical_mode(false), 0o160_000);
}

#[test]
fn binary_content_survives_the_round_trip() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let root = repo.commit(first).expect("commit").tree;
    let entries = repo.tree(root).expect("tree");

    // `empty.txt` is empty and `hello.txt` is ASCII; check bytes that any text
    // handling along the way would mangle.
    let link = repo.blob(entry(&entries, SYMLINK).id).expect("link");
    assert_eq!(link.as_slice(), HELLO_FILE.as_bytes());
    assert!(!link.as_slice().contains(&b'\n'));

    let bin_dir = repo.tree(entry(&entries, "bin").id).expect("bin tree");
    let data_name = BINARY_FILE.rsplit('/').next().expect("file name");
    let data = repo
        .blob(entry(&bin_dir, data_name).id)
        .expect("binary blob");
    assert_eq!(data.as_slice(), BINARY_CONTENT);
    assert!(
        std::str::from_utf8(data.as_slice()).is_err(),
        "bytes are not UTF-8"
    );

    let nested = repo
        .tree(entry(&entries, "dir").id)
        .and_then(|entries| repo.blob(entry(&entries, "nested.txt").id))
        .expect("nested");
    assert_eq!(nested.as_slice(), b"nested\n");
}

/// Runs a git command in the fixture and panics when it fails.
fn git_in(fixture: &Fixture, args: &[&str]) {
    let output = git_command(fixture.repo_path())
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn refs_are_read_from_packed_refs_too() {
    let fixture = Fixture::new();
    git_in(&fixture, &["pack-refs", "--all"]);

    let repo = open(&fixture);
    let names: Vec<(RefSpace, String)> = repo
        .refs()
        .expect("refs")
        .into_iter()
        .map(|entry| {
            (
                entry.space,
                String::from_utf8(entry.name).expect("utf-8 ref name"),
            )
        })
        .collect();
    assert_eq!(
        names,
        vec![
            (RefSpace::Heads, NESTED_BRANCH.to_owned()),
            (RefSpace::Heads, MAIN_BRANCH.to_owned()),
            (RefSpace::Tags, ANNOTATED_TAG.to_owned()),
            (RefSpace::Tags, LIGHTWEIGHT_TAG.to_owned()),
            (RefSpace::Remotes, REMOTE_BRANCH.to_owned()),
        ]
    );
}

#[test]
fn refs_skip_a_tag_that_does_not_lead_to_a_commit() {
    let fixture = Fixture::new();
    let blob = fixture.rev_parse(&format!("{ANNOTATED_TAG}:{HELLO_FILE}"));
    git_in(&fixture, &["update-ref", "refs/tags/blob-tag", &blob]);

    let repo = open(&fixture);
    let refs = repo.refs().expect("refs");
    assert!(
        refs.iter().all(|entry| entry.name != b"blob-tag"),
        "{refs:?}"
    );
}

#[test]
fn refs_skip_a_dangling_ref() {
    let fixture = Fixture::new();
    // `git update-ref` refuses to point a ref at a missing object, so the ref
    // is written by hand — which is exactly what a partial clone leaves behind.
    let missing = "a".repeat(40);
    std::fs::write(
        fixture.repo_path().join(".git/refs/heads/dangling"),
        format!("{missing}\n"),
    )
    .expect("write the dangling ref");

    let repo = open(&fixture);
    let refs = repo.refs().expect("refs");
    assert!(
        refs.iter().all(|entry| entry.name != b"dangling"),
        "{refs:?}"
    );
}

#[test]
fn refs_peel_a_chain_of_annotated_tags() {
    let fixture = Fixture::new();
    git_in(
        &fixture,
        &["tag", "-a", "chain", "-m", "nested", ANNOTATED_TAG],
    );

    let repo = open(&fixture);
    let chain = repo
        .refs()
        .expect("refs")
        .into_iter()
        .find(|entry| entry.space == RefSpace::Tags && entry.name == b"chain")
        .expect("chain tag is listed");
    assert_eq!(chain.commit, oid(&fixture.rev_parse("v1.0.0^{commit}")));
}

#[test]
fn refs_skip_a_tag_chain_longer_than_the_depth_bound() {
    let fixture = Fixture::new();
    let mut previous = ANNOTATED_TAG.to_owned();
    for index in 0..12 {
        let name = format!("deep-{index}");
        git_in(&fixture, &["tag", "-a", &name, "-m", "deep", &previous]);
        previous = name;
    }

    let repo = open(&fixture);
    let refs = repo.refs().expect("refs");
    // `deep-8` points through `deep-0`..`deep-7` and `v1.0.0` — ten tag
    // objects, the deepest chain that still resolves; `deep-9`..`deep-11` are
    // deeper and are skipped.
    let deepest = refs
        .iter()
        .find(|entry| entry.space == RefSpace::Tags && entry.name == b"deep-8")
        .expect("a chain of ten tags resolves");
    assert_eq!(deepest.commit, oid(&fixture.rev_parse("v1.0.0^{commit}")));
    for name in ["deep-9", "deep-10", "deep-11"] {
        assert!(
            refs.iter().all(|entry| entry.name != name.as_bytes()),
            "{name} is too deep to resolve: {refs:?}"
        );
    }
}

#[test]
fn blob_reads_at_offsets_and_reports_its_size() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let entries = repo
        .tree(repo.commit(first).expect("commit").tree)
        .expect("tree");
    let id = entry(&entries, HELLO_FILE).id;
    let blob = repo.blob(id).expect("blob");

    assert_eq!(blob.len(), HELLO_CONTENT.len() as u64);
    assert!(!blob.is_empty());
    assert_eq!(repo.blob_size(id).expect("size"), blob.len());

    let mut buf = [0u8; 4];
    assert_eq!(blob.read_at(0, &mut buf), 4);
    assert_eq!(&buf, b"hell");

    let mut buf = [0u8; 4];
    assert_eq!(blob.read_at(2, &mut buf), 4);
    assert_eq!(&buf, b"llo\n");

    let mut buf = [0u8; 8];
    assert_eq!(blob.read_at(blob.len(), &mut buf), 0, "read at EOF");
    assert_eq!(blob.read_at(blob.len() + 1, &mut buf), 0, "read past EOF");
    assert_eq!(blob.read_at(u64::MAX, &mut buf), 0, "huge offset");
    assert_eq!(blob.read_at(0, &mut []), 0, "empty buffer");

    let empty = repo
        .blob(entry(&entries, EMPTY_FILE).id)
        .expect("empty blob");
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(
        repo.blob_size(entry(&entries, EMPTY_FILE).id)
            .expect("size"),
        0
    );
}

#[test]
fn blob_size_rejects_an_object_that_is_not_a_blob() {
    let fixture = Fixture::new();
    let repo = open(&fixture);

    let commit_id = oid(&fixture.rev_parse(MAIN_BRANCH));
    let tree_id = repo.commit(commit_id).expect("commit").tree;
    assert!(matches!(repo.blob_size(tree_id), Err(Error::NotABlob)));
    assert!(matches!(repo.blob_size(commit_id), Err(Error::NotABlob)));
}

#[test]
fn an_empty_tree_lists_no_entries() {
    let fixture = Fixture::new();
    let output = git_command(fixture.repo_path())
        .args(["hash-object", "-t", "tree", "-w", "--stdin"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run git hash-object");
    assert!(output.status.success(), "git hash-object failed");
    let hex = String::from_utf8(output.stdout).expect("utf-8 oid");

    let repo = open(&fixture);
    assert!(repo.tree(oid(hex.trim())).expect("empty tree").is_empty());
}

#[test]
fn repository_is_send_sync_and_readable_from_many_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Repository>();

    let fixture = Fixture::new();
    let repo = std::sync::Arc::new(open(&fixture));
    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let repo = std::sync::Arc::clone(&repo);
            std::thread::spawn(move || {
                let entries = repo
                    .tree(repo.commit(first).expect("commit").tree)
                    .expect("tree");
                let id = entries
                    .iter()
                    .find(|entry| entry.name == HELLO_FILE.as_bytes())
                    .expect("hello entry")
                    .id;
                repo.blob(id).expect("blob").as_slice().to_vec()
            })
        })
        .collect();

    for handle in handles {
        assert_eq!(handle.join().expect("thread"), HELLO_CONTENT);
    }
}

/// Decodes a lower-case hexadecimal object id into its raw bytes.
fn hex_bytes(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "even hex length");
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hi = char::from(pair[0]).to_digit(16).expect("hex digit");
            let lo = char::from(pair[1]).to_digit(16).expect("hex digit");
            u8::try_from(hi * 16 + lo).expect("byte")
        })
        .collect()
}

/// Stores a git object verbatim, bypassing git's own validation of the content.
fn hash_object_literally(fixture: &Fixture, kind: &str, content: &[u8]) -> String {
    use std::io::Write as _;

    let mut child = git_command(fixture.repo_path())
        .args(["hash-object", "-t", kind, "-w", "--stdin", "--literally"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git hash-object");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(content)
        .expect("write object content");
    let output = child.wait_with_output().expect("wait for git hash-object");
    assert!(
        output.status.success(),
        "git hash-object failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8 oid")
        .trim()
        .to_owned()
}

#[test]
fn open_rejects_a_sha256_repository() {
    let dir = std::env::temp_dir().join(format!("gitmnt-sha256-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp directory");
    let status = git_command(&dir)
        .args(["init", "--object-format=sha256", "-q"])
        .status()
        .expect("run git init");
    assert!(status.success(), "git init --object-format=sha256 failed");

    let result = Repository::open(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(matches!(result, Err(Error::UnsupportedHash)), "{result:?}");
}

#[test]
fn a_tree_with_an_unknown_entry_mode_is_reported_as_malformed() {
    let fixture = Fixture::new();
    let blob = fixture.rev_parse(&format!("{ANNOTATED_TAG}:{HELLO_FILE}"));
    let mut raw = Vec::new();
    raw.extend_from_slice(b"60000 weird.txt\0");
    raw.extend_from_slice(&hex_bytes(&blob));
    let tree = hash_object_literally(&fixture, "tree", &raw);

    let repo = open(&fixture);
    let error = repo
        .tree(oid(&tree))
        .expect_err("malformed tree is rejected");
    assert!(
        matches!(&error, Error::MalformedTree(mode) if mode == "60000"),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "malformed tree: mode 60000");
}

#[test]
fn refs_with_a_name_unusable_as_a_path_are_skipped() {
    let fixture = Fixture::new();
    let commit = fixture.rev_parse(MAIN_BRANCH);
    let long = "x".repeat(256);
    let crafted = format!(
        "{commit} refs/heads/../escape\n\
         {commit} refs/heads/.hidden\n\
         {commit} refs/heads/a//b\n\
         {commit} refs/heads/{long}\n\
         {commit} refs/heads/keep-me\n"
    );
    std::fs::write(
        fixture.repo_path().join(".git/packed-refs"),
        format!("# pack-refs with: peeled fully-peeled sorted\n{crafted}"),
    )
    .expect("write crafted packed-refs");

    let repo = open(&fixture);
    let names: Vec<Vec<u8>> = repo
        .refs()
        .expect("refs")
        .into_iter()
        .filter(|entry| entry.space == RefSpace::Heads)
        .map(|entry| entry.name)
        .collect();
    assert!(
        names.iter().any(|name| name == b"keep-me"),
        "a well-formed ref in the same file is kept: {names:?}"
    );
    for bad in [
        b"../escape".as_slice(),
        b".hidden",
        b"a//b",
        long.as_bytes(),
    ] {
        assert!(
            names.iter().all(|name| name.as_slice() != bad),
            "{} must be skipped: {names:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn blobs_can_be_read_after_repacking() {
    let fixture = Fixture::new();
    git_in(&fixture, &["repack", "-adq"]);

    let repo = open(&fixture);
    let first = oid(&fixture.rev_parse("v1.0.0^{commit}"));
    let entries = repo
        .tree(repo.commit(first).expect("commit").tree)
        .expect("tree");
    let id = entry(&entries, HELLO_FILE).id;

    assert_eq!(
        repo.blob_size(id).expect("size from the pack"),
        HELLO_CONTENT.len() as u64
    );
    assert_eq!(repo.blob(id).expect("blob").as_slice(), HELLO_CONTENT);
}
