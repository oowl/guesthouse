// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! nvfwd BAR registration. KVM forbids overlapping slots, so a UVM mapping
//! splits the containing BAR 4 slot and its removal coalesces the neighbors.

use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use guesthouse_gpu_worker_proto::nvfwd::NvfwdUvmMapReq;

use super::mapping::{HostmemBacking, Mapping, check_range, invalid};
use crate::traits::Stage2Mapper;

// Each UVM interval can introduce two extra Stage-2 slots.
pub(super) const MAX_UVM_MAPPINGS: usize = 64;

#[derive(Clone)]
struct Slot {
    range: Range<u64>,
    uvm: Option<Arc<Mapping>>,
}

impl Slot {
    fn window(range: Range<u64>) -> Self {
        Self { range, uvm: None }
    }

    fn len(&self) -> usize {
        (self.range.end - self.range.start) as usize
    }
}

pub(super) struct Bar {
    pub backing: HostmemBacking,
    stage2: Arc<dyn Stage2Mapper>,
    // The logical layout survives PCI memory disable and relocation. In particular,
    // PciBus detaches the BAR before RESET prompts the worker to release its UVM maps.
    layout: Vec<Slot>,
    // Actual Stage-2 mappings, including any that could not be removed.
    base: Option<u64>,
    slots: Vec<Slot>,
}

impl Bar {
    pub fn new(backing: HostmemBacking, stage2: Arc<dyn Stage2Mapper>) -> Self {
        let size = backing.size() as u64;
        Self { backing, stage2, layout: vec![Slot::window(0..size)], base: None, slots: Vec::new() }
    }

    pub fn map(&mut self, ipa: u64) -> io::Result<()> {
        self.unmap_all();
        if self.backing.is_poisoned() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        if self.base.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let size = self.backing.size() as u64;
        check_range(ipa, size, u64::MAX)?;
        self.base = Some(ipa);
        for i in 0..self.layout.len() {
            if let Err(e) = self.register(self.layout[i].clone()) {
                self.unmap_all();
                return Err(e);
            }
        }
        Ok(())
    }

    fn register(&mut self, slot: Slot) -> io::Result<()> {
        let ipa = self.base.ok_or_else(invalid)? + slot.range.start;
        let (owner, offset) = match &slot.uvm {
            Some(mapping) => (mapping, 0),
            None => (&self.backing.mapping, slot.range.start as usize),
        };
        let ptr = owner.ptr.wrapping_add(offset);
        // Keep BAR 4 in one slot between UVM splits. On Linux, KVM's
        // hva_to_pfn_slow and hva_to_pfn_remapped derive Stage-2 write
        // permission per page from writable GUP or the host PFN mapping.
        // MAP_FIXED invalidates old translations via MMU notifiers, so
        // PROT_READ RM pages stay read-only beside RW pages in this slot.
        // SAFETY: all slots are checked page-aligned subranges of the BAR or
        // exact UVM mappings. The live slot and KVM each retain the mapping.
        unsafe { self.stage2.map_shared_slice(ptr, ipa, slot.len(), true, owner.clone()) }
            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        self.slots.push(slot);
        Ok(())
    }

    fn unregister(&mut self, slot: &Slot) -> io::Result<()> {
        let i = self.slots.iter().position(|s| s.range == slot.range).ok_or_else(invalid)?;
        let ipa = self.base.ok_or_else(invalid)? + slot.range.start;
        self.stage2.unmap(ipa, slot.len()).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        self.slots.swap_remove(i);
        Ok(())
    }

    // Only touch the affected slots. On failure roll back as much as the
    // mapper permits, always keeping owners for mappings still registered.
    fn replace(&mut self, old: &[Slot], new: &[Slot]) -> io::Result<()> {
        if self.base.is_some() {
            self.replace_registered(old, new)?;
        }
        self.layout.retain(|s| !old.iter().any(|o| o.range == s.range));
        self.layout.extend_from_slice(new);
        Ok(())
    }

    fn replace_registered(&mut self, old: &[Slot], new: &[Slot]) -> io::Result<()> {
        for (i, slot) in old.iter().enumerate() {
            if let Err(err) = self.unregister(slot) {
                for prev in &old[..i] {
                    let _ = self.register(prev.clone());
                }
                return Err(err);
            }
        }
        for (i, slot) in new.iter().enumerate() {
            if let Err(err) = self.register(slot.clone()) {
                for added in &new[..i] {
                    let _ = self.unregister(added);
                }
                for prev in old {
                    let _ = self.register(prev.clone());
                }
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn check_window(&self, offset: u64, len: u64) -> io::Result<()> {
        check_range(offset, len, self.backing.size() as u64)?;
        if self
            .layout
            .iter()
            .any(|slot| slot.uvm.is_some() && offset < slot.range.end && slot.range.start < offset + len)
        {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        Ok(())
    }

    pub fn map_uvm(&mut self, req: NvfwdUvmMapReq, fd: OwnedFd) -> io::Result<()> {
        if self.base.is_none() {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        self.check_window(req.offset, req.len)?;
        if self.layout.iter().filter(|s| s.uvm.is_some()).count() >= MAX_UVM_MAPPINGS {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let end = req.offset + req.len;
        let old = self
            .layout
            .iter()
            .find(|s| s.range.start <= req.offset && end <= s.range.end)
            .cloned()
            .ok_or_else(invalid)?;
        let owner = Mapping::uvm(fd, req.address, req.len)?;
        let mut new = Vec::with_capacity(3);
        if old.range.start < req.offset {
            new.push(Slot::window(old.range.start..req.offset));
        }
        if end < old.range.end {
            new.push(Slot::window(end..old.range.end));
        }
        // Insert UVM last, so a failure in either neighbor never leaves an
        // unacknowledged UVM mapping active.
        new.push(Slot { range: req.offset..end, uvm: Some(owner) });
        self.replace(&[old], &new)
    }

    pub fn unmap_uvm(&mut self, req: NvfwdUvmMapReq) -> io::Result<()> {
        check_range(req.offset, req.len, self.backing.size() as u64)?;
        let mut range = req.offset..req.offset + req.len;
        let uvm = self
            .layout
            .iter()
            .find(|s| s.range == range && s.uvm.as_ref().is_some_and(|m| m.ptr as u64 == req.address))
            .cloned()
            .ok_or_else(invalid)?;
        let mut old = vec![uvm];
        for s in &self.layout {
            if s.uvm.is_none() && (s.range.end == req.offset || s.range.start == req.offset + req.len) {
                range.start = range.start.min(s.range.start);
                range.end = range.end.max(s.range.end);
                old.push(s.clone());
            }
        }
        self.replace(&old, &[Slot::window(range)])
    }

    pub fn unmap_at(&mut self, old_ipa: u64) {
        if self.base == Some(old_ipa) {
            self.unmap_all();
        }
    }

    /// Switch the guest to the pre-reserved copy-on-write view of its slots.
    /// The original shared mapping is retained separately for IPC publication.
    pub fn isolate_slots(&mut self, private: Arc<Mapping>) -> io::Result<()> {
        let base = self.base;
        self.detach_permanently();
        self.backing.mapping = private;
        if let Some(ipa) = base {
            self.map(ipa)?;
        }
        Ok(())
    }

    fn detach_permanently(&mut self) {
        self.unmap_all();
        if self.base.is_some() {
            self.unmap_all();
            if self.base.is_some() {
                // A failed device must never leave KVM attached to an unsafe BAR.
                std::process::abort();
            }
        }
    }

    pub fn reset(&mut self) {
        if self.backing.is_poisoned() {
            self.detach_permanently();
        } else {
            self.unmap_all();
        }
        self.layout.clear();
        self.layout.push(Slot::window(0..self.backing.size() as u64));
    }

    fn unmap_all(&mut self) {
        if let Some(base) = self.base {
            self.slots.retain(|s| {
                if let Err(err) = self.stage2.unmap(base + s.range.start, s.len()) {
                    // A closed stderr must not unwind past remaining live slots.
                    let _ = writeln!(
                        io::stderr(),
                        "guesthouse-vmm: nvfwd unmap at {base:#x}+{:#x} failed: {err}",
                        s.range.start
                    );
                    return true;
                }
                false
            });
            if self.slots.is_empty() {
                self.base = None;
            }
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        self.unmap_all();
        // Borrowing mappers can outlive the device. Never free a mapping
        // underneath a slot when even its final unmap failed.
        for slot in self.slots.drain(..) {
            let owner = slot.uvm.unwrap_or_else(|| Arc::clone(&self.backing.mapping));
            std::mem::forget(owner);
        }
    }
}
