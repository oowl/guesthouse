// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The window and arena slots shared by both GPU-PV channels.

use std::io;
use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

use crate::mem::validate_memfd_page_size;
use crate::os::host_page_size;
use crate::traits::Stage2Mapper;

const READ_WRITE: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;
const GPA_LIMIT: u64 = 1 << 48;
const MAX_ARENAS: usize = 16;
const DMA_BUF_MAGIC: u64 = 0x444d_4142;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn try_reserve_guard(addr: *mut libc::c_void, size: usize) -> bool {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE;
    // SAFETY: NOREPLACE can only claim a vacant range. Even an intact old VMA
    // is indistinguishable from a new occupant after a failed MAP_FIXED.
    let ptr = unsafe { libc::mmap(addr, size, libc::PROT_NONE, flags, -1, 0) };
    if ptr == addr {
        return true;
    }
    if ptr != libc::MAP_FAILED {
        // SAFETY: an older kernel ignored NOREPLACE and chose a different address.
        unsafe { libc::munmap(ptr, size) };
    }
    false
}

fn page_range(gpa: u64, len: u64) -> io::Result<Range<u64>> {
    let page = host_page_size() as u64;
    if len == 0 || !len.is_multiple_of(page) || !gpa.is_multiple_of(page) {
        return Err(invalid("GPU-PV mapping must cover whole pages"));
    }
    let end = gpa.checked_add(len).ok_or_else(|| invalid("GPU-PV mapping overflows GPA space"))?;
    Ok(gpa..end)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackingKind {
    Window,
    Buffer,
}

fn validate_fd(fd: &OwnedFd, len: u64, kind: BackingKind) -> io::Result<()> {
    // Check immutability before taking the size snapshot. Otherwise a peer can
    // truncate and then seal between fstat and F_GET_SEALS, causing guest SIGBUS.
    // SAFETY: F_GET_SEALS reads the seals of the live descriptor.
    let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
    if seals >= 0 {
        let required = match kind {
            BackingKind::Window => libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
            BackingKind::Buffer => libc::F_SEAL_SHRINK,
        };
        if seals & required != required {
            return Err(invalid("GPU-PV backing lacks required size seals"));
        }
        validate_memfd_page_size(fd.as_raw_fd())?;
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINVAL) {
            return Err(err);
        }
        if kind == BackingKind::Window {
            return Err(invalid("GPU-PV window requires a size-sealed memfd"));
        }
        // Only a DMA-BUF has a kernel-fixed size without a shrink seal.
        // SAFETY: fstatfs fills a plain C struct for an open descriptor.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(fd.as_raw_fd(), &raw mut fs) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if fs.f_type as u64 != DMA_BUF_MAGIC {
            return Err(invalid("GPU-PV buffer requires a sealed memfd or DMA-BUF"));
        }
    }

    // SAFETY: fstat fills a plain C struct for an open descriptor. Use the
    // descriptor-only syscall where glibc may use newfstatat in the VMM jail.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let rc = unsafe { libc::syscall(libc::SYS_fstat, fd.as_raw_fd(), &raw mut stat) };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let file_type = stat.st_mode & libc::S_IFMT;
    // Anonymous DMA-BUF inodes can have no file type bits.
    if file_type != libc::S_IFREG && !(seals < 0 && file_type == 0) {
        return Err(invalid("invalid GPU-PV backing file type"));
    }
    if stat.st_size < 0 || (stat.st_size as u64) < len {
        return Err(invalid("GPU-PV backing file is too small"));
    }
    Ok(())
}

#[cfg(test)]
type RemapFault = Box<dyn FnOnce(usize, usize) + Send>;

/// The same owner works for the sealed window and for each independent arena. It must
/// never own the mapper itself, since KVM keeps an Arc to this object in its slot table.
struct SlotBacking {
    ptr: *mut u8,
    size: usize,
    fd: OwnedFd,
    // Half-open byte offsets into the slot. Ownership ends immediately on
    // failure, even if KVM holds the final Arc until a later unmap succeeds.
    unverified_ranges: Mutex<Vec<Range<usize>>>,
    #[cfg(test)]
    fail_remap: Mutex<Option<RemapFault>>,
}

// SAFETY: An mmap can be released on any thread. We never form Rust references to its
// contents, and all changes to the host mappings are serialized by the window lock.
unsafe impl Send for SlotBacking {}
// SAFETY: Only the guest accesses the bytes. The pointer and descriptor are immutable.
unsafe impl Sync for SlotBacking {}

impl SlotBacking {
    fn map(fd: OwnedFd, size: usize, kind: BackingKind) -> io::Result<Arc<Self>> {
        validate_fd(&fd, size as u64, kind)?;
        let flags = match kind {
            BackingKind::Window => libc::MAP_SHARED | libc::MAP_NORESERVE,
            BackingKind::Buffer => libc::MAP_SHARED,
        };
        // SAFETY: The kernel chooses an unused range. Drop owns the entire mapping.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), size, READ_WRITE, flags, fd.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Remaps stop at the first fatal error. Allocate the entry before a
        // failed MAP_FIXED can leave a hole covered by Stage-2.
        let unverified_ranges = Mutex::new(Vec::with_capacity(1));
        Ok(Arc::new(Self {
            ptr: ptr.cast(),
            size,
            fd,
            unverified_ranges,
            #[cfg(test)]
            fail_remap: Mutex::new(None),
        }))
    }

    fn register(self: &Arc<Self>, stage2: &dyn Stage2Mapper, gpa: u64) -> io::Result<()> {
        // SAFETY: The slot and the window both retain this page-aligned shared mapping.
        // Overlays replace whole pages in place with the same permissions.
        unsafe { stage2.map_shared_slice(self.ptr, gpa, self.size, true, self.clone()) }
            .map_err(io::Error::other)
    }

    fn replace(&self, offset: usize, len: usize, overlay: Option<&OwnedFd>) -> io::Result<()> {
        let addr = self.ptr.wrapping_add(offset).cast();
        #[cfg(test)]
        if let Some(fault) = self.fail_remap.lock().unwrap().take() {
            fault(addr as usize, len);
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        let (file, file_offset, extra_flags) = match overlay {
            Some(fd) => (fd, 0, 0),
            None => (&self.fd, offset as libc::off_t, libc::MAP_NORESERVE),
        };
        let flags = libc::MAP_SHARED | libc::MAP_FIXED | extra_flags;
        // SAFETY: the caller checked the entire range and backing descriptor.
        // The slot lock serializes replacements with teardown.
        let ptr = unsafe { libc::mmap(addr, len, READ_WRITE, flags, file.as_raw_fd(), file_offset) };
        if ptr == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }
}

impl Drop for SlotBacking {
    fn drop(&mut self) {
        let ranges = self.unverified_ranges.get_mut().unwrap_or_else(|e| e.into_inner());
        ranges.sort_unstable_by_key(|r| r.start);
        let mut start = 0;
        for range in ranges.iter().chain([&(self.size..self.size)]) {
            if start < range.start {
                // SAFETY: the last owner releases only known mappings between
                // unverified ranges, including any verified suffix.
                unsafe { libc::munmap(self.ptr.wrapping_add(start).cast(), range.start - start) };
            }
            start = start.max(range.end);
        }
    }
}

struct Arena {
    owner_key: u8,
    range: Range<u64>,
    backing: Arc<SlotBacking>,
}

struct Slots {
    window: Option<Arc<SlotBacking>>,
    arenas: Vec<Arena>,
    closing: bool,
}

impl Slots {
    fn active_window(&self) -> io::Result<&SlotBacking> {
        self.window
            .as_deref()
            .filter(|_| !self.closing)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "GPU-PV window has been detached"))
    }
}

/// A sealed-memfd aperture with one stable Stage-2 slot. DMA-BUF overlays change the
/// pages behind that slot without changing its host address or allocating more slots.
pub struct GpupvIomemWindow {
    gpa_base: u64,
    size: usize,
    arena_bounds: Range<u64>,
    stage2: Arc<dyn Stage2Mapper>,
    slots: Mutex<Slots>,
}

impl GpupvIomemWindow {
    pub fn from_sealed_memfd(
        fd: OwnedFd,
        gpa_base: u64,
        size: usize,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        let arena_start = gpa_base.saturating_add(size as u64);
        let arena_end = arena_start.saturating_add(size as u64);
        Self::with_arena_bounds(fd, gpa_base, size, arena_start..arena_end, stage2)
    }

    /// The machine must reserve `arena_bounds` exclusively for `GPUPV_EVT_ARENA`,
    /// outside guest RAM and chipset, firmware and PCI apertures.
    pub fn with_arena_bounds(
        fd: OwnedFd,
        gpa_base: u64,
        size: usize,
        arena_bounds: Range<u64>,
        stage2: Arc<dyn Stage2Mapper>,
    ) -> io::Result<Arc<Self>> {
        let range = page_range(gpa_base, size as u64)?;
        let page = host_page_size() as u64;
        if range.end > GPA_LIMIT
            || arena_bounds.is_empty()
            || !arena_bounds.start.is_multiple_of(page)
            || !arena_bounds.end.is_multiple_of(page)
            || arena_bounds.end > GPA_LIMIT
            || (arena_bounds.start < range.end && range.start < arena_bounds.end)
        {
            return Err(invalid("invalid GPU-PV window or arena aperture"));
        }

        let window = SlotBacking::map(fd, size, BackingKind::Window)?;
        window.register(stage2.as_ref(), gpa_base)?;
        let slots = Slots { window: Some(window), arenas: Vec::new(), closing: false };
        Ok(Arc::new(Self { gpa_base, size, arena_bounds, stage2, slots: Mutex::new(slots) }))
    }

    #[inline]
    pub const fn gpa_base(&self) -> u64 {
        self.gpa_base
    }

    #[inline]
    pub const fn size(&self) -> usize {
        self.size
    }

    pub fn map_dmabuf(&self, gpa: u64, len: u64, fd: &OwnedFd) -> io::Result<()> {
        self.replace_pages(gpa, len, Some(fd))
    }

    pub fn restore_window(&self, gpa: u64, len: u64) -> io::Result<()> {
        self.replace_pages(gpa, len, None)
    }

    #[cfg(test)]
    pub(super) fn fail_next_remap(&self, fault: impl FnOnce(usize, usize) + Send + 'static) {
        let slots = self.slots.lock().unwrap();
        *slots.active_window().unwrap().fail_remap.lock().unwrap() = Some(Box::new(fault));
    }

    fn replace_pages(&self, gpa: u64, len: u64, overlay: Option<&OwnedFd>) -> io::Result<()> {
        let range = page_range(gpa, len)?;
        if range.start < self.gpa_base || range.end > self.gpa_base + self.size as u64 {
            return Err(invalid("GPU-PV mapping lies outside the window"));
        }
        let offset = (gpa - self.gpa_base) as usize;
        let mut slots = self.slots.lock().unwrap();
        let window = slots.active_window()?;
        if let Some(fd) = overlay {
            validate_fd(fd, len, BackingKind::Buffer)?;
        }
        let len = len as usize;
        if let Err(err) = window.replace(offset, len, overlay) {
            let addr = window.ptr.wrapping_add(offset).cast();
            if overlay.is_some() && try_reserve_guard(addr, len) {
                return Err(err);
            }
            window.unverified_ranges.lock().unwrap().push(offset..offset + len);
            slots.closing = true;
            // Retain the owner for a later retry if revocation itself fails.
            if self.stage2.unmap(self.gpa_base, self.size).is_ok() {
                slots.window = None;
            }
            return Err(io::Error::from_raw_os_error(libc::ENOTRECOVERABLE));
        }
        Ok(())
    }

    pub fn map_arena(&self, gpa: u64, size: u64, fd: OwnedFd) -> io::Result<()> {
        // Keep direct callers independent of both channel roles.
        self.map_arena_for_channel(u8::MAX, gpa, size, fd)
    }

    pub(super) fn map_arena_for_channel(
        &self,
        owner_key: u8,
        gpa: u64,
        size: u64,
        fd: OwnedFd,
    ) -> io::Result<()> {
        let range = page_range(gpa, size)?;
        if range.start < self.arena_bounds.start || range.end > self.arena_bounds.end {
            return Err(invalid("GPU-PV arena lies outside its aperture"));
        }
        let size = usize::try_from(size).map_err(|_| invalid("GPU-PV arena size exceeds usize"))?;
        let mut slots = self.slots.lock().unwrap();
        slots.active_window()?;
        let previous = slots.arenas.iter().position(|a| a.owner_key == owner_key);
        if previous.is_none() && slots.arenas.len() >= MAX_ARENAS {
            return Err(invalid("too many GPU-PV arenas"));
        }
        if slots
            .arenas
            .iter()
            .any(|a| a.owner_key != owner_key && range.start < a.range.end && a.range.start < range.end)
        {
            return Err(invalid("GPU-PV arena overlaps an existing mapping"));
        }
        let backing = SlotBacking::map(fd, size, BackingKind::Buffer)?;
        if let Some(index) = previous {
            // A borrowing mapper still needs our Arc if unmap fails.
            let old = &slots.arenas[index];
            self.stage2.unmap(old.range.start, old.backing.size).map_err(io::Error::other)?;
            slots.arenas.swap_remove(index);
        }
        backing.register(self.stage2.as_ref(), gpa)?;
        slots.arenas.push(Arena { owner_key, range, backing });
        Ok(())
    }

    /// Retain any failed slots and their owners so that another call can retry removal.
    pub fn unmap_all(&self) {
        let mut slots = self.slots.lock().unwrap();
        slots.closing = true;
        slots.arenas.retain(|a| self.stage2.unmap(a.range.start, a.backing.size).is_err());
        if slots.window.is_some() && self.stage2.unmap(self.gpa_base, self.size).is_ok() {
            slots.window = None;
        }
    }
}

impl Drop for GpupvIomemWindow {
    fn drop(&mut self) {
        self.unmap_all();
        // On a failed final unmap KVM still owns the slot. For a borrowing mapper with
        // no owner of its own, keep the mapping live rather than leave a dangling slot.
        let slots = self.slots.get_mut().unwrap();
        for backing in slots.window.take().into_iter().chain(slots.arenas.drain(..).map(|a| a.backing)) {
            if Arc::strong_count(&backing) == 1 {
                std::mem::forget(backing);
            }
        }
    }
}
