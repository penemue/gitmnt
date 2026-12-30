//! NFSv4.1 and NetFS benchmark for gitmnt (release build recommended).
//!
//! Usage: `cargo run --release -p gitmnt --example bench -- <git-repo-path> [--rev <commit-ish>] [--max-entries <N>]`
//!
//! One NFSv4.1 server backs a live NetFS volume for the entire run; walk, `stat`
//! and `READ` timings are loopback TCP round trips to that same server.

use std::collections::{HashSet, VecDeque};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gitmnt_core::Snapshot;
use gitmnt_mount::{MountSpec, unmount_path_with_force};
use gitmnt_nfs::nfs4::{
    NfsServer, OP_GETATTR, OP_LOOKUP, OP_PUTFH, OP_PUTROOTFH, OP_READ, OP_READDIR,
};
use gitmnt_nfs::rpc::{self, OpaqueAuth};
use gitmnt_nfs::tcp::TcpServer;
use gitmnt_nfs::xdr::{Decoder, Encoder};

const OP_GETFH: u32 = 10;

fn bench_process_rss_mib() -> f64 {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("spawn ps for RSS");
    assert!(out.status.success(), "ps failed: {out:?}");
    let rss_kib: f64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("parse RSS in KiB from ps");
    rss_kib / 1024.0
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    assert!(!sorted.is_empty(), "percentile of empty sample set");
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summary(name: &str, samples: &mut [f64]) {
    assert!(!samples.is_empty(), "no samples collected for {name}");
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "{:<42} n={:<4} p50={:>7.3} ms  p95={:>7.3} ms  p99={:>7.3} ms",
        name,
        samples.len(),
        pct(samples, 0.50),
        pct(samples, 0.95),
        pct(samples, 0.99)
    );
}

fn nth(res: &[(u32, u32, Vec<u8>)], i: usize) -> &(u32, u32, Vec<u8>) {
    assert!(res.len() > i, "expected {} results, got {res:?}", i + 1);
    &res[i]
}

struct MountGuard {
    mountpoint: PathBuf,
    mnt_base: PathBuf,
    cleaned: bool,
}

impl MountGuard {
    fn finish(mut self) {
        let _ = unmount_path_with_force(&self.mountpoint, true);
        if let Err(e) = std::fs::remove_dir_all(&self.mnt_base) {
            panic!("failed to remove {}: {e}", self.mnt_base.display());
        }
        self.cleaned = true;
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = unmount_path_with_force(&self.mountpoint, true);
            let _ = std::fs::remove_dir_all(&self.mnt_base);
        }
    }
}

struct WalkResult {
    total: usize,
    truncated: bool,
    stat_samples: Vec<(Vec<u8>, String)>,
    file_fhs: Vec<Vec<u8>>,
}

struct Client {
    stream: TcpStream,
    xid: u32,
}

fn skip_fattr4(b: &mut Decoder<'_>) {
    let n = b.array_len(64).unwrap();
    for _ in 0..n {
        b.u32().unwrap();
    }
    b.bytes().unwrap();
}

impl Client {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self { stream, xid: 1 }
    }

    fn compound(&mut self, ops: &[(u32, Vec<u8>)]) -> Vec<(u32, u32, Vec<u8>)> {
        let xid = self.xid;
        self.xid += 1;
        let mut e = Encoder::new();
        e.u32(xid);
        e.u32(0);
        e.u32(2);
        e.u32(100_003);
        e.u32(4);
        e.u32(1);
        OpaqueAuth::none().encode(&mut e);
        OpaqueAuth::none().encode(&mut e);
        e.u32(0);
        e.u32(1);
        e.u32(ops.len() as u32);
        for (op, body) in ops {
            e.u32(*op);
            e.raw(body);
        }
        rpc::write_record(&mut self.stream, e.as_bytes()).unwrap();
        let rec = rpc::read_record(&mut self.stream)
            .unwrap()
            .expect("reply record");
        let mut h = Decoder::new(&rec);
        assert_eq!(h.u32().unwrap(), xid);
        assert_eq!(h.u32().unwrap(), 1);
        assert_eq!(h.u32().unwrap(), 0);
        OpaqueAuth::decode(&mut h).unwrap();
        assert_eq!(h.u32().unwrap(), 0, "ACCEPT_SUCCESS");
        let base = h.pos();
        let mut b = Decoder::new(&rec[base..]);
        b.u32().unwrap();
        b.bytes().unwrap();
        let n = b.u32().unwrap() as usize;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let op = b.u32().unwrap();
            let st = b.u32().unwrap();
            let start = b.pos();
            if st == 0 {
                match op {
                    OP_GETFH => {
                        b.bytes().unwrap();
                    }
                    OP_GETATTR => skip_fattr4(&mut b),
                    OP_READ => {
                        b.bool().unwrap();
                        b.bytes().unwrap();
                    }
                    OP_READDIR => {
                        b.fixed(8).unwrap();
                        while b.bool().unwrap() {
                            b.u64().unwrap();
                            b.bytes().unwrap();
                            skip_fattr4(&mut b);
                        }
                        b.bool().unwrap();
                    }
                    _ => {}
                }
            }
            let end = b.pos();
            out.push((op, st, rec[base + start..base + end].to_vec()));
        }
        out
    }

    fn root(&mut self) -> Vec<u8> {
        let res = self.compound(&[(OP_PUTROOTFH, Vec::new()), (OP_GETFH, Vec::new())]);
        assert_eq!(nth(&res, 0).1, 0);
        let mut d = Decoder::new(&nth(&res, 1).2);
        d.bytes().unwrap().to_vec()
    }

    fn put_getattr_type(fh: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let mut put = Encoder::new();
        put.bytes(fh);
        let mut ga = Encoder::new();
        ga.array_len(1);
        ga.u32(1 << 1);
        vec![(OP_PUTFH, put.into_bytes()), (OP_GETATTR, ga.into_bytes())]
    }

    fn list_names(&mut self, dir_fh: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        let mut cookie = 0u64;
        let mut verf = [0u8; 8];
        for _ in 0..100_000 {
            let mut put = Encoder::new();
            put.bytes(dir_fh);
            let mut rd = Encoder::new();
            rd.u64(cookie);
            rd.fixed(&verf);
            rd.u32(16384);
            rd.u32(32768);
            rd.array_len(1);
            rd.u32(1 << 1);
            let res = self.compound(&[(OP_PUTFH, put.into_bytes()), (OP_READDIR, rd.into_bytes())]);
            assert_eq!(nth(&res, 0).1, 0);
            assert_eq!(nth(&res, 1).1, 0, "READDIR status {}", nth(&res, 1).1);
            let mut b = Decoder::new(&nth(&res, 1).2);
            b.fixed(8).unwrap();
            let mut page = 0usize;
            while b.bool().unwrap() {
                let c = b.u64().unwrap();
                assert!(
                    c > cookie,
                    "non-advancing READDIR cookie {c} after {cookie}"
                );
                names.push(b.string().unwrap().to_owned());
                skip_fattr4(&mut b);
                cookie = c;
                page += 1;
            }
            let eof = b.bool().unwrap();
            assert_eq!(b.finish(), Ok(()), "trailing READDIR bytes");
            verf.copy_from_slice(&nth(&res, 1).2[..8]);
            if eof {
                return names;
            }
            assert!(page > 0, "READDIR returned an empty non-EOF page");
        }
        panic!("READDIR pagination exceeded safety bound");
    }

    fn walk(&mut self, root_fh: &[u8], max_entries: Option<usize>) -> WalkResult {
        let mut queue = VecDeque::from([root_fh.to_vec()]);
        let mut seen = HashSet::from([root_fh.to_vec()]);
        let mut out = WalkResult {
            total: 0,
            truncated: false,
            stat_samples: Vec::new(),
            file_fhs: Vec::new(),
        };
        while let Some(dir_fh) = queue.pop_front() {
            for name in self.list_names(&dir_fh) {
                if let Some(limit) = max_entries
                    && out.total >= limit
                {
                    out.truncated = true;
                    return out;
                }
                out.total += 1;
                let mut put = Encoder::new();
                put.bytes(&dir_fh);
                let mut lk = Encoder::new();
                lk.bytes(name.as_bytes());
                let res = self.compound(&[
                    (OP_PUTFH, put.into_bytes()),
                    (OP_LOOKUP, lk.into_bytes()),
                    (OP_GETFH, Vec::new()),
                ]);
                assert_eq!(nth(&res, 0).1, 0, "walk PUTFH failed");
                assert_eq!(nth(&res, 1).1, 0, "walk LOOKUP({name}) failed");
                assert_eq!(nth(&res, 2).1, 0, "walk GETFH failed");
                let mut d = Decoder::new(&res[2].2);
                let child_fh = d.bytes().unwrap().to_vec();
                let ga_res = self.compound(&Self::put_getattr_type(&child_fh));
                assert_eq!(nth(&ga_res, 0).1, 0, "walk type PUTFH failed");
                let (_, 0, body) = ga_res.get(1).expect("GETATTR result") else {
                    panic!("walk GETATTR type failed: status {}", nth(&ga_res, 1).1);
                };
                let mut ad = Decoder::new(body);
                ad.array_len(8).unwrap();
                ad.u32().unwrap();
                let vals = ad.bytes().unwrap();
                let t = Decoder::new(vals).u32().unwrap();
                out.stat_samples.push((dir_fh.clone(), name));
                match t {
                    2 => {
                        if seen.insert(child_fh.clone()) {
                            queue.push_back(child_fh);
                        }
                    }
                    1 => out.file_fhs.push(child_fh),
                    _ => {}
                }
            }
        }
        out
    }

    /// Returns `Ok(byte_count)` or `Err(nfs_status)`; transport errors panic.
    fn read_first(&mut self, fh: &[u8]) -> Result<usize, u32> {
        let mut put = Encoder::new();
        put.bytes(fh);
        let mut st = Encoder::new();
        st.u32(0);
        st.fixed(&[0; 12]);
        let mut rd = Encoder::new();
        rd.raw(st.as_bytes());
        rd.u64(0);
        rd.u32(4096);
        let res = self.compound(&[(OP_PUTFH, put.into_bytes()), (OP_READ, rd.into_bytes())]);
        assert_eq!(nth(&res, 0).1, 0, "PUTFH failed");
        if nth(&res, 1).1 != 0 {
            return Err(nth(&res, 1).1);
        }
        let mut b = Decoder::new(&nth(&res, 1).2);
        b.bool().unwrap();
        Ok(b.bytes().unwrap().len())
    }
}

fn main() {
    const USAGE: &str = "usage: bench <git-repo-path> [--rev <commit-ish>] [--max-entries <N>]";
    let mut args = std::env::args().skip(1);
    let repo = args.next().expect(USAGE);
    let mut rev: Option<String> = None;
    let mut max_entries: Option<usize> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rev" => rev = Some(args.next().expect("--rev requires a commit-ish")),
            "--max-entries" => {
                let raw = args
                    .next()
                    .expect("--max-entries requires a positive integer");
                let limit: usize = raw
                    .parse()
                    .expect("--max-entries must be a positive integer");
                assert!(limit > 0, "--max-entries must be positive");
                max_entries = Some(limit);
            }
            _ => panic!("unknown argument '{arg}'; {USAGE}"),
        }
    }

    let repo_path = Path::new(&repo);
    println!("Repository: {}", repo_path.display());

    let t_open = Instant::now();
    let snap = match &rev {
        Some(rev) => {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo_path)
                .args(["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
                .output()
                .expect("spawn git rev-parse");
            assert!(
                out.status.success(),
                "git rev-parse failed for '{rev}': {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let hex = String::from_utf8(out.stdout).expect("rev-parse stdout is UTF-8");
            let oid = gitmnt_git::ObjectId::from_hex(hex.trim()).expect("full commit SHA");
            let snap = Snapshot::open_rev(repo_path, oid).expect("Snapshot::open_rev");
            println!("Pinned commit for '{rev}': {hex}", hex = hex.trim());
            snap
        }
        None => Snapshot::open(repo_path).expect("Snapshot::open"),
    };
    let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
    let rss_after_open = bench_process_rss_mib();
    println!(
        "Snapshot open ({}): {open_ms:.1} ms; bench process RSS after open: {rss_after_open:.2} MiB",
        if rev.is_some() { "open_rev" } else { "open" }
    );

    let server = Arc::new(NfsServer::new(Arc::new(snap)));
    let tcp = TcpServer::bind_loopback(server).unwrap();

    // Keep ONE server for all NFS timings. Measure mount on this live server
    // and keep it mounted for the whole run.
    let mnt_base = Path::new("/private/tmp").join(format!(
        "gitmnt-bench-mount-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    std::fs::create_dir_all(&mnt_base).unwrap();
    let mnt_point = mnt_base.join("mnt");
    let guard = MountGuard {
        mountpoint: mnt_point.clone(),
        mnt_base: mnt_base.clone(),
        cleaned: false,
    };

    let t_mount = Instant::now();
    let mounted = MountSpec::nfs_loopback(tcp.port(), &mnt_point)
        .unwrap()
        .mount()
        .expect("NetFS mount for benchmark");
    let mount_ms = t_mount.elapsed().as_secs_f64() * 1000.0;
    let rss_after_mount = bench_process_rss_mib();
    println!(
        "NetFS mount (read-only volume): {mount_ms:.2} ms; bench process RSS after mount: {rss_after_mount:.2} MiB"
    );

    let mut c = Client::connect(tcp.local_addr());
    let root_fh = c.root();

    let t_walk1 = Instant::now();
    let w1 = c.walk(&root_fh, max_entries);
    let walk1_ms = t_walk1.elapsed().as_secs_f64() * 1000.0;
    let rss_after_walk1 = bench_process_rss_mib();

    let t_walk2 = Instant::now();
    let w2 = c.walk(&root_fh, max_entries);
    let walk2_ms = t_walk2.elapsed().as_secs_f64() * 1000.0;
    let rss_after_walk2 = bench_process_rss_mib();
    assert_eq!(w1.total, w2.total);
    assert_eq!(w1.truncated, w2.truncated);
    if w1.truncated {
        eprintln!("WARNING: walk truncated by --max-entries; timings cover a partial walk only");
    }

    println!(
        "Recursive walk from / (READDIR + LOOKUP/GETFH/GETATTR, dedup dirs, truncated={}): first={walk1_ms:.1} ms, second={walk2_ms:.1} ms ({} entries)",
        w1.truncated, w1.total
    );
    println!(
        "Bench process RSS: after mount {rss_after_mount:.2} / after walks {rss_after_walk1:.2}..{rss_after_walk2:.2} MiB"
    );

    let mut stat_samples: Vec<f64> = Vec::new();
    for (dir_fh, name) in w2.stat_samples.iter().cycle().take(300) {
        let t = Instant::now();
        let mut put = Encoder::new();
        put.bytes(dir_fh);
        let mut lk = Encoder::new();
        lk.bytes(name.as_bytes());
        let mut ga = Encoder::new();
        ga.array_len(1);
        ga.u32(1 << 1);
        let r = c.compound(&[
            (OP_PUTFH, put.into_bytes()),
            (OP_LOOKUP, lk.into_bytes()),
            (OP_GETATTR, ga.into_bytes()),
        ]);
        assert_eq!(r.len(), 3, "stat compound returned {} results", r.len());
        assert_eq!(r[1].1, 0, "stat LOOKUP status");
        assert_eq!(r[2].1, 0, "stat GETATTR status");
        stat_samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    summary("stat (LOOKUP+GETATTR) latency", &mut stat_samples);

    let mut read_samples: Vec<f64> = Vec::new();
    for fh in w2.file_fhs.iter().take(300).cycle().take(300) {
        let t = Instant::now();
        match c.read_first(fh) {
            Ok(_) => read_samples.push(t.elapsed().as_secs_f64() * 1000.0),
            Err(st) => panic!("unexpected NFS READ error status {st}"),
        }
    }
    assert!(!read_samples.is_empty(), "no READ samples succeeded");
    summary("READ (first 4 KiB) latency", &mut read_samples);

    // Clean unmount with fallback force-unmount if `diskutil` reports an error.
    if let Err(e) = mounted.unmount() {
        eprintln!("normal unmount failed ({e}); forcing unmount");
        unmount_path_with_force(&mnt_point, true).expect("fallback force unmount");
    }
    guard.finish();
    drop(tcp);
}
