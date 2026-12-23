// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! KVM guest physical memory slot manager (`KVM_SET_USER_MEMORY_REGION` /
//! `KVM_SET_USER_MEMORY_REGION2`) implementing [`Stage2Mapper`].

use super::kvm_err;
use crate::arch::x86_64::{SmmMemoryController, SmmMemoryLayout, X86_SMRAM_ASEG_BASE, X86_SMRAM_ASEG_SIZE};
use crate::error::VmmError;
use crate::hypervisor::Stage2Mapper;
use crate::mem::{GuestMemory, volatile_copy_from_guest, volatile_copy_to_guest, volatile_zero_guest};
use crate::os::host_page_size;
use kvm_bindings::{
    KVM_MEM_GUEST_MEMFD, KVM_MEM_READONLY, kvm_userspace_memory_region, kvm_userspace_memory_region2,
};
use kvm_ioctls::VmFd;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::ops::Range;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

type SlotOwner = Arc<dyn Any + Send + Sync>;

pub const AS_NORMAL: u16 = 0;
pub const AS_SMM: u16 = 1;
const ASEG_END: u64 = X86_SMRAM_ASEG_BASE + X86_SMRAM_ASEG_SIZE;

fn address_spaces(smm_enabled: bool) -> &'static [u16] {
    if smm_enabled { &[AS_NORMAL, AS_SMM] } else { &[AS_NORMAL] }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SmmExclusions {
    aseg: bool,
    tseg: Option<(u64, u64)>,
}

impl SmmExclusions {
    fn for_layout(layout: &SmmMemoryLayout) -> Self {
        Self {
            aseg: layout.smram_enabled && !layout.aseg_visible_normal,
            tseg: (layout.smram_enabled && layout.tseg_size != 0 && !layout.tseg_visible_normal)
                .then_some((layout.tseg_base, layout.tseg_size)),
        }
    }

    // Close newly hidden windows before the first ioctl. Keep every previously hidden
    // byte blocked until its replacement is installed, even during a simultaneous resize.
    fn during_transition(self, next: Self) -> Self {
        let tseg = match (self.tseg, next.tseg) {
            (Some((a, len_a)), Some((b, len_b))) => {
                let start = a.min(b);
                Some((start, (a + len_a).max(b + len_b) - start))
            }
            (a, b) => a.or(b),
        };
        Self { aseg: self.aseg || next.aseg, tseg }
    }

    fn publish(self, mem: &GuestMemory) -> Result<(), VmmError> {
        mem.try_set_smm_dma_exclusions(self.aseg, self.tseg)
    }

    fn windows(self, base: u64, end: u64) -> Vec<(u64, u64)> {
        let mut windows = Vec::with_capacity(2);
        let start = base.max(X86_SMRAM_ASEG_BASE);
        let limit = end.min(ASEG_END);
        if self.aseg && start < limit {
            windows.push((start, limit - start));
        }
        if let Some(tseg) = self.tseg {
            windows.push(tseg);
        }
        windows
    }
}

/// Subtract the hidden ASEG and TSEG windows from page-aligned low RAM. The controller
/// validates TSEG before calling this helper. ASEG may lie partly or entirely outside RAM.
pub fn compute_normal_low_ram_spans(
    low_ram_base: u64,
    low_ram_size: u64,
    layout: &SmmMemoryLayout,
) -> Vec<(u64, u64)> {
    let low_end = low_ram_base.saturating_add(low_ram_size);
    let mut hidden = [(0, 0); 2];
    let exclusions = SmmExclusions::for_layout(layout);
    if exclusions.aseg {
        hidden[0] = (X86_SMRAM_ASEG_BASE, ASEG_END);
    }
    if let Some((base, size)) = exclusions.tseg {
        hidden[1] = (base, base.saturating_add(size));
    }
    hidden.sort_unstable();
    let mut spans = Vec::with_capacity(3);
    let mut cursor = low_ram_base;
    for (start, end) in hidden {
        if end <= cursor || start >= low_end {
            continue;
        }
        if start > cursor {
            spans.push((cursor, start - cursor));
        }
        cursor = end;
    }
    if cursor < low_end {
        spans.push((cursor, low_end - cursor));
    }
    spans
}

// Keep the window boundaries even while visible. A visibility toggle must never
// require deleting a slot also covering ordinary RAM.
fn normal_low_ram_slots(mem: &GuestMemory, layout: &SmmMemoryLayout) -> Vec<(u64, u64)> {
    let mut spans = compute_normal_low_ram_spans(mem.base_ipa(), mem.low_size() as u64, layout);
    let mut split_at = |cut| {
        if let Some(i) = spans.iter().position(|&(start, size)| start < cut && cut < start + size) {
            let (start, size) = spans[i];
            spans[i].1 = cut - start;
            spans.insert(i + 1, (cut, start + size - cut));
        }
    };
    split_at(X86_SMRAM_ASEG_BASE);
    split_at(ASEG_END);
    if layout.tseg_size != 0 {
        split_at(layout.tseg_base);
        split_at(layout.tseg_base + layout.tseg_size);
    }
    spans
}

/// Active guest physical memory slot tracked in [`SlotTable`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SlotEntry {
    pub as_id: u16,
    /// Local slot number within `as_id` (low 16 bits of the KVM slot).
    pub slot_id: u32,
    pub gpa: u64,
    pub size: u64,
    pub host_ptr: usize,
    pub flags: u32,
    /// Optional `(guest_memfd, offset)` binding when mapped via `KVM_SET_USER_MEMORY_REGION2`.
    pub guest_memfd: Option<(RawFd, u64)>,
}

impl SlotEntry {
    /// Both KVM memory-region ioctls encode the address space in bits 31:16.
    #[inline]
    pub fn encoded_slot(&self) -> u32 {
        self.slot_id | (u32::from(self.as_id) << 16)
    }

    /// Exclusive guest physical end address (`gpa + size`).
    #[inline]
    pub const fn end(&self) -> u64 {
        self.gpa + self.size
    }

    /// Whether this slot is mapped read-only (`KVM_MEM_READONLY`).
    #[inline]
    pub const fn is_readonly(&self) -> bool {
        (self.flags & KVM_MEM_READONLY) != 0
    }
}

#[derive(Clone, Debug, Default)]
struct SlotIds {
    next: u32,
    free: BTreeSet<u32>,
}

/// Each closed window has its own anonymous mapping. The slot table retains
/// it through deletion and rollback, independently of the shared RAM fd.
#[derive(Debug)]
struct PrivateSmram {
    gpa: u64,
    size: usize,
    ptr: *mut u8,
}

// SAFETY: the mapping is owned until the last slot reference is dropped.
// The mapper serializes transfers with peers parked and DMA excluded.
unsafe impl Send for PrivateSmram {}

unsafe impl Sync for PrivateSmram {}

impl PrivateSmram {
    fn new(gpa: u64, size: usize) -> Result<Self, VmmError> {
        // SAFETY: request a fresh, page-aligned anonymous VMA of exactly the
        // validated window size. No worker can map it through the RAM fd.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        if ptr.is_null() {
            // SAFETY: mmap succeeded but a null address is unusable by KVM.
            unsafe { libc::munmap(ptr, size) };
            return Err(VmmError::NoResources);
        }
        Ok(Self { gpa, size, ptr: ptr.cast() })
    }

    fn end(&self) -> u64 {
        self.gpa + self.size as u64
    }

    fn shared_ptr(&self, mem: &GuestMemory) -> *mut u8 {
        // DMA resolution deliberately rejects this range during the transfer.
        // Check the underlying low span directly, including a clipped ASEG.
        assert!(self.gpa >= mem.base_ipa() && self.end() <= mem.base_ipa() + mem.low_size() as u64);
        mem.host_ptr().wrapping_add((self.gpa - mem.base_ipa()) as usize)
    }

    fn overlap(&self, other: &Self) -> Option<Range<u64>> {
        let range = self.gpa.max(other.gpa)..self.end().min(other.end());
        (!range.is_empty()).then_some(range)
    }

    // Called after all allocations and slot checks, before the first ioctl.
    // A resized TSEG inherits the overlap from the old private mapping, never
    // from the shared pages that a peer may have rewritten while it was closed.
    fn capture(&self, mem: &GuestMemory, retiring: &[Arc<Self>]) {
        let shared = self.shared_ptr(mem);
        // SAFETY: the new private VMA has not been installed in KVM yet.
        // Both shared and private ranges cover exactly size bytes.
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.ptr, self.size);
            volatile_copy_from_guest(shared, dst);
            for old in retiring {
                if let Some(range) = self.overlap(old) {
                    let start = (range.start - self.gpa) as usize;
                    let end = (range.end - self.gpa) as usize;
                    let src = old.ptr.add((range.start - old.gpa) as usize);
                    volatile_copy_from_guest(src, &mut dst[start..end]);
                }
            }
            volatile_zero_guest(shared, self.size);
        }
    }

    // The shared pages were zeroed on capture, but an fd holder may have written them since.
    fn wipe_shared(&self, mem: &GuestMemory) {
        // SAFETY: the window covers this shared range, which is still excluded from DMA.
        unsafe { volatile_zero_guest(self.shared_ptr(mem), self.size) };
    }

    // Only copy back the bytes becoming public. The disjoint ASEG and TSEG
    // can each intersect at most one window in the other layout.
    fn restore_visible(&self, mem: &GuestMemory, hidden: &[Arc<Self>]) {
        let shared = self.shared_ptr(mem);
        let restore = |range: Range<u64>| {
            let off = (range.start - self.gpa) as usize;
            let len = (range.end - range.start) as usize;
            // SAFETY: this subrange lies in both VMAs. The private slot has
            // been removed and the shared bytes remain excluded from DMA.
            unsafe {
                let src = std::slice::from_raw_parts(self.ptr.add(off), len);
                volatile_copy_to_guest(src, shared.add(off));
            }
        };
        if let Some(keep) = hidden.iter().find_map(|other| self.overlap(other)) {
            restore(self.gpa..keep.start);
            restore(keep.end..self.end());
        } else {
            restore(self.gpa..self.end());
        }
    }
}

/// What happens to the private contents of an SMRAM window that becomes visible again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SmramRelease {
    /// The guest opened the window itself (`D_OPEN`, `T_EN`) and expects its bytes there.
    CopyBack,
    /// Platform reset. The bytes die with the private mapping.
    Wipe,
}

impl Drop for PrivateSmram {
    fn drop(&mut self) {
        // SAFETY: the last owner releases this exact VMA after the final
        // slot deletion. Wipe it first, including aborted replacements.
        unsafe {
            volatile_zero_guest(self.ptr, self.size);
            libc::munmap(self.ptr.cast(), self.size);
        }
    }
}

#[derive(Clone, Debug)]
enum SlotKind {
    Ram,
    Smram(Arc<PrivateSmram>),
    Rom,
    Other,
}

#[derive(Clone, Debug)]
struct SlotBacking {
    owner: SlotOwner,
    kind: SlotKind,
}

#[derive(Debug)]
pub(super) struct SlotUpdateError {
    pub(super) cause: VmmError,
    rollback_failed: bool,
}

impl From<VmmError> for SlotUpdateError {
    fn from(cause: VmmError) -> Self {
        Self { cause, rollback_failed: false }
    }
}

/// Pure, lock-free-internally slot allocator tracking active KVM memory slots, validating runtime
/// page alignment, rejecting overlapping GPAs (`VmmError::Exists`), and recycling freed slot IDs.
#[derive(Clone, Debug)]
pub struct SlotTable {
    max_slots: u32,
    page_size: usize,
    ids: BTreeMap<u16, SlotIds>,
    entries: Vec<SlotEntry>,
    // Key by the encoded slot so AS 0 and AS 1 can own the same local slot independently.
    owners: BTreeMap<u32, SlotBacking>,
}

type QuiesceHook = Arc<dyn Fn() -> Result<(), VmmError> + Send + Sync>;
type FatalHook = Arc<dyn Fn(String) + Send + Sync>;
type RegionIoctl = dyn Fn(SlotEntry, bool) -> Result<(), kvm_ioctls::Error> + Send + Sync;

const ROLLBACK_FAILED: &str = "KVM SMM memory rollback failed; RAM mapping incomplete";

// Keep the original backing and the committed layout under the same lock as BAR updates.
struct MapperState {
    slots: SlotTable,
    ram: Option<Arc<GuestMemory>>,
    smm_layout: Option<SmmMemoryLayout>,
    quiesce: Option<(QuiesceHook, QuiesceHook)>,
    on_fatal: Option<FatalHook>,
}

/// Thread-safe Linux KVM guest physical memory mapper implementing [`Stage2Mapper`].
pub struct KvmStage2Mapper {
    set_region: Box<RegionIoctl>,
    user_memory2: bool,
    state: Mutex<MapperState>,
    // Serialize RAM transitions while allowing BAR and slot queries during callbacks.
    ram_update: Mutex<()>,
    poisoned: AtomicBool,
}

impl KvmStage2Mapper {
    /// Construct a mapper supporting up to `max_memslots` slots per address space.
    pub fn new(vm_fd: Arc<VmFd>, max_memslots: u32, user_memory2: bool) -> Self {
        Self::with_region_ioctl(max_memslots, user_memory2, move |entry, delete| {
            // SAFETY: All registrations are validated by SlotTable with a retained owner
            // for the requested permissions. Deletions use zero size and no host pointer.
            unsafe {
                if entry.guest_memfd.is_some() {
                    vm_fd.set_user_memory_region2(build_user_memory_region2(entry, delete))
                } else {
                    vm_fd.set_user_memory_region(build_user_memory_region(entry, delete))
                }
            }
        })
    }

    pub(super) fn with_region_ioctl(
        max_memslots: u32,
        user_memory2: bool,
        set_region: impl Fn(SlotEntry, bool) -> Result<(), kvm_ioctls::Error> + Send + Sync + 'static,
    ) -> Self {
        let state = MapperState {
            slots: SlotTable::new(max_memslots),
            ram: None,
            smm_layout: None,
            quiesce: None,
            on_fatal: None,
        };
        Self {
            set_region: Box::new(set_region),
            user_memory2,
            state: Mutex::new(state),
            ram_update: Mutex::new(()),
            poisoned: AtomicBool::new(false),
        }
    }

    /// Pause peer vCPUs around SMRAM remaps and TSEG boundary changes. The hook must exclude the
    /// calling vCPU and leave peers running if it returns an error.
    pub fn set_quiesce_hooks(&self, pause: QuiesceHook, resume: QuiesceHook) {
        self.state.lock().unwrap().quiesce = Some((pause, resume));
    }

    /// Register the VM shutdown callback for an unrecoverable mapping failure.
    pub fn set_on_fatal(&self, cb: FatalHook) {
        self.state.lock().unwrap().on_fatal = Some(cb);
    }

    /// A poisoned mapper cannot safely run the guest or accept another SMRAM update.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    // Keep teardown available after a fatal failure, but refuse all new mappings.
    fn mapping_state(&self) -> Result<MutexGuard<'_, MapperState>, VmmError> {
        let state = self.state.lock().unwrap();
        if self.is_poisoned() {
            return Err(VmmError::IllegalGuestState);
        }
        Ok(state)
    }

    fn poison(&self, state: MutexGuard<'_, MapperState>, message: &str) -> VmmError {
        self.poisoned.store(true, Ordering::Release);
        let callback = state.on_fatal.clone();
        drop(state);
        if let Some(callback) = callback {
            callback(message.to_owned());
        }
        VmmError::hypervisor(message)
    }

    /// Snapshot of currently active KVM memory slots in all address spaces.
    pub fn active_slots(&self) -> Vec<SlotEntry> {
        self.state.lock().unwrap().slots.entries().to_vec()
    }

    /// Map contiguous or split guest RAM in the normal address space.
    pub fn map_guest_memory(&self, mem: &Arc<GuestMemory>) -> Result<(), VmmError> {
        self.map_guest_memory_with_smm(mem, false)
    }

    /// Install full RAM in AS 0 and, when enabled, AS 1. Closed SMRAM will
    /// subsequently be removed from AS 0 and privately backed in AS 1.
    pub fn map_guest_memory_with_smm(
        &self,
        mem: &Arc<GuestMemory>,
        smm_enabled: bool,
    ) -> Result<(), VmmError> {
        let _update = self.ram_update.try_lock().map_err(|_| VmmError::Busy)?;
        let mut state = self.mapping_state()?;
        if state.ram.is_some() {
            return Err(VmmError::Exists);
        }
        state.slots.map_guest_memory_with(
            mem,
            smm_enabled,
            |entry| self.register_slot(entry),
            |entry| self.delete_slot(entry),
        )?;
        state.ram = Some(Arc::clone(mem));
        state.smm_layout = smm_enabled.then(SmmMemoryLayout::default);
        mem.try_set_smm_dma_exclusions(false, None)
    }

    /// Unmap all RAM slots for this backing, including split low RAM and the SMM view.
    pub fn unmap_guest_memory(&self, mem: &GuestMemory) -> Result<(), VmmError> {
        let _update = self.ram_update.try_lock().map_err(|_| VmmError::Busy)?;
        let mut state = self.state.lock().unwrap();
        state.slots.unmap_guest_memory_with(mem, |entry| self.delete_slot(entry))?;
        if state.ram.as_deref().is_some_and(|ram| std::ptr::eq(ram, mem)) {
            state.ram = None;
            state.smm_layout = None;
        }
        Ok(())
    }

    // Only called by the RAM and ROM transactions while both slot tables are alive.
    fn register_slot(&self, entry: SlotEntry) -> Result<(), VmmError> {
        (self.set_region)(entry, false).map_err(kvm_err)
    }

    fn delete_slot(&self, entry: SlotEntry) -> Result<(), VmmError> {
        (self.set_region)(entry, true).map_err(kvm_err)
    }

    fn remap_smram(
        &self,
        mem: &Arc<GuestMemory>,
        layout: &SmmMemoryLayout,
        release: SmramRelease,
        old: SmmExclusions,
        new: SmmExclusions,
    ) -> Result<(), VmmError> {
        let during = old.during_transition(new);
        // A worker may have acquired the fd while we waited for peer vCPUs.
        during.publish(mem)?;
        if during != old {
            mem.drain_inflight_dma();
        }
        let mut state = self.state.lock().unwrap();
        let update = state.slots.apply_smm_memory_map_with(
            mem,
            layout,
            release,
            |entry| self.register_slot(entry),
            |entry| self.delete_slot(entry),
        );
        let (committed, result) = match update {
            Ok(()) => {
                state.smm_layout = Some(*layout);
                (new, Ok(()))
            }
            Err(err) if err.rollback_failed => return Err(self.poison(state, ROLLBACK_FAILED)),
            Err(err) => (old, Err(err.cause)),
        };
        // Narrowing an installed exclusion should always succeed. Fail closed
        // if the DMA policy ever diverges from the installed KVM slots.
        if let Err(err) = committed.publish(mem) {
            return Err(self.poison(state, &format!("KVM failed to commit SMRAM DMA exclusions: {err}")));
        }
        result
    }

    /// Map the page-aligned contents of a firmware image read-only and retain its allocation.
    pub fn map_rom_owned<T: AsRef<[u8]> + Send + Sync + 'static>(
        &self,
        backing: Arc<T>,
        gpa: u64,
    ) -> Result<(), VmmError> {
        let bytes = backing.as_ref().as_ref();
        // SAFETY: the slice borrows the allocation held by backing, which the slot retains.
        // KVM_MEM_READONLY prohibits guest writes to these shared, immutable bytes.
        unsafe { self.map_rom(bytes.as_ptr().cast_mut(), gpa, bytes.len(), backing) }
    }

    /// Map a read-only firmware region at `gpa`.
    ///
    /// # Safety
    /// `owner` must keep `[host_ptr, host_ptr + size)` mapped and readable for as long
    /// as the slot exists, including after any failed unmap.
    pub unsafe fn map_rom(
        &self,
        host_ptr: *mut u8,
        gpa: u64,
        size: usize,
        owner: SlotOwner,
    ) -> Result<(), VmmError> {
        let mut state = self.mapping_state()?;
        let smm_enabled = state.smm_layout.is_some();
        state.slots.map_rom_with(
            (host_ptr, gpa, size),
            owner,
            smm_enabled,
            |entry| self.register_slot(entry),
            |entry| self.delete_slot(entry),
        )
    }

    /// Map a page-aligned user memory region backed by `owner`.
    ///
    /// # Safety
    /// `owner` must keep the entire range mapped with the requested permissions until
    /// successful deletion. The host must tolerate concurrent guest access, including
    /// arbitrary guest writes when `writable` is set.
    pub unsafe fn map_user_memory(
        &self,
        host_ptr: *mut u8,
        gpa: u64,
        size: usize,
        writable: bool,
        owner: SlotOwner,
    ) -> Result<(), VmmError> {
        // SAFETY: same mapping and ownership contract, without a guest_memfd binding.
        unsafe { self.map_with_memfd(host_ptr, gpa, size, writable, None, owner) }.map(|_| ())
    }

    /// Map a guest physical region with an optional `(guest_memfd, offset)` binding.
    /// Fall back to the legacy ioctl when USER_MEMORY2 is unavailable or rejects the binding.
    ///
    /// # Safety
    /// The requirements of [`Self::map_user_memory`] apply even when a guest_memfd is provided,
    /// since the fallback uses the host pointer. The supplied fd must be valid for registration
    /// and the offset must refer to the intended guest memory range.
    pub unsafe fn map_with_memfd(
        &self,
        host_ptr: *mut u8,
        gpa: u64,
        size: usize,
        writable: bool,
        guest_memfd: Option<(RawFd, u64)>,
        owner: SlotOwner,
    ) -> Result<u32, VmmError> {
        let base_flags = if writable { 0 } else { KVM_MEM_READONLY };
        let use_region2 = self.user_memory2 && guest_memfd.is_some();
        let requested_flags = if use_region2 { base_flags | KVM_MEM_GUEST_MEMFD } else { base_flags };
        let requested_memfd = if use_region2 { guest_memfd } else { None };

        let mut state = self.mapping_state()?;
        let table = &mut state.slots;
        let entry = table.allocate(host_ptr as usize, gpa, size, requested_flags, requested_memfd)?;
        table.owners.insert(entry.encoded_slot(), SlotBacking { owner, kind: SlotKind::Other });

        let mut ioctl_res = (self.set_region)(entry, false);
        if use_region2
            && let Err(err) = &ioctl_res
            && matches!(err.errno(), libc::EINVAL | libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
        {
            // Retry the same owned range with legacy KVM_SET_USER_MEMORY_REGION.
            ioctl_res = (self.set_region)(SlotEntry { flags: base_flags, guest_memfd: None, ..entry }, false);
            if ioctl_res.is_ok() {
                table.update_slot(entry.encoded_slot(), base_flags, None);
            }
        }

        if let Err(err) = ioctl_res {
            table.remove_slot_id(entry.encoded_slot());
            return Err(kvm_err(err));
        }

        Ok(entry.slot_id)
    }
}

impl Stage2Mapper for KvmStage2Mapper {
    fn map(&self, _: *mut u8, _: u64, _: usize, _: bool) -> Result<(), VmmError> {
        // A safe call with just a raw address cannot establish the lifetime of a KVM slot.
        Err(VmmError::unsupported("KVM mappings require an explicit backing owner"))
    }

    unsafe fn map_shared_slice(
        &self,
        host_ptr: *mut u8,
        ipa: u64,
        size: usize,
        writable: bool,
        owner: SlotOwner,
    ) -> Result<(), VmmError> {
        // SAFETY: the caller guarantees the mapping belongs to owner and permits guest access.
        unsafe { self.map_user_memory(host_ptr, ipa, size, writable, owner) }
    }

    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap();
        state.slots.unmap_with(ipa, size, |entry| self.delete_slot(entry))?;
        if state.ram.as_ref().is_some_and(|ram| state.slots.ram_slots(ram).next().is_none()) {
            state.ram = None;
            state.smm_layout = None;
        }
        Ok(())
    }
}

impl KvmStage2Mapper {
    fn change_smm_memory_map(&self, layout: &SmmMemoryLayout, release: SmramRelease) -> Result<(), VmmError> {
        let _update = self.ram_update.try_lock().map_err(|_| VmmError::Busy)?;
        let state = self.mapping_state()?;
        let Some(previous) = state.smm_layout else {
            return Ok(());
        };
        let mem = state.ram.clone().ok_or_else(|| VmmError::bad_argument("KVM guest RAM is not mapped"))?;
        if layout.smram_enabled && mem.is_shared_with_external_worker() {
            return Err(VmmError::unsupported(
                "cannot enable SMRAM exclusions while guest RAM memfd is shared with an external GPU worker",
            ));
        }
        state.slots.validate_smm_layout(&mem, layout)?;
        let old = SmmExclusions::for_layout(&previous);
        let new = SmmExclusions::for_layout(layout);
        let resize = layout.tseg_size != previous.tseg_size || layout.tseg_base != previous.tseg_base;
        let hooks = state.quiesce.as_ref().filter(|_| resize || old != new).cloned();
        // ram_update serializes transitions. Leave the slot lock available to
        // peers and device workers while waiting for them to finish.
        drop(state);
        if let Some((pause, _)) = &hooks {
            pause()?;
        }

        let result = self.remap_smram(&mem, layout, release, old, new);
        // Balance a successful pause on every recoverable exit, including
        // policy rejection. An incomplete rollback requires fatal shutdown
        // with both sets of exclusions in force and peers still parked.
        if let Some((_, resume)) = hooks
            && !self.is_poisoned()
            && let Err(err) = resume()
        {
            let message = format!("KVM failed to resume vCPUs after SMM memory update: {err}");
            return Err(self.poison(self.state.lock().unwrap(), &message));
        }
        result
    }
}

impl SmmMemoryController for KvmStage2Mapper {
    fn apply_smm_memory_map(&self, layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        self.change_smm_memory_map(layout, SmramRelease::CopyBack)
    }

    fn reset_smm_memory_map(&self, layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        self.change_smm_memory_map(layout, SmramRelease::Wipe)
    }
}

impl Drop for KvmStage2Mapper {
    fn drop(&mut self) {
        // Other VmFd or vCPU handles can outlive the mapper, including on early startup errors.
        // If even this final deletion fails, there is no safe time to release the backing here.
        let table = &mut self.state.get_mut().unwrap_or_else(|e| e.into_inner()).slots;
        for &entry in &table.entries {
            if let Err(err) = (self.set_region)(entry, true) {
                if let Some(owner) = table.owners.remove(&entry.encoded_slot()) {
                    std::mem::forget(owner);
                }
                // A closed stderr must not unwind past the remaining live slots.
                let _ = writeln!(
                    std::io::stderr(),
                    "guesthouse-vmm: retaining backing for KVM slot {}: {err}",
                    entry.encoded_slot()
                );
            }
        }
    }
}

mod slots;

pub use slots::{build_user_memory_region, build_user_memory_region2};

#[cfg(test)]
mod tests;
