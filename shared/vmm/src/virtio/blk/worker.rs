// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VirtIO-Blk lock-protected used-ring batching, parallel pool job execution, and per-queue
//! dispatcher loop (zero-hop QD=1 synchronous fast path + parallel worker pool burst path).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use super::backend::{BlockBackend, IoCounters};
use super::pool::{BoundedIoPool, JobKind, PoolJobContext, QueueInflight, SubmitOutcome};
use super::request::{
    BlkScratch, ParsedHeader, ValidReqHeader, classify_chain, coalesce_discard_segments, execute_sync_req,
    handle_blk_get_id, parse_and_validate_discard_payload, resolve_coalesced_in_slices,
    resolve_coalesced_out_slices,
};
use super::{
    DataLimits, MAX_DISCARD_PAYLOAD_BYTES, MAX_DISCARD_SEG, QueueWake, SECTOR_SIZE, VIRTIO_BLK_S_IOERR,
    VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID,
    VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT, VIRTIO_BLK_T_WRITE_ZEROES,
};
use crate::mem::{DmaGuard, GuestMemory};
use crate::virtio::pci::VirtioInterrupt;
use crate::virtio::queue::{Descriptor, UsedRing, Virtqueue};

/// Maximum VirtIO-Blk chains drained per turn (`PERF-05` bounded batch).
pub(super) const BLK_MAX_DRAIN_BATCH: u32 = 32;
/// Maximum async completions coalesced before signaling the guest used-ring interrupt.
const BLK_IRQ_COALESCE_BATCH: u32 = 8;
/// Inline slice capacity eliminating heap allocations for 1..=8 coalesced runs.
const INLINE_SLICE_CAP: usize = 8;

/// Send wrapper for a validated mutable guest RAM pointer kept alive by `Arc<GuestMemory>`.
#[derive(Copy, Clone)]
struct SendMutPtr(*mut u8);

// SAFETY: Every pointer originates from `GuestMemory::resolve_slices` inside a shared mmap whose
// `Arc<GuestMemory>` is held alive inside the [`BlkIoJob`] for the entire job lifetime.
unsafe impl Send for SendMutPtr {}

/// Send wrapper for a validated immutable guest RAM pointer kept alive by `Arc<GuestMemory>`.
#[derive(Copy, Clone)]
struct SendConstPtr(*const u8);

// SAFETY: Every pointer originates from `GuestMemory::resolve_slices` inside a shared mmap whose
// `Arc<GuestMemory>` is held alive inside the [`BlkIoJob`] for the entire job lifetime.
unsafe impl Send for SendConstPtr {}

/// Small-buffer-optimized slice list avoiding per-request heap allocations on the async pool path.
enum InlineSlices<P: Copy> {
    Inline { buf: [(P, usize); INLINE_SLICE_CAP], len: u8 },
    Overflow(Vec<(P, usize)>),
}

impl<P: Copy> InlineSlices<P> {
    fn as_slice(&self) -> &[(P, usize)] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Overflow(v) => v.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [(P, usize)] {
        match self {
            Self::Inline { buf, len } => &mut buf[..usize::from(*len)],
            Self::Overflow(v) => v.as_mut_slice(),
        }
    }
}

// ---------------------------------------------------------------------------
// Lock-Protected Used-Ring Completion Publisher & Bounded IRQ Batching
// ---------------------------------------------------------------------------

struct BlkUsedState {
    ring: UsedRing,
    notify_from: u16,
    pending: u32,
}

pub(super) struct BlkUsedSink {
    queue_idx: u16,
    interrupt: Arc<VirtioInterrupt>,
    fast_in_flight: AtomicU32,
    state: Mutex<BlkUsedState>,
}

impl BlkUsedSink {
    fn new(queue_idx: u16, ring: UsedRing, interrupt: Arc<VirtioInterrupt>) -> Self {
        let notify_from = ring.next_used;
        Self {
            queue_idx,
            interrupt,
            fast_in_flight: AtomicU32::new(0),
            state: Mutex::new(BlkUsedState { ring, notify_from, pending: 0 }),
        }
    }

    #[inline]
    fn begin_fast_op(&self) {
        self.fast_in_flight.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    fn cancel_fast_op(&self, mem: &GuestMemory) {
        if self.fast_in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.flush_pending_irq(mem);
        }
    }

    #[inline]
    fn begin_fast_batch(&self) {
        self.fast_in_flight.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    fn end_fast_batch(&self, mem: &GuestMemory) {
        if self.fast_in_flight.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.flush_pending_irq(mem);
        }
    }

    /// Publish a synchronous completion; flushes IRQ immediately if `force_notify` or batch cap hit.
    fn complete_sync(&self, mem: &GuestMemory, head: u16, written: u32, force_notify: bool) {
        let should_notify = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.ring.push_used_no_notify(mem, head, written);
            st.pending += 1;
            if force_notify || st.pending >= BLK_MAX_DRAIN_BATCH {
                let old = st.notify_from;
                st.notify_from = st.ring.next_used;
                st.pending = 0;
                st.ring.should_notify_since(mem, old)
            } else {
                false
            }
        };
        if should_notify {
            self.interrupt.notify_queue(self.queue_idx);
        }
    }

    /// Publish an asynchronous completion from a pool worker.
    /// Fires IRQ immediately when `!is_fast` (flush/discard/zeroes), `fast_in_flight` drops to 0,
    /// or `pending >= BLK_IRQ_COALESCE_BATCH`.
    fn complete_async(&self, mem: &GuestMemory, head: u16, written: u32, is_fast: bool) {
        let should_notify = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.ring.push_used_no_notify(mem, head, written);
            st.pending += 1;
            let rem = if is_fast {
                self.fast_in_flight.fetch_sub(1, Ordering::SeqCst) - 1
            } else {
                self.fast_in_flight.load(Ordering::SeqCst)
            };
            if !is_fast || rem == 0 || st.pending >= BLK_IRQ_COALESCE_BATCH {
                let old = st.notify_from;
                st.notify_from = st.ring.next_used;
                st.pending = 0;
                st.ring.should_notify_since(mem, old)
            } else {
                false
            }
        };
        if should_notify {
            self.interrupt.notify_queue(self.queue_idx);
        }
    }

    /// Immediately signal any pending used-ring entries (called before dispatching a blocking
    /// `VIRTIO_BLK_T_FLUSH` or when a batch finishes).
    fn flush_pending_irq(&self, mem: &GuestMemory) {
        let should_notify = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pending == 0 {
                false
            } else {
                let old = st.notify_from;
                st.notify_from = st.ring.next_used;
                st.pending = 0;
                st.ring.should_notify_since(mem, old)
            }
        };
        if should_notify {
            self.interrupt.notify_queue(self.queue_idx);
        }
    }
}

// ---------------------------------------------------------------------------
// Pool Job Definition & Executor
// ---------------------------------------------------------------------------

enum BlkJobOp {
    // The dispatcher resolves these pointers. Carry the guard with them until
    // the pool finishes the I/O or drops an unsubmitted job.
    Read { offset: u64, total: u32, slices: InlineSlices<SendMutPtr>, dma: DmaGuard<'static> },
    Write { offset: u64, total: u32, slices: InlineSlices<SendConstPtr>, dma: DmaGuard<'static> },
    Flush,
    Discard { ranges: [(u64, u64); MAX_DISCARD_SEG as usize], count: usize },
    WriteZeroes { raw: [u8; MAX_DISCARD_PAYLOAD_BYTES], total_bytes: usize },
}

pub(super) struct BlkIoJob {
    head: u16,
    status_gpa: u64,
    is_fast: bool,
    op: BlkJobOp,
    used_sink: Arc<BlkUsedSink>,
    backend: Arc<dyn BlockBackend>,
    mem: Arc<GuestMemory>,
    counters: Arc<IoCounters>,
}

pub(super) fn create_blk_pool(serial: &str) -> Arc<BoundedIoPool<BlkIoJob, ()>> {
    let prefix = format!("blk-{serial}");
    Arc::new(BoundedIoPool::new(prefix, || (), execute_blk_job))
}

fn execute_blk_job(job: BlkIoJob, mut ctx: PoolJobContext, _scratch: &mut ()) {
    let BlkIoJob { head, status_gpa, is_fast, op, used_sink, backend, mem, counters } = job;
    let (status, bytes_written) = match op {
        BlkJobOp::Read { offset, total, mut slices, dma: _dma_guard } => {
            let raw = slices.as_mut_slice();
            let mut stack_ptrs = [(core::ptr::null_mut::<u8>(), 0usize); INLINE_SLICE_CAP];
            let res = if raw.len() <= INLINE_SLICE_CAP {
                for (dst, &(SendMutPtr(p), l)) in stack_ptrs.iter_mut().zip(raw.iter()) {
                    *dst = (p, l);
                }
                // SAFETY: all slices were validated against `GuestMemory` kept alive by `mem`.
                unsafe { backend.readv(offset, &mut stack_ptrs[..raw.len()]) }
            } else {
                let mut vec_ptrs: Vec<(*mut u8, usize)> =
                    raw.iter().map(|&(SendMutPtr(p), l)| (p, l)).collect();
                // SAFETY: all slices were validated against `GuestMemory` kept alive by `mem`.
                unsafe { backend.readv(offset, &mut vec_ptrs) }
            };
            match res {
                Ok(()) => {
                    counters.add_rd(u64::from(total));
                    (VIRTIO_BLK_S_OK, total)
                }
                Err(_) => (VIRTIO_BLK_S_IOERR, 0),
            }
        }
        BlkJobOp::Write { offset, total, slices, dma: _dma_guard } => {
            let raw = slices.as_slice();
            let mut stack_ptrs = [(core::ptr::null::<u8>(), 0usize); INLINE_SLICE_CAP];
            let res = if raw.len() <= INLINE_SLICE_CAP {
                for (dst, &(SendConstPtr(p), l)) in stack_ptrs.iter_mut().zip(raw.iter()) {
                    *dst = (p, l);
                }
                // SAFETY: all slices were validated against `GuestMemory` kept alive by `mem`.
                unsafe { backend.writev(offset, &stack_ptrs[..raw.len()]) }
            } else {
                let vec_ptrs: Vec<(*const u8, usize)> =
                    raw.iter().map(|&(SendConstPtr(p), l)| (p, l)).collect();
                // SAFETY: all slices were validated against `GuestMemory` kept alive by `mem`.
                unsafe { backend.writev(offset, &vec_ptrs) }
            };
            // Release write barrier ticket immediately after host `pwritev` completes.
            ctx.release_write_ticket();
            match res {
                Ok(()) => {
                    counters.add_wr(u64::from(total));
                    (VIRTIO_BLK_S_OK, 0)
                }
                Err(_) => (VIRTIO_BLK_S_IOERR, 0),
            }
        }
        BlkJobOp::Flush => {
            // Wait for every write submitted prior to this FLUSH to finish `pwritev` first.
            ctx.wait_flush_barrier();
            match backend.flush() {
                Ok(()) => (VIRTIO_BLK_S_OK, 0),
                Err(_) => (VIRTIO_BLK_S_IOERR, 0),
            }
        }
        BlkJobOp::Discard { ranges, count } => {
            let mut st = VIRTIO_BLK_S_OK;
            for &(start_sec, end_sec) in &ranges[..count] {
                let off = start_sec * SECTOR_SIZE;
                let len = (end_sec - start_sec) * SECTOR_SIZE;
                if backend.discard(off, len).is_err() {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
            }
            ctx.release_write_ticket();
            (st, 0)
        }
        BlkJobOp::WriteZeroes { raw, total_bytes } => {
            let mut st = VIRTIO_BLK_S_OK;
            for seg in raw[..total_bytes].as_chunks::<16>().0 {
                let seg_sector = u64::from_le_bytes(seg[0..8].try_into().unwrap());
                let seg_num_sectors = u32::from_le_bytes(seg[8..12].try_into().unwrap());
                let seg_flags = u32::from_le_bytes(seg[12..16].try_into().unwrap());
                let off = seg_sector * SECTOR_SIZE;
                let len = u64::from(seg_num_sectors) * SECTOR_SIZE;
                if backend.write_zeroes(off, len, (seg_flags & 1) != 0).is_err() {
                    st = VIRTIO_BLK_S_IOERR;
                    break;
                }
            }
            ctx.release_write_ticket();
            (st, 0)
        }
    };

    let _ = mem.write_bytes(status_gpa, &[status]);
    used_sink.complete_async(&mem, head, bytes_written.saturating_add(1), is_fast);
}

// ---------------------------------------------------------------------------
// Per-Queue Dispatcher Loop (Zero-Hop QD1 Fast Path + Parallel Pool Burst Path)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn blk_queue_worker(
    queue_idx: u16,
    mut queue: Virtqueue,
    limits: DataLimits,
    wake: Arc<QueueWake>,
    backend: Arc<dyn BlockBackend>,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    counters: Arc<IoCounters>,
    pool: Arc<BoundedIoPool<BlkIoJob, ()>>,
) {
    let used_sink = Arc::new(BlkUsedSink::new(queue_idx, queue.used_ring_writer(), interrupt));
    let queue_inflight = Arc::new(QueueInflight::new());
    let mut scratch = BlkScratch::new();
    let batch_limit = queue.max_batch_size().min(BLK_MAX_DRAIN_BATCH);

    while wake.wait_for_work(&queue, &mem) {
        let avail = queue.avail_count(&mem);
        if avail == 0 {
            continue;
        }

        // Zero-hop synchronous fast path when QD=1 (in_flight == 0 && avail == 1): avoids thread
        // handoff on latency-sensitive reads/writes while offloading blocking FLUSH/DISCARD/ZEROES.
        if avail == 1 && queue_inflight.is_empty() {
            let Some(head) = queue.pop_avail_into(&mem, &mut scratch.descs) else {
                continue;
            };
            match classify_chain(&scratch.descs, &mem) {
                ParsedHeader::Malformed => {}
                ParsedHeader::HeaderIoErr { status_gpa } => {
                    let _ = mem.write_bytes(status_gpa, &[VIRTIO_BLK_S_IOERR]);
                    used_sink.complete_sync(&mem, head, 1, true);
                }
                ParsedHeader::Valid(req) => match req.req_type {
                    VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT | VIRTIO_BLK_T_GET_ID => {
                        let dma = mem.begin_dma();
                        let (status, written, rd_add, wr_add) = execute_sync_req(
                            &req,
                            &scratch.descs,
                            limits,
                            backend.as_ref(),
                            &mem,
                            &mut scratch.rd_slices,
                            &mut scratch.wr_slices,
                        );
                        drop(dma);
                        counters.add_rd(rd_add);
                        counters.add_wr(wr_add);
                        let _ = mem.write_bytes(req.status_gpa, &[status]);
                        used_sink.complete_sync(&mem, head, written.saturating_add(1), true);
                    }
                    VIRTIO_BLK_T_FLUSH | VIRTIO_BLK_T_DISCARD | VIRTIO_BLK_T_WRITE_ZEROES => {
                        if req.req_type == VIRTIO_BLK_T_FLUSH {
                            used_sink.flush_pending_irq(&mem);
                        }
                        let _ = dispatch_parsed_to_pool(
                            head,
                            &req,
                            &scratch.descs,
                            limits,
                            &mut scratch.rd_slices,
                            &mut scratch.wr_slices,
                            &used_sink,
                            &backend,
                            &mem,
                            &counters,
                            &pool,
                            &queue_inflight,
                            &wake,
                        );
                    }
                    _ => {
                        let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_UNSUPP]);
                        used_sink.complete_sync(&mem, head, 1, true);
                    }
                },
            }
            continue;
        }

        // Parallel burst path (avail > 1 or prior async work still in flight).
        used_sink.begin_fast_batch();
        let mut processed = 0u32;
        let mut sync_completed = false;
        while processed < batch_limit && !wake.is_stopped() {
            let Some(head) = queue.pop_avail_into(&mem, &mut scratch.descs) else {
                break;
            };
            processed += 1;

            match classify_chain(&scratch.descs, &mem) {
                ParsedHeader::Malformed => {}
                ParsedHeader::HeaderIoErr { status_gpa } => {
                    let _ = mem.write_bytes(status_gpa, &[VIRTIO_BLK_S_IOERR]);
                    used_sink.complete_sync(&mem, head, 1, false);
                    sync_completed = true;
                }
                ParsedHeader::Valid(req) => match req.req_type {
                    VIRTIO_BLK_T_GET_ID => {
                        let data_descs = &scratch.descs[req.data_start_idx..scratch.descs.len() - 1];
                        let (status, written) =
                            handle_blk_get_id(data_descs, req.first_data_skip, backend.as_ref(), &mem);
                        let _ = mem.write_bytes(req.status_gpa, &[status]);
                        used_sink.complete_sync(&mem, head, written.saturating_add(1), false);
                        sync_completed = true;
                    }
                    VIRTIO_BLK_T_IN
                    | VIRTIO_BLK_T_OUT
                    | VIRTIO_BLK_T_FLUSH
                    | VIRTIO_BLK_T_DISCARD
                    | VIRTIO_BLK_T_WRITE_ZEROES => {
                        if req.req_type == VIRTIO_BLK_T_FLUSH {
                            // Flush preceding fast completions so they never wait behind the barrier.
                            used_sink.flush_pending_irq(&mem);
                            sync_completed = false;
                        }
                        match dispatch_parsed_to_pool(
                            head,
                            &req,
                            &scratch.descs,
                            limits,
                            &mut scratch.rd_slices,
                            &mut scratch.wr_slices,
                            &used_sink,
                            &backend,
                            &mem,
                            &counters,
                            &pool,
                            &queue_inflight,
                            &wake,
                        ) {
                            DispatchResult::Enqueued => {}
                            DispatchResult::CompletedSync => sync_completed = true,
                            DispatchResult::Stopped => break,
                        }
                    }
                    _ => {
                        let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_UNSUPP]);
                        used_sink.complete_sync(&mem, head, 1, false);
                        sync_completed = true;
                    }
                },
            }
        }
        used_sink.end_fast_batch(&mem);
        if sync_completed {
            used_sink.flush_pending_irq(&mem);
        }
    }

    // Drain every in-flight pool job for this virtqueue before returning from reset/drop.
    queue_inflight.wait_all_done();
    used_sink.flush_pending_irq(&mem);
}

enum DispatchResult {
    Enqueued,
    CompletedSync,
    Stopped,
}

#[allow(clippy::too_many_arguments)]
fn dispatch_parsed_to_pool(
    head: u16,
    req: &ValidReqHeader,
    descs: &[Descriptor],
    limits: DataLimits,
    rd_slices: &mut Vec<(*mut u8, usize)>,
    wr_slices: &mut Vec<(*const u8, usize)>,
    used_sink: &Arc<BlkUsedSink>,
    backend: &Arc<dyn BlockBackend>,
    mem: &Arc<GuestMemory>,
    counters: &Arc<IoCounters>,
    pool: &Arc<BoundedIoPool<BlkIoJob, ()>>,
    queue_inflight: &Arc<QueueInflight>,
    wake: &Arc<QueueWake>,
) -> DispatchResult {
    let data_descs = &descs[req.data_start_idx..descs.len() - 1];
    let (op, kind, is_fast) = match req.req_type {
        VIRTIO_BLK_T_IN => {
            let dma = mem.begin_owned_dma();
            let Some((offset, total)) = resolve_coalesced_in_slices(
                req.sector,
                data_descs,
                req.first_data_skip,
                limits,
                backend.as_ref(),
                mem,
                rd_slices,
            ) else {
                let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_IOERR]);
                used_sink.complete_sync(mem, head, 1, false);
                return DispatchResult::CompletedSync;
            };
            let slices = if rd_slices.len() <= INLINE_SLICE_CAP {
                let mut send_buf = [(SendMutPtr(core::ptr::null_mut()), 0usize); INLINE_SLICE_CAP];
                for (dst, &(p, l)) in send_buf.iter_mut().zip(rd_slices.iter()) {
                    *dst = (SendMutPtr(p), l);
                }
                InlineSlices::Inline { buf: send_buf, len: rd_slices.len() as u8 }
            } else {
                InlineSlices::Overflow(rd_slices.iter().map(|&(p, l)| (SendMutPtr(p), l)).collect())
            };
            (BlkJobOp::Read { offset, total: total as u32, slices, dma }, JobKind::Read, true)
        }
        VIRTIO_BLK_T_OUT => {
            let dma = mem.begin_owned_dma();
            let Some((offset, total)) = resolve_coalesced_out_slices(
                req.sector,
                data_descs,
                req.first_data_skip,
                limits,
                backend.as_ref(),
                mem,
                wr_slices,
            ) else {
                let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_IOERR]);
                used_sink.complete_sync(mem, head, 1, false);
                return DispatchResult::CompletedSync;
            };
            let slices = if wr_slices.len() <= INLINE_SLICE_CAP {
                let mut send_buf = [(SendConstPtr(core::ptr::null()), 0usize); INLINE_SLICE_CAP];
                for (dst, &(p, l)) in send_buf.iter_mut().zip(wr_slices.iter()) {
                    *dst = (SendConstPtr(p), l);
                }
                InlineSlices::Inline { buf: send_buf, len: wr_slices.len() as u8 }
            } else {
                InlineSlices::Overflow(wr_slices.iter().map(|&(p, l)| (SendConstPtr(p), l)).collect())
            };
            (BlkJobOp::Write { offset, total: total as u32, slices, dma }, JobKind::Write, true)
        }
        VIRTIO_BLK_T_FLUSH => (BlkJobOp::Flush, JobKind::Flush, false),
        VIRTIO_BLK_T_DISCARD => {
            let Some((raw, total_bytes)) =
                parse_and_validate_discard_payload(data_descs, req.first_data_skip, backend.as_ref(), mem)
            else {
                let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_IOERR]);
                used_sink.complete_sync(mem, head, 1, false);
                return DispatchResult::CompletedSync;
            };
            let (ranges, count) = coalesce_discard_segments(&raw[..total_bytes]);
            (BlkJobOp::Discard { ranges, count }, JobKind::Write, false)
        }
        VIRTIO_BLK_T_WRITE_ZEROES => {
            let Some((raw, total_bytes)) =
                parse_and_validate_discard_payload(data_descs, req.first_data_skip, backend.as_ref(), mem)
            else {
                let _ = mem.write_bytes(req.status_gpa, &[VIRTIO_BLK_S_IOERR]);
                used_sink.complete_sync(mem, head, 1, false);
                return DispatchResult::CompletedSync;
            };
            (BlkJobOp::WriteZeroes { raw, total_bytes }, JobKind::Write, false)
        }
        _ => unreachable!(),
    };

    if is_fast {
        used_sink.begin_fast_op();
    }
    let job = BlkIoJob {
        head,
        status_gpa: req.status_gpa,
        is_fast,
        op,
        used_sink: Arc::clone(used_sink),
        backend: Arc::clone(backend),
        mem: Arc::clone(mem),
        counters: Arc::clone(counters),
    };
    match pool.submit(job, kind, Arc::clone(queue_inflight), &wake.stop) {
        SubmitOutcome::Accepted => DispatchResult::Enqueued,
        SubmitOutcome::Stopped(_job) => {
            if is_fast {
                used_sink.cancel_fast_op(mem);
            }
            DispatchResult::Stopped
        }
    }
}
