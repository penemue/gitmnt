//! Shared minimal NFSv4.1 client for integration tests.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use gitmnt_git::fixture::{
    BRANCH_ONLY_FILE, Fixture, HELLO_CONTENT, HELLO_FILE, SECOND_FILE, SYMLINK,
};
use gitmnt_nfs::nfs4::{
    OP_GETATTR, OP_LOOKUP, OP_PUTROOTFH, OP_READ, OP_READDIR, OP_READLINK, OP_REMOVE,
};
use gitmnt_nfs::rpc::{self, OpaqueAuth};
use gitmnt_nfs::xdr::{Decoder, Encoder};

const OP_GETFH: u32 = 10;
const OP_PUTFH: u32 = 22;
const NFS4_OK: u32 = 0;
const NFS4ERR_ROFS: u32 = 30;
const NF4REG: u32 = 1;

enum Resp {
    StatusOnly,
    Fh(Vec<u8>),
    Read {
        eof: bool,
        data: Vec<u8>,
    },
    ReadLink(String),
    Dir {
        verf: [u8; 8],
        entries: Vec<(u64, String)>,
        eof: bool,
    },
    Attr {
        mask: Vec<u32>,
        vals: Vec<u8>,
    },
}

impl std::fmt::Debug for Resp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StatusOnly => f.write_str("StatusOnly"),
            Self::Fh(b) => f.debug_tuple("Fh").field(&b.len()).finish(),
            Self::Read { eof, data } => f
                .debug_struct("Read")
                .field("eof", eof)
                .field("len", &data.len())
                .finish(),
            Self::ReadLink(s) => f.debug_tuple("ReadLink").field(s).finish(),
            Self::Dir { entries, eof, .. } => f
                .debug_struct("Dir")
                .field("entries", entries)
                .field("eof", eof)
                .finish(),
            Self::Attr { mask, .. } => f.debug_tuple("Attr").field(mask).finish(),
        }
    }
}

fn decode_fattr4(dec: &mut Decoder<'_>) -> (Vec<u32>, Vec<u8>) {
    let words = dec.array_len(64).unwrap();
    let mut mask = Vec::with_capacity(words);
    for _ in 0..words {
        mask.push(dec.u32().unwrap());
    }
    let vals = dec.bytes().unwrap().to_vec();
    (mask, vals)
}

fn decode_resp(op: u32, dec: &mut Decoder<'_>) -> Resp {
    match op {
        OP_GETFH => Resp::Fh(dec.bytes().unwrap().to_vec()),
        OP_READ => Resp::Read {
            eof: dec.bool().unwrap(),
            data: dec.bytes().unwrap().to_vec(),
        },
        OP_READLINK => Resp::ReadLink(dec.string().unwrap().to_owned()),
        OP_READDIR => {
            let mut verf = [0u8; 8];
            verf.copy_from_slice(dec.fixed(8).unwrap());
            let mut entries = Vec::new();
            while dec.bool().unwrap() {
                let cookie = dec.u64().unwrap();
                let name = dec.string().unwrap().to_owned();
                decode_fattr4(dec);
                entries.push((cookie, name));
            }
            let eof = dec.bool().unwrap();
            Resp::Dir { verf, entries, eof }
        }
        OP_GETATTR => {
            let (mask, vals) = decode_fattr4(dec);
            Resp::Attr { mask, vals }
        }
        _ => Resp::StatusOnly,
    }
}

pub struct Client {
    stream: TcpStream,
    next_xid: u32,
}

fn nth_res(res: &[(u32, u32, Resp)], index: usize) -> &(u32, u32, Resp) {
    assert!(
        res.len() > index,
        "compound returned only {} results, needed index {index}: {res:?}",
        res.len()
    );
    &res[index]
}

impl Client {
    pub fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self {
            stream,
            next_xid: 1,
        }
    }

    fn compound(&mut self, ops: Vec<(u32, Vec<u8>)>) -> Vec<(u32, u32, Resp)> {
        let xid = self.next_xid;
        self.next_xid += 1;
        let mut call = Encoder::new();
        call.u32(xid);
        call.u32(0);
        call.u32(2);
        call.u32(100_003);
        call.u32(4);
        call.u32(1);
        OpaqueAuth::none().encode(&mut call);
        OpaqueAuth::none().encode(&mut call);
        call.u32(0); // tag length
        call.u32(1); // minorversion
        call.u32(ops.len() as u32);
        for (op, args) in &ops {
            call.u32(*op);
            call.raw(args);
        }
        rpc::write_record(&mut self.stream, call.as_bytes()).unwrap();
        let record = rpc::read_record(&mut self.stream)
            .unwrap()
            .expect("reply record");

        let mut hdr = Decoder::new(&record);
        assert_eq!(hdr.u32().unwrap(), xid);
        assert_eq!(hdr.u32().unwrap(), 1);
        assert_eq!(hdr.u32().unwrap(), 0);
        let _verf = OpaqueAuth::decode(&mut hdr).unwrap();
        assert_eq!(hdr.u32().unwrap(), 0, "ACCEPT_SUCCESS");

        let mut body = Decoder::new(&record[hdr.pos()..]);
        let compound_status = body.u32().unwrap();
        let _tag = body.bytes().unwrap();
        let count = body.u32().unwrap() as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let op = body.u32().unwrap();
            let status = body.u32().unwrap();
            if status != NFS4_OK {
                out.push((op, status, Resp::StatusOnly));
            } else {
                out.push((op, status, decode_resp(op, &mut body)));
            }
        }
        body.finish().expect("all reply bytes consumed");
        let _ = compound_status;
        out
    }

    fn with_ops(path_fh: Option<&[u8]>, tail: Vec<(u32, Vec<u8>)>) -> Vec<(u32, Vec<u8>)> {
        let mut ops = Vec::new();
        match path_fh {
            Some(fh) => {
                let mut e = Encoder::new();
                e.bytes(fh);
                ops.push((OP_PUTFH, e.into_bytes()));
            }
            None => ops.push((OP_PUTROOTFH, Vec::new())),
        }
        ops.extend(tail);
        ops
    }

    fn resolve(&mut self, path: &[&str]) -> Vec<u8> {
        let mut tail: Vec<(u32, Vec<u8>)> = Vec::new();
        for name in path {
            let mut e = Encoder::new();
            e.bytes(name.as_bytes());
            tail.push((OP_LOOKUP, e.into_bytes()));
        }
        tail.push((OP_GETFH, Vec::new()));
        let res = self.compound(Client::with_ops(None, tail));
        assert_eq!(
            nth_res(&res, res.len() - 1).1,
            NFS4_OK,
            "resolve {path:?}: {res:?}"
        );
        match &nth_res(&res, res.len() - 1).2 {
            Resp::Fh(fh) => fh.clone(),
            other => panic!("expected Fh, got {other:?}"),
        }
    }

    fn readdir_all(&mut self, fh: &[u8]) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut cookie = 0u64;
        let mut verf = [0u8; 8];
        loop {
            let mut args = Encoder::new();
            args.u64(cookie);
            args.fixed(&verf);
            args.u32(64);
            args.u32(512);
            args.array_len(1);
            args.u32(1 << 1); // FATTR4_TYPE = 1 (LSB bit numbering)
            let res = self.compound(Client::with_ops(
                Some(fh),
                vec![(OP_READDIR, args.into_bytes())],
            ));
            assert_eq!(nth_res(&res, 1).1, NFS4_OK, "READDIR failed: {res:?}");
            match &nth_res(&res, 1).2 {
                Resp::Dir {
                    verf: page_verf,
                    entries,
                    eof,
                } => {
                    verf = *page_verf;
                    let count = entries.len();
                    for (next_cookie, name) in entries {
                        names.insert(name.clone());
                        cookie = *next_cookie;
                    }
                    if *eof || count == 0 {
                        break;
                    }
                }
                other => panic!("expected Dir, got {other:?}"),
            }
        }
        names
    }

    fn read_file(&mut self, fh: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let mut stateid = Encoder::new();
            stateid.u32(0);
            stateid.fixed(&[0; 12]);
            let mut args = Encoder::new();
            args.raw(stateid.as_bytes());
            args.u64(offset);
            args.u32(4096);
            let res = self.compound(Client::with_ops(
                Some(fh),
                vec![(OP_READ, args.into_bytes())],
            ));
            assert_eq!(nth_res(&res, 1).1, NFS4_OK, "READ failed: {res:?}");
            match &nth_res(&res, 1).2 {
                Resp::Read { eof, data } => {
                    offset += data.len() as u64;
                    out.extend_from_slice(data);
                    if *eof || data.is_empty() {
                        return out;
                    }
                }
                other => panic!("expected Read, got {other:?}"),
            }
        }
    }

    fn readlink(&mut self, fh: &[u8]) -> String {
        let res = self.compound(Client::with_ops(Some(fh), vec![(OP_READLINK, Vec::new())]));
        match &nth_res(&res, 1).2 {
            Resp::ReadLink(s) => s.clone(),
            other => panic!("expected ReadLink, got {other:?}"),
        }
    }

    fn readdir_names(&mut self, fh: &[u8]) -> Vec<String> {
        self.readdir_all(fh).into_iter().collect()
    }

    pub fn assert_getattr_ok(&mut self, fh: &[u8]) {
        // Request FATTR4_TYPE (1) and FATTR4_FILEHANDLE (19) with LSB bits.
        let mut ga = Encoder::new();
        ga.array_len(1);
        ga.u32((1 << 1) | (1 << 19));
        let res = self.compound(Client::with_ops(
            Some(fh),
            vec![(OP_GETATTR, ga.into_bytes())],
        ));
        assert_eq!(nth_res(&res, 1).1, NFS4_OK);
        match &nth_res(&res, 1).2 {
            Resp::Attr { mask, vals } => {
                assert!(!mask.is_empty(), "empty attribute mask");
                assert_ne!(
                    mask[0] & (1 << 1),
                    0,
                    "TYPE missing from returned bitmap: {mask:?}"
                );
                assert_ne!(
                    mask[0] & (1 << 19),
                    0,
                    "FILEHANDLE (bit 19, LSB numbering) missing from returned bitmap: {mask:?}"
                );
                let mut val_dec = Decoder::new(vals);
                assert_eq!(val_dec.u32().unwrap(), NF4REG, "expected regular file type");
                let embedded_fh = val_dec.bytes().unwrap();
                assert_eq!(
                    embedded_fh, fh,
                    "filehandle attribute must equal GETFH filehandle"
                );
                val_dec.finish().unwrap();
            }
            other => panic!("expected Attr, got {other:?}"),
        }
    }

    pub fn assert_rofs_on_remove(&mut self, fh: &[u8]) {
        let mut remove = Encoder::new();
        remove.bytes(b"nope");
        let res = self.compound(Client::with_ops(
            Some(fh),
            vec![(OP_REMOVE, remove.into_bytes())],
        ));
        assert_eq!(nth_res(&res, 1).1, NFS4ERR_ROFS, "expected NFS4ERR_ROFS");
    }
}

pub fn run_checks(c: &mut Client, fx: &Fixture) {
    let root = c.resolve(&[]);
    assert_eq!(
        c.readdir_names(&root),
        vec!["heads", "remotes", "rev", "tags"]
    );

    let main_branch = c.resolve(&["heads", "main"]);
    let main_entries = c.readdir_names(&main_branch);
    assert!(main_entries.contains(&"hello.txt".to_owned()));
    assert!(main_entries.contains(&SECOND_FILE.to_owned()));
    assert!(!main_entries.contains(&BRANCH_ONLY_FILE.to_owned()));

    let fh_ui = c.resolve(&["heads", "fix", "ui"]);
    let ui_entries = c.readdir_names(&fh_ui);
    assert!(ui_entries.contains(&BRANCH_ONLY_FILE.to_owned()));
    assert!(!ui_entries.contains(&SECOND_FILE.to_owned()));

    let hello = c.resolve(&["heads", "main", HELLO_FILE]);
    assert_eq!(c.read_file(&hello), HELLO_CONTENT);

    let link = c.resolve(&["heads", "main", SYMLINK]);
    assert_eq!(c.readlink(&link), HELLO_FILE);

    let fh_tag = c.resolve(&["tags", "v1.0.0"]);
    let tag_entries = c.readdir_names(&fh_tag);
    assert!(tag_entries.contains(&HELLO_FILE.to_owned()));
    assert!(!tag_entries.contains(&SECOND_FILE.to_owned()));

    let rev = fx.rev_parse("main");
    let fh_rev = c.resolve(&["rev", &rev]);
    let rev_entries = c.readdir_names(&fh_rev);
    assert!(rev_entries.contains(&SECOND_FILE.to_owned()));

    let rev_dir = c.resolve(&["rev"]);
    assert!(
        c.readdir_names(&rev_dir).is_empty(),
        "/rev must not list commit hashes"
    );

    c.assert_getattr_ok(&hello);
    c.assert_rofs_on_remove(&main_branch);
}

pub fn assert_live_server_matches_git(port: u16, fx: &Fixture) {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut c = Client::connect(addr);
    run_checks(&mut c, fx);
}
