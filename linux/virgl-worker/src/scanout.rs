// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Single event loop with the VMM. A late Hello or Release can present the last
//! flushed scanout even if the guest stopped drawing. No viewer means no readback.

use crate::jail::verify_peer;
use crate::proto::{Gpu, NO_MEMORY, Scanout, channels};
use guesthouse_frame_socket::{
    Colour, CursorMove, CursorShape, Descriptor, Format, Frame, FrameListener, FrameSocket, Message, Ring,
    sealed_bytes, sized_buffer,
};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;

const SLOTS: usize = 3;
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const XB24: u32 = u32::from_le_bytes(*b"XB24");
const AB24: u32 = u32::from_le_bytes(*b"AB24");

struct Buffers {
    ring: Ring,
    files: Vec<File>,
    busy: [bool; SLOTS],
}

struct Viewer {
    socket: FrameSocket,
    format: Option<Format>,
    ring: Option<Buffers>,
    wants_cursor: bool,
    blocked: bool,
}

pub(crate) struct Publisher {
    listener: FrameListener,
    viewer: Option<Viewer>,
    generation: u32,
    sequence: u64,
    latest: Option<Scanout>,
    dirty: bool,
    cursor: Option<(CursorShape, OwnedFd)>,
    position: CursorMove,
}

fn convert(pixels: &mut [u8], view: Scanout, fourcc: u32) {
    // All scanout layouts were validated when bound.
    let [mut b, g, mut r, a] = channels(view.layout.format).expect("validated pixel format");
    if matches!(fourcc, XB24 | AB24) {
        std::mem::swap(&mut r, &mut b);
    }
    let opaque = matches!(fourcc, AR24 | AB24) && matches!(view.layout.format, 2 | 4 | 68 | 134);
    if !opaque && [b, g, r, a] == [0, 1, 2, 3] {
        return;
    }
    for p in pixels.as_chunks_mut::<4>().0 {
        *p = [p[b], p[g], p[r], if opaque { 255 } else { p[a] }];
    }
}

impl Publisher {
    pub fn new(listener: FrameListener) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            viewer: None,
            generation: 0,
            sequence: 0,
            latest: None,
            dirty: false,
            cursor: None,
            position: CursorMove { visible: false, x: 0, y: 0, sdr_white_nits: 0 },
        })
    }

    pub fn reset(&mut self) {
        self.latest = None;
        self.dirty = false;
        self.hide_cursor();
        if let Some(viewer) = &mut self.viewer {
            viewer.ring = None;
        }
    }

    pub fn forget(&mut self, id: u32) {
        if self.latest.is_some_and(|s| s.id == id) {
            self.latest = None;
        }
    }

    pub fn flush(&mut self, view: Scanout) {
        self.latest = Some(view);
        self.dirty = true;
    }

    pub fn wait(&mut self, stream: &UnixStream) -> io::Result<bool> {
        let read = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [read(stream.as_raw_fd()), read(self.listener.as_fd().as_raw_fd()), read(-1)];
        if let Some(viewer) = &self.viewer {
            fds[2].fd = viewer.socket.as_fd().as_raw_fd();
            if viewer.blocked {
                fds[2].events |= libc::POLLOUT;
            }
        }
        loop {
            // SAFETY: all descriptors are borrowed through this call. No periodic timeout.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } >= 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        if fds[1].revents != 0 {
            match self.listener.accept() {
                Ok(socket) => {
                    if verify_peer(socket.as_fd()).is_ok() && socket.set_nonblocking(true).is_ok() {
                        self.viewer = Some(Viewer {
                            socket,
                            format: None,
                            ring: None,
                            wants_cursor: false,
                            blocked: false,
                        });
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
        }
        if fds[1].revents != 0 || fds[2].revents != 0 {
            if let Some(viewer) = &mut self.viewer
                && fds[2].revents & libc::POLLOUT != 0
            {
                viewer.blocked = false;
            }
            if self.receive().is_err() {
                self.viewer = None;
            }
        }
        Ok(fds[0].revents != 0)
    }

    fn receive(&mut self) -> io::Result<()> {
        // Bound the amount of viewer work ahead of the next GPU command.
        for _ in 0..64 {
            let Some(viewer) = &mut self.viewer else { break };
            let Some(packet) = viewer.socket.receive()? else { break };
            if !packet.fds.is_empty() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            match packet.message {
                Message::Hello(hello) if viewer.format.is_none() => {
                    let format = hello
                        .formats
                        .into_iter()
                        .find(|f| f.modifier == 0 && matches!(f.fourcc, XR24 | AR24 | XB24 | AB24))
                        .ok_or(io::ErrorKind::Unsupported)?;
                    viewer.format = Some(format);
                    self.dirty = self.latest.is_some();
                }
                Message::Release(release) if viewer.format.is_some() => {
                    if let Some(ring) = &mut viewer.ring
                        && ring.ring.generation == release.generation
                        && let Some(busy) = ring.busy.get_mut(release.slot as usize)
                    {
                        *busy = false;
                    }
                }
                Message::CursorWanted if viewer.format.is_some() => {
                    viewer.wants_cursor = true;
                    self.send_cursor(true);
                }
                Message::SyncWanted if viewer.format.is_some() => {} // CPU writes finish before Frame
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(())
    }

    pub fn pending(&mut self) -> Option<Scanout> {
        let view = self.latest?;
        let viewer = self.viewer.as_ref()?;
        viewer.format?;
        if !self.dirty || viewer.blocked {
            return None;
        }
        let needed = u64::from(view.rect.w) * u64::from(view.rect.h) * 4;
        if viewer.ring.as_ref().is_some_and(|b| b.ring.size >= needed && b.busy.iter().all(|v| *v)) {
            return None;
        }
        self.dirty = false;
        Some(view)
    }

    pub fn send_frame(&mut self, view: Scanout, mut pixels: Vec<u8>) {
        let Some(viewer) = &mut self.viewer else { return };
        let Some(format) = viewer.format else { return };
        convert(&mut pixels, view, format.fourcc);
        let mut write = || -> io::Result<()> {
            let size = (pixels.len() as u64).next_multiple_of(crate::server::page_size());
            if viewer.ring.as_ref().is_none_or(|b| b.ring.size < size) {
                self.generation = self.generation.wrapping_add(1).max(1);
                let ring = Ring { generation: self.generation, slots: SLOTS as u32, size };
                let files = (0..SLOTS)
                    .map(|_| sized_buffer("guesthouse-scanout", size).map(File::from))
                    .collect::<io::Result<Vec<_>>>()?;
                let fds = files.iter().map(AsFd::as_fd).collect::<Vec<_>>();
                viewer.socket.send(&Message::Ring(ring), &fds)?;
                viewer.ring = Some(Buffers { ring, files, busy: [false; SLOTS] });
            }
            let buffers = viewer.ring.as_mut().expect("ring established");
            let index = buffers.busy.iter().position(|v| !v).expect("free slot checked");
            buffers.files[index].write_all_at(&pixels, 0)?;
            self.sequence = self.sequence.wrapping_add(1);
            let descriptor = Descriptor {
                width: view.rect.w,
                height: view.rect.h,
                stride: view.rect.w * 4,
                offset: 0,
                format,
                colour: Colour::SRGB,
            };
            let frame = Frame {
                generation: buffers.ring.generation,
                slot: index as u32,
                sequence: self.sequence,
                descriptor,
            };
            viewer.socket.send(&Message::Frame(frame), &[])?;
            buffers.busy[index] = true;
            Ok(())
        };
        if let Err(e) = write() {
            if e.kind() == io::ErrorKind::WouldBlock {
                self.dirty = true;
                viewer.blocked = true;
            } else {
                self.viewer = None;
            }
        }
    }

    pub fn cursor_shape(&mut self, view: Scanout, mut pixels: Vec<u8>, hot_x: u32, hot_y: u32) -> Gpu<()> {
        convert(&mut pixels, view, AR24);
        let fd = sealed_bytes("guesthouse-cursor", &pixels).map_err(|_| NO_MEMORY)?;
        let shape = CursorShape {
            shape: view.id,
            width: view.rect.w,
            height: view.rect.h,
            pitch: view.rect.w * 4,
            hot_x,
            hot_y,
            size: pixels.len() as u32,
        };
        self.cursor = Some((shape, fd));
        self.position.visible = true;
        Ok(())
    }

    pub fn hide_cursor(&mut self) {
        self.cursor = None;
        self.position.visible = false;
        self.send_cursor(false);
    }

    pub fn move_cursor(&mut self, x: u32, y: u32, changed_shape: bool) {
        let (hot_x, hot_y) = self.cursor.as_ref().map_or((0, 0), |(s, _)| (s.hot_x, s.hot_y));
        self.position.x = x.wrapping_sub(hot_x) as i32;
        self.position.y = y.wrapping_sub(hot_y) as i32;
        self.send_cursor(changed_shape);
    }

    fn send_cursor(&mut self, shape: bool) {
        let Some(viewer) = self.viewer.as_ref().filter(|v| v.wants_cursor) else { return };
        if shape && let Some((shape, fd)) = &self.cursor {
            let _ = viewer.socket.send(&Message::CursorShape(*shape), &[fd.as_fd()]);
        }
        let _ = viewer.socket.send(&Message::CursorMove(self.position), &[]);
    }
}
