//! The objects this backend keeps in the RM: one client, one device, and what hangs from them.

use super::abi::{AddressSpaceParams, DeviceParams, MemoryParams};
use super::classes::{
    CONTROL_GET_GPU_ID, CONTROL_GET_TIME, DEVICE, MEMORY_LOCAL_USER, MEMORY_SYSTEM, MEMORY_VIRTUAL,
    SUBDEVICE, VIRTUAL_ADDRESS_SPACE,
};
use super::instance::device_instance_at;
use super::listing::CardPlace;
use super::{DmaMap, Handle, Rm, RmError};
use crate::channel::userd::{USERD_SLAB_SIZE, UserdPool, UserdSlot};
use crate::guest_clock::GuestClock;
use crate::profile::{Generation, GuestControl, HostBranch, MemoryArchitecture};
use guesthouse_backend::{MemoryKind, PciAddress};
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::mem::offset_of;
use std::os::fd::OwnedFd;

const DEVICE_HANDLE: Handle = 0xC000_0001;
const SUBDEVICE_HANDLE: Handle = 0xC000_0002;
const FIRST_OBJECT: Handle = 0xC000_1000;
/// No handle is made past this one, so the counter never reaches the end of its type.
const LAST_OBJECT: Handle = 0xFFFF_0000;

/// Which of the host's GPUs the device is: the RM's device instance, which isn't the device file's
/// number. See [`super::instance`].
const DEVICE_PARAM_INSTANCE: usize = offset_of!(DeviceParams, instance);
/// Each channel gets its own address space from this client, which needs this mode on the device.
const VA_MODE_MULTIPLE: u32 = 2;
const DEVICE_PARAM_VA_MODE: usize = offset_of!(DeviceParams, va_mode);

/// A tag the RM keeps with memory. Any value but zero does.
const MEMORY_OWNER: u32 = 0x6770_7576;
const MEMORY_PARAM_OWNER: usize = offset_of!(MemoryParams, owner);
const MEMORY_PARAM_TYPE: usize = offset_of!(MemoryParams, kind);
const MEMORY_PARAM_FLAGS: usize = offset_of!(MemoryParams, flags);
const MEMORY_PARAM_ATTRIBUTES: usize = offset_of!(MemoryParams, attributes);
const MEMORY_PARAM_SIZE: usize = offset_of!(MemoryParams, size);
const MEMORY_PARAM_OFFSET: usize = offset_of!(MemoryParams, offset);
const MEMORY_PARAM_ADDRESS_SPACE: usize = offset_of!(MemoryParams, address_space);
const MEMORY_FLAG_HANDLE_PROVIDED: u32 = 0x4000;
/// `NVOS32_ATTR_LOCATION_PCI`: the memory is the PC's own and not the card's.
const MEMORY_ATTR_LOCATION_PCI: u32 = 1 << 25;
/// `NVOS32_ATTR2_PROTECTION_USER_READ_ONLY`, in the second attribute word.
const MEMORY_ATTR2_USER_READ_ONLY: u32 = 1 << 22;
/// `NVOS32_ATTR_COHERENCY_CACHED`: memory the CPU reads through its caches. Without it every read
/// goes to the memory itself. Seen: 2,000 event records read in 0.9 ms, and in 0.02 ms with it.
const MEMORY_ATTR_CACHED: u32 = 1 << 29;
/// Memory for a depth surface, which the RM gives the depth kind its attributes' packing calls for.
const MEMORY_TYPE_DEPTH: u32 = 1;
/// Virtual, at a fixed address, with the handle provided, and lazily. Without lazily the page tables
/// for the whole range are made up front, which takes seconds, and every process needs its own.
const VIRTUAL_RANGE_FLAGS: u32 = 0x0008_0000 | 0x0000_0010 | 0x0000_4000 | 0x0000_0400;
const ADDRESS_SPACE_PARAM_SIZE: usize = offset_of!(AddressSpaceParams, size);
const ADDRESS_SPACE_SIZE: u64 = 1 << 40;
/// The GPU requires whole small pages. LinuxRm also checks the host's export granularity.
const EXPORT_GRAIN: u64 = crate::host_pages::GPU_PAGE;

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// A GPU address space, and the ranges reserved in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressSpace {
    pub handle: Handle,
    /// (start, end, the range's object).
    pub ranges: Vec<(u64, u64, Handle)>,
}

impl AddressSpace {
    pub fn range_at(&self, address: u64) -> Result<Handle, RmError> {
        let found = self.ranges.iter().find(|(start, end, _)| (*start..*end).contains(&address));
        found.map(|range| range.2).ok_or_else(|| RmError::System(format!("no range holds {address:#x}")))
    }
}

/// A mapping to make, at a fixed address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mapping {
    pub memory: Handle,
    pub offset: u64,
    pub length: u64,
    pub address: u64,
    pub small_pages: bool,
    pub gpu_cached: bool,
    /// The page kind for this mapping alone, if it needs one the memory doesn't have.
    pub page_kind: Option<u32>,
}

/// The client, and the handles it hands out.
/// Whether the timer on the doorbell's page may answer for the card's clock.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageClock {
    /// Not compared yet: the page isn't mapped, or the clock hasn't been asked for since it was.
    Untried,
    Agrees,
    Differs,
}

/// How far the page's timer and the RM's answer may be apart and still be one clock. The two are
/// read microseconds apart; a clock that isn't the card's is off by far more than this.
const PAGE_CLOCK_SLACK_NANOS: u64 = 1_000_000;

/// A sensor reading includes this device's allocations at the time it was taken.
/// Between readings only the net growth since that point needs to be charged.
/// A free can undo that charge, but never raise the estimate above the sensor.
#[derive(Default)]
struct CardUsage {
    local: HashMap<Handle, u64>,
    held: u64,
    // The shared snapshot's timestamp advances for fast sensors too. A repeated
    // free count is not evidence that the slower memory counters have caught up.
    reading: Cell<Option<(u64, u64)>>,
}

impl CardUsage {
    fn free_now(&self, free: u64) -> u64 {
        match self.reading.get() {
            Some((sample, held)) if sample == free => free.saturating_sub(self.held.saturating_sub(held)),
            _ => {
                self.reading.set(Some((free, self.held)));
                free
            }
        }
    }
}

pub struct Device<R> {
    pub rm: R,
    /// How long a graphics channel group may hold the GPU. 0 leaves the RM's own choice.
    pub graphics_timeslice_micros: u64,
    /// The same for the ring channels of a guest context that has several queues, unless
    /// `graphics_timeslice_micros` is set. 0 leaves the RM's own choice.
    pub shared_context_timeslice_micros: u64,
    /// The channel groups that guest contexts' queues share.
    pub context_groups: crate::channel::ContextGroups,
    pub client: Handle,
    pub device: Handle,
    pub subdevice: Handle,
    /// The RM's device instance of this GPU.
    pub instance: u32,
    /// One doorbell page serves every channel.
    pub doorbell_mapped: bool,
    /// Whether the timer on that page has been seen to be the card's clock.
    page_clock: PageClock,
    pub(crate) guest_clock: GuestClock,
    next_handle: Handle,
    /// Handles the RM has been told to free, oldest first, which are made again before any new one.
    freed_handles: VecDeque<Handle>,
    userd: UserdPool,
    card_usage: Option<CardUsage>,
    /// None until the adapter record has been built. Standalone RM clients
    /// retain the generation's original discrete-memory behaviour.
    memory_architecture: Option<MemoryArchitecture>,
    /// Upper bound on physical slots for fallback shader pools, if verified.
    pub(crate) shader_slots: Option<u32>,
    sizes: &'static HostBranch,
}

impl<R: Rm> Device<R> {
    /// Makes the client, device and subdevice that everything else hangs from, on the RM's first
    /// device. That's only sure to be the card whose device file is open on a PC with one card.
    pub fn open(mut rm: R, sizes: &'static HostBranch) -> Result<Self, RmError> {
        let client = rm.new_client()?;
        Self::open_instance(rm, sizes, client, 0)
    }

    /// The same on the GPU at this address, whose device file the RM must have open.
    pub fn open_at(mut rm: R, sizes: &'static HostBranch, address: &PciAddress) -> Result<Self, RmError> {
        let client = rm.new_client()?;
        let instance = device_instance_at(&mut rm, client, address)?;
        Self::open_instance(rm, sizes, client, instance)
    }

    /// By its address where that's known, and otherwise as [`Device::open`] does.
    pub fn open_place(rm: R, sizes: &'static HostBranch, place: &CardPlace) -> Result<Self, RmError> {
        match &place.address {
            Some(address) => Self::open_at(rm, sizes, address),
            None => Self::open(rm, sizes),
        }
    }

    fn open_instance(
        mut rm: R,
        sizes: &'static HostBranch,
        client: Handle,
        instance: u32,
    ) -> Result<Self, RmError> {
        let mut params = vec![0; sizes.device_params];
        put_u32(&mut params, DEVICE_PARAM_INSTANCE, instance);
        put_u32(&mut params, DEVICE_PARAM_VA_MODE, VA_MODE_MULTIPLE);
        let status = rm.alloc(client, DEVICE_HANDLE, DEVICE, &mut params)?;
        RmError::check(|| format!("class {DEVICE:#x}"), status)?;
        let mut params = vec![0; sizes.subdevice_params];
        let status = rm.alloc(DEVICE_HANDLE, SUBDEVICE_HANDLE, SUBDEVICE, &mut params)?;
        RmError::check(|| format!("class {SUBDEVICE:#x}"), status)?;
        Ok(Self {
            graphics_timeslice_micros: 0,
            shared_context_timeslice_micros: 0,
            context_groups: crate::channel::ContextGroups::default(),
            rm,
            client,
            device: DEVICE_HANDLE,
            subdevice: SUBDEVICE_HANDLE,
            instance,
            doorbell_mapped: false,
            page_clock: PageClock::Untried,
            guest_clock: GuestClock::default(),
            next_handle: FIRST_OBJECT,
            freed_handles: VecDeque::new(),
            userd: UserdPool::default(),
            card_usage: None,
            memory_architecture: None,
            shader_slots: None,
            sizes,
        })
    }

    /// A handle no live object has: the next never used, and once those run out, the one freed
    /// longest ago. A handle is made again only that late, so nothing that still names an old
    /// object soon after its free can meet a new one under its number.
    pub fn new_handle(&mut self) -> Result<Handle, RmError> {
        if self.next_handle < LAST_OBJECT {
            let handle = self.next_handle;
            self.next_handle += 1;
            return Ok(handle);
        }
        self.freed_handles.pop_front().ok_or_else(|| RmError::System("no object handles left".to_owned()))
    }

    /// The RM freed this object, so its handle may name another.
    fn handle_freed(&mut self, handle: Handle) {
        self.freed_handles.push_back(handle);
    }

    /// Makes an object, and treats any status but success as failure.
    pub fn alloc(&mut self, parent: Handle, class: u32, params: &mut [u8]) -> Result<Handle, RmError> {
        let handle = self.new_handle()?;
        let status = self.rm.alloc(parent, handle, class, params)?;
        RmError::check(|| format!("class {class:#x}"), status)?;
        Ok(handle)
    }

    /// Runs a control, and treats any status but success as failure.
    pub fn control(&mut self, object: Handle, command: u32, params: &mut [u8]) -> Result<(), RmError> {
        let status = self.control_status(object, command, params)?;
        RmError::check(|| format!("control {command:#x}"), status)
    }

    /// Runs a control and gives its status. Parameters of the size the guest's driver sends go to the
    /// RM in this branch's own layout where that grew, as the RM refuses any other size.
    pub fn control_status(
        &mut self,
        object: Handle,
        command: u32,
        params: &mut [u8],
    ) -> Result<u32, RmError> {
        let listed = self.guest_control(command).filter(|control| control.params_size == params.len());
        let Some(layout) = listed.and_then(|control| control.host) else {
            return self.rm.control(object, command, params);
        };
        let mut host = layout.to_host(params);
        let status = self.rm.control(object, command, &mut host)?;
        layout.to_guest(&host, params);
        Ok(status)
    }

    /// A control a guest may run, if it's on this branch's list.
    pub fn guest_control(&self, command: u32) -> Option<GuestControl> {
        self.sizes.guest_controls.iter().find(|control| control.command == command).copied()
    }

    /// The size of a control's parameters, if a guest may run it.
    pub fn guest_control_size(&self, command: u32) -> Option<usize> {
        self.guest_control(command).map(|control| control.params_size)
    }

    /// The object a control belongs on, from the class in the top half of its number.
    pub fn control_target(&self, command: u32) -> Handle {
        match command >> 16 {
            0 => self.client,
            0x80 => self.device,
            _ => self.subdevice,
        }
    }

    pub(crate) fn set_memory_architecture(&mut self, memory: MemoryArchitecture) {
        self.memory_architecture = Some(memory);
        if memory.unified_share().is_some() {
            self.track_card_usage();
        }
    }

    pub(crate) fn unified_share(&self) -> Option<u64> {
        self.memory_architecture?.unified_share()
    }

    /// The firmware may expose no memory counters at all on a SoC.
    pub(crate) fn unified_free(&self) -> Option<u64> {
        Some(self.unified_share()?.saturating_sub(self.card_usage.as_ref()?.held))
    }

    pub(crate) fn needs_userd_slab(&self, generation: &Generation) -> bool {
        generation.userd_in_video_memory && self.unified_share().is_none()
    }

    /// Include local allocations made by channels and the frame ring as well
    /// as guest resources. On a SoC spill allocations use this same pool.
    pub(crate) fn track_card_usage(&mut self) {
        self.card_usage.get_or_insert_with(CardUsage::default);
    }

    pub(crate) fn estimated_free(&self, free: u64) -> u64 {
        self.card_usage.as_ref().map_or(free, |usage| usage.free_now(free))
    }

    /// Makes video memory. A kind that isn't plain holds the attributes of a depth surface.
    pub fn alloc_video_memory(&mut self, size: u64, kind: MemoryKind) -> Result<(Handle, u64), RmError> {
        self.allocate_physical(size, kind, false)
    }

    /// Makes system memory the GPU reaches when a discrete card has no room.
    pub fn alloc_spill_memory(&mut self, size: u64, kind: MemoryKind) -> Result<(Handle, u64), RmError> {
        self.allocate_physical(size, kind, true)
    }

    fn allocate_physical(
        &mut self,
        size: u64,
        kind: MemoryKind,
        spill: bool,
    ) -> Result<(Handle, u64), RmError> {
        let free = self.unified_free();
        let no_room = || RmError::System("the guest's unified memory share is full".into());
        if free.is_some_and(|left| size > left) {
            return Err(no_room());
        }
        let system = spill || free.is_some();
        let mut params = vec![0; self.sizes.memory_params];
        put_u32(&mut params, MEMORY_PARAM_OWNER, MEMORY_OWNER);
        put_u32(&mut params, MEMORY_PARAM_FLAGS, MEMORY_FLAG_HANDLE_PROVIDED);
        put_u64(&mut params, MEMORY_PARAM_SIZE, size);
        let mut attributes = if system { MEMORY_ATTR_LOCATION_PCI } else { 0 };
        if kind != MemoryKind::PLAIN {
            put_u32(&mut params, MEMORY_PARAM_TYPE, MEMORY_TYPE_DEPTH);
            attributes |= kind.0;
        }
        put_u32(&mut params, MEMORY_PARAM_ATTRIBUTES, attributes);
        let class = if system { MEMORY_SYSTEM } else { MEMORY_LOCAL_USER };
        let handle = self.alloc(self.device, class, &mut params)?;
        let given = params[MEMORY_PARAM_SIZE..MEMORY_PARAM_SIZE + 8].try_into().expect("eight bytes");
        let given = u64::from_le_bytes(given);
        // RM may round up. A spill on a unified system is still paid for by
        // the same share, so it cannot be used to bypass a refused allocation.
        if free.is_some_and(|left| given > left) {
            self.free(handle)?;
            return Err(no_room());
        }
        if (!spill || free.is_some())
            && let Some(usage) = &mut self.card_usage
        {
            usage.local.insert(handle, given);
            usage.held = usage.held.saturating_add(given);
        }
        Ok((handle, given))
    }

    /// The same, which its user may only read. The RM writes its event records into memory of
    /// this kind and no other when the client isn't the kernel.
    pub fn alloc_sysmem_read_only(&mut self, size: u64) -> Result<Handle, RmError> {
        let mut params = vec![0; self.sizes.memory_params];
        put_u32(&mut params, MEMORY_PARAM_OWNER, MEMORY_OWNER);
        put_u32(&mut params, MEMORY_PARAM_FLAGS, MEMORY_FLAG_HANDLE_PROVIDED);
        put_u32(&mut params, MEMORY_PARAM_ATTRIBUTES, MEMORY_ATTR_LOCATION_PCI | MEMORY_ATTR_CACHED);
        put_u32(&mut params, MEMORY_PARAM_ATTRIBUTES + 4, MEMORY_ATTR2_USER_READ_ONLY);
        put_u64(&mut params, MEMORY_PARAM_SIZE, size);
        self.alloc(self.device, MEMORY_SYSTEM, &mut params)
    }

    pub fn alloc_host_pages(&mut self, address: u64, size: u64) -> Result<Handle, RmError> {
        let handle = self.new_handle()?;
        self.rm.alloc_host_pages(self.device, handle, address, size)?;
        Ok(handle)
    }

    /// Makes a GPU address space covering these ranges. A single range is limited, so there are two.
    pub fn create_address_space(&mut self, ranges: &[(u64, u64)]) -> Result<AddressSpace, RmError> {
        let handle = self.new_handle()?;
        let range = self.new_handle()?;
        let mut params = vec![0; self.sizes.address_space_params];
        put_u64(&mut params, ADDRESS_SPACE_PARAM_SIZE, ADDRESS_SPACE_SIZE);
        let status = self.rm.alloc(self.device, handle, VIRTUAL_ADDRESS_SPACE, &mut params)?;
        RmError::check(|| "GPU address space".to_owned(), status)?;
        let mut space = AddressSpace { handle, ranges: Vec::with_capacity(ranges.len()) };
        for (index, &(start, end)) in ranges.iter().enumerate() {
            let object = if index == 0 { range } else { self.new_handle()? };
            self.alloc_range(object, handle, start, end - start)?;
            space.ranges.push((start, end, object));
        }
        Ok(space)
    }

    fn alloc_range(&mut self, range: Handle, space: Handle, base: u64, size: u64) -> Result<(), RmError> {
        let mut params = vec![0; self.sizes.memory_params];
        put_u32(&mut params, MEMORY_PARAM_OWNER, MEMORY_OWNER);
        put_u32(&mut params, MEMORY_PARAM_FLAGS, VIRTUAL_RANGE_FLAGS);
        put_u64(&mut params, MEMORY_PARAM_SIZE, size);
        put_u64(&mut params, MEMORY_PARAM_OFFSET, base);
        put_u32(&mut params, MEMORY_PARAM_ADDRESS_SPACE, space);
        let status = self.rm.alloc(self.device, range, MEMORY_VIRTUAL, &mut params)?;
        RmError::check(|| format!("virtual range at {base:#x}"), status)
    }

    pub fn destroy_address_space(&mut self, space: &AddressSpace) -> Result<(), RmError> {
        for &(_, _, range) in &space.ranges {
            self.rm.free(self.device, range)?;
            self.handle_freed(range);
        }
        self.rm.free(self.device, space.handle)?;
        self.handle_freed(space.handle);
        Ok(())
    }

    pub fn map(&mut self, space: &AddressSpace, map: &Mapping) -> Result<(), RmError> {
        let range = space.range_at(map.address)?;
        self.rm.map_dma(&DmaMap {
            device: self.device,
            range,
            memory: map.memory,
            offset: map.offset,
            length: map.length,
            address: map.address,
            small_pages: map.small_pages,
            gpu_cached: map.gpu_cached,
            page_kind: map.page_kind,
        })
    }

    pub fn unmap(
        &mut self,
        space: &AddressSpace,
        memory: Handle,
        address: u64,
        length: u64,
    ) -> Result<(), RmError> {
        let range = space.range_at(address)?;
        self.rm.unmap_dma(self.device, range, memory, address, length)
    }

    pub fn free(&mut self, handle: Handle) -> Result<(), RmError> {
        self.rm.free(self.device, handle)?;
        // A guest can destroy a resource while a queue still references it.
        // Credit the bytes only after the RM has actually released the handle.
        if let Some(usage) = &mut self.card_usage
            && let Some(size) = usage.local.remove(&handle)
        {
            usage.held = usage.held.saturating_sub(size);
        }
        self.handle_freed(handle);
        Ok(())
    }

    /// Hands out video memory as a dmabuf, for a consumer on this card to read where it lies.
    pub fn export_dmabuf(&mut self, memory: Handle, size: u64) -> Result<OwnedFd, RmError> {
        if size == 0 || !size.is_multiple_of(EXPORT_GRAIN) {
            return Err(RmError::System(format!("{size:#x} bytes is not whole pages")));
        }
        self.rm.export_dmabuf(self.device, memory, size)
    }

    /// The GPU's clock in nanoseconds, which is what its timestamps count. Read from the doorbell's
    /// page once that is mapped and its timer has been seen to agree with the RM's, and asked of
    /// the RM otherwise.
    ///
    /// Asking the RM waits for the host driver's lock, and a guest asks for this clock many times a
    /// frame. Measured: a program on the host read the card's sensors ten times a second and held
    /// the lock for 13 ms each time, where Marathon asks 93 times a frame, so one frame in eight
    /// took 14 ms longer.
    ///
    /// The driver makes that page the same way for every chip from Turing on
    /// (`kfifoConstructUsermodeMemdescs_TU102`, with `clc361.h`'s layout), so its timer is there on
    /// every card this backend runs. Each card still shows it once before it is trusted.
    pub fn gpu_time(&mut self) -> Result<u64, RmError> {
        if self.page_clock == PageClock::Untried {
            return self.try_page_clock();
        }
        match self.rm.read_gpu_timer() {
            Some(time) if self.page_clock == PageClock::Agrees => Ok(time),
            _ => self.gpu_time_from_rm(),
        }
    }

    /// Asks the RM, with a reading of the page's timer on each side once the page is mapped. The
    /// RM's answer has to fall between the two for the page to be used from here on.
    fn try_page_clock(&mut self) -> Result<u64, RmError> {
        let before = self.rm.read_gpu_timer();
        let asked = self.gpu_time_from_rm()?;
        let (Some(before), Some(after)) = (before, self.rm.read_gpu_timer()) else {
            return Ok(asked);
        };
        let agrees = before <= asked.saturating_add(PAGE_CLOCK_SLACK_NANOS)
            && asked <= after.saturating_add(PAGE_CLOCK_SLACK_NANOS);
        if agrees {
            self.page_clock = PageClock::Agrees;
            log::info!("the card's clock is read from the doorbell's page from here on");
        } else {
            self.page_clock = PageClock::Differs;
            log::warn!(
                "the timer on the doorbell's page ({before} to {after}) isn't the card's clock ({asked}), so each clock answer asks the host driver"
            );
        }
        Ok(asked)
    }

    /// The same clock, asked of the RM.
    pub fn gpu_time_from_rm(&mut self) -> Result<u64, RmError> {
        let mut params = [0; 8];
        self.control(self.subdevice, CONTROL_GET_TIME, &mut params)?;
        Ok(u64::from_le_bytes(params))
    }

    /// The RM's number for this card.
    pub fn gpu_id(&mut self) -> Result<u32, RmError> {
        let mut params = [0; 4];
        self.control(self.subdevice, CONTROL_GET_GPU_ID, &mut params)?;
        Ok(u32::from_le_bytes(params))
    }

    pub(crate) fn take_userd(&mut self) -> Result<UserdSlot, RmError> {
        if self.userd.free_is_empty() {
            let first = self.userd.is_empty();
            let (memory, _given) = self.alloc_video_memory(USERD_SLAB_SIZE as u64, MemoryKind::PLAIN)?;
            let base = match self.rm.map_memory(self.subdevice, memory, USERD_SLAB_SIZE) {
                Ok(ptr) => ptr,
                Err(error) => {
                    let _ = self.free(memory);
                    return Err(error);
                }
            };
            if first {
                log::info!("channel control blocks: {USERD_SLAB_SIZE:#x} bytes in video memory");
            } else {
                log::debug!("channel control blocks: another {USERD_SLAB_SIZE:#x} bytes in video memory");
            }
            self.userd.add_slab(memory, base);
        }
        Ok(self.userd.take())
    }

    pub(crate) fn return_userd(&mut self, slot: UserdSlot) {
        self.userd.give_back(slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::HOST_615;
    use crate::rm::fake::{Call, FakeGpu, FakeRm};

    fn device() -> Device<FakeRm> {
        Device::open(FakeRm::new(), &HOST_615).unwrap()
    }

    fn clock_asks(device: &Device<FakeRm>) -> usize {
        let asked = |call: &&Call| matches!(call, Call::Control { command: CONTROL_GET_TIME, .. });
        device.rm.calls.iter().filter(asked).count()
    }

    #[test]
    fn the_clock_is_read_from_the_doorbells_page_once_it_agrees_with_the_rm() {
        let mut device = device();
        crate::rm::fake_card::install(&mut device.rm);
        assert_eq!(device.gpu_time().unwrap(), 123_456_789);
        assert_eq!(clock_asks(&device), 1, "no page yet, so the RM is asked");

        // The page comes with the first channel. Its timer is the RM's clock, a little earlier.
        device.rm.gpu_timer = Some(123_456_000);
        assert_eq!(device.gpu_time().unwrap(), 123_456_789);
        assert_eq!(clock_asks(&device), 2, "the RM is asked once more, to compare");

        device.rm.gpu_timer = Some(123_999_000);
        assert_eq!(device.gpu_time().unwrap(), 123_999_000);
        assert_eq!(device.gpu_time().unwrap(), 123_999_000);
        assert_eq!(clock_asks(&device), 2, "the RM and its lock are left alone");
    }

    #[test]
    fn a_page_timer_that_is_not_the_cards_clock_is_never_used() {
        let mut device = device();
        crate::rm::fake_card::install(&mut device.rm);
        device.rm.gpu_timer = Some(5_000);
        for asks in 1..=3 {
            assert_eq!(device.gpu_time().unwrap(), 123_456_789);
            assert_eq!(clock_asks(&device), asks);
        }
    }

    #[test]
    fn handles_run_out_with_an_error_and_not_a_panic() {
        let mut device = device();
        device.next_handle = LAST_OBJECT - 1;
        assert_eq!(device.new_handle().unwrap(), LAST_OBJECT - 1);
        assert!(device.new_handle().is_err());
        assert!(device.new_handle().is_err());
    }

    #[test]
    fn a_freed_handle_is_made_again_oldest_first_once_new_ones_run_out() {
        let mut device = device();
        let first = device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap().0;
        let second = device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap().0;
        device.free(second).unwrap();
        device.free(first).unwrap();
        assert!(device.new_handle().unwrap() > second.max(first), "a new one while there are any");
        device.next_handle = LAST_OBJECT;
        assert_eq!(device.new_handle().unwrap(), second);
        assert_eq!(device.new_handle().unwrap(), first);
        assert!(device.new_handle().is_err());
    }

    #[test]
    fn churn_past_the_ceiling_keeps_working_when_handles_are_freed() {
        let mut device = device();
        device.next_handle = LAST_OBJECT - 2;
        for _ in 0..10 {
            let memory = device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap().0;
            device.free(memory).unwrap();
        }
    }

    #[test]
    fn opening_makes_the_device_and_subdevice_in_order() {
        let device = device();
        let classes: Vec<u32> = device.rm.allocated().map(|(class, _)| class).collect();
        assert_eq!(classes, [DEVICE, SUBDEVICE]);
    }

    #[test]
    fn the_device_asks_for_several_address_spaces() {
        let device = device();
        let (_, params) = device.rm.allocated().next().unwrap();
        assert_eq!(params[DEVICE_PARAM_VA_MODE], VA_MODE_MULTIPLE as u8);
        assert_eq!(params.len(), HOST_615.device_params);
    }

    fn instance_in(params: &[u8]) -> u32 {
        u32::from_le_bytes(params[DEVICE_PARAM_INSTANCE..DEVICE_PARAM_INSTANCE + 4].try_into().unwrap())
    }

    /// Two cards whose device files are in the other order from the RM's instances: the 4080's file is
    /// 0 and its instance 1, the 1660 SUPER's file 1 and its instance 0.
    fn two_cards() -> Vec<FakeGpu> {
        let at = |text: &str| PciAddress::parse(text).unwrap();
        vec![
            FakeGpu { id: 0x100, address: at("0000:01:00.0"), minor: 0, device_instance: 1, attached: true },
            FakeGpu { id: 0x200, address: at("0000:02:00.0"), minor: 1, device_instance: 0, attached: false },
        ]
    }

    #[test]
    fn a_one_card_pc_opens_instance_0_either_way() {
        let device = device();
        assert_eq!(instance_in(device.rm.allocated().next().unwrap().1), 0);
        let address = PciAddress::parse("0000:01:00.0").unwrap();
        let device = Device::open_at(FakeRm::new(), &HOST_615, &address).unwrap();
        assert_eq!(device.instance, 0);
        assert_eq!(instance_in(device.rm.allocated().next().unwrap().1), 0);
    }

    #[test]
    fn a_card_is_opened_by_the_instance_the_rm_gave_its_address() {
        for (minor, address, instance) in [(1, "0000:02:00.0", 0), (0, "0000:01:00.0", 1)] {
            let mut rm = FakeRm::with_gpus(two_cards());
            rm.open_device_file(minor);
            let place = CardPlace { minor, address: PciAddress::parse(address) };
            let device = Device::open_place(rm, &HOST_615, &place).unwrap();
            assert_eq!(device.instance, instance, "{address}");
            assert_eq!(instance_in(device.rm.allocated().next().unwrap().1), instance);
        }
    }

    #[test]
    fn the_device_file_number_as_the_instance_is_what_the_rm_refused() {
        let mut rm = FakeRm::with_gpus(two_cards());
        rm.open_device_file(1);
        let error = Device::open_instance(rm, &HOST_615, 1, 1).err().unwrap();
        assert!(error.to_string().contains("status 0x1b"), "{error}");
    }

    #[test]
    fn an_address_with_no_gpu_is_said_plainly() {
        let mut rm = FakeRm::with_gpus(two_cards());
        rm.open_device_file(1);
        let error =
            Device::open_at(rm, &HOST_615, &PciAddress::parse("0000:03:00.0").unwrap()).err().unwrap();
        assert!(error.to_string().contains("no GPU set up at 0000:03:00.0"), "{error}");
    }

    #[test]
    fn unified_budget_charges_the_rounded_size_and_releases_an_oversized_allocation() {
        let mut device = device();
        device.rm.round_memory_to = 0x10000;
        device.set_memory_architecture(MemoryArchitecture::unified(0x22000, None).unwrap());
        let (first, given) = device.alloc_video_memory(4096, MemoryKind::PLAIN).unwrap();
        assert_eq!(given, 0x10000);
        assert_eq!(device.unified_free(), Some(4096));
        assert!(device.alloc_spill_memory(4096, MemoryKind::PLAIN).is_err());
        assert!(matches!(device.rm.calls.last(), Some(Call::Free { .. })));
        assert_eq!(device.unified_free(), Some(4096));
        device.free(first).unwrap();
        assert_eq!(device.unified_free(), Some(0x11000));
    }

    #[test]
    fn video_memory_reports_what_the_rm_gave() {
        let mut device = device();
        device.rm.round_memory_to = 0x10000;
        assert_eq!(device.alloc_video_memory(0x1234, MemoryKind::PLAIN).unwrap().1, 0x10000);
    }

    fn memory_params(device: &Device<FakeRm>) -> Vec<u8> {
        let (_, params) =
            device.rm.allocated().filter(|(class, _)| *class == MEMORY_LOCAL_USER).last().unwrap();
        params.to_vec()
    }

    fn u32_in(params: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(params[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn plain_memory_asks_for_no_type_or_attributes() {
        let mut device = device();
        device.alloc_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        let params = memory_params(&device);
        assert_eq!(u32_in(&params, MEMORY_PARAM_TYPE), 0);
        assert_eq!(u32_in(&params, MEMORY_PARAM_ATTRIBUTES), 0);
        assert_eq!(u32_in(&params, MEMORY_PARAM_FLAGS), MEMORY_FLAG_HANDLE_PROVIDED);
    }

    #[test]
    fn depth_memory_asks_for_the_depth_type_with_its_attributes() {
        let mut device = device();
        device.alloc_video_memory(0x40000, MemoryKind(0x8_0004)).unwrap();
        let params = memory_params(&device);
        assert_eq!(u32_in(&params, MEMORY_PARAM_TYPE), MEMORY_TYPE_DEPTH);
        assert_eq!(u32_in(&params, MEMORY_PARAM_ATTRIBUTES), 0x8_0004);
        assert_eq!(u32_in(&params, MEMORY_PARAM_ATTRIBUTES + 4), 0, "no second attribute word");
        assert_eq!(u32_in(&params, MEMORY_PARAM_OWNER), MEMORY_OWNER);
    }

    #[test]
    fn a_refusal_names_what_failed() {
        let mut device = device();
        device.rm.refuse_class = Some(MEMORY_LOCAL_USER);
        let error = device.alloc_video_memory(0x1000, MemoryKind(0x3A_0002)).unwrap_err();
        assert!(error.to_string().contains("0x40"), "{error}");
    }

    #[test]
    fn only_whole_pages_can_be_exported() {
        let mut device = device();
        assert!(device.export_dmabuf(7, 0x1800).is_err());
        assert!(device.rm.calls.iter().all(|call| !matches!(call, Call::ExportDmabuf { .. })));
        device.export_dmabuf(7, 0x2000).unwrap();
        assert!(device.rm.calls.contains(&Call::ExportDmabuf { memory: 7, size: 0x2000 }));
    }

    #[test]
    fn every_range_is_reserved_in_its_space() {
        let mut device = device();
        let space = device.create_address_space(&[(0x1000, 0x2000), (0x4000, 0x8000)]).unwrap();
        assert_eq!(space.ranges.len(), 2);
        assert_eq!(space.range_at(0x4000), Ok(space.ranges[1].2));
        assert!(space.range_at(0x3000).is_err());
    }

    #[test]
    fn a_mapping_goes_through_the_range_that_holds_it() {
        let mut device = device();
        let space = device.create_address_space(&[(0x1000, 0x2000), (0x4000, 0x8000)]).unwrap();
        let map =
            Mapping { memory: 7, length: 0x1000, address: 0x4000, small_pages: true, ..Mapping::default() };
        device.map(&space, &map).unwrap();
        let mapped = device.rm.calls.iter().find_map(|call| match call {
            Call::MapDma(map) => Some(*map),
            _ => None,
        });
        assert_eq!(mapped.map(|map| map.range), Some(space.ranges[1].2));
    }

    #[test]
    fn controls_go_to_the_object_their_number_names() {
        let device = device();
        assert_eq!(device.control_target(0x0000_0201), device.client);
        assert_eq!(device.control_target(0x0080_0292), device.device);
        assert_eq!(device.control_target(0x2080_0110), device.subdevice);
    }
}
