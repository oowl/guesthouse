// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Built-in anonymous RAM-backed paravirtual host-swap (`ram-swap` / `pv-hswap`,
//! `serial = "guesthouse-swap"`, 4 KiB logical blocks and host-sized physical blocks).
//!
//! Reads of unwritten subpages return zeroes without faulting in the backing mapping.
//! Discards, write-zeroes and all-zero writes release a host page when its last live
//! 4 KiB subpage is cleared.

use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::layout::host_page_size;
use crate::mem::{volatile_copy_to_guest, volatile_zero_guest};
use crate::virtio::blk::BlockBackend;

const SUBPAGE_SIZE: usize = 4096;
// Low bits track live 4 KiB subpages. Keep the two reclaim flags clear of all 16
// subpages on a 64 KiB host.
const HPAGE_DISCARDING: u32 = 1 << 30;
const HPAGE_REUSABLE: u32 = 1 << 31;
const NUM_STRIPES: usize = 64;

/// Anonymous `mmap`-backed swap storage with 4 KiB sub-page tracking and host page reclaim.
pub struct RamSwapBackend {
    ptr: NonNull<u8>,
    size: u64,
    serial: String,
    host_page: usize,
    subpages_per_hpage: usize,
    full_sub_mask: u32,
    hpage_state: Box<[AtomicU32]>,
    stripes: Box<[Mutex<()>]>,
    live_hpages: AtomicU64,
    #[cfg(test)]
    madvise_reusable_calls: AtomicU64,
}

// SAFETY: `RamSwapBackend` owns its anonymous mmap and serializes per-host-page state &
// sub-page mutations through 64-way striped mutexes.
unsafe impl Send for RamSwapBackend {}
unsafe impl Sync for RamSwapBackend {}

impl RamSwapBackend {
    /// Allocate a lazy-faulted anonymous swap backing store of `size_bytes` (must be a non-zero
    /// multiple of the host page size) with serial `"guesthouse-swap"`.
    pub fn new(size_bytes: u64) -> io::Result<Self> {
        Self::with_serial(size_bytes, "guesthouse-swap".to_string())
    }

    /// Allocate a lazy-faulted anonymous swap backing store with an explicit serial string.
    pub fn with_serial(size_bytes: u64, serial: String) -> io::Result<Self> {
        let host_page = host_page_size();
        let subpages_per_hpage = host_page / SUBPAGE_SIZE;
        if subpages_per_hpage == 0 || subpages_per_hpage > 30 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported host page size {host_page} for ram-swap subpage tracking"),
            ));
        }
        let full_sub_mask = (1u32 << subpages_per_hpage) - 1;
        if size_bytes == 0 || !size_bytes.is_multiple_of(host_page as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ram-swap size {size_bytes} must be a non-zero multiple of {host_page}"),
            ));
        }
        let map_len = usize::try_from(size_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ram-swap size overflows usize"))?;

        // SAFETY: private anonymous mmap is zero-filled on demand (0 RSS until written).
        let raw = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null for ram-swap"))?;

        let num_hpages = map_len / host_page;
        let mut stripes = Vec::with_capacity(NUM_STRIPES);
        for _ in 0..NUM_STRIPES {
            stripes.push(Mutex::new(()));
        }

        let hpage_state: Box<[AtomicU32]> =
            (0..num_hpages).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().into_boxed_slice();

        Ok(Self {
            ptr,
            size: size_bytes,
            serial,
            host_page,
            subpages_per_hpage,
            full_sub_mask,
            hpage_state,
            stripes: stripes.into_boxed_slice(),
            live_hpages: AtomicU64::new(0),
            #[cfg(test)]
            madvise_reusable_calls: AtomicU64::new(0),
        })
    }

    /// Number of host pages currently holding at least one live 4 KiB sub-page.
    pub fn live_host_pages(&self) -> u64 {
        self.live_hpages.load(Ordering::Relaxed)
    }

    /// Currently allocated swap footprint in bytes (`live_host_pages * host_page_size()`).
    pub fn allocated_bytes(&self) -> u64 {
        self.live_host_pages() * (self.host_page as u64)
    }

    /// Acquire the stripe lock for `hp`, ensuring no coalesced `madvise` is in flight on `hp`.
    #[inline]
    fn lock_stripe_for_write(&self, hp: usize) -> MutexGuard<'_, ()> {
        loop {
            let guard = self.stripes[hp & (NUM_STRIPES - 1)].lock().unwrap();
            if (self.hpage_state[hp].load(Ordering::Acquire) & HPAGE_DISCARDING) == 0 {
                return guard;
            }
            drop(guard);
            while (self.hpage_state[hp].load(Ordering::Acquire) & HPAGE_DISCARDING) != 0 {
                std::thread::yield_now();
            }
        }
    }

    #[inline]
    fn madvise_reusable_range(&self, start_hp: usize, count: usize) {
        if count == 0 {
            return;
        }
        #[cfg(test)]
        self.madvise_reusable_calls.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `start_hp + count <= self.hpage_state.len()` inside `self.ptr..self.ptr + self.size`.
        let page_ptr = unsafe { self.ptr.as_ptr().add(start_hp * self.host_page) };
        let len = count * self.host_page;
        // SAFETY: this run covers whole pages inside our private anonymous mapping.
        unsafe { crate::os::advise_anon_reclaim(page_ptr, len) };
    }

    #[inline]
    fn madvise_reuse(&self, hp: usize) {
        // SAFETY: `hp` indexes a complete page in our private anonymous mapping.
        unsafe {
            let page_ptr = self.ptr.as_ptr().add(hp * self.host_page);
            crate::os::advise_anon_reuse(page_ptr, self.host_page);
        }
    }

    /// Issue one coalesced reclaim request per contiguous `(start_hp, count)` run
    /// outside all stripe locks, then release every page in the run to `HPAGE_REUSABLE`.
    fn finish_discard_runs(&self, runs: &[(usize, usize)]) {
        for &(start_hp, count) in runs {
            self.madvise_reusable_range(start_hp, count);
            for hp in start_hp..start_hp + count {
                self.hpage_state[hp].store(HPAGE_REUSABLE, Ordering::Release);
            }
        }
    }

    fn discard_aligned(&self, offset: u64, bytes: u64) {
        let first_sub = (offset as usize) / SUBPAGE_SIZE;
        let end_sub = ((offset + bytes) as usize) / SUBPAGE_SIZE;
        let first_hp = first_sub / self.subpages_per_hpage;
        let last_hp = (end_sub - 1) / self.subpages_per_hpage;

        let mut runs: Vec<(usize, usize)> = Vec::new();
        for hp in first_hp..=last_hp {
            let hp_sub_start = hp * self.subpages_per_hpage;
            let lo = first_sub.saturating_sub(hp_sub_start);
            let hi = (end_sub - hp_sub_start).min(self.subpages_per_hpage);
            let clear_mask = ((1u32 << hi) - (1u32 << lo)) & self.full_sub_mask;

            let _guard = self.stripes[hp & (NUM_STRIPES - 1)].lock().unwrap();
            let state = self.hpage_state[hp].load(Ordering::Relaxed);
            let old_mask = state & self.full_sub_mask;
            let new_mask = old_mask & !clear_mask;
            if old_mask != 0 && new_mask == 0 {
                self.live_hpages.fetch_sub(1, Ordering::Relaxed);
                self.hpage_state[hp].store(HPAGE_DISCARDING, Ordering::Relaxed);
                push_hpage_run(&mut runs, hp);
            } else if old_mask != 0 {
                self.hpage_state[hp].store(new_mask, Ordering::Relaxed);
            }
        }

        self.finish_discard_runs(&runs);
    }

    fn zero_partial_subpage(&self, offset: u64, len: usize) {
        let sub_idx = (offset as usize) / SUBPAGE_SIZE;
        let hp = sub_idx / self.subpages_per_hpage;
        let sub = sub_idx % self.subpages_per_hpage;
        let bit = 1u32 << sub;
        let mut reclaimed = false;

        {
            let _guard = self.stripes[hp & (NUM_STRIPES - 1)].lock().unwrap();
            let state = self.hpage_state[hp].load(Ordering::Relaxed);
            if (state & bit) != 0 {
                // SAFETY: `[offset, offset + len)` lies inside `self.ptr..self.ptr + self.size`.
                unsafe {
                    core::ptr::write_bytes(self.ptr.as_ptr().add(offset as usize), 0, len);
                }
                // SAFETY: `sub_idx * SUBPAGE_SIZE` is within bounds and locked by stripe.
                let sub_slice = unsafe {
                    core::slice::from_raw_parts(self.ptr.as_ptr().add(sub_idx * SUBPAGE_SIZE), SUBPAGE_SIZE)
                };
                if is_all_zero(sub_slice) {
                    let new_mask = (state & self.full_sub_mask) & !bit;
                    if new_mask == 0 {
                        self.live_hpages.fetch_sub(1, Ordering::Relaxed);
                        self.hpage_state[hp].store(HPAGE_DISCARDING, Ordering::Relaxed);
                        reclaimed = true;
                    } else {
                        self.hpage_state[hp].store(new_mask, Ordering::Relaxed);
                    }
                }
            }
        }

        if reclaimed {
            self.finish_discard_runs(&[(hp, 1)]);
        }
    }
}

impl Drop for RamSwapBackend {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `size` originated from `libc::mmap`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.size as usize);
        }
    }
}

impl BlockBackend for RamSwapBackend {
    fn capacity_bytes(&self) -> u64 {
        self.size
    }

    fn logical_block_size(&self) -> u32 {
        4096
    }

    fn physical_block_size(&self) -> u32 {
        self.host_page as u32
    }

    fn discard_granularity(&self) -> u32 {
        4096
    }

    fn writeback(&self) -> bool {
        false
    }

    fn read_only(&self) -> bool {
        false
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        let total = slices
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(l as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ram-swap read length overflow"))?;
        if offset.checked_add(total).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ram-swap read OOB"));
        }

        let mut cur = offset as usize;
        for &mut (mut dst_ptr, mut rem) in slices.iter_mut() {
            while rem > 0 {
                let hp = cur / self.host_page;
                let hp_end = (hp + 1) * self.host_page;
                let _guard = self.stripes[hp & (NUM_STRIPES - 1)].lock().unwrap();
                let state = self.hpage_state[hp].load(Ordering::Relaxed);

                while rem > 0 && cur < hp_end {
                    let sub_off = cur & (SUBPAGE_SIZE - 1);
                    let chunk = rem.min(SUBPAGE_SIZE - sub_off);
                    let sub = (cur / SUBPAGE_SIZE) % self.subpages_per_hpage;
                    let bit = 1u32 << sub;
                    if (state & bit) != 0 {
                        // SAFETY: stripe lock held; `cur + chunk <= self.size`; `dst_ptr` valid for `chunk`.
                        unsafe {
                            let src_slice = core::slice::from_raw_parts(self.ptr.as_ptr().add(cur), chunk);
                            volatile_copy_to_guest(src_slice, dst_ptr);
                        }
                    } else {
                        // Unwritten sub-page: zero guest memory directly without faulting host mmap!
                        // SAFETY: `dst_ptr` valid for `chunk` writable bytes.
                        unsafe {
                            volatile_zero_guest(dst_ptr, chunk);
                        }
                    }
                    cur += chunk;
                    // SAFETY: `chunk <= rem` within caller's slice.
                    dst_ptr = unsafe { dst_ptr.add(chunk) };
                    rem -= chunk;
                }
            }
        }
        Ok(())
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        let total = slices
            .iter()
            .try_fold(0u64, |acc, &(_, l)| acc.checked_add(l as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ram-swap write length overflow"))?;
        if offset.checked_add(total).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ram-swap write OOB"));
        }

        let mut cur = offset as usize;
        let mut rem_total = total as usize;
        let mut slice_idx = 0usize;
        let mut slice_off = 0usize;
        let mut freed_runs: Vec<(usize, usize)> = Vec::new();

        while rem_total > 0 {
            let hp = cur / self.host_page;
            let hp_end = ((hp + 1) * self.host_page).min(cur + rem_total);

            let _guard = self.lock_stripe_for_write(hp);
            let mut state = self.hpage_state[hp].load(Ordering::Relaxed);
            let start_mask = state & self.full_sub_mask;

            while cur < hp_end {
                let sub_off = cur & (SUBPAGE_SIZE - 1);
                let chunk = (hp_end - cur).min(SUBPAGE_SIZE - sub_off);
                let sub_idx = cur / SUBPAGE_SIZE;
                let sub = sub_idx % self.subpages_per_hpage;
                let bit = 1u32 << sub;
                let cur_mask = state & self.full_sub_mask;

                if sub_off == 0 && chunk == SUBPAGE_SIZE {
                    if cur_mask == 0
                        && unsafe { volatile_slices_all_zero(slices, slice_idx, slice_off, SUBPAGE_SIZE) }
                    {
                        advance_slices(slices, &mut slice_idx, &mut slice_off, SUBPAGE_SIZE);
                    } else {
                        if (state & HPAGE_REUSABLE) != 0 {
                            self.madvise_reuse(hp);
                            state &= !HPAGE_REUSABLE;
                        }
                        // Single-pass volatile copy directly from guest RAM into swap mmap (1x copy).
                        // SAFETY: stripe lock held; `cur + SUBPAGE_SIZE <= self.size`; guest slices valid.
                        let dst = unsafe {
                            core::slice::from_raw_parts_mut(self.ptr.as_ptr().add(cur), SUBPAGE_SIZE)
                        };
                        let all_zero = unsafe {
                            volatile_gather_into_is_zero(slices, &mut slice_idx, &mut slice_off, dst)
                        };
                        if all_zero {
                            state &= !bit;
                        } else {
                            state |= bit;
                        }
                    }
                } else if (cur_mask & bit) != 0 {
                    // SAFETY: stripe lock held; `cur + chunk <= self.size`; guest slices valid.
                    let dst = unsafe { core::slice::from_raw_parts_mut(self.ptr.as_ptr().add(cur), chunk) };
                    let chunk_zero =
                        unsafe { volatile_gather_into_is_zero(slices, &mut slice_idx, &mut slice_off, dst) };
                    if chunk_zero {
                        // SAFETY: `sub_idx * SUBPAGE_SIZE` is within bounds and locked by stripe.
                        let sub_slice = unsafe {
                            core::slice::from_raw_parts(
                                self.ptr.as_ptr().add(sub_idx * SUBPAGE_SIZE),
                                SUBPAGE_SIZE,
                            )
                        };
                        if is_all_zero(sub_slice) {
                            state &= !bit;
                        }
                    }
                } else if unsafe { volatile_slices_all_zero(slices, slice_idx, slice_off, chunk) } {
                    advance_slices(slices, &mut slice_idx, &mut slice_off, chunk);
                } else {
                    if (state & HPAGE_REUSABLE) != 0 {
                        self.madvise_reuse(hp);
                        state &= !HPAGE_REUSABLE;
                    }
                    // Zero only the non-overwritten prefix/suffix of this sub-page, then copy once.
                    // SAFETY: stripe lock held; `[sub_base .. sub_base + SUBPAGE_SIZE)` is in bounds.
                    unsafe {
                        let sub_base = self.ptr.as_ptr().add(sub_idx * SUBPAGE_SIZE);
                        if sub_off > 0 {
                            core::ptr::write_bytes(sub_base, 0, sub_off);
                        }
                        let tail_start = sub_off + chunk;
                        if tail_start < SUBPAGE_SIZE {
                            core::ptr::write_bytes(sub_base.add(tail_start), 0, SUBPAGE_SIZE - tail_start);
                        }
                        let dst = core::slice::from_raw_parts_mut(self.ptr.as_ptr().add(cur), chunk);
                        if !volatile_gather_into_is_zero(slices, &mut slice_idx, &mut slice_off, dst) {
                            state |= bit;
                        }
                    }
                }

                cur += chunk;
                rem_total -= chunk;
            }

            let end_mask = state & self.full_sub_mask;
            if start_mask == 0 && end_mask != 0 {
                self.live_hpages.fetch_add(1, Ordering::Relaxed);
                self.hpage_state[hp].store(state, Ordering::Relaxed);
            } else if start_mask != 0 && end_mask == 0 {
                self.live_hpages.fetch_sub(1, Ordering::Relaxed);
                self.hpage_state[hp].store(HPAGE_DISCARDING, Ordering::Relaxed);
                push_hpage_run(&mut freed_runs, hp);
            } else {
                self.hpage_state[hp].store(state, Ordering::Relaxed);
            }
        }

        self.finish_discard_runs(&freed_runs);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if offset.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ram-swap discard OOB"));
        }
        let start = offset.next_multiple_of(SUBPAGE_SIZE as u64);
        let end = (offset + len) & !((SUBPAGE_SIZE as u64) - 1);
        if start < end {
            self.discard_aligned(start, end - start);
        }
        Ok(())
    }

    fn write_zeroes(&self, offset: u64, len: u64, _unmap: bool) -> io::Result<()> {
        if offset.checked_add(len).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ram-swap write_zeroes OOB"));
        }
        let mut cur = offset;
        let end = offset + len;
        if cur < end && !(cur as usize).is_multiple_of(SUBPAGE_SIZE) {
            let sub_off = (cur as usize) & (SUBPAGE_SIZE - 1);
            let chunk = ((end - cur) as usize).min(SUBPAGE_SIZE - sub_off);
            self.zero_partial_subpage(cur, chunk);
            cur += chunk as u64;
        }
        let aligned_end = end & !((SUBPAGE_SIZE as u64) - 1);
        if cur < aligned_end {
            self.discard_aligned(cur, aligned_end - cur);
            cur = aligned_end;
        }
        if cur < end {
            self.zero_partial_subpage(cur, (end - cur) as usize);
        }
        Ok(())
    }
}

#[inline]
fn push_hpage_run(runs: &mut Vec<(usize, usize)>, hp: usize) {
    if let Some(last) = runs.last_mut()
        && last.0 + last.1 == hp
    {
        last.1 += 1;
    } else {
        runs.push((hp, 1));
    }
}

#[inline]
fn advance_slices(slices: &[(*const u8, usize)], idx: &mut usize, off: &mut usize, mut len: usize) {
    while len > 0 {
        let avail = slices[*idx].1 - *off;
        if avail == 0 {
            *idx += 1;
            *off = 0;
            continue;
        }
        let take = avail.min(len);
        *off += take;
        len -= take;
    }
}

/// # Safety
/// `src` must be valid for volatile reads of `len` bytes.
#[inline]
unsafe fn volatile_ptr_all_zero(mut src: *const u8, mut len: usize) -> bool {
    while len > 0 && !(src as usize).is_multiple_of(8) {
        // SAFETY: `len > 0`; `src` is valid for 1 byte.
        if unsafe { core::ptr::read_volatile(src) } != 0 {
            return false;
        }
        // SAFETY: advancing within bounds.
        src = unsafe { src.add(1) };
        len -= 1;
    }
    while len >= 8 {
        // SAFETY: `src` is 8-byte aligned and valid for 8 bytes.
        if unsafe { core::ptr::read_volatile(src.cast::<u64>()) } != 0 {
            return false;
        }
        // SAFETY: advancing within bounds.
        src = unsafe { src.add(8) };
        len -= 8;
    }
    while len > 0 {
        // SAFETY: `len > 0`; `src` is valid for 1 byte.
        if unsafe { core::ptr::read_volatile(src) } != 0 {
            return false;
        }
        // SAFETY: advancing within bounds.
        src = unsafe { src.add(1) };
        len -= 1;
    }
    true
}

/// # Safety
/// Every `(ptr, len)` pair in `slices` must be valid for volatile reads of `len` bytes.
#[inline]
unsafe fn volatile_slices_all_zero(
    slices: &[(*const u8, usize)],
    mut idx: usize,
    mut off: usize,
    mut len: usize,
) -> bool {
    while len > 0 {
        let (src_ptr, slen) = slices[idx];
        let avail = slen - off;
        if avail == 0 {
            idx += 1;
            off = 0;
            continue;
        }
        let take = avail.min(len);
        // SAFETY: `off + take <= slen`.
        if !unsafe { volatile_ptr_all_zero(src_ptr.add(off), take) } {
            return false;
        }
        off += take;
        len -= take;
    }
    true
}

/// Single-pass volatile copy from guest pointer `src` into `dst`, returning `true` iff all bytes were 0.
///
/// # Safety
/// `src` must be valid for volatile reads of `dst.len()` bytes and must not overlap `dst`.
#[inline]
unsafe fn volatile_copy_from_guest_is_zero(mut src: *const u8, dst: &mut [u8]) -> bool {
    let mut dst_ptr = dst.as_mut_ptr();
    let mut rem = dst.len();
    let mut acc = 0u64;
    while rem > 0 && !(src as usize).is_multiple_of(8) {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            let b = core::ptr::read_volatile(src);
            *dst_ptr = b;
            acc |= u64::from(b);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
    while rem >= 8 {
        // SAFETY: `src` is 8-byte aligned and valid for 8 bytes; `dst_ptr` may be unaligned.
        unsafe {
            let word = core::ptr::read_volatile(src.cast::<u64>());
            core::ptr::write_unaligned(dst_ptr.cast::<u64>(), word);
            acc |= word;
            src = src.add(8);
            dst_ptr = dst_ptr.add(8);
        }
        rem -= 8;
    }
    while rem > 0 {
        // SAFETY: `rem > 0`; both pointers are valid for 1 byte.
        unsafe {
            let b = core::ptr::read_volatile(src);
            *dst_ptr = b;
            acc |= u64::from(b);
            src = src.add(1);
            dst_ptr = dst_ptr.add(1);
        }
        rem -= 1;
    }
    acc == 0
}

/// Gather `dst.len()` bytes directly from guest scatter/gather `slices` into `dst` in one pass,
/// returning `true` iff every copied byte was zero.
///
/// # Safety
/// Every `(ptr, len)` pair in `slices` must be valid for volatile reads and disjoint from `dst`.
#[inline]
unsafe fn volatile_gather_into_is_zero(
    slices: &[(*const u8, usize)],
    idx: &mut usize,
    off: &mut usize,
    dst: &mut [u8],
) -> bool {
    let mut copied = 0usize;
    let mut all_zero = true;
    while copied < dst.len() {
        let (src_ptr, slen) = slices[*idx];
        let avail = slen - *off;
        if avail == 0 {
            *idx += 1;
            *off = 0;
            continue;
        }
        let take = avail.min(dst.len() - copied);
        // SAFETY: `*off + take <= slen`; `dst` is disjoint host swap memory.
        if !unsafe { volatile_copy_from_guest_is_zero(src_ptr.add(*off), &mut dst[copied..copied + take]) } {
            all_zero = false;
        }
        copied += take;
        *off += take;
    }
    all_zero
}

#[inline]
fn is_all_zero(buf: &[u8]) -> bool {
    let (prefix, words, suffix) = unsafe { buf.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0) && words.iter().all(|&w| w == 0) && suffix.iter().all(|&b| b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_swap_subpage_rw_and_host_page_reclaim() {
        let page = host_page_size() as u64;
        let swap = RamSwapBackend::new(4 * page).unwrap();
        assert_eq!(swap.serial(), "guesthouse-swap");
        assert_eq!(swap.logical_block_size(), 4096);
        assert_eq!(swap.physical_block_size(), page as u32);
        assert_eq!(swap.discard_granularity(), 4096);
        assert_eq!(swap.live_host_pages(), 0);

        // Reading unwritten sub-pages returns zeroes without allocating a host page.
        let mut buf = vec![0xaa; 4096];
        let mut rd = [(buf.as_mut_ptr(), buf.len())];
        unsafe { swap.readv(0, &mut rd) }.unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(swap.live_host_pages(), 0);

        // Exercise the highest bit of a multi-subpage host page. On 4 KiB hosts
        // the second write goes to the next page instead.
        let second = (page - SUBPAGE_SIZE as u64).max(SUBPAGE_SIZE as u64);
        let p0 = vec![0x11u8; 4096];
        let p2 = vec![0x22u8; 4096];
        unsafe {
            swap.writev(0, &[(p0.as_ptr(), p0.len())]).unwrap();
            swap.writev(second, &[(p2.as_ptr(), p2.len())]).unwrap();
        }
        let live = 1 + second / page;
        assert_eq!(swap.live_host_pages(), live);
        assert_eq!(swap.allocated_bytes(), live * page);

        // Only the page containing the second write must remain live.
        swap.discard(0, 4096).unwrap();
        assert_eq!(swap.live_host_pages(), 1);

        // The discarded subpage reads as zero and the other retains its contents.
        let mut r0 = vec![0xffu8; 4096];
        let mut r2 = vec![0x00u8; 4096];
        unsafe {
            swap.readv(0, &mut [(r0.as_mut_ptr(), r0.len())]).unwrap();
            swap.readv(second, &mut [(r2.as_mut_ptr(), r2.len())]).unwrap();
        }
        assert!(r0.iter().all(|&b| b == 0));
        assert!(r2.iter().all(|&b| b == 0x22));

        // Discarding the other subpage releases all remaining storage.
        swap.discard(second, 4096).unwrap();
        assert_eq!(swap.live_host_pages(), 0);
        assert_eq!(swap.allocated_bytes(), 0);

        // Write back to a reclaimed host page.
        let p1 = vec![0x33u8; 4096];
        unsafe { swap.writev(4096, &[(p1.as_ptr(), p1.len())]).unwrap() };
        assert_eq!(swap.live_host_pages(), 1);
        let mut r1 = vec![0u8; 4096];
        unsafe { swap.readv(4096, &mut [(r1.as_mut_ptr(), r1.len())]).unwrap() };
        assert_eq!(r1, p1);

        // Writing all zeroes releases the page again.
        let z = vec![0u8; 4096];
        unsafe { swap.writev(4096, &[(z.as_ptr(), z.len())]).unwrap() };
        assert_eq!(swap.live_host_pages(), 0);
    }

    #[test]
    fn ram_swap_rejects_overflowing_slice_sums() {
        let swap = RamSwapBackend::new(64 * 1024).unwrap();
        let mut dummy = [0u8; 8];
        let mut rd = [(dummy.as_mut_ptr(), usize::MAX), (dummy.as_mut_ptr(), 16)];
        let err = unsafe { swap.readv(0, &mut rd) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let wr = [(dummy.as_ptr(), usize::MAX), (dummy.as_ptr(), 16)];
        let err = unsafe { swap.writev(0, &wr) }.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn ram_swap_multipage_roundtrip_and_coalesced_discard_runs() {
        let swap = RamSwapBackend::new(16 * host_page_size() as u64).unwrap();
        let mut src = vec![0u8; 16 * host_page_size()];
        for (i, b) in src.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8 | 1;
        }
        // Scatter-gather write across uneven chunks (13 KiB + rest) spanning all 16 host pages.
        let split = 13 * 1024 + 512;
        unsafe {
            swap.writev(0, &[(src.as_ptr(), split), (src[split..].as_ptr(), src.len() - split)]).unwrap();
        }
        assert_eq!(swap.live_host_pages(), 16);

        // Read back across different scatter-gather split and verify exact byte parity.
        let mut dst = vec![0u8; src.len()];
        let split2 = 37 * 1024 + 128;
        let (d0, d1) = dst.split_at_mut(split2);
        unsafe {
            swap.readv(0, &mut [(d0.as_mut_ptr(), d0.len()), (d1.as_mut_ptr(), d1.len())]).unwrap();
        }
        assert_eq!(dst, src);

        // Discard all 16 contiguous host pages -> must coalesce into exactly 1 madvise syscall!
        let before_calls = swap.madvise_reusable_calls.load(Ordering::Relaxed);
        swap.discard(0, src.len() as u64).unwrap();
        assert_eq!(swap.live_host_pages(), 0);
        assert_eq!(
            swap.madvise_reusable_calls.load(Ordering::Relaxed) - before_calls,
            1,
            "16 contiguous host pages must coalesce into 1 madvise call"
        );

        // Partial sub-page write into reclaimed host page 3 and verify surrounding bytes stay zero.
        let patch = [0x5au8; 512];
        let off = 3 * host_page_size() as u64 + 1024;
        unsafe { swap.writev(off, &[(patch.as_ptr(), patch.len())]).unwrap() };
        assert_eq!(swap.live_host_pages(), 1);
        let mut verify = vec![0xffu8; SUBPAGE_SIZE];
        unsafe {
            swap.readv(3 * host_page_size() as u64, &mut [(verify.as_mut_ptr(), verify.len())]).unwrap()
        };
        assert!(verify[..1024].iter().all(|&b| b == 0));
        assert!(verify[1024..1536].iter().all(|&b| b == 0x5a));
        assert!(verify[1536..].iter().all(|&b| b == 0));

        // Concurrent write + discard stress across overlapping pages: no races or deadlocks.
        let shared = std::sync::Arc::new(swap);
        let w = std::sync::Arc::clone(&shared);
        let d = std::sync::Arc::clone(&shared);
        let t1 = std::thread::spawn(move || {
            let page = vec![0x77u8; host_page_size()];
            for i in 0..200usize {
                let off = ((i % 8) * host_page_size()) as u64;
                unsafe { w.writev(off, &[(page.as_ptr(), page.len())]).unwrap() };
            }
        });
        let t2 = std::thread::spawn(move || {
            for i in 0..200usize {
                let off = ((i % 4) * 2 * host_page_size()) as u64;
                d.discard(off, (2 * host_page_size()) as u64).unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
    }
}
