//! Moving an allocation's contents on the daemon's copy channel: what the GPU wrote, over to the
//! memory the allocation moves to, through two windows that follow the channel's area.
//!
//! A move waits for its copy. One that doesn't end in time must not take its windows away while
//! the channel can still run it: the engine then reads addresses nothing is mapped at, faults, and
//! a retry of the same batch faults again. That turned one slow copy into five counted faults, and
//! the guest's GPU stopped. So a move that runs out of time closes the channel first, which stops
//! what it had, and runs again once on a new one.

use crate::channel::{AREA_SIZE, COPY_WINDOW};
use crate::rm::device::{AddressSpace, Mapping};
use crate::rm::{Handle, Rm};
use crate::{NvidiaBackend, memory_error};
use guesthouse_backend::{BackendError, HostServices, SpaceId};

const SMALL_PAGE: u64 = 0x1000;

/// Where one piece of a move goes from and to.
#[derive(Debug, Clone, Copy)]
struct Piece {
    source: u64,
    target: u64,
    size: u64,
}

impl<R: Rm> NvidiaBackend<R> {
    /// Copies what the GPU wrote into an allocation over to its new memory. The two windows hold
    /// `COPY_WINDOW` bytes each, so a larger allocation goes over in pieces of that size, each
    /// mapped at an offset into both memories. Dropping the rest would hand the guest zeroes where
    /// its data was; a game's 128 MiB buffer lost that way took its device down as it started.
    pub(crate) fn move_contents(
        &mut self,
        host: &mut dyn HostServices,
        own_space: SpaceId,
        from: Handle,
        to: Handle,
        size: u64,
    ) -> Result<(), BackendError> {
        let mut offset = 0;
        while offset < size {
            let piece = (size - offset).min(COPY_WINDOW);
            if !self.move_piece(host, own_space, from, to, offset, piece)? {
                log::warn!("a copy of {piece:#x} bytes at {offset:#x} of {size:#x} never finished");
                return Err(BackendError::new("the copy did not finish on either channel"));
            }
            offset += piece;
        }
        Ok(())
    }

    /// One piece of a move, of at most `COPY_WINDOW` bytes from `offset` in both memories. Says
    /// whether the copy finished. The windows are taken away only once no channel can run it.
    fn move_piece(
        &mut self,
        host: &mut dyn HostServices,
        own_space: SpaceId,
        from: Handle,
        to: Handle,
        offset: u64,
        size: u64,
    ) -> Result<bool, BackendError> {
        let area = self.copier(host, own_space)?.area;
        let (window, source) = (area + AREA_SIZE as u64, area + AREA_SIZE as u64 + COPY_WINDOW);
        let length = size.next_multiple_of(SMALL_PAGE);
        let space = self.spaces.get(&own_space).ok_or_else(|| BackendError::new("no address space"))?.clone();
        let map = Mapping { offset, length, small_pages: true, ..Mapping::default() };
        self.device.map(&space, &Mapping { memory: to, address: window, ..map }).map_err(memory_error)?;
        if let Err(error) = self.device.map(&space, &Mapping { memory: from, address: source, ..map }) {
            // The window is one place, so a mapping left in it would stop every later move.
            self.device.unmap(&space, to, window, length).map_err(memory_error)?;
            return Err(memory_error(error));
        }
        let piece = Piece { source, target: window, size };
        let finished = self.run_piece(piece) || self.run_piece_again(piece);
        self.unmap_windows(&space, (from, source), (to, window), length)?;
        Ok(finished)
    }

    /// Runs a piece on the channel there is and waits for it.
    fn run_piece(&mut self, piece: Piece) -> bool {
        let Some(copier) = self.copier.as_mut() else { return false };
        let words = copier.channel.bytes(piece.source, piece.target, piece.size as u32);
        // Not kept for a retry, which may come after the windows have gone.
        copier.channel.start_once(&mut self.device, words);
        copier.channel.wait()
    }

    /// A piece that didn't end in time: the channel is replaced, which stops it, what else was
    /// under way runs again ahead of it, and it runs once more. If that doesn't end either, that
    /// channel goes too, and the copy that was under way with it fails at its next poll. Counts one
    /// fault toward the guest's limit, as `poll_copy` does for a copy that stops answering.
    fn run_piece_again(&mut self, piece: Piece) -> bool {
        let Some(copier) = self.copier.as_ref() else { return false };
        log::warn!(
            "a move's copy did not end in time, so the copy channel is replaced: {}",
            copier.channel.state()
        );
        self.faults.push_back(copier.space);
        match self.replace_copy_channel() {
            Ok(unfinished) => {
                self.run_again(unfinished);
            }
            Err(error) => {
                log::warn!("no new copy channel for the move: {error}");
                return false;
            }
        }
        if self.run_piece(piece) {
            return true;
        }
        let state = self.copier.as_ref().map(|copier| copier.channel.state()).unwrap_or_default();
        log::warn!("the move did not end on a new channel either, so that channel is closed too: {state}");
        match self.replace_copy_channel() {
            Ok(unfinished) => self.copy_lost |= !unfinished.is_empty(),
            Err(error) => {
                // What the closed channel still had is gone with it.
                log::warn!("no new copy channel after the move: {error}");
                self.copy_lost = true;
            }
        }
        false
    }

    fn unmap_windows(
        &mut self,
        space: &AddressSpace,
        (from, source): (Handle, u64),
        (to, window): (Handle, u64),
        length: u64,
    ) -> Result<(), BackendError> {
        self.device.unmap(space, from, source, length).map_err(memory_error)?;
        self.device.unmap(space, to, window, length).map_err(memory_error)
    }
}

#[cfg(test)]
mod tests {
    use crate::channel::{AREA_SIZE, COPY_WINDOW};
    use crate::rm::fake::FakeRm;
    use crate::staging::tests::{AREA, AreaOnly, slot_copy};
    use guesthouse_backend::{Backend, GpuRange, MemoryKind, SlotCopy, SpaceId, StagingStart, Status};
    use std::time::Instant;

    const WINDOW: u64 = AREA + AREA_SIZE as u64;

    fn backend(rm: FakeRm) -> (crate::NvidiaBackend<FakeRm>, SpaceId) {
        let mut backend = crate::fake_guest::fake_backend(rm);
        let space =
            backend.create_address_space(&[GpuRange { start: 0x400_0000, end: 0x1_0000_0000 }]).unwrap();
        (backend, space)
    }

    /// Faults the engine had at either of the move's windows.
    fn window_faults(rm: &FakeRm) -> Vec<String> {
        let windows = [format!("{WINDOW:#x}"), format!("{:#x}", WINDOW + COPY_WINDOW)];
        rm.engine
            .faults
            .iter()
            .filter(|fault| windows.iter().any(|w| fault.contains(w.as_str())))
            .cloned()
            .collect()
    }

    fn windows_empty(rm: &FakeRm) -> bool {
        rm.memory_at(WINDOW).is_none() && rm.memory_at(WINDOW + COPY_WINDOW).is_none()
    }

    #[test]
    fn a_move_that_cannot_map_its_source_leaves_no_window_behind() {
        let mut rm = FakeRm::new();
        rm.refuse_map_at = Some(WINDOW + COPY_WINDOW);
        let (mut backend, space) = backend(rm);
        let (from, _) = backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        let (to, _) = backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        let moved = backend.preserve_contents(&mut AreaOnly(AREA), space, from, to, 0x1000);
        assert!(moved.is_err());
        assert_eq!(backend.device().rm.memory_at(WINDOW), None);
    }

    #[test]
    fn a_move_over_one_window_goes_in_pieces_and_keeps_all_of_it() {
        let mut rm = FakeRm::new();
        rm.engine.running = true;
        let (mut backend, space) = backend(rm);
        // Marathon's was 0x8000000; this one also leaves a short last piece.
        let size = 2 * COPY_WINDOW + 0x2000;
        let (from, _) = backend.allocate_video_memory(size, MemoryKind::PLAIN).unwrap();
        let (to, _) = backend.allocate_video_memory(size, MemoryKind::PLAIN).unwrap();
        backend.preserve_contents(&mut AreaOnly(AREA), space, from, to, size).unwrap();
        let rm = &backend.device().rm;
        let widths: Vec<u64> = rm.engine.copies.iter().map(|copy| u64::from(copy.width)).collect();
        assert_eq!(widths, [COPY_WINDOW, COPY_WINDOW, 0x2000]);
        assert!(rm.engine.faults.is_empty(), "{:?}", rm.engine.faults);
        let offsets = |memory: crate::rm::Handle| -> Vec<u64> {
            rm.calls
                .iter()
                .filter_map(|call| match call {
                    crate::rm::fake::Call::MapDma(map) if map.memory == memory => Some(map.offset),
                    _ => None,
                })
                .collect()
        };
        let pieces = [0, COPY_WINDOW, 2 * COPY_WINDOW];
        assert_eq!(offsets(crate::handle_of(from)), pieces);
        assert_eq!(offsets(crate::handle_of(to)), pieces);
        assert!(windows_empty(rm));
    }

    #[test]
    fn a_move_that_hangs_runs_again_on_a_new_channel_and_its_windows_go_only_after() {
        let mut rm = FakeRm::new();
        rm.engine.running = true;
        rm.engine.hang_next_channels = 1;
        let (mut backend, space) = backend(rm);
        let (from, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        let (to, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        backend.preserve_contents(&mut AreaOnly(AREA), space, from, to, 0x2000).unwrap();
        let widths: Vec<u32> = backend.device().rm.engine.copies.iter().map(|copy| copy.width).collect();
        assert_eq!(widths, [0x2000], "it ran on the new channel");
        assert_eq!(backend.take_fault(), Some(space), "one stall, one fault");
        assert_eq!(backend.take_fault(), None);
        // The card comes back. The hung channel was closed before the windows went, so nothing it
        // held runs against them, which would be a read of an unmapped window.
        backend.device_mut().rm.run_engine();
        let rm = &backend.device().rm;
        assert!(rm.engine.faults.is_empty(), "{:?}", rm.engine.faults);
        assert_eq!(rm.engine.copies.len(), 1);
        assert!(windows_empty(rm));
    }

    #[test]
    fn a_copy_waiting_behind_a_hung_move_runs_again_ahead_of_it() {
        let mut rm = FakeRm::new();
        rm.engine.running = true;
        rm.engine.hang_next_channels = 1;
        let (mut backend, space) = backend(rm);
        let mut host = AreaOnly(AREA);
        let frame = SlotCopy { own_space: space, ..slot_copy(None) };
        assert!(matches!(backend.start_frame_copy(&mut host, &frame), StagingStart::Running));
        let (from, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        let (to, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        backend.preserve_contents(&mut host, space, from, to, 0x2000).unwrap();
        let rm = &backend.device().rm;
        let targets: Vec<u64> = rm.engine.copies.iter().map(|copy| copy.target).collect();
        assert_eq!(targets, [frame.slot_address, WINDOW], "the frame, then the move");
        assert!(window_faults(rm).is_empty(), "{:?}", rm.engine.faults);
        assert_eq!(backend.poll_copy(Instant::now()), Some(Status::SUCCESS));
    }

    #[test]
    fn a_read_that_times_out_twice_leaves_the_callers_bytes_alone() {
        let mut rm = FakeRm::new();
        rm.engine.running = true;
        rm.engine.hang_next_channels = 2;
        let (mut backend, space) = backend(rm);
        let (from, _) = backend.allocate_video_memory(0x1000, MemoryKind::PLAIN).unwrap();
        let mut bytes = [0xA5; 16];
        assert!(backend.read_memory_start(&mut AreaOnly(AREA), space, from, &mut bytes).is_err());
        assert_eq!(bytes, [0xA5; 16]);
        assert_eq!(backend.take_fault(), Some(space));
        assert!(windows_empty(&backend.device().rm));
    }

    #[test]
    fn a_move_that_hangs_on_two_channels_fails_the_copy_under_way_and_leaves_nothing_behind() {
        let mut rm = FakeRm::new();
        rm.engine.running = true;
        rm.engine.hang_next_channels = 2;
        let (mut backend, space) = backend(rm);
        let mut host = AreaOnly(AREA);
        let frame = SlotCopy { own_space: space, ..slot_copy(None) };
        assert!(matches!(backend.start_frame_copy(&mut host, &frame), StagingStart::Running));
        let (from, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        let (to, _) = backend.allocate_video_memory(0x2000, MemoryKind::PLAIN).unwrap();
        assert!(backend.preserve_contents(&mut host, space, from, to, 0x2000).is_err());
        assert_eq!(backend.take_fault(), Some(space));
        assert_eq!(backend.take_fault(), None, "one move, one fault, however it ends");
        // The third channel is idle, which would read as the frame copy done.
        assert_eq!(backend.poll_copy(Instant::now()), Some(Status::UNSUCCESSFUL));
        backend.device_mut().rm.run_engine();
        let rm = &backend.device().rm;
        assert!(rm.engine.copies.is_empty(), "both hung channels were closed: {:?}", rm.engine.copies);
        assert!(rm.engine.faults.is_empty(), "{:?}", rm.engine.faults);
        assert!(windows_empty(rm));
    }
}
