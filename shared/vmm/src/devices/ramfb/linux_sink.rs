// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Mutex;

use guesthouse_frame_socket::{
    Colour, Descriptor, Format, Frame, FrameListener, FrameSocket, Message, Packet, Ring, SOCKET_NAME,
    sized_buffer,
};

use super::{
    DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888, MAX_RAMFB_BYTES,
    RamFbFrameSink,
};

use crate::arch::x86_64::serial::bind_socket_0600;

const RING_SLOTS: usize = 3;
const MAX_MESSAGES_PER_POLL: usize = 64;
const LINEAR_MODIFIER: u64 = 0;

fn page_align_up(size: usize) -> Option<usize> {
    let page = crate::layout::host_page_size();
    size.checked_next_multiple_of(page)
}

fn choose_output_format(src_fourcc: u32, viewer_formats: &[Format]) -> Option<(u32, bool)> {
    let supports =
        |fourcc: u32| viewer_formats.iter().any(|f| f.fourcc == fourcc && f.modifier == LINEAR_MODIFIER);
    if supports(src_fourcc) {
        return Some((src_fourcc, false));
    }
    let twin = match src_fourcc {
        DRM_FORMAT_ARGB8888 => DRM_FORMAT_XRGB8888,
        DRM_FORMAT_ABGR8888 => DRM_FORMAT_XBGR8888,
        _ => src_fourcc,
    };
    if supports(twin) {
        return Some((twin, false));
    }
    let swapped = match src_fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => {
            if supports(DRM_FORMAT_XBGR8888) {
                DRM_FORMAT_XBGR8888
            } else if supports(DRM_FORMAT_ABGR8888) {
                DRM_FORMAT_ABGR8888
            } else {
                return None;
            }
        }
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => {
            if supports(DRM_FORMAT_XRGB8888) {
                DRM_FORMAT_XRGB8888
            } else if supports(DRM_FORMAT_ARGB8888) {
                DRM_FORMAT_ARGB8888
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some((swapped, true))
}

fn viewer_supports_any_32bpp(formats: &[Format]) -> bool {
    formats.iter().any(|f| {
        f.modifier == LINEAR_MODIFIER
            && matches!(
                f.fourcc,
                DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 | DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888
            )
    })
}

struct MappedSlot {
    fd: OwnedFd,
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: `MappedSlot` uniquely owns its `MAP_SHARED` `memfd` mapping and mutates bytes only
// under exclusive `&mut self` access while the slot is not in flight to a viewer.
unsafe impl Send for MappedSlot {}

impl MappedSlot {
    fn new(index: usize, size: usize) -> io::Result<Self> {
        if size == 0 || size > MAX_RAMFB_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("ramfb slot size {size} out of bounds"),
            ));
        }
        let fd = sized_buffer(&format!("ramfb-slot-{index}"), size as u64)?;
        // SAFETY: `fd` is a valid sealed `memfd` sized to `size` bytes; `MAP_SHARED` ensures
        // writes are visible to the peer that maps the received `SCM_RIGHTS` descriptor.
        let mapped = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(mapped.cast::<u8>())
            .ok_or_else(|| io::Error::other("mmap returned null pointer"))?;
        Ok(Self { fd, ptr, len: size })
    }

    fn write_pixels(
        &mut self,
        width: u32,
        height: u32,
        src_stride: u32,
        pixels: &[u8],
        swap_rb: bool,
    ) -> bool {
        let Some(row_bytes) = (width as usize).checked_mul(4) else {
            return false;
        };
        let Some(needed) = row_bytes.checked_mul(height as usize) else {
            return false;
        };
        if needed > self.len {
            return false;
        }
        let src_stride_usize = src_stride as usize;
        if src_stride_usize < row_bytes {
            return false;
        }
        for y in 0..height as usize {
            let Some(src_off) = y.checked_mul(src_stride_usize) else {
                return false;
            };
            let Some(src_end) = src_off.checked_add(row_bytes) else {
                return false;
            };
            let Some(src_row) = pixels.get(src_off..src_end) else {
                return false;
            };
            let dst_off = y * row_bytes;
            if !swap_rb {
                // SAFETY: `dst_off + row_bytes <= needed <= self.len` and `src_row` does not
                // overlap this freshly allocated `memfd` mapping.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        src_row.as_ptr(),
                        self.ptr.as_ptr().add(dst_off),
                        row_bytes,
                    );
                }
            } else {
                let mut x = 0usize;
                while x < row_bytes {
                    // SAFETY: `dst_off + x + 3 < needed <= self.len` and `x + 3 < row_bytes`.
                    unsafe {
                        let dst = self.ptr.as_ptr().add(dst_off + x);
                        core::ptr::write(dst, src_row[x + 2]);
                        core::ptr::write(dst.add(1), src_row[x + 1]);
                        core::ptr::write(dst.add(2), src_row[x]);
                        core::ptr::write(dst.add(3), src_row[x + 3]);
                    }
                    x += 4;
                }
            }
        }
        true
    }
}

impl Drop for MappedSlot {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from `libc::mmap` in `MappedSlot::new`.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

struct SlotRing {
    generation: u32,
    slot_size: usize,
    slots: [MappedSlot; RING_SLOTS],
    in_flight: [bool; RING_SLOTS],
    announced: bool,
}

impl SlotRing {
    fn allocate(generation: u32, slot_size: usize) -> io::Result<Self> {
        let slots =
            [MappedSlot::new(0, slot_size)?, MappedSlot::new(1, slot_size)?, MappedSlot::new(2, slot_size)?];
        Ok(Self { generation, slot_size, slots, in_flight: [false; RING_SLOTS], announced: false })
    }

    fn free_slot(&self) -> Option<usize> {
        self.in_flight.iter().position(|&busy| !busy)
    }
}

struct ViewerConn {
    socket: FrameSocket,
    greeted: bool,
    formats: Vec<Format>,
    ring: Option<SlotRing>,
    pending_latest: bool,
}

#[derive(Default)]
struct CachedFrame {
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    pixels: Vec<u8>,
}

struct SinkInner {
    listener: FrameListener,
    viewer: Option<ViewerConn>,
    next_generation: u32,
    sequence: u64,
    last_frame: Option<CachedFrame>,
    peer_verifier: fn(RawFd) -> io::Result<()>,
}

impl SinkInner {
    fn accept_pending(&mut self) {
        loop {
            match self.listener.accept() {
                Ok(socket) => {
                    if (self.peer_verifier)(socket.as_fd().as_raw_fd()).is_err() {
                        // Reject and immediately drop unauthorized peer connections.
                        drop(socket);
                        continue;
                    }
                    if socket.set_nonblocking(true).is_err() {
                        continue;
                    }
                    self.viewer = Some(ViewerConn {
                        socket,
                        greeted: false,
                        formats: Vec::new(),
                        ring: None,
                        pending_latest: false,
                    });
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn drain_messages(&mut self) {
        for _ in 0..MAX_MESSAGES_PER_POLL {
            let Some(viewer) = self.viewer.as_mut() else {
                return;
            };
            match viewer.socket.receive() {
                Ok(None) => return,
                Ok(Some(Packet { message, .. })) => {
                    let keep = match message {
                        Message::Hello(hello) if !viewer.greeted => {
                            if viewer_supports_any_32bpp(&hello.formats) {
                                viewer.greeted = true;
                                viewer.formats = hello.formats;
                                viewer.pending_latest = self.last_frame.is_some();
                                true
                            } else {
                                false
                            }
                        }
                        Message::Release(release) if viewer.greeted => {
                            if let Some(ring) = viewer.ring.as_mut()
                                && release.generation == ring.generation
                                && (release.slot as usize) < RING_SLOTS
                            {
                                ring.in_flight[release.slot as usize] = false;
                            }
                            true
                        }
                        // `guesthouse-screen` sends these after `Hello`; ramfb has no cursor or syncobj.
                        Message::CursorWanted | Message::SyncWanted if viewer.greeted => true,
                        _ => false,
                    };
                    if !keep {
                        self.viewer = None;
                        return;
                    }
                }
                Err(_) => {
                    self.viewer = None;
                    return;
                }
            }
        }
    }

    fn try_send_latest(&mut self) {
        let Some(viewer) = self.viewer.as_mut() else {
            return;
        };
        if !std::mem::take(&mut viewer.pending_latest) {
            return;
        }
        let Some(&CachedFrame { width, height, stride, fourcc, ref pixels }) = self.last_frame.as_ref()
        else {
            return;
        };
        let Some(row_bytes) = (width as usize).checked_mul(4) else {
            return;
        };
        let Some(needed) = row_bytes.checked_mul(height as usize) else {
            return;
        };
        let Some(slot_size) = page_align_up(needed) else {
            return;
        };
        if slot_size > MAX_RAMFB_BYTES {
            return;
        }

        let Some((out_fourcc, swap_rb)) = choose_output_format(fourcc, &viewer.formats) else {
            return;
        };

        let need_new_ring = viewer.ring.as_ref().is_none_or(|r| r.slot_size < slot_size);
        if need_new_ring {
            let generation = self.next_generation;
            self.next_generation = self.next_generation.wrapping_add(1).max(1);
            let Ok(ring) = SlotRing::allocate(generation, slot_size) else {
                return;
            };
            viewer.ring = Some(ring);
        }

        let Some(ring) = viewer.ring.as_mut() else {
            return;
        };
        if !ring.announced {
            let msg = Message::Ring(Ring {
                generation: ring.generation,
                slots: RING_SLOTS as u32,
                size: ring.slot_size as u64,
            });
            let fds: [BorrowedFd<'_>; RING_SLOTS] =
                [ring.slots[0].fd.as_fd(), ring.slots[1].fd.as_fd(), ring.slots[2].fd.as_fd()];
            match viewer.socket.send(&msg, &fds) {
                Ok(()) => ring.announced = true,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    viewer.pending_latest = true;
                    return;
                }
                Err(_) => {
                    self.viewer = None;
                    return;
                }
            }
        }

        let Some(slot_idx) = ring.free_slot() else {
            // A Release will wake the publisher even if the guest stops drawing.
            viewer.pending_latest = true;
            return;
        };
        if !ring.slots[slot_idx].write_pixels(width, height, stride, pixels, swap_rb) {
            return;
        }

        let seq = self.sequence.wrapping_add(1);
        let frame = Frame {
            generation: ring.generation,
            slot: slot_idx as u32,
            sequence: seq,
            descriptor: Descriptor {
                width,
                height,
                stride: row_bytes as u32,
                offset: 0,
                format: Format { fourcc: out_fourcc, modifier: LINEAR_MODIFIER },
                colour: Colour::SRGB,
            },
        };
        match viewer.socket.send(&Message::Frame(frame), &[]) {
            Ok(()) => {
                ring.in_flight[slot_idx] = true;
                self.sequence = seq;
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => viewer.pending_latest = true,
            Err(_) => {
                self.viewer = None;
            }
        }
    }
}

/// Non-blocking Linux `FrameListener` sink speaking the `guesthouse-frame-socket` protocol
/// (`Hello` -> `Ring` -> `Frame` -> `Release`) over a triple-buffered sealed `memfd` ring.
pub struct FrameSocketRamFbSink {
    socket_path: PathBuf,
    inner: Mutex<SinkInner>,
}

impl FrameSocketRamFbSink {
    /// Bind a non-blocking frame socket listener at `path` (replacing any stale socket file).
    pub fn bind(path: &Path) -> io::Result<Self> {
        Self::bind_with_peer_verifier(path, crate::os::verify_peer_euid)
    }

    pub(super) fn bind_with_peer_verifier(
        path: &Path,
        peer_verifier: fn(RawFd) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (listener, _) = bind_socket_0600(path, true, FrameListener::bind)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            socket_path: path.to_path_buf(),
            inner: Mutex::new(SinkInner {
                listener,
                viewer: None,
                next_generation: 1,
                sequence: 0,
                last_frame: None,
                peer_verifier,
            }),
        })
    }

    /// Bind a non-blocking frame socket listener at `<run_dir>/frames.sock`.
    pub fn bind_in_dir(run_dir: &Path) -> io::Result<Self> {
        Self::bind(&run_dir.join(SOCKET_NAME))
    }

    /// Path of the bound Unix SEQPACKET socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept viewers, drain `Hello`/`Release`, and retry the newest pending frame.
    pub fn service(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.accept_pending();
        inner.drain_messages();
        inner.try_send_latest();
    }
}

impl RamFbFrameSink for FrameSocketRamFbSink {
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.accept_pending();
        inner.drain_messages();
        // A newer capture supersedes any deferred frame, so the queue
        // never needs more than one snapshot regardless of viewer speed.
        let cached = inner.last_frame.get_or_insert_default();
        cached.width = width;
        cached.height = height;
        cached.stride = stride;
        cached.fourcc = fourcc;
        cached.pixels.clear();
        cached.pixels.extend_from_slice(pixels);
        if let Some(viewer) = inner.viewer.as_mut() {
            viewer.pending_latest = viewer.greeted;
        }
        inner.try_send_latest();
    }

    fn poll_fds(&self) -> Vec<RawFd> {
        self.poll_interests().into_iter().map(|(fd, _)| fd).collect()
    }

    fn poll_interests(&self) -> Vec<(RawFd, bool)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut fds = Vec::with_capacity(2);
        fds.push((inner.listener.as_fd().as_raw_fd(), false));
        if let Some(ref viewer) = inner.viewer {
            // A full ring needs a Release. Watching a writable socket
            // in that state would spin indefinitely.
            let writable =
                viewer.pending_latest && viewer.ring.as_ref().is_some_and(|ring| ring.free_slot().is_some());
            fds.push((viewer.socket.as_fd().as_raw_fd(), writable));
        }
        fds
    }

    fn has_viewers(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.viewer.as_ref().is_some_and(|v| v.greeted)
    }

    fn service(&self) {
        FrameSocketRamFbSink::service(self);
    }
}

#[test]
fn would_block_arms_write_interest_until_ring_or_frame_is_sent() {
    use guesthouse_frame_socket::Hello;

    let dir = tempfile::tempdir().unwrap();
    let sink = FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap();
    let client = FrameSocket::connect(sink.socket_path()).unwrap();
    client.set_nonblocking(true).unwrap();
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    client.send(&Message::Hello(hello), &[]).unwrap();
    sink.service();
    for sequence in 1..=2 {
        // Fill the real nonblocking send queue before the first Ring,
        // then again with the ring announced and a free slot available.
        {
            let inner = sink.inner.lock().unwrap();
            let socket = &inner.viewer.as_ref().unwrap().socket;
            loop {
                if let Err(e) = socket.send(&Message::CursorWanted, &[]) {
                    assert_eq!(e.kind(), ErrorKind::WouldBlock);
                    break;
                }
            }
        }
        sink.publish_frame(1, 1, 4, DRM_FORMAT_XRGB8888, &[sequence as u8; 4]);
        assert!(sink.poll_interests()[1].1);
        while let Some(packet) = client.receive().unwrap() {
            assert_eq!(packet.message, Message::CursorWanted);
        }
        sink.service();
        assert!(!sink.poll_interests()[1].1);
        if sequence == 1 {
            assert!(matches!(client.receive().unwrap().unwrap().message, Message::Ring(_)));
        }
        let Message::Frame(frame) = client.receive().unwrap().unwrap().message else {
            panic!("expected deferred frame");
        };
        assert_eq!(frame.sequence, sequence);
        sink.service();
        assert!(client.receive().unwrap().is_none());
    }
}
