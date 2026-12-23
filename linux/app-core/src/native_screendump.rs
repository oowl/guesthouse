//! QMP's `screendump` for a VM on the native backend. The confined `guesthouse-vmm` can't open a file to
//! write a picture to, so the app takes the picture from where a viewer does, `<run>/frames.sock`, and
//! writes the file itself, as the same PPM QEMU writes. The socket is the VMM's own for the firmware's
//! framebuffer, and `guesthouse-virgl-worker`'s for a guest on that card.
//!
//! With a daemon beside it the VMM's own is `<run>/boot-frames.sock`, and that is the one taken: QEMU's
//! `screendump` is of QEMU's display too, and not of the desktop the daemon has.
//!
//! The socket has one viewer at a time and the newest wins, so an open screen window loses its
//! connection for a moment and comes back by itself.

use crate::headless::mcp_frames::{FrameClient, GrabError, RawFrame};
use crate::native_vmm::{BOOT_FRAME_SOCKET, FRAME_SOCKET};
use guesthouse_mcp_core::encode::PixelFormat;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Connections to try. Another viewer may come between, whose picture is then the next one's.
const TRIES: usize = 3;
/// Larger than any screen a guest is given here, and small enough that a file of it is no harm.
const MOST_PIXELS_A_SIDE: u32 = 16_384;
const BYTES_A_PIXEL: usize = 4;

/// Writes the guest's screen to `file`, or says why not and leaves no file and any old one alone.
pub(crate) fn write(run_folder: &Path, file: &Path) -> Result<(), String> {
    let picture = ppm(&picture(run_folder)?)?;
    put(file, &picture).map_err(|error| format!("could not write {}: {error}", file.display()))
}

/// The newest picture. It waits [`FrameClient::grab`]'s time for one, each try.
fn picture(run_folder: &Path) -> Result<RawFrame, String> {
    let own = run_folder.join(BOOT_FRAME_SOCKET);
    let socket = if own.exists() { own } else { run_folder.join(FRAME_SOCKET) };
    for _ in 0..TRIES {
        let Some(client) = FrameClient::connect_at(&socket) else {
            return Err("no surface: nothing serves the guest's screen".into());
        };
        match client.into_frame() {
            Ok(frame) => return Ok(frame),
            Err(GrabError::Closed) => {}
            Err(GrabError::Transient) => {
                return Err("no surface: the guest's screen has no picture".into());
            }
        }
    }
    Err("another viewer took the guest's screen each time".into())
}

/// A frame's numbers come from a process a guest may have taken over, so none is used unchecked.
fn ppm(frame: &RawFrame) -> Result<Vec<u8>, String> {
    if !matches!(frame.format, PixelFormat::Bgrx8 | PixelFormat::Bgra8) {
        return Err("the guest's screen is in a format a screendump can't hold".into());
    }
    let nonsense = || format!("a picture of {} by {} makes no sense", frame.width, frame.height);
    let side = 1..=MOST_PIXELS_A_SIDE;
    if !side.contains(&frame.width) || !side.contains(&frame.height) {
        return Err(nonsense());
    }
    let row = frame.width as usize * BYTES_A_PIXEL;
    let whole = frame.stride.checked_mul(frame.height as usize).is_some_and(|all| all <= frame.pixels.len());
    if frame.stride < row || !whole {
        return Err(nonsense());
    }
    let mut out = format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
    out.reserve(frame.width as usize * frame.height as usize * 3);
    for line in frame.pixels.chunks_exact(frame.stride).take(frame.height as usize) {
        for pixel in line[..row].as_chunks::<BYTES_A_PIXEL>().0 {
            out.extend([pixel[2], pixel[1], pixel[0]]);
        }
    }
    Ok(out)
}

/// The file appears whole or not at all. It goes in a folder the confined programs write in too, so
/// nothing found at either name is followed.
fn put(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut name = file.file_name().ok_or(ErrorKind::InvalidInput)?.to_owned();
    name.push(".part");
    let part: PathBuf = file.with_file_name(name);
    match fs::remove_file(&part) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut made = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
    let written = made.write_all(bytes).and_then(|()| fs::rename(&part, file));
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::Scratch;
    use guesthouse_frame_socket::{
        Colour, Descriptor, Format, Frame, FrameListener, Message, Ring, SOCKET_NAME, sized_buffer,
    };
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::thread::{self, JoinHandle};

    const XR24: Format = Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 };

    fn descriptor(width: u32, height: u32, stride: u32) -> Descriptor {
        Descriptor { width, height, stride, offset: 0, format: XR24, colour: Colour::SRGB }
    }

    /// Serves one viewer a ring of one slot with `bytes` in it that says it holds `size`, and a frame of it.
    pub(crate) fn screen(
        run: &Path,
        bytes: Vec<u8>,
        size: u64,
        descriptor: Option<Descriptor>,
    ) -> JoinHandle<()> {
        screen_at(&run.join(SOCKET_NAME), bytes, size, descriptor)
    }

    fn screen_at(socket: &Path, bytes: Vec<u8>, size: u64, descriptor: Option<Descriptor>) -> JoinHandle<()> {
        let listener = FrameListener::bind(socket).unwrap();
        thread::spawn(move || {
            let viewer = listener.accept().unwrap();
            assert!(matches!(viewer.receive().unwrap().unwrap().message, Message::Hello(_)));
            if let Some(descriptor) = descriptor {
                let mut slot = File::from(sized_buffer("slot", bytes.len() as u64).unwrap());
                slot.write_all(&bytes).unwrap();
                viewer.send(&Message::Ring(Ring { generation: 1, slots: 1, size }), &[slot.as_fd()]).unwrap();
                let frame = Frame { generation: 1, slot: 0, sequence: 1, descriptor };
                viewer.send(&Message::Frame(frame), &[]).unwrap();
            }
            // Until the viewer goes.
            while viewer.receive().is_ok() {}
        })
    }

    /// Two pixels by two, blue, green, red and white, with a row's end that is no part of the picture.
    pub(crate) fn small_picture() -> (Vec<u8>, Descriptor) {
        let mut bytes = Vec::new();
        for row in [[[255, 0, 0, 9], [0, 255, 0, 9]], [[0, 0, 255, 9], [255, 255, 255, 9]]] {
            bytes.extend(row.concat());
            bytes.extend([0xee; 8]);
        }
        (bytes, descriptor(2, 2, 16))
    }

    pub(crate) const SMALL_PPM: &[u8] = b"P6\n2 2\n255\n\x00\x00\xff\x00\xff\x00\xff\x00\x00\xff\xff\xff";

    #[test]
    fn a_picture_with_padded_rows_becomes_the_ppm_qemu_would_write() {
        let scratch = Scratch::new();
        let (bytes, descriptor) = small_picture();
        let screen = screen(scratch.root(), bytes, 32, Some(descriptor));
        // What is there is replaced, and a link is not followed.
        let other = scratch.write("someone-elses", "kept");
        let file = scratch.path("dump.ppm");
        symlink(&other, &file).unwrap();
        symlink(&other, scratch.path("dump.ppm.part")).unwrap();
        write(scratch.root(), &file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), SMALL_PPM);
        let found = fs::symlink_metadata(&file).unwrap();
        assert!(found.is_file() && found.permissions().mode() & 0o777 == 0o600);
        assert_eq!(fs::read(other).unwrap(), b"kept");
        assert!(!scratch.path("dump.ppm.part").exists());
        screen.join().unwrap();
    }

    #[test]
    fn beside_a_daemon_the_vmm_s_own_picture_is_taken_and_the_daemon_s_viewer_left_alone() {
        let scratch = Scratch::new();
        let daemon = FrameListener::bind(&scratch.path(SOCKET_NAME)).unwrap();
        daemon.set_nonblocking(true).unwrap();
        let (bytes, descriptor) = small_picture();
        let screen = screen_at(&scratch.path(BOOT_FRAME_SOCKET), bytes, 32, Some(descriptor));
        let file = scratch.path("dump.ppm");
        write(scratch.root(), &file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), SMALL_PPM);
        assert_eq!(daemon.accept().err().unwrap().kind(), ErrorKind::WouldBlock);
        screen.join().unwrap();
    }

    #[test]
    fn with_no_picture_there_is_an_error_in_time_and_no_file() {
        let scratch = Scratch::new();
        let file = scratch.path("dump.ppm");
        assert!(write(scratch.root(), &file).unwrap_err().starts_with("no surface"));
        let screen = screen(scratch.root(), Vec::new(), 0, None);
        let began = std::time::Instant::now();
        assert!(write(scratch.root(), &file).unwrap_err().starts_with("no surface"));
        assert!(began.elapsed() < std::time::Duration::from_secs(10));
        screen.join().unwrap();
        assert!(!file.exists() && !scratch.path("dump.ppm.part").exists());
    }

    #[test]
    fn numbers_that_do_not_fit_what_was_shared_make_no_picture() {
        let scratch = Scratch::new();
        let file = scratch.path("dump.ppm");
        for (says, wrong) in [
            // A ring that says it is larger than its memory, by a little and by more than there is.
            (1 << 20, descriptor(256, 256, 1024)),
            (u64::MAX, descriptor(1 << 20, 1 << 30, 1 << 22)),
            (32, descriptor(2, 3, 16)),
            (32, descriptor(8, 1, 16)),
            (32, Descriptor { offset: 16, ..descriptor(2, 2, 16) }),
        ] {
            let screen = screen(scratch.root(), vec![7; 32], says, Some(wrong));
            assert!(write(scratch.root(), &file).is_err(), "{wrong:?} of {says}");
            screen.join().unwrap();
        }
        assert!(!file.exists());
    }

    #[test]
    fn a_frame_is_checked_before_it_is_written() {
        let frame = |pixels: usize, width, height, stride, format| {
            RawFrame::new(vec![1; pixels], width, height, stride, format, 1)
        };
        assert!(ppm(&frame(32, 2, 2, 16, PixelFormat::Bgra8)).is_ok());
        assert!(ppm(&frame(31, 2, 2, 16, PixelFormat::Bgrx8)).is_err());
        assert!(ppm(&frame(32, 5, 2, 16, PixelFormat::Bgrx8)).is_err());
        assert!(ppm(&frame(32, 0, 2, 16, PixelFormat::Bgrx8)).is_err());
        assert!(ppm(&frame(32, 2, u32::MAX, 0, PixelFormat::Bgrx8)).is_err());
        let hdr = PixelFormat::Xbgr2101010Pq { sdr_white_nits: 0 };
        assert!(ppm(&frame(32, 2, 2, 16, hdr)).unwrap_err().contains("format"));
    }
}
