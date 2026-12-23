// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest TX ring batch draining and L2/IPv4/IPv6 frame classification & dispatch.

use super::NetEngine;
use super::sockets::TcpTarget;
use super::tcp::TcpFourTuple;
use crate::net::dhcp_dns::{
    DNS_IPV4, DNS_IPV6_ULA, DNS_PORT, ETH_HLEN, ETH_P_ARP, ETH_P_IP, ETH_P_IPV6, GUEST_IPV4, GW_IPV4,
    GW_IPV6_LL, GW_IPV6_ULA, GW_MAC, IPPROTO_ICMP, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, PmtudAction,
    build_ipv4_icmp_frame, build_ipv6_icmp_frame, check_dgram_pmtud, handle_arp, handle_dhcpv4,
    handle_ipv6_ndisc,
};
use crate::net::ring::{MAX_BATCH_SEGMENTS, TxDrainAction, segment_gso_frame, validate_gso_segment_count};
use smoltcp::wire::EthernetAddress;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;

const NEIGHBOR_ADVERTISEMENT: u8 = 136;

impl NetEngine {
    pub(crate) fn drain_guest_tx_batch(&mut self) -> usize {
        // Move independent TX rings & reusable scratch buffers onto stack for zero-copy
        // direct dispatch into `self.process_guest_frame()` (eliminates intermediate `Vec<Vec<u8>>`).
        let mut tx_rings = self.tx_rings.take().expect("tx_rings present");
        let mut tx_scratch = std::mem::take(&mut self.tx_scratch);
        let mut seg_scratch = std::mem::take(&mut self.seg_scratch);
        let mut batch_segments = 0usize;

        let (drained, hit_stop) = tx_rings.drain_tx(&mut tx_scratch, |frame, meta| {
            let needed = match validate_gso_segment_count(frame, meta) {
                Ok(n) => n,
                Err(_) => {
                    self.stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                    return TxDrainAction::DropInvalid;
                }
            };
            if batch_segments > 0 && batch_segments.saturating_add(needed) > MAX_BATCH_SEGMENTS {
                return TxDrainAction::StopBatch;
            }
            if segment_gso_frame(frame, meta, &mut seg_scratch, |seg| {
                batch_segments += 1;
                self.process_guest_frame(seg);
            })
            .is_err()
            {
                self.stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                return TxDrainAction::DropInvalid;
            }
            TxDrainAction::Consumed
        });

        self.tx_rings = Some(tx_rings);
        self.tx_scratch = tx_scratch;
        self.seg_scratch = seg_scratch;
        self.tx_batch_truncated = hit_stop;
        drained
    }

    pub(super) fn process_guest_frame(&mut self, frame: &[u8]) {
        if frame.len() < ETH_HLEN {
            return;
        }
        let src_mac = EthernetAddress([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]);
        if src_mac.is_unicast() && src_mac != self.guest_mac {
            self.guest_mac = src_mac;
            self.refresh_guest_neighbor(true);
            self.guest_ipv6 = None;
        }

        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        match ethertype {
            ETH_P_ARP => {
                let old_mac = self.guest_mac;
                if let Some(reply) =
                    handle_arp(frame, &mut self.guest_mac, &self.guest_fwd_ips, &mut self.egress)
                {
                    self.dev.tx_sink.send_frame(&reply);
                }
                self.refresh_guest_neighbor(self.guest_mac != old_mac);
            }
            ETH_P_IP => self.process_guest_ipv4(frame),
            ETH_P_IPV6 => self.process_guest_ipv6(frame),
            _ => {}
        }
    }

    fn process_guest_ipv4(&mut self, frame: &[u8]) {
        let ip = &frame[ETH_HLEN..];
        if ip.len() < 20 || (ip[0] >> 4) != 4 {
            return;
        }
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        let ip_len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        if ihl < 20 || ip_len < ihl || ip_len > ip.len() {
            return;
        }
        let ip_proto = ip[9];
        let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
        let l4 = &ip[ihl..ip_len];

        // 1. Built-in DHCPv4 server (UDP 68 -> 67): always allowed (src_ip may be 0.0.0.0).
        if ip_proto == IPPROTO_UDP && l4.len() >= 8 {
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            if src_port == 68 && dst_port == 67 {
                let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]])).min(l4.len());
                if udp_len >= 8 {
                    let old_mac = self.guest_mac;
                    if let Some(reply) = handle_dhcpv4(
                        &l4[8..udp_len],
                        self.mtu,
                        self.reach.has_gateway(),
                        &mut self.ip_id,
                        &mut self.guest_mac,
                    ) {
                        self.dev.tx_sink.send_frame(&reply);
                    }
                    if self.guest_mac != old_mac {
                        self.refresh_guest_neighbor(true);
                    }
                }
                return;
            }
        }

        // Reject spoofed guest source IPv4 addresses on all non-DHCP traffic.
        if src_ip != GUEST_IPV4 {
            return;
        }

        // 2. Built-in DNS UDP proxy (10.0.2.3:53): strictly wire-validated before forwarding.
        if ip_proto == IPPROTO_UDP && l4.len() >= 8 {
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            if dst_ip == DNS_IPV4 && dst_port == DNS_PORT {
                let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]])).min(l4.len());
                if udp_len > 8 {
                    self.handle_dns_udp_query(IpAddr::V4(src_ip), src_port, &l4[8..udp_len], false);
                }
                return;
            }
        }

        // 3. Explicit guest_fwds (TCP -> Unix socket): checked BEFORE outbound egress filter!
        if ip_proto == IPPROTO_TCP && l4.len() >= 20 {
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            let dst_bits = u32::from(dst_ip);
            if let Some(unix_path) = self
                .guest_fwds
                .iter()
                .find(|g| g.guest_ipv4 == dst_bits && g.guest_port == dst_port)
                .map(|g| g.unix_path.clone())
            {
                let tuple = TcpFourTuple {
                    guest_ip: IpAddr::V4(src_ip),
                    guest_port: src_port,
                    remote_ip: IpAddr::V4(dst_ip),
                    remote_port: dst_port,
                };
                self.handle_guest_tcp_frame(frame, l4, tuple, TcpTarget::Unix(unix_path));
                return;
            }
        }

        // 4. Control-plane & active session handlers before general outbound egress filtering.
        match ip_proto {
            IPPROTO_TCP if l4.len() >= 20 => {
                let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                let tuple = TcpFourTuple {
                    guest_ip: IpAddr::V4(src_ip),
                    guest_port: src_port,
                    remote_ip: IpAddr::V4(dst_ip),
                    remote_port: dst_port,
                };

                // Existing connection (including hostfwd from 10.0.2.2) always passes.
                if let Some(&id) = self.tcp_tuples.get(&tuple) {
                    self.mark_tcp_ready(id);
                    self.enqueue_tcp_ingress(frame);
                    return;
                }

                // Wire-validated TCP DNS proxy on 10.0.2.3:53.
                if dst_ip == DNS_IPV4 && dst_port == DNS_PORT {
                    self.handle_guest_dns_tcp_frame(frame, l4, tuple);
                    return;
                }

                if self.egress.is_blocked_v4(dst_ip) {
                    self.stats.blocked_loopback.fetch_add(1, Ordering::Relaxed);
                    return;
                }

                let target_ip = if dst_ip == GW_IPV4 { Ipv4Addr::LOCALHOST } else { dst_ip };
                self.handle_guest_tcp_frame(frame, l4, tuple, TcpTarget::V4(target_ip, dst_port));
            }
            IPPROTO_UDP if l4.len() >= 8 => {
                let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]])).min(l4.len());
                if udp_len < 8 {
                    return;
                }
                let payload = &l4[8..udp_len];

                // Check hostfwd UDP reply (guest -> 10.0.2.2:ephemeral_port).
                if dst_ip == GW_IPV4 && self.try_send_hostfwd_udp_reply(dst_port, payload) {
                    return;
                }

                if self.egress.is_blocked_v4(dst_ip) {
                    self.stats.blocked_loopback.fetch_add(1, Ordering::Relaxed);
                    return;
                }

                // Datagram PMTUD enforcement when link MTU > 1500.
                if let PmtudAction::Drop(reply) = check_dgram_pmtud(frame, self.mtu, &mut self.ip_id) {
                    if let Some(icmp_frame) = reply {
                        self.dev.tx_sink.send_frame(&icmp_frame);
                    }
                    return;
                }

                let target_ip = if dst_ip == GW_IPV4 { Ipv4Addr::LOCALHOST } else { dst_ip };
                self.forward_guest_udp(
                    IpAddr::V4(src_ip),
                    src_port,
                    IpAddr::V4(dst_ip),
                    SocketAddr::new(IpAddr::V4(target_ip), dst_port),
                    payload,
                );
            }
            IPPROTO_ICMP if l4.len() >= 8 => {
                // ICMPv4 Echo Request (type 8, code 0).
                if l4[0] != 8 || l4[1] != 0 {
                    return;
                }
                if dst_ip == GW_IPV4 || dst_ip == DNS_IPV4 {
                    let mut reply_icmp = l4.to_vec();
                    reply_icmp[0] = 0; // Echo Reply
                    self.ip_id = self.ip_id.wrapping_add(1);
                    if let Some(pkt) = build_ipv4_icmp_frame(
                        GW_MAC,
                        self.guest_mac,
                        dst_ip,
                        src_ip,
                        self.ip_id,
                        0,
                        &reply_icmp,
                    ) {
                        self.dev.tx_sink.send_frame(&pkt);
                    }
                    return;
                }
                if self.egress.is_blocked_v4(dst_ip) {
                    self.stats.blocked_loopback.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if let PmtudAction::Drop(reply) = check_dgram_pmtud(frame, self.mtu, &mut self.ip_id) {
                    if let Some(icmp_frame) = reply {
                        self.dev.tx_sink.send_frame(&icmp_frame);
                    }
                    return;
                }
                self.forward_guest_icmp_v4(src_ip, dst_ip, l4);
            }
            _ => {}
        }
    }

    fn process_guest_ipv6(&mut self, frame: &[u8]) {
        // Without a router's or a neighbour's answer the guest never gets an address to send from.
        if !self.reach.has_ipv6() {
            return;
        }
        let ip6 = &frame[ETH_HLEN..];
        if ip6.len() < 40 || (ip6[0] >> 4) != 6 {
            return;
        }
        let payload_len = usize::from(u16::from_be_bytes([ip6[4], ip6[5]]));
        if 40 + payload_len > ip6.len() {
            return;
        }
        let next_hdr = ip6[6];
        let mut src_oct = [0u8; 16];
        let mut dst_oct = [0u8; 16];
        src_oct.copy_from_slice(&ip6[8..24]);
        dst_oct.copy_from_slice(&ip6[24..40]);
        let src_ip = Ipv6Addr::from(src_oct);
        let dst_ip = Ipv6Addr::from(dst_oct);
        let l4 = &ip6[40..40 + payload_len];

        // 1. IPv6 NDISC (Router Solicitation / Neighbor Solicitation): src_ip may be `::`.
        if next_hdr == IPPROTO_ICMPV6
            && let Some(reply) = handle_ipv6_ndisc(frame, self.mtu, &mut self.guest_mac)
        {
            self.dev.tx_sink.send_frame(&reply);
            return;
        }

        // Reject spoofed/invalid IPv6 source addresses on non-NDISC traffic.
        if src_ip.is_unspecified()
            || src_ip.is_multicast()
            || src_ip.is_loopback()
            || src_ip == GW_IPV6_LL
            || src_ip == GW_IPV6_ULA
            || src_ip == DNS_IPV6_ULA
        {
            return;
        }

        // smoltcp forgets a guest that has sent nothing for a minute, and asks for it before it sends
        // more. This is the answer, without which a quiet connection gets nothing until the guest
        // happens to send.
        if next_hdr == IPPROTO_ICMPV6 && l4.len() >= 24 && l4[0] == NEIGHBOR_ADVERTISEMENT {
            let mut target = [0u8; 16];
            target.copy_from_slice(&l4[8..24]);
            self.seed_ipv6_neighbor(Ipv6Addr::from(target));
            return;
        }

        if self.guest_ipv6 != Some(src_ip) {
            self.guest_ipv6 = Some(src_ip);
            self.seed_ipv6_neighbor(src_ip);
        }

        // 2. DNS UDP over IPv6 (fd00:10:0:2::3:53): strictly wire-validated before forwarding.
        if next_hdr == IPPROTO_UDP && l4.len() >= 8 {
            let src_port = u16::from_be_bytes([l4[0], l4[1]]);
            let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
            if dst_ip == DNS_IPV6_ULA && dst_port == DNS_PORT {
                let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]])).min(l4.len());
                if udp_len > 8 {
                    self.handle_dns_udp_query(IpAddr::V6(src_ip), src_port, &l4[8..udp_len], true);
                }
                return;
            }
        }

        match next_hdr {
            IPPROTO_TCP if l4.len() >= 20 => {
                let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                let tuple = TcpFourTuple {
                    guest_ip: IpAddr::V6(src_ip),
                    guest_port: src_port,
                    remote_ip: IpAddr::V6(dst_ip),
                    remote_port: dst_port,
                };
                if let Some(&id) = self.tcp_tuples.get(&tuple) {
                    self.mark_tcp_ready(id);
                    self.enqueue_tcp_ingress(frame);
                    return;
                }
                if dst_ip == DNS_IPV6_ULA && dst_port == DNS_PORT {
                    self.handle_guest_dns_tcp_frame(frame, l4, tuple);
                    return;
                }
                if self.egress.is_blocked_v6(dst_ip) {
                    self.stats.blocked_loopback.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                let target_ip =
                    if dst_ip == GW_IPV6_ULA || dst_ip == GW_IPV6_LL { Ipv6Addr::LOCALHOST } else { dst_ip };
                self.handle_guest_tcp_frame(frame, l4, tuple, TcpTarget::V6(target_ip, dst_port));
            }
            IPPROTO_UDP if l4.len() >= 8 => {
                let src_port = u16::from_be_bytes([l4[0], l4[1]]);
                let dst_port = u16::from_be_bytes([l4[2], l4[3]]);
                let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]])).min(l4.len());
                if udp_len < 8 {
                    return;
                }
                if self.egress.is_blocked_v6(dst_ip) {
                    self.stats.blocked_loopback.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if let PmtudAction::Drop(reply) = check_dgram_pmtud(frame, self.mtu, &mut self.ip_id) {
                    if let Some(icmp6_frame) = reply {
                        self.dev.tx_sink.send_frame(&icmp6_frame);
                    }
                    return;
                }
                let target_ip =
                    if dst_ip == GW_IPV6_ULA || dst_ip == GW_IPV6_LL { Ipv6Addr::LOCALHOST } else { dst_ip };
                self.forward_guest_udp(
                    IpAddr::V6(src_ip),
                    src_port,
                    IpAddr::V6(dst_ip),
                    SocketAddr::new(IpAddr::V6(target_ip), dst_port),
                    &l4[8..udp_len],
                );
            }
            IPPROTO_ICMPV6 if l4.len() >= 8 => {
                // Local ICMPv6 Echo Request (type 128) to gateway/DNS.
                if l4[0] == 128 && (dst_ip == GW_IPV6_LL || dst_ip == GW_IPV6_ULA || dst_ip == DNS_IPV6_ULA) {
                    let mut reply = l4.to_vec();
                    reply[0] = 129; // Echo Reply
                    if let Some(pkt) =
                        build_ipv6_icmp_frame(GW_MAC, self.guest_mac, dst_ip, src_ip, 64, &reply)
                    {
                        self.dev.tx_sink.send_frame(&pkt);
                    }
                }
            }
            _ => {}
        }
    }
}
