//! The picture of the guest's screen that the app shows for a machine.
//!
//! It is taken on a thread of its own, so that no frame on the screen waits for it to be shrunk or written.

use crate::frames::slot_hold::HeldFrame;
use crate::frames::{CpuFrame, SlotFrame, encode_thumbnail_bgra, ring, thumbnail_from_slot};
use crate::vulkan::thumbnail::ThumbnailGrabber;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::library::save_thumbnail;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::Machine;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// As wide as the app's Overview shows it in a window of the usual size.
const WIDTH: usize = 1024;
const EVERY: Duration = Duration::from_secs(30);

enum Frame {
    Slot(SlotFrame, Option<u32>),
    Cpu(CpuFrame),
}

pub struct PreviewPicture {
    context: Arc<Context>,
    machine: Machine,
    card: String,
    taken: Option<Instant>,
    taker: Option<(SyncSender<Frame>, JoinHandle<()>)>,
}

impl PreviewPicture {
    /// `card` is the PCI address of the card the guest's frames are on.
    pub fn new(context: Arc<Context>, machine: Machine, card: String) -> Self {
        Self { context, machine, card, taken: None, taker: None }
    }

    fn is_due(&self) -> bool {
        self.taken.is_none_or(|taken| taken.elapsed() >= EVERY)
    }

    /// Takes the picture from this frame if one is due. `sdr_white_nits` is for a frame in HDR.
    pub fn frame_came(&mut self, frame: &HeldFrame, sdr_white_nits: Option<u32>) {
        if self.is_due() {
            self.take(Frame::Slot(frame.for_reader(), sdr_white_nits));
        }
    }

    /// The same for a frame that came at `came` and is still the newest. Without it, what changed just after
    /// a picture would be missing for as long as the guest's screen then stands still.
    pub fn frame_stays(&mut self, frame: &HeldFrame, came: Instant, sdr_white_nits: Option<u32>) {
        if is_missing(self.taken, came) {
            self.frame_came(frame, sdr_white_nits);
        }
    }

    /// The same for a frame that has one reader, which is given back to show.
    pub fn slot_came(&mut self, slot: SlotFrame, sdr_white_nits: Option<u32>) -> SlotFrame {
        if !self.is_due() {
            return slot;
        }
        let held = HeldFrame::new(slot);
        self.frame_came(&held, sdr_white_nits);
        held.for_reader()
    }

    pub fn cpu_frame_came(&mut self, frame: &CpuFrame) {
        if self.is_due() {
            self.take(Frame::Cpu(frame.clone()));
        }
    }

    /// Takes a last picture if there is a frame for it, and waits until all are written.
    pub fn finish(&mut self, last: Option<&CpuFrame>) {
        if let Some(frame) = last {
            self.take(Frame::Cpu(frame.clone()));
        }
        if let Some((frames, taker)) = self.taker.take() {
            drop(frames);
            let _ = taker.join();
        }
    }

    fn take(&mut self, frame: Frame) {
        self.taken = Some(Instant::now());
        let (frames, _) = self.taker.get_or_insert_with(|| {
            let (frames, to_take) = sync_channel(1);
            let (context, machine, card) = (self.context.clone(), self.machine.clone(), self.card.clone());
            (frames, thread::spawn(move || take_all(&to_take, &context, &machine, &card)))
        });
        // One that finds the taker stuck, as on a disk that hangs, is left out, and the screen goes on.
        let _ = frames.try_send(frame);
    }
}

/// Whether a frame came after the last picture was taken.
fn is_missing(taken: Option<Instant>, came: Instant) -> bool {
    taken.is_none_or(|taken| came > taken)
}

fn take_all(frames: &Receiver<Frame>, context: &Context, machine: &Machine, card: &str) {
    let log = |line: String| drop(write_log(context, &format!("{}: preview picture: {line}", machine.name)));
    let mut grabber = None;
    for frame in frames {
        let png = match frame {
            Frame::Cpu(frame) => encoded(&frame),
            Frame::Slot(slot, sdr_white_nits) if ring::is_dmabuf(&slot.file) => {
                let grabber = grabber.get_or_insert_with(|| {
                    ThumbnailGrabber::new(card)
                        .inspect_err(|err| log(format!("no Vulkan for it: {err}")))
                        .ok()
                });
                let grab =
                    |by: &mut ThumbnailGrabber| by.grab(&slot.file, slot.descriptor, WIDTH, sdr_white_nits);
                let small = grabber.as_mut().and_then(grab);
                // The guest draws in it again, while this is still encoded.
                drop(slot);
                small.as_ref().and_then(encoded)
            }
            Frame::Slot(slot, _) => thumbnail_from_slot(&slot, WIDTH),
        };
        if let Some(png) = png
            && let Err(err) = save_thumbnail(context, machine, &png)
        {
            log(err.0);
        }
    }
}

fn encoded(frame: &CpuFrame) -> Option<Vec<u8>> {
    let (width, height, stride) = (frame.width as usize, frame.height as usize, frame.stride as usize);
    encode_thumbnail_bgra(width, height, stride, &frame.bgra, WIDTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_that_stays_is_only_taken_once() {
        let taken = Instant::now();
        let second = Duration::from_secs(1);
        assert!(is_missing(None, taken));
        assert!(is_missing(Some(taken), taken + second));
        assert!(!is_missing(Some(taken + second), taken));
    }
}
