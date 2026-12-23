// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared guest physical RAM, zero-copy DMA slice resolution, Stage-2 mapping and page discard.

use crate::arch::x86_64::{X86_SMRAM_ASEG_BASE, X86_SMRAM_ASEG_SIZE};
use crate::error::VmmError;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use crate::hypervisor::hvf::HvfStage2Mapper;
use crate::layout::{IPA_LIMIT, RAM_BASE, host_page_size};
use crate::os::SUPERPAGE_ALIGN;
use crate::traits::Stage2Mapper;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use guesthouse_hvf_sys::{MemoryFlags, Vm};
use std::ffi::CString;
use std::io;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

mod access;

pub(crate) use access::{volatile_copy_from_guest, volatile_copy_to_guest, volatile_zero_guest};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod resident;

const SHM_CREATE_RETRIES: usize = 8;

/// Hugetlbfs rounds mmap lengths up to a huge page, which could replace pages
/// outside a base-page-sized MAP_FIXED reservation, even with size seals.
#[cfg(target_os = "linux")]
pub(crate) fn validate_memfd_page_size(fd: RawFd) -> io::Result<()> {
    // SAFETY: fstatfs writes a plain C struct for this open descriptor.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd, &raw mut fs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if fs.f_type as u32 == libc::HUGETLBFS_MAGIC as u32 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "hugetlbfs memfd is unsupported"));
    }
    Ok(())
}

/// Map `size` bytes of `raw_fd` with `MAP_SHARED`, aligning the host virtual address to
/// [`SUPERPAGE_ALIGN`] (2 MiB) whenever `size >= 2 MiB` via an atomic `PROT_NONE` reservation
/// + `MAP_FIXED` overlay + trim `munmap`, falling back cleanly to regular `mmap(NULL)`.
///
/// # Safety
/// `raw_fd` must be a valid open file descriptor sized to at least `size` bytes, and `size`
/// must be a non-zero multiple of `host_page_size()`.
unsafe fn mmap_shared_aligned(raw_fd: RawFd, size: usize) -> *mut libc::c_void {
    if size >= SUPERPAGE_ALIGN
        && let Some(reserve_len) = size.checked_add(SUPERPAGE_ALIGN)
    {
        // SAFETY: anonymous `PROT_NONE` reservation of `size + 2 MiB` VA space.
        let reserve = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                reserve_len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if reserve != libc::MAP_FAILED {
            let base = reserve as usize;
            let aligned = (base + SUPERPAGE_ALIGN - 1) & !(SUPERPAGE_ALIGN - 1);
            let lead = aligned - base;
            let trail_start = aligned + size;
            let trail = (base + reserve_len) - trail_start;

            // SAFETY: `[aligned, aligned + size)` lies strictly inside our `PROT_NONE`
            // reservation; `MAP_FIXED` atomically replaces only that subrange.
            let mapped = unsafe {
                libc::mmap(
                    aligned as *mut libc::c_void,
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    raw_fd,
                    0,
                )
            };
            // SAFETY: Only the page-aligned prefix and suffix are unconditionally
            // ours. A failed MAP_FIXED may already have removed the middle VMA
            // and another thread may have claimed its address.
            unsafe {
                if lead > 0 {
                    libc::munmap(reserve, lead);
                }
                if trail > 0 {
                    libc::munmap(trail_start as *mut libc::c_void, trail);
                }
            }
            if mapped != libc::MAP_FAILED {
                return mapped;
            }
        }
    }

    // SAFETY: fallback regular `MAP_SHARED` mapping when `< 2 MiB` or reservation fails.
    unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            raw_fd,
            0,
        )
    }
}

/// Read-only guest physical memory view used by instruction fetch and Stage-1 page-table walks.
pub trait GuestPhysReader: Send + Sync {
    /// Read `buf.len()` bytes starting at guest physical address `ipa`.
    /// Returns `true` if the entire range was readable, `false` otherwise.
    fn read_phys(&self, ipa: u64, buf: &mut [u8]) -> bool;
}

/// One guest-physical RAM span backed by a contiguous slice of [`GuestMemory`]'s shared mmap.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GuestRamSpan {
    /// Guest physical base address of this span.
    pub gpa: u64,
    /// Byte offset inside the backing `memfd`/SHM mapping.
    pub mem_offset: usize,
    /// Span length in bytes.
    pub size: usize,
    /// Host virtual pointer (`host_ptr + mem_offset`).
    pub host_ptr: *mut u8,
}

/// Shared guest RAM region mapped at `base_ipa` (typically [`RAM_BASE`] = `0x4000_0000` on ARM64,
/// or `0x0000_0000` with an optional split above the 32-bit PCI MMIO hole on x86_64).
///
/// The backing [`OwnedFd`] is retained for `SCM_RIGHTS` sharing with peer host processes
/// (such as `pvg-host` or `guesthouse-daemon`).
pub struct GuestMemory {
    fd: OwnedFd,
    ptr: NonNull<u8>,
    size: usize,
    base_ipa: u64,
    /// Bytes mapped contiguously starting at `base_ipa`. Equal to `size` for single-span
    /// layouts, or `< size` when guest RAM splits across an x86_64 32-bit PCI hole.
    low_size: usize,
    /// Guest physical base address of the upper RAM span (`size - low_size` bytes) when split.
    high_base: u64,
    aseg_dma_blocked: AtomicBool,
    /// High 32 bits are the base, low 32 bits the length, both in 4 KiB pages.
    /// Publish the whole TSEG window with a single store, including on resize.
    tseg_dma_pages: AtomicU64,
    /// Set once `mem.fd()` has been handed to an out-of-process worker that does not execute
    /// inside the VMM's dynamic SMRAM DMA-exclusion barrier. Mutually exclusive with active
    /// SMM ASEG/TSEG exclusions.
    shared_with_external_worker: AtomicBool,
    /// Serialize changes to the two policies. DMA lookups only read the atomics.
    smm_worker_gate: Mutex<()>,
    /// Two-generation DMA counter (even/odd buckets) so `drain_inflight_dma` only
    /// waits for pre-publication guards and cannot starve under sustained unrelated I/O.
    dma_epoch: AtomicUsize,
    active_dma: [AtomicUsize; 2],
    dma_waiters: AtomicUsize,
    dma_drain_serialize: Mutex<()>,
    dma_drained: (Mutex<()>, Condvar),
}

// SAFETY: `GuestMemory` owns a valid `mmap(MAP_SHARED)` host mapping. Concurrent guest/host
// accesses use bounds-checked raw pointer copies without forming aliasing `&mut [u8]` references.
unsafe impl Send for GuestMemory {}

unsafe impl Sync for GuestMemory {}

/// Keeps a DMA transfer in flight from before address resolution through the
/// last use of the resulting pointers, including time queued on an I/O pool.
#[must_use = "keep the guard until the transfer has completed"]
pub struct DmaGuard<'a> {
    mem: DmaMemory<'a>,
    bucket: usize,
}

enum DmaMemory<'a> {
    Borrowed(&'a GuestMemory),
    Owned(Arc<GuestMemory>),
}

impl Drop for DmaGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        let mem = match &self.mem {
            DmaMemory::Borrowed(mem) => *mem,
            DmaMemory::Owned(mem) => mem.as_ref(),
        };
        mem.release_dma_bucket(self.bucket);
    }
}

impl GuestMemory {
    /// Allocate `size` bytes of host-page aligned guest RAM backed by anonymous shared memory
    /// at [`RAM_BASE`] (`0x4000_0000`).
    pub fn new(size: usize) -> io::Result<Self> {
        Self::new_shm(RAM_BASE, size)
    }

    /// Allocate `size` bytes of host-page aligned guest RAM backed by anonymous shared memory
    /// at `base_ipa`.
    pub fn new_shm(base_ipa: u64, size: usize) -> io::Result<Self> {
        validate_ram_layout(base_ipa, size)?;

        let fd = crate::os::create_guest_ram_fd(size)?;
        Self::from_fd_sized(fd, base_ipa, size, size, 0)
    }

    /// Allocate `total_size` bytes backed by ONE contiguous anonymous shared memory object,
    /// split into a low span `[low_base, low_base + min(total_size, low_limit))` and an
    /// optional high span `[high_base, high_base + (total_size - low_limit))` (used on x86_64
    /// when guest RAM exceeds the 32-bit PCI MMIO hole).
    pub fn new_split(low_base: u64, low_limit: usize, high_base: u64, total_size: usize) -> io::Result<Self> {
        let (low_size, effective_high_base) =
            validate_split_ram_layout(low_base, low_limit, high_base, total_size)?;

        let fd = crate::os::create_guest_ram_fd(total_size)?;
        Self::from_fd_sized(fd, low_base, total_size, low_size, effective_high_base)
    }

    /// Adopt an externally supplied sealed `memfd` (e.g. `Part::Ram` handed over by
    /// `guesthouse-app-core` for `guesthouse-daemon` GPU-PV sharing) using the same split
    /// low/high guest physical layout as [`Self::new_split`].
    ///
    /// Validates regular-file length (`>= total_size`) and, on Linux, requires `F_SEAL_SHRINK |
    /// F_SEAL_GROW | F_SEAL_SEAL` so no peer can shrink or mutate the backing size under KVM.
    pub fn from_sealed_memfd_split(
        low_base: u64,
        low_limit: usize,
        high_base: u64,
        total_size: usize,
        fd: OwnedFd,
    ) -> io::Result<Self> {
        let (low_size, effective_high_base) =
            validate_split_ram_layout(low_base, low_limit, high_base, total_size)?;

        let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&fd);

        #[cfg(target_os = "linux")]
        {
            const REQUIRED_SEALS: libc::c_int = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            // SAFETY: `raw_fd` is a valid open file descriptor owned by `fd`.
            let seals = unsafe { libc::fcntl(raw_fd, libc::F_GET_SEALS) };
            if seals < 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "guest RAM fd {raw_fd} failed F_GET_SEALS (expected sealed memfd): {}",
                        io::Error::last_os_error()
                    ),
                ));
            }
            if (seals & REQUIRED_SEALS) != REQUIRED_SEALS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "guest RAM fd {raw_fd} missing required memfd seals (got 0x{seals:x}, need 0x{REQUIRED_SEALS:x})"
                    ),
                ));
            }
            validate_memfd_page_size(raw_fd)?;
        }

        // SAFETY: `raw_fd` is open and `stat` is a plain C struct initialized by `fstat`.
        let mut st: libc::stat = unsafe { core::mem::zeroed() };
        if unsafe { libc::fstat(raw_fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("guest RAM fd {raw_fd} is not a regular file / memfd"),
            ));
        }
        let file_len = u64::try_from(st.st_size).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("guest RAM fd {raw_fd} has negative size"))
        })?;
        if file_len < total_size as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("guest RAM fd {raw_fd} size {file_len} is smaller than requested {total_size} bytes"),
            ));
        }

        Self::from_fd_sized(fd, low_base, total_size, low_size, effective_high_base)
    }

    /// Allocate `size` bytes of host-page aligned guest RAM backed by an unlinked file in `run_dir`.
    pub fn new_in_dir(run_dir: &Path, base_ipa: u64, size: usize) -> io::Result<Self> {
        validate_ram_layout(base_ipa, size)?;

        let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate unique RAM file");
        for _ in 0..SHM_CREATE_RETRIES {
            let rnd = crate::os::get_random_u64()?;
            let path = run_dir.join(format!("ram-{rnd:016x}.shm"));
            let cpath = CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;

            // SAFETY: `cpath` is a valid NUL-terminated path string.
            let raw_fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    0o600 as libc::c_uint,
                )
            };
            if raw_fd < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    last_err = err;
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `raw_fd` is a valid newly opened file descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

            // SAFETY: unlink immediately so no file remains on crash while `fd` stays valid.
            unsafe {
                libc::unlink(cpath.as_ptr());
            }

            let len = libc::off_t::try_from(size)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RAM size overflows off_t"))?;
            // SAFETY: `raw_fd` is open and writable.
            if unsafe { libc::ftruncate(raw_fd, len) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Self::from_fd_sized(fd, base_ipa, size, size, 0);
        }
        Err(last_err)
    }

    fn from_fd_sized(
        fd: OwnedFd,
        base_ipa: u64,
        size: usize,
        low_size: usize,
        high_base: u64,
    ) -> io::Result<Self> {
        let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&fd);
        // SAFETY: `raw_fd` is backed by `size` bytes; `MAP_SHARED` preserves shared visibility
        // across `SCM_RIGHTS` peers, with 2 MiB VA alignment for regions >= 2 MiB.
        let mapped = unsafe { mmap_shared_aligned(raw_fd, size) };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(mapped.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        if !(ptr.as_ptr() as usize).is_multiple_of(host_page_size()) {
            // SAFETY: unmap misaligned mapping before returning error.
            unsafe {
                libc::munmap(ptr.as_ptr().cast(), size);
            }
            return Err(io::Error::other(format!(
                "mmap pointer {:p} is not aligned to {} bytes",
                ptr.as_ptr(),
                host_page_size()
            )));
        }

        // SAFETY: the freshly mapped region is valid for exactly `size` bytes.
        unsafe { crate::os::advise_guest_ram(ptr.as_ptr(), size) };
        Ok(Self {
            fd,
            ptr,
            size,
            base_ipa,
            low_size,
            high_base,
            aseg_dma_blocked: AtomicBool::new(false),
            tseg_dma_pages: AtomicU64::new(0),
            shared_with_external_worker: AtomicBool::new(false),
            smm_worker_gate: Mutex::new(()),
            dma_epoch: AtomicUsize::new(0),
            active_dma: [AtomicUsize::new(0), AtomicUsize::new(0)],
            dma_waiters: AtomicUsize::new(0),
            dma_drain_serialize: Mutex::new(()),
            dma_drained: (Mutex::new(()), Condvar::new()),
        })
    }

    /// Base guest physical address of the low (or sole) RAM span.
    pub const fn base_ipa(&self) -> u64 {
        self.base_ipa
    }

    /// Exclusive highest guest physical address covered by this RAM layout.
    pub const fn end_ipa(&self) -> u64 {
        if self.low_size < self.size {
            self.high_base + (self.size - self.low_size) as u64
        } else {
            self.base_ipa + self.size as u64
        }
    }

    /// Total size of guest RAM in bytes across all spans.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Size of the low RAM span in bytes (`== size()` when contiguous).
    pub const fn low_size(&self) -> usize {
        self.low_size
    }

    /// Size of the high RAM span in bytes (`0` when contiguous).
    pub const fn high_size(&self) -> usize {
        self.size - self.low_size
    }

    /// Guest physical base of the high RAM span (`None` when contiguous).
    pub const fn high_base(&self) -> Option<u64> {
        if self.low_size < self.size { Some(self.high_base) } else { None }
    }

    /// Enumerate the 1 (contiguous) or 2 (low + high split) guest RAM spans for KVM/HVF slot registration.
    pub fn ram_spans(&self) -> Vec<GuestRamSpan> {
        let mut spans = Vec::with_capacity(2);
        spans.push(GuestRamSpan {
            gpa: self.base_ipa,
            mem_offset: 0,
            size: self.low_size,
            host_ptr: self.ptr.as_ptr(),
        });
        let high_size = self.high_size();
        if high_size > 0 {
            // SAFETY: `self.low_size < self.size` inside `self.ptr..self.ptr + self.size`.
            let high_ptr = unsafe { self.ptr.as_ptr().add(self.low_size) };
            spans.push(GuestRamSpan {
                gpa: self.high_base,
                mem_offset: self.low_size,
                size: high_size,
                host_ptr: high_ptr,
            });
        }
        spans
    }

    /// Base host virtual address pointer (host-page aligned).
    pub const fn host_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Borrowed backing SHM file descriptor for `SCM_RIGHTS` sharing.
    pub fn fd(&self) -> BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.fd)
    }

    /// Raw backing SHM file descriptor for `SCM_RIGHTS` sharing.
    pub fn as_raw_fd(&self) -> RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.fd)
    }

    /// Map this RAM region into the active Hypervisor.framework VM at [`Self::base_ipa`].
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn map_into_vm(&self, vm: &Vm) -> Result<(), VmmError> {
        // SAFETY: `self.ptr` is host-page aligned and owned by `GuestMemory`; caller ensures
        // `GuestMemory` outlives the Stage-2 mapping (or unmaps before drop).
        unsafe { vm.map(self.ptr.as_ptr().cast(), self.base_ipa, self.size, MemoryFlags::READ_WRITE_EXEC) }
            .map_err(VmmError::from)
    }

    /// Unmap this RAM region from the active Hypervisor.framework VM.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn unmap_from_vm(&self, vm: &Vm) -> Result<(), VmmError> {
        vm.unmap(self.base_ipa, self.size).map_err(VmmError::from)
    }

    #[inline]
    fn acquire_dma_bucket(&self) -> usize {
        loop {
            let bucket = self.dma_epoch.load(Ordering::Acquire) & 1;
            self.active_dma[bucket].fetch_add(1, Ordering::SeqCst);
            // If `drain_inflight_dma` flipped `dma_epoch` concurrently, move into the
            // new generation so the drainer never waits on post-publication transfers
            // and this transfer resolves guest addresses after exclusions are visible.
            if (self.dma_epoch.load(Ordering::SeqCst) & 1) == bucket {
                return bucket;
            }
            self.release_dma_bucket(bucket);
        }
    }

    #[inline]
    fn release_dma_bucket(&self, bucket: usize) {
        if self.active_dma[bucket].fetch_sub(1, Ordering::SeqCst) == 1
            && self.dma_waiters.load(Ordering::SeqCst) != 0
        {
            // Pair with the waiter's check under the mutex to avoid lost wakeups.
            let _lock = self.dma_drained.0.lock().unwrap_or_else(|e| e.into_inner());
            self.dma_drained.1.notify_all();
        }
    }

    /// Begin a transfer before resolving any guest pointers for it.
    #[inline]
    pub fn begin_dma(&self) -> DmaGuard<'_> {
        let bucket = self.acquire_dma_bucket();
        DmaGuard { mem: DmaMemory::Borrowed(self), bucket }
    }

    /// A queued transfer carries the guard across the dispatcher/worker handoff.
    pub(crate) fn begin_owned_dma(self: &Arc<Self>) -> DmaGuard<'static> {
        let bucket = self.acquire_dma_bucket();
        DmaGuard { mem: DmaMemory::Owned(Arc::clone(self)), bucket }
    }

    /// Wait for previously resolved DMA pointers to retire after publishing exclusions.
    /// The caller must not hold a DMA guard for this memory.
    ///
    /// Flips the DMA generation so subsequent unrelated transfers enter the alternate
    /// bucket and cannot starve SMRAM closure.
    pub fn drain_inflight_dma(&self) {
        let _serialize = self.dma_drain_serialize.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.dma_epoch.fetch_xor(1, Ordering::SeqCst) & 1;
        let (lock, drained) = &self.dma_drained;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.dma_waiters.fetch_add(1, Ordering::SeqCst);
        while self.active_dma[old].load(Ordering::SeqCst) != 0 {
            guard = drained.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        self.dma_waiters.fetch_sub(1, Ordering::SeqCst);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn dma_drain_pending(&self) -> bool {
        // Acquiring this after registration means the drain entered Condvar::wait.
        let _lock = self.dma_drained.0.lock().unwrap();
        self.dma_waiters.load(Ordering::Acquire) != 0
    }

    /// Whether any ASEG or TSEG SMRAM DMA exclusion is currently active.
    pub fn has_smm_dma_exclusions(&self) -> bool {
        self.aseg_dma_blocked.load(Ordering::SeqCst)
            || (self.tseg_dma_pages.load(Ordering::SeqCst) & u64::from(u32::MAX)) != 0
    }

    /// Whether the raw backing `memfd` has been shared with an out-of-process worker
    /// (such as `guesthouse-nvfwd-worker` or `guesthouse-virgl-worker`).
    pub fn is_shared_with_external_worker(&self) -> bool {
        self.shared_with_external_worker.load(Ordering::SeqCst)
    }

    /// Record that the backing `memfd` is being shared with an out-of-process worker.
    /// Fails closed if any SMRAM DMA exclusions are already active, preventing workers from
    /// mapping guest memory that contains closed ASEG/TSEG regions.
    pub fn mark_shared_with_external_worker(&self) -> Result<(), VmmError> {
        let _gate = self.smm_worker_gate.lock().unwrap();
        if self.has_smm_dma_exclusions() {
            return Err(VmmError::unsupported(
                "cannot share guest RAM memfd with an external GPU worker while SMRAM DMA exclusions are active",
            ));
        }
        self.shared_with_external_worker.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Block device access to closed SMRAM without changing the backing spans used by KVM.
    /// `tseg_blocked` is a (base GPA, size in bytes) pair for a 4 KiB-aligned low RAM window.
    /// After expanding exclusions, call [`Self::drain_inflight_dma`] before remapping RAM.
    ///
    /// # Panics
    /// Panics if TSEG is invalid or an exclusion would affect worker-shared RAM.
    pub fn set_smm_dma_exclusions(&self, aseg_blocked: bool, tseg_blocked: Option<(u64, u64)>) {
        self.try_set_smm_dma_exclusions(aseg_blocked, tseg_blocked).unwrap_or_else(|err| panic!("{err}"));
    }

    /// Fallible form of [`Self::set_smm_dma_exclusions`] for callers racing worker startup.
    /// On error both exclusions remain unchanged.
    pub fn try_set_smm_dma_exclusions(
        &self,
        aseg_blocked: bool,
        tseg_blocked: Option<(u64, u64)>,
    ) -> Result<(), VmmError> {
        let pages = if let Some((base, size)) = tseg_blocked {
            if !base.is_multiple_of(4096)
                || !size.is_multiple_of(4096)
                || base >> 12 > u64::from(u32::MAX)
                || size >> 12 > u64::from(u32::MAX)
            {
                return Err(VmmError::bad_argument(
                    "TSEG base and size must fit in 32-bit 4 KiB page counts",
                ));
            }
            ((base >> 12) << 32) | (size >> 12)
        } else {
            0
        };
        let _gate = self.smm_worker_gate.lock().unwrap();
        if (aseg_blocked || pages != 0) && self.is_shared_with_external_worker() {
            return Err(VmmError::unsupported(
                "cannot enable SMRAM DMA exclusions on GuestMemory shared with an external worker",
            ));
        }
        self.aseg_dma_blocked.store(aseg_blocked, Ordering::SeqCst);
        self.tseg_dma_pages.store(pages, Ordering::SeqCst);
        Ok(())
    }
}

impl GuestPhysReader for GuestMemory {
    fn read_phys(&self, ipa: u64, buf: &mut [u8]) -> bool {
        self.read_bytes(ipa, buf).is_some()
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.size` originated from `libc::mmap` in `from_fd_sized`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.size);
        }
    }
}

fn validate_split_ram_layout(
    low_base: u64,
    low_limit: usize,
    high_base: u64,
    total_size: usize,
) -> io::Result<(usize, u64)> {
    let page = host_page_size() as u64;
    if total_size == 0
        || low_limit == 0
        || !(total_size as u64).is_multiple_of(page)
        || !(low_limit as u64).is_multiple_of(page)
        || !low_base.is_multiple_of(page)
        || !high_base.is_multiple_of(page)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("split RAM bases/sizes must be non-zero multiples of {page}"),
        ));
    }
    let low_size = total_size.min(low_limit);
    let low_end = low_base
        .checked_add(low_size as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "low RAM range overflow"))?;
    let high_size = total_size - low_size;
    if high_size > 0 {
        if high_base < low_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("high RAM base 0x{high_base:x} overlaps low RAM end 0x{low_end:x}"),
            ));
        }
        high_base
            .checked_add(high_size as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "high RAM range overflow"))?;
    }
    Ok((low_size, if high_size > 0 { high_base } else { 0 }))
}

fn validate_ram_layout(base_ipa: u64, size: usize) -> io::Result<()> {
    let page = host_page_size() as u64;
    if size == 0 || !(size as u64).is_multiple_of(page) || !base_ipa.is_multiple_of(page) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("RAM base 0x{base_ipa:x} and size 0x{size:x} must be non-zero multiples of {page}"),
        ));
    }
    let end = base_ipa
        .checked_add(size as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "RAM IPA range overflow"))?;
    if end > IPA_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("RAM end 0x{end:x} exceeds 40-bit IPA limit 0x{IPA_LIMIT:x}"),
        ));
    }
    Ok(())
}

/// Entitlement-free [`Stage2Mapper`] that records map/unmap operations for unit tests.
pub struct FakeStage2Mapper {
    mappings: std::sync::Mutex<Vec<(usize, u64, usize, bool)>>,
    ipa_limit: u64,
}

impl Default for FakeStage2Mapper {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeStage2Mapper {
    pub fn new() -> Self {
        Self::with_ipa_limit(IPA_LIMIT)
    }

    /// Construct a test mapper with a custom guest physical address limit (e.g. `1 << 48` on x86_64).
    pub fn with_ipa_limit(ipa_limit: u64) -> Self {
        Self { mappings: std::sync::Mutex::new(Vec::new()), ipa_limit }
    }

    /// Snapshot of currently active `(host_ptr_addr, ipa, size, writable)` mappings.
    pub fn mappings(&self) -> Vec<(usize, u64, usize, bool)> {
        self.mappings.lock().unwrap().clone()
    }
}

impl Stage2Mapper for FakeStage2Mapper {
    fn map(&self, host_ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
        let host_page = host_page_size();
        let page = host_page as u64;
        if host_ptr.is_null()
            || size == 0
            || !(host_ptr as usize).is_multiple_of(host_page)
            || !ipa.is_multiple_of(page)
            || !(size as u64).is_multiple_of(page)
        {
            return Err(VmmError::bad_argument("null, empty or unaligned Stage-2 mapping"));
        }
        let end =
            ipa.checked_add(size as u64).ok_or_else(|| VmmError::bad_argument("Stage-2 IPA overflow"))?;
        if end > self.ipa_limit {
            return Err(VmmError::bad_argument("Stage-2 mapping exceeds IPA limit"));
        }
        let mut guard = self.mappings.lock().unwrap();
        for &(_, existing_ipa, existing_size, _) in guard.iter() {
            let existing_end = existing_ipa + existing_size as u64;
            if ipa < existing_end && end > existing_ipa {
                return Err(VmmError::Exists);
            }
        }
        guard.push((host_ptr as usize, ipa, size, writable));
        Ok(())
    }

    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        let mut guard = self.mappings.lock().unwrap();
        let pos = guard
            .iter()
            .position(|&(_, m_ipa, m_size, _)| m_ipa == ipa && m_size == size)
            .ok_or_else(|| VmmError::bad_argument("unknown Stage-2 mapping"))?;
        guard.remove(pos);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn sealed_hugetlb_memfd() -> Option<OwnedFd> {
    let flags = libc::MFD_HUGETLB | libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC;
    // SAFETY: name is NUL terminated. Some hosts restrict hugetlbfs to privileged processes.
    let raw = unsafe { libc::memfd_create(c"huge-ram-test".as_ptr(), flags) };
    if raw < 0 {
        return None;
    }
    // SAFETY: take ownership of the new descriptor. Leave the file empty so tests
    // need no huge page pool and can check rejection before the size check.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    assert_eq!(unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, seals) }, 0);
    Some(fd)
}

#[cfg(test)]
mod tests;
