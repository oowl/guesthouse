// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Synchronous block requests on independently checked-out Linux io_uring queues.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use io_uring::register::Restriction;
use io_uring::{IoUring, opcode, squeue, types};

use super::{BlockBackend, BlockFlushMode, Flushed, check_range, checked_len, transfer, write_zeroes_at};
use crate::virtio::blk::backend::CacheLinePadded;

const RING_ENTRIES: u32 = 64;
const MAX_RINGS: usize = 8;
const BLOCK_SIZE: u64 = 4096;

/// Create a single `io_uring` instance locked strictly to `{Readv, Writev, Fsync, Fallocate}`
/// before it is ever enabled (`IORING_SETUP_R_DISABLED` + `IORING_REGISTER_RESTRICTIONS` +
/// `IORING_REGISTER_ENABLE_RINGS`).
///
/// Fails closed if the host kernel lacks restriction support so callers fall back to
/// `preadv`/`pwritev` rather than leaving an unrestricted ring active.
pub(super) fn new_restricted_ring() -> io::Result<IoUring> {
    let ring = IoUring::builder().setup_r_disabled().build(RING_ENTRIES)?;
    let mut restrictions = [
        Restriction::sqe_op(opcode::Readv::CODE),
        Restriction::sqe_op(opcode::Writev::CODE),
        Restriction::sqe_op(opcode::Fsync::CODE),
        Restriction::sqe_op(opcode::Fallocate::CODE),
    ];
    ring.submitter().register_restrictions(&mut restrictions)?;
    ring.submitter().register_enable_rings()?;
    Ok(ring)
}

pub(super) fn try_setup() -> io::Result<Option<IoUring>> {
    match new_restricted_ring() {
        Ok(ring) => Ok(Some(ring)),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(
                    libc::ENOSYS
                        | libc::EPERM
                        | libc::EACCES
                        | libc::ENOMEM
                        | libc::EINVAL
                        | libc::EOPNOTSUPP
                )
            ) =>
        {
            eprintln!("guesthouse-vmm: restricted io_uring unavailable ({err}), using preadv/pwritev");
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

struct PoolState {
    idle: Vec<IoUring>,
    live: usize,
}

struct RingPool {
    state: Mutex<PoolState>,
    available: Condvar,
}

struct CheckoutGuard<'a> {
    pool: &'a RingPool,
    ring: Option<IoUring>,
}

impl CheckoutGuard<'_> {
    fn ring_mut(&mut self) -> Option<&mut IoUring> {
        self.ring.as_mut()
    }

    /// Retire an unusable ring slot immediately so waiting threads wake up and
    /// `Drop` does not double-decrement `live`.
    fn retire(&mut self) {
        if let Some(ring) = self.ring.take() {
            drop(ring);
            let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            state.live = state.live.saturating_sub(1);
            self.pool.available.notify_all();
        }
    }
}

impl Drop for CheckoutGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut ring) = self.ring.take() {
            let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            if ring.submission().is_empty() {
                state.idle.push(ring);
                self.pool.available.notify_one();
            } else {
                // An unsubmitted SQE was left in the submission queue (enter failed prior to
                // kernel consumption or the operation panicked mid-submit). Retire this slot
                // without calling `io_uring_setup` post-jail so stale pointers are never replayed.
                drop(ring);
                state.live = state.live.saturating_sub(1);
                self.pool.available.notify_all();
            }
        }
    }
}

impl RingPool {
    /// Pre-allocate up to `MAX_RINGS` restricted rings before confinement so post-jail I/O never
    /// depends on `io_uring_setup` or `io_uring_register`.
    fn new(first: IoUring) -> Self {
        let mut idle = Vec::with_capacity(MAX_RINGS);
        idle.push(first);
        while idle.len() < MAX_RINGS {
            match new_restricted_ring() {
                Ok(ring) => idle.push(ring),
                Err(_) => break,
            }
        }
        let live = idle.len();
        Self { state: Mutex::new(PoolState { idle, live }), available: Condvar::new() }
    }

    #[cfg(test)]
    fn single(ring: IoUring) -> Self {
        Self { state: Mutex::new(PoolState { idle: vec![ring], live: 1 }), available: Condvar::new() }
    }

    #[cfg(test)]
    fn live_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).live
    }

    fn checkout(&self) -> Option<IoUring> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ring) = state.idle.pop() {
                return Some(ring);
            }
            if state.live == 0 {
                return None;
            }
            state = self.available.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn checkout_guard(&self) -> Option<CheckoutGuard<'_>> {
        Some(CheckoutGuard { pool: self, ring: Some(self.checkout()?) })
    }
}

/// Positioned `preadv`/`pwritev` fallback used if all pre-allocated ring slots were retired.
///
/// # Safety
/// `fd` must be a valid open file descriptor and every `iovec` must point to live memory readable
/// (for writes) or writable (for reads) for the duration of the syscall.
pub(super) unsafe fn positioned_rw_iov(
    fd: libc::c_int,
    offset: u64,
    iovs: &[libc::iovec],
    write: bool,
) -> io::Result<usize> {
    let off = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "disk offset overflows off_t"))?;
    let count = iovs.len() as libc::c_int;
    // SAFETY: caller guarantees `fd` is open and every `iovec` slice is valid for the syscall.
    let n = unsafe {
        if write {
            libc::pwritev(fd, iovs.as_ptr(), count, off)
        } else {
            libc::preadv(fd, iovs.as_ptr(), count, off)
        }
    };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

/// Outcome of a single-shot `io_uring` submission distinguishing kernel completion from an
/// `io_uring_enter` failure before kernel consumption (where the caller may retire the ring
/// and immediately retry via a synchronous syscall fallback).
enum ExecOutcome {
    Completed(io::Result<usize>),
    Unsubmitted,
}

/// # Safety
/// All buffers and descriptors referenced by this single-shot SQE must remain valid
/// until this call returns. The ring must be exclusively checked out without SQPOLL.
unsafe fn execute_checked(ring: &mut IoUring, entry: squeue::Entry) -> ExecOutcome {
    loop {
        // SAFETY: the caller keeps the buffers alive and we drain the one CQE before
        // returning, unless the kernel has never taken ownership of the SQE.
        if unsafe { ring.submission().push(&entry) }.is_err() {
            return ExecOutcome::Unsubmitted;
        }
        let rc = loop {
            let status = ring.submit_and_wait(1);
            if let Some(cqe) = ring.completion().next() {
                break cqe.result();
            }
            if let Err(err) = status
                && err.kind() != io::ErrorKind::Interrupted
            {
                if !ring.submission().is_empty() {
                    return ExecOutcome::Unsubmitted;
                }
                // The kernel took the SQE and may still be using guest memory.
                std::thread::yield_now();
            }
        };
        // Only a completed operation can be reissued. An interrupted enter above
        // must continue waiting for the original request.
        if rc != -libc::EINTR {
            return ExecOutcome::Completed(if rc < 0 {
                Err(io::Error::from_raw_os_error(-rc))
            } else {
                Ok(rc as usize)
            });
        }
    }
}

/// # Safety
/// All buffers and descriptors referenced by this single-shot SQE must remain valid
/// until this call returns. The ring must be exclusively checked out without SQPOLL.
#[cfg(test)]
pub(super) unsafe fn execute(ring: &mut IoUring, entry: squeue::Entry) -> io::Result<usize> {
    // SAFETY: caller upholds the `execute_checked` buffer and exclusivity contract.
    match unsafe { execute_checked(ring, entry) } {
        ExecOutcome::Completed(res) => res,
        ExecOutcome::Unsubmitted => {
            Err(io::Error::other("io_uring submission failed before kernel consumption"))
        }
    }
}

/// Raw sparse disk with one outstanding operation per borrowed ring.
pub struct IoUringBlockBackend {
    file: File,
    _beside: Option<File>,
    capacity: u64,
    serial: String,
    flush_mode: BlockFlushMode,
    read_only: bool,
    pool: RingPool,
    dirty_gen: CacheLinePadded<AtomicU64>,
    flushed_gen_fast: CacheLinePadded<AtomicU64>,
    flush_lock: CacheLinePadded<Mutex<Flushed>>,
    #[cfg(test)]
    pub(super) sync_calls: AtomicU64,
}

impl IoUringBlockBackend {
    pub fn open(
        path: &Path,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        Self::with_ring(
            super::open_image(path, read_only)?,
            serial,
            flush_mode,
            nocache,
            read_only,
            new_restricted_ring()?,
        )
    }

    pub(super) fn with_ring(
        file: File,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
        ring: IoUring,
    ) -> io::Result<Self> {
        Self::with_pool(file, serial, flush_mode, nocache, read_only, RingPool::new(ring))
    }

    /// Keeps `file` open for as long as this disk is.
    pub(super) fn beside(self, file: Option<File>) -> Self {
        Self { _beside: file, ..self }
    }

    #[cfg(test)]
    pub(super) fn with_single_ring(
        file: File,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
        ring: IoUring,
    ) -> io::Result<Self> {
        Self::with_pool(file, serial, flush_mode, nocache, read_only, RingPool::single(ring))
    }

    #[cfg(test)]
    pub(super) fn live_rings(&self) -> usize {
        self.pool.live_count()
    }

    fn with_pool(
        file: File,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
        pool: RingPool,
    ) -> io::Result<Self> {
        let meta = file.metadata()?;
        if meta.len() == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "empty disk image"));
        }
        crate::os::configure_disk_nocache(file.as_raw_fd(), nocache);

        Ok(Self {
            file,
            _beside: None,
            capacity: meta.len(),
            serial,
            flush_mode,
            read_only,
            pool,
            dirty_gen: CacheLinePadded::new(AtomicU64::new(0)),
            flushed_gen_fast: CacheLinePadded::new(AtomicU64::new(0)),
            flush_lock: CacheLinePadded::new(Mutex::new(Flushed::default())),
            #[cfg(test)]
            sync_calls: AtomicU64::new(0),
        })
    }

    fn ensure_writable(&self) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk is read-only"));
        }
        Ok(())
    }

    fn mark_dirty(&self) {
        if self.flush_mode != BlockFlushMode::None {
            self.dirty_gen.fetch_add(1, Ordering::Release);
        }
    }

    fn sync_fallback(&self) -> io::Result<()> {
        match self.flush_mode {
            BlockFlushMode::Barrier => crate::os::sync_file_barrier(&self.file),
            BlockFlushMode::Full => crate::os::sync_file_full(&self.file),
            BlockFlushMode::None => Ok(()),
        }
    }

    pub(super) fn flush_with_sync(&self, sync: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.read_only || self.flush_mode == BlockFlushMode::None {
            return Ok(());
        }
        let target = self.dirty_gen.load(Ordering::Acquire);
        if self.flushed_gen_fast.load(Ordering::Acquire) >= target {
            return Ok(());
        }
        let mut flushed = self.flush_lock.lock().unwrap();
        if flushed.until < target {
            // Only publish writes completed before the barrier began. A concurrent
            // write completing during fsync must leave the disk dirty for the next flush.
            let snap = self.dirty_gen.load(Ordering::Acquire);
            if let Err(e) = sync() {
                flushed.lost = true;
                return Err(e);
            }
            flushed.until = snap;
        }
        flushed.said()?;
        self.flushed_gen_fast.store(flushed.until, Ordering::Release);
        Ok(())
    }

    /// # Safety
    /// The nonempty spans must be readable for writes, writable for reads.
    unsafe fn rw<P: Copy>(
        &self,
        offset: u64,
        slices: &[(P, usize)],
        to_ptr: impl Fn(P) -> *mut u8,
        write: bool,
    ) -> io::Result<()> {
        if checked_len(self.capacity, offset, slices)? == 0 {
            return Ok(());
        }
        let raw_fd = self.file.as_raw_fd();
        let fd = types::Fd(raw_fd);
        let mut guard = self.pool.checkout_guard();
        let result = transfer(offset, slices, &to_ptr, write, |pos, iovs| {
            if let Some(ring) = guard.as_mut().and_then(CheckoutGuard::ring_mut) {
                let ptr = iovs.as_ptr();
                let count = iovs.len() as u32;
                let entry = if write {
                    opcode::Writev::new(fd, ptr, count).offset(pos).build()
                } else {
                    opcode::Readv::new(fd, ptr, count).offset(pos).build()
                };
                // SAFETY: the caller guarantees the guest spans, and transfer holds
                // the iovec array unchanged until execute_checked observes completion
                // (or proves the kernel never consumed the SQE).
                match unsafe { execute_checked(ring, entry) } {
                    ExecOutcome::Completed(res) => return res,
                    ExecOutcome::Unsubmitted => {
                        if let Some(g) = guard.as_mut() {
                            g.retire();
                        }
                    }
                }
            }
            // SAFETY: caller guarantees guest spans and `self.file` owns the fd.
            unsafe { positioned_rw_iov(raw_fd, pos, iovs, write) }
        });
        if write {
            // A short write may have succeeded before a subsequent error.
            self.mark_dirty();
        }
        result
    }

    /// Punch a sparse hole using `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`.
    /// Returns `Ok(true)` if the hole was punched, or `Ok(false)` if hole punching is unsupported.
    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<bool> {
        let fd = self.file.as_raw_fd();
        let entry = opcode::Fallocate::new(types::Fd(fd), len)
            .offset(offset)
            .mode(libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE)
            .build();
        if let Some(mut guard) = self.pool.checkout_guard()
            && let Some(ring) = guard.ring_mut()
        {
            // SAFETY: fallocate has no buffer arguments and self owns the fd.
            match unsafe { execute_checked(ring, entry) } {
                ExecOutcome::Completed(Ok(_)) => return Ok(true),
                ExecOutcome::Completed(Err(err))
                    if !matches!(
                        err.raw_os_error(),
                        Some(libc::EOPNOTSUPP | libc::EINVAL | libc::ENOSYS)
                    ) =>
                {
                    return Err(err);
                }
                ExecOutcome::Completed(Err(_)) => {}
                ExecOutcome::Unsubmitted => guard.retire(),
            }
        }
        crate::os::punch_hole_file(fd, offset, len)
    }
}

impl BlockBackend for IoUringBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    fn logical_block_size(&self) -> u32 {
        512
    }

    fn physical_block_size(&self) -> u32 {
        BLOCK_SIZE as u32
    }

    fn discard_granularity(&self) -> u32 {
        BLOCK_SIZE as u32
    }

    fn writeback(&self) -> bool {
        self.flush_mode != BlockFlushMode::None
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        // SAFETY: the trait caller supplies writable guest spans.
        unsafe { self.rw(offset, slices, |p| p, false) }
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.ensure_writable()?;
        // SAFETY: the trait caller supplies readable guest spans, consumed only by Writev.
        unsafe { self.rw(offset, slices, |p| p.cast_mut(), true) }
    }

    fn flush(&self) -> io::Result<()> {
        self.flush_with_sync(|| {
            let flags = match self.flush_mode {
                BlockFlushMode::Barrier => types::FsyncFlags::DATASYNC,
                BlockFlushMode::Full => types::FsyncFlags::empty(),
                BlockFlushMode::None => return Ok(()),
            };
            let entry = opcode::Fsync::new(types::Fd(self.file.as_raw_fd())).flags(flags).build();
            #[cfg(test)]
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
            if let Some(mut guard) = self.pool.checkout_guard()
                && let Some(ring) = guard.ring_mut()
            {
                // SAFETY: fsync has no buffer arguments and self owns the fd.
                match unsafe { execute_checked(ring, entry) } {
                    ExecOutcome::Completed(res) => return res.map(|_| ()),
                    ExecOutcome::Unsubmitted => guard.retire(),
                }
            }
            self.sync_fallback()
        })
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.ensure_writable()?;
        check_range(self.capacity, offset, len)?;
        let start = offset.next_multiple_of(BLOCK_SIZE);
        let end = (offset + len) & !(BLOCK_SIZE - 1);
        if start >= end {
            return Ok(());
        }
        // Treat unsupported FALLOC_FL_PUNCH_HOLE as a no-op; never fall back to write_zeroes_at.
        if self.punch_hole(start, end - start)? {
            self.mark_dirty();
        }
        Ok(())
    }

    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        self.ensure_writable()?;
        check_range(self.capacity, offset, len)?;
        if len == 0 {
            return Ok(());
        }
        let result = if unmap {
            // Linux PUNCH_HOLE also zeros partial filesystem blocks at the edges;
            // fall back to explicit zeroes strictly for write_zeroes when unsupported.
            if self.punch_hole(offset, len)? { Ok(()) } else { write_zeroes_at(&self.file, offset, len) }
        } else {
            write_zeroes_at(&self.file, offset, len)
        };
        self.mark_dirty();
        result
    }
}
