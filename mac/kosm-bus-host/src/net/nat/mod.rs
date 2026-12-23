// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `smoltcp 0.14` TCP transparent proxy, nonblocking socket NAT engine,
//! `hostfwd`/`guestfwd` bridges, UDP NAT, DNS proxy, and ICMP ping for Kosm-Net.

mod dispatch;
mod dns_tcp;
mod smol;
mod sockets;
mod tags;
mod tcp;
#[cfg(test)]
mod tests_v6;
mod udp_icmp;

use self::smol::{SmolShmDevice, build_smoltcp_iface};
use self::sockets::{open_tcp_listener, open_udp_bound};
use self::tags::{
    TAG_DNS_UDP, TAG_DOORBELL, TAG_HOSTFWD_TCP, TAG_HOSTFWD_UDP, TAG_ICMP_PING, TAG_STOP, TAG_TCP_CONN,
    TAG_UDP_NAT, make_tag, split_tag,
};
use self::tcp::{HostFwdTcpListener, TCP_HALF_OPEN_TIMEOUT, TcpConn, TcpFourTuple};
use self::udp_icmp::{
    DNS_IDLE_TIMEOUT, DnsUdpEntry, HostFwdUdpSocket, ICMP_IDLE_TIMEOUT, IcmpPingEntry, UDP_IDLE_TIMEOUT,
    UdpNatEntry, UdpNatKey,
};
#[cfg(target_os = "linux")]
use crate::net::address_watch::AddressWatch;
use crate::net::dhcp_dns::{
    ETH_HLEN, GUEST_IPV4, GW_IPV4, GW_IPV6_LL, GW_MAC, build_arp_reply, build_ipv6_icmp_frame,
    snapshot_helper_dns,
};
use crate::net::egress::{
    DNS_PORT, EgressPolicy, HostIpSnapshot, NatBudget, current_nofile_limit, discover_upstream_dns,
    snapshot_host_ips,
};
use crate::net::reach::Reach;
use crate::net::ring::{NetRingSet, NetTxRings};
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair};
use crate::{NetConfig, NetGuestFwd, NetHostFwd};
use smoltcp::iface::{Interface, PollResult, SocketSet};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::EthernetAddress;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const NEIGHBOR_REFRESH_INTERVAL: Duration = Duration::from_secs(25);
/// Cadence for background idle/timeout reaping (closed sockets & timer expirations reap immediately).
const REAP_INTERVAL: Duration = Duration::from_millis(250);

/// Shared diagnostic counters observable by tests and monitoring.
#[derive(Default)]
pub(crate) struct NetStats {
    pub(crate) blocked_loopback: AtomicU64,
    pub(crate) tcp_conns_opened: AtomicU64,
    pub(crate) udp_packets_nat: AtomicU64,
    pub(crate) gso_drops: AtomicU64,
    pub(crate) dns_invalid_dropped: AtomicU64,
    pub(crate) udp_spoof_dropped: AtomicU64,
    pub(crate) tcp_pumps: AtomicU64,
    pub(crate) smol_polls: AtomicU64,
}

/// Pre-bound `hostfwd` TCP listeners and UDP sockets opened before Seatbelt entry so
/// `BoundNetHelper` can run under `(deny network-bind)` and hand them to `NetEngine` on `HELLO`.
pub(crate) struct PreboundHostFwds {
    tcp: Vec<HostFwdTcpListener>,
    udp: Vec<HostFwdUdpSocket>,
    bound_ports: Vec<(u16, bool)>,
}

impl PreboundHostFwds {
    /// Binds all configured TCP/UDP `hostfwd` sockets on `127.0.0.1` synchronously.
    pub(crate) fn bind(host_fwds: &[NetHostFwd]) -> io::Result<Self> {
        let mut tcp = Vec::new();
        let mut udp = Vec::new();
        let mut bound_ports = Vec::with_capacity(host_fwds.len());

        for fwd in host_fwds {
            if fwd.udp {
                let (fd, bound_port) = open_udp_bound(fwd.host_port)?;
                bound_ports.push((bound_port, true));
                udp.push(HostFwdUdpSocket { fd, guest_port: fwd.guest_port, sessions: HashMap::new() });
            } else {
                let (fd, bound_port) = open_tcp_listener(fwd.host_port)?;
                bound_ports.push((bound_port, false));
                tcp.push(HostFwdTcpListener { fd, guest_port: fwd.guest_port });
            }
        }
        Ok(Self { tcp, udp, bound_ports })
    }

    #[inline]
    pub(crate) fn bound_ports(&self) -> &[(u16, bool)] {
        &self.bound_ports
    }

    /// Another descriptor of each TCP forward's listener.
    pub(crate) fn tcp_listeners(&self) -> io::Result<Vec<OwnedFd>> {
        self.tcp.iter().map(|listener| listener.fd.try_clone()).collect()
    }
}

/// Captured before sandbox entry and reused for every authenticated session.
/// Keep the addresses independent of the effective loopback policy negotiated in HELLO.
#[derive(Clone)]
pub(super) struct NetEnvironment {
    host_ips: HostIpSnapshot,
    upstream_dns: Vec<SocketAddr>,
    nofile: usize,
    refresh: bool,
    reach: Reach,
    #[cfg(target_os = "linux")]
    watch: Option<Arc<AddressWatch>>,
}

impl NetEnvironment {
    fn capture(upstream_dns: Vec<SocketAddr>, refresh: bool) -> Self {
        Self {
            host_ips: snapshot_host_ips(),
            upstream_dns,
            nofile: current_nofile_limit(),
            refresh,
            reach: Reach::Anywhere,
            #[cfg(target_os = "linux")]
            watch: None,
        }
    }

    pub(super) fn for_helper(reach: Reach, bridged: bool) -> io::Result<Self> {
        let environment = match &reach {
            // Seatbelt permits periodic discovery. The Linux helper has the watch below for the
            // addresses, and may no longer be able to read the resolver configuration.
            Reach::Anywhere => Self::capture(snapshot_helper_dns(), cfg!(target_os = "macos")),
            // The host's own name servers are never asked for these, so they aren't looked up, and
            // no refresh may bring them in later.
            Reach::HostOnly => Self::capture(Vec::new(), false),
            Reach::OnlyThrough(only) => Self::capture(vec![SocketAddr::new(only.dns, DNS_PORT)], false),
        };
        // A guest that could reach an address the host only got later would have every service there
        // that listens on all of them. A bridge hands each frame on, whomever it is for.
        #[cfg(target_os = "linux")]
        let watch =
            (!bridged && reach != Reach::HostOnly).then(|| AddressWatch::open().map(Arc::new)).transpose()?;
        #[cfg(not(target_os = "linux"))]
        let _ = bridged;
        Ok(Self {
            reach,
            #[cfg(target_os = "linux")]
            watch,
            ..environment
        })
    }

    pub(super) fn uses_loopback_dns(&self) -> bool {
        self.upstream_dns.iter().any(|sa| sa.ip().is_loopback())
    }
}

/// Startup result returned synchronously from binding `host_fwds` before spawning the worker.
pub(crate) struct PreparedNetEngine {
    pub(crate) engine: NetEngine,
    pub(crate) bound_hostfwd_ports: Vec<(u16, bool)>,
}

pub(crate) struct NetEngine {
    kq: Poller,
    stop_pipe: Arc<PipePair>,
    doorbells: Arc<[Option<Doorbell>; 8]>,
    reset_flag: Arc<AtomicBool>,
    stats: Arc<NetStats>,

    mtu: u32,
    egress: EgressPolicy,
    reach: Reach,
    /// The log has been told that the one interface has gone.
    told_cut: bool,
    budget: NatBudget,
    tx_batch_truncated: bool,
    guest_mac: EthernetAddress,
    guest_ipv6: Option<Ipv6Addr>,
    guest_fwds: Vec<NetGuestFwd>,
    guest_fwd_ips: Vec<Ipv4Addr>,

    start_time: Instant,
    ip_id: u16,
    next_id: usize,
    next_ephemeral_port: u16,
    last_neighbor_refresh: Instant,
    last_dns_refresh: Option<Instant>,
    upstream_dns: Vec<SocketAddr>,

    tx_rings: Option<NetTxRings>,
    dev: SmolShmDevice,
    iface: Interface,
    sockets: SocketSet<'static>,

    hostfwd_tcp: Vec<HostFwdTcpListener>,
    hostfwd_udp: Vec<HostFwdUdpSocket>,
    hostfwd_bound_ports: Vec<(u16, bool)>,

    tcp_conns: HashMap<usize, TcpConn>,
    tcp_tuples: HashMap<TcpFourTuple, usize>,
    tcp_buf_bytes: usize,
    ready_tcp_ids: Vec<usize>,
    pump_scratch_ids: Vec<usize>,
    reap_tcp_scratch: Vec<(usize, bool)>,
    reap_id_scratch: Vec<usize>,
    last_reap: Instant,
    tcp_reap_needed: bool,
    force_reap: bool,

    udp_by_id: HashMap<usize, UdpNatEntry>,
    udp_by_key: HashMap<UdpNatKey, usize>,

    dns_pending: HashMap<usize, DnsUdpEntry>,
    icmp_by_id: HashMap<usize, IcmpPingEntry>,
    icmp_by_key: HashMap<(Ipv4Addr, Ipv4Addr, u16), usize>,

    tx_scratch: Vec<u8>,
    seg_scratch: Vec<u8>,
    dgram_scratch: Vec<u8>,
}

impl NetEngine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        cfg: &NetConfig,
        mtu: u32,
        guest_mac: EthernetAddress,
        rings: NetRingSet,
        doorbells: Arc<[Option<Doorbell>; 8]>,
        stop_pipe: Arc<PipePair>,
        reset_flag: Arc<AtomicBool>,
        stats: Arc<NetStats>,
    ) -> io::Result<PreparedNetEngine> {
        let prebound = PreboundHostFwds::bind(&cfg.host_fwds)?;
        Self::prepare_with_prebound(
            cfg,
            mtu,
            guest_mac,
            rings,
            doorbells,
            stop_pipe,
            reset_flag,
            stats,
            prebound,
            NetEnvironment::capture(discover_upstream_dns(), true),
            false,
        )
        .map_err(|(_, err)| err)
    }

    /// Prepares a `NetEngine` using already-bound `PreboundHostFwds` (no `bind()`/`listen()`
    /// syscalls performed), returning `prebound` intact on error so the caller can reuse it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_with_prebound(
        cfg: &NetConfig,
        mtu: u32,
        guest_mac: EthernetAddress,
        rings: NetRingSet,
        doorbells: Arc<[Option<Doorbell>; 8]>,
        stop_pipe: Arc<PipePair>,
        reset_flag: Arc<AtomicBool>,
        stats: Arc<NetStats>,
        mut prebound: PreboundHostFwds,
        environment: NetEnvironment,
        tcp_tx_csum: bool,
    ) -> Result<PreparedNetEngine, (PreboundHostFwds, io::Error)> {
        let kq = match Poller::new() {
            Ok(kq) => kq,
            Err(err) => return Err((prebound, err)),
        };
        if let Err(err) = kq.add_read(stop_pipe.read_fd(), make_tag(TAG_STOP, 0)) {
            return Err((prebound, err));
        }

        for (q, slot) in doorbells.iter().enumerate() {
            if let Some(pipe) = slot
                && let Err(err) = kq.add_read(pipe.read_fd(), make_tag(TAG_DOORBELL, q))
            {
                return Err((prebound, err));
            }
        }

        for (idx, u) in prebound.udp.iter_mut().enumerate() {
            u.sessions.clear();
            if let Err(err) = kq.add_read(u.fd.as_raw_fd(), make_tag(TAG_HOSTFWD_UDP, idx)) {
                return Err((prebound, err));
            }
        }
        for (idx, t) in prebound.tcp.iter().enumerate() {
            if let Err(err) = kq.add_read(t.fd.as_raw_fd(), make_tag(TAG_HOSTFWD_TCP, idx)) {
                return Err((prebound, err));
            }
        }

        let bound_hostfwd_ports = prebound.bound_ports.clone();
        let hostfwd_tcp = prebound.tcp;
        let hostfwd_udp = prebound.udp;
        let hostfwd_bound_ports = prebound.bound_ports;

        let start_time = Instant::now();
        let (tx_rings, rx_rings) = rings.into_parts();
        let mut dev = SmolShmDevice::new(mtu as usize, rx_rings, tcp_tx_csum);
        let iface = build_smoltcp_iface(&mut dev, SmolInstant::from_micros(0));

        let guest_fwd_ips: Vec<Ipv4Addr> =
            cfg.guest_fwds.iter().map(|g| Ipv4Addr::from_bits(g.guest_ipv4)).collect();

        let egress =
            EgressPolicy::from_snapshot(cfg.host_loopback, environment.host_ips, environment.refresh);
        let egress = if environment.reach == Reach::HostOnly { egress.closed() } else { egress };
        #[cfg(target_os = "linux")]
        let egress = match environment.watch {
            Some(watch) => egress.watching(watch),
            None => egress,
        };
        let budget = NatBudget::for_rlimit(environment.nofile);

        let mut engine = Self {
            kq,
            stop_pipe,
            doorbells,
            reset_flag,
            stats,
            mtu,
            egress,
            reach: environment.reach,
            told_cut: false,
            budget,
            tx_batch_truncated: false,
            guest_mac,
            guest_ipv6: None,
            guest_fwds: cfg.guest_fwds.clone(),
            guest_fwd_ips,
            start_time,
            ip_id: 1,
            next_id: 1,
            next_ephemeral_port: 49_152,
            last_neighbor_refresh: start_time - NEIGHBOR_REFRESH_INTERVAL,
            last_dns_refresh: environment.refresh.then_some(start_time),
            upstream_dns: environment.upstream_dns,
            tx_rings: Some(tx_rings),
            dev,
            iface,
            sockets: SocketSet::new(Vec::new()),
            hostfwd_tcp,
            hostfwd_udp,
            hostfwd_bound_ports,
            tcp_conns: HashMap::new(),
            tcp_tuples: HashMap::new(),
            tcp_buf_bytes: 0,
            ready_tcp_ids: Vec::with_capacity(64),
            pump_scratch_ids: Vec::with_capacity(64),
            reap_tcp_scratch: Vec::with_capacity(32),
            reap_id_scratch: Vec::with_capacity(32),
            last_reap: start_time,
            tcp_reap_needed: false,
            force_reap: false,
            udp_by_id: HashMap::new(),
            udp_by_key: HashMap::new(),
            dns_pending: HashMap::new(),
            icmp_by_id: HashMap::new(),
            icmp_by_key: HashMap::new(),
            tx_scratch: Vec::with_capacity(65_568),
            seg_scratch: Vec::with_capacity(65_568),
            dgram_scratch: vec![0u8; 65_536],
        };

        engine.refresh_guest_neighbor(true);

        Ok(PreparedNetEngine { engine, bound_hostfwd_ports })
    }

    /// Reclaims pre-bound `hostfwd` sockets without starting the worker loop.
    pub(crate) fn into_prebound(mut self) -> PreboundHostFwds {
        self.shutdown_all_sockets();
        PreboundHostFwds {
            tcp: self.hostfwd_tcp,
            udp: self.hostfwd_udp,
            bound_ports: self.hostfwd_bound_ports,
        }
    }

    #[cfg(test)]
    pub(crate) fn apply_test_overrides(
        &mut self,
        extra_host_ips: Vec<IpAddr>,
        upstream_dns_override: Option<Vec<SocketAddr>>,
    ) {
        for ip in extra_host_ips {
            self.egress.inject_host_ip(ip);
        }
        if let Some(servers) = upstream_dns_override {
            self.upstream_dns = servers;
            self.last_dns_refresh = None;
        }
    }

    /// Says once in the log that the interface the guest is held to has gone. The kernel refuses its
    /// sockets by itself, and without this nothing would say why the guest is offline.
    pub(super) fn note_if_cut(&mut self, err: &io::Error) {
        if self.told_cut || err.raw_os_error() != Some(libc::ENODEV) {
            return;
        }
        if let Some(interface) = self.reach.interface() {
            eprintln!(
                "kosm-net-helper: {} went away, so this machine's network is cut until the machine is \
                 started again",
                interface.name()
            );
            self.told_cut = true;
        }
    }

    #[inline]
    pub(super) fn total_nat_sockets(&self) -> usize {
        self.tcp_conns.len() + self.udp_by_id.len() + self.dns_pending.len() + self.icmp_by_id.len()
    }

    #[inline]
    fn smol_now(&self) -> SmolInstant {
        SmolInstant::from_micros(self.start_time.elapsed().as_micros() as i64)
    }

    #[inline]
    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_ephemeral_port(&mut self) -> u16 {
        for _ in 0..16_384 {
            let port = self.next_ephemeral_port;
            self.next_ephemeral_port = if port >= 65_534 { 49_152 } else { port + 1 };
            let used =
                self.tcp_tuples.keys().any(|t| t.remote_ip == IpAddr::V4(GW_IPV4) && t.remote_port == port);
            if !used {
                return port;
            }
        }
        self.next_ephemeral_port
    }

    /// Injects a synthetic ARP Reply `(GUEST_IPV4 -> guest_mac)` into `smoltcp` so its
    /// internal neighbor cache never misses or stalls on ARP expiry for the guest NIC.
    fn refresh_guest_neighbor(&mut self, force: bool) {
        let now_std = Instant::now();
        if !force && now_std.duration_since(self.last_neighbor_refresh) < NEIGHBOR_REFRESH_INTERVAL {
            return;
        }
        self.last_neighbor_refresh = now_std;
        let arp = build_arp_reply(self.guest_mac, GUEST_IPV4, GW_MAC, GW_IPV4);
        self.dev.push_ingress(&arp);
        let now = self.smol_now();
        let _ = self.iface.poll_ingress_single(now, &mut self.dev, &mut self.sockets);
    }

    /// Injects a synthetic ICMPv6 Neighbor Advertisement so `smoltcp` knows the guest's
    /// IPv6 link-layer address immediately.
    fn seed_ipv6_neighbor(&mut self, guest_ip6: Ipv6Addr) {
        if guest_ip6.is_unspecified() || guest_ip6.is_multicast() {
            return;
        }
        let mut na = [0u8; 32];
        na[0] = 136; // Neighbor Advertisement
        na[4] = 0x20; // OVERRIDE
        na[8..24].copy_from_slice(&guest_ip6.octets());
        na[24] = 2; // Target LLADDR
        na[25] = 1;
        na[26..32].copy_from_slice(&self.guest_mac.0);
        if let Some(frame) = build_ipv6_icmp_frame(self.guest_mac, GW_MAC, guest_ip6, GW_IPV6_LL, 255, &na) {
            self.dev.push_ingress(&frame);
            let now = self.smol_now();
            let _ = self.iface.poll_ingress_single(now, &mut self.dev, &mut self.sockets);
        }
    }

    /// Main event loop running on the dedicated `kosm-net-io` thread.
    /// Returns the pre-bound `hostfwd` sockets on clean shutdown so an out-of-process helper
    /// can retain them across sessions or drop them cleanly.
    pub(crate) fn run(mut self) -> PreboundHostFwds {
        let mut events = [crate::os_poll::Event::default(); 64];

        loop {
            if self.reset_flag.swap(false, Ordering::AcqRel) {
                self.perform_reset();
            }

            // 1. Flush any deferred RX frames before processing new work.
            self.dev.tx_sink.drain_deferred();

            // 2. Drain guest TX rings directly into engine dispatch (clear cons_sleeping first).
            self.tx_rings.as_ref().expect("tx_rings present").clear_tx_sleeping();
            let drained_tx = self.drain_guest_tx_batch();

            // 3. Single batched smoltcp ingress + egress poll for the entire drained batch.
            let now = self.smol_now();
            let poll_res = self.iface.poll(now, &mut self.dev, &mut self.sockets);
            self.stats.smol_polls.fetch_add(1, Ordering::Relaxed);
            if poll_res == PollResult::SocketStateChanged && drained_tx == 0 && self.ready_tcp_ids.is_empty()
            {
                self.tcp_reap_needed = true;
            }

            // 4. O(ready) TCP pumping driven by guest TX packets & socket readiness.
            let pumped = self.pump_ready_tcp_conns();

            // 5. Burst-flush newly-queued host->guest TCP segments & window updates into SHM.
            if pumped || drained_tx > 0 {
                let now2 = self.smol_now();
                for _ in 0..64 {
                    if self.iface.poll_egress(now2, &mut self.dev, &mut self.sockets) == PollResult::None {
                        break;
                    }
                }
            }

            // 6. Demand-driven / 250 ms throttled zero-alloc reaping (no per-loop O(N) scans).
            let now_std = Instant::now();
            let reap_due = now_std.duration_since(self.last_reap) >= REAP_INTERVAL;
            if self.tcp_reap_needed || self.force_reap || reap_due {
                self.reap_closed_tcp();
                self.tcp_reap_needed = false;
            }
            if self.force_reap || reap_due {
                self.reap_expired_dgrams();
                self.last_reap = now_std;
                self.force_reap = false;
            }

            // 7. Coalesced RX MSI-X raise for all frames pushed in this turn.
            self.dev.tx_sink.rings.flush_rx_irqs();

            // If a full TX batch was drained or progress was made and more TX work is waiting,
            // keep spinning without blocking to sustain multi-Gbit/s streaming.
            if (drained_tx > 0 || pumped) && self.has_immediate_tx_work() {
                continue;
            }

            // 8. Dekker sleep protocol: arm cons_sleeping = 1 and re-check TX rings before sleep.
            if self.tx_rings.as_ref().expect("tx_rings present").prepare_sleep_check_tx() {
                continue;
            }

            // 9. Compute the poll timeout (None = 0 idle wakeups/s when idle!).
            let timeout = self.compute_wait_timeout();

            let n = match self.kq.wait(&mut events, timeout) {
                Ok(n) => n,
                Err(_) => break,
            };
            if n == 0 {
                // Timer expired: ensure expired TCP/UDP/DNS/ICMP entries reap on the next turn.
                self.force_reap = true;
            }

            let mut should_stop = false;
            for ev in &events[..n] {
                let (kind, id) = split_tag(ev.tag);
                match kind {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_DOORBELL => {
                        if let Some(Some(pipe)) = self.doorbells.get(id) {
                            pipe.drain();
                        }
                        if id >= 4 {
                            self.dev.tx_sink.rings.on_rx_replenish(id - 4);
                        }
                    }
                    TAG_HOSTFWD_TCP => {
                        self.accept_hostfwd_tcp(id);
                    }
                    TAG_HOSTFWD_UDP => {
                        self.read_hostfwd_udp(id);
                    }
                    TAG_TCP_CONN => {
                        self.handle_tcp_host_event(id, ev.writable);
                    }
                    TAG_UDP_NAT => {
                        self.read_udp_nat(id);
                    }
                    TAG_DNS_UDP => {
                        self.read_dns_udp(id);
                    }
                    TAG_ICMP_PING => {
                        self.read_icmp_ping(id);
                    }
                    _ => {}
                }
            }

            if should_stop {
                break;
            }
        }

        self.shutdown_all_sockets();
        PreboundHostFwds {
            tcp: self.hostfwd_tcp,
            udp: self.hostfwd_udp,
            bound_ports: self.hostfwd_bound_ports,
        }
    }

    fn has_immediate_tx_work(&mut self) -> bool {
        if self.tx_batch_truncated || !self.ready_tcp_ids.is_empty() {
            return true;
        }
        // Check if smoltcp itself wants immediate egress and RX ring has space.
        let now = self.smol_now();
        let smol_immediate = self.dev.tx_sink.has_space_for(self.mtu as usize + ETH_HLEN)
            && self.iface.poll_delay(now, &self.sockets).is_some_and(|d| d == SmolDuration::ZERO);
        smol_immediate || !self.dev.ingress.is_empty()
    }

    fn compute_wait_timeout(&mut self) -> Option<Duration> {
        let mut timeout: Option<Duration> = None;

        // smoltcp TCP timers (retransmit, keepalive, close, etc.)
        let now = self.smol_now();
        if let Some(d) = self.iface.poll_delay(now, &self.sockets) {
            let std_d = Duration::from_micros(d.total_micros());
            timeout = Some(timeout.map_or(std_d, |cur| cur.min(std_d)));
        }

        // Schedule timeout for pending/half-open TCP connections so they are reaped promptly.
        let now_std = Instant::now();
        for conn in self.tcp_conns.values() {
            if conn.needs_half_open_timer(&self.sockets) {
                let rem = TCP_HALF_OPEN_TIMEOUT.saturating_sub(now_std.duration_since(conn.last_activity));
                timeout = Some(timeout.map_or(rem, |cur| cur.min(rem)));
            }
        }

        // Only schedule periodic timeout if transient UDP/DNS/ICMP NAT entries exist.
        for entry in self.dns_pending.values() {
            let rem = DNS_IDLE_TIMEOUT.saturating_sub(now_std.duration_since(entry.created));
            timeout = Some(timeout.map_or(rem, |cur| cur.min(rem)));
        }
        for entry in self.udp_by_id.values() {
            let rem = UDP_IDLE_TIMEOUT.saturating_sub(now_std.duration_since(entry.last_used));
            timeout = Some(timeout.map_or(rem, |cur| cur.min(rem)));
        }
        for entry in self.icmp_by_id.values() {
            let rem = ICMP_IDLE_TIMEOUT.saturating_sub(now_std.duration_since(entry.last_used));
            timeout = Some(timeout.map_or(rem, |cur| cur.min(rem)));
        }

        timeout
    }

    fn perform_reset(&mut self) {
        self.shutdown_all_sockets();
        self.dev.clear_ingress();
        self.dev.tx_sink.clear_deferred();
        self.tx_rings.as_mut().expect("tx_rings present").reset_all();
        self.dev.tx_sink.rings.reset_all();
        let now = self.smol_now();
        self.iface = build_smoltcp_iface(&mut self.dev, now);
        self.refresh_guest_neighbor(true);
        // The new interface has no neighbours, and the guest comes back with the address it had.
        self.guest_ipv6 = None;
    }

    fn shutdown_all_sockets(&mut self) {
        for (_, conn) in self.tcp_conns.drain() {
            if let Some(fd) = conn.host_fd.as_ref() {
                self.kq.delete_read(fd.as_raw_fd());
                self.kq.delete_write(fd.as_raw_fd());
            }
            self.sockets.remove(conn.smol_handle);
        }
        self.tcp_tuples.clear();
        self.tcp_buf_bytes = 0;
        self.ready_tcp_ids.clear();
        self.pump_scratch_ids.clear();
        self.tcp_reap_needed = false;
        self.force_reap = false;

        for (_, entry) in self.udp_by_id.drain() {
            self.kq.delete_read(entry.fd.as_raw_fd());
        }
        self.udp_by_key.clear();

        for (_, entry) in self.dns_pending.drain() {
            self.kq.delete_read(entry.fd.as_raw_fd());
        }

        for (_, entry) in self.icmp_by_id.drain() {
            self.kq.delete_read(entry.fd.as_raw_fd());
        }
        self.icmp_by_key.clear();

        for u in &mut self.hostfwd_udp {
            u.sessions.clear();
        }
    }
}
