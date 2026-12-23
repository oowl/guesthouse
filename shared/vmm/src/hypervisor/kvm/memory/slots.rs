// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The table of KVM's memory slots.

use super::*;

/// Build a `kvm_userspace_memory_region` from a [`SlotEntry`] (or a deletion region when `delete = true`).
pub fn build_user_memory_region(entry: SlotEntry, delete: bool) -> kvm_userspace_memory_region {
    if delete {
        kvm_userspace_memory_region {
            slot: entry.encoded_slot(),
            flags: 0,
            guest_phys_addr: entry.gpa,
            memory_size: 0,
            userspace_addr: 0,
        }
    } else {
        kvm_userspace_memory_region {
            slot: entry.encoded_slot(),
            flags: entry.flags & !KVM_MEM_GUEST_MEMFD,
            guest_phys_addr: entry.gpa,
            memory_size: entry.size,
            userspace_addr: entry.host_ptr as u64,
        }
    }
}

/// Build a `kvm_userspace_memory_region2` from a [`SlotEntry`] (or a deletion region when `delete = true`).
pub fn build_user_memory_region2(entry: SlotEntry, delete: bool) -> kvm_userspace_memory_region2 {
    if delete {
        kvm_userspace_memory_region2 {
            slot: entry.encoded_slot(),
            flags: 0,
            guest_phys_addr: entry.gpa,
            memory_size: 0,
            userspace_addr: 0,
            guest_memfd_offset: 0,
            guest_memfd: 0,
            pad1: 0,
            pad2: [0; 14],
        }
    } else {
        let (flags, guest_memfd, guest_memfd_offset) = match entry.guest_memfd {
            Some((fd, off)) => (entry.flags | KVM_MEM_GUEST_MEMFD, fd as u32, off),
            None => (entry.flags & !KVM_MEM_GUEST_MEMFD, 0, 0),
        };
        kvm_userspace_memory_region2 {
            slot: entry.encoded_slot(),
            flags,
            guest_phys_addr: entry.gpa,
            memory_size: entry.size,
            userspace_addr: entry.host_ptr as u64,
            guest_memfd_offset,
            guest_memfd,
            pad1: 0,
            pad2: [0; 14],
        }
    }
}

impl SlotTable {
    /// Create a slot table using the runtime host page size (`crate::os::host_page_size()`).
    pub fn new(max_slots: u32) -> Self {
        Self::with_page_size(max_slots, host_page_size())
    }

    /// Create a slot table with an explicit `page_size` (primarily for testing 4 KiB / 16 KiB / 64 KiB).
    pub fn with_page_size(max_slots: u32, page_size: usize) -> Self {
        let valid_page = if page_size >= 4096 && page_size.is_power_of_two() { page_size } else { 4096 };
        Self {
            max_slots: max_slots.min(1 << 16),
            page_size: valid_page,
            ids: BTreeMap::new(),
            entries: Vec::new(),
            owners: BTreeMap::new(),
        }
    }

    /// Configured page alignment in bytes.
    #[inline]
    pub const fn page_size(&self) -> usize {
        self.page_size
    }

    /// Maximum number of concurrent slots per address space.
    #[inline]
    pub const fn max_slots(&self) -> u32 {
        self.max_slots
    }

    /// Active slot entries.
    #[inline]
    pub fn entries(&self) -> &[SlotEntry] {
        &self.entries
    }

    /// Validate alignment, bounds, and non-overlap, then allocate and record a [`SlotEntry`].
    pub fn allocate(
        &mut self,
        host_ptr: usize,
        gpa: u64,
        size: usize,
        flags: u32,
        guest_memfd: Option<(RawFd, u64)>,
    ) -> Result<SlotEntry, VmmError> {
        self.allocate_in(AS_NORMAL, host_ptr, gpa, size, flags, guest_memfd)
    }

    /// Allocate a local slot number and validate GPA overlap within one address space.
    pub fn allocate_in(
        &mut self,
        as_id: u16,
        host_ptr: usize,
        gpa: u64,
        size: usize,
        flags: u32,
        guest_memfd: Option<(RawFd, u64)>,
    ) -> Result<SlotEntry, VmmError> {
        let page = self.page_size;
        let page_u64 = page as u64;
        let size_u64 = size as u64;

        if host_ptr == 0 || size == 0 {
            return Err(VmmError::bad_argument(format!(
                "KVM memory slot requires non-null host_ptr and non-zero size (gpa=0x{gpa:x}, size=0x{size:x})"
            )));
        }
        if !host_ptr.is_multiple_of(page)
            || !gpa.is_multiple_of(page_u64)
            || !size_u64.is_multiple_of(page_u64)
        {
            return Err(VmmError::bad_argument(format!(
                "KVM memory slot must be aligned to {page}-byte host page size (host=0x{host_ptr:x}, gpa=0x{gpa:x}, size=0x{size:x})"
            )));
        }
        let end = gpa
            .checked_add(size_u64)
            .ok_or_else(|| VmmError::bad_argument("KVM memory slot GPA range overflow"))?;
        if (host_ptr as u64).checked_add(size_u64).is_none() {
            return Err(VmmError::bad_argument("KVM memory slot host address range overflow"));
        }
        if let Some((fd, offset)) = guest_memfd {
            if fd < 0 {
                return Err(VmmError::bad_argument("negative guest_memfd descriptor"));
            }
            if !offset.is_multiple_of(page_u64) {
                return Err(VmmError::bad_argument(format!(
                    "guest_memfd offset 0x{offset:x} is not aligned to {page}-byte host page size"
                )));
            }
            if offset.checked_add(size_u64).is_none() {
                return Err(VmmError::bad_argument("guest_memfd offset + size overflow"));
            }
        }

        for existing in &self.entries {
            if existing.as_id == as_id && gpa < existing.end() && end > existing.gpa {
                return Err(VmmError::Exists);
            }
        }

        let ids = self.ids.entry(as_id).or_default();
        let slot_id = if let Some(reused) = ids.free.pop_first() {
            reused
        } else if ids.next < self.max_slots {
            let id = ids.next;
            ids.next += 1;
            id
        } else {
            return Err(VmmError::NoResources);
        };

        let entry = SlotEntry { as_id, slot_id, gpa, size: size_u64, host_ptr, flags, guest_memfd };
        self.entries.push(entry);
        Ok(entry)
    }

    fn allocate_owned(
        &mut self,
        as_id: u16,
        host_ptr: *mut u8,
        gpa: u64,
        size: usize,
        backing: &SlotBacking,
    ) -> Result<(), VmmError> {
        let flags = if matches!(backing.kind, SlotKind::Rom) { KVM_MEM_READONLY } else { 0 };
        let entry = self.allocate_in(as_id, host_ptr as usize, gpa, size, flags, None)?;
        self.owners.insert(entry.encoded_slot(), backing.clone());
        Ok(())
    }

    // KVM cannot resize slots in place. Validate the entire replacement before issuing the
    // first ioctl and hold both sets of owners under the mapper lock through any rollback.
    fn replace_with(
        &mut self,
        old: &[SlotEntry],
        prepare: impl FnOnce(&mut Self) -> Result<(), VmmError>,
        mut register: impl FnMut(SlotEntry) -> Result<(), VmmError>,
        mut delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), SlotUpdateError> {
        let mut next = self.clone();
        for entry in old {
            next.remove_slot_id(entry.encoded_slot());
        }
        let first_new = next.entries.len();
        prepare(&mut next)?;

        for (i, &entry) in old.iter().enumerate() {
            if let Err(cause) = delete(entry) {
                let rollback_failed = !self.restore_removed(&old[..i], register);
                return Err(SlotUpdateError { cause, rollback_failed });
            }
        }
        for i in first_new..next.entries.len() {
            if let Err(cause) = register(next.entries[i]) {
                // Discard unregistered slots and undo successful registrations in reverse.
                for j in (first_new..next.entries.len()).rev() {
                    let entry = next.entries[j];
                    if j < i
                        && let Err(rollback) = delete(entry)
                    {
                        // Logging must not unwind while the replacement still owns live slots.
                        let _ = writeln!(
                            std::io::stderr(),
                            "guesthouse-vmm: KVM rollback of slot {} failed: {rollback}",
                            entry.encoded_slot()
                        );
                        continue;
                    }
                    next.remove_slot_id(entry.encoded_slot());
                }
                let rollback_failed = if next.entries.len() == first_new {
                    !self.restore_removed(old, register)
                } else {
                    // A replacement is still live. Keep its exact ID and backing, since
                    // re-registering an old slot could overwrite that same kernel ID.
                    *self = next;
                    true
                };
                return Err(SlotUpdateError { cause, rollback_failed });
            }
        }
        *self = next;
        Ok(())
    }

    fn restore_removed(
        &mut self,
        removed: &[SlotEntry],
        mut register: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> bool {
        let mut complete = true;
        for &entry in removed.iter().rev() {
            if let Err(err) = register(entry) {
                // This slot was successfully deleted and could not be restored.
                complete = false;
                self.remove_slot_id(entry.encoded_slot());
                let _ = writeln!(
                    std::io::stderr(),
                    "guesthouse-vmm: KVM restore of slot {} failed: {err}",
                    entry.encoded_slot()
                );
            }
        }
        complete
    }

    pub(in super::super) fn map_guest_memory_with(
        &mut self,
        mem: &Arc<GuestMemory>,
        smm_enabled: bool,
        register: impl FnMut(SlotEntry) -> Result<(), VmmError>,
        delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let spans = mem.ram_spans();
        let backing = SlotBacking { owner: mem.clone(), kind: SlotKind::Ram };
        self.replace_with(
            &[],
            |next| {
                for &as_id in address_spaces(smm_enabled) {
                    for span in &spans {
                        if smm_enabled && as_id == AS_NORMAL && span.mem_offset == 0 {
                            for (gpa, len) in normal_low_ram_slots(mem, &SmmMemoryLayout::default()) {
                                let ptr = span.host_ptr.wrapping_add((gpa - span.gpa) as usize);
                                next.allocate_owned(as_id, ptr, gpa, len as usize, &backing)?;
                            }
                        } else {
                            next.allocate_owned(as_id, span.host_ptr, span.gpa, span.size, &backing)?;
                        }
                    }
                }
                Ok(())
            },
            register,
            delete,
        )
        .map_err(|err| err.cause)
    }

    pub(in super::super) fn map_rom_with(
        &mut self,
        (host_ptr, gpa, size): (*mut u8, u64, usize),
        owner: SlotOwner,
        smm_enabled: bool,
        register: impl FnMut(SlotEntry) -> Result<(), VmmError>,
        delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let backing = SlotBacking { owner, kind: SlotKind::Rom };
        self.replace_with(
            &[],
            |next| {
                for &as_id in address_spaces(smm_enabled) {
                    next.allocate_owned(as_id, host_ptr, gpa, size, &backing)?;
                }
                Ok(())
            },
            register,
            delete,
        )
        .map_err(|err| err.cause)
    }

    pub(super) fn ram_slots(&self, mem: &GuestMemory) -> impl Iterator<Item = SlotEntry> {
        self.entries.iter().copied().filter(move |entry| {
            self.owners.get(&entry.encoded_slot()).is_some_and(|backing| {
                matches!(backing.kind, SlotKind::Ram | SlotKind::Smram(_))
                    && backing.owner.downcast_ref::<GuestMemory>().is_some_and(|ram| std::ptr::eq(ram, mem))
            })
        })
    }

    pub(super) fn validate_smm_layout(
        &self,
        mem: &GuestMemory,
        layout: &SmmMemoryLayout,
    ) -> Result<(), VmmError> {
        let base = mem.base_ipa();
        let end = base + mem.low_size() as u64;
        let page = self.page_size as u64;
        if layout.tseg_size != 0
            && (!layout.tseg_base.is_multiple_of(page)
                || !layout.tseg_size.is_multiple_of(page)
                || layout.tseg_base < base.max(ASEG_END)
                || layout
                    .tseg_base
                    .checked_add(layout.tseg_size)
                    .is_none_or(|limit| limit > end.min(1 << 32)))
        {
            return Err(VmmError::bad_argument("KVM TSEG must be page-aligned within low RAM above ASEG"));
        }
        Ok(())
    }

    pub(in super::super) fn apply_smm_memory_map_with(
        &mut self,
        mem: &Arc<GuestMemory>,
        layout: &SmmMemoryLayout,
        release: SmramRelease,
        register: impl FnMut(SlotEntry) -> Result<(), VmmError>,
        delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), SlotUpdateError> {
        let base = mem.base_ipa();
        let end = base + mem.low_size() as u64;
        let mut normal = normal_low_ram_slots(mem, layout);
        let mut shared_smm = compute_normal_low_ram_spans(base, mem.low_size() as u64, layout);
        let mut private = SmmExclusions::for_layout(layout).windows(base, end);
        // Match on both address space and backing. Keep the same
        // private bytes across unrelated changes to the other window.
        let mut old = Vec::new();
        let mut retiring = Vec::new();
        for slot in self.ram_slots(mem).filter(|s| s.gpa < end) {
            let kind = &self.owners[&slot.encoded_slot()].kind;
            let spans = match kind {
                SlotKind::Smram(_) => &mut private,
                _ if slot.as_id == AS_SMM => &mut shared_smm,
                _ => &mut normal,
            };
            if let Some(i) = spans.iter().position(|&span| span == (slot.gpa, slot.size)) {
                spans.remove(i);
            } else {
                old.push(slot);
                if let SlotKind::Smram(window) = kind {
                    retiring.push(window.clone());
                }
            }
        }
        if old.is_empty() && normal.is_empty() && shared_smm.is_empty() && private.is_empty() {
            return Ok(());
        }
        let backing = SlotBacking { owner: mem.clone(), kind: SlotKind::Ram };
        let mut captured = Vec::new();
        let result = self.replace_with(
            &old,
            |next| {
                for (as_id, spans) in [(AS_NORMAL, normal), (AS_SMM, shared_smm)] {
                    for (gpa, len) in spans {
                        let ptr = mem.host_ptr().wrapping_add((gpa - base) as usize);
                        next.allocate_owned(as_id, ptr, gpa, len as usize, &backing)?;
                    }
                }
                let mut prepared = Vec::with_capacity(private.len());
                for (gpa, len) in private {
                    let window = Arc::new(PrivateSmram::new(gpa, len as usize)?);
                    let backing = SlotBacking { owner: mem.clone(), kind: SlotKind::Smram(window.clone()) };
                    next.allocate_owned(AS_SMM, window.ptr, gpa, window.size, &backing)?;
                    prepared.push(window);
                }
                // All fallible preparation has completed. Both address spaces
                // will be installed or rolled back by the same transaction.
                for window in &prepared {
                    window.capture(mem, &retiring);
                }
                captured = prepared;
                Ok(())
            },
            register,
            delete,
        );
        // Reopening must not expose private bytes to an fd holder if an ioctl
        // fails. Publish them only after the slot transaction commits, still
        // under the peer pause and the union of both DMA exclusions.
        let (opened, keep) = match &result {
            Ok(()) if release == SmramRelease::Wipe => {
                for window in &retiring {
                    window.wipe_shared(mem);
                }
                return result;
            }
            Ok(()) => (&retiring, &captured),
            Err(err) if err.rollback_failed => return result,
            Err(_) => (&captured, &retiring),
        };
        for window in opened {
            window.restore_visible(mem, keep);
        }
        result
    }

    pub(in super::super) fn unmap_guest_memory_with(
        &mut self,
        mem: &GuestMemory,
        mut delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let entries: Vec<_> = self.ram_slots(mem).collect();
        if entries.is_empty() {
            return Err(VmmError::bad_argument("unknown KVM guest RAM backing"));
        }
        let mut first_err = None;
        for entry in entries.into_iter().rev() {
            match delete(entry) {
                Ok(()) => {
                    self.remove_slot_id(entry.encoded_slot());
                }
                Err(err) => {
                    first_err.get_or_insert(err);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    pub(in super::super) fn unmap_with(
        &mut self,
        gpa: u64,
        size: usize,
        mut delete: impl FnMut(SlotEntry) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let entry = self.find(gpa, size)?;
        // Remove a mirrored ROM first. If either deletion fails, a retry can still find AS 0.
        if self.owners.get(&entry.encoded_slot()).is_some_and(|b| matches!(b.kind, SlotKind::Rom))
            && let Ok(mirror) = self.find_in(AS_SMM, gpa, size)
            && mirror.is_readonly()
        {
            delete(mirror)?;
            self.remove_slot_id(mirror.encoded_slot());
        }
        delete(entry)?;
        self.remove_slot_id(entry.encoded_slot());
        Ok(())
    }

    /// Look up an active slot matching `(gpa, size)` after validating page alignment.
    pub fn find(&self, gpa: u64, size: usize) -> Result<SlotEntry, VmmError> {
        self.find_in(AS_NORMAL, gpa, size)
    }

    /// Look up an exact mapping in one address space.
    pub fn find_in(&self, as_id: u16, gpa: u64, size: usize) -> Result<SlotEntry, VmmError> {
        let page = self.page_size;
        let page_u64 = page as u64;
        let size_u64 = size as u64;
        if size == 0 || !gpa.is_multiple_of(page_u64) || !size_u64.is_multiple_of(page_u64) {
            return Err(VmmError::bad_argument(format!(
                "KVM unmap requires non-zero {page}-byte aligned gpa/size (gpa=0x{gpa:x}, size=0x{size:x})"
            )));
        }
        self.entries
            .iter()
            .copied()
            .find(|e| e.as_id == as_id && e.gpa == gpa && e.size == size_u64)
            .ok_or_else(|| {
                VmmError::bad_argument(format!("unknown KVM memory slot at 0x{gpa:x} (size=0x{size:x})"))
            })
    }

    /// Remove an active slot by `(gpa, size)` and recycle its `slot_id`.
    pub fn release(&mut self, gpa: u64, size: usize) -> Result<SlotEntry, VmmError> {
        let entry = self.find(gpa, size)?;
        self.remove_slot_id(entry.encoded_slot());
        Ok(entry)
    }

    /// Remove a slot by its encoded KVM ID and recycle its local ID in that address space.
    pub fn remove_slot_id(&mut self, encoded_slot: u32) -> Option<SlotEntry> {
        let pos = self.entries.iter().position(|e| e.encoded_slot() == encoded_slot)?;
        let removed = self.entries.remove(pos);
        self.ids.get_mut(&removed.as_id).unwrap().free.insert(removed.slot_id);
        self.owners.remove(&encoded_slot);
        Some(removed)
    }

    /// Update flags/guest_memfd on an already-allocated slot (used after `USER_MEMORY2` fallback).
    pub fn update_slot(&mut self, encoded_slot: u32, flags: u32, guest_memfd: Option<(RawFd, u64)>) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.encoded_slot() == encoded_slot) {
            entry.flags = flags;
            entry.guest_memfd = guest_memfd;
        }
    }
}
