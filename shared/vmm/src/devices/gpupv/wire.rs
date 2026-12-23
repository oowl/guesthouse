// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Nonblocking daemon frames. Each recvmsg stops at a frame boundary so a file
//! sent with the next frame can never be attributed to an earlier one.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use guesthouse_transport::{
    EVENT_ANSWERS_RESETS, EVENT_AT_REST, Frame, FrameFlags, FrameHeader, FrameKind, HEADER_SIZE,
    MAX_OUTGOING_PAYLOAD,
};

use crate::devices::vmbus::{GpaRange, VmbusPacket, VmbusPacketKind};

pub(super) const NEED_COMP: u16 = 1;
const HAS_RANGES: u16 = 2;
pub(super) const OPEN_WINDOW_MAPS: u16 = 0x100;
pub(super) const ARENA: FrameKind = FrameKind::Other(0xf010);
pub(super) const WINDOW_MAP: FrameKind = FrameKind::Other(0xf011);
pub(super) const WINDOW_RESTORE: FrameKind = FrameKind::Other(0xf012);
pub(super) const WINDOW_RESTORED: FrameKind = FrameKind::Other(0xf013);
pub(super) const ANSWERS_RESETS: FrameKind = FrameKind::Other(EVENT_ANSWERS_RESETS);
pub(super) const AT_REST: FrameKind = FrameKind::Other(EVENT_AT_REST);
pub(super) const MAX_FRAME: usize = MAX_OUTGOING_PAYLOAD;
pub(super) const MAX_QUEUED: usize = 16 << 20;
// Leave space for a close, reset and reopen even if the socket has stalled.
const DATA_LIMIT: usize = MAX_QUEUED - 3 * HEADER_SIZE;

pub(super) fn malformed(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

/// Count the headers too, so even empty packets are bounded. The guest ring API
/// pops a packet before we know its length, so reserve room for the largest one.
#[derive(Default)]
pub(super) struct ToDaemon(VecDeque<u8>);

impl ToDaemon {
    pub fn can_pop(&self) -> bool {
        self.0.len() + HEADER_SIZE + MAX_FRAME <= DATA_LIMIT
    }

    pub fn can_ack(&self) -> bool {
        self.0.len() + HEADER_SIZE + 8 <= DATA_LIMIT
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn event(&mut self, kind: FrameKind, flags: u16, payload: &[u8]) -> io::Result<()> {
        self.enqueue(kind, flags, 0, None, payload)
    }

    /// `transaction` is a reset's number, and zero with the other events.
    pub fn lifecycle(&mut self, kind: FrameKind, flags: u16, transaction: u64) -> io::Result<()> {
        self.enqueue(kind, flags, transaction, None, &[])
    }

    pub fn packet(&mut self, packet: &VmbusPacket, daemon_tx: u64) -> io::Result<()> {
        // Zero means no daemon reply, including waits already completed locally.
        let flags = if daemon_tx == 0 { 0 } else { NEED_COMP };
        let ranges = (packet.kind == VmbusPacketKind::GpaDirect).then_some(packet.ranges.as_slice());
        self.enqueue(FrameKind::from_wire(packet.kind as u16), flags, daemon_tx, ranges, &packet.payload)
    }

    fn enqueue(
        &mut self,
        kind: FrameKind,
        mut flags: u16,
        transaction: u64,
        ranges: Option<&[GpaRange]>,
        payload: &[u8],
    ) -> io::Result<()> {
        let mut len = payload.len();
        if let Some(ranges) = ranges {
            flags |= HAS_RANGES;
            len = len.saturating_add(4).saturating_add(ranges.len().saturating_mul(16));
        }
        if len > MAX_FRAME {
            return Err(malformed("GPU-PV packet exceeds 4 MiB"));
        }
        if self.0.len() + HEADER_SIZE + len > MAX_QUEUED {
            return Err(io::Error::other("GPU-PV daemon queue full"));
        }
        let header = FrameHeader { payload_len: len as u32, kind, flags: FrameFlags(flags), transaction };
        self.0.reserve(HEADER_SIZE + len);
        self.0.extend(header.encode());
        if let Some(ranges) = ranges {
            self.0.extend((ranges.len() as u32).to_le_bytes());
            for range in ranges {
                self.0.extend(range.base.to_le_bytes());
                self.0.extend(range.len.to_le_bytes());
            }
        }
        self.0.extend(payload);
        Ok(())
    }

    pub fn flush(&mut self, mut stream: &UnixStream) -> io::Result<()> {
        while !self.0.is_empty() {
            match stream.write(self.0.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(sent) => drop(self.0.drain(..sent)),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

/// Partial header, payload and file survive WouldBlock. Memory is limited to one
/// validated frame, and the payload buffer is reused between packets.
#[derive(Default)]
pub(super) struct Receiver {
    header: [u8; HEADER_SIZE],
    payload: Vec<u8>,
    filled: usize,
    file: Option<OwnedFd>,
}

impl Receiver {
    pub fn has_partial(&self) -> bool {
        self.filled != 0
    }

    /// Valid until the next receive starts. Reuse these bytes for a blocked ring send.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn next(&mut self, stream: &UnixStream) -> io::Result<(Frame<'_>, Option<OwnedFd>)> {
        while self.filled < HEADER_SIZE {
            self.filled += receive(stream, &mut self.header[self.filled..], &mut self.file)?;
        }
        let header = FrameHeader::parse(&self.header);
        let len = header.payload_len as usize;
        if len > MAX_FRAME {
            return Err(malformed("GPU-PV daemon frame exceeds 4 MiB"));
        }
        self.payload.resize(len, 0);
        while self.filled < HEADER_SIZE + len {
            self.filled += receive(stream, &mut self.payload[self.filled - HEADER_SIZE..], &mut self.file)?;
        }
        if self.file.is_some() != matches!(header.kind, ARENA | WINDOW_MAP) {
            return Err(malformed("wrong number of descriptors for GPU-PV frame"));
        }
        self.filled = 0;
        Ok((Frame { header, payload: &self.payload }, self.file.take()))
    }
}

fn receive(stream: &UnixStream, bytes: &mut [u8], file: &mut Option<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() };
    // SAFETY: CMSG_SPACE computes a constant size. Alignment padding can fit a second fd.
    const SPACE: usize = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize };
    let mut control = [0u64; SPACE.div_ceil(size_of::<u64>())];
    // SAFETY: zero is valid for an msghdr. All buffers below remain live during recvmsg.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = SPACE as _;
    let count = loop {
        // SAFETY: msg points to writable, aligned buffers of the indicated lengths.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    };

    // Own every descriptor before checking truncation or duplicates. Linux closes
    // any excess descriptors that did not fit into the returned control buffer.
    let mut invalid = false;
    let ctrl_base = msg.msg_control as usize;
    let ctrl_end = ctrl_base.saturating_add((msg.msg_controllen as usize).min(SPACE));
    // SAFETY: Linux constructs the cmsghdr chain within the aligned buffer supplied
    // above. SCM_RIGHTS data consists of newly installed, uniquely owned raw fds.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            let addr = cmsg as usize;
            if addr < ctrl_base || addr.saturating_add(size_of::<libc::cmsghdr>()) > ctrl_end {
                invalid = true;
                break;
            }
            let reported = (*cmsg).cmsg_len as usize;
            let available = reported.min(ctrl_end - addr);
            let header_len = libc::CMSG_LEN(0) as usize;
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let len = available.saturating_sub(header_len);
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..len / size_of::<RawFd>() {
                    let raw = data.add(i).read_unaligned();
                    if raw >= 0 {
                        invalid |= file.replace(OwnedFd::from_raw_fd(raw)).is_some();
                    } else {
                        invalid = true;
                    }
                }
            }
            if available < header_len || available != reported {
                invalid = true;
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 || invalid {
        file.take();
        return Err(malformed("invalid, truncated or excess GPU-PV descriptors"));
    }
    if count == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(count)
}
