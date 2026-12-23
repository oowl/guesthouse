// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux stream framing shared by the nvfwd and virgl proxies. Each socket
//! has one reader. Callers serialize writes independently of the read side.

use std::io::{self, ErrorKind};
use std::mem::{self, offset_of};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use guesthouse_gpu_worker_proto::{MAX_GPU_WORKER_PAYLOAD, WorkerFrameHeader, WorkerRamSpan};

use crate::mem::GuestMemory;

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const MAX_NESTED_MAP_OPS: usize = 64;
const MAX_FDS: usize = 4;
// SAFETY: CMSG_SPACE is a constant size calculation.
const CONTROL_SIZE: usize = unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) as usize };
type Control = [u64; CONTROL_SIZE.div_ceil(size_of::<u64>())];

pub(crate) fn malformed() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid GPU worker message")
}

pub(crate) fn status(result: io::Result<()>) -> [u8; 4] {
    result.map_or_else(|e| -e.raw_os_error().unwrap_or(libc::EINVAL), |()| 0).to_le_bytes()
}

pub(crate) fn ram_spans(mem: &GuestMemory) -> Vec<WorkerRamSpan> {
    mem.ram_spans()
        .into_iter()
        .map(|s| WorkerRamSpan { gpa: s.gpa, mem_offset: s.mem_offset as u64, size: s.size as u64 })
        .collect()
}

pub(crate) fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    // A blocking AF_UNIX connect can wait indefinitely on a full listen queue.
    let bytes = path.as_os_str().as_encoded_bytes();
    // SAFETY: plain C socket address. The zero tail terminates sun_path.
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(ErrorKind::InvalidInput.into());
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = src as _;
    }
    let len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    let start = Instant::now();
    loop {
        // SAFETY: socket returns a new file descriptor on success.
        let fd = unsafe {
            libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a newly created Unix stream socket, and addr contains len initialized bytes.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        if unsafe { libc::connect(fd, (&raw const addr).cast(), len) } == 0 {
            return Ok(stream);
        }
        let err = io::Error::last_os_error();
        if !matches!(
            err.kind(),
            ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                | ErrorKind::WouldBlock
                | ErrorKind::Interrupted
        ) {
            return Err(err);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(err);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

pub(crate) struct Frame {
    pub opcode: u16,
    pub payload: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

impl Frame {
    pub fn one_fd(mut self) -> io::Result<OwnedFd> {
        if self.fds.len() != 1 {
            return Err(malformed());
        }
        Ok(self.fds.pop().unwrap())
    }

    pub fn expect(self, opcode: u16) -> io::Result<Vec<u8>> {
        if self.opcode != opcode || !self.fds.is_empty() {
            return Err(malformed());
        }
        Ok(self.payload)
    }
}

/// A verified, pre-connected socket. All descriptors sent by this endpoint are borrowed.
pub(crate) struct Worker {
    stream: UnixStream,
    timeout: Duration,
}

impl AsRawFd for Worker {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}

impl Worker {
    pub fn new(stream: UnixStream, timeout: Duration) -> io::Result<Self> {
        crate::os::verify_peer_euid(stream.as_raw_fd())?;
        let timeout = timeout.max(Duration::from_millis(1));
        Instant::now().checked_add(timeout).ok_or(ErrorKind::InvalidInput)?;
        Ok(Self { stream, timeout })
    }

    pub fn handshake(
        &mut self,
        hello: u16,
        bytes: &[u8],
        mem: &GuestMemory,
        extra_fds: &[BorrowedFd<'_>],
        ready: u16,
    ) -> io::Result<Vec<u8>> {
        // The worker gets the entire raw RAM file. Once the first byte might
        // have gone out, even a failed handshake cannot revoke that access.
        mem.mark_shared_with_external_worker().map_err(io::Error::other)?;
        let mut fds = Vec::with_capacity(extra_fds.len() + 1);
        fds.push(mem.fd());
        fds.extend_from_slice(extra_fds);
        self.send_fds(hello, bytes, &fds)?;
        let reply = self.recv()?.expect(ready)?;
        self.timeout = REQUEST_TIMEOUT;
        Ok(reply)
    }

    pub fn interrupt_read(&self) {
        let _ = self.stream.shutdown(Shutdown::Read);
    }

    pub fn disconnect(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    pub fn shutdown(&self, opcode: u16) {
        let _ = self.send(opcode, &[]);
        self.disconnect();
    }

    fn wait(&self, events: i16, deadline: Option<Instant>) -> io::Result<()> {
        let mut pfd = libc::pollfd { fd: self.stream.as_raw_fd(), events, revents: 0 };
        loop {
            let millis = match deadline {
                None => -1,
                Some(end) => {
                    let left = end.checked_duration_since(Instant::now()).ok_or(ErrorKind::TimedOut)?;
                    left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
                }
            };
            // SAFETY: pfd is one writable pollfd for the live socket.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, millis) };
            if rc > 0 {
                // Let the next syscall report EOF or the socket error.
                return Ok(());
            }
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
    }

    // Every syscall is nonblocking. Recompute the budget after EINTR, a short
    // transfer, or a readiness race, including across header/payload boundaries.
    fn transfer(&self, events: i16, deadline: Instant, mut f: impl FnMut() -> isize) -> io::Result<usize> {
        loop {
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            let n = f();
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => self.wait(events, Some(deadline))?,
                _ => return Err(err),
            }
        }
    }

    pub fn send(&self, opcode: u16, payload: &[u8]) -> io::Result<()> {
        self.send_fds(opcode, payload, &[])
    }

    /// nvfwd control writes are at most a header and one u32. Never block
    /// another vCPU on socket backpressure while holding its write lock. A
    /// short send is fatal because the stream is no longer at a frame boundary.
    pub(super) fn send_control(&self, opcode: u16, payload: &[u8]) -> io::Result<()> {
        let mut bytes = [0; WorkerFrameHeader::SIZE + 4];
        let len = WorkerFrameHeader::SIZE + payload.len();
        bytes[..WorkerFrameHeader::SIZE]
            .copy_from_slice(&WorkerFrameHeader::new(opcode, 0, payload.len() as u32).to_bytes());
        bytes[WorkerFrameHeader::SIZE..len].copy_from_slice(payload);
        // SAFETY: the complete control frame is initialized, and the socket is live.
        let n = unsafe {
            libc::send(
                self.stream.as_raw_fd(),
                bytes.as_ptr().cast(),
                len,
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != len {
            return Err(ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    pub fn reply(&self, opcode: u16, result: io::Result<()>) -> io::Result<()> {
        self.send(opcode, &status(result))
    }

    pub fn send_fds(&self, opcode: u16, payload: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let deadline = Instant::now() + self.timeout;
        if payload.len() > MAX_GPU_WORKER_PAYLOAD || fds.len() > MAX_FDS {
            return Err(ErrorKind::InvalidInput.into());
        }
        let header = WorkerFrameHeader::new(opcode, 0, payload.len() as u32).to_bytes();
        let mut iov = [
            libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() },
            libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() },
        ];
        let mut control = Control::default();
        // SAFETY: zero is a valid empty msghdr. Both slices and control live through sendmsg.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = iov.len();
        if !fds.is_empty() {
            let bytes = (fds.len() * size_of::<RawFd>()) as u32;
            msg.msg_control = control.as_mut_ptr().cast();
            // SAFETY: control is aligned and sized for up to MAX_FDS raw descriptors.
            unsafe {
                msg.msg_controllen = libc::CMSG_SPACE(bytes) as usize;
                let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(bytes) as usize;
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for (i, fd) in fds.iter().enumerate() {
                    data.add(i).write_unaligned(fd.as_raw_fd());
                }
            }
        }
        let socket = self.stream.as_raw_fd();
        let flags = libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT;
        let sent = self.transfer(libc::POLLOUT, deadline, || {
            // SAFETY: all message pointers reference the live buffers above.
            unsafe { libc::sendmsg(socket, &raw const msg, flags) }
        })?;
        if sent == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        // Rights accompany the first byte only, even after a short write.
        for mut tail in [&header[sent.min(header.len())..], &payload[sent.saturating_sub(header.len())..]] {
            while !tail.is_empty() {
                let n = self.transfer(libc::POLLOUT, deadline, || {
                    // SAFETY: the live suffix is readable through the send.
                    unsafe { libc::send(socket, tail.as_ptr().cast(), tail.len(), flags) }
                })?;
                if n == 0 {
                    return Err(ErrorKind::WriteZero.into());
                }
                tail = &tail[n..];
            }
        }
        Ok(())
    }

    /// The nvfwd reader may idle indefinitely between requests. Once a frame
    /// starts, the same finite budget applies as for synchronous exchanges.
    pub fn recv_next(&self) -> io::Result<Frame> {
        self.wait(libc::POLLIN, None)?;
        self.recv()
    }

    pub fn recv(&self) -> io::Result<Frame> {
        let deadline = Instant::now() + self.timeout;
        let mut header = [0; WorkerFrameHeader::SIZE];
        let mut fds = Vec::new();
        self.read_exact(&mut header, &mut fds, deadline)?;
        let hdr = WorkerFrameHeader::from_bytes(&header)?;
        if hdr.flags != 0 {
            return Err(malformed());
        }
        let mut payload = vec![0; hdr.payload_len as usize];
        self.read_exact(&mut payload, &mut fds, deadline)?;
        Ok(Frame { opcode: hdr.opcode, payload, fds })
    }

    // Stop at each frame boundary and accept ancillary data on any fragment.
    fn read_exact(&self, mut dst: &mut [u8], fds: &mut Vec<OwnedFd>, deadline: Instant) -> io::Result<()> {
        while !dst.is_empty() {
            let mut iov = libc::iovec { iov_base: dst.as_mut_ptr().cast(), iov_len: dst.len() };
            let mut control = Control::default();
            // SAFETY: zero initializes unused msghdr fields, all output buffers are writable.
            let mut msg: libc::msghdr = unsafe { mem::zeroed() };
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = CONTROL_SIZE;
            let n = self.transfer(libc::POLLIN, deadline, || {
                // SAFETY: recvmsg writes only to the iovec and control buffer supplied above.
                unsafe {
                    libc::recvmsg(
                        self.stream.as_raw_fd(),
                        &raw mut msg,
                        libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT,
                    )
                }
            })?;

            // Adopt all delivered FDs before returning any error, including MSG_CTRUNC.
            // Linux closes excess descriptors which did not fit in the control buffer.
            let mut invalid = msg.msg_flags & libc::MSG_CTRUNC != 0;
            let base = msg.msg_control as usize;
            let end = base + msg.msg_controllen.min(CONTROL_SIZE);
            // SAFETY: Linux constructs aligned cmsghdr records. Clamp every record to
            // the actual buffer and adopt only whole, newly received SCM_RIGHTS fds.
            unsafe {
                let mut c = libc::CMSG_FIRSTHDR(&raw const msg);
                while !c.is_null() {
                    let addr = c as usize;
                    if addr < base || addr.saturating_add(size_of::<libc::cmsghdr>()) > end {
                        return Err(malformed());
                    }
                    let reported = (*c).cmsg_len;
                    let len = reported.min(end - addr);
                    let prefix = libc::CMSG_LEN(0) as usize;
                    if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                        let bytes = len.saturating_sub(prefix);
                        invalid |= !bytes.is_multiple_of(size_of::<RawFd>());
                        let data = libc::CMSG_DATA(c).cast::<RawFd>();
                        for i in 0..bytes / size_of::<RawFd>() {
                            let raw = data.add(i).read_unaligned();
                            if raw >= 0 {
                                fds.push(OwnedFd::from_raw_fd(raw));
                            } else {
                                invalid = true;
                            }
                        }
                    } else {
                        invalid = true;
                    }
                    if len < prefix || len != reported {
                        return Err(malformed());
                    }
                    c = libc::CMSG_NXTHDR(&raw const msg, c);
                }
            }
            if invalid || fds.len() > MAX_FDS {
                return Err(malformed());
            }
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            dst = &mut dst[n..];
        }
        Ok(())
    }
}
