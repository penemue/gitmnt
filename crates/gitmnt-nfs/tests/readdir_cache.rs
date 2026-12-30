//! Integration tests for bounded, index-addressed READDIR listing caching.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gitmnt_core::{
    Attr, DirEntry, Error, NAME_MAX, NodeId, NodeKind, ROOT, StatFs, Timestamp, Vfs,
};
use gitmnt_nfs::nfs4::*;
use gitmnt_nfs::xdr::{Decoder, Encoder};

const EPOCH: u32 = 0x1122_3344;

struct CountingVfs {
    names: Vec<String>,
    attrs: Vec<Attr>,
    readdir_calls: AtomicUsize,
    readdir_items: AtomicUsize,
}

impl CountingVfs {
    fn with_files(count: usize) -> Self {
        let mtime = Timestamp { secs: 1, nanos: 0 };
        let names = (0..count).map(|i| format!("f{i:06}")).collect();
        let attrs = (0..count)
            .map(|i| Attr {
                kind: NodeKind::File,
                size: 0,
                mode: 0o100_644,
                nlink: 1,
                uid: 501,
                gid: 20,
                mtime,
                change: i as u64 + 1,
            })
            .collect();
        Self {
            names,
            attrs,
            readdir_calls: AtomicUsize::new(0),
            readdir_items: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.readdir_calls.load(Ordering::SeqCst)
    }

    fn items(&self) -> usize {
        self.readdir_items.load(Ordering::SeqCst)
    }
}

impl Vfs for CountingVfs {
    fn root(&self) -> NodeId {
        ROOT
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        if dir != ROOT {
            return Err(Error::NotDir);
        }
        self.names
            .binary_search_by(|candidate| candidate.as_str().cmp(name))
            .map(|idx| idx as u64 + 1)
            .map_err(|_| Error::NotFound)
    }

    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        if node == ROOT {
            return Ok(Attr {
                kind: NodeKind::Dir,
                size: 4096,
                mode: 0o040_755,
                nlink: 2,
                uid: 501,
                gid: 20,
                mtime: Timestamp { secs: 1, nanos: 0 },
                change: 0,
            });
        }
        let idx = usize::try_from(node)
            .ok()
            .and_then(|id| id.checked_sub(1))
            .ok_or(Error::Stale)?;
        self.attrs.get(idx).copied().ok_or(Error::Stale)
    }

    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        if dir != ROOT {
            return Err(Error::NotDir);
        }
        self.readdir_calls.fetch_add(1, Ordering::SeqCst);
        // Vec is sorted by `f{:06}` names; binary search gives O(log N) seek and
        // the returned chunk is bounded by `limit` like Snapshot's range query.
        let start = match after {
            Some(a) => self
                .names
                .binary_search_by(|candidate| candidate.as_str().cmp(a))
                .map(|idx| idx.saturating_add(1))
                .unwrap_or_else(|idx| idx),
            None => 0,
        };
        let page: Vec<DirEntry> = self
            .names
            .iter()
            .enumerate()
            .skip(start)
            .take(limit)
            .map(|(idx, name)| DirEntry {
                name: name.clone(),
                id: idx as u64 + 1,
                attr: self.attrs[idx],
            })
            .collect();
        self.readdir_items.fetch_add(page.len(), Ordering::SeqCst);
        Ok(page)
    }

    fn read(&self, _: NodeId, _: u64, _: &mut [u8]) -> Result<usize, Error> {
        Err(Error::IsDir)
    }

    fn readlink(&self, _: NodeId) -> Result<String, Error> {
        Err(Error::NotSymlink)
    }

    fn statfs(&self) -> StatFs {
        StatFs {
            block_size: 4096,
            total_bytes: 1 << 30,
            free_bytes: 0,
            total_files: self.names.len() as u64,
            free_files: 0,
            name_max: NAME_MAX as u32,
            fsid: 1,
        }
    }
}

struct Page {
    status: u32,
    cookieverf: [u8; 8],
    entries: Vec<(u64, String)>,
    eof: bool,
}

fn expected_verf() -> [u8; 8] {
    let mut v = [0u8; 8];
    v[0..4].copy_from_slice(&EPOCH.to_be_bytes());
    v[4..8].copy_from_slice(&(EPOCH ^ 0x4756_4653).to_be_bytes());
    v
}

fn readdir_request(cookie: u64, verf: &[u8; 8], dircount: u32, maxcount: u32) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.string("");
    enc.u32(1);
    enc.array_len(2);
    enc.u32(OP_PUTROOTFH);
    enc.u32(OP_READDIR);
    enc.u64(cookie);
    enc.fixed(verf);
    enc.u32(dircount);
    enc.u32(maxcount);
    enc.u32(0); // empty attr_request bitmap4
    enc.into_bytes()
}

fn run_readdir(
    server: &NfsServer,
    cookie: u64,
    verf: &[u8; 8],
    dircount: u32,
    maxcount: u32,
) -> Page {
    let raw = server
        .handle_compound(&readdir_request(cookie, verf, dircount, maxcount))
        .expect("compound executes");
    let mut dec = Decoder::new(&raw);
    let overall = dec.u32().unwrap();
    dec.bytes().unwrap();
    assert_eq!(dec.u32().unwrap(), 2);
    assert_eq!(dec.u32().unwrap(), OP_PUTROOTFH);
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
    let mut returned_verf = [0u8; 8];
    returned_verf.copy_from_slice(dec.fixed(8).unwrap());
    let mut entries = Vec::new();
    while dec.u32().unwrap() == 1 {
        let c = dec.u64().unwrap();
        let name = String::from_utf8(dec.bytes().unwrap().to_vec()).unwrap();
        let words = dec.u32().unwrap();
        for _ in 0..words {
            dec.u32().unwrap();
        }
        dec.bytes().unwrap();
        entries.push((c, name));
    }
    let eof = dec.bool().unwrap();
    assert!(dec.is_empty());
    Page {
        status,
        cookieverf: returned_verf,
        entries,
        eof,
    }
}

#[test]
fn large_directory_small_pages_pass_65536_and_reach_eof_without_loss_or_duplicates() {
    const COUNT: usize = 66_137;
    let vfs = Arc::new(CountingVfs::with_files(COUNT));
    let server = NfsServer::with_epoch(vfs, EPOCH);

    let mut cookie = 0u64;
    let mut verf = [0u8; 8];
    let mut names: Vec<String> = Vec::with_capacity(COUNT);
    let mut pages = 0usize;
    loop {
        pages += 1;
        let page = run_readdir(&server, cookie, &verf, 2048, 3072);
        assert_eq!(page.status, NFS4_OK);
        assert_eq!(page.cookieverf, expected_verf());
        assert!(!page.entries.is_empty(), "non-empty non-EOF page expected");
        for (entry_cookie, name) in page.entries {
            let expected_index = names.len();
            assert_eq!(name, format!("f{expected_index:06}"));
            assert_eq!(entry_cookie, expected_index as u64 + 3);
            if let Some(previous) = names.last() {
                assert!(name.as_str() > previous.as_str());
            }
            names.push(name);
        }
        assert!(names.len() <= COUNT);
        if page.eof {
            break;
        }
        cookie = names.len() as u64 + 2;
        verf = page.cookieverf;
        assert!(pages < 100_000, "pagination failed to converge");
    }
    assert_eq!(names.len(), COUNT);
    assert!(pages > 10, "test must exercise many small pages");

    // Random non-sequential cookie above 65 536 resolves directly by index.
    let probe_cookie = 65_540u64;
    let page = run_readdir(&server, probe_cookie, &expected_verf(), 4096, 8192);
    assert_eq!(page.status, NFS4_OK);
    let expected_first = format!("f{:06}", probe_cookie - 2);
    assert_eq!(
        page.entries.first().map(|(_, n)| n.as_str()),
        Some(expected_first.as_str())
    );
}

#[test]
fn cached_pages_and_random_cookies_do_not_reread_or_rescan_vfs() {
    const COUNT: usize = 66_137;
    let vfs = Arc::new(CountingVfs::with_files(COUNT));
    let server = NfsServer::with_epoch(vfs.clone(), EPOCH);

    let first = run_readdir(&server, 0, &[0u8; 8], 1024, 1536);
    assert_eq!(first.status, NFS4_OK);
    assert!(!first.eof);
    let calls_after_build = vfs.calls();
    let items_after_build = vfs.items();
    assert!(
        calls_after_build >= COUNT.div_ceil(64),
        "listing read in bounded chunks"
    );
    assert_eq!(items_after_build, COUNT, "listing fetched once into cache");

    let mut cookie = first.entries.last().unwrap().0;
    let mut total = first.entries.len();
    loop {
        let page = run_readdir(&server, cookie, &expected_verf(), 1024, 1536);
        assert_eq!(page.status, NFS4_OK);
        total += page.entries.len();
        if page.eof {
            break;
        }
        assert!(!page.entries.is_empty());
        cookie = page.entries.last().unwrap().0;
    }
    assert_eq!(total, COUNT);

    // Arbitrary cookies beyond the old scan cap and even u64::MAX are O(1) lookups.
    for probe in [3u64, 65_538, 65_539, 66_000, COUNT as u64 + 2, u64::MAX] {
        let page = run_readdir(&server, probe, &expected_verf(), 4096, 8192);
        assert_eq!(page.status, NFS4_OK, "cookie {probe}");
        if probe == COUNT as u64 + 2 || probe == u64::MAX {
            assert!(page.entries.is_empty() && page.eof);
        } else if probe == 3 {
            assert_eq!(page.entries[0].1, "f000001");
        } else {
            assert_eq!(
                page.entries.first().map(|(_, n)| n.as_str()),
                Some(format!("f{:06}", probe - 2).as_str())
            );
        }
    }

    assert_eq!(
        vfs.calls(),
        calls_after_build,
        "no extra Vfs::readdir calls on cache hits"
    );
    assert_eq!(
        vfs.items(),
        items_after_build,
        "no re-read directory items on cache hits"
    );
}

#[test]
fn cookie_and_small_budget_checks_run_before_cache_population() {
    let vfs = Arc::new(CountingVfs::with_files(100));
    let server = NfsServer::with_epoch(vfs.clone(), EPOCH);

    for cookie in [1u64, 2] {
        for verf in [expected_verf(), [0xAA; 8]] {
            let page = run_readdir(&server, cookie, &verf, 4096, 4096);
            assert_eq!(page.status, NFS4ERR_BAD_COOKIE);
        }
    }
    assert_eq!(
        run_readdir(&server, 65_539, &[0xAB; 8], 4096, 4096).status,
        NFS4ERR_NOT_SAME
    );
    assert_eq!(
        run_readdir(&server, 3, &[0xAB; 8], 4096, 4096).status,
        NFS4ERR_NOT_SAME
    );
    assert_eq!(
        run_readdir(&server, 0, &expected_verf(), 4096, 0).status,
        NFS4ERR_TOOSMALL
    );
    assert_eq!(
        vfs.calls(),
        0,
        "rejected cookies/limits must not populate or scan the listing cache"
    );

    // Small page budgets still yield TOOSMALL / partial pages on cached directories,
    // including at indices above 65 536.
    let big_vfs = Arc::new(CountingVfs::with_files(66_000));
    let big_server = NfsServer::with_epoch(big_vfs.clone(), EPOCH);
    let first = run_readdir(&big_server, 0, &expected_verf(), 4096, 4096);
    assert_eq!(first.status, NFS4_OK);
    let calls = big_vfs.calls();

    let tiny = run_readdir(&big_server, 65_539, &expected_verf(), 4096, 20);
    assert_eq!(tiny.status, NFS4ERR_TOOSMALL);
    let one_entry = run_readdir(&big_server, 65_539, &expected_verf(), 4096, 64);
    assert_eq!(one_entry.status, NFS4_OK);
    assert_eq!(one_entry.entries.len(), 1);
    assert!(!one_entry.eof);
    assert_eq!(
        big_vfs.calls(),
        calls,
        "cached budget checks do not touch Vfs"
    );
}
