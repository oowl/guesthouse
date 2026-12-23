// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! IPv6 support for `virtio-net`: SLAAC Router Advertisement (`fd00:10:0:2::/64`),
//! Neighbor Discovery (NS -> NA), local & NAT ICMPv6 Echo, IPv6 DNS/UDP/TCP NAT,
//! and shared `EgressPolicy` filtering.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use smoltcp::socket::tcp::Socket as TcpSocket;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpEndpoint, IpProtocol, Ipv6Address,
    Ipv6Packet, TcpPacket, UdpPacket,
};

use super::stack::{Icmp6Flow, NetStack};
use super::sys::{
    MAX_TX_TO_GUEST_FRAMES, TAG_ICMP6_FLOW, make_tag, open_icmp6_dgram, recvfrom_addr, sendto_addr,
};
use super::{DNS_IPV6, GATEWAY_IPV6, GATEWAY_IPV6_LL, GATEWAY_MAC, GUEST_IPV6_PREFIX};

pub(super) const ICMP6_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

const ETH_HLEN: usize = 14;
const IPPROTO_UDP: u8 = 17;
const IPPROTO_ICMPV6: u8 = 58;

#[inline]
fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<2>();
    for c in chunks {
        sum = sum.wrapping_add(u32::from(u16::from_be_bytes(*c)));
    }
    if let Some(&b) = rem.first() {
        sum = sum.wrapping_add(u32::from(b) << 8);
    }
    sum
}

#[inline]
fn ipv6_pseudo_checksum(src: Ipv6Addr, dst: Ipv6Addr, next_hdr: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = checksum_add(sum, &src.octets());
    sum = checksum_add(sum, &dst.octets());
    sum = sum.wrapping_add(payload.len() as u32);
    sum = sum.wrapping_add(u32::from(next_hdr));
    sum = checksum_add(sum, payload);
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let csum = !(sum as u16);
    if next_hdr == IPPROTO_UDP && csum == 0 { 0xffff } else { csum }
}

fn build_ipv6_icmp_buf(
    buf: &mut Vec<u8>,
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    hop_limit: u8,
    icmp6_payload: &[u8],
) -> bool {
    let Ok(plen_u16) = u16::try_from(icmp6_payload.len()) else {
        return false;
    };
    let total = ETH_HLEN + 40 + icmp6_payload.len();
    buf.clear();
    buf.resize(total, 0);
    buf[0..6].copy_from_slice(&dst_mac.0);
    buf[6..12].copy_from_slice(&src_mac.0);
    buf[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());

    let ip6 = &mut buf[ETH_HLEN..ETH_HLEN + 40];
    ip6[0] = 0x60;
    ip6[4..6].copy_from_slice(&plen_u16.to_be_bytes());
    ip6[6] = IPPROTO_ICMPV6;
    ip6[7] = hop_limit;
    ip6[8..24].copy_from_slice(&src_ip.octets());
    ip6[24..40].copy_from_slice(&dst_ip.octets());

    let icmp6 = &mut buf[ETH_HLEN + 40..];
    icmp6.copy_from_slice(icmp6_payload);
    if icmp6.len() >= 4 {
        icmp6[2] = 0;
        icmp6[3] = 0;
        let csum = ipv6_pseudo_checksum(src_ip, dst_ip, IPPROTO_ICMPV6, icmp6);
        icmp6[2..4].copy_from_slice(&csum.to_be_bytes());
    }
    true
}

impl NetStack {
    pub(super) fn is_ipv6_egress_blocked(&mut self, dst: Ipv6Addr) -> bool {
        if self.guest_ipv6 == Some(dst) {
            return true;
        }
        self.egress.is_blocked_v6(dst)
    }

    pub(super) fn emit_ipv6_icmp_frame(
        &mut self,
        dst_mac: EthernetAddress,
        src_ip: Ipv6Addr,
        dst_ip: Ipv6Addr,
        hop_limit: u8,
        icmp6_payload: &[u8],
    ) {
        let mut buf = self.phy.tx_to_guest.take_buf(ETH_HLEN + 40 + icmp6_payload.len());
        if build_ipv6_icmp_buf(&mut buf, GATEWAY_MAC, dst_mac, src_ip, dst_ip, hop_limit, icmp6_payload) {
            let _ = self.phy.tx_to_guest.push(buf);
        } else {
            self.phy.tx_to_guest.recycle(buf);
        }
    }

    pub(super) fn emit_ipv6_udp_frame(
        &mut self,
        dst_mac: EthernetAddress,
        src_ip: Ipv6Addr,
        src_port: u16,
        dst_ip: Ipv6Addr,
        dst_port: u16,
        payload: &[u8],
    ) {
        let Some(udp_len) = 8usize.checked_add(payload.len()) else {
            return;
        };
        let Ok(udp_len_u16) = u16::try_from(udp_len) else {
            return;
        };
        let total = ETH_HLEN + 40 + udp_len;
        let mut buf = self.phy.tx_to_guest.take_buf(total);
        buf[0..6].copy_from_slice(&dst_mac.0);
        buf[6..12].copy_from_slice(&GATEWAY_MAC.0);
        buf[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());

        let ip6 = &mut buf[ETH_HLEN..ETH_HLEN + 40];
        ip6[0] = 0x60;
        ip6[4..6].copy_from_slice(&udp_len_u16.to_be_bytes());
        ip6[6] = IPPROTO_UDP;
        ip6[7] = 64;
        ip6[8..24].copy_from_slice(&src_ip.octets());
        ip6[24..40].copy_from_slice(&dst_ip.octets());

        let udp = &mut buf[ETH_HLEN + 40..];
        udp[0..2].copy_from_slice(&src_port.to_be_bytes());
        udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        udp[4..6].copy_from_slice(&udp_len_u16.to_be_bytes());
        udp[6..8].copy_from_slice(&0u16.to_be_bytes());
        udp[8..].copy_from_slice(payload);
        let csum = ipv6_pseudo_checksum(src_ip, dst_ip, IPPROTO_UDP, udp);
        udp[6..8].copy_from_slice(&csum.to_be_bytes());

        let _ = self.phy.tx_to_guest.push(buf);
    }

    /// Seeds `smoltcp`'s IPv6 neighbor cache with `(guest_ip6 -> guest_mac)` so outbound
    /// TCP SYN-ACKs reach the guest immediately without waiting for NDP round-trips.
    pub(super) fn seed_guest_ipv6_neighbor(&mut self, guest_ip6: Ipv6Addr) {
        if guest_ip6.is_unspecified() || guest_ip6.is_multicast() {
            return;
        }
        let mut na = [0u8; 32];
        na[0] = 136; // Neighbor Advertisement
        na[4] = 0x20; // Override
        na[8..24].copy_from_slice(&guest_ip6.octets());
        na[24] = 2; // Target LLADDR
        na[25] = 1;
        na[26..32].copy_from_slice(&self.guest_mac.0);

        let mut frame = self.phy.rx_from_guest.take_buf(ETH_HLEN + 40 + na.len());
        if build_ipv6_icmp_buf(&mut frame, self.guest_mac, GATEWAY_MAC, guest_ip6, GATEWAY_IPV6_LL, 255, &na)
        {
            if self.phy.rx_from_guest.push(frame) {
                let now = self.now_smol();
                let _ = self.iface.poll_ingress_single(now, &mut self.phy, &mut self.sockets);
            }
        } else {
            self.phy.rx_from_guest.recycle(frame);
        }
    }

    pub(super) fn handle_ipv6(&mut self, frame: &[u8], eth: &EthernetFrame<&[u8]>) {
        let Ok(ip6) = Ipv6Packet::new_checked(eth.payload()) else {
            return;
        };
        let src_ip = ip6.src_addr();
        let dst_ip = ip6.dst_addr();
        let next_hdr = ip6.next_header();
        let payload = ip6.payload();

        // 1. ICMPv6 Neighbor Discovery (RS=133, NS=135) — allowed with unspecified source `::`.
        if next_hdr == IpProtocol::Icmpv6 && self.handle_ipv6_ndisc(eth.src_addr(), src_ip, payload) {
            return;
        }

        // Reject spoofed/invalid guest source IPv6 addresses on all non-NDISC packets.
        if src_ip.is_unspecified()
            || src_ip.is_multicast()
            || src_ip.is_loopback()
            || src_ip == GATEWAY_IPV6_LL
            || src_ip == GATEWAY_IPV6
            || src_ip == DNS_IPV6
        {
            return;
        }

        if self.guest_ipv6 != Some(src_ip) {
            self.guest_ipv6 = Some(src_ip);
            self.seed_guest_ipv6_neighbor(src_ip);
        }

        match next_hdr {
            IpProtocol::Udp => {
                let Ok(udp) = UdpPacket::new_checked(payload) else {
                    return;
                };
                let sport = udp.src_port();
                let dport = udp.dst_port();
                let udata = udp.payload();

                // 2. Wire-validated IPv6 DNS proxy on fd00:10:0:2::3:53.
                if dst_ip == DNS_IPV6 && dport == 53 {
                    self.handle_udp_outbound(
                        IpAddr::V6(src_ip),
                        sport,
                        IpAddr::V6(dst_ip),
                        dport,
                        udata,
                        true,
                    );
                    return;
                }
                // 3. Outbound IPv6 UDP NAT filtered through shared EgressPolicy.
                if self.is_ipv6_egress_blocked(dst_ip) {
                    self.egress_blocked = self.egress_blocked.saturating_add(1);
                    return;
                }
                self.handle_udp_outbound(IpAddr::V6(src_ip), sport, IpAddr::V6(dst_ip), dport, udata, false);
            }
            IpProtocol::Tcp => {
                let Ok(tcp_pkt) = TcpPacket::new_checked(payload) else {
                    return;
                };
                let sport = tcp_pkt.src_port();
                let dport = tcp_pkt.dst_port();
                let is_syn = tcp_pkt.syn() && !tcp_pkt.ack();

                let already = self.tcp_proxies.values().any(|p| {
                    let s = self.sockets.get::<TcpSocket>(p.handle);
                    s.local_endpoint() == Some(IpEndpoint::new(IpAddress::Ipv6(dst_ip), dport))
                        && s.remote_endpoint() == Some(IpEndpoint::new(IpAddress::Ipv6(src_ip), sport))
                });
                if !already {
                    if self.is_ipv6_egress_blocked(dst_ip) {
                        self.egress_blocked = self.egress_blocked.saturating_add(1);
                        return;
                    }
                    if is_syn {
                        self.open_outbound_tcp_v6(dst_ip, dport);
                    }
                }

                let _ = self.phy.rx_from_guest.push_slice(frame);
                if is_syn {
                    let now = self.now_smol();
                    let _ = self.iface.poll_ingress_single(now, &mut self.phy, &mut self.sockets);
                }
            }
            IpProtocol::Icmpv6 => {
                if payload.len() < 8 {
                    return;
                }
                // ICMPv6 Echo Request (type 128, code 0).
                if payload[0] != 128 || payload[1] != 0 {
                    return;
                }
                if dst_ip == GATEWAY_IPV6_LL || dst_ip == GATEWAY_IPV6 || dst_ip == DNS_IPV6 {
                    let mut reply = payload.to_vec();
                    reply[0] = 129; // Echo Reply
                    self.emit_ipv6_icmp_frame(eth.src_addr(), dst_ip, src_ip, 64, &reply);
                    return;
                }
                if self.is_ipv6_egress_blocked(dst_ip) {
                    self.egress_blocked = self.egress_blocked.saturating_add(1);
                    return;
                }
                self.forward_guest_icmp6(src_ip, dst_ip, payload);
            }
            _ => {}
        }
    }

    fn handle_ipv6_ndisc(&mut self, src_mac: EthernetAddress, src_ip: Ipv6Address, icmp6: &[u8]) -> bool {
        if icmp6.len() < 8 {
            return false;
        }
        match icmp6[0] {
            // Router Solicitation (133) -> SLAAC Router Advertisement (134) for fd00:10:0:2::/64.
            133 => {
                let mut ra = [0u8; 88];
                ra[0] = 134; // Router Advertisement
                ra[4] = 64; // Cur Hop Limit
                ra[6..8].copy_from_slice(&1800u16.to_be_bytes()); // Router Lifetime (1800 s)

                // Option 1: Source Link-Layer Address (8 B)
                ra[16] = 1;
                ra[17] = 1;
                ra[18..24].copy_from_slice(&GATEWAY_MAC.0);

                // Option 5: MTU (8 B)
                ra[24] = 5;
                ra[25] = 1;
                ra[28..32].copy_from_slice(&u32::from(self.cfg.mtu).to_be_bytes());

                // Option 3: Prefix Information (32 B): fd00:10:0:2::/64, On-link + Autonomous
                ra[32] = 3;
                ra[33] = 4;
                ra[34] = 64;
                ra[35] = 0xc0; // L | A
                ra[36..40].copy_from_slice(&86_400u32.to_be_bytes());
                ra[40..44].copy_from_slice(&14_400u32.to_be_bytes());
                ra[48..64].copy_from_slice(&GUEST_IPV6_PREFIX.octets());

                // Option 25: RDNSS (24 B): fd00:10:0:2::3
                ra[64] = 25;
                ra[65] = 3;
                ra[68..72].copy_from_slice(&86_400u32.to_be_bytes());
                ra[72..88].copy_from_slice(&DNS_IPV6.octets());

                let (dst_ip, dst_mac) = if src_ip.is_unspecified() {
                    (
                        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                        EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]),
                    )
                } else {
                    (src_ip, src_mac)
                };
                self.emit_ipv6_icmp_frame(dst_mac, GATEWAY_IPV6_LL, dst_ip, 255, &ra);
                true
            }
            // Neighbor Solicitation (135) -> Neighbor Advertisement (136) for gateway/DNS only.
            135 if icmp6.len() >= 24 => {
                let mut target_oct = [0u8; 16];
                target_oct.copy_from_slice(&icmp6[8..24]);
                let target = Ipv6Addr::from(target_oct);
                if target != GATEWAY_IPV6_LL && target != GATEWAY_IPV6 && target != DNS_IPV6 {
                    return false;
                }
                let mut na = [0u8; 32];
                na[0] = 136; // Neighbor Advertisement
                let mut flags = 0x80u8 | 0x20u8; // Router | Override
                let (dst_ip, dst_mac) = if src_ip.is_unspecified() {
                    (
                        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                        EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]),
                    )
                } else {
                    flags |= 0x40; // Solicited
                    (src_ip, src_mac)
                };
                na[4] = flags;
                na[8..24].copy_from_slice(&target.octets());
                // Option 2: Target Link-Layer Address (8 B)
                na[24] = 2;
                na[25] = 1;
                na[26..32].copy_from_slice(&GATEWAY_MAC.0);
                self.emit_ipv6_icmp_frame(dst_mac, target, dst_ip, 255, &na);
                true
            }
            _ => false,
        }
    }

    fn forward_guest_icmp6(&mut self, guest_ip: Ipv6Addr, dst_ip: Ipv6Addr, icmp6: &[u8]) {
        let orig_ident = u16::from_be_bytes([icmp6[4], icmp6[5]]);
        let target_ip =
            if dst_ip == GATEWAY_IPV6 || dst_ip == GATEWAY_IPV6_LL { Ipv6Addr::LOCALHOST } else { dst_ip };
        let key = (guest_ip, dst_ip, orig_ident);

        let fd = if let Some(&id) = self.icmp6_by_key.get(&key) {
            if let Some(entry) = self.icmp6_flows.get_mut(&id) {
                entry.last_active = Instant::now();
                entry.fd.as_raw_fd()
            } else {
                return;
            }
        } else {
            if self.icmp6_flows.len() >= self.budget.max_icmp
                || self.total_nat_sockets() >= self.budget.total_sockets
            {
                self.reap_idle_dgrams();
                if (self.icmp6_flows.len() >= self.budget.max_icmp
                    || self.total_nat_sockets() >= self.budget.total_sockets)
                    && let Some(oldest_id) =
                        self.icmp6_flows.iter().min_by_key(|(_, f)| f.last_active).map(|(&id, _)| id)
                    && let Some(old) = self.icmp6_flows.remove(&oldest_id)
                {
                    self.kq.del(old.fd.as_raw_fd(), libc::EVFILT_READ);
                    self.icmp6_by_key.remove(&old.key);
                }
                if self.total_nat_sockets() >= self.budget.total_sockets {
                    return;
                }
            }
            let Ok(sock_fd) = open_icmp6_dgram() else {
                return;
            };
            let id = self.alloc_id();
            let raw = sock_fd.as_raw_fd();
            self.kq.add_tagged(raw, libc::EVFILT_READ, 0, make_tag(TAG_ICMP6_FLOW, id));
            self.icmp6_by_key.insert(key, id);
            self.icmp6_flows.insert(
                id,
                Icmp6Flow {
                    key,
                    fd: sock_fd,
                    guest_ip,
                    orig_dst_ip: dst_ip,
                    target_ip,
                    orig_ident,
                    last_active: Instant::now(),
                },
            );
            raw
        };

        let _ = sendto_addr(fd, icmp6, SocketAddr::new(IpAddr::V6(target_ip), 0));
    }

    pub(super) fn read_icmp6_flow(&mut self, id: usize) {
        let Some((fd, guest_ip, orig_dst_ip, target_ip, orig_ident)) =
            self.icmp6_flows.get_mut(&id).map(|f| {
                f.last_active = Instant::now();
                (f.fd.as_raw_fd(), f.guest_ip, f.orig_dst_ip, f.target_ip, f.orig_ident)
            })
        else {
            return;
        };

        let mut scratch = std::mem::take(&mut self.dgram_scratch);
        let dst_mac = self.guest_mac;
        for _ in 0..16 {
            let Some((len, peer)) = recvfrom_addr(fd, &mut scratch) else {
                break;
            };
            let SocketAddr::V6(peer_v6) = peer else {
                self.udp_spoof_dropped = self.udp_spoof_dropped.saturating_add(1);
                continue;
            };
            if *peer_v6.ip() != target_ip {
                self.udp_spoof_dropped = self.udp_spoof_dropped.saturating_add(1);
                continue;
            }
            if len < 8 || self.phy.tx_to_guest.len() >= MAX_TX_TO_GUEST_FRAMES {
                if len >= 8 {
                    self.phy.tx_to_guest.record_drop();
                }
                continue;
            }
            if scratch[0] == 129 {
                scratch[4..6].copy_from_slice(&orig_ident.to_be_bytes());
            }
            self.emit_ipv6_icmp_frame(dst_mac, orig_dst_ip, guest_ip, 64, &scratch[..len]);
        }
        self.dgram_scratch = scratch;
    }
}

#[allow(dead_code)]
const _: EthernetProtocol = EthernetProtocol::Ipv6;
