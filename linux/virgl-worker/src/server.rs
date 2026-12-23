// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM transport. Receive SCM_RIGHTS with the bytes of their own frame only.
//! A stream read may end anywhere, including in the middle of the header.

use crate::backend::{GuestRam, VirglBackend};
use crate::engine::{DispatchResult, Engine};
use crate::proto::*;
use crate::scanout::Publisher;
use crate::{Config, edid, jail};
use guesthouse_gpu_worker_proto::{MAX_GPU_WORKER_PAYLOAD, WorkerFrameHeader};
use std::io::{self, ErrorKind, Write};
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

pub(crate) fn page_size() -> u64 {
    // SAFETY: sysconf takes an integer selector only.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page > 0 { page as u64 } else { 4096 }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub(crate) struct Packet {
    pub op: u16,
    pub data: Vec<u8>,
    pub fd: Option<OwnedFd>,
}

fn read_exact(stream: &UnixStream, mut dst: &mut [u8], fd: &mut Option<OwnedFd>) -> io::Result<bool> {
    let mut started = false;
    while !dst.is_empty() {
        let mut iov = libc::iovec { iov_base: dst.as_mut_ptr().cast(), iov_len: dst.len() };
        // Space and alignment for one rights cmsg. Account for multiple descriptors
        // fitting in its padding, including when the kernel sets MSG_CTRUNC.
        let mut control = [0usize; 4];
        // SAFETY: the unused fields of a zeroed msghdr denote absent buffers.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control);
        // SAFETY: the data and aligned ancillary buffers are writable for their stated lengths.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let mut bad = msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0;
        // SAFETY: recvmsg supplied the cmsg layout and installed each returned descriptor.
        // Adopt all of them before rejecting a truncated or unexpected control message.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&raw const msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let bytes = (*c).cmsg_len - libc::CMSG_LEN(0) as usize;
                    let fds = libc::CMSG_DATA(c).cast::<RawFd>();
                    for i in 0..bytes / size_of::<RawFd>() {
                        let owned = OwnedFd::from_raw_fd(fds.add(i).read_unaligned());
                        bad |= fd.replace(owned).is_some();
                    }
                } else {
                    bad = true;
                }
                c = libc::CMSG_NXTHDR(&raw const msg, c);
            }
        }
        if bad {
            return Err(invalid("unexpected or truncated ancillary data"));
        }
        if n == 0 {
            return if started { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(false) };
        }
        started = true;
        dst = &mut dst[n as usize..];
    }
    Ok(true)
}

pub(crate) fn receive(stream: &UnixStream) -> io::Result<Option<Packet>> {
    let mut bytes = [0; WorkerFrameHeader::SIZE];
    let mut fd = None;
    if !read_exact(stream, &mut bytes, &mut fd)? {
        return Ok(None);
    }
    let hdr = WorkerFrameHeader::from_bytes(&bytes)?;
    if hdr.flags != 0 {
        return Err(invalid("unknown worker flags"));
    }
    let mut data = vec![0; hdr.payload_len as usize];
    if !read_exact(stream, &mut data, &mut fd)? {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(Packet { op: hdr.opcode, data, fd }))
}

pub(crate) fn send(
    mut stream: &UnixStream,
    op: u16,
    data: &[u8],
    fd: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    if data.len() > MAX_GPU_WORKER_PAYLOAD {
        return Err(invalid("worker reply too large"));
    }
    let header = WorkerFrameHeader::new(op, 0, data.len() as u32).to_bytes();
    let mut iov = [
        libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() },
        libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() },
    ];
    // SAFETY: empty msghdr with all optional fields disabled.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len();
    let mut control = [0usize; 4];
    if let Some(fd) = fd {
        // SAFETY: control is cmsghdr-aligned and large enough for one int.
        unsafe {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as _) as _;
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
            libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd.as_raw_fd());
        }
    }
    let n = loop {
        // SAFETY: sendmsg reads both slices and the optional cmsg only during this call.
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL) };
        if n > 0 {
            break n as usize;
        }
        if n == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        let e = io::Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e);
        }
    };
    // A positive short write already delivered the descriptor.
    if n < header.len() {
        stream.write_all(&header[n..])?;
    }
    stream.write_all(&data[n.saturating_sub(header.len())..])
}

pub(crate) fn bar_request(stream: &UnixStream, op: u16, data: &[u8], fd: Option<BorrowedFd<'_>>) -> Gpu<()> {
    send(stream, op, data, fd)?;
    let Some(Packet { op: VIRGL_OP_BLOB_REPLY, data, fd: None }) = receive(stream)? else {
        return Err(invalid("expected BLOB_REPLY").into());
    };
    let status = i32::from_le_bytes(data.try_into().map_err(|_| invalid("invalid BLOB_REPLY"))?);
    if status != 0 {
        return Err(FAILED);
    }
    Ok(())
}

pub(crate) fn serve(
    stream: UnixStream,
    cfg: &Config,
    backend: Box<dyn VirglBackend>,
    publisher: Option<Publisher>,
) -> io::Result<()> {
    jail::verify_peer(stream.as_fd())?;
    let Some(Packet { op: VIRGL_OP_HELLO, data, fd: Some(fd) }) = receive(&stream)? else {
        return Err(invalid("expected HELLO and one guest RAM descriptor"));
    };
    let mut hello = VirglHello::decode(&data)?;
    if hello.hostmem_size != cfg.hostmem {
        return Err(invalid("mismatched hostmem aperture size"));
    }
    // An unspecified display uses the same initial mode as VirtioGpuConfig.
    if (hello.width, hello.height) == (0, 0) {
        hello.width = VIRTIO_GPU_DEFAULT_WIDTH;
        hello.height = VIRTIO_GPU_DEFAULT_HEIGHT;
    }
    hello.width = cfg.width.unwrap_or(hello.width);
    hello.height = cfg.height.unwrap_or(hello.height);
    if !edid::valid_dimension(hello.width)
        || !edid::valid_dimension(hello.height)
        || hello.hostmem_size == 0
        || !hello.hostmem_size.is_multiple_of(page_size())
    {
        return Err(invalid("invalid display or hostmem size"));
    }
    let ram = GuestRam::new(fd, std::mem::take(&mut hello.ram_spans))?;
    let mut engine = Engine::new(&hello, ram, backend, publisher);
    let ready = engine.ready();
    send(&stream, VIRGL_OP_READY, &ready.encode(), None)?;
    loop {
        engine.wait(&stream)?;
        let Some(packet) = receive(&stream)? else { return Ok(()) };
        if packet.fd.is_some() {
            return Err(invalid("unexpected worker descriptor"));
        }
        match packet.op {
            VIRGL_OP_SET_FEATURES => {
                let features = u64::from_le_bytes(
                    packet.data.try_into().map_err(|_| invalid("invalid SET_FEATURES payload"))?,
                );
                engine.set_features(features & ready.features);
                send(&stream, VIRGL_OP_SET_FEATURES_DONE, &[], None)?;
            }
            VIRGL_OP_CMD => {
                let (prefix, request) =
                    packet.data.split_first_chunk::<6>().ok_or_else(|| invalid("short CMD"))?;
                let queue = u16::from_le_bytes([prefix[0], prefix[1]]);
                let cap = u32::from_le_bytes(prefix[2..6].try_into().unwrap()) as usize;
                match engine.dispatch(&stream, queue, cap, request)? {
                    DispatchResult::Reply(data) => send(&stream, VIRGL_OP_CMD_REPLY, &data, None)?,
                    DispatchResult::DeviceFault => send(&stream, VIRGL_OP_DEVICE_FAULT, &[], None)?,
                }
            }
            VIRGL_OP_RESET if packet.data.is_empty() => {
                engine.reset();
                send(&stream, VIRGL_OP_RESET_DONE, &[], None)?;
            }
            VIRGL_OP_SHUTDOWN if packet.data.is_empty() => return Ok(()),
            _ => return Err(invalid("unexpected worker opcode or payload")),
        }
    }
}
