//! Video-memory pool for channel control blocks (USERD).
//!
//! Turing, Ampere and Ada only store 40 physical address bits for USERD, so host pages mapped
//! through an IOMMU fail channel creation once IOVAs move above 40 bits. Allocating a small
//! video-memory slab and mapping it for CPU access keeps USERD addresses well under 40 bits.
//! On a unified GPU there is no such mapping. Both kinds of channel keep
//! USERD in their already-pinned system area, as discrete Blackwell does.

use crate::rm::Handle;

/// Bytes reserved per channel inside a slab. Hardware USERD is 512 bytes; 4 KiB matches the RM's
/// `RM_PAGE_SIZE` alignment so sub-memory descriptors stay page-separated.
pub(crate) const USERD_SLOT_SIZE: usize = 0x1000;

/// Size of each video-memory slab (256 KiB = 64 slots, aligned to 64 KiB big pages).
pub(crate) const USERD_SLAB_SIZE: usize = 0x40000;

#[derive(Debug)]
struct UserdSlab {
    memory: Handle,
    base: *mut u8,
}

/// One slot inside a mapped video-memory USERD slab.
#[derive(Debug)]
pub(crate) struct UserdSlot {
    slab: usize,
    slot: usize,
    pub memory: Handle,
    pub offset: u64,
    pub ptr: *mut u8,
}

/// Pool of reusable USERD slots carved out of video-memory slabs.
#[derive(Debug, Default)]
pub(crate) struct UserdPool {
    slabs: Vec<UserdSlab>,
    free: Vec<(usize, usize)>,
}

impl UserdPool {
    pub(crate) fn is_empty(&self) -> bool {
        self.slabs.is_empty()
    }

    pub(crate) fn free_is_empty(&self) -> bool {
        self.free.is_empty()
    }

    pub(crate) fn add_slab(&mut self, memory: Handle, base: *mut u8) {
        let slab = self.slabs.len();
        self.slabs.push(UserdSlab { memory, base });
        let slots = USERD_SLAB_SIZE / USERD_SLOT_SIZE;
        for slot in (0..slots).rev() {
            self.free.push((slab, slot));
        }
    }

    pub(crate) fn take(&mut self) -> UserdSlot {
        let (slab, slot) = self.free.pop().expect("caller refilled empty pool");
        let offset = (slot * USERD_SLOT_SIZE) as u64;
        // SAFETY: `slot * USERD_SLOT_SIZE` is within the `USERD_SLAB_SIZE` mapping at `base`.
        let ptr = unsafe { self.slabs[slab].base.add(offset as usize) };
        for word in 0..(USERD_SLOT_SIZE / 4) {
            // SAFETY: `ptr` points to a 4 KiB-aligned mapped USERD slot inside a live slab.
            unsafe { std::ptr::write_volatile(ptr.cast::<u32>().add(word), 0) };
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        UserdSlot { slab, slot, memory: self.slabs[slab].memory, offset, ptr }
    }

    pub(crate) fn give_back(&mut self, slot: UserdSlot) {
        self.free.push((slot.slab, slot.slot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::copy::{CopyChannel, Rows};
    use crate::channel::{
        AREA_SIZE, CHANNEL_PARAM_CONTROL_MEMORY, CHANNEL_PARAM_CONTROL_OFFSET, CONTROL_BLOCK, Channel,
        ChannelPlace, ControlBlock, Engine, GP_PUT, MOVE_PARAM_CONTROL_MEMORY, MOVE_PARAM_CONTROL_OFFSET,
    };
    use crate::profile::{ADA, AMPERE, Generation, HOST_615, TURING};
    use crate::rm::classes::MEMORY_LOCAL_USER;
    use crate::rm::device::{AddressSpace, Device, Mapping};
    use crate::rm::fake::{Call, FakeRm};
    use guesthouse_backend::MemoryKind;

    const AREA_ADDRESS: u64 = 0x800_0000;

    fn device() -> (Device<FakeRm>, AddressSpace) {
        let mut device = Device::open(FakeRm::new(), &HOST_615).unwrap();
        let space = device.create_address_space(&[(0x400_0000, 0x1_0000_0000)]).unwrap();
        (device, space)
    }

    fn place(ring_address: u64) -> ChannelPlace {
        place_at(AREA_ADDRESS, ring_address)
    }

    fn place_at(area_address: u64, ring_address: u64) -> ChannelPlace {
        ChannelPlace { ring_address, ring_entries: 1024, area_address, area_size: AREA_SIZE }
    }

    fn channel_params_for(device: &Device<FakeRm>, channel_class: u32) -> &[u8] {
        device
            .rm
            .allocated()
            .filter(|(class, _)| *class == channel_class)
            .last()
            .map(|(_, params)| params)
            .unwrap()
    }

    fn word_in(params: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(params[at..at + 4].try_into().unwrap())
    }

    fn long_in(params: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(params[at..at + 8].try_into().unwrap())
    }

    fn vram_slot_ptr(channel: &Channel) -> *mut u8 {
        match &channel.control {
            ControlBlock::InVideo(slot) => slot.ptr,
            ControlBlock::InArea => panic!("expected video-memory USERD"),
        }
    }

    #[test]
    fn unified_channels_use_their_area_even_when_the_generation_normally_needs_a_slab() {
        use crate::channel::Seat;
        use crate::profile::MemoryArchitecture;
        for in_context in [false, true] {
            let (mut device, space) = device();
            device.set_memory_architecture(MemoryArchitecture::unified(8 << 30, None).unwrap());
            device.rm.refuse_class = Some(MEMORY_LOCAL_USER);
            let channel = if in_context {
                Channel::new_in_context(
                    &mut device,
                    &ADA,
                    &HOST_615,
                    &space,
                    place(0x900_0000),
                    1,
                    Seat::Drawing,
                )
            } else {
                Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics)
            }
            .unwrap();
            assert!(matches!(channel.control, ControlBlock::InArea));
            let params = channel_params_for(&device, ADA.channel_class);
            assert_eq!(word_in(params, CHANNEL_PARAM_CONTROL_MEMORY), channel.memory);
            assert_eq!(long_in(params, CHANNEL_PARAM_CONTROL_OFFSET), CONTROL_BLOCK as u64);
            assert!(!device.rm.calls.iter().any(|call| matches!(call, Call::MapMemory { .. })));
            channel.advance(&mut device, 7);
            assert_eq!(channel.area().load(CONTROL_BLOCK + GP_PUT), 7);
        }
    }

    #[test]
    fn ada_ampere_and_turing_keep_userd_in_video_memory() {
        for generation in [&ADA, &AMPERE, &TURING] {
            let (mut device, space) = device();
            let mut ch =
                Channel::new(&mut device, generation, &HOST_615, &space, place(0x900_0000), Engine::Graphics)
                    .unwrap();
            let slab = device
                .rm
                .calls
                .iter()
                .find_map(|call| match call {
                    Call::MapMemory { memory, size } if *size == USERD_SLAB_SIZE => Some(*memory),
                    _ => None,
                })
                .expect("USERD slab mapped");
            assert!(device.rm.allocated().any(|(class, _)| class == MEMORY_LOCAL_USER));
            let params = channel_params_for(&device, generation.channel_class);
            assert_eq!(word_in(params, CHANNEL_PARAM_CONTROL_MEMORY), slab);
            assert_ne!(slab, ch.memory);
            assert_eq!(long_in(params, CHANNEL_PARAM_CONTROL_OFFSET), 0);

            ch.advance(&mut device, 7);
            let slot_put = unsafe { std::ptr::read_volatile(vram_slot_ptr(&ch).add(GP_PUT).cast::<u32>()) };
            assert_eq!(slot_put, 7);
            assert_eq!(ch.area().load(CONTROL_BLOCK + GP_PUT), 0);

            ch.register_move(&mut device, 0xC1D0_0042, 0xA00_0000, 0x1_0000).unwrap();
            let Some(Call::Control { params: move_params, .. }) = device.rm.calls.last() else {
                panic!("expected move control");
            };
            assert_eq!(word_in(move_params, MOVE_PARAM_CONTROL_MEMORY), slab);
            assert_eq!(long_in(move_params, MOVE_PARAM_CONTROL_OFFSET), USERD_SLOT_SIZE as u64);
            assert_eq!(ch.control_offset(), 0);
            ch.advance(&mut device, 817);
            let read = |channel: &Channel| {
                // SAFETY: The in-use channel has a mapped slot in the fake RM.
                unsafe { std::ptr::read_volatile(vram_slot_ptr(channel).add(GP_PUT).cast::<u32>()) }
            };
            assert_eq!(read(&ch), 817);
            ch.follow_ring(&mut device, 0x1_0000);
            assert_eq!(read(&ch), 1);
            ch.register_move(&mut device, 0xC1D0_0043, 0xB00_0000, 0x8_0000).unwrap();
            ch.close(&mut device, &space).unwrap();
            let mut offsets = [device.take_userd().unwrap().offset, device.take_userd().unwrap().offset];
            offsets.sort();
            assert_eq!(offsets, [0, USERD_SLOT_SIZE as u64]);
        }
    }

    #[test]
    fn refusing_a_move_keeps_the_old_put_and_returns_the_spare_slot() {
        let (mut device, space) = device();
        let mut channel =
            Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics).unwrap();
        channel.advance(&mut device, 238);
        device.rm.refuse_control = Some(crate::rm::classes::CONTROL_DEFERRED_API);
        assert!(channel.register_move(&mut device, 123, 0xA00_0000, 0x1_0000).is_err());
        assert_eq!(channel.control_offset(), 0);
        assert!(channel.next_control.is_none());
        // SAFETY: A refused move leaves the original mapped slot with the channel.
        assert_eq!(
            unsafe { std::ptr::read_volatile(vram_slot_ptr(&channel).add(GP_PUT).cast::<u32>()) },
            238
        );
        device.rm.refuse_control = None;
        channel.register_move(&mut device, 124, 0xA00_0000, 0x1_0000).unwrap();
        assert!(channel.register_move(&mut device, 125, 0xB00_0000, 0x8_0000).is_err());
        channel.follow_ring(&mut device, 0x1_0000);
        assert_eq!(channel.control_offset(), USERD_SLOT_SIZE as u64);
    }

    #[test]
    fn video_memory_userd_slots_are_reused_and_zeroed_after_close() {
        let (mut device, space) = device();
        let first =
            Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics).unwrap();
        let second = Channel::new(
            &mut device,
            &ADA,
            &HOST_615,
            &space,
            place_at(AREA_ADDRESS + AREA_SIZE as u64, 0x900_0000),
            Engine::Graphics,
        )
        .unwrap();
        assert_eq!(first.control_offset(), 0);
        assert_eq!(second.control_offset(), USERD_SLOT_SIZE as u64);

        first.advance(&mut device, 42);
        assert_eq!(unsafe { std::ptr::read_volatile(vram_slot_ptr(&first).add(GP_PUT).cast::<u32>()) }, 42);
        first.close(&mut device, &space).unwrap();

        let third =
            Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics).unwrap();
        assert_eq!(third.control_offset(), 0);
        let third_put = unsafe { std::ptr::read_volatile(vram_slot_ptr(&third).add(GP_PUT).cast::<u32>()) };
        assert_eq!(third_put, 0, "reused USERD slot must be zeroed");

        let slab_maps = device
            .rm
            .calls
            .iter()
            .filter(|call| matches!(call, Call::MapMemory { size, .. } if *size == USERD_SLAB_SIZE))
            .count();
        assert_eq!(slab_maps, 1);
    }

    #[test]
    fn failed_ada_channel_returns_its_userd_slot() {
        let (mut device, space) = device();
        device.rm.refuse_class = Some(ADA.channel_class);
        let err = Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics);
        assert!(err.is_err());

        device.rm.refuse_class = None;
        let ok =
            Channel::new(&mut device, &ADA, &HOST_615, &space, place(0x900_0000), Engine::Graphics).unwrap();
        assert_eq!(ok.control_offset(), 0);
        let slab_maps = device
            .rm
            .calls
            .iter()
            .filter(|call| matches!(call, Call::MapMemory { size, .. } if *size == USERD_SLAB_SIZE))
            .count();
        assert_eq!(slab_maps, 1);
    }

    #[test]
    fn ada_copy_channel_runs_through_fake_engine_with_vram_userd() {
        let (mut device, space) = device();
        let src = device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap().0;
        let dst = device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap().0;
        device
            .map(&space, &Mapping { memory: src, length: 0x1000, address: 0x500_0000, ..Mapping::default() })
            .unwrap();
        device
            .map(&space, &Mapping { memory: dst, length: 0x1000, address: 0x600_0000, ..Mapping::default() })
            .unwrap();
        device.rm.engine.running = true;

        let generation: &Generation = &ADA;
        let ch = Channel::new(&mut device, generation, &HOST_615, &space, place(AREA_ADDRESS), Engine::Copy)
            .unwrap();
        let mut copier = CopyChannel::new(ch);
        let rows = Rows {
            source: 0x500_0000,
            target: 0x600_0000,
            source_pitch: 64,
            target_pitch: 64,
            width: 64,
            count: 4,
            turned: false,
        };
        let words = copier.rows(&rows);
        copier.start(&mut device, words);

        assert_eq!(device.rm.engine.copies.len(), 1);
        assert_eq!(device.rm.engine.copies[0].source, 0x500_0000);
        assert_eq!(device.rm.engine.copies[0].target, 0x600_0000);
    }
}
