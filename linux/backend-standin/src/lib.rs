//! A pretend GPU, for tests only.
//!
//! It keeps the books a real driver would and refuses what a real driver refuses, so that a mistake
//! in the core shows up as a failed call. Its private data format exists only here:
//!
//! | Bytes | Meaning |
//! |-------|---------|
//! | 0..8  | allocation size, or 4096 if the data is shorter |
//! | 8..12 | surface width, or no surface if zero |
//! | 12..16 | surface height |
//! | 16    | nonzero asks for the GPU's cache |

// Linux only, as the backend it stands in for is. Other systems get an empty crate.
#![cfg(target_os = "linux")]

mod memory;
mod random_messages;

use guesthouse_backend::{
    AdapterFacts, AddressRanges, AllocationShape, Backend, BackendError, CardLabel, CommandBuffer, Doorbell,
    DriverFound, DriverSurvey, FilePages, FileRange, GpuClock, GpuRange, GuestBooks, HostServices,
    MapRequest, MemoryId, MemoryKind, PciCard, RangeView, Refusal, RegistryName, RegistryValue, RingTiling,
    Setup, SlotCopy, SpaceId, StagingCopy, StagingStart, StandardSurface, Status, SurfaceShape, UnmapRequest,
    VendorQuery, Work, WorkStart,
};
pub use memory::SparseMemory;
pub use random_messages::RandomMessages;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::fd::{OwnedFd, RawFd};
use std::time::{Duration, Instant};

const STAND_IN_VENDOR: u16 = 0xFFFE;
const DEFAULT_SIZE: u64 = 4096;
/// A query only the stand-in's "vendor" answers, to test that the vendor is asked first.
pub const VENDOR_ONLY_QUERY: u32 = 0;
pub const VENDOR_ANSWER: &[u8] = b"stand-in answer";
pub const REGISTRY_NAME: &str = "standinvalue";
pub const DRIVER_STORE: &str = "C:\\stand-in";
const NODE_COUNT: u32 = 8;
/// A node the stand-in has no channel for, to test that a context there is refused.
pub const NODE_WITHOUT_CHANNEL: u32 = 7;
const COLOUR_8_BIT: u32 = 7;
const FORMAT_32_BIT: u32 = 21;
const EXPORTED_FILE: &str = "/dev/null";
const BYTES_PER_PIXEL: u32 = 4;
/// The stand-in's word for a surface of wide pixels, for testing what depends on them.
pub const WIDE_COLOUR: u32 = 0x29;
const WIDE_PIXEL_BYTES: u32 = 8;

/// See the crate documentation.
#[derive(Debug)]
pub struct StandIn {
    facts: AdapterFacts,
    next_id: u64,
    live_memory: HashSet<MemoryId>,
    spaces: HashMap<SpaceId, Space>,
    /// Set to make the next video memory allocation fail.
    pub fail_next_allocation: bool,
    /// Refuses the guest's pages once, as a card out of address space or pins would.
    pub fail_next_adoption: bool,
    /// The bytes the card has left, if it's to refuse what doesn't fit. Freed memory comes back to it.
    pub video_room: Option<u64>,
    video_sizes: HashMap<MemoryId, u64>,
    /// For each video memory allocation, in order, the space the core said would use it alone.
    pub allocated_for: Vec<Option<SpaceId>>,
    /// Memory made in system memory for allocations the card had no room for, when it may be.
    pub spill_allowed: bool,
    /// Whether the core moves a paused guest's memory itself, as on NVIDIA.
    pub moves_by_copy: bool,
    pub spilled: Vec<MemoryId>,
    /// What the card says it has free, if it says.
    pub card_free: Option<u64>,
    /// The nanoseconds each space's work has run on each node, if the card keeps count.
    pub engine_times: Option<HashMap<(SpaceId, u32), u64>>,
    /// The driver exposes one shared counter for each engine.
    pub engine_totals_only: bool,
    /// Set to make the next mapping fail.
    pub fail_next_map: bool,
    /// Whether submissions go to the pretend GPU. If not, they finish at once.
    pub run_work: bool,
    /// Whether the pretend GPU runs a submission to the end before answering, so none is left
    /// running. Only counts with `run_work`.
    pub run_work_at_once: bool,
    pub doorbells: Vec<(u32, u64)>,
    pub closed_queues: Vec<u32>,
    /// The driver protection of every mapping made, with its address, in order.
    pub mapped_protections: Vec<(u64, u64)>,
    /// Each address mapped, in order, and whether the card may cache what it reads there.
    pub mapped_cached: Vec<(u64, bool)>,
    /// How many maps to come are refused.
    pub refused_maps: u32,
    /// Set to say that any two different driver protection values need different mappings.
    pub protections_differ: bool,
    /// Whether ranges can be put in the zero state, as AMD's can. On by default.
    pub zero_pages: bool,
    pub preserved: Vec<(MemoryId, MemoryId, u64)>,
    /// Fail a copy before its destination is safe to publish.
    pub fail_next_preserve: bool,
    /// Set to say that video memory nothing has written reads as zero.
    pub new_memory_is_zero: bool,
    pub copies: Vec<StagingCopy>,
    pub slot_copies: Vec<SlotCopy>,
    /// Copies that would have gone past what's mapped at their addresses, as an engine would run them.
    pub copies_past_their_memory: Vec<String>,
    /// Slot copies end in this. A test sets it to see a copy fail.
    pub slot_copy_status: Status,
    /// What each block of memory starts with, for a test to fill in.
    pub memory_starts: HashMap<MemoryId, Vec<u8>>,
    /// Set to make every export fail.
    pub refuse_exports: bool,
    /// Memory whose exports fail, as a card's may for some memory and not the rest.
    pub refused_exports: HashSet<MemoryId>,
    /// What [`Backend::describe_allocation`] says of `cpu_in_video` for every allocation.
    pub cpu_in_video: bool,
    /// Memory adopted from host pages: its size, and the file's ranges when it came with its file.
    pub adopted: Vec<(u64, Option<Vec<FileRange>>)>,
    /// The memory of those that every space maps, which a real backend gives each space its own of.
    pub adopted_for_every_space: Vec<MemoryId>,
    /// The tiles a viewer's frames can be laid out in, for a test to set. `None` is a card with none.
    pub ring_tiling: Option<RingTiling>,
    /// Set to refuse every allocation's, context's and queue's private data, as a vendor's driver
    /// would refuse data it can't read.
    pub refuse_private_data: bool,
    /// The rate the timestamp clock ticks at, for a test of a card whose counter is not in
    /// nanoseconds. `None` keeps the trait's nanosecond clock.
    pub timestamp_hertz: Option<u64>,
    /// Set to describe the guest kernel's own surfaces in this private data, as a vendor whose
    /// user-mode driver reads them does.
    pub standard_data: Option<Vec<u8>>,
    /// Set to lay those surfaces out this way, as a vendor whose drivers tile them does.
    pub standard_shape: Option<AllocationShape>,
    /// Set to make every doorbell fail, as a submission call can.
    pub fail_rings: bool,
    /// Addresses taken through [`HostServices`] by the first submission.
    pub channel_address: Option<u64>,
    /// Copies stay under way until a test sets `copy_done`.
    pub slow_copies: bool,
    /// Copies into a viewer's slots finish at once, even with `slow_copies`.
    pub quick_slot_copies: bool,
    pub copy_done: bool,
    /// Memory released while a copy the test let end with `copy_done` was still unseen by the
    /// core: memory a real copy engine might still be writing.
    pub freed_during_copy: usize,
    /// Takes copies before their frame is done, as a card that holds the copy until then does.
    pub copies_after_work: bool,
    /// The fences each copy taken that way was held behind.
    pub copied_after: Vec<Vec<(u64, u64)>>,
    pub work_per_submission: u32,
    pub unfinished_limit: Option<u64>,
    /// How long work may take before its queue is given up, when the core's own time isn't wanted.
    pub work_patience: Option<Duration>,
    /// Says work is on the GPU that only polling notices: see [`Backend::needs_polling`].
    pub needs_polling: bool,
    /// How often the core polled the work, and how often it said the GPU woke the daemon.
    pub work_polls: u32,
    pub wakes: u32,
    /// What [`Backend::wake_descriptor`] offers, as a number and not a file, so a test can offer one
    /// that is closed.
    pub wake_descriptor: Option<RawFd>,
    /// The file a wake is read off, as a real backend empties its eventfd. It must not block.
    pub wake_source: Option<File>,
    /// Fences only a wake writes, by guest physical address: work the host has to finish.
    pub finished_when_woken: Vec<(u64, u64)>,
    /// How many submissions to come are answered with no room, as a driver refusing one for now.
    pub busy_starts: u32,
    /// How many doorbells to come are refused for now, as a driver refusing a submission call.
    pub refused_rings: u32,
    /// A time the next doorbell is refused until, once, as a backend that knows when work may run.
    pub ring_not_before: Option<Instant>,
    /// Work rung in runs until the guest ends it.
    pub work_stays: bool,
    /// The commands the last submission named, as the core passed them on.
    pub last_commands: Option<CommandBuffer>,
    /// Stands in for a backend whose display driver slots may lie in the guest's own pages.
    pub slots_in_guest_pages: bool,
    /// Set to be given the commands a context's submission names.
    pub context_commands: bool,
    /// Spaces whose work the pretend driver saw fault, handed to the core one at a time.
    pub faults: std::collections::VecDeque<SpaceId>,
    /// How many times video memory release and restore were asked while paused, the last RAM budget
    /// passed in, and how many bytes a release reports having moved off the card.
    pub release_calls: u32,
    pub restore_calls: u32,
    pub last_ram_budget: Option<u64>,
    /// What is still on the card for a pause to move off it, and how much of it goes in one step.
    pub release_bytes: u64,
    pub release_step: u64,
    /// A monitored fence's GPU address each submission asks the host about, and what the last
    /// answer was.
    pub ask_monitored: Option<u64>,
    pub monitored_found: Option<Option<u64>>,
    /// Runs rung that end, as a card's driver counts them.
    pub runs_sent: u64,
    /// How many of those the driver says have ended, or `None` for all of them.
    pub runs_ended: Option<u64>,
}

#[derive(Debug, Default)]
struct Space {
    ranges: Vec<GpuRange>,
    /// Address to length.
    mappings: BTreeMap<u64, u64>,
    /// What is in the zero state, which memory mapped on top takes out.
    zero: AddressRanges,
}

impl Space {
    fn overlaps(&self, address: u64, length: u64) -> bool {
        let before = self.mappings.range(..address.saturating_add(length)).next_back();
        before.is_some_and(|(&start, &size)| start.saturating_add(size) > address)
    }
}

/// What a copy touches on one side, in bytes across and rows down.
#[derive(Debug, Clone, Copy)]
struct Touched {
    left: i128,
    top: i128,
    width: i128,
    count: i128,
}

impl StandIn {
    pub fn new() -> Self {
        let card = PciCard { vendor: STAND_IN_VENDOR, device: 1, revision: 1 };
        let facts = AdapterFacts {
            card,
            name: "Stand-in GPU".into(),
            video_memory: 8 << 30,
            gtt_memory: 0,
            bar_size: 8 << 30,
            node_count: NODE_COUNT,
            engines: guesthouse_backend::AdapterEngines::all(),
            guest_driver_version: 0,
        };
        Self::with_facts(facts)
    }

    pub fn with_facts(facts: AdapterFacts) -> Self {
        Self {
            facts,
            next_id: 1,
            live_memory: HashSet::new(),
            spaces: HashMap::new(),
            fail_next_allocation: false,
            fail_next_adoption: false,
            video_room: None,
            video_sizes: HashMap::new(),
            allocated_for: Vec::new(),
            spill_allowed: false,
            moves_by_copy: false,
            spilled: Vec::new(),
            card_free: None,
            engine_times: None,
            engine_totals_only: false,
            fail_next_map: false,
            run_work: false,
            run_work_at_once: false,
            doorbells: Vec::new(),
            closed_queues: Vec::new(),
            mapped_protections: Vec::new(),
            mapped_cached: Vec::new(),
            refused_maps: 0,
            protections_differ: false,
            zero_pages: true,
            preserved: Vec::new(),
            fail_next_preserve: false,
            new_memory_is_zero: false,
            copies: Vec::new(),
            slot_copies: Vec::new(),
            copies_past_their_memory: Vec::new(),
            slot_copy_status: Status::SUCCESS,
            memory_starts: HashMap::new(),
            refuse_exports: false,
            refused_exports: HashSet::new(),
            cpu_in_video: false,
            adopted: Vec::new(),
            adopted_for_every_space: Vec::new(),
            ring_tiling: None,
            refuse_private_data: false,
            timestamp_hertz: None,
            standard_data: None,
            standard_shape: None,
            fail_rings: false,
            channel_address: None,
            slow_copies: false,
            quick_slot_copies: false,
            copy_done: false,
            freed_during_copy: 0,
            copies_after_work: false,
            copied_after: Vec::new(),
            work_per_submission: 1,
            unfinished_limit: None,
            work_patience: None,
            needs_polling: false,
            work_polls: 0,
            wakes: 0,
            wake_descriptor: None,
            wake_source: None,
            finished_when_woken: Vec::new(),
            busy_starts: 0,
            refused_rings: 0,
            ring_not_before: None,
            work_stays: false,
            last_commands: None,
            slots_in_guest_pages: false,
            context_commands: false,
            faults: std::collections::VecDeque::new(),
            release_calls: 0,
            restore_calls: 0,
            last_ram_budget: None,
            release_bytes: 0,
            release_step: u64::MAX,
            ask_monitored: None,
            runs_sent: 0,
            runs_ended: None,
            monitored_found: None,
        }
    }

    pub fn live_memory_blocks(&self) -> usize {
        self.live_memory.len()
    }

    pub fn live_address_spaces(&self) -> usize {
        self.spaces.len()
    }

    /// Mappings in every address space.
    pub fn mapping_count(&self) -> usize {
        self.spaces.values().map(|space| space.mappings.len()).sum()
    }

    /// Whether rows of a surface at an address stay inside the mapping there.
    fn rows_are_mapped(&self, space: SpaceId, address: u64, surface: &SurfaceShape, rows: &Touched) -> bool {
        let Some(&mapped) = self.spaces.get(&space).and_then(|space| space.mappings.get(&address)) else {
            return false;
        };
        let pitch = i128::from(surface.pitch);
        let end = (rows.top + rows.count.max(1) - 1) * pitch + rows.left + rows.width;
        rows.left + rows.width <= pitch && end <= i128::from(mapped)
    }

    /// What's mapped at an address, for a test to compare a copy with.
    /// Video memory of `size` bytes, unless a test said to fail the next one.
    fn video_memory(&mut self, size: u64) -> Result<(MemoryId, u64), BackendError> {
        if std::mem::take(&mut self.fail_next_allocation) {
            return Err(BackendError::new("the stand-in was told to fail"));
        }
        if let Some(room) = &mut self.video_room {
            *room = room.checked_sub(size).ok_or_else(|| BackendError::new("the card has no room"))?;
        }
        let memory = self.new_memory();
        self.video_sizes.insert(memory, size);
        Ok((memory, size))
    }

    /// What a space has in the zero state, as (start, end).
    pub fn zero_pieces(&self, space: SpaceId) -> Vec<(u64, u64)> {
        self.spaces.get(&space).map_or_else(Vec::new, |space| space.zero.pieces().collect())
    }

    pub fn mapped_length(&self, space: SpaceId, address: u64) -> Option<u64> {
        self.spaces.get(&space)?.mappings.get(&address).copied()
    }

    /// A tiled surface's sums are left to the test, so that they aren't checked against themselves.
    fn source_is_mapped(&self, space: SpaceId, address: u64, surface: &SurfaceShape, rows: &Touched) -> bool {
        surface.tiling.is_some() || self.rows_are_mapped(space, address, surface, rows)
    }

    /// The same goes for a tiled target.
    fn target_is_mapped(&self, space: SpaceId, address: u64, surface: &SurfaceShape, rows: &Touched) -> bool {
        surface.tiling.is_some() || self.rows_are_mapped(space, address, surface, rows)
    }

    fn note_staging_copy(&mut self, copy: &StagingCopy) {
        let pixel = i128::from(self.copy_pixel_bytes(&copy.source));
        let width = (i128::from(copy.right) - i128::from(copy.left)) * pixel;
        let count = i128::from(copy.bottom) - i128::from(copy.top);
        let read = Touched { left: i128::from(copy.left) * pixel, top: i128::from(copy.top), width, count };
        let written =
            Touched { left: i128::from(copy.target_left) * pixel, top: i128::from(copy.target_top), ..read };
        if !self.source_is_mapped(copy.own_space, copy.source_address, &copy.source, &read)
            || !self.target_is_mapped(copy.own_space, copy.target_address, &copy.target, &written)
        {
            self.copies_past_their_memory.push(format!("{copy:?}"));
        }
    }

    fn note_slot_copy(&mut self, copy: &SlotCopy) {
        let width = i128::from(copy.width) * i128::from(BYTES_PER_PIXEL);
        let read = Touched { left: 0, top: 0, width, count: i128::from(copy.height) };
        let slot = SurfaceShape { pitch: copy.slot_pitch, tiling: None, ..copy.source };
        if !self.source_is_mapped(copy.own_space, copy.source_address, &copy.source, &read)
            || !self.rows_are_mapped(copy.own_space, copy.slot_address, &slot, &read)
        {
            self.copies_past_their_memory.push(format!("{copy:?}"));
        }
    }

    fn new_memory(&mut self) -> MemoryId {
        let memory = MemoryId(self.next_id);
        self.next_id += 1;
        self.live_memory.insert(memory);
        memory
    }
}

impl Default for StandIn {
    fn default() -> Self {
        Self::new()
    }
}

/// Where private data can state a pitch. Zero means rows with no padding.
const PITCH_FIELD: usize = 20;
/// Where private data can ask for tiling, as one more than the log2 of the block height. Zero means
/// rows in order.
const TILING_FIELD: usize = 24;
/// Where private data can state a colour word. Zero means the usual one.
const COLOUR_FIELD: usize = 28;
/// Where private data can ask for memory of a kind of its own. Zero means plain.
const KIND_FIELD: usize = 32;
/// Where a view's kind goes in the driver protection value this pretend vendor maps with.
pub const VIEW_KIND_SHIFT: u32 = 8;
/// The narrowest and shortest block of a pretend tiled surface, and the tallest log2 there is.
const TILE_WIDTH: u64 = 64;
const TILE_ROWS: u64 = 8;
const MOST_TILING: u32 = 5;
const TILED_CORNER_LIMIT: u64 = 1 << 16;

fn field(private: &[u8], at: usize) -> u32 {
    private.get(at..at + 4).map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().expect("four bytes")))
}

impl Backend for StandIn {
    fn supports(card: &PciCard) -> bool {
        card.vendor == STAND_IN_VENDOR
    }

    fn survey(setup: &Setup) -> Result<DriverSurvey, Refusal> {
        let found = |version: String, branch: &str| DriverFound { version, branch: branch.into() };
        Ok(DriverSurvey {
            host: found("1.0".into(), &setup.guest_branch),
            guest: found(setup.guest_driver_version.to_string(), &setup.guest_branch),
            host_branch_known: true,
            guest_branch_known: true,
            host_version_tested: true,
            mixed_branches_tested: false,
            card: CardLabel::Tested,
        })
    }

    fn open(setup: &Setup, _survey: &DriverSurvey) -> Result<Self, Refusal> {
        let mut stand_in = Self::new();
        stand_in.facts.guest_driver_version = setup.guest_driver_version.packed();
        Ok(stand_in)
    }

    fn facts(&self) -> &AdapterFacts {
        &self.facts
    }

    fn allocate_video_memory(
        &mut self,
        size: u64,
        _kind: MemoryKind,
    ) -> Result<(MemoryId, u64), BackendError> {
        self.allocated_for.push(None);
        self.video_memory(size)
    }

    fn allocate_video_memory_in(
        &mut self,
        size: u64,
        _kind: MemoryKind,
        space: SpaceId,
    ) -> Result<(MemoryId, u64), BackendError> {
        self.allocated_for.push(Some(space));
        self.video_memory(size)
    }

    fn allocate_spill_memory(
        &mut self,
        size: u64,
        _kind: MemoryKind,
    ) -> Result<(MemoryId, u64), BackendError> {
        if !self.spill_allowed {
            return Err(BackendError::new("the stand-in has no spill"));
        }
        let memory = self.new_memory();
        self.spilled.push(memory);
        Ok((memory, size))
    }

    fn card_memory_free(&self) -> Option<u64> {
        self.card_free
    }

    fn engine_time(&mut self, space: Option<SpaceId>, node: u32) -> Option<u64> {
        if self.engine_totals_only && space.is_some() {
            return None;
        }
        let times = self.engine_times.as_ref()?.iter();
        let asked = times.filter(|((of, on), _)| *on == node && space.is_none_or(|space| space == *of));
        Some(asked.map(|(_, time)| *time).sum())
    }

    fn adopt_host_pages(&mut self, _host_address: u64, size: u64) -> Result<MemoryId, BackendError> {
        if std::mem::take(&mut self.fail_next_adoption) {
            return Err(BackendError::new("the stand-in was told to refuse these pages"));
        }
        self.adopted.push((size, None));
        Ok(self.new_memory())
    }

    fn adopt_file_pages(
        &mut self,
        _host_address: u64,
        size: u64,
        pages: &FilePages<'_>,
    ) -> Result<MemoryId, BackendError> {
        if std::mem::take(&mut self.fail_next_adoption) {
            return Err(BackendError::new("the stand-in was told to refuse these pages"));
        }
        self.adopted.push((size, Some(pages.ranges.clone())));
        Ok(self.new_memory())
    }

    fn adopt_file_pages_for_every_space(
        &mut self,
        host_address: u64,
        size: u64,
        pages: &FilePages<'_>,
    ) -> Result<MemoryId, BackendError> {
        let memory = self.adopt_file_pages(host_address, size, pages)?;
        self.adopted_for_every_space.push(memory);
        Ok(memory)
    }

    fn release_memory(&mut self, memory: MemoryId) {
        assert!(self.live_memory.remove(&memory), "{memory:?} was freed twice or never made");
        if let (Some(size), Some(room)) = (self.video_sizes.remove(&memory), &mut self.video_room) {
            *room += size;
        }
        self.freed_during_copy += usize::from(self.copy_done);
    }

    fn release_video_memory(&mut self, host_ram_budget: u64) -> u64 {
        self.release_calls += 1;
        self.last_ram_budget = Some(host_ram_budget);
        let moved = self.release_bytes.min(self.release_step).min(host_ram_budget);
        self.release_bytes -= moved;
        moved
    }

    fn pause_moves_by_copy(&self) -> bool {
        self.moves_by_copy
    }

    fn restore_video_memory(&mut self) {
        self.restore_calls += 1;
    }

    fn new_video_memory_is_zero(&self) -> bool {
        self.new_memory_is_zero
    }

    fn runs_context_commands(&self) -> bool {
        self.context_commands
    }

    fn preserve_contents(
        &mut self,
        _host: &mut dyn HostServices,
        _own_space: SpaceId,
        from: MemoryId,
        to: MemoryId,
        size: u64,
    ) -> Result<(), BackendError> {
        if std::mem::take(&mut self.fail_next_preserve) {
            return Err(BackendError::new("the copy did not finish"));
        }
        self.preserved.push((from, to, size));
        Ok(())
    }

    fn slots_may_be_guest_pages(&self) -> bool {
        self.slots_in_guest_pages
    }

    fn create_address_space(&mut self, ranges: &[GpuRange]) -> Result<SpaceId, BackendError> {
        let space = SpaceId(self.next_id);
        self.next_id += 1;
        self.spaces.insert(
            space,
            Space { ranges: ranges.to_vec(), mappings: BTreeMap::new(), zero: AddressRanges::default() },
        );
        Ok(space)
    }

    fn destroy_address_space(&mut self, space: SpaceId) {
        assert!(self.spaces.remove(&space).is_some(), "{space:?} was destroyed twice");
    }

    fn maps_differently(&self, first: u64, second: u64) -> bool {
        self.protections_differ && first != second
    }

    fn map(&mut self, request: &MapRequest) -> Result<(), BackendError> {
        assert!(self.live_memory.contains(&request.memory), "mapping memory that does not exist");
        if std::mem::take(&mut self.fail_next_map) {
            return Err(BackendError::new("told to fail"));
        }
        if let Some(left) = self.refused_maps.checked_sub(1) {
            self.refused_maps = left;
            return Err(BackendError::new("told to refuse maps"));
        }
        let Some(space) = self.spaces.get_mut(&request.space) else {
            return Err(BackendError::new("this address space is closed"));
        };
        if !space.ranges.iter().any(|range| range.contains(request.address)) {
            return Err(BackendError::new("no range holds this address"));
        }
        if space.overlaps(request.address, request.length) {
            return Err(BackendError::new("these addresses are taken"));
        }
        space.mappings.insert(request.address, request.length);
        space.zero.remove(request.address, request.length);
        self.mapped_protections.push((request.address, request.driver_protection));
        self.mapped_cached.push((request.address, request.gpu_cached));
        Ok(())
    }

    fn has_zero_pages(&self) -> bool {
        self.zero_pages
    }

    fn map_zero(&mut self, space: SpaceId, address: u64, length: u64) -> Result<(), BackendError> {
        assert!(self.zero_pages, "the core asked for zero pages of a backend without them");
        let Some(space) = self.spaces.get_mut(&space) else {
            return Err(BackendError::new("this address space is closed"));
        };
        assert!(!space.overlaps(address, length), "zero pages asked for under memory at {address:#x}");
        space.zero.insert(address, length);
        Ok(())
    }

    fn unmap_zero(&mut self, space: SpaceId, address: u64, length: u64) -> Result<(), BackendError> {
        let Some(space) = self.spaces.get_mut(&space) else {
            return Err(BackendError::new("this address space is closed"));
        };
        space.zero.remove(address, length);
        Ok(())
    }

    fn protection_for_view(&self, view: RangeView, driver_protection: u64) -> u64 {
        driver_protection | u64::from(view.surface.0) << VIEW_KIND_SHIFT | view.driver_protection
    }

    fn unmap(&mut self, unmap: &UnmapRequest) -> Result<(), BackendError> {
        let Some(space) = self.spaces.get_mut(&unmap.space) else {
            return Err(BackendError::new("this address space is closed"));
        };
        match space.mappings.remove(&unmap.address) {
            Some(length) if length == unmap.length => Ok(()),
            _ => Err(BackendError::new("no mapping like this one")),
        }
    }

    fn describe_allocation(&mut self, private: &[u8]) -> AllocationShape {
        let size = private
            .first_chunk::<8>()
            .map_or(DEFAULT_SIZE, |bytes| u64::from_le_bytes(*bytes))
            .max(DEFAULT_SIZE);
        let (width, height) = (field(private, 8), field(private, 12));
        let pitch = match field(private, PITCH_FIELD) {
            0 => width.saturating_mul(BYTES_PER_PIXEL),
            pitch => pitch,
        };
        let surface = (pitch != 0).then_some(SurfaceShape {
            width,
            height,
            format: FORMAT_32_BIT,
            pitch,
            tiling: field(private, TILING_FIELD).checked_sub(1),
            refresh: (60, 1),
            samples: (1, 0),
            colour: match field(private, COLOUR_FIELD) {
                0 => COLOUR_8_BIT,
                colour => colour,
            },
        });
        AllocationShape {
            size,
            exact_size: size,
            surface,
            gpu_cached: private.get(16).is_some_and(|&byte| byte != 0),
            kind: MemoryKind(field(private, KIND_FIELD)),
            cpu_in_video: self.cpu_in_video,
        }
    }

    fn finish_allocation_data(&mut self, private: &mut [u8], size: u64) {
        if let Some(first) = private.first_mut() {
            *first = size as u8 ^ 0xFF;
        }
    }

    fn finish_queue_data(
        &mut self,
        _queue: u32,
        private: &mut [u8],
        serial: u32,
    ) -> Result<(), BackendError> {
        if self.refuse_private_data {
            return Err(BackendError::new("the stand-in was told to refuse"));
        }
        if let Some(first) = private.first_mut() {
            *first = serial as u8;
        }
        Ok(())
    }

    fn escape(&mut self, _process: u32, data: &mut [u8], _books: &GuestBooks<'_>) {
        data.iter_mut().for_each(|byte| *byte ^= 0xFF);
    }

    fn adapter_answer(&mut self, query: &VendorQuery<'_>, out: &mut Vec<u8>) -> Option<Status> {
        (query.kind == VENDOR_ONLY_QUERY).then(|| {
            out.extend_from_slice(VENDOR_ANSWER);
            Status::SUCCESS
        })
    }

    fn registry_value(&mut self, name: &RegistryName, _asked_type: u32) -> Option<RegistryValue> {
        let utf16 = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        match name {
            RegistryName::DriverStorePath | RegistryName::DriverImagePath => {
                Some(RegistryValue { value_type: None, bytes: utf16(DRIVER_STORE) })
            }
            RegistryName::Value(name) if name.eq_ignore_ascii_case(REGISTRY_NAME) => {
                Some(RegistryValue { value_type: Some(1), bytes: utf16("value") })
            }
            RegistryName::Value(_) => None,
        }
    }

    fn gpu_clock(&mut self) -> Result<u64, BackendError> {
        Ok(self.next_id * 1000)
    }

    fn gpu_timestamp_clock(&mut self) -> Result<GpuClock, BackendError> {
        let now = self.gpu_clock()?;
        Ok(self.timestamp_hertz.map_or(GpuClock::nanoseconds(now), |hertz| GpuClock { hertz, ticks: now }))
    }

    fn start_work(&mut self, host: &mut dyn HostServices, work: &Work<'_>) -> WorkStart {
        self.last_commands = work.commands;
        if let Some(address) = self.ask_monitored {
            self.monitored_found = Some(host.monitored_fence(work.space, address));
        }
        if !self.run_work || !work.may_run || work.queue_failed {
            return WorkStart::Finished;
        }
        if self.busy_starts > 0 {
            self.busy_starts -= 1;
            return WorkStart::Busy;
        }
        if self.run_work_at_once {
            return WorkStart::Ran;
        }
        if self.channel_address.is_none() {
            self.channel_address = host.take_gpu_addresses(0x10000, 0x10000).ok();
        }
        WorkStart::Started { doorbell: work.fence_value, work: self.work_per_submission }
    }

    fn poll_work(&mut self, _host: &mut dyn HostServices, _now: Instant) {
        self.work_polls += 1;
    }

    fn wake_descriptor(&self) -> Option<RawFd> {
        self.wake_descriptor
    }

    fn gpu_woke(&mut self, host: &mut dyn HostServices, _now: Instant) {
        self.wakes += 1;
        if let Some(source) = &mut self.wake_source {
            // Empty is fine: the daemon also calls this with nothing raised.
            let _ = source.read(&mut [0; size_of::<u64>()]);
        }
        for (fence, value) in self.finished_when_woken.drain(..) {
            host.write_u64(fence, value).expect("a fence the test took from the guest's queue");
        }
    }

    fn needs_polling(&self) -> bool {
        self.needs_polling
    }

    fn ring_doorbell(&mut self, queue: u32, doorbell: u64) -> Result<Doorbell, BackendError> {
        if self.fail_rings {
            return Err(BackendError::new("the stand-in was told to fail its doorbells"));
        }
        if self.refused_rings > 0 {
            self.refused_rings -= 1;
            return Ok(Doorbell::NotYet);
        }
        if let Some(not_before) = self.ring_not_before.take() {
            return Ok(Doorbell::NotBefore(not_before));
        }
        self.doorbells.push((queue, doorbell));
        if self.work_stays {
            return Ok(Doorbell::RungToStay);
        }
        self.runs_sent += 1;
        Ok(Doorbell::Rung)
    }

    fn take_fault(&mut self) -> Option<SpaceId> {
        self.faults.pop_front()
    }

    fn close_queue(&mut self, queue: u32) {
        self.closed_queues.push(queue);
    }

    fn work_sent(&self) -> u64 {
        self.runs_sent
    }

    fn work_ended(&mut self) -> u64 {
        self.runs_ended.unwrap_or(self.runs_sent).min(self.runs_sent)
    }

    fn start_staging_copy(&mut self, _host: &mut dyn HostServices, copy: &StagingCopy) -> StagingStart {
        self.note_staging_copy(copy);
        self.copies.push(*copy);
        if self.slow_copies { StagingStart::Running } else { StagingStart::Finished(Status::SUCCESS) }
    }

    fn copy_staging_after(
        &mut self,
        _host: &mut dyn HostServices,
        copy: &StagingCopy,
        after: &[(u64, u64)],
        _wait: Duration,
    ) -> Option<Status> {
        if !self.copies_after_work {
            return None;
        }
        self.note_staging_copy(copy);
        self.copies.push(*copy);
        self.copied_after.push(after.to_vec());
        Some(Status::SUCCESS)
    }

    fn poll_staging_copy(&mut self, _host: &mut dyn HostServices, _now: Instant) -> Option<Status> {
        std::mem::take(&mut self.copy_done).then_some(Status::SUCCESS)
    }

    fn start_slot_copy(&mut self, _host: &mut dyn HostServices, copy: &SlotCopy) -> StagingStart {
        self.note_slot_copy(copy);
        self.slot_copies.push(*copy);
        if self.slow_copies && !self.quick_slot_copies {
            StagingStart::Running
        } else {
            StagingStart::Finished(self.slot_copy_status)
        }
    }

    fn copy_pixel_bytes(&self, surface: &SurfaceShape) -> u32 {
        if surface.colour == WIDE_COLOUR { WIDE_PIXEL_BYTES } else { BYTES_PER_PIXEL }
    }

    /// As a copy engine lays one out: whole blocks of 64 bytes by `8 << block` rows, and a corner
    /// that has to fit 16 bits each way.
    fn tiled_bytes(&self, surface: &SurfaceShape, x: u64, y: u64) -> Option<u64> {
        let block = surface.tiling.filter(|&block| block <= MOST_TILING)?;
        if x >= TILED_CORNER_LIMIT || y >= TILED_CORNER_LIMIT {
            return None;
        }
        let rows = u64::from(surface.height).next_multiple_of(TILE_ROWS << block);
        let width = u64::from(surface.pitch).next_multiple_of(TILE_WIDTH);
        rows.checked_mul(width)
    }

    fn read_memory_start(
        &mut self,
        _host: &mut dyn HostServices,
        _own_space: SpaceId,
        memory: MemoryId,
        out: &mut [u8],
    ) -> Result<(), BackendError> {
        out.fill(0);
        if let Some(start) = self.memory_starts.get(&memory) {
            let length = start.len().min(out.len());
            out[..length].copy_from_slice(&start[..length]);
        }
        Ok(())
    }

    /// Anything that is a file will do, as nothing here has pixels.
    fn ring_tiling(&self) -> Option<RingTiling> {
        self.ring_tiling
    }

    fn export_memory(&mut self, memory: MemoryId, _size: u64) -> Result<OwnedFd, BackendError> {
        if self.refuse_exports || self.refused_exports.contains(&memory) {
            return Err(BackendError::new("the stand-in was told to refuse"));
        }
        let file = File::open(EXPORTED_FILE).map_err(|error| BackendError::new(error.to_string()))?;
        Ok(file.into())
    }

    fn context_allowed(&mut self, node: u32, _client_hint: u32) -> bool {
        node != NODE_WITHOUT_CHANNEL
    }

    fn standard_allocation_data(&mut self, _surface: &StandardSurface) -> Option<Vec<u8>> {
        self.standard_data.clone()
    }

    fn standard_allocation_shape(&mut self, _surface: &StandardSurface) -> Option<AllocationShape> {
        self.standard_shape
    }

    fn allocation_data_valid(&mut self, _private: &[u8]) -> bool {
        !self.refuse_private_data
    }

    fn context_data_valid(&mut self, _process: u32, _node: u32, _private: &[u8]) -> bool {
        !self.refuse_private_data
    }

    fn unfinished_work_limit(&self) -> Option<u64> {
        self.unfinished_limit
    }

    fn work_patience(&self) -> Option<Duration> {
        self.work_patience
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(space: SpaceId, memory: MemoryId, address: u64, length: u64) -> MapRequest {
        MapRequest {
            space,
            memory,
            offset: 0,
            length,
            address,
            small_pages: false,
            gpu_cached: false,
            readable: true,
            writable: true,
            executable: false,
            memory_type: guesthouse_backend::MapMemoryType::Default,
            driver_protection: 0,
        }
    }

    #[test]
    fn mapping_refuses_taken_addresses() {
        let mut gpu = StandIn::new();
        let space = gpu.create_address_space(&[GpuRange { start: 0, end: 0x10000 }]).unwrap();
        let (memory, _) = gpu.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        gpu.map(&map(space, memory, 0x1000, 0x1000)).unwrap();
        assert!(gpu.map(&map(space, memory, 0x1800, 0x1000)).is_err());
        assert!(gpu.map(&map(space, memory, 0x800, 0x1000)).is_err());
        assert!(gpu.map(&map(space, memory, 0x2000, 0x1000)).is_ok());
    }

    #[test]
    fn mapping_refuses_addresses_outside_the_ranges() {
        let mut gpu = StandIn::new();
        let space = gpu.create_address_space(&[GpuRange { start: 0x1000, end: 0x2000 }]).unwrap();
        let (memory, _) = gpu.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        assert!(gpu.map(&map(space, memory, 0x2000, 0x10)).is_err());
    }

    #[test]
    fn private_data_describes_size_and_surface() {
        let mut private = vec![0; 17];
        private[..8].copy_from_slice(&0x20000u64.to_le_bytes());
        private[8] = 16;
        private[12] = 8;
        let shape = StandIn::new().describe_allocation(&private);
        assert_eq!(shape.size, 0x20000);
        assert_eq!(shape.surface.map(|surface| surface.pitch), Some(64));
        assert_eq!(StandIn::new().describe_allocation(b"short").size, DEFAULT_SIZE);
    }
}
