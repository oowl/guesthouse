// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared network egress policy, host interface IP discovery, DNS wire framing
//! validation, CSPRNG seeding, and NAT socket budget helpers shared across
//! Kosm-Net (`kosm-bus-host`) and VirtIO-Net (`guesthouse-vmm`).

#[cfg(target_os = "linux")]
use super::address_watch::AddressWatch;
use guesthouse_kosm_bus_proto::{
    KOSM_NET_DEFAULT_DNS_IPV4, KOSM_NET_DEFAULT_GUEST_IPV4, KOSM_NET_DEFAULT_GW_IPV4,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Standard DNS wire header size (RFC 1035 Section 4.1.1).
pub const DNS_HEADER_LEN: usize = 12;

/// Maximum accepted DNS UDP/TCP message length (EDNS0 practical upper bound).
pub const MAX_DNS_MESSAGE_LEN: usize = 4096;

/// Standard DNS service port.
pub const DNS_PORT: u16 = 53;

/// Default interval between `getifaddrs()` refreshes for host interface IPs.
pub const DEFAULT_HOST_IP_REFRESH: Duration = Duration::from_secs(5);

const VIRTUAL_GW_V4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_GW_IPV4);
const VIRTUAL_DNS_V4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_DNS_IPV4);
const VIRTUAL_GUEST_V4: Ipv4Addr = Ipv4Addr::from_bits(KOSM_NET_DEFAULT_GUEST_IPV4);
const VIRTUAL_NET_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 0);
const VIRTUAL_BCAST_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 255);

/// Unified guest IPv6 SLAAC ULA prefix (`fd00:10:0:2::/64`) shared by Kosm-Net and VirtIO-Net.
pub const GUEST_IPV6_ULA_PREFIX: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0010, 0x0000, 0x0002, 0, 0, 0, 0);
/// Unified virtual IPv6 gateway ULA address (`fd00:10:0:2::2`).
pub const GUEST_GW_IPV6_ULA: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0010, 0x0000, 0x0002, 0, 0, 0, 2);
/// Unified virtual IPv6 DNS server ULA address (`fd00:10:0:2::3`).
pub const GUEST_DNS_IPV6_ULA: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0010, 0x0000, 0x0002, 0, 0, 0, 3);

const VIRTUAL_GW_V6_LL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
const LEGACY_VIRTUAL_GW_V6_SL: Ipv6Addr = Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 2);

const MAX_DNS_QNAME_WIRE_LEN: usize = 255;
const MAX_DNS_LABEL_LEN: usize = 63;
const MAX_DNS_QUESTIONS: u16 = 16;
const MAX_DNS_ADDITIONAL: u16 = 4;
const MAX_DNS_PTR_HOPS: usize = 16;
const DNS_RR_TYPE_OPT: u16 = 41;

/// Returns a cryptographically random 64-bit integer seeded from the OS CSPRNG.
#[cfg(target_os = "macos")]
pub fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    // SAFETY: `bytes` is a valid 8-byte writable stack buffer.
    unsafe {
        libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len());
    }
    u64::from_ne_bytes(bytes)
}

#[cfg(target_os = "linux")]
pub fn random_u64() -> u64 {
    crate::shm::csprng_u64().expect("getrandom for Kosm-Net")
}

/// Process-FD-aware NAT socket budget shared by TCP, UDP, DNS, and ICMP proxies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NatBudget {
    pub total_sockets: usize,
    pub max_tcp: usize,
    pub max_udp: usize,
    pub max_dns: usize,
    pub max_icmp: usize,
}

pub(super) fn current_nofile_limit() -> usize {
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `rl` is a valid mutable `libc::rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
        usize::try_from(rl.rlim_cur).unwrap_or(usize::MAX)
    } else {
        256
    }
}

impl NatBudget {
    /// Derives a safe NAT socket budget from the current process `RLIMIT_NOFILE`,
    /// leaving FD headroom for disks, IPC sockets, pipes, and control threads.
    pub fn for_current_rlimit(desired_total: usize) -> Self {
        Self::with_limit(current_nofile_limit(), desired_total)
    }

    /// Build the Kosm-Net budget from a previously captured soft `RLIMIT_NOFILE`.
    pub fn for_rlimit(nofile: usize) -> Self {
        Self::with_limit(nofile, 512)
    }

    fn with_limit(nofile: usize, desired_total: usize) -> Self {
        // Reserve at least 128 FDs for non-network subsystems when the soft limit
        // allows, or half the soft limit for small limits.
        let safe_cap = if nofile >= 256 { nofile - 128 } else { nofile / 2 };
        Self::from_total(desired_total.min(safe_cap).min(512))
    }

    /// Constructs proportional per-protocol caps bounded by `total_sockets`.
    pub fn from_total(total_sockets: usize) -> Self {
        let total = total_sockets.max(16);
        let max_tcp = total.min(256);
        let max_udp = (total / 2).clamp(16, 256);
        let max_dns = (total / 4).clamp(16, 128);
        let max_icmp = (total / 8).clamp(8, 64);
        Self { total_sockets: total, max_tcp, max_udp, max_dns, max_icmp }
    }
}

// ---------------------------------------------------------------------------
// Static Address Classification (IPv4 & IPv6)
// ---------------------------------------------------------------------------

/// Returns `true` if `ip` is IPv4 loopback (`127.0.0.0/8`) or unspecified (`0.0.0.0/8`).
#[inline]
pub fn is_loopback_or_unspec_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 127 || o[0] == 0
}

/// Returns `true` if `ip` is `::1`, `::`, IPv4-mapped loopback/unspec
/// (`::ffff:127.0.0.0/104`, `::ffff:0.0.0.0/104`), or IPv4-compatible loopback (`::127.0.0.0/104`).
#[inline]
pub fn is_loopback_or_unspec_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        let v4 = ipv4_from_tail(s[6], s[7]);
        return is_loopback_or_unspec_v4(v4);
    }
    if s[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = ipv4_from_tail(s[6], s[7]);
        return ip.is_unspecified() || ip.is_loopback() || is_loopback_or_unspec_v4(v4);
    }
    false
}

/// Returns `true` if an Ethernet frame from the guest targets a host-loopback or
/// unspecified IPv4/IPv6 destination (`127.0.0.0/8`, `0.0.0.0/8`, `::1`, `::`,
/// IPv4-mapped loopback/unspecified, or IPv4-compatible loopback).
pub fn is_frame_to_host_loopback(frame: &[u8]) -> bool {
    if frame.len() < 14 {
        return false;
    }
    let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    match ethertype {
        0x0800 => {
            if frame.len() < 34 {
                return false;
            }
            let dst = Ipv4Addr::new(frame[30], frame[31], frame[32], frame[33]);
            is_loopback_or_unspec_v4(dst)
        }
        0x86dd => {
            if frame.len() < 54 {
                return false;
            }
            let mut oct = [0u8; 16];
            oct.copy_from_slice(&frame[38..54]);
            is_loopback_or_unspec_v6(Ipv6Addr::from(oct))
        }
        _ => false,
    }
}

#[inline]
const fn ipv4_from_tail(hi: u16, lo: u16) -> Ipv4Addr {
    Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
}

/// Static IPv4 egress rules independent of dynamic host interface addresses.
///
/// Control-plane handlers (DHCP 68->67, validated DNS 10.0.2.3:53, local ICMP Echo to
/// gateway/DNS, explicit `guest_fwds`, and active `hostfwd` flows) MUST be dispatched
/// before calling this check.
pub fn is_static_blocked_v4(ip: Ipv4Addr, host_loopback: bool) -> bool {
    let o = ip.octets();

    // 0.0.0.0/8 ("this network" / unspecified; macOS routes 0.0.0.0 to localhost).
    if o[0] == 0 {
        return true;
    }
    // 127.0.0.0/8 host loopback.
    if o[0] == 127 {
        return !host_loopback;
    }
    // Virtual NAT control-plane and subnet boundary addresses (10.0.2.0/24).
    if ip == VIRTUAL_GW_V4 {
        return !host_loopback;
    }
    if ip == VIRTUAL_DNS_V4 || ip == VIRTUAL_GUEST_V4 || ip == VIRTUAL_NET_V4 || ip == VIRTUAL_BCAST_V4 {
        return true;
    }
    // 169.254.0.0/16 Link-Local / APIPA / cloud metadata (169.254.169.254).
    if o[0] == 169 && o[1] == 254 {
        return true;
    }
    // 224.0.0.0/4 Multicast (mDNS, SSDP, etc.) and 240.0.0.0/4 Reserved + 255.255.255.255 Broadcast.
    if o[0] >= 224 {
        return true;
    }
    // RFC 5737 Documentation (TEST-NET-1/2/3) & RFC 2544 Benchmarking (198.18.0.0/15).
    if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
    {
        return true;
    }
    false
}

/// Static IPv6 egress rules independent of dynamic host interface addresses.
pub fn is_static_blocked_v6(ip: Ipv6Addr, host_loopback: bool) -> bool {
    let s = ip.segments();

    // Unspecified (::) is always blocked.
    if ip.is_unspecified() {
        return true;
    }
    // Loopback (::1).
    if ip.is_loopback() {
        return !host_loopback;
    }
    // IPv4-mapped (::ffff:0:0/96): unwrap embedded IPv4 and recursively apply IPv4 policy.
    if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        return is_static_blocked_v4(ipv4_from_tail(s[6], s[7]), host_loopback);
    }
    // IPv4-compatible (::/96, deprecated RFC 4291) — covers ::127.0.0.1 etc.
    if s[0..6] == [0, 0, 0, 0, 0, 0] {
        return true;
    }
    // IPv4-translated / SIIT (::ffff:0:0:0/96, RFC 2765).
    if s[0..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        return true;
    }
    // Virtual gateway IPv6 addresses: allowed only when host_loopback == true (mapped to ::1).
    if ip == VIRTUAL_GW_V6_LL || ip == GUEST_GW_IPV6_ULA || ip == LEGACY_VIRTUAL_GW_V6_SL {
        return !host_loopback;
    }
    // Virtual DNS server (`fd00:10:0:2::3`) and subnet-router anycast (`fd00:10:0:2::`) are
    // never valid general egress targets (port 53 DNS is dispatched before egress checks).
    if ip == GUEST_DNS_IPV6_ULA || ip == GUEST_IPV6_ULA_PREFIX {
        return true;
    }
    // Link-Local (fe80::/10).
    if (s[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // Site-Local (fec0::/10, deprecated RFC 3879 — includes fec0::2 / fec0::3).
    if (s[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // Multicast (ff00::/8).
    if (s[0] & 0xff00) == 0xff00 {
        return true;
    }
    // NAT64 well-known (64:ff9b::/96, RFC 6052) and local-use (64:ff9b:1::/48, RFC 8215).
    if s[0] == 0x0064 && s[1] == 0xff9b && (s[2] == 0x0001 || s[2..6] == [0, 0, 0, 0]) {
        return true;
    }
    // 6to4 (2002::/16, RFC 3056).
    if s[0] == 0x2002 {
        return true;
    }
    // Teredo (2001:0000::/32, RFC 4380).
    if s[0] == 0x2001 && s[1] == 0x0000 {
        return true;
    }
    // Documentation (2001:db8::/32, RFC 3849).
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return true;
    }
    // Benchmarking (2001:2::/48, RFC 5180).
    if s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0x0000 {
        return true;
    }
    // Discard-Only (100::/64, RFC 6666).
    if s[0..4] == [0x0100, 0, 0, 0] {
        return true;
    }

    false
}

/// Static IPv4/IPv6 egress check without host interface IP lookup.
#[inline]
pub fn is_static_blocked_ip(ip: IpAddr, host_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_static_blocked_v4(v4, host_loopback),
        IpAddr::V6(v6) => is_static_blocked_v6(v6, host_loopback),
    }
}

// ---------------------------------------------------------------------------
// Dynamic Egress Policy (Static Rules + Cached Host Interface IPs)
// ---------------------------------------------------------------------------

/// Addresses and directed broadcasts from a single interface enumeration.
#[derive(Clone, Default)]
pub(super) struct HostIpSnapshot {
    pub(super) v4: Vec<Ipv4Addr>,
    pub(super) v6: Vec<Ipv6Addr>,
    pub(super) bcast_v4: Vec<Ipv4Addr>,
    /// See [`subnet_router_anycast_v6`]. Empty on macOS.
    pub(super) anycast_v6: Vec<Ipv6Addr>,
}

/// Unified outbound egress validator shared between Kosm-Net and VirtIO-Net.
///
/// Blocks access to host services bound to `0.0.0.0` / `[::]` through any host
/// interface when `host_loopback == false`. Confined Linux helpers can't open a netlink socket to
/// ask for them again, and have an `AddressWatch` from before.
pub struct EgressPolicy {
    host_loopback: bool,
    /// Nothing is let out at all, whatever the address.
    closed: bool,
    discovered: HostIpSnapshot,
    extra_v4: Vec<Ipv4Addr>,
    extra_v6: Vec<Ipv6Addr>,
    extra_bcast_v4: Vec<Ipv4Addr>,
    last_refresh: Option<Instant>,
    #[cfg(target_os = "linux")]
    watch: Option<Arc<AddressWatch>>,
    /// The addresses changed and could not be read, so nothing is let out until they can.
    unread: bool,
}

impl EgressPolicy {
    /// Creates a new policy and performs an initial `getifaddrs()` snapshot.
    pub fn new(host_loopback: bool) -> Self {
        Self::from_snapshot(host_loopback, snapshot_host_ips(), true)
    }

    pub(super) fn from_snapshot(host_loopback: bool, discovered: HostIpSnapshot, refresh: bool) -> Self {
        Self {
            host_loopback,
            closed: false,
            discovered,
            extra_v4: Vec::new(),
            extra_v6: Vec::new(),
            extra_bcast_v4: Vec::new(),
            last_refresh: refresh.then(Instant::now),
            #[cfg(target_os = "linux")]
            watch: None,
            unread: false,
        }
    }

    /// The same policy, with the addresses the host has at the time of each check. The snapshot may
    /// be from long before.
    #[cfg(target_os = "linux")]
    pub(super) fn watching(self, watch: Arc<AddressWatch>) -> Self {
        Self { watch: Some(watch), unread: true, ..self }
    }

    /// The same policy with every destination blocked, for a guest only the host's forwards reach.
    pub(super) fn closed(self) -> Self {
        Self { closed: true, ..self }
    }

    #[inline]
    pub fn host_loopback(&self) -> bool {
        self.host_loopback
    }

    /// Injects an additional host interface IP (preserved across `getifaddrs()` refreshes).
    pub fn inject_host_ip(&mut self, ip: IpAddr) {
        match ip {
            IpAddr::V4(v4) => {
                if !self.extra_v4.contains(&v4) {
                    self.extra_v4.push(v4);
                }
            }
            IpAddr::V6(v6) => {
                if !self.extra_v6.contains(&v6) {
                    self.extra_v6.push(v6);
                }
            }
        }
    }

    /// Injects an IPv4 host interface address and its directed subnet broadcast (`ip | !mask`).
    pub fn inject_host_ipv4_subnet(&mut self, ip: Ipv4Addr, netmask: Ipv4Addr) {
        self.inject_host_ip(IpAddr::V4(ip));
        if let Some(bcast) = directed_broadcast_v4(ip, netmask)
            && !self.extra_bcast_v4.contains(&bcast)
        {
            self.extra_bcast_v4.push(bcast);
        }
    }

    /// Returns all currently cached host interface IPs (discovered + injected).
    pub fn host_interface_ips(&self) -> Vec<IpAddr> {
        let mut out = Vec::with_capacity(
            self.discovered.v4.len() + self.discovered.v6.len() + self.extra_v4.len() + self.extra_v6.len(),
        );
        for &ip in self.discovered.v4.iter().chain(self.extra_v4.iter()) {
            out.push(IpAddr::V4(ip));
        }
        for &ip in self.discovered.v6.iter().chain(self.extra_v6.iter()) {
            out.push(IpAddr::V6(ip));
        }
        out
    }

    /// Refreshes the cached interfaces periodically when discovery is available.
    #[inline]
    pub fn maybe_refresh(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(watch) = &self.watch {
            if watch.changed() || self.unread {
                let read = watch.addresses();
                self.unread = read.is_err();
                self.discovered = read.unwrap_or_default();
            }
            return;
        }
        if self.last_refresh.is_some_and(|last| last.elapsed() >= DEFAULT_HOST_IP_REFRESH) {
            self.refresh_host_ips();
        }
    }

    /// Immediately snapshots all local interface addresses via `libc::getifaddrs()`.
    pub fn refresh_host_ips(&mut self) {
        self.discovered = snapshot_host_ips();
        self.last_refresh = self.last_refresh.map(|_| Instant::now());
    }

    /// Returns `true` if an outbound IPv4 destination must be blocked (refreshing host IPs if due).
    pub fn is_blocked_v4(&mut self, ip: Ipv4Addr) -> bool {
        self.maybe_refresh();
        self.is_blocked_v4_cached(ip)
    }

    /// Returns `true` if an outbound IPv6 destination must be blocked (refreshing host IPs if due).
    pub fn is_blocked_v6(&mut self, ip: Ipv6Addr) -> bool {
        self.maybe_refresh();
        self.is_blocked_v6_cached(ip)
    }

    /// Returns `true` if an outbound IP destination must be blocked (refreshing host IPs if due).
    pub fn is_blocked_ip(&mut self, ip: IpAddr) -> bool {
        self.maybe_refresh();
        self.is_blocked_ip_cached(ip)
    }

    /// Non-refreshing IPv4 egress check against static rules and cached host IPs/broadcasts.
    pub fn is_blocked_v4_cached(&self, ip: Ipv4Addr) -> bool {
        if self.closed || self.unread || is_static_blocked_v4(ip, self.host_loopback) {
            return true;
        }
        // Directed subnet broadcasts on any host interface are always blocked.
        if self.discovered.bcast_v4.contains(&ip) || self.extra_bcast_v4.contains(&ip) {
            return true;
        }
        if !self.host_loopback && (self.discovered.v4.contains(&ip) || self.extra_v4.contains(&ip)) {
            return true;
        }
        false
    }

    /// Non-refreshing IPv6 egress check against static rules, recursive IPv4-mapped rules,
    /// and cached host IPs.
    pub fn is_blocked_v6_cached(&self, ip: Ipv6Addr) -> bool {
        if self.closed || self.unread {
            return true;
        }
        let s = ip.segments();
        // IPv4-mapped (::ffff:0:0/96): recursively check full IPv4 policy (including host IPs!).
        if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
            return self.is_blocked_v4_cached(ipv4_from_tail(s[6], s[7]));
        }
        if is_static_blocked_v6(ip, self.host_loopback) {
            return true;
        }
        let found = &self.discovered;
        !self.host_loopback
            && (found.v6.contains(&ip) || found.anycast_v6.contains(&ip) || self.extra_v6.contains(&ip))
    }

    /// Non-refreshing IPv4/IPv6 egress check.
    #[inline]
    pub fn is_blocked_ip_cached(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.is_blocked_v4_cached(v4),
            IpAddr::V6(v6) => self.is_blocked_v6_cached(v6),
        }
    }
}

pub(super) fn directed_broadcast_v4(ip: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    let mask_bits = u32::from(netmask);
    // Skip /32 point-to-point, /31 RFC 3021, and /0 default masks.
    if mask_bits == 0 || mask_bits >= 0xffff_fffe {
        return None;
    }
    Some(Ipv4Addr::from(u32::from(ip) | !mask_bits))
}

/// The address that means any router of a subnet (RFC 4291, 2.6.1), which is the host's too on each
/// subnet it has an address in, once Linux forwards IPv6. It is in no list of the host's addresses, and
/// nothing tells of the forwarding being turned on, so it counts as the host's all the time. A prefix
/// that leaves it no room has none (RFC 6164), as in the kernel.
#[cfg(target_os = "linux")]
pub(super) fn subnet_router_anycast_v6(ip: Ipv6Addr, prefix: u32) -> Option<Ipv6Addr> {
    const LONGEST_PREFIX: u32 = 126;
    if !(1..=LONGEST_PREFIX).contains(&prefix) {
        return None;
    }
    let anycast = Ipv6Addr::from(ip.to_bits() & (u128::MAX << (u128::BITS - prefix)));
    (!anycast.is_unspecified()).then_some(anycast)
}

struct IfAddrsGuard(*mut libc::ifaddrs);

impl Drop for IfAddrsGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `libc::getifaddrs`.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
}

pub(super) fn snapshot_host_ips() -> HostIpSnapshot {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out-pointer for `getifaddrs`.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return HostIpSnapshot::default();
    }
    let _guard = IfAddrsGuard(head);

    let mut v4_list = Vec::new();
    let mut v6_list = Vec::new();
    let mut bcast_v4_list = Vec::new();
    #[cfg_attr(not(target_os = "linux"), expect(unused_mut))]
    let mut anycast_v6 = Vec::new();

    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a valid node in the linked list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() {
            // SAFETY: `ifa_addr` is non-null and points to a `sockaddr`.
            let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
            match family {
                libc::AF_INET => {
                    // SAFETY: `sa_family == AF_INET`, so `ifa_addr` points to `sockaddr_in`.
                    let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                    let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                    if !v4_list.contains(&ip) {
                        v4_list.push(ip);
                    }
                    if !ifa.ifa_netmask.is_null() {
                        // SAFETY: `ifa_netmask` is non-null; verify family before cast.
                        let mask_family = i32::from(unsafe { (*ifa.ifa_netmask).sa_family });
                        if mask_family == libc::AF_INET {
                            // SAFETY: `ifa_netmask` is an `AF_INET` `sockaddr_in`.
                            let msin = unsafe { &*(ifa.ifa_netmask.cast::<libc::sockaddr_in>()) };
                            let mask = Ipv4Addr::from(msin.sin_addr.s_addr.to_ne_bytes());
                            if let Some(bcast) = directed_broadcast_v4(ip, mask)
                                && !bcast_v4_list.contains(&bcast)
                            {
                                bcast_v4_list.push(bcast);
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    let dst = ifa.ifa_dstaddr;
                    #[cfg(target_os = "linux")]
                    let dst = ifa.ifa_ifu;
                    if (ifa.ifa_flags & (libc::IFF_BROADCAST as u32)) != 0 && !dst.is_null() {
                        // SAFETY: `ifa_dstaddr` holds broadcast address when `IFF_BROADCAST` is set.
                        let dst_family = i32::from(unsafe { (*dst).sa_family });
                        if dst_family == libc::AF_INET {
                            // SAFETY: `ifa_dstaddr` is an `AF_INET` `sockaddr_in`.
                            let bsin = unsafe { &*(dst.cast::<libc::sockaddr_in>()) };
                            let bcast = Ipv4Addr::from(bsin.sin_addr.s_addr.to_ne_bytes());
                            if !bcast.is_unspecified() && !bcast_v4_list.contains(&bcast) {
                                bcast_v4_list.push(bcast);
                            }
                        }
                    }
                }
                libc::AF_INET6 => {
                    // SAFETY: `sa_family == AF_INET6`, so `ifa_addr` points to `sockaddr_in6`.
                    let sin6 = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                    let ip6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    if !v6_list.contains(&ip6) {
                        v6_list.push(ip6);
                    }
                    #[cfg(target_os = "linux")]
                    if !ifa.ifa_netmask.is_null() {
                        // SAFETY: glibc and musl give an `AF_INET6` address a netmask of the same kind.
                        let mask = unsafe { &*(ifa.ifa_netmask.cast::<libc::sockaddr_in6>()) };
                        let prefix = u128::from_be_bytes(mask.sin6_addr.s6_addr).leading_ones();
                        anycast_v6.extend(subnet_router_anycast_v6(ip6, prefix));
                    }
                }
                _ => {}
            }
        }
        cur = ifa.ifa_next;
    }

    HostIpSnapshot { v4: v4_list, v6: v6_list, bcast_v4: bcast_v4_list, anycast_v6 }
}

// ---------------------------------------------------------------------------
// DNS Wire Framing Validation (RFC 1035 / RFC 6891)
// ---------------------------------------------------------------------------

/// Validates a DNS wire-format name starting at `start` and returns the byte offset
/// immediately following the name in `pkt`.
///
/// Enforces RFC 1035 label bounds (`<= 63`), total wire length (`<= 255`), and
/// backward-only compression pointers with a bounded hop count to prevent cycles.
fn parse_dns_name(pkt: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    let mut end_after_first_ptr: Option<usize> = None;
    let mut wire_len = 0usize;
    let mut hops = 0usize;

    loop {
        let len_byte = *pkt.get(pos)?;
        if len_byte == 0 {
            wire_len = wire_len.checked_add(1)?;
            if wire_len > MAX_DNS_QNAME_WIRE_LEN {
                return None;
            }
            return Some(end_after_first_ptr.unwrap_or(pos + 1));
        }

        let tag = len_byte & 0xc0;
        if tag == 0xc0 {
            let lo = *pkt.get(pos + 1)?;
            let target = (usize::from(len_byte & 0x3f) << 8) | usize::from(lo);
            // Strictly backward pointer into the body (after 12-byte header) prevents loops.
            if target < DNS_HEADER_LEN || target >= pos {
                return None;
            }
            hops += 1;
            if hops > MAX_DNS_PTR_HOPS {
                return None;
            }
            if end_after_first_ptr.is_none() {
                end_after_first_ptr = Some(pos + 2);
            }
            pos = target;
            continue;
        }

        if tag != 0 {
            // Reserved label prefix bits (0x40 or 0x80) are invalid in DNS wire format.
            return None;
        }

        let label_len = usize::from(len_byte);
        if label_len > MAX_DNS_LABEL_LEN {
            return None;
        }
        wire_len = wire_len.checked_add(1 + label_len)?;
        if wire_len > MAX_DNS_QNAME_WIRE_LEN {
            return None;
        }
        let next = pos.checked_add(1 + label_len)?;
        if next > pkt.len() {
            return None;
        }
        pos = next;
    }
}

/// Validates that `pkt` is a well-formed DNS query (RFC 1035 / EDNS0).
///
/// Requires:
/// - `12 <= pkt.len() <= 4096`
/// - `QR == 0` (query) and standard `OPCODE == 0`
/// - `1 <= QDCOUNT <= 16`, `ANCOUNT == 0`, `NSCOUNT == 0`, `ARCOUNT <= 4`
/// - Valid question QNAME + QTYPE + QCLASS for every question
/// - Any additional RRs must be well-formed EDNS0 OPT (`TYPE == 41`) records
/// - Exact packet consumption (no trailing unparsed tunnel bytes)
///
/// Returns `Some(tx_id)` on success or `None` if malformed / non-DNS.
pub fn validate_dns_query(pkt: &[u8]) -> Option<u16> {
    if pkt.len() < DNS_HEADER_LEN || pkt.len() > MAX_DNS_MESSAGE_LEN {
        return None;
    }

    let tx_id = u16::from_be_bytes([pkt[0], pkt[1]]);
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    let qr = (flags >> 15) & 1;
    let opcode = (flags >> 11) & 0x0f;
    if qr != 0 || opcode != 0 {
        return None;
    }

    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]);
    let nscount = u16::from_be_bytes([pkt[8], pkt[9]]);
    let arcount = u16::from_be_bytes([pkt[10], pkt[11]]);

    if qdcount == 0
        || qdcount > MAX_DNS_QUESTIONS
        || ancount != 0
        || nscount != 0
        || arcount > MAX_DNS_ADDITIONAL
    {
        return None;
    }

    let mut pos = DNS_HEADER_LEN;
    for _ in 0..qdcount {
        pos = parse_dns_name(pkt, pos)?;
        // QTYPE (2) + QCLASS (2)
        pos = pos.checked_add(4)?;
        if pos > pkt.len() {
            return None;
        }
    }

    for _ in 0..arcount {
        pos = parse_dns_name(pkt, pos)?;
        // TYPE (2) + CLASS (2) + TTL (4) + RDLENGTH (2)
        let rr_hdr_end = pos.checked_add(10)?;
        if rr_hdr_end > pkt.len() {
            return None;
        }
        let rr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        if rr_type != DNS_RR_TYPE_OPT {
            return None;
        }
        let rdlen = usize::from(u16::from_be_bytes([pkt[pos + 8], pkt[pos + 9]]));
        pos = rr_hdr_end.checked_add(rdlen)?;
        if pos > pkt.len() {
            return None;
        }
    }

    if pos != pkt.len() {
        return None;
    }

    Some(tx_id)
}

/// Validates that `pkt` is a DNS response matching `expected_tx_id` with `QR == 1`
/// and bounded length `12..=4096`.
pub fn validate_dns_response(pkt: &[u8], expected_tx_id: u16) -> bool {
    if pkt.len() < DNS_HEADER_LEN || pkt.len() > MAX_DNS_MESSAGE_LEN {
        return false;
    }
    let tx_id = u16::from_be_bytes([pkt[0], pkt[1]]);
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    let qr = (flags >> 15) & 1;
    tx_id == expected_tx_id && qr == 1
}

// ---------------------------------------------------------------------------
// Upstream DNS Server Discovery (/etc/resolv.conf)
// ---------------------------------------------------------------------------

pub(super) fn add_dns_server(servers: &mut Vec<SocketAddr>, ip: IpAddr) {
    let usable = match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] != 0 && !v4.is_link_local() && o[0] < 224
        }
        IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_multicast() && !v6.is_unicast_link_local(),
    };
    let server = SocketAddr::new(ip, DNS_PORT);
    if usable && !servers.contains(&server) {
        servers.push(server);
    }
}

/// Parses `/etc/resolv.conf` content into upstream DNS resolver endpoints (port 53).
///
/// Rejects unspecified, multicast, broadcast, and link-local (`169.254.0.0/16`, `fe80::/10`)
/// addresses. Loopback entries (`127.0.0.1`/`::1`) are permitted only on port 53 because all
/// DNS proxy paths strictly validate DNS wire queries and responses before forwarding.
pub fn parse_resolv_conf_servers(contents: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if parts.next() == Some("nameserver")
            && let Some(raw_ip) = parts.next()
        {
            // Skip scoped IPv6 link-local resolvers (e.g. fe80::1%en0) since sin6_scope_id is not resolved.
            if raw_ip.contains('%') {
                continue;
            }
            let Ok(ip) = raw_ip.parse::<IpAddr>() else {
                continue;
            };
            add_dns_server(&mut servers, ip);
        }
    }
    if servers.is_empty() {
        servers.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), DNS_PORT));
        servers.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), DNS_PORT));
    }
    servers
}

/// Discovers host upstream DNS servers from `/etc/resolv.conf`, falling back to public resolvers.
pub fn discover_upstream_dns() -> Vec<SocketAddr> {
    let contents = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    parse_resolv_conf_servers(&contents)
}

/// Discovers the primary IPv4 upstream DNS server from `/etc/resolv.conf` (fallback `1.1.1.1:53`).
pub fn discover_upstream_dns_v4() -> SocketAddrV4 {
    for sa in discover_upstream_dns() {
        if let SocketAddr::V4(v4) = sa {
            return v4;
        }
    }
    SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), DNS_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prebound_interface_addresses_and_nofile_limit() {
        let v4 = Ipv4Addr::new(192, 168, 42, 17);
        let v6 = "fd42:abcd::17".parse::<Ipv6Addr>().unwrap();
        let broadcast = Ipv4Addr::new(192, 168, 42, 255);
        let snapshot =
            HostIpSnapshot { v4: vec![v4], v6: vec![v6], bcast_v4: vec![broadcast], anycast_v6: Vec::new() };
        let mut restricted = EgressPolicy::from_snapshot(false, snapshot.clone(), false);
        let mut allowed = EgressPolicy::from_snapshot(true, snapshot, false);
        for ip in [IpAddr::V4(v4), IpAddr::V6(v6), IpAddr::V6(v4.to_ipv6_mapped())] {
            assert!(restricted.is_blocked_ip(ip));
            assert!(!allowed.is_blocked_ip(ip));
        }
        assert!(allowed.is_blocked_v4(broadcast));
        assert!(!restricted.is_blocked_v4(Ipv4Addr::new(192, 168, 42, 18)));

        // A closed policy lets nothing out, not even what the open one allows.
        let snapshot = HostIpSnapshot::default();
        let mut closed = EgressPolicy::from_snapshot(true, snapshot, false).closed();
        for ip in ["9.9.9.9", "192.168.42.18", "127.0.0.1", "2620:fe::fe", "::1", "::ffff:9.9.9.9"] {
            assert!(closed.is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }

        assert_eq!(NatBudget::for_rlimit(96).total_sockets, 48);
        assert_eq!(NatBudget::for_rlimit(384), NatBudget::from_total(256));
        assert_eq!(NatBudget::for_rlimit(usize::MAX).total_sockets, 512);
        assert_eq!(NatBudget::for_rlimit(current_nofile_limit()), NatBudget::for_current_rlimit(512));
    }
}
