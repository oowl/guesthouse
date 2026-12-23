// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Fixed-size binary wire protocol and `SCM_RIGHTS` transport for `audio-sup.sock`.
//!
//! All control messages between `AudioHelperClient` (`guesthouse-vmm`) and
//! `AudioHelperServer` (`guesthouse-kosm-helper audio-helper`) are fixed 24-byte
//! `#[repr(C)]` frames with zero variable-length allocations.

pub(crate) use crate::os_fd::set_sock_nosigpipe;
use crate::shm::{c_path, set_cloexec};
use guesthouse_kosm_bus_proto::KOSM_BUS_BAR4_AUDIO_SIZE;
use std::ffi::c_int;
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const ASUP_MAGIC: u32 = u32::from_le_bytes(*b"ASUP");
pub(super) const ASUP_VERSION: u16 = 1;
pub(super) const ASUP_MSG_BYTES: usize = 24;
pub(super) const ASUP_HELLO_FDS: usize = 4;

/// VMM-side client `SCM_RIGHTS` receive buffer capacity: accommodates up to 256 descriptors
/// (`CMSG_SPACE(256 * sizeof(int))` ~= 1040 B, matching XNU's per-message descriptor burst limit)
/// so adversarial descriptor bursts are received untruncated and closed cleanly without leaking.
pub(super) const CLIENT_SCM_RIGHTS_MAX_FDS: usize = 256;
const CLIENT_CMSG_BUF_BYTES: usize = 1056;

// Request opcodes (VMM -> AudioHelper)
pub(super) const ASUP_REQ_HELLO: u16 = 1;
pub(super) const ASUP_REQ_MIXER_GET: u16 = 2;
pub(super) const ASUP_REQ_MIXER_SET: u16 = 3;
pub(super) const ASUP_REQ_VM_STATE: u16 = 4;
pub(super) const ASUP_REQ_RESET: u16 = 5;

// HELLO flags packed into `AsupReqMsg::arg0` bits 56..64
const HELLO_FLAG_INITIAL_MUTED: u8 = 1 << 0;
const HELLO_FLAG_ENABLE_CAPTURE: u8 = 1 << 1;

// Reply kinds (AudioHelper -> VMM)
pub(super) const ASUP_REP_OK: u8 = 1;
pub(super) const ASUP_REP_MIXER_STATE: u8 = 2;
pub(super) const ASUP_REP_ERROR: u8 = 3;

/// Decoded payload of an `ASUP_REQ_HELLO` frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HelloParams {
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
    pub(super) initial_volume: u8,
    pub(super) initial_muted: bool,
    pub(super) enable_capture: bool,
    pub(super) shm_size: u64,
}

/// Fixed 24-byte request frame sent from `AudioHelperClient` to `AudioHelperServer`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AsupReqMsg {
    pub(super) magic: u32,
    pub(super) version: u16,
    pub(super) op: u16,
    pub(super) arg0: u64,
    pub(super) arg1: u64,
}

/// Fixed 24-byte reply frame sent from `AudioHelperServer` to `AudioHelperClient`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AsupRepMsg {
    pub(super) magic: u32,
    pub(super) version: u16,
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) value: u32,
    pub(super) reserved: u32,
    pub(super) aux: u64,
}

const _: () = {
    assert!(size_of::<AsupReqMsg>() == ASUP_MSG_BYTES);
    assert!(align_of::<AsupReqMsg>() == 8);
    assert!(offset_of!(AsupReqMsg, magic) == 0);
    assert!(offset_of!(AsupReqMsg, version) == 4);
    assert!(offset_of!(AsupReqMsg, op) == 6);
    assert!(offset_of!(AsupReqMsg, arg0) == 8);
    assert!(offset_of!(AsupReqMsg, arg1) == 16);

    assert!(size_of::<AsupRepMsg>() == ASUP_MSG_BYTES);
    assert!(align_of::<AsupRepMsg>() == 8);
    assert!(offset_of!(AsupRepMsg, magic) == 0);
    assert!(offset_of!(AsupRepMsg, version) == 4);
    assert!(offset_of!(AsupRepMsg, kind) == 6);
    assert!(offset_of!(AsupRepMsg, flags) == 7);
    assert!(offset_of!(AsupRepMsg, value) == 8);
    assert!(offset_of!(AsupRepMsg, reserved) == 12);
    assert!(offset_of!(AsupRepMsg, aux) == 16);
};

impl AsupReqMsg {
    pub(super) fn hello(
        sample_rate: u32,
        channels: u16,
        initial_volume: u8,
        initial_muted: bool,
        enable_capture: bool,
    ) -> Self {
        let mut flags = 0u8;
        if initial_muted {
            flags |= HELLO_FLAG_INITIAL_MUTED;
        }
        if enable_capture {
            flags |= HELLO_FLAG_ENABLE_CAPTURE;
        }
        let packed = u64::from(sample_rate)
            | (u64::from(channels) << 32)
            | (u64::from(initial_volume) << 48)
            | (u64::from(flags) << 56);
        Self {
            magic: ASUP_MAGIC,
            version: ASUP_VERSION,
            op: ASUP_REQ_HELLO,
            arg0: packed,
            arg1: KOSM_BUS_BAR4_AUDIO_SIZE,
        }
    }

    pub(super) fn decode_hello(&self) -> HelloParams {
        let sample_rate = (self.arg0 & 0xffff_ffff) as u32;
        let channels = ((self.arg0 >> 32) & 0xffff) as u16;
        let initial_volume = ((self.arg0 >> 48) & 0xff) as u8;
        let flags = ((self.arg0 >> 56) & 0xff) as u8;
        HelloParams {
            sample_rate,
            channels,
            initial_volume,
            initial_muted: (flags & HELLO_FLAG_INITIAL_MUTED) != 0,
            enable_capture: (flags & HELLO_FLAG_ENABLE_CAPTURE) != 0,
            shm_size: self.arg1,
        }
    }

    pub(super) fn mixer_get() -> Self {
        Self { magic: ASUP_MAGIC, version: ASUP_VERSION, op: ASUP_REQ_MIXER_GET, arg0: 0, arg1: 0 }
    }

    pub(super) fn mixer_set(volume: u8, muted: bool) -> Self {
        let packed = u64::from(volume) | (u64::from(muted) << 8);
        Self { magic: ASUP_MAGIC, version: ASUP_VERSION, op: ASUP_REQ_MIXER_SET, arg0: packed, arg1: 0 }
    }

    pub(super) fn decode_mixer_set(&self) -> (u8, bool) {
        let volume = (self.arg0 & 0xff) as u8;
        let muted = ((self.arg0 >> 8) & 0xff) != 0;
        (volume, muted)
    }

    pub(super) fn vm_state(paused: bool) -> Self {
        Self {
            magic: ASUP_MAGIC,
            version: ASUP_VERSION,
            op: ASUP_REQ_VM_STATE,
            arg0: u64::from(paused),
            arg1: 0,
        }
    }

    pub(super) fn decode_vm_state_paused(&self) -> bool {
        self.arg0 != 0
    }

    pub(super) fn reset() -> Self {
        Self { magic: ASUP_MAGIC, version: ASUP_VERSION, op: ASUP_REQ_RESET, arg0: 0, arg1: 0 }
    }

    pub(super) fn has_valid_header(&self) -> bool {
        self.magic == ASUP_MAGIC && self.version == ASUP_VERSION
    }

    pub(super) fn to_bytes(self) -> [u8; ASUP_MSG_BYTES] {
        let mut out = [0u8; ASUP_MSG_BYTES];
        // SAFETY: `AsupReqMsg` is `#[repr(C)]` POD of 24 bytes with zero padding holes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&self as *const Self).cast::<u8>(),
                out.as_mut_ptr(),
                ASUP_MSG_BYTES,
            );
        }
        out
    }

    pub(super) fn from_bytes(raw: &[u8; ASUP_MSG_BYTES]) -> Self {
        let mut out = Self::default();
        // SAFETY: copying 24 bytes into `#[repr(C)]` POD `AsupReqMsg`.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), (&mut out as *mut Self).cast::<u8>(), ASUP_MSG_BYTES);
        }
        out
    }
}

impl AsupRepMsg {
    pub(super) fn ok() -> Self {
        Self {
            magic: ASUP_MAGIC,
            version: ASUP_VERSION,
            kind: ASUP_REP_OK,
            flags: 0,
            value: 0,
            reserved: 0,
            aux: 0,
        }
    }

    pub(super) fn mixer_state(volume: u8, muted: bool) -> Self {
        Self {
            magic: ASUP_MAGIC,
            version: ASUP_VERSION,
            kind: ASUP_REP_MIXER_STATE,
            flags: u8::from(muted),
            value: u32::from(volume),
            reserved: 0,
            aux: 0,
        }
    }

    pub(super) fn decode_mixer_state(&self) -> (u8, bool) {
        let volume = self.value.min(u32::from(u8::MAX)) as u8;
        let muted = self.flags != 0;
        (volume, muted)
    }

    pub(super) fn error(raw_errno: i32) -> Self {
        Self {
            magic: ASUP_MAGIC,
            version: ASUP_VERSION,
            kind: ASUP_REP_ERROR,
            flags: 0,
            value: raw_errno as u32,
            reserved: 0,
            aux: 0,
        }
    }

    pub(super) fn has_valid_header(&self) -> bool {
        self.magic == ASUP_MAGIC && self.version == ASUP_VERSION
    }

    pub(super) fn to_bytes(self) -> [u8; ASUP_MSG_BYTES] {
        let mut out = [0u8; ASUP_MSG_BYTES];
        // SAFETY: `AsupRepMsg` is `#[repr(C)]` POD of 24 bytes with zero padding holes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&self as *const Self).cast::<u8>(),
                out.as_mut_ptr(),
                ASUP_MSG_BYTES,
            );
        }
        out
    }

    pub(super) fn from_bytes(raw: &[u8; ASUP_MSG_BYTES]) -> Self {
        let mut out = Self::default();
        // SAFETY: copying 24 bytes into `#[repr(C)]` POD `AsupRepMsg`.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.as_ptr(), (&mut out as *mut Self).cast::<u8>(), ASUP_MSG_BYTES);
        }
        out
    }
}

/// Canonicalizes `path`'s parent directory (e.g. `/tmp` -> `/private/tmp`) when the resulting
/// path fits within `sockaddr_un::sun_path`, so `unlink` on Drop succeeds inside strict Seatbelt
/// profiles without traversing directory symlinks.
pub(super) fn resolve_socket_bind_path(path: &Path) -> PathBuf {
    // SAFETY: zeroed `sockaddr_un` used only to measure `sun_path` capacity.
    let addr_cap = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return path.to_path_buf();
    };
    let Some(name) = path.file_name() else {
        return path.to_path_buf();
    };
    if let Ok(real_parent) = std::fs::canonicalize(parent) {
        let candidate = real_parent.join(name);
        if candidate.as_os_str().as_bytes().len() < addr_cap {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Validates `path` via `lstat`, rejecting symlinks, directories, non-socket existing files,
/// and files owned by another UID. When `allow_missing` is `true`, `ENOENT` is accepted.
pub(super) fn reject_symlink_socket_path(path: &Path, label: &str, allow_missing: bool) -> io::Result<()> {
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
            format!("{label} {} must not be a symlink", path.display()),
        ));
    }
    if file_type != libc::S_IFSOCK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{label} {} exists and is not a Unix socket", path.display()),
        ));
    }
    // SAFETY: `geteuid` is always safe to call.
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{label} {} owned by uid {}, expected {}", path.display(), st.st_uid, my_uid),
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

/// Sends a fixed-size 24-byte control frame with `0..=ASUP_HELLO_FDS` ancillary `SCM_RIGHTS` FDs.
pub(super) fn send_msg_with_fds(
    sock_fd: RawFd,
    payload: &[u8; ASUP_MSG_BYTES],
    fds: &[RawFd],
) -> io::Result<SendMsgOutcome> {
    if fds.len() > ASUP_HELLO_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many SCM_RIGHTS FDs"));
    }

    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };

    #[repr(C, align(8))]
    struct CmsgBuf([u8; 128]);
    let mut ctrl = CmsgBuf([0u8; 128]);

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
                format!("short sendmsg on audio-sup.sock ({n} / {})", payload.len()),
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

/// Receives up to `dst.len()` bytes plus any `SCM_RIGHTS` FDs for the helper server.
///
/// Immediately wraps every received FD in `OwnedFd` with `FD_CLOEXEC` and drops all received FDs
/// on `MSG_CTRUNC`, overflow, or EOF so no descriptor can leak.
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
/// `SCM_RIGHTS` descriptors so adversarial bursts from a compromised audio helper are received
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
