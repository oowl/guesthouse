//! The line between the vendor-neutral daemon and a GPU vendor.
//!
//! A vendor backend implements [`Backend`] and sees nothing of the core: it gets plain values, and
//! asks for what it needs through [`HostServices`]. The core sees no vendor data either, as private
//! bytes pass through it unread, except the record in `guesthouse_messages::standard`, which is ours.
//!
//! Architectures and driver branches are a backend's own business. [`Backend::open`] is where it
//! picks its profiles, and nothing in this trait is per-architecture or per-card.

// Linux only: a guest's memory is handed over as file descriptors. Other systems get an empty crate.
#![cfg(target_os = "linux")]

mod driver;
pub mod guest_text;
mod memory;
mod pci_address;
mod ranges;
pub mod syncobj;
mod types;

pub use driver::{
    CardLabel, DriverFound, DriverSurvey, DriverVersion, Setup, StartDecision, decide_start,
    driver_version_from_inf,
};
pub use guesthouse_messages::Status;
pub use guesthouse_messages::registry::RegistryName;
pub use guesthouse_messages::standard::StandardSurface;
pub use memory::{
    FilePages, FileRange, GuestMemory, HostBuffer, MemoryError, PagesView, WINDOW_BASE, WINDOW_SIZE,
    in_window, window_base,
};
pub use pci_address::PciAddress;
pub use ranges::AddressRanges;
pub use types::*;

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

/// Everything a GPU vendor must provide.
///
/// Calls come from one thread, and the methods after [`Backend::facts`] run on the message path, so
/// they should not block. A method that can fail returns [`BackendError`], and the guest then gets a
/// plain failure for that message.
pub trait Backend: Sized {
    /// Whether this backend drives a card, judged by its architecture. There is no list of cards
    /// here: the name, memory and engines of a card are read from it in [`Backend::open`].
    fn supports(card: &PciCard) -> bool;

    /// Looks at what is installed, without sending any request to the host's driver. Reading a
    /// version from sysfs is fine, and opening the device is not. [`decide_start`] then judges the
    /// answer, so every vendor refuses for the same reasons and in the same words.
    fn survey(setup: &Setup) -> Result<DriverSurvey, Refusal>;

    /// Opens the card. Runs only after [`decide_start`] allowed it, and picks the architecture and
    /// driver branch profiles from `survey`. A backend may still refuse here, with a plain reason.
    fn open(setup: &Setup, survey: &DriverSurvey) -> Result<Self, Refusal>;

    /// What the card and its driver turned out to be.
    fn facts(&self) -> &AdapterFacts;

    /// A descriptor that becomes ready when work the backend has to finish ends on the card, if its
    /// driver can say so. The daemon sleeps on it beside the guest's channels, then calls
    /// [`Backend::gpu_woke`]. It asks before every wait, so a backend can make one late, change it or
    /// take it back. For one that reports an error or a hang-up the daemon calls
    /// [`Backend::gpu_woke`] about every millisecond instead.
    fn wake_descriptor(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    /// Makes video memory of at least `size` bytes, laid out as `kind` says. Returns it and the
    /// size it really has.
    fn allocate_video_memory(&mut self, size: u64, kind: MemoryKind)
    -> Result<(MemoryId, u64), BackendError>;

    /// The same, for memory that `space` alone is expected to use. A backend may make it so that
    /// work in that space needn't name it; anything else reaching it later is its to handle.
    fn allocate_video_memory_in(
        &mut self,
        size: u64,
        kind: MemoryKind,
        _space: SpaceId,
    ) -> Result<(MemoryId, u64), BackendError> {
        self.allocate_video_memory(size, kind)
    }

    /// Makes memory of at least `size` bytes in host system memory that the GPU reaches, for an
    /// allocation the card has no room for, as Windows moves memory out of a full card instead of
    /// failing. Laid out as `kind` says if it can be. A backend that can't says so, and the
    /// allocation fails as before.
    fn allocate_spill_memory(
        &mut self,
        _size: u64,
        _kind: MemoryKind,
    ) -> Result<(MemoryId, u64), BackendError> {
        Err(BackendError::new("this backend can't place video memory in system memory"))
    }

    /// Whether the core may replace this spill with local memory on a new mapping.
    /// A backend may already depend on the memory's identity before its first map.
    fn can_promote_spill(&self, _memory: MemoryId) -> bool {
        true
    }

    /// How much of the card's own memory is free right now, everyone's use counted, if the backend
    /// can tell. The guest's budget follows it, so a game asks for less when the host is using the
    /// card too.
    fn card_memory_free(&self) -> Option<u64> {
        None
    }

    /// Engine type (DXGK_ENGINE_TYPE) and name for the guest's performance graphs.
    /// Backends without a node table retain the default 3D and copy descriptions.
    fn node_metadata(&self, _node: u32) -> Option<(u32, &'static str)> {
        None
    }

    /// How long work has run on a node so far, in nanoseconds, if the backend can tell: one address
    /// space's work, or with no space named the work of every space this guest has open. A guest
    /// program that asks how long a node has run gets this, and how busy the card is follows from
    /// how it grows. A backend may have to read a log of the card's to tell, so this can change it.
    fn engine_time(&mut self, _space: Option<SpaceId>, _node: u32) -> Option<u64> {
        None
    }

    /// Lets the GPU reach host memory that is already mapped in this process.
    fn adopt_host_pages(&mut self, host_address: u64, size: u64) -> Result<MemoryId, BackendError>;

    /// The same, for host memory that is also `pages` of a file. A backend whose driver can take
    /// the file's pages themselves does, and any other adopts the mapping as before.
    fn adopt_file_pages(
        &mut self,
        host_address: u64,
        size: u64,
        _pages: &FilePages<'_>,
    ) -> Result<MemoryId, BackendError> {
        self.adopt_host_pages(host_address, size)
    }

    /// The same, for pages every address space maps, such as the fence pages. A backend whose
    /// buffers carry the kernel's implicit sync, where a buffer that two spaces share makes the work
    /// of each wait for the other's, gives each space a buffer of its own over the same pages.
    fn adopt_file_pages_for_every_space(
        &mut self,
        host_address: u64,
        size: u64,
        pages: &FilePages<'_>,
    ) -> Result<MemoryId, BackendError> {
        self.adopt_file_pages(host_address, size, pages)
    }

    fn release_memory(&mut self, memory: MemoryId);

    /// Moves a step of the guest's video memory off the card while the VM is paused, within
    /// `host_ram_budget` bytes of host RAM, and waits for it. Returns the bytes this step moved, or `0`
    /// once nothing more is to move. A step is small enough that the daemon still answers its sockets
    /// in good time between two. Called only once every queue with work on the card has settled.
    fn release_video_memory(&mut self, _host_ram_budget: u64) -> u64 {
        0
    }

    /// Whether the core moves a paused guest's video memory off the card and back itself, by copying
    /// each allocation to spill memory. For a driver that can't move memory which is in use, instead of
    /// [`Self::release_video_memory`].
    fn pause_moves_by_copy(&self) -> bool {
        false
    }

    /// Restores placement for video memory moved off the card by [`Self::release_video_memory`],
    /// before the paused VM continues.
    fn restore_video_memory(&mut self) {}

    /// Copies what the GPU may have written from one block to another, when an allocation moves.
    /// This one may wait a moment, as the guest can't go on until it is done, and nothing else
    /// needing the copy engine is running.
    fn preserve_contents(
        &mut self,
        host: &mut dyn HostServices,
        own_space: SpaceId,
        from: MemoryId,
        to: MemoryId,
        size: u64,
    ) -> Result<(), BackendError>;

    /// Whether video memory nothing has written yet reads as zero. Then an allocation that moves
    /// before anything could have written it needs no copy, as zeroed pages hold the same.
    fn new_video_memory_is_zero(&self) -> bool {
        false
    }

    /// Reads the first bytes of memory the GPU may have written, for telling one buffer from
    /// another. It may wait a moment, like [`Backend::preserve_contents`], and nothing else needing
    /// the copy engine is running. At most one small page.
    fn read_memory_start(
        &mut self,
        _host: &mut dyn HostServices,
        _own_space: SpaceId,
        _memory: MemoryId,
        _out: &mut [u8],
    ) -> Result<(), BackendError> {
        Err(BackendError::new("this backend can't read video memory"))
    }

    /// The most video memory this guest may hold, in bytes, when the card itself sets a limit under
    /// what it told the guest it has: a card the host's desktop also draws on must keep room for it.
    /// `None` leaves the limit to the person's own setting, or to none.
    fn video_memory_cap(&self) -> Option<u64> {
        None
    }

    /// Whether the display driver's slots may lie in the guest's own pages. A vendor's guest driver
    /// that has the CPU lock nearly every allocation moves the slots there before the ring is
    /// registered, and the core then reads their stamps from guest memory and has each frame copied
    /// out of it. A backend whose slots stay in video memory says no, and a locked allocation is
    /// then never taken for a slot.
    fn slots_may_be_guest_pages(&self) -> bool {
        false
    }

    /// Makes a GPU address space covering `ranges`.
    fn create_address_space(&mut self, ranges: &[GpuRange]) -> Result<SpaceId, BackendError>;

    fn destroy_address_space(&mut self, space: SpaceId);

    /// Maps memory. Must fail if the addresses are taken by other memory: the core then clears them
    /// and tries again. A range in the zero state (see [`Backend::map_zero`]) is not taken: the
    /// memory takes its place there.
    fn map(&mut self, request: &MapRequest) -> Result<(), BackendError>;

    /// Whether this backend can put a range in the zero state with [`Backend::map_zero`]. One that
    /// can't leaves such ranges with nothing mapped, where the card faults.
    fn has_zero_pages(&self) -> bool {
        false
    }

    /// Puts `length` bytes from `address` in the zero state: reads give zero, writes are dropped,
    /// and the card doesn't fault. Windows asks for it with a map that names no allocation, for a
    /// tiled resource's tiles with no memory behind them. The core has unmapped any memory there
    /// first. Ranges already in the zero state may be named again.
    fn map_zero(&mut self, _space: SpaceId, _address: u64, _length: u64) -> Result<(), BackendError> {
        Err(BackendError::new("this backend has no zero pages"))
    }

    /// Takes the zero state off whatever part of a range has it, leaving nothing mapped there. Memory
    /// mapped in the range stays.
    fn unmap_zero(&mut self, _space: SpaceId, _address: u64, _length: u64) -> Result<(), BackendError> {
        Ok(())
    }

    /// Whether two of the driver's protection values need different mappings of the same pages. Most
    /// backends map every value the same way, which is what this says unless they know better.
    fn maps_differently(&self, _first: u64, _second: u64) -> bool {
        false
    }

    /// The driver protection value to map memory with when it lands in a range the guest set aside,
    /// given what is known of the range: the kind of the surface it is for, if the guest described
    /// one, and the driver's own word on the range. Some drivers back a surface from a plain heap
    /// whose maps say nothing of the surface. A backend whose mappings depend on the kind adds its
    /// word for it; the rest leave the value be.
    fn protection_for_view(&self, _view: RangeView, driver_protection: u64) -> u64 {
        driver_protection
    }

    fn unmap(&mut self, unmap: &UnmapRequest) -> Result<(), BackendError>;

    /// Reads a vendor driver's private data for a new allocation.
    fn describe_allocation(&mut self, private: &[u8]) -> AllocationShape;

    /// The vendor kernel driver's private data for a surface the guest's kernel makes itself, when
    /// the vendor's user-mode driver reads it. `None` leaves the daemon's own record in its place.
    fn standard_allocation_data(&mut self, _surface: &StandardSurface) -> Option<Vec<u8>> {
        None
    }

    /// The shape of a standard surface the vendor gave its own data for, when the vendor's drivers
    /// lay it out their own way. `None` keeps rows in order.
    fn standard_allocation_shape(&mut self, _surface: &StandardSurface) -> Option<AllocationShape> {
        None
    }

    /// Whether the vendor's kernel driver would take an allocation's private data. If any allocation
    /// in a call wouldn't be taken, the whole call fails, as nothing has been made yet.
    fn allocation_data_valid(&mut self, _private: &[u8]) -> bool {
        true
    }

    /// Fills in what the vendor's kernel driver would write back into an allocation's private data.
    /// `size` is what [`AllocationShape::size`] said.
    fn finish_allocation_data(&mut self, private: &mut [u8], size: u64);

    /// Fills in the vendor's part of a new hardware queue. `serial` counts queues from one.
    fn finish_queue_data(&mut self, queue: u32, private: &mut [u8], serial: u32) -> Result<(), BackendError>;

    /// Answers a driver escape in place. The buffer is the guest's data and goes back to it.
    /// GPU addresses the host must never choose, in every address space, because the vendor's
    /// driver has told the guest they are its own to use. The guest can still map there.
    fn kept_gpu_ranges(&self) -> &'static [GpuRange] {
        &[]
    }

    /// GPU addresses past [`GPU_RANGES`] where the guest may map at addresses it chose itself, as the
    /// vendor's driver expects the card's address space to reach them. The host never hands these
    /// out, so whatever has to stay inside [`GPU_RANGES`], like the host's own mappings, still does.
    fn guest_placed_gpu_ranges(&self) -> &'static [GpuRange] {
        &[]
    }

    /// How long a range of GPU addresses the host chose rests, once its mapping is gone, before it
    /// is handed out again. `None`, the default, hands it out again at once. An experiment's switch:
    /// a vendor's firmware may hold on to an address after the memory there went.
    fn hold_freed_gpu_addresses(&self) -> Option<std::time::Duration> {
        None
    }

    /// The guest has restarted, with its bus reset. Most of what a backend holds goes with its
    /// messages, so this is only for what has to follow the guest's own start.
    fn guest_restarted(&mut self) {}

    /// The guest has opened the adapter, and says the identifier its own Windows gave it. That is
    /// the one the guest's programs see, so a vendor's driver that matches on it needs it too.
    fn adapter_opened(&mut self, _guest_adapter_id: u64) {}

    /// `memory` adds up the guest's allocations and `processes` sorts them by owner, so both are
    /// only for the escapes that ask.
    fn escape(&mut self, process: u32, data: &mut [u8], books: &GuestBooks<'_>);

    /// Answers an adapter query the vendor owns by appending the answer to `out`. Returns `None` for
    /// a query it leaves to the core.
    fn adapter_answer(&mut self, query: &VendorQuery<'_>, out: &mut Vec<u8>) -> Option<Status>;

    /// A value from the adapter's registry key, or one of the driver paths. `asked_type` is the
    /// type the guest asks for, for a value a backend gives in whichever type it is asked in.
    fn registry_value(&mut self, name: &RegistryName, asked_type: u32) -> Option<RegistryValue>;

    /// The GPU's clock, in nanoseconds.
    fn gpu_clock(&mut self) -> Result<u64, BackendError>;

    /// The GPU's clock as the guest's timestamps count it, for the guest's clock calibration. A
    /// card whose timestamp queries count nanoseconds keeps this default; one whose counter ticks
    /// at its own rate gives that rate and the raw counter.
    fn gpu_timestamp_clock(&mut self) -> Result<GpuClock, BackendError> {
        Ok(GpuClock::nanoseconds(self.gpu_clock()?))
    }

    /// Returns the card's DRM render node fd for creating explicit-sync timeline syncobjs, if any.
    fn sync_drm_fd(&mut self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }

    /// Hands out memory as a file another process can use where it lies, for frames that stay in
    /// video memory. `size` is what [`Backend::allocate_video_memory`] said it really has.
    fn export_memory(&mut self, _memory: MemoryId, _size: u64) -> Result<OwnedFd, BackendError> {
        Err(BackendError::new("this backend can't export memory yet"))
    }

    /// Whether a context on this engine node may be made. `client_hint` is what the guest says the
    /// context is for. Work for a node with no channel has nowhere to run, and sent to the wrong
    /// engine it would be a fault on a card the host is using.
    fn context_allowed(&mut self, node: u32, client_hint: u32) -> bool;

    /// A context has been made for this process.
    fn context_made(&mut self, _process: u32, _node: u32) {}

    /// A context has gone.
    fn context_gone(&mut self, _process: u32, _node: u32) {}

    /// A guest process has ended, however it ended. What the backend holds for it must go.
    fn process_gone(&mut self, _process: u32) {}

    /// The guest has restarted, and its old processes will never say they ended.
    fn all_processes_gone(&mut self) {}

    /// Whether the vendor's kernel driver would take a new context's private data from this process.
    /// A context it wouldn't take fails the same way as one on a node with no channel.
    fn context_data_valid(&mut self, _process: u32, _node: u32, _private: &[u8]) -> bool {
        true
    }

    /// A last look at a new context's private data, which goes back to the guest. Most need nothing.
    fn finish_context_data(&mut self, _node: u32, _private: &mut [u8]) {}

    /// How much of a queue may be unfinished before the guest's next submission is held back. In the
    /// vendor's own units, the ones [`WorkStart::Started`] counts in. `None` means no limit.
    fn unfinished_work_limit(&self) -> Option<u64> {
        None
    }

    /// How long started work may take before its queue is given up. `None` leaves it to the core.
    /// A backend whose card can be slow without being stuck says more here.
    fn work_patience(&self) -> Option<Duration> {
        None
    }

    /// Whether a context's submissions should come with the commands their message names. A backend
    /// that says no gets none, and finds its commands in its driver's private data if anywhere.
    fn runs_context_commands(&self) -> bool {
        false
    }

    /// Prepares work without letting it run. [`WorkStart::Finished`] says nothing reached the GPU,
    /// and [`WorkStart::Ran`] that it all ran already. Either way the backend has done what the guest
    /// would otherwise wait for, except the queue's fence.
    fn start_work(&mut self, host: &mut dyn HostServices, work: &Work<'_>) -> WorkStart;

    /// Lets prepared work run. The core delays this while a queue waits on a fence. A backend whose
    /// submission is a call that can fail says so here: nothing then runs, the core stands in for the
    /// GPU at the queue's fence, and the queue stops as if [`WorkStart::QueueFailed`] had come back.
    /// A call that is only refused for now answers [`Doorbell::NotYet`], and the core rings again
    /// soon, holding the queue's later work behind it. A backend that knows the work mustn't run
    /// before some time answers [`Doorbell::NotBefore`], and the core rings again then.
    fn ring_doorbell(&mut self, queue: u32, doorbell: u64) -> Result<Doorbell, BackendError>;

    /// Looks at work the GPU was given, while the core waits for queues to reach their fences. For a
    /// backend whose driver can end work early, as when it resets a hung engine, without the GPU
    /// writing the fence: it stands in at the fence then, as the work will never get there.
    fn poll_work(&mut self, _host: &mut dyn HostServices, _now: Instant) {}

    /// The descriptor from [`Backend::wake_descriptor`] became ready: work the backend asked to
    /// be woken for may have ended. Called before the core looks at what waits, so what the
    /// backend writes here for the guest is seen at once. Taking the event off the descriptor is
    /// the backend's part, as the daemon reads nothing from it.
    fn gpu_woke(&mut self, _host: &mut dyn HostServices, _now: Instant) {}

    /// Whether work is on the GPU whose end the backend itself must act on, with nothing to wake
    /// the daemon for it. While it is, the core calls [`Backend::poll_work`] often.
    fn needs_polling(&self) -> bool {
        false
    }

    /// The next address space whose work the host driver saw fault or hang since the core last
    /// asked: a run the driver ended early, a context it found guilty of a reset, a page fault, or
    /// a copy channel that had to be replaced. The daemon's own space stands for its own copies.
    /// The core counts each toward the guest's fault limit, and asks until this answers `None`.
    fn take_fault(&mut self) -> Option<SpaceId> {
        None
    }

    /// A hardware queue has gone, so whatever backs it can go too.
    fn close_queue(&mut self, queue: u32);

    /// How many runs this backend has sent the card so far, counting only work that ends: a mark
    /// for [`Backend::work_ended`].
    fn work_sent(&self) -> u64;

    /// How many runs, from the first this backend sent, have all ended by the host driver's own
    /// word: what the kernel signals, not a fence in guest memory. A run counts until then
    /// whatever became of it here: given up on, its queue failed or gone, its address space closed.
    /// The core frees memory, gives guest pages and fence pages back, and closes an address space
    /// only once this has reached what [`Backend::work_sent`] said when they went. A backend whose
    /// unmapping and freeing stop the card reaching that memory at once, whatever still runs,
    /// answers [`Backend::work_sent`].
    fn work_ended(&mut self) -> u64;

    /// Starts copying a finished frame into a staging surface. This must not wait for the copy,
    /// as the message thread serves every other guest thread meanwhile.
    fn start_staging_copy(&mut self, host: &mut dyn HostServices, copy: &StagingCopy) -> StagingStart;

    /// Copies a frame into a staging surface before the work that draws it has finished, when the
    /// card itself can hold the copy until that work is done. `after` are the fences, with the
    /// values they must reach, that the core would otherwise wait for on the message thread. The
    /// copy is waited for at most `wait`; one still on the card then lands late.
    ///
    /// `None` means this backend can't, or the card hasn't been sent all of that work yet, and
    /// nothing was done: the core waits for the fences and calls [`Backend::start_staging_copy`].
    fn copy_staging_after(
        &mut self,
        _host: &mut dyn HostServices,
        _copy: &StagingCopy,
        _after: &[(u64, u64)],
        _wait: Duration,
    ) -> Option<Status> {
        None
    }

    /// Looks at a copy that [`StagingStart::Running`] said was under way. `None` means not yet.
    fn poll_staging_copy(&mut self, host: &mut dyn HostServices, now: Instant) -> Option<Status>;

    /// Starts copying a whole picture into a slot of the frame ring. It runs when no other copy is
    /// under way, and a backend that can't show this picture says so with a failure.
    fn start_slot_copy(&mut self, _host: &mut dyn HostServices, _copy: &SlotCopy) -> StagingStart {
        StagingStart::Finished(Status::UNSUCCESSFUL)
    }

    /// How many bytes a pixel of this surface takes in a copy. The check of a copy and the copy itself
    /// both use this, so that they can't disagree. A surface this backend can't place counts as the
    /// usual size: the check still holds, as it measures the same bytes the copy moves.
    fn copy_pixel_bytes(&self, _surface: &SurfaceShape) -> u32 {
        COPY_PIXEL_BYTES
    }

    /// The bytes a tiled surface fills, as this backend's copy engine lays it out, for a copy that
    /// starts at byte `x` of row `y`. `None` if the engine can't be given these numbers at all.
    fn tiled_bytes(&self, _surface: &SurfaceShape, _x: u64, _y: u64) -> Option<u64> {
        None
    }

    /// The tiles this backend can copy a viewer's frames into, if any. A slot laid out this way is
    /// plain video memory, filled by [`Backend::start_slot_copy`].
    fn ring_tiling(&self) -> Option<RingTiling> {
        None
    }
}

/// What a backend may ask of the host while it works.
pub trait HostServices {
    /// Takes GPU addresses from the pool guest allocations use, as both share every address space.
    fn take_gpu_addresses(&mut self, size: u64, align: u64) -> Result<u64, BackendError>;

    /// Reads guest-visible memory by GPU address, in one address space, as two processes can use the
    /// same address for different memory. Returns how many bytes it could, as this stops at
    /// the end of the window, or `None` if the address is not in shared pages.
    fn read_at_gpu_address(&self, space: SpaceId, address: u64, out: &mut [u8]) -> Option<usize>;

    /// Where a GPU address in this space is in shared pages.
    fn shared_span(&self, space: SpaceId, address: u64) -> Option<SharedSpan>;

    /// Where a GPU address in this space is in any memory the guest can reach: shared pages, or
    /// its own pages lent to an allocation.
    fn guest_span(&self, space: SpaceId, address: u64) -> Option<GuestSpan>;

    /// Reads such memory by GPU address, up to the end of the mapping. Returns how many bytes.
    fn read_guest_span(&self, space: SpaceId, address: u64, out: &mut [u8]) -> Option<usize>;

    /// Writes a 32-bit word to such memory, where the GPU may be reading. Says if it found any.
    fn write_guest_span(&mut self, space: SpaceId, address: u64, value: u32) -> bool;

    /// Writes a 32-bit word by guest physical address, where the GPU may be reading.
    fn write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError>;

    /// Writes a 64-bit word by guest physical address, where the GPU may be reading.
    fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError>;

    /// Reads by guest physical address.
    fn read_guest(&self, address: u64, out: &mut [u8]) -> usize;

    /// A fence's value, by its guest physical address.
    fn fence_value(&self, fence: u64) -> Result<u64, MemoryError>;

    /// The guest physical address of a monitored fence, by its GPU address, if the process of this
    /// space holds a sync object with that fence. Only such a fence may be written for the guest.
    fn monitored_fence(&self, _space: SpaceId, _gpu_address: u64) -> Option<u64> {
        None
    }
}
