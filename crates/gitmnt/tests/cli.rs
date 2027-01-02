//! Non-mounting CLI integration tests: help, version, argument errors and
//! failure paths that never create a real NFS mount.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use gitmnt_git::fixture::Fixture;

fn gitmnt() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gitmnt"))
}

fn run(args: &[&OsStr]) -> Output {
    gitmnt().args(args).output().expect("spawn gitmnt binary")
}

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("gitmnt-cli-it-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Spawns the binary and waits at most `limit`, killing it if it hangs.
fn run_with_timeout(args: &[&OsStr], limit: Duration) -> Output {
    let mut child = gitmnt()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gitmnt binary");
    let start = Instant::now();
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_end(&mut stdout)
                    .unwrap();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_end(&mut stderr)
                    .unwrap();
                return Output {
                    status: child.wait().unwrap(),
                    stdout,
                    stderr,
                };
            }
            None if start.elapsed() < limit => thread::sleep(Duration::from_millis(25)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("gitmnt did not exit within {limit:?}");
            }
        }
    }
}

#[test]
fn help_exits_zero_with_usage_and_options() {
    for flag in ["--help", "-h"] {
        let out = gitmnt().arg(flag).output().unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("Usage:"), "{stdout}");
        assert!(stdout.contains("<REPO>"));
        assert!(stdout.contains("<MOUNTPOINT>"));
        assert!(stdout.contains("--rev"));
        assert!(stdout.contains("--no-fetch"));
        assert!(stdout.contains("unmount"));
        assert!(stdout.contains("--version"));
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn unmount_help_exits_zero() {
    let out = gitmnt().args(["unmount", "--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("gitmnt unmount <MOUNTPOINT>"), "{stdout}");
}

#[test]
fn version_prints_pkg_version() {
    for flag in ["--version", "-V"] {
        let out = gitmnt().arg(flag).output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            format!("gitmnt {}", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn bad_arguments_exit_two_with_stderr_usage() {
    let cases: &[&[&str]] = &[
        &[],
        &["--bogus"],
        &["-x"],
        &["/only-one"],
        &["a", "b", "c"],
        &["--rev"],
        &["--rev", "", "/r", "/m"],
        &["--rev=", "/r", "/m"],
        &["--rev", "a", "--rev", "b", "/r", "/m"],
        &["--no-fetch=true", "/r", "/m"],
        &["unmount"],
        &["unmount", "/a", "/b"],
        &["unmount", "--bogus"],
        &["unmount", "--bogus", "--help"],
    ];
    for case in cases {
        let args: Vec<&OsStr> = case.iter().map(OsStr::new).collect();
        let out = run(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "case {case:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "case {case:?} unexpected stdout");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("error:"), "case {case:?}: {stderr}");
        assert!(stderr.contains("Usage:"), "case {case:?}: {stderr}");
    }
}

#[test]
fn unmount_non_mounted_temp_dir_exits_one() {
    let base = temp_dir("unmount-not-mounted");
    let mp = base.join("mnt");
    fs::create_dir(&mp).unwrap();
    let out = gitmnt()
        .arg("unmount")
        .arg(&mp)
        .output()
        .expect("run unmount");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("failed to unmount"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(mp.is_dir(), "unmount must not delete mountpoint directory");
    fs::remove_dir_all(&base).ok();
}

#[test]
fn nonexistent_repo_exits_one_and_creates_no_mount() {
    let base = temp_dir("missing-repo");
    let repo = base.join("does-not-exist");
    let mp = base.join("mnt");
    fs::create_dir(&mp).unwrap();

    let out = gitmnt().arg(&repo).arg(&mp).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!repo.exists(), "binary must not create repo directory");
    assert!(mp.is_dir());
    assert!(fs::read_dir(&mp).unwrap().next().is_none());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("does not exist"), "{stderr}");
    fs::remove_dir_all(&base).ok();
}

#[test]
fn file_mountpoint_fails_synchronously_without_hanging() {
    let fixture = Fixture::new();
    let base = temp_dir("file-mountpoint");
    let mp_file = base.join("not-a-dir");
    fs::write(&mp_file, b"regular file").unwrap();

    let args: Vec<&OsStr> = vec![fixture.repo_path().as_os_str(), mp_file.as_os_str()];
    let out = run_with_timeout(&args, Duration::from_secs(20));
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(mp_file.is_file(), "mountpoint must remain a regular file");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("failed to mount"), "{stderr}");
    fs::remove_dir_all(&base).ok();
}
