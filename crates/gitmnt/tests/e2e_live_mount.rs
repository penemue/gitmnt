//! Live NetFS mount test for the `gitmnt` binary on macOS.
//!
//! Opt-in (`GITMNT_LIVE_MOUNT=1 cargo test -p gitmnt --test e2e_live_mount -- --nocapture`)
//! because it mounts a real kernel NFS volume through `NetFSMountURLSync`.
//!
//! Note on TCC: macOS blocks `ls`/`cat` from opening network-mounted volumes for
//! unapproved host applications (`System Policy: ls(...) deny(1) file-read-data`).
//! This test therefore verifies the mount through `mount(8)` plus full NFSv4.1
//! reads over loopback TCP to the exact port served by the live process, without
//! bypassing macOS privacy controls.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gitmnt_git::fixture::Fixture;

struct MountGuard {
    child: Child,
    mountpoint: PathBuf,
    parent_dir: PathBuf,
    cleaned: bool,
}

impl MountGuard {
    fn force_cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        let _ = Command::new("/usr/sbin/diskutil")
            .args(["unmount", "force"])
            .arg(&self.mountpoint)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.parent_dir);
        self.cleaned = true;
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        self.force_cleanup();
    }
}

fn mount_table_lines_containing(path: &Path) -> Vec<String> {
    let out = Command::new("/sbin/mount")
        .output()
        .expect("run /sbin/mount");
    let text = String::from_utf8_lossy(&out.stdout);
    let needle = format!(" on {} (", path.display());
    text.lines()
        .filter(|l| l.contains(&needle))
        .map(str::to_owned)
        .collect()
}

fn listening_port_for_pid(pid: u32) -> u16 {
    let out = Command::new("/usr/sbin/lsof")
        .args([
            "-a",
            "-nP",
            "-iTCP",
            "-sTCP:LISTEN",
            "-Fn",
            "-p",
            &pid.to_string(),
        ])
        .output()
        .expect("run lsof");
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(port_str) = line
            .strip_prefix("n127.0.0.1:")
            .or_else(|| line.strip_prefix("n[::1]:"))
            && let Ok(port) = port_str.parse::<u16>()
        {
            return port;
        }
    }
    panic!("no loopback TCP listener found for pid {pid}: {text}");
}

#[test]
fn live_netfs_mount_serves_git_and_unmounts_on_sigint() {
    if std::env::var("GITMNT_LIVE_MOUNT").as_deref() != Ok("1") {
        eprintln!("skipping live NetFS mount test (set GITMNT_LIVE_MOUNT=1 to run)");
        return;
    }

    let fx = Fixture::new();
    // Canonical parent without symlinks (/tmp is a symlink and NetFS rejects ELOOP).
    let base = Path::new("/private/tmp").canonicalize().unwrap();
    let unique = format!(
        "gitmnt-live-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    );
    let parent_dir = base.join(&unique);
    fs::create_dir_all(&parent_dir).unwrap();
    let mnt = parent_dir.join("mnt");
    let log_path = parent_dir.join("server.log");
    let log_file = fs::File::create(&log_path).unwrap();
    let log_err = log_file.try_clone().unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_gitmnt"))
        .arg(fx.repo_path())
        .arg(&mnt)
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("spawn gitmnt");

    let mut guard = MountGuard {
        child,
        mountpoint: mnt.clone(),
        parent_dir: parent_dir.clone(),
        cleaned: false,
    };

    // Wait until the kernel reports the NFS mount in the mount table.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mounts = mount_table_lines_containing(&mnt);
        if !mounts.is_empty() {
            assert!(
                mounts[0].contains("read-only"),
                "mount must be read-only: {mounts:?}"
            );
            assert!(mounts[0].contains("nfs"), "mount must be NFS: {mounts:?}");
            break;
        }
        if let Some(status) = guard.child.try_wait().unwrap() {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            panic!("gitmnt exited early with {status}:\n{log}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for mount at {mnt:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // Exercise the very server backing the mounted kernel volume.
    let port = listening_port_for_pid(guard.child.id());
    common::assert_live_server_matches_git(port, &fx);

    // Ask for orderly shutdown via SIGINT.
    let status = Command::new("/bin/kill")
        .arg("-INT")
        .arg(guard.child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());

    let exit_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(st) = guard.child.try_wait().unwrap() {
            assert!(
                st.success() || st.code() == Some(130),
                "unexpected exit status after SIGINT: {st}"
            );
            break;
        }
        assert!(
            Instant::now() < exit_deadline,
            "gitmnt did not exit after SIGINT"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // Mount must disappear from the kernel mount table.
    let unmount_deadline = Instant::now() + Duration::from_secs(10);
    while !mount_table_lines_containing(&mnt).is_empty() {
        assert!(
            Instant::now() < unmount_deadline,
            "mount still present after gitmnt exit"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    fs::remove_dir_all(&parent_dir).expect("remove mount test directory");
    guard.cleaned = true;
}

fn wait_mounted(guard: &mut MountGuard, log_path: &Path, limit: Duration) -> Duration {
    let start = Instant::now();
    let deadline = start + limit;
    loop {
        let mounts = mount_table_lines_containing(&guard.mountpoint);
        if !mounts.is_empty() {
            assert!(
                mounts[0].contains("read-only"),
                "mount must be read-only: {mounts:?}"
            );
            return start.elapsed();
        }
        if let Some(status) = guard.child.try_wait().unwrap() {
            let log = fs::read_to_string(log_path).unwrap_or_default();
            panic!("gitmnt exited early with {status}:\n{log}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for mount at {:?}",
            guard.mountpoint
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn unmount_via_sigint(guard: &mut MountGuard, limit: Duration) {
    let status = Command::new("/bin/kill")
        .arg("-INT")
        .arg(guard.child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    let exit_deadline = Instant::now() + limit;
    loop {
        if let Some(st) = guard.child.try_wait().unwrap() {
            assert!(
                st.success() || st.code() == Some(130),
                "unexpected exit status: {st}"
            );
            break;
        }
        assert!(
            Instant::now() < exit_deadline,
            "gitmnt did not exit after SIGINT"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let unmount_deadline = Instant::now() + Duration::from_secs(10);
    while !mount_table_lines_containing(&guard.mountpoint).is_empty() {
        assert!(
            Instant::now() < unmount_deadline,
            "mount still present after exit"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    guard.cleaned = true;
}

#[test]
fn live_netfs_mount_sighup_refreshes_remotes_and_unreachable_remote_warns() {
    if std::env::var("GITMNT_LIVE_MOUNT").as_deref() != Ok("1") {
        eprintln!("skipping live NetFS mount test (set GITMNT_LIVE_MOUNT=1 to run)");
        return;
    }

    let fx = Fixture::new();
    // Canonical temp dir without symlinks (/tmp is a symlink and NetFS rejects ELOOP).
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "gitmnt-hup-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    fs::create_dir_all(&base).unwrap();

    let bare = base.join("server.git");
    fs::create_dir_all(&bare).unwrap();
    common::git_ok(&bare, &["init", "--bare", "-b", "main"]);
    common::git_ok(
        fx.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            "main:refs/heads/main",
            "fix/ui:refs/heads/fix/ui",
        ],
    );

    let daemon = common::GitDaemon::start(&base);
    let git_url = format!("git://127.0.0.1:{}/server.git", daemon.port);
    let client_repo = base.join("client");
    common::git_ok(
        &base,
        &[
            "clone",
            bare.to_str().unwrap(),
            client_repo.to_str().unwrap(),
        ],
    );
    common::git_ok(
        &client_repo,
        &["remote", "set-url", "origin", git_url.as_str()],
    );
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    while gitmnt_git::fetch_remote_branches(&client_repo, None, Duration::from_secs(5)).is_err() {
        assert!(
            Instant::now() < ready_deadline,
            "git-daemon did not become reachable"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Phase 1: stalled remote must not delay mount, must be aborted by the
    // ~10 s fetch budget and must leave /remotes serving S0.
    let silent = common::SilentGitServer::start();
    common::git_ok(
        &client_repo,
        &["remote", "set-url", "origin", &silent.url("server.git")],
    );

    let mnt = base.join("mnt");
    fs::create_dir_all(&mnt).unwrap();
    let log1 = base.join("server-unreachable.log");
    let log_file = fs::File::create(&log1).unwrap();
    let phase1_start = Instant::now();
    let child1 = Command::new(env!("CARGO_BIN_EXE_gitmnt"))
        .arg(&client_repo)
        .arg(&mnt)
        .stdout(Stdio::from(log_file.try_clone().unwrap()))
        .stderr(Stdio::from(log_file))
        .spawn()
        .expect("spawn gitmnt (unreachable)");
    let mut guard1 = MountGuard {
        child: child1,
        mountpoint: mnt.clone(),
        parent_dir: base.clone(),
        cleaned: false,
    };
    let mount_latency = wait_mounted(&mut guard1, &log1, Duration::from_secs(20));
    eprintln!("mount latency with stalled remote: {mount_latency:?}");
    assert!(
        mount_latency < Duration::from_secs(5),
        "stalled remote delayed mount beyond budget expectations: {mount_latency:?}"
    );
    let warn_deadline = phase1_start + Duration::from_secs(25);
    loop {
        let log = fs::read_to_string(&log1).unwrap_or_default();
        if log.contains("warning: background fetch failed") {
            let warn_after = phase1_start.elapsed();
            eprintln!("fetch warning after {warn_after:?} (DEFAULT_FETCH_BUDGET ~10 s)");
            assert!(
                warn_after >= Duration::from_secs(7),
                "fetch warning arrived before the 10 s budget could elapse: {warn_after:?}"
            );
            break;
        }
        assert!(
            Instant::now() < warn_deadline,
            "no fetch warning in log:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let port1 = listening_port_for_pid(guard1.child.id());
    let mut c1 = common::Client::connect(format!("127.0.0.1:{port1}").parse().unwrap());
    assert!(c1.try_resolve(&["remotes", "origin", "main"]).is_some());
    drop(c1);
    unmount_via_sigint(&mut guard1, Duration::from_secs(20));
    silent.stop();

    // Phase 2: reachable git-daemon remote; SIGHUP refreshes /remotes only.
    common::git_ok(
        &client_repo,
        &["remote", "set-url", "origin", git_url.as_str()],
    );
    let log2 = base.join("server-sighup.log");
    let log_file2 = fs::File::create(&log2).unwrap();
    let child2 = Command::new(env!("CARGO_BIN_EXE_gitmnt"))
        .arg(&client_repo)
        .arg(&mnt)
        .stdout(Stdio::from(log_file2.try_clone().unwrap()))
        .stderr(Stdio::from(log_file2))
        .spawn()
        .expect("spawn gitmnt (sighup)");
    let mut guard2 = MountGuard {
        child: child2,
        mountpoint: mnt.clone(),
        parent_dir: base.clone(),
        cleaned: false,
    };
    wait_mounted(&mut guard2, &log2, Duration::from_secs(20));
    let port2 = listening_port_for_pid(guard2.child.id());
    let mut c2 = common::Client::connect(format!("127.0.0.1:{port2}").parse().unwrap());

    // Let the initial background fetch settle, then verify the branch is absent.
    std::thread::sleep(Duration::from_millis(1_500));
    assert!(
        c2.try_resolve(&["remotes", "origin", "new-after-hup"])
            .is_none()
    );

    // Publish a new branch on the server and trigger refresh with SIGHUP.
    let fix_sha = common::git_ok(fx.repo_path(), &["rev-parse", "fix/ui"]);
    common::git_ok(
        fx.repo_path(),
        &[
            "push",
            bare.to_str().unwrap(),
            &format!("{fix_sha}:refs/heads/new-after-hup"),
        ],
    );
    let hup = Command::new("/bin/kill")
        .args(["-HUP", &guard2.child.id().to_string()])
        .status()
        .unwrap();
    assert!(hup.success());

    let refresh_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(branch_fh) = c2.try_resolve(&["remotes", "origin", "new-after-hup"]) {
            let file_fh = c2.resolve(&["remotes", "origin", "new-after-hup", "branch-only.txt"]);
            assert_eq!(c2.read_file(&file_fh), b"branch\n");
            let _ = branch_fh;
            break;
        }
        assert!(
            Instant::now() < refresh_deadline,
            "SIGHUP refresh did not publish new branch"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Volume is still mounted and process is still running; /heads stayed pinned.
    assert!(guard2.child.try_wait().unwrap().is_none());
    assert!(!mount_table_lines_containing(&mnt).is_empty());
    assert!(c2.try_resolve(&["heads", "main"]).is_some());
    drop(c2);

    // Multiple rapid SIGHUPs coalesce and never crash or unmount the process.
    for _ in 0..5 {
        Command::new("/bin/kill")
            .args(["-HUP", &guard2.child.id().to_string()])
            .status()
            .unwrap();
    }
    unmount_via_sigint(&mut guard2, Duration::from_secs(20));

    drop(daemon);
    common::remove_dir_all(&base);
}
