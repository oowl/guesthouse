// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `recvmsg` + `SCM_RIGHTS` file-descriptor capture for `<run_dir>/vmm.sock` control clients.
//!
//! Captures at most one `SCM_RIGHTS` descriptor per message, marks it `FD_CLOEXEC` immediately,
//! bounds-checks every `cmsghdr` against `msg_controllen` (preventing out-of-bounds reads on
//! Darwin `MSG_CTRUNC`), and closes all received descriptors on `MSG_CTRUNC`, excess FDs, or EOF
//! so no descriptor can leak.

use std::io::{self, ErrorKind};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;

/// Maximum `SCM_RIGHTS` file descriptors the `recvmsg` control buffer can hold without
/// truncation (`CMSG_SPACE(MAX_SCM_FDS * sizeof(c_int))`).
///
/// Sized to 256 descriptors so adversarial multi-FD bursts are completely received and
/// explicitly closed by userspace rather than truncated by XNU's `unp_externalize`, while
/// still catching `MSG_CTRUNC` for extreme control payloads.
pub(super) const MAX_SCM_FDS: usize = 256;

/// 8-byte aligned backing array length covering `CMSG_SPACE(MAX_SCM_FDS * sizeof(c_int))`
/// plus header/alignment headroom (`(256 * 4 + 64) / 8 = 136` u64 words = 1088 bytes).
const RECV_CTRL_U64_WORDS: usize =
    (MAX_SCM_FDS * mem::size_of::<libc::c_int>() + 64).div_ceil(mem::size_of::<u64>());

/// Result of one non-blocking `recvmsg` read on a client Unix stream socket.
pub(super) enum RecvOutcome {
    Eof,
    WouldBlock,
    Data {
        len: usize,
        fd: Option<OwnedFd>,
    },
    /// Ancillary control data was truncated (`MSG_CTRUNC`) or carried > 1 FD; all received FDs
    /// have already been closed.
    ControlError(&'static str),
    IoError,
}

/// Perform one non-blocking `recvmsg` read into `buf`, capturing at most one `SCM_RIGHTS` FD.
pub(super) fn recv_with_fd(fd: RawFd, buf: &mut [u8]) -> RecvOutcome {
    // SAFETY: `CMSG_SPACE` is a pure size calculation on a constant.
    let space = unsafe { libc::CMSG_SPACE((MAX_SCM_FDS * mem::size_of::<libc::c_int>()) as u32) } as usize;
    recv_with_fd_cap(fd, buf, space)
}

fn recv_with_fd_cap(fd: RawFd, buf: &mut [u8], ctrl_cap: usize) -> RecvOutcome {
    let mut control = [0u64; RECV_CTRL_U64_WORDS];
    debug_assert!(ctrl_cap <= mem::size_of_val(&control));
    let space = ctrl_cap.min(mem::size_of_val(&control));

    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: zero-initialized `msghdr` is valid; populated fields stay live across `recvmsg`.
    let mut header: libc::msghdr = unsafe { mem::zeroed() };
    header.msg_iov = &raw mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = space as _;

    let n = loop {
        // SAFETY: `header`, `iov`, `buf`, and `control` are valid writable buffers for `recvmsg`.
        let rc = unsafe { libc::recvmsg(fd, &raw mut header, 0) };
        if rc >= 0 {
            break rc as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == ErrorKind::WouldBlock {
            return RecvOutcome::WouldBlock;
        }
        return RecvOutcome::IoError;
    };

    // Harvest every received `SCM_RIGHTS` FD into `OwnedFd` BEFORE error/truncation checks so
    // no descriptor can leak on any return path. Clamp each header's end against `msg_controllen`
    // because Darwin may preserve the untruncated `cmsg_len` when setting `MSG_CTRUNC`.
    let mut fds = extract_scm_rights(&header);

    if (header.msg_flags & libc::MSG_CTRUNC) != 0 {
        drop(fds);
        return RecvOutcome::ControlError("control message truncated (MSG_CTRUNC)");
    }
    if fds.len() > 1 {
        drop(fds);
        return RecvOutcome::ControlError("multiple SCM_RIGHTS file descriptors are not allowed");
    }
    if n == 0 {
        drop(fds);
        return RecvOutcome::Eof;
    }

    RecvOutcome::Data { len: n, fd: fds.pop() }
}

fn extract_scm_rights(header: &libc::msghdr) -> Vec<OwnedFd> {
    let mut fds: Vec<OwnedFd> = Vec::new();
    let ctrl_base = header.msg_control as usize;
    #[allow(clippy::unnecessary_cast)]
    // `msg_controllen` is `usize` on Linux glibc, `socklen_t` on macOS/musl.
    let ctrl_end = ctrl_base.saturating_add(header.msg_controllen as usize);
    // SAFETY: caller ensures `header.msg_control` is valid for `header.msg_controllen` bytes.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(header) };
    while !cmsg.is_null() {
        let cmsg_addr = cmsg as usize;
        if cmsg_addr < ctrl_base || cmsg_addr.saturating_add(mem::size_of::<libc::cmsghdr>()) > ctrl_end {
            break;
        }
        // SAFETY: `cmsg` lies completely within `[ctrl_base, ctrl_end)`.
        let (level, ty, cmsg_len) =
            unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len as usize) };
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
            // SAFETY: `cmsg` is a valid `SCM_RIGHTS` header within `control`.
            let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
            let data_start = data_ptr as usize;
            let valid_end = cmsg_addr.saturating_add(cmsg_len).min(ctrl_end);
            let data_bytes = valid_end.saturating_sub(data_start);
            let count = data_bytes / mem::size_of::<libc::c_int>();
            for i in 0..count {
                // SAFETY: `data_start + (i + 1) * sizeof(c_int) <= valid_end <= ctrl_end`.
                let raw = unsafe {
                    ptr::read_unaligned(data_ptr.add(i * mem::size_of::<libc::c_int>()).cast::<libc::c_int>())
                };
                if raw >= 0 {
                    // SAFETY: newly received open descriptor owned exclusively by this process.
                    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
                    // SAFETY: mark newly received descriptor close-on-exec immediately.
                    unsafe {
                        libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                    fds.push(owned);
                }
            }
        }
        // SAFETY: advances within `control` bounded by `header.msg_controllen`.
        cmsg = unsafe { libc::CMSG_NXTHDR(header, cmsg) };
    }
    fds
}

/// Test helper sending `payload` alongside `fds` via `sendmsg` + `SCM_RIGHTS`.
#[cfg(test)]
pub(super) fn send_with_fds(fd: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zeroed `msghdr` populated below.
    let mut header: libc::msghdr = unsafe { mem::zeroed() };
    header.msg_iov = &raw mut iov;
    header.msg_iovlen = 1;

    let mut control = Vec::<u64>::new();
    if !fds.is_empty() {
        let data_bytes = mem::size_of_val(fds) as u32;
        // SAFETY: pure size calculations.
        let space = unsafe { libc::CMSG_SPACE(data_bytes) } as usize;
        control.resize(space.div_ceil(mem::size_of::<u64>()), 0);
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = space as _;
        // SAFETY: `control` has at least `space` bytes aligned to 8 bytes.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(data_bytes) as _;
            let dst = libc::CMSG_DATA(cmsg);
            for (i, &raw) in fds.iter().enumerate() {
                ptr::write_unaligned(dst.add(i * mem::size_of::<libc::c_int>()).cast::<libc::c_int>(), raw);
            }
        }
    }

    loop {
        // SAFETY: valid `msghdr`, `iov`, and optional `control` buffer.
        let sent = unsafe { libc::sendmsg(fd, &raw const header, 0) };
        if sent == payload.len() as isize {
            return Ok(());
        }
        if sent >= 0 {
            return Err(io::Error::other("short sendmsg"));
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    #[test]
    fn extract_scm_rights_clamps_truncated_cmsg_len_to_msg_controllen() {
        // Simulate MSG_CTRUNC where `cmsg_len` reports 2 FDs while `msg_controllen` only holds
        // 1 FD (`CMSG_LEN(sizeof(c_int))`) and trailing buffer memory is zero.
        let (a_send, mut a_peer) = UnixStream::pair().unwrap();
        a_peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let raw_a = a_send.into_raw_fd();

        // SAFETY: pure size calculations.
        let one_len = unsafe { libc::CMSG_LEN(mem::size_of::<libc::c_int>() as u32) } as usize;
        let two_len = unsafe { libc::CMSG_LEN((2 * mem::size_of::<libc::c_int>()) as u32) };
        let mut control = [0u64; 8];
        // SAFETY: zeroed msghdr populated with our aligned synthetic control buffer.
        let mut header: libc::msghdr = unsafe { mem::zeroed() };
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = one_len as _;
        header.msg_flags = libc::MSG_CTRUNC;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = two_len as _;
            ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), raw_a);
        }

        let extracted = extract_scm_rights(&header);
        assert_eq!(extracted.len(), 1, "must clamp to msg_controllen and never read trailing zero as fd 0");
        assert_eq!(extracted[0].as_raw_fd(), raw_a);
        drop(extracted);

        // `raw_a` was closed on drop and stdin (fd 0) remains intact.
        let mut probe = [0u8; 4];
        assert_eq!(a_peer.read(&mut probe).unwrap(), 0);
        // SAFETY: querying fd flags on stdin only.
        assert!(unsafe { libc::fcntl(0, libc::F_GETFD) } >= 0);
    }

    #[test]
    fn recv_control_buffer_fits_256_scm_rights_descriptors_without_clamping() {
        assert_eq!(MAX_SCM_FDS, 256);
        // SAFETY: pure size calculation on constant.
        let space =
            unsafe { libc::CMSG_SPACE((MAX_SCM_FDS * mem::size_of::<libc::c_int>()) as u32) } as usize;
        assert!(
            space <= RECV_CTRL_U64_WORDS * mem::size_of::<u64>(),
            "backing buffer ({} bytes) smaller than CMSG_SPACE({MAX_SCM_FDS} * 4) ({space} bytes)",
            RECV_CTRL_U64_WORDS * mem::size_of::<u64>(),
        );
    }
}
