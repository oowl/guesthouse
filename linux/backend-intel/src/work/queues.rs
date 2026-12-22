//! Submissions: an xe exec queue behind each of the guest's queues, made on its first work, and
//! what becomes of each batch.
//!
//! A batch that ends runs in the process's VM. xe writes the guest's fence at its end, as a user
//! fence, and signals a point of the queue's own timeline, by which a run that ended without
//! writing its fence is found. A batch that parks is a ring: see [`super::choices::Rings`].
//!
//! A context's submission also names marks of its own in its header: a monitored fence and a tag.
//! See [`super::marks`].

use super::choices::{self, Rings};
use super::limits::MOST_RESCAN_BYTES;
use super::marks::{Marks, Monitored};
use super::{CardWork, engines};
use crate::protocol::command_header::{Header, Length, a380_noop_header};
use crate::xe::abi::{EngineInstance, Keying, Sync};
use crate::xe::batch::{self, Ending};
use crate::xe::plan::{self, Backing, ExecVerdict, Point};
use crate::xe_query::Engine;
use guesthouse_backend::{
    BackendError, CommandBuffer, Doorbell, HostServices, SpaceId, Work, WorkSource, WorkStart,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A run on the card whose end is waited for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Run {
    /// The point of the queue's timeline xe signals when it ends, however it ends. Zero for a ring.
    pub point: u64,
    /// The guest's fence, by guest physical address, and the value this run brings it to.
    pub fence: u64,
    pub value: u64,
    /// Whether the card writes that fence. If not, the host does once the run has ended.
    pub card_writes_fence: bool,
    /// What a context's submission has the host write once it is done.
    pub marks: Option<Marks>,
    /// The batch: its GPU address, its length in bytes, and where it goes on if it chains.
    pub batch: u64,
    pub length: u64,
    pub chain: Option<u64>,
    /// When it was sent, and how many changes its space's mappings had had by then.
    pub sent: Option<Instant>,
    pub changes_before: u64,
    /// Its place among every run sent to the card, from one, once it has gone. Zero until then.
    pub number: u64,
}

impl Run {
    /// Whether the host has something to write once it ends: a context's marks, or a fence the card
    /// doesn't write. See [`super::wake`].
    pub fn host_finishes(&self) -> bool {
        self.marks.is_some() || !self.card_writes_fence
    }
}

#[derive(Debug)]
pub(super) struct Queue {
    pub space: SpaceId,
    /// The xe queue for batches that end, with the timeline its runs signal.
    pub(super) ordinary: Option<(u32, u32)>,
    next_point: u64,
    pub in_flight: VecDeque<Run>,
    /// The xe queue for a ring, in the space's long-running VM, and the last fence value a ring
    /// submission named.
    pub(super) ring: Option<u32>,
    ring_fence: Option<(u64, u64)>,
    /// The latest ring submission, and whether its queue's ban has been looked into.
    ring_run: Option<Run>,
    ring_banned_seen: bool,
}

/// A queue that has gone, whose runs may still be on the card: its handle, its timeline, the point
/// its last run signals, and the number of its oldest run.
#[derive(Debug)]
pub(super) struct Closing {
    pub queue: u32,
    pub done: u32,
    pub point: u64,
    pub number: u64,
}

/// Work checked and ready, waiting for its doorbell.
#[derive(Debug)]
pub(super) struct Prepared {
    queue: u32,
    /// `None` for a submission that runs nothing but must wait for its turn.
    xe_queue: Option<u32>,
    batch: u64,
    syncs: Vec<Sync>,
    /// `None` for a ring, which signals nothing.
    run: Option<Run>,
    /// What a ring submission is, for the log if its queue is banned.
    ring_run: Option<Run>,
}

/// Whether the submission names a batch with no bytes in it. Direct3D 12 sends one on a copy queue
/// to bring a fence up, with no address either.
fn names_no_bytes(work: &Work<'_>) -> bool {
    work.commands.is_some_and(|commands| commands.length == 0)
}

/// Why a span of GPU memory couldn't be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadError {
    NotMapped,
    Unreadable,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotMapped => "it isn't inside one mapping",
            Self::Unreadable => "it can't be read",
        })
    }
}

/// Why a submission is refused and its queue stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    SpaceFailed,
    HeaderSize(usize),
    PatchList,
    NoEngine(u32),
    NotMapped { address: u64, length: u64 },
    Unreadable { address: u64 },
    RunsOn { address: u64 },
    Ring,
    ContextRing,
    Xe(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpaceFailed => f.write_str("its process's work was given up earlier"),
            Self::HeaderSize(size) => {
                write!(f, "its private data is {size} bytes, which is no header's size")
            }
            Self::PatchList => {
                f.write_str("it asks for addresses to be patched into the batch, which nothing does")
            }
            Self::NoEngine(node) => write!(f, "node {node} has no engine on this card"),
            Self::NotMapped { address, length } => {
                write!(f, "its batch at {address:#x} for {length:#x} bytes isn't inside one mapping")
            }
            Self::Unreadable { address } => write!(f, "the end of its batch at {address:#x} can't be read"),
            Self::RunsOn { address } => {
                write!(f, "its batch at {address:#x} neither ends, chains nor parks, and would run on")
            }
            Self::Ring => f.write_str("its batch parks and never ends, and rings are switched off"),
            Self::ContextRing => f.write_str(
                "its batch parks and never ends, so the marks a context's work names would never come",
            ),
            Self::Xe(error) => write!(f, "xe made no queue for it: {error}"),
        }
    }
}

/// What a submission's batch is, once checked.
enum Kind {
    /// Ends, or chains on at the address.
    Ends(Option<u64>),
    Ring,
}

impl CardWork {
    /// Checks a submission and prepares it. Nothing is sent before its doorbell.
    pub fn start(&mut self, host: &mut dyn HostServices, work: &Work<'_>, header: &Header) -> WorkStart {
        self.write_left_marks(host);
        // A submission naming a batch of no bytes runs nothing, as one naming none. It only brings its
        // queue's fence up, and does so after the runs before it, as a context's does.
        let marks = match work.source {
            WorkSource::Context => Some(Marks::of(host, work, header)),
            _ if names_no_bytes(work) => Some(Marks::default()),
            _ => None,
        };
        // Work that may not run is dropped, and the guest hears so. Its marks, and a refused one's,
        // are written at once, as its process is losing its device.
        let dropped = !work.may_run || work.queue_failed;
        let unrun = if dropped {
            WorkStart::Finished
        } else {
            match self.prepare(host, work, header, marks) {
                Ok(Some(prepared)) => {
                    let doorbell = self.new_id();
                    self.prepared.insert(doorbell, prepared);
                    return WorkStart::Started { doorbell, work: 1 };
                }
                Ok(None) => WorkStart::Finished,
                Err(refused) => {
                    log::warn!(
                        "intel work: queue {:#x} in space {:?} stops: {refused}",
                        work.queue,
                        work.space
                    );
                    WorkStart::QueueFailed
                }
            }
        };
        match marks {
            Some(marks) if dropped || unrun != WorkStart::Finished => {
                self.write_marks(host, work.space, work.queue, &marks, "at once, as it won't run");
                unrun
            }
            Some(marks) => self.finish_unrun(host, work, marks),
            None => unrun,
        }
    }

    /// A context's submission that runs nothing is done at once, unless runs before it on its queue
    /// are not: then it waits for them, so its marks come in order. Its queue's fence is the core's
    /// to write when nothing waits, as for any work finished unrun.
    fn finish_unrun(&mut self, host: &mut dyn HostServices, work: &Work<'_>, marks: Marks) -> WorkStart {
        let in_flight = self.queues.get(&work.queue).is_some_and(|queue| !queue.in_flight.is_empty());
        let prepared =
            self.prepared.values().any(|prepared| prepared.queue == work.queue && prepared.run.is_some());
        if !(in_flight || prepared) {
            self.write_marks(host, work.space, work.queue, &marks, "at once, as nothing ran");
            return WorkStart::Finished;
        }
        let doorbell = self.new_id();
        self.prepared.insert(doorbell, Self::ordered_unrun(work, marks));
        WorkStart::Started { doorbell, work: 1 }
    }

    /// A fence that waits for the core to ring the doorbell and for all earlier runs to retire.
    fn ordered_unrun(work: &Work<'_>, marks: Marks) -> Prepared {
        let run = Run {
            point: 0,
            fence: work.fence,
            value: work.fence_value,
            card_writes_fence: false,
            marks: Some(Marks { queue_fence: Some((work.fence, work.fence_value)), ..marks }),
            batch: 0,
            length: 0,
            chain: None,
            sent: None,
            changes_before: 0,
            number: 0,
        };
        Prepared {
            queue: work.queue,
            xe_queue: None,
            batch: 0,
            syncs: Vec::new(),
            run: Some(run),
            ring_run: None,
        }
    }

    /// On the A380, the Windows driver sometimes names thirteen zero dwords with no
    /// end instruction. Only emulate these MI_NOOPs when both views agree. Never
    /// let xe execute an unterminated batch.
    fn a380_noop_batch(&mut self, host: &dyn HostServices, work: &Work<'_>, commands: CommandBuffer) -> bool {
        const RENDER_NODE: u32 = 0;
        const MIN_FENCE: u64 = 2;
        const BATCH_BYTES: usize = 13 * size_of::<u32>();
        const MAPPING_BYTES: u64 = 256 << 10;
        if work.source != WorkSource::HardwareQueue
            || work.node != RENDER_NODE
            || work.fence_value < MIN_FENCE
            || commands.length != BATCH_BYTES as u32
            || commands.address == 0
            || !commands.address.is_multiple_of(plan::HOST_PAGE)
            || !a380_noop_header(work.private)
        {
            return false;
        }
        let Some(queue) = self.queues.get(&work.queue) else { return false };
        if queue.space != work.space || queue.ordinary.is_none() || queue.ring.is_some() {
            return false;
        }
        let address = commands.address;
        let Some(span) = host.shared_span(work.space, address) else { return false };
        let Some(space) = self.spaces.get(&work.space) else { return false };
        let Some((id, offset)) = space.holding(address, BATCH_BYTES as u64) else { return false };
        if span.mapping_length != MAPPING_BYTES
            || span.offset_in_mapping != offset
            || space.mapped_from(address) != MAPPING_BYTES.checked_sub(offset)
            || !matches!(self.blocks.get(&id).map(|b| b.backing), Some(Backing::HostPages { .. }))
        {
            return false;
        }
        let mut core = [0; BATCH_BYTES];
        let mut bound = [0; BATCH_BYTES];
        host.read_guest_span(work.space, address, &mut core) == Some(BATCH_BYTES)
            && core == [0; BATCH_BYTES]
            && self.cpu_view(id).is_ok_and(|view| view.read(offset, &mut bound))
            && bound == core
    }

    /// `Ok(None)` is work this stage doesn't run, or can't yet: it is finished unrun.
    fn prepare(
        &mut self,
        host: &mut dyn HostServices,
        work: &Work<'_>,
        header: &Header,
        marks: Option<Marks>,
    ) -> Result<Option<Prepared>, Refused> {
        if self.space_failed(work.space) {
            return Err(Refused::SpaceFailed);
        }
        let Some(commands) = work.commands.filter(|_| !names_no_bytes(work)) else {
            log::debug!(
                "intel work: queue {:#x} names no commands, so its work is finished unrun",
                work.queue
            );
            return Ok(None);
        };
        if header.verdict == Length::Neither {
            return Err(Refused::HeaderSize(header.length));
        }
        let compact = header.compact.as_ref();
        if compact.is_some_and(|compact| compact.patch_list) {
            return Err(Refused::PatchList);
        }
        if !self.stage.runs(compact.map(|compact| compact.context_type)) {
            return Ok(None);
        }
        let engine = engines::for_node(&self.engines, work.node).ok_or(Refused::NoEngine(work.node))?;
        if self.a380_noops && self.a380_noop_batch(host, work, commands) {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| log::info!("intel work: emulating the A380 13-NOOP batch in queue order"));
            // Even an idle xe queue can have a WaitOnGpu pending in the core.
            // Returning Finished here would signal the fence ahead of that wait.
            return Ok(Some(Self::ordered_unrun(work, Marks::default())));
        }
        let kind = match self.ending(host, work.space, commands)? {
            Ending::Ends => Kind::Ends(None),
            Ending::Chains(to) => Kind::Ends(Some(to)),
            Ending::Parks if marks.is_some() => return Err(Refused::ContextRing),
            Ending::Parks if choices::RINGS == Rings::LongRunning => Kind::Ring,
            Ending::Parks => return Err(Refused::Ring),
            Ending::RunsOn => return Err(Refused::RunsOn { address: commands.address }),
        };
        let space = work.space;
        let queue = self.queues.entry(work.queue).or_insert_with(|| Queue {
            space,
            ordinary: None,
            next_point: 0,
            in_flight: VecDeque::new(),
            ring: None,
            ring_fence: None,
            ring_run: None,
            ring_banned_seen: false,
        });
        let length = u64::from(commands.length) * choices::COMMAND_LENGTH_UNIT;
        let run_of = |point: u64, chain: Option<u64>| Run {
            point,
            fence: work.fence,
            value: work.fence_value,
            card_writes_fence: true,
            marks: None,
            batch: commands.address,
            length,
            chain,
            sent: None,
            changes_before: 0,
            number: 0,
        };
        match kind {
            Kind::Ring => {
                let xe_queue = match queue.ring {
                    Some(xe_queue) => xe_queue,
                    None => {
                        let vm = self.ring_vm(space).map_err(|error| Refused::Xe(error.to_string()))?;
                        let made =
                            self.new_queue(vm, engine).map_err(|error| Refused::Xe(error.to_string()))?;
                        self.queues.get_mut(&work.queue).expect("made above").ring = Some(made);
                        made
                    }
                };
                // The queue's fence is due when the ring ends, which is when the guest's driver
                // stops it and waits for this value. The ring itself writes only a fence of the
                // driver's own. So the card is asked to write this one after the batch, if it is
                // mapped and aligned as xe wants. A long-running VM signals nothing else.
                let held = self.spaces.get(&space).ok_or(Refused::SpaceFailed)?;
                let fence_mapped = work.fence_gpu_address.is_multiple_of(plan::FENCE_ALIGNMENT)
                    && held.holding(work.fence_gpu_address, plan::FENCE_ALIGNMENT).is_some();
                let syncs = if fence_mapped {
                    vec![Sync::UserFence { address: work.fence_gpu_address, value: work.fence_value }]
                } else {
                    log::warn!(
                        "intel work: queue {:#x}'s fence is not mapped, so nothing will say when its ring ends",
                        work.queue
                    );
                    Vec::new()
                };
                let queue = self.queues.get_mut(&work.queue).expect("made above");
                queue.ring_fence = Some((work.fence, work.fence_value));
                Ok(Some(Prepared {
                    queue: work.queue,
                    xe_queue: Some(xe_queue),
                    batch: commands.address,
                    syncs,
                    run: None,
                    ring_run: Some(run_of(0, None)),
                }))
            }
            Kind::Ends(chain) => {
                let (xe_queue, done) = match queue.ordinary {
                    Some(made) => made,
                    None => {
                        let vm = self.spaces.get(&space).ok_or(Refused::SpaceFailed)?.vm;
                        let made =
                            self.make_ordinary(vm, engine).map_err(|error| Refused::Xe(error.to_string()))?;
                        self.queues.get_mut(&work.queue).expect("made above").ordinary = Some(made);
                        made
                    }
                };
                let queue = self.queues.get_mut(&work.queue).expect("made above");
                queue.next_point += 1;
                let point = queue.next_point;
                let held = self.spaces.get(&space).ok_or(Refused::SpaceFailed)?;
                let last_bind =
                    (held.bind_point > 0).then_some(Point { timeline: held.binds, point: held.bind_point });
                let mapped = |address: u64| {
                    address.is_multiple_of(plan::FENCE_ALIGNMENT)
                        && held.holding(address, plan::FENCE_ALIGNMENT).is_some()
                };
                let mut run = run_of(point, chain);
                let fence = match marks {
                    // A context's: the card writes the monitored fence the guest waits on, if it is
                    // mapped and aligned as xe wants, and the host the rest when the run has ended.
                    // One run takes one fence of the card's, and the guest waits on this one.
                    Some(marks) => {
                        let card_writes = marks.monitored.filter(|monitored| {
                            mapped(monitored.gpu_address) && self.card_may_raise(host, monitored)
                        });
                        // The host raises the monitored fence too, which changes nothing once the
                        // card has, and covers a run that never gets there.
                        run.marks =
                            Some(Marks { queue_fence: Some((work.fence, work.fence_value)), ..marks });
                        if let Some(Monitored { guest_address, value, .. }) = card_writes {
                            (run.fence, run.value) = (guest_address, value);
                        } else {
                            run.card_writes_fence = false;
                        }
                        card_writes.map(|monitored| (monitored.gpu_address, monitored.value))
                    }
                    // The card writes the fence where the guest watches it, if that is mapped and
                    // aligned as xe wants. Otherwise the host writes it when the run has ended.
                    None => {
                        mapped(work.fence_gpu_address).then_some((work.fence_gpu_address, work.fence_value))
                    }
                };
                let syncs = plan::exec_syncs(last_bind, fence, Point { timeline: done, point });
                Ok(Some(Prepared {
                    queue: work.queue,
                    xe_queue: Some(xe_queue),
                    batch: commands.address,
                    syncs,
                    run: Some(run),
                    ring_run: None,
                }))
            }
        }
    }

    /// Whether the card may write a monitored fence as a run's own: only to raise it, past what it
    /// holds and what the card is already on its way to write there. The host never lowers one.
    fn card_may_raise(&self, host: &dyn HostServices, monitored: &Monitored) -> bool {
        let holds = host.fence_value(monitored.guest_address).unwrap_or(u64::MAX);
        let in_flight = self.queues.values().flat_map(|queue| queue.in_flight.iter());
        let unsent = self.prepared.values().filter_map(|prepared| prepared.run.as_ref());
        let coming = in_flight
            .chain(unsent)
            .filter(|run| run.card_writes_fence && run.fence == monitored.guest_address)
            .map(|run| run.value)
            .max();
        monitored.value > holds && coming.is_none_or(|value| monitored.value > value)
    }

    /// An xe queue in a VM with the timeline its runs signal.
    fn make_ordinary(&mut self, vm: u32, engine: EngineInstance) -> std::io::Result<(u32, u32)> {
        let done = self.xe.create_syncobj()?;
        match self.new_queue(vm, engine) {
            Ok(queue) => Ok((queue, done)),
            Err(error) => {
                let _ = self.xe.destroy_syncobj(done);
                Err(error)
            }
        }
    }

    /// An xe queue for a guest's queue, ring or not. One on a render engine has its colour cache
    /// keyed as decided at the start, which is what the record told the guest's driver; the
    /// other engines draw nothing through a render target and xe keys none of theirs.
    ///
    /// A render queue xe won't key by binding table is not made without it: the guest's driver
    /// leaves out the flushes keying by index alone needs, so its draws would land in the wrong
    /// surfaces without a word. Its queue stops instead, which the guest is told.
    fn new_queue(&mut self, vm: u32, engine: EngineInstance) -> std::io::Result<u32> {
        self.room_for_queue()?;
        let keying = if engine.class == Engine::RENDER { self.render_keying } else { Keying::BindingIndex };
        self.xe.create_queue(vm, engine, keying).inspect_err(|error| {
            if keying == Keying::BindingTableAndIndex {
                log::warn!(
                    "intel work: xe refused a render queue with its colour cache keyed by binding table \
                     ({error}), and none is made without that: the guest's driver was told the cache is \
                     keyed so and leaves out the flushes that keying by index alone needs"
                );
            }
        })
    }

    /// How a batch ends, read from its last bytes where they lie: a buffer through the CPU's view
    /// of it, guest pages through the core.
    pub(super) fn ending(
        &mut self,
        host: &mut dyn HostServices,
        space: SpaceId,
        commands: CommandBuffer,
    ) -> Result<Ending, Refused> {
        let (address, length) = (commands.address, u64::from(commands.length) * choices::COMMAND_LENGTH_UNIT);
        let not_mapped = Refused::NotMapped { address, length };
        let held = self.spaces.get(&space).ok_or(Refused::SpaceFailed)?;
        if length == 0 {
            return Err(not_mapped);
        }
        if held.holding(address, length).is_none() {
            // Intel's Windows UMD occasionally reports a command length larger than the command
            // buffer's mapping; if the mapped span itself ends or chains cleanly, the GPU will
            // stop or jump before reaching the end.
            if let Some(mapped) = held.mapped_from(address).filter(|&mapped| length > mapped && mapped >= 4) {
                if let Some(found) = self.scan_end(host, space, address, mapped, MOST_RESCAN_BYTES) {
                    if matches!(found, Ending::Ends | Ending::Chains(_)) {
                        log::debug!(
                            "intel work: batch at {address:#x} claimed {length:#x} bytes, but {found:?} inside its {mapped:#x}-byte mapping"
                        );
                        return Ok(found);
                    }
                    log::warn!(
                        "intel work: batch at {address:#x} for {length:#x} bytes has {mapped:#x} bytes mapped, ending={found:?}"
                    );
                }
            } else {
                log::warn!(
                    "intel work: batch at {address:#x} for {length:#x} bytes has {:?} bytes mapped from {address:#x}",
                    held.mapped_from(address)
                );
            }
            return Err(not_mapped);
        }
        let tail_length = length.min(batch::ENDING_BYTES as u64) & !3;
        let skipped = length - tail_length;
        let tail =
            self.read_gpu(host, space, address + skipped, tail_length).map_err(|error| match error {
                ReadError::NotMapped => Refused::NotMapped { address, length },
                ReadError::Unreadable => Refused::Unreadable { address: address + skipped },
            })?;
        let found = batch::ending_at(&tail, address + skipped);
        if found == Ending::RunsOn
            && length > tail_length
            && let Some(full) = self.scan_end(host, space, address, length, MOST_RESCAN_BYTES)
            && full != Ending::RunsOn
        {
            return Ok(full);
        }
        if found == Ending::RunsOn {
            log::warn!("intel work: batch at {address:#x} ({length:#x} bytes) is not seen to end");
        }
        Ok(found)
    }

    /// Reads bytes of a space at a GPU address, all of which must lie in one mapping: of a buffer
    /// through the CPU's view of it, of guest pages through the core.
    pub(super) fn read_gpu(
        &mut self,
        host: &mut dyn HostServices,
        space: SpaceId,
        address: u64,
        length: u64,
    ) -> Result<Vec<u8>, ReadError> {
        let held = self.spaces.get(&space).ok_or(ReadError::NotMapped)?;
        let (memory, offset) = held.holding(address, length).ok_or(ReadError::NotMapped)?;
        let mut bytes = vec![0u8; usize::try_from(length).map_err(|_| ReadError::Unreadable)?];
        let in_buffer =
            matches!(self.blocks.get(&memory).map(|block| block.backing), Some(Backing::Buffer { .. }));
        let read = if in_buffer {
            self.cpu_view(memory).is_ok_and(|view| view.read(offset, &mut bytes))
        } else {
            host.read_guest_span(space, address, &mut bytes) == Some(bytes.len())
        };
        if read { Ok(bytes) } else { Err(ReadError::Unreadable) }
    }

    /// Sends prepared work. A refusal for now keeps it for the next ring of the same doorbell.
    pub fn ring_doorbell(&mut self, doorbell: u64) -> Result<Doorbell, BackendError> {
        let Some(prepared) = self.prepared.get(&doorbell) else {
            return Err(BackendError::new("a doorbell for work that isn't prepared"));
        };
        let Some(space) = self.queues.get(&prepared.queue).map(|queue| queue.space) else {
            self.prepared.remove(&doorbell);
            return Err(BackendError::new("a doorbell for a queue that has gone"));
        };
        let Some(xe_queue) = prepared.xe_queue else {
            // Nothing to send: it waits behind the runs before it.
            let prepared = self.prepared.remove(&doorbell).expect("found above");
            let queue = self.queues.get_mut(&prepared.queue).expect("found above");
            queue.in_flight.extend(prepared.run);
            // It ends with the last run before it, which is what to be woken for.
            let last_run = queue.in_flight.iter().rev().map(|run| run.point).find(|&point| point != 0);
            match (queue.ordinary, last_run) {
                (Some((_, done)), Some(point)) => self.wake_at(done, point),
                _ => self.look_soon(),
            }
            return Ok(Doorbell::Rung);
        };
        // A ring's VM signals nothing, so its binds are waited for here rather than by xe.
        if prepared.run.is_none() {
            let ring = self.spaces.get(&space).and_then(|space| space.ring.as_ref());
            if ring.is_some_and(|ring| !ring.binds_in_place()) {
                return Ok(Doorbell::NotYet);
            }
        }
        let attempted = prepared.run.or(prepared.ring_run);
        let mut sent = self.xe.exec(xe_queue, prepared.batch, &prepared.syncs);
        // A ring that xe won't take with a fence still runs without one. Its end then goes
        // unsaid, which is better than no ring.
        let refused = sent.as_ref().is_err_and(|error| plan::exec_verdict(error) == ExecVerdict::Failed);
        if refused && prepared.ring_run.is_some() && !prepared.syncs.is_empty() {
            log::warn!(
                "intel work: xe refused a ring with a fence ({}), so it is sent with none",
                sent.as_ref().expect_err("just seen")
            );
            sent = self.xe.exec(xe_queue, prepared.batch, &[]);
        }
        match sent.as_ref().map_err(plan::exec_verdict) {
            Ok(()) => {
                let prepared = self.prepared.remove(&doorbell).expect("found above");
                let changes_before = self.spaces.get(&space).map_or(0, |held| held.changes_made);
                if let Some(queue) = self.queues.get_mut(&prepared.queue) {
                    if prepared.run.is_some() {
                        self.runs_sent += 1;
                    }
                    let number = self.runs_sent;
                    let stamped =
                        |run: Run| Run { sent: Some(Instant::now()), changes_before, number, ..run };
                    let wake = prepared.run.filter(Run::host_finishes).zip(queue.ordinary);
                    if let Some(run) = prepared.run {
                        queue.in_flight.push_back(stamped(run));
                    }
                    if let Some((run, (_, done))) = wake {
                        self.wake_at(done, run.point);
                    }
                    let queue = self.queues.get_mut(&prepared.queue).expect("found above");
                    if let Some(run) = prepared.ring_run {
                        queue.ring_run = Some(stamped(run));
                        queue.ring_banned_seen = false;
                        return Ok(Doorbell::RungToStay);
                    }
                }
                Ok(Doorbell::Rung)
            }
            Err(ExecVerdict::NotYet) => Ok(Doorbell::NotYet),
            Err(verdict) => {
                let error = sent.expect_err("matched as an error");
                let gone = self.prepared.remove(&doorbell);
                let prepared_queue = gone.as_ref().map_or(0, |prepared| prepared.queue);
                // Nothing of it will run, so a context's marks are written now.
                if let Some(marks) = gone.and_then(|prepared| prepared.run).and_then(|run| run.marks) {
                    // The core writes the queue's own fence for work that never ran.
                    let marks = Marks { queue_fence: None, ..marks };
                    self.left_marks.push((space, prepared_queue, marks, "after xe refused its run"));
                }
                if verdict == ExecVerdict::Lost {
                    self.explain_cancel(prepared_queue, space, attempted);
                    self.fail_space(
                        space,
                        "xe cancelled a submission, as it does once a queue is reset or banned",
                    );
                } else {
                    log::error!(
                        "intel work: xe refused a submission, which is this backend's fault: {error}"
                    );
                }
                Err(BackendError::new(format!("xe refused the submission: {error}")))
            }
        }
    }

    /// Looks at runs on the card for ones xe ended early: it stands in at the fence of each, and a
    /// queue xe banned takes its whole process's work with it.
    pub fn poll(&mut self, host: &mut dyn HostServices, now: Instant) {
        if self.needs_polling() {
            self.finish_ended_runs(host, now);
        }
        self.write_left_marks(host);
        if self
            .last_look
            .is_some_and(|last| now.saturating_duration_since(last) < choices::LOOK_AT_RUNS_EVERY)
        {
            return;
        }
        self.last_look = Some(now);
        let ids: Vec<u32> = self.queues.keys().copied().collect();
        for id in ids {
            self.look_at_runs(host, id, now);
            self.look_at_ring(host, id, now);
        }
    }

    pub(super) fn look_at_runs(&mut self, host: &mut dyn HostServices, id: u32, now: Instant) {
        let Some(queue) = self.queues.get_mut(&id) else { return };
        let Some((xe_queue, done)) = queue.ordinary else { return };
        let space = queue.space;
        let mut ended = Vec::new();
        while let Some(run) = queue.in_flight.front().copied() {
            // A context's submission that ran nothing waits only for the runs before it.
            let reached = run.point == 0
                || self.xe.point_reached(done, run.point, Duration::ZERO).unwrap_or_else(|error| {
                    log::warn!("intel work: queue {id:#x}: asking xe whether a run ended failed: {error}");
                    false
                });
            if !reached {
                break;
            }
            queue.in_flight.pop_front();
            ended.push(run);
        }
        // The first run that ended without its fence, which is the one xe gave up on, and how many
        // after it were lost with it. A run whose fence the host writes was cut short if xe banned
        // its queue.
        let mut cut_short: Option<Run> = None;
        let mut lost_with_it = 0;
        for run in ended {
            let lost = if run.card_writes_fence {
                stand_in(host, id, run.fence, run.value)
            } else {
                run.point != 0 && self.xe.queue_banned(xe_queue).unwrap_or(true)
            };
            if lost {
                match cut_short {
                    None => cut_short = Some(run),
                    Some(_) => lost_with_it += 1,
                }
            }
            if let Some(marks) = run.marks {
                let when = if run.point == 0 { "after the runs before it" } else { "after its run" };
                self.write_marks(host, space, id, &marks, when);
            }
        }
        // A run that ended without its fence was cut short. Whether the queue was banned for it
        // decides if the process goes on; a question xe won't answer counts as banned, as in Mesa.
        if let Some(run) = cut_short
            && self.xe.queue_banned(xe_queue).unwrap_or(true)
        {
            let behind = self.queues.get(&id).map_or(0, |queue| queue.in_flight.len());
            let lines = self.ban_lines(host, id, &run, lost_with_it, behind, now);
            for line in lines {
                log::warn!("{line}");
            }
            self.fail_space(space, "xe banned one of its queues after a hang or a fault");
        }
    }

    fn look_at_ring(&mut self, host: &mut dyn HostServices, id: u32, now: Instant) {
        let Some(queue) = self.queues.get(&id) else { return };
        let (Some(xe_queue), space) = (queue.ring, queue.space) else { return };
        if queue.ring_banned_seen || !self.xe.queue_banned(xe_queue).unwrap_or(false) {
            return;
        }
        let (fence, run) = (queue.ring_fence, queue.ring_run);
        if let Some(queue) = self.queues.get_mut(&id) {
            queue.ring_banned_seen = true;
        }
        if let Some((fence, value)) = fence {
            stand_in(host, id, fence, value);
        }
        if let Some(run) = run {
            let lines = self.ban_lines(host, id, &run, 0, 0, now);
            for line in lines {
                log::warn!("{line}");
            }
        }
        self.fail_space(space, "xe banned the queue its ring ran on");
    }

    /// Destroys what backs a queue. Work prepared for it and not yet sent goes with it.
    pub fn close_queue(&mut self, queue: u32) {
        let mut doorbells: Vec<u64> = self
            .prepared
            .iter()
            .filter(|(_, prepared)| prepared.queue == queue)
            .map(|(&doorbell, _)| doorbell)
            .collect();
        // Doorbells count up, so this is the order the work came in.
        doorbells.sort_unstable();
        let unsent: Vec<Prepared> =
            doorbells.iter().filter_map(|doorbell| self.prepared.remove(doorbell)).collect();
        let Some(gone) = self.queues.remove(&queue) else { return };
        // A context's marks still to come are written, in order, as nothing will run now. The
        // queue's own fence goes back to the core with it, so it is left alone.
        let runs = gone.in_flight.iter().copied().chain(unsent.iter().filter_map(|prepared| prepared.run));
        for marks in runs.filter_map(|run| run.marks) {
            let marks = Marks { queue_fence: None, ..marks };
            self.left_marks.push((gone.space, queue, marks, "as its queue went"));
        }
        let (ordinary, done) = gone.ordinary.unzip();
        for xe_queue in [ordinary, gone.ring].into_iter().flatten() {
            if let Err(error) = self.xe.destroy_queue(xe_queue) {
                log::warn!("intel work: destroying queue {queue:#x}'s xe queue failed: {error}");
            }
        }
        // xe ends a destroyed queue's runs in its own time, and its timeline says when.
        let sent = gone.in_flight.iter().filter(|run| run.point != 0);
        let oldest = sent.clone().map(|run| run.number).min();
        let last = sent.map(|run| run.point).max();
        if let (Some(done), Some(number), Some(point)) = (done, oldest, last) {
            self.closing.push(Closing { queue, done, point, number });
        } else if let Some(done) = done {
            self.destroy_timeline(queue, done);
        }
    }

    fn destroy_timeline(&mut self, queue: u32, done: u32) {
        if let Err(error) = self.xe.destroy_syncobj(done) {
            log::warn!("intel work: destroying queue {queue:#x}'s sync object failed: {error}");
        }
    }

    /// How many runs have gone to the card, for [`Self::runs_ended`].
    pub fn runs_sent(&self) -> u64 {
        self.runs_sent
    }

    /// How many runs, from the first, xe's timelines say have all ended, those of queues that went
    /// or failed included. A ring's run, which never ends, isn't counted.
    pub fn runs_ended(&mut self) -> u64 {
        let mut oldest: Option<u64> = None;
        let mut note = |number: u64| oldest = Some(oldest.map_or(number, |oldest| oldest.min(number)));
        for queue in self.queues.values() {
            let Some((_, done)) = queue.ordinary else { continue };
            // A queue's runs end in order, so the first that hasn't is the oldest.
            let unended = queue
                .in_flight
                .iter()
                .filter(|run| run.point != 0)
                .find(|run| !self.xe.point_reached(done, run.point, Duration::ZERO).unwrap_or(true));
            if let Some(run) = unended {
                note(run.number);
            }
        }
        let mut ended = Vec::new();
        for (index, closing) in self.closing.iter().enumerate() {
            if self.xe.point_reached(closing.done, closing.point, Duration::ZERO).unwrap_or(true) {
                ended.push(index);
            } else {
                note(closing.number);
            }
        }
        for index in ended.into_iter().rev() {
            let closing = self.closing.swap_remove(index);
            self.destroy_timeline(closing.queue, closing.done);
        }
        oldest.map_or(self.runs_sent, |number| number - 1)
    }

    /// Whether prepared work sends anything to the card when its doorbell rings. A context's
    /// submission that runs nothing but waits for the runs before it sends nothing.
    pub fn sends(&self, doorbell: u64) -> bool {
        self.prepared.get(&doorbell).is_some_and(|prepared| prepared.xe_queue.is_some())
    }

    pub fn live_queues(&self) -> usize {
        self.queues.len()
    }
}

/// Writes a fence the card never wrote, for a run that will never get there. Says whether it had to.
fn stand_in(host: &mut dyn HostServices, queue: u32, fence: u64, value: u64) -> bool {
    match host.fence_value(fence) {
        Ok(reached) if reached >= value => false,
        Ok(_) => {
            log::warn!(
                "intel work: queue {queue:#x}: xe ended a run before fence value {value:#x} was written, so \
                 the host writes it"
            );
            if let Err(error) = host.write_u64(fence, value) {
                log::warn!("intel work: standing in for a lost run: {error}");
            }
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
#[path = "queues_tests.rs"]
mod tests;
