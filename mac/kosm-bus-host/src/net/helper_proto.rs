// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Fixed-size binary wire protocol (`NSUP` v1, 32-byte frames) and `SCM_RIGHTS`
//! transport for `<run_dir>/net-sup.sock`.
//!
//! All control messages between `NetService` (`guesthouse-vmm`) and `NetHelperServer`
//! are fixed 32-byte `#[repr(C)]` frames with zero variable-length allocations.
//! `host_fwds` and `guest_fwds` are never carried over this socket: they are supplied
//! exclusively by the trusted launcher via `NetHelperConfig`.

pub(crate) use crate::os_fd::set_sock_nosigpipe;
use crate::shm::{c_path, set_cloexec};
use guesthouse_kosm_bus_proto::KOSM_NET_MAX_QUEUES;
use std::ffi::c_int;
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const NET_SUP_MAGIC: u32 = u32::from_le_bytes(*b"NSUP");
pub(crate) const NET_SUP_VERSION: u16 = 1;
pub(crate) const NET_SUP_MSG_BYTES: usize = 32;

/// Maximum `SCM_RIGHTS` FDs attached to `HELLO`:
/// `[shm_fd, irq_wr_fd, tx_db_rd_0..nq, rx_db_rd_0..nq]` = `2 + 2 * 4 = 10`.
pub(crate) const NET_SUP_MAX_FDS: usize = 2 + 2 * (KOSM_NET_MAX_QUEUES as usize);

/// VMM-side client `SCM_RIGHTS` receive buffer capacity: accommodates up to 256 descriptors
/// (`CMSG_SPACE(256 * sizeof(int))` ~= 1040 B, matching XNU's per-message descriptor burst limit)
/// so adversarial descriptor bursts are received untruncated and closed cleanly without leaking.
pub(crate) const CLIENT_SCM_RIGHTS_MAX_FDS: usize = 256;
const CLIENT_CMSG_BUF_BYTES: usize = 1056;

// Request opcodes (VMM -> NetHelper)
pub(crate) const NET_REQ_HELLO: u16 = 1;
pub(crate) const NET_REQ_RESET: u16 = 2;
pub(crate) const NET_REQ_PING: u16 = 3;

/// `HELLO` flag requesting software TCP TX checksums on host->guest frames (for bridges such
/// as `virtio-net-pci` that do not negotiate `VIRTIO_NET_F_GUEST_CSUM`).
pub(crate) const NET_HELLO_F_TCP_TX_CSUM: u8 = 1 << 0;

// Reply statuses (NetHelper -> VMM)
pub(crate) const NET_REP_OK: u16 = 1;
pub(crate) const NET_REP_ERR: u16 = 2;

/// Fixed 32-byte control request frame (VMM -> NetHelper).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NetHelperReq {
    pub(crate) magic: u32,
    pub(crate) version: u16,
    pub(crate) op: u16,
    pub(crate) num_queues: u16,
    pub(crate) host_loopback: u8,
    pub(crate) flags: u8,
    pub(crate) mtu: u32,
    pub(crate) mac: [u8; 6],
    pub(crate) pad: [u8; 2],
    pub(crate) seq_or_shm_size: u64,
}

/// Fixed 32-byte control reply frame (NetHelper -> VMM).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NetHelperRep {
    pub(crate) magic: u32,
    pub(crate) version: u16,
    pub(crate) status: u16,
    pub(crate) errno: i32,
    pub(crate) op: u16,
    pub(crate) pad: u16,
    pub(crate) seq: u64,
    pub(crate) aux: u64,
}

const _: () = {
    assert!(size_of::<NetHelperReq>() == NET_SUP_MSG_BYTES);
    assert!(align_of::<NetHelperReq>() == 8);
    assert!(offset_of!(NetHelperReq, magic) == 0);
    assert!(offset_of!(NetHelperReq, version) == 4);
    assert!(offset_of!(NetHelperReq, op) == 6);
    assert!(offset_of!(NetHelperReq, num_queues) == 8);
    assert!(offset_of!(NetHelperReq, host_loopback) == 10);
    assert!(offset_of!(NetHelperReq, flags) == 11);
    assert!(offset_of!(NetHelperReq, mtu) == 12);
    assert!(offset_of!(NetHelperReq, mac) == 16);
    assert!(offset_of!(NetHelperReq, pad) == 22);
    assert!(offset_of!(NetHelperReq, seq_or_shm_size) == 24);

    assert!(size_of::<NetHelperRep>() == NET_SUP_MSG_BYTES);
    assert!(align_of::<NetHelperRep>() == 8);
    assert!(offset_of!(NetHelperRep, magic) == 0);
    assert!(offset_of!(NetHelperRep, version) == 4);
    assert!(offset_of!(NetHelperRep, status) == 6);
    assert!(offset_of!(NetHelperRep, errno) == 8);
    assert!(offset_of!(NetHelperRep, op) == 12);
    assert!(offset_of!(NetHelperRep, pad) == 14);
    assert!(offset_of!(NetHelperRep, seq) == 16);
    assert!(offset_of!(NetHelperRep, aux) == 24);
};

impl NetHelperReq {
    #[cfg(test)]
    pub(crate) fn hello(num_queues: u16, mtu: u32, mac: [u8; 6], host_loopback: bool, shm_size: u64) -> Self {
        Self::hello_with_flags(num_queues, mtu, mac, host_loopback, 0, shm_size)
    }

    pub(crate) fn hello_with_flags(
        num_queues: u16,
        mtu: u32,
        mac: [u8; 6],
        host_loopback: bool,
        flags: u8,
        shm_size: u64,
    ) -> Self {
        Self {
            magic: NET_SUP_MAGIC,
            version: NET_SUP_VERSION,
            op: NET_REQ_HELLO,
            num_queues,
            host_loopback: u8::from(host_loopback),
            flags,
            mtu,
            mac,
            pad: [0; 2],
            seq_or_shm_size: shm_size,
        }
    }

    pub(crate) fn reset(seq: u64) -> Self {
        Self {
            magic: NET_SUP_MAGIC,
            version: NET_SUP_VERSION,
            op: NET_REQ_RESET,
            num_queues: 0,
            host_loopback: 0,
            flags: 0,
            mtu: 0,
            mac: [0; 6],
            pad: [0; 2],
            seq_or_shm_size: seq,
        }
    }

    pub(crate) fn ping(seq: u64) -> Self {
        Self {
            magic: NET_SUP_MAGIC,
            version: NET_SUP_VERSION,
            op: NET_REQ_PING,
            num_queues: 0,
            host_loopback: 0,
            flags: 0,
            mtu: 0,
            mac: [0; 6],
            pad: [0; 2],
            seq_or_shm_size: seq,
        }
    }

    #[inline]
    pub(crate) fn has_valid_header(&self) -> bool {
        self.magic == NET_SUP_MAGIC && self.version == NET_SUP_VERSION
    }

    pub(crate) fn to_bytes(self) -> [u8; NET_SUP_MSG_BYTES] {
        let mut out = [0u8; NET_SUP_MSG_BYTES];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.op.to_le_bytes());
        out[8..10].copy_from_slice(&self.num_queues.to_le_bytes());
        out[10] = self.host_loopback;
        out[11] = self.flags;
        out[12..16].copy_from_slice(&self.mtu.to_le_bytes());
        out[16..22].copy_from_slice(&self.mac);
        out[22..24].copy_from_slice(&self.pad);
        out[24..32].copy_from_slice(&self.seq_or_shm_size.to_le_bytes());
        out
    }

    pub(crate) fn from_bytes(raw: &[u8; NET_SUP_MSG_BYTES]) -> Self {
        Self {
            magic: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            version: u16::from_le_bytes([raw[4], raw[5]]),
            op: u16::from_le_bytes([raw[6], raw[7]]),
            num_queues: u16::from_le_bytes([raw[8], raw[9]]),
            host_loopback: raw[10],
            flags: raw[11],
            mtu: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
            mac: [raw[16], raw[17], raw[18], raw[19], raw[20], raw[21]],
            pad: [raw[22], raw[23]],
            seq_or_shm_size: u64::from_le_bytes([
                raw[24], raw[25], raw[26], raw[27], raw[28], raw[29], raw[30], raw[31],
            ]),
        }
    }
}

impl NetHelperRep {
    pub(crate) fn ok(op: u16, seq: u64, aux: u64) -> Self {
        Self {
            magic: NET_SUP_MAGIC,
            version: NET_SUP_VERSION,
            status: NET_REP_OK,
            errno: 0,
            op,
            pad: 0,
            seq,
            aux,
        }
    }

    pub(crate) fn err(op: u16, seq: u64, errno: i32) -> Self {
        Self {
            magic: NET_SUP_MAGIC,
            version: NET_SUP_VERSION,
            status: NET_REP_ERR,
            errno,
            op,
            pad: 0,
            seq,
            aux: 0,
        }
    }

    #[inline]
    pub(crate) fn has_valid_header(&self) -> bool {
        self.magic == NET_SUP_MAGIC && self.version == NET_SUP_VERSION
    }

    pub(crate) fn to_bytes(self) -> [u8; NET_SUP_MSG_BYTES] {
        let mut out = [0u8; NET_SUP_MSG_BYTES];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.errno.to_le_bytes());
        out[12..14].copy_from_slice(&self.op.to_le_bytes());
        out[14..16].copy_from_slice(&self.pad.to_le_bytes());
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..32].copy_from_slice(&self.aux.to_le_bytes());
        out
    }

    pub(crate) fn from_bytes(raw: &[u8; NET_SUP_MSG_BYTES]) -> Self {
        Self {
            magic: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            version: u16::from_le_bytes([raw[4], raw[5]]),
            status: u16::from_le_bytes([raw[6], raw[7]]),
            errno: i32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            op: u16::from_le_bytes([raw[12], raw[13]]),
            pad: u16::from_le_bytes([raw[14], raw[15]]),
            seq: u64::from_le_bytes([raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23]]),
            aux: u64::from_le_bytes([raw[24], raw[25], raw[26], raw[27], raw[28], raw[29], raw[30], raw[31]]),
        }
    }
}

/// Validates `path` via `lstat`, rejecting symlinks, non-socket existing files, and files
/// owned by another UID. When `allow_missing` is `true`, `ENOENT` is accepted (for bind).
pub(crate) fn reject_symlink_socket_path(path: &Path, allow_missing: bool) -> io::Result<()> {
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
            format!("net helper socket {} must not be a symlink", path.display()),
        ));
    }
    if file_type != libc::S_IFSOCK {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("net helper socket {} exists and is not a Unix socket", path.display()),
        ));
    }
    // SAFETY: `geteuid` is always safe to call.
    let my_uid = unsafe { libc::geteuid() };
    if st.st_uid != my_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("net helper socket {} owned by uid {}, expected {}", path.display(), st.st_uid, my_uid),
        ));
    }
    Ok(())
}

/// Check the SHM slab, IRQ writer and queue doorbells before mapping or polling.
pub(crate) fn validate_hello_fds(fds: &[OwnedFd], expected_shm_size: u64) -> io::Result<()> {
    if fds.len() < 4 || fds.len() > NET_SUP_MAX_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid HELLO FD count"));
    }

    crate::os_fd::validate_net_fds(fds, expected_shm_size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendMsgOutcome {
    Sent,
    WouldBlock,
    Closed,
}

/// Sends a fixed 32-byte control frame with `0..=NET_SUP_MAX_FDS` ancillary `SCM_RIGHTS` FDs.
pub(crate) fn send_msg_with_fds(
    sock_fd: RawFd,
    payload: &[u8; NET_SUP_MSG_BYTES],
    fds: &[RawFd],
) -> io::Result<SendMsgOutcome> {
    if fds.len() > NET_SUP_MAX_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many SCM_RIGHTS FDs"));
    }

    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };

    #[repr(C, align(8))]
    struct CmsgBuf([u8; 256]);
    let mut ctrl = CmsgBuf([0u8; 256]);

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
                format!("short sendmsg on net-sup.sock ({n} / {})", payload.len()),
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
pub(crate) enum RecvMsgOutcome {
    Data { bytes: usize, fds: Vec<OwnedFd> },
    WouldBlock,
    Eof,
    FatalCtrunc,
}

#[cfg(test)]
pub(crate) use crate::os_fd::open_fd_count;

/// Receives up to `dst.len()` bytes plus any `SCM_RIGHTS` FDs for the helper server.
///
/// Immediately wraps every received FD in `OwnedFd` with `FD_CLOEXEC` set and drops all
/// received FDs on `MSG_CTRUNC`, overflow, or EOF so no descriptor can ever leak.
/// Returns [`RecvMsgOutcome::FatalCtrunc`] on `MSG_CTRUNC` so the helper can terminate
/// immediately and let the kernel reclaim any truncated `SCM_RIGHTS` descriptors.
pub(crate) fn recv_msg_with_fds(
    sock_fd: RawFd,
    dst: &mut [u8],
    max_fds: usize,
) -> io::Result<RecvMsgOutcome> {
    // SAFETY: pure arithmetic checking `NET_SUP_MAX_FDS` fits in the server control buffer.
    debug_assert!(
        (unsafe { libc::CMSG_SPACE((NET_SUP_MAX_FDS * size_of::<c_int>()) as libc::c_uint) } as usize) <= 64
    );
    recv_msg_with_fds_buf::<64>(sock_fd, dst, max_fds)
}

/// VMM-side client receive helper sized for up to [`CLIENT_SCM_RIGHTS_MAX_FDS`] (256)
/// `SCM_RIGHTS` descriptors so adversarial bursts from a compromised helper are received
/// without `MSG_CTRUNC` and immediately closed on FD-budget violation. Still returns
/// [`RecvMsgOutcome::FatalCtrunc`] if `MSG_CTRUNC` ever occurs.
pub(crate) fn recv_msg_with_fds_client(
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
            // Clamp to `ctrl_end`: on XNU `MSG_CTRUNC`, `cmsg_len` preserves the untruncated
            // byte length even when `msg_controllen` truncated the buffer.
            let cmsg_end = cmsg_addr.saturating_add(len).min(ctrl_end);
            let avail_bytes = cmsg_end.saturating_sub(data as usize);
            let count = avail_bytes / size_of::<c_int>();
            for i in 0..count {
                let mut raw_fd: c_int = -1;
                // SAFETY: reading one unaligned `c_int` FD strictly inside `ctrl[..msg_controllen]`.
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
pub(crate) fn poll_fd(fd: RawFd, events: i16, timeout: Duration) -> io::Result<bool> {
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

/// Sends one complete 32-byte control frame (and optional `SCM_RIGHTS` FDs) within `timeout`.
pub(crate) fn send_frame_timeout(
    sock_fd: RawFd,
    payload: &[u8; NET_SUP_MSG_BYTES],
    fds: &[RawFd],
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_fd(sock_fd, libc::POLLOUT, rem)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out writing net helper frame"));
        }
        match send_msg_with_fds(sock_fd, payload, fds)? {
            SendMsgOutcome::Sent => return Ok(()),
            SendMsgOutcome::WouldBlock => continue,
            SendMsgOutcome::Closed => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "net helper socket closed during write",
                ));
            }
        }
    }
}

/// Receives one complete 32-byte control frame (and up to `max_fds` FDs) within `timeout`
/// using the 256-FD VMM-side client receive buffer.
pub(crate) fn recv_frame_timeout(
    sock_fd: RawFd,
    max_fds: usize,
    timeout: Duration,
) -> io::Result<([u8; NET_SUP_MSG_BYTES], Vec<OwnedFd>)> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; NET_SUP_MSG_BYTES];
    let mut used = 0usize;
    let mut fds = Vec::new();

    while used < NET_SUP_MSG_BYTES {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_fd(sock_fd, libc::POLLIN, rem)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out reading net helper frame"));
        }
        let remaining_fd_budget = max_fds.saturating_sub(fds.len());
        match recv_msg_with_fds_client(sock_fd, &mut buf[used..], remaining_fd_budget)? {
            RecvMsgOutcome::WouldBlock => continue,
            RecvMsgOutcome::Eof => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "net helper socket closed before completing frame",
                ));
            }
            RecvMsgOutcome::FatalCtrunc => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SCM_RIGHTS control data truncated (MSG_CTRUNC)",
                ));
            }
            RecvMsgOutcome::Data { bytes, fds: got } => {
                used += bytes;
                fds.extend(got);
                if fds.len() > max_fds {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("received too many SCM_RIGHTS FDs (max {max_fds})"),
                    ));
                }
            }
        }
    }
    Ok((buf, fds))
}
