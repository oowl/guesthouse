// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! High-performance multi-queue Modern VirtIO 1.0 Block device (`virtio-blk-pci`, `1af4:1042`)
//! with lock-free doorbell routing, zero-hop QD=1 synchronous fast path, bounded parallel I/O
//! worker pool (0 idle wakeups/s), zero-copy coalesced `preadv`/`pwritev` directly on
//! `GuestMemory`, Darwin `F_BARRIERFSYNC`/`F_FULLFSYNC` flush modes, and `F_PUNCHHOLE` APFS
//! discard/write-zeroes.

pub(crate) mod backend;
pub(crate) mod pool;
mod request;
mod worker;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use backend::IoCounters;
pub use backend::{BlockBackend, BlockFlushMode, FileBlockBackend};
use pool::BoundedIoPool;
#[cfg(test)]
use request::process_blk_request;
use worker::{BlkIoJob, blk_queue_worker, create_blk_pool};

use crate::mem::GuestMemory;
use crate::pci::bus::SnapshotCell;
use crate::storage::patience::{last_flush, settle};
use crate::virtio::VIRTIO_COMMON_FEATURES;
use crate::virtio::pci::{VirtioActivateContext, VirtioDevice};
#[cfg(test)]
use crate::virtio::queue::DescriptorChain;
use crate::virtio::queue::Virtqueue;

const VIRTIO_ID_BLOCK: u16 = 2;
const PCI_CLASS_STORAGE_SCSI: u32 = 0x01_00_00;

// VirtIO-Blk feature bits (VirtIO 1.0 spec 5.2.3).
const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_TOPOLOGY: u64 = 1 << 10;
const VIRTIO_BLK_F_CONFIG_WCE: u64 = 1 << 11;
const VIRTIO_BLK_F_MQ: u64 = 1 << 12;
const VIRTIO_BLK_F_DISCARD: u64 = 1 << 13;
const VIRTIO_BLK_F_WRITE_ZEROES: u64 = 1 << 14;

// VirtIO-Blk request types.
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_T_DISCARD: u32 = 11;
const VIRTIO_BLK_T_WRITE_ZEROES: u32 = 13;

// VirtIO-Blk status codes.
const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_IOERR: u8 = 1;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

const SECTOR_SIZE: u64 = 512;
const MAX_SEGMENTS: u32 = 128;
const MAX_SIZE_PER_SEG: u32 = 1 << 20; // 1 MiB
/// Maximum total bytes transferred by a single IN/OUT request (32 MiB).
const MAX_TRANSFER_BYTES: usize = 32 * 1024 * 1024;
/// The same for a driver that didn't take `VIRTIO_BLK_F_SIZE_MAX`. UEFI's reads a whole boot loader
/// or kernel into one descriptor and stops at 1 GiB.
const MAX_UNSPLIT_TRANSFER_BYTES: usize = 1 << 30;

/// The IN/OUT data sizes a driver may use, by the features it took. A size it was never told about
/// can't be held against it.
#[derive(Debug, Clone, Copy)]
pub(super) struct DataLimits {
    pub(super) segment: usize,
    pub(super) total: usize,
}

impl DataLimits {
    fn negotiated(features: u64) -> Self {
        if features & VIRTIO_BLK_F_SIZE_MAX != 0 {
            Self { segment: MAX_SIZE_PER_SEG as usize, total: MAX_TRANSFER_BYTES }
        } else {
            Self { segment: MAX_UNSPLIT_TRANSFER_BYTES, total: MAX_UNSPLIT_TRANSFER_BYTES }
        }
    }
}
const MAX_DISCARD_SECTORS: u32 = (64 * 1024 * 1024) / 512; // 64 MiB
const MAX_DISCARD_SEG: u32 = 16;
const MAX_DISCARD_PAYLOAD_BYTES: usize = (MAX_DISCARD_SEG as usize) * 16;
const MAX_DISCARD_TOTAL_SECTORS: u64 = MAX_DISCARD_SECTORS as u64;
const DEFAULT_QUEUE_SIZE: u16 = 256;
const MAX_BLK_QUEUES: usize = 8;

// ---------------------------------------------------------------------------
// Per-Queue Quiescent Wake Mechanism (0 idle wakeups/s)
// ---------------------------------------------------------------------------

pub(super) struct QueueWake {
    kicked: AtomicBool,
    sleeping: AtomicBool,
    pub(super) stop: AtomicBool,
    mu: Mutex<()>,
    cv: Condvar,
}

impl QueueWake {
    fn new() -> Self {
        Self {
            kicked: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn kick(&self) {
        self.kicked.store(true, Ordering::Release);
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

    #[inline]
    pub(super) fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Whether the worker sleeps and has nothing to wake up for.
    fn is_idle(&self) -> bool {
        let _g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
        self.sleeping.load(Ordering::Acquire) && !self.kicked.load(Ordering::Acquire)
    }

    pub(super) fn wait_for_work(&self, queue: &Virtqueue, mem: &GuestMemory) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        if self.kicked.swap(false, Ordering::AcqRel) || queue.has_avail(mem) {
            return true;
        }
        let mut g = self.mu.lock().unwrap();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return false;
            }
            self.sleeping.store(true, Ordering::Release);
            queue.arm_notification(mem);
            fence(Ordering::SeqCst);
            if self.kicked.swap(false, Ordering::AcqRel) || queue.has_avail(mem) {
                self.sleeping.store(false, Ordering::Relaxed);
                return true;
            }
            g = self.cv.wait(g).unwrap();
            self.sleeping.store(false, Ordering::Relaxed);
        }
    }
}

/// Lock-free doorbell routing table published on `activate`/`reset` and borrowed without locks or
/// `Arc::clone` on every vCPU `notify_queue` exit (`PERF-10`).
struct BlkWakeSnapshot {
    wakes: [Option<Arc<QueueWake>>; MAX_BLK_QUEUES],
}

impl BlkWakeSnapshot {
    fn empty() -> Self {
        Self { wakes: std::array::from_fn(|_| None) }
    }

    fn from_vec(list: &[Arc<QueueWake>]) -> Self {
        Self { wakes: std::array::from_fn(|i| list.get(i).map(Arc::clone)) }
    }
}

struct ActiveWorkers {
    /// One for each queue the guest has set up.
    threads: Vec<(Arc<QueueWake>, JoinHandle<()>)>,
    pool: Arc<BoundedIoPool<BlkIoJob, ()>>,
}

impl ActiveWorkers {
    /// Whether the disk has every write the guest has asked for.
    fn are_quiet(&self) -> bool {
        // The threads first, as they are what hands the pool its writes.
        self.threads.iter().all(|(wake, thread)| wake.is_idle() || thread.is_finished())
            && self.pool.has_written()
    }

    fn end(self) {
        for (wake, _) in &self.threads {
            wake.request_stop();
        }
        self.pool.wake_submitters();
        for (_, thread) in self.threads {
            let _ = thread.join();
        }
        self.pool.shutdown();
    }
}

/// Multi-queue VirtIO 1.0 Block Device (`1af4:1042`).
pub struct VirtioBlkDevice {
    backend: Arc<dyn BlockBackend>,
    num_queues: u16,
    counters: Arc<IoCounters>,
    failed: AtomicBool,
    /// Lock-free snapshot of per-queue wake handles for vCPU doorbell kicks.
    wake_snap: SnapshotCell<BlkWakeSnapshot>,
    workers: Mutex<Option<ActiveWorkers>>,
    /// Held for as long as a reset waits for the host's disk. Whoever flushes it meanwhile would find no workers
    /// and miss the write they are still at.
    lifecycle: Mutex<()>,
}

impl VirtioBlkDevice {
    pub fn new(backend: Arc<dyn BlockBackend>, num_queues: u16) -> Self {
        let num_queues = num_queues.clamp(1, MAX_BLK_QUEUES as u16);
        Self {
            backend,
            num_queues,
            counters: Arc::new(IoCounters::new()),
            failed: AtomicBool::new(false),
            wake_snap: SnapshotCell::new(BlkWakeSnapshot::empty()),
            workers: Mutex::new(None),
            lifecycle: Mutex::new(()),
        }
    }

    /// Cumulative guest bytes read (reported by `blockstats`).
    pub fn rd_bytes(&self) -> u64 {
        self.counters.rd_bytes()
    }

    /// Cumulative guest bytes written (reported by `blockstats`).
    pub fn wr_bytes(&self) -> u64 {
        self.counters.wr_bytes()
    }

    /// Waits for the writes that are under way, with the vCPUs stopped so that no more come, and flushes the
    /// disk.
    pub fn flush_sync(&self, patience: Duration) -> io::Result<()> {
        settle(patience, || {
            // Whoever holds it waits for the disk too.
            let _life = match self.lifecycle.try_lock() {
                Err(TryLockError::WouldBlock) => return false,
                other => other,
            };
            self.workers.lock().unwrap().as_ref().is_none_or(ActiveWorkers::are_quiet)
        })?;
        self.backend.flush()
    }

    /// For the end of the machine, once no vCPU runs. Waits for what the host's disk is still at however long
    /// that takes, and flushes it. Whether the disk took everything.
    pub fn shutdown(&self) -> bool {
        let _life = self.lifecycle();
        self.end_workers();
        last_flush(self.backend.as_ref())
    }

    fn lifecycle(&self) -> MutexGuard<'_, ()> {
        self.lifecycle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// With the lifecycle held.
    fn end_workers(&self) {
        self.failed.store(false, Ordering::Release);
        self.wake_snap.store(BlkWakeSnapshot::empty());
        let active = self.workers.lock().unwrap().take();
        if let Some(active) = active {
            active.end();
        }
    }

    /// Underlying block backend reference.
    pub fn backend(&self) -> &Arc<dyn BlockBackend> {
        &self.backend
    }

    #[cfg(test)]
    pub(super) fn active_pool_threads(&self) -> usize {
        self.workers.lock().unwrap().as_ref().map_or(0, |a| a.pool.active_worker_count())
    }

    fn build_config_bytes(&self) -> [u8; 60] {
        let mut cfg = [0u8; 60];
        let sectors = self.backend.capacity_bytes() / SECTOR_SIZE;
        let blk_size = self.backend.logical_block_size().max(512);
        let phys_size = self.backend.physical_block_size().max(blk_size);
        let phys_exp = (phys_size / blk_size).trailing_zeros() as u8;
        let discard_align_sectors = (self.backend.discard_granularity() / 512).max(1);

        cfg[0x00..0x08].copy_from_slice(&sectors.to_le_bytes());
        cfg[0x08..0x0c].copy_from_slice(&MAX_SIZE_PER_SEG.to_le_bytes());
        cfg[0x0c..0x10].copy_from_slice(&MAX_SEGMENTS.to_le_bytes());
        cfg[0x14..0x18].copy_from_slice(&blk_size.to_le_bytes());
        cfg[0x18] = phys_exp;
        cfg[0x19] = 0; // alignment_offset
        cfg[0x1a..0x1c].copy_from_slice(&1u16.to_le_bytes()); // min_io_size
        cfg[0x1c..0x20].copy_from_slice(&0u32.to_le_bytes()); // opt_io_size
        cfg[0x20] = u8::from(self.backend.writeback());
        cfg[0x22..0x24].copy_from_slice(&self.num_queues.to_le_bytes());
        cfg[0x24..0x28].copy_from_slice(&MAX_DISCARD_SECTORS.to_le_bytes());
        cfg[0x28..0x2c].copy_from_slice(&MAX_DISCARD_SEG.to_le_bytes());
        cfg[0x2c..0x30].copy_from_slice(&discard_align_sectors.to_le_bytes());
        cfg[0x30..0x34].copy_from_slice(&MAX_DISCARD_SECTORS.to_le_bytes());
        cfg[0x34..0x38].copy_from_slice(&MAX_DISCARD_SEG.to_le_bytes());
        cfg[0x38] = 1; // write_zeroes_may_unmap
        cfg
    }
}

impl Drop for VirtioBlkDevice {
    fn drop(&mut self) {
        self.reset();
    }
}

impl VirtioDevice for VirtioBlkDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_BLOCK
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_STORAGE_SCSI
    }

    fn device_features(&self) -> u64 {
        let mut feats = VIRTIO_COMMON_FEATURES
            | VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_FLUSH
            | VIRTIO_BLK_F_TOPOLOGY
            | VIRTIO_BLK_F_CONFIG_WCE
            | VIRTIO_BLK_F_MQ
            | VIRTIO_BLK_F_DISCARD
            | VIRTIO_BLK_F_WRITE_ZEROES;
        if self.backend.read_only() {
            feats |= VIRTIO_BLK_F_RO;
        }
        feats
    }

    fn num_queues(&self) -> u16 {
        self.num_queues
    }

    fn queue_max_size(&self, _q: u16) -> u16 {
        DEFAULT_QUEUE_SIZE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let cfg = self.build_config_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = (offset as usize).saturating_add(i);
            *dst = cfg.get(pos).copied().unwrap_or(0);
        }
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        let _life = self.lifecycle();
        self.end_workers();

        let limits = DataLimits::negotiated(ctx.features);
        let pool = create_blk_pool(self.backend.serial());
        let mut wakes = Vec::with_capacity(ctx.queues.len());
        let mut workers = ActiveWorkers { threads: Vec::with_capacity(ctx.queues.len()), pool };

        for (q_idx, queue) in ctx.queues.into_iter().enumerate() {
            let wake = Arc::new(QueueWake::new());
            wakes.push(Arc::clone(&wake));
            let worker_wake = Arc::clone(&wake);

            if !queue.ready {
                continue;
            }

            let backend = Arc::clone(&self.backend);
            let mem = Arc::clone(&ctx.mem);
            let interrupt = Arc::clone(&ctx.interrupt);
            let counters = Arc::clone(&self.counters);
            let q_pool = Arc::clone(&workers.pool);
            let name = format!("blk-{}-q{q_idx}", backend.serial());

            match thread::Builder::new().name(name.clone()).spawn(move || {
                blk_queue_worker(
                    q_idx as u16,
                    queue,
                    limits,
                    worker_wake,
                    backend,
                    mem,
                    interrupt,
                    counters,
                    q_pool,
                );
            }) {
                Ok(handle) => workers.threads.push((wake, handle)),
                Err(err) => {
                    eprintln!("guesthouse-vmm: virtio-blk failed to spawn worker thread {name}: {err}");
                    workers.end();
                    self.failed.store(true, Ordering::Release);
                    return;
                }
            }
        }

        self.wake_snap.store(BlkWakeSnapshot::from_vec(&wakes));
        *self.workers.lock().unwrap() = Some(workers);
    }

    fn notify_queue(&self, queue_idx: u16) {
        let idx = usize::from(queue_idx);
        if idx >= MAX_BLK_QUEUES {
            return;
        }
        let snap = self.wake_snap.load();
        if let Some(ref w) = snap.wakes[idx] {
            w.kick();
        }
    }

    fn reset(&self) {
        let _life = self.lifecycle();
        self.end_workers();
    }

    fn needs_reset(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn waits_for(&self) -> String {
        format!("a request of the disk {}", self.backend.serial())
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_perf;
#[cfg(test)]
pub(crate) mod tests_waits;
