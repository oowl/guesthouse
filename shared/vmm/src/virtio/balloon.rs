// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Modern VirtIO 1.0 Memory Balloon device (`virtio-balloon-pci`, `1af4:1045`) with
//! `VIRTIO_BALLOON_F_DEFLATE_ON_OOM` and `VIRTIO_BALLOON_F_FREE_PAGE_REPORTING`.
//!
//! Tracks 4 KiB balloon PFNs per host page so inflated pages are
//! discarded via [`GuestMemory::discard_range`] only when all 4 KiB sub-pages are
//! inflated, and immediately discards guest free-page reporting blocks on `reporting_vq`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::layout::host_page_size;
use crate::mem::GuestMemory;
use crate::virtio::VIRTIO_COMMON_FEATURES;
use crate::virtio::pci::{VirtioActivateContext, VirtioDevice, VirtioInterrupt};
use crate::virtio::queue::{DescriptorChain, Virtqueue};

const VIRTIO_ID_BALLOON: u16 = 5;
const PCI_CLASS_MISC: u32 = 0x00_ff_00;

/// VirtIO Balloon feature bits (VirtIO 1.2 spec 5.5.3).
pub const VIRTIO_BALLOON_F_DEFLATE_ON_OOM: u64 = 1 << 2;
pub const VIRTIO_BALLOON_F_FREE_PAGE_REPORTING: u64 = 1 << 5;

/// VirtIO Balloon queue indices when only `DEFLATE_ON_OOM` and `FREE_PAGE_REPORTING` are offered
/// (no `STATS_VQ`, no `FREE_PAGE_HINT`; VirtIO 1.2 spec 5.5.2 and Linux `virtio_balloon.c`).
const QUEUE_INFLATE: u16 = 0;
const QUEUE_DEFLATE: u16 = 1;
const QUEUE_REPORTING: u16 = 2;
const NUM_QUEUES: u16 = 3;
const DEFAULT_QUEUE_SIZE: u16 = 128;

/// VirtIO balloon PFN granularity is fixed at 4 KiB by the VirtIO specification.
const BALLOON_PAGE_SHIFT: u32 = 12;
const BALLOON_PAGE_SIZE: usize = 1 << BALLOON_PAGE_SHIFT; // 4 KiB
/// Maximum 4 KiB PFNs processed per inflate/deflate descriptor chain (64 KiB payload = 64 MiB).
const MAX_BALLOON_PFNS_PER_REQ: usize = 16384;

/// Quiescent multi-queue wake primitive for the balloon worker thread (0 idle wakeups/s).
struct BalloonWake {
    kicked_mask: AtomicU8,
    sleeping: AtomicBool,
    stop: AtomicBool,
    mu: Mutex<()>,
    cv: Condvar,
}

impl BalloonWake {
    fn new() -> Self {
        Self {
            kicked_mask: AtomicU8::new(0),
            sleeping: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn kick(&self, queue_idx: u16) {
        if queue_idx >= NUM_QUEUES {
            return;
        }
        self.kicked_mask.fetch_or(1u8 << queue_idx, Ordering::Release);
        fence(Ordering::SeqCst);
        if self.sleeping.load(Ordering::Acquire) {
            let _g = self.mu.lock().unwrap();
            self.cv.notify_one();
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _g = self.mu.lock().unwrap();
        self.cv.notify_all();
    }

    fn reset_for_restart(&self) {
        self.stop.store(false, Ordering::Release);
        self.kicked_mask.store(0, Ordering::Release);
        self.sleeping.store(false, Ordering::Release);
    }

    #[inline]
    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn wait_for_work(&self, queues: &[Virtqueue], mem: &GuestMemory) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        if self.kicked_mask.swap(0, Ordering::AcqRel) != 0 || queues.iter().any(|q| q.has_avail(mem)) {
            return true;
        }
        let mut g = self.mu.lock().unwrap();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            self.sleeping.store(true, Ordering::Release);
            for q in queues {
                q.arm_notification(mem);
            }
            fence(Ordering::SeqCst);
            if self.kicked_mask.swap(0, Ordering::AcqRel) != 0 || queues.iter().any(|q| q.has_avail(mem)) {
                self.sleeping.store(false, Ordering::Relaxed);
                return true;
            }
            g = self.cv.wait(g).unwrap();
            self.sleeping.store(false, Ordering::Relaxed);
        }
    }
}

struct ActiveBalloon {
    interrupt: Arc<VirtioInterrupt>,
    thread: Option<JoinHandle<()>>,
}

struct BalloonCounters {
    discarded_bytes: AtomicU64,
    reported_bytes: AtomicU64,
    inflated_4k_pages: AtomicU64,
}

/// Modern VirtIO 1.0 Balloon device (`1af4:1045`) with free-page reporting and host-page-safe
/// Stage-2 memory discard.
pub struct VirtioBalloonDevice {
    /// Target number of 4 KiB balloon pages requested by the host (`config + 0x00`).
    num_pages: AtomicU32,
    /// Actual number of 4 KiB balloon pages reported by the guest (`config + 0x04`).
    actual: AtomicU32,
    failed: AtomicBool,
    wake: Arc<BalloonWake>,
    counters: Arc<BalloonCounters>,
    active: Mutex<Option<ActiveBalloon>>,
}

impl Default for VirtioBalloonDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioBalloonDevice {
    /// Construct a new VirtIO Balloon device with target `0` pages (free-page reporting still
    /// reclaims idle guest RAM automatically whenever the guest runs page reporting).
    pub fn new() -> Self {
        Self {
            num_pages: AtomicU32::new(0),
            actual: AtomicU32::new(0),
            failed: AtomicBool::new(false),
            wake: Arc::new(BalloonWake::new()),
            counters: Arc::new(BalloonCounters {
                discarded_bytes: AtomicU64::new(0),
                reported_bytes: AtomicU64::new(0),
                inflated_4k_pages: AtomicU64::new(0),
            }),
            active: Mutex::new(None),
        }
    }

    /// Update the host target balloon size in 4 KiB pages and send a config-change interrupt
    /// to the guest if the device is active.
    pub fn set_target_pages(&self, pages: u32) {
        self.num_pages.store(pages, Ordering::Release);
        let guard = self.active.lock().unwrap();
        if let Some(ref active) = *guard {
            active.interrupt.notify_config();
        }
    }

    /// Convenience wrapper converting a target byte size into 4 KiB pages.
    pub fn set_target_bytes(&self, bytes: u64) {
        let pages = (bytes >> BALLOON_PAGE_SHIFT).min(u64::from(u32::MAX)) as u32;
        self.set_target_pages(pages);
    }

    /// Current target balloon size in 4 KiB pages.
    pub fn target_pages(&self) -> u32 {
        self.num_pages.load(Ordering::Acquire)
    }

    /// Guest-reported inflated balloon size in 4 KiB pages.
    pub fn actual_pages(&self) -> u32 {
        self.actual.load(Ordering::Acquire)
    }

    /// Cumulative guest RAM bytes discarded back to the host (inflate + free-page reporting).
    pub fn discarded_bytes(&self) -> u64 {
        self.counters.discarded_bytes.load(Ordering::Relaxed)
    }

    /// Cumulative guest RAM bytes discarded via `VIRTIO_BALLOON_F_FREE_PAGE_REPORTING`.
    pub fn reported_bytes(&self) -> u64 {
        self.counters.reported_bytes.load(Ordering::Relaxed)
    }

    /// Number of 4 KiB guest pages currently tracked as inflated on `inflateq`.
    pub fn inflated_4k_pages(&self) -> u64 {
        self.counters.inflated_4k_pages.load(Ordering::Relaxed)
    }
}

impl Drop for VirtioBalloonDevice {
    fn drop(&mut self) {
        self.reset();
    }
}

impl VirtioDevice for VirtioBalloonDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_BALLOON
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_MISC
    }

    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES | VIRTIO_BALLOON_F_DEFLATE_ON_OOM | VIRTIO_BALLOON_F_FREE_PAGE_REPORTING
    }

    fn num_queues(&self) -> u16 {
        NUM_QUEUES
    }

    fn queue_max_size(&self, _q: u16) -> u16 {
        DEFAULT_QUEUE_SIZE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        cfg[0..4].copy_from_slice(&self.num_pages.load(Ordering::Acquire).to_le_bytes());
        cfg[4..8].copy_from_slice(&self.actual.load(Ordering::Acquire).to_le_bytes());
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = (offset as usize).saturating_add(i);
            *dst = cfg.get(pos).copied().unwrap_or(0);
        }
    }

    fn write_config(&self, offset: u64, data: &[u8]) {
        let mut actual_bytes = self.actual.load(Ordering::Acquire).to_le_bytes();
        let mut touched = false;
        for (i, &b) in data.iter().enumerate() {
            let pos = (offset as usize).saturating_add(i);
            if (4..8).contains(&pos) {
                actual_bytes[pos - 4] = b;
                touched = true;
            }
        }
        if touched {
            self.actual.store(u32::from_le_bytes(actual_bytes), Ordering::Release);
        }
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        self.reset();

        let worker_wake = Arc::clone(&self.wake);
        let mem = Arc::clone(&ctx.mem);
        let interrupt = Arc::clone(&ctx.interrupt);
        let worker_interrupt = Arc::clone(&ctx.interrupt);
        let counters = Arc::clone(&self.counters);
        let reporting_enabled = (ctx.features & VIRTIO_BALLOON_F_FREE_PAGE_REPORTING) != 0;
        let queues = ctx.queues;

        match thread::Builder::new().name("balloon-worker".to_string()).spawn(move || {
            balloon_worker(queues, worker_wake, mem, worker_interrupt, counters, reporting_enabled);
        }) {
            Ok(handle) => {
                *self.active.lock().unwrap() = Some(ActiveBalloon { interrupt, thread: Some(handle) });
            }
            Err(err) => {
                eprintln!("guesthouse-vmm: virtio-balloon failed to spawn worker thread: {err}");
                self.failed.store(true, Ordering::Release);
            }
        }
    }

    fn notify_queue(&self, queue_idx: u16) {
        // Lock-free doorbell kick (`PERF-17`).
        self.wake.kick(queue_idx);
    }

    fn reset(&self) {
        self.failed.store(false, Ordering::Release);
        let old = self.active.lock().unwrap().take();
        if let Some(mut active) = old {
            self.wake.request_stop();
            if let Some(handle) = active.thread.take() {
                let _ = handle.join();
            }
        }
        self.wake.reset_for_restart();
        self.actual.store(0, Ordering::Release);
        self.counters.inflated_4k_pages.store(0, Ordering::Release);
    }

    fn needs_reset(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

// ---------------------------------------------------------------------------
// Quiescent Worker Loop & Page-Tracking Helpers
// ---------------------------------------------------------------------------

fn balloon_worker(
    mut queues: Vec<Virtqueue>,
    wake: Arc<BalloonWake>,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    counters: Arc<BalloonCounters>,
    reporting_enabled: bool,
) {
    // One bit per 4 KiB PFN, up to 16 PFNs per 64 KiB host page.
    let host_page = host_page_size();
    let subpages_per_host_page = host_page / BALLOON_PAGE_SIZE;
    assert!(
        (1..=16).contains(&subpages_per_host_page),
        "unsupported host page size {host_page} for 4 KiB balloon sub-page mask"
    );
    let mut inflated_pages = vec![0u16; mem.size() / host_page];
    let mut inflated_4k_count: u64 = 0;
    let mut newly_full: Vec<u64> = Vec::new();
    let mut report_ranges: Vec<(u64, u64)> = Vec::new();

    while wake.wait_for_work(&queues, &mem) {
        // Queue 0: inflateq
        if !wake.is_stopped()
            && let Some(q) = queues.get_mut(usize::from(QUEUE_INFLATE))
            && q.ready
        {
            let old_used = q.next_used;
            let max_batch = q.max_batch_size();
            let processed = q.drain_avail_bounded(
                &mem,
                max_batch,
                || wake.is_stopped(),
                |q, chain| {
                    let discarded = handle_inflate(
                        &chain,
                        &mem,
                        &mut inflated_pages,
                        &mut inflated_4k_count,
                        &mut newly_full,
                        &mut report_ranges,
                        &wake,
                    );
                    if discarded > 0 {
                        counters.discarded_bytes.fetch_add(discarded as u64, Ordering::Relaxed);
                    }
                    counters.inflated_4k_pages.store(inflated_4k_count, Ordering::Relaxed);
                    q.push_used_no_notify(&mem, chain.head, 0);
                },
            );
            if processed > 0 && q.should_notify_since(&mem, old_used) {
                interrupt.notify_queue(QUEUE_INFLATE);
            }
        }

        // Queue 1: deflateq
        if !wake.is_stopped()
            && let Some(q) = queues.get_mut(usize::from(QUEUE_DEFLATE))
            && q.ready
        {
            let old_used = q.next_used;
            let max_batch = q.max_batch_size();
            let processed = q.drain_avail_bounded(
                &mem,
                max_batch,
                || wake.is_stopped(),
                |q, chain| {
                    handle_deflate(&chain, &mem, &mut inflated_pages, &mut inflated_4k_count, &wake);
                    counters.inflated_4k_pages.store(inflated_4k_count, Ordering::Relaxed);
                    q.push_used_no_notify(&mem, chain.head, 0);
                },
            );
            if processed > 0 && q.should_notify_since(&mem, old_used) {
                interrupt.notify_queue(QUEUE_DEFLATE);
            }
        }

        // Queue 2: reporting_vq (free-page reporting)
        if !wake.is_stopped()
            && reporting_enabled
            && let Some(q) = queues.get_mut(usize::from(QUEUE_REPORTING))
            && q.ready
        {
            let old_used = q.next_used;
            let max_batch = q.max_batch_size();
            let processed = q.drain_avail_bounded(
                &mem,
                max_batch,
                || wake.is_stopped(),
                |q, chain| {
                    let discarded = handle_free_page_reporting(&chain, &mem, &mut report_ranges, &wake);
                    if discarded > 0 {
                        counters.discarded_bytes.fetch_add(discarded as u64, Ordering::Relaxed);
                        counters.reported_bytes.fetch_add(discarded as u64, Ordering::Relaxed);
                    }
                    q.push_used_no_notify(&mem, chain.head, 0);
                },
            );
            if processed > 0 && q.should_notify_since(&mem, old_used) {
                interrupt.notify_queue(QUEUE_REPORTING);
            }
        }
    }
}

/// Sort and merge overlapping or directly adjacent half-open `[start, end)` GPA intervals
/// in place so callers issue one [`GuestMemory::discard_range`] per maximal contiguous run.
fn coalesce_byte_ranges(ranges: &mut Vec<(u64, u64)>) {
    if ranges.len() <= 1 {
        return;
    }
    if !ranges.windows(2).all(|w| w[0].0 <= w[1].0) {
        ranges.sort_unstable_by_key(|&(start, _)| start);
    }
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (start, end) = ranges[read];
        if start <= ranges[write].1 {
            ranges[write].1 = ranges[write].1.max(end);
        } else {
            write += 1;
            ranges[write] = (start, end);
        }
    }
    ranges.truncate(write + 1);
}

/// Coalesce a list of host-page-aligned GPAs into maximal contiguous `(start_gpa, len)` runs.
fn coalesce_host_pages(pages: &mut Vec<u64>, out: &mut Vec<(u64, u64)>) {
    out.clear();
    if pages.is_empty() {
        return;
    }
    if !pages.windows(2).all(|w| w[0] <= w[1]) {
        pages.sort_unstable();
    }
    pages.dedup();
    let host_page = host_page_size() as u64;
    let mut run_start = pages[0];
    let mut run_end = run_start.saturating_add(host_page);
    for &gpa in &pages[1..] {
        if gpa == run_end {
            run_end = run_end.saturating_add(host_page);
        } else {
            out.push((run_start, run_end));
            run_start = gpa;
            run_end = gpa.saturating_add(host_page);
        }
    }
    out.push((run_start, run_end));
}

/// Process an `inflateq` descriptor chain of packed little-endian 4 KiB PFNs.
///
/// Marks each 4 KiB sub-page in `inflated_pages` and coalesces all newly completed
/// host pages into contiguous [`GuestMemory::discard_range`] calls.
fn handle_inflate(
    chain: &DescriptorChain,
    mem: &GuestMemory,
    inflated_pages: &mut [u16],
    inflated_4k_count: &mut u64,
    newly_full: &mut Vec<u64>,
    runs: &mut Vec<(u64, u64)>,
    wake: &BalloonWake,
) -> usize {
    newly_full.clear();
    let host_page = host_page_size();
    let subpages_per_host_page = host_page / BALLOON_PAGE_SIZE;
    let full_mask = ((1u32 << subpages_per_host_page) - 1) as u16;
    let host_mask = !((host_page as u64) - 1);
    let mut buf = [0u8; 1024];
    let mut pfns_seen = 0usize;

    'descs: for desc in &chain.descs {
        if wake.is_stopped() || pfns_seen >= MAX_BALLOON_PFNS_PER_REQ {
            break;
        }
        if desc.write || desc.len < 4 {
            continue;
        }
        let rem_bytes = (MAX_BALLOON_PFNS_PER_REQ - pfns_seen) * 4;
        let usable_len = ((desc.len as usize) & !3).min(rem_bytes);
        let mut offset = 0usize;
        while offset < usable_len {
            if wake.is_stopped() {
                break 'descs;
            }
            let chunk = (usable_len - offset).min(buf.len());
            let Some(gpa) = desc.addr.checked_add(offset as u64) else {
                break;
            };
            if mem.read_bytes(gpa, &mut buf[..chunk]).is_none() {
                break;
            }
            for raw in buf[..chunk].as_chunks::<4>().0 {
                pfns_seen += 1;
                let pfn = u32::from_le_bytes(*raw);
                let gpa = u64::from(pfn) << BALLOON_PAGE_SHIFT;
                let Some(ram_off) = mem.checked_offset(gpa, BALLOON_PAGE_SIZE) else {
                    continue;
                };
                let hp_idx = ram_off / host_page;
                let sub_idx = (pfn as usize) & (subpages_per_host_page - 1);
                let bit = 1u16 << sub_idx;
                let prev = inflated_pages[hp_idx];
                if (prev & bit) == 0 {
                    let next = prev | bit;
                    inflated_pages[hp_idx] = next;
                    *inflated_4k_count += 1;
                    if next == full_mask {
                        newly_full.push(gpa & host_mask);
                    }
                }
            }
            offset += chunk;
        }
    }

    if newly_full.is_empty() {
        return 0;
    }

    coalesce_host_pages(newly_full, runs);
    let mut total_discarded = 0usize;
    for &(start, end) in runs.iter() {
        if let Some(n) = mem.discard_range(start, (end - start) as usize) {
            total_discarded += n;
        }
    }
    total_discarded
}

/// Process a `deflateq` descriptor chain, clearing tracked 4 KiB sub-pages so future
/// allocations in those host pages are never prematurely discarded.
fn handle_deflate(
    chain: &DescriptorChain,
    mem: &GuestMemory,
    inflated_pages: &mut [u16],
    inflated_4k_count: &mut u64,
    wake: &BalloonWake,
) {
    let host_page = host_page_size();
    let subpages_per_host_page = host_page / BALLOON_PAGE_SIZE;
    let mut buf = [0u8; 1024];
    let mut pfns_seen = 0usize;

    'descs: for desc in &chain.descs {
        if wake.is_stopped() || pfns_seen >= MAX_BALLOON_PFNS_PER_REQ {
            break;
        }
        if desc.write || desc.len < 4 {
            continue;
        }
        let rem_bytes = (MAX_BALLOON_PFNS_PER_REQ - pfns_seen) * 4;
        let usable_len = ((desc.len as usize) & !3).min(rem_bytes);
        let mut offset = 0usize;
        while offset < usable_len {
            if wake.is_stopped() {
                break 'descs;
            }
            let chunk = (usable_len - offset).min(buf.len());
            let Some(gpa) = desc.addr.checked_add(offset as u64) else {
                break;
            };
            if mem.read_bytes(gpa, &mut buf[..chunk]).is_none() {
                break;
            }
            for raw in buf[..chunk].as_chunks::<4>().0 {
                pfns_seen += 1;
                let pfn = u32::from_le_bytes(*raw);
                let gpa = u64::from(pfn) << BALLOON_PAGE_SHIFT;
                let Some(ram_off) = mem.checked_offset(gpa, BALLOON_PAGE_SIZE) else {
                    continue;
                };
                let hp_idx = ram_off / host_page;
                let sub_idx = (pfn as usize) & (subpages_per_host_page - 1);
                let bit = 1u16 << sub_idx;
                if (inflated_pages[hp_idx] & bit) != 0 {
                    inflated_pages[hp_idx] &= !bit;
                    *inflated_4k_count = inflated_4k_count.saturating_sub(1);
                }
            }
            offset += chunk;
        }
    }
}

/// Process a `reporting_vq` descriptor chain of free physical RAM blocks, sorting and
/// coalescing adjacent/overlapping extents before issuing batched [`GuestMemory::discard_range`].
fn handle_free_page_reporting(
    chain: &DescriptorChain,
    mem: &GuestMemory,
    ranges: &mut Vec<(u64, u64)>,
    wake: &BalloonWake,
) -> usize {
    ranges.clear();
    for desc in &chain.descs {
        if wake.is_stopped() {
            break;
        }
        if desc.len == 0 {
            continue;
        }
        if mem.checked_offset(desc.addr, desc.len as usize).is_some()
            && let Some(end) = desc.addr.checked_add(u64::from(desc.len))
        {
            ranges.push((desc.addr, end));
        }
    }
    coalesce_byte_ranges(ranges);
    let mut total_discarded = 0usize;
    for &(start, end) in ranges.iter() {
        if wake.is_stopped() {
            break;
        }
        if let Some(n) = mem.discard_range(start, (end - start) as usize) {
            total_discarded += n;
        }
    }
    total_discarded
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::layout::{PCIE_MMIO64_BASE, RAM_BASE};
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
    use crate::pci::ecam::PciEcamDevice;
    use crate::virtio::pci::VirtioPciDevice;
    use crate::virtio::queue::VRING_DESC_F_WRITE;

    struct TestQueueLayout {
        desc: u64,
        avail: u64,
        used: u64,
        size: u16,
        next_avail: u16,
        next_desc: u16,
    }

    impl TestQueueLayout {
        fn new(base: u64, size: u16) -> Self {
            Self { desc: base, avail: base + 0x1000, used: base + 0x2000, size, next_avail: 0, next_desc: 0 }
        }

        fn push_single(&mut self, mem: &GuestMemory, addr: u64, len: u32, flags: u16) -> u16 {
            let head = self.next_desc % self.size;
            self.next_desc = self.next_desc.wrapping_add(1);
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            mem.write_bytes(self.desc + 16 * u64::from(head), &raw).unwrap();

            let slot = self.next_avail % self.size;
            mem.write_bytes(self.avail + 4 + 2 * u64::from(slot), &head.to_le_bytes()).unwrap();
            self.next_avail = self.next_avail.wrapping_add(1);
            mem.write_bytes(self.avail + 2, &self.next_avail.to_le_bytes()).unwrap();
            head
        }

        fn used_idx(&self, mem: &GuestMemory) -> u16 {
            let mut b = [0u8; 2];
            mem.read_bytes(self.used + 2, &mut b).unwrap();
            u16::from_le_bytes(b)
        }
    }

    fn wait_used(q: &TestQueueLayout, mem: &GuestMemory, expected: u16) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while q.used_idx(mem) != expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(q.used_idx(mem), expected);
    }

    #[test]
    fn virtio_balloon_inflate_coalescing_deflate_config_and_free_page_reporting() {
        let host_page = host_page_size();
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 32 * host_page).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let balloon = Arc::new(VirtioBalloonDevice::new());
        let bdf = PciBdf::new(0, 6, 0);
        let pci = Arc::new(VirtioPciDevice::new(bdf, balloon.clone(), mem.clone(), irq.clone()));

        let bus = Arc::new(PciBus::new());
        bus.add_device(pci).unwrap();
        let ecam = bus.ecam_device();
        let mmio64 = bus.mmio64_device();

        // PCI ID = 1af4:1045, class = 00:ff:00.
        assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, 0x00), 4), 0x1045_1af4);
        assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, 0x08), 4) >> 8, 0x00_ff_00);

        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;

        // Verify advertised features include DEFLATE_ON_OOM (1<<2) and FREE_PAGE_REPORTING (1<<5).
        mmio64.write(bar4_rel, 4, 0);
        let f_lo = mmio64.read(bar4_rel + 0x04, 4);
        assert_ne!(f_lo & VIRTIO_BALLOON_F_DEFLATE_ON_OOM, 0);
        assert_ne!(f_lo & VIRTIO_BALLOON_F_FREE_PAGE_REPORTING, 0);

        // Negotiate DEFLATE_ON_OOM | FREE_PAGE_REPORTING | VIRTIO_F_VERSION_1.
        mmio64.write(bar4_rel + 0x14, 1, 0x03);
        mmio64.write(bar4_rel + 0x08, 4, 0);
        mmio64.write(
            bar4_rel + 0x0c,
            4,
            VIRTIO_BALLOON_F_DEFLATE_ON_OOM | VIRTIO_BALLOON_F_FREE_PAGE_REPORTING,
        );
        mmio64.write(bar4_rel + 0x08, 4, 1);
        mmio64.write(bar4_rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
        mmio64.write(bar4_rel + 0x14, 1, 0x0b); // FEATURES_OK

        // Set up all 3 queues: 0=inflateq, 1=deflateq, 2=reporting_vq.
        let mut q0 = TestQueueLayout::new(RAM_BASE, 16);
        let mut q1 = TestQueueLayout::new(RAM_BASE + 0x4000, 16);
        let mut q2 = TestQueueLayout::new(RAM_BASE + 0x8000, 16);
        for (idx, q) in [(0u64, &q0), (1, &q1), (2, &q2)] {
            mmio64.write(bar4_rel + 0x16, 2, idx);
            mmio64.write(bar4_rel + 0x18, 2, u64::from(q.size));
            mmio64.write(bar4_rel + 0x20, 8, q.desc);
            mmio64.write(bar4_rel + 0x28, 8, q.avail);
            mmio64.write(bar4_rel + 0x30, 8, q.used);
            mmio64.write(bar4_rel + 0x1c, 2, 1);
        }
        mmio64.write(bar4_rel + 0x14, 1, 0x0f); // DRIVER_OK

        // Config space: host sets target_pages -> readable by guest + raises config IRQ.
        balloon.set_target_pages(16);
        assert_eq!(mmio64.read(bar4_rel + 0x3000, 4), 16);
        assert!(!irq.take_events().is_empty());
        // Guest writes `actual` at config offset +4 -> visible on host.
        mmio64.write(bar4_rel + 0x3004, 4, 8);
        assert_eq!(balloon.actual_pages(), 8);

        // Keep the PFN buffer and both target pages clear of all three virtqueues.
        let pfn_buf = RAM_BASE + 0xc000;
        let target = RAM_BASE + 14 * host_page as u64;
        let base_pfn = (target >> BALLOON_PAGE_SHIFT) as u32;
        let subpages = host_page / BALLOON_PAGE_SIZE;
        for i in 0..2 * subpages {
            mem.write_u32_le(pfn_buf + (i * 4) as u64, base_pfn + i as u32).unwrap();
        }

        // A single PFN completes a page on a 4 KiB host. Otherwise leave the
        // last PFN live and check that its contents survive partial inflation.
        let first = (subpages - 1).max(1);
        let last = target + (host_page - BALLOON_PAGE_SIZE) as u64;
        mem.write_u64_le(last, 0xaabb_ccdd_1122_3344).unwrap();
        q0.push_single(&mem, pfn_buf, (first * 4) as u32, 0);
        mmio64.write(bar4_rel + 0x1000, 2, u64::from(QUEUE_INFLATE));
        wait_used(&q0, &mem, 1);
        assert_eq!(balloon.inflated_4k_pages(), first as u64);
        if subpages == 1 {
            assert_eq!(balloon.discarded_bytes(), host_page as u64);
        } else {
            assert_eq!(balloon.discarded_bytes(), 0);
            assert_eq!(mem.read_u64_le(last), Some(0xaabb_ccdd_1122_3344));
        }

        // Complete both host pages, then deflate all PFNs.
        q0.push_single(&mem, pfn_buf + (first * 4) as u64, ((2 * subpages - first) * 4) as u32, 0);
        mmio64.write(bar4_rel + 0x1000, 2, u64::from(QUEUE_INFLATE));
        wait_used(&q0, &mem, 2);
        assert_eq!(balloon.inflated_4k_pages(), (2 * subpages) as u64);
        assert_eq!(balloon.discarded_bytes(), (2 * host_page) as u64);

        q1.push_single(&mem, pfn_buf, (2 * subpages * 4) as u32, 0);
        mmio64.write(bar4_rel + 0x1000 + 4 * u64::from(QUEUE_DEFLATE), 2, u64::from(QUEUE_DEFLATE));
        wait_used(&q1, &mem, 1);
        assert_eq!(balloon.inflated_4k_pages(), 0);

        // Report four complete host pages.
        let report_gpa = RAM_BASE + 16 * host_page as u64;
        mem.write_u64_le(report_gpa, 0x5555_6666_7777_8888).unwrap();
        q2.push_single(&mem, report_gpa, (4 * host_page) as u32, VRING_DESC_F_WRITE);
        mmio64.write(bar4_rel + 0x1000 + 4 * u64::from(QUEUE_REPORTING), 2, u64::from(QUEUE_REPORTING));
        wait_used(&q2, &mem, 1);

        assert_eq!(balloon.reported_bytes(), (4 * host_page) as u64);
        assert_eq!(balloon.discarded_bytes(), (6 * host_page) as u64);

        // Only page 23 is fully covered by this unaligned report.
        let page22 = RAM_BASE + 22 * host_page as u64;
        let page24 = RAM_BASE + 24 * host_page as u64;
        mem.write_u64_le(page22, 0xdead_0001_beef_0001).unwrap();
        mem.write_u64_le(page24 + (host_page / 2) as u64, 0xdead_0002_beef_0002).unwrap();
        q2.push_single(&mem, page22 + (host_page / 4) as u64, (2 * host_page) as u32, VRING_DESC_F_WRITE);
        mmio64.write(bar4_rel + 0x1000 + 4 * u64::from(QUEUE_REPORTING), 2, u64::from(QUEUE_REPORTING));
        wait_used(&q2, &mem, 2);

        assert_eq!(balloon.reported_bytes(), (5 * host_page) as u64);
        assert_eq!(mem.read_u64_le(page22), Some(0xdead_0001_beef_0001));
        assert_eq!(mem.read_u64_le(page24 + (host_page / 2) as u64), Some(0xdead_0002_beef_0002));

        // Clean shutdown via bus reset joins balloon-worker cleanly.
        bus.reset_all();
        assert_eq!(balloon.actual_pages(), 0);
        assert_eq!(balloon.inflated_4k_pages(), 0);
    }

    #[test]
    fn virtio_balloon_reset_terminates_cleanly_under_continuous_ring_flood() {
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let balloon = Arc::new(VirtioBalloonDevice::new());
        let bdf = PciBdf::new(0, 7, 0);
        let pci = Arc::new(VirtioPciDevice::new(bdf, balloon, mem.clone(), irq));
        let bus = Arc::new(PciBus::new());
        bus.add_device(pci).unwrap();

        let ecam = bus.ecam_device();
        let mmio64 = bus.mmio64_device();
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;

        mmio64.write(rel + 0x14, 1, 0x03);
        mmio64.write(rel + 0x08, 4, 1);
        mmio64.write(rel + 0x0c, 4, 1);
        mmio64.write(rel + 0x14, 1, 0x0b);

        let q0 = TestQueueLayout::new(RAM_BASE, 16);
        mmio64.write(rel + 0x16, 2, 0);
        mmio64.write(rel + 0x18, 2, u64::from(q0.size));
        mmio64.write(rel + 0x20, 8, q0.desc);
        mmio64.write(rel + 0x28, 8, q0.avail);
        mmio64.write(rel + 0x30, 8, q0.used);
        mmio64.write(rel + 0x1c, 2, 1);
        mmio64.write(rel + 0x14, 1, 0x0f);

        // Oversized descriptor (u32::MAX) pointing at RAM_BASE + 0x8000, repeatedly fed in a tight loop.
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&(RAM_BASE + 0x8000).to_le_bytes());
        raw[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        mem.write_bytes(q0.desc, &raw).unwrap();
        for slot in 0..16u64 {
            mem.write_bytes(q0.avail + 4 + 2 * slot, &0u16.to_le_bytes()).unwrap();
        }

        let stop_flood = Arc::new(AtomicBool::new(false));
        let flood_mem = Arc::clone(&mem);
        let flood_flag = Arc::clone(&stop_flood);
        let flooder = thread::spawn(move || {
            let mut idx = 0u16;
            while !flood_flag.load(Ordering::Relaxed) {
                idx = idx.wrapping_add(1);
                let _ = flood_mem.write_bytes(q0.avail + 2, &idx.to_le_bytes());
            }
        });

        mmio64.write(rel + 0x1000, 2, u64::from(QUEUE_INFLATE));
        thread::sleep(Duration::from_millis(5));

        let t0 = Instant::now();
        bus.reset_all();
        let elapsed = t0.elapsed();

        stop_flood.store(true, Ordering::Relaxed);
        flooder.join().unwrap();
        assert!(elapsed < Duration::from_secs(1), "virtio-balloon reset stalled under flood: {elapsed:?}");
    }

    #[test]
    fn virtio_balloon_coalesces_adjacent_pfns_and_unsorted_free_page_ranges() {
        let hp = host_page_size() as u64;
        // 1. Host-page coalescer merges unsorted/duplicate adjacent host pages into minimal runs.
        let mut pages =
            vec![RAM_BASE + 3 * hp, RAM_BASE + hp, RAM_BASE + 2 * hp, RAM_BASE + 2 * hp, RAM_BASE + 10 * hp];
        let mut runs = Vec::new();
        coalesce_host_pages(&mut pages, &mut runs);
        assert_eq!(runs, vec![(RAM_BASE + hp, RAM_BASE + 4 * hp), (RAM_BASE + 10 * hp, RAM_BASE + 11 * hp)]);

        // 2. Free-page reporting range coalescer merges adjacent & overlapping intervals into 2 runs.
        let mut ranges = vec![
            (RAM_BASE + 2 * hp, RAM_BASE + 3 * hp),
            (RAM_BASE + hp, RAM_BASE + 2 * hp),
            (RAM_BASE + 3 * hp, RAM_BASE + 5 * hp),
            (RAM_BASE + 9 * hp, RAM_BASE + 10 * hp),
            (RAM_BASE + 9 * hp + hp / 2, RAM_BASE + 11 * hp),
        ];
        coalesce_byte_ranges(&mut ranges);
        assert_eq!(ranges, vec![(RAM_BASE + hp, RAM_BASE + 5 * hp), (RAM_BASE + 9 * hp, RAM_BASE + 11 * hp)]);

        // Four out-of-order fragments together cover one complete host page.
        let mem = GuestMemory::new_shm(RAM_BASE, 8 * host_page_size()).unwrap();
        let wake = BalloonWake::new();
        let page2 = RAM_BASE + 2 * hp;
        let chain = DescriptorChain {
            head: 0,
            descs: [2, 0, 3, 1]
                .into_iter()
                .map(|i| crate::virtio::queue::Descriptor {
                    addr: page2 + i * (hp / 4),
                    len: (hp / 4) as u32,
                    write: true,
                })
                .collect(),
        };
        let mut scratch = Vec::new();
        let discarded = handle_free_page_reporting(&chain, &mem, &mut scratch, &wake);
        assert_eq!(discarded, host_page_size());
        assert_eq!(scratch, vec![(page2, page2 + hp)]);
    }
}
