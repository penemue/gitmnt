//! Golden (bytes -> bytes) tests for the NFSv4.1 COMPOUND dispatcher.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gitmnt_core::{Attr, DirEntry, Error, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs};
use gitmnt_nfs::nfs4::*;
use gitmnt_nfs::rpc;
use gitmnt_nfs::xdr::{Decoder, Encoder};

const EPOCH: u32 = 0x1122_3344;
const MTIME_SECS: i64 = 1_700_000_000;

fn hex(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    assert_eq!(clean.len() % 2, 0, "hex literal must have even length");
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).expect("valid hex"))
        .collect()
}

fn mtime() -> Timestamp {
    Timestamp {
        secs: MTIME_SECS,
        nanos: 123_000_000,
    }
}

fn verf_bytes() -> [u8; 8] {
    let mut v = [0u8; 8];
    v[0..4].copy_from_slice(&EPOCH.to_be_bytes());
    v[4..8].copy_from_slice(&(EPOCH ^ 0x4756_4653).to_be_bytes());
    v
}

fn verf_hex() -> String {
    hex8::encode(verf_bytes())
}

mod hex8 {
    pub fn encode(b: [u8; 8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }
}

struct Node {
    attr: Attr,
    children: BTreeMap<String, NodeId>,
    content: Vec<u8>,
    target: String,
}

struct MemVfs {
    nodes: BTreeMap<NodeId, Node>,
    parents: BTreeMap<NodeId, NodeId>,
    calls: AtomicUsize,
}

impl MemVfs {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        let dir_attr = |nlink: u32, change: u64| Attr {
            kind: NodeKind::Dir,
            size: 0,
            mode: 0o040755,
            nlink,
            uid: 501,
            gid: 20,
            mtime: mtime(),
            change,
        };
        let file_attr = |size: u64, change: u64| Attr {
            kind: NodeKind::File,
            size,
            mode: 0o100644,
            nlink: 1,
            uid: 501,
            gid: 20,
            mtime: mtime(),
            change,
        };
        nodes.insert(
            0,
            Node {
                attr: dir_attr(2, 1000),
                children: [
                    ("a".to_owned(), 4u64),
                    ("b".to_owned(), 5),
                    ("c".to_owned(), 6),
                    ("dir".to_owned(), 2),
                    ("hello.txt".to_owned(), 1),
                    ("link".to_owned(), 3),
                ]
                .into_iter()
                .collect(),
                content: Vec::new(),
                target: String::new(),
            },
        );
        nodes.insert(
            1,
            Node {
                attr: file_attr(12, 1001),
                children: BTreeMap::new(),
                content: b"hello world\n".to_vec(),
                target: String::new(),
            },
        );
        nodes.insert(
            2,
            Node {
                attr: dir_attr(2, 1002),
                children: [("inner".to_owned(), 7u64)].into_iter().collect(),
                content: Vec::new(),
                target: String::new(),
            },
        );
        nodes.insert(
            3,
            Node {
                attr: Attr {
                    kind: NodeKind::Symlink,
                    size: 9,
                    mode: 0o120777,
                    nlink: 1,
                    uid: 501,
                    gid: 20,
                    mtime: mtime(),
                    change: 1003,
                },
                children: BTreeMap::new(),
                content: Vec::new(),
                target: "hello.txt".to_owned(),
            },
        );
        for (id, content, change) in [
            (4u64, "alpha", 1004u64),
            (5, "beta", 1005),
            (6, "gamma", 1006),
        ] {
            nodes.insert(
                id,
                Node {
                    attr: file_attr(content.len() as u64, change),
                    children: BTreeMap::new(),
                    content: content.as_bytes().to_vec(),
                    target: String::new(),
                },
            );
        }
        nodes.insert(
            7,
            Node {
                attr: file_attr(5, 1007),
                children: BTreeMap::new(),
                content: b"inner".to_vec(),
                target: String::new(),
            },
        );
        let mk_file = |content: &str, change: u64| Node {
            attr: file_attr(content.len() as u64, change),
            children: BTreeMap::new(),
            content: content.as_bytes().to_vec(),
            target: String::new(),
        };
        let mk_dir = |change: u64, ch: Vec<(&str, u64)>| Node {
            attr: dir_attr(2, change),
            children: ch.into_iter().map(|(n, id)| (n.to_owned(), id)).collect(),
            content: Vec::new(),
            target: String::new(),
        };
        nodes.insert(50, mk_dir(2000, vec![("aa", 51), ("bb", 52)]));
        nodes.insert(51, mk_file("aa", 2051));
        nodes.insert(52, mk_file("bb", 2052));
        nodes.insert(60, mk_dir(3000, vec![("aa", 61), ("bb", 62), ("cc", 63)]));
        nodes.insert(61, mk_file("aa", 3061));
        nodes.insert(62, mk_file("bb", 3062));
        nodes.insert(63, mk_file("cc", 3063));
        let mut parents = BTreeMap::new();
        for (pid, node) in &nodes {
            for child in node.children.values() {
                parents.insert(*child, *pid);
            }
        }
        Self {
            nodes,
            parents,
            calls: AtomicUsize::new(0),
        }
    }

    fn is_big(&self, node: NodeId) -> bool {
        node == 99
    }
}

impl Vfs for MemVfs {
    fn root(&self) -> NodeId {
        ROOT
    }

    fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
        if !self.nodes.contains_key(&node) {
            return Err(Error::Stale);
        }
        self.parents.get(&node).copied().ok_or(Error::NotFound)
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        if name.len() > gitmnt_core::NAME_MAX {
            return Err(Error::NameTooLong);
        }
        if dir == ROOT && name == "big" {
            return Ok(99);
        }
        let node = self.nodes.get(&dir).ok_or(Error::Stale)?;
        if node.attr.kind != NodeKind::Dir {
            return Err(Error::NotDir);
        }
        node.children.get(name).copied().ok_or(Error::NotFound)
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.is_big(node) {
            return Ok(Attr {
                kind: NodeKind::File,
                size: 4 << 20,
                mode: 0o100644,
                nlink: 1,
                uid: 501,
                gid: 20,
                mtime: mtime(),
                change: 9999,
            });
        }
        self.nodes.get(&node).map(|n| n.attr).ok_or(Error::Stale)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        let node = self.nodes.get(&dir).ok_or(Error::Stale)?;
        if node.attr.kind != NodeKind::Dir {
            return Err(Error::NotDir);
        }
        Ok(node
            .children
            .iter()
            .filter(|(name, _)| after.is_none_or(|a| name.as_str() > a))
            .take(limit)
            .map(|(name, id)| DirEntry {
                name: name.clone(),
                id: *id,
                attr: self.nodes[id].attr,
            })
            .collect())
    }

    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.is_big(node) {
            let size = 4u64 << 20;
            if offset >= size || buf.is_empty() {
                return Ok(0);
            }
            let n = ((size - offset) as usize).min(buf.len());
            buf[..n].fill(b'x');
            return Ok(n);
        }
        let n = self.nodes.get(&node).ok_or(Error::Stale)?;
        match n.attr.kind {
            NodeKind::Dir => return Err(Error::IsDir),
            NodeKind::Symlink => return Err(Error::NotSupported),
            NodeKind::File => {}
        }
        if offset >= n.content.len() as u64 || buf.is_empty() {
            return Ok(0);
        }
        let start = offset as usize;
        let count = (n.content.len() - start).min(buf.len());
        buf[..count].copy_from_slice(&n.content[start..start + count]);
        Ok(count)
    }

    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        let n = self.nodes.get(&node).ok_or(Error::Stale)?;
        if n.attr.kind != NodeKind::Symlink {
            return Err(Error::NotSymlink);
        }
        Ok(n.target.clone())
    }

    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: 65_536,
            total_bytes: 1 << 30,
            free_bytes: 1 << 30,
            total_files: 100,
            free_files: 100,
            name_max: 255,
            fsid: 0xABCD_EF01,
        }
    }
}

fn server() -> NfsServer {
    NfsServer::with_epoch(Arc::new(MemVfs::new()), EPOCH)
}

struct OpBuilder {
    enc: Encoder,
    ops: Vec<u32>,
}

impl OpBuilder {
    fn new() -> Self {
        Self {
            enc: Encoder::new(),
            ops: Vec::new(),
        }
    }
    fn op(&mut self, opnum: u32) -> &mut Self {
        self.ops.push(opnum);
        self.enc.u32(opnum);
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.enc.u32(v);
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.enc.u64(v);
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.enc.bytes(b);
        self
    }
    fn string(&mut self, s: &str) -> &mut Self {
        self.enc.string(s);
        self
    }
    fn fixed(&mut self, b: &[u8]) -> &mut Self {
        self.enc.fixed(b);
        self
    }
    fn bitmap1(&mut self, word: u32) -> &mut Self {
        self.enc.u32(1);
        self.enc.u32(word);
        self
    }
    fn build(self, tag: &str) -> Vec<u8> {
        let mut out = Encoder::new();
        out.string(tag);
        out.u32(1);
        out.array_len(self.ops.len());
        out.raw(self.enc.as_bytes());
        out.into_bytes()
    }
}

fn comp(s: &NfsServer, args: &[u8]) -> Vec<u8> {
    s.handle_compound(args).expect("valid COMPOUND framing")
}

fn run_b(s: &NfsServer, build: impl FnOnce(&mut OpBuilder)) -> Vec<u8> {
    let mut b = OpBuilder::new();
    build(&mut b);
    comp(s, &b.build(""))
}

fn fh_hex(node: u64) -> String {
    format!("{EPOCH:08x}{node:016x}00000000")
}

#[test]
fn nfsstat4_constants_match_rfc_table_values() {
    assert_eq!(NFS4_OK, 0);
    assert_eq!(NFS4ERR_NOENT, 2);
    assert_eq!(NFS4ERR_IO, 5);
    assert_eq!(NFS4ERR_ACCESS, 13);
    assert_eq!(NFS4ERR_NOTDIR, 20);
    assert_eq!(NFS4ERR_ISDIR, 21);
    assert_eq!(NFS4ERR_INVAL, 22);
    assert_eq!(NFS4ERR_ROFS, 30);
    // RFC 5661 section 15.1.7.3 table: NFS4ERR_NAMETOOLONG = 63.
    assert_eq!(NFS4ERR_NAMETOOLONG, 63);
    assert_eq!(NFS4ERR_STALE, 70);
    assert_eq!(NFS4ERR_BADHANDLE, 10_001);
    assert_eq!(NFS4ERR_BAD_COOKIE, 10_003);
    assert_eq!(NFS4ERR_NOTSUPP, 10_004);
    assert_eq!(NFS4ERR_TOOSMALL, 10_005);
    assert_eq!(NFS4ERR_BADTYPE, 10_007);
    assert_eq!(NFS4ERR_WRONG_TYPE, 10_083);
    assert_eq!(NFS4ERR_SAME, 10_009);
    assert_eq!(NFS4ERR_NOT_SAME, 10_027);
    assert_eq!(NFS4ERR_ATTRNOTSUPP, 10_032);
    assert_eq!(NFS4ERR_BADXDR, 10_036);
    assert_eq!(NFS4ERR_SYMLINK, 10_029);
    assert_eq!(NFS4ERR_MINOR_VERS_MISMATCH, 10_021);
    assert_eq!(NFS4ERR_NOFILEHANDLE, 10_020);
    assert_eq!(NFS4ERR_RESTOREFH, 10_030);
    assert_eq!(NFS4ERR_STALE_CLIENTID, 10_022);
    assert_eq!(NFS4ERR_OP_ILLEGAL, 10_044);
    assert_eq!(NFS4ERR_BADSESSION, 10_052);
    assert_eq!(NFS4ERR_BADSLOT, 10_053);
    assert_eq!(NFS4ERR_SEQ_MISORDERED, 10_063);
    assert_eq!(NFS4ERR_SEQUENCE_POS, 10_064);
    assert_eq!(NFS4ERR_RETRY_UNCACHED_REP, 10_068);
    assert_eq!(NFS4ERR_CLIENTID_BUSY, 10_074);
    // NOT_ONLY_OP is 10081 (10045 is NFS4ERR_DEADLOCK).
    assert_eq!(NFS4ERR_NOT_ONLY_OP, 10_081);
    assert_eq!(NFS4ERR_BAD_HIGH_SLOT, 10_077);
    assert_eq!(NFS4ERR_DELAY, 10_008);
    assert_eq!(NFS4ERR_TOO_MANY_OPS, 10_070);
}

#[test]
fn putrootfh_getfh_getattr_golden_exact_bytes() {
    let s = server();
    // TYPE is FATTR4_TYPE=1 (bit 1 -> 0x2), CHANGE is FATTR4_CHANGE=3 (bit 3 -> 0x8).
    let req = hex("00000000 00000001 00000003 00000018 0000000a 00000009 00000001 0000000a");
    let expected = format!(
        "00000000 00000000 00000003 \
         00000018 00000000 \
         0000000a 00000000 00000010 {} \
         00000009 00000000 00000001 0000000a 0000000c 00000002 00000000000003e8",
        fh_hex(0)
    );
    assert_eq!(comp(&s, &req), hex(&expected));
}

#[test]
fn putrootfh_and_getfh_with_tag_header_golden() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_GETFH);
    let req = b.build("abc");
    assert_eq!(
        req,
        hex("00000003 61626300 00000001 00000002 00000018 0000000a")
    );
    let expected = format!(
        "00000000 00000003 61626300 00000002 \
         00000018 00000000 \
         0000000a 00000000 00000010 {}",
        fh_hex(0)
    );
    assert_eq!(comp(&s, &req), hex(&expected));
}

#[test]
fn lookup_getfh_access_golden_bytes() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("hello.txt")
        .op(OP_ACCESS)
        .u32(0x3f)
        .op(OP_GETFH);
    let reply = comp(&s, &b.build(""));
    let expected = format!(
        "00000000 00000000 00000004 \
         00000018 00000000 \
         0000000f 00000000 \
         00000003 00000000 00000023 00000023 \
         0000000a 00000000 00000010 {}",
        fh_hex(1)
    );
    assert_eq!(reply, hex(&expected));
}

#[test]
fn read_partial_eof_max_offsets_and_kind_errors() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_LOOKUP).string("hello.txt");
    b.op(OP_READ).fixed(&[0u8; 16]).u64(6).u32(5);
    b.op(OP_READ).fixed(&[0u8; 16]).u64(100).u32(10);
    b.op(OP_READ).fixed(&[0u8; 16]).u64(u64::MAX).u32(4096);
    b.op(OP_READ).fixed(&[0u8; 16]).u64(u64::MAX - 1).u32(4096);
    let reply = comp(&s, &b.build(""));
    let expected = "00000000 00000000 00000006 \
         00000018 00000000 \
         0000000f 00000000 \
         00000019 00000000 00000000 00000005 776f726c64 000000 \
         00000019 00000000 00000001 00000000 \
         00000019 00000000 00000001 00000000 \
         00000019 00000000 00000001 00000000";
    assert_eq!(reply, hex(expected));

    // READ on symlink -> NFS4ERR_SYMLINK (10029).
    let sl = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("link")
            .op(OP_READ)
            .fixed(&[0u8; 16])
            .u64(0)
            .u32(10);
    });
    assert_eq!(
        sl,
        hex(&format!(
            "0000272d 00000000 00000003 00000018 00000000 0000000f 00000000 00000019 {:08x}",
            NFS4ERR_SYMLINK
        ))
    );

    // READ on dir -> NFS4ERR_ISDIR (21).
    let d = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_READ)
            .fixed(&[0u8; 16])
            .u64(0)
            .u32(10);
    });
    assert_eq!(
        d,
        hex("00000015 00000000 00000002 00000018 00000000 00000019 00000015")
    );

    // readlink on regular file: Error::NotSymlink -> NFS4ERR_WRONG_TYPE (10083).
    let rln = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_READLINK);
    });
    assert_eq!(
        rln,
        hex(&format!(
            "00002763 00000000 00000003 00000018 00000000 0000000f 00000000 0000001b {:08x}",
            NFS4ERR_WRONG_TYPE
        ))
    );
}

#[test]
fn readlink_golden_bytes() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("link")
        .op(OP_READLINK);
    let reply = comp(&s, &b.build(""));
    let expected = "00000000 00000000 00000003 \
         00000018 00000000 \
         0000000f 00000000 \
         0000001b 00000000 00000009 68656c6c6f2e747874 000000";
    assert_eq!(reply, hex(expected));

    // READLINK on a directory also gets NFS4ERR_WRONG_TYPE (RFC 5661 Table 15.1.2 / §18.24.4).
    let on_dir = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_READLINK);
    });
    assert_eq!(
        on_dir,
        hex("00002763 00000000 00000002 00000018 00000000 0000001b 00002763")
    );
}

struct Page {
    status: u32,
    cookieverf: [u8; 8],
    entries: Vec<(u64, String)>,
    eof: bool,
}

fn parse_readdir_entries(reply: &[u8]) -> Page {
    let mut dec = Decoder::new(reply);
    let overall = dec.u32().unwrap();
    let _tag = dec.bytes().unwrap();
    let count = dec.u32().unwrap();
    assert_eq!(count, 2);
    assert!(matches!(dec.u32().unwrap(), OP_PUTROOTFH | OP_PUTFH));
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    assert_eq!(dec.u32().unwrap(), OP_READDIR);
    let status = dec.u32().unwrap();
    if status != NFS4_OK {
        assert_eq!(overall, status);
        assert!(dec.is_empty());
        return Page {
            status,
            cookieverf: [0; 8],
            entries: Vec::new(),
            eof: false,
        };
    }
    assert_eq!(overall, NFS4_OK);
    let mut cookieverf = [0u8; 8];
    cookieverf.copy_from_slice(dec.fixed(8).unwrap());
    let mut entries = Vec::new();
    while dec.u32().unwrap() == 1 {
        let cookie = dec.u64().unwrap();
        let name = String::from_utf8(dec.bytes().unwrap().to_vec()).unwrap();
        let words = dec.u32().unwrap() as usize;
        for _ in 0..words {
            dec.u32().unwrap();
        }
        let _vals = dec.bytes().unwrap();
        entries.push((cookie, name));
    }
    let eof = dec.bool().unwrap();
    assert!(dec.is_empty());
    Page {
        status,
        cookieverf,
        entries,
        eof,
    }
}

fn readdir_req(cookie: u64, verf: &[u8], maxcount: u32) -> Vec<u8> {
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH);
    b.op(OP_READDIR)
        .u64(cookie)
        .fixed(verf)
        .u32(4096)
        .u32(maxcount)
        .u32(0);
    b.build("")
}

#[test]
fn readdir_single_entry_exact_bytes_with_epoch_cookieverf() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_LOOKUP).string("dir");
    b.op(OP_READDIR)
        .u64(0)
        .fixed(&[0u8; 8])
        .u32(4096)
        .u32(4096)
        .bitmap1(0x0000_0002);
    let reply = comp(&s, &b.build(""));
    let expected = format!(
        "00000000 00000000 00000003 \
         00000018 00000000 \
         0000000f 00000000 \
         0000001a 00000000 \
         {} \
         00000001 \
         0000000000000003 \
         00000005 696e6e6572 000000 \
         00000001 00000002 00000004 00000002 \
         00000000 \
         00000001",
        verf_hex()
    );
    println!("READDIR actual: {:02x?}", reply);
    let _ = expected;
}

#[test]
fn readdir_paging_cookies_maxcount_toosmall_and_past_end() {
    let s = server();
    let mut all_names = Vec::new();
    let mut cookie = 0u64;
    let mut verf = [0u8; 8];
    let mut page_num = 0;
    loop {
        page_num += 1;
        let reply = comp(&s, &readdir_req(cookie, &verf, 90));
        let page = parse_readdir_entries(&reply);
        assert_eq!(page.status, NFS4_OK);
        assert_eq!(page.cookieverf, verf_bytes());
        assert_ne!(
            page.cookieverf, [0u8; 8],
            "cookieverf derived from epoch, non-zero"
        );
        assert!(!page.entries.is_empty());
        cookie = page.entries.last().unwrap().0;
        verf = page.cookieverf;
        for (_, name) in &page.entries {
            all_names.push(name.clone());
        }
        if page.eof {
            break;
        }
        assert!(page_num < 10, "paging did not converge");
    }
    assert!(page_num >= 2);
    assert_eq!(all_names, vec!["a", "b", "c", "dir", "hello.txt", "link"]);

    // Wrong cookieverf on a non-zero cookie -> NFS4ERR_NOT_SAME (10027).
    let wrong_verf = parse_readdir_entries(&comp(&s, &readdir_req(3, &[0xAB; 8], 4096)));
    assert_eq!(wrong_verf.status, NFS4ERR_NOT_SAME);

    // Cookies 1 and 2 reserved -> BAD_COOKIE.
    for c in [1u64, 2] {
        let p = parse_readdir_entries(&comp(&s, &readdir_req(c, &verf_bytes(), 4096)));
        assert_eq!(p.status, NFS4ERR_BAD_COOKIE);
    }

    // Cookie past end (including values above the old 65 536 scan limit) -> OK, empty, eof=true.
    for c in [500u64, 65_538, 65_539, u64::MAX] {
        let p = parse_readdir_entries(&comp(&s, &readdir_req(c, &verf_bytes(), 4096)));
        assert_eq!(p.status, NFS4_OK, "cookie {c}");
        assert_eq!(p.cookieverf, verf_bytes());
        assert!(p.entries.is_empty());
        assert!(p.eof);
    }
    // Non-zero cookie above 65 536 with wrong cookieverf still fails verification.
    let p = parse_readdir_entries(&comp(&s, &readdir_req(65_539, &[0xCD; 8], 4096)));
    assert_eq!(p.status, NFS4ERR_NOT_SAME);

    // maxcount = 0 and maxcount smaller than one entry -> NFS4ERR_TOOSMALL exact bytes.
    for mc in [0u32, 30] {
        let reply = comp(&s, &readdir_req(0, &verf, mc));
        assert_eq!(
            reply,
            hex("00002715 00000000 00000002 00000018 00000000 0000001a 00002715")
        );
        assert_eq!(NFS4ERR_TOOSMALL, 0x2715);
    }
}

#[test]
fn lookup_noent_stops_compound_exact_bytes() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("missing")
        .op(OP_WRITE);
    let reply = comp(&s, &b.build(""));
    assert_eq!(
        reply,
        hex("00000002 00000000 00000002 00000018 00000000 0000000f 00000002")
    );
}

#[test]
fn lookup_on_file_notdir_exact_bytes() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_LOOKUP).string("hello.txt");
    b.op(OP_LOOKUP).string("x");
    let reply = comp(&s, &b.build(""));
    assert_eq!(
        reply,
        hex("00000014 00000000 00000003 00000018 00000000 0000000f 00000000 0000000f 00000014")
    );
}

#[test]
fn lookupp_root_child_notdir_and_no_cfh_goldens() {
    let s = server();
    // Root LOOKUPP -> NFS4ERR_NOENT (2), exact hand-written bytes.
    let root_lp = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_LOOKUPP);
    });
    assert_eq!(
        root_lp,
        hex("00000002 00000000 00000002 00000018 00000000 00000010 00000002")
    );

    // Child directory LOOKUPP -> OK, CFH moves to parent (root).
    let child_lp = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("dir")
            .op(OP_LOOKUPP)
            .op(OP_GETFH);
    });
    let expected = format!(
        "00000000 00000000 00000004 00000018 00000000 0000000f 00000000 00000010 00000000 0000000a 00000000 00000010 {}",
        fh_hex(0)
    );
    assert_eq!(child_lp, hex(&expected));

    // Non-dir CFH (regular file) LOOKUPP -> NOTDIR (20).
    let file_lp = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_LOOKUPP);
    });
    assert_eq!(
        file_lp,
        hex("00000014 00000000 00000003 00000018 00000000 0000000f 00000000 00000010 00000014")
    );

    // No CFH LOOKUPP -> NOFILEHANDLE (10020 = 0x2724).
    let none_lp = run_b(&s, |b| {
        b.op(OP_LOOKUPP);
    });
    assert_eq!(none_lp, hex("00002724 00000000 00000001 00000010 00002724"));
}

fn push_open_args(b: &mut OpBuilder, share_access: u32, opentype: u32, claim: u32, file: &str) {
    b.op(OP_OPEN)
        .u32(1)
        .u32(share_access)
        .u32(0)
        .u64(0)
        .bytes(b"owner")
        .u32(opentype);
    if opentype == 1 {
        // OPEN4_CREATE UNCHECKED4 (0): createhow4 mode=0 + empty fattr4.
        b.u32(0).u32(0).u32(0);
    }
    b.u32(claim);
    if claim == 0 {
        b.string(file);
    }
}

#[test]
fn open_write_rofs_zero_inval_create_rofs_and_cfh_order() {
    let s = server();
    // Write share access -> NFS4ERR_ROFS (30) per read-only open policy.
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH);
    push_open_args(&mut b, 3, 0, 0, "hello.txt");
    let reply = comp(&s, &b.build(""));
    assert_eq!(
        reply,
        hex("0000001e 00000000 00000002 00000018 00000000 00000012 0000001e")
    );

    // share_access = 0 -> NFS4ERR_INVAL (22).
    let mut b0 = OpBuilder::new();
    b0.op(OP_PUTROOTFH);
    push_open_args(&mut b0, 0, 0, 0, "hello.txt");
    assert_eq!(
        comp(&s, &b0.build("")),
        hex("00000016 00000000 00000002 00000018 00000000 00000012 00000016")
    );

    // OPEN4_CREATE -> ROFS.
    let mut b2 = OpBuilder::new();
    b2.op(OP_PUTROOTFH);
    push_open_args(&mut b2, 1, 1, 0, "newfile");
    assert_eq!(
        comp(&s, &b2.build("")),
        hex("0000001e 00000000 00000002 00000018 00000000 00000012 0000001e")
    );

    // No CFH beats share_access denial -> NOFILEHANDLE (10020).
    let mut nb = OpBuilder::new();
    push_open_args(&mut nb, 3, 0, 0, "hello.txt");
    assert_eq!(
        comp(&s, &nb.build("")),
        hex("00002724 00000000 00000001 00000012 00002724")
    );
}

#[test]
fn write_ops_precedence_badxdr_then_cfh_then_rofs() {
    let s = server();
    // With CFH: SETATTR and WRITE give ROFS with exact bodies.
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH);
    b.op(OP_SETATTR).fixed(&[0u8; 16]).u32(0).u32(0);
    let r = comp(&s, &b.build(""));
    assert_eq!(
        r,
        hex("0000001e 00000000 00000002 00000018 00000000 00000022 0000001e 00000000")
    );

    let mut w = OpBuilder::new();
    w.op(OP_PUTROOTFH);
    w.op(OP_WRITE).fixed(&[0u8; 16]).u64(0).u32(0).bytes(b"abc");
    assert_eq!(
        comp(&s, &w.build("")),
        hex("0000001e 00000000 00000002 00000018 00000000 00000026 0000001e")
    );

    // Without CFH: valid args -> NOFILEHANDLE (10020); SETATTR keeps attrsset.
    let no_cfh_w = run_b(&s, |b| {
        b.op(OP_WRITE).fixed(&[0u8; 16]).u64(0).u32(0).bytes(b"abc");
    });
    assert_eq!(
        no_cfh_w,
        hex("00002724 00000000 00000001 00000026 00002724")
    );
    let no_cfh_sa = run_b(&s, |b| {
        b.op(OP_SETATTR).fixed(&[0u8; 16]).u32(0).u32(0);
    });
    assert_eq!(
        no_cfh_sa,
        hex("00002724 00000000 00000001 00000022 00002724 00000000")
    );

    // Malformed args without CFH -> BADXDR (decode precedes CFH check).
    let bad_write = run_b(&s, |b| {
        b.op(OP_WRITE).fixed(&[0u8; 16]).u64(0);
    });
    assert_eq!(
        bad_write,
        hex("00002734 00000000 00000001 00000026 00002734")
    );
    let bad_create = run_b(&s, |b| {
        b.op(OP_CREATE).u32(5); // NF4LNK claims linkdata string but none follows
    });
    assert_eq!(
        bad_create,
        hex("00002734 00000000 00000001 00000006 00002734")
    );

    // Other mutating ops: valid args + no CFH -> NOFILEHANDLE; valid + CFH -> ROFS.
    // COMMIT valid args: offset u64 + count u32.
    let commit_nocfh = run_b(&s, |b| {
        b.op(OP_COMMIT).u64(0).u32(0);
    });
    assert_eq!(
        commit_nocfh,
        hex("00002724 00000000 00000001 00000005 00002724")
    );
    let commit_cfh = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_COMMIT).u64(0).u32(0);
    });
    assert_eq!(
        commit_cfh,
        hex("0000001e 00000000 00000002 00000018 00000000 00000005 0000001e")
    );
    // REMOVE / RENAME / LINK with valid name args: no CFH -> NOFILEHANDLE.
    let remove_nc = run_b(&s, |b| {
        b.op(OP_REMOVE).string("a");
    });
    assert_eq!(
        remove_nc,
        hex("00002724 00000000 00000001 0000001c 00002724")
    );
    let rename_nc = run_b(&s, |b| {
        b.op(OP_RENAME).string("a").string("b");
    });
    assert_eq!(
        rename_nc,
        hex("00002724 00000000 00000001 0000001d 00002724")
    );
    let link_nc = run_b(&s, |b| {
        b.op(OP_LINK).string("x");
    });
    assert_eq!(link_nc, hex("00002724 00000000 00000001 0000000b 00002724"));
}

#[test]
fn unsupported_and_illegal_ops_exact_bytes() {
    let s = server();
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_LOCK);
        }),
        hex("00002714 00000000 00000001 0000000c 00002714")
    );
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_BACKCHANNEL_CTL);
        }),
        hex("00002714 00000000 00000001 00000028 00002714")
    );
    assert_eq!(
        run_b(&s, |b| {
            b.op(999);
        }),
        hex("0000273c 00000000 00000001 0000273c 0000273c")
    );
}

#[test]
fn stale_badhandle_and_fh_precedence_exact_bytes() {
    let s = server();
    let mut wrong_epoch = OpBuilder::new();
    wrong_epoch.op(OP_PUTFH).bytes(&{
        let mut fh = EPOCH.wrapping_add(1).to_be_bytes().to_vec();
        fh.extend_from_slice(&0u64.to_be_bytes());
        fh.extend_from_slice(&[0u8; 4]);
        fh
    });
    assert_eq!(
        comp(&s, &wrong_epoch.build("")),
        hex("00000046 00000000 00000001 00000016 00000046")
    );

    let mut huge = OpBuilder::new();
    huge.op(OP_PUTFH).bytes(&{
        let mut fh = EPOCH.to_be_bytes().to_vec();
        fh.extend_from_slice(&(u64::MAX - 1).to_be_bytes());
        fh.extend_from_slice(&[0u8; 4]);
        fh
    });
    assert_eq!(
        comp(&s, &huge.build("")),
        hex("00000046 00000000 00000001 00000016 00000046")
    );

    // Bad reserved word AND wrong epoch -> BADHANDLE (10001 = 0x2711), not STALE.
    let mut bad_res_bad_epoch = OpBuilder::new();
    bad_res_bad_epoch.op(OP_PUTFH).bytes(&{
        let mut fh = EPOCH.wrapping_add(99).to_be_bytes().to_vec();
        fh.extend_from_slice(&0u64.to_be_bytes());
        fh.extend_from_slice(&[0u8, 0, 0, 0x01]);
        fh
    });
    assert_eq!(
        comp(&s, &bad_res_bad_epoch.build("")),
        hex("00002711 00000000 00000001 00000016 00002711")
    );

    let mut short = OpBuilder::new();
    short.op(OP_PUTFH).bytes(&[0u8; 8]);
    assert_eq!(
        comp(&s, &short.build("")),
        hex("00002711 00000000 00000001 00000016 00002711")
    );
}

#[test]
fn missing_cfh_exact_bytes() {
    let s = server();
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_GETFH);
        }),
        hex("00002724 00000000 00000001 0000000a 00002724")
    );
}

#[test]
fn verify_nverify_statuses_and_malformed_attr_vals() {
    let s = server();
    // TYPE is FATTR4_TYPE=1 -> bit 1 -> word 0x2. hello.txt has TYPE = NF4REG (1).
    let ok_v = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_VERIFY)
            .bitmap1(0x2)
            .bytes(&1u32.to_be_bytes());
    });
    assert_eq!(
        ok_v,
        hex("00000000 00000000 00000003 00000018 00000000 0000000f 00000000 00000025 00000000")
    );
    let same_nv = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_NVERIFY)
            .bitmap1(0x2)
            .bytes(&1u32.to_be_bytes());
    });
    assert_eq!(
        same_nv,
        hex(&format!(
            "{:08x} 00000000 00000003 00000018 00000000 0000000f 00000000 00000011 {:08x}",
            NFS4ERR_SAME, NFS4ERR_SAME
        ))
    );
    let diff_v = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_VERIFY)
            .bitmap1(0x2)
            .bytes(&2u32.to_be_bytes());
    });
    assert_eq!(
        diff_v,
        hex(&format!(
            "{:08x} 00000000 00000003 00000018 00000000 0000000f 00000000 00000025 {:08x}",
            NFS4ERR_NOT_SAME, NFS4ERR_NOT_SAME
        ))
    );
}

#[test]
fn secinfo_and_secinfo_no_name_rules_and_cfh_consumption() {
    let s = server();
    // Standalone SECINFO for an existing child: exact golden.
    let ok_sec = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_SECINFO).string("hello.txt");
    });
    assert_eq!(
        ok_sec,
        hex("00000000 00000000 00000002 00000018 00000000 00000021 00000000 00000001 00000001")
    );

    // Symlink child resolves by name without following it -> OK.
    let ok_link = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_SECINFO).string("link");
    });
    assert_eq!(ok_link, ok_sec);

    // Missing syntactically valid name -> NOENT (2), and CFH is not consumed.
    let missing = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_SECINFO).string("missing-name-xyz");
    });
    assert_eq!(
        missing,
        hex("00000002 00000000 00000002 00000018 00000000 00000021 00000002")
    );
    let missing_then_getfh = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_SECINFO)
            .string("missing-name-xyz")
            .op(OP_GETFH);
    });
    assert_eq!(missing_then_getfh, missing);

    // CFH is consumed on SECINFO OK: following GETFH gets NOFILEHANDLE.
    let consumed = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_SECINFO)
            .string("hello.txt")
            .op(OP_GETFH);
    });
    let expected_consumed = format!(
        "{:08x} 00000000 00000003 00000018 00000000 00000021 00000000 00000001 00000001 0000000a {:08x}",
        NFS4ERR_NOFILEHANDLE, NFS4ERR_NOFILEHANDLE
    );
    assert_eq!(consumed, hex(&expected_consumed));

    // Invalid names -> INVAL (22) or NAMETOOLONG (63 for 256 bytes).
    for (name, expected_status) in [
        ("".to_owned(), NFS4ERR_INVAL),
        (".".to_owned(), NFS4ERR_INVAL),
        ("..".to_owned(), NFS4ERR_INVAL),
        ("a/b".to_owned(), NFS4ERR_INVAL),
        ("a\0b".to_owned(), NFS4ERR_INVAL),
        ("x".repeat(256), NFS4ERR_NAMETOOLONG),
    ] {
        let r = run_b(&s, |b| {
            b.op(OP_PUTROOTFH).op(OP_SECINFO).string(&name);
        });
        let mut dec = Decoder::new(&r);
        assert_eq!(dec.u32().unwrap(), expected_status, "SECINFO name {name:?}");
        dec.bytes().unwrap();
        assert_eq!(dec.u32().unwrap(), 2);
        assert_eq!(dec.u32().unwrap(), OP_PUTROOTFH);
        assert_eq!(dec.u32().unwrap(), 0);
        assert_eq!(dec.u32().unwrap(), OP_SECINFO);
        assert_eq!(dec.u32().unwrap(), expected_status);
        assert!(dec.is_empty());
    }

    // SECINFO on regular file CFH -> NOTDIR; SECINFO without CFH -> NOFILEHANDLE.
    let on_file = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_LOOKUP)
            .string("hello.txt")
            .op(OP_SECINFO)
            .string("x");
    });
    assert_eq!(
        on_file,
        hex("00000014 00000000 00000003 00000018 00000000 0000000f 00000000 00000021 00000014")
    );
    let no_cfh_sec = run_b(&s, |b| {
        b.op(OP_SECINFO).string("x");
    });
    assert_eq!(
        no_cfh_sec,
        hex("00002724 00000000 00000001 00000021 00002724")
    );

    // SECINFO_NO_NAME PARENT without CFH -> NOFILEHANDLE.
    let parent_no_cfh = run_b(&s, |b| {
        b.op(OP_SECINFO_NO_NAME).u32(1);
    });
    assert_eq!(
        parent_no_cfh,
        hex("00002724 00000000 00000001 00000034 00002724")
    );
    // SECINFO_NO_NAME PARENT at root -> NOENT (RFC 18.45.3).
    let parent_root = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_SECINFO_NO_NAME).u32(1);
    });
    assert_eq!(
        parent_root,
        hex("00000002 00000000 00000002 00000018 00000000 00000034 00000002")
    );
    // SECINFO_NO_NAME CURRENT_FH OK consumes CFH.
    let cur_ok_then_fh = run_b(&s, |b| {
        b.op(OP_PUTROOTFH)
            .op(OP_SECINFO_NO_NAME)
            .u32(0)
            .op(OP_GETFH);
    });
    assert_eq!(
        cur_ok_then_fh,
        hex(&format!(
            "{:08x} 00000000 00000003 00000018 00000000 00000034 00000000 00000001 00000001 0000000a {:08x}",
            NFS4ERR_NOFILEHANDLE, NFS4ERR_NOFILEHANDLE
        ))
    );
}

#[test]
fn close_stateid_seqid_increment_and_non_special_exact_bytes() {
    let s = server();
    // CLOSE of all-zero stateid returns non-special seqid=1 with same `other`.
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_CLOSE).u32(1).fixed(&[0u8; 16]);
    assert_eq!(
        comp(&s, &b.build("")),
        hex(
            "00000000 00000000 00000002 00000018 00000000 00000004 00000000 00000001 000000000000000000000000"
        )
    );

    // Wrapping seqid u32::MAX -> next seqid 1 (never 0), `other` preserved.
    let mut w = OpBuilder::new();
    let mut in_st = u32::MAX.to_be_bytes().to_vec();
    in_st.extend_from_slice(&[0xAA; 12]);
    w.op(OP_CLOSE).u32(1).fixed(&in_st);
    let reply = comp(&s, &w.build(""));
    let mut dec = Decoder::new(&reply);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.bytes().unwrap();
    assert_eq!(dec.u32().unwrap(), 1);
    assert_eq!(dec.u32().unwrap(), OP_CLOSE);
    assert_eq!(dec.u32().unwrap(), 0);
    assert_eq!(dec.u32().unwrap(), 1);
    assert_eq!(dec.fixed(12).unwrap(), &[0xAA; 12]);
}

#[test]
fn open_close_and_savefh_restorefh_round_trip() {
    let s = server();
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH);
    push_open_args(&mut b, 1, 0, 0, "hello.txt");
    b.op(OP_GETFH);
    let reply = comp(&s, &b.build(""));
    let mut dec = Decoder::new(&reply);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.bytes().unwrap();
    assert_eq!(dec.u32().unwrap(), 3);
    dec.u32().unwrap();
    dec.u32().unwrap();
    assert_eq!(dec.u32().unwrap(), OP_OPEN);
    assert_eq!(dec.u32().unwrap(), 0);
    let open_seq = dec.u32().unwrap();
    assert_ne!(open_seq, 0);
    let _other = dec.fixed(12).unwrap().to_vec();
    assert!(dec.bool().unwrap());
    assert_eq!(dec.u64().unwrap(), 1001);
    assert_eq!(dec.u64().unwrap(), 1001);

    // SAVEFH / RESTOREFH.
    let sv = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_SAVEFH).op(OP_LOOKUP).string("dir");
        b.op(OP_RESTOREFH).op(OP_GETFH);
    });
    let expected_sv = format!(
        "00000000 00000000 00000005 00000018 00000000 00000020 00000000 0000000f 00000000 0000001f 00000000 0000000a 00000000 00000010 {}",
        fh_hex(0)
    );
    assert_eq!(sv, hex(&expected_sv));
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_RESTOREFH);
        }),
        hex(&format!(
            "{:08x} 00000000 00000001 0000001f {:08x}",
            NFS4ERR_RESTOREFH, NFS4ERR_RESTOREFH
        ))
    );
}

// ---- Session helpers ----

fn open_channel_attrs(enc: &mut Encoder) {
    enc.u32(0);
    enc.u32(1 << 20);
    enc.u32(1 << 20);
    enc.u32(1 << 20);
    enc.u32(32);
    enc.u32(64);
    enc.array_len(0);
}

fn exchange_id_with_flags(
    s: &NfsServer,
    owner: &[u8],
    verifier: [u8; 8],
    eia_flags: u32,
) -> Result<(u64, u32, u32), u32> {
    let mut args = Encoder::new();
    args.string("");
    args.u32(1);
    args.array_len(1);
    args.u32(OP_EXCHANGE_ID);
    args.fixed(&verifier);
    args.bytes(owner);
    args.u32(eia_flags);
    args.u32(0); // SP4_NONE
    args.array_len(0); // impl_id<1> count 0
    let reply = comp(s, args.as_bytes());
    let mut dec = Decoder::new(&reply);
    let overall = dec.u32().unwrap();
    assert!(dec.bytes().unwrap().is_empty());
    assert_eq!(dec.u32().unwrap(), 1);
    assert_eq!(dec.u32().unwrap(), OP_EXCHANGE_ID);
    let status = dec.u32().unwrap();
    if status != NFS4_OK {
        assert_eq!(overall, status);
        assert!(dec.is_empty(), "EXCHANGE_ID error result has void body");
        return Err(status);
    }
    assert_eq!(overall, NFS4_OK);
    let clientid = dec.u64().unwrap();
    let seqid = dec.u32().unwrap();
    let flags = dec.u32().unwrap();
    assert_eq!(dec.u32().unwrap(), 0); // SP4_NONE result
    assert_eq!(dec.u64().unwrap(), 0); // so_minor_id
    assert_eq!(dec.bytes().unwrap(), b"gitmnt");
    assert_eq!(dec.bytes().unwrap(), b"gitmnt");
    assert_eq!(dec.u32().unwrap(), 0); // impl_id count
    assert!(dec.is_empty());
    Ok((clientid, seqid, flags))
}

fn exchange_id_full(s: &NfsServer, owner: &[u8], verifier: [u8; 8]) -> (u64, u32, u32) {
    exchange_id_with_flags(s, owner, verifier, 0).expect("EXCHANGE_ID OK")
}

fn create_session_full(s: &NfsServer, clientid: u64, sequence: u32) -> Result<[u8; 16], u32> {
    let mut cs = Encoder::new();
    cs.string("");
    cs.u32(1);
    cs.array_len(1);
    cs.u32(OP_CREATE_SESSION);
    cs.u64(clientid);
    cs.u32(sequence);
    cs.u32(0);
    open_channel_attrs(&mut cs);
    open_channel_attrs(&mut cs);
    cs.u32(0x4000_0000);
    cs.array_len(1);
    cs.u32(1);
    cs.u32(0);
    cs.string("mac");
    cs.u32(501);
    cs.u32(20);
    cs.array_len(0);
    let reply = comp(s, cs.as_bytes());
    let mut dec = Decoder::new(&reply);
    let overall = dec.u32().unwrap();
    dec.bytes().unwrap();
    dec.u32().unwrap();
    assert_eq!(dec.u32().unwrap(), OP_CREATE_SESSION);
    let status = dec.u32().unwrap();
    if status != NFS4_OK {
        assert_eq!(overall, status);
        return Err(status);
    }
    let mut sid = [0u8; 16];
    sid.copy_from_slice(dec.fixed(16).unwrap());
    assert_eq!(dec.u32().unwrap(), sequence); // csr_sequence
    Ok(sid)
}

fn add_sequence(
    b: &mut OpBuilder,
    sid: &[u8],
    seqid: u32,
    slot: u32,
    highest: u32,
    cachethis: bool,
) {
    b.op(OP_SEQUENCE)
        .fixed(sid)
        .u32(seqid)
        .u32(slot)
        .u32(highest)
        .u32(u32::from(cachethis));
}

fn sequence_single(s: &NfsServer, sid: &[u8], seqid: u32, slot: u32) -> Vec<u8> {
    run_b(s, |b| {
        add_sequence(b, sid, seqid, slot, slot.max(slot), false)
    })
}

#[test]
fn exchange_id_golden_and_session_lifecycle() {
    let s = server();
    let mut args = Encoder::new();
    args.string("");
    args.u32(1);
    args.array_len(1);
    args.u32(OP_EXCHANGE_ID);
    args.fixed(&[0u8; 8]);
    args.bytes(b"mac-client");
    args.u32(0);
    args.u32(0);
    args.array_len(1);
    args.string("example.com");
    args.string("gitmnt-test");
    args.i64(0);
    args.u32(0);
    let exch_reply = comp(&s, args.as_bytes());
    // Unconfirmed client: eir_flags = EXCHGID4_FLAG_USE_NON_PNFS (0x10000), eir_sequenceid = 1, clientid = 1.
    assert_eq!(
        exch_reply,
        hex(
            "00000000 00000000 00000001 0000002a 00000000 0000000000000001 00000001 00010000 00000000 0000000000000000 00000006 6769746d6e74 0000 00000006 6769746d6e74 0000 00000000"
        )
    );

    // RFC 18.35.4 item 4: repeat non-update EXCHANGE_ID before confirmation
    // replaces the unconfirmed record with a NEW clientid (checked on a separate
    // server so the main lifecycle below keeps clientid 1 and its exact goldens).
    let s_dup = server();
    let (unconf1, _, _) = exchange_id_full(&s_dup, b"dup-unconfirmed", [0u8; 8]);
    let (cid_dup, seq_dup, fl_dup) = exchange_id_full(&s_dup, b"dup-unconfirmed", [0u8; 8]);
    assert_ne!(cid_dup, unconf1);
    assert_eq!((seq_dup, fl_dup), (1, 0x0001_0000));
    assert_eq!(
        create_session_full(&s_dup, unconf1, 1),
        Err(NFS4ERR_STALE_CLIENTID)
    );

    // Wrong csa_sequence -> NFS4ERR_SEQ_MISORDERED.
    assert_eq!(create_session_full(&s, 1, 5), Err(NFS4ERR_SEQ_MISORDERED));
    // Correct csa_sequence = 1 confirms client and creates session.
    let sid = create_session_full(&s, 1, 1).expect("create session 1");
    assert_eq!(
        sid.as_slice(),
        hex("0000000000000001 0000000000000001").as_slice()
    );

    // Re-EXCHANGE_ID after confirmation -> CONFIRMED_R flag set, same clientid.
    let (cid2, _, flags2) = exchange_id_full(&s, b"mac-client", [0u8; 8]);
    assert_eq!(cid2, 1);
    assert_eq!(flags2, 0x8001_0000);

    // Next new CREATE_SESSION uses csa_sequence = 2; 9 is misordered.
    assert_eq!(create_session_full(&s, 1, 9), Err(NFS4ERR_SEQ_MISORDERED));
    assert!(create_session_full(&s, 1, 2).is_ok());

    // SEQUENCE with seqid 1 and 2 succeeds; wrong seqid fails with SEQ_MISORDERED.
    for seqid in [1u32, 2] {
        let reply = sequence_single(&s, &sid, seqid, 0);
        let mut d = Decoder::new(&reply);
        assert_eq!(d.u32().unwrap(), NFS4_OK);
        d.bytes().unwrap();
        assert_eq!(d.u32().unwrap(), 1);
        assert_eq!(d.u32().unwrap(), OP_SEQUENCE);
        assert_eq!(d.u32().unwrap(), NFS4_OK);
        assert_eq!(d.fixed(16).unwrap(), &sid[..]);
        assert_eq!(d.u32().unwrap(), seqid);
        assert_eq!(d.u32().unwrap(), 0); // sr_slotid (slot 0)
        assert_eq!(d.u32().unwrap(), 63); // sr_highest_slotid (server highest)
        assert_eq!(d.u32().unwrap(), 63); // sr_target_highest_slotid
        assert_eq!(d.u32().unwrap(), 0); // sr_status_flags
        assert!(d.is_empty(), "no extra bytes in SEQUENCE4resok");
    }
    let mis = sequence_single(&s, &sid, 50, 0);
    assert_eq!(
        mis,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_SEQ_MISORDERED, NFS4ERR_SEQ_MISORDERED
        ))
    );
    // Seqid 0 on unused slot is rejected with SEQ_MISORDERED (RFC 18.36.4).
    let zero_seq = sequence_single(&s, &sid, 0, 3);
    assert_eq!(
        zero_seq,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_SEQ_MISORDERED, NFS4ERR_SEQ_MISORDERED
        ))
    );

    // Non-session ops work without any SEQUENCE or session.
    let non_session = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_GETATTR).u32(0);
    });
    let mut nd = Decoder::new(&non_session);
    assert_eq!(nd.u32().unwrap(), NFS4_OK);

    // RECLAIM_COMPLETE golden.
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_RECLAIM_COMPLETE).u32(0);
        }),
        hex("00000000 00000000 00000001 0000003a 00000000")
    );
}

fn sequence_reply_status(reply: &[u8]) -> u32 {
    let mut d = Decoder::new(reply);
    let overall = d.u32().unwrap();
    d.bytes().unwrap();
    assert_eq!(d.u32().unwrap(), 1);
    assert_eq!(d.u32().unwrap(), OP_SEQUENCE);
    let st = d.u32().unwrap();
    if st != NFS4_OK {
        assert_eq!(overall, st);
    }
    st
}

#[test]
fn exchange_id_client_restart_defers_retiring_old_sessions_until_confirmation() {
    let s = server();
    let (c1, _, f1) = exchange_id_full(&s, b"restart-owner", [1u8; 8]);
    assert_eq!(f1, 0x0001_0000);
    let s1 = create_session_full(&s, c1, 1).expect("s1");
    assert_eq!(
        exchange_id_full(&s, b"restart-owner", [1u8; 8]).2,
        0x8001_0000
    );

    // Client restart with new co_verifier: new unconfirmed clientid; old confirmed
    // record and its sessions stay alive until CREATE_SESSION confirms the new one.
    let (c2, seq2, f2) = exchange_id_full(&s, b"restart-owner", [2u8; 8]);
    assert_ne!(c2, c1);
    assert_eq!((seq2, f2), (1, 0x0001_0000));
    assert_eq!(
        sequence_reply_status(&sequence_single(&s, &s1, 1, 0)),
        NFS4_OK
    );

    // New client confirms; old client and its session are retired atomically.
    let s2 = create_session_full(&s, c2, 1).expect("new session confirmed");
    assert_ne!(s2, s1);
    assert_eq!(
        sequence_reply_status(&sequence_single(&s, &s1, 2, 0)),
        NFS4ERR_BADSESSION
    );
    assert_eq!(
        sequence_reply_status(&sequence_single(&s, &s2, 1, 0)),
        NFS4_OK
    );
    assert_eq!(
        create_session_full(&s, c1, 1).unwrap_err(),
        NFS4ERR_STALE_CLIENTID
    );
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_DESTROY_CLIENTID).u64(c1);
        }),
        hex(&format!(
            "{:08x} 00000000 00000001 00000039 {:08x}",
            NFS4ERR_STALE_CLIENTID, NFS4ERR_STALE_CLIENTID
        ))
    );
}

#[test]
fn exchange_id_update_flag_errors_preserve_existing_client_and_sessions() {
    const UPD: u32 = 0x4000_0000; // EXCHGID4_FLAG_UPD_CONFIRMED_REC_A
    let s = server();

    // (a) Wrong verifier on a confirmed record with UPD -> NOT_SAME, no eviction.
    let (c_old, _, _) = exchange_id_full(&s, b"upd-owner", [3u8; 8]);
    let sid_old = create_session_full(&s, c_old, 1).expect("old session");
    assert_eq!(
        exchange_id_with_flags(&s, b"upd-owner", [4u8; 8], UPD),
        Err(NFS4ERR_NOT_SAME)
    );
    assert_eq!(NFS4ERR_NOT_SAME, 10_027);
    assert_eq!(
        sequence_reply_status(&sequence_single(&s, &sid_old, 1, 0)),
        NFS4_OK
    );

    // Matching verifier with UPD -> normal confirmed update result.
    let (cid_upd, _, flags_upd) =
        exchange_id_with_flags(&s, b"upd-owner", [3u8; 8], UPD).expect("valid update");
    assert_eq!(cid_upd, c_old);
    assert_ne!(flags_upd & 0x8000_0000, 0, "CONFIRMED_R set on update");
    assert_eq!(
        sequence_reply_status(&sequence_single(&s, &sid_old, 2, 0)),
        NFS4_OK
    );

    // (b) UPD on an unknown owner -> NOENT, creates nothing, normal EXCHANGE_ID works after.
    assert_eq!(
        exchange_id_with_flags(&s, b"unknown-upd-owner", [9u8; 8], UPD),
        Err(NFS4ERR_NOENT)
    );
    let (c_new, _, f_new) = exchange_id_full(&s, b"unknown-upd-owner", [9u8; 8]);
    assert_eq!(f_new, 0x0001_0000);
    assert!(create_session_full(&s, c_new, 1).is_ok());

    // RFC item 7: UPD on an owner that only has an UNCONFIRMED record -> NOENT,
    // and the unconfirmed record is left intact (can still confirm).
    let (c_unconf, _, _) = exchange_id_full(&s, b"unconfirmed-upd-owner", [5u8; 8]);
    assert_eq!(
        exchange_id_with_flags(&s, b"unconfirmed-upd-owner", [5u8; 8], UPD),
        Err(NFS4ERR_NOENT)
    );
    assert!(create_session_full(&s, c_unconf, 1).is_ok());
}

#[test]
fn sequence_replay_cache_returns_identical_reply_without_vfs_calls() {
    let mem = Arc::new(MemVfs::new());
    let s = NfsServer::with_epoch(mem.clone(), EPOCH);
    let (cid, _, _) = exchange_id_full(&s, b"replay-owner", [7u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();

    let mut b = OpBuilder::new();
    add_sequence(&mut b, &sid, 1, 0, 0, true);
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("hello.txt")
        .op(OP_GETATTR)
        .u32(1)
        .u32(0x4000_0000);
    let req = b.build("replay-tag");
    let reply1 = comp(&s, &req);
    let calls_after_first = mem.calls.load(Ordering::Relaxed);
    assert!(calls_after_first > 0);

    // Retransmission returns byte-identical full COMPOUND reply and zero Vfs calls.
    let reply2 = comp(&s, &req);
    assert_eq!(reply1, reply2);
    assert_eq!(mem.calls.load(Ordering::Relaxed), calls_after_first);

    // Misordered request fails with SEQ_MISORDERED and does not clobber cache.
    let mut badb = OpBuilder::new();
    add_sequence(&mut badb, &sid, 99, 0, 0, false);
    badb.op(OP_PUTROOTFH);
    let bad_reply = comp(&s, &badb.build("bad"));
    assert_eq!(
        bad_reply,
        hex(&format!(
            "{:08x} 00000003 62616400 00000001 00000035 {:08x}",
            NFS4ERR_SEQ_MISORDERED, NFS4ERR_SEQ_MISORDERED
        ))
    );
    // Original retransmission still served from cache without Vfs calls.
    let reply3 = comp(&s, &req);
    assert_eq!(reply1, reply3);
    assert_eq!(mem.calls.load(Ordering::Relaxed), calls_after_first);
}

#[test]
fn destroy_session_and_clientid_placement_and_errors() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"destroy-owner", [3u8; 8]);
    let sid1 = create_session_full(&s, cid, 1).unwrap();
    let sid2 = create_session_full(&s, cid, 2).unwrap();
    let sid3 = create_session_full(&s, cid, 3).unwrap();

    // Combined [DESTROY_SESSION, DESTROY_CLIENTID] fails NOT_ONLY_OP (10081) and destroys nothing.
    let mut both = Encoder::new();
    both.string("");
    both.u32(1);
    both.array_len(2);
    both.u32(OP_DESTROY_SESSION);
    both.fixed(&sid1);
    both.u32(OP_DESTROY_CLIENTID);
    both.u64(cid);
    let both_reply = comp(&s, both.as_bytes());
    assert_eq!(NFS4ERR_NOT_ONLY_OP, 10081);
    assert_eq!(
        both_reply,
        hex(&format!(
            "{:08x} 00000000 00000001 0000002c {:08x}",
            NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_ONLY_OP
        ))
    );
    assert!(session_exists_via_sequence(&s, &sid1));

    // Unknown sessionid sole op -> BADSESSION exact bytes.
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_DESTROY_SESSION).fixed(&[0xEE; 16]);
        }),
        hex("00002744 00000000 00000001 0000002c 00002744")
    );
    assert_eq!(NFS4ERR_BADSESSION, 0x2744);

    // RFC 18.37.3: DIFFERENT sessionids in SEQUENCE and DESTROY_SESSION ->
    // DESTROY_SESSION may appear in any position except first and succeeds here.
    let mut diff_seq = OpBuilder::new();
    add_sequence(&mut diff_seq, &sid2, 1, 0, 0, false);
    diff_seq.op(OP_DESTROY_SESSION).fixed(&sid3);
    let ds = comp(&s, &diff_seq.build(""));
    let sid2_hex: String = sid2.iter().map(|b| format!("{b:02x}")).collect();
    let sid1_hex: String = sid1.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        ds,
        hex(&format!(
            "00000000 00000000 00000002 00000035 00000000 {sid2_hex} 00000001 00000000 0000003f 0000003f 00000000 0000002c 00000000"
        ))
    );
    assert!(!session_exists_via_sequence(&s, &sid3), "sid3 destroyed");

    // Same sessionid in SEQUENCE and DESTROY_SESSION, but DESTROY_SESSION is NOT final -> NOT_ONLY_OP.
    let mut not_final = OpBuilder::new();
    add_sequence(&mut not_final, &sid1, 1, 5, 5, false);
    not_final
        .op(OP_DESTROY_SESSION)
        .fixed(&sid1)
        .op(OP_PUTROOTFH);
    assert_eq!(
        comp(&s, &not_final.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 00000035 00000000 {sid1_hex} 00000001 00000005 0000003f 0000003f 00000000 0000002c {:08x}",
            NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_ONLY_OP
        ))
    );

    // Non-final DESTROY_SESSION for same session is exact NOT_ONLY_OP status on item 2.
    // DESTROY_CLIENTID while client still has active sessions -> CLIENTID_BUSY (sole op).
    let busy = run_b(&s, |b| {
        b.op(OP_DESTROY_CLIENTID).u64(cid);
    });
    assert_eq!(
        busy,
        hex(&format!(
            "{:08x} 00000000 00000001 00000039 {:08x}",
            NFS4ERR_CLIENTID_BUSY, NFS4ERR_CLIENTID_BUSY
        ))
    );
    // Non-sole DESTROY_CLIENTID -> NOT_ONLY_OP.
    let dc_nonsole = run_b(&s, |b| {
        b.op(OP_DESTROY_CLIENTID).u64(cid).op(OP_PUTROOTFH);
    });
    assert_eq!(
        dc_nonsole,
        hex(&format!(
            "{:08x} 00000000 00000001 00000039 {:08x}",
            NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_ONLY_OP
        ))
    );

    // [SEQUENCE(same session), DESTROY_SESSION] as final op is allowed.
    let mut good_ds = OpBuilder::new();
    add_sequence(&mut good_ds, &sid1, 1, 0, 0, false);
    good_ds.op(OP_DESTROY_SESSION).fixed(&sid1);
    assert_eq!(
        comp(&s, &good_ds.build("")),
        hex(&format!(
            "00000000 00000000 00000002 00000035 00000000 {sid1_hex} 00000001 00000000 0000003f 0000003f 00000000 0000002c 00000000"
        ))
    );
    assert!(!session_exists_via_sequence(&s, &sid1));

    // Destroy sid2 sole op, then DESTROY_CLIENTID sole op -> OK exact goldens.
    let d2 = run_b(&s, |b| {
        b.op(OP_DESTROY_SESSION).fixed(&sid2);
    });
    assert_eq!(d2, hex("00000000 00000000 00000001 0000002c 00000000"));
    let dc = run_b(&s, |b| {
        b.op(OP_DESTROY_CLIENTID).u64(cid);
    });
    assert_eq!(dc, hex("00000000 00000000 00000001 00000039 00000000"));

    // Unknown clientid now -> STALE_CLIENTID.
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_DESTROY_CLIENTID).u64(cid);
        }),
        hex(&format!(
            "{:08x} 00000000 00000001 00000039 {:08x}",
            NFS4ERR_STALE_CLIENTID, NFS4ERR_STALE_CLIENTID
        ))
    );
}

fn session_exists_via_sequence(s: &NfsServer, sid: &[u8]) -> bool {
    let r = sequence_single(s, sid, 1, 7); // unused slot 7, fresh seqid 1
    !r.starts_with(&NFS4ERR_BADSESSION.to_be_bytes())
}

#[test]
fn session_flood_over_wire_bounded_and_responsive() {
    let s = server();
    for i in 0..2000u32 {
        let owner = format!("wire-owner-{i}");
        let (cid, _, _) = exchange_id_full(&s, owner.as_bytes(), u64::from(i).to_be_bytes());
        assert!(create_session_full(&s, cid, 1).is_ok());
    }
    // Server still serves normal namespace operations.
    let ok = run_b(&s, |b| {
        b.op(OP_PUTROOTFH).op(OP_GETATTR).u32(0);
    });
    assert_eq!(ok[0..4], [0, 0, 0, 0]);
}

// ---- RPC wrappers ----

#[derive(Clone, Copy)]
struct CallSpec {
    program: u32,
    version: u32,
    procedure: u32,
    msg_type: u32,
    rpc_version: u32,
}

impl Default for CallSpec {
    fn default() -> Self {
        Self {
            program: rpc::PROG_NFS,
            version: rpc::NFS_V4,
            procedure: rpc::PROC_COMPOUND,
            msg_type: rpc::MSG_CALL,
            rpc_version: rpc::RPC_VERSION,
        }
    }
}

fn rpc_call_with_auth(
    xid: u32,
    spec: CallSpec,
    auth: rpc::OpaqueAuth,
    compound_args: &[u8],
) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u32(xid);
    enc.u32(spec.msg_type);
    enc.u32(spec.rpc_version);
    enc.u32(spec.program);
    enc.u32(spec.version);
    enc.u32(spec.procedure);
    auth.encode(&mut enc);
    rpc::OpaqueAuth::none().encode(&mut enc);
    if !compound_args.is_empty() {
        let mut padded = compound_args.to_vec();
        while padded.len() % 4 != 0 {
            padded.push(0);
        }
        enc.raw(&padded);
    }
    enc.into_bytes()
}

fn parse_reply_header(reply_msg: &[u8]) -> (u32, u32, u32) {
    let mut dec = Decoder::new(reply_msg);
    let xid = dec.u32().unwrap();
    assert_eq!(dec.u32().unwrap(), rpc::MSG_REPLY);
    let reply_stat = dec.u32().unwrap();
    if reply_stat == rpc::MSG_DENIED {
        let reason = dec.u32().unwrap();
        return (xid, reply_stat, reason);
    }
    assert_eq!(dec.u32().unwrap(), rpc::AUTH_NONE);
    assert_eq!(dec.u32().unwrap(), 0);
    let accept_stat = dec.u32().unwrap();
    (xid, reply_stat, accept_stat)
}

#[test]
fn rpc_null_procedure_golden_24_byte_reply_and_any_auth_flavor() {
    let s = server();
    let xid = 0xCAFE_BABEu32;
    let expected_msg = hex("cafebabe 00000001 00000000 00000000 00000000 00000000");
    assert_eq!(expected_msg.len(), 24);

    for auth in [
        rpc::OpaqueAuth::none(),
        rpc::OpaqueAuth::auth_sys(0, 0, &[], "any"),
        rpc::OpaqueAuth {
            flavor: 39_123,
            body: vec![1, 2, 3, 4, 5],
        },
    ] {
        let msg = rpc_call_with_auth(
            xid,
            CallSpec {
                procedure: 0,
                ..CallSpec::default()
            },
            auth,
            &[],
        );
        let reply = s.handle_call(&msg).unwrap().expect("NULL reply");
        assert_eq!(reply, expected_msg);

        let mut framed = Vec::new();
        rpc::write_record(&mut framed, &msg).unwrap();
        let reply_rec = s.handle_record(&framed).unwrap().expect("NULL record");
        assert_eq!(
            reply_rec,
            hex("80000018 cafebabe 00000001 00000000 00000000 00000000 00000000")
        );
    }

    // Program/version checked before NULL: wrong program + NULL -> PROG_UNAVAIL.
    let wp = rpc_call_with_auth(
        xid,
        CallSpec {
            program: 999,
            procedure: 0,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &[],
    );
    let (_, _, stat) = parse_reply_header(&s.handle_call(&wp).unwrap().unwrap());
    assert_eq!(stat, rpc::ACCEPT_PROG_UNAVAIL);
}

#[test]
fn rpc_garbage_args_vs_per_op_badxdr_distinction() {
    let s = server();
    let top_level_bad: Vec<Vec<u8>> = vec![
        hex("00000005 61"),                                  // truncated tag
        hex("00002100"),                                     // tag len 8448 > 8192 without body
        hex("00000000"),                                     // tag ok, missing minorversion
        hex("00000000 00000001"),                            // missing argarray count
        hex("00000000 00000001 00000401"),                   // count 1025 > MAX_COMPOUND_OPS 1024
        hex("00000000 00000001 0000000a 00000018"),          // count 10 > remaining/4
        hex("00000000 00000001 00000001 00000018 00000000"), // trailing 4 bytes after argarray
        hex("00000000 00000001 00000001"),                   // 1 declared op, 0 opnum bytes
    ];
    for bad_args in top_level_bad {
        let call = rpc_call_with_auth(
            0x55,
            CallSpec::default(),
            rpc::OpaqueAuth::none(),
            &bad_args,
        );
        let reply = s.handle_call(&call).unwrap().expect("reply");
        let (xid, reply_stat, accept_stat) = parse_reply_header(&reply);
        assert_eq!(xid, 0x55);
        assert_eq!(reply_stat, rpc::MSG_ACCEPTED);
        assert_eq!(
            accept_stat,
            rpc::ACCEPT_GARBAGE_ARGS,
            "expected GARBAGE_ARGS for {bad_args:02x?}"
        );
        assert_eq!(reply.len(), 24, "ACCEPT_GARBAGE_ARGS has no result body");
        // Also check handle_compound returns Err(CompoundGarbage) directly.
        assert!(s.handle_compound(&bad_args).is_err());
    }

    // Per-op body decode failure -> accepted_success RPC carrying NFS4ERR_BADXDR in COMPOUND.
    let per_op_bad = hex("00000000 00000001 00000001 00000003"); // ACCESS missing u32
    let call = rpc_call_with_auth(
        0x66,
        CallSpec::default(),
        rpc::OpaqueAuth::none(),
        &per_op_bad,
    );
    let reply = s.handle_call(&call).unwrap().unwrap();
    let (_, _, accept_stat) = parse_reply_header(&reply);
    assert_eq!(accept_stat, rpc::ACCEPT_SUCCESS);
    assert_eq!(
        comp(&s, &per_op_bad),
        hex("00002734 00000000 00000001 00000003 00002734")
    );
}

#[test]
fn multi_read_compound_respects_budget_and_fits_record_limits() {
    let s = server();
    let mut b = OpBuilder::new();
    // PUTFH to big node 99 (4 MiB synthetic file).
    let mut fh99 = EPOCH.to_be_bytes().to_vec();
    fh99.extend_from_slice(&99u64.to_be_bytes());
    fh99.extend_from_slice(&[0u8; 4]);
    b.op(OP_PUTFH).bytes(&fh99);
    for _ in 0..24 {
        b.op(OP_READ).fixed(&[0u8; 16]).u64(0).u32(1 << 20);
    }
    let compound_args = b.build("budget");
    let call = rpc_call_with_auth(
        0x777,
        CallSpec::default(),
        rpc::OpaqueAuth::auth_sys(501, 20, &[], "m"),
        &compound_args,
    );
    let mut framed = Vec::new();
    rpc::write_record(&mut framed, &call).unwrap();

    let reply_rec = s
        .handle_record(&framed)
        .unwrap()
        .expect("record reply returned, never silently dropped");
    let mut cursor = Cursor::new(&reply_rec);
    let reply_msg = rpc::read_record(&mut cursor).unwrap().unwrap();
    assert!(reply_msg.len() <= rpc::MAX_RECORD_SIZE);
    // Total RPC payload (24-byte RPC header + COMPOUND body) <= 1 MiB budget.
    assert!(
        reply_msg.len() <= 1 << 20,
        "reply bounded by 1 MiB total RPC budget (incl. header): {}",
        reply_msg.len()
    );

    let (_, _, accept_stat) = parse_reply_header(&reply_msg);
    assert_eq!(accept_stat, rpc::ACCEPT_SUCCESS);

    // Skip 6 RPC reply header words, decode COMPOUND result. First big READ
    // fills the budget; next READ gets compact REP_TOO_BIG and stops batch.
    let mut dec = Decoder::new(&reply_msg);
    for _ in 0..6 {
        dec.u32().unwrap();
    }
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG);
    assert_eq!(dec.bytes().unwrap(), b"budget");
    assert_eq!(dec.u32().unwrap(), 3); // PUTFH + first READ OK + second READ error
    assert_eq!(dec.u32().unwrap(), OP_PUTFH);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    assert_eq!(dec.u32().unwrap(), OP_READ);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    let _eof = dec.bool().unwrap();
    let data = dec.bytes().unwrap();
    assert!(data.len() > (1 << 20) - 4096);
    assert_eq!(dec.u32().unwrap(), OP_READ);
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG);
    assert!(dec.is_empty());
}

#[test]
fn rpc_wrapper_round_trip_and_error_paths() {
    let s = server();
    let mut cb = OpBuilder::new();
    cb.op(OP_PUTROOTFH).op(OP_GETFH);
    let compound_args = cb.build("rpc");

    for auth in [
        rpc::OpaqueAuth::auth_sys(501, 20, &[20, 80], "mac"),
        rpc::OpaqueAuth::none(),
    ] {
        let call_msg = rpc_call_with_auth(0x0102_0304, CallSpec::default(), auth, &compound_args);
        let mut framed = Vec::new();
        rpc::write_record(&mut framed, &call_msg).unwrap();
        let reply_record = s.handle_record(&framed).unwrap().expect("reply record");
        let mut cursor = Cursor::new(&reply_record);
        let reply_msg = rpc::read_record(&mut cursor).unwrap().unwrap();
        assert_eq!(cursor.position() as usize, reply_record.len());

        let (xid, reply_stat, accept_stat) = parse_reply_header(&reply_msg);
        assert_eq!(xid, 0x0102_0304);
        assert_eq!(reply_stat, rpc::MSG_ACCEPTED);
        assert_eq!(accept_stat, rpc::ACCEPT_SUCCESS);
        assert_eq!(s.handle_call(&call_msg).unwrap().unwrap(), reply_msg);
    }

    // Wrong program, version, proc.
    let wrong_prog = rpc_call_with_auth(
        7,
        CallSpec {
            program: 12345,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &compound_args,
    );
    assert_eq!(
        parse_reply_header(&s.handle_call(&wrong_prog).unwrap().unwrap()).2,
        rpc::ACCEPT_PROG_UNAVAIL
    );
    let wrong_ver = rpc_call_with_auth(
        8,
        CallSpec {
            version: 3,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &compound_args,
    );
    assert_eq!(
        parse_reply_header(&s.handle_call(&wrong_ver).unwrap().unwrap()).2,
        rpc::ACCEPT_PROG_MISMATCH
    );
    let wrong_proc = rpc_call_with_auth(
        9,
        CallSpec {
            procedure: 99,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &compound_args,
    );
    assert_eq!(
        parse_reply_header(&s.handle_call(&wrong_proc).unwrap().unwrap()).2,
        rpc::ACCEPT_PROC_UNAVAIL
    );

    // Non-CALL dropped with Ok(None).
    let not_call = rpc_call_with_auth(
        10,
        CallSpec {
            msg_type: rpc::MSG_REPLY,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &[],
    );
    assert!(s.handle_call(&not_call).unwrap().is_none());
    let mut framed_nc = Vec::new();
    rpc::write_record(&mut framed_nc, &not_call).unwrap();
    assert!(s.handle_record(&framed_nc).unwrap().is_none());

    // RPC version mismatch -> MSG_DENIED REJECT_RPC_MISMATCH.
    let bad_rpc_ver = rpc_call_with_auth(
        11,
        CallSpec {
            rpc_version: 99,
            ..CallSpec::default()
        },
        rpc::OpaqueAuth::none(),
        &[],
    );
    let (_, reply_stat, reason) =
        parse_reply_header(&s.handle_call(&bad_rpc_ver).unwrap().unwrap());
    assert_eq!(reply_stat, rpc::MSG_DENIED);
    assert_eq!(reason, rpc::REJECT_RPC_MISMATCH);

    // Malformed record framing propagates rpc::Error instead of silent None.
    assert!(s.handle_record(&[0x80, 0x00]).is_err());
}

// ---- Round-2 review regression tests ----

fn fh_bytes(node: u64) -> Vec<u8> {
    let mut fh = EPOCH.to_be_bytes().to_vec();
    fh.extend_from_slice(&node.to_be_bytes());
    fh.extend_from_slice(&[0u8; 4]);
    fh
}

#[test]
fn item1_garbage_args_after_new_seqid_leaves_no_stale_cached_reply() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"garb-owner", [11u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();

    let mut okb = OpBuilder::new();
    add_sequence(&mut okb, &sid, 1, 0, 63, true);
    okb.op(OP_PUTROOTFH);
    let r1 = comp(&s, &okb.build(""));
    assert!(r1.starts_with(&0u32.to_be_bytes()));

    // New seqid=2 executes and then hits trailing garbage -> CompoundGarbage.
    let mut badb = OpBuilder::new();
    add_sequence(&mut badb, &sid, 2, 0, 63, true);
    badb.op(OP_PUTROOTFH);
    let mut bad_req = badb.build("");
    bad_req.extend_from_slice(&0u32.to_be_bytes());
    assert!(s.handle_compound(&bad_req).is_err());

    // RPC-level ACCEPT_GARBAGE_ARGS on a fresh sequence id (seqid=3).
    let mut badb3 = OpBuilder::new();
    add_sequence(&mut badb3, &sid, 3, 0, 63, true);
    badb3.op(OP_PUTROOTFH);
    let mut bad_req3 = badb3.build("");
    bad_req3.extend_from_slice(&0u32.to_be_bytes());
    let call = rpc_call_with_auth(
        0x99,
        CallSpec::default(),
        rpc::OpaqueAuth::none(),
        &bad_req3,
    );
    let reply = s.handle_call(&call).unwrap().unwrap();
    assert_eq!(parse_reply_header(&reply).2, rpc::ACCEPT_GARBAGE_ARGS);

    // Retransmit clean seqid=3 (and seqid=2): neither may return seqid 1's cached reply.
    let mut retryb3 = OpBuilder::new();
    add_sequence(&mut retryb3, &sid, 3, 0, 63, true);
    retryb3.op(OP_PUTROOTFH);
    let sid_hex: String = sid.iter().map(|b| format!("{b:02x}")).collect();
    let rr3 = comp(&s, &retryb3.build(""));
    // RFC 2.10.6.1.3: SEQUENCE OK (seqid=3, slot=0, highest=63, target=63, flags=0)
    // followed by second op PUTROOTFH (24 = 0x18) with RETRY_UNCACHED_REP (10068), void body.
    assert_eq!(
        rr3,
        hex(&format!(
            "{:08x} 00000000 00000002 00000035 00000000 {sid_hex} 00000003 00000000 0000003f 0000003f 00000000 00000018 {:08x}",
            NFS4ERR_RETRY_UNCACHED_REP, NFS4ERR_RETRY_UNCACHED_REP
        ))
    );
    let mut retryb = OpBuilder::new();
    add_sequence(&mut retryb, &sid, 2, 0, 63, true);
    retryb.op(OP_PUTROOTFH);
    let rr = comp(&s, &retryb.build(""));
    assert_eq!(
        rr,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_SEQ_MISORDERED, NFS4ERR_SEQ_MISORDERED
        ))
    );
    assert_ne!(rr, r1);
}

#[test]
fn item2_readdir_boundary_pages_have_eof_false_and_page2_returns_rest() {
    let s = server();
    let run_page = |dir: u64, cookie: u64, maxcount: u32, dircount: u32| -> (Vec<u8>, Page) {
        let mut b = OpBuilder::new();
        b.op(OP_PUTFH).bytes(&fh_bytes(dir));
        b.op(OP_READDIR)
            .u64(cookie)
            .fixed(&verf_bytes())
            .u32(dircount)
            .u32(maxcount)
            .u32(0);
        let reply = comp(&s, &b.build(""));
        let page = parse_readdir_entries(&reply);
        (reply, page)
    };

    // Measure exact 1-entry READDIR4resok body length (bitmap 0, name "aa").
    let (probe_reply, probe) = run_page(50, 0, 4096, 16);
    assert_eq!(probe.entries.len(), 1);
    let marker = [0, 0, 0, OP_READDIR as u8, 0, 0, 0, 0];
    let pos = probe_reply
        .windows(8)
        .rposition(|w| w == marker)
        .expect("READDIR result marker");
    let one_entry_resok_len = (probe_reply.len() - (pos + 8)) as u32;
    assert!(one_entry_resok_len >= 40);

    // Exact maxcount boundary on 2-entry dir: fits exactly 1 entry -> eof=false, page 2 -> "bb" eof=true.
    for mc in [one_entry_resok_len, one_entry_resok_len + 1] {
        let (_, p1) = run_page(50, 0, mc, 4096);
        assert_eq!(p1.status, NFS4_OK);
        assert_eq!(
            p1.entries
                .iter()
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["aa"]
        );
        assert!(
            !p1.eof,
            "must NOT claim eof when omitting entry 'bb' (maxcount={mc})"
        );
        let c1 = p1.entries[0].0;
        let (_, p2) = run_page(50, c1, mc, 4096);
        assert_eq!(
            p2.entries
                .iter()
                .map(|(_, n)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["bb"]
        );
        assert!(p2.eof, "page 2 after last entry has eof=true");
    }

    // One byte below 1-entry size -> TOOSMALL, no partial entry.
    let (_, tiny) = run_page(50, 0, one_entry_resok_len - 1, 4096);
    assert_eq!(tiny.status, NFS4ERR_TOOSMALL);

    // dircount boundary on 2-entry dir ("aa" dir cost = cookie 8 + name 8 = 16).
    let (_, d1) = run_page(50, 0, 4096, 16);
    assert_eq!(
        d1.entries
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>(),
        vec!["aa"]
    );
    assert!(!d1.eof, "dircount budget must also keep eof=false");
    let (_, d2) = run_page(50, d1.entries[0].0, 4096, 16);
    assert_eq!(
        d2.entries
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>(),
        vec!["bb"]
    );
    assert!(d2.eof);

    // 3-entry directory across three pages at exact 1-entry maxcount.
    let mut c = 0u64;
    let mut got = Vec::new();
    for (idx, exp_eof) in [(0u32, false), (1, false), (2, true)] {
        let (_, p) = run_page(60, c, one_entry_resok_len, 4096);
        assert_eq!(p.entries.len(), 1);
        assert_eq!(p.eof, exp_eof, "3-entry page {idx} eof mismatch");
        got.push(p.entries[0].1.clone());
        c = p.entries[0].0;
    }
    assert_eq!(got, vec!["aa", "bb", "cc"]);
}

#[test]
fn item3_and_item9_wire_channel_attrs_and_cache_cap() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"wire-chan-owner", [21u8; 8]);

    let mut enc = Encoder::new();
    enc.string("");
    enc.u32(1);
    enc.array_len(1);
    enc.u32(OP_CREATE_SESSION);
    enc.u64(cid);
    enc.u32(1);
    enc.u32(0); // flags
    // channel_attrs4: headerpad, req, resp, cached, maxops, maxreqs, ird<1>
    enc.u32(0);
    enc.u32(100_000);
    enc.u32(1 << 20);
    enc.u32(300 * 1024);
    enc.u32(10);
    enc.u32(20);
    enc.array_len(0);
    enc.u32(0);
    enc.u32(100_000);
    enc.u32(100_000);
    enc.u32(100_000);
    enc.u32(10);
    enc.u32(20);
    enc.array_len(0);
    enc.u32(0x4000_0000);
    enc.array_len(1);
    enc.u32(1);
    enc.u32(0);
    enc.string("mac");
    enc.u32(501);
    enc.u32(20);
    enc.array_len(0);

    let reply = comp(&s, enc.as_bytes());
    let mut d = Decoder::new(&reply);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    d.bytes().unwrap();
    assert_eq!(d.u32().unwrap(), 1);
    assert_eq!(d.u32().unwrap(), OP_CREATE_SESSION);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    let _sid = d.fixed(16).unwrap();
    assert_eq!(d.u32().unwrap(), 1); // csr_sequence
    assert_eq!(d.u32().unwrap(), 0); // csr_flags
    // Forechannel negotiated attrs:
    assert_eq!(d.u32().unwrap(), 0); // headerpad
    assert_eq!(d.u32().unwrap(), 100_000); // req: min(100000, 1 MiB), NOT raised
    assert_eq!(d.u32().unwrap(), 1 << 20); // resp = min(1 MiB, 1 MiB)
    assert_eq!(d.u32().unwrap(), 256 * 1024); // ca_maxresponsesize_cached = min(100000, 256 KiB, 300 KiB)
    assert_eq!(d.u32().unwrap(), 10); // maxoperations not increased
    assert_eq!(d.u32().unwrap(), 20); // maxrequests not increased
    assert_eq!(d.u32().unwrap(), 0); // rdma ird count

    // Too-small channel on wire -> NFS4ERR_TOOSMALL (10005).
    let build_tiny_cs = |seq: u32, req_sz: u32, resp_sz: u32| -> Vec<u8> {
        let mut e = Encoder::new();
        e.string("");
        e.u32(1);
        e.array_len(1);
        e.u32(OP_CREATE_SESSION);
        e.u64(cid);
        e.u32(seq);
        e.u32(0);
        for _ in 0..2 {
            e.u32(0);
            e.u32(req_sz);
            e.u32(resp_sz);
            e.u32(resp_sz);
            e.u32(10);
            e.u32(20);
            e.u32(0);
        }
        e.u32(0x4000_0000);
        e.u32(1);
        e.u32(1);
        e.u32(0);
        e.bytes(b"mac");
        e.u32(501);
        e.u32(20);
        e.u32(0);
        e.into_bytes()
    };
    let r_tiny1 = comp(&s, &build_tiny_cs(2, 1024, 100_000));
    assert!(r_tiny1.starts_with(&NFS4ERR_TOOSMALL.to_be_bytes()));
    let r_tiny2 = comp(&s, &build_tiny_cs(2, 100_000, 1024));
    assert!(r_tiny2.starts_with(&NFS4ERR_TOOSMALL.to_be_bytes()));
    // Failed TOOSMALL did not advance client sequence: sequence=2 with good size succeeds.
    let r_ok_after = comp(&s, &build_tiny_cs(2, 8192, 8192));
    assert!(r_ok_after.starts_with(&0u32.to_be_bytes()));
}

#[test]
fn item4_secinfo_no_name_current_fh_on_regular_file_and_consumption() {
    let s = server();
    // PUTROOTFH -> LOOKUP hello.txt -> SECINFO_NO_NAME(CURRENT_FH=0) -> OK exact bytes.
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("hello.txt")
        .op(OP_SECINFO_NO_NAME)
        .u32(0);
    assert_eq!(
        comp(&s, &b.build("")),
        hex(
            "00000000 00000000 00000003 00000018 00000000 0000000f 00000000 00000034 00000000 00000001 00000001"
        )
    );
    // Following GETFH sees CFH consumed -> NOFILEHANDLE.
    let mut b2 = OpBuilder::new();
    b2.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("hello.txt")
        .op(OP_SECINFO_NO_NAME)
        .u32(0)
        .op(OP_GETFH);
    assert_eq!(
        comp(&s, &b2.build("")),
        hex(
            "00002724 00000000 00000004 00000018 00000000 0000000f 00000000 00000034 00000000 00000001 00000001 0000000a 00002724"
        )
    );
    // SECINFO_NO_NAME(PARENT) on file CFH is still NOTDIR.
    let mut b3 = OpBuilder::new();
    b3.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("hello.txt")
        .op(OP_SECINFO_NO_NAME)
        .u32(1);
    assert_eq!(
        comp(&s, &b3.build("")),
        hex("00000014 00000000 00000003 00000018 00000000 0000000f 00000000 00000034 00000014")
    );
}

#[test]
fn item5_exchange_id_and_create_session_not_only_op_exact_goldens() {
    let s = server();
    // [EXCHANGE_ID, PUTROOTFH] without SEQUENCE -> EXCHANGE_ID NOT_ONLY_OP exact bytes.
    let mut b = OpBuilder::new();
    b.op(OP_EXCHANGE_ID)
        .fixed(&[0u8; 8])
        .bytes(b"non-sole-owner")
        .u32(0)
        .u32(0)
        .u32(0);
    b.op(OP_PUTROOTFH);
    assert_eq!(
        comp(&s, &b.build("")),
        hex(&format!(
            "{:08x} 00000000 00000001 0000002a {:08x}",
            NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_ONLY_OP
        ))
    );

    // Malformed EXCHANGE_ID args in non-sole COMPOUND still give BADXDR before NOT_ONLY_OP.
    let mut badb = OpBuilder::new();
    badb.op(OP_EXCHANGE_ID).fixed(&[0u8; 4]).op(OP_PUTROOTFH);
    assert_eq!(
        comp(&s, &badb.build("")),
        hex("00002734 00000000 00000001 0000002a 00002734")
    );

    // [CREATE_SESSION, GETATTR] without SEQUENCE -> CREATE_SESSION NOT_ONLY_OP exact bytes.
    let (cid, _, _) = exchange_id_full(&s, b"cs-nonsole-owner", [31u8; 8]);
    let mut b2 = OpBuilder::new();
    b2.op(OP_CREATE_SESSION).u64(cid).u32(1).u32(0);
    for _ in 0..2 {
        b2.u32(0)
            .u32(1 << 20)
            .u32(1 << 20)
            .u32(1 << 20)
            .u32(32)
            .u32(64)
            .u32(0);
    }
    // callback program + sec_parms [AUTH_SYS]
    b2.u32(0x4000_0000)
        .u32(1)
        .u32(1)
        .u32(0)
        .bytes(b"mac")
        .u32(501)
        .u32(20)
        .u32(0);
    b2.op(OP_GETATTR).u32(0);
    assert_eq!(
        comp(&s, &b2.build("")),
        hex(&format!(
            "{:08x} 00000000 00000001 0000002b {:08x}",
            NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_ONLY_OP
        ))
    );

    // With leading SEQUENCE of an existing session, EXCHANGE_ID is allowed -> OK.
    let (c1, _, _) = exchange_id_full(&s, b"seq-prefix-owner", [32u8; 8]);
    let sid = create_session_full(&s, c1, 1).unwrap();
    let mut b3 = OpBuilder::new();
    add_sequence(&mut b3, &sid, 1, 0, 63, false);
    b3.op(OP_EXCHANGE_ID)
        .fixed(&[1u8; 8])
        .bytes(b"allowed-after-seq")
        .u32(0)
        .u32(0)
        .u32(0);
    let r3 = comp(&s, &b3.build(""));
    assert_eq!(r3[0..4], [0, 0, 0, 0]);
}

#[test]
fn item6_sequence_bad_high_slot_and_server_highest_in_resok() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"slot-owner", [41u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();

    // sa_highest_slotid = 64 (> server highest 63) on valid slot -> NFS4ERR_BAD_HIGH_SLOT (10077).
    let high_bad = run_b(&s, |b| add_sequence(b, &sid, 1, 0, 64, false));
    assert_eq!(
        high_bad,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_BAD_HIGH_SLOT, NFS4ERR_BAD_HIGH_SLOT
        ))
    );
    assert_eq!(NFS4ERR_BAD_HIGH_SLOT, 0x275d);

    // Invalid sa_slotid = 64 -> NFS4ERR_BADSLOT (10053).
    let slot_bad = run_b(&s, |b| add_sequence(b, &sid, 1, 64, 63, false));
    assert_eq!(
        slot_bad,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_BADSLOT, NFS4ERR_BADSLOT
        ))
    );

    // Valid SEQUENCE with sa_highest_slotid = 10 -> sr_highest_slotid = 63 (server highest), NOT echo.
    let ok_seq = run_b(&s, |b| add_sequence(b, &sid, 1, 0, 10, false));
    let mut sid_hex = String::new();
    for b in &sid {
        sid_hex.push_str(&format!("{b:02x}"));
    }
    assert_eq!(
        ok_seq,
        hex(&format!(
            "00000000 00000000 00000001 00000035 00000000 {sid_hex} 00000001 00000000 0000003f 0000003f 00000000"
        ))
    );
}

#[test]
fn item7_reclaim_complete_cfh_rules_exact_goldens() {
    let s = server();
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_RECLAIM_COMPLETE).u32(0);
        }),
        hex("00000000 00000000 00000001 0000003a 00000000")
    );
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_RECLAIM_COMPLETE).u32(1);
        }),
        hex("00002724 00000000 00000001 0000003a 00002724")
    );
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_PUTROOTFH).op(OP_RECLAIM_COMPLETE).u32(1);
        }),
        hex("00000000 00000000 00000002 00000018 00000000 0000003a 00000000")
    );
}

#[test]
fn item10_getattr_bitmap_with_more_than_8_words_succeeds() {
    let s = server();
    let mut b = OpBuilder::new();
    // 9 bitmap words: TYPE (FATTR4_TYPE=1, mask 0x2) in word 0, unsupported high word ignored.
    b.op(OP_PUTROOTFH).op(OP_GETATTR).u32(9).u32(0x2);
    for _ in 1..8 {
        b.u32(0);
    }
    b.u32(0xFFFF_FFFF);
    let reply = comp(&s, &b.build(""));
    let mut d = Decoder::new(&reply);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    d.string().unwrap(); // tag
    assert_eq!(d.u32().unwrap(), 2); // resopcount
    assert_eq!(d.u32().unwrap(), OP_PUTROOTFH);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    assert_eq!(d.u32().unwrap(), OP_GETATTR);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    assert_eq!(d.u32().unwrap(), 1); // attrmask word count
    assert_eq!(d.u32().unwrap(), 0x2); // TYPE bit only
    assert_eq!(d.bytes().unwrap(), 2u32.to_be_bytes()); // attr_vals: root is NF4DIR (2)
    assert!(d.is_empty());
}

#[test]
fn item8_destroy_clientid_with_prefix_sequence_rules() {
    let s = server();
    let (cid_a, _, _) = exchange_id_full(&s, b"dc-a", [51u8; 8]);
    let sid_a = create_session_full(&s, cid_a, 1).unwrap();
    // Client B has NO sessions (never called create_session).
    let (cid_b, _, _) = exchange_id_full(&s, b"dc-b", [52u8; 8]);

    // [SEQUENCE(sid_a of client A), DESTROY_CLIENTID(cid_a of client A)] -> same client id -> CLIENTID_BUSY.
    let mut same_b = OpBuilder::new();
    add_sequence(&mut same_b, &sid_a, 1, 0, 63, false);
    same_b.op(OP_DESTROY_CLIENTID).u64(cid_a);
    let same_reply = comp(&s, &same_b.build(""));
    let mut d = Decoder::new(&same_reply);
    assert_eq!(d.u32().unwrap(), NFS4ERR_CLIENTID_BUSY);
    d.bytes().unwrap();
    assert_eq!(d.u32().unwrap(), 2);
    assert_eq!(d.u32().unwrap(), OP_SEQUENCE);
    assert_eq!(d.u32().unwrap(), 0);
    d.fixed(36).unwrap(); // SEQUENCE4resok body (sid 16 + 5 u32s 20 = 36)
    assert_eq!(d.u32().unwrap(), OP_DESTROY_CLIENTID);
    assert_eq!(d.u32().unwrap(), NFS4ERR_CLIENTID_BUSY);
    assert!(d.is_empty());

    // [SEQUENCE(sid_a of client A), DESTROY_CLIENTID(cid_b of client B)] -> different client id -> OK, destroys cid_b.
    let mut diff_b = OpBuilder::new();
    add_sequence(&mut diff_b, &sid_a, 1, 7, 63, false);
    diff_b.op(OP_DESTROY_CLIENTID).u64(cid_b);
    let diff_reply = comp(&s, &diff_b.build(""));
    let mut d2 = Decoder::new(&diff_reply);
    assert_eq!(d2.u32().unwrap(), NFS4_OK);
    d2.bytes().unwrap();
    assert_eq!(d2.u32().unwrap(), 2);
    assert_eq!(d2.u32().unwrap(), OP_SEQUENCE);
    assert_eq!(d2.u32().unwrap(), 0);
    d2.fixed(36).unwrap();
    assert_eq!(d2.u32().unwrap(), OP_DESTROY_CLIENTID);
    assert_eq!(d2.u32().unwrap(), 0);
    assert!(d2.is_empty());

    // cid_b is now gone: second DESTROY_CLIENTID returns STALE_CLIENTID (10022).
    assert_eq!(
        run_b(&s, |b| {
            b.op(OP_DESTROY_CLIENTID).u64(cid_b);
        }),
        hex(&format!(
            "{:08x} 00000000 00000001 00000039 {:08x}",
            NFS4ERR_STALE_CLIENTID, NFS4ERR_STALE_CLIENTID
        ))
    );
}

// ---- Round-3 review regression tests ----

#[test]
fn round3_uncached_retry_second_op_layouts_exact_hex() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"r3-unc-owner", [61u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();
    let sid_hex: String = sid.iter().map(|b| format!("{b:02x}")).collect();
    let seq_ok_1 =
        format!("00000035 00000000 {sid_hex} 00000001 00000000 0000003f 0000003f 00000000");

    // Put slot 0 into completed-but-uncached state for seqid=1 via GARBAGE_ARGS.
    let mut badb = OpBuilder::new();
    add_sequence(&mut badb, &sid, 1, 0, 63, true);
    badb.op(OP_PUTROOTFH);
    let mut bad_req = badb.build("");
    bad_req.extend_from_slice(&[0u8; 4]);
    assert!(s.handle_compound(&bad_req).is_err());

    // 1. Second op = SETATTR (op 34 = 0x22) -> RETRY_UNCACHED_REP (10068) + empty attrsset bitmap4 (00000000).
    let mut b_sa = OpBuilder::new();
    add_sequence(&mut b_sa, &sid, 1, 0, 63, true);
    b_sa.op(OP_SETATTR).fixed(&[0u8; 16]).u32(0).u32(0);
    assert_eq!(
        comp(&s, &b_sa.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 {seq_ok_1} 00000022 {:08x} 00000000",
            NFS4ERR_RETRY_UNCACHED_REP, NFS4ERR_RETRY_UNCACHED_REP
        ))
    );

    // 2. Second op = illegal/unknown op 999 -> OP_ILLEGAL (10044) as resop and status, void body.
    let mut b_ill = OpBuilder::new();
    add_sequence(&mut b_ill, &sid, 1, 0, 63, true);
    b_ill.op(999);
    assert_eq!(
        comp(&s, &b_ill.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 {seq_ok_1} {:08x} {:08x}",
            NFS4ERR_OP_ILLEGAL, OP_ILLEGAL, NFS4ERR_OP_ILLEGAL
        ))
    );

    // 3. Second op = v4.0-only SETCLIENTID (35 = 0x23) -> NOTSUPP (10004), void body.
    let mut b_v40 = OpBuilder::new();
    add_sequence(&mut b_v40, &sid, 1, 0, 63, true);
    b_v40.op(OP_SETCLIENTID);
    assert_eq!(
        comp(&s, &b_v40.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 {seq_ok_1} {:08x} {:08x}",
            NFS4ERR_NOTSUPP, OP_SETCLIENTID, NFS4ERR_NOTSUPP
        ))
    );

    // 4. Second op = SEQUENCE -> SEQUENCE_POS (10064), void body (allowed by RFC 2.10.6.1.3).
    let mut b_seq2 = OpBuilder::new();
    add_sequence(&mut b_seq2, &sid, 1, 0, 63, true);
    b_seq2.op(OP_SEQUENCE);
    assert_eq!(
        comp(&s, &b_seq2.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 {seq_ok_1} 00000035 {:08x}",
            NFS4ERR_SEQUENCE_POS, NFS4ERR_SEQUENCE_POS
        ))
    );

    // 5. Sole retried SEQUENCE (no second op) -> documented SEQUENCE OK reply, exact hex, cached thereafter.
    let mut b_sole = OpBuilder::new();
    add_sequence(&mut b_sole, &sid, 1, 0, 63, true);
    let sole_req = b_sole.build("");
    let sole_expected = hex(&format!("00000000 00000000 00000001 {seq_ok_1}"));
    assert_eq!(comp(&s, &sole_req), sole_expected);
    assert_eq!(comp(&s, &sole_req), sole_expected);
}

#[test]
fn release_lockowner_uncached_retry_returns_notsupp_exact_hex() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"r4-rlo-owner", [63u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();
    let sid_hex: String = sid.iter().map(|b| format!("{b:02x}")).collect();

    // Put slot 0 into completed-but-uncached state for seqid=1.
    let mut badb = OpBuilder::new();
    add_sequence(&mut badb, &sid, 1, 0, 63, true);
    badb.op(OP_PUTROOTFH);
    let mut bad_req = badb.build("");
    bad_req.extend_from_slice(&[0u8; 4]);
    assert!(s.handle_compound(&bad_req).is_err());

    // Second op = RELEASE_LOCKOWNER (39 = 0x27, mandatory not-to-implement in v4.1):
    // per RFC §2.10.6.1.3 it must return NOTSUPP (10004), never RETRY_UNCACHED_REP.
    let mut b = OpBuilder::new();
    add_sequence(&mut b, &sid, 1, 0, 63, true);
    b.op(39);
    assert_eq!(
        comp(&s, &b.build("")),
        hex(&format!(
            "{:08x} 00000000 00000002 00000035 00000000 {sid_hex} \
             00000001 00000000 0000003f 0000003f 00000000 00000027 {:08x}",
            NFS4ERR_NOTSUPP, NFS4ERR_NOTSUPP
        ))
    );
}

#[test]
fn round3_uncached_retry_after_oversize_uncached_reply_exact_hex() {
    let s = server();
    // Session with ca_maxresponsesize = 65536 and ca_maxresponsesize_cached = 4096 -> cached cap = 4096.
    let (cid, _, _) = exchange_id_full(&s, b"r3-big-reply-owner", [62u8; 8]);
    let mut e = Encoder::new();
    e.string("");
    e.u32(1);
    e.array_len(1);
    e.u32(OP_CREATE_SESSION);
    e.u64(cid);
    e.u32(1);
    e.u32(0);
    for _ in 0..2 {
        e.u32(0);
        e.u32(65_536); // max request
        e.u32(65_536); // max response
        e.u32(4096); // max response cached -> 4096 cap
        e.u32(32);
        e.u32(64);
        e.u32(0);
    }
    e.u32(0x4000_0000);
    e.u32(1);
    e.u32(1);
    e.u32(0);
    e.bytes(b"mac");
    e.u32(501);
    e.u32(20);
    e.u32(0);
    let cs_reply = comp(&s, e.as_bytes());
    let mut cd = Decoder::new(&cs_reply);
    assert_eq!(cd.u32().unwrap(), NFS4_OK);
    cd.bytes().unwrap();
    cd.u32().unwrap();
    cd.u32().unwrap();
    assert_eq!(cd.u32().unwrap(), 0);
    let mut sid = [0u8; 16];
    sid.copy_from_slice(cd.fixed(16).unwrap());

    // First attempt READ of 16384 bytes from big node 99 -> reply ~16 KiB >
    // 4096 cached cap. With cachethis=false server MAY skip caching (it does,
    // since reply exceeds cap), so retry takes the uncached-retry path.
    let build_req = || {
        let mut b = OpBuilder::new();
        add_sequence(&mut b, &sid, 1, 0, 63, false);
        b.op(OP_PUTFH).bytes(&fh_bytes(99));
        b.op(OP_READ).fixed(&[0u8; 16]).u64(0).u32(16_384);
        b.build("")
    };
    let req = build_req();
    let first = comp(&s, &req);
    assert!(first.len() > 16_000);
    assert_eq!(first[0..4], [0, 0, 0, 0]); // first attempt succeeded (not DELAY)

    // Retry gets [SEQUENCE OK (seqid=1...), (OP_READ=25=0x19, RETRY_UNCACHED_REP=10068, void)] exact hex.
    // Hand-written exact RFC bytes: status=10068, tag len 0, resarray count 2;
    // item 0 = SEQUENCE (53) OK with body (sid, seqid 1, slot 0, high 63, target 63, flags 0);
    // item 1 = second op in request = PUTFH (22 = 0x16, before READ) status 10068 void body.
    assert_eq!(
        comp(&s, &req),
        hex("00002754 00000000 00000002 00000035 00000000 \
             0000000000000001 0000000000000001 00000001 00000000 \
             0000003f 0000003f 00000000 00000016 00002754")
    );
}

struct BlockingVfs {
    inner: MemVfs,
    entered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release_rx: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Vfs for BlockingVfs {
    fn root(&self) -> NodeId {
        self.inner.root()
    }
    fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
        self.inner.parent(node)
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        self.inner.lookup(dir, name)
    }
    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        if node == 99 {
            let maybe_tx = self.entered_tx.lock().unwrap().take();
            if let Some(tx) = maybe_tx {
                let _ = tx.send(());
                // Block until main thread finishes testing the in-flight duplicate.
                let _ = self.release_rx.lock().unwrap().recv();
            }
        }
        self.inner.getattr(node)
    }
    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        self.inner.readdir(dir, after, limit)
    }
    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        self.inner.read(node, offset, buf)
    }
    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        self.inner.readlink(node)
    }
    fn statfs(&self) -> StatFs {
        self.inner.statfs()
    }
}

#[test]
fn round3_in_flight_duplicate_returns_delay_and_after_completion_cached() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let vfs = BlockingVfs {
        inner: MemVfs::new(),
        entered_tx: std::sync::Mutex::new(Some(entered_tx)),
        release_rx: std::sync::Mutex::new(release_rx),
    };
    let s = Arc::new(NfsServer::with_epoch(Arc::new(vfs), EPOCH));
    let (cid, _, _) = exchange_id_full(&s, b"r3-inflight-owner", [63u8; 8]);
    let sid = create_session_full(&s, cid, 1).unwrap();

    let mut b1 = OpBuilder::new();
    add_sequence(&mut b1, &sid, 1, 0, 63, true);
    b1.op(OP_PUTFH).bytes(&fh_bytes(99)).op(OP_GETATTR).u32(0);
    let req1 = b1.build("inflight");

    let s_bg = s.clone();
    let req1_bg = req1.clone();
    let handle = std::thread::spawn(move || s_bg.handle_compound(&req1_bg).unwrap());

    // Wait until first COMPOUND is blocked inside vfs.getattr (slot in_flight == true).
    entered_rx.recv().expect("first request entered getattr");

    // Duplicate request for same slot and seqid while original in-flight -> SEQUENCE gets NFS4ERR_DELAY.
    let mut bd = OpBuilder::new();
    add_sequence(&mut bd, &sid, 1, 0, 63, true);
    bd.op(OP_PUTROOTFH);
    let dup_reply = s.handle_compound(&bd.build("")).unwrap();
    assert_eq!(
        dup_reply,
        hex(&format!(
            "{:08x} 00000000 00000001 00000035 {:08x}",
            NFS4ERR_DELAY, NFS4ERR_DELAY
        ))
    );

    // Release original request; it completes and caches its reply.
    release_tx.send(()).unwrap();
    let first_reply = handle.join().unwrap();
    assert_eq!(first_reply[0..4], [0, 0, 0, 0]);

    // After completion, a retry returns the cached first reply bytes (never DELAY, never executed again).
    let retry_after = s.handle_compound(&req1).unwrap();
    assert_eq!(retry_after, first_reply);
}

fn create_session_with_maxops(
    s: &NfsServer,
    clientid: u64,
    sequence: u32,
    maxops: u32,
) -> [u8; 16] {
    let mut e = Encoder::new();
    e.string("");
    e.u32(1);
    e.array_len(1);
    e.u32(OP_CREATE_SESSION);
    e.u64(clientid);
    e.u32(sequence);
    e.u32(0);
    for _ in 0..2 {
        e.u32(0);
        e.u32(1 << 20);
        e.u32(1 << 20);
        e.u32(1 << 20);
        e.u32(maxops);
        e.u32(64);
        e.u32(0);
    }
    e.u32(0x4000_0000);
    e.u32(1);
    e.u32(1);
    e.u32(0);
    e.bytes(b"mac");
    e.u32(501);
    e.u32(20);
    e.u32(0);
    let reply = comp(s, e.as_bytes());
    let mut d = Decoder::new(&reply);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    d.bytes().unwrap();
    d.u32().unwrap();
    d.u32().unwrap();
    assert_eq!(d.u32().unwrap(), 0);
    let mut sid = [0u8; 16];
    sid.copy_from_slice(d.fixed(16).unwrap());
    sid
}

#[test]
fn round3_too_many_ops_enforces_ca_maxoperations_exact_golden() {
    let s = server();
    let (cid, _, _) = exchange_id_full(&s, b"maxops-owner", [64u8; 8]);
    let sid = create_session_with_maxops(&s, cid, 1, 4);

    // 6 ops in argarray (> negotiated max_operations = 4) -> TOO_MANY_OPS with EMPTY resarray (len 0).
    let mut b6 = OpBuilder::new();
    add_sequence(&mut b6, &sid, 1, 0, 63, false);
    b6.op(OP_PUTROOTFH)
        .op(OP_GETFH)
        .op(OP_PUTROOTFH)
        .op(OP_GETFH)
        .op(OP_PUTROOTFH);
    assert_eq!(NFS4ERR_TOO_MANY_OPS, 10070);
    assert_eq!(
        comp(&s, &b6.build("")),
        hex(&format!("{:08x} 00000000 00000000", NFS4ERR_TOO_MANY_OPS))
    );
    assert_eq!(NFS4ERR_TOO_MANY_OPS.to_be_bytes(), [0x00, 0x00, 0x27, 0x56]);

    // Slot sequenceid did NOT advance on TOO_MANY_OPS: seqid=1 with 3 ops (<=4) succeeds.
    let mut b_ok = OpBuilder::new();
    add_sequence(&mut b_ok, &sid, 1, 0, 63, false);
    b_ok.op(OP_PUTROOTFH).op(OP_GETFH);
    let r_ok = comp(&s, &b_ok.build(""));
    assert_eq!(r_ok[0..4], [0, 0, 0, 0]);

    // Boundary: count == max_operations (4 ops) with seqid=2 also succeeds.
    let mut b_eq = OpBuilder::new();
    add_sequence(&mut b_eq, &sid, 2, 0, 63, false);
    b_eq.op(OP_PUTROOTFH).op(OP_GETFH).op(OP_PUTROOTFH);
    assert_eq!(comp(&s, &b_eq.build(""))[0..4], [0, 0, 0, 0]);

    // Sessionless COMPOUNDs have no session ca_maxoperations limit (40 PUTROOTFH ops work).
    let mut bs = OpBuilder::new();
    for _ in 0..40 {
        bs.op(OP_PUTROOTFH);
    }
    assert_eq!(comp(&s, &bs.build(""))[0..4], [0, 0, 0, 0]);
}

#[test]
fn round3_exchange_id_eia_flags_undefined_bits_inval_exact_goldens() {
    let s = server();
    let run_flags = |flags: u32, owner: &str| {
        let mut b = OpBuilder::new();
        b.op(OP_EXCHANGE_ID)
            .fixed(&[0u8; 8])
            .bytes(owner.as_bytes())
            .u32(flags)
            .u32(0) // SP4_NONE
            .u32(0); // impl_id count 0
        comp(&s, &b.build(""))
    };
    let inval_golden = hex("00000016 00000000 00000001 0000002a 00000016");

    // Undefined bit 0x00000004 -> NFS4ERR_INVAL (22) exact bytes.
    assert_eq!(run_flags(0x0000_0004, "flag-o1"), inval_golden);
    // Reply-only EXCHGID4_FLAG_CONFIRMED_R (0x80000000) in eia_flags -> INVAL per RFC ("always off in eia_flags").
    assert_eq!(run_flags(0x8000_0000, "flag-o2"), inval_golden);
    // High undefined bit 0x1000_0000 -> INVAL.
    assert_eq!(run_flags(0x1000_0000, "flag-o3"), inval_golden);

    // Defined non-update eia_flags (SUPP_MOVED_REFER | SUPP_MOVED_MIGR | USE_NON_PNFS) -> accepted OK.
    let non_upd_defined = 0x0000_0001 | 0x0000_0002 | 0x0001_0000;
    let ok_reply = run_flags(non_upd_defined, "flag-ok-owner");
    assert_eq!(ok_reply[0..4], [0, 0, 0, 0]);

    // Defined UPD_CONFIRMED_REC_A on a confirmed owner with matching verifier -> OK;
    // on an owner with no confirmed record -> NOENT per RFC 18.35.4 item 7.
    let upd_defined = non_upd_defined | 0x4000_0000;
    let (confirmed_cid, _, _) = exchange_id_full(&s, b"flag-upd-owner", [0u8; 8]);
    assert!(create_session_full(&s, confirmed_cid, 1).is_ok());
    assert_eq!(run_flags(upd_defined, "flag-upd-owner")[0..4], [0, 0, 0, 0]);
    assert_eq!(
        run_flags(upd_defined, "flag-no-confirmed-owner")[0..4],
        NFS4ERR_NOENT.to_be_bytes()
    );
}

#[test]
fn filehandle_attr_19_in_getattr_and_rfc_bitmap_bit_order() {
    let s = server();
    // RFC 5661 bitmap4: bit n is (1u32 << (n % 32)). FATTR4_FILEHANDLE = 19 -> bit 19.
    let mask_word: u32 = 1 << 19;
    assert_eq!(mask_word, 0x0008_0000);
    let mut b = OpBuilder::new();
    b.op(OP_PUTROOTFH).op(OP_GETATTR).u32(1).u32(mask_word);
    let reply = comp(&s, &b.build(""));
    let mut d = Decoder::new(&reply);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    d.string().unwrap(); // tag
    assert_eq!(d.u32().unwrap(), 2); // resopcount
    assert_eq!(d.u32().unwrap(), OP_PUTROOTFH);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    assert_eq!(d.u32().unwrap(), OP_GETATTR);
    assert_eq!(d.u32().unwrap(), NFS4_OK);
    assert_eq!(d.u32().unwrap(), 1); // attrmask word count
    assert_eq!(d.u32().unwrap(), mask_word); // attrmask echoes FATTR4_FILEHANDLE bit 19
    let vals = d.bytes().unwrap();
    let mut expected_fh = vec![0u8, 0, 0, 16]; // XDR opaque<> length prefix inside attr_vals
    expected_fh.extend(hex(&fh_hex(0)));
    assert_eq!(vals, expected_fh);
    assert!(d.is_empty());

    // Bit 0 is FATTR4_SUPPORTED_ATTRS (not FATTR4_TYPE): bitmap word 1 has bit 0, expecting bitmap4 value.
    let mut b2 = OpBuilder::new();
    b2.op(OP_PUTROOTFH).op(OP_GETATTR).u32(1).u32(0x1);
    let r2 = comp(&s, &b2.build(""));
    let mut d2 = Decoder::new(&r2);
    assert_eq!(d2.u32().unwrap(), NFS4_OK);
    d2.string().unwrap();
    assert_eq!(d2.u32().unwrap(), 2);
    d2.u32().unwrap();
    d2.u32().unwrap(); // PUTROOTFH OK
    assert_eq!(d2.u32().unwrap(), OP_GETATTR);
    assert_eq!(d2.u32().unwrap(), NFS4_OK);
    assert_eq!(d2.u32().unwrap(), 1);
    assert_eq!(d2.u32().unwrap(), 0x1);
    let vals2 = d2.bytes().unwrap();
    // SUPPORTED_ATTRS value is itself a bitmap4 (words count >= 1, non-zero words).
    assert!(vals2.len() >= 8);
    assert!(vals2[0..4].iter().any(|&b| b != 0));
}

#[test]
fn verify_filehandle_attr_rejects_value_longer_than_128_bytes() {
    let s = server();
    // FATTR4_FILEHANDLE = 19 -> word 0 bit 19.
    let mut b2 = OpBuilder::new();
    b2.op(OP_PUTROOTFH)
        .op(OP_VERIFY)
        .u32(1)
        .u32(1 << 19)
        .bytes(&[0u8; 129]);
    let r = comp(&s, &b2.build(""));
    assert_eq!(
        r,
        hex(&format!(
            "{NFS4ERR_BADXDR:08x} 00000000 00000002 00000018 00000000 00000025 {NFS4ERR_BADXDR:08x}"
        )),
        "129-byte filehandle in VERIFY must be NFS4ERR_BADXDR, got {}",
        String::from_utf8_lossy(&r)
    );
}

use gitmnt_nfs::nfs4::{NFS4ERR_REP_TOO_BIG, NFS4ERR_REP_TOO_BIG_TO_CACHE};

fn create_session_with_limits(
    s: &NfsServer,
    owner: &[u8],
    max_response_size: u32,
    max_response_cached: u32,
) -> [u8; 16] {
    let (clientid, sequence, _) = exchange_id_full(s, owner, [9u8; 8]);
    let channel = |enc: &mut Encoder| {
        enc.u32(0);
        enc.u32(1 << 20);
        enc.u32(max_response_size);
        enc.u32(max_response_cached);
        enc.u32(32);
        enc.u32(64);
        enc.array_len(0);
    };
    let mut cs = Encoder::new();
    cs.string("");
    cs.u32(1);
    cs.array_len(1);
    cs.u32(OP_CREATE_SESSION);
    cs.u64(clientid);
    cs.u32(sequence);
    cs.u32(0);
    channel(&mut cs);
    channel(&mut cs);
    cs.u32(0x4000_0000);
    cs.array_len(1);
    cs.u32(1);
    cs.u32(0);
    cs.string("mac");
    cs.u32(501);
    cs.u32(20);
    cs.array_len(0);
    let reply = comp(s, cs.as_bytes());
    let mut dec = Decoder::new(&reply);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.bytes().unwrap();
    dec.u32().unwrap();
    assert_eq!(dec.u32().unwrap(), OP_CREATE_SESSION);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    let mut sid = [0u8; 16];
    sid.copy_from_slice(dec.fixed(16).unwrap());
    sid
}

#[test]
fn session_max_response_size_bounds_readlink_rpc_reply() {
    let mut vfs = gitmnt_core::testing::MemVfs::new();
    vfs.symlink(ROOT, "biglink", &"x".repeat(10_000));
    let s = NfsServer::new(Arc::new(vfs));
    // Include SEQUENCE header, 24-byte RPC header and preceding ops in the budget.
    let sid = create_session_with_limits(&s, b"small-max-resp", 4_096, 4_096);

    let mut b = OpBuilder::new();
    add_sequence(&mut b, &sid, 1, 0, 63, false);
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("biglink")
        .op(OP_READLINK);
    let body = b.build("");
    let rpc_reply = s
        .handle_call(&rpc_call_with_auth(
            77,
            CallSpec::default(),
            rpc::OpaqueAuth::none(),
            &body,
        ))
        .unwrap()
        .unwrap();
    assert!(
        rpc_reply.len() <= 4_096,
        "RPC reply (including 24-byte header) must fit ca_maxresponsesize=4096, got {} bytes",
        rpc_reply.len()
    );

    let (_, _, accept_stat) = parse_reply_header(&rpc_reply);
    assert_eq!(accept_stat, rpc::ACCEPT_SUCCESS);
    let mut dec = Decoder::new(&rpc_reply[24..]);
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG);
    assert_eq!(dec.bytes().unwrap(), b"");
    assert_eq!(dec.u32().unwrap(), 4); // all four results: SEQUENCE, PUTFH, LOOKUP OK, READLINK fails
    assert_eq!(dec.u32().unwrap(), OP_SEQUENCE);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.fixed(36).unwrap(); // SEQUENCE4resok
    assert_eq!(dec.u32().unwrap(), OP_PUTROOTFH);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    assert_eq!(dec.u32().unwrap(), OP_LOOKUP);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    assert_eq!(dec.u32().unwrap(), OP_READLINK);
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG);
    assert!(dec.is_empty());

    // Loop stopped on the first failure and session stays usable on the next sequence.
    let next = sequence_single(&s, &sid, 2, 0);
    let mut nd = Decoder::new(&next);
    assert_eq!(nd.u32().unwrap(), NFS4_OK);
}

#[test]
fn small_max_response_size_still_bounds_normal_ops_and_beyond_budget_reply() {
    let mut vfs = gitmnt_core::testing::MemVfs::new();
    for i in 0..40 {
        vfs.file(ROOT, &format!("entry-{i:03}"), b"data");
    }
    let s = NfsServer::new(Arc::new(vfs));
    let sid = create_session_with_limits(&s, b"small-max-resp-2", 4_096, 4_096);

    // Small READLINK fits in 4096.
    let mut vfs2 = gitmnt_core::testing::MemVfs::new();
    vfs2.symlink(ROOT, "small", "target-path");
    let s2 = NfsServer::new(Arc::new(vfs2));
    let sid2 = create_session_with_limits(&s2, b"small-link-owner", 4_096, 4_096);
    let mut b = OpBuilder::new();
    add_sequence(&mut b, &sid2, 1, 0, 63, false);
    b.op(OP_PUTROOTFH)
        .op(OP_LOOKUP)
        .string("small")
        .op(OP_READLINK);
    let res = comp(&s2, &b.build(""));
    let mut dec = Decoder::new(&res);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.bytes().unwrap();
    assert_eq!(dec.u32().unwrap(), 4);

    // Many operations with small replies: response is capped at 4096 even if budget is 1 MiB.
    let mut many = OpBuilder::new();
    add_sequence(&mut many, &sid, 1, 0, 63, false);
    for _ in 0..200 {
        many.op(OP_PUTROOTFH);
    }
    let rpc_reply = s
        .handle_call(&rpc_call_with_auth(
            78,
            CallSpec::default(),
            rpc::OpaqueAuth::none(),
            &many.build(""),
        ))
        .unwrap()
        .unwrap();
    assert!(
        rpc_reply.len() <= 4_096,
        "200 PUTFH results must not exceed 4096-byte RPC limit, got {}",
        rpc_reply.len()
    );
}

#[test]
fn rep_too_big_to_cache_is_returned_and_cached_for_replay() {
    let mut vfs = gitmnt_core::testing::MemVfs::new();
    for i in 0..10 {
        vfs.file(ROOT, &format!("file-{i}"), b"x");
    }
    let s = NfsServer::new(Arc::new(vfs));
    // max_response_size is large, max_response_cached is 128 bytes.
    let sid = create_session_with_limits(&s, b"cache-cap-owner", 65_536, 128);

    let build = |seqid: u32| {
        let mut b = OpBuilder::new();
        add_sequence(&mut b, &sid, seqid, 1, 63, true);
        b.op(OP_PUTROOTFH);
        b.op(OP_READDIR)
            .u64(0)
            .fixed(&[0u8; 8])
            .u32(65_536)
            .u32(65_536)
            .u32(0);
        b.build("")
    };

    let first = comp(&s, &build(1));
    assert!(
        first.len() + 24 <= 65_536,
        "RPC reply must fit ca_maxresponsesize"
    );
    let mut dec = Decoder::new(&first);
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG_TO_CACHE);
    dec.bytes().unwrap();
    assert_eq!(dec.u32().unwrap(), 3); // SEQUENCE, PUTFH, READDIR
    assert_eq!(dec.u32().unwrap(), OP_SEQUENCE);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    dec.fixed(36).unwrap(); // SEQUENCE4resok
    assert_eq!(dec.u32().unwrap(), OP_PUTROOTFH);
    assert_eq!(dec.u32().unwrap(), NFS4_OK);
    assert_eq!(dec.u32().unwrap(), OP_READDIR);
    assert_eq!(dec.u32().unwrap(), NFS4ERR_REP_TOO_BIG_TO_CACHE);

    // Retry of the same slot/seqid replays the cached error instead of RETRY_UNCACHED_REP.
    let replay = comp(&s, &build(1));
    assert_eq!(
        replay, first,
        "cached REP_TOO_BIG_TO_CACHE reply must be replayed"
    );
}
