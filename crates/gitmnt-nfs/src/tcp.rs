//! Loopback TCP transport for [`NfsServer`].
//!
//! Binds an ephemeral port on `127.0.0.1` only — this server is never exposed
//! on external network interfaces — and serves each accepted connection on
//! its own thread using ONC-RPC record marking ([`rpc::read_record`] /
//! [`rpc::write_record`]).
//!
//! Lifecycle: dropping [`TcpServer`] signals shutdown, closes every open
//! client socket (so connection threads blocked on `read` wake immediately
//! without a read timeout that could break mid-record framing), and joins
//! every spawned thread before returning. Sockets and threads of closed
//! connections are removed from the registry as they finish.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::nfs4::NfsServer;
use crate::rpc;

/// Maximum number of concurrently served client connections.
///
/// Connections above this limit are closed immediately after accept, so a
/// peer opening sockets without speaking NFS cannot exhaust threads.
pub const MAX_CONNECTIONS: usize = 64;

/// How long the accept loop sleeps after a `WouldBlock` on the listener.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Backoff after a non-fatal `accept` error (e.g. `EMFILE`) before retrying.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(10);

/// Handle to a running loopback TCP NFS server.
///
/// Dropping the handle stops the listener, closes all client sockets and
/// joins all threads. Threads blocked inside a `Vfs` call that never returns
/// could delay `Drop` (or [`TcpServer::shutdown`]); all calls in
/// `gitmnt-core` are finite.
pub struct TcpServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

/// State shared between the accept thread and connection threads.
struct Shared {
    next_socket_id: AtomicU64,
    active_connections: AtomicUsize,
    /// Sockets indexed by connection id: used solely to interrupt `read` on
    /// shutdown. Each connection thread removes its own entry on exit.
    sockets: Mutex<HashMap<u64, TcpStream>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            next_socket_id: AtomicU64::new(1),
            active_connections: AtomicUsize::new(0),
            sockets: Mutex::new(HashMap::new()),
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Drains the finished thread handles, keeping handles still running.
    fn reap_finished(&self) {
        let mut threads = lock_unpoisoned(&self.threads);
        let mut i = 0;
        while i < threads.len() {
            if threads[i].is_finished() {
                let handle = threads.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
    }
}

impl TcpServer {
    /// Binds an ephemeral TCP port on `127.0.0.1` and starts serving `server`.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if the listener cannot be bound or configured
    /// or if a thread cannot be spawned.
    pub fn bind_loopback(server: Arc<NfsServer>) -> io::Result<Self> {
        Self::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), 0, server)
    }

    /// Binds `addr:port` and serves `server`, rejecting non-loopback `addr`.
    ///
    /// `port` may be `0` to request an ephemeral port.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] with [`io::ErrorKind::PermissionDenied`] if
    /// `addr` is not a loopback address, or any socket bind error or thread
    /// spawn error.
    pub fn bind(addr: IpAddr, port: u16, server: Arc<NfsServer>) -> io::Result<Self> {
        if !addr.is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing to expose NFS outside loopback: {addr}"),
            ));
        }

        let listener = TcpListener::bind(SocketAddr::new(addr, port))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared::new());
        let accept_thread = {
            let shutdown = Arc::clone(&shutdown);
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("gitmnt-nfs-accept".into())
                .spawn(move || accept_loop(&listener, server, &shutdown, &shared))?
        };

        Ok(Self {
            local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
            shared,
        })
    }

    /// Returns the local socket address the listener is bound to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the TCP port the server listens on.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Stops the server and joins all its threads.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);

        // Closing peer sockets unblocks connection threads inside `read`.
        {
            let sockets = lock_unpoisoned(&self.shared.sockets);
            for socket in sockets.values() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }

        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }

        // Accept thread is gone, so `threads` will not grow anymore.
        let threads = {
            let mut guard = lock_unpoisoned(&self.shared.threads);
            std::mem::take(&mut *guard)
        };
        for handle in threads {
            let _ = handle.join();
        }

        lock_unpoisoned(&self.shared.sockets).clear();
    }
}

impl std::fmt::Debug for TcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpServer")
            .field("local_addr", &self.local_addr)
            .field("shutdown", &self.shutdown.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Drop for TcpServer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn accept_loop(
    listener: &TcpListener,
    server: Arc<NfsServer>,
    shutdown: &Arc<AtomicBool>,
    shared: &Arc<Shared>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                shared.reap_finished();
                if shared.active_connections.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                // On error `spawn_connection` has already undone all bookkeeping.
                let _ = spawn_connection(stream, Arc::clone(&server), Arc::clone(shutdown), shared);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::park_timeout(ACCEPT_POLL_INTERVAL);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
                ) =>
            {
                // A client aborted before `accept` dequeued it: routine, keep going.
                continue;
            }
            Err(_) => {
                // Transient resource errors such as EMFILE/ENFILE must not kill
                // the listener: back off briefly and retry until shutdown.
                thread::sleep(ACCEPT_ERROR_BACKOFF);
            }
        }
    }
}

fn spawn_connection(
    stream: TcpStream,
    server: Arc<NfsServer>,
    shutdown: Arc<AtomicBool>,
    shared: &Arc<Shared>,
) -> io::Result<()> {
    // A listener in non-blocking mode passes O_NONBLOCK on to accepted
    // sockets on macOS: explicitly make each connection socket blocking so
    // `read_record` waits for the next record instead of spinning on EAGAIN.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    let monitor = stream.try_clone()?;
    let id = shared.next_socket_id.fetch_add(1, Ordering::SeqCst);
    lock_unpoisoned(&shared.sockets).insert(id, monitor);
    shared.active_connections.fetch_add(1, Ordering::SeqCst);

    let thread_shared = Arc::clone(shared);
    let handle = match thread::Builder::new()
        .name("gitmnt-nfs-conn".into())
        .spawn(move || {
            let _guard = ConnectionGuard {
                id,
                shared: thread_shared,
            };
            serve_connection(stream, &server, &shutdown);
        }) {
        Ok(handle) => handle,
        Err(error) => {
            // The closure never ran, so its guard never existed: undo by hand.
            shared.active_connections.fetch_sub(1, Ordering::SeqCst);
            lock_unpoisoned(&shared.sockets).remove(&id);
            return Err(error);
        }
    };

    lock_unpoisoned(&shared.threads).push(handle);
    Ok(())
}

/// Cleans up a connection's registry slot on thread exit, even on unwind.
struct ConnectionGuard {
    id: u64,
    shared: Arc<Shared>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.shared.sockets).remove(&self.id);
        self.shared
            .active_connections
            .fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve_connection(mut stream: TcpStream, server: &NfsServer, shutdown: &AtomicBool) {
    while !shutdown.load(Ordering::SeqCst) {
        let message = match rpc::read_record(&mut stream) {
            Ok(Some(message)) => message,
            Ok(None) => break, // orderly EOF between records
            Err(_) => break,   // any read_record error: close per rpc contract
        };

        match server.handle_call(&message) {
            Ok(Some(reply)) => {
                if rpc::write_record(&mut stream, &reply).is_err() {
                    break;
                }
            }
            Ok(None) => {} // non-CALL messages are dropped without reply
            Err(_) => break,
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr as V4, Ipv6Addr as V6};

    #[test]
    fn non_loopback_addresses_are_refused() {
        // A minimal Vfs is not needed because the loopback check runs first.
        let vfs: Arc<dyn gitmnt_core::Vfs> = Arc::new(crate::tcp::tests::NullVfs);
        let server = Arc::new(NfsServer::with_epoch(vfs, 1));
        for ip in [IpAddr::V4(V4::UNSPECIFIED), IpAddr::V6(V6::UNSPECIFIED)] {
            let err = TcpServer::bind(ip, 0, Arc::clone(&server))
                .expect_err("non-loopback bind must be refused");
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    struct NullVfs;
    impl gitmnt_core::Vfs for NullVfs {
        fn root(&self) -> gitmnt_core::NodeId {
            gitmnt_core::ROOT
        }
        fn lookup(
            &self,
            _: gitmnt_core::NodeId,
            _: &str,
        ) -> Result<gitmnt_core::NodeId, gitmnt_core::Error> {
            Err(gitmnt_core::Error::NotFound)
        }
        fn getattr(&self, _: gitmnt_core::NodeId) -> Result<gitmnt_core::Attr, gitmnt_core::Error> {
            Err(gitmnt_core::Error::NotFound)
        }
        fn readdir(
            &self,
            _: gitmnt_core::NodeId,
            _: Option<&str>,
            _: usize,
        ) -> Result<Vec<gitmnt_core::DirEntry>, gitmnt_core::Error> {
            Err(gitmnt_core::Error::NotDir)
        }
        fn read(
            &self,
            _: gitmnt_core::NodeId,
            _: u64,
            _: &mut [u8],
        ) -> Result<usize, gitmnt_core::Error> {
            Err(gitmnt_core::Error::IsDir)
        }
        fn readlink(&self, _: gitmnt_core::NodeId) -> Result<String, gitmnt_core::Error> {
            Err(gitmnt_core::Error::NotSymlink)
        }
        fn statfs(&self) -> gitmnt_core::StatFs {
            unreachable!("not reached in bind refusal test")
        }
    }

    #[test]
    fn connection_guard_cleans_up_registry_slot() {
        // Verify the bookkeeping invariant directly: inserting then removing
        // via ConnectionGuard leaves counters and map unchanged.
        let shared = Shared::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (accepted, _) = listener.accept().unwrap();

        shared
            .sockets
            .lock()
            .unwrap()
            .insert(1, accepted.try_clone().unwrap());
        shared.active_connections.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::new(shared);
        {
            let _guard = ConnectionGuard {
                id: 1,
                shared: Arc::clone(&shared),
            };
            assert_eq!(shared.active_connections.load(Ordering::SeqCst), 1);
        }
        assert_eq!(shared.active_connections.load(Ordering::SeqCst), 0);
        assert!(shared.sockets.lock().unwrap().is_empty());
        drop(client);
    }
}
