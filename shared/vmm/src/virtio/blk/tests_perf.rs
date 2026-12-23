// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wave 4 storage performance & concurrency verification tests for VirtIO-Blk & `FileBlockBackend`
//! (`PERF-01`, `PERF-05`, `PERF-10`, `PERF-12`): true single-queue parallel execution, zero-hop
//! QD=1 fast path, flush linearizability without read head-of-line blocking, contiguous-slice
//! coalescing, Apple Silicon 128-byte cache-line padding, and clean reset pool teardown.

use std::fs::File;
use std::io;
use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::backend::{CacheLinePadded, coalesce_to_stack_iovs};
use super::pool::IO_POOL_THREADS;
use super::*;
use crate::gic::FakeIrqSink;
use crate::layout::{RAM_BASE, host_page_size};
use crate::mem::GuestMemory;
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::virtio::pci::VirtioPciDevice;
use crate::virtio::queue::{Descriptor, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

const TEST_DISK_SIZE: u64 = 4 * 1024 * 1024;
const Q0_DESC: u64 = RAM_BASE;
pub(super) const Q0_AVAIL: u64 = RAM_BASE + 0x0_1000;
const Q0_USED: u64 = RAM_BASE + 0x0_2000;
const HDR_BASE: u64 = RAM_BASE + 0x1_0000;
pub(super) const DATA_BASE: u64 = RAM_BASE + 0x2_0000;
const STATUS_BASE: u64 = RAM_BASE + 0x6_0000;

pub(super) struct BlkTestHarness {
    pub(super) blk: Arc<VirtioBlkDevice>,
    pub(super) bus: Arc<PciBus>,
    pub(super) mem: Arc<GuestMemory>,
    irq: Arc<FakeIrqSink>,
    pub(super) bar4_rel: u64,
    next_desc: u16,
    avail_idx: u16,
    used_seen: u16,
}

impl BlkTestHarness {
    pub(super) fn new(backend: Arc<dyn BlockBackend>) -> Self {
        let blk = Arc::new(VirtioBlkDevice::new(backend, 1));
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 512 * 1024).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let bdf = PciBdf::new(0, 4, 0);
        let pci_dev = Arc::new(VirtioPciDevice::new(bdf, blk.clone(), mem.clone(), irq.clone()));
        let bus = Arc::new(PciBus::new());
        bus.add_device(pci_dev).unwrap();

        let ecam = bus.ecam_device();
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

        let mut h = Self { blk, bus, mem, irq, bar4_rel, next_desc: 0, avail_idx: 0, used_seen: 0 };
        h.activate(Q0_AVAIL);
        h
    }

    /// Resets the device first, as a driver does. `avail` is where the ring of what is offered lies.
    pub(super) fn activate(&mut self, avail: u64) {
        let mmio64 = self.bus.mmio64_device();
        let rel = self.bar4_rel;
        mmio64.write(rel + 0x14, 1, 0);
        mmio64.write(rel + 0x14, 1, 0x03);
        mmio64.write(rel + 0x08, 4, 1);
        mmio64.write(rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
        mmio64.write(rel + 0x14, 1, 0x0b);

        mmio64.write(rel + 0x16, 2, 0);
        mmio64.write(rel + 0x18, 2, 64);
        mmio64.write(rel + 0x20, 8, Q0_DESC);
        mmio64.write(rel + 0x28, 8, avail);
        mmio64.write(rel + 0x30, 8, Q0_USED);
        mmio64.write(rel + 0x1c, 2, 1);
        mmio64.write(rel + 0x14, 1, 0x0f); // DRIVER_OK
    }

    fn write_desc(&self, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        self.mem.write_bytes(Q0_DESC + 16 * u64::from(idx), &raw).unwrap();
    }

    /// Queue a single VirtIO-Blk request into `avail` without ringing the doorbell yet.
    /// Returns `(head_desc_idx, status_gpa)`.
    pub(super) fn queue_req(
        &mut self,
        req_type: u32,
        sector: u64,
        data: Option<(u64, u32, bool)>,
    ) -> (u16, u64) {
        let slot_id = u64::from(self.avail_idx % 64);
        let hdr_gpa = HDR_BASE + slot_id * 32;
        let status_gpa = STATUS_BASE + slot_id * 16;

        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
        hdr[8..16].copy_from_slice(&sector.to_le_bytes());
        self.mem.write_bytes(hdr_gpa, &hdr).unwrap();
        self.mem.write_bytes(status_gpa, &[0xff]).unwrap();

        let head = self.next_desc;
        self.next_desc = (self.next_desc + 1) % 64;
        if let Some((data_gpa, data_len, writable)) = data {
            let d1 = self.next_desc;
            self.next_desc = (self.next_desc + 1) % 64;
            let d2 = self.next_desc;
            self.next_desc = (self.next_desc + 1) % 64;
            self.write_desc(head, hdr_gpa, 16, VRING_DESC_F_NEXT, d1);
            let d1_flags = VRING_DESC_F_NEXT | if writable { VRING_DESC_F_WRITE } else { 0 };
            self.write_desc(d1, data_gpa, data_len, d1_flags, d2);
            self.write_desc(d2, status_gpa, 1, VRING_DESC_F_WRITE, 0);
        } else {
            let d1 = self.next_desc;
            self.next_desc = (self.next_desc + 1) % 64;
            self.write_desc(head, hdr_gpa, 16, VRING_DESC_F_NEXT, d1);
            self.write_desc(d1, status_gpa, 1, VRING_DESC_F_WRITE, 0);
        }

        let ring_slot = self.avail_idx % 64;
        self.mem.write_bytes(Q0_AVAIL + 4 + 2 * u64::from(ring_slot), &head.to_le_bytes()).unwrap();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        (head, status_gpa)
    }

    pub(super) fn kick(&self) {
        self.mem.write_bytes(Q0_AVAIL + 2, &self.avail_idx.to_le_bytes()).unwrap();
        self.bus.mmio64_device().write(self.bar4_rel + 0x1000, 2, 0);
    }

    pub(super) fn wait_used_delta(&mut self, count: u16) -> Vec<u16> {
        let target = self.used_seen.wrapping_add(count);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut b = [0u8; 2];
            self.mem.read_bytes(Q0_USED + 2, &mut b).unwrap();
            let cur = u16::from_le_bytes(b);
            if cur.wrapping_sub(self.used_seen) >= count {
                let mut heads = Vec::with_capacity(usize::from(count));
                for i in 0..count {
                    let slot = self.used_seen.wrapping_add(i) % 64;
                    let id = self.mem.read_u32_le(Q0_USED + 4 + 8 * u64::from(slot)).unwrap() as u16;
                    heads.push(id);
                }
                self.used_seen = target;
                return heads;
            }
            assert!(Instant::now() < deadline, "timed out waiting for virtio-blk used_idx >= {target}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub(super) fn reset(&self) {
        self.bus.mmio64_device().write(self.bar4_rel + 0x14, 1, 0);
    }
}

// ---------------------------------------------------------------------------
// 1. PERF-01: Single Virtqueue Parallel Execution + QD=1 Zero-Hop + Clean Reset
// ---------------------------------------------------------------------------

struct ParallelBlkBackend {
    barrier: Barrier,
    parallel_reads: AtomicUsize,
    enable_barrier: AtomicBool,
}

impl ParallelBlkBackend {
    fn new(parties: usize) -> Self {
        Self {
            barrier: Barrier::new(parties),
            parallel_reads: AtomicUsize::new(0),
            enable_barrier: AtomicBool::new(false),
        }
    }
}

impl BlockBackend for ParallelBlkBackend {
    fn capacity_bytes(&self) -> u64 {
        TEST_DISK_SIZE
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "blk-par0"
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        if self.enable_barrier.load(Ordering::Acquire) {
            self.parallel_reads.fetch_add(1, Ordering::AcqRel);
            // All 4 concurrent reads MUST execute concurrently on a single virtqueue.
            self.barrier.wait();
        }
        let tag = ((offset / 4096) & 0xff) as u8;
        for &(ptr, len) in slices.iter() {
            // SAFETY: caller validated `[ptr, ptr + len)` inside GuestMemory.
            unsafe { core::ptr::write_bytes(ptr, tag, len) };
        }
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, _slices: &[(*const u8, usize)]) -> io::Result<()> {
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn perf_01_virtio_blk_single_queue_executes_4_reads_in_parallel_and_keeps_qd1_zero_hop() {
    let backend = Arc::new(ParallelBlkBackend::new(4));
    let mut h = BlkTestHarness::new(Arc::clone(&backend) as Arc<dyn BlockBackend>);

    // 1. QD=1 read runs synchronously with zero worker pool threads spawned.
    let (_, st_gpa) = h.queue_req(VIRTIO_BLK_T_IN, 8, Some((DATA_BASE, 4096, true)));
    h.kick();
    let _ = h.wait_used_delta(1);
    let mut st = [0xffu8; 1];
    h.mem.read_bytes(st_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    assert_eq!(h.blk.active_pool_threads(), 0, "QD=1 virtio-blk read must not spawn pool threads");

    // 2. Submit 4 concurrent reads on queue 0 behind a 4-party barrier -> proves true parallelism!
    backend.enable_barrier.store(true, Ordering::Release);
    let mut statuses = Vec::new();
    for i in 0..4u64 {
        let (_, sg) = h.queue_req(VIRTIO_BLK_T_IN, (i + 1) * 8, Some((DATA_BASE + i * 4096, 4096, true)));
        statuses.push(sg);
    }
    h.kick();
    let _ = h.wait_used_delta(4);
    assert_eq!(backend.parallel_reads.load(Ordering::Acquire), 4);
    assert_eq!(h.blk.active_pool_threads(), IO_POOL_THREADS);

    for (i, sg) in statuses.into_iter().enumerate() {
        h.mem.read_bytes(sg, &mut st).unwrap();
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        let mut buf = [0u8; 4096];
        h.mem.read_bytes(DATA_BASE + (i as u64) * 4096, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == (i + 1) as u8));
    }

    // 3. Reset joins all pool threads cleanly (0 leaked threads).
    h.reset();
    assert_eq!(h.blk.active_pool_threads(), 0);
}

// ---------------------------------------------------------------------------
// 2. PERF-01 + PERF-05: Flush Linearizability & Zero Read Head-of-Line Stall
// ---------------------------------------------------------------------------

struct BlkFlushLinBackend {
    writes_done: AtomicU32,
    writes_at_flush: AtomicU32,
    flush_entered: AtomicBool,
    release: Mutex<bool>,
    cv: Condvar,
    reads_during_flush: AtomicU32,
    hold_writes: AtomicBool,
    write_entered: AtomicBool,
}

impl BlkFlushLinBackend {
    fn new() -> Self {
        Self {
            writes_done: AtomicU32::new(0),
            writes_at_flush: AtomicU32::new(0),
            flush_entered: AtomicBool::new(false),
            release: Mutex::new(false),
            cv: Condvar::new(),
            reads_during_flush: AtomicU32::new(0),
            hold_writes: AtomicBool::new(false),
            write_entered: AtomicBool::new(false),
        }
    }

    fn unblock_flush(&self) {
        let mut g = self.release.lock().unwrap();
        *g = true;
        self.cv.notify_all();
    }
}

impl BlockBackend for BlkFlushLinBackend {
    fn capacity_bytes(&self) -> u64 {
        TEST_DISK_SIZE
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "blk-flin0"
    }
    unsafe fn readv(&self, _offset: u64, _slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        if self.flush_entered.load(Ordering::Acquire) {
            self.reads_during_flush.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, _slices: &[(*const u8, usize)]) -> io::Result<()> {
        thread::sleep(Duration::from_millis(15));
        self.write_entered.store(true, Ordering::Release);
        while self.hold_writes.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        self.writes_done.fetch_add(1, Ordering::Release);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.writes_at_flush.store(self.writes_done.load(Ordering::Acquire), Ordering::Release);
        self.flush_entered.store(true, Ordering::Release);
        let mut g = self.release.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
        Ok(())
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn perf_01_05_virtio_blk_flush_linearizability_and_concurrent_reads_with_immediate_irq() {
    struct UnblockGuard(Arc<BlkFlushLinBackend>);
    impl Drop for UnblockGuard {
        fn drop(&mut self) {
            self.0.unblock_flush();
        }
    }

    let backend = Arc::new(BlkFlushLinBackend::new());
    let mut h = BlkTestHarness::new(Arc::clone(&backend) as Arc<dyn BlockBackend>);
    // Declared after `h` so Rust drops the guard FIRST on unwind, preventing worker join deadlock.
    let _unblock = UnblockGuard(Arc::clone(&backend));

    // Queue 2 writes + 1 FLUSH in one batch.
    let (w0, _) = h.queue_req(VIRTIO_BLK_T_OUT, 0, Some((DATA_BASE, 4096, false)));
    let (w1, _) = h.queue_req(VIRTIO_BLK_T_OUT, 8, Some((DATA_BASE + 4096, 4096, false)));
    let (fl, fl_st) = h.queue_req(VIRTIO_BLK_T_FLUSH, 0, None);
    h.kick();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !backend.flush_entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "timed out waiting for virtio-blk FLUSH");
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        backend.writes_at_flush.load(Ordering::Acquire),
        2,
        "virtio-blk FLUSH must wait for both prior writes before calling backend.flush()"
    );

    // Wait for the 2 prior writes to hit used ring, acknowledge legacy INTx ISR (BAR4 + 0x2000),
    // clear recorded IRQ events, then queue 3 reads while FLUSH is still blocked.
    let prior_done = h.wait_used_delta(2);
    assert!(!prior_done.contains(&fl), "FLUSH must still be blocked");
    for id in [w0, w1] {
        assert!(prior_done.contains(&id), "expected prior write head {id} to complete");
    }
    let _ = h.bus.mmio64_device().read(h.bar4_rel + 0x2000, 1);
    let _ = h.irq.take_events();

    let (r0, _) = h.queue_req(VIRTIO_BLK_T_IN, 0, Some((DATA_BASE + 2 * 4096, 4096, true)));
    let (r1, _) = h.queue_req(VIRTIO_BLK_T_IN, 8, Some((DATA_BASE + 3 * 4096, 4096, true)));
    let (r2, _) = h.queue_req(VIRTIO_BLK_T_IN, 16, Some((DATA_BASE + 4 * 4096, 4096, true)));
    h.kick();

    // All 3 reads must reach the used ring and assert a fresh guest IRQ BEFORE FLUSH unblocks!
    let completed = h.wait_used_delta(3);
    assert!(!completed.contains(&fl), "FLUSH must still be blocked");
    for id in [r0, r1, r2] {
        assert!(completed.contains(&id), "expected read head {id} to complete during blocked FLUSH");
    }
    assert_eq!(backend.reads_during_flush.load(Ordering::Acquire), 3);

    // VirtIO writes used_idx before calling notify_queue; allow brief settle for IRQ assertion.
    let irq_deadline = Instant::now() + Duration::from_millis(500);
    let mut got_irq = false;
    while Instant::now() < irq_deadline {
        if !h.irq.take_events().is_empty() {
            got_irq = true;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        got_irq,
        "fast reads completed during blocked FLUSH must fire guest IRQ without waiting behind FLUSH"
    );

    // Release FLUSH and verify completion.
    backend.unblock_flush();
    let flush_done = h.wait_used_delta(1);
    assert_eq!(flush_done, vec![fl]);
    let mut st = [0xffu8; 1];
    h.mem.read_bytes(fl_st, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    h.reset();
}

#[test]
#[cfg(target_os = "linux")]
fn the_end_of_the_machine_waits_for_a_slow_disk_and_not_for_a_dead_one() {
    let backend = Arc::new(BlkFlushLinBackend::new());
    let mut h = BlkTestHarness::new(Arc::clone(&backend) as Arc<dyn BlockBackend>);
    h.queue_req(VIRTIO_BLK_T_FLUSH, 0, None);
    h.kick();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !backend.flush_entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "the disk was not asked");
        thread::sleep(Duration::from_millis(1));
    }
    let blk = Arc::clone(&h.blk);
    crate::storage::last_saves::tests::a_dead_disk_is_given_up_and_a_slow_one_is_saved(
        move || blk.shutdown(),
        || backend.unblock_flush(),
    );
}

#[test]
fn the_last_flush_comes_after_a_write_that_a_reset_of_the_guest_still_waits_for() {
    /// Also with a check that fails, or the device would wait for the write for good.
    struct Release(Arc<BlkFlushLinBackend>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.hold_writes.store(false, Ordering::Release);
        }
    }

    let backend = Arc::new(BlkFlushLinBackend::new());
    backend.unblock_flush();
    backend.hold_writes.store(true, Ordering::Release);
    let mut h = BlkTestHarness::new(Arc::clone(&backend) as Arc<dyn BlockBackend>);
    h.queue_req(VIRTIO_BLK_T_OUT, 0, Some((DATA_BASE, 4096, false)));
    h.kick();
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    };
    thread::scope(|scope| {
        let release = Release(Arc::clone(&backend));
        wait("the disk was not asked", &|| backend.write_entered.load(Ordering::Acquire));
        scope.spawn(|| h.blk.reset());
        wait("the reset has not begun", &|| h.blk.workers.lock().unwrap().is_none());
        scope.spawn(|| h.blk.shutdown());
        thread::sleep(Duration::from_millis(50));
        assert!(!backend.flush_entered.load(Ordering::Acquire), "flushed with a write under way");
        drop(release);
    });
    assert_eq!(backend.writes_at_flush.load(Ordering::Acquire), 1);
}

// ---------------------------------------------------------------------------
// 3. PERF-10 + PERF-12: Contiguous-Slice Coalescing & 128-Byte Cache-Line Padding
// ---------------------------------------------------------------------------

struct SliceShapeBackend {
    last_read_slices: Mutex<Vec<usize>>,
    last_write_slices: Mutex<Vec<usize>>,
}

impl SliceShapeBackend {
    fn new() -> Self {
        Self { last_read_slices: Mutex::new(Vec::new()), last_write_slices: Mutex::new(Vec::new()) }
    }
}

impl BlockBackend for SliceShapeBackend {
    fn capacity_bytes(&self) -> u64 {
        TEST_DISK_SIZE
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "blk-coal0"
    }
    unsafe fn readv(&self, _offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        *self.last_read_slices.lock().unwrap() = slices.iter().map(|&(_, l)| l).collect();
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        *self.last_write_slices.lock().unwrap() = slices.iter().map(|&(_, l)| l).collect();
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn perf_10_12_contiguous_slice_coalescing_and_cache_line_padding() {
    // 1. Verify Apple Silicon 128-byte cache-line alignment on `CacheLinePadded`.
    assert_eq!(align_of::<CacheLinePadded<AtomicU64>>(), 128);
    assert!(size_of::<CacheLinePadded<AtomicU64>>() >= 128);
    assert_eq!(align_of::<FileBlockBackend>(), 128);

    // 2. Verify `FileBlockBackend` low-level slice coalescing helper merges contiguous runs,
    //    skips zero-length segments, and preserves non-contiguous gaps.
    let mut backing = vec![0u8; 32 * 1024];
    let base = backing.as_mut_ptr();
    // SAFETY: all offsets lie strictly inside `backing`.
    let raw_slices = unsafe {
        [
            (base, 4096),
            (base.add(4096), 0), // zero-len skipped
            (base.add(4096), 4096),
            (base.add(8192), 4096), // merges with first two -> 12288 bytes
            (base.add(16384), 4096),
            (base.add(20480), 4096), // merges -> 8192 bytes
        ]
    };
    let mut iovs = [libc::iovec { iov_base: core::ptr::null_mut(), iov_len: 0 }; 64];
    let n = coalesce_to_stack_iovs(&raw_slices, |p| p, &mut iovs).expect("fits in stack iovs");
    assert_eq!(n, 2);
    assert_eq!(iovs[0].iov_base as usize, base as usize);
    assert_eq!(iovs[0].iov_len, 12288);
    assert_eq!(iovs[1].iov_base as usize, unsafe { base.add(16384) } as usize);
    assert_eq!(iovs[1].iov_len, 8192);

    // 3. Verify `FileBlockBackend::readv`/`writev` round-trip with both coalesced contiguous
    //    slices and >64 non-contiguous disjoint slices (heap fallback).
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let img = dir.path().join("coal.raw");
    File::create(&img).unwrap().set_len(256 * 1024).unwrap();
    let file_be = FileBlockBackend::open(&img, "coal0".into(), BlockFlushMode::None, false, false).unwrap();

    let src: Vec<u8> = (0..70 * 1024usize).map(|i| ((i * 29) & 0xff) as u8).collect();
    let mut dst = vec![0u8; 70 * 1024usize];
    // 70 disjoint 512B chunks spaced by 1024B -> 70 non-contiguous runs (> STACK_IOV_CAP = 64).
    let disjoint_w: Vec<(*const u8, usize)> =
        (0..70).map(|i| (unsafe { src.as_ptr().add(i * 1024) }, 512)).collect();
    let mut disjoint_r: Vec<(*mut u8, usize)> =
        (0..70).map(|i| (unsafe { dst.as_mut_ptr().add(i * 1024) }, 512)).collect();
    // SAFETY: all slices point inside `src` / `dst`.
    unsafe {
        file_be.writev(0, &disjoint_w).unwrap();
        file_be.readv(0, &mut disjoint_r).unwrap();
    }
    for i in 0..70 {
        assert_eq!(&dst[i * 1024..i * 1024 + 512], &src[i * 1024..i * 1024 + 512]);
    }
    // `BlockFlushMode::None` must skip host sync calls.
    file_be.flush().unwrap();
    assert_eq!(file_be.sync_calls.load(Ordering::Relaxed), 0);

    // 4. Verify `virtio-blk` coalesces 8 contiguous 4 KiB descriptors into a SINGLE 32 KiB slice
    //    before calling `BlockBackend::readv`/`writev`!
    let mem = GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap();
    let shape = SliceShapeBackend::new();
    let hdr_gpa = RAM_BASE;
    let status_gpa = RAM_BASE + 0x100;
    let data_gpa = RAM_BASE + 0x1000;
    let rd = AtomicU64::new(0);
    let wr = AtomicU64::new(0);

    for (req_type, writable) in [(VIRTIO_BLK_T_IN, true), (VIRTIO_BLK_T_OUT, false)] {
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        mem.write_bytes(status_gpa, &[0xff]).unwrap();

        let mut descs = Vec::with_capacity(10);
        descs.push(Descriptor { addr: hdr_gpa, len: 16, write: false });
        for i in 0..8u64 {
            descs.push(Descriptor { addr: data_gpa + i * 4096, len: 4096, write: writable });
        }
        descs.push(Descriptor { addr: status_gpa, len: 1, write: true });
        let chain = DescriptorChain { head: 0, descs };
        let _ = process_blk_request(&chain, DataLimits::negotiated(0), &shape, &mem, &rd, &wr);
        let mut st = [0xffu8; 1];
        mem.read_bytes(status_gpa, &mut st).unwrap();
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
    }

    assert_eq!(*shape.last_read_slices.lock().unwrap(), vec![8 * 4096]);
    assert_eq!(*shape.last_write_slices.lock().unwrap(), vec![8 * 4096]);
}
