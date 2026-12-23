// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Nonblocking Linux TAP with optional virtio-net packet headers.

use super::BridgedBackend;
use super::bridged::complete_partial_checksum;
use crate::shm::{set_cloexec, set_nonblock};
use guesthouse_kosm_bus_proto::{KOSM_NET_MAX_MTU, KOSM_NET_MIN_MTU};
use std::fs::{File, OpenOptions};
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

const TAP_FLAGS: i32 = libc::IFF_TAP | libc::IFF_NO_PI;
const MAX_HEADER: usize = 12;
const VIRTIO_NET_HDR_F_NEEDS_CSUM: u8 = 1;

/// A single TAP queue. The kernel signals incoming frames directly on its fd.
pub struct TapBridgedBackend {
    file: File,
    mtu: u32,
    header_len: usize,
}

impl TapBridgedBackend {
    /// Adopt an already attached queue, including bridge-helper queues using IFF_VNET_HDR.
    pub fn from_raw_fd(fd: OwnedFd, mtu: usize) -> io::Result<Self> {
        if !(KOSM_NET_MIN_MTU as usize..=KOSM_NET_MAX_MTU as usize).contains(&mtu) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid TAP MTU"));
        }
        let raw = fd.as_raw_fd();
        set_cloexec(raw)?;
        set_nonblock(raw)?;
        // SAFETY: ifreq is an output buffer for TUNGETIFF.
        let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
        let header_len = if unsafe { libc::ioctl(raw, libc::TUNGETIFF, &mut req) } < 0 {
            let err = io::Error::last_os_error();
            // A packet socket can stand in for a headerless TAP. Reject streams
            // and other descriptors that do not preserve packet boundaries.
            if err.raw_os_error() != Some(libc::ENOTTY) {
                return Err(err);
            }
            let mut ty: libc::c_int = 0;
            let mut len = size_of_val(&ty) as libc::socklen_t;
            // SAFETY: SO_TYPE writes one int to ty.
            if unsafe {
                libc::getsockopt(raw, libc::SOL_SOCKET, libc::SO_TYPE, (&raw mut ty).cast(), &mut len)
            } < 0
                || !matches!(ty, libc::SOCK_DGRAM | libc::SOCK_SEQPACKET)
            {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected TAP or packet socket"));
            }
            0
        } else {
            // SAFETY: successful TUNGETIFF populates ifru_flags.
            let flags = i32::from(unsafe { req.ifr_ifru.ifru_flags });
            if flags & TAP_FLAGS != TAP_FLAGS {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected IFF_TAP | IFF_NO_PI"));
            }
            if flags & libc::IFF_VNET_HDR == 0 {
                0
            } else {
                let mut len: libc::c_int = 0;
                // SAFETY: TUNGETVNETHDRSZ writes one int to len.
                if unsafe { libc::ioctl(raw, libc::TUNGETVNETHDRSZ, &mut len) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                if !matches!(len, 10 | 12) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported virtio-net header size",
                    ));
                }
                // The guest RX ring expects individual Ethernet frames, not GSO packets.
                // SAFETY: TUNSETOFFLOAD takes an integer feature mask by value.
                if unsafe { libc::ioctl(raw, libc::TUNSETOFFLOAD, 0 as libc::c_ulong) } < 0 {
                    let err = io::Error::last_os_error();
                    if !matches!(err.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP)) {
                        return Err(err);
                    }
                }
                len as usize
            }
        };
        Ok(Self { file: fd.into(), mtu: mtu as u32, header_len })
    }

    /// Open or attach to a named TAP. Network configuration and bridge membership
    /// are managed by the caller.
    pub fn open_interface(ifname: &str, mtu: usize) -> io::Result<Self> {
        if ifname.is_empty() || ifname.len() >= libc::IFNAMSIZ || ifname.as_bytes().contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid TAP interface name"));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/net/tun")?;
        // SAFETY: zeroing ifreq initializes unused bytes and NUL terminates ifr_name.
        let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in req.ifr_name.iter_mut().zip(ifname.bytes()) {
            *dst = src as libc::c_char;
        }
        req.ifr_ifru.ifru_flags = TAP_FLAGS as libc::c_short;
        // SAFETY: req has a valid name and TAP flags, and is writable for the kernel response.
        if unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &mut req) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::from_raw_fd(file.into(), mtu)
    }
}

impl BridgedBackend for TapBridgedBackend {
    fn wake_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    // Reading the frame consumes the readiness notification.
    fn drain_wake(&self) {}

    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let max_len = self.max_packet_size().min(buf.len());
        let mut header = [0; MAX_HEADER];
        let mut guard = [0u8; 1];
        let mut slices = [
            IoSliceMut::new(&mut header[..self.header_len]),
            IoSliceMut::new(&mut buf[..max_len]),
            IoSliceMut::new(&mut guard),
        ];
        let len = loop {
            match self.file.read_vectored(&mut slices) {
                Ok(n) if n > self.header_len => break n - self.header_len,
                Ok(_) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "empty or truncated TAP packet"));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        };
        // Both supported virtio-net headers have the same first ten bytes. A
        // headerless queue leaves the zero-initialized flags and gso_type clear.
        // The extra guard byte ensures oversized frames are rejected rather than
        // silently truncated (and checksummed as truncated bytes).
        if header[1] != 0 || len > max_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected GSO or oversized TAP frame"));
        }
        if header[0] & VIRTIO_NET_HDR_F_NEEDS_CSUM != 0 {
            let start = u16::from_le_bytes([header[6], header[7]]);
            let offset = u16::from_le_bytes([header[8], header[9]]);
            complete_partial_checksum(&mut buf[..len], start, offset)?;
        }
        Ok(Some(len))
    }

    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
        // The common engine segments frames and completes checksums in software.
        let slices = [IoSlice::new(&[0; MAX_HEADER][..self.header_len]), IoSlice::new(frame)];
        loop {
            match self.file.write_vectored(&slices) {
                Ok(n) if n == self.header_len + frame.len() => return Ok(()),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::WriteZero, "short TAP packet write")),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn max_packet_size(&self) -> usize {
        // Allow Ethernet and two VLAN tags.
        self.mtu as usize + 22
    }
    fn mtu(&self) -> u32 {
        self.mtu
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn preopened_tap_replaces_nat_without_an_interface_name() {
        use crate::net::NetHelperFrameBridge;
        use crate::net::helper_test_support::{TempDir, wait_until};
        use crate::{BoundNetHelper, NetConfig, NetHelperConfig};
        use std::sync::Arc;
        use std::time::Duration;

        let dir = TempDir::new("tap_helper");
        let socket_path = dir.path().join("net-sup.sock");
        let (fd, peer) = UnixDatagram::pair().unwrap();
        let timeout = Duration::from_secs(2);
        peer.set_read_timeout(Some(timeout)).unwrap();
        let helper = BoundNetHelper::bind_with_tap(
            NetHelperConfig {
                socket_path: socket_path.clone(),
                net: NetConfig { num_queues: 1, ..NetConfig::default() },
                bridge_interface: None,
            },
            fd.into(),
        )
        .unwrap();
        assert!(helper.is_bridged());
        let stop = helper.stop_handle();
        let worker = std::thread::spawn(move || helper.run());
        let bridge = NetHelperFrameBridge::connect(
            dir.path(),
            &socket_path,
            [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
            1500,
            false,
            Arc::new(|| {}),
        )
        .unwrap();

        let mut buf = [0; 128];
        assert!(bridge.send_frame(&[0x5a; 64]));
        let n = peer.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[0x5a; 64]);
        peer.send(&[0x34; 80]).unwrap();
        wait_until("TAP frame on the guest ring", timeout, || bridge.has_rx_frames());
        let mut rx = Vec::new();
        assert!(bridge.recv_frame(&mut rx));
        assert_eq!(rx, [0x34; 80]);
        drop(bridge);
        stop.stop();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn tap_rejects_streams_and_invalid_configuration() {
        let (stream, _) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(TapBridgedBackend::from_raw_fd(stream.into(), 1500).is_err());
        let (socket, _) = UnixDatagram::pair().unwrap();
        assert!(TapBridgedBackend::from_raw_fd(socket.into(), usize::MAX).is_err());
        for name in ["", "tap\0alias", "0123456789abcdef"] {
            assert!(TapBridgedBackend::open_interface(name, 1500).is_err());
        }
    }

    fn vnet_packet(header_len: usize, start: u16, offset: u16, frame: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; header_len];
        packet[0] = VIRTIO_NET_HDR_F_NEEDS_CSUM;
        packet[6..8].copy_from_slice(&start.to_le_bytes());
        packet[8..10].copy_from_slice(&offset.to_le_bytes());
        packet.extend_from_slice(frame);
        packet
    }

    #[test]
    fn tap_completes_partial_tcp_and_udp_checksums() {
        use crate::net::bridged::complete_l3_l4_checksums;
        use crate::net::dhcp_dns::{ETH_HLEN, ETH_P_IP, IPPROTO_TCP, IPPROTO_UDP};

        // These include the folded IPv4 pseudo-header sum for 192.168.10.1 -> .42.
        // The last UDP payload produces a zero checksum, encoded as 0xffff.
        let tcp = b"\x00\x16\xc0\x00\0\0\0\x01\0\0\0\0\x50\x12\xa0\x00\x95\x9b\0\0hello";
        let udp = b"\x00\x43\x00\x44\x00\x0d\x95\x9ahello";
        let zero = b"\x00\x43\x00\x44\x00\x0a\x95\x97\x69\xd7";
        for header_len in [10, 12] {
            let (fd, peer) = UnixDatagram::pair().unwrap();
            let mut tap = TapBridgedBackend::from_raw_fd(fd.into(), 1500).unwrap();
            tap.header_len = header_len;
            for (proto, segment, offset, expected) in [
                (IPPROTO_TCP, tcp.as_slice(), 16, 0x7667u16),
                (IPPROTO_UDP, udp.as_slice(), 6, 0x25ff),
                (IPPROTO_UDP, zero.as_slice(), 6, 0xffff),
            ] {
                let start = ETH_HLEN + 20;
                let mut frame = vec![0u8; start];
                frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
                let ip = &mut frame[ETH_HLEN..];
                ip[0] = 0x45;
                ip[2..4].copy_from_slice(&(20 + segment.len() as u16).to_be_bytes());
                ip[8] = 64;
                ip[9] = proto;
                ip[12..20].copy_from_slice(&[192, 168, 10, 1, 192, 168, 10, 42]);
                frame.extend_from_slice(segment);
                complete_l3_l4_checksums(&mut frame);
                let mut partial = frame.clone();
                partial[start..].copy_from_slice(segment);
                peer.send(&vnet_packet(header_len, start as u16, offset, &partial)).unwrap();

                let mut buf = [0; 128];
                assert_eq!(tap.read_packet(&mut buf).unwrap(), Some(frame.len()));
                let at = start + usize::from(offset);
                assert_eq!(buf[at..at + 2], expected.to_be_bytes());
                assert_eq!(buf[..frame.len()], frame);
            }
        }
    }

    #[test]
    fn tap_rejects_out_of_bounds_partial_checksums() {
        for header_len in [10, 12] {
            let (fd, peer) = UnixDatagram::pair().unwrap();
            let mut tap = TapBridgedBackend::from_raw_fd(fd.into(), 1500).unwrap();
            tap.header_len = header_len;
            let mut buf = [0; 128];
            for (start, offset) in [(65, 0), (64, 0), (34, 29), (34, u16::MAX), (u16::MAX, u16::MAX)] {
                peer.send(&vnet_packet(header_len, start, offset, &[0x5a; 64])).unwrap();
                assert_eq!(tap.read_packet(&mut buf).unwrap_err().kind(), io::ErrorKind::InvalidData);
                assert_eq!(buf[..64], [0x5a; 64]);
            }
        }
    }

    #[test]
    fn tap_roundtrips_plain_and_virtio_frames() {
        for header_len in [0, 10, 12] {
            let (fd, peer) = UnixDatagram::pair().unwrap();
            let mut tap = TapBridgedBackend::from_raw_fd(fd.into(), 1500).unwrap();
            assert_eq!(tap.header_len, 0);
            assert_ne!(unsafe { libc::fcntl(tap.wake_fd(), libc::F_GETFL) } & libc::O_NONBLOCK, 0);
            assert_ne!(unsafe { libc::fcntl(tap.wake_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
            // Datagram sockets do not implement TUNGETVNETHDRSZ.
            tap.header_len = header_len;
            let mut buf = [0; 128];
            let frame = [0x5a; 64];
            assert_eq!(tap.read_packet(&mut buf).unwrap(), None);
            tap.write_packet(&frame).unwrap();
            let n = peer.recv(&mut buf).unwrap();
            assert_eq!(&buf[..header_len], vec![0; header_len]);
            assert_eq!(&buf[header_len..n], &frame);
            if header_len != 0 {
                buf[0] = 2; // VIRTIO_NET_HDR_F_DATA_VALID
            }
            peer.send(&buf[..n]).unwrap();
            assert_eq!(tap.read_packet(&mut buf).unwrap(), Some(frame.len()));
            assert_eq!(&buf[..frame.len()], &frame);
        }
    }

    #[test]
    fn tap_rejects_oversized_frame_against_mtu_9000() {
        const MTU: usize = 9000;
        const MAX_FRAME: usize = MTU + 22;
        const OVERSIZED_FRAME: usize = 10_000;

        for header_len in [0, 10, 12] {
            let (fd, peer) = UnixDatagram::pair().unwrap();
            let mut tap = TapBridgedBackend::from_raw_fd(fd.into(), MTU).unwrap();
            tap.header_len = header_len;
            assert_eq!(tap.max_packet_size(), MAX_FRAME);

            let pkt = if header_len == 0 {
                vec![0xab; OVERSIZED_FRAME]
            } else {
                // Request partial checksum completion so we verify it does not run
                // on a truncated 9,022-byte slice.
                vnet_packet(header_len, 34, 6, &[0xab; OVERSIZED_FRAME])
            };

            for buf_len in [MAX_FRAME, MAX_FRAME + 1] {
                peer.send(&pkt).unwrap();
                let mut buf = vec![0u8; buf_len];
                assert_eq!(tap.read_packet(&mut buf).unwrap_err().kind(), io::ErrorKind::InvalidData);
                if header_len != 0 {
                    assert_eq!(&buf[40..42], &[0xab, 0xab]);
                }
            }

            // A frame matching the exact MTU + 22 ceiling is still accepted.
            let exact = vec![0xcd; MAX_FRAME];
            let mut exact_pkt = vec![0u8; header_len];
            exact_pkt.extend_from_slice(&exact);
            peer.send(&exact_pkt).unwrap();
            let mut buf = vec![0u8; MAX_FRAME + 1];
            assert_eq!(tap.read_packet(&mut buf).unwrap(), Some(MAX_FRAME));
            assert_eq!(&buf[..MAX_FRAME], exact.as_slice());
        }
    }

    #[test]
    fn tap_max_mtu_matches_ring_limit_and_hello_validates_mtu() {
        use crate::net::NetHelperFrameBridge;
        use crate::net::helper_test_support::TempDir;
        use crate::net::ring::MAX_ACCEPT_FRAME_LEN;
        use crate::{BoundNetHelper, NetConfig, NetHelperConfig};
        use std::sync::Arc;

        let (fd, _peer) = UnixDatagram::pair().unwrap();
        let tap = TapBridgedBackend::from_raw_fd(fd.into(), KOSM_NET_MAX_MTU as usize).unwrap();
        assert_eq!(tap.max_packet_size(), MAX_ACCEPT_FRAME_LEN);

        // HELLO requesting an MTU larger than the configured TAP MTU must be rejected.
        let dir = TempDir::new("tap_mtu_mismatch");
        let socket_path = dir.path().join("net-sup.sock");
        let (tap_fd, _tap_peer) = UnixDatagram::pair().unwrap();
        let helper = BoundNetHelper::bind_with_tap(
            NetHelperConfig {
                socket_path: socket_path.clone(),
                net: NetConfig { num_queues: 1, mtu: 1500, ..NetConfig::default() },
                bridge_interface: None,
            },
            tap_fd.into(),
        )
        .unwrap();
        let stop = helper.stop_handle();
        let worker = std::thread::spawn(move || helper.run());

        let err = NetHelperFrameBridge::connect(
            dir.path(),
            &socket_path,
            [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
            9000,
            false,
            Arc::new(|| {}),
        )
        .err()
        .expect("HELLO with mtu > tap mtu must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        stop.stop();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn tap_eof_wakes_helper_loop_and_exits_cleanly() {
        use crate::net::NetHelperFrameBridge;
        use crate::net::helper_test_support::TempDir;
        use crate::{BoundNetHelper, NetConfig, NetHelperConfig};
        use std::os::fd::FromRawFd;
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let dir = TempDir::new("tap_eof_exit");
        let socket_path = dir.path().join("net-sup.sock");
        let mut sv = [-1 as libc::c_int; 2];
        // SAFETY: `sv` is a valid 2-int output array for `socketpair`.
        assert_eq!(
            unsafe {
                libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr())
            },
            0
        );
        // SAFETY: both descriptors were freshly created by `socketpair`.
        let (fd, peer) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        let helper = BoundNetHelper::bind_with_tap(
            NetHelperConfig {
                socket_path: socket_path.clone(),
                net: NetConfig { num_queues: 1, mtu: 1500, ..NetConfig::default() },
                bridge_interface: None,
            },
            fd,
        )
        .unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let res = helper.run();
            let _ = done_tx.send(res);
        });

        let bridge = NetHelperFrameBridge::connect(
            dir.path(),
            &socket_path,
            [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
            1500,
            false,
            Arc::new(|| {}),
        )
        .unwrap();

        // Keep `bridge` alive and do NOT call `stop.stop()`: closing the SEQPACKET peer emits
        // EPOLLHUP/EPOLLRDHUP on the TAP fd, which must trigger `BridgedNetEngine` exit signaling
        // and clean `HelperLoop` teardown.
        drop(peer);
        let res =
            done_rx.recv_timeout(Duration::from_secs(2)).expect("HelperLoop stayed wedged after TAP EOF");
        assert!(res.is_ok(), "helper failed on TAP EOF: {res:?}");
        drop(bridge);
        worker.join().unwrap();
    }
}
