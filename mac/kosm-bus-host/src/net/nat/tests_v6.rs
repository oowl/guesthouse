// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the NAT promises for TCP over IPv6, frame by frame on an engine that no thread runs.

use super::*;
use crate::net::dhcp_dns::{ETH_P_IPV6, GW_IPV6_ULA, IPPROTO_ICMPV6, IPPROTO_TCP};
use crate::net::tests::{TempDir, prepare_test_engine};
use crate::shm::ShmRegion;
use guesthouse_kosm_bus_proto::{
    KOSM_NET_ARENAS_BASE_OFF, KOSM_NET_RING_DESC_OFF, KOSM_NET_RING_ENTRIES, KosmNetDesc, net_rx_ring_offset,
};
use std::net::TcpListener;

const GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x10, 0, 2, 0, 0, 0, 0x15);
const NEXT_HEADER: usize = ETH_HLEN + 6;
const TRANSPORT: usize = ETH_HLEN + 40;
const TCP_FLAGS: usize = TRANSPORT + 13;
const RST: u8 = 0x04;
const SYN_ACK: u8 = 0x12;

struct Nat {
    engine: NetEngine,
    shm: Arc<ShmRegion>,
    stats: Arc<NetStats>,
    arena_size: u32,
    read: u64,
    _dir: TempDir,
}

impl Nat {
    fn new(host_loopback: bool) -> Self {
        let dir = TempDir::new("nat_v6");
        let (shm, stats, mut engine, arena_size) = prepare_test_engine(&dir, 1);
        engine.egress = EgressPolicy::new(host_loopback);
        Self { engine, shm, stats, arena_size, read: 0, _dir: dir }
    }

    fn syn(&mut self, to: Ipv6Addr, port: u16, from_port: u16) {
        let mut frame = vec![0u8; TRANSPORT + 20];
        frame[..6].copy_from_slice(&GW_MAC.0);
        frame[6..12].copy_from_slice(&self.engine.guest_mac.0);
        frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        frame[ETH_HLEN] = 0x60;
        frame[ETH_HLEN + 5] = 20;
        frame[NEXT_HEADER] = IPPROTO_TCP;
        frame[ETH_HLEN + 7] = 64;
        frame[ETH_HLEN + 8..ETH_HLEN + 24].copy_from_slice(&GUEST_V6.octets());
        frame[ETH_HLEN + 24..TRANSPORT].copy_from_slice(&to.octets());
        frame[TRANSPORT..TRANSPORT + 2].copy_from_slice(&from_port.to_be_bytes());
        frame[TRANSPORT + 2..TRANSPORT + 4].copy_from_slice(&port.to_be_bytes());
        frame[TRANSPORT + 12] = 0x50;
        frame[TCP_FLAGS] = 0x02;
        self.engine.process_guest_frame(&frame);
    }

    /// Lets the NAT send, and gives the frames the guest got since the last time.
    fn answers(&mut self) -> Vec<Vec<u8>> {
        let now = self.engine.smol_now();
        self.engine.iface.poll(now, &mut self.engine.dev, &mut self.engine.sockets);
        let ring = net_rx_ring_offset(0).unwrap();
        // Behind the one queue's arena the other way.
        let arena = KOSM_NET_ARENAS_BASE_OFF + self.arena_size;
        let head = self.shm.ring_hdr_at(ring as usize).head.load(Ordering::Acquire);
        let mut frames = Vec::new();
        while self.read < head {
            let slot = (self.read % u64::from(KOSM_NET_RING_ENTRIES)) as usize;
            let at = (ring + KOSM_NET_RING_DESC_OFF) as usize + slot * size_of::<KosmNetDesc>();
            let from = self.shm.ptr_at(at, size_of::<KosmNetDesc>()).unwrap();
            // SAFETY: `ptr_at` checked the range, and nothing writes to the ring now.
            let desc = unsafe { std::ptr::read_volatile(from.cast::<KosmNetDesc>()) };
            let len = desc.data_len as usize;
            let from = self.shm.ptr_at((arena + desc.data_off) as usize, len).unwrap();
            // SAFETY: as above.
            frames.push(unsafe { std::slice::from_raw_parts(from, len) }.to_vec());
            self.read += 1;
        }
        frames
    }
}

fn tcp_flags(frames: &[Vec<u8>]) -> Vec<u8> {
    frames.iter().filter(|f| f[NEXT_HEADER] == IPPROTO_TCP).map(|f| f[TCP_FLAGS]).collect()
}

#[test]
fn an_ipv6_connection_to_the_host_or_a_link_is_never_opened() {
    let listener = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let host_v4 = Ipv4Addr::new(192, 168, 77, 10);
    let (host_v6, host_ula) = ("2606:4700:4700::9999", "fd12:3456::10");
    let mut nat = Nat::new(false);
    nat.engine.egress.inject_host_ip(host_v4.into());
    for host in [host_v6, host_ula] {
        nat.engine.egress.inject_host_ip(host.parse().unwrap());
    }
    let blocked = [
        "::1",
        "::",
        "::127.0.0.1",
        "::ffff:127.0.0.1",
        "::ffff:127.1.2.3",
        "::ffff:0.0.0.0",
        "::ffff:10.0.2.2",
        "::ffff:169.254.169.254",
        "::ffff:192.168.77.10",
        "::ffff:0:127.0.0.1",
        "64:ff9b::127.0.0.1",
        "2002:7f00:1::1",
        "fe80::1",
        "fe80::2",
        "fec0::2",
        "ff02::1",
        "fd00:10:0:2::2",
        "fd00:10:0:2::",
        host_v6,
        host_ula,
    ];
    for (count, to) in (1..).zip(blocked) {
        nat.syn(to.parse().unwrap(), port, 40_000 + count as u16);
        assert_eq!(nat.stats.blocked_loopback.load(Ordering::Relaxed), count, "{to}");
        assert!(nat.engine.tcp_conns.is_empty(), "{to}");
        assert!(nat.answers().is_empty(), "{to} is not even refused");
    }
    assert!(listener.accept().is_err());
}

#[test]
fn ipv6_connections_have_the_limits_ipv4_ones_have() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    nat.engine.budget = NatBudget { max_tcp: 2, ..NatBudget::from_total(16) };
    for from_port in 40_000..40_002 {
        nat.syn(GW_IPV6_ULA, port, from_port);
    }
    assert_eq!(tcp_flags(&nat.answers()), [SYN_ACK, SYN_ACK]);
    nat.syn(GW_IPV6_ULA, port, 40_002);
    assert_eq!(nat.engine.tcp_conns.len(), 2);
    let refused = tcp_flags(&nat.answers());
    assert_eq!(refused.len(), 1);
    assert_ne!(refused[0] & RST, 0);

    // The memory for buffers is one sum too.
    nat.engine.budget = NatBudget::from_total(512);
    nat.engine.tcp_buf_bytes = usize::MAX;
    nat.syn(GW_IPV6_ULA, port, 40_003);
    assert_eq!(nat.engine.tcp_conns.len(), 2);
}

#[test]
fn a_guest_that_was_quiet_is_found_again_over_ipv6() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let mut nat = Nat::new(true);
    nat.syn(GW_IPV6_ULA, listener.local_addr().unwrap().port(), 40_000);
    assert_eq!(tcp_flags(&nat.answers()), [SYN_ACK]);

    // Longer than smoltcp keeps a neighbour. It has the handshake's answer to send again by now.
    nat.engine.start_time -= Duration::from_secs(61);
    let asked = nat.answers();
    assert_eq!(asked.len(), 1);
    assert_eq!((asked[0][NEXT_HEADER], asked[0][TRANSPORT]), (IPPROTO_ICMPV6, 135), "a solicitation");

    let mut advert = [0u8; 32];
    advert[0] = 136;
    advert[4] = 0x60; // Solicited, override
    advert[8..24].copy_from_slice(&GUEST_V6.octets());
    advert[24..26].copy_from_slice(&[2, 1]);
    advert[26..].copy_from_slice(&nat.engine.guest_mac.0);
    let mac = nat.engine.guest_mac;
    let answer = build_ipv6_icmp_frame(mac, GW_MAC, GUEST_V6, GW_IPV6_ULA, 255, &advert).unwrap();
    nat.engine.process_guest_frame(&answer);
    assert_eq!(tcp_flags(&nat.answers()), [SYN_ACK]);
}
