//! Real channels on the GPU, in the three forms this backend uses.
//!
//! A live channel runs a guest's own ring where it lies in guest memory. A list channel has its ring
//! here, for queues that hand over a list with each submission. A copy channel is the daemon's own.
//! All three share [`Channel`]: a small host area holding the channel's control block and a
//! prelude, the commands that bind the classes the guest's commands assume.

mod area;
pub mod copy;
mod group;
mod list;
mod seated;
pub(crate) mod userd;

pub use area::Area;
pub use copy::{COPY_AREA_EXTRA, COPY_WINDOW, CopyChannel};
pub use group::{ContextGroups, Left, Seat};
pub use list::{LIST_AREA, ListChannel, ListFull};
pub use seated::compute_seat_lacks;
use userd::UserdSlot;

use crate::local_window::{
    COMPUTE_SUBCHANNEL, GuestPool, SET_LOCAL_MEMORY_ADDRESS, SET_LOCAL_MEMORY_SIZE, SET_LOCAL_MEMORY_UNITS,
    SET_LOCAL_MEMORY_WINDOW,
};
use crate::profile::{Generation, HostBranch};
use crate::pushbuffer::{increasing, ring_entry};
use crate::rm::abi::{ChannelParams, GroupParams, ShareParams};
use crate::rm::classes::{
    CHANNEL_GROUP, CONTEXT_SHARE, CONTROL_DEFERRED_API, CONTROL_GET_CLASS_ENGINE,
    CONTROL_GET_WORK_SUBMIT_TOKEN, CONTROL_SCHEDULE_CHANNEL, CONTROL_SCHEDULE_CHANNEL_GROUP,
    CONTROL_SET_TIMESLICE, CONTROL_UPDATE_CHANNEL_INFO, DEFERRED_API, ENGINE_COPY_0, ENGINE_GRAPHICS,
};
use crate::rm::device::{AddressSpace, Device, Mapping};
use crate::rm::{Handle, Rm, RmError};
use guesthouse_backend::MemoryKind;
use std::mem::offset_of;

/// The host area of a channel on a guest's ring.
pub const AREA_SIZE: usize = 0x20000;
pub(crate) const CONTROL_BLOCK: usize = 0x10000;
const PRELUDE: usize = 0x11000;
const WORD_SIZE: u64 = 4;
pub(crate) const GP_PUT: usize = 0x8C;
const GP_GET: usize = 0x88;

const GROUP_PARAM_ERROR_CONTEXT: usize = offset_of!(GroupParams, error);
const GROUP_PARAM_ADDRESS_SPACE: usize = offset_of!(GroupParams, address_space);
const GROUP_PARAM_ENGINE: usize = offset_of!(GroupParams, engine);
const SHARE_PARAM_ADDRESS_SPACE: usize = offset_of!(ShareParams, address_space);
const SHARE_PARAM_FLAGS: usize = offset_of!(ShareParams, flags);
/// Graphics and video channels go on the synchronous subcontext, and copy channels on the other.
const SHARE_SYNCHRONOUS: u32 = 0;
const SHARE_ASYNCHRONOUS: u32 = 1;
/// An asynchronous subcontext from the lower ones, where the guest's driver asks for that.
const SHARE_ASYNCHRONOUS_PREFER_LOWER: u32 = 3;
const CHANNEL_PARAM_ERROR_CONTEXT: usize = offset_of!(ChannelParams, error);
pub(crate) const CHANNEL_PARAM_BUFFER: usize = offset_of!(ChannelParams, buffer);
pub(crate) const CHANNEL_PARAM_RING: usize = offset_of!(ChannelParams, ring);
pub(crate) const CHANNEL_PARAM_RING_ENTRIES: usize = offset_of!(ChannelParams, entries);
const CHANNEL_PARAM_FLAGS: usize = offset_of!(ChannelParams, flags);
/// Puts a channel on its group's second runqueue. The RM takes the compute class on an
/// asynchronous subcontext of a group that also draws only on a channel made with this.
const CHANNEL_FLAG_SECOND_RUNQUEUE: u32 = 0x10;
const CHANNEL_PARAM_SHARE: usize = offset_of!(ChannelParams, share);
pub(crate) const CHANNEL_PARAM_CONTROL_MEMORY: usize = offset_of!(ChannelParams, userd_memory);
pub(crate) const CHANNEL_PARAM_CONTROL_OFFSET: usize = offset_of!(ChannelParams, userd_offset);
pub(crate) const CHANNEL_PARAM_ENGINE: usize = offset_of!(ChannelParams, engine);
/// The RM's own number for the channel, which it writes back: `cid` in `NV_CHANNEL_ALLOC_PARAMS`.
/// The graphics engine's context switch log names a context by it.
pub(crate) const CHANNEL_PARAM_CONTEXT_ID: usize = offset_of!(ChannelParams, context_id);

/// What a channel binds a software class with is not its class number but a number the RM gives
/// the object, which this control tells.
const CLASS_ENGINE_PARAMS: usize = 0x10;
const CLASS_ENGINE_PARAM_OBJECT: usize = 0x00;
const CLASS_ENGINE_PARAM_ID: usize = 0x04;

/// A deferred control, with a channel move inside it.
const DEFERRED_PARAMS: usize = 0x248;
const DEFERRED_PARAM_HANDLE: usize = 0x00;
const DEFERRED_PARAM_CONTROL: usize = 0x04;
const DEFERRED_PARAM_CLIENT: usize = 0x0C;
const DEFERRED_PARAM_DEVICE: usize = 0x10;
const MOVE_PARAM_CLIENT: usize = 0x18;
const MOVE_PARAM_CHANNEL: usize = 0x1C;
const MOVE_PARAM_CONTROL_MEMORY: usize = 0x20;
const MOVE_PARAM_RING_ENTRIES: usize = 0x24;
const MOVE_PARAM_RING: usize = 0x28;
const MOVE_PARAM_CONTROL_OFFSET: usize = 0x30;

/// The subchannel the host's own methods use, with no object bound, as they are the channel's.
pub(crate) const HOST_SUBCHANNEL: u32 = 6;
/// The four words of a memory operation start here, in the open kernel module's channel headers.
const METHOD_MEM_OP_A: u32 = 0x28;
const MEM_OP_WORDS: u32 = 4;
const MEM_OP_OPERATION_SHIFT: u32 = 27;
const MEM_OP_MEMBAR: u32 = 5;
const MEM_OP_L2_SYSMEM_INVALIDATE: u32 = 0xE;

/// A copy engine is reached through this subchannel, also on its own channel.
pub(crate) const COPY_SUBCHANNEL: u32 = 4;
/// So is a video engine, which is the only one on its channel.
pub(crate) const VIDEO_SUBCHANNEL: u32 = 4;
const VIDEO_CLASS_PARAMS: usize = 12;
const SET_OBJECT: u32 = 0;
const SCHEDULE_ENABLED: [u8; 3] = [1, 0, 0];
const SCHEDULE_CHANNEL_ENABLED: [u8; 2] = [1, 0];

/// Bytes of shader local memory a graphics channel starts with. A launch that needs more than the
/// channel has is failed by the GPU.
pub const LOCAL_MEMORY_BYTES: u64 = 32 << 20;
/// The pool's GPU address is aligned to this.
pub const LOCAL_MEMORY_ALIGN: u64 = 2 << 20;
/// The most units the pool is split between. The size the GPU is given is per unit (a TPC, as in
/// the open class headers and Mesa's NVK), so each unit gets the pool over this.
const LOCAL_MEMORY_SMS: u32 = 0x100;
/// A pool given to a channel that is already running goes here, with its own cache invalidate
/// after it. Well past the prelude, which is a few dozen words.
const LATE_POOL: usize = PRELUDE + 0x800;

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// What the RM wrote back as the channel's number, in the parameters the channel was made with.
pub(crate) fn context_id_in(params: &[u8]) -> u32 {
    let field = params.get(CHANNEL_PARAM_CONTEXT_ID..CHANNEL_PARAM_CONTEXT_ID + 4);
    field.map_or(0, |field| u32::from_le_bytes(field.try_into().expect("four bytes")))
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// What a channel is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Graphics,
    Copy,
    Video(VideoEngine),
}

/// One of the card's video engines: a decoder, an encoder or an optical flow engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoEngine {
    /// The RM's engine number.
    pub rm_engine: u32,
    pub class: u32,
    /// Which of its kind this is, counting from zero.
    pub instance: u32,
}

impl VideoEngine {
    /// The allocation parameters of the video classes: size, whether others may share, instance.
    fn class_params(&self) -> Vec<u8> {
        let words = [VIDEO_CLASS_PARAMS as u32, 0, self.instance];
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }
}

/// Where a channel's commands and ring are.
#[derive(Debug, Clone, Copy)]
pub struct ChannelPlace {
    pub ring_address: u64,
    pub ring_entries: u32,
    pub area_address: u64,
    pub area_size: usize,
}

#[derive(Debug)]
enum ControlBlock {
    InArea,
    InVideo(UserdSlot),
}

/// See the module documentation.
#[derive(Debug)]
pub struct Channel {
    engine: Engine,
    area: Area,
    area_address: u64,
    memory: Handle,
    control: ControlBlock,
    /// The device may see the next ring before the completion reaches the CPU.
    /// Keep both USERD slots alive while their ownership is in transit.
    next_control: Option<UserdSlot>,
    /// Its last put was published, but the GPU may still be reading it.
    retired_control: Option<UserdSlot>,
    group: Handle,
    channel: Handle,
    /// The guest context whose group this channel is in, and its subcontext there. `None` for a
    /// channel with a group of its own.
    seat: Option<(u32, u8)>,
    /// A bit for each subchannel a graphics channel has an object on and this one has not.
    missing: u8,
    /// The object that runs deferred controls, which graphics channels have.
    deferred_api: Option<Handle>,
    /// The compute object, which graphics channels have. The RM maps it as a SKED page.
    compute: Option<Handle>,
    token: u32,
    /// The RM's number for the channel, or 0 where the driver gave none.
    context_id: u32,
    ring_entries: u32,
    /// Words before the cache invalidate. Local memory setup stays out of the invalidate, so a
    /// later submission does not put the channel back to the pool it started with.
    setup_words: u32,
    prelude_words: u32,
    /// Shader local memory, mapped into the channel's address space.
    local_memory: Option<(Handle, u64, u64)>,
    /// Words at [`LATE_POOL`] that the next submission still has to run.
    late_pool_words: Option<u32>,
}

/// Drops every line of host memory from the GPU's L2, with a system membar either side.
///
/// Guest pages are host memory, which the guest's CPU writes without the L2 seeing it, and guests
/// map much of it cached. So a line the L2 still holds can be older than what was just written,
/// which shows as a draw with another draw's vertices. It belongs on the GPU, in order, as anything
/// the CPU had to wait for would come out of every submission.
pub(crate) fn l2_invalidate_words() -> Vec<u32> {
    [MEM_OP_MEMBAR, MEM_OP_L2_SYSMEM_INVALIDATE, MEM_OP_MEMBAR]
        .iter()
        .flat_map(|&operation| {
            let header = increasing(HOST_SUBCHANNEL, METHOD_MEM_OP_A, MEM_OP_WORDS);
            [header, 0, 0, 0, operation << MEM_OP_OPERATION_SHIFT]
        })
        .collect()
}

/// After scheduling and before any work, as this can force a channel off the GPU. The channel runs
/// fine on the RM's own slice, so a refusal only costs some speed.
fn set_timeslice<R: Rm>(device: &mut Device<R>, group: Handle, micros: u64) {
    if micros != 0
        && let Err(error) = device.control(group, CONTROL_SET_TIMESLICE, &mut micros.to_le_bytes())
    {
        log::warn!("no timeslice of {micros} µs: {error}");
    }
}

impl Channel {
    pub fn new<R: Rm>(
        device: &mut Device<R>,
        generation: &Generation,
        sizes: &HostBranch,
        space: &AddressSpace,
        place: ChannelPlace,
        engine: Engine,
    ) -> Result<Self, RmError> {
        let area = Area::new(place.area_size).map_err(|error| RmError::System(error.to_string()))?;
        let size = place.area_size as u64;
        let memory = device.alloc_host_pages(area.host_address(), area.mapped_size())?;
        device.map(
            space,
            &Mapping { memory, length: size, address: place.area_address, ..Mapping::default() },
        )?;
        map_doorbell_once(device, generation)?;

        let control = if device.needs_userd_slab(generation) {
            ControlBlock::InVideo(device.take_userd()?)
        } else {
            ControlBlock::InArea
        };
        let control_memory = match &control {
            ControlBlock::InArea => memory,
            ControlBlock::InVideo(slot) => slot.memory,
        };
        let control_offset = match &control {
            ControlBlock::InArea => CONTROL_BLOCK as u64,
            ControlBlock::InVideo(slot) => slot.offset,
        };

        let zeros = |&(class, size): &(u32, usize)| (class, vec![0; size]);
        let (engine_number, mut classes): (u32, Vec<(u32, Vec<u8>)>) = match engine {
            Engine::Graphics => (ENGINE_GRAPHICS, generation.graphics_classes.iter().map(zeros).collect()),
            Engine::Copy => (ENGINE_COPY_0, vec![(generation.copy_class, vec![0; 8])]),
            Engine::Video(video) => (video.rm_engine, vec![(video.class, video.class_params())]),
        };

        struct ChannelHandles {
            group: Handle,
            channel: Handle,
            deferred_api: Option<Handle>,
            compute: Option<Handle>,
            token: u32,
            cid: u32,
            bind_with: Vec<u32>,
        }

        let mut group_made = None;
        let setup = (|| -> Result<ChannelHandles, RmError> {
            let mut params = vec![0; sizes.channel_group_params];
            put32(&mut params, GROUP_PARAM_ERROR_CONTEXT, memory);
            put32(&mut params, GROUP_PARAM_ADDRESS_SPACE, space.handle);
            put32(&mut params, GROUP_PARAM_ENGINE, engine_number);
            let group = device.alloc(device.device, CHANNEL_GROUP, &mut params)?;
            group_made = Some(group);

            let mut params = vec![0; sizes.context_share_params];
            put32(&mut params, SHARE_PARAM_ADDRESS_SPACE, space.handle);
            let share_flags = if engine == Engine::Copy { SHARE_ASYNCHRONOUS } else { SHARE_SYNCHRONOUS };
            put32(&mut params, SHARE_PARAM_FLAGS, share_flags);
            let share = device.alloc(group, CONTEXT_SHARE, &mut params)?;

            let mut params = vec![0; sizes.channel_params];
            put32(&mut params, CHANNEL_PARAM_ERROR_CONTEXT, memory);
            put32(&mut params, CHANNEL_PARAM_BUFFER, memory);
            put64(&mut params, CHANNEL_PARAM_RING, place.ring_address);
            put32(&mut params, CHANNEL_PARAM_RING_ENTRIES, place.ring_entries);
            put32(&mut params, CHANNEL_PARAM_SHARE, share);
            put32(&mut params, CHANNEL_PARAM_CONTROL_MEMORY, control_memory);
            put64(&mut params, CHANNEL_PARAM_CONTROL_OFFSET, control_offset);
            put32(&mut params, CHANNEL_PARAM_ENGINE, engine_number);
            let channel = device.alloc(group, generation.channel_class, &mut params)?;
            let cid = context_id_in(&params);

            let mut deferred_api = None;
            let mut compute = None;
            let mut bind_with = Vec::with_capacity(classes.len());
            for (class, params) in &mut classes {
                let object = device.alloc(channel, *class, params)?;
                let mut binding = *class;
                if *class == DEFERRED_API {
                    deferred_api = Some(object);
                    binding = class_engine_id(device, channel, object).unwrap_or(*class);
                }
                if *class == generation.compute_class {
                    compute = Some(object);
                }
                bind_with.push(binding);
            }
            let mut token = [0; 4];
            device.control(channel, CONTROL_GET_WORK_SUBMIT_TOKEN, &mut token)?;
            let mut schedule = SCHEDULE_ENABLED;
            device.control(group, CONTROL_SCHEDULE_CHANNEL_GROUP, &mut schedule)?;
            if engine == Engine::Graphics {
                set_timeslice(device, group, device.graphics_timeslice_micros);
            }
            Ok(ChannelHandles {
                group,
                channel,
                deferred_api,
                compute,
                token: u32::from_le_bytes(token),
                cid,
                bind_with,
            })
        })();

        let ChannelHandles { group, channel, deferred_api, compute, token, cid, bind_with } = match setup {
            Ok(made) => made,
            Err(error) => {
                if let Some(group) = group_made {
                    let _ = device.free(group);
                }
                if let ControlBlock::InVideo(slot) = control {
                    device.return_userd(slot);
                }
                let _ = device.unmap(space, memory, place.area_address, size);
                let _ = device.free(memory);
                return Err(error);
            }
        };

        let first = match engine {
            Engine::Graphics => 0,
            Engine::Copy => COPY_SUBCHANNEL,
            Engine::Video(_) => VIDEO_SUBCHANNEL,
        };
        let mut words = Vec::with_capacity(bind_with.len() * 2);
        for (subchannel, binding) in (first..).zip(bind_with) {
            words.extend([increasing(subchannel, SET_OBJECT, 1), binding]);
        }
        // Class binds, then the cache invalidate. Local memory is inserted between them.
        let setup_words = words.len() as u32;
        words.extend(l2_invalidate_words());
        area.store_words(PRELUDE, &words);
        Ok(Self {
            engine,
            area,
            area_address: place.area_address,
            memory,
            control,
            next_control: None,
            retired_control: None,
            group,
            channel,
            seat: None,
            missing: 0,
            deferred_api,
            compute,
            token,
            context_id: cid,
            ring_entries: place.ring_entries,
            setup_words,
            prelude_words: words.len() as u32,
            local_memory: None,
            late_pool_words: None,
        })
    }

    /// The compute object, for a graphics channel.
    pub fn compute_object(&self) -> Option<Handle> {
        self.compute
    }

    /// A slice of its own for this channel's group. Only before the channel has been given work, as
    /// for the slice set when it was made.
    pub fn set_timeslice<R: Rm>(&self, device: &mut Device<R>, micros: u64) {
        set_timeslice(device, self.group, micros);
    }

    /// Maps a shader local-memory pool and names it in the prelude, ahead of the cache invalidate.
    /// Only before the prelude has been handed out. Graphics channels only. A channel that never
    /// gets one has a pool of nothing, and a compute launch that needs local memory is failed.
    /// `window` is where the guest's driver puts shaders' local addresses.
    pub fn add_local_memory<R: Rm>(
        &mut self,
        device: &mut Device<R>,
        space: &AddressSpace,
        address: u64,
        window: u64,
    ) -> Result<(), RmError> {
        let Some(extra) = self.map_local_memory(device, space, address, window)? else { return Ok(()) };
        let mut words = self.area.load_words(PRELUDE, self.prelude_words as usize);
        let at = self.setup_words as usize;
        words.splice(at..at, extra.iter().copied());
        self.area.store_words(PRELUDE, &words);
        self.setup_words += extra.len() as u32;
        self.prelude_words = words.len() as u32;
        Ok(())
    }

    /// The same for a channel that is already running. The prelude and the invalidate stay as they
    /// are, as the GPU may still be reading them, and the pool goes ahead of the next submission.
    pub fn add_late_local_memory<R: Rm>(
        &mut self,
        device: &mut Device<R>,
        space: &AddressSpace,
        address: u64,
        window: u64,
    ) -> Result<(), RmError> {
        let Some(mut words) = self.map_local_memory(device, space, address, window)? else { return Ok(()) };
        words.extend(l2_invalidate_words());
        self.area.store_words(LATE_POOL, &words);
        self.late_pool_words = Some(words.len() as u32);
        Ok(())
    }

    /// Points a running channel at a pool the guest's driver made, ahead of its next submission.
    /// Comes after a pool of ours that hasn't gone yet, so the guest's wins.
    pub(crate) fn add_late_pool_methods(&mut self, pool: &GuestPool) {
        if self.engine != Engine::Graphics {
            return;
        }
        let mut words = match self.late_pool_words {
            Some(count) => self.area.load_words(LATE_POOL, count as usize),
            None => Vec::new(),
        };
        words.extend(local_memory_methods(pool));
        words.extend(l2_invalidate_words());
        self.area.store_words(LATE_POOL, &words);
        self.late_pool_words = Some(words.len() as u32);
    }

    /// Allocates and maps the pool, and gives the methods that name it. `None` if this channel
    /// takes no pool.
    fn map_local_memory<R: Rm>(
        &mut self,
        device: &mut Device<R>,
        space: &AddressSpace,
        address: u64,
        window: u64,
    ) -> Result<Option<Vec<u32>>, RmError> {
        if self.engine != Engine::Graphics || self.local_memory.is_some() {
            return Ok(None);
        }
        // The fallback uses 128 KiB per unit. Keep this figure and the
        // full virtual range. Only the physical backing shrinks. Pools
        // explicitly set by the guest are never resized here.
        let stride = LOCAL_MEMORY_BYTES / u64::from(LOCAL_MEMORY_SMS);
        let units = device
            .shader_slots
            .filter(|n| (1..LOCAL_MEMORY_SMS).contains(n))
            .map_or(LOCAL_MEMORY_SMS, |n| n.next_multiple_of((LOCAL_MEMORY_ALIGN / stride) as u32));
        let wanted = u64::from(units) * stride;
        let (handle, given) = device.alloc_video_memory(wanted, MemoryKind::PLAIN)?;
        // RM may round up beyond the reserved GPU address range. Map only
        // the requested slots and keep the full allocation charged to the device.
        if given < wanted {
            let _ = device.free(handle);
            return Err(RmError::System("unexpected size for a fallback shader pool".into()));
        }
        let mapped = device.map(
            space,
            &Mapping {
                memory: handle,
                offset: 0,
                length: wanted,
                address,
                small_pages: false,
                gpu_cached: true,
                page_kind: None,
            },
        );
        if let Err(error) = mapped {
            let _ = device.free(handle);
            return Err(error);
        }
        self.local_memory = Some((handle, address, wanted));
        log::info!("shader local memory {wanted:#x} bytes at {address:#x}");
        let pool = GuestPool { address, per_unit: stride, units, window };
        Ok(Some(local_memory_methods(&pool)))
    }

    /// Whether this channel has a pool, in its prelude or still to come.
    pub fn has_local_memory(&self) -> bool {
        self.local_memory.is_some()
    }

    pub fn engine(&self) -> Engine {
        self.engine
    }

    pub fn handle(&self) -> Handle {
        self.channel
    }

    pub fn area(&self) -> &Area {
        &self.area
    }

    pub fn area_address(&self) -> u64 {
        self.area_address
    }

    pub fn ring_entries(&self) -> u32 {
        self.ring_entries
    }

    pub fn token(&self) -> u32 {
        self.token
    }

    fn control_memory(&self) -> Handle {
        match &self.control {
            ControlBlock::InArea => self.memory,
            ControlBlock::InVideo(slot) => slot.memory,
        }
    }

    fn control_offset(&self) -> u64 {
        match &self.control {
            ControlBlock::InArea => CONTROL_BLOCK as u64,
            ControlBlock::InVideo(slot) => slot.offset,
        }
    }

    /// How far through the ring the GPU says it has got.
    pub fn gp_get(&self) -> u32 {
        match &self.control {
            ControlBlock::InArea => self.area.load(CONTROL_BLOCK + GP_GET),
            ControlBlock::InVideo(slot) => {
                // SAFETY: `slot.ptr` points into a mapped USERD slab that outlives `self`.
                unsafe { std::ptr::read_volatile(slot.ptr.add(GP_GET).cast::<u32>()) }
            }
        }
    }

    /// The RM's number for the channel, which the context switch log knows it by. `None` from a
    /// driver that gives none.
    pub fn context_id(&self) -> Option<u32> {
        (self.context_id != 0).then_some(self.context_id)
    }

    /// The ring entry that runs the prelude, in the same form as the guest's entries.
    pub fn prelude_entry(&self) -> u64 {
        ring_entry(self.area_address + PRELUDE as u64, self.prelude_words)
    }

    /// The ring entry that runs the L2 invalidate.
    pub fn l2_invalidate_entry(&self) -> u64 {
        let address = self.area_address + PRELUDE as u64 + u64::from(self.setup_words) * WORD_SIZE;
        ring_entry(address, self.prelude_words - self.setup_words)
    }

    /// The ring entry to go ahead of a submission: the L2 invalidate, with a pool given late the
    /// first time. Call [`Self::entry_ahead_placed`] once the entry is on the ring.
    pub fn entry_ahead(&self) -> u64 {
        match self.late_pool_words {
            Some(words) => ring_entry(self.area_address + LATE_POOL as u64, words),
            None => self.l2_invalidate_entry(),
        }
    }

    /// The entry from [`Self::entry_ahead`] is on the ring, so a late pool has been sent.
    pub fn entry_ahead_placed(&mut self) {
        self.late_pool_words = None;
    }

    /// Keeps a move to another ring for the GPU to make when this channel reaches the method
    /// that names it, which the guest's driver puts at the end of the old ring. `handle` is what the
    /// driver was given for the new ring, and the move goes once it has run.
    pub fn register_move<R: Rm>(
        &mut self,
        device: &mut Device<R>,
        handle: Handle,
        ring_address: u64,
        ring_entries: u32,
    ) -> Result<(), RmError> {
        let Some(deferred_api) = self.deferred_api else {
            return Err(RmError::System("this channel runs no deferred controls".into()));
        };
        if self.next_control.is_some() || self.retired_control.is_some() {
            return Err(RmError::System("another move is still pending".into()));
        }
        // A shared put has two meanings during migration. The old channel must
        // run to its own end, but only entry zero is ready on the destination.
        let mut next = None;
        let (memory, offset) = if matches!(self.control, ControlBlock::InVideo(_)) {
            let slot = device.take_userd()?;
            Self::write_put(&slot, crate::queue::FIRST_POSITION_ON_NEW_RING);
            let location = (slot.memory, slot.offset);
            next = Some(slot);
            location
        } else {
            (self.control_memory(), self.control_offset())
        };
        let mut params = vec![0; DEFERRED_PARAMS];
        put32(&mut params, DEFERRED_PARAM_HANDLE, handle);
        put32(&mut params, DEFERRED_PARAM_CONTROL, CONTROL_UPDATE_CHANNEL_INFO);
        put32(&mut params, DEFERRED_PARAM_CLIENT, device.client);
        put32(&mut params, DEFERRED_PARAM_DEVICE, device.device);
        put32(&mut params, MOVE_PARAM_CLIENT, device.client);
        put32(&mut params, MOVE_PARAM_CHANNEL, self.channel);
        put32(&mut params, MOVE_PARAM_CONTROL_MEMORY, memory);
        put32(&mut params, MOVE_PARAM_RING_ENTRIES, ring_entries);
        put64(&mut params, MOVE_PARAM_RING, ring_address);
        put64(&mut params, MOVE_PARAM_CONTROL_OFFSET, offset);
        if let Err(error) = device.control(deferred_api, CONTROL_DEFERRED_API, &mut params) {
            if let Some(slot) = next {
                device.return_userd(slot);
            }
            return Err(error);
        }
        self.next_control = next;
        Ok(())
    }

    pub(crate) fn has_separate_destination(&self) -> bool {
        self.next_control.is_some()
    }

    /// Once the move doorbell has been sent, further puts may go to a
    /// separate slot without changing how far the GPU runs on the old ring.
    pub(crate) fn publish_destination(&mut self, ring_entries: u32) {
        if let Some(next) = self.next_control.take()
            && let ControlBlock::InVideo(old) =
                std::mem::replace(&mut self.control, ControlBlock::InVideo(next))
        {
            self.retired_control = Some(old);
            self.ring_entries = ring_entries;
        }
    }

    /// Only the move fence proves that the old control block can be reused.
    pub fn follow_ring<R: Rm>(&mut self, device: &mut Device<R>, ring_entries: u32) {
        self.publish_destination(ring_entries);
        if let Some(slot) = self.retired_control.take() {
            device.return_userd(slot);
        }
        self.ring_entries = ring_entries;
    }

    fn write_put(slot: &UserdSlot, value: u32) {
        // SAFETY: The live slot is page aligned and GP_PUT is within the mapping.
        unsafe { std::ptr::write_volatile(slot.ptr.add(GP_PUT).cast::<u32>(), value) };
        // The CPU must finish its BAR1 writes before registration or a doorbell.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }

    /// Tells the GPU the ring is filled up to `position`. This is what starts commands.
    pub fn advance<R: Rm>(&self, device: &mut Device<R>, position: u32) {
        // One store. If the GPU read a half-written field it could take the ring as wrapped, and
        // run on past the real end.
        let value = position % self.ring_entries;
        match &self.control {
            ControlBlock::InArea => self.area.store(CONTROL_BLOCK + GP_PUT, value),
            ControlBlock::InVideo(slot) => Self::write_put(slot, value),
        }
        device.rm.ring_doorbell(self.token);
    }

    /// Frees the channel. A guest's ring stays, because it belongs to the guest.
    pub fn close<R: Rm>(self, device: &mut Device<R>, space: &AddressSpace) -> Result<(), RmError> {
        if let Some((handle, address, length)) = self.local_memory {
            device.unmap(space, handle, address, length)?;
            device.free(handle)?;
        }
        match self.seat {
            None => device.free(self.group)?,
            Some((context, slot)) => {
                // The channel, then what it was the last to use. The books are settled first, so a
                // refused free leaves no seat that a later channel would try to sit on.
                let left = device.context_groups.leave(context, slot);
                let freed: Vec<Result<(), RmError>> = [Some(self.channel), left.share, left.group]
                    .into_iter()
                    .flatten()
                    .map(|handle| device.free(handle))
                    .collect();
                freed.into_iter().collect::<Result<(), RmError>>()?;
            }
        }
        if let Some(slot) = self.retired_control {
            device.return_userd(slot);
        }
        if let Some(slot) = self.next_control {
            device.return_userd(slot);
        }
        if let ControlBlock::InVideo(slot) = self.control {
            device.return_userd(slot);
        }
        device.unmap(space, self.memory, self.area_address, self.area.size() as u64)?;
        device.free(self.memory)
    }
}

/// The compute methods that point a channel at a local-memory pool. The size is per unit, so the
/// GPU takes `per_unit` times the units it has, up to `units`.
pub(crate) fn local_memory_methods(pool: &GuestPool) -> Vec<u32> {
    let subchannel = COMPUTE_SUBCHANNEL;
    let GuestPool { address, per_unit, units, window } = *pool;
    let mut words = Vec::with_capacity(11);
    words.extend([
        increasing(subchannel, SET_LOCAL_MEMORY_ADDRESS, 2),
        (address >> 32) as u32,
        address as u32,
    ]);
    words.extend([
        increasing(subchannel, SET_LOCAL_MEMORY_SIZE, 2),
        (per_unit >> 32) as u32,
        per_unit as u32,
    ]);
    words.extend([increasing(subchannel, SET_LOCAL_MEMORY_WINDOW, 2), (window >> 32) as u32, window as u32]);
    words.extend([increasing(subchannel, SET_LOCAL_MEMORY_UNITS, 1), units]);
    words
}

/// What binds an object to a subchannel.
fn class_engine_id<R: Rm>(device: &mut Device<R>, channel: Handle, object: Handle) -> Option<u32> {
    let mut params = [0; CLASS_ENGINE_PARAMS];
    put32(&mut params, CLASS_ENGINE_PARAM_OBJECT, object);
    match device.control(channel, CONTROL_GET_CLASS_ENGINE, &mut params) {
        Ok(()) => Some(u32::from_le_bytes(
            params[CLASS_ENGINE_PARAM_ID..CLASS_ENGINE_PARAM_ID + 4].try_into().ok()?,
        )),
        Err(error) => {
            log::debug!("an object binds by its class, as the RM gave no number: {error}");
            None
        }
    }
}

fn map_doorbell_once<R: Rm>(device: &mut Device<R>, generation: &Generation) -> Result<(), RmError> {
    if device.doorbell_mapped {
        return Ok(());
    }
    let usermode = device.alloc(device.subdevice, generation.usermode_class, &mut [])?;
    device.rm.map_doorbell(device.subdevice, usermode)?;
    device.doorbell_mapped = true;
    Ok(())
}

#[cfg(test)]
mod tests;
