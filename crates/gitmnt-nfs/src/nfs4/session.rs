//! Bounded in-memory client and session table (the only server-side state).
//!
//! Protected by a `Mutex` inside `NfsServer`; all methods take `&mut self`.
//!
//! Bounds and eviction policies (all deterministic):
//! * at most `MAX_CLIENTS` (1024) client records; when full, the oldest
//!   unconfirmed client (or oldest overall if none unconfirmed) is evicted
//!   along with all of its sessions;
//! * at most `MAX_SESSIONS` (1024) sessions globally and
//!   `MAX_SESSIONS_PER_CLIENT` (16) per client (oldest evicted first);
//! * per-slot reply cache is bounded per session by its negotiated
//!   `ca_maxresponsesize_cached` (at most `PER_REPLY_CACHE_CAP` = 256 KiB)
//!   AND globally by `MAX_TOTAL_CACHED_BYTES` = 32 MiB. Before inserting a
//!   reply, cached replies from oldest-touched other sessions (then oldest
//!   non-target slots of the target session) are evicted until the global
//!   budget has room, so `sum(cached reply bytes) <= MAX_TOTAL_CACHED_BYTES`
//!   is an invariant. `ca_maxresponsesize_cached` in `CREATE_SESSION4resok`
//!   advertises exactly this per-session cap.

use std::collections::HashMap;

use crate::rpc;
use crate::xdr::{Decoder, Encoder, Error as XdrError};

use super::{
    NFS4ERR_BAD_HIGH_SLOT, NFS4ERR_BADSESSION, NFS4ERR_BADSLOT, NFS4ERR_DELAY, NFS4ERR_NOENT,
    NFS4ERR_NOT_SAME, NFS4ERR_SEQ_MISORDERED, NFS4ERR_STALE_CLIENTID, NFS4ERR_TOOSMALL,
};

/// Number of sequence slots per session (slot ids `0..64`).
pub(crate) const NUM_SLOTS: u32 = 64;
const MAX_CLIENTS: usize = 1024;
const MAX_SESSIONS: usize = 1024;
const MAX_SESSIONS_PER_CLIENT: usize = 16;
/// Per-reply cache cap (`PER_REPLY_CACHE_CAP` = 256 KiB).
pub(crate) const PER_REPLY_CACHE_CAP: u32 = 256 * 1024;
/// Global reply cache hard budget: 32 MiB.
pub(crate) const MAX_TOTAL_CACHED_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHANNEL_IO: u32 = 1 << 20;
const MIN_CHANNEL_IO: u32 = 4096;
const MAX_SERVER_OPERATIONS: u32 = 32;
const CREATE_SESSION4_FLAG_PERSIST: u32 = 0x0000_0001;
/// `EXCHGID4_FLAG_UPD_CONFIRMED_REC_A`: update an already confirmed client record.
pub(crate) const EXCHGID4_FLAG_UPD_CONFIRMED_REC_A: u32 = 0x4000_0000;

/// Decoded `channel_attrs4` (all six `count4` fields plus raw `ca_rdma_ird`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChannelAttrs {
    pub(crate) headerpadsize: u32,
    pub(crate) max_request_size: u32,
    pub(crate) max_response_size: u32,
    pub(crate) max_response_cached: u32,
    pub(crate) max_operations: u32,
    pub(crate) max_requests: u32,
}

/// Computes server-negotiated channel attrs without ever increasing any
/// client-offered `count4` value (RFC 5661 §18.36.3).
pub(crate) fn negotiate_channel(attrs: &ChannelAttrs) -> ChannelAttrs {
    let resp = attrs.max_response_size.min(MAX_CHANNEL_IO);
    ChannelAttrs {
        headerpadsize: 0,
        max_request_size: attrs.max_request_size.min(MAX_CHANNEL_IO),
        max_response_size: resp,
        max_response_cached: resp.min(PER_REPLY_CACHE_CAP).min(attrs.max_response_cached),
        max_operations: attrs.max_operations.min(MAX_SERVER_OPERATIONS),
        max_requests: attrs.max_requests.min(NUM_SLOTS),
    }
}

/// Decodes `channel_attrs4`. Restores the cursor on failure.
pub(crate) fn decode_channel_attrs(dec: &mut Decoder<'_>) -> Result<ChannelAttrs, XdrError> {
    let checkpoint = dec.clone();
    let result = (|| {
        let headerpadsize = dec.u32()?;
        let max_request_size = dec.u32()?;
        let max_response_size = dec.u32()?;
        let max_response_cached = dec.u32()?;
        let max_operations = dec.u32()?;
        let max_requests = dec.u32()?;
        let ird_count = dec.array_len(1)?;
        for _ in 0..ird_count {
            let _ird = dec.u32()?;
        }
        Ok(ChannelAttrs {
            headerpadsize,
            max_request_size,
            max_response_size,
            max_response_cached,
            max_operations,
            max_requests,
        })
    })();
    if result.is_err() {
        *dec = checkpoint;
    }
    result
}

fn write_channel_attrs(enc: &mut Encoder, attrs: &ChannelAttrs) {
    enc.u32(attrs.headerpadsize);
    enc.u32(attrs.max_request_size);
    enc.u32(attrs.max_response_size);
    enc.u32(attrs.max_response_cached);
    enc.u32(attrs.max_operations);
    enc.u32(attrs.max_requests);
    enc.array_len(0); // ca_rdma_ird<1> (empty array, no RDMA)
}

struct Slot {
    last_seqid: u32,
    /// False only on the fresh slot's initial `last_seqid = 0` sentinel; becomes
    /// true after the first accepted SEQUENCE (including wraparound `u32::MAX -> 0`).
    initialized: bool,
    reply: Option<Vec<u8>>,
    last_cachethis: bool,
    in_flight: bool,
}

struct Session {
    clientid: u64,
    max_response_size: u32,
    max_response_cached: u32,
    max_operations: u32,
    slots: Vec<Slot>,
    order: u64,
    cache_touch: u64,
}

struct Client {
    owner: Vec<u8>,
    verifier: [u8; 8],
    sequence: u32,
    seqid_returned: u32,
    confirmed: bool,
    /// For an unconfirmed client-restart record, the confirmed client ID it
    /// will replace only once its first `CREATE_SESSION` succeeds.
    replaces: Option<u64>,
    sessions: Vec<[u8; 16]>,
    order: u64,
    cs_cache: Option<Vec<u8>>,
}

/// At most one confirmed and one pending-unconfirmed client record per owner
/// (RFC 5661 §18.35.4 scenario 5, client restart).
#[derive(Default)]
struct OwnerIndex {
    confirmed: Option<u64>,
    unconfirmed: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExchIdResult {
    pub(crate) clientid: u64,
    pub(crate) seqid: u32,
    pub(crate) confirmed: bool,
}

pub(crate) enum SeqStart {
    New,
    Replay(Vec<u8>),
    Uncached,
    Reject(u32),
}

pub(crate) struct SessionTable {
    next_clientid: u64,
    next_session_counter: u64,
    next_order: u64,
    clients: HashMap<u64, Client>,
    by_owner: HashMap<Vec<u8>, OwnerIndex>,
    sessions: HashMap<[u8; 16], Session>,
    cached_bytes: usize,
}

impl SessionTable {
    pub(crate) fn new() -> Self {
        Self {
            next_clientid: 1,
            next_session_counter: 1,
            next_order: 1,
            clients: HashMap::new(),
            by_owner: HashMap::new(),
            sessions: HashMap::new(),
            cached_bytes: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn sizes(&self) -> (usize, usize) {
        (self.clients.len(), self.sessions.len())
    }

    #[cfg(test)]
    pub(crate) fn total_cached_bytes(&self) -> usize {
        self.cached_bytes
    }

    #[cfg(test)]
    pub(crate) fn recomputed_cached_bytes(&self) -> usize {
        self.sessions
            .values()
            .flat_map(|s| s.slots.iter())
            .filter_map(|sl| sl.reply.as_ref())
            .map(Vec::len)
            .sum()
    }

    fn evict_client(&mut self, clientid: u64) {
        let Some(client) = self.clients.remove(&clientid) else {
            return;
        };
        for sid in &client.sessions {
            self.remove_session(sid);
        }
        let mut remove_index = false;
        if let Some(entry) = self.by_owner.get_mut(&client.owner) {
            if entry.confirmed == Some(clientid) {
                entry.confirmed = None;
            }
            if entry.unconfirmed == Some(clientid) {
                entry.unconfirmed = None;
            }
            remove_index = entry.confirmed.is_none() && entry.unconfirmed.is_none();
        }
        if remove_index {
            self.by_owner.remove(&client.owner);
        }
        for other in self.clients.values_mut() {
            if other.replaces == Some(clientid) {
                other.replaces = None;
            }
        }
    }

    fn remove_session(&mut self, sid: &[u8; 16]) -> bool {
        let Some(session) = self.sessions.remove(sid) else {
            return false;
        };
        let freed: usize = session
            .slots
            .iter()
            .filter_map(|sl| sl.reply.as_ref())
            .map(Vec::len)
            .sum();
        self.cached_bytes = self.cached_bytes.saturating_sub(freed);
        if let Some(client) = self.clients.get_mut(&session.clientid) {
            client.sessions.retain(|s| s != sid);
        }
        true
    }

    fn confirmed_for_owner(&self, owner: &[u8]) -> Option<u64> {
        self.by_owner
            .get(owner)
            .and_then(|entry| entry.confirmed)
            .filter(|cid| self.clients.get(cid).is_some_and(|c| c.confirmed))
    }

    fn new_unconfirmed_client(&mut self, owner: &[u8], verifier: [u8; 8]) -> ExchIdResult {
        while self.clients.len() >= MAX_CLIENTS {
            let victim = self
                .clients
                .iter()
                .min_by_key(|(_, c)| (u8::from(c.confirmed), c.order))
                .map(|(cid, _)| *cid);
            match victim {
                Some(cid) => self.evict_client(cid),
                None => break,
            }
        }

        // Compute `replaces` after capacity eviction so it never points to a
        // client retired while making room for the new record.
        let replaces = self.confirmed_for_owner(owner);
        let clientid = self.next_clientid;
        self.next_clientid += 1;
        let order = self.next_order;
        self.next_order += 1;
        self.by_owner.entry(owner.to_vec()).or_default().unconfirmed = Some(clientid);
        self.clients.insert(
            clientid,
            Client {
                owner: owner.to_vec(),
                verifier,
                sequence: 0,
                seqid_returned: 1,
                confirmed: false,
                replaces,
                sessions: Vec::new(),
                order,
                cs_cache: None,
            },
        );
        ExchIdResult {
            clientid,
            seqid: 1,
            confirmed: false,
        }
    }

    /// Handles `EXCHANGE_ID` client-record matching (`RFC 5661 §18.35.4`).
    ///
    /// The server does not distinguish RPC principals (`SP4_NONE` on loopback),
    /// so a verifier change on a confirmed record with the same principal is
    /// scenario 5 (client restart), not scenario 3 (client collision): the old
    /// confirmed record and its sessions survive until a successful
    /// `CREATE_SESSION` confirms the replacement. Scenario 4 also applies to
    /// repeated non-update `EXCHANGE_ID` calls before confirmation: an
    /// unconfirmed record is always replaced by a fresh client ID.
    pub(crate) fn exchange_id(
        &mut self,
        owner: &[u8],
        verifier: [u8; 8],
        flags: u32,
    ) -> Result<ExchIdResult, u32> {
        if flags & EXCHGID4_FLAG_UPD_CONFIRMED_REC_A != 0 {
            // Scenarios 6, 7 and 8: update targets only a confirmed record.
            let Some(cid) = self.confirmed_for_owner(owner) else {
                return Err(NFS4ERR_NOENT);
            };
            let client = self.clients.get(&cid).expect("indexed confirmed client");
            if client.verifier != verifier {
                return Err(NFS4ERR_NOT_SAME);
            }
            return Ok(ExchIdResult {
                clientid: cid,
                seqid: client.seqid_returned,
                confirmed: true,
            });
        }

        if let Some(unconfirmed_cid) = self.by_owner.get(owner).and_then(|entry| entry.unconfirmed)
        {
            // RFC 18.35.4 §4 and §5 (strategy for a later EXCHANGE_ID while an
            // unconfirmed record exists): drop the unconfirmed record and
            // reprocess against any confirmed record that remains.
            self.evict_client(unconfirmed_cid);
        }

        if let Some(cid) = self.confirmed_for_owner(owner) {
            let client = self.clients.get(&cid).expect("indexed confirmed client");
            if client.verifier == verifier {
                // Scenario 2: non-update on an existing confirmed record.
                return Ok(ExchIdResult {
                    clientid: cid,
                    seqid: client.seqid_returned,
                    confirmed: true,
                });
            }
            // Scenario 5: client restart — keep `cid` until the new client confirms.
        }

        // Scenario 1 (no confirmed record) or scenario 5 (client restart).
        Ok(self.new_unconfirmed_client(owner, verifier))
    }

    pub(crate) fn client_exists(&self, clientid: u64) -> bool {
        self.clients.contains_key(&clientid)
    }

    /// Validates `csa_sequence` per RFC 5661 §18.36.4 and channel minimums
    /// (`NFS4ERR_TOOSMALL` below 4096 bytes, never increasing client offers).
    pub(crate) fn create_session(
        &mut self,
        clientid: u64,
        sequence: u32,
        flags: u32,
        fore_attrs: &ChannelAttrs,
        back_attrs: &ChannelAttrs,
    ) -> Result<Vec<u8>, u32> {
        let Some(client) = self.clients.get(&clientid) else {
            return Err(NFS4ERR_STALE_CLIENTID);
        };
        if sequence == client.sequence
            && let Some(cached) = &client.cs_cache
        {
            return Ok(cached.clone());
        }
        if sequence != client.sequence.wrapping_add(1) {
            return Err(NFS4ERR_SEQ_MISORDERED);
        }
        if fore_attrs.max_request_size < MIN_CHANNEL_IO
            || fore_attrs.max_response_size < MIN_CHANNEL_IO
        {
            return Err(NFS4ERR_TOOSMALL);
        }

        while self
            .clients
            .get(&clientid)
            .is_some_and(|c| c.sessions.len() >= MAX_SESSIONS_PER_CLIENT)
        {
            let oldest = self
                .clients
                .get(&clientid)
                .and_then(|c| c.sessions.first().copied());
            match oldest {
                Some(sid) => {
                    self.remove_session(&sid);
                }
                None => break,
            }
        }
        while self.sessions.len() >= MAX_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.order)
                .map(|(sid, _)| *sid);
            match oldest {
                Some(sid) => {
                    self.remove_session(&sid);
                }
                None => break,
            }
        }

        let fore_neg = negotiate_channel(fore_attrs);
        let back_neg = negotiate_channel(back_attrs);
        let counter = self.next_session_counter;
        self.next_session_counter += 1;
        let mut sid = [0u8; 16];
        sid[0..8].copy_from_slice(&clientid.to_be_bytes());
        sid[8..16].copy_from_slice(&counter.to_be_bytes());
        let order = self.next_order;
        self.next_order += 1;
        let slots = (0..NUM_SLOTS)
            .map(|_| Slot {
                last_seqid: 0,
                initialized: false,
                reply: None,
                last_cachethis: false,
                in_flight: false,
            })
            .collect();
        let (owner, replaces) = {
            let client = self.clients.get(&clientid).expect("checked above");
            (client.owner.clone(), client.replaces)
        };
        let resp_size = fore_neg.max_response_size;
        let cached_cap = fore_neg.max_response_cached;
        self.sessions.insert(
            sid,
            Session {
                clientid,
                max_response_size: resp_size,
                max_response_cached: cached_cap,
                max_operations: fore_neg.max_operations,
                slots,
                order,
                cache_touch: order,
            },
        );
        if let Some(client) = self.clients.get_mut(&clientid) {
            client.sequence = sequence;
            client.confirmed = true;
            client.replaces = None;
            client.sessions.push(sid);
        }
        if let Some(entry) = self.by_owner.get_mut(&owner) {
            if entry.unconfirmed == Some(clientid) {
                entry.unconfirmed = None;
            }
            entry.confirmed = Some(clientid);
        }
        if let Some(old_cid) = replaces.filter(|&old| old != clientid) {
            // Atomically retire the previous confirmed record and its sessions
            // under the same table lock, now that the replacement confirmed.
            self.evict_client(old_cid);
        }

        let mut body = Encoder::new();
        body.fixed(&sid);
        body.u32(sequence);
        body.u32(flags & !CREATE_SESSION4_FLAG_PERSIST);
        write_channel_attrs(&mut body, &fore_neg);
        write_channel_attrs(&mut body, &back_neg);
        let body_bytes = body.into_bytes();
        if let Some(client) = self.clients.get_mut(&clientid) {
            client.cs_cache = Some(body_bytes.clone());
        }
        Ok(body_bytes)
    }

    pub(crate) fn session_exists(&self, id: &[u8; 16]) -> bool {
        self.sessions.contains_key(id)
    }

    pub(crate) fn session_clientid(&self, id: &[u8; 16]) -> Option<u64> {
        self.sessions.get(id).map(|s| s.clientid)
    }

    pub(crate) fn session_max_operations(&self, id: &[u8; 16]) -> Option<u32> {
        self.sessions.get(id).map(|s| s.max_operations)
    }

    /// Negotiated `(ca_maxresponsesize, ca_maxresponsesize_cached)` for the fore
    /// channel (both include the RPC reply header per RFC 5661 §18.36).
    pub(crate) fn session_response_limits(&self, id: &[u8; 16]) -> Option<(usize, usize)> {
        let session = self.sessions.get(id)?;
        Some((
            usize::try_from(session.max_response_size).unwrap_or(usize::MAX),
            usize::try_from(session.max_response_cached).unwrap_or(usize::MAX),
        ))
    }

    pub(crate) fn client_has_sessions(&self, clientid: u64) -> bool {
        self.sessions.values().any(|s| s.clientid == clientid)
    }

    pub(crate) fn begin_sequence(
        &mut self,
        id: &[u8; 16],
        seqid: u32,
        slot: u32,
        highest: u32,
    ) -> SeqStart {
        if !self.sessions.contains_key(id) {
            return SeqStart::Reject(NFS4ERR_BADSESSION);
        }
        // RFC 5661 §15.1.11.2: BADSLOT means the slot is outside the server's slot
        // table. `sa_highest_slotid` is only a hint about outstanding client slots
        // (macOS XNU legally sends sa_highest_slotid=0 while using slot 1), so it
        // must never make a valid slot fail with BADSLOT.
        if slot >= NUM_SLOTS {
            return SeqStart::Reject(NFS4ERR_BADSLOT);
        }
        if highest >= NUM_SLOTS {
            return SeqStart::Reject(NFS4ERR_BAD_HIGH_SLOT);
        }

        let mut removed_bytes = 0usize;
        let decision = {
            let session = self.sessions.get_mut(id).expect("checked above");
            let slot_entry = &mut session.slots[slot as usize];
            if seqid == slot_entry.last_seqid.wrapping_add(1) {
                slot_entry.last_seqid = seqid;
                slot_entry.initialized = true;
                slot_entry.in_flight = true;
                if let Some(old) = slot_entry.reply.take() {
                    removed_bytes = old.len();
                }
                SeqStart::New
            } else if seqid == slot_entry.last_seqid {
                if !slot_entry.initialized {
                    // Fresh slot sentinel: initial seqid 0 is SEQ_MISORDERED and
                    // leaves the slot state untouched (RFC 5661 §18.36.4).
                    SeqStart::Reject(NFS4ERR_SEQ_MISORDERED)
                } else if slot_entry.in_flight {
                    // RFC 2.10.6.2: retry while original still in progress -> NFS4ERR_DELAY.
                    SeqStart::Reject(NFS4ERR_DELAY)
                } else {
                    match &slot_entry.reply {
                        Some(cached) => SeqStart::Replay(cached.clone()),
                        None => SeqStart::Uncached,
                    }
                }
            } else {
                SeqStart::Reject(NFS4ERR_SEQ_MISORDERED)
            }
        };
        self.cached_bytes = self.cached_bytes.saturating_sub(removed_bytes);
        decision
    }

    fn clear_session_replies(&mut self, sid: &[u8; 16], keep_slot: Option<usize>) -> usize {
        let Some(session) = self.sessions.get_mut(sid) else {
            return 0;
        };
        let mut freed = 0usize;
        for (i, sl) in session.slots.iter_mut().enumerate() {
            if keep_slot == Some(i) {
                continue;
            }
            if let Some(old) = sl.reply.take() {
                freed += old.len();
            }
        }
        freed
    }

    /// Caches a COMPOUND reply for a slot within the session's negotiated
    /// `ca_maxresponsesize_cached` and global 32 MiB budget.
    ///
    /// Policy: when `sa_cachethis` is `true` and reply fits the per-session
    /// cap it MUST be cached (RFC 5661 §18.46.3). For `sa_cachethis == false`
    /// we also opportunistically cache when it fits (RFC permits MAY cache).
    /// Older cached replies are evicted first to uphold the global budget.
    pub(crate) fn cache_reply(
        &mut self,
        id: &[u8; 16],
        slot: u32,
        seqid: u32,
        cachethis: bool,
        reply: &[u8],
    ) {
        self.cache_reply_mode(id, slot, seqid, cachethis, reply, false);
    }

    /// Like [`Self::cache_reply`], with `force_cache` for compact mandatory-cached
    /// `REP_TOO_BIG_TO_CACHE` error replies whose size slightly exceeds `cap`.
    pub(crate) fn cache_reply_mode(
        &mut self,
        id: &[u8; 16],
        slot: u32,
        seqid: u32,
        cachethis: bool,
        reply: &[u8],
        force_cache: bool,
    ) {
        let cap = self
            .sessions
            .get(id)
            .and_then(|s| s.max_response_cached.try_into().ok())
            .unwrap_or(0);
        // `reply` stores the COMPOUND body (the current XID is attached in the
        // RPC header on replay); ca_maxresponsesize_cached includes that header.
        let full_rpc_len = reply.len().saturating_add(rpc::ACCEPTED_REPLY_HEADER_BYTES);
        let fits = (force_cache || full_rpc_len <= cap) && reply.len() <= MAX_TOTAL_CACHED_BYTES;

        // Always clear in_flight for the matching slot, even if reply is
        // too large to cache.
        let mut removed_bytes = 0usize;
        let mut do_cache = false;
        if let Some(session) = self.sessions.get_mut(id)
            && let Some(slot_entry) = session.slots.get_mut(slot as usize)
            && slot_entry.last_seqid == seqid
        {
            slot_entry.in_flight = false;
            slot_entry.last_cachethis = cachethis;
            if let Some(old) = slot_entry.reply.take() {
                removed_bytes = old.len();
            }
            do_cache = fits;
        }
        self.cached_bytes = self.cached_bytes.saturating_sub(removed_bytes);
        if !do_cache {
            return;
        }

        while self.cached_bytes + reply.len() > MAX_TOTAL_CACHED_BYTES {
            let slot_usize = slot as usize;
            let candidate = self
                .sessions
                .iter()
                .filter(|(sid, s)| {
                    let other = *sid != id;
                    s.slots
                        .iter()
                        .enumerate()
                        .any(|(i, sl)| sl.reply.is_some() && (other || i != slot_usize))
                })
                .min_by_key(|(_, s)| (s.cache_touch, s.order))
                .map(|(sid, _)| *sid);
            let Some(vsid) = candidate else {
                break;
            };
            let keep = if vsid == *id { Some(slot_usize) } else { None };
            let freed = self.clear_session_replies(&vsid, keep);
            self.cached_bytes = self.cached_bytes.saturating_sub(freed);
            if freed == 0 {
                break;
            }
        }

        let touch = self.next_order;
        self.next_order += 1;
        if let Some(session) = self.sessions.get_mut(id) {
            session.cache_touch = touch;
            if let Some(slot_entry) = session.slots.get_mut(slot as usize)
                && slot_entry.last_seqid == seqid
            {
                slot_entry.in_flight = false;
                slot_entry.reply = Some(reply.to_vec());
                self.cached_bytes += reply.len();
            }
        }
    }

    /// Clears the in-flight flag without caching a reply (early exit such as
    /// `CompoundGarbage`). A subsequent retry then sees `SeqStart::Uncached`.
    pub(crate) fn clear_in_flight(&mut self, id: &[u8; 16], slot: u32, seqid: u32) {
        if let Some(session) = self.sessions.get_mut(id)
            && let Some(slot_entry) = session.slots.get_mut(slot as usize)
            && slot_entry.last_seqid == seqid
        {
            slot_entry.in_flight = false;
        }
    }

    pub(crate) fn destroy_session(&mut self, id: &[u8; 16]) -> bool {
        self.remove_session(id)
    }

    pub(crate) fn destroy_clientid(&mut self, clientid: u64) {
        self.evict_client(clientid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chan() -> ChannelAttrs {
        ChannelAttrs {
            headerpadsize: 0,
            max_request_size: 1 << 20,
            max_response_size: 1 << 20,
            max_response_cached: 1 << 20,
            max_operations: 32,
            max_requests: 64,
        }
    }

    fn make_session(t: &mut SessionTable, tag: &[u8]) -> (u64, [u8; 16]) {
        let r = t.exchange_id(tag, [1; 8], 0).unwrap();
        let sid_bytes = t
            .create_session(r.clientid, 1, 0, &chan(), &chan())
            .unwrap();
        let mut sid = [0u8; 16];
        sid.copy_from_slice(&sid_bytes[..16]);
        (r.clientid, sid)
    }

    impl SessionTable {
        fn assert_index_invariants(&self) {
            assert!(self.clients.len() <= MAX_CLIENTS);
            for (owner, entry) in &self.by_owner {
                assert!(entry.confirmed.is_some() || entry.unconfirmed.is_some());
                if let Some(cid) = entry.confirmed {
                    let client = self.clients.get(&cid).expect("confirmed index target");
                    assert_eq!(&client.owner, owner);
                    assert!(client.confirmed);
                }
                if let Some(cid) = entry.unconfirmed {
                    let client = self.clients.get(&cid).expect("unconfirmed index target");
                    assert_eq!(&client.owner, owner);
                    assert!(!client.confirmed);
                }
            }
            for (cid, client) in &self.clients {
                let entry = self
                    .by_owner
                    .get(&client.owner)
                    .expect("client present in owner index");
                if client.confirmed {
                    assert_eq!(entry.confirmed, Some(*cid));
                    assert_eq!(client.replaces, None);
                } else {
                    assert_eq!(entry.unconfirmed, Some(*cid));
                    if let Some(old) = client.replaces {
                        let old_client = self.clients.get(&old).expect("replaces target alive");
                        assert!(old_client.confirmed);
                        assert_eq!(old_client.owner, client.owner);
                    }
                }
            }
        }
    }

    #[test]
    fn client_confirm_and_session_eviction_bounds() {
        let mut t = SessionTable::new();
        let r1 = t.exchange_id(b"owner-1", [1; 8], 0).unwrap();
        assert!(!r1.confirmed);
        // RFC 18.35.4 item 4: repeat non-update EXCHANGE_ID before confirmation
        // replaces the unconfirmed record with a fresh client ID.
        let r1b = t.exchange_id(b"owner-1", [1; 8], 0).unwrap();
        assert_ne!(r1b.clientid, r1.clientid);
        assert_eq!(
            t.create_session(r1.clientid, 1, 0, &chan(), &chan())
                .unwrap_err(),
            NFS4ERR_STALE_CLIENTID
        );
        assert_eq!(
            t.create_session(r1b.clientid, 5, 0, &chan(), &chan())
                .unwrap_err(),
            NFS4ERR_SEQ_MISORDERED
        );
        let sid_bytes = t
            .create_session(r1b.clientid, 1, 0, &chan(), &chan())
            .unwrap();
        let mut sid1 = [0u8; 16];
        sid1.copy_from_slice(&sid_bytes[..16]);
        assert!(t.exchange_id(b"owner-1", [1; 8], 0).unwrap().confirmed);
        assert_eq!(
            t.exchange_id(b"owner-1", [1; 8], 0).unwrap().clientid,
            r1b.clientid
        );

        // Restart with new verifier: old session survives until new client confirms.
        let r2 = t.exchange_id(b"owner-1", [2; 8], 0).unwrap();
        assert_ne!(r2.clientid, r1b.clientid);
        assert!(t.session_exists(&sid1));
        t.create_session(r2.clientid, 1, 0, &chan(), &chan())
            .unwrap();
        assert!(!t.session_exists(&sid1));
        t.assert_index_invariants();

        for seq in 2..=40 {
            t.create_session(r2.clientid, seq, 0, &chan(), &chan())
                .unwrap();
        }
        let (_, sessions) = t.sizes();
        assert_eq!(sessions, 16);
        for i in 0..2000u32 {
            let owner = format!("flood-{i}");
            let r = t
                .exchange_id(owner.as_bytes(), u64::from(i).to_be_bytes(), 0)
                .unwrap();
            t.create_session(r.clientid, 1, 0, &chan(), &chan()).ok();
            t.create_session(r.clientid, 2, 0, &chan(), &chan()).ok();
            t.create_session(r.clientid, 3, 0, &chan(), &chan()).ok();
            t.assert_index_invariants();
        }
        let (clients, sessions) = t.sizes();
        assert!(clients <= 1024);
        assert!(sessions <= 1024);
    }

    #[test]
    fn exchange_id_update_and_restart_matrix_keeps_indices_clean() {
        let mut t = SessionTable::new();
        // UPD on only-unconfirmed owner -> NOENT and leaves unconfirmed record intact.
        let u = t.exchange_id(b"only-u", [7; 8], 0).unwrap();
        assert_eq!(
            t.exchange_id(b"only-u", [7; 8], EXCHGID4_FLAG_UPD_CONFIRMED_REC_A),
            Err(NFS4ERR_NOENT)
        );
        assert!(t.create_session(u.clientid, 1, 0, &chan(), &chan()).is_ok());

        let (cid, sid) = make_session(&mut t, b"upd-client");
        // Wrong verifier + UPD -> NOT_SAME, old session untouched.
        assert_eq!(
            t.exchange_id(b"upd-client", [2; 8], EXCHGID4_FLAG_UPD_CONFIRMED_REC_A),
            Err(NFS4ERR_NOT_SAME)
        );
        assert!(t.session_exists(&sid));
        // Matching verifier + UPD -> confirmed record left intact.
        let same = t
            .exchange_id(b"upd-client", [1; 8], EXCHGID4_FLAG_UPD_CONFIRMED_REC_A)
            .unwrap();
        assert_eq!((same.clientid, same.confirmed), (cid, true));

        // Restart creates pending replacement; a later UPD matching old verifier
        // targets the confirmed record, and non-UPD drops the pending replacement.
        let pending = t.exchange_id(b"upd-client", [2; 8], 0).unwrap();
        assert_ne!(pending.clientid, cid);
        assert!(t.session_exists(&sid));
        let upd_old = t
            .exchange_id(b"upd-client", [1; 8], EXCHGID4_FLAG_UPD_CONFIRMED_REC_A)
            .unwrap();
        assert_eq!(upd_old.clientid, cid);
        assert!(t.clients.contains_key(&pending.clientid));
        let non_upd_old = t.exchange_id(b"upd-client", [1; 8], 0).unwrap();
        assert_eq!(non_upd_old.clientid, cid);
        assert!(!t.clients.contains_key(&pending.clientid));
        assert!(t.session_exists(&sid));
        t.assert_index_invariants();

        // Capacity pressure with pending restarts must not leave dangling indices.
        for i in 0..1500u32 {
            let owner = format!("restart-flood-{}", i % 600);
            let r = t
                .exchange_id(owner.as_bytes(), u64::from(i).to_be_bytes(), 0)
                .unwrap();
            if i % 2 == 0 {
                t.create_session(r.clientid, 1, 0, &chan(), &chan()).ok();
            }
        }
        t.assert_index_invariants();
    }

    #[test]
    fn item1_advancing_seqid_drops_old_reply_before_caching() {
        let mut t = SessionTable::new();
        let (_, sid) = make_session(&mut t, b"s");
        assert!(matches!(t.begin_sequence(&sid, 1, 0, 63), SeqStart::New));
        t.cache_reply(&sid, 0, 1, true, b"reply-one");
        assert!(matches!(
            t.begin_sequence(&sid, 1, 0, 63),
            SeqStart::Replay(_)
        ));

        // Advance to seqid 2, but do NOT cache its reply (in-flight or GARBAGE_ARGS).
        assert!(matches!(t.begin_sequence(&sid, 2, 0, 63), SeqStart::New));
        // Immediate in-flight retry for seqid 2 -> NFS4ERR_DELAY (RFC 2.10.6.2), never old reply.
        assert!(matches!(
            t.begin_sequence(&sid, 2, 0, 63),
            SeqStart::Reject(c) if c == NFS4ERR_DELAY
        ));
        // Completed but uncached (clear_in_flight) -> SeqStart::Uncached.
        t.clear_in_flight(&sid, 0, 2);
        assert!(matches!(
            t.begin_sequence(&sid, 2, 0, 63),
            SeqStart::Uncached
        ));
        // Later caching seqid 2 makes replay return seqid 2's own reply.
        t.cache_reply(&sid, 0, 2, true, b"reply-two");
        match t.begin_sequence(&sid, 2, 0, 63) {
            SeqStart::Replay(r) => assert_eq!(r, b"reply-two"),
            _ => panic!("expected cached seqid 2 reply"),
        }
    }

    #[test]
    fn item3_global_cache_budget_and_cached_cap_consistency() {
        let mut t = SessionTable::new();
        // Session where client offers ca_maxresponsesize_cached = 300 KiB -> capped to 256 KiB.
        let r = t.exchange_id(b"cap-owner", [9; 8], 0).unwrap();
        let mut small = chan();
        small.max_response_cached = 300 * 1024;
        small.max_response_size = 1 << 20;
        t.create_session(r.clientid, 1, 0, &small, &chan()).unwrap();
        let mut sid1 = [0u8; 16];
        sid1[0..8].copy_from_slice(&r.clientid.to_be_bytes());
        sid1[8..16].copy_from_slice(&1u64.to_be_bytes());
        assert!(matches!(t.begin_sequence(&sid1, 1, 0, 63), SeqStart::New));
        // Reply <= 256 KiB cap MUST be cached with cachethis=true (250 KiB > old per-session test logic fine).
        let big_ok = vec![b'a'; 250 * 1024];
        t.cache_reply(&sid1, 0, 1, true, &big_ok);
        assert_eq!(t.total_cached_bytes(), 250 * 1024);
        match t.begin_sequence(&sid1, 1, 0, 63) {
            SeqStart::Replay(v) => assert_eq!(v, big_ok),
            _ => panic!("expected 250 KiB cached reply"),
        }
        // Reply larger than negotiated ca_maxresponsesize_cached (256 KiB) is not cached.
        assert!(matches!(t.begin_sequence(&sid1, 2, 0, 63), SeqStart::New));
        let too_big_for_cache = vec![b'b'; 256 * 1024 + 1];
        t.cache_reply(&sid1, 0, 2, true, &too_big_for_cache);
        assert!(matches!(
            t.begin_sequence(&sid1, 2, 0, 63),
            SeqStart::Uncached
        ));

        // Global budget stress across many sessions and slots.
        let mut sids = Vec::new();
        for c in 0..8u32 {
            let (_cid, sid) = make_session(&mut t, format!("budget-owner-{c}").as_bytes());
            sids.push(sid);
        }
        let payload = vec![b'z'; 200 * 1024]; // 200 KiB per cached reply
        for i in 0..500usize {
            let sid = &sids[i % sids.len()];
            let slot = (i / sids.len()) % 64;
            let slot_id = slot as u32;
            // Advance sequence to next seqid in this slot (track monotonically by passing seqid computed from round).
            let round = i / (sids.len() * 64);
            let seqid = u32::try_from(round + 1).unwrap();
            let _ = t.begin_sequence(sid, seqid, slot_id, 63);
            t.cache_reply(sid, slot_id, seqid, true, &payload);
            assert!(t.total_cached_bytes() <= MAX_TOTAL_CACHED_BYTES);
            assert_eq!(t.total_cached_bytes(), t.recomputed_cached_bytes());
        }
        assert!(t.total_cached_bytes() <= MAX_TOTAL_CACHED_BYTES);
        assert!(t.total_cached_bytes() > 20 * 1024 * 1024);
        // Session eviction frees its cached bytes from global accounting.
        for sid in &sids {
            t.destroy_session(sid);
        }
        assert_eq!(t.total_cached_bytes(), 0);
        assert_eq!(t.recomputed_cached_bytes(), 0);
    }

    #[test]
    fn item6_and_item9_channel_min_and_slot_errors() {
        let mut t = SessionTable::new();
        let r = t.exchange_id(b"h-owner", [5; 8], 0).unwrap();
        // Too-small channel -> TOOSMALL.
        let mut tiny = chan();
        tiny.max_request_size = 1024;
        assert_eq!(
            t.create_session(r.clientid, 1, 0, &tiny, &chan()),
            Err(NFS4ERR_TOOSMALL)
        );
        // Never increase smaller-than-cap offers (e.g. 8192 stays 8192).
        let mut modest = chan();
        modest.max_response_size = 8192;
        modest.max_request_size = 8192;
        let body = t
            .create_session(r.clientid, 1, 0, &modest, &modest)
            .unwrap();
        let mut d2 = Decoder::new(&body[24..]);
        // headerpad(4) + req(4) + resp(4) + cached(4) + ops(4) + reqs(4) + ird count(4) = 28
        assert_eq!(d2.u32().unwrap(), 0);
        assert_eq!(d2.u32().unwrap(), 8192);
        assert_eq!(d2.u32().unwrap(), 8192);
        assert_eq!(d2.u32().unwrap(), 8192); // min(8192, 256 KiB)
        assert_eq!(d2.u32().unwrap(), 32); // min(32, 32)
        assert_eq!(d2.u32().unwrap(), 64);

        let mut sid = [0u8; 16];
        sid.copy_from_slice(&body[..16]);
        assert!(
            matches!(t.begin_sequence(&sid, 1, 0, 64), SeqStart::Reject(c) if c == NFS4ERR_BAD_HIGH_SLOT)
        );
        assert!(
            matches!(t.begin_sequence(&sid, 1, 64, 63), SeqStart::Reject(c) if c == NFS4ERR_BADSLOT)
        );
        assert!(matches!(t.begin_sequence(&sid, 1, 0, 63), SeqStart::New));
    }

    #[test]
    fn xnu_uses_slot_above_sa_highest_slotid_hint() {
        let mut t = SessionTable::new();
        let (_, sid) = make_session(&mut t, b"xnu-hint");
        // macOS XNU sends sa_sequenceid=1, sa_slotid=1, sa_highest_slotid=0.
        assert!(matches!(t.begin_sequence(&sid, 1, 1, 0), SeqStart::New));
    }

    #[test]
    fn fresh_slot_seqid_zero_is_misordered_without_touching_state() {
        let mut t = SessionTable::new();
        let (_, sid) = make_session(&mut t, b"fresh-seq-zero");

        assert!(matches!(
            t.begin_sequence(&sid, 0, 0, 63),
            SeqStart::Reject(c) if c == NFS4ERR_SEQ_MISORDERED
        ));
        let slot = &t.sessions[&sid].slots[0];
        assert_eq!(slot.last_seqid, 0);
        assert!(!slot.initialized);
        assert!(!slot.in_flight);
        assert!(slot.reply.is_none());

        assert!(matches!(t.begin_sequence(&sid, 1, 0, 63), SeqStart::New));
        assert!(t.sessions[&sid].slots[0].initialized);
    }

    #[test]
    fn sequence_wrap_to_zero_replays_and_advances_normally() {
        let mut t = SessionTable::new();
        let (_, sid) = make_session(&mut t, b"wrap-zero-replay");
        {
            let slot = &mut t.sessions.get_mut(&sid).unwrap().slots[0];
            slot.last_seqid = u32::MAX;
            slot.initialized = true;
        }

        assert!(matches!(t.begin_sequence(&sid, 0, 0, 63), SeqStart::New));
        assert_eq!(t.sessions[&sid].slots[0].last_seqid, 0);
        assert!(t.sessions[&sid].slots[0].initialized);
        // Retry while the wrapped request is still in flight -> DELAY.
        assert!(matches!(
            t.begin_sequence(&sid, 0, 0, 63),
            SeqStart::Reject(c) if c == NFS4ERR_DELAY
        ));

        t.cache_reply(&sid, 0, 0, true, b"wrapped-zero-reply");
        match t.begin_sequence(&sid, 0, 0, 63) {
            SeqStart::Replay(reply) => assert_eq!(reply, b"wrapped-zero-reply"),
            _ => panic!("expected cached replay for seqid 0 after wraparound"),
        }

        // Next new request after seqid 0 -> 1 -> New.
        assert!(matches!(t.begin_sequence(&sid, 1, 0, 63), SeqStart::New));
    }

    #[test]
    fn sequence_wrap_to_zero_uncached_returns_uncached_not_misordered() {
        let mut t = SessionTable::new();
        let (_, sid) = make_session(&mut t, b"wrap-zero-uncached");
        {
            let slot = &mut t.sessions.get_mut(&sid).unwrap().slots[0];
            slot.last_seqid = u32::MAX;
            slot.initialized = true;
        }

        assert!(matches!(t.begin_sequence(&sid, 0, 0, 63), SeqStart::New));
        t.clear_in_flight(&sid, 0, 0);
        assert!(matches!(
            t.begin_sequence(&sid, 0, 0, 63),
            SeqStart::Uncached
        ));
        assert_eq!(t.sessions[&sid].slots[0].last_seqid, 0);
        assert!(t.sessions[&sid].slots[0].initialized);
    }
}
