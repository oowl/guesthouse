// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Block storage backend trait and raw-file backend (`FileBlockBackend`) for VirtIO-Blk and NVMe.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::{Deref, DerefMut};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::MAX_SEGMENTS;
use crate::storage::Flushed;

const APFS_BLOCK_SIZE: u64 = 4096;
const STACK_IOV_CAP: usize = 64;

/// Apple Silicon 128-byte cache-line-aligned wrapper preventing cross-core false sharing on
/// hot atomics and locks accessed by concurrent storage workers.
#[repr(align(128))]
pub(crate) struct CacheLinePadded<T>(pub(crate) T);

impl<T> CacheLinePadded<T> {
    #[inline]
    pub(crate) const fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T> Deref for CacheLinePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for CacheLinePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// Cache-line-isolated cumulative byte counters shared across all workers of a storage controller.
pub(crate) struct IoCounters {
    rd_bytes: CacheLinePadded<AtomicU64>,
    wr_bytes: CacheLinePadded<AtomicU64>,
}

impl IoCounters {
    pub(crate) const fn new() -> Self {
        Self {
            rd_bytes: CacheLinePadded::new(AtomicU64::new(0)),
            wr_bytes: CacheLinePadded::new(AtomicU64::new(0)),
        }
    }

    #[inline]
    pub(crate) fn add_rd(&self, bytes: u64) {
        if bytes > 0 {
            self.rd_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn add_wr(&self, bytes: u64) {
        if bytes > 0 {
            self.wr_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn rd_bytes(&self) -> u64 {
        self.rd_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn wr_bytes(&self) -> u64 {
        self.wr_bytes.load(Ordering::Relaxed)
    }
}

/// Host disk flush mode for `VIRTIO_BLK_T_FLUSH`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum BlockFlushMode {
    /// Data barrier (`F_BARRIERFSYNC` on macOS, `fdatasync` on Linux).
    #[default]
    Barrier,
    /// Full flush (`F_FULLFSYNC` on macOS, `fsync` on Linux).
    Full,
    /// No-op flush (benchmark/ephemeral mode).
    None,
}

impl BlockFlushMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "barrier" | "fsync" => Ok(Self::Barrier),
            "full" => Ok(Self::Full),
            "none" | "off" => Ok(Self::None),
            other => Err(format!("invalid --disk-flush '{other}' (expected barrier, full, or none)")),
        }
    }
}

/// Pluggable block storage backend shared by raw disk files (`FileBlockBackend`) and
/// anonymous RAM swap (`RamSwapBackend`).
pub trait BlockBackend: Send + Sync {
    fn capacity_bytes(&self) -> u64;
    fn logical_block_size(&self) -> u32;
    fn physical_block_size(&self) -> u32;
    fn discard_granularity(&self) -> u32;
    fn writeback(&self) -> bool;
    fn read_only(&self) -> bool;
    fn serial(&self) -> &str;

    /// Zero-copy vectored read starting at byte `offset` directly into guest RAM pointers.
    ///
    /// # Safety
    /// Each `(ptr, len)` slice must point to valid writable memory for `len` bytes.
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()>;

    /// Zero-copy vectored write starting at byte `offset` directly from guest RAM pointers.
    ///
    /// # Safety
    /// Each `(ptr, len)` slice must point to valid readable memory for `len` bytes.
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()>;

    fn flush(&self) -> io::Result<()>;
    fn discard(&self, offset: u64, len: u64) -> io::Result<()>;
    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()>;
}

/// Raw disk image backend using zero-copy `preadv`/`pwritev`, optional cache bypass,
/// coalesced flushes and sparse-file hole punching.
pub struct FileBlockBackend {
    file: File,
    _beside: Option<File>,
    capacity: u64,
    serial: String,
    flush_mode: BlockFlushMode,
    read_only: bool,
    /// Monotonically incremented (`Release`) after each host write/discard/write_zeroes.
    dirty_gen: CacheLinePadded<AtomicU64>,
    /// Lock-free mirror of the highest generation durably flushed to host storage.
    flushed_gen_fast: CacheLinePadded<AtomicU64>,
    /// Serializes host flush barriers and protects the authoritative flushed generation.
    flush_lock: CacheLinePadded<Mutex<Flushed>>,
    #[cfg(test)]
    pub(super) sync_calls: CacheLinePadded<AtomicU64>,
}

impl FileBlockBackend {
    /// Open a raw disk image file at `path` with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`, verifying
    /// via `fstat` that it refers to a regular file.
    pub fn open(
        path: &Path,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("disk image {} must be a regular file", path.display()),
            ));
        }
        Self::from_file(file, serial, flush_mode, nocache, read_only)
    }

    /// The backend on a regular file that is open already, to read, and to write unless `read_only`.
    pub(crate) fn from_file(
        file: File,
        serial: String,
        flush_mode: BlockFlushMode,
        nocache: bool,
        read_only: bool,
    ) -> io::Result<Self> {
        let capacity = file.metadata()?.len();
        if capacity == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the disk image is empty"));
        }

        crate::os::configure_disk_nocache(file.as_raw_fd(), nocache);

        Ok(Self {
            file,
            _beside: None,
            capacity,
            serial,
            flush_mode,
            read_only,
            dirty_gen: CacheLinePadded::new(AtomicU64::new(0)),
            flushed_gen_fast: CacheLinePadded::new(AtomicU64::new(0)),
            flush_lock: CacheLinePadded::new(Mutex::new(Flushed::default())),
            #[cfg(test)]
            sync_calls: CacheLinePadded::new(AtomicU64::new(0)),
        })
    }

    /// Keeps `file` open for as long as this disk is.
    pub(crate) fn beside(self, file: Option<File>) -> Self {
        Self { _beside: file, ..self }
    }

    #[inline]
    fn mark_dirty(&self) {
        if !self.read_only && self.flush_mode != BlockFlushMode::None {
            self.dirty_gen.fetch_add(1, Ordering::Release);
        }
    }

    pub(super) fn sync_file(&self) -> io::Result<()> {
        #[cfg(test)]
        self.sync_calls.fetch_add(1, Ordering::Relaxed);

        match self.flush_mode {
            BlockFlushMode::None => Ok(()),
            BlockFlushMode::Barrier => crate::os::sync_file_barrier(&self.file),
            BlockFlushMode::Full => crate::os::sync_file_full(&self.file),
        }
    }

    /// Linearizable dirty-generation flush coalescing: skips clean flushes without a syscall,
    /// coalesces concurrent multi-queue flushes into one host sync, and never drops writes that
    /// complete after `do_sync` begins.
    pub(super) fn flush_with_sync<F: FnOnce() -> io::Result<()>>(&self, do_sync: F) -> io::Result<()> {
        if self.read_only || self.flush_mode == BlockFlushMode::None {
            return Ok(());
        }
        let target = self.dirty_gen.load(Ordering::Acquire);
        if self.flushed_gen_fast.load(Ordering::Acquire) >= target {
            return Ok(());
        }
        let mut flushed = self.flush_lock.lock().unwrap();
        if flushed.until < target {
            // Snapshot `dirty_gen` BEFORE invoking the OS barrier/sync so any write finishing after
            // this snapshot advances `dirty_gen` past `snap` and triggers a subsequent flush.
            let snap = self.dirty_gen.load(Ordering::Acquire);
            if let Err(e) = do_sync() {
                // Whether that holds for macOS nobody has seen.
                flushed.lost = cfg!(target_os = "linux");
                return Err(e);
            }
            flushed.until = snap;
        }
        flushed.said()?;
        self.flushed_gen_fast.store(flushed.until, Ordering::Release);
        Ok(())
    }

    fn punch_hole(&self, offset: u64, len: u64) -> io::Result<bool> {
        let start = offset.next_multiple_of(APFS_BLOCK_SIZE);
        let end = (offset.saturating_add(len)) & !(APFS_BLOCK_SIZE - 1);
        if end <= start {
            return Ok(false);
        }
        crate::os::punch_hole_file(self.file.as_raw_fd(), start, end - start)
    }

    fn pwrite_zeroes(&self, mut offset: u64, mut len: u64) -> io::Result<()> {
        static ZERO_BUF: [u8; 65536] = [0u8; 65536];
        let fd = self.file.as_raw_fd();
        while len > 0 {
            let chunk = (len as usize).min(ZERO_BUF.len());
            // SAFETY: `ZERO_BUF` is a valid static readable buffer of length `chunk`.
            let n = unsafe { libc::pwrite(fd, ZERO_BUF.as_ptr().cast(), chunk, offset as libc::off_t) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short zero pwrite"));
            }
            offset += n as u64;
            len -= n as u64;
        }
        Ok(())
    }
}

impl BlockBackend for FileBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.capacity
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
        self.flush_mode != BlockFlushMode::None
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        let total = slices
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(l as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read length overflow"))?;
        if offset.checked_add(total).is_none_or(|end| end > self.capacity) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read beyond disk capacity"));
        }
        if total == 0 {
            return Ok(());
        }
        let fd = self.file.as_raw_fd();

        // Single-slice fast path (most contiguous NVMe/VirtIO I/Os): direct `pread`, zero alloc.
        if slices.len() == 1 {
            let (ptr, len) = slices[0];
            // SAFETY: caller guarantees `[ptr, ptr + len)` is valid writable guest RAM.
            return unsafe { pread_exact_at(fd, offset, ptr, len) };
        }

        let mut stack_iovs = [libc::iovec { iov_base: core::ptr::null_mut(), iov_len: 0 }; STACK_IOV_CAP];
        if let Some(n) = coalesce_to_stack_iovs(slices, |p| p, &mut stack_iovs) {
            return match n {
                0 => Ok(()),
                1 => {
                    let iov = stack_iovs[0];
                    // SAFETY: coalesced span consists of caller-validated contiguous writable memory.
                    unsafe { pread_exact_at(fd, offset, iov.iov_base.cast(), iov.iov_len) }
                }
                _ => {
                    // SAFETY: every populated iovec points to valid writable guest RAM.
                    unsafe { preadv_all(fd, offset, &mut stack_iovs[..n]) }
                }
            };
        }

        let mut iovs = coalesce_to_vec_iovs(slices, |p| p);
        // SAFETY: every iovec points to valid writable guest RAM.
        unsafe { preadv_all(fd, offset, &mut iovs) }
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk is read-only"));
        }
        let total = slices
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(l as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write length overflow"))?;
        if offset.checked_add(total).is_none_or(|end| end > self.capacity) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write beyond disk capacity"));
        }
        if total == 0 {
            return Ok(());
        }
        let fd = self.file.as_raw_fd();

        let res = if slices.len() == 1 {
            let (ptr, len) = slices[0];
            // SAFETY: caller guarantees `[ptr, ptr + len)` is valid readable guest RAM.
            unsafe { pwrite_exact_at(fd, offset, ptr, len) }
        } else {
            let mut stack_iovs = [libc::iovec { iov_base: core::ptr::null_mut(), iov_len: 0 }; STACK_IOV_CAP];
            if let Some(n) = coalesce_to_stack_iovs(slices, |p: *const u8| p.cast_mut(), &mut stack_iovs) {
                match n {
                    0 => Ok(()),
                    1 => {
                        let iov = stack_iovs[0];
                        // SAFETY: coalesced span consists of caller-validated contiguous readable memory.
                        unsafe { pwrite_exact_at(fd, offset, iov.iov_base.cast_const().cast(), iov.iov_len) }
                    }
                    _ => {
                        // SAFETY: every populated iovec points to valid readable guest RAM.
                        unsafe { pwritev_all(fd, offset, &mut stack_iovs[..n]) }
                    }
                }
            } else {
                let mut iovs = coalesce_to_vec_iovs(slices, |p: *const u8| p.cast_mut());
                // SAFETY: every iovec points to valid readable guest RAM.
                unsafe { pwritev_all(fd, offset, &mut iovs) }
            }
        };
        // Mark dirty even on partial write error so a later flush never skips written data.
        self.mark_dirty();
        res
    }

    fn flush(&self) -> io::Result<()> {
        self.flush_with_sync(|| self.sync_file())
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk is read-only"));
        }
        if offset.checked_add(len).is_none_or(|end| end > self.capacity) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "discard beyond disk capacity"));
        }
        if self.punch_hole(offset, len)? {
            self.mark_dirty();
        }
        Ok(())
    }

    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk is read-only"));
        }
        if offset.checked_add(len).is_none_or(|end| end > self.capacity) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write_zeroes beyond disk capacity"));
        }
        if len == 0 {
            return Ok(());
        }
        let end = offset + len;
        let aligned_start = offset.next_multiple_of(APFS_BLOCK_SIZE).min(end);
        let aligned_end = (end & !(APFS_BLOCK_SIZE - 1)).max(aligned_start);

        if aligned_start > offset {
            self.pwrite_zeroes(offset, aligned_start - offset)?;
        }
        if aligned_end > aligned_start {
            let mid_len = aligned_end - aligned_start;
            let punched = if unmap { self.punch_hole(aligned_start, mid_len)? } else { false };
            if !punched {
                self.pwrite_zeroes(aligned_start, mid_len)?;
            }
        }
        if end > aligned_end {
            self.pwrite_zeroes(aligned_end, end - aligned_end)?;
        }
        self.mark_dirty();
        Ok(())
    }
}

/// Coalesce adjacent contiguous `(ptr, len)` slices into `stack_iovs`, skipping empty entries.
/// Returns `Some(count)` when all coalesced runs fit in `STACK_IOV_CAP`, or `None` on overflow.
pub(super) fn coalesce_to_stack_iovs<P: Copy>(
    slices: &[(P, usize)],
    to_ptr: impl Fn(P) -> *mut u8,
    stack_iovs: &mut [libc::iovec; STACK_IOV_CAP],
) -> Option<usize> {
    let mut n = 0usize;
    for &(raw, len) in slices {
        if len == 0 {
            continue;
        }
        let ptr = to_ptr(raw);
        if n > 0 {
            let prev = &mut stack_iovs[n - 1];
            if prev.iov_base.addr().checked_add(prev.iov_len) == Some(ptr.addr())
                && let Some(merged_len) = prev.iov_len.checked_add(len)
                && merged_len <= isize::MAX as usize
            {
                prev.iov_len = merged_len;
                continue;
            }
        }
        if n == STACK_IOV_CAP {
            return None;
        }
        stack_iovs[n] = libc::iovec { iov_base: ptr.cast(), iov_len: len };
        n += 1;
    }
    Some(n)
}

/// Heap fallback for coalescing slices when more than `STACK_IOV_CAP` disjoint runs exist.
pub(super) fn coalesce_to_vec_iovs<P: Copy>(
    slices: &[(P, usize)],
    to_ptr: impl Fn(P) -> *mut u8,
) -> Vec<libc::iovec> {
    let mut iovs: Vec<libc::iovec> = Vec::with_capacity(slices.len());
    for &(raw, len) in slices {
        if len == 0 {
            continue;
        }
        let ptr = to_ptr(raw);
        if let Some(prev) = iovs.last_mut()
            && prev.iov_base.addr().checked_add(prev.iov_len) == Some(ptr.addr())
            && let Some(merged_len) = prev.iov_len.checked_add(len)
            && merged_len <= isize::MAX as usize
        {
            prev.iov_len = merged_len;
            continue;
        }
        iovs.push(libc::iovec { iov_base: ptr.cast(), iov_len: len });
    }
    iovs
}

/// # Safety
/// `[ptr, ptr + len)` must point to valid writable memory.
unsafe fn pread_exact_at(
    fd: libc::c_int,
    mut offset: u64,
    mut ptr: *mut u8,
    mut rem: usize,
) -> io::Result<()> {
    while rem > 0 {
        // SAFETY: `ptr..ptr+rem` lies within the caller-validated writable buffer.
        let n = unsafe { libc::pread(fd, ptr.cast(), rem, offset as libc::off_t) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF on disk read"));
        }
        let adv = n as usize;
        // SAFETY: `adv <= rem`.
        ptr = unsafe { ptr.add(adv) };
        offset += adv as u64;
        rem -= adv;
    }
    Ok(())
}

/// # Safety
/// `[ptr, ptr + len)` must point to valid readable memory.
unsafe fn pwrite_exact_at(
    fd: libc::c_int,
    mut offset: u64,
    mut ptr: *const u8,
    mut rem: usize,
) -> io::Result<()> {
    while rem > 0 {
        // SAFETY: `ptr..ptr+rem` lies within the caller-validated readable buffer.
        let n = unsafe { libc::pwrite(fd, ptr.cast(), rem, offset as libc::off_t) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "zero-byte pwrite"));
        }
        let adv = n as usize;
        // SAFETY: `adv <= rem`.
        ptr = unsafe { ptr.add(adv) };
        offset += adv as u64;
        rem -= adv;
    }
    Ok(())
}

/// # Safety
/// Every iovec in `iovs` must point to valid writable memory.
unsafe fn preadv_all(fd: libc::c_int, mut offset: u64, iovs: &mut [libc::iovec]) -> io::Result<()> {
    let mut idx = 0usize;
    while idx < iovs.len() {
        let batch_len = (iovs.len() - idx).min(MAX_SEGMENTS as usize);
        // SAFETY: caller guarantees every iovec slice points to valid writable guest RAM.
        let n = unsafe {
            libc::preadv(fd, iovs[idx..].as_ptr(), batch_len as libc::c_int, offset as libc::off_t)
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF on disk read"));
        }
        let mut advanced = n as usize;
        offset += n as u64;
        while advanced > 0 && idx < iovs.len() {
            if advanced >= iovs[idx].iov_len {
                advanced -= iovs[idx].iov_len;
                idx += 1;
            } else {
                // SAFETY: advancing within the remaining valid span of `iovs[idx]`.
                iovs[idx].iov_base = unsafe { iovs[idx].iov_base.cast::<u8>().add(advanced).cast() };
                iovs[idx].iov_len -= advanced;
                advanced = 0;
            }
        }
    }
    Ok(())
}

/// # Safety
/// Every iovec in `iovs` must point to valid readable memory.
unsafe fn pwritev_all(fd: libc::c_int, mut offset: u64, iovs: &mut [libc::iovec]) -> io::Result<()> {
    let mut idx = 0usize;
    while idx < iovs.len() {
        let batch_len = (iovs.len() - idx).min(MAX_SEGMENTS as usize);
        // SAFETY: caller guarantees every iovec slice points to valid readable guest RAM.
        let n = unsafe {
            libc::pwritev(fd, iovs[idx..].as_ptr(), batch_len as libc::c_int, offset as libc::off_t)
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "zero-byte pwritev"));
        }
        let mut advanced = n as usize;
        offset += n as u64;
        while advanced > 0 && idx < iovs.len() {
            if advanced >= iovs[idx].iov_len {
                advanced -= iovs[idx].iov_len;
                idx += 1;
            } else {
                // SAFETY: advancing within the remaining valid span of `iovs[idx]`.
                iovs[idx].iov_base = unsafe { iovs[idx].iov_base.cast::<u8>().add(advanced).cast() };
                iovs[idx].iov_len -= advanced;
                advanced = 0;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn file_block_backend_open_enforces_nofollow_cloexec_and_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk.raw");
        fs::write(&disk, vec![0u8; 8192]).unwrap();

        let link = dir.path().join("disk-link.raw");
        symlink(&disk, &link).unwrap();
        assert!(
            FileBlockBackend::open(&link, "s0".into(), BlockFlushMode::None, false, false).is_err(),
            "symlink disk image must be rejected by O_NOFOLLOW"
        );
        assert!(
            FileBlockBackend::open(dir.path(), "s0".into(), BlockFlushMode::None, false, true).is_err(),
            "directory disk image must be rejected"
        );

        let fifo = dir.path().join("pipe.raw");
        let cfifo = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path inside tempdir.
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        assert!(
            FileBlockBackend::open(&fifo, "s0".into(), BlockFlushMode::None, false, true).is_err(),
            "FIFO disk path must be rejected without blocking"
        );

        let ok = FileBlockBackend::open(&disk, "s0".into(), BlockFlushMode::None, false, false).unwrap();
        // SAFETY: `ok.file` is a valid open descriptor.
        let fd_flags = unsafe { libc::fcntl(ok.file.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "disk FD must have FD_CLOEXEC set");
    }
}
