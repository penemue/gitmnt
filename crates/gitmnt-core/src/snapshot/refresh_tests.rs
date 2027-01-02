use std::fs;
use std::path::Path;
use std::sync::Arc;

use super::*;
use crate::invariants::{check_generation_invariants, check_invariants};
use gitmnt_git::fixture::{Fixture, HELLO_CONTENT, HELLO_FILE, git_command};

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = git_command(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "@1700000100 +0000")
        .env("GIT_COMMITTER_DATE", "@1700000100 +0000")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn read_all(snap: &dyn Vfs, node: NodeId) -> Vec<u8> {
    let size = snap.getattr(node).unwrap().size;
    let mut buf = vec![0u8; size as usize + 16];
    let n = snap.read(node, 0, &mut buf).unwrap();
    buf.truncate(n);
    buf
}

fn update_remote_ref(repo: &Path, refname: &str, commit: &str) {
    run_git(repo, &["update-ref", refname, commit]);
}

#[test]
fn refresh_remotes_swaps_only_remotes_and_preserves_old_handles() {
    let fx = Fixture::new();
    let repo_path = fx.repo_path();
    let old_a = run_git(repo_path, &["rev-parse", "refs/remotes/origin/main"]);
    let branch_base = run_git(repo_path, &["rev-parse", "fix/ui"]);

    run_git(repo_path, &["checkout", "-q", "-b", "tmp-remote-work"]);
    fs::write(repo_path.join(HELLO_FILE), b"updated remote content\n").unwrap();
    run_git(repo_path, &["add", HELLO_FILE]);
    run_git(
        repo_path,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "remote update",
        ],
    );
    let new_main = run_git(repo_path, &["rev-parse", "HEAD"]);
    assert_ne!(old_a, new_main);
    run_git(repo_path, &["checkout", "-q", "main"]);
    run_git(repo_path, &["branch", "-q", "-D", "tmp-remote-work"]);

    let snap = Arc::new(Snapshot::open(repo_path).unwrap());

    update_remote_ref(repo_path, "refs/remotes/origin/main", &new_main);
    update_remote_ref(repo_path, "refs/remotes/origin/new-remote", &branch_base);
    update_remote_ref(repo_path, "refs/remotes/origin/fix/nested", &branch_base);
    snap.bind_arc();
    let prev = snap.generation_view().expect("generation_view");

    let remotes_id = prev.lookup(ROOT, "remotes").unwrap();
    let origin_id = prev.lookup(remotes_id, "origin").unwrap();
    let old_main_leaf = prev.lookup(origin_id, "main").unwrap();
    let old_hello = prev.lookup(old_main_leaf, HELLO_FILE).unwrap();
    assert_eq!(read_all(prev.as_ref(), old_hello), HELLO_CONTENT);
    let old_origin_change = prev.getattr(origin_id).unwrap().change;
    let old_remotes_change = prev.getattr(remotes_id).unwrap().change;

    let heads_id = prev.lookup(ROOT, "heads").unwrap();
    let head_main_before = prev.lookup(heads_id, "main").unwrap();
    let head_hello = prev.lookup(head_main_before, HELLO_FILE).unwrap();
    let tags_before = prev
        .lookup(prev.lookup(ROOT, "tags").unwrap(), "v1.0.0")
        .unwrap();
    let rev_dir = prev.lookup(ROOT, "rev").unwrap();
    let rev_root = prev.lookup(rev_dir, &fx.rev_parse("HEAD")).unwrap();
    let rev_hello = prev.lookup(rev_root, HELLO_FILE).unwrap();
    let rev_bytes = read_all(prev.as_ref(), rev_hello);

    assert!(
        snap.refresh_remotes(Repository::open(repo_path).unwrap())
            .unwrap(),
        "changed remote tips must publish a generation"
    );

    let next = snap.generation_view().unwrap();
    check_invariants(next.as_ref()).unwrap();
    check_generation_invariants(prev.as_ref(), next.as_ref()).unwrap();

    let new_origin = next.lookup(remotes_id, "origin").unwrap();
    assert_eq!(new_origin, origin_id, "bucket NodeId is preserved");
    let new_main_leaf = next.lookup(new_origin, "main").unwrap();
    assert_ne!(old_main_leaf, new_main_leaf);
    let new_hello = next.lookup(new_main_leaf, HELLO_FILE).unwrap();
    assert_eq!(
        read_all(next.as_ref(), new_hello),
        b"updated remote content\n"
    );
    assert_eq!(read_all(next.as_ref(), old_hello), HELLO_CONTENT);
    assert_eq!(read_all(prev.as_ref(), old_hello), HELLO_CONTENT);

    let fix_bucket = next.lookup(new_origin, "fix").unwrap();
    let nested_branch = next.lookup(fix_bucket, "nested").unwrap();
    let branch_only = next.lookup(nested_branch, "branch-only.txt").unwrap();
    assert_eq!(read_all(next.as_ref(), branch_only), b"branch\n");
    assert!(next.lookup(new_origin, "new-remote").is_ok());

    assert_ne!(next.getattr(origin_id).unwrap().change, old_origin_change);
    assert_ne!(next.getattr(remotes_id).unwrap().change, old_remotes_change);
    assert_eq!(
        next.dir_version(remotes_id),
        Some(next.getattr(remotes_id).unwrap().change)
    );
    assert_eq!(next.lookup(heads_id, "main").unwrap(), head_main_before);
    assert_eq!(
        read_all(
            next.as_ref(),
            next.lookup(head_main_before, HELLO_FILE).unwrap()
        ),
        read_all(prev.as_ref(), head_hello)
    );
    assert_eq!(
        next.lookup(next.lookup(ROOT, "tags").unwrap(), "v1.0.0")
            .unwrap(),
        tags_before
    );
    assert_eq!(
        read_all(next.as_ref(), next.lookup(rev_root, HELLO_FILE).unwrap()),
        rev_bytes
    );

    let gen_before = snap.generation.load_full();
    assert!(
        !snap
            .refresh_remotes(Repository::open(repo_path).unwrap())
            .unwrap()
    );
    assert!(Arc::ptr_eq(&gen_before, &snap.generation.load_full()));
}

#[test]
fn remotes_chain_stays_bounded_and_old_pinned_view_survives_compaction() {
    let fx = Fixture::new();
    let repo_path = fx.repo_path();
    let base_commit = run_git(repo_path, &["rev-parse", "main"]);

    let snap = Arc::new(Snapshot::open(repo_path).unwrap());
    snap.bind_arc();
    let oldest_view = snap.generation_view().unwrap();
    let remotes_id = oldest_view.lookup(ROOT, "remotes").unwrap();
    let origin_id = oldest_view.lookup(remotes_id, "origin").unwrap();
    let old_main = oldest_view.lookup(origin_id, "main").unwrap();
    let old_hello = oldest_view.lookup(old_main, HELLO_FILE).unwrap();

    for i in 0..6 {
        update_remote_ref(
            repo_path,
            &format!("refs/remotes/origin/gen-{i}"),
            &base_commit,
        );
        assert!(
            snap.refresh_remotes(Repository::open(repo_path).unwrap())
                .unwrap()
        );
        let view = snap.generation_view().unwrap();
        check_invariants(view.as_ref()).unwrap();
        check_generation_invariants(oldest_view.as_ref(), view.as_ref()).unwrap();
        assert_eq!(read_all(oldest_view.as_ref(), old_hello), HELLO_CONTENT);
        assert_eq!(read_all(view.as_ref(), old_hello), HELLO_CONTENT);
        let current = snap.generation.load_full();
        assert!(current.chain_len() <= MAX_GENERATION_DEPTH);
    }
}

#[test]
fn superseded_remotes_nodes_do_not_accumulate_across_compactions() {
    let fx = Fixture::new();
    let repo_path = fx.repo_path();
    let old_a = run_git(repo_path, &["rev-parse", "refs/remotes/origin/main"]);

    run_git(repo_path, &["checkout", "-q", "-b", "tmp-flip"]);
    fs::write(repo_path.join(HELLO_FILE), b"flipped remote content\n").unwrap();
    run_git(repo_path, &["add", HELLO_FILE]);
    run_git(
        repo_path,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "flip commit",
        ],
    );
    let new_b = run_git(repo_path, &["rev-parse", "HEAD"]);
    run_git(repo_path, &["checkout", "-q", "main"]);
    run_git(repo_path, &["branch", "-q", "-D", "tmp-flip"]);

    let snap = Arc::new(Snapshot::open(repo_path).unwrap());
    snap.bind_arc();
    let oldest_view = snap.generation_view().unwrap();
    let origin_id = oldest_view
        .lookup(oldest_view.lookup(ROOT, "remotes").unwrap(), "origin")
        .unwrap();
    let initial_leaf = oldest_view.lookup(origin_id, "main").unwrap();
    let initial_hello = oldest_view.lookup(initial_leaf, HELLO_FILE).unwrap();

    let toggle = |i: usize| {
        let tip = if i % 2 == 0 { &new_b } else { &old_a };
        update_remote_ref(repo_path, "refs/remotes/origin/main", tip);
        assert!(
            snap.refresh_remotes(Repository::open(repo_path).unwrap())
                .unwrap()
        );
        let view = snap.generation_view().unwrap();
        check_invariants(view.as_ref()).unwrap();
        (view, snap.generation.load_full())
    };

    // Warm up through several compactions with a constant live ref set (only
    // the tip of origin/main alternates between two commits).
    let mut baseline_delta_len = None;
    for i in 0..4 {
        let (_, generation) = toggle(i);
        if generation.chain_len() == 1 {
            baseline_delta_len = Some(generation.delta.len());
        }
    }
    let baseline_delta_len = baseline_delta_len.expect("a compaction ran in warmup");
    let baseline_total_files = snap.statfs().total_files;

    for i in 4..32 {
        let (_, generation) = toggle(i);
        if generation.chain_len() == 1 {
            assert!(
                generation.delta.len() <= baseline_delta_len,
                "compacted generation accumulated superseded /remotes nodes: {} > {baseline_delta_len}",
                generation.delta.len()
            );
        }
    }
    assert!(
        snap.statfs().total_files <= baseline_total_files + 16,
        "total_files grew linearly with refreshes: {} vs baseline {baseline_total_files}",
        snap.statfs().total_files
    );

    // The pruned initial leaf is Stale for unpinned lookups (and NodeId is never reused),
    // but the pinned generation view still resolves and reads it.
    assert_eq!(snap.getattr(initial_leaf), Err(Error::Stale));
    assert_eq!(read_all(oldest_view.as_ref(), initial_hello), HELLO_CONTENT);
    let cur_origin = snap
        .lookup(snap.lookup(ROOT, "remotes").unwrap(), "origin")
        .unwrap();
    assert_ne!(snap.lookup(cur_origin, "main").unwrap(), initial_leaf);
}

#[test]
fn nested_generation_view_of_pinned_view_stays_pinned() {
    let fx = Fixture::new();
    let repo_path = fx.repo_path();
    let old_a = run_git(repo_path, &["rev-parse", "refs/remotes/origin/main"]);

    run_git(repo_path, &["checkout", "-q", "-b", "tmp-nested"]);
    fs::write(repo_path.join(HELLO_FILE), b"nested view content\n").unwrap();
    run_git(repo_path, &["add", HELLO_FILE]);
    run_git(
        repo_path,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "nested"],
    );
    let new_main = run_git(repo_path, &["rev-parse", "HEAD"]);
    run_git(repo_path, &["checkout", "-q", "main"]);
    run_git(repo_path, &["branch", "-q", "-D", "tmp-nested"]);

    let snap = Arc::new(Snapshot::open(repo_path).unwrap());
    snap.bind_arc();
    let pinned = snap.generation_view().unwrap();
    let origin_id = pinned
        .lookup(pinned.lookup(ROOT, "remotes").unwrap(), "origin")
        .unwrap();
    let old_main = pinned.lookup(origin_id, "main").unwrap();
    let old_hello = pinned.lookup(old_main, HELLO_FILE).unwrap();
    let old_verf = pinned.dir_version(origin_id);

    update_remote_ref(repo_path, "refs/remotes/origin/main", &new_main);
    assert_ne!(old_a, new_main);
    assert!(
        snap.refresh_remotes(Repository::open(repo_path).unwrap())
            .unwrap()
    );

    let nested = pinned
        .generation_view()
        .expect("pinned view must override generation_view");
    assert_eq!(read_all(nested.as_ref(), old_hello), HELLO_CONTENT);
    assert_eq!(nested.lookup(origin_id, "main").unwrap(), old_main);
    assert_eq!(nested.dir_version(origin_id), old_verf);

    // A fresh view of the live filesystem sees the swapped generation.
    let live = snap.generation_view().unwrap();
    let live_hello = live
        .lookup(live.lookup(origin_id, "main").unwrap(), HELLO_FILE)
        .unwrap();
    assert_eq!(
        read_all(live.as_ref(), live_hello),
        b"nested view content\n"
    );
}

#[test]
fn open_rev_snapshot_never_swaps_on_remote_refresh() {
    let fx = Fixture::new();
    let oid = ObjectId::from_hex(&fx.rev_parse("main")).unwrap();
    let snap = Snapshot::open_rev(fx.repo_path(), oid).unwrap();
    let hello = snap.lookup(ROOT, HELLO_FILE).unwrap();
    assert_eq!(read_all(&snap, hello), HELLO_CONTENT);
    assert!(
        !snap
            .refresh_remotes(Repository::open(fx.repo_path()).unwrap())
            .unwrap()
    );
    assert_eq!(read_all(&snap, hello), HELLO_CONTENT);
}
