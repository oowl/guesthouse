// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM-side client (`NetHelperClient`) and quiescent `kosm-net-irq` thread talking to an
//! out-of-process `NetHelperServer` over `<run_dir>/net-sup.sock`.
//!
//! Performs zero `smoltcp` initialization, zero `AF_INET`/`AF_INET6` sockets, and zero
//! `/etc/resolv.conf` reads; once `HELLO` completes, the VMM can enter raw `(deny default)`
//! Seatbelt while continuing to kick doorbells, receive coalesced MSI-X vectors over
//! `irq_pipe`, and send `RESET` / `PING` RPCs over the pre-connected Unix socket.

use super::helper_proto::{
    NET_REP_ERR, NET_REP_OK, NET_REQ_HELLO, NetHelperRep, NetHelperReq, recv_frame_timeout,
    reject_symlink_socket_path, send_frame_timeout, set_sock_nosigpipe,
};
use crate::HostCallbacks;
use crate::os_poll::Poller;
use crate::shm::{PipePair, set_cloexec, set_nonblock, verify_peer_uid};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE,
};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);

const TAG_IRQ_STOP: usize = 1;
const TAG_IRQ_PIPE: usize = 2;

/// Synchronous control-plane client connected to `<run_dir>/net-sup.sock`.
pub(super) struct NetHelperClient {
    sock: Option<OwnedFd>,
    next_seq: u64,
    disconnected: bool,
}

impl NetHelperClient {
    /// Connects to `sock_path` (rejecting symlinks and foreign peer UIDs), transfers the
    /// `HELLO` request and `2 + 2 * num_queues` `SCM_RIGHTS` FDs, and waits for `OK`.
    pub(super) fn connect_and_hello(
        sock_path: &Path,
        num_queues: u16,
        mtu: u32,
        mac: [u8; 6],
        host_loopback: bool,
        hello_fds: &[RawFd],
    ) -> io::Result<Self> {
        Self::connect_and_hello_with_flags(sock_path, num_queues, mtu, mac, host_loopback, 0, hello_fds)
    }

    pub(super) fn connect_and_hello_with_flags(
        sock_path: &Path,
        num_queues: u16,
        mtu: u32,
        mac: [u8; 6],
        host_loopback: bool,
        flags: u8,
        hello_fds: &[RawFd],
    ) -> io::Result<Self> {
        reject_symlink_socket_path(sock_path, false)?;

        let path_bytes = sock_path.as_os_str().as_bytes();
        // SAFETY: zeroed `sockaddr_un` used only to measure `sun_path` capacity.
        let addr_cap = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
        if path_bytes.is_empty() || path_bytes.len() >= addr_cap || path_bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid net helper socket path {}", sock_path.display()),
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

        // Verify peer effective UID BEFORE sending SHM and pipe descriptors.
        // SAFETY: `geteuid` is always safe to call.
        let my_uid = unsafe { libc::geteuid() };
        verify_peer_uid(sock.as_raw_fd(), my_uid)?;
        set_nonblock(sock.as_raw_fd())?;

        let hello_req = NetHelperReq::hello_with_flags(
            num_queues,
            mtu,
            mac,
            host_loopback,
            flags,
            KOSM_BUS_BAR4_NET_SIZE,
        );
        send_frame_timeout(sock.as_raw_fd(), &hello_req.to_bytes(), hello_fds, HELLO_TIMEOUT)?;

        let (raw_rep, fds) = recv_frame_timeout(sock.as_raw_fd(), 0, HELLO_TIMEOUT)?;
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "net helper HELLO reply carried unexpected FDs",
            ));
        }
        let rep = NetHelperRep::from_bytes(&raw_rep);
        if !rep.has_valid_header() || rep.op != NET_REQ_HELLO {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid net helper HELLO reply header"));
        }
        match rep.status {
            NET_REP_OK => Ok(Self { sock: Some(sock), next_seq: 1, disconnected: false }),
            NET_REP_ERR => {
                let code = if rep.errno > 0 { rep.errno } else { libc::EIO };
                Err(io::Error::from_raw_os_error(code))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected net helper HELLO reply status {other}"),
            )),
        }
    }

    #[cfg(test)]
    pub(super) fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    fn disconnect(&mut self) {
        self.disconnected = true;
        self.sock = None;
    }

    /// Sends a `RESET` RPC to the helper and waits for `OK`.
    pub(super) fn send_reset(&mut self) -> io::Result<()> {
        let seq = self.alloc_seq();
        self.rpc(NetHelperReq::reset(seq), seq)
    }

    /// Sends a `PING` health-check RPC to the helper and waits for `OK`.
    pub(super) fn ping(&mut self) -> io::Result<()> {
        let seq = self.alloc_seq();
        self.rpc(NetHelperReq::ping(seq), seq)
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn rpc(&mut self, req: NetHelperReq, expected_seq: u64) -> io::Result<()> {
        let Some(sock_fd) =
            (!self.disconnected).then(|| self.sock.as_ref().map(AsRawFd::as_raw_fd)).flatten()
        else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "net helper disconnected"));
        };
        if let Err(err) = send_frame_timeout(sock_fd, &req.to_bytes(), &[], RPC_TIMEOUT) {
            self.disconnect();
            return Err(err);
        }
        let (raw_rep, fds) = match recv_frame_timeout(sock_fd, 0, RPC_TIMEOUT) {
            Ok(res) => res,
            Err(err) => {
                self.disconnect();
                return Err(err);
            }
        };
        if !fds.is_empty() {
            drop(fds);
            self.disconnect();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "net helper RPC reply carried unexpected FDs",
            ));
        }
        let rep = NetHelperRep::from_bytes(&raw_rep);
        if !rep.has_valid_header() || rep.op != req.op || rep.seq != expected_seq {
            self.disconnect();
            return Err(io::Error::new(io::ErrorKind::InvalidData, "mismatched net helper RPC reply"));
        }
        match rep.status {
            NET_REP_OK => Ok(()),
            NET_REP_ERR => {
                let code = if rep.errno > 0 { rep.errno } else { libc::EIO };
                Err(io::Error::from_raw_os_error(code))
            }
            other => {
                self.disconnect();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected net helper RPC reply status {other}"),
                ))
            }
        }
    }
}

/// Spawns the single quiescent `"kosm-net-irq"` thread waiting on `irq_rd` and
/// `stop_pipe`, coalescing 1-byte vector ticks and invoking `callbacks.raise_msix(vec)` only
/// for valid Kosm-Net RX/TX MSI-X vectors.
pub(super) fn spawn_irq_thread(
    irq_rd: OwnedFd,
    stop_pipe: Arc<PipePair>,
    num_queues: u16,
    callbacks: Arc<HostCallbacks>,
) -> io::Result<JoinHandle<()>> {
    let run = prepare_irq_loop(irq_rd, stop_pipe, num_queues, callbacks)?;
    thread::Builder::new().name("kosm-net-irq".to_owned()).spawn(run)
}

/// Prepare the poller before the VMM enters its sandbox.
pub(super) fn prepare_irq_loop(
    irq_rd: OwnedFd,
    stop_pipe: Arc<PipePair>,
    num_queues: u16,
    callbacks: Arc<HostCallbacks>,
) -> io::Result<impl FnOnce() + Send + 'static> {
    set_cloexec(irq_rd.as_raw_fd())?;
    set_nonblock(irq_rd.as_raw_fd())?;

    let kq = Poller::new()?;
    kq.add_read(stop_pipe.read_fd(), TAG_IRQ_STOP)?;
    kq.add_read(irq_rd.as_raw_fd(), TAG_IRQ_PIPE)?;

    let rx_base = u32::from(KOSM_BUS_MSIX_NET_RX_BASE);
    let tx_base = u32::from(KOSM_BUS_MSIX_NET_TX_BASE);
    let nq = u32::from(num_queues);

    Ok(move || {
        let mut events = [crate::os_poll::Event::default(); 4];
        let mut buf = [0u8; 64];

        while let Ok(n) = kq.wait(&mut events, None) {
            let mut should_stop = false;
            for ev in &events[..n] {
                match ev.tag {
                    TAG_IRQ_STOP => {
                        stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_IRQ_PIPE => {
                        let mut pending_mask = 0u32;
                        let mut saw_eof = false;
                        // Bound reads per turn so stop_pipe is always observed promptly.
                        for _ in 0..16 {
                            // SAFETY: `buf` is writable for `buf.len()` bytes; `irq_rd` is non-blocking.
                            let r =
                                unsafe { libc::read(irq_rd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                            if r > 0 {
                                for &b in &buf[..r as usize] {
                                    let vec = u32::from(b);
                                    let valid = (rx_base..rx_base + nq).contains(&vec)
                                        || (tx_base..tx_base + nq).contains(&vec);
                                    if valid {
                                        pending_mask |= 1u32 << vec;
                                    }
                                }
                                continue;
                            }
                            if r == 0 {
                                saw_eof = true;
                                break;
                            }
                            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            break;
                        }

                        while pending_mask != 0 {
                            let vec = pending_mask.trailing_zeros();
                            pending_mask &= pending_mask - 1;
                            callbacks.raise_msix(vec);
                        }

                        if saw_eof {
                            should_stop = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }

            if should_stop {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::helper_proto::{
        NET_REQ_PING, NET_SUP_MSG_BYTES, open_fd_count, recv_msg_with_fds_client,
    };
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    const CHILD_ENV: &str = "GH_NET_CLIENT_SCM_96FD_CHILD";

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
    fn vmm_client_96fd_burst_zero_fd_leak_and_disconnects() {
        let exe = std::env::current_exe().expect("current_exe");
        let status = Command::new(exe)
            .args(["--exact", "net::helper_client::tests::vmm_client_96fd_burst_child", "--nocapture"])
            .env(CHILD_ENV, "1")
            .status()
            .expect("spawn isolated FD-count child");
        assert!(status.success(), "net client 96-FD zero-leak child failed: {status}");
    }

    #[test]
    fn vmm_client_96fd_burst_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let pipe = PipePair::new().expect("PipePair::new");

        // 1. Surviving VMM-side receiver absorbs >64-FD bursts (96 and 250 FDs, up to XNU's
        //    per-message SCM_RIGHTS burst limit) without MSG_CTRUNC and closes every descriptor
        //    (open_fd_count returns to exact baseline).
        let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
        let baseline = open_fd_count();
        let reply_bytes = NetHelperRep::ok(NET_REQ_PING, 1, 0).to_bytes();
        let mut dst = [0u8; NET_SUP_MSG_BYTES];
        for count in [96usize, 96, 250] {
            send_burst_fds(tx.as_raw_fd(), &reply_bytes, pipe.read_fd(), count).expect("send burst FDs");
            let err = recv_msg_with_fds_client(rx.as_raw_fd(), &mut dst, 0)
                .expect_err("oversized FD burst must be rejected as FD-budget overflow");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                open_fd_count(),
                baseline,
                "open FD count must return to baseline after rejecting {count}-FD burst"
            );
        }
        drop((tx, rx));

        // 2. NetHelperClient closes its helper socket and sets disconnected=true immediately
        //    on an adversarial 96-FD reply, leaving zero leaked FDs.
        let (client_sock, mut peer) = UnixStream::pair().expect("UnixStream::pair");
        set_nonblock(client_sock.as_raw_fd()).unwrap();
        let mut client =
            NetHelperClient { sock: Some(OwnedFd::from(client_sock)), next_seq: 1, disconnected: false };
        let before_rpc_fds = open_fd_count();

        // Pre-stage a malicious 96-FD reply on the helper side before calling ping().
        send_burst_fds(peer.as_raw_fd(), &reply_bytes, pipe.read_fd(), 96).expect("stage 96-FD reply");
        let err = client.ping().expect_err("ping must reject 96-FD reply");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(client.is_disconnected(), "client must mark disconnected=true");
        assert!(client.sock.is_none(), "client must close helper socket immediately");
        assert_eq!(
            open_fd_count(),
            before_rpc_fds - 1,
            "open FD count must drop by exactly 1 (closed helper socket) with zero leaked FDs"
        );

        // Drain the client's PING request and confirm peer immediately observes EOF.
        let mut req_buf = [0u8; NET_SUP_MSG_BYTES];
        peer.read_exact(&mut req_buf).unwrap();
        let mut eof = [0u8; 1];
        assert_eq!(peer.read(&mut eof).unwrap(), 0, "peer must observe immediate EOF on disconnect");

        // Subsequent RPC fails immediately with BrokenPipe without touching any socket.
        let err2 = client.ping().expect_err("disconnected client must refuse further RPCs");
        assert_eq!(err2.kind(), io::ErrorKind::BrokenPipe);
    }
}
