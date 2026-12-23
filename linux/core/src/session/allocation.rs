//! Handlers for allocations and resources.

use super::{Handled, Session, answer_status};
use crate::deferred::{DeferredAction, FreedAllocation};
use crate::gpu_addresses::ADDRESSES_END;
use crate::tables::Allocation;
use guesthouse_backend::{
    AllocationShape, Backend, BackendError, GuestMemory, MapRequest, MemoryId, MemoryKind, SurfaceShape,
    UnmapRequest,
};
use guesthouse_messages::address::PAGE_SIZE;
use guesthouse_messages::allocation::{
    CACHED_FOR_CPU, CreateAllocation, CreateAllocationAnswer, DestroyAllocation, OpenResource, PRIMARY,
    SetGuestPages, lock_answer, locked_allocation,
};
use guesthouse_messages::allocation::{OfferAllocations, ReclaimAllocations, UpdateAllocationProperty};
use guesthouse_messages::priority::{self, NORMAL_PRIORITY, PriorityRequest};
use guesthouse_messages::standard::{DescribeStandard, StandardRecord};
use guesthouse_messages::wire::{align_up, checked_align_up};
use guesthouse_messages::{MessageHeader, Status};
use std::time::Instant;

/// The guest's own number for 32-bit colour.
const FORMAT_32_BIT: u32 = 21;
/// Standard surfaces fill whole units of this size in video memory.
const STANDARD_GRAIN: u64 = 64 << 10;
/// The colour word of a standard surface, which is never a vendor's special case.
const STANDARD_COLOUR: u32 = 0;
/// How many of the vendor's descriptions of standard surfaces are kept. The kernel creates each
/// surface right after asking, and makes only a few at a time.
const STANDARD_DATA_KEPT: usize = 16;

fn standard_shape(record: &StandardRecord) -> AllocationShape {
    AllocationShape {
        // Past the largest allocation either way, which is refused when it's made.
        size: checked_align_up(record.exact_size(), STANDARD_GRAIN).unwrap_or(u64::MAX),
        exact_size: record.exact_size(),
        surface: Some(SurfaceShape {
            width: record.width,
            height: record.height,
            format: FORMAT_32_BIT,
            pitch: record.pitch,
            tiling: None,
            refresh: record.refresh,
            samples: (1, 0),
            colour: STANDARD_COLOUR,
        }),
        gpu_cached: false,
        kind: MemoryKind::PLAIN,
        cpu_in_video: false,
    }
}

impl<B: Backend, M: GuestMemory> Session<B, M> {
    /// Lets the GPU reach guest memory mapped in this process, by its file where the memory has one.
    fn adopt_guest_pages(&mut self, host_address: u64, size: u64) -> Result<MemoryId, BackendError> {
        match self.memory.file_pages(host_address, size) {
            Some(pages) => self.backend.adopt_file_pages(host_address, size, &pages),
            None => self.backend.adopt_host_pages(host_address, size),
        }
    }

    fn shape_of(&mut self, private: &[u8]) -> AllocationShape {
        match self.standard_shape_of(private) {
            Some(shape) => shape,
            None => self.backend.describe_allocation(private),
        }
    }

    /// The shape of a standard surface, if `private` describes one: the daemon's own record, or
    /// the vendor's data the core handed out for it.
    fn standard_shape_of(&self, private: &[u8]) -> Option<AllocationShape> {
        let ours = StandardRecord::parse(private).map(|record| standard_shape(&record));
        ours.or_else(|| {
            let mut given = self.standard_data.iter().rev();
            given.find(|(data, _)| data.as_slice() == private).map(|&(_, shape)| shape)
        })
    }

    /// Describes a surface the guest's kernel makes itself, in the vendor's private data when the
    /// vendor's user-mode driver reads it.
    pub(super) fn describe_standard_allocation(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = DescribeStandard::parse(message)?;
        let surface = request.surface();
        let vendor_data = self.backend.standard_allocation_data(&surface);
        request.answer(vendor_data.as_deref(), out);
        if let Some(data) = vendor_data {
            let shape = self.backend.standard_allocation_shape(&surface);
            let shape = shape.unwrap_or_else(|| standard_shape(&surface.record()));
            if self.standard_data.len() == STANDARD_DATA_KEPT {
                self.standard_data.pop_front();
            }
            self.standard_data.push_back((data, shape));
        }
        Ok(())
    }

    /// The video memory the guest's allocations hold. Guest memory does not count: it is not on
    /// the card.
    pub(super) fn video_in_use(&self) -> u64 {
        let on_card =
            self.allocations.values().filter(|allocation| holds_memory(allocation) && !allocation.spilled);
        on_card.map(|allocation| allocation.size).fold(0, u64::saturating_add)
    }

    /// The bytes and the count of the allocations that hold memory on the card, or in system
    /// memory the card reaches when `spilled`: all of them, or one process's.
    pub(super) fn memory_held(&self, owner: Option<u32>, spilled: bool) -> (u64, u32) {
        let held = self.allocations.values().filter(|allocation| {
            holds_memory(allocation)
                && allocation.spilled == spilled
                && owner.is_none_or(|owner| allocation.owner == owner)
        });
        held.fold((0, 0), |(bytes, count), allocation| (bytes.saturating_add(allocation.size), count + 1))
    }

    /// The system memory allocations hold that the card had no room for.
    pub(super) fn spilled_in_use(&self) -> u64 {
        let spilled =
            self.allocations.values().filter(|allocation| holds_memory(allocation) && allocation.spilled);
        spilled.map(|allocation| allocation.size).fold(0, u64::saturating_add)
    }

    /// Video memory for an allocation, or, when the card refuses, system memory the card reaches,
    /// up to a share of the guest's RAM as Windows shares system memory with a card. Says which.
    pub(super) fn card_or_spill_memory(
        &mut self,
        size: u64,
        kind: MemoryKind,
    ) -> Result<(MemoryId, u64, bool), BackendError> {
        self.card_or_spill_memory_in(size, kind, None)
    }

    /// As [`Self::card_or_spill_memory`], telling the backend which space alone is
    /// expected to use the memory, when one is.
    pub(super) fn card_or_spill_memory_in(
        &mut self,
        size: u64,
        kind: MemoryKind,
        space: Option<guesthouse_backend::SpaceId>,
    ) -> Result<(MemoryId, u64, bool), BackendError> {
        if self.eats_card_reserve(size)
            && let Some(spilled) = self.spill_memory(size, kind, &"it is down to what is kept free", false)
        {
            return Ok(spilled);
        }
        let first = match space {
            Some(space) => self.backend.allocate_video_memory_in(size, kind, space),
            None => self.backend.allocate_video_memory(size, kind),
        };
        let refused = match first {
            Ok((memory, given)) => return Ok((memory, given, false)),
            Err(error) => error,
        };
        self.spill_memory(size, kind, &refused, true).ok_or(refused)
    }

    /// Whether `size` more bytes would leave the card less free than is kept free on it, where a
    /// reserve is set and the backend can say what is free. The card's page tables and the
    /// daemon's own channels need video memory as well: with none left a map fails, and the
    /// guest's driver answers that by failing its device.
    pub(super) fn eats_card_reserve(&self, size: u64) -> bool {
        let reserve = self.config.card_reserve;
        reserve != 0
            && self.backend.card_memory_free().is_some_and(|free| free < size.saturating_add(reserve))
    }

    /// System memory the card reaches, for an allocation the card has no room for, and why it
    /// hasn't. `None` when there is none to give, said in the log if `loud`.
    fn spill_memory(
        &mut self,
        size: u64,
        kind: MemoryKind,
        why: &dyn std::fmt::Display,
        loud: bool,
    ) -> Option<(MemoryId, u64, bool)> {
        let room = self.config.limits.system_budget / SPILL_SHARE;
        if self.spilled_in_use().saturating_add(size) > room {
            if loud {
                log::warn!(
                    "the card refused {size:#x} bytes, and system memory for the card is full too: {why}"
                );
            }
            return None;
        }
        match self.backend.allocate_spill_memory(size, kind) {
            Ok((memory, given)) => {
                if std::mem::replace(&mut self.spill_noted, true) {
                    log::debug!("{size:#x} bytes went to system memory, as the card had no room: {why}");
                } else {
                    let free = self.backend.card_memory_free();
                    let free = free
                        .map_or(String::new(), |free| format!(", and the card has {} MiB free", free >> 20));
                    log::warn!(
                        "the card is full ({why}), so {size:#x} bytes went to system memory, and more may. \
                         Programs run slower like this, as on Windows when a card fills up. The guest has \
                         {} MiB on the card{free}",
                        self.video_in_use() >> 20
                    );
                }
                Some((memory, given, true))
            }
            Err(error) => {
                if loud {
                    log::warn!("the card refused {size:#x} bytes, and system memory refused too: {error}");
                }
                None
            }
        }
    }

    /// Whether memory the guest is yet to list would be more than it has. Each page waiting for its
    /// number takes room here, so the list can't be left to grow with what a message says.
    fn over_guest_memory(&self, wanted: u64) -> bool {
        let waiting = self.allocations.values().filter(|allocation| allocation.pending_pages.is_some());
        let waiting = waiting.map(|allocation| allocation.size);
        waiting.fold(wanted, u64::saturating_add) > self.config.limits.system_budget
    }

    /// What stops these allocations being made, if anything does.
    fn refusal(&self, guest_backed: bool, shapes: &[AllocationShape]) -> Option<Status> {
        if guest_backed {
            let wanted = shapes.iter().map(|shape| shape.exact_size).fold(0, u64::saturating_add);
            return self.over_guest_memory(wanted).then_some(Status::NO_MEMORY);
        }
        let wanted = shapes.iter().map(|shape| shape.size).fold(0, u64::saturating_add);
        let too_large = shapes.iter().any(|shape| shape.size > ADDRESSES_END);
        (too_large || self.refuse_over_video_cap(wanted)).then_some(Status::NO_VIDEO_MEMORY)
    }

    /// The cap and current use if the request would exceed the guest's video cap.
    pub(super) fn exceeded_video_cap(&self, wanted: u64) -> Option<(u64, u64)> {
        let cap = self.config.limits.video_cap?;
        let used = self.video_in_use();
        (used.saturating_add(wanted) > cap).then_some((cap, used))
    }

    /// Warn only when refusing a guest request. Optional moves can stay in system memory.
    pub(super) fn refuse_over_video_cap(&self, wanted: u64) -> bool {
        let Some((cap, used)) = self.exceeded_video_cap(wanted) else { return false };
        log::warn!("{}", cap_warning(cap, used, wanted));
        true
    }

    pub(super) fn create_allocation(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = CreateAllocation::parse(message)?;
        let guest_backed = request.guest_backed();
        CreateAllocationAnswer::begin(request.count, out);
        let shapes: Vec<AllocationShape> =
            request.entries().map(|entry| self.shape_of(entry.private)).collect();
        // All of it or none, as nothing has been made yet that would need taking back.
        let refused = request.entries().any(|entry| {
            self.standard_shape_of(entry.private).is_none()
                && !self.backend.allocation_data_valid(entry.private)
        });
        if refused {
            log::info!("refused an allocation whose private data the vendor's driver wouldn't take");
            CreateAllocationAnswer::fail(Status::INVALID_PARAMETER, out);
            return Ok(());
        }
        if let Some(status) = self.refusal(guest_backed, &shapes) {
            CreateAllocationAnswer::fail(status, out);
            return Ok(());
        }
        let owner = MessageHeader::process_of(message)?;
        // A settings change often frees one pool just before requesting its
        // replacement. Reap completed releases once per request, before the
        // reserve check. Never wait for an unfinished queue to make room.
        if !guest_backed && self.config.card_reserve != 0 && !self.deferred.is_empty() {
            self.run_deferred();
        }
        let resource = self.take_handle()?;
        self.resources.insert(resource, Vec::with_capacity(request.count));
        CreateAllocationAnswer::set_resource(resource, out);
        if request.shared_by_global_handle() {
            // The guest opens it by this from another device, and an open finds resources by handle.
            CreateAllocationAnswer::set_global_share(resource, out);
            self.global_shares.insert(resource);
        }
        for (index, (entry, shape)) in request.entries().zip(shapes).enumerate() {
            let handle = self.take_handle()?;
            let mut allocation = Allocation {
                owner,
                resource,
                gpu_cached: shape.gpu_cached,
                primary: entry.flags & PRIMARY != 0,
                surface: shape.surface,
                kind: shape.kind,
                ..Allocation::default()
            };
            if guest_backed {
                // The size in the answer is how much memory the guest locks, so it must be exact.
                allocation.size = shape.exact_size;
                let pages = shape.exact_size.div_ceil(PAGE_SIZE) as usize;
                allocation.pending_pages = Some(vec![None; pages]);
            } else {
                // Memory nothing shares by a global handle and no screen shows is, as far
                // as is known when it is made, its process's alone.
                let alone = !request.shared_by_global_handle() && !allocation.primary;
                // Only a space the process already has: making one here would change what a new
                // process's first allocation does.
                let space = if alone { self.spaces.get(&owner).copied() } else { None };
                let (memory, size, spilled) = self.card_or_spill_memory_in(shape.size, shape.kind, space)?;
                allocation.memory = Some(memory);
                allocation.size = size;
                allocation.spilled = spilled;
                allocation.in_video_for_cpu = !spilled && self.stays_in_video(shape.cpu_in_video);
            }
            log::debug!(
                "allocation {handle:#x} in process {owner:#x}: {:#x} bytes, guest backed {guest_backed}, primary {}",
                allocation.size,
                allocation.primary
            );
            // On the basic display the guest's kernel copies DWM's primaries to the staging surface,
            // and that path needs the flag back. Once our display driver has a ring, the screen is a
            // surface in its process and nothing scans out, so no surface is a primary any more:
            // the guest's kernel would otherwise look for a display adapter behind each one, and a
            // render-only adapter has none.
            let primary = if self.display_driver_seen { 0 } else { entry.flags & PRIMARY };
            // Video memory laid into the window is reached through the card's BAR, which only a
            // write-combined guest mapping makes quick: see `window_lock`.
            let cached = if allocation.in_video_for_cpu { 0 } else { CACHED_FOR_CPU };
            let flags = primary | cached;
            CreateAllocationAnswer::set_entry(index, handle, entry.private_size, flags, allocation.size, out);
            if let Some(surface) = shape.surface {
                let fields = [
                    surface.width,
                    surface.height,
                    surface.format,
                    surface.samples.0,
                    surface.samples.1,
                    surface.refresh.0,
                    surface.refresh.1,
                ];
                CreateAllocationAnswer::set_surface(index, fields, out);
            }
            let private_at = out.len();
            out.extend_from_slice(entry.private);
            if self.standard_shape_of(entry.private).is_none() {
                self.backend.finish_allocation_data(&mut out[private_at..], shape.size);
            }
            self.allocations.insert(handle, allocation);
            self.resources.get_mut(&resource).expect("made above").push(handle);
            // Only the newest allocation can be the description of the range asked for next.
            match shape.kind {
                MemoryKind::PLAIN => {
                    self.described_surfaces.remove(&owner);
                    self.newest_description = None;
                }
                kind => {
                    self.described_surfaces.insert(owner, (handle, kind));
                    self.newest_description = Some((owner, handle, kind));
                }
            }
        }
        CreateAllocationAnswer::finish(out);
        Ok(())
    }

    pub(super) fn destroy_allocation(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = DestroyAllocation::parse(message)?;
        let resource = request.resource;
        answer_status(Status::SUCCESS, out);
        if let Some(users) = self.resource_users.get_mut(&resource)
            && *users > 1
        {
            *users -= 1;
            return Ok(());
        }
        let request = request.with_handles()?;
        let members = self.resources.get(&resource).map_or(&[][..], Vec::as_slice);
        if !self.copies.is_empty()
            && request.handles.iter().chain(members.iter().copied()).any(|handle| self.copy_uses(handle))
        {
            out.clear();
            self.park(message);
            return Ok(());
        }
        self.resource_users.remove(&resource);
        // Each process sends this twice: once for the resource and once for its allocations by name.
        // Naming one frees it, unless other processes may still reach it, like dwm's last frame. An
        // entry in the users table stays until the last user goes, however few are left.
        let held_elsewhere = |handle: &u32| {
            self.allocations.get(handle).is_some_and(|allocation| {
                let owner = allocation.resource;
                self.resource_users.contains_key(&owner)
                    || self.shared_objects.values().any(|&object| object == owner)
            })
        };
        let mut handles: Vec<u32> = request.handles.iter().filter(|handle| !held_elsewhere(handle)).collect();
        handles.extend(self.resources.remove(&resource).unwrap_or_default());
        self.global_shares.remove(&resource);
        self.run_deferred();
        self.free_allocations(handles);
        Ok(())
    }

    /// Frees each allocation once the GPU is done with what it was given, as the guest destroyed it.
    pub(super) fn free_allocations(&mut self, handles: Vec<u32>) {
        for handle in handles {
            self.allocation_going(handle);
            if self.newest_description.is_some_and(|(_, described, _)| described == handle) {
                // Its kind stays for the ranges asked for next, which the description was made for.
                log::debug!("the description {handle:#x} is destroyed before the next allocation");
            }
            let Some(allocation) = self.allocations.remove(&handle) else { continue };
            self.leave_resource(allocation.resource, handle);
            let Some(memory) = allocation.memory else { continue };
            let freed = FreedAllocation {
                memory,
                mappings: allocation.mappings,
                view: allocation.view,
                shared: allocation.guest_address.map(|address| (address, allocation.size)),
                in_video_for_cpu: allocation.in_video_for_cpu,
            };
            self.defer(DeferredAction::FreeAllocation(freed));
        }
    }

    /// The guest's wish for where an allocation lives and how the GPU reaches it. The host's driver
    /// places memory itself, so this only checks the message and answers that nothing is pending.
    pub(super) fn update_allocation_property(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let update = UpdateAllocationProperty::parse(message)?;
        log::debug!(
            "allocation {:#x} property update: segments={:#x} preference={:#x} flags={:#x} mask={:#x}",
            update.allocation,
            update.supported_segments,
            update.segment_preference,
            update.flags,
            update.property_mask
        );
        UpdateAllocationProperty::answer(Status::SUCCESS, out);
        Ok(())
    }

    /// Allocations the guest gives up for now. Nothing is taken from them, so there is nothing to
    /// do but answer.
    pub(super) fn offer_allocations(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        OfferAllocations::parse(message)?;
        answer_status(Status::SUCCESS, out);
        Ok(())
    }

    /// Allocations the guest takes back. They were never taken from it, so all come back intact
    /// and there is no fence to wait for.
    pub(super) fn reclaim_allocations(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        ReclaimAllocations::parse(message)?.answer(out);
        Ok(())
    }

    /// Keeps the priorities for the allocations named, or for the whole resource if none is. The
    /// host's driver is left to choose what stays in video memory, so this only remembers them.
    pub(super) fn set_allocation_priority(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = PriorityRequest::parse(message)?;
        let priorities = request.priorities()?;
        if request.handles.is_empty() {
            let priority = priorities.iter().next();
            for handle in self.resources.get(&request.resource).into_iter().flatten() {
                if let Some(allocation) = self.allocations.get_mut(handle) {
                    allocation.priority = priority;
                }
            }
        } else {
            for (handle, priority) in request.handles.iter().zip(priorities.iter()) {
                if let Some(allocation) = self.allocations.get_mut(&handle) {
                    allocation.priority = Some(priority);
                }
            }
        }
        answer_status(Status::SUCCESS, out);
        Ok(())
    }

    /// The priorities the guest set, or the normal one for what it never set. A resource alone is
    /// answered with its first allocation's.
    pub(super) fn get_allocation_priority(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = PriorityRequest::parse(message)?;
        let priority_of = |handle: &u32| {
            self.allocations.get(handle).and_then(|allocation| allocation.priority).unwrap_or(NORMAL_PRIORITY)
        };
        if request.handles.is_empty() {
            let first = self.resources.get(&request.resource).and_then(|members| members.first());
            priority::answer(std::iter::once(first.map_or(NORMAL_PRIORITY, priority_of)), out);
        } else {
            priority::answer(request.handles.iter().map(|handle| priority_of(&handle)), out);
        }
        Ok(())
    }

    /// A resource goes with its last allocation, as nothing can open it after that.
    fn leave_resource(&mut self, resource: u32, handle: u32) {
        let Some(members) = self.resources.get_mut(&resource) else { return };
        members.retain(|&member| member != handle);
        if members.is_empty() {
            self.resources.remove(&resource);
            self.global_shares.remove(&resource);
        }
    }

    /// Handles mean the same to every process here, so opening returns the existing ones and the
    /// resource counts its users.
    pub(super) fn open_resource(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = OpenResource::parse(message)?;
        let global = Some(request.shared).filter(|shared| self.global_shares.contains(shared));
        let resource = self.shared_objects.get(&request.shared).copied().or(global);
        let found = resource.and_then(|resource| Some((resource, self.resources.get(&resource)?)));
        match found.filter(|(_, handles)| handles.len() >= request.count) {
            Some((resource, handles)) => {
                request.answer(resource, &handles[..request.count], out);
                *self.resource_users.entry(resource).or_insert(1) += 1;
            }
            None => request.refuse(out),
        }
        Ok(())
    }

    /// Gives the guest's CPU access. The first lock moves the allocation from video memory to pages
    /// shared with the guest, at the same GPU addresses.
    pub(super) fn lock_for_cpu(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let handle = locked_allocation(message)?;
        if self.copy_uses(handle) {
            self.park(message);
            return Ok(());
        }
        let Some(allocation) = self.allocations.get(&handle) else {
            lock_answer(Status::INVALID_PARAMETER, 0, out);
            return Ok(());
        };
        let Some(memory) = allocation.memory else {
            lock_answer(Status::INVALID_PARAMETER, 0, out);
            return Ok(());
        };
        if let Some(address) = allocation.guest_address {
            lock_answer(Status::SUCCESS, address, out);
            return Ok(());
        }
        let size = allocation.size;
        if allocation.in_video_for_cpu {
            return self.lock_in_vram(handle, memory, size, out);
        }
        let preserve = self.work_started > 0 && !allocation.mappings.is_empty();
        if preserve && !self.first_locks_waited.remove(&handle) && self.wait_for_first_lock(handle, message) {
            return Ok(());
        }
        if preserve && !self.copies.is_empty() {
            // The vendor's copies run in order, and this one needs them finished.
            self.park(message);
            return Ok(());
        }
        let (fresh, limit) = (self.placed_io_space()?.after_fences(), self.memory.window()?.end);
        let Some((address, used_before)) = self.guest_ranges.take(size, fresh, limit) else {
            lock_answer(Status::NO_MEMORY, 0, out);
            return Ok(());
        };
        // Video memory nothing has written holds zeroes, and so do zeroed pages, without the copy.
        let untouched = preserve && self.backend.new_video_memory_is_zero() && self.never_written(handle);
        let started = Instant::now();
        if used_before || untouched {
            // Another allocation's data must not reach this one.
            self.memory.zero(address, size)?;
        }
        let pages_size = align_up(size, PAGE_SIZE);
        let host_address = self.memory.host_address(address, pages_size)?;
        let shared = self.adopt_guest_pages(host_address, pages_size)?;
        let has_mappings = !self.allocations[&handle].mappings.is_empty();
        let own = if has_mappings { Some(self.own_space()?) } else { None };
        if let (true, false, Some(own)) = (preserve, untouched, own) {
            let host = &mut super::services!(self);
            if let Err(error) = self.backend.preserve_contents(host, own, memory, shared, size) {
                // No GPU address has changed yet. A retry must see the original data
                // and be able to use this part of the guest window again.
                self.backend.release_memory(shared);
                self.guest_ranges.release(address, size);
                log::warn!("copying {handle:#x} for a CPU lock: {error}");
                lock_answer(Status::UNSUCCESSFUL, 0, out);
                return Ok(());
            }
        }
        let copied = started.elapsed();
        for mapping in &self.allocations[&handle].mappings {
            self.log_unmap_in_flight("a first lock", mapping.address, mapping.length);
        }
        let allocation = self.allocations.get_mut(&handle).expect("read above");
        for mapping in &allocation.mappings {
            let unmap = UnmapRequest {
                space: mapping.space,
                memory,
                address: mapping.address,
                length: mapping.length,
            };
            self.backend.unmap(&unmap)?;
            self.backend.map(&MapRequest {
                space: mapping.space,
                memory: shared,
                offset: mapping.first,
                length: mapping.length,
                address: mapping.address,
                small_pages: false,
                // The daemon's own copies carry no cache invalidates, so its mappings stay uncached.
                gpu_cached: Some(mapping.space) != own && allocation.gpu_cached,
                readable: true,
                writable: true,
                executable: false,
                memory_type: guesthouse_backend::MapMemoryType::Default,
                driver_protection: 0,
            })?;
        }
        allocation.memory = Some(shared);
        allocation.guest_address = Some(address);
        self.backend.release_memory(memory);
        if preserve {
            log::debug!(
                "first lock of {handle:#x}: {size:#x} bytes {} in {:.1} ms, {:.1} ms in all",
                if untouched { "left as zeroes, as nothing had written them" } else { "copied" },
                copied.as_secs_f64() * 1000.0,
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        lock_answer(Status::SUCCESS, address, out);
        Ok(())
    }

    /// Long lists come in several messages, and the allocation is ready after the last.
    pub(super) fn set_guest_pages(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = SetGuestPages::parse(message)?;
        let pending = self.allocations.get_mut(&request.allocation).and_then(|a| a.pending_pages.as_mut());
        let Some(pending) = pending else {
            answer_status(Status::INVALID_PARAMETER, out);
            return Ok(());
        };
        let slots =
            request.first.checked_add(request.count).and_then(|end| pending.get_mut(request.first..end));
        let Some(slots) = slots else {
            answer_status(Status::INVALID_PARAMETER, out);
            return Ok(());
        };
        slots.iter_mut().zip(request.pages()?.iter()).for_each(|(slot, page)| *slot = Some(page));
        answer_status(Status::SUCCESS, out);
        if pending.iter().any(Option::is_none) {
            return Ok(());
        }
        let pages: Vec<u64> = pending.iter().flatten().copied().collect();
        let allocation = self.allocations.get_mut(&request.allocation).expect("found above");
        allocation.pending_pages = None;
        let view = self
            .memory
            .map_pages(&pages)
            .map_err(|error| BackendError::new(format!("mapping guest pages: {error}")))?;
        allocation.view = Some(view);
        let adopted = self.adopt_guest_pages(view.host_address, view.size);
        let allocation = self.allocations.get_mut(&request.allocation).expect("found above");
        match adopted {
            Ok(memory) => allocation.memory = Some(memory),
            Err(error) => {
                // An allocation with no memory is freed without a look at its view.
                allocation.view = None;
                self.memory.unmap_pages(view);
                return Err(error.into());
            }
        }
        Ok(())
    }
}

/// Windows lets a card use up to half the system's memory.
const SPILL_SHARE: u64 = 2;

/// Whether an allocation holds memory of its own, rather than the guest's pages or a lock's.
fn holds_memory(allocation: &Allocation) -> bool {
    allocation.memory.is_some() && allocation.guest_address.is_none() && allocation.view.is_none()
}

/// What the log says when the machine's video memory cap refuses an allocation. The guest's
/// driver usually gives the device up straight after, and a game then crashes in its own code,
/// so this line is what says why.
pub(super) fn cap_warning(cap: u64, used: u64, wanted: u64) -> String {
    const MIB: u64 = 1 << 20;
    format!(
        "the machine's video memory cap of {} MiB refused {} MiB more, with {} MiB in use. \
         The program that asked will likely fail. Raise the cap or set it to automatic in the \
         machine's settings",
        cap / MIB,
        wanted.div_ceil(MIB),
        used.div_ceil(MIB)
    )
}
