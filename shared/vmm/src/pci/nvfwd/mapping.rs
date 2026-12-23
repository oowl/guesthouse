// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared BAR backing for nvfwd and virtio-gpu. Neither a Stage-2 owner nor a
//! mapped page holds a reference back to the device or the Stage-2 mapper.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::os::{create_guest_ram_fd, host_page_size};

const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
const DMA_BUF_MAGIC: u64 = 0x444d_4142;
const HUGETLBFS_MAGIC: u64 = 0x9584_58f6;
const NVIDIA_RM_MAJOR: u32 = 195;
// devtmpfs uses the same magic as tmpfs.
const TMPFS_MAGIC: u64 = 0x0102_1994;
const GUARD_FLAGS: i32 = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;

fn try_reserve_guard(addr: *mut libc::c_void, size: usize) -> bool {
    // SAFETY: NOREPLACE claims only a vacant range, without overwriting any
    // mapping another thread acquired after a failed overlay.
    let ptr =
        unsafe { libc::mmap(addr, size, libc::PROT_NONE, GUARD_FLAGS | libc::MAP_FIXED_NOREPLACE, -1, 0) };
    if ptr == addr {
        return true;
    }
    if ptr != libc::MAP_FAILED {
        // SAFETY: an older kernel ignored NOREPLACE. We own only the
        // anonymous mapping it returned at a different address.
        unsafe { libc::munmap(ptr, size) };
    }
    false
}

pub(super) fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

pub(super) fn check_range(offset: u64, len: u64, limit: u64) -> io::Result<()> {
    let page = host_page_size() as u64;
    if len == 0
        || !offset.is_multiple_of(page)
        || !len.is_multiple_of(page)
        || offset.checked_add(len).is_none_or(|end| end > limit)
    {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Overlay {
    NvfwdWindow { pgoff: u64 },
    NvfwdUvm { address: u64 },
    Blob,
}

#[derive(Debug)]
pub(crate) enum OverlayError {
    /// The aperture is intact. Return the original errno to the worker.
    Transient(io::Error),
    /// Ownership is uncertain. Detach Stage-2 before any further worker I/O.
    Fatal,
}

impl From<io::Error> for OverlayError {
    fn from(err: io::Error) -> Self {
        Self::Transient(err)
    }
}

impl From<OverlayError> for io::Error {
    fn from(err: OverlayError) -> Self {
        match err {
            OverlayError::Transient(err) => err,
            OverlayError::Fatal => Self::from_raw_os_error(libc::ENOTRECOVERABLE),
        }
    }
}

fn fs_magic(fd: &OwnedFd) -> io::Result<u64> {
    // SAFETY: fstatfs fills a plain C output struct for this live descriptor.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &raw mut fs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fs.f_type as u64)
}

fn validate_fd(fd: &OwnedFd, len: u64, overlay: Overlay) -> io::Result<libc::off_t> {
    let offset = match overlay {
        Overlay::NvfwdWindow { pgoff } => pgoff,
        Overlay::NvfwdUvm { address } => address,
        Overlay::Blob => 0,
    };
    check_range(offset, len, libc::off_t::MAX as u64)?;
    let raw = fd.as_raw_fd();
    // Check the shrink seal BEFORE taking a size snapshot to prevent a worker
    // shrinking a memfd and then adding the seal between the two checks.
    // SAFETY: F_GET_SEALS queries an open descriptor.
    let seals = unsafe { libc::fcntl(raw, libc::F_GET_SEALS) };
    // SAFETY: fstat fills a plain C struct. Use the FD-only syscall on x86_64
    // since libc may otherwise issue newfstatat, forbidden by the VMM jail.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    #[cfg(target_arch = "x86_64")]
    let rc = unsafe { libc::syscall(libc::SYS_fstat, raw, &raw mut stat) };
    #[cfg(not(target_arch = "x86_64"))]
    let rc = unsafe { libc::fstat(raw, &raw mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = stat.st_mode & libc::S_IFMT;
    let large_enough = stat.st_size >= (offset + len) as i64;
    let sealed_memfd =
        kind == libc::S_IFREG && seals >= 0 && seals & libc::F_SEAL_SHRINK != 0 && large_enough;
    // A hugetlb memfd can also have seals. Its mmap rounds len up to a
    // huge page, which could extend MAP_FIXED past the checked range.
    if sealed_memfd && fs_magic(fd)? == HUGETLBFS_MAGIC {
        return Err(invalid());
    }
    let major = libc::major(stat.st_rdev);
    let valid = match overlay {
        Overlay::Blob => {
            sealed_memfd
                || (seals < 0
                    && matches!(kind, libc::S_IFREG | 0)
                    && large_enough
                    && fs_magic(fd)? == DMA_BUF_MAGIC)
        }
        Overlay::NvfwdWindow { .. } => sealed_memfd || (kind == libc::S_IFCHR && major == NVIDIA_RM_MAJOR),
        Overlay::NvfwdUvm { .. } => kind == libc::S_IFCHR && major != 0 && fs_magic(fd)? == TMPFS_MAGIC,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(offset as libc::off_t)
}

/// Owns the reservation and its overlays, except ranges lost on a failed remap.
pub(super) struct Mapping {
    pub ptr: *mut u8,
    pub size: usize,
    // Half-open byte offsets into the original reservation.
    unverified_ranges: Mutex<Vec<(usize, usize)>>,
}

// SAFETY: The allocation can be released on any thread. Its address and size
// are immutable, and the proxy serializes remaps without creating Rust slices.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    fn new(ptr: *mut libc::c_void, size: usize) -> Arc<Self> {
        // Remaps are serialized and stop on the first fatal error. Reserve its
        // entry now to avoid allocating while Stage-2 may span a hole.
        Arc::new(Self { ptr: ptr.cast(), size, unverified_ranges: Mutex::new(Vec::with_capacity(1)) })
    }

    fn reserve(size: usize, prot: i32, flags: i32, raw: i32) -> io::Result<Arc<Self>> {
        // SAFETY: the sealed memfd covers size bytes or the mapping is anonymous.
        // Mapping owns the whole kernel-selected range, including later overlays.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), size, prot, flags, raw, 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mapping = Self::new(ptr, size);
        if ptr.is_null() {
            return Err(invalid());
        }
        Ok(mapping)
    }

    pub fn uvm(fd: OwnedFd, address: u64, len: u64) -> io::Result<Arc<Self>> {
        if address < 1 << 32 {
            return Err(invalid());
        }
        check_range(address, len, 0x7fff_ffff_f000)?;
        // The UVM driver's file offset must match the userspace virtual address.
        let offset = validate_fd(&fd, len, Overlay::NvfwdUvm { address });
        // Unit tests use a sparse sealed file in place of a physical UVM device.
        #[cfg(test)]
        let offset = offset.or_else(|_| validate_fd(&fd, len, Overlay::NvfwdWindow { pgoff: address }));
        let offset = offset?;
        let addr = usize::try_from(address).map_err(|_| invalid())? as *mut libc::c_void;
        let size = usize::try_from(len).map_err(|_| invalid())?;
        // SAFETY: NOREPLACE forbids clobbering any existing VMM address range.
        let ptr = unsafe {
            libc::mmap(addr, size, RW, libc::MAP_SHARED | libc::MAP_FIXED_NOREPLACE, fd.as_raw_fd(), offset)
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        drop(fd);
        let mapping = Self::new(ptr, size);
        // Older kernels may ignore NOREPLACE and choose another address.
        if ptr != addr {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        Ok(mapping)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let ranges = self.unverified_ranges.get_mut().unwrap_or_else(|e| e.into_inner());
        ranges.sort_unstable();
        let mut start = 0;
        // The end sentinel also releases the final owned suffix.
        for (skip, resume) in ranges.iter().copied().chain([(self.size, self.size)]) {
            if start < skip {
                // SAFETY: last reference. Only unmap the gap between unverified
                // intervals, even when those intervals overlap.
                unsafe { libc::munmap(self.ptr.wrapping_add(start).cast(), skip - start) };
            }
            start = start.max(resume);
        }
    }
}

pub(crate) struct HostmemBacking {
    pub(super) mapping: Arc<Mapping>,
    fd: Option<OwnedFd>,
    poisoned: AtomicBool,
    #[cfg(test)]
    pub(super) fail_overlay: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) fail_restore: AtomicBool,
}

impl HostmemBacking {
    pub fn new_shared_memfd(size: u64) -> io::Result<Self> {
        Self::new(size, true)
    }

    pub fn new_aperture(size: u64) -> io::Result<Self> {
        Self::new(size, false)
    }

    /// Before Stage-2 registration, put a fault-injection aperture away from
    /// the kernel's ordinary mmap search so unrelated tests cannot claim its hole.
    #[cfg(test)]
    pub(super) fn place_test_aperture(&mut self, address: usize) {
        assert!(self.fd.is_none());
        assert_eq!(Arc::strong_count(&self.mapping), 1);
        let addr = address as *mut libc::c_void;
        let size = self.size();
        assert!(try_reserve_guard(addr, size));
        self.mapping = Mapping::new(addr, size);
    }

    fn new(size: u64, shared: bool) -> io::Result<Self> {
        check_range(0, size, isize::MAX as u64)?;
        if !size.is_power_of_two() {
            return Err(invalid());
        }
        let size = size as usize;
        let fd = shared.then(|| create_guest_ram_fd(size)).transpose()?;
        let (prot, flags, raw) = match &fd {
            Some(fd) => (RW, libc::MAP_SHARED | libc::MAP_NORESERVE, fd.as_raw_fd()),
            None => (libc::PROT_NONE, GUARD_FLAGS, -1),
        };
        let mapping = Mapping::reserve(size, prot, flags, raw)?;
        Ok(Self {
            mapping,
            fd,
            poisoned: AtomicBool::new(false),
            #[cfg(test)]
            fail_overlay: Mutex::new(None),
            #[cfg(test)]
            fail_restore: AtomicBool::new(false),
        })
    }

    /// Reserve a copy-on-write view of the slots IPC file. Pages initially
    /// share the same data. The first VMM write isolates a completion header
    /// from any driver operation still running in a disconnected worker.
    pub(super) fn private_view(&self) -> io::Result<Arc<Mapping>> {
        let fd = self.fd().ok_or_else(invalid)?;
        Mapping::reserve(self.size(), RW, libc::MAP_PRIVATE | libc::MAP_NORESERVE, fd.as_raw_fd())
    }

    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.fd.as_ref().map(AsFd::as_fd)
    }

    pub fn ptr(&self) -> *mut u8 {
        self.mapping.ptr
    }

    pub fn size(&self) -> usize {
        self.mapping.size
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn check(&self, offset: u64, len: u64) -> Result<(), OverlayError> {
        if self.is_poisoned() {
            return Err(OverlayError::Fatal);
        }
        Ok(check_range(offset, len, self.size() as u64)?)
    }

    fn poison(&self, offset: u64, len: u64) -> OverlayError {
        let mut ranges = self.mapping.unverified_ranges.lock().unwrap();
        ranges.push((offset as usize, (offset + len) as usize));
        self.poisoned.store(true, Ordering::Release);
        OverlayError::Fatal
    }

    pub fn overlay(
        &self,
        offset: u64,
        len: u64,
        prot: u32,
        kind: Overlay,
        fd: OwnedFd,
    ) -> Result<(), OverlayError> {
        self.check(offset, len)?;
        let read_only_rm = matches!(kind, Overlay::NvfwdWindow { .. }) && prot == libc::PROT_READ as u32;
        if matches!(kind, Overlay::NvfwdUvm { .. }) || (prot != RW as u32 && !read_only_rm) {
            return Err(invalid().into());
        }
        let pgoff = validate_fd(&fd, len, kind)?;
        // mmap has its own file reference. Never keep a worker's GPU FD in the VMM.
        if let Err(err) = self.replace(offset, len, Some(fd.as_fd()), pgoff, prot as i32, 0) {
            // Linux may remove the old VMA before the device mmap fails. Even
            // EEXIST cannot distinguish the old VMA from a new occupant.
            let addr = self.ptr().wrapping_add(offset as usize).cast();
            if try_reserve_guard(addr, len as usize) {
                return Err(OverlayError::Transient(err));
            }
            return Err(self.poison(offset, len));
        }
        Ok(())
    }

    pub fn restore(&self, offset: u64, len: u64) -> Result<(), OverlayError> {
        self.check(offset, len)?;
        if self.replace(offset, len, self.fd(), offset as libc::off_t, RW, libc::MAP_NORESERVE).is_err() {
            return Err(self.poison(offset, len));
        }
        Ok(())
    }

    fn replace(
        &self,
        offset: u64,
        len: u64,
        fd: Option<BorrowedFd<'_>>,
        pgoff: libc::off_t,
        prot: i32,
        flags: i32,
    ) -> io::Result<()> {
        #[cfg(test)]
        if flags == 0
            && let Some(after_unmap) = self.fail_overlay.lock().unwrap().take()
        {
            // SAFETY: emulate a device mmap failing after removing this validated VMA.
            let rc = unsafe { libc::munmap(self.ptr().wrapping_add(offset as usize).cast(), len as usize) };
            assert_eq!(rc, 0);
            after_unmap();
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        #[cfg(test)]
        if flags == libc::MAP_NORESERVE && self.fail_restore.swap(false, Ordering::AcqRel) {
            // SAFETY: emulate a kernel failure after removing this validated VMA.
            unsafe { libc::munmap(self.ptr().wrapping_add(offset as usize).cast(), len as usize) };
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        let (prot, flags, raw, pgoff) = match fd {
            Some(fd) => (prot, libc::MAP_SHARED | flags, fd.as_raw_fd(), pgoff),
            None => (libc::PROT_NONE, GUARD_FLAGS, -1, 0),
        };
        // SAFETY: callers serialize changes and validate the entire page range.
        // Only pages in this owned, stable aperture are replaced.
        let ptr = unsafe {
            libc::mmap(
                self.ptr().wrapping_add(offset as usize).cast(),
                len as usize,
                prot,
                libc::MAP_FIXED | flags,
                raw,
                pgoff,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A volatile read from a guard would fault. Inspect the VMA instead.
#[cfg(test)]
pub(crate) fn assert_guard(ptr: usize) {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let line = maps
        .lines()
        .find(|line| {
            let (start, end) = line.split_whitespace().next().unwrap().split_once('-').unwrap();
            let start = usize::from_str_radix(start, 16).unwrap();
            let end = usize::from_str_radix(end, 16).unwrap();
            (start..end).contains(&ptr)
        })
        .expect("missing anonymous guard VMA");
    let fields: Vec<_> = line.split_whitespace().collect();
    assert_eq!(fields[1], "---p", "{line}");
    assert_eq!(fields[4], "0", "{line}");
}

#[test]
fn uvm_fd_policy_rejects_even_a_large_shrink_sealed_file() {
    // Exercise the production validator directly, before Mapping::uvm's
    // test-only substitution for the NVIDIA driver.
    let address = 8 << 30;
    let len = host_page_size() as u64;
    let fd = create_guest_ram_fd((address + len) as usize).unwrap();
    assert!(validate_fd(&fd, len, Overlay::NvfwdUvm { address }).is_err());
    assert!(validate_fd(&fd, len, Overlay::NvfwdWindow { pgoff: address }).is_ok());
}

#[test]
fn shrink_sealed_hugetlb_memfd_cannot_extend_a_fixed_overlay() {
    use std::os::fd::FromRawFd;

    let flags = libc::MFD_HUGETLB | libc::MFD_HUGE_2MB | libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC;
    // SAFETY: returns a fresh descriptor. No huge pages need to be populated.
    let raw = unsafe { libc::memfd_create(c"huge".as_ptr(), flags) };
    if raw < 0 {
        // Some hosts lack hugetlb support or restrict its use.
        assert!(matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM | libc::EINVAL | libc::ENODEV | libc::ENOSYS)
        ));
        return;
    }
    // SAFETY: memfd_create returned this uniquely owned fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: both operations act on this still empty file.
    assert_eq!(unsafe { libc::ftruncate(raw, 2 << 20) }, 0);
    assert_eq!(unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) }, 0);
    assert_eq!(fs_magic(&fd).unwrap(), HUGETLBFS_MAGIC);
    for kind in [Overlay::NvfwdWindow { pgoff: 0 }, Overlay::Blob] {
        assert_eq!(
            validate_fd(&fd, host_page_size() as u64, kind).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
    }
}
