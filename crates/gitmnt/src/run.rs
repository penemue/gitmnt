//! Mount lifecycle, signal handling and `unmount` subcommand execution.
//!
//! Signal & cleanup contract:
//! - `SIGINT` (via `ctrlc` without its `termination` feature, which would also
//!   claim `SIGHUP`) and `SIGTERM` (via `signal-hook`) request shutdown before
//!   mounting, so a signal during `NetFSMountURLSync` cannot kill the process
//!   with a dead mount left behind;
//! - `SIGHUP` (via `signal-hook`, outside `SignalTracker`) triggers an
//!   on-demand background refresh of `/remotes` (unless `--no-fetch` or
//!   `--rev` disabled fetching) and never unmounts or counts towards the
//!   shutdown escape hatch;
//! - a signal received during mount is queued in the channel and drained with
//!   `try_recv()` immediately after mount, running shutdown at once (if a signal
//!   arrives even before mount, mounting is skipped and TCP is shut down);
//! - the **first** shutdown signal triggers graceful shutdown: explicit
//!   `volume.unmount()` *first*, `server.shutdown()` (stop and join TCP
//!   threads) second, and all happens before `main` returns an `ExitCode`;
//! - shutdown never waits on an in-flight background fetch: the refresh
//!   coordinator is dropped (detached, never joined) before unmount, so a pass
//!   blocked in ssh, a credential prompt or DNS is abandoned and dies with the
//!   process (a `SIGHUP` after that is a no-op);
//! - signal handlers stay installed through `volume.unmount()` and
//!   `server.shutdown()` and are unregistered only after `server.shutdown()`
//!   returns, so a shutdown signal arriving during unmount still follows the
//!   rules above (never default-disposition termination leaving a mount);
//! - a **second** shutdown signal during shutdown or a stuck unmount is an
//!   emergency escape hatch: `std::process::exit(130)` immediately without
//!   waiting for unmount, potentially leaving the volume mounted (recover with
//!   `gitmnt unmount <MOUNTPOINT>` or `diskutil unmount force`);
//! - if graceful unmount fails, a warning is printed to stderr naming the
//!   mountpoint, stating the volume may still be mounted and giving
//!   `gitmnt unmount <MOUNTPOINT>` and `diskutil unmount force <MOUNTPOINT>`
//!   recovery commands; TCP is still shut down and exit code is 1.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use gitmnt_core::{Snapshot, Vfs};
use gitmnt_git::{
    DEFAULT_FETCH_BUDGET, Error as GitError, ObjectId, RefSpace, Repository,
    default_fetch_remote_name, fetch_remote_branches,
};
use gitmnt_mount::{MountError, MountSpec, unmount_path};
use gitmnt_nfs::nfs4::NfsServer;
use gitmnt_nfs::tcp::TcpServer;

use crate::cli::{MountArgs, UnmountArgs};

/// Validates the repository argument early with friendly messages.
fn validate_repo_dir(repo: &Path) -> Result<(), String> {
    let meta = fs::metadata(repo).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            format!("repository path does not exist: {}", repo.display())
        } else {
            format!("cannot access repository path {}: {err}", repo.display())
        }
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "repository path is not a directory: {}",
            repo.display()
        ));
    }
    Ok(())
}

/// Builds the mount specification for a loopback server port.
///
/// Read-only is `MountBuilder`'s default. `actimeo=1` is mount-wide: it bounds
/// the kernel NFS client's attribute cache to 1 s for `/heads`, `/tags` and
/// `/rev` too, trading extra GETATTR/LOOKUP traffic on cold walks of static
/// namespaces for `/remotes` hot-swaps becoming visible within ~1 s. Library
/// users building a `MountSpec` with `MountSpec::builder` leave `actimeo` unset
/// unless they choose otherwise. Never mounts non-loopback addresses.
fn mount_spec_for(port: u16, mountpoint: &Path) -> Result<MountSpec, MountError> {
    MountSpec::builder(port, mountpoint)?
        .actimeo_secs(Some(1))
        .build()
}

/// Counts shutdown signals across the signal thread and main thread.
///
/// The first signal requests graceful shutdown; the second or later signals
/// trigger the emergency exit escape hatch.
#[derive(Debug, Default)]
struct SignalTracker {
    count: AtomicUsize,
}

impl SignalTracker {
    /// Registers a signal and returns `true` for the second or later signal.
    fn register(&self) -> bool {
        self.count.fetch_add(1, Ordering::SeqCst) >= 1
    }
}

/// Waits for shutdown notification: drains a pending notification (e.g. a
/// signal that arrived while `mount` was running) without blocking, otherwise
/// blocks on `rx`. Channel disconnection is treated as a shutdown request.
fn wait_for_signal(rx: &mpsc::Receiver<()>) {
    match rx.try_recv() {
        Ok(()) | Err(mpsc::TryRecvError::Disconnected) => {}
        Err(mpsc::TryRecvError::Empty) => {
            let _ = rx.recv();
        }
    }
}

/// Detailed unmount-failure message with recovery commands (shell-quoted paths).
fn unmount_failure_message(mountpoint: &Path, err: &MountError) -> String {
    let mp = shell_quote(&mountpoint.to_string_lossy());
    format!(
        "warning: failed to unmount {}: {err}\n\
         the volume may still be mounted. Retry with:\n  \
         gitmnt unmount -- {mp}\n  \
         or force unmount with:\n  \
         diskutil unmount force {mp}",
        mountpoint.display()
    )
}

/// Quotes a string for a POSIX shell using single quotes (`'` becomes `'\''`).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Resolves a revision string to a commit `ObjectId`.
///
/// Accepted forms, in precedence order:
/// 1. full 40-digit hexadecimal commit SHA-1 (case-insensitive);
/// 2. full refname `refs/heads/...`, `refs/tags/...`, `refs/remotes/...` or
///    namespace-qualified `heads/...`, `tags/...`, `remotes/...`;
/// 3. short ref name (`main`, `v1.0.0`, `origin/main`), preferring heads, then
///    tags, then remotes (annotated tags peel to their commit);
/// 4. unambiguous hexadecimal SHA-1 prefix of 7..=40 digits (case-insensitive).
fn resolve_rev(repo_path: &Path, rev: &str) -> Result<ObjectId, String> {
    let repo = Repository::open(repo_path)
        .map_err(|e| format!("failed to open git repository {}: {e}", repo_path.display()))?;

    if rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return repo
            .commit_by_prefix(rev)
            .map(|commit| commit.id)
            .map_err(|e| format!("revision '{rev}' is not a commit in this repository: {e}"));
    }

    let refs = repo
        .refs()
        .map_err(|e| format!("failed to list refs of {}: {e}", repo_path.display()))?;

    // Pass 1: exact full or namespace-qualified refname match.
    let full_ref = if rev.starts_with("refs/") {
        Some(rev.to_owned())
    } else if rev.starts_with("heads/") || rev.starts_with("tags/") || rev.starts_with("remotes/") {
        Some(format!("refs/{rev}"))
    } else {
        None
    };
    if let Some(target) = &full_ref {
        for entry in &refs {
            if let Ok(name) = std::str::from_utf8(&entry.name)
                && format!("{}{name}", entry.space.prefix()) == *target
            {
                return Ok(entry.commit);
            }
        }
        return Err(format!("revision '{rev}' not found (no such ref {target})"));
    }

    // Pass 2: short ref name, heads before tags before remotes.
    for space in [RefSpace::Heads, RefSpace::Tags, RefSpace::Remotes] {
        for entry in &refs {
            if entry.space == space && entry.name == rev.as_bytes() {
                return Ok(entry.commit);
            }
        }
    }

    // Pass 3: abbreviated hex commit SHA (7..=40 hex digits).
    if (7..40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return repo.commit_by_prefix(rev).map(|commit| commit.id).map_err(|e| {
            format!(
                "revision '{rev}' does not resolve to an unambiguous commit (or not a commit): {e}"
            )
        });
    }

    Err(format!(
        "revision '{rev}' not found (expected branch/tag/remote name, heads/... or refs/... path, or 7..=40 hex commit SHA)"
    ))
}

/// Single-flight background refresh worker: at most one pass runs at a time,
/// and any number of triggers arriving during a pass coalesce into at most one
/// follow-up pass. Dropping the coordinator never joins the worker: it drops
/// its sender and detaches the thread so a fetch blocked past shutdown cannot
/// delay unmount or process exit (the pass is abandoned and dies with it).
struct RefreshCoordinator {
    tx: Option<mpsc::Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RefreshCoordinator {
    fn new(mut run_once: impl FnMut() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        let handle = thread::Builder::new()
            .name("gitmnt-remote-refresh".to_owned())
            .spawn(move || {
                while rx.recv().is_ok() {
                    while rx.try_recv().is_ok() {}
                    run_once();
                }
            })
            .expect("spawn background refresh worker");
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn sender(&self) -> mpsc::Sender<()> {
        self.tx.as_ref().expect("coordinator not stopped").clone()
    }

    fn trigger(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(());
        }
    }

    /// Drops triggers and waits for the worker to finish. Only used by tests;
    /// shutdown uses `Drop`, which detaches without joining.
    #[cfg(test)]
    fn stop_and_join(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RefreshCoordinator {
    fn drop(&mut self) {
        drop(self.tx.take());
        drop(self.handle.take());
    }
}

/// Stops and joins the `SIGHUP`/`SIGTERM` iterator thread when dropped,
/// unregistering the signal handlers. On normal shutdown it is dropped
/// explicitly AFTER `volume.unmount()` and `server.shutdown()`. Callers declare
/// `RefreshCoordinator` before this guard so on early-return scope exit the
/// signal thread joins (releasing its trigger sender) before the refresh
/// coordinator detaches.
struct SignalThreadGuard {
    handle: signal_hook::iterator::Handle,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for SignalThreadGuard {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether a mount needs the background refresh worker: namespace mounts
/// without `--no-fetch` and with a configured fetch remote (`--rev` and
/// `--no-fetch` mounts and remote-less repos never fetch).
fn needs_refresh_worker(rev: Option<&str>, no_fetch: bool, repo_path: &Path) -> bool {
    !no_fetch && rev.is_none() && default_fetch_remote_name(repo_path).is_ok()
}

/// Builds the one-pass background refresh closure for a mounted namespace.
fn make_refresh_pass(repo_path: PathBuf, snapshot: Arc<Snapshot>) -> impl FnMut() + Send + 'static {
    move || {
        let fetched = fetch_remote_branches(&repo_path, None, DEFAULT_FETCH_BUDGET);
        match fetched {
            Ok(_) => match Repository::open(&repo_path) {
                Ok(fresh_repo) => {
                    if let Err(err) = snapshot.refresh_remotes(fresh_repo) {
                        eprintln!(
                            "gitmnt: warning: failed to publish refreshed /remotes snapshot: {err}"
                        );
                    }
                }
                Err(err) => {
                    eprintln!("gitmnt: warning: failed to reopen repository after fetch: {err}");
                }
            },
            Err(GitError::NotFound) => {}
            Err(err) => {
                eprintln!("gitmnt: warning: background fetch failed: {err}");
            }
        }
    }
}

/// Runs a mount until SIGINT / SIGTERM, then unmounts and stops the server.
pub(crate) fn run_mount(args: &MountArgs) -> Result<(), String> {
    validate_repo_dir(&args.repo)?;

    let snapshot: Arc<Snapshot> = match &args.rev {
        Some(rev) => {
            let oid = resolve_rev(&args.repo, rev)?;
            Arc::new(
                Snapshot::open_rev(&args.repo, oid)
                    .map_err(|e| format!("failed to build snapshot for '{rev}': {e}"))?,
            )
        }
        None => Arc::new(
            Snapshot::open(&args.repo)
                .map_err(|e| format!("failed to build repository snapshot: {e}"))?,
        ),
    };
    snapshot.bind_arc();

    let vfs: Arc<dyn Vfs> = Arc::clone(&snapshot) as Arc<dyn Vfs>;
    let nfs_server = Arc::new(NfsServer::new(vfs));
    // `bind_loopback` binds 127.0.0.1 on an ephemeral port only.
    let server = TcpServer::bind_loopback(nfs_server)
        .map_err(|e| format!("failed to bind loopback NFS server: {e}"))?;
    let port = server.local_addr().port();

    // Install signal handling BEFORE mounting so SIGINT/SIGTERM during NetFS
    // never terminates the process with a mount left behind. `ctrlc` handles
    // SIGINT only; `signal-hook` handles SIGHUP (refresh) and SIGTERM (shutdown).
    let (tx, rx) = mpsc::channel::<()>();
    let term_tx = tx.clone();
    let tracker = Arc::new(SignalTracker::default());
    let handler_tracker = Arc::clone(&tracker);
    if let Err(e) = ctrlc::set_handler(move || {
        let second_or_later = handler_tracker.register();
        let _ = tx.send(());
        if second_or_later {
            // Emergency escape hatch (documented in module docs and --help).
            std::process::exit(130);
        }
    }) {
        server.shutdown();
        return Err(format!("failed to install signal handler: {e}"));
    }

    let mut signals = match signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGTERM,
    ]) {
        Ok(signals) => signals,
        Err(e) => {
            server.shutdown();
            return Err(format!("failed to install SIGHUP/SIGTERM handler: {e}"));
        }
    };
    let signals_handle = signals.handle();

    // Declared before `signal_guard` so on scope exit the signal thread closes
    // first (releasing its trigger sender), then the refresh coordinator
    // detaches. On normal shutdown both are dropped explicitly instead.
    let mut refresh_coordinator =
        if needs_refresh_worker(args.rev.as_deref(), args.no_fetch, &args.repo) {
            Some(RefreshCoordinator::new(make_refresh_pass(
                args.repo.clone(),
                Arc::clone(&snapshot),
            )))
        } else {
            None
        };

    let hup_refresh_tx = refresh_coordinator.as_ref().map(RefreshCoordinator::sender);
    let term_tracker = Arc::clone(&tracker);
    let signal_thread = thread::Builder::new()
        .name("gitmnt-signals".to_owned())
        .spawn(move || {
            for sig in signals.forever() {
                if sig == signal_hook::consts::SIGHUP {
                    if let Some(refresh_tx) = &hup_refresh_tx {
                        let _ = refresh_tx.send(());
                    }
                } else if sig == signal_hook::consts::SIGTERM {
                    let second_or_later = term_tracker.register();
                    let _ = term_tx.send(());
                    if second_or_later {
                        std::process::exit(130);
                    }
                }
            }
        });
    let signal_guard = match signal_thread {
        Ok(thread) => SignalThreadGuard {
            handle: signals_handle,
            thread: Some(thread),
        },
        Err(e) => {
            signals_handle.close();
            drop(refresh_coordinator);
            server.shutdown();
            return Err(format!("failed to spawn signal thread: {e}"));
        }
    };

    // Kick off the initial background fetch immediately; mount never waits.
    if let Some(coordinator) = &refresh_coordinator {
        coordinator.trigger();
    }

    // A signal that already arrived before mount: do not mount at all.
    if rx.try_recv().is_ok() {
        drop(signal_guard);
        drop(refresh_coordinator);
        server.shutdown();
        return Ok(());
    }

    let spec = match mount_spec_for(port, &args.mountpoint) {
        Ok(spec) => spec,
        Err(e) => {
            drop(signal_guard);
            drop(refresh_coordinator);
            server.shutdown();
            return Err(format!("invalid mount specification: {e}"));
        }
    };

    let volume = match spec.mount() {
        Ok(volume) => volume,
        Err(e) => {
            drop(signal_guard);
            drop(refresh_coordinator);
            server.shutdown();
            return Err(format!(
                "failed to mount {}: {e}",
                args.mountpoint.display()
            ));
        }
    };

    let refresh_hint = if refresh_coordinator.is_some() {
        "SIGHUP refreshes /remotes; "
    } else {
        ""
    };
    println!(
        "mounted git repository {} at {} ({}Ctrl-C to unmount; Ctrl-C twice to force exit)",
        args.repo.display(),
        volume.mountpoint().display(),
        refresh_hint
    );
    if let Err(e) = io::stdout().flush() {
        let _ = volume.unmount();
        drop(refresh_coordinator);
        server.shutdown();
        drop(signal_guard);
        return Err(format!("failed to flush stdout: {e}"));
    }

    // Drains a signal queued during `mount()` or blocks until one arrives.
    // SIGHUP never touches `rx`, so it never wakes shutdown.
    wait_for_signal(&rx);
    // Detach without joining: a fetch still running in the background must
    // never delay unmount or process exit. SIGHUP after this is a no-op.
    drop(refresh_coordinator.take());

    // Explicit unmount before stopping TCP. `MountedVolume::unmount` marks the
    // volume unmounted even on failure, so drop never retries silently.
    let unmount_result = volume.unmount();
    server.shutdown();
    // Signal handlers stay installed through unmount and server shutdown so a
    // second SIGINT/SIGTERM still takes the documented exit(130) escape hatch.
    drop(signal_guard);

    match unmount_result {
        Ok(()) => {
            println!("unmounted");
            let _ = io::stdout().flush();
            Ok(())
        }
        Err(e) => Err(unmount_failure_message(&args.mountpoint, &e)),
    }
}

/// Runs the `unmount` subcommand.
pub(crate) fn run_unmount(args: &UnmountArgs) -> Result<(), String> {
    unmount_path(&args.mountpoint)
        .map_err(|e| format!("failed to unmount {}: {e}", args.mountpoint.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitmnt_git::fixture::{ANNOTATED_TAG, LIGHTWEIGHT_TAG, MAIN_BRANCH, REMOTE_BRANCH};
    use std::sync::atomic::AtomicU64;
    use std::thread;
    use std::time::Duration;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gitmnt-run-test-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn refresh_coordinator_coalesces_concurrent_triggers() {
        let (entered_tx, entered_rx) = mpsc::channel::<usize>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pass_count = Arc::clone(&count);

        let mut coordinator = RefreshCoordinator::new(move || {
            let pass = pass_count.fetch_add(1, Ordering::SeqCst) + 1;
            if pass <= 2 {
                entered_tx.send(pass).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        coordinator.trigger();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            1,
            "first pass starts"
        );
        for _ in 0..20 {
            coordinator.trigger();
        }
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "triggers arriving during a pass do not run concurrently"
        );
        release_tx.send(()).unwrap();
        assert_eq!(
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            2,
            "all 20 pending triggers coalesce into exactly one follow-up pass"
        );
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "no third pass runs"
        );
        release_tx.send(()).unwrap();
        coordinator.stop_and_join();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_refresh_coordinator_detaches_a_blocked_pass() {
        use std::time::Instant;

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (finished_tx, finished_rx) = mpsc::channel::<()>();

        let coordinator = RefreshCoordinator::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            let _ = finished_tx.send(());
        });

        coordinator.trigger();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker entered the blocked pass");

        let started = Instant::now();
        drop(coordinator);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "dropping coordinator waited on a blocked pass: {elapsed:?}"
        );
        assert!(
            finished_rx.try_recv().is_err(),
            "blocked pass must still be unfinished after non-joining drop"
        );

        release_tx.send(()).unwrap();
        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker finished after release");
    }

    #[test]
    fn needs_refresh_worker_skips_rev_and_repos_without_remote() {
        let dir = temp_dir("needs-refresh-worker");
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = gitmnt_git::fixture::git_command(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);

        assert!(!needs_refresh_worker(None, false, &repo));
        assert!(!needs_refresh_worker(Some("main"), false, &repo));

        git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ]);
        assert!(needs_refresh_worker(None, false, &repo));
        assert!(!needs_refresh_worker(Some("main"), false, &repo));
        assert!(!needs_refresh_worker(None, true, &repo));
        assert!(!needs_refresh_worker(Some("main"), true, &repo));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signal_tracker_flags_only_second_and_later() {
        let tracker = SignalTracker::default();
        assert!(!tracker.register());
        assert!(tracker.register());
        assert!(tracker.register());
    }

    #[test]
    fn signal_tracker_is_thread_safe_and_atomic() {
        let tracker = Arc::new(SignalTracker::default());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let t = Arc::clone(&tracker);
                thread::spawn(move || t.register())
            })
            .collect();
        let results: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| !**r).count(), 1);
        assert_eq!(results.iter().filter(|r| **r).count(), 7);
        assert_eq!(tracker.count.load(Ordering::SeqCst), 8);
    }

    #[test]
    fn wait_for_signal_drains_pending_and_handles_disconnect() {
        // Pending signal queued before waiting returns immediately.
        let (tx, rx) = mpsc::channel::<()>();
        tx.send(()).unwrap();
        wait_for_signal(&rx);

        // Disconnected sender also returns instead of hanging.
        let (tx2, rx2) = mpsc::channel::<()>();
        drop(tx2);
        wait_for_signal(&rx2);

        // Signal arriving later is received normally.
        let (tx3, rx3) = mpsc::channel::<()>();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            tx3.send(()).unwrap();
        });
        wait_for_signal(&rx3);
    }

    #[test]
    fn unmount_failure_message_has_mountpoint_and_recovery_commands() {
        let mp = Path::new("/tmp/mount with spaces");
        let err = MountError::InvalidMountpoint;
        let msg = unmount_failure_message(mp, &err);
        assert!(msg.contains("warning: failed to unmount"));
        assert!(msg.contains("/tmp/mount with spaces"));
        assert!(msg.contains("may still be mounted"));
        assert!(msg.contains("gitmnt unmount -- '/tmp/mount with spaces'"));
        assert!(msg.contains("diskutil unmount force '/tmp/mount with spaces'"));
        let quote_err = MountError::InvalidMountpoint;
        let quote_msg = unmount_failure_message(Path::new("/tmp/o'clock"), &quote_err);
        assert!(quote_msg.contains("'/tmp/o'\\''clock'"), "{quote_msg}");
    }

    #[test]
    fn validate_repo_dir_errors() {
        let base = temp_dir("validate");
        let missing = base.join("missing");
        let err = validate_repo_dir(&missing).unwrap_err();
        assert!(err.contains("does not exist"), "{err}");

        let file = base.join("file");
        fs::write(&file, b"not a dir").unwrap();
        let err = validate_repo_dir(&file).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");

        assert!(validate_repo_dir(&base).is_ok());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn mount_spec_uses_loopback_actimeo_and_readonly() {
        let spec = mount_spec_for(43210, Path::new("/tmp/gitmnt-mp-test")).unwrap();
        assert_eq!(spec.port(), 43210);
        assert!(spec.url_string().contains("127.0.0.1:43210"));
        assert!(spec.url_string().contains("actimeo=1"));
        let flags = spec
            .mount_options()
            .iter()
            .find(|(k, _)| *k == "MountFlags")
            .map(|(_, v)| v);
        assert!(matches!(
            flags,
            Some(gitmnt_mount::Value::Int(f)) if f & gitmnt_mount::MNT_RDONLY != 0
        ));
        assert!(mount_spec_for(0, Path::new("/tmp/mp")).is_err());
    }

    #[test]
    fn resolve_rev_accepts_all_documented_forms() {
        let fixture = gitmnt_git::fixture::Fixture::new();
        let repo = Repository::open(fixture.repo_path()).unwrap();
        let refs = repo.refs().unwrap();
        let by_ref = |space: RefSpace, name: &[u8]| {
            refs.iter()
                .find(|r| r.space == space && r.name == name)
                .unwrap()
                .commit
        };

        let main_commit = by_ref(RefSpace::Heads, MAIN_BRANCH.as_bytes());
        for rev in [MAIN_BRANCH, "heads/main", "refs/heads/main"] {
            assert_eq!(
                resolve_rev(fixture.repo_path(), rev).unwrap(),
                main_commit,
                "rev {rev}"
            );
        }

        for tag in [ANNOTATED_TAG, LIGHTWEIGHT_TAG] {
            let expected = by_ref(RefSpace::Tags, tag.as_bytes());
            for rev in [
                tag.to_owned(),
                format!("tags/{tag}"),
                format!("refs/tags/{tag}"),
            ] {
                assert_eq!(
                    resolve_rev(fixture.repo_path(), &rev).unwrap(),
                    expected,
                    "rev {rev}"
                );
            }
        }

        let remote_commit = by_ref(RefSpace::Remotes, REMOTE_BRANCH.as_bytes());
        for rev in [
            REMOTE_BRANCH.to_owned(),
            format!("remotes/{REMOTE_BRANCH}"),
            format!("refs/remotes/{REMOTE_BRANCH}"),
        ] {
            assert_eq!(
                resolve_rev(fixture.repo_path(), &rev).unwrap(),
                remote_commit,
                "rev {rev}"
            );
        }

        // Uppercase full SHA and upper/lowercase short SHA prefixes.
        let head_hex = fixture.rev_parse("HEAD");
        let head_oid = ObjectId::from_hex(&head_hex).unwrap();
        assert_eq!(
            resolve_rev(fixture.repo_path(), &head_hex.to_ascii_uppercase()).unwrap(),
            head_oid
        );
        assert_eq!(
            resolve_rev(fixture.repo_path(), &head_hex[..8]).unwrap(),
            head_oid
        );
        assert_eq!(
            resolve_rev(fixture.repo_path(), &head_hex[..10].to_ascii_uppercase()).unwrap(),
            head_oid
        );
    }

    #[test]
    fn resolve_rev_rejects_invalid_hex_and_unknown_revs() {
        let fixture = gitmnt_git::fixture::Fixture::new();
        for bad in [
            "abcd",
            &fixture.rev_parse("HEAD")[..6],
            "zzzzzzzz",
            "00000000",
            "definitely-not-a-rev",
        ] {
            assert!(
                resolve_rev(fixture.repo_path(), bad).is_err(),
                "unexpectedly resolved {bad:?}"
            );
        }

        // Full 40-hex of a blob is rejected as not a commit.
        let repo = Repository::open(fixture.repo_path()).unwrap();
        let head_oid = ObjectId::from_hex(&fixture.rev_parse("HEAD")).unwrap();
        let tree = repo.commit(head_oid).unwrap().tree;
        let blob = repo
            .tree(tree)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == gitmnt_git::EntryKind::File)
            .unwrap();
        let err = resolve_rev(fixture.repo_path(), &blob.id.to_hex()).unwrap_err();
        assert!(err.contains("not a commit"), "{err}");
    }

    #[test]
    fn run_mount_fails_before_mounting_on_bad_inputs() {
        let base = temp_dir("failfast");
        let missing_repo = base.join("no-such-repo");
        let mp = base.join("mnt");
        fs::create_dir(&mp).unwrap();

        let args = MountArgs {
            rev: None,
            no_fetch: false,
            repo: missing_repo,
            mountpoint: mp.clone(),
        };
        assert!(run_mount(&args).unwrap_err().contains("does not exist"));
        assert!(fs::read_dir(&mp).unwrap().next().is_none());

        let not_git = base.join("not-git");
        fs::create_dir(&not_git).unwrap();
        let args = MountArgs {
            rev: None,
            no_fetch: false,
            repo: not_git,
            mountpoint: mp.clone(),
        };
        assert!(run_mount(&args).is_err());
        assert!(fs::read_dir(&mp).unwrap().next().is_none());

        let fixture = gitmnt_git::fixture::Fixture::new();
        let args = MountArgs {
            rev: Some("no-such-revision".to_owned()),
            no_fetch: false,
            repo: fixture.repo_path().to_path_buf(),
            mountpoint: mp.clone(),
        };
        assert!(run_mount(&args).is_err());
        assert!(fs::read_dir(&mp).unwrap().next().is_none());

        fs::remove_dir_all(&base).ok();
    }
}
