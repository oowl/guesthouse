// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NVMe PRP1/PRP2/chained-PRP-list walker, zero-hop QD=1 fast path, controller-shared bounded
//! parallel I/O worker pool dispatch, DSM range coalescing, and NVM I/O command execution.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use super::queues::{CompletionQueue, CqSlotReservation, CqePayload, IrqCoordinator, PostCqeOutcome, SqWake};
use super::regs::*;
use crate::mem::GuestMemory;
use crate::virtio::blk::BlockBackend;
use crate::virtio::blk::backend::IoCounters;
use crate::virtio::blk::pool::{BoundedIoPool, JobKind, PoolJobContext, QueueInflight, SubmitOutcome};

/// Maximum SQEs dispatched per burst turn before dropping the coalescing batch guard.
const NVME_DISPATCH_BATCH: u32 = 32;

// ---------------------------------------------------------------------------
// PRP1 / PRP2 / Chained PRP List Walker (Zero-Copy Coalesced Host Slices)
// ---------------------------------------------------------------------------

trait PrpSliceSink {
    fn clear(&mut self);
    fn push_coalesced(&mut self, mem: &GuestMemory, gpa: u64, len: usize) -> Result<(), u16>;
}

impl PrpSliceSink for Vec<(*mut u8, usize)> {
    #[inline]
    fn clear(&mut self) {
        Vec::clear(self);
    }

    #[inline]
    fn push_coalesced(&mut self, mem: &GuestMemory, gpa: u64, len: usize) -> Result<(), u16> {
        if len == 0 {
            return Ok(());
        }
        let Some((ptr, resolved_len)) = mem.resolve_slices(gpa, len) else {
            return Err(NVME_DATA_TRAS_ERROR | NVME_DNR);
        };
        if let Some((last_ptr, last_len)) = self.last_mut() {
            // SAFETY: `last_ptr` and `ptr` both lie within the single contiguous `GuestMemory`
            // mmap, and `last_ptr + last_len` was bounds-checked against `mem.size()`.
            let last_end = unsafe { (*last_ptr).add(*last_len) };
            if last_end == ptr {
                *last_len += resolved_len;
                return Ok(());
            }
        }
        self.push((ptr, resolved_len));
        Ok(())
    }
}

impl PrpSliceSink for Vec<(*const u8, usize)> {
    #[inline]
    fn clear(&mut self) {
        Vec::clear(self);
    }

    #[inline]
    fn push_coalesced(&mut self, mem: &GuestMemory, gpa: u64, len: usize) -> Result<(), u16> {
        if len == 0 {
            return Ok(());
        }
        let Some((ptr, resolved_len)) = mem.resolve_slices(gpa, len) else {
            return Err(NVME_DATA_TRAS_ERROR | NVME_DNR);
        };
        let cptr = ptr.cast_const();
        if let Some((last_ptr, last_len)) = self.last_mut() {
            // SAFETY: `last_ptr` and `cptr` both lie within the single contiguous `GuestMemory`
            // mmap, and `last_ptr + last_len` was bounds-checked against `mem.size()`.
            let last_end = unsafe { (*last_ptr).add(*last_len) };
            if last_end == cptr {
                *last_len += resolved_len;
                return Ok(());
            }
        }
        self.push((cptr, resolved_len));
        Ok(())
    }
}

/// Reusable per-I/O-worker PRP scratch buffers eliminating per-command heap allocations and
/// redundant `*mut` -> `*const` slice copies (`PERF-12`).
pub(super) struct IoScratch {
    rd_slices: Vec<(*mut u8, usize)>,
    wr_slices: Vec<(*const u8, usize)>,
    raw_list: Vec<u8>,
}

impl IoScratch {
    pub(super) fn new() -> Self {
        Self {
            rd_slices: Vec::with_capacity(64),
            wr_slices: Vec::with_capacity(64),
            raw_list: Vec::with_capacity(4096),
        }
    }
}

/// Walk NVMe PRP1 / PRP2 / chained PRP lists for `total_len` bytes using controller `page_size`,
/// populating `slices` with validated, coalesced zero-copy host RAM slices while reusing `raw_list`.
fn walk_prp_into<S: PrpSliceSink>(
    mem: &GuestMemory,
    page_size: u64,
    prp1: u64,
    prp2: u64,
    total_len: usize,
    slices: &mut S,
    raw_list: &mut Vec<u8>,
) -> Result<(), u16> {
    slices.clear();
    if total_len == 0 {
        return Ok(());
    }
    if total_len > NVME_MAX_TRANSFER_BYTES {
        return Err(NVME_INVALID_FIELD | NVME_DNR);
    }

    let page_mask = page_size - 1;
    let first_off = prp1 & page_mask;
    let first_len = ((page_size - first_off) as usize).min(total_len);

    slices.push_coalesced(mem, prp1, first_len)?;
    let mut remaining = total_len - first_len;
    if remaining == 0 {
        return Ok(());
    }

    if remaining <= page_size as usize {
        if (prp2 & page_mask) != 0 {
            return Err(NVME_INVALID_PRP_OFFSET | NVME_DNR);
        }
        slices.push_coalesced(mem, prp2, remaining)?;
        return Ok(());
    }

    // `prp2` points to a PRP list in guest RAM (may start at an 8-byte aligned offset in a page).
    if (prp2 & 0x7) != 0 {
        return Err(NVME_INVALID_PRP_OFFSET | NVME_DNR);
    }

    let mut list_gpa = prp2;
    let max_chain_pages = (NVME_MAX_TRANSFER_BYTES as u64 / page_size) + 4;
    let mut chain_pages = 0u64;

    while remaining > 0 {
        chain_pages += 1;
        if chain_pages > max_chain_pages {
            return Err(NVME_DATA_TRAS_ERROR | NVME_DNR);
        }

        let off_in_page = list_gpa & page_mask;
        let avail_entries = ((page_size - off_in_page) / 8) as usize;
        if avail_entries == 0 {
            return Err(NVME_INVALID_PRP_OFFSET | NVME_DNR);
        }

        let pages_needed = (remaining as u64).div_ceil(page_size) as usize;
        let to_read = avail_entries.min(pages_needed);
        let read_bytes = to_read * 8;
        raw_list.resize(read_bytes, 0);
        if mem.read_bytes(list_gpa, raw_list).is_none() {
            return Err(NVME_DATA_TRAS_ERROR | NVME_DNR);
        }

        let mut chained = false;
        for i in 0..to_read {
            let entry = u64::from_le_bytes(raw_list[i * 8..(i + 1) * 8].try_into().unwrap());
            // The final 8-byte slot of a PRP list page chains to the next PRP list page whenever
            // more than one page of data remains.
            if i == avail_entries - 1 && remaining > page_size as usize {
                if (entry & page_mask) != 0 {
                    return Err(NVME_INVALID_PRP_OFFSET | NVME_DNR);
                }
                list_gpa = entry;
                chained = true;
                break;
            }
            if (entry & page_mask) != 0 {
                return Err(NVME_INVALID_PRP_OFFSET | NVME_DNR);
            }
            let chunk = remaining.min(page_size as usize);
            slices.push_coalesced(mem, entry, chunk)?;
            remaining -= chunk;
            if remaining == 0 {
                break;
            }
        }

        if remaining > 0 && !chained {
            return Err(NVME_DATA_TRAS_ERROR | NVME_DNR);
        }
    }

    Ok(())
}

/// Walk NVMe PRP1 / PRP2 / chained PRP lists for `total_len` bytes using controller `page_size`,
/// returning validated, coalesced zero-copy host RAM slices (used on Admin paths).
fn walk_prp(
    mem: &GuestMemory,
    page_size: u64,
    prp1: u64,
    prp2: u64,
    total_len: usize,
) -> Result<Vec<(*mut u8, usize)>, u16> {
    let est_pages = (total_len / page_size as usize).saturating_add(2);
    let mut slices = Vec::with_capacity(est_pages.min(64));
    let mut raw_list = Vec::new();
    walk_prp_into(mem, page_size, prp1, prp2, total_len, &mut slices, &mut raw_list)?;
    Ok(slices)
}

/// Copy host bytes into concurrently guest-accessible RAM using aligned volatile writes.
///
/// # Safety
/// `dst` must be valid for `src.len()` writable bytes inside `GuestMemory`.
unsafe fn volatile_copy_to_guest(src: &[u8], dst: *mut u8) {
    let mut i = 0usize;
    let len = src.len();
    while i < len && !dst.wrapping_add(i).addr().is_multiple_of(8) {
        // SAFETY: `i < len`, `dst + i` is within bounds.
        unsafe { core::ptr::write_volatile(dst.add(i), src[i]) };
        i += 1;
    }
    while i + 8 <= len {
        let word = u64::from_ne_bytes(src[i..i + 8].try_into().unwrap());
        // SAFETY: `dst + i` is 8-byte aligned and `i + 8 <= len`.
        unsafe { core::ptr::write_volatile(dst.add(i).cast::<u64>(), word) };
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len`, `dst + i` is within bounds.
        unsafe { core::ptr::write_volatile(dst.add(i), src[i]) };
        i += 1;
    }
}

/// Zero concurrently guest-accessible RAM using aligned volatile writes.
///
/// # Safety
/// `dst` must be valid for `len` writable bytes inside `GuestMemory`.
unsafe fn volatile_zero_guest(dst: *mut u8, len: usize) {
    let mut i = 0usize;
    while i < len && !dst.wrapping_add(i).addr().is_multiple_of(8) {
        // SAFETY: `i < len`, `dst + i` is within bounds.
        unsafe { core::ptr::write_volatile(dst.add(i), 0) };
        i += 1;
    }
    while i + 8 <= len {
        // SAFETY: `dst + i` is 8-byte aligned and `i + 8 <= len`.
        unsafe { core::ptr::write_volatile(dst.add(i).cast::<u64>(), 0u64) };
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len`, `dst + i` is within bounds.
        unsafe { core::ptr::write_volatile(dst.add(i), 0) };
        i += 1;
    }
}

/// Copy concurrently guest-accessible RAM into a private host buffer using aligned volatile reads.
///
/// # Safety
/// `src` must be valid for `dst.len()` readable bytes inside `GuestMemory`.
unsafe fn volatile_copy_from_guest(src: *const u8, dst: &mut [u8]) {
    let mut i = 0usize;
    let len = dst.len();
    while i < len && !src.wrapping_add(i).addr().is_multiple_of(8) {
        // SAFETY: `i < len`, `src + i` is within bounds.
        dst[i] = unsafe { core::ptr::read_volatile(src.add(i)) };
        i += 1;
    }
    while i + 8 <= len {
        // SAFETY: `src + i` is 8-byte aligned and `i + 8 <= len`.
        let word = unsafe { core::ptr::read_volatile(src.add(i).cast::<u64>()) };
        dst[i..i + 8].copy_from_slice(&word.to_ne_bytes());
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len`, `src + i` is within bounds.
        dst[i] = unsafe { core::ptr::read_volatile(src.add(i)) };
        i += 1;
    }
}

pub(super) fn prp_copy_to_guest(
    mem: &GuestMemory,
    page_size: u64,
    prp1: u64,
    prp2: u64,
    src: &[u8],
) -> Result<(), u16> {
    let _dma_guard = mem.begin_dma();
    let slices = walk_prp(mem, page_size, prp1, prp2, src.len())?;
    let mut off = 0usize;
    for (dst, len) in slices {
        // SAFETY: `walk_prp` validated every `(dst, len)` slice against `GuestMemory`, and `src`
        // is host stack/heap memory of total length `sum(len)`.
        unsafe {
            volatile_copy_to_guest(&src[off..off + len], dst);
        }
        off += len;
    }
    Ok(())
}

/// Copy `src` starting at log-page byte offset `lpo` into guest PRP buffers covering `total_len`
/// bytes, zero-filling all bytes beyond `src` without allocating a `total_len` host staging Vec.
pub(super) fn prp_copy_sparse_to_guest(
    mem: &GuestMemory,
    page_size: u64,
    prp1: u64,
    prp2: u64,
    total_len: usize,
    src: &[u8],
    lpo: u64,
) -> Result<(), u16> {
    let _dma_guard = mem.begin_dma();
    let slices = walk_prp(mem, page_size, prp1, prp2, total_len)?;
    let mut pos = 0usize;
    for (dst, len) in slices {
        let mut written = 0usize;
        if let Some(src_off) = usize::try_from(lpo).ok().and_then(|base| base.checked_add(pos))
            && src_off < src.len()
        {
            let copy_len = (src.len() - src_off).min(len);
            // SAFETY: `walk_prp` validated `(dst, len)` against `GuestMemory`.
            unsafe {
                volatile_copy_to_guest(&src[src_off..src_off + copy_len], dst);
            }
            written = copy_len;
        }
        if written < len {
            // SAFETY: `walk_prp` validated `(dst, len)` against `GuestMemory` and `written < len`.
            unsafe {
                volatile_zero_guest(dst.add(written), len - written);
            }
        }
        pos += len;
    }
    Ok(())
}

/// Zero-allocation guest PRP copy reusing caller-supplied scratch buffers (`PERF-15`).
fn prp_copy_from_guest_with_scratch(
    mem: &GuestMemory,
    page_size: u64,
    prp1: u64,
    prp2: u64,
    dst: &mut [u8],
    slices: &mut Vec<(*mut u8, usize)>,
    raw_list: &mut Vec<u8>,
) -> Result<(), u16> {
    let _dma_guard = mem.begin_dma();
    walk_prp_into(mem, page_size, prp1, prp2, dst.len(), slices, raw_list)?;
    let mut off = 0usize;
    for &(src, len) in slices.iter() {
        // SAFETY: `walk_prp_into` validated every `(src, len)` slice against `GuestMemory`, and
        // `dst` is host memory of total length `sum(len)`.
        unsafe {
            volatile_copy_from_guest(src.cast_const(), &mut dst[off..off + len]);
        }
        off += len;
    }
    Ok(())
}

/// Sort and coalesce adjacent or overlapping half-open LBA intervals `[start, end)` in place,
/// returning the number of maximal disjoint intervals retained at the front of `ranges` (`PERF-15`).
pub(super) fn coalesce_lba_ranges(ranges: &mut [(u64, u64)]) -> usize {
    if ranges.len() <= 1 {
        return ranges.len();
    }
    ranges.sort_unstable_by_key(|r| r.0);
    let mut out = 0usize;
    for i in 1..ranges.len() {
        if ranges[i].0 <= ranges[out].1 {
            ranges[out].1 = ranges[out].1.max(ranges[i].1);
        } else {
            out += 1;
            ranges[out] = ranges[i];
        }
    }
    out + 1
}

// ---------------------------------------------------------------------------
// Controller-Shared Bounded Parallel I/O Worker Pool (`PERF-01`)
// ---------------------------------------------------------------------------

pub(super) struct NvmeIoJob {
    cmd: NvmeCmd,
    sqid: u16,
    page_size: u64,
    is_fast: bool,
    slot: CqSlotReservation,
    sq_head_atomic: Arc<AtomicU16>,
    cq: Arc<CompletionQueue>,
    backend: Arc<dyn BlockBackend>,
    mem: Arc<GuestMemory>,
    irq: Arc<IrqCoordinator>,
    counters: Arc<IoCounters>,
    vwc_enabled: Arc<AtomicBool>,
}

pub(super) fn create_nvme_pool(serial: &str) -> Arc<BoundedIoPool<NvmeIoJob, IoScratch>> {
    let prefix = format!("nvme-{serial}");
    Arc::new(BoundedIoPool::new(prefix, IoScratch::new, execute_nvme_pool_job))
}

fn execute_nvme_pool_job(job: NvmeIoJob, mut ctx: PoolJobContext, scratch: &mut IoScratch) {
    let NvmeIoJob {
        cmd,
        sqid,
        page_size,
        is_fast,
        slot,
        sq_head_atomic,
        cq,
        backend,
        mem,
        irq,
        counters,
        vwc_enabled,
    } = job;

    let vwc = vwc_enabled.load(Ordering::Acquire);
    let (dw0, status, rd_add, wr_add) =
        execute_io_cmd_inner(&cmd, page_size, backend.as_ref(), &mem, vwc, scratch, Some(&mut ctx));
    counters.add_rd(rd_add);
    counters.add_wr(wr_add);
    cq.post_reserved_cqe_io(slot, &mem, &sq_head_atomic, sqid, cmd.cid, dw0, status, &irq, is_fast);
    // `cq`, `slot`, `sq_head_atomic`, and `ctx` drop here BEFORE the pool signals `sq_inflight.finish()`.
}

#[inline]
fn is_fast_rw_cmd(cmd: &NvmeCmd, backend: &dyn BlockBackend, vwc_enabled: &AtomicBool) -> bool {
    match cmd.opcode {
        IO_READ => true,
        IO_WRITE => {
            let fua = (cmd.dw12 & (1 << 30)) != 0;
            !fua && (!backend.writeback() || vwc_enabled.load(Ordering::Acquire))
        }
        _ => false,
    }
}

#[inline]
fn classify_nvme_job(cmd: &NvmeCmd, backend: &dyn BlockBackend, vwc_enabled: &AtomicBool) -> (JobKind, bool) {
    match cmd.opcode {
        IO_FLUSH => (JobKind::Flush, false),
        IO_WRITE => {
            let fua = (cmd.dw12 & (1 << 30)) != 0;
            let fast = !fua && (!backend.writeback() || vwc_enabled.load(Ordering::Acquire));
            (JobKind::Write, fast)
        }
        IO_WRITE_ZEROES | IO_DATASET_MANAGEMENT => (JobKind::Write, false),
        _ => (JobKind::Read, true),
    }
}

// ---------------------------------------------------------------------------
// Per-I/O-SQ Dispatcher Thread (QD=1 Zero-Hop Fast Path + Parallel Pool)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn io_sq_worker(
    sqid: u16,
    base_gpa: u64,
    size: u16,
    page_size: u64,
    wake: Arc<SqWake>,
    cq: Arc<CompletionQueue>,
    backend: Arc<dyn BlockBackend>,
    mem: Arc<GuestMemory>,
    irq: Arc<IrqCoordinator>,
    counters: Arc<IoCounters>,
    vwc_enabled: Arc<AtomicBool>,
    io_pool: Arc<BoundedIoPool<NvmeIoJob, IoScratch>>,
) {
    let mut head = 0u16;
    let sq_head_atomic = Arc::new(AtomicU16::new(0));
    let sq_inflight = Arc::new(QueueInflight::new());
    let mut scratch = IoScratch::new();

    'queue: while let Some(mut tail) = wake.wait_for_work(head) {
        while head != tail && !wake.is_stopped() {
            let avail = if tail >= head { tail - head } else { size - head + tail };
            let Some(first_cmd) = read_nvme_cmd_no_fence(&mem, base_gpa, head) else {
                // It stays the next one, and this would look at it again and again. So the queue rests until
                // the driver deletes it or resets the controller.
                break 'queue;
            };
            let next_head = (head + 1) % size;

            // Zero-hop synchronous fast path for QD=1 regular read/write (`PERF-01`).
            if avail == 1
                && sq_inflight.is_empty()
                && is_fast_rw_cmd(&first_cmd, backend.as_ref(), &vwc_enabled)
            {
                head = next_head;
                sq_head_atomic.store(head, Ordering::Release);
                let vwc = vwc_enabled.load(Ordering::Acquire);
                let (dw0, status, rd_add, wr_add) = execute_io_cmd_inner(
                    &first_cmd,
                    page_size,
                    backend.as_ref(),
                    &mem,
                    vwc,
                    &mut scratch,
                    None,
                );
                counters.add_rd(rd_add);
                counters.add_wr(wr_add);
                if matches!(
                    cq.post_cqe_io_sync(
                        &mem,
                        CqePayload { sq_head: head, sq_id: sqid, cid: first_cmd.cid, dw0, status },
                        &irq,
                        &wake,
                    ),
                    PostCqeOutcome::Closed
                ) {
                    break;
                }
                tail = wake.tail.load(Ordering::Acquire);
                continue;
            }

            // Burst (`avail > 1`) or blocking command (`FLUSH`/`DSM`/`WRITE_ZEROES`/FUA):
            // dispatch onto the controller-shared bounded parallel I/O pool.
            cq.begin_fast_batch();
            let mut dispatched = 0u32;
            let mut pending_cmd = Some((first_cmd, next_head));

            while dispatched < NVME_DISPATCH_BATCH && !wake.is_stopped() {
                let (cmd, adv_head) = match pending_cmd.take() {
                    Some(pair) => pair,
                    None => {
                        if head == tail {
                            tail = wake.tail.load(Ordering::Acquire);
                            if head == tail {
                                break;
                            }
                        }
                        let Some(c) = read_nvme_cmd_no_fence(&mem, base_gpa, head) else {
                            break;
                        };
                        (c, (head + 1) % size)
                    }
                };

                // Reserve a CQ slot before consuming the SQE so pool workers never block on CQ
                // backpressure or starve sibling SQs.
                let Some(slot) = cq.reserve_slot(&irq, &wake) else {
                    break;
                };

                // Per NVMe 1.4, SQHD advances monotonically once the controller consumes the SQE.
                head = adv_head;
                sq_head_atomic.store(head, Ordering::Release);

                let (kind, is_fast) = classify_nvme_job(&cmd, backend.as_ref(), &vwc_enabled);
                if is_fast {
                    cq.begin_fast_op();
                }
                let job = NvmeIoJob {
                    cmd,
                    sqid,
                    page_size,
                    is_fast,
                    slot,
                    sq_head_atomic: Arc::clone(&sq_head_atomic),
                    cq: Arc::clone(&cq),
                    backend: Arc::clone(&backend),
                    mem: Arc::clone(&mem),
                    irq: Arc::clone(&irq),
                    counters: Arc::clone(&counters),
                    vwc_enabled: Arc::clone(&vwc_enabled),
                };
                match io_pool.submit(job, kind, Arc::clone(&sq_inflight), &wake.stop) {
                    SubmitOutcome::Accepted => {
                        dispatched += 1;
                    }
                    SubmitOutcome::Stopped(stopped_job) => {
                        drop(stopped_job);
                        if is_fast {
                            cq.cancel_fast_op(&irq);
                        }
                        break;
                    }
                }
                tail = wake.tail.load(Ordering::Acquire);
            }

            cq.end_fast_batch(&irq);
            tail = wake.tail.load(Ordering::Acquire);
        }
    }

    // Drain every in-flight pool job from this SQ so `delete_sq()` / `reset()` observe zero
    // lingering `Arc<CompletionQueue>` / `Arc<SqWake>` references (`T-PCI-1`).
    sq_inflight.wait_all_done();
    cq.flush_coalesced_irq(&irq);
}

// ---------------------------------------------------------------------------
// NVM I/O Command Execution
// ---------------------------------------------------------------------------

fn execute_io_cmd_inner(
    cmd: &NvmeCmd,
    page_size: u64,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    vwc_enabled: bool,
    scratch: &mut IoScratch,
    pool_ctx: Option<&mut PoolJobContext>,
) -> (u32, u16, u64, u64) {
    match cmd.opcode {
        IO_FLUSH => {
            if cmd.nsid != NVME_NSID_PRIMARY && cmd.nsid != NVME_NSID_BROADCAST {
                return (0, NVME_INVALID_NSID | NVME_DNR, 0, 0);
            }
            if let Some(ctx) = pool_ctx.as_deref() {
                ctx.wait_flush_barrier();
            }
            match backend.flush() {
                Ok(()) => (0, NVME_SUCCESS, 0, 0),
                Err(_) => (0, NVME_WRITE_FAULT | NVME_DNR, 0, 0),
            }
        }
        IO_READ => {
            if cmd.nsid != NVME_NSID_PRIMARY {
                return (0, NVME_INVALID_NSID | NVME_DNR, 0, 0);
            }
            let (offset, byte_len) = match decode_lba_range(cmd, backend) {
                Ok(v) => v,
                Err(st) => return (0, st, 0, 0),
            };
            let _dma_guard = mem.begin_dma();
            if let Err(st) = walk_prp_into(
                mem,
                page_size,
                cmd.prp1,
                cmd.prp2,
                byte_len,
                &mut scratch.rd_slices,
                &mut scratch.raw_list,
            ) {
                return (0, st, 0, 0);
            }
            // SAFETY: every `(ptr, len)` slice was bounds-checked against `GuestMemory`.
            match unsafe { backend.readv(offset, &mut scratch.rd_slices) } {
                Ok(()) => (0, NVME_SUCCESS, byte_len as u64, 0),
                Err(_) => (0, NVME_UNRECOVERED_READ | NVME_DNR, 0, 0),
            }
        }
        IO_WRITE => {
            if cmd.nsid != NVME_NSID_PRIMARY {
                return (0, NVME_INVALID_NSID | NVME_DNR, 0, 0);
            }
            if backend.read_only() {
                return (0, NVME_WRITE_TO_RO | NVME_DNR, 0, 0);
            }
            let (offset, byte_len) = match decode_lba_range(cmd, backend) {
                Ok(v) => v,
                Err(st) => return (0, st, 0, 0),
            };
            let dma = mem.begin_dma();
            if let Err(st) = walk_prp_into(
                mem,
                page_size,
                cmd.prp1,
                cmd.prp2,
                byte_len,
                &mut scratch.wr_slices,
                &mut scratch.raw_list,
            ) {
                return (0, st, 0, 0);
            }
            // SAFETY: every `(ptr, len)` slice was bounds-checked against `GuestMemory`.
            let write_res = unsafe { backend.writev(offset, &scratch.wr_slices) };
            drop(dma);
            // Release write-barrier ticket immediately after host `pwritev` completes and before
            // any FUA/write-through flush so pending barriers can coalesce with this sync.
            if let Some(ctx) = pool_ctx {
                ctx.release_write_ticket();
            }
            match write_res {
                Ok(()) => {
                    let fua = (cmd.dw12 & (1 << 30)) != 0;
                    let need_flush = fua || (backend.writeback() && !vwc_enabled);
                    if need_flush && backend.flush().is_err() {
                        return (0, NVME_WRITE_FAULT | NVME_DNR, 0, 0);
                    }
                    (0, NVME_SUCCESS, 0, byte_len as u64)
                }
                Err(_) => (0, NVME_WRITE_FAULT | NVME_DNR, 0, 0),
            }
        }
        IO_WRITE_ZEROES => {
            if cmd.nsid != NVME_NSID_PRIMARY {
                return (0, NVME_INVALID_NSID | NVME_DNR, 0, 0);
            }
            if backend.read_only() {
                return (0, NVME_WRITE_TO_RO | NVME_DNR, 0, 0);
            }
            let (offset, byte_len) = match decode_lba_range(cmd, backend) {
                Ok(v) => v,
                Err(st) => return (0, st, 0, 0),
            };
            let deac = (cmd.dw12 & (1 << 25)) != 0;
            let fua = (cmd.dw12 & (1 << 30)) != 0;
            let wz_res = backend.write_zeroes(offset, byte_len as u64, deac);
            if let Some(ctx) = pool_ctx {
                ctx.release_write_ticket();
            }
            match wz_res {
                Ok(()) => {
                    let need_flush = fua || (backend.writeback() && !vwc_enabled);
                    if need_flush && backend.flush().is_err() {
                        return (0, NVME_WRITE_FAULT | NVME_DNR, 0, 0);
                    }
                    (0, NVME_SUCCESS, 0, 0)
                }
                Err(_) => (0, NVME_WRITE_FAULT | NVME_DNR, 0, 0),
            }
        }
        IO_DATASET_MANAGEMENT => {
            if cmd.nsid != NVME_NSID_PRIMARY {
                return (0, NVME_INVALID_NSID | NVME_DNR, 0, 0);
            }
            let nr = ((cmd.dw10 & 0xff) as usize) + 1;
            let deallocate = (cmd.dw11 & (1 << 2)) != 0;
            if !deallocate {
                return (0, NVME_SUCCESS, 0, 0);
            }
            if backend.read_only() {
                return (0, NVME_WRITE_TO_RO | NVME_DNR, 0, 0);
            }
            let mut buf = [0u8; 256 * 16];
            let slice = &mut buf[..nr * 16];
            if let Err(st) = prp_copy_from_guest_with_scratch(
                mem,
                page_size,
                cmd.prp1,
                cmd.prp2,
                slice,
                &mut scratch.rd_slices,
                &mut scratch.raw_list,
            ) {
                return (0, st, 0, 0);
            }
            let lba = lba_bytes(backend);
            let total_sectors = backend.capacity_bytes() / lba;
            let mut ranges = [(0u64, 0u64); 256];
            let mut n_ranges = 0usize;
            for chunk in slice.as_chunks::<16>().0 {
                let _cattr = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
                let nlb = u64::from(u32::from_le_bytes(chunk[4..8].try_into().unwrap()));
                let slba = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
                if nlb == 0 {
                    continue;
                }
                let Some(end_lba) = slba.checked_add(nlb) else {
                    continue;
                };
                if end_lba > total_sectors {
                    continue;
                }
                if slba.checked_mul(lba).is_none() || nlb.checked_mul(lba).is_none() {
                    continue;
                }
                ranges[n_ranges] = (slba, end_lba);
                n_ranges += 1;
            }
            let merged = coalesce_lba_ranges(&mut ranges[..n_ranges]);
            let mut status = NVME_SUCCESS;
            for &(start_lba, end_lba) in &ranges[..merged] {
                let offset = start_lba * lba;
                let len = (end_lba - start_lba) * lba;
                if backend.discard(offset, len).is_err() {
                    status = NVME_WRITE_FAULT | NVME_DNR;
                    break;
                }
            }
            if let Some(ctx) = pool_ctx {
                ctx.release_write_ticket();
            }
            (0, status, 0, 0)
        }
        _ => (0, NVME_INVALID_OPCODE | NVME_DNR, 0, 0),
    }
}

#[cfg(test)]
pub(super) fn execute_io_cmd(
    cmd: &NvmeCmd,
    page_size: u64,
    backend: &dyn BlockBackend,
    mem: &GuestMemory,
    rd_bytes: &std::sync::atomic::AtomicU64,
    wr_bytes: &std::sync::atomic::AtomicU64,
    scratch: &mut IoScratch,
) -> (u32, u16) {
    let (dw0, status, rd_add, wr_add) =
        execute_io_cmd_inner(cmd, page_size, backend, mem, backend.writeback(), scratch, None);
    if rd_add > 0 {
        rd_bytes.fetch_add(rd_add, Ordering::Relaxed);
    }
    if wr_add > 0 {
        wr_bytes.fetch_add(wr_add, Ordering::Relaxed);
    }
    (dw0, status)
}

fn decode_lba_range(cmd: &NvmeCmd, backend: &dyn BlockBackend) -> Result<(u64, usize), u16> {
    let lba = lba_bytes(backend);
    let total_sectors = backend.capacity_bytes() / lba;
    let slba = (u64::from(cmd.dw11) << 32) | u64::from(cmd.dw10);
    let nlb = u64::from(cmd.dw12 & 0xffff) + 1;
    if slba.checked_add(nlb).is_none_or(|end| end > total_sectors) {
        return Err(NVME_LBA_RANGE | NVME_DNR);
    }
    let offset = slba.checked_mul(lba).ok_or(NVME_LBA_RANGE | NVME_DNR)?;
    let byte_len_u64 = nlb.checked_mul(lba).ok_or(NVME_LBA_RANGE | NVME_DNR)?;
    let byte_len = usize::try_from(byte_len_u64).map_err(|_| NVME_INVALID_FIELD | NVME_DNR)?;
    Ok((offset, byte_len))
}
