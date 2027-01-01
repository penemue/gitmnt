use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::{ArcSwap, ArcSwapOption};

use crate::{NodeId, ROOT};

use super::SLAB_SEGMENT_SIZE;
use super::model::Node;

/// One overlay generation of nodes: changes in `delta` override `prev`.
pub(super) struct Generation {
    pub(super) prev: Option<Arc<Generation>>,
    pub(super) delta: HashMap<NodeId, Arc<Node>>,
}

impl Generation {
    /// Looks up `id` in `delta` first, then in the parent chain; never locks.
    pub(super) fn get(&self, id: NodeId) -> Option<Arc<Node>> {
        let mut generation = self;
        loop {
            if let Some(node) = generation.delta.get(&id) {
                return Some(Arc::clone(node));
            }
            let prev = generation.prev.as_ref()?;
            generation = prev.as_ref();
        }
    }

    /// Number of generations linked together, including `self`.
    #[cfg(test)]
    pub(super) fn chain_len(&self) -> usize {
        let mut len = 1;
        let mut generation = self;
        while let Some(prev) = &generation.prev {
            len += 1;
            generation = prev.as_ref();
        }
        len
    }
}

type SlabSegment = Arc<Vec<ArcSwapOption<Node>>>;

/// Lock-free cache of materialised thin template nodes, indexed by `NodeId`.
///
/// Readers load the segment vector pointer atomically and load an
/// `ArcSwapOption` slot: neither read path ever acquires a lock. Writers only
/// take `grow` to publish additional empty segments (a new vector of segment
/// pointers is stored in one atomic swap), never while reading git objects and
/// never in front of readers.
///
/// Ownership of live materialised nodes stays with their parent directory's
/// `OnceLock<TreeChildren>` (and thus with the generation keeping that parent
/// alive), not with the slab. `reap` clears slots whose node has no other strong
/// owner, freeing nodes — and the child nodes in their `OnceLock` — of
/// generations that are no longer referenced. Slot pointers themselves are a
/// compact fixed-size array indexed by monotonic `NodeId` (cleared slots cost a
/// null atomic pointer and are never reused for another node).
pub(super) struct NodeSlab {
    segments: ArcSwap<Vec<SlabSegment>>,
    grow: Mutex<()>,
    reap_cursor: AtomicUsize,
}

impl NodeSlab {
    pub(super) fn new() -> Self {
        Self {
            segments: ArcSwap::new(Arc::new(Vec::new())),
            grow: Mutex::new(()),
            reap_cursor: AtomicUsize::new(0),
        }
    }

    pub(super) fn get(&self, id: NodeId) -> Option<Arc<Node>> {
        if id == ROOT {
            return None;
        }
        let idx = id - 1;
        // Never truncate to a smaller usize on 32-bit targets: a huge unknown id
        // must miss rather than alias an existing slot.
        let seg_idx = usize::try_from(idx / SLAB_SEGMENT_SIZE).ok()?;
        let offset = usize::try_from(idx % SLAB_SEGMENT_SIZE).ok()?;
        let segments = self.segments.load();
        segments.get(seg_idx)?.get(offset)?.load_full()
    }

    pub(super) fn insert(&self, id: NodeId, node: Arc<Node>) {
        debug_assert!(id != ROOT, "ROOT lives in the generation table");
        let idx = id - 1;
        let seg_idx = (idx / SLAB_SEGMENT_SIZE) as usize;
        let offset = (idx % SLAB_SEGMENT_SIZE) as usize;

        let current = self.segments.load_full();
        if let Some(seg) = current.get(seg_idx) {
            seg[offset].store(Some(node));
            return;
        }

        let _guard = self.grow.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.segments.load_full();
        if seg_idx >= current.len() {
            let mut next: Vec<SlabSegment> = (*current).clone();
            while next.len() <= seg_idx {
                next.push(new_slab_segment());
            }
            self.segments.store(Arc::new(next));
        }
        let segments = self.segments.load_full();
        segments[seg_idx][offset].store(Some(node));
    }

    /// Clears up to `budget` slots (from the rolling cursor) that no other
    /// strong owner holds, returning how many slots were actually cleared.
    ///
    /// A borrowed `ArcSwap` `Guard` does not bump the strong count, so
    /// `strong_count == 1` means only this slot's `Arc` owns the node. Clearing
    /// with `swap(None)` (atomic exchange) counts each removal once even if two
    /// reapers race on the same slot; a concurrent reader that cloned the node
    /// from its guard keeps it alive through its own `Arc`. Because `NodeId`s
    /// are allocated in parent-before-child order, ascending slots drop
    /// parents before their children, cascading within one pass.
    pub(super) fn reap(&self, budget: usize) -> usize {
        let segments = self.segments.load_full();
        let seg_size = SLAB_SEGMENT_SIZE as usize;
        let total = segments.len().saturating_mul(seg_size);
        if total == 0 || budget == 0 {
            return 0;
        }
        let step = budget.min(total);
        let start = self.reap_cursor.load(Ordering::Relaxed) % total;
        let mut removed = 0usize;
        for offset in 0..step {
            let index = (start + offset) % total;
            let slot = &segments[index / seg_size][index % seg_size];
            let guard = slot.load();
            let unowned = (*guard)
                .as_ref()
                .is_some_and(|node| Arc::strong_count(node) == 1);
            drop(guard);
            if unowned && slot.swap(None).is_some() {
                removed += 1;
            }
        }
        self.reap_cursor
            .store((start + step) % total, Ordering::Relaxed);
        removed
    }
}

fn new_slab_segment() -> SlabSegment {
    let slots: Vec<ArcSwapOption<Node>> = (0..SLAB_SEGMENT_SIZE as usize)
        .map(|_| ArcSwapOption::new(None))
        .collect();
    Arc::new(slots)
}
