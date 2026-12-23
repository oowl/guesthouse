//! A bridged network's device, from QEMU's setuid helper, the way QEMU itself asks it: the helper
//! gets one end of a socket pair, and sends the open device back through it.

use super::Tap;
use super::handover::{keep_only, place, socket_pair};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};

/// The helper's own words for what QEMU asks of it.
const OFFLOADS: &str = "--use-vnet";
/// One byte goes with the descriptor, as a message can't be empty.
const MESSAGE_BYTES: usize = 1;

fn receive_descriptor(socket: &OwnedFd) -> io::Result<OwnedFd> {
    // Size the control buffer for several descriptors so small extra-FD bursts are captured and
    // closed cleanly, while larger bursts still trigger `MSG_CTRUNC` and close every installed FD.
    const CONTROL_FD_SLOTS: usize = 4;
    // SAFETY: this only asks for a size.
    let space = unsafe { libc::CMSG_SPACE((CONTROL_FD_SLOTS * size_of::<RawFd>()) as u32) } as usize;
    let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];
    let control_bytes = control.len() * size_of::<usize>();
    let mut byte = [0u8; MESSAGE_BYTES];
    let mut part = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: byte.len() };
    // SAFETY: a zeroed msghdr is an empty one, and every pointer set below lives across the call.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut part;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();

    let read = loop {
        message.msg_controllen = control_bytes;
        message.msg_flags = 0;
        // SAFETY: the message and what it points to are ours and valid for the call.
        let rc = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut message, libc::MSG_CMSG_CLOEXEC) };
        if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }

    // Collect every `SCM_RIGHTS` descriptor BEFORE rejecting `MSG_CTRUNC`, EOF, or unexpected
    // descriptor counts so all kernel-installed FDs are wrapped in `OwnedFd` and closed on drop.
    let mut fds: Vec<OwnedFd> = Vec::new();
    let ctrl_start = message.msg_control as usize;
    let ctrl_end = ctrl_start.saturating_add(message.msg_controllen.min(control_bytes));
    // SAFETY: the kernel has filled the control buffer and set `msg_controllen`. Each header and
    // its payload length are bounded within `[ctrl_start, ctrl_end)` before reading descriptors.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            let hdr_start = header as usize;
            if hdr_start < ctrl_start || hdr_start >= ctrl_end {
                break;
            }
            let clamped_len = (*header).cmsg_len.min(ctrl_end - hdr_start);
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(header);
                let data_off = (data_ptr as usize).saturating_sub(hdr_start);
                let data_len = clamped_len.saturating_sub(data_off);
                let fd_count = data_len / size_of::<RawFd>();
                for i in 0..fd_count {
                    let fd = data_ptr.cast::<RawFd>().add(i).read_unaligned();
                    if fd >= 0 {
                        fds.push(OwnedFd::from_raw_fd(fd));
                    }
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }

    if (message.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the bridge helper control message was truncated (MSG_CTRUNC)",
        ));
    }
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the bridge helper closed the socket without sending a device",
        ));
    }
    if fds.len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the bridge helper sent {} descriptors, expected 1", fds.len()),
        ));
    }
    Ok(fds.pop().expect("fds.len() == 1"))
}

/// Runs the helper and leaves its device open at the tap's number.
pub fn open(tap: &Tap) -> io::Result<()> {
    let (ours, theirs) = socket_pair()?;
    let mut command = Command::new(&tap.helper);
    command.env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).args([
        OFFLOADS.to_owned(),
        format!("--fd={}", theirs.as_raw_fd()),
        format!("--br={}", tap.bridge),
    ]);
    keep_only(&mut command, theirs.as_raw_fd());
    let mut helper = command
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", tap.helper.display())))?;
    drop(theirs);
    let device = receive_descriptor(&ours);
    let done = helper.wait()?;
    if !done.success() {
        return Err(io::Error::other(format!("{} could not join {}", tap.helper.display(), tap.bridge)));
    }
    place(device?, tap.fd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn make_nonblocking_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe2`.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
        // SAFETY: both descriptors were returned by `pipe2`.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn send_fds(socket: &OwnedFd, fds: &[RawFd]) {
        let payload = [0x42u8; MESSAGE_BYTES];
        let mut part = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
        // SAFETY: pure size computations.
        let data_bytes = std::mem::size_of_val(fds) as u32;
        let space = unsafe { libc::CMSG_SPACE(data_bytes) } as usize;
        let cmsg_len = unsafe { libc::CMSG_LEN(data_bytes) } as usize;
        let mut control = vec![0usize; space.div_ceil(size_of::<usize>())];

        // SAFETY: zeroed `msghdr` populated with valid pointers for `sendmsg`.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        if !fds.is_empty() {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = space;
            // SAFETY: `control` is large enough and aligned for one `SCM_RIGHTS` header + `fds`.
            unsafe {
                let header = libc::CMSG_FIRSTHDR(&raw const message);
                assert!(!header.is_null());
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = cmsg_len;
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                for (i, &fd) in fds.iter().enumerate() {
                    data.add(i).write_unaligned(fd);
                }
            }
        }
        // SAFETY: `message` and its buffers remain live across `sendmsg`.
        let sent = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const message, 0) };
        assert_eq!(sent, MESSAGE_BYTES as isize, "sendmsg failed: {}", io::Error::last_os_error());
    }

    fn assert_pipe_at_eof(read_end: &OwnedFd, context: &str) {
        // Bound the wait so a sibling test's concurrent `fork()`/`execve()` momentarily inheriting
        // our `O_CLOEXEC` write end cannot flake this check, while any real leaked FD in this
        // process still fails deterministically.
        let mut pfd = libc::pollfd { fd: read_end.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` is a valid 1-element `pollfd` array.
        let _ = unsafe { libc::poll(&raw mut pfd, 1, 500) };
        let mut buf = [0u8; 1];
        // SAFETY: `read_end` is a valid non-blocking pipe read descriptor.
        let n = unsafe { libc::read(read_end.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(
            n,
            0,
            "{context}: expected EOF (0 bytes, proving zero FD leak), got {n} (err={:?})",
            io::Error::last_os_error()
        );
    }

    #[test]
    fn receive_descriptor_accepts_single_fd_with_cloexec() {
        let (ours, theirs) = socket_pair().expect("socket_pair");
        let (r, w) = make_nonblocking_pipe();
        send_fds(&theirs, &[w.as_raw_fd()]);
        drop(w);
        drop(theirs);

        let received = receive_descriptor(&ours).expect("single FD transfer must succeed");
        // SAFETY: `F_GETFD` queries descriptor flags on our owned fd.
        let flags = unsafe { libc::fcntl(received.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "received descriptor must have FD_CLOEXEC");

        let byte = 0x5Au8;
        // SAFETY: writing 1 byte to the received pipe write end.
        assert_eq!(unsafe { libc::write(received.as_raw_fd(), (&raw const byte).cast(), 1) }, 1);
        let mut got = [0u8; 1];
        // SAFETY: reading 1 byte from the paired pipe read end.
        assert_eq!(unsafe { libc::read(r.as_raw_fd(), got.as_mut_ptr().cast(), 1) }, 1);
        assert_eq!(got[0], 0x5A);

        drop(received);
        assert_pipe_at_eof(&r, "single FD dropped");
    }

    #[test]
    fn receive_descriptor_returns_unexpected_eof_on_closed_peer() {
        let (ours, theirs) = socket_pair().expect("socket_pair");
        drop(theirs);
        let err = receive_descriptor(&ours).expect_err("EOF must fail");
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof, "expected UnexpectedEof, got {err:?}");
    }

    #[test]
    fn receive_descriptor_rejects_multiple_fds_without_leaking_any() {
        let (ours, theirs) = socket_pair().expect("socket_pair");
        let (r0, w0) = make_nonblocking_pipe();
        let (r1, w1) = make_nonblocking_pipe();
        send_fds(&theirs, &[w0.as_raw_fd(), w1.as_raw_fd()]);
        drop(w0);
        drop(w1);
        drop(theirs);

        let err = receive_descriptor(&ours).expect_err("2 FDs must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData, "expected InvalidData, got {err:?}");
        assert_pipe_at_eof(&r0, "multi-FD descriptor 0");
        assert_pipe_at_eof(&r1, "multi-FD descriptor 1");
    }

    #[test]
    fn receive_descriptor_rejects_msg_ctrunc_and_closes_all_installed_fds() {
        let (ours, theirs) = socket_pair().expect("socket_pair");
        // Send 10 descriptors — strictly exceeding `CONTROL_FD_SLOTS` (4) so the kernel sets
        // `MSG_CTRUNC` while still installing the leading descriptors into our FD table.
        let mut read_ends = Vec::new();
        let mut write_ends = Vec::new();
        for _ in 0..10 {
            let (r, w) = make_nonblocking_pipe();
            read_ends.push(r);
            write_ends.push(w);
        }
        let raw_writes: Vec<RawFd> = write_ends.iter().map(AsRawFd::as_raw_fd).collect();
        send_fds(&theirs, &raw_writes);
        drop(write_ends);
        drop(theirs);

        let err = receive_descriptor(&ours).expect_err("MSG_CTRUNC burst must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData, "expected InvalidData, got {err:?}");
        assert!(err.to_string().contains("MSG_CTRUNC"), "unexpected MSG_CTRUNC error: {err}");
        for (idx, r) in read_ends.iter().enumerate() {
            assert_pipe_at_eof(r, &format!("MSG_CTRUNC descriptor {idx}"));
        }
    }
}
