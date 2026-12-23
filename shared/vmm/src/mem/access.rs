// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reading, writing and clearing guest memory.

use super::*;

/// Copy from concurrently guest-accessible RAM with relaxed atomic loads.
/// Use the same aligned word width as VMBus and SynIC. Protocol-specific
/// publication barriers belong to the caller.
///
/// # Safety
/// `src` must be valid for atomic access to `dst.len()` bytes and must not overlap `dst`.
pub(crate) unsafe fn volatile_copy_from_guest(mut src: *const u8, dst: &mut [u8]) {
    let mut dst_ptr = dst.as_mut_ptr();
    let mut rem = dst.len();
    while rem > 0 && !(src as usize).is_multiple_of(4) {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            *dst_ptr = AtomicU8::from_ptr(src.cast_mut()).load(Ordering::Relaxed);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
    while rem >= 4 {
        // SAFETY: `src` is 4-byte aligned and valid for 4 bytes; `dst_ptr` may be unaligned.
        unsafe {
            let word = AtomicU32::from_ptr(src.cast_mut().cast()).load(Ordering::Relaxed);
            core::ptr::write_unaligned(dst_ptr.cast::<u32>(), word);
            src = src.add(4);
            dst_ptr = dst_ptr.add(4);
        }
        rem -= 4;
    }
    while rem > 0 {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            *dst_ptr = AtomicU8::from_ptr(src.cast_mut()).load(Ordering::Relaxed);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
}

/// Copy into concurrently guest-accessible RAM with relaxed atomic stores.
///
/// # Safety
/// `dst` must be valid for atomic access to `src.len()` bytes and must not overlap `src`.
pub(crate) unsafe fn volatile_copy_to_guest(src: &[u8], mut dst: *mut u8) {
    let mut src_ptr = src.as_ptr();
    let mut rem = src.len();
    while rem > 0 && !(dst as usize).is_multiple_of(4) {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(*src_ptr, Ordering::Relaxed);
            src_ptr = src_ptr.add(1);
            dst = dst.add(1);
        }
        rem -= 1;
    }
    while rem >= 4 {
        // SAFETY: `dst` is 4-byte aligned and valid for 4 bytes; `src_ptr` may be unaligned.
        unsafe {
            let word = core::ptr::read_unaligned(src_ptr.cast::<u32>());
            AtomicU32::from_ptr(dst.cast()).store(word, Ordering::Relaxed);
            src_ptr = src_ptr.add(4);
            dst = dst.add(4);
        }
        rem -= 4;
    }
    while rem > 0 {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(*src_ptr, Ordering::Relaxed);
            src_ptr = src_ptr.add(1);
            dst = dst.add(1);
        }
        rem -= 1;
    }
}

/// Zero `len` bytes in concurrently guest-accessible RAM at `dst` with relaxed atomic stores.
///
/// # Safety
/// `dst` must be valid for atomic access to `len` bytes.
pub(crate) unsafe fn volatile_zero_guest(mut dst: *mut u8, mut len: usize) {
    while len > 0 && !(dst as usize).is_multiple_of(4) {
        // SAFETY: `len > 0`; `dst` is valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(0, Ordering::Relaxed);
            dst = dst.add(1);
        }
        len -= 1;
    }
    while len >= 4 {
        // SAFETY: `dst` is 4-byte aligned and valid for 4 bytes.
        unsafe {
            AtomicU32::from_ptr(dst.cast()).store(0, Ordering::Relaxed);
            dst = dst.add(4);
        }
        len -= 4;
    }
    while len > 0 {
        // SAFETY: `len > 0`; `dst` is valid for 1 byte.
        unsafe {
            AtomicU8::from_ptr(dst).store(0, Ordering::Relaxed);
            dst = dst.add(1);
        }
        len -= 1;
    }
}

impl GuestMemory {
    /// Validate that `[gpa, gpa + len)` lies completely within one DMA-accessible guest RAM
    /// span and return the byte offset into the backing shared memory mapping.
    #[inline]
    pub fn checked_offset(&self, gpa: u64, len: usize) -> Option<usize> {
        if len != 0 {
            let end = gpa.checked_add(len as u64)?;
            if gpa < X86_SMRAM_ASEG_BASE + X86_SMRAM_ASEG_SIZE
                && end > X86_SMRAM_ASEG_BASE
                && self.aseg_dma_blocked.load(Ordering::Acquire)
            {
                return None;
            }
            let pages = self.tseg_dma_pages.load(Ordering::Acquire);
            let size = (pages & u64::from(u32::MAX)) << 12;
            let base = (pages >> 32) << 12;
            if size != 0 && gpa < base + size && end > base {
                return None;
            }
        }
        if let Some(off_u64) = gpa.checked_sub(self.base_ipa)
            && let Ok(off) = usize::try_from(off_u64)
            && let Some(end) = off.checked_add(len)
            && end <= self.low_size
        {
            return Some(off);
        }
        let high_size = self.size - self.low_size;
        if high_size > 0
            && let Some(hi_off_u64) = gpa.checked_sub(self.high_base)
            && let Ok(hi_off) = usize::try_from(hi_off_u64)
            && let Some(hi_end) = hi_off.checked_add(len)
            && hi_end <= high_size
        {
            return Some(self.low_size + hi_off);
        }
        None
    }

    /// Resolve `[gpa, gpa + len)` into a host pointer and length for zero-copy `preadv`/`pwritev`
    /// or DMA scatter/gather operations. Hold a [`DmaGuard`] across resolution and I/O.
    #[inline]
    pub fn resolve_slices(&self, gpa: u64, len: usize) -> Option<(*mut u8, usize)> {
        let off = self.checked_offset(gpa, len)?;
        // SAFETY: `off + len <= self.size` was verified above.
        let host = unsafe { self.ptr.as_ptr().add(off) };
        Some((host, len))
    }

    /// Copy `dst.len()` bytes out of guest RAM starting at `gpa`.
    pub fn read_bytes(&self, gpa: u64, dst: &mut [u8]) -> Option<()> {
        let _dma_guard = self.begin_dma();
        let (src, len) = self.resolve_slices(gpa, dst.len())?;
        if len == 0 {
            return Some(());
        }
        // SAFETY: `src` is valid for `len` bytes within the mmap, `dst` is non-overlapping
        // caller memory of length `len`.
        unsafe {
            volatile_copy_from_guest(src.cast_const(), dst);
        }
        Some(())
    }

    /// Copy `src.len()` bytes into guest RAM starting at `gpa`.
    pub fn write_bytes(&self, gpa: u64, src: &[u8]) -> Option<()> {
        let _dma_guard = self.begin_dma();
        let (dst, len) = self.resolve_slices(gpa, src.len())?;
        if len == 0 {
            return Some(());
        }
        // SAFETY: `dst` is valid for `len` bytes within the mmap, `src` is non-overlapping
        // caller memory of length `len`.
        unsafe {
            volatile_copy_to_guest(src, dst);
        }
        Some(())
    }

    /// Read a little-endian `u32` at `gpa`.
    pub fn read_u32_le(&self, gpa: u64) -> Option<u32> {
        let mut buf = [0u8; 4];
        self.read_bytes(gpa, &mut buf)?;
        Some(u32::from_le_bytes(buf))
    }

    /// Read a little-endian `u64` at `gpa`.
    pub fn read_u64_le(&self, gpa: u64) -> Option<u64> {
        let mut buf = [0u8; 8];
        self.read_bytes(gpa, &mut buf)?;
        Some(u64::from_le_bytes(buf))
    }

    /// Write a little-endian `u32` at `gpa`.
    pub fn write_u32_le(&self, gpa: u64, val: u32) -> Option<()> {
        self.write_bytes(gpa, &val.to_le_bytes())
    }

    /// Write a little-endian `u64` at `gpa`.
    pub fn write_u64_le(&self, gpa: u64, val: u64) -> Option<()> {
        self.write_bytes(gpa, &val.to_le_bytes())
    }

    /// Discard only full host pages contained in `[gpa, gpa + len)`.
    ///
    /// Returns `Some(discarded_bytes)` on valid bounds, or `None` if `[gpa, gpa + len)` lies
    /// outside guest RAM or overlaps closed SMRAM.
    pub fn discard_range(&self, gpa: u64, len: usize) -> Option<usize> {
        let _dma_guard = self.begin_dma();
        let off = self.checked_offset(gpa, len)?;
        let end_off = off + len;

        let page = host_page_size();
        let aligned_start = off.checked_next_multiple_of(page)?;
        let aligned_end = end_off - (end_off % page);
        if aligned_end <= aligned_start {
            return Some(0);
        }

        let aligned_len = aligned_end - aligned_start;
        // SAFETY: `aligned_start + aligned_len <= self.size`.
        let host_start = unsafe { self.ptr.as_ptr().add(aligned_start) };

        // SAFETY: the range covers whole pages in this shared mapping at `aligned_start`.
        unsafe {
            crate::os::discard_guest_ram(host_start, aligned_len, self.as_raw_fd(), aligned_start as u64);
        }

        Some(aligned_len)
    }

    /// Overwrite all guest RAM with zeros and return how many bytes that took. Waits for the
    /// transfers in flight. The caller keeps vCPUs and devices from starting new ones.
    ///
    /// Writes in place rather than punching a hole: a GPU may have pages of this memory pinned
    /// and would go on using the old ones. Pages that were never touched or that the balloon gave
    /// back read as zero already and stay unallocated.
    #[cfg(target_os = "linux")]
    pub fn zero_all(&self) -> usize {
        self.drain_inflight_dma();
        let mut zeroed = 0;
        let mut pos = 0;
        while let Some((start, end)) = crate::os::next_data_range(self.as_raw_fd(), pos, self.size) {
            // SAFETY: `start <= end <= self.size` inside the mapping, which only raw pointers access.
            unsafe { self.ptr.as_ptr().add(start).write_bytes(0, end - start) };
            zeroed += end - start;
            pos = end;
        }
        zeroed
    }
}
