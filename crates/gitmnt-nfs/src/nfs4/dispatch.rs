//! COMPOUND loop, current/saved filehandle state and RPC wrappers.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard};

use gitmnt_core::{DirEntry, Error as VfsError, NodeId, NodeKind, StatFs, Vfs};

use crate::rpc;
use crate::xdr::{self, Decoder, Encoder, Error as XdrError};

use super::attr::{
    decode_bitmap, encode_attr_values, encode_bitmap, intersect, supported_bitmap, trim_bitmap,
    validate_attr_values, vfs_status, write_fattr,
};
use super::fh;
use super::ops::{
    CreateSessionError, ExchangeIdError, OpenDecodeError, OpenTarget, ReaddirArgs,
    decode_commit_args, decode_component, decode_create_args, decode_create_session_args,
    decode_exchange_id_args, decode_fattr_raw, decode_layoutcommit_args, decode_link_args,
    decode_open_args, decode_read_args, decode_readdir_args, decode_remove_args,
    decode_rename_args, decode_sequence_args, decode_stateid, decode_write_args,
};
use super::session::{NUM_SLOTS, SeqStart, SessionTable};
use super::{
    NFS4_OK, NFS4ERR_ATTRNOTSUPP, NFS4ERR_BAD_COOKIE, NFS4ERR_BADHANDLE, NFS4ERR_BADSESSION,
    NFS4ERR_BADXDR, NFS4ERR_CLIENTID_BUSY, NFS4ERR_INVAL, NFS4ERR_ISDIR,
    NFS4ERR_MINOR_VERS_MISMATCH, NFS4ERR_NAMETOOLONG, NFS4ERR_NOENT, NFS4ERR_NOFILEHANDLE,
    NFS4ERR_NOT_ONLY_OP, NFS4ERR_NOT_SAME, NFS4ERR_NOTDIR, NFS4ERR_NOTSUPP, NFS4ERR_REP_TOO_BIG,
    NFS4ERR_REP_TOO_BIG_TO_CACHE, NFS4ERR_RESTOREFH, NFS4ERR_RETRY_UNCACHED_REP, NFS4ERR_ROFS,
    NFS4ERR_SAME, NFS4ERR_SEQUENCE_POS, NFS4ERR_STALE, NFS4ERR_STALE_CLIENTID, NFS4ERR_SYMLINK,
    NFS4ERR_TOO_MANY_OPS, NFS4ERR_TOOSMALL, OP_ACCESS, OP_BACKCHANNEL_CTL, OP_BIND_CONN_TO_SESSION,
    OP_CLOSE, OP_COMMIT, OP_CREATE, OP_CREATE_SESSION, OP_DESTROY_CLIENTID, OP_DESTROY_SESSION,
    OP_EXCHANGE_ID, OP_GETATTR, OP_GETFH, OP_ILLEGAL, OP_LAYOUTCOMMIT, OP_LINK, OP_LOOKUP,
    OP_LOOKUPP, OP_NVERIFY, OP_OPEN, OP_OPEN_CONFIRM, OP_OPEN_DOWNGRADE, OP_OPENATTR, OP_PUTFH,
    OP_PUTPUBFH, OP_PUTROOTFH, OP_READ, OP_READDIR, OP_READLINK, OP_RECLAIM_COMPLETE, OP_REMOVE,
    OP_RENAME, OP_RENEW, OP_RESTOREFH, OP_SAVEFH, OP_SECINFO, OP_SECINFO_NO_NAME, OP_SEQUENCE,
    OP_SETATTR, OP_SETCLIENTID, OP_SETCLIENTID_CONFIRM, OP_VERIFY, OP_WRITE,
};

const MAX_TAG_BYTES: usize = 8192;
const MAX_COMPOUND_OPS: usize = 1024;
const MAX_READ_BYTES: usize = 1 << 20;
/// Per-COMPOUND total RPC reply budget in bytes (1 MiB), **including** the
/// 24-byte accepted RPC reply header (and thus bounding COMPOUND body bytes by
/// `1 MiB - 24`). With the 4-byte record marker the framed record stays below
/// `1 MiB + 4` bytes, far below `rpc::MAX_RECORD_SIZE` (2 MiB).
const COMPOUND_REPLY_BUDGET: usize = 1 << 20;

/// Bounded chunk size passed to `Vfs::readdir` when populating the listing cache.
const READDIR_CHUNK: usize = 64;
/// Maximum retained payload/entry bytes in the directory listing cache (32 MiB).
const READDIR_CACHE_MAX_BYTES: usize = 32 << 20;
/// Maximum number of cached directory listings (bounds map and empty-Vec overhead).
const READDIR_CACHE_MAX_LISTINGS: usize = 64;
/// Overhead charged per cached entry beyond `size_of::<DirEntry>()` and string capacity.
const READDIR_CACHE_ENTRY_OVERHEAD: usize = 64;
/// Minimum charge of a cached listing (accounts for map bucket and Vec/String headers).
const READDIR_CACHE_MIN_CHARGE: usize = 256;

const OPEN4_SHARE_ACCESS_WRITE: u32 = 0x0000_0002;
const ACCESS_SUPPORTED: u32 = 0x0000_0023; // READ(1) | LOOKUP(2) | EXECUTE(32)
const EXCHGID4_FLAG_CONFIRMED_R: u32 = 0x8000_0000;
/// RFC 5661 §18.35.1: server has only the non-pNFS role.
const EXCHGID4_FLAG_USE_NON_PNFS: u32 = 0x0001_0000;
// RFC 5661 §18.35.3 and XDR `const EXCHGID4_FLAG_*`: defined request (`eia_flags`)
// bits = SUPP_MOVED_REFER(0x1)|SUPP_MOVED_MIGR(0x2)|BIND_PRINC_STATEID(0x100)|
// USE_NON_PNFS(0x10000)|USE_PNFS_MDS(0x20000)|USE_PNFS_DS(0x40000)|
// UPD_CONFIRMED_REC_A(0x40000000). EXCHGID4_FLAG_CONFIRMED_R (0x80000000) is
// reply-only ("always off in eia_flags").
const EXCHGID4_EIA_DEFINED_FLAGS: u32 = 0x4007_0103;
const SECINFO_STYLE4_CURRENT_FH: u32 = 0;
const SECINFO_STYLE4_PARENT: u32 = 1;

/// Returned by `NfsServer::handle_compound` when top-level `COMPOUND4args`
/// XDR framing is malformed (tag, minorversion, argarray count/opnum framing,
/// or trailing bytes after `argarray`).
///
/// `handle_call` translates this into RPC `ACCEPT_GARBAGE_ARGS`, as opposed to
/// per-op body decode errors which become `NFS4ERR_BADXDR` inside `resarray`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompoundGarbage;

impl std::fmt::Display for CompoundGarbage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed COMPOUND4args XDR framing")
    }
}

impl std::error::Error for CompoundGarbage {}

#[derive(Default)]
struct CompoundCtx {
    cfh: Option<NodeId>,
    savedfh: Option<NodeId>,
    seq_prefix_sid: Option<[u8; 16]>,
    /// Bytes of COMPOUND response body emitted so far (before `results` items
    /// that have not been added yet); excludes the 24-byte RPC reply header.
    used: usize,
    /// Maximum COMPOUND response body bytes (excludes the 24-byte RPC reply
    /// header): `min(COMPOUND_REPLY_BUDGET - 24, ca_maxresponsesize - 24)`.
    budget: usize,
    /// With `sa_cachethis = true`, maximum COMPOUND body bytes that may be
    /// cached without `REP_TOO_BIG_TO_CACHE`: `ca_maxresponsesize_cached - 24`.
    cache_budget: Option<usize>,
}

impl CompoundCtx {
    fn write_fail(&self, opnum: u32, status: u32) -> OpOutcome {
        fail_for_op(opnum, status)
    }

    /// Maximum total `ctx.used` after a successful item, reserving 8 bytes for
    /// a trailing void error item (e.g. `REP_TOO_BIG` on the next operation).
    fn op_budget(&self) -> usize {
        self.budget.saturating_sub(self.used.saturating_add(8))
    }
}

struct OpOutcome {
    resop: u32,
    status: u32,
    body: Vec<u8>,
}

impl OpOutcome {
    fn ok_void(resop: u32) -> Self {
        Self {
            resop,
            status: NFS4_OK,
            body: Vec::new(),
        }
    }

    fn ok_body(resop: u32, enc: Encoder) -> Self {
        Self {
            resop,
            status: NFS4_OK,
            body: enc.into_bytes(),
        }
    }

    fn ok_raw(resop: u32, body: Vec<u8>) -> Self {
        Self {
            resop,
            status: NFS4_OK,
            body,
        }
    }

    fn fail(resop: u32, status: u32) -> Self {
        Self {
            resop,
            status,
            body: Vec::new(),
        }
    }

    fn fail_setattr(status: u32) -> Self {
        Self {
            resop: OP_SETATTR,
            status,
            body: 0u32.to_be_bytes().to_vec(),
        }
    }
}

fn fail_for_op(resop: u32, status: u32) -> OpOutcome {
    if resop == OP_SETATTR {
        OpOutcome::fail_setattr(status)
    } else {
        OpOutcome::fail(resop, status)
    }
}

fn bad_xdr_for(resop: u32) -> OpOutcome {
    fail_for_op(resop, NFS4ERR_BADXDR)
}

struct CachedListing {
    entries: Vec<DirEntry>,
    charge: usize,
}

struct CachedListingEntry {
    listing: Arc<CachedListing>,
    touch: u64,
}

/// Bounded LRU cache of complete directory listings keyed by `(dir, cookieverf)`.
///
/// A cached listing serves every cookie of that immutable directory by index,
/// so follow-up pages never re-read or re-scan `Vfs` entries. The `Vfs` lock is
/// never held while reading chunks from `Vfs`; only map access and pure page
/// encoding run under this mutex. Retained bytes and listing count stay within
/// `max_bytes` and `max_listings` (an `Arc` being served finishes before dropping).
struct ReaddirCache {
    max_bytes: usize,
    max_listings: usize,
    listings: HashMap<(NodeId, [u8; 8]), CachedListingEntry>,
    bytes: usize,
    tick: u64,
}

impl ReaddirCache {
    fn new() -> Self {
        Self::with_limits(READDIR_CACHE_MAX_BYTES, READDIR_CACHE_MAX_LISTINGS)
    }

    fn with_limits(max_bytes: usize, max_listings: usize) -> Self {
        Self {
            max_bytes,
            max_listings,
            listings: HashMap::new(),
            bytes: 0,
            tick: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn get(&mut self, key: &(NodeId, [u8; 8])) -> Option<Arc<CachedListing>> {
        let tick = self.next_tick();
        let entry = self.listings.get_mut(key)?;
        entry.touch = tick;
        Some(Arc::clone(&entry.listing))
    }

    /// Inserts `listing` within cache limits and returns the cached `Arc` (an
    /// existing one when another thread populated the same key first).
    fn insert(
        &mut self,
        key: (NodeId, [u8; 8]),
        listing: Arc<CachedListing>,
    ) -> Arc<CachedListing> {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        if listing.charge > self.max_bytes || self.max_listings == 0 {
            return listing;
        }
        while self.bytes.saturating_add(listing.charge) > self.max_bytes
            || self.listings.len() >= self.max_listings
        {
            let victim = self
                .listings
                .iter()
                .map(|(k, entry)| (*k, entry.touch))
                .min_by_key(|(_, touch)| *touch)
                .map(|(k, _)| k);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.listings.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(removed.listing.charge);
            }
        }
        let touch = self.next_tick();
        self.bytes = self.bytes.saturating_add(listing.charge);
        self.listings.insert(
            key,
            CachedListingEntry {
                listing: Arc::clone(&listing),
                touch,
            },
        );
        listing
    }
}

/// NFSv4.1 read-only `COMPOUND` dispatcher over a [`Vfs`] snapshot.
///
/// `NfsServer` is `Send + Sync`: mutable state lives in internal mutexes guarding
/// only the bounded client/session table and the bounded directory-listing
/// cache. File handles are stateless (`epoch`, `NodeId`); stateids returned by
/// `OPEN`/`CLOSE` are stateless non-special tokens whose `seqid` is incremented on
/// `CLOSE`.
pub struct NfsServer {
    vfs: Arc<dyn Vfs>,
    epoch: u32,
    sessions: Mutex<SessionTable>,
    readdir_cache: Mutex<ReaddirCache>,
}

impl NfsServer {
    /// Creates a server with a fresh `epoch` derived from the system clock.
    #[must_use]
    pub fn new(vfs: Arc<dyn Vfs>) -> Self {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| (d.as_secs() as u32) ^ d.subsec_nanos())
            .max(1);
        Self::with_epoch(vfs, epoch)
    }

    /// Creates a server with an explicit `epoch` (deterministic tests).
    #[must_use]
    pub fn with_epoch(vfs: Arc<dyn Vfs>, epoch: u32) -> Self {
        Self {
            vfs,
            epoch,
            sessions: Mutex::new(SessionTable::new()),
            readdir_cache: Mutex::new(ReaddirCache::new()),
        }
    }

    /// Returns this server instance's filehandle epoch.
    #[must_use]
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    fn lock_sessions(&self) -> MutexGuard<'_, SessionTable> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_readdir_cache(&self) -> MutexGuard<'_, ReaddirCache> {
        self.readdir_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cookieverf(&self) -> [u8; 8] {
        let mut v = [0u8; 8];
        v[0..4].copy_from_slice(&self.epoch.to_be_bytes());
        v[4..8].copy_from_slice(&(self.epoch ^ 0x4756_4653).to_be_bytes());
        v
    }

    fn cookieverf_for(&self, node: NodeId) -> [u8; 8] {
        match self.vfs.dir_version(node) {
            Some(version) => version.to_be_bytes(),
            None => self.cookieverf(),
        }
    }

    /// Executes a `COMPOUND4args` XDR payload.
    ///
    /// Returns `Ok(COMPOUND4res bytes)` on normal execution (including when
    /// an operation fails with an NFS status such as `NFS4ERR_NOENT` or
    /// `NFS4ERR_BADXDR` inside `resarray`). Execution stops at the first
    /// failing operation; later ops are neither executed nor included.
    ///
    /// Returns `Err(CompoundGarbage)` for top-level `COMPOUND4args` framing
    /// failures: bad/truncated/overlong `tag` (> 8192 bytes), missing
    /// `minorversion`, bad `argarray` count (count > 1024 or count exceeding
    /// remaining bytes / 4), unreadable 4-byte `opnum` words in `argarray`,
    /// or trailing bytes after all declared ops succeeded without failure. Retransmissions of a leading `SEQUENCE` return the cached
    /// COMPOUND reply verbatim without executing later ops.
    ///
    /// In-flight duplicate `SEQUENCE` on a slot receives `NFS4ERR_DELAY` on
    /// `SEQUENCE` (RFC §2.10.6.2). An uncached retransmission never gets
    /// `NFS4ERR_RETRY_UNCACHED_REP` on a leading `SEQUENCE` (RFC §2.10.6.1.3):
    /// it gets `SEQUENCE` OK plus a second `resarray` entry with status
    /// `NFS4ERR_RETRY_UNCACHED_REP` (or the RFC-permitted alternative status
    /// for an illegal, v4.0-only or second `SEQUENCE` op). A sole uncached
    /// retried `SEQUENCE` gets a side-effect-free `SEQUENCE` OK reply.
    ///
    /// # Errors
    ///
    /// Returns [`CompoundGarbage`] for the top-level framing failures listed
    /// above (mapped to RPC `ACCEPT_GARBAGE_ARGS` by `handle_call`).
    pub fn handle_compound(&self, args: &[u8]) -> Result<Vec<u8>, CompoundGarbage> {
        let mut dec = Decoder::new(args);
        let tag = dec
            .bytes_max(MAX_TAG_BYTES)
            .map_err(|_| CompoundGarbage)?
            .to_vec();
        let minor = dec.u32().map_err(|_| CompoundGarbage)?;
        if minor != 1 {
            return Ok(encode_compound_res(NFS4ERR_MINOR_VERS_MISMATCH, &tag, &[]));
        }
        let count = dec
            .array_len(MAX_COMPOUND_OPS)
            .map_err(|_| CompoundGarbage)?;
        // Every argarray element has at least a 4-byte opnum: a count that
        // cannot even fit in remaining bytes is framing truncation.
        if count > dec.remaining() / 4 {
            return Err(CompoundGarbage);
        }

        let tag_overhead = 4 + tag.len() + xdr::padding(tag.len());
        // Internal 1 MiB budget includes the 24-byte accepted RPC reply header
        // (RFC ca_maxresponsesize also includes it, but excludes record marker).
        let internal_body_budget =
            COMPOUND_REPLY_BUDGET.saturating_sub(rpc::ACCEPTED_REPLY_HEADER_BYTES);
        let mut ctx = CompoundCtx {
            used: 4 + tag_overhead + 4, // status + tag + resarray length word
            budget: internal_body_budget,
            ..CompoundCtx::default()
        };
        let mut results: Vec<(u32, u32, Vec<u8>)> = Vec::new();
        let mut overall = NFS4_OK;
        let mut cache_target: Option<([u8; 16], u32, u32, bool)> = None;
        let mut start_index = 0usize;
        let mut force_cache = false;

        if count > 0 {
            let mut peek = dec.clone();
            let op0 = peek.u32().map_err(|_| CompoundGarbage)?;
            if op0 == OP_SEQUENCE
                && let Ok(seq_args) = decode_sequence_args(&mut peek)
            {
                // RFC 15.1.3.11 / §18.36.3: enforce negotiated ca_maxoperations.
                // Checked before begin_sequence so SEQUENCE is not executed,
                // slot sequenceid is unchanged, and resarray is empty.
                if let Some(max_ops) = self
                    .lock_sessions()
                    .session_max_operations(&seq_args.sessionid)
                    && u64::try_from(count).unwrap_or(u64::MAX) > u64::from(max_ops)
                {
                    return Ok(encode_compound_res(NFS4ERR_TOO_MANY_OPS, &tag, &[]));
                }

                let start = self.lock_sessions().begin_sequence(
                    &seq_args.sessionid,
                    seq_args.seqid,
                    seq_args.slotid,
                    seq_args.highest_slotid,
                );
                match start {
                    SeqStart::Replay(cached) => return Ok(cached),
                    SeqStart::Reject(status) => {
                        // SEQUENCE4res failure body is `default: void`.
                        return Ok(encode_compound_res(
                            status,
                            &tag,
                            &[(OP_SEQUENCE, status, Vec::new())],
                        ));
                    }
                    SeqStart::Uncached => {
                        // RFC 2.10.6.1.3: never return RETRY_UNCACHED_REP on a
                        // leading SEQUENCE; reply with SEQUENCE OK + second op
                        // result carrying RETRY_UNCACHED_REP (or an allowed
                        // alternative status for illegal/SEQUENCE_POS second ops).
                        let seq_body = sequence_ok_body(&seq_args);
                        if count == 1 {
                            // Sole SEQUENCE has no second op to carry
                            // RETRY_UNCACHED_REP; a SEQUENCE-only reply has no
                            // side effects, so return (and cache) SEQUENCE OK.
                            let reply_bytes = encode_compound_res(
                                NFS4_OK,
                                &tag,
                                &[(OP_SEQUENCE, NFS4_OK, seq_body)],
                            );
                            self.lock_sessions().cache_reply(
                                &seq_args.sessionid,
                                seq_args.slotid,
                                seq_args.seqid,
                                seq_args.cachethis,
                                &reply_bytes,
                            );
                            return Ok(reply_bytes);
                        }
                        // Second opnum word sits right after decoded SEQUENCE
                        // args on `peek`; unreadable opnum is argarray framing.
                        let second_opnum = peek.u32().map_err(|_| CompoundGarbage)?;
                        let (second_item, overall_status) =
                            uncached_retry_second_entry(second_opnum);
                        return Ok(encode_compound_res(
                            overall_status,
                            &tag,
                            &[(OP_SEQUENCE, NFS4_OK, seq_body), second_item],
                        ));
                    }
                    SeqStart::New => {
                        // Consume leading SEQUENCE on the real decoder;
                        // already verified decodable on identical `peek` bytes.
                        if dec.u32().is_err() || decode_sequence_args(&mut dec).is_err() {
                            self.lock_sessions().clear_in_flight(
                                &seq_args.sessionid,
                                seq_args.slotid,
                                seq_args.seqid,
                            );
                            return Err(CompoundGarbage);
                        }
                        let body = sequence_ok_body(&seq_args);
                        ctx.used += 8 + body.len();
                        let limits = self
                            .lock_sessions()
                            .session_response_limits(&seq_args.sessionid);
                        if let Some((resp_size, cached_size)) = limits {
                            ctx.budget = ctx
                                .budget
                                .min(resp_size.saturating_sub(rpc::ACCEPTED_REPLY_HEADER_BYTES));
                            ctx.budget = ctx.budget.min(internal_body_budget);
                            if seq_args.cachethis {
                                ctx.cache_budget = Some(
                                    cached_size.saturating_sub(rpc::ACCEPTED_REPLY_HEADER_BYTES),
                                );
                            }
                        }
                        results.push((OP_SEQUENCE, NFS4_OK, body));
                        ctx.seq_prefix_sid = Some(seq_args.sessionid);
                        cache_target = Some((
                            seq_args.sessionid,
                            seq_args.slotid,
                            seq_args.seqid,
                            seq_args.cachethis,
                        ));
                        start_index = 1;
                    }
                }
            }
        }

        // Execute remaining ops; ensure in_flight is cleared on every exit
        // path even when returning Err(CompoundGarbage).
        let exec_result: Result<Vec<u8>, CompoundGarbage> = (|| {
            for index in start_index..count {
                let opnum = dec.u32().map_err(|_| CompoundGarbage)?;
                let mut outcome = self.exec_op(opnum, &mut dec, &mut ctx, index, count);
                if outcome.status == NFS4_OK {
                    let candidate = ctx
                        .used
                        .saturating_add(8)
                        .saturating_add(outcome.body.len());
                    if candidate > ctx.budget {
                        // RFC 5661 §2.10.6.4: offending op returns REP_TOO_BIG
                        // and the COMPOUND batch stops on the first failure.
                        outcome = fail_for_op(outcome.resop, NFS4ERR_REP_TOO_BIG);
                    } else if let Some(cb) = ctx.cache_budget
                        && candidate > cb
                    {
                        // cachethis=true and reply exceeds ca_maxresponsesize_cached:
                        // compact error must be cached so retries replay it.
                        outcome = fail_for_op(outcome.resop, NFS4ERR_REP_TOO_BIG_TO_CACHE);
                        force_cache = true;
                    }
                }
                let item_len = 8 + outcome.body.len();
                if ctx.used.saturating_add(item_len) > ctx.budget {
                    // Only reachable when the echoed tag/prefix itself already
                    // exceeds a tiny budget: return a minimal compact failure.
                    let status = if outcome.status != NFS4_OK {
                        outcome.status
                    } else {
                        NFS4ERR_REP_TOO_BIG
                    };
                    let fallback = fail_for_op(outcome.resop, status);
                    let mut kept: Vec<(u32, u32, Vec<u8>)> = if start_index == 1 {
                        results[..1].to_vec()
                    } else {
                        Vec::new()
                    };
                    kept.push((fallback.resop, status, fallback.body));
                    let with_tag = encode_compound_res(status, &tag, &kept);
                    return Ok(if with_tag.len() <= ctx.budget {
                        with_tag
                    } else {
                        encode_compound_res(status, &[], &kept)
                    });
                }
                ctx.used += item_len;
                let failed = outcome.status != NFS4_OK;
                if failed {
                    overall = outcome.status;
                }
                results.push((outcome.resop, outcome.status, outcome.body));
                if failed {
                    break;
                }
            }

            // Trailing bytes after a fully successful argarray are garbage;
            // bytes after an op failure belong to the unread tail of that failed
            // op's args or to unexecuted ops in argarray.
            if overall == NFS4_OK && !dec.is_empty() {
                return Err(CompoundGarbage);
            }
            Ok(encode_compound_res(overall, &tag, &results))
        })();

        match exec_result {
            Ok(reply_bytes) => {
                if let Some((sid, slot, seqid, cachethis)) = cache_target {
                    self.lock_sessions().cache_reply_mode(
                        &sid,
                        slot,
                        seqid,
                        cachethis,
                        &reply_bytes,
                        force_cache,
                    );
                }
                Ok(reply_bytes)
            }
            Err(e) => {
                if let Some((sid, slot, seqid, _)) = cache_target {
                    self.lock_sessions().clear_in_flight(&sid, slot, seqid);
                }
                Err(e)
            }
        }
    }

    /// Handles an unframed ONC-RPC call message and returns the unframed RPC
    /// reply message, or `Ok(None)` when the record must be dropped.
    ///
    /// Checks program (`100003`), version (`4`) and procedure: procedure `0`
    /// (`NULL`) returns an empty `accepted_success`; procedure `1`
    /// (`COMPOUND`) runs `handle_compound` (top-level framing errors return
    /// `ACCEPT_GARBAGE_ARGS`); other procedures return `ACCEPT_PROC_UNAVAIL`.
    /// Any credentials flavour (`AUTH_SYS`, `AUTH_NONE` or other) is accepted
    /// and never rejected on RPC or COMPOUND grounds.
    ///
    /// # Errors
    ///
    /// Returns [`rpc::Error`] if the RPC call header XDR is malformed in a way
    /// that prevents normal header processing.
    pub fn handle_call(&self, message: &[u8]) -> Result<Option<Vec<u8>>, rpc::Error> {
        let mut dec = Decoder::new(message);
        let call = match rpc::decode_call(&mut dec) {
            Ok(call) => call,
            Err(rpc::Error::RpcVersion { xid, .. }) => {
                return Ok(Some(rpc::rpc_mismatch(
                    xid,
                    rpc::RPC_VERSION,
                    rpc::RPC_VERSION,
                )));
            }
            Err(rpc::Error::NotACall { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        if call.program != rpc::PROG_NFS {
            return Ok(Some(rpc::accepted_error(
                call.xid,
                rpc::ACCEPT_PROG_UNAVAIL,
            )));
        }
        if call.version != rpc::NFS_V4 {
            return Ok(Some(rpc::prog_mismatch(call.xid, rpc::NFS_V4, rpc::NFS_V4)));
        }
        if call.procedure == 0 {
            return Ok(Some(rpc::accepted_success(call.xid, &[])));
        }
        if call.procedure != rpc::PROC_COMPOUND {
            return Ok(Some(rpc::accepted_error(
                call.xid,
                rpc::ACCEPT_PROC_UNAVAIL,
            )));
        }
        let compound_args = &message[dec.pos()..];
        match self.handle_compound(compound_args) {
            Ok(compound_res) => Ok(Some(rpc::accepted_success(call.xid, &compound_res))),
            Err(CompoundGarbage) => Ok(Some(rpc::accepted_error(
                call.xid,
                rpc::ACCEPT_GARBAGE_ARGS,
            ))),
        }
    }

    /// Handles a record-marked RPC call record and returns the record-marked
    /// reply bytes ready to write to the socket (`Ok(None)` to drop).
    ///
    /// # Errors
    ///
    /// Propagates `rpc::read_record` framing/record-too-large errors and
    /// `rpc::write_record` errors (never silently drops `write_record`
    /// failures). The 1 MiB total RPC reply budget (24-byte RPC header plus
    /// COMPOUND body; plus a 4-byte record marker) and session
    /// `ca_maxresponsesize` cap keep replies well below `rpc::MAX_RECORD_SIZE`.
    pub fn handle_record(&self, record: &[u8]) -> Result<Option<Vec<u8>>, rpc::Error> {
        let mut reader = std::io::Cursor::new(record);
        let Some(message) = rpc::read_record(&mut reader)? else {
            return Ok(None);
        };
        let Some(reply) = self.handle_call(&message)? else {
            return Ok(None);
        };
        let mut framed = Vec::new();
        rpc::write_record(&mut framed, &reply)?;
        Ok(Some(framed))
    }

    fn exec_op(
        &self,
        opnum: u32,
        dec: &mut Decoder<'_>,
        ctx: &mut CompoundCtx,
        index: usize,
        total: usize,
    ) -> OpOutcome {
        match opnum {
            OP_PUTROOTFH | OP_PUTPUBFH => {
                ctx.cfh = Some(self.vfs.root());
                OpOutcome::ok_void(opnum)
            }
            OP_PUTFH => self.op_putfh(dec, ctx),
            OP_GETFH => self.op_getfh(ctx),
            OP_LOOKUP => self.op_lookup(dec, ctx),
            OP_LOOKUPP => self.op_lookupp(ctx),
            OP_SAVEFH => match ctx.cfh {
                Some(node) => {
                    ctx.savedfh = Some(node);
                    OpOutcome::ok_void(OP_SAVEFH)
                }
                None => OpOutcome::fail(OP_SAVEFH, NFS4ERR_NOFILEHANDLE),
            },
            OP_RESTOREFH => match ctx.savedfh {
                Some(saved) => {
                    ctx.cfh = Some(saved);
                    OpOutcome::ok_void(OP_RESTOREFH)
                }
                None => OpOutcome::fail(OP_RESTOREFH, NFS4ERR_RESTOREFH),
            },
            OP_GETATTR => self.op_getattr(dec, ctx),
            OP_ACCESS => self.op_access(dec, ctx),
            OP_READ => self.op_read(dec, ctx),
            OP_READDIR => self.op_readdir(dec, ctx),
            OP_READLINK => self.op_readlink(ctx),
            OP_OPEN => self.op_open(dec, ctx),
            OP_CLOSE => self.op_close(dec),
            OP_SECINFO => self.op_secinfo(dec, ctx, true),
            OP_SECINFO_NO_NAME => self.op_secinfo(dec, ctx, false),
            OP_VERIFY => self.op_verify_nverify(dec, ctx, OP_VERIFY),
            OP_NVERIFY => self.op_verify_nverify(dec, ctx, OP_NVERIFY),
            OP_SETATTR => self.op_write_args_guard(dec, OP_SETATTR, decode_fattr_setattr, ctx),
            OP_WRITE => self.op_write_args_guard(dec, OP_WRITE, decode_write_args, ctx),
            OP_CREATE => self.op_write_args_guard(dec, OP_CREATE, decode_create_args, ctx),
            OP_COMMIT => self.op_write_args_guard(dec, OP_COMMIT, decode_commit_args, ctx),
            OP_LINK => self.op_write_args_guard(dec, OP_LINK, decode_link_args, ctx),
            OP_REMOVE => self.op_write_args_guard(dec, OP_REMOVE, decode_remove_args, ctx),
            OP_RENAME => self.op_write_args_guard(dec, OP_RENAME, decode_rename_args, ctx),
            OP_LAYOUTCOMMIT => {
                self.op_write_args_guard(dec, OP_LAYOUTCOMMIT, decode_layoutcommit_args, ctx)
            }
            OP_EXCHANGE_ID => self.op_exchange_id(dec, ctx, index, total),
            OP_CREATE_SESSION => self.op_create_session(dec, ctx, index, total),
            OP_SEQUENCE => match decode_sequence_args(dec) {
                Ok(_) => OpOutcome::fail(OP_SEQUENCE, NFS4ERR_SEQUENCE_POS),
                Err(_) => bad_xdr_for(OP_SEQUENCE),
            },
            OP_RECLAIM_COMPLETE => match dec.bool() {
                Ok(true) if ctx.cfh.is_none() => {
                    OpOutcome::fail(OP_RECLAIM_COMPLETE, NFS4ERR_NOFILEHANDLE)
                }
                Ok(_) => OpOutcome::ok_void(OP_RECLAIM_COMPLETE),
                Err(_) => bad_xdr_for(OP_RECLAIM_COMPLETE),
            },
            OP_DESTROY_SESSION => self.op_destroy_session(dec, ctx, index, total),
            OP_DESTROY_CLIENTID => self.op_destroy_clientid(dec, ctx, index, total),
            OP_BIND_CONN_TO_SESSION => self.op_bind_conn(dec),
            OP_BACKCHANNEL_CTL => OpOutcome::fail(opnum, NFS4ERR_NOTSUPP),
            OP_OPENATTR
            | OP_OPEN_CONFIRM
            | OP_OPEN_DOWNGRADE
            | super::OP_DELEGPURGE
            | super::OP_DELEGRETURN
            | super::OP_LOCK
            | super::OP_LOCKT
            | super::OP_LOCKU
            | super::OP_RENEW
            | super::OP_SETCLIENTID
            | super::OP_SETCLIENTID_CONFIRM
            | super::OP_RELEASE_LOCKOWNER
            | super::OP_FREE_STATEID
            | super::OP_GET_DIR_DELEGATION
            | super::OP_GETDEVICEINFO
            | super::OP_GETDEVICELIST
            | super::OP_LAYOUTGET
            | super::OP_LAYOUTRETURN
            | super::OP_SET_SSV
            | super::OP_TEST_STATEID
            | super::OP_WANT_DELEGATION => OpOutcome::fail(opnum, NFS4ERR_NOTSUPP),
            _ => OpOutcome::fail(OP_ILLEGAL, super::NFS4ERR_OP_ILLEGAL),
        }
    }

    fn op_write_args_guard(
        &self,
        dec: &mut Decoder<'_>,
        opnum: u32,
        decode: fn(&mut Decoder<'_>) -> Result<(), XdrError>,
        ctx: &CompoundCtx,
    ) -> OpOutcome {
        // Order: (a) decode args (BADXDR), (b) CFH presence, (c) ROFS.
        if decode(dec).is_err() {
            return bad_xdr_for(opnum);
        }
        if ctx.cfh.is_none() {
            return ctx.write_fail(opnum, NFS4ERR_NOFILEHANDLE);
        }
        ctx.write_fail(opnum, NFS4ERR_ROFS)
    }

    fn op_putfh(&self, dec: &mut Decoder<'_>, ctx: &mut CompoundCtx) -> OpOutcome {
        let raw = match dec.bytes_max(128) {
            Ok(raw) => raw,
            Err(_) => return bad_xdr_for(OP_PUTFH),
        };
        let node = match fh::decode(raw, self.epoch) {
            Ok(node) => node,
            Err(fh::FhError::BadHandle) => return OpOutcome::fail(OP_PUTFH, NFS4ERR_BADHANDLE),
            Err(fh::FhError::Stale) => return OpOutcome::fail(OP_PUTFH, NFS4ERR_STALE),
        };
        match self.vfs.getattr(node) {
            Ok(_) => {
                ctx.cfh = Some(node);
                OpOutcome::ok_void(OP_PUTFH)
            }
            Err(e) => OpOutcome::fail(OP_PUTFH, vfs_status(e)),
        }
    }

    fn op_getfh(&self, ctx: &CompoundCtx) -> OpOutcome {
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_GETFH, NFS4ERR_NOFILEHANDLE);
        };
        let mut enc = Encoder::new();
        enc.bytes(&fh::encode(self.epoch, node));
        OpOutcome::ok_body(OP_GETFH, enc)
    }

    fn op_lookup(&self, dec: &mut Decoder<'_>, ctx: &mut CompoundCtx) -> OpOutcome {
        let raw_name = match decode_component(dec) {
            Ok(raw) => raw,
            Err(_) => return bad_xdr_for(OP_LOOKUP),
        };
        let Some(cfh) = ctx.cfh else {
            return OpOutcome::fail(OP_LOOKUP, NFS4ERR_NOFILEHANDLE);
        };
        match check_component(raw_name, self.vfs.statfs().name_max) {
            Ok(name) => match self.vfs.lookup(cfh, name) {
                Ok(child) => {
                    ctx.cfh = Some(child);
                    OpOutcome::ok_void(OP_LOOKUP)
                }
                Err(e) => OpOutcome::fail(OP_LOOKUP, vfs_status(e)),
            },
            Err(status) => OpOutcome::fail(OP_LOOKUP, status),
        }
    }

    fn op_lookupp(&self, ctx: &mut CompoundCtx) -> OpOutcome {
        let Some(cfh) = ctx.cfh else {
            return OpOutcome::fail(OP_LOOKUPP, NFS4ERR_NOFILEHANDLE);
        };
        let attr = match self.vfs.getattr(cfh) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(OP_LOOKUPP, vfs_status(e)),
        };
        if attr.kind != NodeKind::Dir {
            return OpOutcome::fail(OP_LOOKUPP, NFS4ERR_NOTDIR);
        }
        match self.vfs.parent(cfh) {
            Ok(parent) => {
                ctx.cfh = Some(parent);
                OpOutcome::ok_void(OP_LOOKUPP)
            }
            // RFC 5661 §18.14.3: root has no parent -> NFS4ERR_NOENT.
            Err(VfsError::NotFound) => OpOutcome::fail(OP_LOOKUPP, NFS4ERR_NOENT),
            Err(e) => OpOutcome::fail(OP_LOOKUPP, vfs_status(e)),
        }
    }

    fn op_getattr(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx) -> OpOutcome {
        let mask = match decode_bitmap(dec) {
            Ok(mask) => mask,
            Err(_) => return bad_xdr_for(OP_GETATTR),
        };
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_GETATTR, NFS4ERR_NOFILEHANDLE);
        };
        let attr = match self.vfs.getattr(node) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(OP_GETATTR, vfs_status(e)),
        };
        let st = self.vfs.statfs();
        let mut enc = Encoder::new();
        write_fattr(
            &mut enc,
            node,
            &attr,
            &st,
            &mask,
            &fh::encode(self.epoch, node),
        );
        OpOutcome::ok_body(OP_GETATTR, enc)
    }

    fn op_access(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx) -> OpOutcome {
        let access = match dec.u32() {
            Ok(access) => access,
            Err(_) => return bad_xdr_for(OP_ACCESS),
        };
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_ACCESS, NFS4ERR_NOFILEHANDLE);
        };
        if let Err(e) = self.vfs.getattr(node) {
            return OpOutcome::fail(OP_ACCESS, vfs_status(e));
        }
        let mut enc = Encoder::new();
        enc.u32(ACCESS_SUPPORTED);
        enc.u32(access & ACCESS_SUPPORTED);
        OpOutcome::ok_body(OP_ACCESS, enc)
    }

    fn op_read(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx) -> OpOutcome {
        let args = match decode_read_args(dec) {
            Ok(args) => args,
            Err(_) => return bad_xdr_for(OP_READ),
        };
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_READ, NFS4ERR_NOFILEHANDLE);
        };
        let attr = match self.vfs.getattr(node) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(OP_READ, vfs_status(e)),
        };
        match attr.kind {
            NodeKind::Dir => return OpOutcome::fail(OP_READ, NFS4ERR_ISDIR),
            NodeKind::Symlink => return OpOutcome::fail(OP_READ, NFS4ERR_SYMLINK),
            NodeKind::File => {}
        }

        // Remaining budget for READ data (op_budget already leaves 8 bytes
        // for a trailing error item) minus 8 item header + 8 eof/length words;
        // round down to 4 so XDR string padding cannot overflow the budget.
        let budget_left = ctx.op_budget().saturating_sub(8 + 8) & !3;
        let mut want = usize::try_from(args.count)
            .unwrap_or(MAX_READ_BYTES)
            .min(MAX_READ_BYTES)
            .min(budget_left);
        if args.offset >= attr.size {
            want = 0;
        } else {
            let rem_usize = usize::try_from(attr.size - args.offset).unwrap_or(usize::MAX);
            want = want.min(rem_usize);
        }
        let mut buf = vec![0u8; want];
        let n = if want == 0 {
            0
        } else {
            match self.vfs.read(node, args.offset, &mut buf) {
                Ok(n) => n.min(buf.len()),
                Err(e) => return OpOutcome::fail(OP_READ, vfs_status(e)),
            }
        };
        buf.truncate(n);
        let eof = args.offset.saturating_add(n as u64) >= attr.size;
        let mut enc = Encoder::new();
        enc.bool(eof);
        enc.bytes(&buf);
        OpOutcome::ok_body(OP_READ, enc)
    }

    fn op_readdir(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx) -> OpOutcome {
        let args = match decode_readdir_args(dec) {
            Ok(args) => args,
            Err(_) => return bad_xdr_for(OP_READDIR),
        };
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_NOFILEHANDLE);
        };
        if matches!(args.cookie, 1 | 2) {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_BAD_COOKIE);
        }
        // RFC 5661 §18.23.3: non-zero cookie must carry matching cookieverf.
        let expected_verf = self.cookieverf_for(node);
        if args.cookie != 0 && args.cookieverf != expected_verf {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_NOT_SAME);
        }

        // maxcount bounds READDIR4resok bytes (RFC 18.23.3); op_budget leaves
        // 8 bytes for a trailing error item, subtract outer 8 op/status bytes.
        let maxcount = usize::try_from(args.maxcount).unwrap_or(usize::MAX);
        let max_resok = maxcount.min(ctx.op_budget().saturating_sub(8));
        // Fixed READDIR4resok overhead: cookieverf 8 + null next 4 + eof 4 = 16.
        if max_resok < 16 {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_TOOSMALL);
        }

        self.readdir_page(
            node,
            &args,
            max_resok,
            expected_verf,
            READDIR_CACHE_MAX_BYTES,
        )
    }

    /// Serves a READDIR page from the bounded listing cache when the directory
    /// fits in memory, otherwise via the memory-bounded streaming cursor.
    /// `max_listing_charge` is parameterized for unit tests; production callers
    /// pass `READDIR_CACHE_MAX_BYTES`.
    fn readdir_page(
        &self,
        node: NodeId,
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
        max_listing_charge: usize,
    ) -> OpOutcome {
        match self.cached_listing(node, expected_verf, max_listing_charge) {
            Ok(Some(listing)) => {
                self.readdir_from_slice(&listing.entries, args, max_resok, expected_verf)
            }
            Ok(None) => self.readdir_streaming(node, args, max_resok, expected_verf),
            Err(e) => OpOutcome::fail(OP_READDIR, vfs_status(e)),
        }
    }

    /// Returns the cached listing for `(dir, cookieverf)`, loading it in bounded
    /// `Vfs::readdir` chunks at most once per cache lifetime. Returns `Ok(None)`
    /// without caching when the listing would exceed `max_listing_charge`.
    /// Never holds the cache lock across a `Vfs::readdir` call.
    fn cached_listing(
        &self,
        dir: NodeId,
        cookieverf: [u8; 8],
        max_listing_charge: usize,
    ) -> Result<Option<Arc<CachedListing>>, VfsError> {
        let key = (dir, cookieverf);
        if let Some(hit) = self.lock_readdir_cache().get(&key) {
            return Ok(Some(hit));
        }

        let mut entries = Vec::new();
        let mut after: Option<String> = None;
        let mut charge = READDIR_CACHE_MIN_CHARGE;
        loop {
            let chunk = self.vfs.readdir(dir, after.as_deref(), READDIR_CHUNK)?;
            let Some(last) = chunk.last() else {
                break;
            };
            if after.as_deref() == Some(last.name.as_str()) {
                // Defend against a non-advancing Vfs cursor (contract violation).
                return Err(VfsError::Io);
            }
            let next_after = last.name.clone();
            for entry in chunk {
                let cost = size_of::<DirEntry>()
                    .saturating_add(entry.name.capacity())
                    .saturating_add(READDIR_CACHE_ENTRY_OVERHEAD);
                charge = charge.saturating_add(cost);
                if charge > max_listing_charge {
                    return Ok(None);
                }
                entries.push(entry);
            }
            after = Some(next_after);
        }

        entries.shrink_to_fit();
        let listing = Arc::new(CachedListing { entries, charge });
        Ok(Some(self.lock_readdir_cache().insert(key, listing)))
    }

    fn readdir_item(
        &self,
        idx: u64,
        entry: &DirEntry,
        attr_request: &[u32],
        st: &StatFs,
    ) -> (Vec<u8>, usize) {
        let mut item = Encoder::new();
        item.u32(1); // non-null entry pointer
        item.u64(idx.saturating_add(3)); // entry cookie (index + 3; never 0, 1, 2)
        item.bytes(entry.name.as_bytes());
        write_fattr(
            &mut item,
            entry.id,
            &entry.attr,
            st,
            attr_request,
            &fh::encode(self.epoch, entry.id),
        );
        let name_padded = entry.name.len() + xdr::padding(entry.name.len());
        (item.into_bytes(), 8 + 4 + name_padded)
    }

    /// O(page size) page encoding over a cached immutable directory listing.
    /// Cookie `c >= 3` resumes after the entry with cookie `c`, i.e. at zero-based
    /// entry index `c - 2`; out-of-range cookies yield an empty EOF page.
    fn readdir_from_slice(
        &self,
        entries: &[DirEntry],
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
    ) -> OpOutcome {
        let start_u64 = if args.cookie == 0 {
            0
        } else {
            args.cookie.saturating_sub(2)
        };
        if start_u64 >= entries.len() as u64 {
            return empty_readdir_ok(expected_verf);
        }
        let start = usize::try_from(start_u64)
            .unwrap_or(usize::MAX)
            .min(entries.len());
        let st = self.vfs.statfs();
        let dircount = usize::try_from(args.dircount).unwrap_or(usize::MAX);
        let mut dir_used = 0usize; // cookie + encoded name bytes
        let mut list = Encoder::new();
        let mut included = 0usize;
        let mut unfit_first = false;

        for (offset, entry) in entries[start..].iter().enumerate() {
            let idx = u64::try_from(start + offset).unwrap_or(u64::MAX - 3);
            let (item_bytes, entry_dir_cost) =
                self.readdir_item(idx, entry, &args.attr_request, &st);
            let candidate_resok_len = 16 + list.len() + item_bytes.len();
            if candidate_resok_len > max_resok {
                if included == 0 {
                    unfit_first = true;
                }
                break;
            }
            // `dircount` is a hint per RFC 18.23.3: applied after >=1 entry.
            if included > 0 && dir_used.saturating_add(entry_dir_cost) > dircount {
                break;
            }
            list.raw(&item_bytes);
            dir_used = dir_used.saturating_add(entry_dir_cost);
            included += 1;
        }

        if unfit_first {
            // Cannot fit even one entry within maxcount -> TOOSMALL (void body).
            return OpOutcome::fail(OP_READDIR, NFS4ERR_TOOSMALL);
        }
        let eof = start.saturating_add(included) >= entries.len();
        let mut enc = Encoder::new();
        enc.fixed(&expected_verf);
        enc.raw(list.as_bytes());
        enc.u32(0); // null nextentry / entries pointer
        enc.bool(eof);
        OpOutcome::ok_body(OP_READDIR, enc)
    }

    /// Memory-bounded fallback for listings larger than the cache byte budget.
    /// Uses the same monotonic `index + 3` cookies without an index scan limit.
    fn readdir_streaming(
        &self,
        node: NodeId,
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
    ) -> OpOutcome {
        let mut cursor = EntryCursor::new(self.vfs.as_ref(), node);
        let mut skipped = 0u64;
        if args.cookie >= 3 {
            let skip_target = args.cookie - 2;
            while skipped < skip_target {
                match cursor.next() {
                    Ok(Some(_)) => skipped += 1,
                    Ok(None) => return empty_readdir_ok(expected_verf), // past end
                    Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
                }
            }
        }

        let st = self.vfs.statfs();
        let dircount = usize::try_from(args.dircount).unwrap_or(usize::MAX);
        let mut dir_used = 0usize;
        let mut list = Encoder::new();
        let mut included = 0usize;
        let mut unfit_first = false;

        loop {
            // Peek without consuming so a budget-rejected entry stays in
            // the cursor (keeping `eof` accurate for the next page).
            let (item_bytes, entry_dir_cost) = {
                let entry = match cursor.peek_entry() {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
                };
                let idx = skipped + included as u64;
                self.readdir_item(idx, entry, &args.attr_request, &st)
            };
            let candidate_resok_len = 16 + list.len() + item_bytes.len();
            if candidate_resok_len > max_resok {
                if included == 0 {
                    unfit_first = true;
                }
                break;
            }
            if included > 0 && dir_used.saturating_add(entry_dir_cost) > dircount {
                break;
            }
            match cursor.next() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
            }
            list.raw(&item_bytes);
            dir_used = dir_used.saturating_add(entry_dir_cost);
            included += 1;
        }

        if unfit_first {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_TOOSMALL);
        }
        let eof = match cursor.peek() {
            Ok(has_more) => !has_more,
            Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
        };

        let mut enc = Encoder::new();
        enc.fixed(&expected_verf);
        enc.raw(list.as_bytes());
        enc.u32(0);
        enc.bool(eof);
        OpOutcome::ok_body(OP_READDIR, enc)
    }

    fn op_readlink(&self, ctx: &CompoundCtx) -> OpOutcome {
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(OP_READLINK, NFS4ERR_NOFILEHANDLE);
        };
        match self.vfs.readlink(node) {
            Ok(target) => {
                let mut enc = Encoder::new();
                enc.string(&target);
                OpOutcome::ok_body(OP_READLINK, enc)
            }
            Err(e) => OpOutcome::fail(OP_READLINK, vfs_status(e)),
        }
    }

    fn op_open(&self, dec: &mut Decoder<'_>, ctx: &mut CompoundCtx) -> OpOutcome {
        let args = match decode_open_args(dec) {
            Ok(args) => args,
            Err(OpenDecodeError::Xdr) => return bad_xdr_for(OP_OPEN),
            Err(OpenDecodeError::UnsupportedClaim) => {
                return OpOutcome::fail(OP_OPEN, NFS4ERR_NOTSUPP);
            }
        };
        // Order: CFH presence first, then create/ROFS, share_access validation.
        let Some(cfh) = ctx.cfh else {
            return OpOutcome::fail(OP_OPEN, NFS4ERR_NOFILEHANDLE);
        };
        if args.create {
            return OpOutcome::fail(OP_OPEN, NFS4ERR_ROFS);
        }
        if args.share_access & 0x3 == 0 {
            return OpOutcome::fail(OP_OPEN, NFS4ERR_INVAL);
        }
        // Write share access on a read-only filesystem -> NFS4ERR_ROFS.
        if args.share_access & OPEN4_SHARE_ACCESS_WRITE != 0 {
            return OpOutcome::fail(OP_OPEN, NFS4ERR_ROFS);
        }
        let node = match &args.target {
            OpenTarget::CurrentFh => cfh,
            OpenTarget::Name(raw_name) => {
                let name = match check_component(raw_name, self.vfs.statfs().name_max) {
                    Ok(name) => name,
                    Err(st) => return OpOutcome::fail(OP_OPEN, st),
                };
                match self.vfs.lookup(cfh, name) {
                    Ok(child) => child,
                    Err(e) => return OpOutcome::fail(OP_OPEN, vfs_status(e)),
                }
            }
        };
        let attr = match self.vfs.getattr(node) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(OP_OPEN, vfs_status(e)),
        };
        match attr.kind {
            NodeKind::Dir => return OpOutcome::fail(OP_OPEN, NFS4ERR_ISDIR),
            NodeKind::Symlink => return OpOutcome::fail(OP_OPEN, NFS4ERR_SYMLINK),
            NodeKind::File => {}
        }

        ctx.cfh = Some(node);
        let mut enc = Encoder::new();
        enc.u32(1); // stateid4 seqid = 1 (non-special)
        enc.u32(self.epoch);
        enc.u64(node);
        enc.bool(true);
        enc.u64(attr.change);
        enc.u64(attr.change);
        enc.u32(0); // rflags
        encode_bitmap(&mut enc, &[]); // attrset: empty bitmap4
        enc.u32(0); // delegation: OPEN_DELEGATE_NONE (0)
        OpOutcome::ok_body(OP_OPEN, enc)
    }

    fn op_close(&self, dec: &mut Decoder<'_>) -> OpOutcome {
        let parsed = (|| {
            let _seqid_arg = dec.u32()?;
            decode_stateid(dec)
        })();
        let Ok(st) = parsed else {
            return bad_xdr_for(OP_CLOSE);
        };
        // Stateless model: return input stateid with incremented non-zero seqid.
        let next_seq = st.seqid.wrapping_add(1).max(1);
        let mut enc = Encoder::new();
        enc.u32(next_seq);
        enc.fixed(&st.other);
        OpOutcome::ok_body(OP_CLOSE, enc)
    }

    fn op_secinfo(
        &self,
        dec: &mut Decoder<'_>,
        ctx: &mut CompoundCtx,
        with_name: bool,
    ) -> OpOutcome {
        let opnum = if with_name {
            OP_SECINFO
        } else {
            OP_SECINFO_NO_NAME
        };
        let name_raw = if with_name {
            match decode_component(dec) {
                Ok(raw) => raw.to_vec(),
                Err(_) => return bad_xdr_for(opnum),
            }
        } else {
            Vec::new()
        };
        let style = if !with_name {
            match dec.u32() {
                Ok(s) => s,
                Err(_) => return bad_xdr_for(opnum),
            }
        } else {
            0
        };

        // Always require CFH first. SECINFO (with name) and style PARENT
        // require a directory CFH; style CURRENT_FH accepts any kind.
        let Some(cfh) = ctx.cfh else {
            return OpOutcome::fail(opnum, NFS4ERR_NOFILEHANDLE);
        };
        let attr = match self.vfs.getattr(cfh) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(opnum, vfs_status(e)),
        };
        if (with_name || style == SECINFO_STYLE4_PARENT) && attr.kind != NodeKind::Dir {
            return OpOutcome::fail(opnum, NFS4ERR_NOTDIR);
        }

        if with_name {
            let name = match check_component(&name_raw, self.vfs.statfs().name_max) {
                Ok(name) => name,
                Err(st) => return OpOutcome::fail(opnum, st),
            };
            if let Err(e) = self.vfs.lookup(cfh, name) {
                return OpOutcome::fail(opnum, vfs_status(e));
            }
        } else {
            match style {
                SECINFO_STYLE4_CURRENT_FH => {}
                SECINFO_STYLE4_PARENT => match self.vfs.parent(cfh) {
                    Ok(_) => {}
                    // RFC 18.45.3: PARENT at root -> NFS4ERR_NOENT.
                    Err(VfsError::NotFound) => return OpOutcome::fail(opnum, NFS4ERR_NOENT),
                    Err(e) => return OpOutcome::fail(opnum, vfs_status(e)),
                },
                _ => return OpOutcome::fail(opnum, NFS4ERR_INVAL),
            }
        }

        // RFC 18.29.3 / 18.45.3: CFH is consumed on success.
        ctx.cfh = None;
        let mut enc = Encoder::new();
        enc.array_len(1);
        enc.u32(1); // AUTH_SYS (void secinfo4 arm)
        OpOutcome::ok_body(opnum, enc)
    }

    fn op_verify_nverify(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx, opnum: u32) -> OpOutcome {
        let Ok((req_mask, req_vals)) = decode_fattr_raw(dec) else {
            return bad_xdr_for(opnum);
        };
        let Some(node) = ctx.cfh else {
            return OpOutcome::fail(opnum, NFS4ERR_NOFILEHANDLE);
        };
        let attr = match self.vfs.getattr(node) {
            Ok(attr) => attr,
            Err(e) => return OpOutcome::fail(opnum, vfs_status(e)),
        };
        let req_norm = trim_bitmap(&req_mask);
        // RFC 5661 VERIFY/NVERIFY compare the requested attribute values, so
        // unsupported attributes are rejected explicitly instead of being
        // silently skipped (unlike GETATTR/READDIR — see `write_fattr`).
        if intersect(&req_norm, &supported_bitmap()) != req_norm {
            return OpOutcome::fail(opnum, NFS4ERR_ATTRNOTSUPP);
        }
        if !validate_attr_values(&req_norm, &req_vals) {
            return bad_xdr_for(opnum);
        }
        let expected = encode_attr_values(
            node,
            &attr,
            &self.vfs.statfs(),
            &req_norm,
            &fh::encode(self.epoch, node),
        );
        let same = expected == req_vals;
        // RFC 18.31.3: VERIFY mismatch -> NOT_SAME. RFC 18.15.3: NVERIFY match -> SAME.
        let status = if opnum == OP_VERIFY {
            if same { NFS4_OK } else { NFS4ERR_NOT_SAME }
        } else if same {
            NFS4ERR_SAME
        } else {
            NFS4_OK
        };
        if status == NFS4_OK {
            OpOutcome::ok_void(opnum)
        } else {
            OpOutcome::fail(opnum, status)
        }
    }

    fn op_exchange_id(
        &self,
        dec: &mut Decoder<'_>,
        ctx: &CompoundCtx,
        index: usize,
        total: usize,
    ) -> OpOutcome {
        let args = match decode_exchange_id_args(dec) {
            Ok(args) => args,
            Err(ExchangeIdError::Xdr) => return bad_xdr_for(OP_EXCHANGE_ID),
            Err(ExchangeIdError::UnsupportedProtect) => {
                return OpOutcome::fail(OP_EXCHANGE_ID, NFS4ERR_NOTSUPP);
            }
        };
        // RFC 18.35.3: undefined bits in eia_flags -> NFS4ERR_INVAL.
        if args.flags & !EXCHGID4_EIA_DEFINED_FLAGS != 0 {
            return OpOutcome::fail(OP_EXCHANGE_ID, NFS4ERR_INVAL);
        }
        // RFC 18.35.3: sole op unless preceded by SEQUENCE.
        if total != 1 && !(index >= 1 && ctx.seq_prefix_sid.is_some()) {
            return OpOutcome::fail(OP_EXCHANGE_ID, NFS4ERR_NOT_ONLY_OP);
        }
        let res = match self
            .lock_sessions()
            .exchange_id(&args.owner_id, args.verifier, args.flags)
        {
            Ok(res) => res,
            Err(status) => return OpOutcome::fail(OP_EXCHANGE_ID, status),
        };
        let mut enc = Encoder::new();
        enc.u64(res.clientid);
        enc.u32(res.seqid);
        // macOS NFS client requires an explicit pNFS role flag in eir_flags
        // (without EXCHGID4_FLAG_USE_NON_PNFS it fails EXCHANGE_ID with EINVAL).
        let mut eir_flags = EXCHGID4_FLAG_USE_NON_PNFS;
        if res.confirmed {
            eir_flags |= EXCHGID4_FLAG_CONFIRMED_R;
        }
        enc.u32(eir_flags);
        enc.u32(0); // state_protect4_r: SP4_NONE
        enc.u64(0);
        enc.bytes(b"gitmnt"); // so_major_id
        enc.bytes(b"gitmnt"); // eir_server_scope
        enc.array_len(0); // eir_server_impl_id<1>
        OpOutcome::ok_body(OP_EXCHANGE_ID, enc)
    }

    fn op_create_session(
        &self,
        dec: &mut Decoder<'_>,
        ctx: &CompoundCtx,
        index: usize,
        total: usize,
    ) -> OpOutcome {
        let args = match decode_create_session_args(dec) {
            Ok(args) => args,
            Err(CreateSessionError::Xdr) => return bad_xdr_for(OP_CREATE_SESSION),
            Err(CreateSessionError::UnsupportedCallbackAuth) => {
                return OpOutcome::fail(OP_CREATE_SESSION, NFS4ERR_NOTSUPP);
            }
        };
        // RFC 18.36.3: sole op unless preceded by SEQUENCE.
        if total != 1 && !(index >= 1 && ctx.seq_prefix_sid.is_some()) {
            return OpOutcome::fail(OP_CREATE_SESSION, NFS4ERR_NOT_ONLY_OP);
        }
        match self.lock_sessions().create_session(
            args.clientid,
            args.sequence,
            args.flags,
            &args.fore_attrs,
            &args.back_attrs,
        ) {
            Ok(body) => OpOutcome::ok_raw(OP_CREATE_SESSION, body),
            Err(status) => OpOutcome::fail(OP_CREATE_SESSION, status),
        }
    }

    fn op_destroy_session(
        &self,
        dec: &mut Decoder<'_>,
        ctx: &CompoundCtx,
        index: usize,
        total: usize,
    ) -> OpOutcome {
        let raw = match dec.fixed(16) {
            Ok(raw) => raw,
            Err(_) => return bad_xdr_for(OP_DESTROY_SESSION),
        };
        let mut sid = [0u8; 16];
        sid.copy_from_slice(raw);

        // RFC 18.37.3 placement rules:
        // - SEQUENCE of same session: must be final op;
        // - SEQUENCE of different session: any position except first;
        // - no SEQUENCE: must be sole op.
        let placement_ok = match ctx.seq_prefix_sid {
            Some(prefix_sid) if prefix_sid == sid => index + 1 == total,
            Some(_) => index >= 1,
            None => index == 0 && total == 1,
        };
        if !placement_ok {
            return OpOutcome::fail(OP_DESTROY_SESSION, NFS4ERR_NOT_ONLY_OP);
        }
        if self.lock_sessions().destroy_session(&sid) {
            OpOutcome::ok_void(OP_DESTROY_SESSION)
        } else {
            OpOutcome::fail(OP_DESTROY_SESSION, NFS4ERR_BADSESSION)
        }
    }

    fn op_destroy_clientid(
        &self,
        dec: &mut Decoder<'_>,
        ctx: &CompoundCtx,
        index: usize,
        total: usize,
    ) -> OpOutcome {
        let cid = match dec.u64() {
            Ok(cid) => cid,
            Err(_) => return bad_xdr_for(OP_DESTROY_CLIENTID),
        };
        // RFC 18.50.3 verbatim rules.
        let mut table = self.lock_sessions();
        match ctx.seq_prefix_sid {
            None => {
                if index != 0 || total != 1 {
                    return OpOutcome::fail(OP_DESTROY_CLIENTID, NFS4ERR_NOT_ONLY_OP);
                }
            }
            Some(seq_sid) => {
                // Same client ID as SEQUENCE's session -> CLIENTID_BUSY.
                if table.session_clientid(&seq_sid) == Some(cid) {
                    return OpOutcome::fail(OP_DESTROY_CLIENTID, NFS4ERR_CLIENTID_BUSY);
                }
            }
        }
        if !table.client_exists(cid) {
            return OpOutcome::fail(OP_DESTROY_CLIENTID, NFS4ERR_STALE_CLIENTID);
        }
        // RFC 18.50.3: active sessions of unexpired lease -> CLIENTID_BUSY.
        if table.client_has_sessions(cid) {
            return OpOutcome::fail(OP_DESTROY_CLIENTID, NFS4ERR_CLIENTID_BUSY);
        }
        table.destroy_clientid(cid);
        OpOutcome::ok_void(OP_DESTROY_CLIENTID)
    }

    fn op_bind_conn(&self, dec: &mut Decoder<'_>) -> OpOutcome {
        let parsed: Result<(Vec<u8>, u32, bool), XdrError> = (|| {
            let raw = dec.fixed(16)?;
            let dir = dec.u32()?;
            let rdma = dec.bool()?;
            Ok((raw.to_vec(), dir, rdma))
        })();
        let Ok((raw_sid, dir, rdma)) = parsed else {
            return bad_xdr_for(OP_BIND_CONN_TO_SESSION);
        };
        let mut sid = [0u8; 16];
        sid.copy_from_slice(&raw_sid);
        if !self.lock_sessions().session_exists(&sid) {
            return OpOutcome::fail(OP_BIND_CONN_TO_SESSION, NFS4ERR_BADSESSION);
        }
        let server_dir = match (dir & 1 != 0, dir & 2 != 0) {
            (true, true) => 3,
            (false, true) => 2,
            _ => 1,
        };
        let mut enc = Encoder::new();
        enc.fixed(&sid);
        enc.u32(server_dir);
        enc.bool(rdma);
        OpOutcome::ok_body(OP_BIND_CONN_TO_SESSION, enc)
    }
}

fn decode_fattr_setattr(dec: &mut Decoder<'_>) -> Result<(), XdrError> {
    decode_stateid(dec)?;
    decode_fattr_raw(dec)?;
    Ok(())
}

fn sequence_ok_body(args: &super::ops::SequenceArgs) -> Vec<u8> {
    // SEQUENCE4resok: sessionid4 + 5 uint32 fields (RFC 5661 §18.46).
    let mut enc = Encoder::new();
    enc.fixed(&args.sessionid);
    enc.u32(args.seqid);
    enc.u32(args.slotid);
    enc.u32(NUM_SLOTS - 1); // sr_highest_slotid (server's highest slot)
    enc.u32(NUM_SLOTS - 1); // sr_target_highest_slotid (64 slots -> 0..63)
    enc.u32(0); // sr_status_flags (no SEQ4_STATUS_* bits set)
    enc.into_bytes()
}

fn empty_readdir_ok(cookieverf: [u8; 8]) -> OpOutcome {
    let mut enc = Encoder::new();
    enc.fixed(&cookieverf);
    enc.u32(0); // empty list null pointer
    enc.bool(true); // eof = true
    OpOutcome::ok_body(OP_READDIR, enc)
}

/// Validates a single path component for SECINFO/LOOKUP (len > maxname
/// yields NAMETOOLONG, empty/`.`/`..`/`/`/NUL/non-UTF8 yields INVAL).
fn check_component(raw: &[u8], name_max: u32) -> Result<&str, u32> {
    if raw.len() > usize::try_from(name_max).unwrap_or(gitmnt_core::NAME_MAX) {
        return Err(NFS4ERR_NAMETOOLONG);
    }
    let Ok(name) = std::str::from_utf8(raw) else {
        return Err(NFS4ERR_INVAL);
    };
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(NFS4ERR_INVAL);
    }
    Ok(name)
}

struct EntryCursor<'a> {
    vfs: &'a dyn Vfs,
    dir: NodeId,
    after: Option<String>,
    batch: std::vec::IntoIter<DirEntry>,
    pending: Option<DirEntry>,
    done: bool,
}

impl<'a> EntryCursor<'a> {
    fn new(vfs: &'a dyn Vfs, dir: NodeId) -> Self {
        Self {
            vfs,
            dir,
            after: None,
            batch: Vec::new().into_iter(),
            pending: None,
            done: false,
        }
    }

    fn peek(&mut self) -> Result<bool, VfsError> {
        if self.pending.is_some() {
            return Ok(true);
        }
        loop {
            if let Some(e) = self.batch.next() {
                self.pending = Some(e);
                return Ok(true);
            }
            if self.done {
                return Ok(false);
            }
            let chunk = self
                .vfs
                .readdir(self.dir, self.after.as_deref(), READDIR_CHUNK)?;
            let Some(last) = chunk.last() else {
                self.done = true;
                return Ok(false);
            };
            if self.after.as_deref() == Some(last.name.as_str()) {
                // Defend against a non-advancing Vfs cursor (contract violation).
                return Err(VfsError::Io);
            }
            self.after = Some(last.name.clone());
            self.batch = chunk.into_iter();
        }
    }

    fn peek_entry(&mut self) -> Result<Option<&DirEntry>, VfsError> {
        if !self.peek()? {
            return Ok(None);
        }
        Ok(self.pending.as_ref())
    }

    fn next(&mut self) -> Result<Option<DirEntry>, VfsError> {
        if !self.peek()? {
            return Ok(None);
        }
        Ok(self.pending.take())
    }
}

/// Builds the second `resarray` entry for an uncached retransmission per
/// RFC 5661 §2.10.6.1.3, returning `((resop, item_status, body), overall_status)`.
///
/// Failure bodies are `void` for all unions (`default: void`), except
/// `SETATTR4res` which is a struct with `attrsset` (emitted as empty bitmap4).
/// Illegal or v4.0-only second ops never get `NFS4ERR_RETRY_UNCACHED_REP`
/// (RFC §2.10.6.1.3 explicit prohibition), and a second `SEQUENCE` gets
/// `NFS4ERR_SEQUENCE_POS` (explicitly allowed by RFC).
fn uncached_retry_second_entry(opnum: u32) -> ((u32, u32, Vec<u8>), u32) {
    if !(OP_ACCESS..=super::OP_RECLAIM_COMPLETE).contains(&opnum) {
        return (
            (OP_ILLEGAL, super::NFS4ERR_OP_ILLEGAL, Vec::new()),
            super::NFS4ERR_OP_ILLEGAL,
        );
    }
    if matches!(
        opnum,
        OP_SETCLIENTID
            | OP_SETCLIENTID_CONFIRM
            | OP_RENEW
            | OP_OPEN_CONFIRM
            | super::OP_RELEASE_LOCKOWNER
    ) {
        return ((opnum, NFS4ERR_NOTSUPP, Vec::new()), NFS4ERR_NOTSUPP);
    }
    if opnum == OP_SEQUENCE {
        return (
            (OP_SEQUENCE, NFS4ERR_SEQUENCE_POS, Vec::new()),
            NFS4ERR_SEQUENCE_POS,
        );
    }
    let body = if opnum == OP_SETATTR {
        0u32.to_be_bytes().to_vec() // SETATTR4res.attrsset = empty bitmap4
    } else {
        Vec::new()
    };
    (
        (opnum, NFS4ERR_RETRY_UNCACHED_REP, body),
        NFS4ERR_RETRY_UNCACHED_REP,
    )
}

fn encode_compound_res(status: u32, tag: &[u8], results: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u32(status);
    enc.bytes(tag);
    enc.array_len(results.len());
    for (resop, st, body) in results {
        enc.u32(*resop);
        enc.u32(*st);
        enc.raw(body);
    }
    enc.into_bytes()
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn compound_header_is_well_formed() {
        let bytes = encode_compound_res(0, b"ab", &[]);
        assert_eq!(
            bytes,
            vec![0, 0, 0, 0, 0, 0, 0, 2, b'a', b'b', 0, 0, 0, 0, 0, 0]
        );
    }

    fn cached_for_test(charge: usize) -> Arc<CachedListing> {
        Arc::new(CachedListing {
            entries: Vec::new(),
            charge,
        })
    }

    #[test]
    fn readdir_cache_enforces_byte_and_entry_count_budgets_and_lru() {
        let mut cache = ReaddirCache::with_limits(1_000, 2);
        let k1 = (1, [1u8; 8]);
        let k2 = (2, [2u8; 8]);
        let k3 = (3, [3u8; 8]);
        let k4 = (4, [4u8; 8]);

        cache.insert(k1, cached_for_test(400));
        cache.insert(k2, cached_for_test(400));
        assert!(cache.get(&k1).is_some()); // k2 is now least recently used.
        cache.insert(k3, cached_for_test(400));
        assert_eq!(cache.listings.len(), 2);
        assert_eq!(cache.bytes, 800);
        assert!(cache.listings.contains_key(&k1));
        assert!(!cache.listings.contains_key(&k2));
        assert!(cache.listings.contains_key(&k3));

        // Adding 700 bytes must free two 400-byte entries to fit 1 000 bytes.
        cache.insert(k4, cached_for_test(700));
        assert_eq!(cache.listings.len(), 1);
        assert_eq!(cache.bytes, 700);
        assert!(cache.listings.contains_key(&k4));

        // An entry larger than the byte budget is served but never retained.
        cache.insert((5, [5u8; 8]), cached_for_test(1_500));
        assert_eq!(cache.listings.len(), 1);
        assert_eq!(cache.bytes, 700);

        // Re-inserting the same key returns the cached Arc without double charging.
        let again = cache.insert(k4, cached_for_test(900));
        assert_eq!(again.charge, 700);
        assert_eq!(cache.bytes, 700);
        let recomputed: usize = cache
            .listings
            .values()
            .map(|entry| entry.listing.charge)
            .sum();
        assert_eq!(recomputed, cache.bytes);
    }

    fn decode_page_body(body: &[u8]) -> (Vec<(u64, String)>, bool) {
        let mut dec = Decoder::new(body);
        dec.fixed(8).unwrap();
        let mut entries = Vec::new();
        while dec.u32().unwrap() == 1 {
            let cookie = dec.u64().unwrap();
            let name = dec.string().unwrap().to_owned();
            let words = dec.u32().unwrap();
            for _ in 0..words {
                dec.u32().unwrap();
            }
            dec.bytes().unwrap();
            entries.push((cookie, name));
        }
        let eof = dec.bool().unwrap();
        assert!(dec.is_empty());
        (entries, eof)
    }

    #[test]
    fn oversized_uncached_listing_streams_all_pages_without_cookie_cap() {
        let mut vfs = gitmnt_core::testing::MemVfs::new();
        for i in 0..250 {
            vfs.file(gitmnt_core::ROOT, &format!("f{i:04}"), b"x");
        }
        let server = NfsServer::with_epoch(Arc::new(vfs), 42);
        let verf = server.cookieverf();
        let mut cookie = 0u64;
        let mut seen = Vec::new();
        loop {
            let args = ReaddirArgs {
                cookie,
                cookieverf: verf,
                dircount: 512,
                maxcount: 512,
                attr_request: Vec::new(),
            };
            // Force the non-cached streaming fallback with a tiny budget.
            let outcome = server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, 512);
            assert_eq!(outcome.status, NFS4_OK);
            let (page, eof) = decode_page_body(&outcome.body);
            assert!(!page.is_empty());
            for (c, name) in page {
                let expected_cookie = u64::try_from(seen.len()).unwrap() + 3;
                assert_eq!(c, expected_cookie);
                seen.push(name);
            }
            if eof {
                break;
            }
            cookie = u64::try_from(seen.len()).unwrap() + 2;
        }
        assert_eq!(seen.len(), 250);
        assert_eq!(seen.first().map(String::as_str), Some("f0000"));
        assert_eq!(seen.last().map(String::as_str), Some("f0249"));
        assert!(server.lock_readdir_cache().listings.is_empty());

        let tiny = ReaddirArgs {
            cookie: 0,
            cookieverf: verf,
            dircount: 512,
            maxcount: 10,
            attr_request: Vec::new(),
        };
        let outcome = server.readdir_page(gitmnt_core::ROOT, &tiny, 10, verf, 512);
        assert_eq!(outcome.status, NFS4ERR_TOOSMALL);
    }

    struct PagedVfs {
        inner: gitmnt_core::testing::MemVfs,
        page_size: usize,
        ignore_after: bool,
    }

    impl Vfs for PagedVfs {
        fn root(&self) -> NodeId {
            self.inner.root()
        }
        fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, VfsError> {
            self.inner.lookup(dir, name)
        }
        fn getattr(&self, node: NodeId) -> Result<gitmnt_core::Attr, VfsError> {
            self.inner.getattr(node)
        }
        fn readdir(
            &self,
            dir: NodeId,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Vec<DirEntry>, VfsError> {
            let after = if self.ignore_after { None } else { after };
            self.inner.readdir(dir, after, limit.min(self.page_size))
        }
        fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
            self.inner.read(node, offset, buf)
        }
        fn readlink(&self, node: NodeId) -> Result<String, VfsError> {
            self.inner.readlink(node)
        }
        fn statfs(&self) -> StatFs {
            self.inner.statfs()
        }
    }

    #[test]
    fn streaming_readdir_handles_short_pages_and_cookie_paging() {
        let mut inner = gitmnt_core::testing::MemVfs::new();
        for i in 0..150 {
            inner.file(gitmnt_core::ROOT, &format!("f{i:04}"), b"x");
        }
        let expected: Vec<String> = (0..150).map(|i| format!("f{i:04}")).collect();
        let server = NfsServer::with_epoch(
            Arc::new(PagedVfs {
                inner,
                page_size: 3,
                ignore_after: false,
            }),
            42,
        );
        let verf = server.cookieverf();

        // Streaming path (cache budget too small to hold the listing).
        let mut cookie = 0u64;
        let mut seen = Vec::new();
        loop {
            let args = ReaddirArgs {
                cookie,
                cookieverf: verf,
                dircount: 512,
                maxcount: 512,
                attr_request: Vec::new(),
            };
            let outcome = server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, 512);
            assert_eq!(outcome.status, NFS4_OK);
            let (page, eof) = decode_page_body(&outcome.body);
            assert!(!page.is_empty());
            for (c, name) in page {
                let expected_cookie = u64::try_from(seen.len()).unwrap() + 3;
                assert_eq!(c, expected_cookie);
                seen.push(name);
            }
            if eof {
                break;
            }
            assert!(seen.len() < expected.len());
            cookie = u64::try_from(seen.len()).unwrap() + 2;
        }
        assert_eq!(seen, expected);

        // Resuming from an arbitrary cookie returns the matching suffix.
        let mid_cookie = 52u64; // skips 50 entries -> index 50 at cookie 52.
        let args = ReaddirArgs {
            cookie: mid_cookie,
            cookieverf: verf,
            dircount: 512,
            maxcount: 512,
            attr_request: Vec::new(),
        };
        let outcome = server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, 512);
        assert_eq!(outcome.status, NFS4_OK);
        let (page, _eof) = decode_page_body(&outcome.body);
        assert_eq!(page[0].1, expected[50]);
        assert_eq!(page[0].0, mid_cookie + 1);

        // Cached path also loops until an empty chunk and pages identically.
        let mut cached_seen = Vec::new();
        let mut cookie = 0u64;
        loop {
            let args = ReaddirArgs {
                cookie,
                cookieverf: verf,
                dircount: 512,
                maxcount: 512,
                attr_request: Vec::new(),
            };
            let outcome =
                server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, READDIR_CACHE_MAX_BYTES);
            assert_eq!(outcome.status, NFS4_OK);
            let (page, eof) = decode_page_body(&outcome.body);
            assert!(!page.is_empty());
            for (c, name) in page {
                assert_eq!(c, u64::try_from(cached_seen.len()).unwrap() + 3);
                cached_seen.push(name);
            }
            if eof {
                break;
            }
            cookie = u64::try_from(cached_seen.len()).unwrap() + 2;
        }
        assert_eq!(cached_seen, expected);
    }

    #[test]
    fn streaming_readdir_rejects_non_advancing_cursor() {
        let mut inner = gitmnt_core::testing::MemVfs::new();
        for i in 0..10 {
            inner.file(gitmnt_core::ROOT, &format!("f{i:04}"), b"x");
        }
        let server = NfsServer::with_epoch(
            Arc::new(PagedVfs {
                inner,
                page_size: 3,
                ignore_after: true,
            }),
            42,
        );
        let verf = server.cookieverf();
        let args = ReaddirArgs {
            cookie: 0,
            cookieverf: verf,
            dircount: 512,
            maxcount: 512,
            attr_request: Vec::new(),
        };
        let expected_status = vfs_status(VfsError::Io);
        let streaming = server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, 512);
        assert_eq!(streaming.status, expected_status);
        let cached =
            server.readdir_page(gitmnt_core::ROOT, &args, 200, verf, READDIR_CACHE_MAX_BYTES);
        assert_eq!(cached.status, expected_status);
    }

    fn compound_putfh_root_then(server_epoch: u32, second_op: &[u8]) -> Vec<u8> {
        let mut enc = Encoder::new();
        enc.bytes(b""); // tag
        enc.u32(1); // minorversion = NFSv4.1
        enc.array_len(2);
        enc.u32(OP_PUTFH);
        enc.bytes(&fh::encode(server_epoch, gitmnt_core::ROOT));
        enc.raw(second_op);
        enc.into_bytes()
    }

    /// Runs a PUTFH(root)+op COMPOUND and returns the body bytes of the second
    /// op result (asserting NFS4_OK for the compound and both operations).
    fn run_compound_second_body(
        server: &NfsServer,
        expected_second_op: u32,
        second_op: &[u8],
    ) -> Vec<u8> {
        let args = compound_putfh_root_then(server.epoch, second_op);
        let reply = server.handle_compound(&args).unwrap();
        let mut dec = Decoder::new(&reply);
        assert_eq!(dec.u32().unwrap(), NFS4_OK, "COMPOUND status");
        assert!(dec.bytes().unwrap().is_empty(), "tag echoed");
        assert_eq!(dec.array_len(16).unwrap(), 2, "resarray length");
        assert_eq!(dec.u32().unwrap(), OP_PUTFH);
        assert_eq!(dec.u32().unwrap(), NFS4_OK);
        assert_eq!(dec.u32().unwrap(), expected_second_op);
        assert_eq!(dec.u32().unwrap(), NFS4_OK, "second op status");
        reply[dec.pos()..].to_vec()
    }

    fn mixed_supported_and_unsupported_bitmap() -> Vec<u32> {
        // Bit 1 (type), bit 4 (size), bit 33 (mode: word 1 bit 1) are supported;
        // bit 12 (ACL: word 0 bit 12) and bit 62 (word 1 bit 30) are unsupported.
        vec![
            (1 << 1) | (1 << 4) | (1 << 12),
            (1 << (33 - 32)) | (1 << (62 - 32)),
        ]
    }

    fn expected_subset_bitmap() -> Vec<u32> {
        vec![(1 << 1) | (1 << 4), 1 << (33 - 32)]
    }

    #[test]
    fn getattr_tolerates_unsupported_bits_and_returns_intersection_mask() {
        use gitmnt_core::Vfs;

        let vfs = gitmnt_core::testing::MemVfs::new();
        let root_attr = vfs.getattr(gitmnt_core::ROOT).unwrap();
        let server = NfsServer::with_epoch(Arc::new(vfs), 7);

        let mut op = Encoder::new();
        op.u32(OP_GETATTR);
        encode_bitmap(&mut op, &mixed_supported_and_unsupported_bitmap());

        let body = run_compound_second_body(&server, OP_GETATTR, op.as_bytes());
        let mut outer = Decoder::new(&body);
        assert_eq!(decode_bitmap(&mut outer).unwrap(), expected_subset_bitmap());
        let vals = outer.bytes().unwrap();
        assert!(outer.finish().is_ok());

        // Values follow in ascending order of the RETURNED mask bits only:
        // type(1): u32, size(4): u64, mode(33): u32 — no gaps from bits 12/62.
        let mut vdec = Decoder::new(vals);
        assert_eq!(vdec.u32().unwrap(), 2);
        assert_eq!(vdec.u64().unwrap(), root_attr.size);
        assert_eq!(vdec.u32().unwrap(), root_attr.mode & 0o7777);
        assert!(vdec.is_empty());
    }

    #[test]
    fn readdir_tolerates_unsupported_attr_request_bits() {
        let mut vfs = gitmnt_core::testing::MemVfs::new();
        vfs.file(gitmnt_core::ROOT, "hello", b"world");
        let server = NfsServer::with_epoch(Arc::new(vfs), 7);
        let verf = server.cookieverf();

        let mut op = Encoder::new();
        op.u32(OP_READDIR);
        op.u64(0); // cookie
        op.fixed(&verf);
        op.u32(4096); // dircount
        op.u32(65536); // maxcount
        encode_bitmap(&mut op, &mixed_supported_and_unsupported_bitmap());

        let body = run_compound_second_body(&server, OP_READDIR, op.as_bytes());
        let mut dec = Decoder::new(&body);
        assert_eq!(dec.fixed(8).unwrap(), &verf);
        let mut seen = 0usize;
        while dec.u32().unwrap() == 1 {
            dec.u64().unwrap(); // cookie
            dec.bytes().unwrap(); // name
            let mask = decode_bitmap(&mut dec).unwrap();
            assert_eq!(mask, expected_subset_bitmap());
            let vals = dec.bytes().unwrap();
            let mut vdec = Decoder::new(vals);
            assert_eq!(vdec.u32().unwrap(), 1); // NF4REG for file
            vdec.u64().unwrap(); // size
            vdec.u32().unwrap(); // mode
            assert!(vdec.is_empty());
            seen += 1;
        }
        assert!(dec.bool().unwrap(), "eof");
        assert!(dec.finish().is_ok());
        assert!(seen >= 1, "expected at least one directory entry");
    }

    struct VersionedDirVfs {
        inner: gitmnt_core::testing::MemVfs,
        version: std::sync::atomic::AtomicU64,
    }

    impl Vfs for VersionedDirVfs {
        fn root(&self) -> NodeId {
            self.inner.root()
        }
        fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, VfsError> {
            self.inner.lookup(dir, name)
        }
        fn getattr(&self, node: NodeId) -> Result<gitmnt_core::Attr, VfsError> {
            self.inner.getattr(node)
        }
        fn readdir(
            &self,
            dir: NodeId,
            after: Option<&str>,
            limit: usize,
        ) -> Result<Vec<DirEntry>, VfsError> {
            self.inner.readdir(dir, after, limit)
        }
        fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, VfsError> {
            self.inner.read(node, offset, buf)
        }
        fn readlink(&self, node: NodeId) -> Result<String, VfsError> {
            self.inner.readlink(node)
        }
        fn statfs(&self) -> StatFs {
            self.inner.statfs()
        }
        fn dir_version(&self, _dir: NodeId) -> Option<u64> {
            Some(self.version.load(std::sync::atomic::Ordering::Relaxed))
        }
    }

    fn readdir_req_body(cookie: u64, verf: &[u8; 8]) -> Vec<u8> {
        let mut op = Encoder::new();
        op.u32(OP_READDIR);
        op.u64(cookie);
        op.fixed(verf);
        op.u32(4096);
        op.u32(65_536);
        op.array_len(0);
        op.into_bytes()
    }

    fn run_readdir(server: &NfsServer, cookie: u64, verf: &[u8; 8]) -> (u32, [u8; 8]) {
        let args = compound_putfh_root_then(server.epoch, &readdir_req_body(cookie, verf));
        let reply = server.handle_compound(&args).unwrap();
        let mut dec = Decoder::new(&reply);
        let compound_status = dec.u32().unwrap();
        assert!(compound_status == NFS4_OK || compound_status == NFS4ERR_NOT_SAME);
        assert!(dec.bytes().unwrap().is_empty());
        assert_eq!(dec.array_len(16).unwrap(), 2);
        assert_eq!(dec.u32().unwrap(), OP_PUTFH);
        assert_eq!(dec.u32().unwrap(), NFS4_OK);
        assert_eq!(dec.u32().unwrap(), OP_READDIR);
        let status = dec.u32().unwrap();
        let mut returned = [0u8; 8];
        if status == NFS4_OK {
            returned.copy_from_slice(dec.fixed(8).unwrap());
        }
        (status, returned)
    }

    #[test]
    fn readdir_cookieverf_follows_dir_version_and_falls_back_to_epoch() {
        let mut inner = gitmnt_core::testing::MemVfs::new();
        for i in 0..10 {
            inner.file(gitmnt_core::ROOT, &format!("f{i}"), b"x");
        }
        let vfs = Arc::new(VersionedDirVfs {
            inner,
            version: std::sync::atomic::AtomicU64::new(0x1122_3344_5566_7788),
        });
        let server = NfsServer::with_epoch(vfs.clone(), 42);

        let (st, verf1) = run_readdir(&server, 0, &[0u8; 8]);
        assert_eq!(st, NFS4_OK);
        assert_eq!(verf1, 0x1122_3344_5566_7788u64.to_be_bytes());

        let (st, _) = run_readdir(&server, 3, &verf1);
        assert_eq!(st, NFS4_OK);

        vfs.version
            .store(0x9999_8888_7777_6666, std::sync::atomic::Ordering::Relaxed);
        let (st, _) = run_readdir(&server, 3, &verf1);
        assert_eq!(st, NFS4ERR_NOT_SAME);

        let (st, verf2) = run_readdir(&server, 0, &[0u8; 8]);
        assert_eq!(st, NFS4_OK);
        assert_eq!(verf2, 0x9999_8888_7777_6666u64.to_be_bytes());
        assert_ne!(verf1, verf2);

        let fallback = NfsServer::with_epoch(Arc::new(gitmnt_core::testing::MemVfs::new()), 42);
        assert_eq!(
            fallback.cookieverf_for(gitmnt_core::ROOT),
            fallback.cookieverf()
        );
    }
}
