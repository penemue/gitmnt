//! Integration tests for the loopback TCP transport against a real `NfsServer`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gitmnt_core::{
    Attr, DirEntry, Error as VfsError, NAME_MAX, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs,
};
use gitmnt_nfs::nfs4::{NFS4_OK, NfsServer, OP_GETFH, OP_PUTFH, OP_PUTROOTFH, OP_READ};
use gitmnt_nfs::rpc::{self, OpaqueAuth};
use gitmnt_nfs::tcp::{MAX_CONNECTIONS, TcpServer};
use gitmnt_nfs::xdr::{Decoder, Encoder};

const CONTENT: &[u8] = b"hello from gitmnt\n";
const MODE_FILE: u32 = 0o100644;
const MODE_DIR: u32 = 0o040755;

/// Reply header size for `accepted_success` with an `AUTH_NONE` verifier:
/// xid, msg_type, reply_stat, verifier flavor, verifier length, accept_stat.
const ACCEPTED_REPLY_HEADER_BYTES: usize = 24;

struct TestVfs;

fn file_attr() -> Attr {
    Attr {
        kind: NodeKind::File,
        size: CONTENT.len() as u64,
        mode: MODE_FILE,
        nlink: 1,
        uid: 501,
        gid: 20,
        mtime: Timestamp {
            secs: 1_700_000_000,
            nanos: 0,
        },
        change: 42,
    }
}

fn dir_attr() -> Attr {
    Attr {
        kind: NodeKind::Dir,
        size: 0,
        mode: MODE_DIR,
        nlink: 2,
        uid: 501,
        gid: 20,
        mtime: Timestamp {
            secs: 1_700_000_000,
            nanos: 0,
        },
        change: 7,
    }
}

impl Vfs for TestVfs {
    fn root(&self) -> NodeId {
        ROOT
    }
    fn parent(&self, node: NodeId) -> Result<NodeId, VfsError> {
        match node {
            1 => Ok(ROOT),
            ROOT => Err(VfsError::NotFound),
            _ => Err(VfsError::Stale),
        }
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, VfsError> {
        if dir != ROOT {
            return Err(VfsError::NotDir);
        }
        if name == "hello.txt" {
            Ok(1)
        } else {
            Err(VfsError::NotFound)
        }
    }
    fn getattr(&self, node: NodeId) -> Result<Attr, VfsError> {
        match node {
            ROOT => Ok(dir_attr()),
            1 => Ok(file_attr()),
            _ => Err(VfsError::Stale),
        }
    }
    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, VfsError> {
        if dir != ROOT {
            return Err(VfsError::NotDir);
        }
        if after.is_some_and(|a| a >= "hello.txt") || limit == 0 {
            return Ok(Vec::new());
        }
        Ok(vec![DirEntry {
            name: "hello.txt".to_string(),
            id: 1,
            attr: file_attr(),
        }])
    }
    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
        if node != 1 {
            return Err(VfsError::IsDir);
        }
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(CONTENT.len());
        let n = (CONTENT.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&CONTENT[start..start + n]);
        Ok(n)
    }
    fn readlink(&self, _: NodeId) -> Result<String, VfsError> {
        Err(VfsError::NotSymlink)
    }
    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: 4096,
            total_bytes: 1 << 30,
            free_bytes: 1 << 30,
            total_files: 2,
            free_files: 100,
            name_max: NAME_MAX as u32,
            fsid: 99,
        }
    }
}

fn start_server() -> TcpServer {
    let server = Arc::new(NfsServer::with_epoch(Arc::new(TestVfs), 0x1234_5678));
    TcpServer::bind_loopback(server).expect("bind loopback")
}

fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(addr).expect("connect to loopback server");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("set write timeout");
    stream
}

fn rpc_call(xid: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u32(xid);
    enc.u32(rpc::MSG_CALL);
    enc.u32(rpc::RPC_VERSION);
    enc.u32(rpc::PROG_NFS);
    enc.u32(rpc::NFS_V4);
    enc.u32(procedure);
    OpaqueAuth::auth_sys(501, 20, &[20], "testhost").encode(&mut enc);
    OpaqueAuth::none().encode(&mut enc);
    enc.raw(args);
    enc.into_bytes()
}

fn compound_args(op_count: u32, body: impl FnOnce(&mut Encoder)) -> Vec<u8> {
    let mut inner = Encoder::new();
    body(&mut inner);
    let mut args = Encoder::new();
    args.string("tcp-test");
    args.u32(1);
    args.array_len(op_count as usize);
    args.raw(inner.as_bytes());
    args.into_bytes()
}

fn compound_frame(xid: u32, op_count: u32, body: impl FnOnce(&mut Encoder)) -> Vec<u8> {
    let record = rpc_call(xid, rpc::PROC_COMPOUND, &compound_args(op_count, body));
    let mut framed = Vec::new();
    rpc::write_record(&mut framed, &record).expect("frame call");
    framed
}

fn read_reply_body(stream: &mut TcpStream, expected_xid: u32) -> Vec<u8> {
    let record = rpc::read_record(stream)
        .expect("read reply record")
        .expect("non-empty record");
    assert!(record.len() >= ACCEPTED_REPLY_HEADER_BYTES);
    let mut dec = Decoder::new(&record[..ACCEPTED_REPLY_HEADER_BYTES]);
    assert_eq!(dec.u32().expect("xid"), expected_xid);
    assert_eq!(dec.u32().expect("msg_type"), rpc::MSG_REPLY);
    assert_eq!(dec.u32().expect("reply_stat"), rpc::MSG_ACCEPTED);
    assert_eq!(dec.u32().expect("verf flavor"), rpc::AUTH_NONE);
    assert_eq!(dec.u32().expect("verf length"), 0);
    assert_eq!(dec.u32().expect("accept_stat"), rpc::ACCEPT_SUCCESS);
    record[ACCEPTED_REPLY_HEADER_BYTES..].to_vec()
}

#[test]
fn binds_only_loopback_on_ephemeral_port() {
    let server = start_server();
    assert!(server.local_addr().ip().is_loopback());
    assert_eq!(server.local_addr().port(), server.port());
    assert!(
        server.port() >= 1024,
        "ephemeral port must not be privileged"
    );
}

#[test]
fn rpc_null_over_tcp_returns_success() {
    let server = start_server();
    let mut stream = connect(server.local_addr());

    let record = rpc_call(0xdead_beef, 0, &[]);
    let mut framed = Vec::new();
    rpc::write_record(&mut framed, &record).expect("frame");

    stream.write_all(&framed).expect("write");

    let reply = rpc::read_record(&mut stream)
        .expect("read record")
        .expect("reply");
    assert_eq!(reply.len(), ACCEPTED_REPLY_HEADER_BYTES);
    assert_eq!(&reply[..4], &0xdead_beefu32.to_be_bytes());
}

#[test]
fn compound_putroot_getfh_over_tcp() {
    let server = start_server();
    let mut stream = connect(server.local_addr());
    let framed = compound_frame(7, 2, |enc| {
        enc.u32(OP_PUTROOTFH);
        enc.u32(OP_GETFH);
    });
    stream.write_all(&framed).expect("write");

    let body = read_reply_body(&mut stream, 7);
    let mut dec = Decoder::new(&body);
    assert_eq!(dec.u32().expect("status"), NFS4_OK);
    assert_eq!(dec.bytes().expect("tag").to_vec(), b"tcp-test");
    assert_eq!(dec.u32().expect("resarray count"), 2);
    assert_eq!(dec.u32().expect("op0"), OP_PUTROOTFH);
    assert_eq!(dec.u32().expect("status0"), NFS4_OK);
    assert_eq!(dec.u32().expect("op1"), OP_GETFH);
    assert_eq!(dec.u32().expect("status1"), NFS4_OK);
    let fh = dec.bytes().expect("fh bytes");
    assert_eq!(fh.len(), 16);
}

#[test]
fn file_read_works_via_nfs_over_tcp() {
    let server = start_server();
    let mut stream = connect(server.local_addr());

    let mut fh = Vec::new();
    fh.extend_from_slice(&0x1234_5678u32.to_be_bytes());
    fh.extend_from_slice(&1u64.to_be_bytes());
    fh.extend_from_slice(&0u32.to_be_bytes());

    let framed = compound_frame(12, 2, |enc| {
        enc.u32(OP_PUTFH);
        enc.bytes(&fh);
        enc.u32(OP_READ);
        enc.raw(&[0u8; 16]); // stateid4: seqid4 (4) + other[12]
        enc.u64(0); // offset
        enc.u32(CONTENT.len() as u32 + 10); // count
    });
    stream.write_all(&framed).expect("write");

    let body = read_reply_body(&mut stream, 12);
    let mut dec = Decoder::new(&body);
    assert_eq!(dec.u32().expect("status"), NFS4_OK);
    assert_eq!(dec.bytes().expect("tag").to_vec(), b"tcp-test");
    assert_eq!(dec.u32().expect("resarray count"), 2);
    assert_eq!(dec.u32().expect("op0"), OP_PUTFH);
    assert_eq!(dec.u32().expect("status0"), NFS4_OK);
    assert_eq!(dec.u32().expect("op1"), OP_READ);
    assert_eq!(dec.u32().expect("status1"), NFS4_OK);
    assert!(dec.bool().expect("eof"), "eof must be true for short read");
    assert_eq!(dec.bytes().expect("data"), CONTENT);
}

#[test]
fn multifragment_and_pipelined_requests_are_handled() {
    let server = start_server();
    let mut stream = connect(server.local_addr());

    // Build two requests; send request 1 split into 3 fragments, request 2 in one.
    let msg1 = rpc_call(101, 0, &[]);
    let msg2 = rpc_call(102, 0, &[]);

    let mut wire = Vec::new();
    let a = msg1.len() / 3;
    wire.extend_from_slice(&((a as u32) & 0x7fff_ffff).to_be_bytes());
    wire.extend_from_slice(&msg1[..a]);
    let b = msg1.len() - 2 * a;
    wire.extend_from_slice(&((b as u32) & 0x7fff_ffff).to_be_bytes());
    wire.extend_from_slice(&msg1[a..2 * a]);
    let c = msg1.len() - a - b;
    wire.extend_from_slice(&(0x8000_0000u32 | c as u32).to_be_bytes());
    wire.extend_from_slice(&msg1[2 * a..]);

    rpc::write_record(&mut wire, &msg2).expect("second record");
    stream.write_all(&wire).expect("write both");

    for xid in [101u32, 102u32] {
        let reply = rpc::read_record(&mut stream)
            .expect("read reply")
            .expect("record");
        assert_eq!(&reply[..4], &xid.to_be_bytes());
    }
}

#[test]
fn many_concurrent_clients_get_matching_xids() {
    let server = start_server();
    let addr = server.local_addr();

    let handles: Vec<_> = (0..8u32)
        .map(|t| {
            thread::spawn(move || {
                let mut stream = connect(addr);
                for i in 0..30u32 {
                    let xid = (t + 1) * 1_000_000 + i;
                    let req = compound_frame(xid, 2, |enc| {
                        enc.u32(OP_PUTROOTFH);
                        enc.u32(OP_GETFH);
                    });
                    stream.write_all(&req).expect("write");
                    let _ = read_reply_body(&mut stream, xid);
                }
            })
        })
        .collect();

    for h in handles {
        h.join().expect("client thread did not panic");
    }
}

#[test]
fn non_call_message_is_dropped_and_connection_survives() {
    let server = start_server();
    let mut stream = connect(server.local_addr());

    // Message type = REPLY (1) on a client connection.
    let mut mtype = Encoder::new();
    mtype.u32(77); // xid
    mtype.u32(rpc::MSG_REPLY);
    mtype.u32(rpc::MSG_ACCEPTED);
    mtype.u32(rpc::AUTH_NONE);
    mtype.u32(0);
    mtype.u32(rpc::ACCEPT_SUCCESS);
    rpc::write_record(&mut stream, &mtype.into_bytes()).expect("write");

    // Then send a normal NULL call with the same stream; must still work.
    let record = rpc_call(88, 0, &[]);
    rpc::write_record(&mut stream, &record).expect("write null");

    // Should only get one reply, with xid 88.
    let reply = rpc::read_record(&mut stream)
        .expect("read reply")
        .expect("record");
    assert_eq!(&reply[..4], &88u32.to_be_bytes());
}

#[test]
fn drop_closes_idle_client_connections_and_returns_promptly() {
    let server = start_server();
    let addr = server.local_addr();
    let mut client = connect(addr);
    // Prove the connection is accepted and inside the serve loop.
    rpc::write_record(&mut client, &rpc_call(1, 0, &[])).expect("write null");
    assert_eq!(
        rpc::read_record(&mut client)
            .expect("read")
            .expect("record")[..4],
        1u32.to_be_bytes()
    );

    let start = Instant::now();
    drop(server);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "Drop must not block on idle clients"
    );

    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut buf = [0u8; 16];
    // Connection was closed: read returns 0 (EOF) or an error, not data.
    match client.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!("unexpected {n} bytes after server drop"),
        Err(e) => assert!(matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
        )),
    }
}

#[test]
fn oversized_record_closes_only_offending_connection() {
    let server = start_server();
    let addr = server.local_addr();

    let mut bad = connect(addr);
    // Fragment header claiming MAX_RECORD_SIZE + 1 without sending body.
    let bad_header = (0x8000_0000u32 | (rpc::MAX_RECORD_SIZE as u32 + 1)).to_be_bytes();
    bad.write_all(&bad_header).expect("write header");
    bad.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut buf = [0u8; 8];
    match bad.read(&mut buf) {
        Ok(0) => {}
        Ok(_) => panic!("server should close connection on oversized record"),
        Err(e) => assert!(matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof
        )),
    }

    // Another client still gets served normally.
    let mut good = connect(addr);
    rpc::write_record(&mut good, &rpc_call(5, 0, &[])).expect("write");
    let reply = rpc::read_record(&mut good).expect("read").expect("record");
    assert_eq!(&reply[..4], &5u32.to_be_bytes());
}

#[test]
fn connection_limit_does_not_break_serving_clients() {
    let server = start_server();
    let addr = server.local_addr();

    // Open MAX_CONNECTIONS + 4 sockets; probe each with a short-timeout NULL
    // call to learn which ones were accepted (limit excess closed at once).
    let mut accepted = Vec::new();
    for _ in 0..(MAX_CONNECTIONS + 4) {
        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_millis(250)))
            .expect("timeout");
        rpc::write_record(&mut s, &rpc_call(9, 0, &[])).expect("write");
        if matches!(rpc::read_record(&mut s), Ok(Some(_))) {
            s.set_read_timeout(Some(Duration::from_secs(3)))
                .expect("timeout");
            accepted.push(s);
        }
    }
    assert!(
        !accepted.is_empty(),
        "at least some connections must be accepted"
    );
    assert!(accepted.len() <= MAX_CONNECTIONS);

    // Keep half open, close the other half (truncating drops them), then poll
    // with fresh RPC calls until a connection slot frees.
    accepted.truncate(accepted.len() / 2);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut fresh = connect(addr);
        rpc::write_record(&mut fresh, &rpc_call(4242, 0, &[])).expect("write");
        if let Ok(Some(reply)) = rpc::read_record(&mut fresh)
            && reply[..4] == 4242u32.to_be_bytes()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "server never freed a connection slot"
        );
        thread::sleep(Duration::from_millis(10));
    }
    drop(accepted);
}

#[test]
fn rapid_connect_reset_clients_do_not_stop_listener() {
    let server = start_server();
    let addr = server.local_addr();

    // Open and immediately drop many connections (backlog churn, RSTs on drop).
    let mut sockets = Vec::new();
    for _ in 0..100 {
        sockets.push(TcpStream::connect(addr).expect("connect"));
    }
    drop(sockets);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut stream = connect(addr);
        rpc::write_record(&mut stream, &rpc_call(777, 0, &[])).expect("write");
        if let Ok(Some(reply)) = rpc::read_record(&mut stream) {
            assert_eq!(&reply[..4], &777u32.to_be_bytes());
            break;
        }
        assert!(Instant::now() < deadline, "listener stopped accepting");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn big_readlink_over_budget_fails_compactly_and_connection_survives() {
    use gitmnt_core::testing::MemVfs;
    use gitmnt_nfs::nfs4::{NFS4ERR_REP_TOO_BIG, OP_LOOKUP, OP_READLINK};

    let mut vfs = MemVfs::new();
    vfs.symlink(ROOT, "biglink", &"a".repeat(1_500_000));
    vfs.symlink(ROOT, "hugelink", &"b".repeat(2_500_000));
    let server =
        TcpServer::bind_loopback(Arc::new(NfsServer::new(Arc::new(vfs)))).expect("bind loopback");
    let mut client = connect(server.local_addr());

    for (xid, name) in [(11u32, "biglink"), (12u32, "hugelink")] {
        let call = compound_frame(xid, 3, |b| {
            b.u32(OP_PUTROOTFH);
            b.u32(OP_LOOKUP);
            b.bytes(name.as_bytes());
            b.u32(OP_READLINK);
        });
        client.write_all(&call).expect("write big READLINK call");
        let reply = read_reply_body(&mut client, xid);
        assert!(
            reply.len() <= 1 << 20,
            "oversized READLINK compound body must be compact, got {} bytes",
            reply.len()
        );
        let mut dec = Decoder::new(&reply);
        assert_eq!(
            dec.u32().unwrap(),
            NFS4ERR_REP_TOO_BIG,
            "overall status REP_TOO_BIG"
        );
        dec.bytes().unwrap();
        assert_eq!(dec.u32().unwrap(), 3);
        assert_eq!(dec.u32().unwrap(), OP_PUTROOTFH);
        assert_eq!(dec.u32().unwrap(), 0);
        assert_eq!(dec.u32().unwrap(), OP_LOOKUP);
        assert_eq!(dec.u32().unwrap(), 0);
        assert_eq!(dec.u32().unwrap(), OP_READLINK);
        assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG);
        assert!(dec.is_empty());
    }

    // Same TCP connection still serves NULL and normal COMPOUND afterwards.
    rpc::write_record(&mut client, &rpc_call(99, 0, &[])).expect("write NULL");
    let null_reply = rpc::read_record(&mut client)
        .expect("read NULL reply")
        .expect("non-empty NULL reply");
    assert_eq!(null_reply.len(), ACCEPTED_REPLY_HEADER_BYTES);

    let ok_call = compound_frame(100, 1, |b| b.u32(OP_PUTROOTFH));
    client.write_all(&ok_call).expect("write OK call");
    let ok_reply = read_reply_body(&mut client, 100);
    let mut dec = Decoder::new(&ok_reply);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);

    drop(client);
    server.shutdown();
}
