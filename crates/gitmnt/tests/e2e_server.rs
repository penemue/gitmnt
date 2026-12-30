//! End-to-end NFSv4.1 client against a real TCP server backed by a git fixture.

mod common;

use std::sync::Arc;

use common::Client;
use gitmnt_core::Snapshot;
use gitmnt_git::fixture::Fixture;
use gitmnt_nfs::nfs4::NfsServer;
use gitmnt_nfs::tcp::TcpServer;

#[test]
fn tcp_nfs_serves_refs_files_and_links_from_git() {
    let fx = Fixture::new();
    let snap = Snapshot::open(fx.repo_path()).unwrap();
    let server = Arc::new(NfsServer::new(Arc::new(snap)));
    let tcp = TcpServer::bind_loopback(server).unwrap();
    let mut c = Client::connect(tcp.local_addr());
    common::run_checks(&mut c, &fx);
    drop(tcp);
}
