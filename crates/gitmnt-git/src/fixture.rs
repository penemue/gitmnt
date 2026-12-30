//! A small repository used by tests of this crate and of the crates above.
//!
//! Enabled by the `fixture` feature, which exists for tests only.
//!
//! # Layout
//!
//! Three commits, so that every ref points at a distinct commit:
//!
//! ```text
//! A  "first"  (2020-01-01)  hello.txt empty.txt dir/nested.txt bin/run.sh
//!                           bin/data.bin link "space name.txt" café.txt
//! B  "second" (2021-01-01)  A + second.txt                       ← branch main
//! C  "branch" (2022-01-01)  A + branch-only.txt + sub (gitlink)  ← branch fix/ui
//!
//! tags/v1.0.0   annotated → A
//! tags/v2.0.0   lightweight → B
//! remotes/origin/main → A
//! remotes/origin/HEAD → symbolic → refs/remotes/origin/main
//! ```
//!
//! File modes: `bin/run.sh` is `100755`; `link` is a symlink to `hello.txt`;
//! `empty.txt` is empty; `bin/data.bin` holds bytes that are not valid UTF-8;
//! `sub` is a gitlink (a submodule entry) pointing at the first commit.
//!
//! The fixture needs a Unix-like system: it creates a symlink and blanks the git
//! configuration with `/dev/null`.

#[cfg(not(unix))]
compile_error!("the gitmnt-git fixture requires a Unix-like system");

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The local branch that carries most of the fixture files.
pub const MAIN_BRANCH: &str = "main";
/// A branch whose name contains a slash.
pub const NESTED_BRANCH: &str = "fix/ui";
/// An annotated tag, pointing at the first commit.
pub const ANNOTATED_TAG: &str = "v1.0.0";
/// A lightweight tag, pointing at the second commit.
pub const LIGHTWEIGHT_TAG: &str = "v2.0.0";
/// A remote-tracking branch, pointing at the first commit.
pub const REMOTE_BRANCH: &str = "origin/main";
/// A symbolic remote-tracking ref, skipped by [`crate::Repository::refs`].
pub const REMOTE_HEAD: &str = "origin/HEAD";

/// A file present in the first commit.
pub const HELLO_FILE: &str = "hello.txt";
/// The content of [`HELLO_FILE`].
pub const HELLO_CONTENT: &[u8] = b"hello\n";
/// An empty file of the first commit.
pub const EMPTY_FILE: &str = "empty.txt";
/// A file inside a directory of the first commit.
pub const NESTED_FILE: &str = "dir/nested.txt";
/// The content of [`NESTED_FILE`].
pub const NESTED_CONTENT: &[u8] = b"nested\n";
/// An executable file of the first commit.
pub const EXEC_FILE: &str = "bin/run.sh";
/// The content of [`EXEC_FILE`].
pub const EXEC_CONTENT: &[u8] = b"#!/bin/sh\necho hi\n";
/// A symlink of the first commit pointing at [`HELLO_FILE`].
pub const SYMLINK: &str = "link";
/// A file name with a space.
pub const SPACE_FILE: &str = "space name.txt";
/// A file name with non-ASCII characters.
pub const UNICODE_FILE: &str = "café.txt";
/// A file added by the second commit of `main`.
pub const SECOND_FILE: &str = "second.txt";
/// The content of [`SECOND_FILE`].
pub const SECOND_CONTENT: &[u8] = b"second\n";
/// A file whose content is not valid UTF-8.
pub const BINARY_FILE: &str = "bin/data.bin";
/// The content of [`BINARY_FILE`].
pub const BINARY_CONTENT: &[u8] = &[0xff, 0x00, 0xfe, 0x80, 0x7f];
/// A gitlink entry, as a submodule appears in a tree.
pub const GITLINK_PATH: &str = "sub";
/// A file that exists on [`NESTED_BRANCH`] only.
pub const BRANCH_ONLY_FILE: &str = "branch-only.txt";
/// The content of [`BRANCH_ONLY_FILE`].
pub const BRANCH_ONLY_CONTENT: &[u8] = b"branch\n";

/// Committer time of the first commit: 2020-01-01T00:00:00Z.
pub const FIRST_COMMIT_TIME: i64 = 1_577_836_800;
/// Committer time of the second commit: 2021-01-01T00:00:00Z.
pub const SECOND_COMMIT_TIME: i64 = 1_609_459_200;
/// Committer time of the third commit: 2022-01-01T00:00:00Z.
pub const THIRD_COMMIT_TIME: i64 = 1_640_995_200;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A fixture repository in a temporary directory, removed on drop.
pub struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    /// Builds the repository described in the module documentation.
    ///
    /// # Panics
    ///
    /// Panics when the `git` binary is missing or a git command fails: the
    /// fixture is test support, and a failure here means the test environment is
    /// broken.
    #[must_use]
    pub fn new() -> Self {
        let dir = unique_dir();
        fs::create_dir_all(&dir).expect("create fixture directory");

        git(&dir, &["init", "-b", MAIN_BRANCH]);
        write(&dir, HELLO_FILE, HELLO_CONTENT);
        write(&dir, EMPTY_FILE, b"");
        write(&dir, NESTED_FILE, NESTED_CONTENT);
        write(&dir, EXEC_FILE, EXEC_CONTENT);
        write(&dir, BINARY_FILE, BINARY_CONTENT);
        write(&dir, SPACE_FILE, b"spaces\n");
        write(&dir, UNICODE_FILE, b"unicode\n");
        set_executable(&dir.join(EXEC_FILE));
        make_symlink(&dir, SYMLINK, HELLO_FILE);
        git(&dir, &["add", "-A"]);
        commit(&dir, "first", FIRST_COMMIT_TIME);

        git_with_env(
            &dir,
            &["tag", "-a", ANNOTATED_TAG, "-m", "first release"],
            &[("GIT_COMMITTER_DATE", &date(FIRST_COMMIT_TIME))],
        );

        git(&dir, &["checkout", "-b", NESTED_BRANCH]);
        write(&dir, BRANCH_ONLY_FILE, BRANCH_ONLY_CONTENT);
        git(&dir, &["add", "-A"]);
        let first_commit = git(&dir, &["rev-parse", &format!("{ANNOTATED_TAG}^{{commit}}")]);
        git(
            &dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},{GITLINK_PATH}", first_commit.trim()),
            ],
        );
        commit(&dir, "branch", THIRD_COMMIT_TIME);

        git(&dir, &["checkout", MAIN_BRANCH]);
        write(&dir, SECOND_FILE, SECOND_CONTENT);
        git(&dir, &["add", "-A"]);
        commit(&dir, "second", SECOND_COMMIT_TIME);
        git(&dir, &["tag", LIGHTWEIGHT_TAG]);

        let first_commit = git(&dir, &["rev-parse", &format!("{ANNOTATED_TAG}^{{commit}}")]);
        git(
            &dir,
            &[
                "update-ref",
                &format!("refs/remotes/{REMOTE_BRANCH}"),
                first_commit.trim(),
            ],
        );
        git(
            &dir,
            &[
                "symbolic-ref",
                &format!("refs/remotes/{REMOTE_HEAD}"),
                &format!("refs/remotes/{REMOTE_BRANCH}"),
            ],
        );

        Self { dir }
    }

    /// The path of the working tree, which is also the repository directory.
    #[must_use]
    pub fn repo_path(&self) -> &Path {
        &self.dir
    }

    /// Runs `git rev-parse <spec>` in the fixture and returns the trimmed output.
    ///
    /// Use `v1.0.0^{commit}` to get the commit an annotated tag points at.
    ///
    /// # Panics
    ///
    /// Panics when git fails.
    #[must_use]
    pub fn rev_parse(&self, spec: &str) -> String {
        git(&self.dir, &["rev-parse", spec]).trim().to_owned()
    }
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn unique_dir() -> PathBuf {
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    std::env::temp_dir().join(format!("gitmnt-fixture-{pid}-{nanos}-{counter}"))
}

fn write(dir: &Path, name: &str, content: &[u8]) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directory");
    }
    fs::write(path, content).expect("write fixture file");
}

fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(path).expect("stat fixture file").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("make fixture file executable");
}

fn make_symlink(dir: &Path, name: &str, target: &str) {
    std::os::unix::fs::symlink(target, dir.join(name)).expect("create fixture symlink");
}

fn date(time: i64) -> String {
    format!("@{time} +0000")
}

fn commit(dir: &Path, message: &str, time: i64) {
    // The author time differs from the committer time so that a test can tell
    // which of the two the access layer reports.
    let author_date = date(time - 3600);
    let committer_date = date(time);
    let output = git_command(dir)
        .args(["-c", "commit.gpgsign=false", "commit", "-m", message])
        .env("GIT_AUTHOR_DATE", author_date)
        .env("GIT_COMMITTER_DATE", committer_date)
        .output()
        .expect("run git commit");
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_with_env(dir, args, &[])
}

fn git_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let mut command = git_command(dir);
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git output is utf-8")
}

/// A `git` command in `dir`, isolated from the user's global configuration.
#[must_use]
pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Fixture"])
        .args(["-c", "user.email=fixture@example.com"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
    command
}
