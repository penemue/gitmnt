//! `READDIR`: cached directory listings, page building and the listing cursor.
//!
//! A page is served from a bounded cache of complete listings when the
//! directory fits in memory, and from the streaming [`EntryCursor`] otherwise.
//! Both paths feed the same [`ReaddirPage`] accumulator, so the `maxcount`,
//! `dircount` and `NFS4ERR_TOOSMALL` rules live in one place.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Arc, MutexGuard};

use gitmnt_core::{DirEntry, Error as VfsError, NodeId, StatFs, Vfs};

use crate::xdr::{self, Decoder, Encoder};

use super::attr::{vfs_status, write_fattr};
use super::dispatch::{CompoundCtx, NfsServer, OpOutcome, bad_xdr_for};
use super::fh;
use super::ops::{ReaddirArgs, decode_readdir_args};
use super::{
    NFS4ERR_BAD_COOKIE, NFS4ERR_NOFILEHANDLE, NFS4ERR_NOT_SAME, NFS4ERR_TOOSMALL, OP_READDIR,
};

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
/// Fixed `READDIR4resok` overhead: `cookieverf` 8 + null nextentry 4 + `eof` 4.
const READDIR_RESOK_OVERHEAD: usize = 16;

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
pub(super) struct ReaddirCache {
    max_bytes: usize,
    max_listings: usize,
    listings: HashMap<(NodeId, [u8; 8]), CachedListingEntry>,
    bytes: usize,
    tick: u64,
}

impl ReaddirCache {
    pub(super) fn new() -> Self {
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

/// Accumulates one `READDIR4resok` page under the `maxcount` and `dircount`
/// budgets shared by the cached and the streaming path.
///
/// The two paths differ only in the entry source (an immutable slice or an
/// [`EntryCursor`]) and in how `eof` is derived; both feed every encoded entry
/// through [`ReaddirPage::try_push`] and finish with
/// [`ReaddirPage::finish`].
struct ReaddirPage {
    max_resok: usize,
    dircount: usize,
    list: Encoder,
    /// Cookie and encoded name bytes of the entries admitted so far.
    dir_used: usize,
    included: usize,
    /// No entry at all fits `max_resok`, which is `NFS4ERR_TOOSMALL`.
    unfit_first: bool,
}

impl ReaddirPage {
    fn new(args: &ReaddirArgs, max_resok: usize) -> Self {
        Self {
            max_resok,
            dircount: usize::try_from(args.dircount).unwrap_or(usize::MAX),
            list: Encoder::new(),
            dir_used: 0,
            included: 0,
            unfit_first: false,
        }
    }

    /// Number of entries admitted into the page so far.
    fn included(&self) -> usize {
        self.included
    }

    /// Appends one encoded entry when it fits `max_resok` and `dircount`.
    ///
    /// Returns `false` when the page is full and the caller must stop feeding
    /// entries; the rejected entry stays unconsumed for the next page.
    fn try_push(&mut self, item_bytes: &[u8], entry_dir_cost: usize) -> bool {
        let candidate_resok_len = READDIR_RESOK_OVERHEAD + self.list.len() + item_bytes.len();
        if candidate_resok_len > self.max_resok {
            if self.included == 0 {
                self.unfit_first = true;
            }
            return false;
        }
        // `dircount` is a hint per RFC 18.23.3: applied after >=1 entry.
        if self.included > 0 && self.dir_used.saturating_add(entry_dir_cost) > self.dircount {
            return false;
        }
        self.list.raw(item_bytes);
        self.dir_used = self.dir_used.saturating_add(entry_dir_cost);
        self.included += 1;
        true
    }

    /// Encodes the `READDIR4resok` body, or `NFS4ERR_TOOSMALL` (void body) when
    /// not even one entry fits `maxcount`.
    fn finish(self, cookieverf: [u8; 8], eof: bool) -> OpOutcome {
        if self.unfit_first {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_TOOSMALL);
        }
        let mut enc = Encoder::new();
        enc.fixed(&cookieverf);
        enc.raw(self.list.as_bytes());
        enc.u32(0); // null nextentry / entries pointer
        enc.bool(eof);
        OpOutcome::ok_body(OP_READDIR, enc)
    }
}

impl NfsServer {
    pub(super) fn op_readdir(&self, dec: &mut Decoder<'_>, ctx: &CompoundCtx) -> OpOutcome {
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
        let vfs = self.vfs_for(ctx);
        // RFC 5661 §18.23.3: non-zero cookie must carry matching cookieverf.
        let expected_verf = self.cookieverf_for(vfs, node);
        if args.cookie != 0 && args.cookieverf != expected_verf {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_NOT_SAME);
        }

        // maxcount bounds READDIR4resok bytes (RFC 18.23.3); op_budget leaves
        // 8 bytes for a trailing error item, subtract outer 8 op/status bytes.
        let maxcount = usize::try_from(args.maxcount).unwrap_or(usize::MAX);
        let max_resok = maxcount.min(ctx.op_budget().saturating_sub(8));
        if max_resok < READDIR_RESOK_OVERHEAD {
            return OpOutcome::fail(OP_READDIR, NFS4ERR_TOOSMALL);
        }

        self.readdir_page_in(
            vfs,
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
    #[cfg(test)]
    fn readdir_page(
        &self,
        node: NodeId,
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
        max_listing_charge: usize,
    ) -> OpOutcome {
        self.readdir_page_in(
            self.vfs.as_ref(),
            node,
            args,
            max_resok,
            expected_verf,
            max_listing_charge,
        )
    }

    fn readdir_page_in(
        &self,
        vfs: &dyn Vfs,
        node: NodeId,
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
        max_listing_charge: usize,
    ) -> OpOutcome {
        match self.cached_listing(vfs, node, expected_verf, max_listing_charge) {
            Ok(Some(listing)) => {
                self.readdir_from_slice(vfs, &listing.entries, args, max_resok, expected_verf)
            }
            Ok(None) => self.readdir_streaming(vfs, node, args, max_resok, expected_verf),
            Err(e) => OpOutcome::fail(OP_READDIR, vfs_status(e)),
        }
    }

    fn lock_readdir_cache(&self) -> MutexGuard<'_, ReaddirCache> {
        self.readdir_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Returns the cached listing for `(dir, cookieverf)`, loading it in bounded
    /// `Vfs::readdir` chunks at most once per cache lifetime. Returns `Ok(None)`
    /// without caching when the listing would exceed `max_listing_charge`.
    /// Never holds the cache lock across a `Vfs::readdir` call.
    fn cached_listing(
        &self,
        vfs: &dyn Vfs,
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
            let chunk = vfs.readdir(dir, after.as_deref(), READDIR_CHUNK)?;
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
        vfs: &dyn Vfs,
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
        let st = vfs.statfs();
        let mut page = ReaddirPage::new(args, max_resok);

        for (offset, entry) in entries[start..].iter().enumerate() {
            let idx = u64::try_from(start + offset).unwrap_or(u64::MAX - 3);
            let (item_bytes, entry_dir_cost) =
                self.readdir_item(idx, entry, &args.attr_request, &st);
            if !page.try_push(&item_bytes, entry_dir_cost) {
                break;
            }
        }

        let eof = start.saturating_add(page.included()) >= entries.len();
        page.finish(expected_verf, eof)
    }

    /// Memory-bounded fallback for listings larger than the cache byte budget.
    /// Uses the same monotonic `index + 3` cookies without an index scan limit.
    fn readdir_streaming(
        &self,
        vfs: &dyn Vfs,
        node: NodeId,
        args: &ReaddirArgs,
        max_resok: usize,
        expected_verf: [u8; 8],
    ) -> OpOutcome {
        let mut cursor = EntryCursor::new(vfs, node);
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

        let st = vfs.statfs();
        let mut page = ReaddirPage::new(args, max_resok);
        loop {
            // Peek without consuming so a budget-rejected entry stays in
            // the cursor (keeping `eof` accurate for the next page).
            let (item_bytes, entry_dir_cost) = {
                let entry = match cursor.peek_entry() {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
                };
                let idx = skipped + page.included() as u64;
                self.readdir_item(idx, entry, &args.attr_request, &st)
            };
            if !page.try_push(&item_bytes, entry_dir_cost) {
                break;
            }
            // `peek_entry` just returned a pending entry, so the cursor yields it.
            match cursor.next() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
            }
        }

        let eof = match cursor.peek() {
            Ok(has_more) => !has_more,
            Err(e) => return OpOutcome::fail(OP_READDIR, vfs_status(e)),
        };
        page.finish(expected_verf, eof)
    }
}

fn empty_readdir_ok(cookieverf: [u8; 8]) -> OpOutcome {
    let mut enc = Encoder::new();
    enc.fixed(&cookieverf);
    enc.u32(0); // empty list null pointer
    enc.bool(true); // eof = true
    OpOutcome::ok_body(OP_READDIR, enc)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nfs4::NFS4_OK;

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
}
