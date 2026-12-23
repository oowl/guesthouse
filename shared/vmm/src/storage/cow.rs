// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Ephemeral copy-on-write disks. Only the delta contains guest writes. The in-memory
//! cluster map distinguishes discarded data from holes that still refer to the base. A delta that goes on in
//! another process has a copy of that map behind the disk's last cluster, where no guest reaches it.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::{BlockBackend, BlockFlushMode, IOV_CAP, check_range, checked_len, transfer, write_zeroes_at};
use crate::mem::{volatile_copy_from_guest, volatile_zero_guest};
use crate::virtio::blk::backend::CacheLinePadded;

pub const COW_CLUSTER_SIZE: usize = 64 * 1024;
const STRIPES: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ClusterState {
    Base = 0,
    Delta = 1,
    Zero = 2,
}

#[derive(Clone, Copy)]
struct ClusterRange {
    start: u64,
    size: usize,
    within: usize,
    len: usize,
}

impl ClusterRange {
    fn offset(self) -> u64 {
        self.start + self.within as u64
    }

    fn whole(self) -> bool {
        self.within == 0 && self.len == self.size
    }
}

/// A read-only disk plus an exclusively owned, sparse, writable delta file.
/// Each stripe holds the packed two-bit states for every 64th cluster.
pub struct CowOverlayBackend {
    base: Arc<dyn BlockBackend>,
    delta: File,
    capacity: u64,
    flush_mode: BlockFlushMode,
    stripes: [CacheLinePadded<Mutex<Vec<u8>>>; STRIPES],
    /// Where the delta has the first stripe, if another process goes on with it. The others follow.
    map_at: Option<u64>,
    allocated: AtomicU64,
    zero: AtomicU64,
}

impl CowOverlayBackend {
    /// Use a fresh read/write file as scratch storage. Its contents and length are
    /// disposable, and the block device inherits its serial and geometry from the base.
    pub fn new(base: Arc<dyn BlockBackend>, delta: File, flush_mode: BlockFlushMode) -> io::Result<Self> {
        Self::on(base, delta, flush_mode, false)
    }

    /// The same, on a delta for more than one process, one after the other: empty, or as the last one left it.
    pub(super) fn kept(
        base: Arc<dyn BlockBackend>,
        delta: File,
        flush_mode: BlockFlushMode,
    ) -> io::Result<Self> {
        Self::on(base, delta, flush_mode, true)
    }

    fn on(
        base: Arc<dyn BlockBackend>,
        delta: File,
        flush_mode: BlockFlushMode,
        keep: bool,
    ) -> io::Result<Self> {
        let capacity = base.capacity_bytes();
        if !base.read_only() || capacity == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a nonempty read-only base"));
        }
        // SAFETY: F_GETFL takes only the live descriptor and command, with no pointer arguments.
        let flags = unsafe { libc::fcntl(delta.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & (libc::O_ACCMODE | libc::O_APPEND) != libc::O_RDWR || !delta.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a positional read/write delta",
            ));
        }
        let clusters = usize::try_from(capacity.div_ceil(COW_CLUSTER_SIZE as u64))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many disk clusters"))?;
        let bytes = clusters.div_ceil(STRIPES * 4);
        let map_at = keep.then(|| capacity.next_multiple_of(COW_CLUSTER_SIZE as u64));
        let mut map = vec![0; bytes * STRIPES];
        let whole = map_at.map_or(capacity, |at| at + map.len() as u64);
        if keep && delta.metadata()?.len() != 0 {
            if delta.metadata()?.len() != whole {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "the delta is of another disk"));
            }
            let at = whole - map.len() as u64;
            delta.read_exact_at(&mut map, at)?;
        } else {
            delta.set_len(whole)?;
        }
        let count = |state: u8| {
            let of = |byte: &u8| (0..4).filter(|at| (byte >> (at * 2)) & 3 == state).count() as u64;
            map.iter().map(of).sum::<u64>()
        };
        if count(3) != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the delta has no map of its clusters"));
        }
        let (allocated, zero) = (count(ClusterState::Delta as u8), count(ClusterState::Zero as u8));
        let mut maps = map.chunks_exact(bytes);
        let stripes = std::array::from_fn(|_| {
            CacheLinePadded::new(Mutex::new(maps.next().expect("one for each stripe").to_vec()))
        });
        Ok(Self {
            base,
            delta,
            capacity,
            flush_mode,
            stripes,
            map_at,
            allocated: AtomicU64::new(allocated),
            zero: AtomicU64::new(zero),
        })
    }

    /// Number of clusters served from the delta, independent of filesystem allocation.
    pub fn allocated_clusters(&self) -> u64 {
        self.allocated.load(Ordering::Relaxed)
    }

    pub fn zero_clusters(&self) -> u64 {
        self.zero.load(Ordering::Relaxed)
    }

    pub fn cluster_size(&self) -> usize {
        COW_CLUSTER_SIZE
    }

    fn count_state(&self, state: ClusterState) -> Option<&AtomicU64> {
        match state {
            ClusterState::Base => None,
            ClusterState::Delta => Some(&self.allocated),
            ClusterState::Zero => Some(&self.zero),
        }
    }

    /// Take just one stripe lock at a time. A successful operation publishes its
    /// new state while still holding the lock that protected the data transfer.
    fn for_clusters(
        &self,
        mut offset: u64,
        mut len: u64,
        mut visit: impl FnMut(ClusterRange, ClusterState) -> io::Result<ClusterState>,
    ) -> io::Result<()> {
        check_range(self.capacity, offset, len)?;
        while len != 0 {
            let index = (offset / COW_CLUSTER_SIZE as u64) as usize;
            let within = (offset % COW_CLUSTER_SIZE as u64) as usize;
            let start = offset - within as u64;
            let size = (self.capacity - start).min(COW_CLUSTER_SIZE as u64) as usize;
            let n = len.min((size - within) as u64);
            let range = ClusterRange { start, size, within, len: n as usize };

            let mut stripe = self.stripes[index & (STRIPES - 1)].lock().unwrap();
            let (slot, stripe_len) = (index / STRIPES, stripe.len());
            let shift = (slot % 4) * 2;
            let byte = &mut stripe[slot / 4];
            let old = match (*byte >> shift) & 3 {
                0 => ClusterState::Base,
                1 => ClusterState::Delta,
                2 => ClusterState::Zero,
                _ => unreachable!("invalid cluster state"),
            };
            let new = visit(range, old)?;
            if old != new {
                let changed = (*byte & !(3 << shift)) | ((new as u8) << shift);
                if let Some(at) = self.map_at {
                    let at = at + ((index % STRIPES) * stripe_len + slot / 4) as u64;
                    self.delta.write_all_at(&[changed], at)?;
                }
                *byte = changed;
                if let Some(count) = self.count_state(old) {
                    count.fetch_sub(1, Ordering::Relaxed);
                }
                if let Some(count) = self.count_state(new) {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            }
            offset += n;
            len -= n;
        }
        Ok(())
    }

    /// Partition the guest descriptors without creating Rust references to guest RAM.
    /// Keep a full cluster in a single visit even when it spans many descriptors.
    fn for_slices<P: Copy>(
        &self,
        offset: u64,
        mut slices: &[(P, usize)],
        advance: impl Fn(P, usize) -> P,
        mut visit: impl FnMut(ClusterRange, ClusterState, &mut [(P, usize)]) -> io::Result<ClusterState>,
    ) -> io::Result<()> {
        let len = checked_len(self.capacity, offset, slices)?;
        if len == 0 {
            return Ok(());
        }
        let mut stack = [slices[0]; IOV_CAP];
        let mut heap;
        let parts = if slices.len() > IOV_CAP {
            heap = vec![slices[0]; slices.len()];
            &mut heap[..]
        } else {
            &mut stack[..]
        };
        let mut skip = 0;
        self.for_clusters(offset, len, |range, state| {
            let mut left = range.len;
            let mut count = 0;
            while left != 0 {
                let (ptr, size) = slices[0];
                let n = (size - skip).min(left);
                if n != 0 {
                    parts[count] = (advance(ptr, skip), n);
                    count += 1;
                    left -= n;
                    skip += n;
                }
                if skip == size {
                    slices = &slices[1..];
                    skip = 0;
                }
            }
            visit(range, state, &mut parts[..count])
        })
    }

    /// # Safety
    /// The spans must be readable for writes, writable for reads.
    unsafe fn delta_io<P: Copy>(
        &self,
        offset: u64,
        slices: &[(P, usize)],
        to_ptr: impl Fn(P) -> *mut u8,
        write: bool,
    ) -> io::Result<()> {
        let fd = self.delta.as_raw_fd();
        transfer(offset, slices, to_ptr, write, |pos, iovs| {
            let count = iovs.len() as libc::c_int;
            // SAFETY: transfer holds the iovec array live for this call. The caller
            // guarantees the corresponding read or write access for each guest span.
            let rc = unsafe {
                if write {
                    libc::pwritev(fd, iovs.as_ptr(), count, pos as libc::off_t)
                } else {
                    libc::preadv(fd, iovs.as_ptr(), count, pos as libc::off_t)
                }
            };
            if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc as usize) }
        })
    }

    /// Materialize a partial first write. A previously zeroed cluster must never
    /// bring back bytes from either the original disk or an old delta extent.
    fn copy_up(
        &self,
        range: ClusterRange,
        state: ClusterState,
        patch: impl FnOnce(&mut [u8]),
    ) -> io::Result<()> {
        let mut buf = vec![0; range.size];
        if state == ClusterState::Base {
            // SAFETY: the private staging buffer is writable for exactly range.size bytes.
            unsafe { self.base.readv(range.start, &mut [(buf.as_mut_ptr(), buf.len())])? };
        }
        patch(&mut buf[range.within..range.within + range.len]);
        self.delta.write_all_at(&buf, range.start)
    }

    fn zero_range(&self, offset: u64, len: u64, unmap: bool, discard: bool) -> io::Result<()> {
        self.for_clusters(offset, len, |range, state| {
            if range.whole() {
                if unmap {
                    // Unsupported hole punching only affects space reclamation. Zero
                    // remains authoritative for reads even if old extents survive.
                    crate::os::punch_hole_file(self.delta.as_raw_fd(), range.start, range.size as u64)?;
                }
                return Ok(ClusterState::Zero);
            }
            if discard || state == ClusterState::Zero {
                return Ok(state);
            }
            if state == ClusterState::Delta {
                write_zeroes_at(&self.delta, range.offset(), range.len as u64)?;
            } else {
                self.copy_up(range, state, |part| part.fill(0))?;
            }
            Ok(ClusterState::Delta)
        })
    }
}

impl BlockBackend for CowOverlayBackend {
    fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    fn logical_block_size(&self) -> u32 {
        self.base.logical_block_size()
    }

    fn physical_block_size(&self) -> u32 {
        self.base.physical_block_size()
    }

    fn discard_granularity(&self) -> u32 {
        COW_CLUSTER_SIZE as u32
    }

    fn writeback(&self) -> bool {
        self.flush_mode != BlockFlushMode::None
    }

    fn read_only(&self) -> bool {
        false
    }

    fn serial(&self) -> &str {
        self.base.serial()
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        self.for_slices(
            offset,
            slices,
            |ptr, n| ptr.wrapping_add(n),
            |range, state, parts| {
                // SAFETY: for_slices only subdivides the caller's writable guest spans.
                unsafe {
                    match state {
                        ClusterState::Base => self.base.readv(range.offset(), parts)?,
                        ClusterState::Delta => self.delta_io(range.offset(), parts, |p| p, false)?,
                        ClusterState::Zero => {
                            for &(ptr, len) in parts.iter() {
                                volatile_zero_guest(ptr, len);
                            }
                        }
                    }
                }
                Ok(state)
            },
        )
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.for_slices(
            offset,
            slices,
            |ptr, n| ptr.wrapping_add(n),
            |range, state, parts| {
                if range.whole() || state == ClusterState::Delta {
                    // SAFETY: the subdivided spans remain readable and are used only by pwritev.
                    unsafe { self.delta_io(range.offset(), parts, |p| p.cast_mut(), true)? };
                } else {
                    self.copy_up(range, state, |mut dst| {
                        for &(ptr, len) in parts.iter() {
                            let (part, rest) = dst.split_at_mut(len);
                            // SAFETY: this readable guest span cannot overlap the private buffer.
                            unsafe { volatile_copy_from_guest(ptr, part) };
                            dst = rest;
                        }
                    })?;
                }
                Ok(ClusterState::Delta)
            },
        )
    }

    fn flush(&self) -> io::Result<()> {
        match self.flush_mode {
            BlockFlushMode::Barrier => crate::os::sync_file_barrier(&self.delta),
            BlockFlushMode::Full => crate::os::sync_file_full(&self.delta),
            BlockFlushMode::None => Ok(()),
        }
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.zero_range(offset, len, true, true)
    }

    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        self.zero_range(offset, len, unmap, false)
    }
}
