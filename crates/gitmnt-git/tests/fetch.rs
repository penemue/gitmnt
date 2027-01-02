//! Integration tests for `fetch_remote_branches` against local git repositories.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gitmnt_git::fixture::{Fixture, git_command};
use gitmnt_git::{RefSpace, Repository, fetch_remote_branches};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gitmnt-fetch-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = git_command(dir).args(args).output().expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn remote_refs(repo_path: &Path, space: RefSpace) -> Vec<(String, String)> {
    let repo = Repository::open(repo_path).unwrap();
    let mut refs: Vec<_> = repo
        .refs()
        .unwrap()
        .into_iter()
        .filter(|r| r.space == space)
        .map(|r| (String::from_utf8(r.name).unwrap(), r.commit.to_hex()))
        .collect();
    refs.sort();
    refs
}

#[test]
fn fetch_updates_only_remote_tracking_refs_and_skips_tags() {
    let fx = Fixture::new();
    let base = TempDir::new("local");
    let bare = base.path().join("server.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        fx.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            "main:refs/heads/main",
            "fix/ui:refs/heads/fix/ui",
        ],
    );

    // Clone into `client` so `origin` is configured with standard fetch refspecs.
    let client = base.path().join("client");
    git_ok(
        base.path(),
        &["clone", bare.to_str().unwrap(), client.to_str().unwrap()],
    );

    // Add a branch and a tag on the server, and force-move `main` on the server.
    let side_oid = git_ok(fx.repo_path(), &["rev-parse", "fix/ui"]);
    git_ok(&bare, &["update-ref", "refs/heads/server-only", &side_oid]);
    git_ok(&bare, &["tag", "server-tag-not-to-fetch", &side_oid]);
    git_ok(&bare, &["update-ref", "refs/heads/main", &side_oid]);

    let local_main_before = git_ok(&client, &["rev-parse", "refs/heads/main"]);
    let tags_before = remote_refs(&client, RefSpace::Tags);

    let used = fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    assert_eq!(used, "origin");

    let remotes = remote_refs(&client, RefSpace::Remotes);
    assert!(
        remotes
            .iter()
            .any(|(name, oid)| name == "origin/server-only" && oid == &side_oid)
    );
    assert!(
        remotes
            .iter()
            .any(|(name, oid)| name == "origin/main" && oid == &side_oid)
    );
    assert!(remotes.iter().any(|(name, _)| name == "origin/fix/ui"));

    // Local heads are untouched and new tags were NOT fetched.
    assert_eq!(
        git_ok(&client, &["rev-parse", "refs/heads/main"]),
        local_main_before
    );
    assert_eq!(remote_refs(&client, RefSpace::Tags), tags_before);

    // Re-fetch with identical tips is a clean no-op.
    fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
}

#[test]
fn fetch_picks_single_non_origin_remote_and_fails_fast_when_unreachable() {
    let fx = Fixture::new();
    let base = TempDir::new("upstream");
    let bare = base.path().join("srv.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        fx.repo_path(),
        &["push", bare.to_str().unwrap(), "main:refs/heads/main"],
    );

    let client = base.path().join("client");
    git_ok(
        base.path(),
        &["clone", bare.to_str().unwrap(), client.to_str().unwrap()],
    );
    git_ok(&client, &["remote", "rename", "origin", "upstream"]);

    let used = fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    assert_eq!(used, "upstream");

    // Point the remote at a closed loopback TCP port: fails quickly, keeps refs.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);
    git_ok(
        &client,
        &[
            "remote",
            "set-url",
            "upstream",
            &format!("git://127.0.0.1:{closed_port}/srv.git"),
        ],
    );
    let refs_before = remote_refs(&client, RefSpace::Remotes);
    let started = Instant::now();
    let err = fetch_remote_branches(&client, None, Duration::from_secs(10)).unwrap_err();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "fetch took {elapsed:?}");
    assert!(matches!(err, gitmnt_git::Error::Backend(_)));
    assert_eq!(remote_refs(&client, RefSpace::Remotes), refs_before);
}

#[test]
fn fetch_with_no_configured_remote_errors_without_touching_repository() {
    let base = TempDir::new("no-remote");
    let repo = base.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git_ok(&repo, &["init", "-b", "main"]);
    let err = fetch_remote_branches(&repo, None, Duration::from_secs(5)).unwrap_err();
    assert!(matches!(err, gitmnt_git::Error::NotFound));
    assert!(matches!(
        gitmnt_git::default_fetch_remote_name(&repo),
        Err(gitmnt_git::Error::NotFound)
    ));
}

#[test]
fn default_fetch_remote_name_prefers_origin_then_default_and_reports_missing() {
    let fx = Fixture::new();
    let base = TempDir::new("remote-name");
    let bare = base.path().join("srv.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(
        fx.repo_path(),
        &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let client = base.path().join("client");
    git_ok(
        base.path(),
        &["clone", bare.to_str().unwrap(), client.to_str().unwrap()],
    );

    git_ok(&client, &["remote", "rename", "origin", "upstream"]);
    assert_eq!(
        gitmnt_git::default_fetch_remote_name(&client).unwrap(),
        "upstream"
    );

    git_ok(
        &client,
        &["remote", "add", "origin", "https://example.invalid/a.git"],
    );
    assert_eq!(
        gitmnt_git::default_fetch_remote_name(&client).unwrap(),
        "origin"
    );
}

fn assert_fetch_aborts_on_stalling_server(write_partial_prefix: bool) {
    let fx = Fixture::new();
    let repo_path = fx.repo_path().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept git client");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = [0u8; 1024];
        // Consume the client's git-upload-pack connect line, then stall.
        let _ = stream.read(&mut request);
        if write_partial_prefix {
            // Partial packet-line length hex: parser blocks waiting for more.
            stream.write_all(b"00").unwrap();
            stream.flush().unwrap();
        }
        // Hold the socket open and completely silent until released.
        let _ = stop_rx.recv_timeout(Duration::from_secs(15));
    });

    git_ok(
        &repo_path,
        &[
            "remote",
            "add",
            "origin",
            &format!("git://127.0.0.1:{port}/server.git"),
        ],
    );
    let refs_before = remote_refs(&repo_path, RefSpace::Remotes);

    let budget = Duration::from_millis(700);
    let started = Instant::now();
    let err = fetch_remote_branches(&repo_path, None, budget).unwrap_err();
    let elapsed = started.elapsed();

    let _ = stop_tx.send(());
    server.join().unwrap();

    assert!(matches!(err, gitmnt_git::Error::Backend(_)), "got {err:?}");
    assert!(
        elapsed >= budget.mul_f32(0.8),
        "fetch failed before budget without server reason ({elapsed:?}): {err}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "fetch exceeded budget significantly on stalling server: {elapsed:?}"
    );
    assert_eq!(remote_refs(&repo_path, RefSpace::Remotes), refs_before);
    eprintln!(
        "stalled git:// server (partial={write_partial_prefix}) aborted after {elapsed:?} (budget {budget:?})"
    );
}

#[test]
fn fetch_aborts_within_budget_on_silent_git_server() {
    assert_fetch_aborts_on_stalling_server(false);
}

#[test]
fn fetch_aborts_within_budget_on_partial_response_git_server() {
    assert_fetch_aborts_on_stalling_server(true);
}

#[test]
fn fetch_prunes_deleted_remote_tracking_refs_only() {
    let fx = Fixture::new();
    let base = TempDir::new("prune");
    let bare = base.path().join("server.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        fx.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            "main:refs/heads/main",
            "fix/ui:refs/heads/fix/ui",
        ],
    );

    let client = base.path().join("client");
    git_ok(
        base.path(),
        &["clone", bare.to_str().unwrap(), client.to_str().unwrap()],
    );
    let main_sha = git_ok(&client, &["rev-parse", "refs/heads/main"]);
    git_ok(
        &client,
        &["update-ref", "refs/remotes/other/keep", &main_sha],
    );

    let before = remote_refs(&client, RefSpace::Remotes);
    assert!(before.iter().any(|(name, _)| name == "origin/fix/ui"));
    assert_eq!(
        git_ok(&client, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );

    git_ok(&bare, &["update-ref", "-d", "refs/heads/fix/ui"]);

    let used = fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    assert_eq!(used, "origin");

    let after = remote_refs(&client, RefSpace::Remotes);
    assert!(!after.iter().any(|(name, _)| name == "origin/fix/ui"));
    assert!(after.iter().any(|(name, _)| name == "origin/main"));
    assert!(after.iter().any(|(name, _)| name == "other/keep"));
    assert_eq!(
        git_ok(&client, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );
    assert_eq!(git_ok(&client, &["rev-parse", "refs/heads/main"]), main_sha);
}

#[test]
fn fetch_respects_prune_opt_out_and_per_remote_precedence() {
    let fx = Fixture::new();
    let base = TempDir::new("prune-config");
    let bare = base.path().join("server.git");
    fs::create_dir_all(&bare).unwrap();
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    git_ok(
        fx.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            "main:refs/heads/main",
            "fix/ui:refs/heads/fix/ui",
        ],
    );

    let client = base.path().join("client");
    git_ok(
        base.path(),
        &["clone", bare.to_str().unwrap(), client.to_str().unwrap()],
    );

    // Case 1: explicit fetch.prune=false keeps a deleted branch's tracking ref,
    // while updates to existing branches still arrive.
    git_ok(&client, &["config", "fetch.prune", "false"]);
    git_ok(&bare, &["update-ref", "-d", "refs/heads/fix/ui"]);
    let main_before = git_ok(&client, &["rev-parse", "refs/remotes/origin/main"]);
    let new_main = git_ok(fx.repo_path(), &["rev-parse", "fix/ui"]);
    git_ok(&bare, &["update-ref", "refs/heads/main", &new_main]);

    fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    let refs = remote_refs(&client, RefSpace::Remotes);
    assert!(
        refs.iter().any(|(name, _)| name == "origin/fix/ui"),
        "fetch.prune=false must keep deleted branch's tracking ref"
    );
    assert_ne!(main_before, new_main);
    assert!(
        refs.iter()
            .any(|(name, oid)| name == "origin/main" && oid == &new_main),
        "branch updates must still be fetched when pruning is disabled"
    );

    // Case 2: explicit remote.origin.prune=false also opts out.
    git_ok(&client, &["config", "--unset", "fetch.prune"]);
    git_ok(&client, &["config", "remote.origin.prune", "off"]);
    git_ok(&bare, &["update-ref", "refs/heads/fix/ui", &new_main]);
    fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    git_ok(&bare, &["update-ref", "-d", "refs/heads/fix/ui"]);
    fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    assert!(
        remote_refs(&client, RefSpace::Remotes)
            .iter()
            .any(|(name, _)| name == "origin/fix/ui"),
        "remote.origin.prune=off must also skip pruning"
    );

    // Case 3: explicit remote.origin.prune=true overrides fetch.prune=false.
    git_ok(&client, &["config", "fetch.prune", "false"]);
    git_ok(&client, &["config", "remote.origin.prune", "true"]);
    fetch_remote_branches(&client, None, Duration::from_secs(15)).unwrap();
    assert!(
        !remote_refs(&client, RefSpace::Remotes)
            .iter()
            .any(|(name, _)| name == "origin/fix/ui"),
        "remote.origin.prune=true must override fetch.prune=false"
    );
}
