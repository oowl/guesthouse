// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The guest's frames for other processes, with `--frames NAME`: the Guesthouse app's screen and
//! remoteman's host piece read them by that bootstrap name, up to four readers at once.
//!
//! This is QEMU's `frame-export` for the device in this process, and speaks the same protocol
//! through the same files (`shim/rmframes/`, whose `rmframes.h` says how it works). Each frame
//! the guest shows is copied on the GPU into one of a few IOSurfaces no reader is reading, and
//! every reader is told which one. The export can also be busy while draining the old size
//! or waiting for the GPU. It counts blocked guest submissions and retries the newest picture.
//!
//! The work runs on a thread of its own, so Kosmodrom's threads only put a word on a channel.
//! What readers say back is taken on rmframes' own queue, which also hears when one dies and
//! frees what it held.
//!
//! A late reader gets the newest completed slot from rmframes. `GUESTHOUSE_KOSM_IDLE_EXPORT=1`
//! coalesces unwatched copies only with the frame sync broker disabled. The value `sync` also
//! allows this with the broker enabled. A late reader and a control socket snapshot then wait
//! for the outstanding picture.
//! What is left here is a frame that found no free slot: the newest picture is then owed to the
//! readers, and handed out as soon as a slot is free again, [`LOOK_EVERY`] at most, even if the
//! guest shows nothing new.
//!
//! Kosmodrom's display (Mesa's `bridge/remote/PROTOCOL.md` section 7): the guest shows a surface
//! ([`Shown::Surface`], from the dylib's ring thread) that Kosmodrom's library keeps itself, and
//! its word brings the library's texture over the guest's pages ([`Show::texture`]). It is copied
//! into a slot on a queue of the export's own (`crate::own`), and each such word is answered
//! ([`Show::told`]) once its copy is committed, or at once if nothing can be shown for it. A
//! surface may be of any size: the slots are made anew for it here. The cursor comes the same way
//! ([`Shown::Cursor`], with [`Shown::CursorGlyph`] for its picture), and a surface the guest gives
//! up is let go of ([`Shown::Forget`]). Before the guest's driver starts, the picture is the
//! firmware's framebuffer (`early`).

mod counts;
pub mod early;
mod plan;
mod publisher;

pub use counts::Counts;
use counts::{note_copied, note_zero_copy};
use plan::{Outcome, Plan};
pub use publisher::Publisher;
use publisher::{DirectCheck, pvg_export_defer, pvg_export_fill_slot, pvg_export_readers};

use crate::display::{Glyph, Showing, ShownSurface};
use crate::own;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the thread tries again to hand out a picture that found no free slot, while the
/// guest shows nothing new.
pub const LOOK_EVERY: Duration = Duration::from_millis(20);
/// Maximum concurrent async Metal frame exports in flight so GPU copies pipeline without
/// starving readers of the 8-slot pool.
const MAX_IN_FLIGHT: usize = 2;
/// The format of a surface shown through Kosmodrom's display:
/// BGRA8 SDR, packed BGR10A2 PQ (`l10r`), or half-float linear scRGB (`RGhA`).
pub(crate) const FORMAT_BGRA: u32 = 0x4247_5241;
pub(crate) const FORMAT_L10R: u32 = u32::from_be_bytes(*b"l10r");
pub(crate) const FORMAT_RGHA: u32 = 0x5247_6841;

/// The answer to a guest's word that a surface is shown: its `seq`, and whether its picture went
/// out. Called once for the newest word at least, from the export's thread.
pub type ShowTold = Arc<dyn Fn(u64, bool) + Send + Sync>;

/// A surface Kosmodrom's display shows from now on. Every field is the guest's word.
pub struct Show {
    pub surface: ShownSurface,
    /// Pixel format matching the `rmframes` slot format for the transfer function.
    pub format: u32,
    /// Counts the guest's shows; the answer names it.
    pub seq: u64,
    pub told: ShowTold,
    /// The library's texture over the surface (protocol 1.9); none if it gave none.
    pub texture: Option<Arc<own::Texture>>,
    /// Optional retained helper-owned `IOSurfaceRef` backing this scanout surface for zero-copy
    /// direct publish without Copy 1 GPU blit.
    pub iosurface: Option<Arc<own::IoSurface>>,
    /// Optional GPU shared event and value to wait on before reading `texture`
    /// (`KOSM_FEATURE_SHOW_WAIT`).
    pub wait: Option<(own::WaitEvent, u64)>,
}

/// Whether readers get the guest's own scanout buffer instead of a copy of it
/// (`GUESTHOUSE_KOSM_ZERO_COPY_SCANOUT=1`, off without it).
///
/// It saves a copy on the GPU per frame, and it can tear: a reader that holds such a slot keeps this
/// process from handing it out again, but not the guest from drawing. The guest has the buffer back
/// once its next frame is answered, which waits for no reader, and draws the next picture into the
/// one still being read.
pub(crate) fn zero_copy_scanout_enabled() -> bool {
    zero_copy_scanout_from_env(std::env::var("GUESTHOUSE_KOSM_ZERO_COPY_SCANOUT").ok().as_deref())
}

fn zero_copy_scanout_from_env(val: Option<&str>) -> bool {
    matches!(val, Some("1"))
}

/// A picture copied out of a slot: width, height, and four bytes a pixel, blue first (BGRA), or
/// eight, four halves red first (RGhA); the length says which.
pub type Copied = Option<(u32, u32, Vec<u8>)>;

/// What Kosmodrom's library and the process tell the export, from their own threads.
pub enum Shown {
    /// The guest showed a surface through Kosmodrom's display.
    Surface(Show),
    /// The control socket asks for the picture last copied from such a surface.
    Copy(Sender<Copied>),
    /// An async export command buffer finished on the GPU.
    Completed,
    /// The guest set a new cursor bitmap.
    CursorGlyph(Glyph),
    /// Kosmodrom's display: where the cursor's hot spot is and whether the cursor shows.
    Cursor { x: i32, y: i32, shown: bool },
    /// Kosmodrom's display: the guest gives up the surface with this mapping id.
    Forget(u32),
    /// The firmware's framebuffer, or none any more.
    Early(Option<early::Picture>),
    /// The process is ending: the thread lets go of the display's picture and ends.
    Stop,
}

/// The export's thread: the publisher, the display's picture and the counts.
struct Export {
    publisher: Arc<Publisher>,
    /// The queue for copies of surfaces Kosmodrom's library keeps, made when the first comes.
    own: Option<own::Queue>,
    /// The library's texture over the surface on show, if it is one the library keeps.
    texture: Option<Arc<own::Texture>>,
    /// The library's helper-owned `IOSurfaceRef` for zero-copy direct publish, if available.
    iosurface: Option<Arc<own::IoSurface>>,
    /// Optional GPU wait event for the pending frame, cleared once its export command buffer is
    /// committed.
    wait: Option<(own::WaitEvent, u64)>,
    counts: Arc<Counts>,
    in_flight: Arc<AtomicUsize>,
    /// All in-flight copies use the same publication mode.
    gpu_sync: bool,
    zero_copy_enabled: bool,
    wake: Sender<Shown>,
    plan: Plan,
    idle_export: bool,
    /// One control request at a time. True once its picture has been submitted.
    snapshot: Option<(Sender<Copied>, bool)>,
    cursor_shown: bool,
    cursor_dirty: bool,
    /// Where the cursor is, as Kosmodrom's display last said.
    kosm_cursor: Option<(i32, i32)>,
    /// The slots' size and format, if there are slots.
    size: Option<(u32, u32, u32)>,
    /// The surface Kosmodrom's display shows.
    surface: Option<ShownSurface>,
    surface_format: u32,
    /// The guest's newest word of such a surface that has no answer yet.
    untold: Option<(u64, ShowTold)>,
    /// The slot the last surface's copy went into and its picture's size, once the GPU is done
    /// with it: (index, width, height), or none. For the control socket's `frame`.
    copied: Arc<Mutex<Option<(i32, u32, u32)>>>,
    /// The firmware's framebuffer while it is on, and when it was last copied (`early`).
    early: Option<(early::Picture, Option<std::time::Instant>)>,
    /// Keep track of the first announcement across driver takeover and warm restarts.
    early_seen: bool,
}

impl Drop for Export {
    fn drop(&mut self) {
        // The thread ends: no texture stays over a guest's surface.
        self.texture = None;
        self.iosurface = None;
        self.wait = None;
    }
}

impl Export {
    /// Keep a still-running callback from writing into the next picture's record.
    fn clear_copy(&mut self) {
        if self.idle_export && Arc::get_mut(&mut self.copied).is_none() {
            self.copied = Arc::new(Mutex::new(None));
        } else {
            *self.copied.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// Encodes the newest picture into a free slot on the export GPU queue without blocking;
    /// Metal's completion handler publishes the slot and wakes this thread.
    fn hand_out(&mut self) -> Outcome {
        if self.idle_export {
            let Some(surface) = self.surface else { return Outcome::NotDrawn };
            if self.texture.is_none() {
                return Outcome::Refused;
            }
            // SAFETY: the publisher is live. Only this thread can acquire a slot.
            let readers = unsafe { pvg_export_readers(self.publisher.0) };
            if readers == 0 {
                // SAFETY: only the drawing thread marks older jobs. Keep their slot holds
                // intact and mark them before acknowledging the flip.
                unsafe { pvg_export_defer(self.publisher.0) };
            }
            if self.snapshot_busy() {
                return Outcome::NoSlot;
            }
            let resize = needs_new_slots(self.size, surface.width, surface.height, self.surface_format);
            // Never defer a GPU-fence-pipelined frame (`self.wait.is_some()`): answering
            // `told(seq, true)` before the producer GPU completes would advance VRR pacing and
            // allow premature buffer reuse while the producer is still rendering.
            if self.wait.is_none()
                && surface.mapping & own::OWN != 0
                && self.plan.defer(Instant::now(), readers, self.snapshot.is_some(), resize)
            {
                return Outcome::Deferred;
            }
        }
        if self.in_flight.load(Ordering::Acquire) >= MAX_IN_FLIGHT {
            return Outcome::NoSlot;
        }
        if let Some(surface) = self.surface
            && needs_new_slots(self.size, surface.width, surface.height, self.surface_format)
        {
            // A surface of another size or format than the slots. The slots are made anew once no
            // copy is on its way into the old ones; until then the picture is owed.
            if self.in_flight.load(Ordering::Acquire) > 0 {
                return Outcome::NoSlot;
            }
            self.new_slots(surface.width, surface.height, self.surface_format);
        }
        // A plain copy gets its sequence at completion, a GPU announcement before commit.
        // On a broker transition retry the newest picture after the old callbacks have
        // queued their publications. Otherwise an older plain frame can arrive last.
        let event = self.publisher.next_gpu_event();
        if event.is_some() != self.gpu_sync && self.in_flight.load(Ordering::Acquire) != 0 {
            return Outcome::NoSlot;
        }
        // Try zero-copy direct publish first when the shown surface is already backed by a
        // compatible, uncontended helper-owned IOSurface.
        if self.zero_copy_enabled
            && let (Some(surface), Some(iosurface)) = (self.surface, self.iosurface.clone())
        {
            let format = self.surface_format;
            let direct_slot =
                match self.publisher.check_direct(&iosurface, surface.width, surface.height, format) {
                    DirectCheck::Ready(slot) => Some(slot),
                    DirectCheck::NeedsRegister => {
                        if self.in_flight.load(Ordering::Acquire) > 0 {
                            return Outcome::NoSlot;
                        }
                        self.publisher.register_direct(&iosurface, surface.mapping)
                    }
                    DirectCheck::Incompatible => None,
                };
            if let Some(index) = direct_slot
                && let Some(generation) = self.publisher.acquire_direct(index)
            {
                self.gpu_sync = event.is_some();
                if self.idle_export {
                    self.clear_copy();
                }
                // Fast path: producer already finished on GPU and no GPU-sync reader event ->
                // publish directly on CPU with zero Metal command buffers and zero GPU blits.
                if event.is_none() && self.wait.is_none() {
                    self.publisher.publish_slot(index, generation);
                    note_zero_copy(&self.counts, &self.copied, index, surface);
                    return Outcome::Published;
                }
                if self.own.is_none() {
                    self.own = own::Queue::new();
                }
                if let Some(ref queue) = self.own {
                    let in_flight = Arc::clone(&self.in_flight);
                    in_flight.fetch_add(1, Ordering::AcqRel);
                    let copied = Arc::clone(&self.copied);
                    let deferred_told = if self.wait.is_some() {
                        Arc::new(Mutex::new(self.untold.take()))
                    } else {
                        Arc::new(Mutex::new(None))
                    };
                    let wait = self.wait.as_ref().map(|(ev, val)| (ev, *val));
                    let drawn = if let Some((event, signal_value)) = event {
                        let host_time = Publisher::now();
                        let seq_cell = Arc::new(AtomicU64::new(0));
                        let ready_publisher = Arc::clone(&self.publisher);
                        let ready_seq = Arc::clone(&seq_cell);
                        let ready: Box<dyn FnOnce() + Send> = Box::new(move || {
                            let seq = ready_publisher.publish_gpu(index, generation, host_time, signal_value);
                            ready_seq.store(seq, Ordering::Release);
                        });
                        let done_publisher = Arc::clone(&self.publisher);
                        let done_counts = Arc::clone(&self.counts);
                        let done_flight = Arc::clone(&self.in_flight);
                        let done_wake = self.wake.clone();
                        let done_seq = Arc::clone(&seq_cell);
                        let done_told = Arc::clone(&deferred_told);
                        let done = Box::new(move |completed: bool, _gpu_ns: u64| {
                            let seq = done_seq.load(Ordering::Acquire);
                            done_publisher.complete_gpu(index, generation, host_time, seq, completed);
                            if !completed {
                                done_counts.failed.fetch_add(1, Ordering::Relaxed);
                            } else {
                                note_zero_copy(&done_counts, &copied, index, surface);
                            }
                            if let Some((show_seq, told)) =
                                done_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
                            {
                                if completed {
                                    done_counts.shown.fetch_add(1, Ordering::Relaxed);
                                }
                                told(show_seq, completed);
                            }
                            done_flight.fetch_sub(1, Ordering::Release);
                            let _ = done_wake.send(Shown::Completed);
                        });
                        // SAFETY: `event` lives on `Publisher` until `drain_in_flight` finishes.
                        unsafe { queue.show_direct(wait, Some((event, signal_value, ready)), done) }
                    } else {
                        let publisher = Arc::clone(&self.publisher);
                        let counts = Arc::clone(&self.counts);
                        let wake = self.wake.clone();
                        let done_told = Arc::clone(&deferred_told);
                        let done = Box::new(move |completed: bool, _gpu_ns: u64| {
                            if completed {
                                publisher.publish_slot(index, generation);
                                note_zero_copy(&counts, &copied, index, surface);
                            } else {
                                publisher.cancel_slot(index, generation);
                                counts.failed.fetch_add(1, Ordering::Relaxed);
                            }
                            if let Some((show_seq, told)) =
                                done_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
                            {
                                if completed {
                                    counts.shown.fetch_add(1, Ordering::Relaxed);
                                }
                                told(show_seq, completed);
                            }
                            in_flight.fetch_sub(1, Ordering::Release);
                            let _ = wake.send(Shown::Completed);
                        });
                        // SAFETY: no export shared event; wait event stays live through CB commit.
                        unsafe { queue.show_direct(wait, None, done) }
                    };
                    if drawn == Showing::Committed {
                        self.wait = None;
                        return Outcome::Published;
                    }
                    if self.untold.is_none() {
                        self.untold =
                            deferred_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
                    }
                    self.in_flight.fetch_sub(1, Ordering::Release);
                }
                self.publisher.cancel_slot(index, generation);
            }
            // Direct slot contended or incompatible: fall back seamlessly to GPU-blit slot pool.
            self.counts.zero_copy_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        let Some(slot) = self.publisher.acquire() else {
            return Outcome::NoSlot;
        };
        self.gpu_sync = event.is_some();
        let (index, generation) = (slot.index, slot.generation);
        let in_flight = Arc::clone(&self.in_flight);
        in_flight.fetch_add(1, Ordering::AcqRel);

        let surface = self.surface;
        let format = self.surface_format;
        if self.idle_export {
            self.clear_copy();
        }
        let copied = Arc::clone(&self.copied);
        // When GPU-fence pipelining waits on the producer commit, defer `told(seq, completed)`
        // until Metal finishes the wait+blit so DRM PAGE_FLIP_COMPLETE, VRR pacing, and buffer
        // reuse never run ahead of the producer's rendering.
        let deferred_told = if self.wait.is_some() {
            Arc::new(Mutex::new(self.untold.take()))
        } else {
            Arc::new(Mutex::new(None))
        };
        let drawn = if let Some((event, signal_value)) = event {
            let host_time = Publisher::now();
            let seq_cell = Arc::new(AtomicU64::new(0));
            let ready_publisher = Arc::clone(&self.publisher);
            let ready_seq = Arc::clone(&seq_cell);
            let ready: Box<dyn FnOnce() + Send> = Box::new(move || {
                let seq = ready_publisher.publish_gpu(index, generation, host_time, signal_value);
                ready_seq.store(seq, Ordering::Release);
            });
            let done_publisher = Arc::clone(&self.publisher);
            let done_counts = Arc::clone(&self.counts);
            let done_flight = Arc::clone(&self.in_flight);
            let done_wake = self.wake.clone();
            let done_seq = Arc::clone(&seq_cell);
            let done_told = Arc::clone(&deferred_told);
            let done = Box::new(move |completed: bool, gpu_ns: u64| {
                let seq = done_seq.load(Ordering::Acquire);
                done_publisher.complete_gpu(index, generation, host_time, seq, completed);
                if !completed {
                    done_counts.failed.fetch_add(1, Ordering::Relaxed);
                } else if let Some(surface) = surface {
                    note_copied(&done_counts, &copied, index, surface, format, gpu_ns);
                }
                if let Some((show_seq, told)) =
                    done_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
                {
                    if completed {
                        done_counts.shown.fetch_add(1, Ordering::Relaxed);
                    }
                    told(show_seq, completed);
                }
                done_flight.fetch_sub(1, Ordering::Release);
                let _ = done_wake.send(Shown::Completed);
            });
            // SAFETY: `slot.texture` and `event` stay alive on `Publisher` until `drain_in_flight`
            // finishes after `done` runs.
            unsafe { self.put(surface, slot.texture, Some((event, signal_value, ready)), done) }
        } else {
            let publisher = Arc::clone(&self.publisher);
            let counts = Arc::clone(&self.counts);
            let wake = self.wake.clone();
            let done_told = Arc::clone(&deferred_told);
            let done = Box::new(move |completed: bool, gpu_ns: u64| {
                if completed {
                    publisher.publish_slot(index, generation);
                    if let Some(surface) = surface {
                        note_copied(&counts, &copied, index, surface, format, gpu_ns);
                    }
                } else {
                    publisher.cancel_slot(index, generation);
                    counts.failed.fetch_add(1, Ordering::Relaxed);
                }
                if let Some((show_seq, told)) =
                    done_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
                {
                    if completed {
                        counts.shown.fetch_add(1, Ordering::Relaxed);
                    }
                    told(show_seq, completed);
                }
                in_flight.fetch_sub(1, Ordering::Release);
                let _ = wake.send(Shown::Completed);
            });
            // SAFETY: the texture is the slot's, made on the display's device with the usage it
            // asked for, BGRA, and stays alive until all in-flight work drains before `resize` or drop.
            unsafe { self.put(surface, slot.texture, None, done) }
        };

        if drawn == Showing::Committed {
            self.wait = None;
            return Outcome::Published;
        }
        if self.untold.is_none() {
            self.untold = deferred_told.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        }
        self.in_flight.fetch_sub(1, Ordering::Release);
        self.publisher.cancel(slot);
        // A surface Metal gave no command buffer for is refused too.
        if surface.is_some() { Outcome::Refused } else { Outcome::NotDrawn }
    }

    /// Starts the picture on its way into a slot's texture: the copy of the surface on show,
    /// through the library's texture.
    ///
    /// # Safety
    ///
    /// `slot` is a slot's live texture and `event`, if given, the publisher's shared event; both
    /// stay alive until `done` runs.
    unsafe fn put(
        &mut self,
        surface: Option<ShownSurface>,
        slot: *mut c_void,
        event: Option<(*mut c_void, u64, own::Ready)>,
        done: own::Done,
    ) -> Showing {
        // SAFETY: the caller vouches for the slot and the event.
        unsafe {
            match (surface, self.texture.clone()) {
                (Some(_), Some(texture)) => {
                    if self.own.is_none() {
                        self.own = own::Queue::new();
                    }
                    let wait = self.wait.as_ref().map(|(ev, val)| (ev, *val));
                    self.own
                        .as_ref()
                        .map_or(Showing::Failed, |queue| queue.show(&texture, slot, wait, event, done))
                }
                (Some(_), None) => Showing::Refused,
                (None, _) => Showing::Failed,
            }
        }
    }

    /// The surface on show is let go of: a new size, or a surface that was refused. A word of a
    /// surface still without an answer gets it, so no flip waits for one.
    fn display_takes_over(&mut self, shown: bool) {
        self.texture = None;
        self.iosurface = None;
        self.wait = None;
        self.surface = None;
        if let Some((to, _)) = self.snapshot.take() {
            let _ = to.send(None);
        }
        self.clear_copy();
        self.counts.by_kosm.store(false, Ordering::Relaxed);
        if let Some((seq, told)) = self.untold.take() {
            told(seq, shown);
        }
    }

    /// Takes a word that the guest shows a new picture. Of several, only the last surface's word
    /// is answered.
    fn take(&mut self, event: Shown) {
        match event {
            Shown::Surface(show) => {
                self.surface = Some(show.surface);
                self.surface_format = show.format;
                self.texture = show.texture;
                self.iosurface = show.iosurface;
                self.wait = show.wait;
                self.untold = Some((show.seq, show.told));
                self.counts.by_kosm.store(true, Ordering::Relaxed);
            }
            _ => self.display_takes_over(true),
        }
        self.plan.frame();
    }

    /// New slots of this size, and no copy of a surface in any of them.
    fn new_slots(&mut self, width: u32, height: u32, format: u32) {
        *self.copied.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if self.own.is_none() {
            self.own = own::Queue::new();
        }
        // The default device, which the copies' queue is on.
        let place = self.own.as_ref().map(|queue| (queue.metal_device(), own::SLOT_USAGE));
        // SAFETY: the device is the queue's, alive while it is.
        let made = place.map_or(0, |(metal, usage)| unsafe {
            self.publisher.resize(metal, usage, width, height, format)
        });
        eprintln!("pvg-host: {made} slots of {width} by {height} (format {format:#x}) for the frame export");
        self.size = (made > 0).then_some((width, height, format));
        self.counts.size.store(u64::from(width) << 32 | u64::from(height), Ordering::Relaxed);
    }

    /// The guest gives up a surface: nothing more is read from it, and the texture kept over it
    /// is let go of. If it is the one on show, its picture stays the one last handed out.
    fn forget(&mut self, mapping: u32) {
        self.publisher.forget_direct(mapping);
        if self.surface.is_some_and(|surface| surface.mapping == mapping) {
            if self.idle_export && (self.plan.try_again() || self.untold.is_some()) {
                // No late draw from the retired texture and no stale snapshot in its place.
                self.display_takes_over(false);
            }
            self.surface = None;
            self.texture = None;
            self.iosurface = None;
            self.wait = None;
            self.plan.tried(&Outcome::NotDrawn);
            if let Some((seq, told)) = self.untold.take() {
                told(seq, false);
            }
        }
    }

    /// Answers the control socket's `frame`: the last surface's picture, out of its slot.
    fn copy(&self, to: &Sender<Copied>) {
        let last = *self.copied.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let picture = last.and_then(|(index, width, height)| self.publisher.copy_slot(index, width, height));
        let _ = to.send(picture);
    }

    fn request(&mut self, to: Sender<Copied>) {
        if !self.idle_export {
            return self.copy(&to);
        }
        let submitted = !self.plan.try_again() && self.untold.is_none();
        self.snapshot = Some((to, submitted));
        self.snapshot_busy();
    }

    /// Let submitted work finish before reading. Hold off new draws, never flip replies.
    fn snapshot_busy(&mut self) -> bool {
        if matches!(self.snapshot, Some((_, true))) {
            if self.in_flight.load(Ordering::Acquire) != 0 {
                return true;
            }
            if let Some((to, _)) = self.snapshot.take() {
                self.copy(&to);
            }
        }
        false
    }

    /// The next word for the thread, within `LOOK_EVERY`. A `frame` of the control socket's is
    /// answered on the way, and a surface given up is let go of.
    fn next(&mut self, shown: &Receiver<Shown>) -> Result<Shown, RecvTimeoutError> {
        loop {
            if !self.idle_export || self.in_flight.load(Ordering::Acquire) == 0 {
                self.early_frame();
            }
            match shown.recv_timeout(LOOK_EVERY) {
                Ok(Shown::Copy(to)) => self.request(to),
                Ok(Shown::Forget(mapping)) => self.forget(mapping),
                Ok(Shown::Early(picture)) => self.early(picture),
                other => return other,
            }
            // A snapshot forces the pending draw. Repeated control or retirement messages
            // must not keep restarting the timeout without ever checking for a reader.
            if self.idle_export && self.plan.try_again() {
                self.try_now(false);
            }
        }
    }

    /// The next word if one waits.
    fn next_now(&mut self, shown: &Receiver<Shown>) -> Option<Shown> {
        loop {
            match shown.try_recv() {
                Ok(Shown::Copy(to)) => self.request(to),
                Ok(Shown::Forget(mapping)) => self.forget(mapping),
                Ok(Shown::Early(picture)) => self.early(picture),
                other => return other.ok(),
            }
        }
    }

    fn try_now(&mut self, from_guest: bool) {
        if self.idle_export && self.surface.is_none() {
            return; // A Forget or firmware takeover ended a batch before its draw.
        }
        let outcome = self.hand_out();
        if self.idle_export && outcome == Outcome::Published {
            self.plan.submitted(Instant::now());
            if let Some((_, submitted)) = &mut self.snapshot {
                *submitted = true;
            }
        }
        match outcome {
            Outcome::NoSlot if from_guest => self.counts.skipped.fetch_add(1, Ordering::Relaxed),
            Outcome::NotDrawn => self.counts.failed.fetch_add(1, Ordering::Relaxed),
            Outcome::Refused => self.counts.show_refused.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        self.plan.tried(&outcome);
        match reply_action(&outcome, self.wait.is_some()) {
            ReplyAction::Refused => {
                // The guest hears of it.
                self.display_takes_over(false);
            }
            ReplyAction::HoldForSlot => {
                // A wait-pipelined frame waits for a free slot so `told` stays ordered after GPU work.
            }
            ReplyAction::AnswerNow => {
                if let Some((seq, told)) = self.untold.take() {
                    // Committed or still owed (including unwatched idle deferral). The flip waits
                    // for neither the GPU nor a reader.
                    self.counts.shown.fetch_add(1, Ordering::Relaxed);
                    told(seq, true);
                }
            }
        }
    }

    /// Takes rmframes' own counts, which its queue moves on after a frame is published.
    fn count(&self) {
        let (sent, dropped, readers) = self.publisher.counts();
        self.counts.published.store(sent, Ordering::Relaxed);
        self.counts.dropped.store(dropped, Ordering::Relaxed);
        self.counts.readers.store(u64::from(readers), Ordering::Relaxed);
    }

    fn note_cursor(&mut self, event: Shown) {
        match event {
            Shown::CursorGlyph(glyph) => self.publisher.set_cursor_glyph(&glyph),
            Shown::Cursor { x, y, shown } => {
                self.counts.cursors.fetch_add(1, Ordering::Relaxed);
                self.kosm_cursor = Some((x, y));
                self.cursor_shown = shown;
                self.cursor_dirty = true;
            }
            _ => {}
        }
    }

    fn flush_cursor(&mut self) {
        if self.cursor_dirty {
            self.cursor_dirty = false;
            let (x, y) = self.kosm_cursor.unwrap_or((0, 0));
            self.publisher.set_cursor_state(x, y, self.cursor_shown);
        }
    }

    /// Waits for any committed GPU export command buffers to finish before freeing slot textures
    /// or ending the thread. Bounded so a wedged Metal queue cannot hang shutdown.
    fn drain_in_flight(&mut self, shown: &Receiver<Shown>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.in_flight.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                eprintln!(
                    "pvg-host: export shutdown timed out with {} copy(s) still in flight",
                    self.in_flight.load(Ordering::Acquire)
                );
                return;
            }
            // Once stopped, a late snapshot must not submit another delayed draw.
            match if self.idle_export { shown.recv_timeout(LOOK_EVERY) } else { self.next(shown) } {
                Ok(Shown::Completed) => self.count(),
                Ok(ev @ Shown::Surface(_)) => self.take(ev),
                Ok(ev @ (Shown::CursorGlyph(_) | Shown::Cursor { .. })) => {
                    self.note_cursor(ev);
                    self.flush_cursor();
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Serves until it is told to stop, or Kosmodrom's side has gone and the channel with it.
    fn run(mut self, shown: &Receiver<Shown>) {
        loop {
            match self.next(shown) {
                Ok(Shown::Copy(_) | Shown::Forget(_) | Shown::Early(_)) => {}
                Ok(Shown::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    self.drain_in_flight(shown);
                    return;
                }
                Ok(Shown::Completed) | Err(RecvTimeoutError::Timeout) => {
                    if self.plan.try_again() {
                        self.try_now(false);
                    }
                }
                Ok(ev @ (Shown::CursorGlyph(_) | Shown::Cursor { .. })) => {
                    self.note_cursor(ev);
                    if self.idle_export && self.plan.try_again() {
                        self.try_now(false);
                    }
                }
                Ok(first @ Shown::Surface(_)) => {
                    // Of surfaces that piled up only the last matters: it is the one on show.
                    self.take(first);
                    let mut stop = false;
                    while let Some(event) = self.next_now(shown) {
                        match event {
                            Shown::Stop => {
                                stop = true;
                                break;
                            }
                            ev @ Shown::Surface(_) => self.take(ev),
                            ev @ (Shown::CursorGlyph(_) | Shown::Cursor { .. }) => self.note_cursor(ev),
                            _ => {}
                        }
                    }
                    self.flush_cursor();
                    self.try_now(true);
                    if stop {
                        self.drain_in_flight(shown);
                        return;
                    }
                }
            }
            self.flush_cursor();
            self.snapshot_busy();
            self.count();
        }
    }
}

/// Starts the export's thread over what Kosmodrom's library hands it. It ends when it is told
/// [`Shown::Stop`]; the process tells it before the library goes.
pub fn start(
    publisher: Publisher,
    own: Option<own::Queue>,
    wake: Sender<Shown>,
    shown: Receiver<Shown>,
) -> (Arc<Counts>, std::thread::JoinHandle<()>) {
    let counts = Arc::new(Counts::default());
    let idle_export = idle_export_enabled(
        std::env::var("GUESTHOUSE_KOSM_IDLE_EXPORT").ok().as_deref(),
        std::env::var("GUESTHOUSE_NO_FRAME_SYNC_BROKER").ok().as_deref(),
    );
    let zero_copy_enabled = zero_copy_scanout_enabled();
    if idle_export {
        eprintln!("pvg-host: coalescing unwatched Kosmodrom exports");
    }
    if zero_copy_enabled {
        eprintln!("pvg-host: zero-copy helper-owned IOSurface scanout enabled");
    }
    let export = Export {
        publisher: Arc::new(publisher),
        own,
        texture: None,
        iosurface: None,
        wait: None,
        counts: Arc::clone(&counts),
        in_flight: Arc::new(AtomicUsize::new(0)),
        gpu_sync: false,
        zero_copy_enabled,
        wake,
        plan: Plan::default(),
        idle_export,
        snapshot: None,
        cursor_shown: false,
        cursor_dirty: false,
        kosm_cursor: None,
        size: None,
        surface: None,
        surface_format: FORMAT_BGRA,
        untold: None,
        copied: Arc::new(Mutex::new(None)),
        early: None,
        early_seen: false,
    };
    let thread = std::thread::spawn(move || export.run(&shown));
    (counts, thread)
}

/// Decides whether `GUESTHOUSE_KOSM_IDLE_EXPORT` enables unwatched export coalescing.
/// `1` requires the frame sync broker to be disabled; `sync` enables it unconditionally.
fn idle_export_enabled(idle_var: Option<&str>, no_broker_var: Option<&str>) -> bool {
    match idle_var {
        Some("1") => no_broker_var == Some("1"),
        Some("sync") => true,
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReplyAction {
    Refused,
    HoldForSlot,
    AnswerNow,
}

/// Decides how `try_now` answers `self.untold` for a given `hand_out()` outcome.
/// A `NoSlot` on a wait-pipelined frame waits for a free slot so `told` stays ordered after GPU
/// work, whereas `Deferred` (unwatched idle coalescing) answers immediately so guest flips never
/// hang when no reader is attached.
fn reply_action(outcome: &Outcome, has_wait: bool) -> ReplyAction {
    match outcome {
        Outcome::Refused => ReplyAction::Refused,
        Outcome::NoSlot if has_wait => ReplyAction::HoldForSlot,
        Outcome::Published | Outcome::Deferred | Outcome::NoSlot | Outcome::NotDrawn => {
            ReplyAction::AnswerNow
        }
    }
}

/// Returns whether slots need to be recreated for `(width, height, format)`.
fn needs_new_slots(current: Option<(u32, u32, u32)>, width: u32, height: u32, format: u32) -> bool {
    current != Some((width, height, format))
}

#[cfg(test)]
mod tests;
