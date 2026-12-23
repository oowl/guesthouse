// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM-side client (`AudioHelperClient`) talking to an out-of-process `AudioHelperServer`
//! over `audio-sup.sock`.
//!
//! Performs zero CoreAudio Mach lookups and zero `mic.sock` binds inside `guesthouse-vmm`:
//! sends `[shm_fd, pb_db_rd_fd, cap_db_rd_fd, irq_wr_fd]` once during `HELLO`, forwards
//! synchronous `MIXER_GET`/`MIXER_SET`/`VM_STATE`/`RESET` control RPCs, and runs a single
//! quiescent `kosm-audio-irq` thread translating 1-byte MSI-X vector ticks into
//! `HostCallbacks::raise_msix`.

use super::helper_proto::{
    ASUP_MSG_BYTES, ASUP_REP_ERROR, ASUP_REP_MIXER_STATE, ASUP_REP_OK, AsupRepMsg, AsupReqMsg,
    RecvMsgOutcome, SendMsgOutcome, poll_fd, recv_msg_with_fds_client, reject_symlink_socket_path,
    send_msg_with_fds, set_sock_nosigpipe,
};
use crate::os_poll::Poller;
use crate::shm::{PipePair, kick_doorbell_fd, set_cloexec, set_nonblock, verify_peer_uid};
use crate::worker::ServiceWorker;
use crate::{AudioConfig, HostCallbacks};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_NUM_QUEUES, KOSM_BUS_MSIX_AUDIO_CAPTURE, KOSM_BUS_MSIX_AUDIO_PLAYBACK,
};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(2);

const TAG_IRQ_STOP: usize = 1;
const TAG_IRQ_PIPE: usize = 2;

struct RpcConn {
    sock: Option<OwnedFd>,
    cached_volume: u8,
    cached_muted: bool,
    disconnected: bool,
}

impl RpcConn {
    fn disconnect(&mut self) {
        self.disconnected = true;
        self.sock = None;
    }

    fn roundtrip(&mut self, req: AsupReqMsg) -> io::Result<AsupRepMsg> {
        let Some(sock_fd) =
            (!self.disconnected).then(|| self.sock.as_ref().map(AsRawFd::as_raw_fd)).flatten()
        else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "audio helper disconnected"));
        };
        let deadline = Instant::now() + RPC_TIMEOUT;
        let payload = req.to_bytes();
        if let Err(err) = send_exact_with_fds(sock_fd, &payload, &[], deadline) {
            self.disconnect();
            return Err(err);
        }
        match recv_exact_reply(sock_fd, deadline) {
            Ok(rep) => Ok(rep),
            Err(err) => {
                self.disconnect();
                Err(err)
            }
        }
    }
}

/// VMM-side handle to an out-of-process [`super::helper::AudioHelperServer`].
pub(super) struct AudioHelperClient {
    irq_worker: ServiceWorker,
    doorbell_wrs: [OwnedFd; KOSM_AUDIO_NUM_QUEUES as usize],
    rpc: Mutex<RpcConn>,
}

impl AudioHelperClient {
    pub(super) fn connect(
        helper_socket: &Path,
        shm_fd: RawFd,
        rate: u32,
        channels: u16,
        cfg: &AudioConfig,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        reject_symlink_socket_path(helper_socket, "audio helper socket", false)?;

        let path_bytes = helper_socket.as_os_str().as_bytes();
        // SAFETY: zeroed `sockaddr_un` used only to measure `sun_path` capacity.
        let addr_cap = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
        if path_bytes.is_empty() || path_bytes.len() >= addr_cap || path_bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid audio helper socket path {}", helper_socket.display()),
            ));
        }

        // SAFETY: creating an AF_UNIX SOCK_STREAM socket.
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` was returned by `socket`.
        let sock = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        set_cloexec(sock.as_raw_fd())?;
        set_sock_nosigpipe(sock.as_raw_fd())?;

        // SAFETY: zeroed `sockaddr_un` populated with `AF_UNIX` and NUL-terminated path.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (dst, &src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
            *dst = src as libc::c_char;
        }
        let addr_len =
            (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1) as libc::socklen_t;
        loop {
            // SAFETY: `addr` is initialized for `addr_len` bytes.
            let rc = unsafe {
                libc::connect(sock.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), addr_len)
            };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }

        // Verify the helper belongs to the same effective UID before transferring SHM & pipe FDs.
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        verify_peer_uid(sock.as_raw_fd(), my_uid)?;

        let (pb_db_rd, pb_db_wr) = crate::shm::doorbell_fds()?;
        let (cap_db_rd, cap_db_wr) = crate::shm::doorbell_fds()?;
        let (irq_rd, irq_wr) = PipePair::new()?.into_fds();
        let stop_pipe = Arc::new(PipePair::new()?);

        let hello =
            AsupReqMsg::hello(rate, channels, cfg.initial_volume, cfg.initial_muted, cfg.enable_capture)
                .to_bytes();
        let hello_fds = [shm_fd, pb_db_rd.as_raw_fd(), cap_db_rd.as_raw_fd(), irq_wr.as_raw_fd()];
        let deadline = Instant::now() + HELLO_TIMEOUT;
        send_exact_with_fds(sock.as_raw_fd(), &hello, &hello_fds, deadline)?;

        // Drop VMM-side copies of FDs handed off to the helper so helper exit yields EOF on `irq_rd`.
        drop(pb_db_rd);
        drop(cap_db_rd);
        drop(irq_wr);

        let rep = recv_exact_reply(sock.as_raw_fd(), deadline)?;
        match rep.kind {
            ASUP_REP_OK => {}
            ASUP_REP_ERROR => {
                let code = rep.value as i32;
                return Err(io::Error::from_raw_os_error(if code > 0 { code } else { libc::EIO }));
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected audio helper HELLO reply kind {other}"),
                ));
            }
        }

        set_nonblock(sock.as_raw_fd())?;

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_IRQ_STOP)?;
        kq.add_read(irq_rd.as_raw_fd(), TAG_IRQ_PIPE)?;

        let w_stop = Arc::clone(&stop_pipe);
        let irq_worker = ServiceWorker::new("kosm-audio-irq", stop_pipe, move || {
            audio_irq_loop(kq, w_stop, irq_rd, callbacks);
        });

        Ok(Self {
            doorbell_wrs: [pb_db_wr, cap_db_wr],
            rpc: Mutex::new(RpcConn {
                sock: Some(sock),
                cached_volume: cfg.initial_volume,
                cached_muted: cfg.initial_muted,
                disconnected: false,
            }),
            irq_worker,
        })
    }

    pub(super) fn start_workers(&self) -> io::Result<()> {
        self.irq_worker.start()
    }

    #[inline]
    pub(super) fn doorbell_write_fd(&self, queue_id: u32) -> Option<RawFd> {
        self.doorbell_wrs.get(queue_id as usize).map(AsRawFd::as_raw_fd)
    }

    #[inline]
    pub(super) fn kick_doorbell(&self, queue_id: u32) {
        if let Some(fd) = self.doorbell_wrs.get(queue_id as usize) {
            kick_doorbell_fd(fd.as_raw_fd());
        }
    }

    pub(super) fn mixer(&self, set: bool, level: u8, muted: bool) -> (u8, bool) {
        let mut conn = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let req = if set { AsupReqMsg::mixer_set(level, muted) } else { AsupReqMsg::mixer_get() };
        match conn.roundtrip(req) {
            Ok(rep) if rep.kind == ASUP_REP_MIXER_STATE => {
                let (vol, is_muted) = rep.decode_mixer_state();
                conn.cached_volume = vol;
                conn.cached_muted = is_muted;
                (vol, is_muted)
            }
            _ => {
                if set {
                    conn.cached_volume = level;
                    conn.cached_muted = muted;
                }
                (conn.cached_volume, conn.cached_muted)
            }
        }
    }

    pub(super) fn vm_state_change(&self, running: bool) {
        let mut conn = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.roundtrip(AsupReqMsg::vm_state(!running));
    }

    pub(super) fn reset(&self) {
        let mut conn = self.rpc.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.roundtrip(AsupReqMsg::reset());
    }
}

fn send_exact_with_fds(
    sock_fd: RawFd,
    payload: &[u8; ASUP_MSG_BYTES],
    fds: &[RawFd],
    deadline: Instant,
) -> io::Result<()> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_fd(sock_fd, libc::POLLOUT, rem)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out sending RPC to audio helper"));
        }
        match send_msg_with_fds(sock_fd, payload, fds)? {
            SendMsgOutcome::Sent => return Ok(()),
            SendMsgOutcome::WouldBlock => continue,
            SendMsgOutcome::Closed => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "audio helper closed connection during send",
                ));
            }
        }
    }
}

fn recv_exact_reply(sock_fd: RawFd, deadline: Instant) -> io::Result<AsupRepMsg> {
    let mut rx_buf = [0u8; ASUP_MSG_BYTES];
    let mut rx_used = 0usize;
    while rx_used < ASUP_MSG_BYTES {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || !poll_fd(sock_fd, libc::POLLIN, rem)? {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for audio helper reply"));
        }
        match recv_msg_with_fds_client(sock_fd, &mut rx_buf[rx_used..], 0)? {
            RecvMsgOutcome::WouldBlock => continue,
            RecvMsgOutcome::FatalCtrunc => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SCM_RIGHTS control data truncated from audio helper (MSG_CTRUNC)",
                ));
            }
            RecvMsgOutcome::Eof => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "audio helper disconnected before replying",
                ));
            }
            RecvMsgOutcome::Data { bytes, .. } => {
                rx_used += bytes;
            }
        }
    }
    let rep = AsupRepMsg::from_bytes(&rx_buf);
    if !rep.has_valid_header() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid audio helper reply header"));
    }
    Ok(rep)
}

fn audio_irq_loop(kq: Poller, stop_pipe: Arc<PipePair>, irq_rd: OwnedFd, callbacks: Arc<HostCallbacks>) {
    let mut events = [crate::os_poll::Event::default(); 4];
    let mut buf = [0u8; 64];

    while let Ok(n) = kq.wait(&mut events, None) {
        let mut should_stop = false;
        let mut saw_irq = false;

        for ev in &events[..n] {
            match ev.tag {
                TAG_IRQ_STOP => {
                    stop_pipe.drain();
                    should_stop = true;
                    break;
                }
                TAG_IRQ_PIPE => saw_irq = true,
                _ => {}
            }
        }

        if should_stop {
            break;
        }

        if saw_irq {
            loop {
                // SAFETY: `buf` is writable for `buf.len()` bytes; `irq_rd` is non-blocking.
                let r = unsafe { libc::read(irq_rd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if r > 0 {
                    for &vec in &buf[..r as usize] {
                        if vec == KOSM_BUS_MSIX_AUDIO_PLAYBACK as u8
                            || vec == KOSM_BUS_MSIX_AUDIO_CAPTURE as u8
                        {
                            callbacks.raise_msix(u32::from(vec));
                        }
                    }
                    continue;
                }
                if r == 0 {
                    // Helper closed `irq_wr`: exit IRQ loop cleanly.
                    return;
                }
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => break,
                    _ => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::helper_proto::open_fd_count;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    const CHILD_ENV: &str = "GH_AUDIO_CLIENT_SCM_96FD_CHILD";

    fn send_burst_fds(sock_fd: RawFd, payload: &[u8], fd: RawFd, count: usize) -> io::Result<()> {
        let fds = vec![fd; count];
        let fd_bytes = std::mem::size_of_val(fds.as_slice()) as libc::c_uint;
        // SAFETY: pure size computations.
        let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
        let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;
        let mut ctrl = vec![0u64; cmsg_space.div_ceil(8)];
        let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
        // SAFETY: zeroed `msghdr` populated with valid stack/heap buffers.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        // SAFETY: writing `SCM_RIGHTS` control message and invoking `sendmsg`.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert!(!cmsg.is_null());
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = cmsg_len as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fd_bytes as usize,
            );
            let n = libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS);
            if n == payload.len() as isize { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
    }

    #[test]
    fn audio_client_96fd_burst_zero_fd_leak_and_closes_socket() {
        let exe = std::env::current_exe().expect("current_exe");
        let status = Command::new(exe)
            .args(["--exact", "audio::helper_client::tests::audio_client_96fd_child", "--nocapture"])
            .env(CHILD_ENV, "1")
            .status()
            .expect("spawn isolated FD-count child");
        assert!(status.success(), "audio client 96-FD zero-leak child failed: {status}");
    }

    #[test]
    fn audio_client_96fd_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let pipe = PipePair::new().expect("PipePair::new");
        let frame = AsupRepMsg::ok().to_bytes();

        // 1. Surviving receiver absorbs 4 rounds of 96 FDs (>64) cleanly with zero FD leaks.
        let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
        let baseline = open_fd_count();
        let mut dst = [0u8; ASUP_MSG_BYTES];
        for _ in 0..4 {
            send_burst_fds(tx.as_raw_fd(), &frame, pipe.read_fd(), 96).expect("send 96 FDs");
            let err = recv_msg_with_fds_client(rx.as_raw_fd(), &mut dst, 0)
                .expect_err("96 FDs must be rejected as FD-budget overflow");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(open_fd_count(), baseline, "open FD count must return to baseline");
        }
        drop((tx, rx));

        // 2. RpcConn::roundtrip closes its helper socket immediately and disconnects on 96 FDs.
        let (client_sock, mut peer) = UnixStream::pair().expect("UnixStream::pair");
        set_nonblock(client_sock.as_raw_fd()).unwrap();
        let mut conn = RpcConn {
            sock: Some(OwnedFd::from(client_sock)),
            cached_volume: 204,
            cached_muted: false,
            disconnected: false,
        };
        let before_fds = open_fd_count();

        send_burst_fds(peer.as_raw_fd(), &frame, pipe.read_fd(), 96).expect("stage 96-FD reply");
        let err = conn.roundtrip(AsupReqMsg::mixer_get()).expect_err("roundtrip must reject 96-FD reply");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(conn.disconnected, "RpcConn must mark disconnected=true");
        assert!(conn.sock.is_none(), "RpcConn must close helper socket immediately");
        assert_eq!(
            open_fd_count(),
            before_fds - 1,
            "open FD count must drop by exactly 1 (closed helper socket) with zero leaked FDs"
        );

        let mut req_buf = [0u8; ASUP_MSG_BYTES];
        peer.read_exact(&mut req_buf).unwrap();
        let mut eof = [0u8; 1];
        assert_eq!(peer.read(&mut eof).unwrap(), 0, "peer must observe immediate EOF on disconnect");

        let err2 = conn.roundtrip(AsupReqMsg::reset()).expect_err("disconnected RpcConn must fail");
        assert_eq!(err2.kind(), io::ErrorKind::BrokenPipe);
    }
}
