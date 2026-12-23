//! Copies to the staging surface, which the guest's display reads.
//!
//! A paravirtual GPU has no screen, so the guest's kernel reads frames from a staging surface. A copy
//! must wait for its frame, and the copy itself takes time. In the blocking order, which is the
//! default, the message thread does both. In the held order a copy that can't finish at once
//! becomes a job here, its reply is held, and the rest of this comment applies.
//!
//! The guest thread that sent it waits for the reply, so nothing that thread does can get ahead
//! of the copy. Three things keep the rest in order: jobs run one at a time, in order; the queues
//! it reads are held until it is done, as their next frame may draw into this image; and a message
//! that frees or moves a surface in use is parked until the jobs are done.
//!
//! A screen's frame then has a copy into the frame ring too, in `frame_ring.rs`. It reads the same
//! image, so in either order the guest's reply waits for it, and all of the above covers it.

use super::copy_bounds::{Rows, copy_fits, refusal_level};
use super::{Answer, Handled, HeldReply, ReplyTicket, Session, answer_status, services};
use crate::config::CopyOrder;
use crate::frames::SlotInFlight;
use crate::pending::{GateStep, Pending, Target};
use crate::timing::HeldFor;
use guesthouse_backend::{Backend, GuestMemory, StagingCopy, StagingStart};
use guesthouse_messages::Status;
use guesthouse_messages::queue::CopyToStaging;
use guesthouse_messages::wire::put_u32;
use std::collections::VecDeque;
use std::thread;
use std::time::{Duration, Instant};

const FRAME_WAIT_STEP: Duration = Duration::from_micros(100);

/// A copy that has not finished.
#[derive(Debug)]
pub(crate) struct CopyJob {
    id: u64,
    ticket: Option<ReplyTicket>,
    copy: StagingCopy,
    handles: [u32; 2],
    targets: Vec<Target>,
    deadline: Instant,
    held_since: Instant,
    running: bool,
    /// The copy into the frame ring that follows this one, once it's under way.
    slot: Option<SlotInFlight>,
    /// What the guest will hear, which comes from the staging copy alone.
    status: Status,
}

/// A message that has to wait for the copies.
#[derive(Debug)]
pub(crate) struct Parked {
    message: Vec<u8>,
    ticket: Option<ReplyTicket>,
    since: Instant,
}

impl<B: Backend, M: GuestMemory> Session<B, M> {
    pub(super) fn copy_to_staging(&mut self, message: &[u8], out: &mut Vec<u8>) -> Handled {
        let request = CopyToStaging::parse(message)?;
        let shapes = |handle| self.allocations.get(&handle).and_then(|allocation| allocation.surface);
        let (Some(source), Some(target)) = (shapes(request.source), shapes(request.target)) else {
            answer_status(Status::INVALID_PARAMETER, out);
            return Ok(());
        };
        let rectangle = request.source_rectangle;
        let sizes = (self.allocations[&request.source].size, self.allocations[&request.target].size);
        let pixel = self.backend.copy_pixel_bytes(&source);
        let read = Rows::read_by(&rectangle, pixel);
        let written = Rows::written_by(&rectangle, request.target_left, request.target_top, pixel);
        let fits = read.zip(written).is_some_and(|(read, written)| {
            copy_fits(&self.backend, pixel, &read, (&source, sizes.0), &written, (&target, sizes.1))
        });
        if !fits {
            // The GPU would take a size like this as a very long copy, which nothing can interrupt.
            self.copies_refused += 1;
            log::log!(
                refusal_level(self.copies_refused),
                "refused a copy of {rectangle:?} to ({}, {}) from {source:?} in {:#x} bytes to {target:?} in {:#x} bytes",
                request.target_left,
                request.target_top,
                sizes.0,
                sizes.1
            );
            answer_status(Status::UNSUCCESSFUL, out);
            return Ok(());
        }
        let target_guest_address = self.allocations[&request.target].guest_address;
        // The kernel's display queue sends no private data, but an AMD program's present to its own
        // staging surface has none either. So the source decides too: the screen is shown from
        // primaries, DWM's or a fullscreen program's, and a windowed program's back buffer isn't one.
        let from_primary = self.allocations[&request.source].primary;
        let is_screen = target_guest_address.is_some() && request.private_size == 0 && from_primary;
        if !self.work_allowed() && !is_screen {
            // Copies run on the card like any other work. The screen's still goes, so the guest can
            // be seen, and restarted.
            answer_status(Status::UNSUCCESSFUL, out);
            return Ok(());
        }
        let context = std::iter::once(request.context);
        let targets = self.queue_targets(context.clone());
        let source_address = self.surface_address(request.source)?;
        let target_address = self.surface_address(request.target)?;
        let copy = StagingCopy {
            source,
            target,
            source_address,
            target_address,
            left: rectangle.left,
            top: rectangle.top,
            right: rectangle.right,
            bottom: rectangle.bottom,
            target_left: request.target_left,
            target_top: request.target_top,
            target_guest_address,
            is_screen,
            own_space: self.own_space()?,
        };
        log::debug!(
            "copy {:#x} to {:#x}, {rectangle:?}, to ({}, {}), {}x{} colour {:#x} pitch {} tiling {:?} in {:#x} bytes to {}x{} pitch {} tiling {:?} in {:#x} bytes, screen {is_screen}",
            request.source,
            request.target,
            copy.target_left,
            copy.target_top,
            source.width,
            source.height,
            source.colour,
            source.pitch,
            source.tiling,
            sizes.0,
            target.width,
            target.height,
            target.pitch,
            target.tiling,
            sizes.1
        );
        let now = Instant::now();
        // A paused VM's frame waits for its work however long that takes: see `pause`.
        let start = self.clock_now();
        let deadline = start + self.config.frame_wait;
        let handles = [request.source, request.target];
        if self.config.copy_order == CopyOrder::Blocking {
            let status = self.copy_now(&copy, handles, &targets, deadline);
            self.timings.reply_released(HeldFor::Copy, now.elapsed());
            log::debug!("copy finished with status {:#x} in {:?}", status.0, now.elapsed());
            answer_status(status, out);
            return Ok(());
        }
        if self.copies.is_empty() && (self.targets_reached(&targets) || start >= deadline) {
            if let StagingStart::Finished(status) =
                self.backend.start_staging_copy(&mut services!(self), &copy)
            {
                let slot = self.after_staging(&copy, handles, status);
                if slot.is_none() {
                    answer_status(status, out);
                    return Ok(());
                }
                self.add_job(request.context, handles, copy, targets, deadline, true);
                let job = self.copies.back_mut().expect("added just above");
                (job.slot, job.status) = (slot, status);
                self.hold_reply();
                return Ok(());
            }
            self.add_job(request.context, handles, copy, targets, deadline, true);
        } else {
            self.add_job(request.context, handles, copy, targets, deadline, false);
        }
        self.hold_reply();
        Ok(())
    }

    /// Waits for the frame, however briefly, and does the whole copy on this thread.
    fn copy_now(
        &mut self,
        copy: &StagingCopy,
        handles: [u32; 2],
        targets: &[Target],
        deadline: Instant,
    ) -> Status {
        let status = match self.copy_after_work(copy, targets, deadline) {
            Some(status) => status,
            None => {
                while !self.targets_reached(targets) && Instant::now() < deadline {
                    thread::sleep(FRAME_WAIT_STEP);
                }
                match self.backend.start_staging_copy(&mut services!(self), copy) {
                    StagingStart::Finished(status) => status,
                    StagingStart::Running => self.wait_for_copy(),
                }
            }
        };
        if let Some(slot) = self.after_staging(copy, handles, status) {
            let has_sync = self.frames.ring_of(slot.generation).is_some_and(|r| r.sync.is_some());
            if has_sync {
                self.track_async_ring_copy(slot.generation, slot.slot, Instant::now());
                self.ring_copy_ended(slot, Status::SUCCESS);
            } else {
                let slot_status = self.wait_for_copy();
                self.ring_copy_ended(slot, slot_status);
            }
        }
        status
    }

    /// Has the card hold the copy until the frame is done, if the backend can, so the message thread
    /// doesn't wait for the frame in sleeps first. `None` if it can't, or the frame is done already.
    fn copy_after_work(
        &mut self,
        copy: &StagingCopy,
        targets: &[Target],
        deadline: Instant,
    ) -> Option<Status> {
        let after: Vec<Target> =
            targets.iter().copied().filter(|&(fence, value)| self.fence_value(fence) < value).collect();
        if after.is_empty() {
            return None;
        }
        let wait = deadline.checked_duration_since(Instant::now())?;
        self.backend.copy_staging_after(&mut services!(self), copy, &after, wait)
    }

    /// Waits for the copy under way to end, and gives how it ended. It does end, as the backend gives
    /// up a copy whose channel is dead.
    pub(super) fn wait_for_copy(&mut self) -> Status {
        loop {
            let ended = self.backend.poll_staging_copy(&mut services!(self), Instant::now());
            if let Some(status) = ended {
                return status;
            }
            // A copy takes microseconds, far less than any sleep.
            std::hint::spin_loop();
        }
    }

    /// The copy into the frame ring comes only after a staging copy that went well.
    fn after_staging(
        &mut self,
        copy: &StagingCopy,
        handles: [u32; 2],
        status: Status,
    ) -> Option<SlotInFlight> {
        if status == Status::SUCCESS { self.begin_ring_copy(copy, handles) } else { None }
    }

    fn add_job(
        &mut self,
        context: u32,
        handles: [u32; 2],
        copy: StagingCopy,
        targets: Vec<Target>,
        deadline: Instant,
        running: bool,
    ) {
        let id = self.next_copy;
        self.next_copy += 1;
        for queue in self.live_queues_of(context) {
            let gate = self.gates.entry(queue);
            let gate = gate.or_insert_with(|| {
                self.pending.push(Pending::Gate { queue });
                VecDeque::new()
            });
            gate.push_back(GateStep::Copy { id });
        }
        let ticket = self.ticket;
        let held_since = Instant::now();
        let (slot, status) = (None, Status::SUCCESS);
        self.copies.push_back(CopyJob {
            id,
            ticket,
            copy,
            handles,
            targets,
            deadline,
            held_since,
            running,
            slot,
            status,
        });
    }

    /// Moves each waiting copy's wait for its frame later, after a pause of the VM.
    pub(super) fn shift_copy_deadlines(&mut self, by: Duration) {
        self.copies.iter_mut().for_each(|job| crate::pending::later(&mut job.deadline, by));
    }

    pub(crate) fn copy_is_active(&self, id: u64) -> bool {
        self.copies.iter().any(|job| job.id == id)
    }

    /// Moves the first job along, and the ones after it if that frees them to go.
    pub(super) fn poll_copies(&mut self, now: Instant) {
        while let Some(mut job) = self.copies.pop_front() {
            let status = if job.running {
                self.backend.poll_staging_copy(&mut services!(self), now)
            } else if self.frame_wants_copy_engine() {
                // A frame from the display driver goes first, or a guest that copies to its basic
                // display all the time would keep the engine and no frame would land.
                None
            } else if self.targets_reached(&job.targets) || (!self.is_paused() && now >= job.deadline) {
                job.running = true;
                match self.backend.start_staging_copy(&mut services!(self), &job.copy) {
                    StagingStart::Finished(status) => Some(status),
                    StagingStart::Running => None,
                }
            } else {
                None
            };
            let Some(status) = status else {
                self.copies.push_front(job);
                return;
            };
            if let Some(slot) = job.slot.take() {
                self.ring_copy_ended(slot, status);
            } else {
                job.status = status;
                job.slot = self.after_staging(&job.copy, job.handles, status);
                if job.slot.is_some() {
                    self.copies.push_front(job);
                    return;
                }
            }
            let status = job.status;
            self.timings.reply_released(HeldFor::Copy, job.held_since.elapsed());
            log::debug!("copy finished with status {:#x}, held {:?}", status.0, job.held_since.elapsed());
            if let Some(ticket) = job.ticket {
                let mut bytes = Vec::with_capacity(4);
                put_u32(&mut bytes, status.0);
                self.replies.push(HeldReply { ticket, bytes });
            }
        }
        self.run_parked();
    }

    /// Copies the card still runs go on, but what was held for the guest's last start is dropped:
    /// their replies, and the messages parked behind them.
    pub(super) fn forget_held_for_the_last_start(&mut self) {
        self.copies.iter_mut().for_each(|job| job.ticket = None);
        self.parked.clear();
    }

    /// Whether a copy is on the copy engine now. One still waiting for its frame hasn't started, and
    /// a guest that copies to its basic display all the time always has one of those.
    pub(super) fn copy_engine_busy(&self) -> bool {
        self.copies.iter().any(|job| job.running) || self.frames.async_copy.is_some()
    }

    /// Whether a running or waiting copy uses this allocation.
    pub(super) fn copy_uses(&self, handle: u32) -> bool {
        self.copies.iter().any(|job| job.handles.contains(&handle))
    }

    /// Sets a message aside until the copies are done. It runs again from the start then.
    pub(super) fn park(&mut self, message: &[u8]) {
        let since = Instant::now();
        self.parked.push_back(Parked { message: message.to_vec(), ticket: self.ticket, since });
        self.hold_reply();
    }

    fn run_parked(&mut self) {
        let mut out = Vec::new();
        for parked in std::mem::take(&mut self.parked) {
            let answer = self.handle_message(&parked.message, parked.ticket, &mut out);
            if let (Answer::Now, Some(ticket)) = (answer, parked.ticket) {
                self.timings.reply_released(HeldFor::Parked, parked.since.elapsed());
                self.replies.push(HeldReply { ticket, bytes: out.clone() });
            }
        }
    }
}
