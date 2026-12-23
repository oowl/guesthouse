//! One A380 render batch whose reported byte count covers the final two PIPE_CONTROLs
//! and MI_BATCH_BUFFER_END. The submitted VA also covers a prefix of 37 MI_NOOPs
//! and the 0x6204 write already exercised by the guest-register probe.
//!
//! Match the whole instruction stream. Looking for an end further into an arbitrary
//! page would also find ends left by earlier submissions to the same page.

use super::CardWork;
use crate::protocol::command_header::a380_render_header;
use crate::xe::batch;
use crate::xe::plan::{Backing, HOST_PAGE};
use guesthouse_backend::{CommandBuffer, HostServices, MemoryId, SpaceId, Work, WorkSource};

const REPORTED: usize = 52;
const PREFIX: usize = 160;
pub(super) const TOTAL: usize = PREFIX + REPORTED;
const SHARED: u64 = 256 << 10;
const REGISTER_AT: usize = PREFIX - 4 * batch::LOAD_REGISTER_DWORDS;

// Xe HPG PIPE_CONTROL, from Intel's compute-runtime (see THIRD-PARTY.md).
// Six dwords, with no post-sync write, address or immediate data.
const PIPE_CONTROL: u32 = (3 << 29) | (3 << 27) | (2 << 24) | (6 - 2);
const INVALIDATE_L3_READ_ONLY: u32 = 1 << 10; // In the first dword.

// Second dword of the first PIPE_CONTROL.
const FLUSH_DEPTH: u32 = 1;
const FLUSH_DATA: u32 = 1 << 5;
const DISABLE_INDIRECT_STATE_POINTERS: u32 = 1 << 9;
const FLUSH_RENDER_TARGET: u32 = 1 << 12;
const STALL_COMMAND_STREAMER: u32 = 1 << 20;
const FLUSH_TILE: u32 = 1 << 28;
const FLUSH_L3_FABRIC: u32 = 1 << 30;
const FLUSH: u32 = FLUSH_DEPTH
    | FLUSH_DATA
    | DISABLE_INDIRECT_STATE_POINTERS
    | FLUSH_RENDER_TARGET
    | STALL_COMMAND_STREAMER
    | FLUSH_TILE
    | FLUSH_L3_FABRIC;

// Second dword of the second PIPE_CONTROL.
const INVALIDATE_STATE: u32 = 1 << 2;
const INVALIDATE_CONSTANTS: u32 = 1 << 3;
const INVALIDATE_VERTEX_FETCH: u32 = 1 << 4;
const INVALIDATE_TEXTURE: u32 = 1 << 10;
const INVALIDATE_INSTRUCTIONS: u32 = 1 << 11;
const INVALIDATE: u32 = INVALIDATE_STATE
    | INVALIDATE_CONSTANTS
    | INVALIDATE_VERTEX_FETCH
    | INVALIDATE_TEXTURE
    | INVALIDATE_INSTRUCTIONS;

fn trailer() -> impl Iterator<Item = u32> {
    let flush = [PIPE_CONTROL, FLUSH, 0, 0, 0, 0];
    let invalidate = [PIPE_CONTROL | INVALIDATE_L3_READ_ONLY, INVALIDATE, 0, 0, 0, 0];
    flush.into_iter().chain(invalidate).chain([batch::BATCH_END])
}

fn matches_stream(bytes: &[u8; TOTAL]) -> bool {
    let (words, _) = bytes[REGISTER_AT..].as_chunks::<4>();
    bytes[..REGISTER_AT].iter().all(|&b| b == 0)
        && words
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .eq(batch::load_register(0x6204, 0x2020_2020).into_iter().chain(trailer()))
}

/// Keep the identity of the backing for a second check at the doorbell.
#[derive(Clone, Copy, Debug)]
pub(super) struct Checked(MemoryId, u64);

impl CardWork {
    pub(super) fn prefixed_render(
        &mut self,
        host: &dyn HostServices,
        work: &Work<'_>,
        commands: CommandBuffer,
    ) -> Option<Checked> {
        if !self.a380_prefix
            || commands.length != REPORTED as u32
            || work.source != WorkSource::HardwareQueue
            || work.node != 0
            || work.fence_value < 2
            || commands.address == 0
            || !commands.address.is_multiple_of(HOST_PAGE)
            || !a380_render_header(work.private)
        {
            return None;
        }
        let queue = self.queues.get(&work.queue)?;
        if queue.space != work.space || queue.ordinary.is_none() || queue.ring.is_some() {
            return None;
        }
        let address = commands.address;
        let span = host.shared_span(work.space, address)?;
        let space = self.spaces.get(&work.space)?;
        let (id, offset) = space.holding(address, HOST_PAGE)?;
        if span.mapping_length != SHARED
            || span.offset_in_mapping != offset
            || span.offset_in_mapping.checked_add(HOST_PAGE)? > SHARED
            || space.mapped_from(address) != Some(SHARED - offset)
            || !matches!(self.blocks.get(&id)?.backing, Backing::HostPages { .. })
        {
            return None;
        }
        let mut bytes = [0; TOTAL];
        if host.read_guest_span(work.space, address, &mut bytes) != Some(TOTAL) || !matches_stream(&bytes) {
            return None;
        }
        let checked = Checked(id, offset);
        self.still_prefixed(work.space, address, checked).then_some(checked)
    }

    pub(super) fn still_prefixed(
        &mut self,
        space: SpaceId,
        address: u64,
        Checked(id, offset): Checked,
    ) -> bool {
        let mut bound = [0; TOTAL];
        self.spaces.get(&space).and_then(|s| s.holding(address, HOST_PAGE)) == Some((id, offset))
            && self.cpu_view(id).is_ok_and(|view| view.read(offset, &mut bound))
            && matches_stream(&bound)
    }
}
