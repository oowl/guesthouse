// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `virtio-net` `guestfwd` (TCP -> Unix socket), UDP `hostfwd`,
//! IPv6 SLAAC/NDP/DNS/NAT + `EgressPolicy`, and `PERF-07` hotpath guarantees.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::os::unix::net::UnixListener;
use std::thread;
use std::time::Duration;

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr,
    IpAddress, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr, Ipv6Address, Ipv6Packet, TcpControl, TcpPacket,
    TcpRepr, TcpSeqNumber, UdpPacket, UdpRepr,
};

use super::*;

const GUEST_V6: Ipv6Address = Ipv6Address::new(0xfd00, 0x0010, 0x0000, 0x0002, 0, 0, 0, 0x15);

fn build_v4_arp_request(src_mac: EthernetAddress, spa: Ipv4Address, tpa: Ipv4Address) -> Vec<u8> {
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: src_mac,
        source_protocol_addr: spa,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: tpa,
    };
    let mut buf = vec![0u8; EthernetFrame::<&[u8]>::buffer_len(arp.buffer_len())];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth.set_dst_addr(EthernetAddress::BROADCAST);
    eth.set_src_addr(src_mac);
    eth.set_ethertype(EthernetProtocol::Arp);
    arp.emit(&mut ArpPacket::new_unchecked(eth.payload_mut()));
    buf
}

fn build_v4_udp(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv4Address,
    src_port: u16,
    dst_ip: Ipv4Address,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_repr = UdpRepr { src_port, dst_port };
    let udp_len = udp_repr.header_len() + payload.len();
    let ip_repr = Ipv4Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Udp,
        payload_len: udp_len,
        hop_limit: 64,
    };
    let eth_repr = EthernetRepr { src_addr: src_mac, dst_addr: dst_mac, ethertype: EthernetProtocol::Ipv4 };
    let mut buf = vec![0u8; eth_repr.buffer_len() + ip_repr.buffer_len() + udp_len];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth_repr.emit(&mut eth);
    let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip, &ChecksumCapabilities::default());
    let mut udp = UdpPacket::new_unchecked(ip.payload_mut());
    udp_repr.emit(
        &mut udp,
        &IpAddress::Ipv4(src_ip),
        &IpAddress::Ipv4(dst_ip),
        payload.len(),
        |d| d.copy_from_slice(payload),
        &ChecksumCapabilities::default(),
    );
    buf
}

fn build_v4_tcp(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv4Address,
    dst_ip: Ipv4Address,
    tcp_repr: TcpRepr<'_>,
) -> Vec<u8> {
    let ip_repr = Ipv4Repr {
        src_addr: src_ip,
        dst_addr: dst_ip,
        next_header: IpProtocol::Tcp,
        payload_len: tcp_repr.buffer_len(),
        hop_limit: 64,
    };
    let eth_repr = EthernetRepr { src_addr: src_mac, dst_addr: dst_mac, ethertype: EthernetProtocol::Ipv4 };
    let mut buf = vec![0u8; eth_repr.buffer_len() + ip_repr.buffer_len() + tcp_repr.buffer_len()];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth_repr.emit(&mut eth);
    let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip, &ChecksumCapabilities::default());
    let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
    tcp_repr.emit(
        &mut tcp,
        &IpAddress::Ipv4(src_ip),
        &IpAddress::Ipv4(dst_ip),
        &ChecksumCapabilities::default(),
    );
    buf
}

fn ipv6_checksum(src: Ipv6Address, dst: Ipv6Address, next_hdr: u8, payload: &[u8]) -> u16 {
    let add = |mut sum: u32, data: &[u8]| {
        let (chunks, rem) = data.as_chunks::<2>();
        for c in chunks {
            sum = sum.wrapping_add(u32::from(u16::from_be_bytes(*c)));
        }
        if let Some(&b) = rem.first() {
            sum = sum.wrapping_add(u32::from(b) << 8);
        }
        sum
    };
    let mut sum = 0u32;
    sum = add(sum, &src.octets());
    sum = add(sum, &dst.octets());
    sum = sum.wrapping_add(payload.len() as u32);
    sum = sum.wrapping_add(u32::from(next_hdr));
    sum = add(sum, payload);
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let csum = !(sum as u16);
    if next_hdr == 17 && csum == 0 { 0xffff } else { csum }
}

fn build_v6_icmp(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Address,
    dst_ip: Ipv6Address,
    hop_limit: u8,
    icmp6: &[u8],
) -> Vec<u8> {
    let mut frame = vec![0u8; 14 + 40 + icmp6.len()];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());
    frame[14] = 0x60;
    frame[18..20].copy_from_slice(&(icmp6.len() as u16).to_be_bytes());
    frame[20] = 58;
    frame[21] = hop_limit;
    frame[22..38].copy_from_slice(&src_ip.octets());
    frame[38..54].copy_from_slice(&dst_ip.octets());
    frame[54..].copy_from_slice(icmp6);
    frame[56..58].copy_from_slice(&[0, 0]);
    let csum = ipv6_checksum(src_ip, dst_ip, 58, &frame[54..]);
    frame[56..58].copy_from_slice(&csum.to_be_bytes());
    frame
}

fn build_v6_udp(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Address,
    src_port: u16,
    dst_ip: Ipv6Address,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let mut frame = vec![0u8; 14 + 40 + udp_len];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());
    frame[14] = 0x60;
    frame[18..20].copy_from_slice(&(udp_len as u16).to_be_bytes());
    frame[20] = 17;
    frame[21] = 64;
    frame[22..38].copy_from_slice(&src_ip.octets());
    frame[38..54].copy_from_slice(&dst_ip.octets());
    frame[54..56].copy_from_slice(&src_port.to_be_bytes());
    frame[56..58].copy_from_slice(&dst_port.to_be_bytes());
    frame[58..60].copy_from_slice(&(udp_len as u16).to_be_bytes());
    frame[62..].copy_from_slice(payload);
    let csum = ipv6_checksum(src_ip, dst_ip, 17, &frame[54..]);
    frame[60..62].copy_from_slice(&csum.to_be_bytes());
    frame
}

fn build_v6_tcp(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Address,
    dst_ip: Ipv6Address,
    tcp_repr: TcpRepr<'_>,
) -> Vec<u8> {
    let tcp_len = tcp_repr.buffer_len();
    let mut frame = vec![0u8; 14 + 40 + tcp_len];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());
    frame[14] = 0x60;
    frame[18..20].copy_from_slice(&(tcp_len as u16).to_be_bytes());
    frame[20] = 6;
    frame[21] = 64;
    frame[22..38].copy_from_slice(&src_ip.octets());
    frame[38..54].copy_from_slice(&dst_ip.octets());
    let mut tcp = TcpPacket::new_unchecked(&mut frame[54..]);
    tcp_repr.emit(
        &mut tcp,
        &IpAddress::Ipv6(src_ip),
        &IpAddress::Ipv6(dst_ip),
        &ChecksumCapabilities::default(),
    );
    frame
}

fn build_dns_query(tx_id: u16, labels: &[&[u8]]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(48);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&[0u8; 6]);
    for label in labels {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label);
    }
    pkt.push(0);
    pkt.extend_from_slice(&28u16.to_be_bytes()); // AAAA
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt
}

#[test]
fn net_stack_guestfwd_tcp_to_unix_socket_roundtrip_and_256k_buffers() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock_path = dir.path().join("share.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut req = [0u8; 64];
        let n = stream.read(&mut req).unwrap();
        assert_eq!(&req[..n], b"PROPFIND / HTTP/1.1\r\n\r\n");
        stream.write_all(b"HTTP/1.1 207 Multi-Status\r\n\r\n").unwrap();
    });

    let share_ip = Ipv4Address::new(10, 0, 2, 4);
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig::default().with_guest_fwds(vec![NetGuestFwd {
        guest_ipv4: u32::from(Ipv4Addr::new(10, 0, 2, 4)),
        guest_port: 80,
        unix_path: sock_path.clone(),
    }]))
    .unwrap();
    assert!(stack.poll_timeout().is_none(), "idle stack must sleep with no timeout");

    // 1. ARP for 10.0.2.4 resolves to GATEWAY_MAC.
    stack.ingest_guest_frame(&build_v4_arp_request(guest_mac, GUEST_IP, share_ip));
    stack.poll();
    let arp_reply = stack.pop_tx_to_guest().expect("ARP reply for guestfwd IP");
    let reth = EthernetFrame::new_checked(&arp_reply).unwrap();
    let rarp = ArpRepr::parse(&ArpPacket::new_checked(reth.payload()).unwrap()).unwrap();
    assert_eq!(
        rarp,
        ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: GATEWAY_MAC,
            source_protocol_addr: share_ip,
            target_hardware_addr: guest_mac,
            target_protocol_addr: GUEST_IP,
        }
    );

    // 2. TCP SYN to 10.0.2.4:80 bypasses egress block (host_loopback=false), connects to share.sock.
    let guest_isn = TcpSeqNumber(10_000);
    let syn = build_v4_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        share_ip,
        TcpRepr {
            src_port: 51234,
            dst_port: 80,
            control: TcpControl::Syn,
            seq_number: guest_isn,
            ack_number: None,
            window_len: 65535,
            window_scale: None,
            max_seg_size: Some(1460),
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: &[],
        },
    );
    stack.ingest_guest_frame(&syn);
    stack.poll();

    // Verify PERF-07 256 KiB TCP socket buffers.
    assert_eq!(stack.tcp_socket_capacities(), vec![(256 * 1024, 256 * 1024)]);

    let mut srv_isn = None;
    for frame in stack.drain_tx_to_guest() {
        let eth = EthernetFrame::new_checked(&frame).unwrap();
        if eth.ethertype() == EthernetProtocol::Ipv4 {
            let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
            if ip.next_header() == IpProtocol::Tcp {
                let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
                if tcp.syn() && tcp.ack() {
                    srv_isn = Some(tcp.seq_number());
                }
            }
        }
    }
    let srv_isn = srv_isn.expect("SYN-ACK from guestfwd Unix proxy");

    // 3. Complete handshake + send WebDAV PROPFIND request.
    let req_frame = build_v4_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        share_ip,
        TcpRepr {
            src_port: 51234,
            dst_port: 80,
            control: TcpControl::None,
            seq_number: guest_isn + 1,
            ack_number: Some(srv_isn + 1),
            window_len: 65535,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: b"PROPFIND / HTTP/1.1\r\n\r\n",
        },
    );
    stack.ingest_guest_frame(&req_frame);

    let mut response = Vec::new();
    for _ in 0..40 {
        stack.poll();
        for frame in stack.drain_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            if eth.ethertype() == EthernetProtocol::Ipv4 {
                let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
                if ip.next_header() == IpProtocol::Tcp {
                    let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
                    response.extend_from_slice(tcp.payload());
                }
            }
        }
        if response == b"HTTP/1.1 207 Multi-Status\r\n\r\n" {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(response, b"HTTP/1.1 207 Multi-Status\r\n\r\n");
    server.join().unwrap();
}

#[test]
fn net_stack_udp_hostfwd_roundtrip_and_no_reuseaddr() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig::default().with_net_hostfwds(&[
        NetHostFwd { host_port: 0, guest_port: 22, udp: false },
        NetHostFwd { host_port: 0, guest_port: 5353, udp: true },
    ]))
    .unwrap();
    assert_eq!(stack.hostfwd_bound_ports().len(), 1);
    let (udp_host_port, udp_guest_port) = stack.udp_hostfwd_bound_ports()[0];
    assert_eq!(udp_guest_port, 5353);
    assert!(udp_host_port > 0);

    // No SO_REUSEADDR: another bind to the exact same host UDP port must fail with AddrInUse.
    let dup = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, udp_host_port));
    assert!(dup.is_err(), "UDP hostfwd must not share port via SO_REUSEADDR");

    let host_client = UdpSocket::bind("127.0.0.1:0").unwrap();
    host_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    host_client.send_to(b"ping-from-host", SocketAddrV4::new(Ipv4Addr::LOCALHOST, udp_host_port)).unwrap();

    let mut inbound = None;
    for _ in 0..20 {
        stack.poll();
        if let Some(frame) = stack.pop_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
            let udp = UdpPacket::new_checked(ip.payload()).unwrap();
            inbound =
                Some((ip.src_addr(), udp.src_port(), ip.dst_addr(), udp.dst_port(), udp.payload().to_vec()));
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let (src_ip, gw_port, dst_ip, dst_port, payload) = inbound.expect("UDP hostfwd frame delivered to guest");
    assert_eq!(src_ip, GATEWAY_IP);
    assert_eq!(dst_ip, GUEST_IP);
    assert_eq!(dst_port, 5353);
    assert_eq!(payload, b"ping-from-host");

    // Guest replies to GATEWAY_IP:gw_port (works with host_loopback = false!).
    let reply = build_v4_udp(guest_mac, GATEWAY_MAC, GUEST_IP, 5353, GATEWAY_IP, gw_port, b"pong-from-guest");
    stack.ingest_guest_frame(&reply);
    stack.poll();

    let mut rbuf = [0u8; 64];
    let (n, from) = host_client.recv_from(&mut rbuf).unwrap();
    assert_eq!(from.port(), udp_host_port);
    assert_eq!(&rbuf[..n], b"pong-from-guest");
}

#[test]
fn net_stack_ipv6_slaac_ndp_icmpv6_dns_and_egress_blocking() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mock_dns = UdpSocket::bind("127.0.0.1:0").unwrap();
    mock_dns.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mock_dns_addr = match mock_dns.local_addr().unwrap() {
        std::net::SocketAddr::V4(v4) => v4,
        std::net::SocketAddr::V6(_) => unreachable!(),
    };

    let mut stack = NetStack::new(VirtioNetConfig::default()).unwrap();
    let host_v6_ip = Ipv6Addr::new(0x2606, 0x4700, 0xdead, 0, 0, 0, 0, 1);
    stack.egress_mut().inject_host_ip(IpAddr::V6(host_v6_ip));
    stack.set_dns_server(mock_dns_addr);

    // 1. Router Solicitation (133) -> Router Advertisement (134) advertising fd00:10:0:2::/64 + RDNSS fd00:10:0:2::3.
    let rs = [133u8, 0, 0, 0, 0, 0, 0, 0];
    let rs_frame = build_v6_icmp(
        guest_mac,
        EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x02]),
        Ipv6Address::UNSPECIFIED,
        Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 2),
        255,
        &rs,
    );
    stack.ingest_guest_frame(&rs_frame);
    let ra_frame = stack.pop_tx_to_guest().expect("SLAAC Router Advertisement");
    let eth = EthernetFrame::new_checked(&ra_frame).unwrap();
    assert_eq!(eth.ethertype(), EthernetProtocol::Ipv6);
    let ip6 = Ipv6Packet::new_checked(eth.payload()).unwrap();
    assert_eq!(ip6.src_addr(), GATEWAY_IPV6_LL);
    assert_eq!(ip6.hop_limit(), 255);
    let ra = ip6.payload();
    assert_eq!(ra[0], 134);
    assert_eq!(&ra[48..64], &GUEST_IPV6_PREFIX.octets(), "SLAAC prefix must be fd00:10:0:2::/64");
    assert_eq!(ra[34], 64);
    assert_eq!(ra[35], 0xc0);
    assert_eq!(&ra[72..88], &DNS_IPV6.octets(), "RDNSS must be fd00:10:0:2::3");

    // 2. Neighbor Solicitation (135) for GATEWAY_IPV6 -> Neighbor Advertisement (136); DAD for GUEST_V6 -> silent.
    let mut ns_gw = [0u8; 24];
    ns_gw[0] = 135;
    ns_gw[8..24].copy_from_slice(&GATEWAY_IPV6.octets());
    stack.ingest_guest_frame(&build_v6_icmp(guest_mac, GATEWAY_MAC, GUEST_V6, GATEWAY_IPV6, 255, &ns_gw));
    let na_frame = stack.pop_tx_to_guest().expect("NDP Neighbor Advertisement");
    let na_ip6 = Ipv6Packet::new_checked(EthernetFrame::new_checked(&na_frame).unwrap().payload()).unwrap();
    assert_eq!(na_ip6.payload()[0], 136);
    assert_eq!(&na_ip6.payload()[8..24], &GATEWAY_IPV6.octets());
    assert_eq!(&na_ip6.payload()[26..32], &GATEWAY_MAC.0);

    let mut ns_dad = [0u8; 24];
    ns_dad[0] = 135;
    ns_dad[8..24].copy_from_slice(&GUEST_V6.octets());
    stack.ingest_guest_frame(&build_v6_icmp(
        guest_mac,
        EthernetAddress([0x33, 0x33, 0xff, 0, 0, 0x15]),
        Ipv6Address::UNSPECIFIED,
        Ipv6Address::new(0xff02, 0, 0, 0, 0, 1, 0xff00, 0x15),
        255,
        &ns_dad,
    ));
    assert!(stack.pop_tx_to_guest().is_none(), "DAD probe for guest IPv6 must not elicit NA");

    // 3. Local ICMPv6 Echo Request to GATEWAY_IPV6 -> Echo Reply.
    let echo_req = [128u8, 0, 0, 0, 0x12, 0x34, 0x00, 0x01, b'o', b'k'];
    stack.ingest_guest_frame(&build_v6_icmp(guest_mac, GATEWAY_MAC, GUEST_V6, GATEWAY_IPV6, 64, &echo_req));
    let echo_rsp = stack.pop_tx_to_guest().expect("ICMPv6 Echo Reply");
    let er_ip6 = Ipv6Packet::new_checked(EthernetFrame::new_checked(&echo_rsp).unwrap().payload()).unwrap();
    assert_eq!(er_ip6.src_addr(), GATEWAY_IPV6);
    assert_eq!(er_ip6.dst_addr(), GUEST_V6);
    assert_eq!(er_ip6.payload()[0], 129);
    assert_eq!(&er_ip6.payload()[4..10], &echo_req[4..10]);

    // 4. Shared EgressPolicy blocks sensitive/host IPv6 targets on both UDP and TCP.
    let blocked_v6 = [
        Ipv6Addr::LOCALHOST,
        Ipv6Addr::UNSPECIFIED,
        Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001), // ::ffff:127.0.0.1
        Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xa9fe, 0xa9fe), // ::ffff:169.254.169.254
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        GATEWAY_IPV6_LL,
        GATEWAY_IPV6,
        DNS_IPV6, // port != 53
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
        Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
        Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0x7f00, 0x0001),
        host_v6_ip,
    ];
    for (i, &dst) in blocked_v6.iter().enumerate() {
        stack.ingest_guest_frame(&build_v6_udp(
            guest_mac,
            GATEWAY_MAC,
            GUEST_V6,
            52000 + i as u16,
            dst,
            8080,
            b"blocked",
        ));
        stack.ingest_guest_frame(&build_v6_tcp(
            guest_mac,
            GATEWAY_MAC,
            GUEST_V6,
            dst,
            TcpRepr {
                src_port: 53000 + i as u16,
                dst_port: 8080,
                control: TcpControl::Syn,
                seq_number: TcpSeqNumber(1),
                ack_number: None,
                window_len: 65535,
                window_scale: None,
                max_seg_size: Some(1440),
                sack_permitted: false,
                sack_ranges: [None, None, None],
                timestamp: None,
                payload: &[],
            },
        ));
    }
    stack.poll();
    assert_eq!(stack.egress_blocked_count(), (blocked_v6.len() * 2) as u64);
    assert!(stack.tcp_proxies.is_empty());
    assert!(stack.udp_flows.is_empty());

    // 5. Wire-validated IPv6 DNS proxy on fd00:10:0:2::3:53.
    let bad_dns = build_v6_udp(guest_mac, GATEWAY_MAC, GUEST_V6, 54000, DNS_IPV6, 53, b"not-dns");
    stack.ingest_guest_frame(&bad_dns);
    assert_eq!(stack.dns_invalid_dropped_count(), 1);

    let query = build_dns_query(0x7788, &[b"ipv6", b"example"]);
    stack.ingest_guest_frame(&build_v6_udp(guest_mac, GATEWAY_MAC, GUEST_V6, 54001, DNS_IPV6, 53, &query));
    let mut rbuf = [0u8; 512];
    let (n, nat_addr) = mock_dns.recv_from(&mut rbuf).expect("IPv6 DNS query forwarded");
    assert_eq!(&rbuf[..n], query.as_slice());

    let mut rsp = query.clone();
    rsp[2] = 0x81; // QR=1
    mock_dns.send_to(&rsp, nat_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    let dns_reply = stack.pop_tx_to_guest().expect("IPv6 DNS reply delivered");
    let dip6 = Ipv6Packet::new_checked(EthernetFrame::new_checked(&dns_reply).unwrap().payload()).unwrap();
    assert_eq!(dip6.src_addr(), DNS_IPV6);
    assert_eq!(dip6.dst_addr(), GUEST_V6);
    let dudp = UdpPacket::new_checked(dip6.payload()).unwrap();
    assert_eq!(dudp.src_port(), 53);
    assert_eq!(dudp.dst_port(), 54001);
    assert_eq!(dudp.payload(), rsp.as_slice());
}

#[test]
fn net_stack_ipv6_tcp_and_udp_nat_roundtrip() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig {
        mac: DEFAULT_GUEST_MAC,
        mtu: 1500,
        host_loopback: true,
        hostfwds: Vec::new(),
    })
    .unwrap();

    // 1. IPv6 UDP NAT round-trip + peer pinning to [::1].
    let udp_peer = UdpSocket::bind("[::1]:0").unwrap();
    udp_peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let udp_peer_port = udp_peer.local_addr().unwrap().port();

    stack.ingest_guest_frame(&build_v6_udp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_V6,
        55000,
        GATEWAY_IPV6,
        udp_peer_port,
        b"v6-hello",
    ));
    let mut rbuf = [0u8; 128];
    let (n, nat_src) = udp_peer.recv_from(&mut rbuf).expect("IPv6 UDP forwarded");
    assert_eq!(&rbuf[..n], b"v6-hello");

    let spoofer = UdpSocket::bind("[::1]:0").unwrap();
    spoofer.send_to(b"v6-spoof", nat_src).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    assert_eq!(stack.udp_spoof_dropped_count(), 1);
    assert!(stack.pop_tx_to_guest().is_none());

    udp_peer.send_to(b"v6-real", nat_src).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    let rx = stack.pop_tx_to_guest().expect("IPv6 UDP reply delivered");
    let ip6 = Ipv6Packet::new_checked(EthernetFrame::new_checked(&rx).unwrap().payload()).unwrap();
    assert_eq!(ip6.src_addr(), GATEWAY_IPV6);
    assert_eq!(ip6.dst_addr(), GUEST_V6);
    assert_eq!(UdpPacket::new_checked(ip6.payload()).unwrap().payload(), b"v6-real");

    // 2. IPv6 TCP NAT round-trip to [::1].
    let tcp_listener = TcpListener::bind("[::1]:0").unwrap();
    let tcp_port = tcp_listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        let (mut s, _) = tcp_listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"GET /v6\n");
        s.write_all(b"OK-V6\n").unwrap();
    });

    let guest_isn = TcpSeqNumber(20_000);
    stack.ingest_guest_frame(&build_v6_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_V6,
        GATEWAY_IPV6,
        TcpRepr {
            src_port: 55100,
            dst_port: tcp_port,
            control: TcpControl::Syn,
            seq_number: guest_isn,
            ack_number: None,
            window_len: 65535,
            window_scale: None,
            max_seg_size: Some(1440),
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: &[],
        },
    ));
    let mut srv_isn = None;
    for _ in 0..20 {
        stack.poll();
        for frame in stack.drain_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            if eth.ethertype() == EthernetProtocol::Ipv6 {
                let ip6 = Ipv6Packet::new_checked(eth.payload()).unwrap();
                if ip6.next_header() == IpProtocol::Tcp {
                    let tcp = TcpPacket::new_checked(ip6.payload()).unwrap();
                    if tcp.syn() && tcp.ack() {
                        srv_isn = Some(tcp.seq_number());
                    }
                }
            }
        }
        if srv_isn.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let srv_isn = srv_isn.expect("IPv6 TCP SYN-ACK");

    stack.ingest_guest_frame(&build_v6_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_V6,
        GATEWAY_IPV6,
        TcpRepr {
            src_port: 55100,
            dst_port: tcp_port,
            control: TcpControl::None,
            seq_number: guest_isn + 1,
            ack_number: Some(srv_isn + 1),
            window_len: 65535,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: b"GET /v6\n",
        },
    ));

    let mut received = Vec::new();
    for _ in 0..40 {
        stack.poll();
        for frame in stack.drain_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            if eth.ethertype() == EthernetProtocol::Ipv6 {
                let ip6 = Ipv6Packet::new_checked(eth.payload()).unwrap();
                if ip6.next_header() == IpProtocol::Tcp {
                    let tcp = TcpPacket::new_checked(ip6.payload()).unwrap();
                    received.extend_from_slice(tcp.payload());
                }
            }
        }
        if received == b"OK-V6\n" {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(received, b"OK-V6\n");
    srv.join().unwrap();

    // 3. PERF-07: reusable dgram_scratch buffer is not reallocated across polls,
    //    and VirtioNetDevice builder APIs compose cleanly.
    let ptr_before = stack.dgram_scratch.as_ptr();
    let cap_before = stack.dgram_scratch.capacity();
    for _ in 0..10 {
        stack.poll();
    }
    assert_eq!(stack.dgram_scratch.as_ptr(), ptr_before);
    assert_eq!(stack.dgram_scratch.capacity(), cap_before);

    let _dev = VirtioNetDevice::new(VirtioNetConfig::default())
        .with_guest_fwds(vec![NetGuestFwd {
            guest_ipv4: u32::from(Ipv4Addr::new(10, 0, 2, 4)),
            guest_port: 80,
            unix_path: std::path::PathBuf::from("/tmp/unused.sock"),
        }])
        .with_udp_hostfwds(vec![HostFwd { host_port: 0, guest_port: 5353 }])
        .with_net_hostfwds(&[NetHostFwd { host_port: 0, guest_port: 22, udp: false }]);
}

#[test]
fn net_stack_guestfwd_missing_socket_and_icmpv6_egress_blocking() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let share_ip = Ipv4Address::new(10, 0, 2, 4);
    let mut stack = NetStack::new(VirtioNetConfig::default().with_guest_fwds(vec![NetGuestFwd {
        guest_ipv4: u32::from(Ipv4Addr::new(10, 0, 2, 4)),
        guest_port: 80,
        unix_path: std::path::PathBuf::from("/tmp/definitely-missing-guesthouse-share.sock"),
    }]))
    .unwrap();

    // Connecting to a missing guestfwd Unix socket must fail cleanly without creating a proxy.
    stack.ingest_guest_frame(&build_v4_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        share_ip,
        TcpRepr {
            src_port: 51999,
            dst_port: 80,
            control: TcpControl::Syn,
            seq_number: TcpSeqNumber(42),
            ack_number: None,
            window_len: 65535,
            window_scale: None,
            max_seg_size: Some(1460),
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: &[],
        },
    ));
    stack.poll();
    assert!(stack.tcp_proxies.is_empty());

    // External ICMPv6 Echo to ::1 is blocked when host_loopback = false.
    let echo_lo = [128u8, 0, 0, 0, 0x00, 0x07, 0x00, 0x01, b'x', b'y'];
    stack.ingest_guest_frame(&build_v6_icmp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_V6,
        Ipv6Address::LOCALHOST,
        64,
        &echo_lo,
    ));
    stack.poll();
    assert_eq!(stack.egress_blocked_count(), 1);
    assert!(stack.icmp6_flows.is_empty());
}
