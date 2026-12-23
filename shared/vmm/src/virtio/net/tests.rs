// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `virtio-net` and `NetStack`.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::thread;
use std::time::Duration;

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress, EthernetFrame,
    EthernetProtocol, EthernetRepr, IpAddress, IpProtocol, Ipv4Address, Ipv4Packet, Ipv4Repr, TcpControl,
    TcpPacket, TcpRepr, UdpPacket, UdpRepr,
};

use super::*;

fn build_guest_udp(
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

fn build_guest_tcp(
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

#[test]
fn net_stack_dhcpv4_offer_ack_arp_reply_and_host_loopback_blocking() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig {
        mac: DEFAULT_GUEST_MAC,
        mtu: 1500,
        host_loopback: false,
        hostfwds: Vec::new(),
    })
    .unwrap();

    // 1. DHCP Discover -> Offer, DHCP Request -> Ack.
    for (req_type, expect_type) in [
        (DhcpMessageType::Discover, DhcpMessageType::Offer),
        (DhcpMessageType::Request, DhcpMessageType::Ack),
    ] {
        let req = DhcpRepr {
            message_type: req_type,
            transaction_id: 0x1122_3344,
            secs: 0,
            client_hardware_address: guest_mac,
            client_ip: Ipv4Address::UNSPECIFIED,
            your_ip: Ipv4Address::UNSPECIFIED,
            server_ip: Ipv4Address::UNSPECIFIED,
            router: None,
            subnet_mask: None,
            relay_agent_ip: Ipv4Address::UNSPECIFIED,
            broadcast: true,
            requested_ip: Some(GUEST_IP),
            client_identifier: None,
            server_identifier: None,
            parameter_request_list: None,
            dns_servers: None,
            max_size: None,
            lease_duration: None,
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let mut dhcp_bytes = vec![0u8; req.buffer_len().max(300)];
        let mut pkt = DhcpPacket::new_unchecked(&mut dhcp_bytes);
        req.emit(&mut pkt).unwrap();
        let frame = build_guest_udp(
            guest_mac,
            EthernetAddress::BROADCAST,
            Ipv4Address::UNSPECIFIED,
            68,
            Ipv4Address::BROADCAST,
            67,
            &dhcp_bytes,
        );
        stack.ingest_guest_frame(&frame);
        stack.poll();

        let reply_frame = stack.pop_tx_to_guest().expect("DHCP reply frame");
        let eth = EthernetFrame::new_checked(&reply_frame).unwrap();
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert_eq!(ip.src_addr(), GATEWAY_IP);
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(udp.src_port(), 67);
        assert_eq!(udp.dst_port(), 68);
        let dpkt = DhcpPacket::new_checked(udp.payload()).unwrap();
        let drepr = DhcpRepr::parse(&dpkt).unwrap();
        assert_eq!(drepr.message_type, expect_type);
        assert_eq!(drepr.your_ip, GUEST_IP);
        assert_eq!(drepr.router, Some(GATEWAY_IP));
        assert_eq!(drepr.subnet_mask, Some(SUBNET_MASK));
    }

    // 2. ARP Request for 10.0.2.2 -> ARP Reply with GATEWAY_MAC; DAD probe for 10.0.2.15 -> silent.
    let arp_gw = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: guest_mac,
        source_protocol_addr: GUEST_IP,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: GATEWAY_IP,
    };
    let mut arp_buf = vec![0u8; EthernetFrame::<&[u8]>::buffer_len(arp_gw.buffer_len())];
    let mut eth = EthernetFrame::new_unchecked(&mut arp_buf);
    eth.set_dst_addr(EthernetAddress::BROADCAST);
    eth.set_src_addr(guest_mac);
    eth.set_ethertype(EthernetProtocol::Arp);
    arp_gw.emit(&mut ArpPacket::new_unchecked(eth.payload_mut()));
    stack.ingest_guest_frame(&arp_buf);
    stack.poll();

    let arp_reply = stack.pop_tx_to_guest().expect("ARP reply for gateway");
    let reth = EthernetFrame::new_checked(&arp_reply).unwrap();
    assert_eq!(reth.ethertype(), EthernetProtocol::Arp);
    let rarp = ArpRepr::parse(&ArpPacket::new_checked(reth.payload()).unwrap()).unwrap();
    assert_eq!(
        rarp,
        ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: GATEWAY_MAC,
            source_protocol_addr: GATEWAY_IP,
            target_hardware_addr: guest_mac,
            target_protocol_addr: GUEST_IP,
        }
    );

    // DAD probe for 10.0.2.15 must NOT produce a conflict reply.
    let arp_dad = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: guest_mac,
        source_protocol_addr: Ipv4Address::UNSPECIFIED,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: GUEST_IP,
    };
    let mut dad_buf = vec![0u8; EthernetFrame::<&[u8]>::buffer_len(arp_dad.buffer_len())];
    let mut deth = EthernetFrame::new_unchecked(&mut dad_buf);
    deth.set_dst_addr(EthernetAddress::BROADCAST);
    deth.set_src_addr(guest_mac);
    deth.set_ethertype(EthernetProtocol::Arp);
    arp_dad.emit(&mut ArpPacket::new_unchecked(deth.payload_mut()));
    stack.ingest_guest_frame(&dad_buf);
    stack.poll();
    assert!(stack.pop_tx_to_guest().is_none());

    // 3. `host_loopback = false` drops TCP SYN to 127.0.0.1 completely.
    let syn_lo = build_guest_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        Ipv4Address::new(127, 0, 0, 1),
        TcpRepr {
            src_port: 50000,
            dst_port: 22,
            control: TcpControl::Syn,
            seq_number: smoltcp::wire::TcpSeqNumber(100),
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
    assert!(frame_targets_host_loopback(&syn_lo));
    stack.ingest_guest_frame(&syn_lo);
    stack.poll();
    assert!(stack.pop_tx_to_guest().is_none());
    assert!(stack.tcp_proxies.is_empty());
}

#[test]
fn net_stack_hostfwd_tcp_handshake_and_bidirectional_data() {
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig {
        mac: DEFAULT_GUEST_MAC,
        mtu: 1500,
        host_loopback: false,
        hostfwds: vec![HostFwd { host_port: 0, guest_port: 22 }],
    })
    .unwrap();
    let (host_port, guest_port) = stack.hostfwd_bound_ports()[0];
    assert_eq!(guest_port, 22);
    assert!(host_port > 0);

    // Host client connects to 127.0.0.1:<host_port>.
    let mut client = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, host_port)).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client.write_all(b"SSH-2.0-client\n").unwrap();

    // Poll stack -> accepts client and emits TCP SYN from 10.0.2.2:<ephemeral> to 10.0.2.15:22.
    let mut syn_info = None;
    for _ in 0..20 {
        stack.poll();
        for frame in stack.drain_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            if eth.ethertype() == EthernetProtocol::Ipv4 {
                let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
                if ip.next_header() == IpProtocol::Tcp {
                    let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
                    if tcp.syn() && !tcp.ack() {
                        syn_info = Some((tcp.src_port(), tcp.dst_port(), tcp.seq_number()));
                    }
                }
            }
        }
        if syn_info.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let (host_ephem, dst_port, host_isn) = syn_info.expect("hostfwd emitted TCP SYN");
    assert_eq!(dst_port, 22);

    // Guest sends SYN-ACK back.
    let guest_isn = smoltcp::wire::TcpSeqNumber(5000);
    let syn_ack = build_guest_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        GATEWAY_IP,
        TcpRepr {
            src_port: 22,
            dst_port: host_ephem,
            control: TcpControl::Syn,
            seq_number: guest_isn,
            ack_number: Some(host_isn + 1),
            window_len: 65535,
            window_scale: None,
            max_seg_size: Some(1460),
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: &[],
        },
    );
    stack.ingest_guest_frame(&syn_ack);
    stack.poll();

    // Expect host->guest ACK + payload "SSH-2.0-client\n".
    let mut guest_received = Vec::new();
    for _ in 0..20 {
        stack.poll();
        for frame in stack.drain_tx_to_guest() {
            let eth = EthernetFrame::new_checked(&frame).unwrap();
            if eth.ethertype() == EthernetProtocol::Ipv4 {
                let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
                if ip.next_header() == IpProtocol::Tcp {
                    let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
                    guest_received.extend_from_slice(tcp.payload());
                }
            }
        }
        if guest_received == b"SSH-2.0-client\n" {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(guest_received, b"SSH-2.0-client\n");

    // Guest sends reply banner "SSH-2.0-guest\n" back to host client!
    let guest_reply = build_guest_tcp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        GATEWAY_IP,
        TcpRepr {
            src_port: 22,
            dst_port: host_ephem,
            control: TcpControl::None,
            seq_number: guest_isn + 1,
            ack_number: Some(host_isn + 1 + guest_received.len()),
            window_len: 65535,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            timestamp: None,
            payload: b"SSH-2.0-guest\n",
        },
    );
    stack.ingest_guest_frame(&guest_reply);
    stack.poll();

    let mut host_buf = [0u8; 64];
    let n = client.read(&mut host_buf).unwrap();
    assert_eq!(&host_buf[..n], b"SSH-2.0-guest\n");
}

fn build_arp_request(src_mac: EthernetAddress, spa: Ipv4Address, tpa: Ipv4Address) -> Vec<u8> {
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
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt
}

/// `T-NET-1`: oversized TX descriptor (`u32::MAX` or sum > `MAX_FRAME_LEN`) is dropped with
/// zero large allocation, and 2,000 ARP requests with an empty RX ring keep `tx_to_guest`
/// bounded `<= MAX_TX_TO_GUEST_FRAMES` while incrementing the drop counter.
#[test]
fn t_net_1_tx_oversized_dropped_and_arp_flood_bounded() {
    use crate::layout::RAM_BASE;
    use crate::mem::GuestMemory;
    use crate::virtio::queue::Descriptor;

    // 1. Oversized TX descriptors rejected BEFORE resizing scratch buffer.
    let mem = GuestMemory::new(256 * 1024).expect("allocate test guest memory");
    let mut scratch = Vec::with_capacity(2048);
    let initial_cap = scratch.capacity();

    let huge = [Descriptor { addr: RAM_BASE + 0x1000, len: u32::MAX, write: false }];
    assert_eq!(read_tx_chain(&mem, &huge, &mut scratch), None);
    assert_eq!(scratch.capacity(), initial_cap, "u32::MAX descriptor must not allocate");

    let split_oversize = [
        Descriptor { addr: RAM_BASE + 0x1000, len: 40_000, write: false },
        Descriptor { addr: RAM_BASE + 0x2000, len: 40_000, write: false },
    ];
    assert_eq!(read_tx_chain(&mem, &split_oversize, &mut scratch), None);
    assert_eq!(scratch.capacity(), initial_cap, "multi-desc oversize must not allocate");

    let overflow_chain = [
        Descriptor { addr: RAM_BASE + 0x1000, len: u32::MAX, write: false },
        Descriptor { addr: RAM_BASE + 0x2000, len: 64, write: false },
    ];
    assert_eq!(read_tx_chain(&mem, &overflow_chain, &mut scratch), None);
    assert_eq!(scratch.capacity(), initial_cap);

    // Valid small TX chain reads cleanly.
    let sample = [0x5au8; 64];
    mem.write_bytes(RAM_BASE + 0x1000, &sample).unwrap();
    let valid = [Descriptor { addr: RAM_BASE + 0x1000, len: 64, write: false }];
    assert_eq!(read_tx_chain(&mem, &valid, &mut scratch), Some(64));
    assert_eq!(&scratch[..64], &sample);

    // 2. 2,000 ARP requests with an empty RX ring (never popping tx_to_guest):
    //    queue stays <= 512 frames and drop counter increments.
    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut stack = NetStack::new(VirtioNetConfig::default()).unwrap();
    let arp_normal = build_arp_request(guest_mac, GUEST_IP, GATEWAY_IP);
    let arp_probe = build_arp_request(guest_mac, Ipv4Address::UNSPECIFIED, GATEWAY_IP);

    for i in 0..2000usize {
        if i % 2 == 0 {
            stack.ingest_guest_frame(&arp_normal);
        } else {
            stack.ingest_guest_frame(&arp_probe);
        }
        stack.poll();
    }

    assert!(
        stack.tx_to_guest_len() <= sys::MAX_TX_TO_GUEST_FRAMES,
        "tx_to_guest exceeded cap: {}",
        stack.tx_to_guest_len()
    );
    assert_eq!(stack.tx_to_guest_len(), sys::MAX_TX_TO_GUEST_FRAMES);
    assert!(
        stack.tx_dropped_count() >= 1400,
        "expected >= 1400 dropped ARP replies, got {}",
        stack.tx_dropped_count()
    );

    // Also verify rx_from_guest cap when ingesting without polling.
    stack.drain_tx_to_guest();
    for _ in 0..600 {
        stack.ingest_guest_frame(&arp_normal);
    }
    assert!(stack.rx_dropped_count() >= 300);
}

/// `T-EGRESS-1` (VirtIO-Net): verifies shared `EgressPolicy` (including injected host
/// interface IP, link-local, multicast, directed broadcast), DNS wire validation, and
/// third-party UDP spoof dropping in `NetStack`.
#[test]
fn t_egress_1_virtio_net_egress_dns_and_udp_peer_pinning() {
    use std::net::{IpAddr, UdpSocket};

    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mock_dns = UdpSocket::bind("127.0.0.1:0").unwrap();
    mock_dns.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mock_dns_addr = match mock_dns.local_addr().unwrap() {
        std::net::SocketAddr::V4(v4) => v4,
        std::net::SocketAddr::V6(_) => unreachable!(),
    };

    let mut stack = NetStack::new(VirtioNetConfig {
        mac: DEFAULT_GUEST_MAC,
        mtu: 1500,
        host_loopback: false,
        hostfwds: Vec::new(),
    })
    .unwrap();
    let host_if_ip = Ipv4Addr::new(192, 168, 88, 15);
    stack.egress_mut().inject_host_ipv4_subnet(host_if_ip, Ipv4Addr::new(255, 255, 255, 0));
    stack.set_dns_server(mock_dns_addr);

    // 1. Every blocked IPv4 class must be rejected on outbound UDP and TCP when host_loopback=false.
    let blocked_targets = [
        Ipv4Address::new(127, 0, 0, 1),
        Ipv4Address::new(0, 0, 0, 0),
        GATEWAY_IP,
        DNS_IP, // port != 53
        Ipv4Address::new(10, 0, 2, 255),
        Ipv4Address::new(169, 254, 169, 254),
        Ipv4Address::new(224, 0, 0, 251),
        Ipv4Address::new(255, 255, 255, 255),
        host_if_ip,
        Ipv4Address::new(192, 168, 88, 255),
    ];
    for (idx, &dst) in blocked_targets.iter().enumerate() {
        let udp_f = build_guest_udp(guest_mac, GATEWAY_MAC, GUEST_IP, 45000 + idx as u16, dst, 8080, b"hi");
        stack.ingest_guest_frame(&udp_f);
        let tcp_f = build_guest_tcp(
            guest_mac,
            GATEWAY_MAC,
            GUEST_IP,
            dst,
            TcpRepr {
                src_port: 46000 + idx as u16,
                dst_port: 8080,
                control: TcpControl::Syn,
                seq_number: smoltcp::wire::TcpSeqNumber(1),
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
        stack.ingest_guest_frame(&tcp_f);
    }
    stack.poll();
    assert_eq!(stack.egress_blocked_count(), (blocked_targets.len() * 2) as u64);
    assert!(stack.tcp_proxies.is_empty());
    assert!(stack.udp_flows.is_empty());
    assert!(stack.egress_mut().is_blocked_ip(IpAddr::V4(host_if_ip)));

    // 2. Non-DNS payload on 10.0.2.3:53 is dropped without touching the host DNS socket.
    let bad_dns = build_guest_udp(
        guest_mac,
        GATEWAY_MAC,
        GUEST_IP,
        51000,
        DNS_IP,
        53,
        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    stack.ingest_guest_frame(&bad_dns);
    stack.poll();
    assert_eq!(stack.dns_invalid_dropped_count(), 1);
    let mut rbuf = [0u8; 512];
    assert!(mock_dns.recv_from(&mut rbuf).is_err());

    // 3. Valid DNS query -> third-party spoof dropped, wrong tx_id dropped, valid reply delivered.
    let query = build_dns_query(0x3141, &[b"example", b"org"]);
    let good_dns = build_guest_udp(guest_mac, GATEWAY_MAC, GUEST_IP, 51001, DNS_IP, 53, &query);
    stack.ingest_guest_frame(&good_dns);
    let (n, nat_dns_addr) = mock_dns.recv_from(&mut rbuf).expect("valid DNS query forwarded");
    assert_eq!(&rbuf[..n], query.as_slice());

    let spoofer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut spoof_rsp = query.clone();
    spoof_rsp[2] = 0x81; // QR=1
    spoofer.send_to(&spoof_rsp, nat_dns_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    assert_eq!(stack.udp_spoof_dropped_count(), 1);
    assert!(stack.pop_tx_to_guest().is_none());

    // Wrong tx_id from real DNS server -> dropped.
    let mut bad_tx_rsp = spoof_rsp.clone();
    bad_tx_rsp[0..2].copy_from_slice(&0x9999u16.to_be_bytes());
    mock_dns.send_to(&bad_tx_rsp, nat_dns_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    assert_eq!(stack.dns_invalid_dropped_count(), 2);
    assert!(stack.pop_tx_to_guest().is_none());

    // Matching tx_id + QR=1 from real DNS server -> delivered!
    mock_dns.send_to(&spoof_rsp, nat_dns_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    stack.poll();
    let reply = stack.pop_tx_to_guest().expect("valid DNS response delivered");
    let eth = EthernetFrame::new_checked(&reply).unwrap();
    let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
    assert_eq!(ip.src_addr(), DNS_IP);
    let udp = UdpPacket::new_checked(ip.payload()).unwrap();
    assert_eq!(udp.payload(), spoof_rsp.as_slice());

    // 4. Outbound UDP NAT peer pinning (host_loopback=true to local peer):
    //    third-party datagram dropped, real peer reply delivered.
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let peer_port = peer.local_addr().unwrap().port();
    let mut dev_stack = NetStack::new(VirtioNetConfig {
        mac: DEFAULT_GUEST_MAC,
        mtu: 1500,
        host_loopback: true,
        hostfwds: Vec::new(),
    })
    .unwrap();
    let lo_dst = Ipv4Address::new(127, 0, 0, 1);
    let out_pkt = build_guest_udp(guest_mac, GATEWAY_MAC, GUEST_IP, 54000, lo_dst, peer_port, b"hello");
    dev_stack.ingest_guest_frame(&out_pkt);
    let (n, nat_addr) = peer.recv_from(&mut rbuf).expect("outbound UDP sent");
    assert_eq!(&rbuf[..n], b"hello");
    assert_eq!(
        dev_stack.udp_flow_local_addr((54000, lo_dst, peer_port)).map(|a| a.port()),
        Some(nat_addr.port())
    );

    let spoofer2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    spoofer2.send_to(b"SPOOF", nat_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    dev_stack.poll();
    assert_eq!(dev_stack.udp_spoof_dropped_count(), 1);
    assert!(dev_stack.pop_tx_to_guest().is_none());

    peer.send_to(b"REAL", nat_addr).unwrap();
    thread::sleep(Duration::from_millis(10));
    dev_stack.poll();
    let rx = dev_stack.pop_tx_to_guest().expect("real UDP reply delivered");
    let eth = EthernetFrame::new_checked(&rx).unwrap();
    let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
    let udp = UdpPacket::new_checked(ip.payload()).unwrap();
    assert_eq!(udp.payload(), b"REAL");
}
