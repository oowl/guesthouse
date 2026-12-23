// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! End-to-end NAT, loopback isolation, PMTUD, `guestfwd`, and `hostfwd` tests for `NetService`.

mod v6;

use super::{GuestShm, TempDir, make_callbacks};
use crate::net::NetService;
use crate::net::dhcp_dns::{
    DNS_IPV6_ULA, ETH_HLEN, ETH_P_IP, ETH_P_IPV6, EXT_WAN_MTU, GUEST_IPV4, GUEST_IPV6_PREFIX, GW_IPV4,
    GW_IPV6_LL, GW_IPV6_ULA, GW_MAC, IPPROTO_ICMP, IPPROTO_TCP, build_arp_reply, build_ipv4_udp_frame,
    build_ipv6_icmp_frame, build_ipv6_udp_frame, internet_checksum, is_blocked_outbound_ip,
    is_frame_to_host_loopback,
};
use crate::{HostCallbacks, NetConfig, NetGuestFwd, NetHostFwd};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Simulated guest `smoltcp` network stack driving the BAR 4 SHM rings.
struct GuestSmolDevice {
    mtu: usize,
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
}

struct GRx(Vec<u8>);

impl RxToken for GRx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct GTx<'a>(&'a mut VecDeque<Vec<u8>>);

impl TxToken for GTx<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.0.push_back(buf);
        r
    }
}

impl Device for GuestSmolDevice {
    type RxToken<'a>
        = GRx
    where
        Self: 'a;
    type TxToken<'a>
        = GTx<'a>
    where
        Self: 'a;

    fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_queue.pop_front()?;
        Some((GRx(pkt), GTx(&mut self.tx_queue)))
    }

    fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(GTx(&mut self.tx_queue))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu + ETH_HLEN;
        let mut csum = ChecksumCapabilities::default();
        csum.ipv4 = Checksum::Both;
        csum.tcp = Checksum::None;
        csum.udp = Checksum::Both;
        caps.checksum = csum;
        caps
    }
}

#[test]
fn host_loopback_off_blocks_all_loopback_and_unspec() {
    // Pure unit checks on all blocked address classes
    assert!(is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), false));
    assert!(is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 1)), false));
    assert!(is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(127, 255, 255, 254)), false));
    assert!(is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), false));
    assert!(is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3)), false));
    assert!(is_blocked_outbound_ip(IpAddr::V4(GW_IPV4), false));
    assert!(is_blocked_outbound_ip(IpAddr::V6(Ipv6Addr::LOCALHOST), false));
    assert!(is_blocked_outbound_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED), false));
    assert!(is_blocked_outbound_ip(IpAddr::V6(Ipv4Addr::new(127, 0, 0, 1).to_ipv6_mapped()), false));
    assert!(is_blocked_outbound_ip(IpAddr::V6(Ipv4Addr::new(0, 0, 0, 0).to_ipv6_mapped()), false));
    assert!(!is_blocked_outbound_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), false));

    // End-to-end verification: bind real Mac loopback listener and ensure guest SYNs are dropped!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = TempDir::new("loopback_block");
    let cfg = NetConfig { host_loopback: false, ..NetConfig::default() };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    let make_tcp_v4_syn = |dst_ip: Ipv4Addr, src_port: u16, dst_port: u16| -> Vec<u8> {
        let mut f = vec![0u8; ETH_HLEN + 20 + 20];
        f[0..6].copy_from_slice(&GW_MAC.0);
        f[6..12].copy_from_slice(&guest_mac.0);
        f[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
        let ip = &mut f[ETH_HLEN..ETH_HLEN + 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&40u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = IPPROTO_TCP;
        ip[12..16].copy_from_slice(&GUEST_IPV4.octets());
        ip[16..20].copy_from_slice(&dst_ip.octets());
        let csum = internet_checksum(ip);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());
        let tcp = &mut f[ETH_HLEN + 20..];
        tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[12] = 0x50;
        tcp[13] = 0x02; // SYN
        f
    };

    let make_tcp_v6_syn = |dst_ip: Ipv6Addr, src_port: u16, dst_port: u16| -> Vec<u8> {
        let mut f = vec![0u8; ETH_HLEN + 40 + 20];
        f[0..6].copy_from_slice(&GW_MAC.0);
        f[6..12].copy_from_slice(&guest_mac.0);
        f[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        let ip6 = &mut f[ETH_HLEN..ETH_HLEN + 40];
        ip6[0] = 0x60;
        ip6[4..6].copy_from_slice(&20u16.to_be_bytes());
        ip6[6] = IPPROTO_TCP;
        ip6[7] = 64;
        ip6[8..24].copy_from_slice(&Ipv6Addr::new(0xfd00, 0x0010, 0, 2, 0, 0, 0, 0x15).octets());
        ip6[24..40].copy_from_slice(&dst_ip.octets());
        let tcp = &mut f[ETH_HLEN + 40..];
        tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[12] = 0x50;
        tcp[13] = 0x02; // SYN
        f
    };

    let blocked_v4 =
        [Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 0, 1, 1), Ipv4Addr::new(0, 0, 0, 0), GW_IPV4];
    for (i, dst) in blocked_v4.iter().enumerate() {
        let f = make_tcp_v4_syn(*dst, 40_000 + i as u16, port);
        if *dst != GW_IPV4 {
            assert!(is_frame_to_host_loopback(&f));
        }
        assert!(shm.send_tx(&svc, 0, &f, 0, 0));
    }
    let blocked_v6 =
        [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED, Ipv4Addr::new(127, 0, 0, 1).to_ipv6_mapped()];
    for (i, dst) in blocked_v6.iter().enumerate() {
        let f = make_tcp_v6_syn(*dst, 41_000 + i as u16, port);
        assert!(is_frame_to_host_loopback(&f));
        assert!(shm.send_tx(&svc, 0, &f, 0, 0));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.blocked_loopback_count() < 7 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(svc.blocked_loopback_count(), 7);
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(80)).is_none());
    assert!(listener.accept().is_err());
}

#[test]
fn pmtud_enforces_1500_wan_mtu_on_oversized_udp() {
    let dir = TempDir::new("pmtud");
    let cfg = NetConfig::default(); // mtu = 32768
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    // Oversized IPv4 UDP with DF=1 (2000 B payload -> IP len 2028 > 1500)
    let mut udp4 = build_ipv4_udp_frame(
        guest_mac,
        GW_MAC,
        GUEST_IPV4,
        Ipv4Addr::new(1, 1, 1, 1),
        50000,
        443,
        1,
        &vec![0xab; 2000],
    )
    .unwrap();
    // Set DF flag and recompute IPv4 header checksum
    udp4[ETH_HLEN + 6] = 0x40;
    udp4[ETH_HLEN + 10] = 0;
    udp4[ETH_HLEN + 11] = 0;
    let csum = internet_checksum(&udp4[ETH_HLEN..ETH_HLEN + 20]);
    udp4[ETH_HLEN + 10..ETH_HLEN + 12].copy_from_slice(&csum.to_be_bytes());

    assert!(shm.send_tx(&svc, 0, &udp4, 0, 0));
    let (_, icmp4, _) =
        shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected ICMPv4 Fragmentation Needed");
    assert_eq!(icmp4[ETH_HLEN + 9], IPPROTO_ICMP);
    assert_eq!(icmp4[ETH_HLEN + 20], 3); // Dst Unreachable
    assert_eq!(icmp4[ETH_HLEN + 21], 4); // Fragmentation Needed
    assert_eq!(u16::from_be_bytes([icmp4[ETH_HLEN + 26], icmp4[ETH_HLEN + 27]]), EXT_WAN_MTU as u16);

    // Oversized IPv6 UDP (2000 B payload > 1500)
    let udp6 = build_ipv6_udp_frame(
        guest_mac,
        GW_MAC,
        Ipv6Addr::new(0xfd00, 0x0010, 0, 2, 0, 0, 0, 0x15),
        Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
        50001,
        443,
        &vec![0xcd; 2000],
    )
    .unwrap();
    assert!(shm.send_tx(&svc, 0, &udp6, 0, 0));
    let (_, icmp6, _) =
        shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected ICMPv6 Packet Too Big");
    assert_eq!(u16::from_be_bytes([icmp6[12], icmp6[13]]), ETH_P_IPV6);
    assert_eq!(icmp6[ETH_HLEN + 40], 2); // Packet Too Big
    assert_eq!(
        u32::from_be_bytes([
            icmp6[ETH_HLEN + 44],
            icmp6[ETH_HLEN + 45],
            icmp6[ETH_HLEN + 46],
            icmp6[ETH_HLEN + 47]
        ]),
        EXT_WAN_MTU as u32
    );

    // Unified IPv6 ULA SLAAC Router Advertisement (`fd00:10:0:2::/64`, RDNSS `fd00:10:0:2::3`).
    let rs = [133u8, 0, 0, 0, 0, 0, 0, 0];
    let rs_frame = build_ipv6_icmp_frame(
        guest_mac,
        EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x02]),
        Ipv6Addr::UNSPECIFIED,
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2),
        255,
        &rs,
    )
    .unwrap();
    assert!(shm.send_tx(&svc, 0, &rs_frame, 0, 0));
    let (_, ra_frame, _) =
        shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected IPv6 Router Advertisement");
    assert_eq!(u16::from_be_bytes([ra_frame[12], ra_frame[13]]), ETH_P_IPV6);
    assert_eq!(&ra_frame[ETH_HLEN + 8..ETH_HLEN + 24], &GW_IPV6_LL.octets());
    let ra = &ra_frame[ETH_HLEN + 40..];
    assert_eq!(ra[0], 134);
    assert_eq!(&ra[48..64], &GUEST_IPV6_PREFIX.octets());
    assert_eq!(&ra[72..88], &DNS_IPV6_ULA.octets());
    assert_eq!(GW_IPV6_ULA, Ipv6Addr::new(0xfd00, 0x0010, 0, 2, 0, 0, 0, 2));
}

#[test]
fn guestfwd_unix_socket_roundtrip() {
    let dir = TempDir::new("guestfwd");
    let sock_path = dir.path().join("share.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let echo_thread = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap();
        stream.write_all(&buf[..n]).unwrap();
    });

    let fwd_ip = Ipv4Addr::new(10, 0, 2, 4);
    let cfg = NetConfig {
        host_loopback: false,
        guest_fwds: vec![NetGuestFwd { guest_ipv4: u32::from(fwd_ip), guest_port: 80, unix_path: sock_path }],
        ..NetConfig::default()
    };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    // Build simulated guest smoltcp client connecting to 10.0.2.4:80
    let mut gdev =
        GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
    let t0 = Instant::now();
    let mut giface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
        &mut gdev,
        SmolInstant::from_micros(0),
    );
    giface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
    });
    let mut gsockets = SocketSet::new(Vec::new());
    let mut gsock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 65_536]),
        tcp::SocketBuffer::new(vec![0u8; 65_536]),
    );
    gsock.set_nagle_enabled(false);
    gsock.set_ack_delay(None);
    gsock.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(fwd_ip), 80), 44_444).unwrap();
    let gh = gsockets.add(gsock);

    let payload = b"GET / HTTP/1.1\r\nHost: guesthouse-share\r\n\r\n";
    let mut sent = false;
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);

    while received.len() < payload.len() && Instant::now() < deadline {
        while let Some((_, pkt, _)) = shm.try_recv_rx(&svc) {
            gdev.rx_queue.push_back(pkt);
        }
        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll(now, &mut gdev, &mut gsockets);

        let sock = gsockets.get_mut::<tcp::Socket>(gh);
        if !sent && sock.can_send() {
            sock.send_slice(payload).unwrap();
            sent = true;
        }
        if sock.can_recv() {
            let _ = sock.recv(|b| {
                received.extend_from_slice(b);
                (b.len(), ())
            });
        }
        let now2 = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll_egress(now2, &mut gdev, &mut gsockets);

        while let Some(pkt) = gdev.tx_queue.pop_front() {
            assert!(shm.send_tx(&svc, 0, &pkt, 0, 0));
        }
        thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(received.as_slice(), payload);
    echo_thread.join().unwrap();
}

#[test]
fn hostfwd_tcp_loopback_correctness_and_throughput() {
    let dir = TempDir::new("hostfwd_tcp");
    let cfg = NetConfig {
        host_loopback: false,
        host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 5201, udp: false }],
        ..NetConfig::default()
    };
    let guest_mac = EthernetAddress(cfg.mac);
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let svc = NetService::start(dir.path(), &cfg, make_callbacks(Arc::clone(&rx_irqs))).unwrap();
    let bound_port = svc.bound_hostfwd_ports()[0].0;
    assert_ne!(bound_port, 0);

    // Total bidirectional payload: 8 MiB Mac -> Guest AND 8 MiB Guest -> Mac.
    const TOTAL_BYTES: usize = 8 * 1024 * 1024;
    let send_pattern: Vec<u8> = (0..TOTAL_BYTES).map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8).collect();
    let expected_echo = send_pattern.clone();

    // Host TCP client thread connecting to 127.0.0.1:<bound_port> (hostfwd!)
    let client_handle = thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", bound_port)).expect("connect hostfwd");
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(15))).unwrap();

        let mut reader = stream.try_clone().unwrap();
        let writer_handle = thread::spawn(move || {
            stream.write_all(&send_pattern).expect("write_all hostfwd");
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });

        let mut echoed = Vec::with_capacity(TOTAL_BYTES);
        let mut chunk = vec![0u8; 256 * 1024];
        while echoed.len() < TOTAL_BYTES {
            let n = reader.read(&mut chunk).expect("read hostfwd echo");
            assert!(n > 0, "unexpected EOF after {} bytes", echoed.len());
            echoed.extend_from_slice(&chunk[..n]);
        }
        writer_handle.join().unwrap();
        assert_eq!(echoed, expected_echo, "bidirectional TCP payload mismatch");
    });

    // Simulated guest smoltcp TCP echo server listening on 10.0.2.15:5201 over BAR 4 SHM!
    let mut shm = GuestShm::map(svc.shm_fd());
    let mut gdev =
        GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
    let t0 = Instant::now();
    let mut giface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
        &mut gdev,
        SmolInstant::from_micros(0),
    );
    giface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
    });
    // Seed guest ARP entry for gateway 10.0.2.2
    let gw_arp = build_arp_reply(GW_MAC, GW_IPV4, guest_mac, GUEST_IPV4);
    gdev.rx_queue.push_back(gw_arp.to_vec());

    let mut gsockets = SocketSet::new(Vec::new());
    let mut gsock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 1024 * 1024]),
        tcp::SocketBuffer::new(vec![0u8; 1024 * 1024]),
    );
    gsock.set_nagle_enabled(false);
    gsock.set_ack_delay(None);
    gsock.listen(5201).unwrap();
    let gh = gsockets.add(gsock);

    let mut echoed_total = 0usize;
    let mut scratch = vec![0u8; 512 * 1024];
    let mut pending_echo = VecDeque::new();
    let bench_start = Instant::now();
    let deadline = bench_start + Duration::from_secs(15);

    while Instant::now() < deadline {
        let mut progress = false;
        for _ in 0..64 {
            if let Some((_, pkt, _)) = shm.try_recv_rx(&svc) {
                gdev.rx_queue.push_back(pkt);
                progress = true;
            } else {
                break;
            }
        }

        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll(now, &mut gdev, &mut gsockets);

        let sock = gsockets.get_mut::<tcp::Socket>(gh);
        if sock.can_recv() && pending_echo.len() < 1024 * 1024 {
            let n = sock.recv_slice(&mut scratch).unwrap_or(0);
            if n > 0 {
                pending_echo.extend(&scratch[..n]);
                progress = true;
            }
        }
        if sock.can_send() && !pending_echo.is_empty() {
            let (a, _) = pending_echo.as_slices();
            let n = sock.send_slice(a).unwrap_or(0);
            if n > 0 {
                pending_echo.drain(..n);
                echoed_total += n;
                progress = true;
            }
        }
        if echoed_total == TOTAL_BYTES && sock.send_queue() == 0 && sock.state() == TcpState::CloseWait {
            sock.close();
        }

        let now2 = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll_egress(now2, &mut gdev, &mut gsockets);

        while let Some(pkt) = gdev.tx_queue.front() {
            if shm.send_tx(&svc, 0, pkt, 0, 0) {
                gdev.tx_queue.pop_front();
                progress = true;
            } else {
                break;
            }
        }

        if echoed_total == TOTAL_BYTES && gsockets.get::<tcp::Socket>(gh).state() == TcpState::Closed {
            break;
        }
        if !progress {
            thread::yield_now();
        }
    }

    client_handle.join().unwrap();
    let elapsed = bench_start.elapsed().as_secs_f64();
    let gbps = ((TOTAL_BYTES * 2) as f64 * 8.0) / (elapsed * 1e9);
    assert_eq!(echoed_total, TOTAL_BYTES);
    assert!(rx_irqs.load(Ordering::Acquire) >= 1);
    eprintln!("kosm-net hostfwd bidirectional 16 MiB loopback: {gbps:.2} Gbit/s ({elapsed:.3}s)");
}

#[test]
fn concurrent_guestfwd_same_destination_and_reset() {
    let dir = TempDir::new("guestfwd_multi");
    let sock_path = dir.path().join("multi.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            workers.push(thread::spawn(move || {
                let mut buf = [0u8; 256];
                let n = stream.read(&mut buf).unwrap();
                stream.write_all(&buf[..n]).unwrap();
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
    });

    let fwd_ip = Ipv4Addr::new(10, 0, 2, 4);
    let cfg = NetConfig {
        host_loopback: false,
        guest_fwds: vec![NetGuestFwd { guest_ipv4: u32::from(fwd_ip), guest_port: 80, unix_path: sock_path }],
        ..NetConfig::default()
    };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    // Two simultaneous guest connections to the EXACT same (10.0.2.4:80) from ports 45001 & 45002!
    let mut gdev =
        GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
    let t0 = Instant::now();
    let mut giface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
        &mut gdev,
        SmolInstant::from_micros(0),
    );
    giface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
    });
    let gw_arp = build_arp_reply(GW_MAC, GW_IPV4, guest_mac, GUEST_IPV4);
    let fwd_arp = build_arp_reply(GW_MAC, fwd_ip, guest_mac, GUEST_IPV4);
    gdev.rx_queue.push_back(gw_arp.to_vec());
    gdev.rx_queue.push_back(fwd_arp.to_vec());

    let mut gsockets = SocketSet::new(Vec::new());
    let mut s1 = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
    );
    let mut s2 = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
    );
    s1.set_nagle_enabled(false);
    s2.set_nagle_enabled(false);
    s1.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(fwd_ip), 80), 45_001).unwrap();
    s2.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(fwd_ip), 80), 45_002).unwrap();
    let h1 = gsockets.add(s1);
    let h2 = gsockets.add(s2);

    let mut sent = [false; 2];
    let mut got: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    let msgs: [&[u8]; 2] = [b"stream-one-alpha", b"stream-two-omega"];
    let deadline = Instant::now() + Duration::from_secs(5);

    while (got[0].len() < msgs[0].len() || got[1].len() < msgs[1].len()) && Instant::now() < deadline {
        while let Some((_, pkt, _)) = shm.try_recv_rx(&svc) {
            gdev.rx_queue.push_back(pkt);
        }
        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll(now, &mut gdev, &mut gsockets);

        for (idx, h) in [h1, h2].iter().enumerate() {
            let sock = gsockets.get_mut::<tcp::Socket>(*h);
            if !sent[idx] && sock.can_send() {
                sock.send_slice(msgs[idx]).unwrap();
                sent[idx] = true;
            }
            if sock.can_recv() {
                let _ = sock.recv(|b| {
                    got[idx].extend_from_slice(b);
                    (b.len(), ())
                });
            }
        }

        let now2 = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll_egress(now2, &mut gdev, &mut gsockets);
        while let Some(pkt) = gdev.tx_queue.pop_front() {
            assert!(shm.send_tx(&svc, 0, &pkt, 0, 0));
        }
        thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(got[0].as_slice(), msgs[0]);
    assert_eq!(got[1].as_slice(), msgs[1]);
    server.join().unwrap();

    // Exercise NetService::reset() and verify ring epoch bumps cleanly.
    let tx0_off = shm.hdr().tx_ring_off[0].load(Ordering::Relaxed);
    let prev_epoch = shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire);
    svc.reset();
    let deadline = Instant::now() + Duration::from_secs(2);
    while shm.ring_hdr(tx0_off).epoch.load(Ordering::Acquire) == prev_epoch {
        assert!(Instant::now() < deadline, "reset did not bump tx ring epoch");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn hostfwd_udp_roundtrip() {
    let dir = TempDir::new("hostfwd_udp");
    let cfg = NetConfig {
        host_loopback: false,
        host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 9999, udp: true }],
        ..NetConfig::default()
    };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let (bound_port, is_udp) = svc.bound_hostfwd_ports()[0];
    assert!(is_udp && bound_port != 0);

    let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    host_sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    host_sock.send_to(b"hello-udp-guest", ("127.0.0.1", bound_port)).unwrap();

    let mut shm = GuestShm::map(svc.shm_fd());
    let (_, frame, _) =
        shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("expected UDP frame in guest");
    let udp = &frame[ETH_HLEN + 20..];
    let gw_src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    assert_eq!(dst_port, 9999);
    assert_eq!(&udp[8..], b"hello-udp-guest");

    // Guest sends UDP reply back to 10.0.2.2:<gw_src_port>
    let reply =
        build_ipv4_udp_frame(guest_mac, GW_MAC, GUEST_IPV4, GW_IPV4, 9999, gw_src_port, 42, b"pong-udp-host")
            .unwrap();
    assert!(shm.send_tx(&svc, 0, &reply, 0, 0));

    let mut buf = [0u8; 64];
    let (n, _) = host_sock.recv_from(&mut buf).expect("expected UDP reply on host");
    assert_eq!(&buf[..n], b"pong-udp-host");
}

#[test]
fn kosm_net_batched_tx_rx_throughput_and_o1_idle_conn_dispatch() {
    const IDLE_CONNS: usize = 16;
    const PAYLOAD_BYTES: usize = 1024 * 1024; // 1 MiB active stream echo

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop_idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop_idle);

    let server = thread::spawn(move || {
        let mut idle_streams = Vec::with_capacity(IDLE_CONNS);
        for _ in 0..IDLE_CONNS {
            let (s, _) = listener.accept().unwrap();
            idle_streams.push(s);
        }
        let (mut active, _) = listener.accept().unwrap();
        active.set_nodelay(true).unwrap();
        let mut buf = vec![0u8; 65_536];
        let mut echoed = 0usize;
        while echoed < PAYLOAD_BYTES {
            let n = active.read(&mut buf).unwrap();
            assert!(n > 0, "unexpected EOF on active stream after {echoed} bytes");
            active.write_all(&buf[..n]).unwrap();
            echoed += n;
        }
        while !stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }
        drop(idle_streams);
    });

    let dir = TempDir::new("batched_o1_net");
    let cfg = NetConfig { host_loopback: true, num_queues: 2, ..NetConfig::default() };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    let mut gdev =
        GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
    let t0 = Instant::now();
    let mut giface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
        &mut gdev,
        SmolInstant::from_micros(0),
    );
    giface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
    });
    gdev.rx_queue.push_back(build_arp_reply(GW_MAC, GW_IPV4, guest_mac, GUEST_IPV4).to_vec());

    let mut gsockets = SocketSet::new(Vec::new());
    let mut idle_handles = Vec::with_capacity(IDLE_CONNS);
    for i in 0..IDLE_CONNS {
        let mut s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; 4096]),
            tcp::SocketBuffer::new(vec![0u8; 4096]),
        );
        s.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(GW_IPV4), port), 46_000 + i as u16)
            .unwrap();
        idle_handles.push(gsockets.add(s));
    }

    let drive = |giface: &mut Interface,
                 gdev: &mut GuestSmolDevice,
                 gsockets: &mut SocketSet<'static>,
                 shm: &mut GuestShm,
                 svc: &NetService| {
        while let Some((_, pkt, _)) = shm.try_recv_rx(svc) {
            gdev.rx_queue.push_back(pkt);
        }
        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll(now, gdev, gsockets);
        let _ = giface.poll_egress(now, gdev, gsockets);
        while let Some(pkt) = gdev.tx_queue.pop_front() {
            if !shm.send_tx(svc, 0, &pkt, 0, 0) {
                gdev.tx_queue.push_front(pkt);
                break;
            }
        }
    };

    // Wait until all 16 idle TCP connections are fully established.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !idle_handles.iter().all(|&h| gsockets.get::<tcp::Socket>(h).state() == TcpState::Established) {
        assert!(Instant::now() < deadline, "idle TCP connections did not establish");
        drive(&mut giface, &mut gdev, &mut gsockets, &mut shm, &svc);
        thread::sleep(Duration::from_millis(1));
    }

    // Open the 1 active streaming TCP connection with 256 KiB buffers.
    let mut active_sock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 256 * 1024]),
        tcp::SocketBuffer::new(vec![0u8; 256 * 1024]),
    );
    active_sock.set_nagle_enabled(false);
    active_sock.set_ack_delay(None);
    active_sock.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(GW_IPV4), port), 46_100).unwrap();
    let active_h = gsockets.add(active_sock);

    while gsockets.get::<tcp::Socket>(active_h).state() != TcpState::Established {
        assert!(Instant::now() < deadline, "active TCP connection did not establish");
        drive(&mut giface, &mut gdev, &mut gsockets, &mut shm, &svc);
        thread::sleep(Duration::from_millis(1));
    }

    // Snapshot counters once all 17 sockets are established and settled.
    thread::sleep(Duration::from_millis(10));
    let pumps_before = svc.tcp_pump_count();
    let polls_before = svc.smol_poll_count();

    let payload: Vec<u8> =
        (0..PAYLOAD_BYTES).map(|i| ((i.wrapping_mul(29) ^ (i >> 7)) & 0xff) as u8).collect();
    let mut sent = 0usize;
    let mut recvd = Vec::with_capacity(PAYLOAD_BYTES);
    let stream_start = Instant::now();
    let stream_deadline = stream_start + Duration::from_secs(10);

    while recvd.len() < PAYLOAD_BYTES {
        assert!(Instant::now() < stream_deadline, "1 MiB echo timed out at {}/{PAYLOAD_BYTES}", recvd.len());
        drive(&mut giface, &mut gdev, &mut gsockets, &mut shm, &svc);
        let sock = gsockets.get_mut::<tcp::Socket>(active_h);
        while sent < PAYLOAD_BYTES && sock.can_send() {
            let chunk = (PAYLOAD_BYTES - sent).min(65_536);
            let n = sock.send_slice(&payload[sent..sent + chunk]).unwrap();
            if n == 0 {
                break;
            }
            sent += n;
        }
        while sock.can_recv() {
            let mut got = 0usize;
            let _ = sock.recv(|b| {
                recvd.extend_from_slice(b);
                got = b.len();
                (got, ())
            });
            if got == 0 {
                break;
            }
        }
        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll_egress(now, &mut gdev, &mut gsockets);
        while let Some(pkt) = gdev.tx_queue.pop_front() {
            if !shm.send_tx(&svc, 0, &pkt, 0, 0) {
                gdev.tx_queue.push_front(pkt);
                break;
            }
        }
    }
    assert_eq!(recvd, payload, "1 MiB batched echo payload mismatch");

    let pumps_delta = svc.tcp_pump_count() - pumps_before;
    let polls_delta = svc.smol_poll_count() - polls_before;
    assert!(polls_delta > 0 && pumps_delta > 0);
    // O(1) dispatch proof: with 16 idle connections + 1 active connection, an O(N) scan
    // would execute >= 17 * polls_delta pumps; O(1) kevent dispatch pumps at most ~1 per poll!
    assert!(
        pumps_delta <= polls_delta * 2 + 16,
        "O(1) dispatch violated: pumps_delta={pumps_delta} vs polls_delta={polls_delta} with {IDLE_CONNS} idle conns"
    );

    stop_idle.store(true, Ordering::Release);
    server.join().unwrap();
}
