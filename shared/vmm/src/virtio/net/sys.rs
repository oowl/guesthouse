// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Low-level bounded `smoltcp` virtual Ethernet phy with reusable frame buffer pool,
//! tagged macOS `kqueue` wrapper, wake pipe, and non-blocking IPv4/IPv6/Unix/UDP/ICMPv6
//! BSD socket helpers for `virtio-net`.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::mem::{offset_of, size_of};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kosm_bus_host::net::egress;
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant as SmolInstant;

pub(super) const MAX_RX_FROM_GUEST_FRAMES: usize = 256;
pub(super) const MAX_RX_FROM_GUEST_BYTES: usize = 2 * 1024 * 1024;
pub(super) const MAX_TX_TO_GUEST_FRAMES: usize = 512;
pub(super) const MAX_TX_TO_GUEST_BYTES: usize = 2 * 1024 * 1024;

/// Maximum recycled Ethernet frame buffers per queue pool.
const BUF_POOL_CAP: usize = 128;
/// Largest frame buffer retained in the pool (larger buffers are freed on drop).
const BUF_POOL_MAX_ELEM_CAP: usize = 65_568;
/// Host BSD socket SO_SNDBUF / SO_RCVBUF hint matching 256 KiB smoltcp TCP buffers.
const HOST_SOCK_BUF_BYTES: libc::c_int = 256 * 1024;

// ---------------------------------------------------------------------------
// kqueue Event Tag Encoding (high 8 bits = kind, low 56 bits = id)
// ---------------------------------------------------------------------------

const TAG_SHIFT: usize = 56;
const TAG_MASK: usize = (1usize << TAG_SHIFT) - 1;

pub(super) const TAG_WAKE: usize = 1;
pub(super) const TAG_HOSTFWD_TCP: usize = 2;
pub(super) const TAG_HOSTFWD_UDP: usize = 3;
pub(super) const TAG_TCP_PROXY: usize = 4;
pub(super) const TAG_UDP_FLOW: usize = 5;
pub(super) const TAG_ICMP6_FLOW: usize = 6;

#[inline]
pub(super) const fn make_tag(kind: usize, id: usize) -> usize {
    (kind << TAG_SHIFT) | (id & TAG_MASK)
}

#[inline]
pub(super) const fn split_tag(tag: usize) -> (usize, usize) {
    (tag >> TAG_SHIFT, tag & TAG_MASK)
}

/// Read the first usable IPv4 nameserver from `/etc/resolv.conf` (fallback `1.1.1.1:53`).
pub(super) fn resolve_host_dns_server() -> SocketAddrV4 {
    egress::discover_upstream_dns_v4()
}

/// Enable `SO_NOSIGPIPE` on a BSD socket descriptor (macOS).
pub(super) fn set_sock_nosigpipe(fd: RawFd) {
    #[cfg(target_os = "macos")]
    unsafe {
        let one: libc::c_int = 1;
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const one).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

pub(super) fn set_sock_buf_sizes(fd: RawFd) {
    let size = HOST_SOCK_BUF_BYTES;
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

// ---------------------------------------------------------------------------
// Bounded Frame Queue (with Reusable Buffer Pool) & smoltcp Virtual Ethernet Phy
// ---------------------------------------------------------------------------

pub(super) struct BoundedFrameQueue {
    frames: VecDeque<Vec<u8>>,
    pool: Vec<Vec<u8>>,
    bytes: usize,
    max_frames: usize,
    max_bytes: usize,
    dropped: u64,
}

impl BoundedFrameQueue {
    fn new(max_frames: usize, max_bytes: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(64.min(max_frames)),
            pool: Vec::with_capacity(BUF_POOL_CAP),
            bytes: 0,
            max_frames,
            max_bytes,
            dropped: 0,
        }
    }

    pub(super) fn take_buf(&mut self, len: usize) -> Vec<u8> {
        let mut buf = self.pool.pop().unwrap_or_else(|| Vec::with_capacity(len.max(1536)));
        buf.clear();
        buf.resize(len, 0);
        buf
    }

    pub(super) fn recycle(&mut self, mut buf: Vec<u8>) {
        if self.pool.len() < BUF_POOL_CAP && buf.capacity() > 0 && buf.capacity() <= BUF_POOL_MAX_ELEM_CAP {
            buf.clear();
            self.pool.push(buf);
        }
    }

    pub(super) fn push(&mut self, frame: Vec<u8>) -> bool {
        let len = frame.len();
        if self.frames.len() >= self.max_frames || self.bytes.saturating_add(len) > self.max_bytes {
            self.dropped = self.dropped.saturating_add(1);
            self.recycle(frame);
            return false;
        }
        self.bytes += len;
        self.frames.push_back(frame);
        true
    }

    pub(super) fn push_slice(&mut self, slice: &[u8]) -> bool {
        let len = slice.len();
        if self.frames.len() >= self.max_frames || self.bytes.saturating_add(len) > self.max_bytes {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        let mut buf = self.pool.pop().unwrap_or_else(|| Vec::with_capacity(len.max(1536)));
        buf.clear();
        buf.extend_from_slice(slice);
        self.bytes += len;
        self.frames.push_back(buf);
        true
    }

    pub(super) fn pop(&mut self) -> Option<Vec<u8>> {
        let frame = self.frames.pop_front()?;
        self.bytes = self.bytes.saturating_sub(frame.len());
        Some(frame)
    }

    pub(super) fn drain_all(&mut self) -> Vec<Vec<u8>> {
        self.bytes = 0;
        self.frames.drain(..).collect()
    }

    pub(super) fn clear(&mut self) {
        self.bytes = 0;
        while let Some(buf) = self.frames.pop_front() {
            self.recycle(buf);
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.frames.len()
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    #[inline]
    pub(super) fn is_full(&self) -> bool {
        self.frames.len() >= self.max_frames || self.bytes >= self.max_bytes
    }

    #[inline]
    pub(super) fn dropped(&self) -> u64 {
        self.dropped
    }

    #[inline]
    pub(super) fn record_drop(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }
}

pub(super) struct VirtioPhy {
    mtu: usize,
    current_rx: Vec<u8>,
    pub(super) rx_from_guest: BoundedFrameQueue,
    pub(super) tx_to_guest: BoundedFrameQueue,
}

impl VirtioPhy {
    pub(super) fn new(mtu: u16) -> Self {
        Self {
            mtu: usize::from(mtu) + 14,
            current_rx: Vec::new(),
            rx_from_guest: BoundedFrameQueue::new(MAX_RX_FROM_GUEST_FRAMES, MAX_RX_FROM_GUEST_BYTES),
            tx_to_guest: BoundedFrameQueue::new(MAX_TX_TO_GUEST_FRAMES, MAX_TX_TO_GUEST_BYTES),
        }
    }
}

pub(super) struct VecRxToken<'a>(&'a [u8]);

impl RxToken for VecRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.0)
    }
}

pub(super) struct VecTxToken<'a>(&'a mut BoundedFrameQueue);

impl TxToken for VecTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = self.0.take_buf(len);
        let res = f(&mut buf);
        let _ = self.0.push(buf);
        res
    }
}

impl Device for VirtioPhy {
    type RxToken<'a> = VecRxToken<'a>;
    type TxToken<'a> = VecTxToken<'a>;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_from_guest.pop()?;
        let old = std::mem::replace(&mut self.current_rx, pkt);
        self.rx_from_guest.recycle(old);
        Some((VecRxToken(&self.current_rx), VecTxToken(&mut self.tx_to_guest)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        if self.tx_to_guest.is_full() {
            self.tx_to_guest.record_drop();
            return None;
        }
        Some(VecTxToken(&mut self.tx_to_guest))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu;
        caps
    }
}

// ---------------------------------------------------------------------------
// Tagged kqueue Wrapper (macOS)
// ---------------------------------------------------------------------------

pub(super) struct KqueueFd(OwnedFd);

impl KqueueFd {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no pointers and returns a new fd or -1.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly created kqueue descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let _ = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        Ok(Self(owned))
    }

    pub(super) fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub(super) fn add_tagged(&self, fd: RawFd, filter: i16, flags: u16, tag: usize) {
        let ev = libc::kevent {
            ident: fd as usize,
            filter,
            flags: libc::EV_ADD | flags,
            fflags: 0,
            data: 0,
            udata: tag as *mut libc::c_void,
        };
        // SAFETY: single valid kevent entry, no output buffer.
        unsafe {
            libc::kevent(self.raw(), &ev, 1, core::ptr::null_mut(), 0, core::ptr::null());
        }
    }

    pub(super) fn del(&self, fd: RawFd, filter: i16) {
        let ev = libc::kevent {
            ident: fd as usize,
            filter,
            flags: libc::EV_DELETE,
            fflags: 0,
            data: 0,
            udata: core::ptr::null_mut(),
        };
        // SAFETY: single valid kevent delete entry.
        unsafe {
            libc::kevent(self.raw(), &ev, 1, core::ptr::null_mut(), 0, core::ptr::null());
        }
    }

    pub(super) fn wait(&self, events: &mut [libc::kevent], timeout: Option<Duration>) -> usize {
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: d.as_secs().min(i64::MAX as u64) as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        });
        let ts_ptr = match &ts {
            Some(t) => t as *const libc::timespec,
            None => core::ptr::null(),
        };
        // SAFETY: `events` is a valid writable array and `ts_ptr` is either NULL or a valid timespec.
        let n = unsafe {
            libc::kevent(
                self.raw(),
                core::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as libc::c_int,
                ts_ptr,
            )
        };
        if n < 0 { 0 } else { n as usize }
    }
}

pub(super) struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
    notified: AtomicBool,
}

impl WakePipe {
    pub(super) fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-int array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both fds were returned by `pipe()`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        #[cfg(target_os = "macos")]
        unsafe {
            let _ = libc::fcntl(write_fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1);
        }
        Ok(Self { read_fd, write_fd, notified: AtomicBool::new(false) })
    }

    pub(super) fn read_raw(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    pub(super) fn wake(&self) {
        if !self.notified.swap(true, Ordering::AcqRel) {
            let byte = [1u8; 1];
            // SAFETY: non-blocking write of 1 byte to owned pipe end.
            let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        }
    }

    pub(super) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: non-blocking read into valid stack buffer.
            let n = unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
        // Clear `notified` AFTER draining the pipe with SeqCst ordering so any concurrent
        // `wake()` either sees `false` and writes a fresh byte, or already updated state
        // visible to the caller's post-drain check.
        self.notified.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Host Stream (TCP or Unix Domain Socket) & Non-Blocking Socket Builders
// ---------------------------------------------------------------------------

pub(super) enum HostStream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl HostStream {
    pub(super) fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(s) => s.as_raw_fd(),
            Self::Unix(s) => s.as_raw_fd(),
        }
    }

    pub(super) fn is_unix(&self) -> bool {
        matches!(self, Self::Unix(_))
    }

    pub(super) fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }

    pub(super) fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    pub(super) fn shutdown_write(&self) {
        match self {
            Self::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Write);
            }
            Self::Unix(s) => {
                let _ = s.shutdown(Shutdown::Write);
            }
        }
    }
}

pub(super) enum ConnectStatus {
    Pending,
    Connected,
    Failed,
}

fn configure_nonblock_tcp_fd(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let one: libc::c_int = 1;
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&raw const one).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    set_sock_nosigpipe(fd);
    set_sock_buf_sizes(fd);
}

pub(super) fn connect_nonblocking_ipv4(ip: Ipv4Addr, port: u16) -> io::Result<(HostStream, bool)> {
    // SAFETY: creating a standard IPv4 TCP socket.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created socket descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    configure_nonblock_tcp_fd(owned.as_raw_fd());

    let mut addr: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        addr.sin_len = size_of::<libc::sockaddr_in>() as u8;
    }
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = port.to_be();
    addr.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(ip.octets()) };

    // SAFETY: `addr` is a properly initialized IPv4 sockaddr_in.
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    let connecting = if rc == 0 {
        false
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINPROGRESS) { true } else { return Err(err) }
    };

    Ok((HostStream::Tcp(TcpStream::from(owned)), connecting))
}

pub(super) fn connect_nonblocking_ipv6(ip: Ipv6Addr, port: u16) -> io::Result<(HostStream, bool)> {
    // SAFETY: creating a standard IPv6 TCP socket.
    let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created socket descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    configure_nonblock_tcp_fd(owned.as_raw_fd());

    let mut addr: libc::sockaddr_in6 = unsafe { core::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        addr.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
    }
    addr.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    addr.sin6_port = port.to_be();
    addr.sin6_addr = libc::in6_addr { s6_addr: ip.octets() };

    // SAFETY: `addr` is a properly initialized IPv6 sockaddr_in6.
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        )
    };
    let connecting = if rc == 0 {
        false
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINPROGRESS) { true } else { return Err(err) }
    };

    Ok((HostStream::Tcp(TcpStream::from(owned)), connecting))
}

/// Verifies that the peer of a connected Unix domain socket belongs to the same effective UID
/// as the current VMM process (`getpeereid() == geteuid()`).
pub(super) fn verify_unix_peer_uid(fd: RawFd) -> bool {
    crate::os::verify_peer_euid(fd).is_ok()
}

pub(super) fn connect_nonblocking_unix(path: &Path) -> io::Result<(HostStream, bool)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed sockaddr_un is valid.
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid unix socket path"));
    }

    // SAFETY: creating an AF_UNIX SOCK_STREAM socket.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created socket descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    unsafe {
        let flags = libc::fcntl(owned.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    set_sock_nosigpipe(owned.as_raw_fd());
    set_sock_buf_sizes(owned.as_raw_fd());

    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        addr.sun_len = addr_len as u8;
    }

    // SAFETY: `addr` is initialized for `addr_len` bytes.
    let rc =
        unsafe { libc::connect(owned.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
    let connecting = if rc == 0 {
        if !verify_unix_peer_uid(owned.as_raw_fd()) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unix socket peer UID mismatch"));
        }
        false
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINPROGRESS) { true } else { return Err(err) }
    };

    Ok((HostStream::Unix(UnixStream::from(owned)), connecting))
}

pub(super) fn check_connect_status(fd: RawFd, is_unix: bool) -> ConnectStatus {
    let mut err: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `err` and `len` are valid writable locals.
    let rc =
        unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut err).cast(), &mut len) };
    if rc != 0 {
        return ConnectStatus::Failed;
    }
    match err {
        0 => {
            let mut peer: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
            let mut plen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            let prc = unsafe { libc::getpeername(fd, (&raw mut peer).cast::<libc::sockaddr>(), &mut plen) };
            if prc == 0 {
                if is_unix && !verify_unix_peer_uid(fd) {
                    ConnectStatus::Failed
                } else {
                    ConnectStatus::Connected
                }
            } else {
                let pe = io::Error::last_os_error().raw_os_error();
                if pe == Some(libc::ENOTCONN) { ConnectStatus::Pending } else { ConnectStatus::Failed }
            }
        }
        libc::EINPROGRESS => ConnectStatus::Pending,
        _ => ConnectStatus::Failed,
    }
}

/// Bind `127.0.0.1:<host_port>` as non-blocking UDP WITHOUT `SO_REUSEADDR`.
pub(super) fn open_udp_bound(host_port: u16) -> io::Result<(OwnedFd, u16)> {
    // SAFETY: creating an AF_INET SOCK_DGRAM socket.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let mut sa: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
    }
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_port = host_port.to_be();
    sa.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()) };

    // SAFETY: `sa` is initialized for `sizeof(sockaddr_in)` bytes.
    if unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const sa).cast::<libc::sockaddr>(),
            size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }

    let mut bound: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `bound` is writable for `len` bytes.
    if unsafe { libc::getsockname(fd.as_raw_fd(), (&raw mut bound).cast::<libc::sockaddr>(), &mut len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((fd, u16::from_be(bound.sin_port)))
}

pub(super) fn open_udp_client(ipv6: bool) -> io::Result<OwnedFd> {
    let domain = if ipv6 { libc::AF_INET6 } else { libc::AF_INET };
    // SAFETY: creating a UDP socket.
    let raw = unsafe { libc::socket(domain, libc::SOCK_DGRAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok(fd)
}

pub(super) fn open_icmp6_dgram() -> io::Result<OwnedFd> {
    // macOS supports unprivileged SOCK_DGRAM IPPROTO_ICMPV6 sockets without root/entitlements.
    // SAFETY: creating an unprivileged ICMPv6 datagram socket.
    let raw = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, libc::IPPROTO_ICMPV6) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok(fd)
}

pub(super) fn sendto_addr(fd: RawFd, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
    let rc = match addr {
        SocketAddr::V4(v4) => {
            let mut sa: libc::sockaddr_in = unsafe { core::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
            }
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) };
            // SAFETY: `data` and `sa` are valid.
            unsafe {
                libc::sendto(
                    fd,
                    data.as_ptr().cast(),
                    data.len(),
                    0,
                    (&raw const sa).cast::<libc::sockaddr>(),
                    size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let mut sa: libc::sockaddr_in6 = unsafe { core::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
            }
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_addr = libc::in6_addr { s6_addr: v6.ip().octets() };
            // SAFETY: `data` and `sa` are valid.
            unsafe {
                libc::sendto(
                    fd,
                    data.as_ptr().cast(),
                    data.len(),
                    0,
                    (&raw const sa).cast::<libc::sockaddr>(),
                    size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc as usize) }
}

pub(super) fn recvfrom_addr(fd: RawFd, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    let mut storage: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
    let mut slen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    loop {
        // SAFETY: `buf` and `storage` are valid writable buffers.
        let n = unsafe {
            libc::recvfrom(
                fd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                (&raw mut storage).cast::<libc::sockaddr>(),
                &raw mut slen,
            )
        };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return None;
        }
        let sa = match i32::from(storage.ss_family) {
            libc::AF_INET => {
                // SAFETY: `ss_family == AF_INET`, storage holds a valid `sockaddr_in`.
                let sin = unsafe { &*(&raw const storage).cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                SocketAddr::new(IpAddr::V4(ip), u16::from_be(sin.sin_port))
            }
            libc::AF_INET6 => {
                // SAFETY: `ss_family == AF_INET6`, storage holds a valid `sockaddr_in6`.
                let sin6 = unsafe { &*(&raw const storage).cast::<libc::sockaddr_in6>() };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                SocketAddr::new(IpAddr::V6(ip), u16::from_be(sin6.sin6_port))
            }
            _ => return None,
        };
        return Some((n as usize, sa));
    }
}

#[cfg(test)]
pub(super) fn socket_local_v4(fd: RawFd) -> Option<SocketAddrV4> {
    let mut sa: libc::sockaddr_in = unsafe { core::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `sa` is writable for `len` bytes.
    if unsafe { libc::getsockname(fd, (&raw mut sa).cast::<libc::sockaddr>(), &mut len) } < 0 {
        return None;
    }
    let ip = Ipv4Addr::from(sa.sin_addr.s_addr.to_ne_bytes());
    Some(SocketAddrV4::new(ip, u16::from_be(sa.sin_port)))
}
