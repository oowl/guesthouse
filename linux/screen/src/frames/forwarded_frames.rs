//! Frames from a Linux guest on the forwarded GPU (`nvfwd`). Zero GTK: produces `SlotFrame`s.

use super::ring::file_size;
use super::{FrameSource, SlotFrame};
use guesthouse_app_core::own_socket::{self, Full};
use guesthouse_app_core::vm_args::FRAMES_PREFIX;
use guesthouse_frame_socket::{Colour, Descriptor, Format};
use rustix::io::{pread, pwrite};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use std::fs::File;
use std::io::{self, ErrorKind, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;

const LATEST: u64 = 0x40;
const HELD: u64 = 0x48;
const CLAIMED: u64 = 0x50;
const READING: u64 = 0x58;
const PRESENT: u64 = 0x80;
const KEPT: usize = 3;
const MOST_SLOTS: usize = 16;
const BUFFERS_MESSAGE: usize = 16;
const SURFACE_MESSAGE: usize = 32;
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const SLOT_MASK: u32 = 0xFF;

#[derive(Clone)]
struct Buffer {
    file: Arc<OwnedFd>,
    width: u32,
    height: u32,
    stride: u32,
    format: Format,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default())
}

fn known_slot(word: u64) -> Option<usize> {
    Some((word & u64::from(SLOT_MASK)) as usize).filter(|slot| *slot < MOST_SLOTS)
}

fn take_message(
    bytes: &[u8],
    fds: Vec<OwnedFd>,
    buffers: &mut Vec<Option<Buffer>>,
    recent: &mut Vec<usize>,
    generation: &mut u32,
) {
    if bytes.len() == SURFACE_MESSAGE {
        let Some(fd) = fds.into_iter().next() else { return };
        let Some(slot) = known_slot(u64::from(word(bytes, 12))) else { return };
        let modifier = u64::from(word(bytes, 24)) << 32 | u64::from(word(bytes, 20));
        let format = Format { fourcc: word(bytes, 16), modifier };
        let (width, height, stride) = (word(bytes, 0), word(bytes, 4), word(bytes, 8));
        if buffers.len() <= slot {
            buffers.resize(slot + 1, None);
        }
        buffers[slot] = Some(Buffer { file: Arc::new(fd), width, height, stride, format });
        *generation = generation.wrapping_add(1);
    } else if bytes.len() == BUFFERS_MESSAGE {
        let (width, height, stride) = (word(bytes, 0), word(bytes, 4), word(bytes, 8));
        let format = Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 };
        let each = |fd| Some(Buffer { file: Arc::new(fd), width, height, stride, format });
        *buffers = fds.into_iter().map(each).collect();
        recent.clear();
        *generation = generation.wrapping_add(1);
    }
}

pub struct ForwardedFrames {
    socket: UnixStream,
    shared: File,
    buffers: Vec<Option<Buffer>>,
    recent: Vec<usize>,
    generation: u32,
    shown: u64,
    alive: bool,
}

impl ForwardedFrames {
    pub fn connect(run_folder: &Path) -> io::Result<Self> {
        let shared = own_socket::open_file(&run_folder.join(format!("{FRAMES_PREFIX}.display")))?;
        let socket = run_folder.join(format!("{FRAMES_PREFIX}.sock"));
        let (socket, _) = own_socket::connect(&socket, Full::Wait)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            shared,
            buffers: Vec::new(),
            recent: Vec::new(),
            generation: 1,
            shown: 0,
            alive: true,
        })
    }

    fn read_word(&self, at: u64) -> u64 {
        let mut bytes = [0; 8];
        match pread(&self.shared, &mut bytes, at) {
            Ok(_) => u64::from_le_bytes(bytes),
            Err(_) => 0,
        }
    }

    fn write_word(&self, at: u64, value: &[u8]) {
        let _ = pwrite(&self.shared, value, at);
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
                Ok(result) if result.bytes > 0 => take_message(
                    &bytes[..result.bytes],
                    fds,
                    &mut self.buffers,
                    &mut self.recent,
                    &mut self.generation,
                ),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                _ => {
                    self.alive = false;
                    return;
                }
            }
        }
    }

    fn publish_held(&self) {
        let mask = self.recent.iter().fold(0u32, |mask, slot| mask | 1 << slot);
        self.write_word(HELD, &mask.to_le_bytes());
    }

    fn hold(&mut self, slot: usize, latest: u64) -> bool {
        self.recent.push(slot);
        if self.recent.len() > KEPT {
            self.recent.remove(0);
        }
        self.publish_held();
        if self.read_word(CLAIMED) >> slot & 1 == 1 {
            self.recent.pop();
            self.publish_held();
            return false;
        }
        let present = self.read_word(PRESENT + slot as u64 * 8);
        self.write_word(READING, &present.to_le_bytes());
        self.read_word(LATEST) == latest
    }
}

impl FrameSource for ForwardedFrames {
    fn newest_slot(&mut self) -> Option<SlotFrame> {
        self.receive();
        let latest = self.read_word(LATEST);
        let sequence = latest >> 8;
        let slot = known_slot(latest)?;
        let buffer = self.buffers.get(slot).cloned().flatten()?;
        if sequence == self.shown || !self.hold(slot, latest) {
            return None;
        }
        self.shown = sequence;
        let descriptor = Descriptor {
            width: buffer.width,
            height: buffer.height,
            stride: buffer.stride,
            offset: 0,
            format: buffer.format,
            colour: Colour::SRGB,
        };
        if !file_size(&*buffer.file).is_some_and(|size| descriptor.fits(size)) {
            return None;
        }
        Some(SlotFrame::new(buffer.file, descriptor, self.generation, slot as u32, None, Box::new(|| {})))
    }

    fn alive(&self) -> bool {
        self.alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    #[test]
    fn frames_come_from_this_vm_s_own_socket_and_page() {
        let folder = std::env::temp_dir().join(format!("gh-forwarded-frames-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let at = |name: &str| folder.join(name);
        let _theirs = UnixListener::bind(at("theirs.sock")).unwrap();
        std::fs::write(at("theirs.display"), [0; 256]).unwrap();
        let place = |ending: &str, linked: bool| {
            let (from, to) = (at(&format!("theirs.{ending}")), at(&format!("{FRAMES_PREFIX}.{ending}")));
            let _ = std::fs::remove_file(&to);
            if linked { symlink(from, to).unwrap() } else { std::fs::hard_link(from, to).unwrap() }
        };
        for (page, socket) in [(true, false), (false, true), (false, false)] {
            place("display", page);
            place("sock", socket);
            assert_eq!(ForwardedFrames::connect(&folder).is_ok(), !page && !socket, "{page} {socket}");
        }
        let _ = std::fs::remove_dir_all(&folder);
    }
}
