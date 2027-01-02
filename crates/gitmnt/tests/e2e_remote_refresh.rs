//! End-to-end test for remote fetch + `/remotes` hot-swap over real NFSv4.1 TCP.

mod common;

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::{Client, GitDaemon, git_ok};
use gitmnt_core::invariants::check_invariants;
use gitmnt_core::{Snapshot, Vfs};
use gitmnt_git::fixture::{Fixture, HELLO_FILE};
use gitmnt_git::{Repository, fetch_remote_branches};
use gitmnt_nfs::nfs4::{NFS4ERR_NOT_SAME, NfsServer};
use gitmnt_nfs::tcp::TcpServer;

const NFS4_OK: u32 = 0;

fn make_branch_with_content(src: &Path, content: &[u8]) -> String {
    git_ok(src, &["checkout", "-q", "-b", "tmp-server-edit"]);
    fs::write(src.join(HELLO_FILE), content).unwrap();
    git_ok(src, &["add", HELLO_FILE]);
    git_ok(
        src,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "edit"],
    );
    let sha = git_ok(src, &["rev-parse", "HEAD"]);
    git_ok(src, &["checkout", "-q", "main"]);
    git_ok(src, &["branch", "-q", "-D", "tmp-server-edit"]);
    sha
}

#[test]
fn background_fetch_and_remote_swap_over_git_daemon() {
    let src = Fixture::new();
    let base_dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "gitmnt-e2e-daemon-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    fs::create_dir_all(&base_dir).unwrap();
    let bare = base_dir.join("server.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        src.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            "main:refs/heads/main",
            "fix/ui:refs/heads/fix/ui",
        ],
    );

    let daemon = GitDaemon::start(&base_dir);
    let git_url = format!("git://127.0.0.1:{}/server.git", daemon.port);

    let client_repo = base_dir.join("client");
    git_ok(
        base_dir.as_path(),
        &[
            "clone",
            bare.to_str().unwrap(),
            client_repo.to_str().unwrap(),
        ],
    );
    git_ok(
        &client_repo,
        &["remote", "set-url", "origin", git_url.as_str()],
    );

    let mut ready = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if fetch_remote_branches(&client_repo, None, Duration::from_secs(5)).is_ok() {
            ready = true;
            break;
        }
        thread::park_timeout(Duration::from_millis(50));
    }
    assert!(ready, "git-daemon never became reachable over git://");

    let snap = Arc::new(Snapshot::open(&client_repo).unwrap());
    snap.bind_arc();
    let tcp = TcpServer::bind_loopback(Arc::new(NfsServer::new(Arc::clone(&snap) as Arc<dyn Vfs>)))
        .unwrap();
    let mut c = Client::connect(tcp.local_addr());

    let origin_fh = c.resolve(&["remotes", "origin"]);
    let old_hello_fh = c.resolve(&["remotes", "origin", "main", HELLO_FILE]);
    let old_content = c.read_file(&old_hello_fh);
    let (st0, old_verf, old_origin_names, _) = c.readdir_once(&origin_fh, 0, [0u8; 8], 4096);
    assert_eq!(st0, NFS4_OK);
    assert!(old_origin_names.iter().all(|n| n != "brand-new"));

    let head_main_hello = c.resolve(&["heads", "main", HELLO_FILE]);
    let head_content_before = c.read_file(&head_main_hello);
    let rev_sha = git_ok(&client_repo, &["rev-parse", "refs/remotes/origin/main"]);
    let rev_hello = c.resolve(&["rev", &rev_sha, HELLO_FILE]);
    let rev_content_before = c.read_file(&rev_hello);

    let new_sha = make_branch_with_content(src.repo_path(), b"content from git-daemon\n");
    let branch_only_sha = git_ok(src.repo_path(), &["rev-parse", "fix/ui"]);
    git_ok(
        src.repo_path(),
        &[
            "push",
            "--force",
            bare.to_str().unwrap(),
            &format!("{new_sha}:refs/heads/main"),
            &format!("{branch_only_sha}:refs/heads/brand-new"),
        ],
    );

    // Connection-refused remote fails fast and leaves S0 untouched.
    let unreachable_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    git_ok(
        &client_repo,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("git://127.0.0.1:{unreachable_port}/server.git"),
        ],
    );
    let t0 = Instant::now();
    assert!(fetch_remote_branches(&client_repo, None, Duration::from_secs(10)).is_err());
    assert!(t0.elapsed() < Duration::from_secs(5));
    let still_old_hello = c.resolve(&["remotes", "origin", "main", HELLO_FILE]);
    assert_eq!(c.read_file(&still_old_hello), old_content);

    // A silent server that accepts TCP but never answers is aborted by the fetch
    // budget itself, not by an immediate RST.
    let silent = common::SilentGitServer::start();
    git_ok(
        &client_repo,
        &["remote", "set-url", "origin", &silent.url("server.git")],
    );
    let remote_main_before = git_ok(&client_repo, &["rev-parse", "refs/remotes/origin/main"]);
    let budget = Duration::from_secs(2);
    let t1 = Instant::now();
    assert!(fetch_remote_branches(&client_repo, None, budget).is_err());
    let silent_elapsed = t1.elapsed();
    eprintln!("silent remote fetch aborted after {silent_elapsed:?} (budget {budget:?})");
    assert!(
        silent_elapsed >= budget.mul_f32(0.8),
        "silent remote failed too early ({silent_elapsed:?}), budget not exercised"
    );
    assert!(
        silent_elapsed < budget + Duration::from_secs(5),
        "silent remote exceeded budget: {silent_elapsed:?}"
    );
    assert_eq!(
        git_ok(&client_repo, &["rev-parse", "refs/remotes/origin/main"]),
        remote_main_before
    );
    silent.stop();
    let still_old_hello = c.resolve(&["remotes", "origin", "main", HELLO_FILE]);
    assert_eq!(c.read_file(&still_old_hello), old_content);

    git_ok(
        &client_repo,
        &["remote", "set-url", "origin", git_url.as_str()],
    );
    fetch_remote_branches(&client_repo, None, Duration::from_secs(10)).unwrap();
    let fresh_repo = Repository::open(&client_repo).unwrap();
    assert!(snap.refresh_remotes(fresh_repo).unwrap());
    check_invariants(snap.as_ref()).unwrap();

    let new_branch_fh = c.resolve(&["remotes", "origin", "brand-new"]);
    let brand_new_branch_only = c.resolve(&["remotes", "origin", "brand-new", "branch-only.txt"]);
    assert_eq!(c.read_file(&brand_new_branch_only), b"branch\n");
    let (_, _, new_branch_entries, _) = c.readdir_once(&new_branch_fh, 0, [0u8; 8], 4096);
    assert!(new_branch_entries.iter().any(|n| n == "branch-only.txt"));

    let moved_hello = c.resolve(&["remotes", "origin", "main", HELLO_FILE]);
    assert_ne!(moved_hello, old_hello_fh);
    assert_eq!(c.read_file(&moved_hello), b"content from git-daemon\n");
    assert_eq!(c.read_file(&old_hello_fh), old_content);

    let (st_stale, _, _, _) = c.readdir_once(&origin_fh, 3, old_verf, 4096);
    assert_eq!(st_stale, NFS4ERR_NOT_SAME);
    let (st_new, new_verf, new_names, _) = c.readdir_once(&origin_fh, 0, [0u8; 8], 4096);
    assert_eq!(st_new, NFS4_OK);
    assert_ne!(new_verf, old_verf);
    assert!(new_names.iter().any(|n| n == "brand-new"));
    let (st_page2, verf2, _, _) = c.readdir_once(&origin_fh, 3, new_verf, 4096);
    assert_eq!(st_page2, NFS4_OK);
    assert_eq!(verf2, new_verf);

    assert_eq!(c.read_file(&head_main_hello), head_content_before);
    assert_eq!(c.read_file(&rev_hello), rev_content_before);
    let head_main_hello_after = c.resolve(&["heads", "main", HELLO_FILE]);
    assert_eq!(c.read_file(&head_main_hello_after), head_content_before);

    // Branch deleted on the server is pruned from refs/remotes and disappears
    // from /remotes after refresh, while other refs keep working.
    git_ok(
        src.repo_path(),
        &["push", bare.to_str().unwrap(), ":refs/heads/brand-new"],
    );
    fetch_remote_branches(&client_repo, None, Duration::from_secs(10)).unwrap();
    let after_prune_repo = Repository::open(&client_repo).unwrap();
    assert!(snap.refresh_remotes(after_prune_repo).unwrap());
    assert!(c.try_resolve(&["remotes", "origin", "brand-new"]).is_none());
    assert_eq!(c.read_file(&moved_hello), b"content from git-daemon\n");
    assert_eq!(c.read_file(&old_hello_fh), old_content);

    drop(tcp);
    drop(daemon);
    common::remove_dir_all(&base_dir);
}
