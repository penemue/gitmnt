//! Bounded background fetch of remote-tracking branches into the local repository.
//!
//! Fetches only `+refs/heads/*:refs/remotes/<remote>/*` with tag fetching
//! disabled, so local branches and tags (and therefore everything under
//! `/heads` and `/tags`) are never rewritten on disk. After a successful fetch,
//! remote-tracking refs under `refs/remotes/<name>/` whose branches no longer
//! exist on the remote are pruned by default; symbolic refs such as `HEAD` are
//! kept. Pruning can be disabled with `remote.<name>.prune=false` (which takes
//! precedence over `fetch.prune`) or `fetch.prune=false` in git config.
//!
//! `budget` bounds `git://` passes (DNS lookup and TCP socket timeouts) and
//! limits HTTP(S) stalls, but cannot interrupt an external `ssh` process for
//! `ssh://` or scp-style remotes: an ssh pass may run past `budget`. Callers
//! needing a hard shutdown bound must abandon the pass rather than join it.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use gix::bstr::BStr;
use gix::refs::TargetRef;
use gix::refs::transaction::{PreviousValue, RefEdit};
use gix::remote::Direction;
use gix_transport::client::blocking_io::Transport as BlockingTransport;
use gix_transport::client::git::{ConnectMode, blocking_io::Connection as GitConnection};

use crate::Error;

/// Default fetch budget: enforced via socket/DNS timeouts and checks for
/// `git://`, via curl connect/stall limits for HTTP(S); not enforceable for `ssh`.
pub const DEFAULT_FETCH_BUDGET: Duration = Duration::from_secs(10);
/// Connect timeout for HTTP(S) connections (the default in git/curl is minutes).
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// Stall timeout for HTTP(S) transfers: abort when slower than 1 B/s for 8 s.
const HTTP_LOW_SPEED_TIME_SECS: u64 = 8;
/// Minimum curl timeout floor: libcurl treats 0 ms as "no timeout" (infinite).
const MIN_HTTP_TIMEOUT: Duration = Duration::from_millis(1);

/// Returns the name of the fetch remote selected for `repo_path` using the
/// same rule as [`fetch_remote_branches`]: `origin` when configured, otherwise
/// the default/only fetch remote.
///
/// # Errors
///
/// Returns [`Error::NotFound`] when no fetch remote is configured and
/// [`Error::Backend`] when the repository cannot be opened.
pub fn default_fetch_remote_name(repo_path: &Path) -> Result<String, Error> {
    let repo = gix::open(repo_path).map_err(backend)?;
    fetch_remote_name(&repo, None)
}

fn fetch_remote_name(repo: &gix::Repository, remote_hint: Option<&str>) -> Result<String, Error> {
    match remote_hint {
        Some(name) => Ok(name.to_owned()),
        None if repo.try_find_remote(BStr::new("origin")).is_some() => Ok("origin".to_owned()),
        None => repo
            .find_fetch_remote(None)
            .or(Err(Error::NotFound))?
            .name()
            .map(|n| n.as_bstr().to_string())
            .ok_or(Error::NotFound),
    }
}

/// Fetches remote branches of one configured remote into `refs/remotes/<name>/*`
/// subject to `budget` and returns the name of the remote used.
///
/// The remote is chosen as follows: `remote_hint` when given, otherwise
/// `origin` when it exists, otherwise the default/only fetch remote. The fetch
/// uses a single refspec `+refs/heads/*:refs/remotes/<name>/*` and `Tags::None`,
/// so local heads and tags are never written. After a successful fetch,
/// tracking refs for branches deleted on the remote are pruned unless git
/// config explicitly disables it (`remote.<name>.prune=false`, overriding
/// `fetch.prune`, or `fetch.prune=false`); by default pruning is enabled so
/// `refs/remotes/<name>/*` tracks remote deletions. Errors (unreachable server,
/// TLS failure, budget exceeded) are returned to the caller, which keeps
/// serving its existing snapshot.
///
/// Budget enforcement is transport-dependent: for `git://` DNS resolution and
/// TCP connect/read/write timeouts are bounded by the remaining budget plus
/// `should_interrupt`; for HTTP(S) curl connect/stall limits and
/// `should_interrupt` checks at phase boundaries apply (a transfer actively
/// trickling above 1 B/s is caught at phase boundaries, not by the curl stall
/// timer). For `ssh://` and scp-style SSH URLs `gix` spawns an external `ssh`
/// process whose blocking I/O this budget cannot interrupt, so an ssh pass may
/// return later than `budget`. A caller that needs a hard shutdown bound must
/// abandon a running pass without joining its thread.
///
/// # Errors
///
/// Returns [`Error::NotFound`] when no named remote can be found and
/// [`Error::Backend`] when connecting, negotiating or receiving the pack fails
/// or the budget is exceeded (checked at phase boundaries and on `git://` I/O).
pub fn fetch_remote_branches(
    repo_path: &Path,
    remote_hint: Option<&str>,
    budget: Duration,
) -> Result<String, Error> {
    let mut repo = gix::open(repo_path).map_err(backend)?;
    // Ref updates write reflogs and need a committer identity; git config may
    // omit user.name/user.email (bare clones on servers, fresh CI runners).
    repo.committer_or_set_generic_fallback().map_err(backend)?;
    let name = fetch_remote_name(&repo, remote_hint)?;

    let configured = repo
        .try_find_remote(BStr::new(name.as_str()))
        .ok_or(Error::NotFound)?
        .map_err(backend)?;
    let url = configured
        .url(Direction::Fetch)
        .ok_or_else(|| Error::Backend("remote has no fetch URL".to_owned()))?
        .clone();

    let spec_text = format!("+refs/heads/*:refs/remotes/{name}/*");
    let remote = repo
        .remote_at(url)
        .map_err(backend)?
        .with_fetch_tags(gix::remote::fetch::Tags::None)
        .with_refspecs([spec_text.as_str()], Direction::Fetch)
        .map_err(backend)?;

    let deadline = Instant::now() + budget;
    let should_interrupt = Arc::new(AtomicBool::new(false));
    let watchdog_flag = Arc::clone(&should_interrupt);
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if matches!(
            done_rx.recv_timeout(budget),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            watchdog_flag.store(true, Ordering::SeqCst);
        }
    });

    let result = run_fetch(&repo, &remote, &should_interrupt, deadline, budget, &name);

    drop(done_tx);
    let _ = watchdog.join();
    result.map(|()| name)
}

fn run_fetch(
    repo: &gix::Repository,
    remote: &gix::Remote<'_>,
    should_interrupt: &Arc<AtomicBool>,
    deadline: Instant,
    budget: Duration,
    remote_name: &str,
) -> Result<(), Error> {
    let (url, version) = remote
        .sanitized_url_and_version(Direction::Fetch)
        .map_err(backend)?;
    let http_options = http_options_with_timeouts(repo, &url, remote_name, budget)?;
    if url.scheme == gix::url::Scheme::Git {
        let git_conn = git_connection_within_budget(&url, version, deadline, should_interrupt)?;
        let con = remote
            .to_connection_with_transport(git_conn)
            .with_transport_options(Box::new(http_options));
        run_prepare_and_receive(repo, con, should_interrupt, deadline, remote_name)
    } else {
        ensure_within_budget(deadline, should_interrupt)?;
        let con = remote
            .connect(Direction::Fetch)
            .map_err(backend)?
            .with_transport_options(Box::new(http_options));
        run_prepare_and_receive(repo, con, should_interrupt, deadline, remote_name)
    }
}

/// Builds HTTP transport options on top of the git configuration (`http.*`,
/// `gitoxide.http.*`, `remote.<name>.*` proxy), overriding only the fetch
/// timeout and stall limits so configured proxies, CA bundles, TLS settings
/// and extra headers are preserved. Falls back to `http::Options::default()`
/// when the repository provides no HTTP options for `url`, and errors if the
/// transport options type does not match `HttpOptions`.
fn http_options_with_timeouts(
    repo: &gix::Repository,
    url: &gix::url::Url,
    remote_name: &str,
    budget: Duration,
) -> Result<gix_transport::client::blocking_io::http::Options, Error> {
    let url_bytes = url.to_bstring();
    let raw = repo
        .transport_options(
            BStr::new(&url_bytes),
            Some(BStr::new(remote_name.as_bytes())),
        )
        .map_err(backend)?;
    let mut options = unwrap_http_options(raw)?;
    options.connect_timeout = Some(HTTP_CONNECT_TIMEOUT.min(budget).max(MIN_HTTP_TIMEOUT));
    options.low_speed_limit_bytes_per_second = 1;
    // Sub-second budgets keep a 1 s floor because curl's low_speed_time is whole seconds.
    options.low_speed_time_seconds = HTTP_LOW_SPEED_TIME_SECS.min(budget.as_secs()).max(1);
    Ok(options)
}

fn unwrap_http_options(
    raw: Option<Box<dyn std::any::Any>>,
) -> Result<gix_transport::client::blocking_io::http::Options, Error> {
    use gix_transport::client::blocking_io::http::Options as HttpOptions;

    match raw {
        None => Ok(HttpOptions::default()),
        Some(boxed) => boxed.downcast::<HttpOptions>().map(|b| *b).map_err(|_| {
            Error::Backend(
                "gix HTTP transport options type mismatch (gix-transport version mismatch?); \
                 refusing to fetch without configured http.* options"
                    .to_owned(),
            )
        }),
    }
}

fn run_prepare_and_receive<T: BlockingTransport>(
    repo: &gix::Repository,
    con: gix::remote::Connection<'_, 'static, '_, T>,
    should_interrupt: &Arc<AtomicBool>,
    deadline: Instant,
    remote_name: &str,
) -> Result<(), Error> {
    ensure_within_budget(deadline, should_interrupt)?;
    let prepare = con
        .prepare_fetch(
            gix::progress::Discard,
            gix::remote::ref_map::Options::default(),
        )
        .map_err(backend)?;
    ensure_within_budget(deadline, should_interrupt)?;
    let outcome = prepare
        .receive(gix::progress::Discard, should_interrupt.as_ref())
        .map_err(backend)?;
    // Never prune or report success when the budget expired during the pass.
    ensure_within_budget(deadline, should_interrupt)?;
    if prune_enabled(repo, remote_name)? {
        prune_deleted_tracking_refs(repo, remote_name, &outcome.ref_map.mappings)?;
    }
    Ok(())
}

/// Whether tracking refs for deleted remote branches are pruned after a
/// successful fetch. Pruning is enabled by default (so gitmnt's `/remotes`
/// reflects remote deletions), but an explicit `remote.<name>.prune` (if set,
/// it overrides `fetch.prune`) or `fetch.prune` set to `false` turns it off.
fn prune_enabled(repo: &gix::Repository, remote_name: &str) -> Result<bool, Error> {
    let snapshot = repo.config_snapshot();
    let remote_key = format!("remote.{remote_name}.prune");
    if let Some(per_remote) = snapshot.try_boolean(remote_key.as_str()).map_err(backend)? {
        return Ok(per_remote);
    }
    Ok(snapshot
        .try_boolean("fetch.prune")
        .map_err(backend)?
        .unwrap_or(true))
}

fn ensure_within_budget(deadline: Instant, should_interrupt: &AtomicBool) -> Result<(), Error> {
    if should_interrupt.load(Ordering::SeqCst) || Instant::now() >= deadline {
        return Err(Error::Backend("fetch exceeded time budget".to_owned()));
    }
    Ok(())
}

fn recv_within<T>(rx: &mpsc::Receiver<T>, timeout: Duration) -> Result<T, Error> {
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Backend(
            "DNS resolution timed out within fetch budget".to_owned(),
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(Error::Backend("DNS resolution failed".to_owned()))
        }
    }
}

/// Resolves `host:port` on a helper thread bounded by `timeout`. The helper is
/// detached and owns its `host` string: if the OS resolver hangs, the thread
/// finishes whenever the OS call returns and never touches caller state.
fn resolve_within_budget(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, Error> {
    let host = host.to_owned();
    let (tx, rx) = mpsc::channel::<io::Result<Vec<SocketAddr>>>();
    thread::Builder::new()
        .name("gitmnt-dns-resolve".to_owned())
        .spawn(move || {
            let result = (host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect());
            let _ = tx.send(result);
        })
        .map_err(backend)?;
    recv_within(&rx, timeout)?.map_err(backend)
}

fn git_connection_within_budget(
    url: &gix::url::Url,
    version: gix_transport::Protocol,
    deadline: Instant,
    should_interrupt: &Arc<AtomicBool>,
) -> Result<GitConnection<BudgetTcpStream, BudgetTcpStream>, Error> {
    let host = url
        .host_unbracketed()
        .ok_or_else(|| Error::Backend("git URL has no host".to_owned()))?;
    let port = url.port.unwrap_or(9418);
    ensure_within_budget(deadline, should_interrupt)?;
    let addrs = resolve_within_budget(
        host,
        port,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    if addrs.is_empty() {
        return Err(Error::Backend(format!(
            "could not resolve git server {host}:{port}"
        )));
    }

    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        ensure_within_budget(deadline, should_interrupt)?;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(1));
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(err) => last_err = Some(err),
        }
    }
    let tcp = connected.ok_or_else(|| {
        backend(
            last_err
                .unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "TCP connect failed")),
        )
    })?;
    let write_tcp = tcp.try_clone().map_err(backend)?;

    let vhost = url.host().unwrap_or(host).to_owned();
    let read_stream = BudgetTcpStream {
        stream: tcp,
        deadline,
        should_interrupt: Arc::clone(should_interrupt),
    };
    let write_stream = BudgetTcpStream {
        stream: write_tcp,
        deadline,
        should_interrupt: Arc::clone(should_interrupt),
    };
    Ok(GitConnection::new(
        read_stream,
        write_stream,
        version,
        url.path.clone(),
        Some((vhost, Some(port))),
        ConnectMode::Daemon,
        false,
    ))
}

/// `TcpStream` wrapper that enforces a hard wall-clock fetch deadline on every
/// read, write and flush. Setting the OS socket timeout to the *remaining*
/// budget on each operation makes a silent or slowly trickling `git://` server
/// unblock promptly instead of hanging handshake, ls-refs or pack transfer.
struct BudgetTcpStream {
    stream: TcpStream,
    deadline: Instant,
    should_interrupt: Arc<AtomicBool>,
}

impl BudgetTcpStream {
    fn timeout_arg(&self) -> io::Result<Duration> {
        if self.should_interrupt.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fetch interrupted after budget",
            ));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fetch budget deadline reached",
            ));
        }
        Ok(remaining.max(Duration::from_millis(1)))
    }

    fn map_timeout(err: io::Error) -> io::Error {
        if matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("git transport I/O timed out within budget: {err}"),
            )
        } else {
            err
        }
    }
}

impl Read for BudgetTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = self.timeout_arg()?;
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(Self::map_timeout)?;
        self.stream.read(buf).map_err(Self::map_timeout)
    }
}

impl Write for BudgetTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let timeout = self.timeout_arg()?;
        self.stream
            .set_write_timeout(Some(timeout))
            .map_err(Self::map_timeout)?;
        self.stream.write(buf).map_err(Self::map_timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        let timeout = self.timeout_arg()?;
        self.stream
            .set_write_timeout(Some(timeout))
            .map_err(Self::map_timeout)?;
        self.stream.flush().map_err(Self::map_timeout)
    }
}

/// Deletes direct `refs/remotes/<remote_name>/*` refs that are not destinations
/// of the successful fetch's ref mapping (`Change::Delete` via one transaction).
/// Symbolic refs (such as `refs/remotes/<remote_name>/HEAD`) and refs outside
/// this remote's tracking namespace are left untouched.
fn prune_deleted_tracking_refs(
    repo: &gix::Repository,
    remote_name: &str,
    mappings: &[gix::protocol::fetch::refmap::Mapping],
) -> Result<(), Error> {
    let prefix = format!("refs/remotes/{remote_name}/");
    let keep: HashSet<Vec<u8>> = mappings
        .iter()
        .filter_map(|mapping| {
            mapping
                .local
                .as_ref()
                .map(|local| local.iter().copied().collect())
        })
        .collect();

    let platform = repo.references().map_err(backend)?;
    let mut edits = Vec::new();
    for reference in platform.all().map_err(backend)? {
        let Ok(reference) = reference else {
            continue;
        };
        let ref_name: &[u8] = reference.name().as_bstr().as_ref();
        if !ref_name.starts_with(prefix.as_bytes()) {
            continue;
        }
        if !matches!(reference.target(), TargetRef::Object(_)) {
            continue;
        }
        if !keep.contains(ref_name) {
            edits.push(RefEdit::delete(
                reference.name().to_owned(),
                PreviousValue::Any,
            ));
        }
    }

    if edits.is_empty() {
        return Ok(());
    }
    repo.edit_references(edits).map_err(backend)?;
    Ok(())
}

fn backend(err: impl std::fmt::Display) -> Error {
    Error::Backend(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{Fixture, git_command};

    #[test]
    fn http_options_preserve_git_config_and_cap_timeouts() {
        let fx = Fixture::new();
        let repo_path = fx.repo_path();
        for (key, value) in [
            ("http.proxy", "http://proxy.example:3128"),
            ("http.sslVerify", "false"),
            ("http.extraHeader", "X-Test-Header: keep-me"),
            ("gitoxide.http.connectTimeout", "30"),
        ] {
            let out = git_command(repo_path)
                .args(["config", key, value])
                .output()
                .expect("git config");
            assert!(out.status.success(), "set {key}: {:?}", out.stderr);
        }
        let repo = gix::open(repo_path).unwrap();
        let url = gix::url::parse("https://example.com/org/repo.git").unwrap();

        let opts =
            http_options_with_timeouts(&repo, &url, "origin", Duration::from_secs(10)).unwrap();
        assert_eq!(opts.proxy.as_deref(), Some("http://proxy.example:3128"));
        assert!(!opts.ssl_verify);
        assert!(
            opts.extra_headers
                .iter()
                .any(|h| h.contains("X-Test-Header: keep-me"))
        );
        assert_eq!(opts.connect_timeout, Some(HTTP_CONNECT_TIMEOUT));
        assert_eq!(opts.low_speed_limit_bytes_per_second, 1);
        assert_eq!(opts.low_speed_time_seconds, HTTP_LOW_SPEED_TIME_SECS);

        let short =
            http_options_with_timeouts(&repo, &url, "origin", Duration::from_millis(700)).unwrap();
        assert_eq!(short.connect_timeout, Some(Duration::from_millis(700)));
        assert_eq!(short.low_speed_time_seconds, 1);
        assert_eq!(short.proxy, opts.proxy);

        let zero = http_options_with_timeouts(&repo, &url, "origin", Duration::ZERO).unwrap();
        assert_eq!(zero.connect_timeout, Some(MIN_HTTP_TIMEOUT));
        assert_ne!(zero.connect_timeout, Some(Duration::ZERO));
        assert!(zero.low_speed_time_seconds >= 1);

        let git_url = gix::url::parse("git://127.0.0.1/repo.git").unwrap();
        let fallback =
            http_options_with_timeouts(&repo, &git_url, "origin", Duration::from_secs(10)).unwrap();
        assert_eq!(fallback.connect_timeout, Some(HTTP_CONNECT_TIMEOUT));
        assert_eq!(fallback.low_speed_time_seconds, HTTP_LOW_SPEED_TIME_SECS);
    }

    #[test]
    fn unwrap_http_options_handles_missing_matching_and_mismatched_types() {
        use gix_transport::client::blocking_io::http::Options as HttpOptions;

        let default_opts = unwrap_http_options(None).unwrap();
        assert_eq!(
            default_opts.connect_timeout,
            HttpOptions::default().connect_timeout
        );

        let matching = HttpOptions {
            ssl_verify: false,
            ..HttpOptions::default()
        };
        let unwrapped = unwrap_http_options(Some(Box::new(matching))).unwrap();
        assert!(!unwrapped.ssl_verify);

        let err = match unwrap_http_options(Some(Box::new("not HttpOptions"))) {
            Ok(_) => panic!("mismatched options type must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, Error::Backend(_)), "got {err:?}");
    }

    #[test]
    fn recv_within_returns_ready_value_and_times_out_on_empty_channel() {
        let (tx, rx) = mpsc::channel();
        tx.send(7usize).unwrap();
        assert_eq!(recv_within(&rx, Duration::from_millis(30)).unwrap(), 7);

        let (tx, rx) = mpsc::channel::<usize>();
        let started = Instant::now();
        let err = recv_within(&rx, Duration::from_millis(30)).unwrap_err();
        let elapsed = started.elapsed();
        drop(tx);
        assert!(matches!(err, Error::Backend(_)), "got {err:?}");
        assert!(elapsed < Duration::from_secs(2), "wait took {elapsed:?}");
    }

    #[test]
    fn expired_or_interrupted_budget_fails_without_io() {
        let flag = AtomicBool::new(false);
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        assert!(matches!(
            ensure_within_budget(past, &flag),
            Err(Error::Backend(_))
        ));
        assert!(matches!(
            ensure_within_budget(Instant::now(), &flag),
            Err(Error::Backend(_))
        ));
        let flag_set = AtomicBool::new(true);
        assert!(matches!(
            ensure_within_budget(Instant::now() + Duration::from_secs(60), &flag_set),
            Err(Error::Backend(_))
        ));
    }

    #[test]
    fn resolve_within_budget_resolves_localhost() {
        let addrs = resolve_within_budget("localhost", 9418, Duration::from_secs(5)).unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|a| a.port() == 9418));
    }
}
