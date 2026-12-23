//! The frame socket as `mcp-screen` reads it: the newest frame always in hand.
//!
//! The daemon gives a viewer five slots and skips a frame when none is free, so a reader that only
//! looks when asked for a screenshot finds the five frames that followed its last look, and nothing
//! since (2026-12-09: each screenshot showed the screen as it was just after the one before). A
//! thread therefore reads the socket all the time, as a viewer does: it keeps the newest frame and
//! gives every older one back at once, so no frame is ever skipped for want of a slot.
//!
//! The newest frame is kept after it is read, too, until a newer one comes, as a viewer keeps the
//! one it shows. When a viewer goes, the daemon holds the newest picture for the next one only if
//! that viewer still had it: a still desktop sends no more frames. A reader that gave everything
//! back left the next client, and itself when started again, with no picture at all (2026-12-09:
//! a screenshot from a new helper, or after another client had been and gone, came back empty).
//!
//! A Windows guest with HDR on has a ring of 10-bit PQ pictures, and the daemon sends those only to
//! a viewer that offered that format. This one offers it, and reads such a frame with the SDR white
//! the guest sent before it, for the screenshot to be made from (2026-12-12: offering 8-bit formats
//! alone, it was sent nothing, and the screenshot was QEMU's black console or no picture at all).

use guesthouse_frame_socket::{
    Colour, Format, Frame, FrameSocket, Hello, Light, Message, Packet, Release, SOCKET_NAME,
};
use guesthouse_mcp_core::encode::PixelFormat;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const LINEAR: u64 = 0;
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
/// 10 bits a colour, red in the low bits: what a Windows guest's HDR desktop comes in.
const XB30: u32 = u32::from_le_bytes(*b"XB30");
/// BT.2020 primaries with the PQ transfer, in the code points of ITU-T H.273.
const HDR10: Colour = Colour { primaries: 9, transfer: 16, matrix: 0, full_range: true };
/// How long the first frame of a ring gets to come. A still screen sends one as soon as the ring is
/// made, so this is only waited out when there is no picture at all.
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(1500);
/// How long a producer that has stopped taking viewers is waited for.
const CONNECT_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct RawFrame {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub sequence: u32,
    /// The ring it was read from. A frame of an older ring is not the screen any more.
    generation: u32,
}

impl RawFrame {
    /// A frame that came some other way than the frame socket, and belongs to no ring.
    pub fn new(
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
        sequence: u32,
    ) -> Self {
        Self { pixels, width, height, stride, format, sequence, generation: 0 }
    }
}

pub(crate) enum GrabError {
    /// The daemon has gone, or another viewer took this one's place.
    Closed,
    /// No picture came in time, or the one that came couldn't be read.
    Transient,
}

#[derive(Default)]
struct Held {
    slots: Vec<File>,
    slot_size: u64,
    generation: u32,
    /// The newest frame, whose slot is this reader's until a newer one comes.
    latest: Option<Frame>,
    /// What the guest said of the light of an HDR frame, which comes just before that frame.
    light: Option<Light>,
    /// How bright the guest draws SDR white in the newest frame, if it is HDR and came with that.
    sdr_white_nits: Option<u32>,
    /// It has come since the last screenshot read one.
    unread: bool,
    closed: bool,
}

struct Shared {
    socket: FrameSocket,
    held: Mutex<Held>,
    arrived: Condvar,
}

impl Shared {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sent with `held` locked, so the reader's releases and a screenshot's never interleave.
    fn release(&self, frame: Frame) {
        let release = Release { generation: frame.generation, slot: frame.slot };
        let _ = self.socket.send(&Message::Release(release), &[]);
    }

    fn read_until_closed(&self) {
        loop {
            let packet = self.socket.receive();
            let mut held = self.held();
            match packet {
                Ok(Some(Packet { message: Message::Ring(ring), fds })) => {
                    if let Some(old) = held.latest.take() {
                        self.release(old);
                    }
                    held.unread = false;
                    held.light = None;
                    held.slots = fds.into_iter().map(File::from).collect();
                    held.slot_size = ring.size;
                    held.generation = ring.generation;
                }
                Ok(Some(Packet { message: Message::Light(light), .. })) => held.light = Some(light),
                Ok(Some(Packet { message: Message::Frame(frame), .. })) => {
                    if frame.generation != held.generation {
                        continue;
                    }
                    let its_light =
                        |light: &Light| light.generation == frame.generation && light.slot == frame.slot;
                    held.sdr_white_nits =
                        held.light.take().filter(its_light).map(|light| light.sdr_white_nits);
                    if let Some(older) = held.latest.replace(frame) {
                        self.release(older);
                    }
                    held.unread = true;
                    self.arrived.notify_all();
                }
                Ok(_) => {}
                Err(_) => {
                    held.closed = true;
                    self.arrived.notify_all();
                    return;
                }
            }
        }
    }
}

pub(crate) struct FrameClient {
    shared: Arc<Shared>,
    last_frame: Option<RawFrame>,
}

impl Drop for FrameClient {
    fn drop(&mut self) {
        // Wakes the reader, which holds the other reference and ends on the closed socket.
        let _ = rustix::net::shutdown(&self.shared.socket, rustix::net::Shutdown::Both);
    }
}

impl FrameClient {
    pub fn connect(run_folder: &Path) -> Option<Self> {
        Self::connect_at(&run_folder.join(SOCKET_NAME))
    }

    /// As [`Self::connect`], at a socket of another name.
    pub fn connect_at(socket: &Path) -> Option<Self> {
        let socket = FrameSocket::connect_within(socket, CONNECT_WAIT).ok()?;
        let hello = Hello {
            formats: vec![
                Format { fourcc: XR24, modifier: LINEAR },
                Format { fourcc: AR24, modifier: LINEAR },
                Format { fourcc: XB30, modifier: LINEAR },
            ],
            refresh_millihertz: 60_000,
            peak_nits: 0,
            wants_memory: true,
        };
        socket.send(&Message::Hello(hello), &[]).ok()?;
        let shared = Arc::new(Shared { socket, held: Mutex::default(), arrived: Condvar::new() });
        let reader = shared.clone();
        thread::Builder::new().name("mcp-frames".into()).spawn(move || reader.read_until_closed()).ok()?;
        Some(Self { shared, last_frame: None })
    }

    /// The screen as it is now: the newest frame, or the last one read if nothing has changed since.
    pub fn grab(&mut self) -> Result<&RawFrame, GrabError> {
        self.grab_within(FIRST_FRAME_WAIT)
    }

    /// The one frame a caller that then goes is after.
    pub fn into_frame(mut self) -> Result<RawFrame, GrabError> {
        self.grab()?;
        self.last_frame.take().ok_or(GrabError::Transient)
    }

    /// The daemon closed the socket: it went, or another viewer took this one's place.
    pub fn closed(&self) -> bool {
        self.shared.held().closed
    }

    /// Whether the daemon has shared its buffers, so a picture comes as soon as the guest draws one.
    pub fn has_ring(&self) -> bool {
        !self.shared.held().slots.is_empty()
    }

    /// As [`Self::grab`], waiting this long for a first frame.
    pub fn grab_within(&mut self, wait: Duration) -> Result<&RawFrame, GrabError> {
        let deadline = Instant::now() + wait;
        let mut held = self.shared.held();
        loop {
            if held.closed {
                return Err(GrabError::Closed);
            }
            let cached = cached(&self.last_frame, &held);
            if held.latest.is_some() || cached {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(GrabError::Transient);
            }
            held = self.shared.arrived.wait_timeout(held, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        if let Some(frame) = held.latest.filter(|_| held.unread || !cached(&self.last_frame, &held)) {
            let read = read_slot(&held, frame);
            held.unread = false;
            self.last_frame = Some(read.map_err(|_| GrabError::Transient)?);
        }
        drop(held);
        self.last_frame.as_ref().ok_or(GrabError::Transient)
    }
}

/// Whether the picture last read is of the ring in use, and so still the screen if nothing came.
fn cached(last: &Option<RawFrame>, held: &Held) -> bool {
    last.as_ref().is_some_and(|last| last.generation == held.generation)
}

fn read_slot(held: &Held, frame: Frame) -> Result<RawFrame, String> {
    let desc = frame.descriptor;
    if !desc.fits(held.slot_size) {
        return Err("frame descriptor exceeds slot bounds".into());
    }
    let format = match desc.format.fourcc {
        XR24 => PixelFormat::Bgrx8,
        AR24 => PixelFormat::Bgra8,
        XB30 if desc.colour == HDR10 => {
            PixelFormat::Xbgr2101010Pq { sdr_white_nits: held.sdr_white_nits.unwrap_or(0) }
        }
        other => return Err(format!("unsupported fourcc {other:#x} with {:?}", desc.colour)),
    };
    let file =
        held.slots.get(frame.slot as usize).ok_or_else(|| "frame slot index out of range".to_owned())?;
    let total = usize::try_from(desc.stride)
        .ok()
        .and_then(|stride| stride.checked_mul(desc.height as usize))
        .ok_or_else(|| "frame buffer overflow".to_owned())?;
    // The ring's size is only what the other side says it is, and this much memory is about to be asked for.
    let shared = file.metadata().map_err(|e| format!("size of memfd: {e}"))?.len();
    if !desc.fits(shared) {
        return Err("frame descriptor exceeds the slot's memory".into());
    }
    let mut pixels = vec![0u8; total];
    file.read_exact_at(&mut pixels, desc.offset).map_err(|e| format!("read memfd: {e}"))?;
    Ok(RawFrame {
        pixels,
        width: desc.width,
        height: desc.height,
        stride: desc.stride as usize,
        format,
        sequence: u32::try_from(frame.sequence).unwrap_or(u32::MAX),
        generation: frame.generation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use guesthouse_frame_socket::{Colour, Descriptor, FrameListener, Ring, sized_buffer};
    use std::io::Write;
    use std::os::fd::AsFd;

    const DESC: Descriptor = Descriptor {
        width: 2,
        height: 2,
        stride: 8,
        offset: 0,
        format: Format { fourcc: XR24, modifier: LINEAR },
        colour: Colour::SRGB,
    };

    fn slot_of(byte: u8) -> File {
        let mut slot = File::from(sized_buffer("slot", 16).unwrap());
        slot.write_all(&[byte; 16]).unwrap();
        slot
    }

    fn frame(generation: u32, slot: u32, sequence: u64) -> Message {
        Message::Frame(Frame { generation, slot, sequence, descriptor: DESC })
    }

    fn next_release(server: &FrameSocket) -> Release {
        match server.receive().unwrap().unwrap().message {
            Message::Release(release) => release,
            other => panic!("expected a release, got {other:?}"),
        }
    }

    #[test]
    fn the_newest_frame_is_read_and_every_older_one_given_back_unasked() {
        let scratch = Scratch::new();
        let listener = FrameListener::bind(&scratch.path(SOCKET_NAME)).unwrap();
        let mut client = FrameClient::connect(scratch.root()).unwrap();
        let server = listener.accept().unwrap();
        let Packet { message: Message::Hello(hello), .. } = server.receive().unwrap().unwrap() else {
            panic!("expected hello");
        };
        assert!(hello.wants_memory);

        let slots: Vec<File> = (0..5).map(slot_of).collect();
        let fds: Vec<_> = slots.iter().map(AsFd::as_fd).collect();
        server.send(&Message::Ring(Ring { generation: 1, slots: 5, size: 16 }), &fds).unwrap();
        // A full ring's worth and more, with no screenshot asked for: the reader gives back every
        // slot but the newest, so the daemon is never without a free one.
        for (sequence, slot) in [(11, 0), (12, 1), (13, 2), (14, 3)] {
            server.send(&frame(1, slot, sequence), &[]).unwrap();
        }
        for slot in 0..3 {
            assert_eq!(next_release(&server), Release { generation: 1, slot });
        }

        let newest = client.grab().ok().unwrap();
        assert_eq!((newest.width, newest.height, newest.sequence), (2, 2, 14));
        assert_eq!(&newest.pixels[..4], &[3; 4]);

        // Nothing new: the screen hasn't changed, and the same picture is the answer. Its slot is
        // kept, as a viewer keeps the one it shows, and goes back only when a newer frame comes.
        assert_eq!(client.grab().ok().unwrap().sequence, 14);
        server.send(&frame(1, 4, 15), &[]).unwrap();
        assert_eq!(
            next_release(&server),
            Release { generation: 1, slot: 3 },
            "the first it gives back of these"
        );
        assert_eq!(client.grab().ok().unwrap().sequence, 15);

        // A new ring: the old picture is not the screen any more, and the next frame is waited for.
        let other = slot_of(99);
        server.send(&Message::Ring(Ring { generation: 2, slots: 1, size: 16 }), &[other.as_fd()]).unwrap();
        server.send(&frame(2, 0, 16), &[]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.grab().ok().is_none_or(|frame| frame.sequence != 16) {
            assert!(Instant::now() < deadline, "the new ring's frame never came");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(&client.grab().ok().unwrap().pixels[..4], &[99; 4]);
    }

    #[test]
    fn an_hdr_ring_is_asked_for_and_its_frame_makes_a_picture_at_the_guests_sdr_white() {
        use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, encode_screenshot};
        let scratch = Scratch::new();
        let listener = FrameListener::bind(&scratch.path(SOCKET_NAME)).unwrap();
        let mut client = FrameClient::connect(scratch.root()).unwrap();
        let server = listener.accept().unwrap();
        let Packet { message: Message::Hello(hello), .. } = server.receive().unwrap().unwrap() else {
            panic!("expected hello");
        };
        // The daemon sends the frames of an HDR ring only to a viewer that offered this.
        assert!(hello.formats.contains(&Format { fourcc: XB30, modifier: LINEAR }));

        // White as a guest whose SDR white is 203 nits draws it: PQ code 594 in each colour.
        let white = (594u32 | 594 << 10 | 594 << 20 | 3 << 30).to_le_bytes();
        let mut slot = File::from(sized_buffer("slot", 16).unwrap());
        slot.write_all(&white.repeat(4)).unwrap();
        server.send(&Message::Ring(Ring { generation: 1, slots: 1, size: 16 }), &[slot.as_fd()]).unwrap();
        let descriptor =
            Descriptor { format: Format { fourcc: XB30, modifier: LINEAR }, colour: HDR10, ..DESC };
        let light = Light { generation: 1, slot: 0, sdr_white_nits: 203, mastering: None };
        server.send(&Message::Light(light), &[]).unwrap();
        server
            .send(&Message::Frame(Frame { generation: 1, slot: 0, sequence: 21, descriptor }), &[])
            .unwrap();

        let read = client.grab().ok().unwrap();
        assert_eq!(read.format, PixelFormat::Xbgr2101010Pq { sdr_white_nits: 203 });
        assert_eq!((read.sequence, &read.pixels[..4]), (21, &white[..]));
        let png = |pixels: &[u8], format| {
            let view = FrameView { pixels, width: 2, height: 2, stride: 8, format };
            encode_screenshot(view, EncodeOptions { format: "png", quality: 80, max_width: None })
                .unwrap()
                .bytes
        };
        assert_eq!(
            png(&read.pixels, read.format),
            png(&[255; 16], PixelFormat::Bgrx8),
            "the guest's white is the picture's white: not black, and not the PQ code"
        );

        // A frame that came without its light is read all the same, its white left to the encoder.
        server
            .send(&Message::Frame(Frame { generation: 1, slot: 0, sequence: 22, descriptor }), &[])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.grab().ok().is_none_or(|frame| frame.sequence != 22) {
            assert!(Instant::now() < deadline, "the second frame never came");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.grab().ok().unwrap().format, PixelFormat::Xbgr2101010Pq { sdr_white_nits: 0 });
    }

    #[test]
    fn a_daemon_that_goes_is_reported_as_closed() {
        let scratch = Scratch::new();
        let listener = FrameListener::bind(&scratch.path(SOCKET_NAME)).unwrap();
        let mut client = FrameClient::connect(scratch.root()).unwrap();
        drop(listener.accept().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(client.grab(), Err(GrabError::Closed)) {
            assert!(Instant::now() < deadline, "the closed socket was never noticed");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
