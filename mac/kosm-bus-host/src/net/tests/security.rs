// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Security regression tests for Kosm-Net:
//! - `T-NET-2`: GSO/TSO amplification bounds (`gso_size = 1`, `MIN_GSO_MSS`, `MAX_GSO_SEGMENTS`,
//!   `MAX_BATCH_SEGMENTS`)
//! - `T-EGRESS-1`: Shared `EgressPolicy` table test, host interface IP blocking, proxy-ARP
//!   filtering, DNS UDP/TCP wire framing validation, and third-party UDP spoof dropping.

use super::{GuestShm, TempDir};
use crate::net::NetService;
use crate::net::dhcp_dns::{
    DNS_IPV4, DNS_PORT, ETH_HLEN, ETH_P_ARP, ETH_P_IP, GUEST_IPV4, GW_IPV4, GW_MAC, IPPROTO_TCP,
    build_arp_reply, build_ipv4_udp_frame, internet_checksum,
};
use crate::net::egress::{
    EgressPolicy, NatBudget, parse_resolv_conf_servers, validate_dns_query, validate_dns_response,
};
use crate::net::nat::{NetEngine, NetStats};
use crate::net::ring::{
    GsoError, MAX_BATCH_SEGMENTS, MAX_GSO_SEGMENTS, MIN_GSO_MSS, NetRingSet, TX_BATCH_LIMIT, TxFrameMeta,
    init_net_ring, segment_gso_frame,
};
use crate::shm::{Doorbell, PipePair, ShmRegion};
use crate::{HostCallbacks, NetConfig};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE, KOSM_BUS_PAGE_SIZE,
    KOSM_NET_ARENAS_BASE_OFF, KOSM_NET_DESC_F_GSO_TCPV4, KOSM_NET_DESC_F_GSO_TCPV6,
    KOSM_NET_MAX_DOORBELL_QUEUES, KOSM_NET_RING_CTRL_OFF, KOSM_NET_RING_DESC_OFF, KOSM_NET_RING_REGION_SIZE,
    KosmNetDesc, net_arena_size_for_queues, net_rx_queue, net_rx_ring_offset, net_tx_queue,
    net_tx_ring_offset,
};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};
use std::collections::VecDeque;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn build_dns_query(tx_id: u16, labels: &[&[u8]], with_edns0: bool) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1, QR=0, OPCODE=0
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT=0
    pkt.extend_from_slice(&(u16::from(with_edns0)).to_be_bytes()); // ARCOUNT
    for label in labels {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label);
    }
    pkt.push(0); // root terminator
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QTYPE = A
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    if with_edns0 {
        pkt.push(0); // root name
        pkt.extend_from_slice(&41u16.to_be_bytes()); // TYPE = OPT
        pkt.extend_from_slice(&1232u16.to_be_bytes()); // UDP payload size
        pkt.extend_from_slice(&0u32.to_be_bytes()); // extended RCODE / flags
        pkt.extend_from_slice(&0u16.to_be_bytes()); // RDLENGTH = 0
    }
    pkt
}

fn build_dns_response(tx_id: u16, qr: bool, query: &[u8]) -> Vec<u8> {
    let mut rsp = query.to_vec();
    rsp[0..2].copy_from_slice(&tx_id.to_be_bytes());
    let flags: u16 = if qr { 0x8180 } else { 0x0100 };
    rsp[2..4].copy_from_slice(&flags.to_be_bytes());
    rsp
}

fn build_tcpv4_superframe(payload_len: usize) -> Vec<u8> {
    let mut v4 = vec![0u8; 54 + payload_len];
    v4[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
    v4[14] = 0x45;
    v4[18..20].copy_from_slice(&100u16.to_be_bytes());
    v4[23] = IPPROTO_TCP;
    v4[26..30].copy_from_slice(&GUEST_IPV4.octets());
    v4[30..34].copy_from_slice(&Ipv4Addr::new(1, 1, 1, 1).octets());
    v4[34..36].copy_from_slice(&40000u16.to_be_bytes());
    v4[36..38].copy_from_slice(&443u16.to_be_bytes());
    v4[34 + 12] = 0x50;
    v4[34 + 13] = 0x18; // PSH | ACK
    v4
}

pub(in crate::net) fn prepare_test_engine(
    dir: &TempDir,
    num_queues: u16,
) -> (Arc<ShmRegion>, Arc<NetStats>, NetEngine, u32) {
    let cfg = NetConfig { num_queues, ..NetConfig::default() };
    let arena_size = net_arena_size_for_queues(num_queues).unwrap();
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(dir.path(), "kosm-net-sec", KOSM_BUS_BAR4_NET_SIZE as usize)
            .unwrap(),
    );
    shm.zero_range(
        0,
        (KOSM_BUS_PAGE_SIZE + KOSM_NET_MAX_DOORBELL_QUEUES * KOSM_NET_RING_REGION_SIZE) as usize,
    );
    let mut db_arr: [Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize] =
        [const { None }; KOSM_NET_MAX_DOORBELL_QUEUES as usize];
    for q in 0..u32::from(num_queues) {
        let tx_ring = net_tx_ring_offset(q).unwrap();
        let rx_ring = net_rx_ring_offset(q).unwrap();
        let tx_q = net_tx_queue(q).unwrap();
        let rx_q = net_rx_queue(q).unwrap();
        init_net_ring(&shm, tx_ring, tx_q, (u32::from(KOSM_BUS_MSIX_NET_TX_BASE) + q) as u16, true);
        init_net_ring(&shm, rx_ring, rx_q, (u32::from(KOSM_BUS_MSIX_NET_RX_BASE) + q) as u16, false);
        db_arr[tx_q as usize] = Some(Doorbell::new().unwrap());
        db_arr[rx_q as usize] = Some(Doorbell::new().unwrap());
    }
    let stats = Arc::new(NetStats::default());
    let rings = NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), num_queues, arena_size);
    let prepared = NetEngine::prepare(
        &cfg,
        cfg.mtu,
        EthernetAddress(cfg.mac),
        rings,
        Arc::new(db_arr),
        Arc::new(PipePair::new().unwrap()),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&stats),
    )
    .unwrap();
    (shm, stats, prepared.engine, arena_size)
}

/// `T-NET-2`: 256 Kosm-Net TX descriptors with `gso_size = 1` across 4 queues are dropped
/// and counted cleanly with negligible memory allocation and < 10 ms batch latency.
#[test]
fn t_net_2_gso_small_mss_256_descriptors_dropped_fast_and_bounded() {
    let dir = TempDir::new("t_net_2_small_mss");
    let (shm, stats, mut engine, arena_size) = prepare_test_engine(&dir, 4);

    // Put a 65,500-byte TCPv4 super-frame at offset 0 in each of the 4 TX arenas, and
    // queue 64 descriptors per queue (4 * 64 = 256 descriptors) all with `gso_size = 1`.
    let big_frame = build_tcpv4_superframe(65_500 - 54);
    assert_eq!(big_frame.len(), 65_500);

    for q in 0..4u32 {
        let tx_ring = net_tx_ring_offset(q).unwrap();
        let tx_arena = KOSM_NET_ARENAS_BASE_OFF + q * arena_size;
        let arena_ptr = shm.ptr_at(tx_arena as usize, big_frame.len()).unwrap();
        unsafe {
            std::ptr::copy_nonoverlapping(big_frame.as_ptr(), arena_ptr, big_frame.len());
        }
        for i in 0..TX_BATCH_LIMIT {
            let desc = KosmNetDesc {
                data_off: 0,
                data_len: big_frame.len() as u32,
                arena_next: 0,
                flags: KOSM_NET_DESC_F_GSO_TCPV4,
                hdr_len: 54,
                csum_start: 34,
                csum_offset: 16,
                gso_size: 1,
                _pad: 0,
                _reserved: 0,
            };
            let slot_off = (tx_ring + KOSM_NET_RING_DESC_OFF) as usize + i * size_of::<KosmNetDesc>();
            let ptr = shm.ptr_at(slot_off, size_of::<KosmNetDesc>()).unwrap();
            unsafe { std::ptr::write_volatile(ptr.cast::<KosmNetDesc>(), desc) };
        }
        shm.ring_hdr_at(tx_ring as usize).head.store(TX_BATCH_LIMIT as u64, Ordering::Release);
    }

    let t0 = Instant::now();
    let drained = engine.drain_guest_tx_batch();
    let elapsed = t0.elapsed();

    assert_eq!(drained, 256);
    assert_eq!(stats.gso_drops.load(Ordering::Acquire), 256);
    assert!(
        elapsed < Duration::from_millis(10),
        "256 malformed gso_size=1 descriptors took {elapsed:?} (limit < 10 ms)"
    );

    let mut shm_drops = 0u64;
    for q in 0..4u32 {
        let tx_ring = net_tx_ring_offset(q).unwrap();
        let ctrl = shm.net_ring_ctrl_at((tx_ring + KOSM_NET_RING_CTRL_OFF) as usize);
        shm_drops += ctrl.drops.load(Ordering::Acquire);
        assert_eq!(shm.ring_hdr_at(tx_ring as usize).tail.load(Ordering::Acquire), 64);
    }
    assert_eq!(shm_drops, 256);
}

/// `T-NET-2` companion: checks `MIN_GSO_MSS`, `MAX_GSO_SEGMENTS`, conflicting flags,
/// and `MAX_BATCH_SEGMENTS` per-batch throttling without dropping valid frames.
#[test]
fn t_net_2_gso_limits_and_batch_segment_cap() {
    let mut seg_buf = Vec::new();
    let mut emitted = 0usize;

    let small_frame = build_tcpv4_superframe(2000);
    // gso_size == 0, 1, and MIN_GSO_MSS - 1 must all be rejected when GSO flag is set.
    for bad_mss in [0u16, 1, (MIN_GSO_MSS - 1) as u16] {
        let res = segment_gso_frame(
            &small_frame,
            TxFrameMeta { flags: KOSM_NET_DESC_F_GSO_TCPV4, gso_size: bad_mss },
            &mut seg_buf,
            |_| emitted += 1,
        );
        assert_eq!(res, Err(GsoError::SmallMss));
    }
    assert_eq!(emitted, 0);

    // Payload requiring > MAX_GSO_SEGMENTS (65 segments at MIN_GSO_MSS) must be rejected.
    let too_many_payload = MIN_GSO_MSS * (MAX_GSO_SEGMENTS + 1);
    let oversized_gso = build_tcpv4_superframe(too_many_payload);
    let res = segment_gso_frame(
        &oversized_gso,
        TxFrameMeta { flags: KOSM_NET_DESC_F_GSO_TCPV4, gso_size: MIN_GSO_MSS as u16 },
        &mut seg_buf,
        |_| emitted += 1,
    );
    assert_eq!(res, Err(GsoError::TooManySegments));
    assert_eq!(emitted, 0);

    // Both v4 and v6 GSO flags set simultaneously -> MalformedFrame.
    let res = segment_gso_frame(
        &small_frame,
        TxFrameMeta { flags: KOSM_NET_DESC_F_GSO_TCPV4 | KOSM_NET_DESC_F_GSO_TCPV6, gso_size: 1460 },
        &mut seg_buf,
        |_| emitted += 1,
    );
    assert_eq!(res, Err(GsoError::MalformedFrame));
    assert_eq!(emitted, 0);

    // Batch cap: 8 valid 45-segment TSO frames (360 segments total > MAX_BATCH_SEGMENTS=256).
    // First batch stops cleanly at 5 descriptors (225 segments); second batch finishes the remaining 3.
    let dir = TempDir::new("t_net_2_batch_cap");
    let (shm, stats, mut engine, _arena_size) = prepare_test_engine(&dir, 1);
    let valid_super = build_tcpv4_superframe(45 * 1400);
    let tx_ring = net_tx_ring_offset(0).unwrap();
    let tx_arena = KOSM_NET_ARENAS_BASE_OFF;
    let arena_ptr = shm.ptr_at(tx_arena as usize, valid_super.len()).unwrap();
    unsafe {
        std::ptr::copy_nonoverlapping(valid_super.as_ptr(), arena_ptr, valid_super.len());
    }
    for i in 0..8usize {
        let desc = KosmNetDesc {
            data_off: 0,
            data_len: valid_super.len() as u32,
            arena_next: 0,
            flags: KOSM_NET_DESC_F_GSO_TCPV4,
            gso_size: 1400,
            ..Default::default()
        };
        let slot_off = (tx_ring + KOSM_NET_RING_DESC_OFF) as usize + i * size_of::<KosmNetDesc>();
        let ptr = shm.ptr_at(slot_off, size_of::<KosmNetDesc>()).unwrap();
        unsafe { std::ptr::write_volatile(ptr.cast::<KosmNetDesc>(), desc) };
    }
    shm.ring_hdr_at(tx_ring as usize).head.store(8, Ordering::Release);

    let first_drained = engine.drain_guest_tx_batch();
    assert_eq!(first_drained, MAX_BATCH_SEGMENTS / 45); // 5 descriptors = 225 segments <= 256
    assert_eq!(stats.gso_drops.load(Ordering::Acquire), 0);
    assert_eq!(shm.ring_hdr_at(tx_ring as usize).tail.load(Ordering::Acquire), 5);

    let second_drained = engine.drain_guest_tx_batch();
    assert_eq!(second_drained, 3);
    assert_eq!(stats.gso_drops.load(Ordering::Acquire), 0);
    assert_eq!(shm.ring_hdr_at(tx_ring as usize).tail.load(Ordering::Acquire), 8);

    // End-to-end NetService verification: gso_size = 1 frame is counted by gso_drop_count().
    let dir_svc = TempDir::new("t_net_2_svc");
    let svc =
        NetService::start(dir_svc.path(), &NetConfig::default(), Arc::new(HostCallbacks::default())).unwrap();
    let mut gshm = GuestShm::map(svc.shm_fd());
    assert!(gshm.send_tx(&svc, 0, &small_frame, KOSM_NET_DESC_F_GSO_TCPV4, 1));
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.gso_drop_count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(svc.gso_drop_count(), 1);
}

/// `T-EGRESS-1` (Table Test): verifies every blocked IP class, injected host interface IPs,
/// directed subnet broadcasts, real `getifaddrs()` discovery, DNS framing, and `/etc/resolv.conf`.
#[test]
fn t_egress_1_policy_table_and_dns_wire_validation() {
    let mut policy = EgressPolicy::new(false);
    // Inject synthetic host Mac interface subnet (en0-style) + IPv6 interface IP.
    let host_v4 = Ipv4Addr::new(192, 168, 77, 10);
    let host_mask = Ipv4Addr::new(255, 255, 255, 0);
    let host_bcast = Ipv4Addr::new(192, 168, 77, 255);
    let host_v6: Ipv6Addr = "2606:4700:4700::9999".parse().unwrap();
    policy.inject_host_ipv4_subnet(host_v4, host_mask);
    policy.inject_host_ip(IpAddr::V6(host_v6));

    // Real getifaddrs() snapshot must discover at least one local interface IP and block all of them.
    let discovered = policy.host_interface_ips();
    assert!(!discovered.is_empty(), "getifaddrs should discover at least lo0");
    for ip in &discovered {
        assert!(
            policy.is_blocked_ip(*ip),
            "discovered host IP {ip} must be blocked when host_loopback=false"
        );
    }

    // Comprehensive table: (label, ip_str, expected_blocked_when_host_loopback_false)
    let cases: &[(&str, &str, bool)] = &[
        // Loopback
        ("ipv4 loopback 127.0.0.1", "127.0.0.1", true),
        ("ipv4 loopback 127.0.1.1", "127.0.1.1", true),
        ("ipv4 loopback 127.255.255.254", "127.255.255.254", true),
        ("ipv6 loopback ::1", "::1", true),
        // Unspecified
        ("ipv4 unspecified 0.0.0.0", "0.0.0.0", true),
        ("ipv4 this-net 0.1.2.3", "0.1.2.3", true),
        ("ipv6 unspecified ::", "::", true),
        // Virtual NAT gateway, DNS, guest, subnet net/broadcast
        ("nat gw 10.0.2.2", "10.0.2.2", true),
        ("nat dns 10.0.2.3", "10.0.2.3", true),
        ("nat net 10.0.2.0", "10.0.2.0", true),
        ("nat guest 10.0.2.15", "10.0.2.15", true),
        ("nat directed broadcast 10.0.2.255", "10.0.2.255", true),
        // Link-local & cloud metadata
        ("ipv4 link-local 169.254.0.1", "169.254.0.1", true),
        ("cloud metadata 169.254.169.254", "169.254.169.254", true),
        ("ipv6 link-local fe80::1", "fe80::1", true),
        ("ipv6 link-local gw fe80::2", "fe80::2", true),
        ("ipv6 link-local upper febf::1", "febf::1", true),
        // Multicast & Broadcast
        ("ipv4 multicast 224.0.0.1", "224.0.0.1", true),
        ("ipv4 mDNS 224.0.0.251", "224.0.0.251", true),
        ("ipv4 SSDP 239.255.255.250", "239.255.255.250", true),
        ("ipv4 class-E 240.0.0.1", "240.0.0.1", true),
        ("ipv4 limited broadcast 255.255.255.255", "255.255.255.255", true),
        ("ipv6 multicast all-nodes ff02::1", "ff02::1", true),
        ("ipv6 mDNS ff02::fb", "ff02::fb", true),
        // Injected host interface IPs and directed subnet broadcast
        ("injected host v4", "192.168.77.10", true),
        ("injected host directed broadcast", "192.168.77.255", true),
        ("injected host v6", "2606:4700:4700::9999", true),
        // Another private network, like 10.0.0.0/8 and its like over IPv4
        ("private v4 192.168.88.1", "192.168.88.1", false),
        ("private v6 fd12:3456::1", "fd12:3456::1", false),
        // IPv4-mapped IPv6 (recursive IPv4 checks!)
        ("ipv4-mapped loopback", "::ffff:127.0.0.1", true),
        ("ipv4-mapped unspecified", "::ffff:0.0.0.0", true),
        ("ipv4-mapped nat gw", "::ffff:10.0.2.2", true),
        ("ipv4-mapped nat dns", "::ffff:10.0.2.3", true),
        ("ipv4-mapped link-local", "::ffff:169.254.169.254", true),
        ("ipv4-mapped mDNS", "::ffff:224.0.0.251", true),
        ("ipv4-mapped broadcast", "::ffff:255.255.255.255", true),
        ("ipv4-mapped injected host v4", "::ffff:192.168.77.10", true),
        ("ipv4-mapped injected host bcast", "::ffff:192.168.77.255", true),
        ("ipv4-mapped public 1.1.1.1", "::ffff:1.1.1.1", false),
        // IPv6 transition, embedded, deprecated, documentation, benchmark, discard
        ("ipv4-compatible loopback", "::127.0.0.1", true),
        ("ipv4-compatible public", "::1.1.1.1", true),
        ("ipv4-translated SIIT", "::ffff:0:1.1.1.1", true),
        ("NAT64 well-known loopback", "64:ff9b::127.0.0.1", true),
        ("NAT64 well-known public", "64:ff9b::1.1.1.1", true),
        ("NAT64 local-use", "64:ff9b:1::1", true),
        ("6to4 loopback", "2002:7f00:0001::1", true),
        ("6to4 public", "2002:0101:0101::1", true),
        ("Teredo", "2001:0000:4136:e378::1", true),
        ("site-local fec0::1", "fec0::1", true),
        ("site-local gw fec0::2", "fec0::2", true),
        ("site-local dns fec0::3", "fec0::3", true),
        ("site-local upper feff::1", "feff::1", true),
        // Unified ULA virtual gateway, DNS, and subnet-router anycast
        ("ula prefix anycast fd00:10:0:2::", "fd00:10:0:2::", true),
        ("ula gw fd00:10:0:2::2", "fd00:10:0:2::2", true),
        ("ula dns fd00:10:0:2::3", "fd00:10:0:2::3", true),
        ("ipv4 TEST-NET-1", "192.0.2.1", true),
        ("ipv4 TEST-NET-2", "198.51.100.1", true),
        ("ipv4 TEST-NET-3", "203.0.113.1", true),
        ("ipv4 benchmarking", "198.18.0.1", true),
        ("ipv6 documentation", "2001:db8::1", true),
        ("ipv6 benchmarking", "2001:2::1", true),
        ("ipv6 discard-only", "100::1", true),
        // Public routable unicast (allowed)
        ("public v4 1.1.1.1", "1.1.1.1", false),
        ("public v4 8.8.8.8", "8.8.8.8", false),
        ("public v6 cloudflare", "2606:4700:4700::1111", false),
    ];

    for &(label, ip_str, expected_blocked) in cases {
        let ip: IpAddr = ip_str.parse().unwrap();
        assert_eq!(
            policy.is_blocked_ip(ip),
            expected_blocked,
            "case '{label}' ({ip_str}) expected blocked={expected_blocked}"
        );
    }

    // With host_loopback=true: loopback & injected host IP are allowed, while unspecified,
    // link-local, multicast, broadcast, and transition prefixes remain blocked.
    let mut dev_policy = EgressPolicy::new(true);
    dev_policy.inject_host_ipv4_subnet(host_v4, host_mask);
    assert!(!dev_policy.is_blocked_v4(Ipv4Addr::LOCALHOST));
    assert!(!dev_policy.is_blocked_v4(host_v4));
    assert!(dev_policy.is_blocked_v4(host_bcast));
    assert!(dev_policy.is_blocked_v4(Ipv4Addr::UNSPECIFIED));
    assert!(dev_policy.is_blocked_v4(Ipv4Addr::new(169, 254, 169, 254)));
    assert!(dev_policy.is_blocked_v4(Ipv4Addr::new(224, 0, 0, 251)));
    assert!(!dev_policy.is_blocked_v6(crate::net::egress::GUEST_GW_IPV6_ULA));
    assert!(dev_policy.is_blocked_v6(crate::net::egress::GUEST_DNS_IPV6_ULA));
    assert!(dev_policy.is_blocked_v6(crate::net::egress::GUEST_IPV6_ULA_PREFIX));

    // DNS wire framing validation checks.
    let valid_q = build_dns_query(0x4242, &[b"example", b"com"], false);
    assert_eq!(validate_dns_query(&valid_q), Some(0x4242));
    let valid_edns = build_dns_query(0x7777, &[b"_http", b"_tcp", b"example", b"org"], true);
    assert_eq!(validate_dns_query(&valid_edns), Some(0x7777));

    // Reject non-DNS, truncated, oversized, QR=1, QDCOUNT=0, ANCOUNT>0, trailing bytes, bad pointers.
    assert_eq!(validate_dns_query(b"GET / HTTP/1.1\r\n\r\n"), None);
    assert_eq!(validate_dns_query(&[0u8; 11]), None);
    assert_eq!(validate_dns_query(&vec![0u8; 4097]), None);
    let mut qr1 = valid_q.clone();
    qr1[2] |= 0x80;
    assert_eq!(validate_dns_query(&qr1), None);
    let mut qd0 = valid_q.clone();
    qd0[5] = 0;
    assert_eq!(validate_dns_query(&qd0), None);
    let mut an1 = valid_q.clone();
    an1[7] = 1;
    assert_eq!(validate_dns_query(&an1), None);
    let mut trailing = valid_q.clone();
    trailing.extend_from_slice(b"SMUGGLED");
    assert_eq!(validate_dns_query(&trailing), None);
    let mut bad_ptr = vec![0x11, 0x22, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0xc0, 0x0c, 0, 1, 0, 1];
    assert_eq!(validate_dns_query(&bad_ptr), None); // self-pointing compression cycle
    bad_ptr[12] = 0x40; // reserved label bits
    assert_eq!(validate_dns_query(&bad_ptr), None);

    // DNS response validation: matching tx_id + QR == 1 required.
    let good_rsp = build_dns_response(0x4242, true, &valid_q);
    assert!(validate_dns_response(&good_rsp, 0x4242));
    assert!(!validate_dns_response(&good_rsp, 0x9999));
    let qr0_rsp = build_dns_response(0x4242, false, &valid_q);
    assert!(!validate_dns_response(&qr0_rsp, 0x4242));

    // resolv.conf parsing rejects unsafe entries and pins port 53.
    let parsed = parse_resolv_conf_servers(
        "# comment\nnameserver 0.0.0.0\nnameserver 169.254.169.254\nnameserver fe80::1%en0\nnameserver 224.0.0.251\nnameserver 127.0.0.1\nnameserver 9.9.9.9\n",
    );
    assert_eq!(
        parsed,
        vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)), 53),
        ]
    );

    // NAT socket budget scales safely under RLIMIT_NOFILE.
    let budget = NatBudget::for_current_rlimit(512);
    assert!(budget.total_sockets >= 16 && budget.total_sockets <= 512);
    assert!(budget.max_tcp <= budget.total_sockets);
}

/// `T-EGRESS-1` (Kosm-Net E2E): verifies injected host IP blocking, proxy-ARP suppression,
/// DNS UDP/TCP non-DNS rejection, DNS response peer/tx_id pinning, and UDP NAT third-party
/// spoof dropping on a live `NetService`.
#[test]
fn t_egress_1_kosm_net_host_ip_dns_validation_and_udp_peer_pinning() {
    let dir = TempDir::new("t_egress_1_kosm");
    let mock_dns_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    mock_dns_udp.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let dns_port = mock_dns_udp.local_addr().unwrap().port();
    let mock_dns_tcp = TcpListener::bind(("127.0.0.1", dns_port)).ok();
    if let Some(ref l) = mock_dns_tcp {
        l.set_nonblocking(true).unwrap();
    }

    let injected_host_ip = Ipv4Addr::new(192, 168, 77, 10);
    let cfg = NetConfig { host_loopback: false, ..NetConfig::default() };
    let guest_mac = EthernetAddress(cfg.mac);
    let svc = NetService::start_with_test_overrides(
        dir.path(),
        &cfg,
        Arc::new(HostCallbacks::default()),
        vec![IpAddr::V4(injected_host_ip)],
        Some(vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), dns_port)]),
    )
    .unwrap();
    let mut shm = GuestShm::map(svc.shm_fd());

    // 1. Injected host interface IP is blocked on outbound UDP and proxy-ARP.
    let udp_to_host_ip =
        build_ipv4_udp_frame(guest_mac, GW_MAC, GUEST_IPV4, injected_host_ip, 50000, 8080, 1, b"probe")
            .unwrap();
    assert!(shm.send_tx(&svc, 0, &udp_to_host_ip, 0, 0));

    let make_arp = |tpa: Ipv4Addr| -> [u8; 42] {
        let mut f = [0u8; 42];
        f[0..6].copy_from_slice(&[0xff; 6]);
        f[6..12].copy_from_slice(&guest_mac.0);
        f[12..14].copy_from_slice(&ETH_P_ARP.to_be_bytes());
        f[14..16].copy_from_slice(&1u16.to_be_bytes());
        f[16..18].copy_from_slice(&ETH_P_IP.to_be_bytes());
        f[18] = 6;
        f[19] = 4;
        f[20..22].copy_from_slice(&1u16.to_be_bytes());
        f[22..28].copy_from_slice(&guest_mac.0);
        f[28..32].copy_from_slice(&GUEST_IPV4.octets());
        f[38..42].copy_from_slice(&tpa.octets());
        f
    };
    for blocked_arp in [injected_host_ip, Ipv4Addr::new(169, 254, 169, 254), Ipv4Addr::LOCALHOST] {
        assert!(shm.send_tx(&svc, 0, &make_arp(blocked_arp), 0, 0));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.blocked_loopback_count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(svc.blocked_loopback_count() >= 1);
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(80)).is_none());

    // 2. Non-DNS UDP payload to 10.0.2.3:53 is rejected before touching loopback DNS stub!
    let bogus_dns = build_ipv4_udp_frame(
        guest_mac,
        GW_MAC,
        GUEST_IPV4,
        DNS_IPV4,
        51000,
        DNS_PORT,
        2,
        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .unwrap();
    assert!(shm.send_tx(&svc, 0, &bogus_dns, 0, 0));
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.dns_invalid_drop_count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(svc.dns_invalid_drop_count() >= 1);
    let mut recv_buf = [0u8; 512];
    assert!(mock_dns_udp.recv_from(&mut recv_buf).is_err(), "non-DNS UDP must never reach resolver");

    // 3. Valid DNS UDP query -> third-party spoofed reply DROPPED, wrong tx_id DROPPED,
    //    real resolver response with matching tx_id + QR=1 DELIVERED.
    let valid_q = build_dns_query(0xabcd, &[b"example", b"com"], false);
    let dns_frame =
        build_ipv4_udp_frame(guest_mac, GW_MAC, GUEST_IPV4, DNS_IPV4, 51001, DNS_PORT, 3, &valid_q).unwrap();
    assert!(shm.send_tx(&svc, 0, &dns_frame, 0, 0));
    let (n, nat_dns_addr) = mock_dns_udp.recv_from(&mut recv_buf).expect("valid DNS query forwarded");
    assert_eq!(&recv_buf[..n], valid_q.as_slice());

    // Third-party spoofer sends a matching tx_id + QR=1 reply from a DIFFERENT port -> DROPPED!
    let spoofer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let spoofed_rsp = build_dns_response(0xabcd, true, &valid_q);
    spoofer.send_to(&spoofed_rsp, nat_dns_addr).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.udp_spoof_drop_count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(svc.udp_spoof_drop_count() >= 1);
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(60)).is_none());

    // Wrong tx_id from real resolver -> DROPPED!
    let prev_invalid = svc.dns_invalid_drop_count();
    let wrong_tx_rsp = build_dns_response(0x9999, true, &valid_q);
    mock_dns_udp.send_to(&wrong_tx_rsp, nat_dns_addr).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.dns_invalid_drop_count() <= prev_invalid && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(svc.dns_invalid_drop_count() > prev_invalid);
    assert!(shm.recv_rx_timeout(&svc, Duration::from_millis(60)).is_none());

    // Real resolver sends matching tx_id + QR=1 -> DELIVERED to guest!
    let good_rsp = build_dns_response(0xabcd, true, &valid_q);
    mock_dns_udp.send_to(&good_rsp, nat_dns_addr).unwrap();
    let (_, rx_frame, _) = shm.recv_rx_timeout(&svc, Duration::from_secs(2)).expect("valid DNS reply");
    assert_eq!(&rx_frame[ETH_HLEN + 20 + 8..], good_rsp.as_slice());

    // 4. Non-DNS TCP payload to 10.0.2.3:53 is aborted before connecting to loopback TCP resolver!
    if let Some(tcp_dns_listener) = mock_dns_tcp {
        let prev_invalid_tcp = svc.dns_invalid_drop_count();
        struct GDev(VecDeque<Vec<u8>>, VecDeque<Vec<u8>>);
        struct R(Vec<u8>);
        impl RxToken for R {
            fn consume<T, F: FnOnce(&[u8]) -> T>(self, f: F) -> T {
                f(&self.0)
            }
        }
        struct T<'a>(&'a mut VecDeque<Vec<u8>>);
        impl TxToken for T<'_> {
            fn consume<O, F: FnOnce(&mut [u8]) -> O>(self, len: usize, f: F) -> O {
                let mut b = vec![0u8; len];
                let o = f(&mut b);
                self.0.push_back(b);
                o
            }
        }
        impl Device for GDev {
            type RxToken<'a> = R;
            type TxToken<'a> = T<'a>;
            fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
                Some((R(self.0.pop_front()?), T(&mut self.1)))
            }
            fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
                Some(T(&mut self.1))
            }
            fn capabilities(&self) -> DeviceCapabilities {
                let mut c = DeviceCapabilities::default();
                c.medium = Medium::Ethernet;
                c.max_transmission_unit = 1514;
                let mut cs = ChecksumCapabilities::default();
                cs.ipv4 = Checksum::Both;
                cs.tcp = Checksum::None;
                c.checksum = cs;
                c
            }
        }
        let mut gdev = GDev(VecDeque::new(), VecDeque::new());
        let t0 = Instant::now();
        let mut giface = Interface::new(
            IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
            &mut gdev,
            SmolInstant::from_micros(0),
        );
        giface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
        });
        gdev.0.push_back(build_arp_reply(GW_MAC, DNS_IPV4, guest_mac, GUEST_IPV4).to_vec());
        let mut gsockets = SocketSet::new(Vec::new());
        let mut gsock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; 4096]),
            tcp::SocketBuffer::new(vec![0u8; 4096]),
        );
        gsock
            .connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(DNS_IPV4), DNS_PORT), 52_000)
            .unwrap();
        let gh = gsockets.add(gsock);
        let mut sent = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while svc.dns_invalid_drop_count() <= prev_invalid_tcp && Instant::now() < deadline {
            while let Some((_, pkt, _)) = shm.try_recv_rx(&svc) {
                gdev.0.push_back(pkt);
            }
            let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
            let _ = giface.poll(now, &mut gdev, &mut gsockets);
            let sock = gsockets.get_mut::<tcp::Socket>(gh);
            if !sent && sock.can_send() {
                let _ = sock.send_slice(b"GET / HTTP/1.1\r\n\r\n");
                sent = true;
            }
            let _ = giface.poll_egress(now, &mut gdev, &mut gsockets);
            while let Some(pkt) = gdev.1.pop_front() {
                let _ = shm.send_tx(&svc, 0, &pkt, 0, 0);
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(svc.dns_invalid_drop_count() > prev_invalid_tcp);
        assert!(tcp_dns_listener.accept().is_err(), "non-DNS TCP stream must never connect to resolver");
    }

    drop(svc);

    // 5. Outbound UDP NAT peer pinning: third-party spoofed UDP datagram dropped, real peer delivered.
    let dir2 = TempDir::new("t_egress_1_udp_pin");
    let peer_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    peer_sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let peer_port = peer_sock.local_addr().unwrap().port();
    let cfg2 = NetConfig { host_loopback: true, ..NetConfig::default() };
    let svc2 = NetService::start(dir2.path(), &cfg2, Arc::new(HostCallbacks::default())).unwrap();
    let mut shm2 = GuestShm::map(svc2.shm_fd());

    let out_udp = build_ipv4_udp_frame(
        guest_mac,
        GW_MAC,
        GUEST_IPV4,
        Ipv4Addr::LOCALHOST,
        55_555,
        peer_port,
        10,
        b"ping-peer",
    )
    .unwrap();
    assert!(shm2.send_tx(&svc2, 0, &out_udp, 0, 0));

    let (n, nat_ephemeral) = peer_sock.recv_from(&mut recv_buf).expect("outbound UDP reached peer");
    assert_eq!(&recv_buf[..n], b"ping-peer");

    // Spoofer sends from a different port -> MUST BE DROPPED.
    let spoofer2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    spoofer2.send_to(b"SPOOFED-THIRD-PARTY", nat_ephemeral).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc2.udp_spoof_drop_count() < 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(svc2.udp_spoof_drop_count() >= 1);
    assert!(shm2.recv_rx_timeout(&svc2, Duration::from_millis(60)).is_none());

    // Legitimate peer replies -> MUST BE DELIVERED.
    peer_sock.send_to(b"LEGIT-REPLY", nat_ephemeral).unwrap();
    let (_, rx_udp, _) = shm2.recv_rx_timeout(&svc2, Duration::from_secs(2)).expect("real UDP reply");
    assert_eq!(&rx_udp[ETH_HLEN + 20 + 8..], b"LEGIT-REPLY");

    // Verify spoofed guest src_ip != 10.0.2.15 is dropped on non-DHCP traffic.
    let mut spoof_src =
        build_ipv4_udp_frame(guest_mac, GW_MAC, GW_IPV4, Ipv4Addr::LOCALHOST, 55_556, peer_port, 11, b"bad")
            .unwrap();
    spoof_src[ETH_HLEN + 10] = 0;
    spoof_src[ETH_HLEN + 11] = 0;
    let csum = internet_checksum(&spoof_src[ETH_HLEN..ETH_HLEN + 20]);
    spoof_src[ETH_HLEN + 10..ETH_HLEN + 12].copy_from_slice(&csum.to_be_bytes());
    assert!(shm2.send_tx(&svc2, 0, &spoof_src, 0, 0));
    peer_sock.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
    assert!(peer_sock.recv_from(&mut recv_buf).is_err(), "spoofed guest src_ip must be dropped");
}
