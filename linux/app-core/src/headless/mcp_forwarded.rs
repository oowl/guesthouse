//! The screen of a Linux guest on the forwarded card, read for a screenshot.
//!
//! Its desktop never reaches QEMU's display, so a `screendump` of such a guest is an empty console
//! (2026-12-09). The guest's frames are offered as the viewer takes them: buffers arrive on
//! `show.sock`, and the page `show.display` says which is the newest. A screenshot maps that buffer
//! and reads it; no GPU is asked for anything.
//!
//! NVIDIA's buffers are not rows of pixels. The layout read here is the one cards from the 20 series
//! on give a 32-bit colour image, as Mesa's `nil` documents it: 64 by 8 byte blocks of sixteen
//! sectors, each two rows of 16 bytes, the blocks stacked in columns `2^h` high.

use super::mcp_frames::RawFrame;
use crate::own_socket::{self, Full};
use crate::vm_args::FRAMES_PREFIX;
use guesthouse_mcp_core::encode::PixelFormat;
use rustix::fs::{SeekFrom, seek};
use rustix::io::{pread, pwrite};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use std::fs::File;
use std::io::{self, ErrorKind, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

// The words of `show.display`, as `guesthouse-screen` reads and writes them.
const LATEST: u64 = 0x40;
const HELD: u64 = 0x48;
const CLAIMED: u64 = 0x50;
const MOST_SLOTS: usize = 16;
const BUFFERS_MESSAGE: usize = 16;
const SURFACE_MESSAGE: usize = 32;
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const LINEAR: u64 = 0;
const BYTES_A_PIXEL: usize = 4;
/// How often a frame is tried for: the guest may claim the newest slot between the look and the hold.
const TRIES: usize = 8;

/// How long a new connection's buffers are waited for before the guest is taken to have no desktop.
const BUFFERS_WAIT: Duration = Duration::from_millis(300);

const NVIDIA_VENDOR: u64 = 0x03;
const GOB_WIDTH: usize = 64;
const GOB_HEIGHT: usize = 8;
const GOB_BYTES: usize = GOB_WIDTH * GOB_HEIGHT;
/// The generation of block layout this reads: 8 rows a block, 20 series and later.
const TURING_BLOCKS: u64 = 2;

struct Buffer {
    file: OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    modifier: u64,
}

/// Why a screenshot got no frame of the guest's desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoFrame {
    /// The guest has shown none: its desktop is not up, and QEMU's console is its screen.
    NoDesktop,
    /// The guest took each newest slot back before it could be held. Asking again is the answer.
    Changing,
    /// A frame is there in a layout this can't read, which is named.
    Unreadable(String),
}

pub(super) struct ForwardedScreen {
    socket: UnixStream,
    shared: File,
    buffers: Vec<Option<Buffer>>,
    alive: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default())
}

impl ForwardedScreen {
    /// `None` for a machine that offers no such frames: any but a Linux guest on the card.
    pub fn connect(run_folder: &Path) -> Option<Self> {
        let shared = own_socket::open_file(&run_folder.join(format!("{FRAMES_PREFIX}.display"))).ok()?;
        let socket = run_folder.join(format!("{FRAMES_PREFIX}.sock"));
        let (socket, _) = own_socket::connect(&socket, Full::Wait).ok()?;
        socket.set_nonblocking(true).ok()?;
        Some(Self { socket, shared, buffers: Vec::new(), alive: true })
    }

    pub fn alive(&self) -> bool {
        self.alive
    }

    fn read_word(&self, at: u64) -> u64 {
        let mut bytes = [0; 8];
        pread(&self.shared, &mut bytes, at).map_or(0, |_| u64::from_le_bytes(bytes))
    }

    fn hold(&self, mask: u32) {
        let _ = pwrite(&self.shared, &mask.to_le_bytes(), HELD);
    }

    fn receive(&mut self) {
        loop {
            let mut bytes = [0; SURFACE_MESSAGE];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MOST_SLOTS))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut parts = [IoSliceMut::new(&mut bytes)];
            let received = recvmsg(&self.socket, &mut parts, &mut control, RecvFlags::CMSG_CLOEXEC);
            let mut fds = Vec::new();
            for item in control.drain() {
                if let RecvAncillaryMessage::ScmRights(rights) = item {
                    fds.extend(rights);
                }
            }
            match received.map_err(io::Error::from) {
                Ok(result) if result.bytes > 0 => self.take_message(&bytes[..result.bytes], fds),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                _ => {
                    self.alive = false;
                    return;
                }
            }
        }
    }

    fn take_message(&mut self, bytes: &[u8], fds: Vec<OwnedFd>) {
        let (width, height, stride) = (word(bytes, 0), word(bytes, 4), word(bytes, 8));
        if bytes.len() == SURFACE_MESSAGE {
            let Some(file) = fds.into_iter().next() else { return };
            let slot = (word(bytes, 12) & 0xFF) as usize;
            if slot >= MOST_SLOTS {
                return;
            }
            let modifier = u64::from(word(bytes, 24)) << 32 | u64::from(word(bytes, 20));
            if self.buffers.len() <= slot {
                self.buffers.resize_with(slot + 1, || None);
            }
            self.buffers[slot] =
                Some(Buffer { file, width, height, stride, fourcc: word(bytes, 16), modifier });
        } else if bytes.len() == BUFFERS_MESSAGE {
            let each =
                |file| Some(Buffer { file, width, height, stride, fourcc: XRGB8888, modifier: LINEAR });
            self.buffers = fds.into_iter().map(each).collect();
        }
    }

    /// The newest frame, or why there is none.
    pub fn grab(&mut self) -> Result<RawFrame, NoFrame> {
        self.receive();
        // The buffers follow the connection by a moment. A guest with a desktop sends them at once.
        let deadline = Instant::now() + BUFFERS_WAIT;
        while self.alive && self.buffers.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
            self.receive();
        }
        for _ in 0..TRIES {
            let latest = self.read_word(LATEST);
            let slot = (latest & 0xFF) as usize;
            let Some(buffer) = self.buffers.get(slot).and_then(Option::as_ref) else {
                return Err(NoFrame::NoDesktop);
            };
            // Held, the guest writes elsewhere. As the viewer takes a frame: a slot that is held,
            // not claimed, and still the newest just after the hold stays as it is until it is let
            // go, however long the read takes and whatever the guest shows meanwhile. Asking after
            // the read whether it was still the newest refused every frame of a screen that was
            // changing (2026-12-10: QEMU's console came back for a desktop in the middle of a paste).
            self.hold(1 << slot);
            let ours = self.read_word(CLAIMED) >> slot & 1 == 0 && self.read_word(LATEST) == latest;
            let read = ours.then(|| read_buffer(buffer));
            self.hold(0);
            match read {
                Some(Ok(pixels)) => {
                    let sequence = u32::try_from(latest >> 8).unwrap_or(u32::MAX);
                    let stride = buffer.width as usize * BYTES_A_PIXEL;
                    let format =
                        if buffer.fourcc == ARGB8888 { PixelFormat::Bgra8 } else { PixelFormat::Bgrx8 };
                    return Ok(RawFrame::new(pixels, buffer.width, buffer.height, stride, format, sequence));
                }
                Some(Err(error)) => return Err(NoFrame::Unreadable(error)),
                None => {}
            }
        }
        Err(NoFrame::Changing)
    }
}

/// A buffer's pixels as plain rows, `width * 4` bytes each.
fn read_buffer(buffer: &Buffer) -> Result<Vec<u8>, String> {
    if !matches!(buffer.fourcc, XRGB8888 | ARGB8888) {
        return Err(format!("a frame in a format this can't read: {:#x}", buffer.fourcc));
    }
    let size = seek(&buffer.file, SeekFrom::End(0)).map_err(|e| format!("the frame's size: {e}"))? as usize;
    let (width, height, stride) = (buffer.width as usize, buffer.height as usize, buffer.stride as usize);
    if width == 0 || height == 0 || stride < width * BYTES_A_PIXEL {
        return Err("a frame whose numbers make no sense".into());
    }
    // SAFETY: a fresh shared, read-only mapping of the whole file, unmapped before returning. The
    // file is a GPU buffer or sealed memory, neither of which shrinks, and `size` is its length.
    let mapped = unsafe { mmap(ptr::null_mut(), size, ProtFlags::READ, MapFlags::SHARED, &buffer.file, 0) }
        .map_err(|e| format!("mapping the frame: {e}"))?;
    // A card's memory is slow to read as ordinary memory is read: 3 s a frame in pieces, 1.5 s in
    // one run (2026-12-09). So it is copied out once, by `copy_out`, and the rows picked from that.
    // SAFETY: `mapped` is `size` readable bytes until the `munmap` below, and `copy` owns its own.
    let copy = unsafe { copy_out(mapped.cast::<u8>(), size) };
    // SAFETY: the mapping made above, with nothing borrowed from it left.
    let _ = unsafe { munmap(mapped, size) };
    if buffer.modifier == LINEAR {
        linear_rows(&copy, width, height, stride)
    } else {
        block_rows(&copy, width, height, stride, buffer.modifier)
    }
}

/// Copies `size` bytes out of a mapping of a card's memory.
///
/// Such memory is write-combined: an ordinary load from it fetches every line from the card and
/// keeps none (about 10 MB a second here). A streaming load is the read made for it.
///
/// # Safety
/// `from` is `size` readable bytes, aligned to a page.
unsafe fn copy_out(from: *const u8, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size];
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: the caller's promise covers every read, and `out` is `size` bytes.
        done = unsafe { stream_out(from, &mut out) };
    }
    // SAFETY: what is left is inside both, and they don't overlap.
    unsafe { ptr::copy_nonoverlapping(from.add(done), out.as_mut_ptr().add(done), size - done) };
    out
}

/// Fills as much of `out` as whole 16-byte loads allow, and says how much that was.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_out(from: *const u8, out: &mut [u8]) -> usize {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    const STEP: usize = 16;
    let whole = out.len() / STEP * STEP;
    for at in (0..whole).step_by(STEP) {
        // SAFETY: `from` is page-aligned and `at` a multiple of 16, so the load is aligned; both
        // ends are in bounds for 16 bytes.
        unsafe {
            let part = _mm_stream_load_si128(from.add(at).cast::<__m128i>());
            _mm_storeu_si128(out.as_mut_ptr().add(at).cast::<__m128i>(), part);
        }
    }
    whole
}

fn linear_rows(bytes: &[u8], width: usize, height: usize, stride: usize) -> Result<Vec<u8>, String> {
    let row = width * BYTES_A_PIXEL;
    if bytes.len() < stride * (height - 1) + row {
        return Err("a frame larger than its buffer".into());
    }
    let mut out = Vec::with_capacity(row * height);
    for y in 0..height {
        out.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    Ok(out)
}

/// Where the 16 bytes starting at byte `x` of row `y` of a block are, `x` a multiple of 16.
fn run_in_block(x: usize, y: usize) -> usize {
    (x / 32) * 256 + (y / 4) * 128 + ((x % 32) / 16) * 64 + ((y / 2) % 2) * 32 + (y % 2) * 16
}

fn block_rows(
    bytes: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    modifier: u64,
) -> Result<Vec<u8>, String> {
    let blocks_generation = modifier >> 20 & 0x3;
    if modifier >> 56 != NVIDIA_VENDOR || modifier & 0x10 == 0 || blocks_generation != TURING_BLOCKS {
        return Err(format!("a frame laid out in a way this can't read: modifier {modifier:#x}"));
    }
    let column_blocks = 1usize << (modifier & 0xF);
    let column_rows = GOB_HEIGHT * column_blocks;
    let blocks_wide = stride.div_ceil(GOB_WIDTH);
    let row = width * BYTES_A_PIXEL;
    let needed = height.div_ceil(column_rows) * column_blocks * blocks_wide * GOB_BYTES;
    if bytes.len() < needed {
        return Err("a frame larger than its buffer".into());
    }
    let mut out = vec![0u8; row * height];
    for y in 0..height {
        let band = (y / column_rows) * GOB_BYTES * column_blocks * blocks_wide;
        let in_band = ((y % column_rows) / GOB_HEIGHT) * GOB_BYTES;
        let line = &mut out[y * row..(y + 1) * row];
        for (index, run) in line.chunks_mut(16).enumerate() {
            let x = index * 16;
            let block = band + (x / GOB_WIDTH) * GOB_BYTES * column_blocks + in_band;
            let at = block + run_in_block(x % GOB_WIDTH, y % GOB_HEIGHT);
            run.copy_from_slice(&bytes[at..at + run.len()]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One column of blocks two high, two blocks wide: every byte says where it belongs.
    #[test]
    fn a_blocked_buffer_comes_out_as_rows() {
        let (width, height, stride) = (32usize, 16usize, 128usize);
        let modifier = NVIDIA_VENDOR << 56 | TURING_BLOCKS << 20 | 0x10 | 1;
        let mut bytes = vec![0u8; 2 * 2 * GOB_BYTES];
        for y in 0..height {
            for x in (0..stride).step_by(16) {
                let block = (x / GOB_WIDTH) * GOB_BYTES * 2 + (y / GOB_HEIGHT) * GOB_BYTES;
                let at = block + run_in_block(x % GOB_WIDTH, y % GOB_HEIGHT);
                bytes[at..at + 16].fill((y * 8 + x / 16) as u8);
            }
        }
        let rows = block_rows(&bytes, width, height, stride, modifier).unwrap();
        for y in 0..height {
            for x in (0..width * BYTES_A_PIXEL).step_by(16) {
                assert_eq!(rows[y * width * BYTES_A_PIXEL + x], (y * 8 + x / 16) as u8, "row {y}, byte {x}");
            }
        }
    }

    #[test]
    fn the_sectors_of_a_block_are_where_mesa_says() {
        // The top row of the grid of sectors is 0, 2, 8, 10; the row under it 1, 3, 9, 11.
        let sector = |x, y| run_in_block(x, y) / 32;
        assert_eq!([sector(0, 0), sector(16, 0), sector(32, 0), sector(48, 0)], [0, 2, 8, 10]);
        assert_eq!([sector(0, 2), sector(16, 2), sector(32, 2), sector(48, 2)], [1, 3, 9, 11]);
        assert_eq!([sector(0, 6), sector(48, 6)], [5, 15]);
        assert_eq!(run_in_block(0, 1), 16, "a sector's second row follows its first");
    }

    #[test]
    fn a_layout_this_cannot_read_is_named() {
        let error = block_rows(&[0; GOB_BYTES], 16, 8, 64, 0x0100_0000_0000_0001).unwrap_err();
        assert!(error.contains("0x100000000000001"), "{error}");
    }

    #[test]
    fn rows_with_padding_lose_it() {
        let bytes: Vec<u8> = (0..32).collect();
        assert_eq!(
            linear_rows(&bytes, 2, 2, 16).unwrap(),
            [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23]
        );
    }
}
