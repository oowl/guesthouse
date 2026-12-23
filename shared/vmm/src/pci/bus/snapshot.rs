// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wait-free / lock-free read-side snapshot cell with deterministic reclamation.
//!
//! Readers borrow the current snapshot without taking locks, allocating memory, or bouncing a
//! shared `Arc` reference count on the hot path. Writers swap in a new `Arc`-backed snapshot
//! and immediately reclaim the previous snapshot once no active reader holds a slot pointing to
//! it (or hand an owned `Arc` reference to each active reader so the last reader drops it as
//! soon as its guard exits).

use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Number of cache-line-isolated reader debt slots per [`SnapshotCell`].
/// Readers exceeding this concurrency transparently fall back to the slow path.
const NUM_READER_SLOTS: usize = 64;
/// Maximum fast-path publish-and-verify retries before falling back to `load_slow`.
const MAX_FAST_RETRIES: usize = 4;

static NEXT_THREAD_SLOT_HINT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_SLOT_HINT: usize = NEXT_THREAD_SLOT_HINT.fetch_add(1, Ordering::Relaxed);
}

/// 8-byte aligned wrapper guaranteeing every `Arc<Node<T>>` address has zeroed low 3 bits,
/// keeping raw addresses strictly disjoint from the `FREE` (0), `RESERVED` (1), and `PAID` (2)
/// slot sentinels.
#[repr(align(8))]
struct Node<T>(T);

#[inline]
fn slot_free<T>() -> *mut Node<T> {
    core::ptr::null_mut()
}

#[inline]
fn slot_reserved<T>() -> *mut Node<T> {
    core::ptr::without_provenance_mut(1)
}

#[inline]
fn slot_paid<T>() -> *mut Node<T> {
    core::ptr::without_provenance_mut(2)
}

/// Apple Silicon 128-byte cache-line-padded reader debt slot to avoid false sharing across vCPUs.
#[repr(align(128))]
struct ReaderSlot<T> {
    state: AtomicPtr<Node<T>>,
    paid_ptr: AtomicPtr<Node<T>>,
}

/// Lock-free-read, writer-serialized snapshot container with deterministic memory reclamation.
pub(crate) struct SnapshotCell<T> {
    current: AtomicPtr<Node<T>>,
    slots: Box<[ReaderSlot<T>]>,
    write_lock: Mutex<()>,
}

// SAFETY: `SnapshotCell<T>` shares immutable `&T` references across threads via `Arc<Node<T>>`
// and synchronizes replacement/reclamation using atomic debt slots and `write_lock`.
unsafe impl<T: Send + Sync> Send for SnapshotCell<T> {}
unsafe impl<T: Send + Sync> Sync for SnapshotCell<T> {}

enum GuardInner<'a, T> {
    Slot { cell: &'a SnapshotCell<T>, slot_idx: usize, ptr: *const Node<T> },
    Owned(Arc<Node<T>>, PhantomData<&'a SnapshotCell<T>>),
}

/// Borrowed reference guard to a snapshot loaded from [`SnapshotCell`].
pub(crate) struct SnapshotGuard<'a, T> {
    inner: GuardInner<'a, T>,
}

impl<T> Deref for SnapshotGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        match &self.inner {
            GuardInner::Slot { ptr, .. } => {
                // SAFETY: While this guard is alive, either `slots[slot_idx].state == ptr` (so
                // any concurrent `store()` will increment `Arc`'s strong count before releasing
                // its own reference), or `store()` already transitioned the slot to `PAID` and
                // transferred an owned strong reference that stays alive until `Drop`.
                unsafe { &(**ptr).0 }
            }
            GuardInner::Owned(arc, _) => &arc.0,
        }
    }
}

impl<T> Drop for SnapshotGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if let GuardInner::Slot { cell, slot_idx, ptr } = self.inner {
            let slot = &cell.slots[slot_idx];
            if slot
                .state
                .compare_exchange(ptr.cast_mut(), slot_free(), Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                let paid = slot.paid_ptr.load(Ordering::Relaxed);
                slot.state.store(slot_free(), Ordering::Release);
                debug_assert!(!paid.is_null());
                // SAFETY: Only a writer paying our debt can change `slot.state` from `ptr` to
                // `PAID`, and it increments the `Arc` strong count and stores `paid_ptr` before
                // doing so.
                unsafe { drop(Arc::from_raw(paid.cast_const())) };
            }
        }
    }
}

impl<T> SnapshotCell<T> {
    /// Create a new [`SnapshotCell`] holding `initial`.
    pub(crate) fn new(initial: T) -> Self {
        let ptr = Arc::into_raw(Arc::new(Node(initial))).cast_mut();
        let slots = (0..NUM_READER_SLOTS)
            .map(|_| ReaderSlot {
                state: AtomicPtr::new(slot_free()),
                paid_ptr: AtomicPtr::new(core::ptr::null_mut()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { current: AtomicPtr::new(ptr), slots, write_lock: Mutex::new(()) }
    }

    /// Load the current snapshot lock-free without allocating on the fast path.
    #[inline]
    pub(crate) fn load(&self) -> SnapshotGuard<'_, T> {
        let hint = THREAD_SLOT_HINT.try_with(|&h| h).unwrap_or(0);
        let len = self.slots.len();
        for offset in 0..len {
            let idx = (hint.wrapping_add(offset)) % len;
            let slot = &self.slots[idx];
            if slot
                .state
                .compare_exchange(slot_free(), slot_reserved(), Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                for _ in 0..MAX_FAST_RETRIES {
                    let p = self.current.load(Ordering::Acquire);
                    slot.state.store(p, Ordering::SeqCst);
                    let p2 = self.current.load(Ordering::SeqCst);
                    if p2 == p {
                        return SnapshotGuard {
                            inner: GuardInner::Slot { cell: self, slot_idx: idx, ptr: p2.cast_const() },
                        };
                    }
                    if slot
                        .state
                        .compare_exchange(p, slot_reserved(), Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        let paid = slot.paid_ptr.load(Ordering::Relaxed);
                        slot.state.store(slot_free(), Ordering::Release);
                        debug_assert!(!paid.is_null());
                        // SAFETY: The writer observed `slot.state == p`, incremented the `Arc`
                        // strong count, wrote `paid_ptr`, and transitioned `slot.state` to `PAID`.
                        let arc = unsafe { Arc::from_raw(paid.cast_const()) };
                        return SnapshotGuard { inner: GuardInner::Owned(arc, PhantomData) };
                    }
                }
                slot.state.store(slot_free(), Ordering::Release);
                return self.load_slow();
            }
        }
        self.load_slow()
    }

    #[cold]
    fn load_slow(&self) -> SnapshotGuard<'_, T> {
        let _w = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = self.current.load(Ordering::Acquire);
        // SAFETY: Holding `write_lock` prevents `current` from being replaced or dropped while we
        // clone an owned `Arc` reference from it.
        unsafe {
            Arc::increment_strong_count(ptr.cast_const());
            SnapshotGuard { inner: GuardInner::Owned(Arc::from_raw(ptr.cast_const()), PhantomData) }
        }
    }

    /// Replace the published snapshot with `value` and deterministically reclaim the previous
    /// snapshot (immediately if unreferenced, or as soon as the last active reader guard exits).
    pub(crate) fn store(&self, value: T) {
        let _w = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let new_ptr = Arc::into_raw(Arc::new(Node(value))).cast_mut();
        let old_ptr = self.current.swap(new_ptr, Ordering::SeqCst);
        if old_ptr.is_null() {
            return;
        }
        for slot in &self.slots {
            if slot.state.load(Ordering::SeqCst) == old_ptr {
                // Speculatively add a strong reference for the reader occupying this slot.
                // SAFETY: `old_ptr` is owned by this `store` call (strong_count >= 1).
                unsafe { Arc::increment_strong_count(old_ptr.cast_const()) };
                slot.paid_ptr.store(old_ptr, Ordering::Relaxed);
                if slot
                    .state
                    .compare_exchange(old_ptr, slot_paid(), Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    // Reader released the slot before we paid it; undo the speculative ref.
                    // SAFETY: Balances the increment above; our own reference keeps count >= 1.
                    unsafe { Arc::decrement_strong_count(old_ptr.cast_const()) };
                }
            }
        }
        // SAFETY: `old_ptr` came from `Arc::into_raw` and is no longer stored in `self.current`.
        unsafe { drop(Arc::from_raw(old_ptr.cast_const())) };
    }
}

impl<T> Drop for SnapshotCell<T> {
    fn drop(&mut self) {
        let cur = self.current.swap(core::ptr::null_mut(), Ordering::AcqRel);
        if !cur.is_null() {
            // SAFETY: `&mut self` guarantees no live `SnapshotGuard`s or concurrent calls exist.
            unsafe { drop(Arc::from_raw(cur.cast_const())) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    struct Tracked {
        val: u64,
        live: Arc<AtomicUsize>,
    }

    impl Tracked {
        fn new(val: u64, live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Ordering::Relaxed);
            Self { val, live: Arc::clone(live) }
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn immediate_and_deferred_reclamation_leaves_exactly_one_live_snapshot() {
        let live = Arc::new(AtomicUsize::new(0));
        let cell = SnapshotCell::new(Tracked::new(0, &live));
        assert_eq!(live.load(Ordering::Relaxed), 1);

        // Hold a guard across several replacements; only the guarded + latest snapshot remain live.
        let held = cell.load();
        assert_eq!(held.val, 0);
        for i in 1..=100u64 {
            cell.store(Tracked::new(i, &live));
            assert_eq!(live.load(Ordering::Relaxed), 2);
        }
        assert_eq!(held.val, 0);
        drop(held);
        assert_eq!(live.load(Ordering::Relaxed), 1);
        assert_eq!(cell.load().val, 100);

        drop(cell);
        assert_eq!(live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn slot_overflow_falls_back_cleanly_and_reclaims_all() {
        let live = Arc::new(AtomicUsize::new(0));
        let cell = SnapshotCell::new(Tracked::new(42, &live));

        // Hold more guards simultaneously than `NUM_READER_SLOTS` to exercise `load_slow`.
        let mut guards = Vec::with_capacity(NUM_READER_SLOTS + 16);
        for _ in 0..(NUM_READER_SLOTS + 16) {
            guards.push(cell.load());
        }
        cell.store(Tracked::new(99, &live));
        assert_eq!(live.load(Ordering::Relaxed), 2);
        for g in &guards {
            assert_eq!(g.val, 42);
        }
        drop(guards);
        assert_eq!(live.load(Ordering::Relaxed), 1);
        assert_eq!(cell.load().val, 99);
    }

    #[test]
    fn concurrent_readers_and_writers_never_leak_or_observe_corrupt_state() {
        let live = Arc::new(AtomicUsize::new(0));
        let cell = Arc::new(SnapshotCell::new(Tracked::new(0, &live)));
        let done = Arc::new(AtomicBool::new(false));
        let start = Arc::new(std::sync::Barrier::new(7));

        let mut readers = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&cell);
            let d = Arc::clone(&done);
            let s = Arc::clone(&start);
            readers.push(std::thread::spawn(move || {
                s.wait();
                let mut prev = 0u64;
                let mut reads = 0u64;
                while !d.load(Ordering::Relaxed) || reads < 1000 {
                    let g = c.load();
                    assert!(g.val >= prev || g.val <= 40_000);
                    prev = g.val;
                    reads += 1;
                }
            }));
        }

        let mut writers = Vec::new();
        for w in 0..2u64 {
            let c = Arc::clone(&cell);
            let l = Arc::clone(&live);
            let s = Arc::clone(&start);
            writers.push(std::thread::spawn(move || {
                s.wait();
                for i in 1..=10_000u64 {
                    c.store(Tracked::new(w * 20_000 + i, &l));
                }
            }));
        }

        start.wait();
        for h in writers {
            h.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        for h in readers {
            h.join().unwrap();
        }

        assert_eq!(live.load(Ordering::Relaxed), 1);
        drop(cell);
        assert_eq!(live.load(Ordering::Relaxed), 0);
    }

    struct DropAccounting {
        created: AtomicUsize,
        dropped: AtomicUsize,
        dropped_ids: Mutex<Vec<u64>>,
    }

    impl DropAccounting {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                created: AtomicUsize::new(0),
                dropped: AtomicUsize::new(0),
                dropped_ids: Mutex::new(Vec::new()),
            })
        }

        fn created(&self) -> usize {
            self.created.load(Ordering::SeqCst)
        }

        fn dropped(&self) -> usize {
            self.dropped.load(Ordering::SeqCst)
        }

        fn live(&self) -> usize {
            self.created().checked_sub(self.dropped()).expect("double drop detected")
        }

        fn dropped_ids(&self) -> Vec<u64> {
            self.dropped_ids.lock().unwrap().clone()
        }
    }

    struct DropTracker {
        id: u64,
        /// Heap-allocated checksum words verifying no use-after-free or ABA corruption.
        words: Box<[u64; 4]>,
        accounting: Arc<DropAccounting>,
        record_id: bool,
    }

    impl DropTracker {
        fn expected_words(id: u64) -> [u64; 4] {
            [id, !id, id.wrapping_mul(0x9e37_79b9_7f4a_7c15), id ^ 0xa5a5_5a5a_f0f0_0f0f]
        }

        fn new(id: u64, accounting: &Arc<DropAccounting>, record_id: bool) -> Self {
            accounting.created.fetch_add(1, Ordering::SeqCst);
            Self {
                id,
                words: Box::new(Self::expected_words(id)),
                accounting: Arc::clone(accounting),
                record_id,
            }
        }

        fn verify(&self) {
            assert_eq!(*self.words, Self::expected_words(self.id), "corrupt snapshot payload");
        }
    }

    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.verify();
            if self.record_id {
                self.accounting.dropped_ids.lock().unwrap().push(self.id);
            }
            self.accounting.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn count_slots_in_state<T>(cell: &SnapshotCell<T>, target: *mut Node<T>) -> usize {
        cell.slots.iter().filter(|s| s.state.load(Ordering::SeqCst) == target).count()
    }

    #[test]
    fn sentinel_pointers_are_strictly_disjoint_from_aligned_node_allocations() {
        assert!(core::mem::align_of::<Node<u8>>() >= 8);
        let free: *mut Node<u8> = slot_free();
        let reserved: *mut Node<u8> = slot_reserved();
        let paid: *mut Node<u8> = slot_paid();
        assert_ne!(free, reserved);
        assert_ne!(free, paid);
        assert_ne!(reserved, paid);

        let arc = Arc::new(Node(0u8));
        let raw = Arc::into_raw(arc).cast_mut();
        assert_eq!(raw.addr() & 0x7, 0);
        assert_ne!(raw, free);
        assert_ne!(raw, reserved);
        assert_ne!(raw, paid);
        // SAFETY: balances `Arc::into_raw` above.
        unsafe { drop(Arc::from_raw(raw.cast_const())) };
    }

    #[test]
    fn uncontended_store_drops_immediately_and_cell_drop_releases_final_once() {
        let acc = DropAccounting::new();
        let cell = SnapshotCell::new(DropTracker::new(0, &acc, true));
        assert_eq!((acc.created(), acc.dropped(), acc.live()), (1, 0, 1));
        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS);

        for id in 1..=32u64 {
            cell.store(DropTracker::new(id, &acc, true));
            assert_eq!(acc.created(), (id + 1) as usize);
            assert_eq!(acc.dropped(), id as usize);
            assert_eq!(acc.live(), 1);
            let g = cell.load();
            assert_eq!(g.id, id);
            g.verify();
            assert!(matches!(g.inner, GuardInner::Slot { .. }));
        }

        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS);
        assert_eq!(acc.dropped_ids(), (0..32u64).collect::<Vec<_>>());

        drop(cell);
        assert_eq!(acc.dropped(), 33);
        assert_eq!(acc.live(), 0);
        assert_eq!(acc.dropped_ids(), (0..=32u64).collect::<Vec<_>>());
    }

    #[test]
    fn reader_held_store_pays_debt_slot_and_defers_drop_until_guard_exits() {
        let acc = DropAccounting::new();
        let cell = SnapshotCell::new(DropTracker::new(0, &acc, true));

        let g0 = cell.load();
        let slot_idx = match g0.inner {
            GuardInner::Slot { slot_idx, ptr, .. } => {
                assert_eq!(cell.slots[slot_idx].state.load(Ordering::SeqCst), ptr.cast_mut());
                slot_idx
            }
            GuardInner::Owned(..) => panic!("expected fast-path slot guard"),
        };
        g0.verify();

        // Store 1: debt slot must transition to PAID; snapshot 0 stays live until g0 drops.
        cell.store(DropTracker::new(1, &acc, true));
        assert_eq!(cell.slots[slot_idx].state.load(Ordering::SeqCst), slot_paid());
        assert_eq!((acc.created(), acc.dropped(), acc.live()), (2, 0, 2));
        g0.verify();

        // Store 2: snapshot 1 has no readers so it drops immediately, while 0 stays alive.
        cell.store(DropTracker::new(2, &acc, true));
        assert_eq!((acc.created(), acc.dropped(), acc.live()), (3, 1, 2));
        assert_eq!(acc.dropped_ids(), vec![1]);
        g0.verify();

        // Dropping g0 frees its PAID slot and drops snapshot 0 immediately.
        drop(g0);
        assert_eq!(cell.slots[slot_idx].state.load(Ordering::SeqCst), slot_free());
        assert_eq!((acc.created(), acc.dropped(), acc.live()), (3, 2, 1));
        assert_eq!(acc.dropped_ids(), vec![1, 0]);

        // Cell drop releases final snapshot 2 exactly once.
        drop(cell);
        assert_eq!((acc.created(), acc.dropped(), acc.live()), (3, 3, 0));
        assert_eq!(acc.dropped_ids(), vec![1, 0, 2]);
    }

    #[test]
    fn multiple_simultaneous_readers_on_same_snapshot_drop_exactly_once_on_last_guard() {
        let acc = DropAccounting::new();
        let cell = SnapshotCell::new(DropTracker::new(10, &acc, true));

        let mut guards: Vec<Option<SnapshotGuard<'_, DropTracker>>> =
            (0..8).map(|_| Some(cell.load())).collect();
        for g in guards.iter().flatten() {
            assert!(matches!(g.inner, GuardInner::Slot { .. }));
            assert_eq!(g.id, 10);
            g.verify();
        }
        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS - 8);

        cell.store(DropTracker::new(20, &acc, true));
        assert_eq!(count_slots_in_state(&cell, slot_paid()), 8);
        assert_eq!(acc.dropped(), 0);

        // Drop 7 of the 8 guards in scrambled order; snapshot 10 must stay alive throughout.
        for idx in [3usize, 0, 6, 1, 7, 2, 5] {
            guards[idx] = None;
            assert_eq!(acc.dropped(), 0, "snapshot dropped prematurely while guard 4 still live");
            guards[4].as_ref().unwrap().verify();
            assert_eq!(guards[4].as_ref().unwrap().id, 10);
        }

        // Dropping the 8th and last guard drops snapshot 10 immediately and exactly once.
        guards[4] = None;
        drop(guards);
        assert_eq!(acc.dropped(), 1);
        assert_eq!(acc.dropped_ids(), vec![10]);
        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS);

        drop(cell);
        assert_eq!(acc.dropped(), 2);
        assert_eq!(acc.dropped_ids(), vec![10, 20]);
    }

    #[test]
    fn all_64_debt_slots_saturated_load_slow_concurrent_store_and_out_of_order_drops() {
        let acc = DropAccounting::new();
        let cell = SnapshotCell::new(DropTracker::new(0, &acc, true));

        // 1. Saturate all 64 fast-path debt slots on snapshot 0.
        let mut slot_guards: Vec<Option<SnapshotGuard<'_, DropTracker>>> =
            (0..NUM_READER_SLOTS).map(|_| Some(cell.load())).collect();
        for g in slot_guards.iter().flatten() {
            assert!(matches!(g.inner, GuardInner::Slot { .. }));
        }
        assert_eq!(count_slots_in_state(&cell, slot_free()), 0);

        // 2. Additional readers must fall back to `load_slow` (`GuardInner::Owned`).
        let mut slow_guards_0: Vec<Option<SnapshotGuard<'_, DropTracker>>> =
            (0..16).map(|_| Some(cell.load())).collect();
        for g in slow_guards_0.iter().flatten() {
            assert!(matches!(g.inner, GuardInner::Owned(..)));
            assert_eq!(g.id, 0);
            g.verify();
        }

        // 3. Store 1 (pays all 64 slots); readers while slots stay PAID also hit `load_slow`.
        cell.store(DropTracker::new(1, &acc, true));
        assert_eq!(count_slots_in_state(&cell, slot_paid()), NUM_READER_SLOTS);
        let mut slow_guards_1: Vec<Option<SnapshotGuard<'_, DropTracker>>> =
            (0..4).map(|_| Some(cell.load())).collect();
        for g in slow_guards_1.iter().flatten() {
            assert!(matches!(g.inner, GuardInner::Owned(..)));
            assert_eq!(g.id, 1);
            g.verify();
        }

        // Store 2 then 3: snapshot 2 has zero readers and drops immediately; 0, 1, 3 stay live.
        cell.store(DropTracker::new(2, &acc, true));
        cell.store(DropTracker::new(3, &acc, true));
        assert_eq!(acc.dropped(), 1);
        assert_eq!(acc.dropped_ids(), vec![2]);
        assert_eq!(acc.live(), 3);

        // 4. Out-of-order drops: free even slot guards -> new load reclaims a fast-path slot!
        for idx in (0..NUM_READER_SLOTS).step_by(2) {
            slot_guards[idx] = None;
        }
        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS / 2);
        let fast_guard_3 = cell.load();
        assert!(matches!(fast_guard_3.inner, GuardInner::Slot { .. }));
        assert_eq!(fast_guard_3.id, 3);
        fast_guard_3.verify();

        // Drop all slow guards on 0 (odd slot guards still keep 0 alive).
        for g in &mut slow_guards_0 {
            *g = None;
        }
        assert_eq!(acc.dropped(), 1);

        // Drop 3 of 4 slow guards on 1 -> still alive; 4th drops snapshot 1 immediately.
        for g in slow_guards_1.iter_mut().take(3) {
            *g = None;
            assert_eq!(acc.dropped(), 1);
        }
        slow_guards_1[3] = None;
        assert_eq!(acc.dropped(), 2);
        assert_eq!(acc.dropped_ids(), vec![2, 1]);

        // Drop remaining odd slot guards on 0 except the last one (index 63).
        for idx in (1..NUM_READER_SLOTS - 1).step_by(2) {
            slot_guards[idx] = None;
            assert_eq!(acc.dropped(), 2);
        }
        slot_guards[NUM_READER_SLOTS - 1].as_ref().unwrap().verify();
        slot_guards[NUM_READER_SLOTS - 1] = None;
        assert_eq!(acc.dropped(), 3);
        assert_eq!(acc.dropped_ids(), vec![2, 1, 0]);

        drop(fast_guard_3);
        drop(slot_guards);
        drop(slow_guards_0);
        drop(slow_guards_1);
        assert_eq!(count_slots_in_state(&cell, slot_free()), NUM_READER_SLOTS);
        drop(cell);
        assert_eq!(acc.dropped(), 4);
        assert_eq!(acc.live(), 0);
        assert_eq!(acc.dropped_ids(), vec![2, 1, 0, 3]);

        // 5. Concurrent saturation: >64 guards held across threads during concurrent stores & drops.
        let acc_c = DropAccounting::new();
        let cell_c = Arc::new(SnapshotCell::new(DropTracker::new(0, &acc_c, false)));
        let start = Arc::new(std::sync::Barrier::new(10));
        let stop = Arc::new(AtomicBool::new(false));

        let mut reader_handles = Vec::new();
        for tid in 0..8usize {
            let c = Arc::clone(&cell_c);
            let s = Arc::clone(&start);
            let st = Arc::clone(&stop);
            reader_handles.push(std::thread::spawn(move || {
                s.wait();
                let mut iter = 0usize;
                while !st.load(Ordering::Relaxed) || iter < 64 {
                    // 8 threads * 10 guards = 80 simultaneous guards (> 64 debt slots).
                    let mut batch: Vec<Option<SnapshotGuard<'_, DropTracker>>> =
                        (0..10).map(|_| Some(c.load())).collect();
                    for step in 0..10 {
                        let idx = (step * 7 + tid + iter) % 10;
                        if let Some(g) = batch[idx].take() {
                            g.verify();
                        }
                    }
                    iter += 1;
                }
            }));
        }

        let c_w = Arc::clone(&cell_c);
        let acc_w = Arc::clone(&acc_c);
        let s_w = Arc::clone(&start);
        let st_w = Arc::clone(&stop);
        let writer = std::thread::spawn(move || {
            s_w.wait();
            for id in 1..=2_000u64 {
                c_w.store(DropTracker::new(id, &acc_w, false));
            }
            st_w.store(true, Ordering::Release);
        });

        start.wait();
        writer.join().unwrap();
        for h in reader_handles {
            h.join().unwrap();
        }
        assert_eq!(acc_c.live(), 1);
        assert_eq!(count_slots_in_state(&cell_c, slot_free()), NUM_READER_SLOTS);
        drop(cell_c);
        assert_eq!(acc_c.dropped(), acc_c.created());
        assert_eq!(acc_c.live(), 0);
    }

    #[test]
    fn rapid_aba_address_reuse_cycles_preserve_integrity_and_exact_drop_accounting() {
        // Part A: deterministic rapid Box/Arc alloc-free-realloc cycles while staggered guards live.
        let acc = DropAccounting::new();
        let cell = SnapshotCell::new(DropTracker::new(0, &acc, true));

        let mut held: Vec<SnapshotGuard<'_, DropTracker>> = vec![cell.load()];
        let mut held_ids: Vec<u64> = vec![0];

        for id in 1..=512u64 {
            // Churn identically sized heap allocations to encourage allocator address reuse (ABA).
            let mut churn = Vec::with_capacity(8);
            for k in 0..8u64 {
                churn.push(Box::new([id ^ k; 4]));
            }
            cell.store(DropTracker::new(id, &acc, true));
            drop(churn);
            if id % 64 == 0 {
                let g = cell.load();
                assert_eq!(g.id, id);
                g.verify();
                held.push(g);
                held_ids.push(id);
            }
            // Live count equals unique held generations + current (if not already held).
            let expected_live = held_ids.len() + usize::from(*held_ids.last().unwrap() != id);
            assert_eq!(acc.live(), expected_live, "mismatch at ABA cycle {id}");
        }

        // Verify all held guards remain intact, then drop them in reverse order.
        for (g, &expected_id) in held.iter().zip(&held_ids) {
            assert_eq!(g.id, expected_id);
            g.verify();
        }
        while let Some(g) = held.pop() {
            g.verify();
            drop(g);
        }
        drop(held);
        assert_eq!(acc.live(), 1);
        drop(cell);
        assert_eq!(acc.live(), 0);
        assert_eq!(acc.dropped(), 513);
        let mut seen = acc.dropped_ids();
        seen.sort_unstable();
        assert_eq!(seen, (0..=512u64).collect::<Vec<_>>(), "every snapshot must drop exactly once");

        // Part B: multi-threaded ABA stress hammering `load()` retry loop with allocator reuse.
        let acc_mt = DropAccounting::new();
        let cell_mt = Arc::new(SnapshotCell::new(DropTracker::new(0, &acc_mt, false)));
        let start = Arc::new(std::sync::Barrier::new(7));
        let stop = Arc::new(AtomicBool::new(false));

        let mut readers = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&cell_mt);
            let s = Arc::clone(&start);
            let st = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                s.wait();
                let mut loads = 0u64;
                while !st.load(Ordering::Relaxed) || loads < 500 {
                    let g = c.load();
                    g.verify();
                    loads += 1;
                }
            }));
        }

        let mut writers = Vec::new();
        for w in 0..2u64 {
            let c = Arc::clone(&cell_mt);
            let a = Arc::clone(&acc_mt);
            let s = Arc::clone(&start);
            writers.push(std::thread::spawn(move || {
                s.wait();
                for i in 1..=5_000u64 {
                    let id = w * 10_000 + i;
                    let decoy = Box::new([id; 4]);
                    c.store(DropTracker::new(id, &a, false));
                    drop(decoy);
                }
            }));
        }

        start.wait();
        for h in writers {
            h.join().unwrap();
        }
        stop.store(true, Ordering::Release);
        for h in readers {
            h.join().unwrap();
        }

        assert_eq!(acc_mt.live(), 1);
        assert_eq!(count_slots_in_state(&cell_mt, slot_free()), NUM_READER_SLOTS);
        drop(cell_mt);
        assert_eq!(acc_mt.dropped(), acc_mt.created());
        assert_eq!(acc_mt.live(), 0);
    }
}
