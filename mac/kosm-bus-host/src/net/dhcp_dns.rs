// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! L2/L3 control-plane responders, security filters, PMTUD, DHCPv4 server,
//! IPv6 NDISC/RA, and upstream DNS discovery for Kosm-Net.

use crate::net::egress::{self, EgressPolicy};
use guesthouse_kosm_bus_proto::{
    KOSM_NET_DEFAULT_DNS_IPV4, KOSM_NET_DEFAULT_GUEST_IPV4, KOSM_NET_DEFAULT_GW_IPV4,
    KOSM_NET_DEFAULT_MASK_IPV4,
};
use smoltcp::wire::EthernetAddress;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Virtual gateway / DNS MAC address (matches QEMU slirp default).
pub(crate) const GW_MAC: EthernetAddress = EthernetAddress([0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);

pub(crate) const GUEST_IPV4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_GUEST_IPV4);
pub(crate) const GW_IPV4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_GW_IPV4);
pub(crate) const DNS_IPV4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_DNS_IPV4);
pub(crate) const MASK_IPV4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_MASK_IPV4);
pub(crate) const NET_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 0);
pub(crate) const BCAST_IPV4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 255);

pub(crate) const GUEST_IPV6_PREFIX: Ipv6Addr = egress::GUEST_IPV6_ULA_PREFIX;
pub(crate) const GW_IPV6_LL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
pub(crate) const GW_IPV6_ULA: Ipv6Addr = egress::GUEST_GW_IPV6_ULA;
pub(crate) const DNS_IPV6_ULA: Ipv6Addr = egress::GUEST_DNS_IPV6_ULA;

pub(crate) const ETH_HLEN: usize = 14;
pub(crate) const ETH_P_IP: u16 = 0x0800;
pub(crate) const ETH_P_ARP: u16 = 0x0806;
pub(crate) const ETH_P_IPV6: u16 = 0x86dd;

pub(crate) const IPPROTO_ICMP: u8 = 1;
pub(crate) const IPPROTO_TCP: u8 = 6;
pub(crate) const IPPROTO_UDP: u8 = 17;
pub(crate) const IPPROTO_ICMPV6: u8 = 58;

pub(crate) const DHCP_SERVER_PORT: u16 = 67;
pub(crate) const DHCP_CLIENT_PORT: u16 = 68;
pub(crate) const DNS_PORT: u16 = 53;

/// WAN Ethernet MTU enforced for outbound datagram PMTUD when link MTU > 1500.
pub(crate) const EXT_WAN_MTU: usize = 1500;
const HOST_UDP_MAX: usize = 9216;
const ICMP4_MAX_QUOTE: usize = 576 - 20 - 8;
const ICMP6_MAX_QUOTE: usize = 1280 - 40 - 8;

const DHCP_MAGIC_COOKIE: [u8; 4] = [0x63, 0x82, 0x53, 0x63];
const DHCP_LEASE_SECS: u32 = 86_400;

// ---------------------------------------------------------------------------
// Host-Loopback & Egress Security Policy (delegated to shared `egress` module)
// ---------------------------------------------------------------------------

/// Returns `true` if an Ethernet frame from the guest targets any host-loopback or
/// unspecified IPv4/IPv6 address.
#[cfg_attr(not(test), allow(dead_code))]
#[inline]
pub(crate) fn is_frame_to_host_loopback(frame: &[u8]) -> bool {
    egress::is_frame_to_host_loopback(frame)
}

/// Returns `true` if an outbound guest connection to `ip` MUST be blocked under
/// the static egress policy.
#[cfg_attr(not(test), allow(dead_code))]
#[inline]
pub(crate) fn is_blocked_outbound_ip(ip: IpAddr, host_loopback: bool) -> bool {
    egress::is_static_blocked_ip(ip, host_loopback)
}

// ---------------------------------------------------------------------------
// Internet Checksum Helpers (RFC 1071)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<2>();
    for c in chunks {
        sum = sum.wrapping_add(u32::from(u16::from_be_bytes(*c)));
    }
    if let Some(&byte) = rem.first() {
        sum = sum.wrapping_add(u32::from(byte) << 8);
    }
    sum
}

#[inline]
pub(crate) fn checksum_finish(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[inline]
pub(crate) fn internet_checksum(data: &[u8]) -> u16 {
    checksum_finish(checksum_add(0, data))
}

#[inline]
pub(crate) fn udp_v4_checksum(src: Ipv4Addr, dst: Ipv4Addr, udp_pkt: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = checksum_add(sum, &src.octets());
    sum = checksum_add(sum, &dst.octets());
    sum = sum.wrapping_add(u32::from(IPPROTO_UDP));
    sum = sum.wrapping_add(udp_pkt.len() as u32);
    sum = checksum_add(sum, udp_pkt);
    let csum = checksum_finish(sum);
    if csum == 0 { 0xffff } else { csum }
}

#[inline]
pub(crate) fn ipv6_pseudo_checksum(src: Ipv6Addr, dst: Ipv6Addr, next_hdr: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = checksum_add(sum, &src.octets());
    sum = checksum_add(sum, &dst.octets());
    sum = sum.wrapping_add(payload.len() as u32);
    sum = sum.wrapping_add(u32::from(next_hdr));
    sum = checksum_add(sum, payload);
    let csum = checksum_finish(sum);
    if next_hdr == IPPROTO_UDP && csum == 0 { 0xffff } else { csum }
}

// ---------------------------------------------------------------------------
// Frame Construction Helpers
// ---------------------------------------------------------------------------

pub(crate) fn build_arp_reply(
    src_mac: EthernetAddress,
    src_ip: Ipv4Addr,
    dst_mac: EthernetAddress,
    dst_ip: Ipv4Addr,
) -> [u8; 42] {
    let mut f = [0u8; 42];
    f[0..6].copy_from_slice(&dst_mac.0);
    f[6..12].copy_from_slice(&src_mac.0);
    f[12..14].copy_from_slice(&ETH_P_ARP.to_be_bytes());
    // HTYPE=1 (Ethernet), PTYPE=0x0800 (IPv4), HLEN=6, PLEN=4, OPER=2 (Reply)
    f[14..16].copy_from_slice(&1u16.to_be_bytes());
    f[16..18].copy_from_slice(&ETH_P_IP.to_be_bytes());
    f[18] = 6;
    f[19] = 4;
    f[20..22].copy_from_slice(&2u16.to_be_bytes());
    f[22..28].copy_from_slice(&src_mac.0);
    f[28..32].copy_from_slice(&src_ip.octets());
    f[32..38].copy_from_slice(&dst_mac.0);
    f[38..42].copy_from_slice(&dst_ip.octets());
    f
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_ipv4_udp_frame(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    ip_id: u16,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let udp_len = 8usize.checked_add(payload.len())?;
    let ip_len = 20usize.checked_add(udp_len)?;
    let ip_len_u16 = u16::try_from(ip_len).ok()?;
    let udp_len_u16 = u16::try_from(udp_len).ok()?;

    let mut frame = vec![0u8; ETH_HLEN + ip_len];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());

    let ip = &mut frame[ETH_HLEN..ETH_HLEN + 20];
    ip[0] = 0x45;
    ip[1] = 0;
    ip[2..4].copy_from_slice(&ip_len_u16.to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = IPPROTO_UDP;
    ip[10..12].copy_from_slice(&0u16.to_be_bytes());
    ip[12..16].copy_from_slice(&src_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = internet_checksum(ip);
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let udp = &mut frame[ETH_HLEN + 20..];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&udp_len_u16.to_be_bytes());
    udp[6..8].copy_from_slice(&0u16.to_be_bytes());
    udp[8..].copy_from_slice(payload);
    let udp_csum = udp_v4_checksum(src_ip, dst_ip, udp);
    udp[6..8].copy_from_slice(&udp_csum.to_be_bytes());

    Some(frame)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_ipv6_udp_frame(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let udp_len = 8usize.checked_add(payload.len())?;
    let udp_len_u16 = u16::try_from(udp_len).ok()?;

    let mut frame = vec![0u8; ETH_HLEN + 40 + udp_len];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());

    let ip6 = &mut frame[ETH_HLEN..ETH_HLEN + 40];
    ip6[0] = 0x60;
    ip6[4..6].copy_from_slice(&udp_len_u16.to_be_bytes());
    ip6[6] = IPPROTO_UDP;
    ip6[7] = 64;
    ip6[8..24].copy_from_slice(&src_ip.octets());
    ip6[24..40].copy_from_slice(&dst_ip.octets());

    let udp = &mut frame[ETH_HLEN + 40..];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&udp_len_u16.to_be_bytes());
    udp[6..8].copy_from_slice(&0u16.to_be_bytes());
    udp[8..].copy_from_slice(payload);
    let csum = ipv6_pseudo_checksum(src_ip, dst_ip, IPPROTO_UDP, udp);
    udp[6..8].copy_from_slice(&csum.to_be_bytes());

    Some(frame)
}

pub(crate) fn build_ipv4_icmp_frame(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    ip_id: u16,
    tos: u8,
    icmp_payload: &[u8],
) -> Option<Vec<u8>> {
    let ip_len = 20usize.checked_add(icmp_payload.len())?;
    let ip_len_u16 = u16::try_from(ip_len).ok()?;

    let mut frame = vec![0u8; ETH_HLEN + ip_len];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());

    let ip = &mut frame[ETH_HLEN..ETH_HLEN + 20];
    ip[0] = 0x45;
    ip[1] = tos;
    ip[2..4].copy_from_slice(&ip_len_u16.to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = IPPROTO_ICMP;
    ip[10..12].copy_from_slice(&0u16.to_be_bytes());
    ip[12..16].copy_from_slice(&src_ip.octets());
    ip[16..20].copy_from_slice(&dst_ip.octets());
    let ip_csum = internet_checksum(ip);
    ip[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    let icmp = &mut frame[ETH_HLEN + 20..];
    icmp.copy_from_slice(icmp_payload);
    if icmp.len() >= 4 {
        icmp[2] = 0;
        icmp[3] = 0;
        let csum = internet_checksum(icmp);
        icmp[2..4].copy_from_slice(&csum.to_be_bytes());
    }

    Some(frame)
}

pub(crate) fn build_ipv6_icmp_frame(
    src_mac: EthernetAddress,
    dst_mac: EthernetAddress,
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    hop_limit: u8,
    icmp6_payload: &[u8],
) -> Option<Vec<u8>> {
    let plen_u16 = u16::try_from(icmp6_payload.len()).ok()?;
    let mut frame = vec![0u8; ETH_HLEN + 40 + icmp6_payload.len()];
    frame[0..6].copy_from_slice(&dst_mac.0);
    frame[6..12].copy_from_slice(&src_mac.0);
    frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());

    let ip6 = &mut frame[ETH_HLEN..ETH_HLEN + 40];
    ip6[0] = 0x60;
    ip6[4..6].copy_from_slice(&plen_u16.to_be_bytes());
    ip6[6] = IPPROTO_ICMPV6;
    ip6[7] = hop_limit;
    ip6[8..24].copy_from_slice(&src_ip.octets());
    ip6[24..40].copy_from_slice(&dst_ip.octets());

    let icmp6 = &mut frame[ETH_HLEN + 40..];
    icmp6.copy_from_slice(icmp6_payload);
    if icmp6.len() >= 4 {
        icmp6[2] = 0;
        icmp6[3] = 0;
        let csum = ipv6_pseudo_checksum(src_ip, dst_ip, IPPROTO_ICMPV6, icmp6);
        icmp6[2..4].copy_from_slice(&csum.to_be_bytes());
    }

    Some(frame)
}

// ---------------------------------------------------------------------------
// Datagram Path MTU Discovery Enforcement (matches 0020-user-net-mtu.patch)
// ---------------------------------------------------------------------------

/// Result of checking an oversized non-TCP outbound datagram against the 1500-byte WAN MTU.
pub(crate) enum PmtudAction {
    /// Datagram fits WAN MTU or is TCP/local; proceed normally.
    Allow,
    /// Oversized datagram MUST be dropped, optionally emitting an ICMP error back to guest.
    Drop(Option<Vec<u8>>),
}

pub(crate) fn check_dgram_pmtud(frame: &[u8], link_mtu: u32, ip_id: &mut u16) -> PmtudAction {
    if link_mtu as usize <= EXT_WAN_MTU || frame.len() <= ETH_HLEN + EXT_WAN_MTU {
        return PmtudAction::Allow;
    }

    let proto = u16::from_be_bytes([frame[12], frame[13]]);
    let guest_mac = EthernetAddress([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]);

    if proto == ETH_P_IP {
        let ip = &frame[ETH_HLEN..];
        if ip.len() < 20 || (ip[0] >> 4) != 4 {
            return PmtudAction::Allow;
        }
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        let ip_len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        if ihl < 20 || ip_len < ihl || ip_len > ip.len() || ip_len <= EXT_WAN_MTU {
            return PmtudAction::Allow;
        }
        let ip_proto = ip[9];
        if ip_proto == IPPROTO_TCP {
            return PmtudAction::Allow;
        }
        let frag = u16::from_be_bytes([ip[6], ip[7]]);
        let df = (frag & 0x4000) != 0;
        let frag_off = frag & 0x1fff;
        if frag_off != 0 {
            return PmtudAction::Allow;
        }

        let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);

        if ip_proto == IPPROTO_UDP {
            if !df && ip_len <= HOST_UDP_MAX {
                return PmtudAction::Allow;
            }
        } else if ip_proto == IPPROTO_ICMP {
            if !df || ip_len < ihl + 8 || ip[ihl] != 8 || dst_ip == GW_IPV4 || dst_ip == DNS_IPV4 {
                return PmtudAction::Allow;
            }
        } else {
            return PmtudAction::Allow;
        }

        let src_h = u32::from(src_ip);
        let dst_h = u32::from(dst_ip);
        let net_h = u32::from(NET_IPV4);
        let mask_h = u32::from(MASK_IPV4);
        let should_reply = (src_h >> 24) != 0
            && (src_h >> 28) != 0xe
            && src_h != u32::MAX
            && (dst_h >> 28) != 0xe
            && dst_h != u32::MAX
            && !((dst_h & mask_h) == (net_h & mask_h) && (dst_h | mask_h) == u32::MAX);

        if should_reply {
            let quote_len = ip_len.min(ICMP4_MAX_QUOTE);
            let mut icmp = vec![0u8; 8 + quote_len];
            icmp[0] = 3; // Destination Unreachable
            icmp[1] = 4; // Fragmentation Needed and DF Set
            icmp[6..8].copy_from_slice(&(EXT_WAN_MTU as u16).to_be_bytes());
            icmp[8..].copy_from_slice(&ip[..quote_len]);
            *ip_id = ip_id.wrapping_add(1);
            let reply = build_ipv4_icmp_frame(GW_MAC, guest_mac, GW_IPV4, src_ip, *ip_id, 0xc0, &icmp);
            return PmtudAction::Drop(reply);
        }
        return PmtudAction::Drop(None);
    }

    if proto == ETH_P_IPV6 {
        let ip6 = &frame[ETH_HLEN..];
        if ip6.len() < 40 || (ip6[0] >> 4) != 6 {
            return PmtudAction::Allow;
        }
        let payload_len = usize::from(u16::from_be_bytes([ip6[4], ip6[5]]));
        let total_len = 40 + payload_len;
        if total_len > ip6.len() || total_len <= EXT_WAN_MTU {
            return PmtudAction::Allow;
        }
        let next_hdr = ip6[6];
        if next_hdr == IPPROTO_TCP {
            return PmtudAction::Allow;
        }

        let mut src_oct = [0u8; 16];
        let mut dst_oct = [0u8; 16];
        src_oct.copy_from_slice(&ip6[8..24]);
        dst_oct.copy_from_slice(&ip6[24..40]);
        let src_ip = Ipv6Addr::from(src_oct);
        let dst_ip = Ipv6Addr::from(dst_oct);

        if next_hdr == IPPROTO_UDP {
            // IPv6 routers never fragment; enforce 1500-byte WAN MTU.
        } else if next_hdr == IPPROTO_ICMPV6 {
            if payload_len < 8
                || ip6[40] != 128
                || dst_ip == GW_IPV6_ULA
                || dst_ip == DNS_IPV6_ULA
                || dst_ip == GW_IPV6_LL
            {
                return PmtudAction::Allow;
            }
        } else {
            return PmtudAction::Allow;
        }

        if !src_ip.is_unspecified() && src_oct[0] != 0xff && dst_oct[0] != 0xff {
            let quote_len = total_len.min(ICMP6_MAX_QUOTE);
            let mut icmp6 = vec![0u8; 8 + quote_len];
            icmp6[0] = 2; // Packet Too Big
            icmp6[1] = 0;
            icmp6[4..8].copy_from_slice(&(EXT_WAN_MTU as u32).to_be_bytes());
            icmp6[8..].copy_from_slice(&ip6[..quote_len]);
            let reply = build_ipv6_icmp_frame(GW_MAC, guest_mac, GW_IPV6_LL, src_ip, 64, &icmp6);
            return PmtudAction::Drop(reply);
        }
        return PmtudAction::Drop(None);
    }

    PmtudAction::Allow
}

// ---------------------------------------------------------------------------
// ARP Responder
// ---------------------------------------------------------------------------

/// Processes an Ethernet ARP frame from the guest.
///
/// Updates `guest_mac` when a valid unicast source MAC/IP is seen in `10.0.2.0/24`.
/// Replies with `GW_MAC` for `10.0.2.2`, `10.0.2.3`, any configured `guest_fwd_ips`,
/// and any off-subnet address allowed by `egress` (proxy ARP), while NEVER replying
/// for `10.0.2.15` so Linux Duplicate Address Detection succeeds cleanly.
pub(crate) fn handle_arp(
    frame: &[u8],
    guest_mac: &mut EthernetAddress,
    guest_fwd_ips: &[Ipv4Addr],
    egress: &mut EgressPolicy,
) -> Option<[u8; 42]> {
    if frame.len() < ETH_HLEN + 28 {
        return None;
    }
    let arp = &frame[ETH_HLEN..];
    let htype = u16::from_be_bytes([arp[0], arp[1]]);
    let ptype = u16::from_be_bytes([arp[2], arp[3]]);
    let hlen = arp[4];
    let plen = arp[5];
    let oper = u16::from_be_bytes([arp[6], arp[7]]);
    if htype != 1 || ptype != ETH_P_IP || hlen != 6 || plen != 4 {
        return None;
    }

    let sha = EthernetAddress([arp[8], arp[9], arp[10], arp[11], arp[12], arp[13]]);
    let spa = Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]);
    let tpa = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);

    if sha.is_unicast() && spa == GUEST_IPV4 {
        *guest_mac = sha;
    }

    if oper != 1 {
        return None;
    }

    // Never answer ARP probes for the guest's own IP address (DAD!).
    if tpa == GUEST_IPV4 {
        return None;
    }

    let in_subnet = (u32::from(tpa) & u32::from(MASK_IPV4)) == u32::from(NET_IPV4);
    let should_answer = tpa == GW_IPV4
        || tpa == DNS_IPV4
        || guest_fwd_ips.contains(&tpa)
        || (!in_subnet && !egress.is_blocked_v4(tpa));

    if !should_answer {
        return None;
    }

    Some(build_arp_reply(GW_MAC, tpa, sha, spa))
}

// ---------------------------------------------------------------------------
// IPv6 Neighbor Discovery (NS -> NA, RS -> RA)
// ---------------------------------------------------------------------------

/// Handles ICMPv6 Router Solicitation (133) and Neighbor Solicitation (135).
/// Returns `Some(reply_frame)` if handled, or `None` if not an NDISC solicitation for us.
pub(crate) fn handle_ipv6_ndisc(frame: &[u8], mtu: u32, guest_mac: &mut EthernetAddress) -> Option<Vec<u8>> {
    if frame.len() < ETH_HLEN + 40 + 8 {
        return None;
    }
    let src_mac = EthernetAddress([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]);
    let ip6 = &frame[ETH_HLEN..];
    if (ip6[0] >> 4) != 6 || ip6[6] != IPPROTO_ICMPV6 {
        return None;
    }
    let payload_len = usize::from(u16::from_be_bytes([ip6[4], ip6[5]]));
    if payload_len < 8 || ETH_HLEN + 40 + payload_len > frame.len() {
        return None;
    }

    let mut src_oct = [0u8; 16];
    src_oct.copy_from_slice(&ip6[8..24]);
    let src_ip = Ipv6Addr::from(src_oct);
    let icmp6 = &ip6[40..40 + payload_len];
    let icmp_type = icmp6[0];

    if src_mac.is_unicast() {
        *guest_mac = src_mac;
    }

    match icmp_type {
        // Router Solicitation (133) -> Router Advertisement (134)
        133 => {
            // RA header (16 B) + Source LLADDR opt (8 B) + MTU opt (8 B) +
            // Prefix Info opt for fd00:10:0:2::/64 (32 B) + RDNSS opt for fd00:10:0:2::3 (24 B) = 88 B.
            let mut ra = vec![0u8; 88];
            ra[0] = 134; // Router Advertisement
            ra[1] = 0;
            ra[4] = 64; // Cur Hop Limit
            ra[5] = 0; // Flags
            ra[6..8].copy_from_slice(&1800u16.to_be_bytes()); // Router Lifetime (1800s)

            // Option 1: Source Link-Layer Address (8 B)
            ra[16] = 1;
            ra[17] = 1; // length = 1 * 8 B
            ra[18..24].copy_from_slice(&GW_MAC.0);

            // Option 5: MTU (8 B)
            ra[24] = 5;
            ra[25] = 1;
            ra[28..32].copy_from_slice(&mtu.to_be_bytes());

            // Option 3: Prefix Information (32 B): fd00:10:0:2::/64, On-link + Autonomous
            ra[32] = 3;
            ra[33] = 4; // 32 B
            ra[34] = 64; // prefix len
            ra[35] = 0xc0; // L | A
            ra[36..40].copy_from_slice(&86_400u32.to_be_bytes()); // Valid Lifetime
            ra[40..44].copy_from_slice(&14_400u32.to_be_bytes()); // Preferred Lifetime
            ra[48..64].copy_from_slice(&GUEST_IPV6_PREFIX.octets());

            // Option 25: RDNSS (24 B): fd00:10:0:2::3
            ra[64] = 25;
            ra[65] = 3; // 24 B
            ra[68..72].copy_from_slice(&86_400u32.to_be_bytes());
            ra[72..88].copy_from_slice(&DNS_IPV6_ULA.octets());

            let dst_ip = if src_ip.is_unspecified() {
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1) // ff02::1
            } else {
                src_ip
            };
            let dst_mac = if src_ip.is_unspecified() {
                EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x01])
            } else {
                src_mac
            };
            build_ipv6_icmp_frame(GW_MAC, dst_mac, GW_IPV6_LL, dst_ip, 255, &ra)
        }
        // Neighbor Solicitation (135) -> Neighbor Advertisement (136) for our gateway/DNS IPs
        135 if icmp6.len() >= 24 => {
            let mut target_oct = [0u8; 16];
            target_oct.copy_from_slice(&icmp6[8..24]);
            let target = Ipv6Addr::from(target_oct);

            if target != GW_IPV6_LL && target != GW_IPV6_ULA && target != DNS_IPV6_ULA {
                return None;
            }

            let mut na = vec![0u8; 32];
            na[0] = 136; // Neighbor Advertisement
            na[1] = 0;
            // Flags: Router (0x80) | Solicited (0x40, if unicast src) | Override (0x20)
            let mut flags = 0x80u8 | 0x20u8;
            let (dst_ip, dst_mac) = if src_ip.is_unspecified() {
                (
                    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1),
                    EthernetAddress([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]),
                )
            } else {
                flags |= 0x40;
                (src_ip, src_mac)
            };
            na[4] = flags;
            na[8..24].copy_from_slice(&target.octets());
            // Option 2: Target Link-Layer Address (8 B)
            na[24] = 2;
            na[25] = 1;
            na[26..32].copy_from_slice(&GW_MAC.0);

            build_ipv6_icmp_frame(GW_MAC, dst_mac, target, dst_ip, 255, &na)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Built-In DHCPv4 Server (UDP 68 -> 67, RFC 2131 + RFC 2132 Option 26 MTU)
// ---------------------------------------------------------------------------

/// Processes a guest DHCPv4 UDP payload (src port 68, dst port 67) and builds a complete
/// Ethernet + IPv4 + UDP + DHCPv4 reply frame (`DHCPOFFER` or `DHCPACK`) if applicable. Without
/// `gateway` the reply names no router and no name server, so the guest sends nothing beyond the
/// subnet this way and keeps the default route of another card.
pub(crate) fn handle_dhcpv4(
    dhcp_payload: &[u8],
    mtu: u32,
    gateway: bool,
    ip_id: &mut u16,
    guest_mac: &mut EthernetAddress,
) -> Option<Vec<u8>> {
    // Minimum BOOTP header (236 B) + magic cookie (4 B)
    if dhcp_payload.len() < 240 {
        return None;
    }
    if dhcp_payload[0] != 1 {
        // BOOTREQUEST only
        return None;
    }
    if dhcp_payload[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let xid = &dhcp_payload[4..8];
    let flags = u16::from_be_bytes([dhcp_payload[10], dhcp_payload[11]]);
    let chaddr = EthernetAddress([
        dhcp_payload[28],
        dhcp_payload[29],
        dhcp_payload[30],
        dhcp_payload[31],
        dhcp_payload[32],
        dhcp_payload[33],
    ]);
    if chaddr.is_unicast() {
        *guest_mac = chaddr;
    }

    // Parse DHCP options for Option 53 (Message Type)
    let mut msg_type: Option<u8> = None;
    let mut pos = 240usize;
    while pos < dhcp_payload.len() {
        let code = dhcp_payload[pos];
        pos += 1;
        if code == 0 {
            continue; // Pad
        }
        if code == 255 {
            break; // End
        }
        if pos >= dhcp_payload.len() {
            break;
        }
        let opt_len = usize::from(dhcp_payload[pos]);
        pos += 1;
        if pos + opt_len > dhcp_payload.len() {
            break;
        }
        if code == 53 && opt_len == 1 {
            msg_type = Some(dhcp_payload[pos]);
        }
        pos += opt_len;
    }

    let reply_type: u8 = match msg_type? {
        1 => 2, // DHCPDISCOVER -> DHCPOFFER
        3 => 5, // DHCPREQUEST  -> DHCPACK
        8 => 5, // DHCPINFORM   -> DHCPACK
        _ => return None,
    };

    // Build 300-byte BOOTP/DHCP reply (RFC 2131 recommends >= 300 bytes)
    let mut resp = vec![0u8; 300];
    resp[0] = 2; // BOOTREPLY
    resp[1] = 1; // HTYPE Ethernet
    resp[2] = 6; // HLEN
    resp[3] = 0; // HOPS
    resp[4..8].copy_from_slice(xid);
    resp[10..12].copy_from_slice(&flags.to_be_bytes());
    if msg_type == Some(8) {
        // DHCPINFORM: keep client's ciaddr, leave yiaddr 0
        resp[12..16].copy_from_slice(&dhcp_payload[12..16]);
    } else {
        resp[16..20].copy_from_slice(&GUEST_IPV4.octets()); // yiaddr = 10.0.2.15
    }
    resp[20..24].copy_from_slice(&GW_IPV4.octets()); // siaddr = 10.0.2.2
    resp[28..34].copy_from_slice(&chaddr.0);
    resp[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    let mut o = 240usize;
    let mut push_opt = |code: u8, data: &[u8]| {
        if o + 2 + data.len() < resp.len() {
            resp[o] = code;
            resp[o + 1] = data.len() as u8;
            resp[o + 2..o + 2 + data.len()].copy_from_slice(data);
            o += 2 + data.len();
        }
    };

    // Option 53: DHCP Message Type
    push_opt(53, &[reply_type]);
    // Option 54: Server Identifier (10.0.2.2)
    push_opt(54, &GW_IPV4.octets());
    // Option 51: Lease Time (86400 s)
    if msg_type != Some(8) {
        push_opt(51, &DHCP_LEASE_SECS.to_be_bytes());
    }
    // Option 1: Subnet Mask (255.255.255.0)
    push_opt(1, &MASK_IPV4.octets());
    if gateway {
        // Option 3: Router (10.0.2.2)
        push_opt(3, &GW_IPV4.octets());
        // Option 6: DNS Server (10.0.2.3)
        push_opt(6, &DNS_IPV4.octets());
    }
    // Option 26: Interface MTU (e.g. 32768)
    let opt_mtu = mtu.clamp(68, u32::from(u16::MAX)) as u16;
    push_opt(26, &opt_mtu.to_be_bytes());
    // Option 28: Broadcast Address (10.0.2.255)
    push_opt(28, &BCAST_IPV4.octets());
    // Option 255: End
    resp[o] = 255;

    let broadcast_flag = (flags & 0x8000) != 0;
    let dst_mac = if broadcast_flag { EthernetAddress::BROADCAST } else { chaddr };
    let dst_ip = if broadcast_flag { Ipv4Addr::BROADCAST } else { GUEST_IPV4 };

    *ip_id = ip_id.wrapping_add(1);
    build_ipv4_udp_frame(GW_MAC, dst_mac, GW_IPV4, dst_ip, DHCP_SERVER_PORT, DHCP_CLIENT_PORT, *ip_id, &resp)
}

// ---------------------------------------------------------------------------
// Upstream DNS Server Discovery
// ---------------------------------------------------------------------------

/// Use the system's primary resolver before the helper enters Seatbelt. The
/// generated resolv.conf remains the fallback and the source for periodic refresh.
pub(super) fn snapshot_helper_dns() -> Vec<SocketAddr> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn gh_net_dns_servers(addresses: *mut [u8; 16], capacity: usize) -> usize;
        }
        let mut addresses = [[0u8; 16]; 3]; // Darwin MAXNS
        // SAFETY: the shim writes at most `capacity` 16-byte network-order IP addresses.
        let count = unsafe { gh_net_dns_servers(addresses.as_mut_ptr(), addresses.len()) };
        let mut servers = Vec::new();
        for address in addresses.into_iter().take(count) {
            egress::add_dns_server(&mut servers, IpAddr::V6(Ipv6Addr::from(address)).to_canonical());
        }
        if !servers.is_empty() {
            return servers;
        }
    }
    egress::discover_upstream_dns()
}
