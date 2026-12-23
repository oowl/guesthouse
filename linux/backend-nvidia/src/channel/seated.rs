//! A channel in its guest context's group: the seat it takes there, and the objects it is given.

use super::*;

impl Channel {
    /// A graphics channel in its guest context's group, on the seat its queue's private data
    /// names. The first channel of a context makes the group, and the first on a subcontext makes
    /// that. If anything is refused, all this made is freed again and nothing of the group has
    /// changed, so the caller can make the channel in a group of its own.
    pub fn new_in_context<R: Rm>(
        device: &mut Device<R>,
        generation: &Generation,
        sizes: &HostBranch,
        space: &AddressSpace,
        place: ChannelPlace,
        context: u32,
        seat: Seat,
    ) -> Result<Self, RmError> {
        if seat.slot() == 0 && seat != Seat::Drawing {
            return Err(RmError::System("the first subcontext is the drawing channel's".to_owned()));
        }
        let area = Area::new(place.area_size).map_err(|error| RmError::System(error.to_string()))?;
        let size = place.area_size as u64;
        let memory = device.alloc_host_pages(area.host_address(), area.mapped_size())?;
        let mapping = Mapping { memory, length: size, address: place.area_address, ..Mapping::default() };
        if let Err(error) = device.map(space, &mapping) {
            let _ = device.free(memory);
            return Err(error);
        }
        let control = if device.needs_userd_slab(generation) {
            match device.take_userd() {
                Ok(slot) => ControlBlock::InVideo(slot),
                Err(error) => {
                    let _ = device.unmap(space, memory, place.area_address, size);
                    let _ = device.free(memory);
                    return Err(error);
                }
            }
        } else {
            ControlBlock::InArea
        };
        let control_place = match &control {
            ControlBlock::InArea => (memory, CONTROL_BLOCK as u64),
            ControlBlock::InVideo(slot) => (slot.memory, slot.offset),
        };
        let mut made = Vec::new();
        let seated = map_doorbell_once(device, generation).and_then(|()| {
            let memories = SeatMemories { area: memory, control: control_place };
            Seated::make(device, generation, sizes, space, &place, memories, (context, seat), &mut made)
        });
        let seated = match seated {
            Ok(seated) => seated,
            Err(error) => {
                // Newest first: the channel, a subcontext it made, a group it made.
                for handle in made.into_iter().rev() {
                    if let Err(error) = device.free(handle) {
                        log::warn!("a refused channel left {handle:#x} behind: {error}");
                    }
                }
                if let ControlBlock::InVideo(slot) = control {
                    device.return_userd(slot);
                }
                if let Err(error) = device.unmap(space, memory, place.area_address, size) {
                    log::warn!("a refused channel's area stays mapped: {error}");
                }
                let _ = device.free(memory);
                return Err(error);
            }
        };
        device.context_groups.join(context, seated.group, seat.slot(), seated.share);
        let objects = seated.objects;
        let (words, setup_words) = objects.prelude();
        area.store_words(PRELUDE, &words);
        Ok(Self {
            engine: Engine::Graphics,
            area,
            area_address: place.area_address,
            memory,
            control,
            next_control: None,
            retired_control: None,
            group: seated.group,
            channel: seated.channel,
            seat: Some((context, seat.slot())),
            missing: graphics_subchannels(generation) & !objects.bound(),
            deferred_api: objects.deferred_api,
            compute: objects.compute,
            token: seated.token,
            context_id: seated.context_id,
            ring_entries: place.ring_entries,
            setup_words,
            prelude_words: words.len() as u32,
            local_memory: None,
            late_pool_words: None,
        })
    }

    /// A slice for a guest context's shared group, which may already be running.
    pub fn set_context_group_timeslice<R: Rm>(device: &mut Device<R>, context: u32, micros: u64) {
        if let Some(group) = device.context_groups.group(context) {
            set_timeslice(device, group, micros);
        }
    }

    /// Whether this channel shares its group with its context's other channels.
    pub fn in_context_group(&self) -> bool {
        self.seat.is_some()
    }

    /// The subchannels this channel has no object on though a graphics channel alone would, as a
    /// bit each. None unless it sits on a compute seat. Commands for one would fault there, where
    /// a subchannel that never has an object behaves as it always did.
    pub fn missing_objects(&self) -> Option<u8> {
        (self.seat.is_some_and(|(_, slot)| slot != 0)).then_some(self.missing)
    }
}

/// A bit for each subchannel a graphics channel binds an object on.
fn graphics_subchannels(generation: &Generation) -> u8 {
    (0..generation.graphics_classes.len()).fold(0, |all, subchannel| all | 1 << subchannel)
}

/// Whether a channel on a compute seat is given this class: the RM takes compute beside a group's
/// drawing only on the second runqueue, where it found no copy engine for the graphics engine.
fn on_compute_seat(generation: &Generation, class: u32) -> bool {
    class == generation.compute_class || class == DEFERRED_API
}

/// The subchannels a compute seat leaves without an object, as a bit each.
pub fn compute_seat_lacks(generation: &Generation) -> u8 {
    let classes = (0..).zip(generation.graphics_classes);
    classes
        .filter(|(_, (class, _))| !on_compute_seat(generation, *class))
        .fold(0, |all, (at, _)| all | 1 << at)
}

/// A class for a channel, with the subchannel the guest's commands reach it on and its parameters.
type SubchannelClass = (u32, u32, Vec<u8>);

/// The objects a channel was given.
struct Objects {
    deferred_api: Option<Handle>,
    compute: Option<Handle>,
    /// Each subchannel, and what binds its object there.
    bindings: Vec<(u32, u32)>,
}

impl Objects {
    fn make<R: Rm>(
        device: &mut Device<R>,
        generation: &Generation,
        channel: Handle,
        classes: &mut [SubchannelClass],
    ) -> Result<Self, RmError> {
        let mut objects =
            Self { deferred_api: None, compute: None, bindings: Vec::with_capacity(classes.len()) };
        for (subchannel, class, params) in classes {
            let object = device.alloc(channel, *class, params)?;
            let mut binding = *class;
            if *class == DEFERRED_API {
                objects.deferred_api = Some(object);
                binding = class_engine_id(device, channel, object).unwrap_or(*class);
            }
            if *class == generation.compute_class {
                objects.compute = Some(object);
            }
            objects.bindings.push((*subchannel, binding));
        }
        Ok(objects)
    }

    /// The prelude's words, and how many of them come before the cache invalidate. Local memory
    /// is inserted between the class binds and the invalidate.
    fn prelude(&self) -> (Vec<u32>, u32) {
        let mut words = Vec::with_capacity(self.bindings.len() * 2);
        for &(subchannel, binding) in &self.bindings {
            words.extend([increasing(subchannel, SET_OBJECT, 1), binding]);
        }
        let setup_words = words.len() as u32;
        words.extend(l2_invalidate_words());
        (words, setup_words)
    }

    fn bound(&self) -> u8 {
        self.bindings.iter().fold(0, |bound, &(subchannel, _)| bound | 1 << subchannel)
    }
}

/// The memory a seated channel is made on: its area, and where its control block is.
struct SeatMemories {
    area: Handle,
    control: (Handle, u64),
}

/// A channel made in its context's group.
struct Seated {
    group: Handle,
    share: Handle,
    channel: Handle,
    objects: Objects,
    token: u32,
    context_id: u32,
}

impl Seated {
    /// Makes the group and the subcontext unless the context has them, then the channel and its
    /// objects, and starts the channel. Every handle made goes on `made` as it is made, for the
    /// caller to free if a later step is refused.
    #[allow(clippy::too_many_arguments)]
    fn make<R: Rm>(
        device: &mut Device<R>,
        generation: &Generation,
        sizes: &HostBranch,
        space: &AddressSpace,
        place: &ChannelPlace,
        memories: SeatMemories,
        (context, seat): (u32, Seat),
        made: &mut Vec<Handle>,
    ) -> Result<Self, RmError> {
        let running = device.context_groups.group(context);
        let group = match running {
            Some(group) => group,
            None => {
                // No error context: the group outlives its first channel, whose memory that would
                // be. Each channel has its own.
                let mut params = vec![0; sizes.channel_group_params];
                put32(&mut params, GROUP_PARAM_ADDRESS_SPACE, space.handle);
                put32(&mut params, GROUP_PARAM_ENGINE, ENGINE_GRAPHICS);
                let group = device.alloc(device.device, CHANNEL_GROUP, &mut params)?;
                made.push(group);
                group
            }
        };
        let share = match device.context_groups.share(context, seat.slot()) {
            Some(share) => share,
            None => {
                let flags = match seat {
                    Seat::Drawing => SHARE_SYNCHRONOUS,
                    Seat::Compute { prefer_lower: false, .. } => SHARE_ASYNCHRONOUS,
                    Seat::Compute { prefer_lower: true, .. } => SHARE_ASYNCHRONOUS_PREFER_LOWER,
                };
                let mut params = vec![0; sizes.context_share_params];
                put32(&mut params, SHARE_PARAM_ADDRESS_SPACE, space.handle);
                put32(&mut params, SHARE_PARAM_FLAGS, flags);
                let share = device.alloc(group, CONTEXT_SHARE, &mut params)?;
                made.push(share);
                share
            }
        };
        let computes_only = matches!(seat, Seat::Compute { .. });
        let mut params = vec![0; sizes.channel_params];
        put32(&mut params, CHANNEL_PARAM_ERROR_CONTEXT, memories.area);
        put32(&mut params, CHANNEL_PARAM_BUFFER, memories.area);
        put64(&mut params, CHANNEL_PARAM_RING, place.ring_address);
        put32(&mut params, CHANNEL_PARAM_RING_ENTRIES, place.ring_entries);
        if computes_only {
            put32(&mut params, CHANNEL_PARAM_FLAGS, CHANNEL_FLAG_SECOND_RUNQUEUE);
        }
        put32(&mut params, CHANNEL_PARAM_SHARE, share);
        put32(&mut params, CHANNEL_PARAM_CONTROL_MEMORY, memories.control.0);
        put64(&mut params, CHANNEL_PARAM_CONTROL_OFFSET, memories.control.1);
        put32(&mut params, CHANNEL_PARAM_ENGINE, ENGINE_GRAPHICS);
        let channel = device.alloc(group, generation.channel_class, &mut params)?;
        let context_id = context_id_in(&params);
        made.push(channel);

        // Each class keeps the subchannel the guest's commands assume, whatever is left out.
        let kept = |class: u32| !computes_only || on_compute_seat(generation, class);
        let mut classes: Vec<SubchannelClass> = (0..)
            .zip(generation.graphics_classes)
            .filter(|(_, (class, _))| kept(*class))
            .map(|(subchannel, &(class, size))| (subchannel, class, vec![0; size]))
            .collect();
        let objects = Objects::make(device, generation, channel, &mut classes)?;
        let mut token = [0; 4];
        device.control(channel, CONTROL_GET_WORK_SUBMIT_TOKEN, &mut token)?;
        match running {
            None => {
                let mut schedule = SCHEDULE_ENABLED;
                device.control(group, CONTROL_SCHEDULE_CHANNEL_GROUP, &mut schedule)?;
                set_timeslice(device, group, device.graphics_timeslice_micros);
            }
            Some(_) => {
                let mut schedule = SCHEDULE_CHANNEL_ENABLED;
                if let Err(error) = device.control(channel, CONTROL_SCHEDULE_CHANNEL, &mut schedule) {
                    log::debug!("a channel that joined a group starts with the group instead: {error}");
                    let mut schedule = SCHEDULE_ENABLED;
                    device.control(group, CONTROL_SCHEDULE_CHANNEL_GROUP, &mut schedule)?;
                }
            }
        }
        Ok(Self { group, share, channel, objects, token: u32::from_le_bytes(token), context_id })
    }
}
