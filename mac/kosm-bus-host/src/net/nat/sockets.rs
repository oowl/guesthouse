// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unprivileged non-blocking BSD socket creation, configuration, and datagram I/O helpers.

use crate::net::reach::OutboundInterface;
use crate::shm::{c_path, set_cloexec, set_nonblock, set_nosigpipe, verify_peer_uid};
use std::io;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Host BSD socket SO_SNDBUF / SO_RCVBUF hint (1 MiB).
const HOST_SOCK_BUF_BYTES: libc::c_int = 1024 * 1024;

pub(super) enum TcpTarget {
    V4(Ipv4Addr, u16),
    V6(Ipv6Addr, u16),
    Unix(PathBuf),
}

pub(super) fn configure_tcp_stream_fd(fd: RawFd) -> io::Result<()> {
    set_cloexec(fd)?;
    set_nonblock(fd)?;
    set_nosigpipe(fd)?;
    let one: libc::c_int = 1;
    // SAFETY: `fd` is a valid TCP socket; `one` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_NODELAY,
            (&one as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&HOST_SOCK_BUF_BYTES as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&HOST_SOCK_BUF_BYTES as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok(())
}

/// Every socket that sends a guest's traffic to a network is opened here. With an `only_through` it's
/// bound to that interface before anyone gets to see it, and closed if it can't be.
fn open_outbound(
    domain: libc::c_int,
    kind: libc::c_int,
    protocol: libc::c_int,
    only_through: Option<&OutboundInterface>,
) -> io::Result<OwnedFd> {
    // SAFETY: `socket` takes only scalar arguments.
    let raw = unsafe { libc::socket(domain, kind, protocol) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if let Some(interface) = only_through {
        interface.bind(fd.as_raw_fd())?;
    }
    Ok(fd)
}

pub(super) fn open_tcp_client(
    target: TcpTarget,
    only_through: Option<&OutboundInterface>,
) -> io::Result<(OwnedFd, bool)> {
    match target {
        TcpTarget::V4(ip, port) => {
            let fd = open_outbound(libc::AF_INET, libc::SOCK_STREAM, 0, only_through)?;
            configure_tcp_stream_fd(fd.as_raw_fd())?;

            // SAFETY: zeroed sockaddr_in is valid.
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin_len = size_of::<libc::sockaddr_in>() as u8;
            }
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = port.to_be();
            sa.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(ip.octets()) };

            // SAFETY: `sa` is initialized for `sizeof(sockaddr_in)` bytes.
            let rc = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in).cast(),
                    size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            };
            if rc == 0 {
                Ok((fd, false))
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINPROGRESS) { Ok((fd, true)) } else { Err(err) }
            }
        }
        TcpTarget::V6(ip, port) => {
            let fd = open_outbound(libc::AF_INET6, libc::SOCK_STREAM, 0, only_through)?;
            configure_tcp_stream_fd(fd.as_raw_fd())?;

            // SAFETY: zeroed sockaddr_in6 is valid.
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(target_os = "macos")]
            {
                sa.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
            }
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = port.to_be();
            sa.sin6_addr = libc::in6_addr { s6_addr: ip.octets() };

            // SAFETY: `sa` is initialized for `sizeof(sockaddr_in6)` bytes.
            let rc = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in6).cast(),
                    size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            };
            if rc == 0 {
                Ok((fd, false))
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINPROGRESS) { Ok((fd, true)) } else { Err(err) }
            }
        }
        TcpTarget::Unix(path) => open_unix_client(&path),
    }
}

fn open_unix_client(path: &Path) -> io::Result<(OwnedFd, bool)> {
    // SAFETY: `geteuid` has no preconditions and never fails.
    let my_uid = unsafe { libc::geteuid() };
    open_unix_client_with_expected_uid(path, my_uid)
}

pub(super) fn open_unix_client_with_expected_uid(
    path: &Path,
    expected_uid: libc::uid_t,
) -> io::Result<(OwnedFd, bool)> {
    let _ = c_path(path)?; // validate no interior NUL
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed sockaddr_un is valid.
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= sa.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unix path length invalid"));
    }

    // SAFETY: creating an AF_UNIX SOCK_STREAM socket.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(fd.as_raw_fd())?;
    set_nonblock(fd.as_raw_fd())?;
    set_nosigpipe(fd.as_raw_fd())?;

    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in sa.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        sa.sun_len = addr_len as u8;
    }

    // SAFETY: `sa` is valid for `addr_len` bytes.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), (&sa as *const libc::sockaddr_un).cast(), addr_len) };
    if rc == 0 {
        // Enforce peer UID match immediately on synchronous connect completion;
        // mismatched FDs drop and close before returning.
        verify_peer_uid(fd.as_raw_fd(), expected_uid)?;
        Ok((fd, false))
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINPROGRESS) { Ok((fd, true)) } else { Err(err) }
    }
}

pub(super) fn open_tcp_listener(host_port: u16) -> io::Result<(OwnedFd, u16)> {
    // SAFETY: creating an AF_INET SOCK_STREAM listener.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(fd.as_raw_fd())?;
    set_nonblock(fd.as_raw_fd())?;
    set_nosigpipe(fd.as_raw_fd())?;

    let one: libc::c_int = 1;
    // SAFETY: `one` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }

    // SAFETY: zeroed sockaddr_in is valid.
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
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
            (&sa as *const libc::sockaddr_in).cast(),
            size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `fd` is a bound TCP socket.
    if unsafe { libc::listen(fd.as_raw_fd(), 128) } < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: All-zero bytes form a valid sockaddr_in for getsockname's output buffer.
    let mut bound: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `bound` is writable for `len` bytes.
    if unsafe { libc::getsockname(fd.as_raw_fd(), (&mut bound as *mut libc::sockaddr_in).cast(), &mut len) }
        < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((fd, u16::from_be(bound.sin_port)))
}

pub(super) fn open_udp_bound(host_port: u16) -> io::Result<(OwnedFd, u16)> {
    // SAFETY: creating an AF_INET SOCK_DGRAM socket.
    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_cloexec(fd.as_raw_fd())?;
    set_nonblock(fd.as_raw_fd())?;

    // SAFETY: zeroed sockaddr_in is valid.
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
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
            (&sa as *const libc::sockaddr_in).cast(),
            size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: All-zero bytes form a valid sockaddr_in for getsockname's output buffer.
    let mut bound: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `bound` is writable for `len` bytes.
    if unsafe { libc::getsockname(fd.as_raw_fd(), (&mut bound as *mut libc::sockaddr_in).cast(), &mut len) }
        < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((fd, u16::from_be(bound.sin_port)))
}

pub(super) fn open_udp_client(ipv6: bool, only_through: Option<&OutboundInterface>) -> io::Result<OwnedFd> {
    let domain = if ipv6 { libc::AF_INET6 } else { libc::AF_INET };
    let fd = open_outbound(domain, libc::SOCK_DGRAM, 0, only_through)?;
    set_cloexec(fd.as_raw_fd())?;
    set_nonblock(fd.as_raw_fd())?;
    Ok(fd)
}

pub(super) fn open_icmp_v4_dgram(only_through: Option<&OutboundInterface>) -> io::Result<OwnedFd> {
    // macOS supports unprivileged SOCK_DGRAM IPPROTO_ICMP sockets without root/entitlements.
    let fd = open_outbound(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP, only_through)?;
    set_cloexec(fd.as_raw_fd())?;
    set_nonblock(fd.as_raw_fd())?;
    Ok(fd)
}

pub(super) fn sendto_addr(fd: RawFd, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
    let rc = match addr {
        SocketAddr::V4(v4) => {
            // SAFETY: zeroed sockaddr_in is valid.
            let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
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
                    crate::shm::SEND_FLAGS,
                    (&sa as *const libc::sockaddr_in).cast(),
                    size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            // SAFETY: zeroed sockaddr_in6 is valid.
            let mut sa: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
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
                    crate::shm::SEND_FLAGS,
                    (&sa as *const libc::sockaddr_in6).cast(),
                    size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc as usize) }
}

pub(super) fn recvfrom_addr(fd: RawFd, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    // SAFETY: zeroed sockaddr_storage is valid output buffer for `recvfrom`.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut slen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    loop {
        // SAFETY: `buf` and `storage` are valid writable buffers.
        let n = unsafe {
            libc::recvfrom(
                fd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                &mut slen,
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
                let sin =
                    unsafe { &*(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                SocketAddr::new(IpAddr::V4(ip), u16::from_be(sin.sin_port))
            }
            libc::AF_INET6 => {
                // SAFETY: `ss_family == AF_INET6`, storage holds a valid `sockaddr_in6`.
                let sin6 =
                    unsafe { &*(&storage as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>() };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                SocketAddr::new(IpAddr::V6(ip), u16::from_be(sin6.sin6_port))
            }
            _ => return None,
        };
        return Some((n as usize, sa));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn guestfwd_open_unix_client_enforces_peer_uid() {
        let dir = PathBuf::from(format!("/tmp/knet_uid_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("peer.sock");
        let _listener = UnixListener::bind(&sock).unwrap();

        // Matching effective UID succeeds.
        let (fd, connecting) = open_unix_client(&sock).expect("matching euid must succeed");
        assert!(!connecting);
        drop(fd);

        // Mismatched UID fails with PermissionDenied immediately when connect() returns 0.
        // SAFETY: `geteuid` has no preconditions.
        let wrong_uid = unsafe { libc::geteuid() }.wrapping_add(1);
        let err = open_unix_client_with_expected_uid(&sock, wrong_uid).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The interface a socket is bound to, by its number, or 0.
    #[cfg(target_os = "linux")]
    fn bound_to(fd: RawFd) -> libc::c_int {
        let mut index: libc::c_int = -1;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `index` is writable for `len` bytes.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                (&raw mut index).cast(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        index
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn every_socket_for_the_guest_is_bound_to_the_one_interface() {
        // SAFETY: the name is a NUL-terminated literal.
        let lo_index = unsafe { libc::if_nametoindex(c"lo".as_ptr()) } as libc::c_int;
        let lo = OutboundInterface::find("lo").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        for (held, expected) in [(Some(&lo), lo_index), (None, 0)] {
            let (tcp, _) = open_tcp_client(TcpTarget::V4(Ipv4Addr::LOCALHOST, port), held).unwrap();
            assert_eq!(bound_to(tcp.as_raw_fd()), expected);
            assert_eq!(bound_to(open_udp_client(false, held).unwrap().as_raw_fd()), expected);
            // A PC may have IPv6 or a user's own pings switched off, and nothing listens on `::1`.
            let tcp6 = open_outbound(libc::AF_INET6, libc::SOCK_STREAM, 0, held);
            for optional in
                [tcp6, open_udp_client(true, held), open_icmp_v4_dgram(held)].into_iter().flatten()
            {
                assert_eq!(bound_to(optional.as_raw_fd()), expected);
            }
        }
        assert!(listener.accept().is_ok(), "and what's on that interface is reached");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_bound_to_loopback_reaches_nothing_beyond_it() {
        let lo = OutboundInterface::find("lo").unwrap();
        // An address on the internet, and no listener needed: the packets never leave `lo`, so the
        // connection can only stay unanswered. Nothing may say it's connected.
        let outside = TcpTarget::V4(Ipv4Addr::new(9, 9, 9, 9), 53);
        let Ok((tcp, connecting)) = open_tcp_client(outside, Some(&lo)) else { return };
        assert!(connecting);
        let mut waited = libc::pollfd { fd: tcp.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: one entry, as said.
        let ready = unsafe { libc::poll(&raw mut waited, 1, 300) };
        assert!(ready == 0 || waited.revents & (libc::POLLERR | libc::POLLHUP) != 0, "{:#x}", waited.revents);
    }
}
