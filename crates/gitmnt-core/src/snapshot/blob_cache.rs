use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use gitmnt_git::{Blob, ObjectId};

use super::{BLOB_CACHE_BYTES, BLOB_CACHE_ENTRIES, BLOB_ENTRY_OVERHEAD};

/// Loaded blobs, bounded in content bytes and in entry count.
pub(super) struct BlobCache {
    blobs: HashMap<ObjectId, CachedBlob>,
    /// Least recently used first; may hold stale entries.
    order: VecDeque<(u64, ObjectId)>,
    stamp: u64,
    bytes: usize,
}

/// One cached blob and what it costs.
struct CachedBlob {
    blob: Arc<Blob>,
    stamp: u64,
    charge: usize,
}

impl BlobCache {
    /// An empty cache.
    pub(super) fn new() -> Self {
        Self {
            blobs: HashMap::new(),
            order: VecDeque::new(),
            stamp: 0,
            bytes: 0,
        }
    }

    /// The cached blob of `oid`, marked as the most recently used one.
    pub(super) fn get(&mut self, oid: ObjectId) -> Option<Arc<Blob>> {
        let stamp = self.next_stamp();
        let entry = self.blobs.get_mut(&oid)?;
        entry.stamp = stamp;
        let blob = Arc::clone(&entry.blob);
        self.order.push_back((stamp, oid));
        self.compact();
        Some(blob)
    }

    /// Remembers `blob` as the content of `oid` and returns the blob that is in
    /// the cache afterwards.
    pub(super) fn put(&mut self, oid: ObjectId, blob: Arc<Blob>) -> Arc<Blob> {
        if let Some(existing) = self.get(oid) {
            return existing;
        }
        let payload = usize::try_from(blob.len()).unwrap_or(usize::MAX);
        let charge = payload.saturating_add(BLOB_ENTRY_OVERHEAD);
        if charge > BLOB_CACHE_BYTES {
            return blob;
        }
        while self.bytes.saturating_add(charge) > BLOB_CACHE_BYTES
            || self.blobs.len() >= BLOB_CACHE_ENTRIES
        {
            if !self.evict_one() {
                break;
            }
        }
        if self.bytes.saturating_add(charge) > BLOB_CACHE_BYTES {
            return blob;
        }
        let stamp = self.next_stamp();
        self.order.push_back((stamp, oid));
        self.bytes = self.bytes.saturating_add(charge);
        self.blobs.insert(
            oid,
            CachedBlob {
                blob: Arc::clone(&blob),
                stamp,
                charge,
            },
        );
        blob
    }

    /// The next value of the access counter.
    fn next_stamp(&mut self) -> u64 {
        self.stamp = self.stamp.wrapping_add(1);
        self.stamp
    }

    /// Drops the least recently used blob that is still live, if any.
    fn evict_one(&mut self) -> bool {
        while let Some((stamp, oid)) = self.order.pop_front() {
            let live = self
                .blobs
                .get(&oid)
                .is_some_and(|entry| entry.stamp == stamp);
            if !live {
                continue;
            }
            if let Some(entry) = self.blobs.remove(&oid) {
                self.bytes = self.bytes.saturating_sub(entry.charge);
            }
            return true;
        }
        false
    }

    /// Rebuilds the order queue once it carries too many stale entries.
    fn compact(&mut self) {
        if self.order.len() <= self.blobs.len().saturating_mul(4).saturating_add(1024) {
            return;
        }
        let mut live: Vec<(u64, ObjectId)> = self
            .blobs
            .iter()
            .map(|(oid, entry)| (entry.stamp, *oid))
            .collect();
        live.sort_unstable_by_key(|(stamp, _)| *stamp);
        self.order = live.into();
    }
}
