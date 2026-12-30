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
