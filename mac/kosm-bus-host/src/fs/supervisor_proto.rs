// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Fixed-size binary wire protocol and `SCM_RIGHTS` transport for `fsd-sup.sock`.
//!
//! All control messages between `FsWorker` (`guesthouse-vmm`) and `FsdSupervisor` are
//! fixed 24-byte `#[repr(C)]` frames with zero variable-length allocations and zero host
//! path strings ever transmitted across the socket.

pub(crate) use crate::os_fd::set_sock_nosigpipe;
use crate::shm::{c_path, set_cloexec};
use std::ffi::c_int;
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const SUP_MAGIC: u32 = u32::from_le_bytes(*b"FSUP");
pub(super) const SUP_VERSION: u16 = 1;

// Request opcodes (VMM -> FsdSupervisor)
pub(super) const SUP_REQ_HELLO: u16 = 1;
pub(super) const SUP_REQ_RESPAWN: u16 = 2;
pub(super) const SUP_REQ_NOTIFY_ACK: u16 = 3;

// Respawn reasons passed in SupReqMsg::arg0 for SUP_REQ_RESPAWN
pub(super) const RESPAWN_REASON_CRASH: u64 = 1;
pub(super) const RESPAWN_REASON_RESET: u64 = 2;

// Reply kinds (FsdSupervisor -> VMM)
pub(super) const SUP_REP_SPAWNED: u8 = 1;
pub(super) const SUP_REP_THROTTLED: u8 = 2;
pub(super) const SUP_REP_INVAL_READY: u8 = 3;
pub(super) const SUP_REP_DRY: u8 = 4;
pub(super) const SUP_REP_ERROR: u8 = 5;

pub(super) const SUP_MSG_BYTES: usize = 24;
pub(super) const MAX_SCM_FDS: usize = 2;

/// VMM-side client `SCM_RIGHTS` receive buffer capacity: accommodates up to 256 descriptors
/// (`CMSG_SPACE(256 * sizeof(int))` ~= 1040 B, matching XNU's per-message descriptor burst limit)
/// so adversarial descriptor bursts are received untruncated and closed cleanly without leaking.
pub(super) const CLIENT_SCM_RIGHTS_MAX_FDS: usize = 256;
const CLIENT_CMSG_BUF_BYTES: usize = 1056;

/// Fixed 24-byte request frame sent from `SupervisorClient` (`guesthouse-vmm`) to `FsdSupervisor`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SupReqMsg {
    pub(super) magic: u32,
    pub(super) version: u16,
    pub(super) op: u16,
    pub(super) arg0: u64,
    pub(super) arg1: u64,
}

/// Fixed 24-byte reply / notification frame sent from `FsdSupervisor` to `SupervisorClient`.
///
/// Never carries host path strings: `SUP_REP_INVAL_READY` conveys only `(flags, slot, len,
/// spawn_epoch, host_epoch)` pointing at `FsdSupervisor`'s private `CtrlShmRegion.inval_paths[]`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SupRepMsg {
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) slot: u16,
    pub(super) len_or_pid: u32,
    pub(super) epoch: u64,
    pub(super) aux: u64,
}

const _: () = {
    assert!(size_of::<SupReqMsg>() == SUP_MSG_BYTES);
    assert!(align_of::<SupReqMsg>() == 8);
    assert!(offset_of!(SupReqMsg, magic) == 0);
    assert!(offset_of!(SupReqMsg, version) == 4);
    assert!(offset_of!(SupReqMsg, op) == 6);
    assert!(offset_of!(SupReqMsg, arg0) == 8);
    assert!(offset_of!(SupReqMsg, arg1) == 16);

    assert!(size_of::<SupRepMsg>() == SUP_MSG_BYTES);
    assert!(align_of::<SupRepMsg>() == 8);
    assert!(offset_of!(SupRepMsg, kind) == 0);
    assert!(offset_of!(SupRepMsg, flags) == 1);
    assert!(offset_of!(SupRepMsg, slot) == 2);
    assert!(offset_of!(SupRepMsg, len_or_pid) == 4);
    assert!(offset_of!(SupRepMsg, epoch) == 8);
    assert!(offset_of!(SupRepMsg, aux) == 16);
};

impl SupReqMsg {
    pub(super) fn hello(shm_size: u64) -> Self {
        Self { magic: SUP_MAGIC, version: SUP_VERSION, op: SUP_REQ_HELLO, arg0: shm_size, arg1: 0 }
    }

    pub(super) fn respawn(reason: u64) -> Self {
        Self { magic: SUP_MAGIC, version: SUP_VERSION, op: SUP_REQ_RESPAWN, arg0: reason, arg1: 0 }
    }

    pub(super) fn notify_ack(credit: u32, dropped: u32, spawn_epoch: u64) -> Self {
        let packed = u64::from(credit) | (u64::from(dropped) << 32);
        Self {
            magic: SUP_MAGIC,
            version: SUP_VERSION,
            op: SUP_REQ_NOTIFY_ACK,
            arg0: packed,
            arg1: spawn_epoch,
        }
    }

    pub(super) fn decode_notify_ack(&self) -> (u32, u32, u64) {
        let credit = (self.arg0 & 0xffff_ffff) as u32;
        let dropped = (self.arg0 >> 32) as u32;
        (credit, dropped, self.arg1)
    }

    pub(super) fn has_valid_header(&self) -> bool {
        self.magic == SUP_MAGIC && self.version == SUP_VERSION
    }

    pub(super) fn to_bytes(self) -> [u8; SUP_MSG_BYTES] {
        let mut out = [0u8; SUP_MSG_BYTES];
        // SAFETY: `SupReqMsg` is `#[repr(C)]` POD of 24 bytes with zero padding holes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&self as *const Self).cast::<u8>(),
                out.as_mut_ptr(),
                SUP_MSG_BYTES,
            );
        }
        out
    }

    pub(super) fn from_bytes(raw: &[u8; SUP_MSG_BYTES]) -> Self {
        let mut out = Self::default();
        // SAFETY: copying 24 bytes into `#[repr(C)]` POD `SupReqMsg`.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), (&mut out as *mut Self).cast::<u8>(), SUP_MSG_BYTES);
        }
        out
    }
}

impl SupRepMsg {
    pub(super) fn spawned(epoch: u64, pid: libc::pid_t) -> Self {
        Self { kind: SUP_REP_SPAWNED, flags: 0, slot: 0, len_or_pid: pid as u32, epoch, aux: 0 }
    }

    pub(super) fn throttled(epoch: u64, retry_after_ms: u64) -> Self {
        Self { kind: SUP_REP_THROTTLED, flags: 0, slot: 0, len_or_pid: 0, epoch, aux: retry_after_ms }
    }

    pub(super) fn inval_ready(
        flags: u8,
        path_slot: u16,
        path_len: u32,
        spawn_epoch: u64,
        host_epoch: u64,
    ) -> Self {
        Self {
            kind: SUP_REP_INVAL_READY,
            flags,
            slot: path_slot,
            len_or_pid: path_len,
            epoch: spawn_epoch,
            aux: host_epoch,
        }
    }

    pub(super) fn dry() -> Self {
        Self { kind: SUP_REP_DRY, flags: 0, slot: 0, len_or_pid: 0, epoch: 0, aux: 0 }
    }

    pub(super) fn error(raw_errno: i32) -> Self {
        Self { kind: SUP_REP_ERROR, flags: 0, slot: 0, len_or_pid: raw_errno as u32, epoch: 0, aux: 0 }
    }

    pub(super) fn to_bytes(self) -> [u8; SUP_MSG_BYTES] {
        let mut out = [0u8; SUP_MSG_BYTES];
        // SAFETY: `SupRepMsg` is `#[repr(C)]` POD of 24 bytes with zero padding holes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&self as *const Self).cast::<u8>(),
                out.as_mut_ptr(),
                SUP_MSG_BYTES,
            );
        }
        out
    }

    pub(super) fn from_bytes(raw: &[u8; SUP_MSG_BYTES]) -> Self {
        let mut out = Self::default();
        // SAFETY: copying 24 bytes into `#[repr(C)]` POD `SupRepMsg`.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), (&mut out as *mut Self).cast::<u8>(), SUP_MSG_BYTES);
        }
        out
    }
}

/// Validates `path` via `lstat`, rejecting symlinks, non-socket existing files, and files owned
/// by another UID. When `allow_missing` is `true`, `ENOENT` is accepted (for bind).
pub(super) fn reject_symlink_socket_path(path: &Path, allow_missing: bool) -> io::Result<()> {
    let c_p = c_path(path)?;
    // SAFETY: zeroed `stat` populated by `lstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c_p.as_ptr(), &mut st) } < 0 {
        let err = io::Error::last_os_error();
        if allow_missing && err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    let file_type = st.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFLNK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("fsd supervisor socket {} must not be a symlink", path.display()),
        ));
    }
    if file_type != libc::S_IFSOCK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("fsd supervisor socket {} exists and is not a Unix socket", path.display()),
        ));
    }
    // SAFETY: `geteuid` is always safe to call.
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "fsd supervisor socket {} owned by uid {}, expected {}",
                path.display(),
                st.st_uid,
                my_uid
            ),
        ));
    }
    Ok(())
}

pub(super) use crate::os_fd::validate_pshm_fd;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendMsgOutcome {
    Sent,
    WouldBlock,
    Closed,
}

/// Sends a fixed-size control message with `0..=MAX_SCM_FDS` ancillary `SCM_RIGHTS` FDs.
pub(super) fn send_msg_with_fds(
    sock_fd: RawFd,
    payload: &[u8; SUP_MSG_BYTES],
    fds: &[RawFd],
) -> io::Result<SendMsgOutcome> {
    if fds.len() > MAX_SCM_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many SCM_RIGHTS FDs"));
    }

    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };

    #[repr(C, align(8))]
    struct CmsgBuf([u8; 64]);
    let mut ctrl = CmsgBuf([0u8; 64]);

    // SAFETY: zero-initializing `msghdr` before filling valid pointers/lengths.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    if !fds.is_empty() {
        let fd_bytes = std::mem::size_of_val(fds) as libc::c_uint;
        // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure arithmetic helpers.
        let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
        // SAFETY: pure length computation.
        let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;
        assert!(cmsg_space <= size_of::<CmsgBuf>());

        msg.msg_control = ctrl.0.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;

        // SAFETY: `msg_control` is 8-byte aligned with at least `cmsg_space` bytes.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        // SAFETY: writing `SOL_SOCKET` / `SCM_RIGHTS` header and `fd_bytes` of raw FDs.
        unsafe {
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = cmsg_len as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fd_bytes as usize,
            );
        }
    }

    loop {
        // SAFETY: `msg` references live stack `payload` and `ctrl` buffers.
        let n = unsafe { libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS) };
        if n == payload.len() as isize {
            return Ok(SendMsgOutcome::Sent);
        }
        if n == 0 {
            return Ok(SendMsgOutcome::Closed);
        }
        if n > 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short sendmsg on fsd-sup.sock ({n} / {})", payload.len()),
            ));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(SendMsgOutcome::WouldBlock),
            Some(libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN | libc::EBADF) => {
                return Ok(SendMsgOutcome::Closed);
            }
            _ => return Err(err),
        }
    }
}

#[derive(Debug)]
pub(super) enum RecvMsgOutcome {
    Data {
        bytes: usize,
        fds: Vec<OwnedFd>,
    },
    WouldBlock,
    Eof,
    /// Control data was truncated (`MSG_CTRUNC`). On XNU, extra descriptors beyond
    /// the visible control buffer may have been installed in this process's FD table,
    /// so long-lived helper servers must terminate immediately.
    FatalCtrunc,
}

#[cfg(test)]
pub(crate) use crate::os_fd::open_fd_count;

/// Receives up to `dst.len()` bytes (caller passes `SUP_MSG_BYTES - rx_used` so `SCM_RIGHTS`
/// boundaries never merge across two 24-byte frames) plus any `SCM_RIGHTS` FDs for the helper
/// server. Sets `FD_CLOEXEC` immediately on every received FD and drops all received FDs on
/// error or `MSG_CTRUNC`.
pub(super) fn recv_msg_with_fds(
    sock_fd: RawFd,
    dst: &mut [u8],
    max_fds: usize,
) -> io::Result<RecvMsgOutcome> {
    #[cfg(target_os = "macos")]
    const CONTROL_BYTES: usize = 128;
    // Match the Linux net helper. Even a four-descriptor HELLO needs only
    // 32 bytes, and the kernel should flag larger bursts with MSG_CTRUNC.
    #[cfg(target_os = "linux")]
    const CONTROL_BYTES: usize = 64;
    recv_msg_with_fds_buf::<CONTROL_BYTES>(sock_fd, dst, max_fds)
}

/// VMM-side client receive helper sized for up to [`CLIENT_SCM_RIGHTS_MAX_FDS`] (256)
/// `SCM_RIGHTS` descriptors so adversarial bursts from a compromised supervisor are received
/// untruncated and closed cleanly before disconnecting. Still returns
/// [`RecvMsgOutcome::FatalCtrunc`] if `MSG_CTRUNC` ever occurs.
pub(super) fn recv_msg_with_fds_client(
    sock_fd: RawFd,
    dst: &mut [u8],
    max_fds: usize,
) -> io::Result<RecvMsgOutcome> {
    // SAFETY: pure arithmetic checking 256 FDs fit in the client control buffer.
    debug_assert!(
        (unsafe { libc::CMSG_SPACE((CLIENT_SCM_RIGHTS_MAX_FDS * size_of::<c_int>()) as libc::c_uint) }
            as usize)
            <= CLIENT_CMSG_BUF_BYTES
    );
    recv_msg_with_fds_buf::<CLIENT_CMSG_BUF_BYTES>(sock_fd, dst, max_fds)
}

fn recv_msg_with_fds_buf<const CTRL_BYTES: usize>(
    sock_fd: RawFd,
    dst: &mut [u8],
    max_fds: usize,
) -> io::Result<RecvMsgOutcome> {
    let mut iov = libc::iovec { iov_base: dst.as_mut_ptr().cast(), iov_len: dst.len() };

    #[repr(C, align(8))]
    struct CmsgBuf<const N: usize>([u8; N]);
    let mut ctrl = CmsgBuf([0u8; CTRL_BYTES]);

    // SAFETY: zero-initializing `msghdr` before populating stack buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = ctrl.0.len() as _;

    let n = loop {
        // SAFETY: `msg` references live `dst` and `ctrl` buffers.
        let r = unsafe { libc::recvmsg(sock_fd, &mut msg, crate::shm::RECV_FD_FLAGS) };
        if r >= 0 {
            break r as usize;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(RecvMsgOutcome::WouldBlock),
            Some(libc::ECONNRESET | libc::EPIPE | libc::ENOTCONN) => return Ok(RecvMsgOutcome::Eof),
            _ => return Err(err),
        }
    };

    let ctrl_start = ctrl.0.as_ptr() as usize;
    let ctrl_end = ctrl_start.saturating_add(crate::os_fd::control_len(msg.msg_controllen).min(ctrl.0.len()));
    let mut fds = Vec::new();
    // SAFETY: iterating valid control messages filled by kernel inside `ctrl.0`.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    // SAFETY: pure length computation.
    let hdr_len = unsafe { libc::CMSG_LEN(0) } as usize;
    while !cmsg.is_null() {
        let cmsg_addr = cmsg as usize;
        if cmsg_addr < ctrl_start || cmsg_addr.saturating_add(hdr_len) > ctrl_end {
            break;
        }
        // SAFETY: `cmsg` is a valid aligned pointer returned by `CMSG_FIRSTHDR`/`CMSG_NXTHDR`.
        let (level, ty, len) =
            unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, crate::os_fd::control_len((*cmsg).cmsg_len)) };
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS && len >= hdr_len {
            // SAFETY: `CMSG_DATA(cmsg)` points to packed `c_int` descriptors inside `ctrl.0`.
            let data = unsafe { libc::CMSG_DATA(cmsg) };
            // Clamp to `ctrl_end` so a truncated cmsg with original `cmsg_len` never reads OOB.
            let cmsg_end = cmsg_addr.saturating_add(len).min(ctrl_end);
            let avail_bytes = cmsg_end.saturating_sub(data as usize);
            let count = avail_bytes / size_of::<c_int>();
            for i in 0..count {
                let mut raw_fd: c_int = -1;
                // SAFETY: reading one unaligned `c_int` FD within `[data .. ctrl_end)`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.add(i * size_of::<c_int>()),
                        (&mut raw_fd as *mut c_int).cast::<u8>(),
                        size_of::<c_int>(),
                    );
                }
                if raw_fd >= 0 {
                    // Immediately take ownership so no path can leak the received descriptor.
                    // SAFETY: `raw_fd` was just delivered to this process via `SCM_RIGHTS`.
                    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                    let _ = set_cloexec(raw_fd);
                    fds.push(owned);
                }
            }
        }
        if cmsg_addr.saturating_add(len) > ctrl_end || (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            break;
        }
        // SAFETY: advancing to next cmsg inside `msg`.
        cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        drop(fds);
        return Ok(RecvMsgOutcome::FatalCtrunc);
    }
    if fds.len() > max_fds {
        drop(fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("received too many SCM_RIGHTS FDs (max {max_fds})"),
        ));
    }
    if n == 0 {
        drop(fds);
        return Ok(RecvMsgOutcome::Eof);
    }

    Ok(RecvMsgOutcome::Data { bytes: n, fds })
}

/// Polls `fd` for `events` (`POLLIN` / `POLLOUT`) up to `timeout`, retrying `EINTR`.
pub(super) fn poll_fd(fd: RawFd, events: i16, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let ms = rem.as_millis().min(i32::MAX as u128) as c_int;
        let mut pfd = libc::pollfd { fd, events, revents: 0 };
        // SAFETY: `pfd` is a valid 1-element `pollfd` array.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 {
            return Ok(true);
        }
        if rc == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            continue;
        }
        return Err(err);
    }
}
