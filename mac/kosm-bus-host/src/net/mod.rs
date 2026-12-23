// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Service 5 (`KOSM_BUS_SVC_NET`) connects multi-queue BAR 4 rings to an unprivileged
//! `smoltcp` NAT on a dedicated worker thread. A helper can also connect the rings
//! directly to vmnet on macOS or TAP on Linux.

#[cfg(target_os = "linux")]
mod address_watch;
pub mod bridge;
mod bridged;
mod dhcp_dns;
pub mod egress;
mod gso;
pub mod helper;
mod helper_client;
mod helper_proto;
mod nat;
mod reach;
mod ring;
#[cfg(target_os = "linux")]
pub mod tap;
#[cfg(target_os = "macos")]
mod vmnet;
pub use bridged::BridgedBackend;
#[cfg(target_os = "linux")]
pub use tap::TapBridgedBackend;

pub use bridge::{FramePush, NetHelperFrameBridge};
pub use reach::{OnlyThrough, OutboundInterface, Reach};

#[cfg(test)]
mod helper_test_support;
#[cfg(test)]
mod helper_tests;
#[cfg(test)]
mod tests;

use crate::net::helper_client::{NetHelperClient, prepare_irq_loop};
use crate::net::nat::{NetEngine, NetStats};
use crate::net::ring::{NetRingSet, init_net_ring};
use crate::shm::{Doorbell, PipePair, ShmRegion, kick_doorbell_fd};
use crate::worker::ServiceWorker;
use crate::{HostCallbacks, NetConfig};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_NET_SIZE, KOSM_BUS_MSIX_NET_RX_BASE, KOSM_BUS_MSIX_NET_TX_BASE, KOSM_BUS_PAGE_SIZE,
    KOSM_NET_ARENAS_BASE_OFF, KOSM_NET_DEFAULT_DNS_IPV4, KOSM_NET_DEFAULT_GUEST_IPV4,
    KOSM_NET_DEFAULT_GW_IPV4, KOSM_NET_DEFAULT_MASK_IPV4, KOSM_NET_DEFAULT_MTU, KOSM_NET_DEFAULT_QUEUES,
    KOSM_NET_F_CSUM, KOSM_NET_F_GRO, KOSM_NET_F_HOST_LOOPBACK_OFF, KOSM_NET_F_MTU, KOSM_NET_F_TSO4,
    KOSM_NET_F_TSO6, KOSM_NET_LINK_UP, KOSM_NET_MAGIC, KOSM_NET_MAX_DOORBELL_QUEUES, KOSM_NET_MAX_MTU,
    KOSM_NET_MAX_QUEUES, KOSM_NET_MIN_MTU, KOSM_NET_RING_ENTRIES, KOSM_NET_RING_REGION_SIZE,
    KOSM_NET_RINGS_BASE_OFF, KOSM_NET_VERSION, net_arena_size_for_queues, net_rx_queue, net_rx_ring_offset,
    net_tx_queue, net_tx_ring_offset,
};
use smoltcp::wire::EthernetAddress;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::thread;

enum NetDoorbells {
    Local(Arc<[Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize]>),
    Remote([Option<OwnedFd>; KOSM_NET_MAX_DOORBELL_QUEUES as usize]),
}

impl NetDoorbells {
    #[inline]
    fn write_fd(&self, queue_id: u32) -> Option<RawFd> {
        match self {
            Self::Local(dbs) => dbs.get(queue_id as usize).and_then(|s| s.as_ref()).map(Doorbell::write_fd),
            Self::Remote(dbs) => dbs.get(queue_id as usize).and_then(|s| s.as_ref()).map(AsRawFd::as_raw_fd),
        }
    }

    #[inline]
    fn kick(&self, queue_id: u32) {
        match self {
            Self::Local(dbs) => {
                if let Some(Some(p)) = dbs.get(queue_id as usize) {
                    p.kick();
                }
            }
            Self::Remote(dbs) => {
                if let Some(Some(fd)) = dbs.get(queue_id as usize) {
                    kick_doorbell_fd(fd.as_raw_fd());
                }
            }
        }
    }
}

struct InitializedNetShm {
    shm: Arc<ShmRegion>,
    num_queues: u16,
    mtu: u32,
    mac: [u8; 6],
    arena_size: u32,
}

fn init_net_shm(run_dir: &Path, cfg: &NetConfig) -> io::Result<InitializedNetShm> {
    let num_queues = if cfg.num_queues == 0 {
        KOSM_NET_DEFAULT_QUEUES as u16
    } else {
        cfg.num_queues.clamp(1, KOSM_NET_MAX_QUEUES as u16)
    };
    let mtu =
        if cfg.mtu == 0 { KOSM_NET_DEFAULT_MTU } else { cfg.mtu.clamp(KOSM_NET_MIN_MTU, KOSM_NET_MAX_MTU) };
    let mac = if cfg.mac == [0; 6] { NetConfig::default().mac } else { cfg.mac };
    let arena_size = net_arena_size_for_queues(num_queues)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid kosm-net queue count"))?;

    let shm =
        Arc::new(ShmRegion::create_anonymous_unlinked(run_dir, "kosm-net", KOSM_BUS_BAR4_NET_SIZE as usize)?);

    // Zero Page 0 header and the 8 x 32 KiB ring control regions (keep 15 MiB data arenas sparse).
    shm.zero_range(
        0,
        (KOSM_BUS_PAGE_SIZE + KOSM_NET_MAX_DOORBELL_QUEUES * KOSM_NET_RING_REGION_SIZE) as usize,
    );

    let mut features = KOSM_NET_F_CSUM | KOSM_NET_F_TSO4 | KOSM_NET_F_TSO6 | KOSM_NET_F_GRO | KOSM_NET_F_MTU;
    if !cfg.host_loopback {
        features |= KOSM_NET_F_HOST_LOOPBACK_OFF;
    }

    let hdr = shm.net_header();
    hdr.version.store(KOSM_NET_VERSION, Ordering::Relaxed);
    hdr.features.store(features, Ordering::Relaxed);
    hdr.link_state.store(KOSM_NET_LINK_UP, Ordering::Relaxed);
    hdr.mtu.store(mtu, Ordering::Relaxed);
    hdr.num_queues.store(num_queues, Ordering::Relaxed);
    hdr.ring_entries.store(KOSM_NET_RING_ENTRIES, Ordering::Relaxed);
    hdr.set_mac(mac);
    hdr.tx_arena_size.store(arena_size, Ordering::Relaxed);
    hdr.rx_arena_size.store(arena_size, Ordering::Relaxed);
    hdr.guest_ipv4.store(KOSM_NET_DEFAULT_GUEST_IPV4, Ordering::Relaxed);
    hdr.gw_ipv4.store(KOSM_NET_DEFAULT_GW_IPV4, Ordering::Relaxed);
    hdr.dns_ipv4.store(KOSM_NET_DEFAULT_DNS_IPV4, Ordering::Relaxed);
    hdr.mask_ipv4.store(KOSM_NET_DEFAULT_MASK_IPV4, Ordering::Relaxed);

    for q in 0..u32::from(num_queues) {
        let tx_ring = net_tx_ring_offset(q).unwrap_or(KOSM_NET_RINGS_BASE_OFF);
        let rx_ring = net_rx_ring_offset(q).unwrap_or(KOSM_NET_RINGS_BASE_OFF);
        let tx_arena = KOSM_NET_ARENAS_BASE_OFF + q * arena_size;
        let rx_arena = KOSM_NET_ARENAS_BASE_OFF + (u32::from(num_queues) + q) * arena_size;

        hdr.tx_ring_off[q as usize].store(tx_ring, Ordering::Relaxed);
        hdr.rx_ring_off[q as usize].store(rx_ring, Ordering::Relaxed);
        hdr.tx_arena_off[q as usize].store(tx_arena, Ordering::Relaxed);
        hdr.rx_arena_off[q as usize].store(rx_arena, Ordering::Relaxed);

        let tx_q = net_tx_queue(q).expect("valid tx queue");
        let rx_q = net_rx_queue(q).expect("valid rx queue");

        init_net_ring(&shm, tx_ring, tx_q, (u32::from(KOSM_BUS_MSIX_NET_TX_BASE) + q) as u16, true);
        init_net_ring(&shm, rx_ring, rx_q, (u32::from(KOSM_BUS_MSIX_NET_RX_BASE) + q) as u16, false);
    }

    hdr.magic.store(KOSM_NET_MAGIC, Ordering::Release);

    Ok(InitializedNetShm { shm, num_queues, mtu, mac, arena_size })
}

pub struct NetService {
    worker: ServiceWorker,
    shm: Arc<ShmRegion>,
    doorbells: NetDoorbells,
    reset_flag: Arc<AtomicBool>,
    helper_client: Option<Mutex<NetHelperClient>>,
    #[cfg_attr(not(test), allow(dead_code))]
    stats: Arc<NetStats>,
    #[cfg_attr(not(test), allow(dead_code))]
    bound_hostfwd_ports: Vec<(u16, bool)>,
    _mac: [u8; 6],
    _callbacks: Arc<HostCallbacks>,
}

impl NetService {
    pub fn start(run_dir: &Path, cfg: &NetConfig, callbacks: Arc<HostCallbacks>) -> io::Result<Self> {
        let service = Self::prepare(run_dir, cfg, None, callbacks)?;
        service.start_workers()?;
        Ok(service)
    }

    /// Starts Kosm-Net backed by an out-of-process [`helper::NetHelperServer`] listening on
    /// `helper_socket`. Performs zero `smoltcp` initialization, zero host TCP/UDP sockets,
    /// and zero `/etc/resolv.conf` reads inside the caller process.
    pub fn start_with_helper(
        run_dir: &Path,
        cfg: &NetConfig,
        helper_socket: &Path,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        let service = Self::prepare(run_dir, cfg, Some(helper_socket), callbacks)?;
        service.start_workers()?;
        Ok(service)
    }

    pub(crate) fn prepare(
        run_dir: &Path,
        cfg: &NetConfig,
        helper_socket: Option<&Path>,
        callbacks: Arc<HostCallbacks>,
    ) -> io::Result<Self> {
        let Some(helper_socket) = helper_socket else {
            return Self::prepare_local(run_dir, cfg, callbacks, |_| {});
        };
        let init = init_net_shm(run_dir, cfg)?;
        let nq = u32::from(init.num_queues);

        let (irq_rd, irq_wr) = PipePair::new()?.into_fds();
        let mut db_wr: [Option<OwnedFd>; KOSM_NET_MAX_DOORBELL_QUEUES as usize] =
            [const { None }; KOSM_NET_MAX_DOORBELL_QUEUES as usize];
        let mut tx_rds = Vec::with_capacity(nq as usize);
        let mut rx_rds = Vec::with_capacity(nq as usize);

        for q in 0..nq {
            let tx_q = net_tx_queue(q).expect("valid tx queue");
            let rx_q = net_rx_queue(q).expect("valid rx queue");
            let (tx_rd, tx_wr) = crate::shm::doorbell_fds()?;
            let (rx_rd, rx_wr) = crate::shm::doorbell_fds()?;
            db_wr[tx_q as usize] = Some(tx_wr);
            db_wr[rx_q as usize] = Some(rx_wr);
            tx_rds.push(tx_rd);
            rx_rds.push(rx_rd);
        }

        let mut hello_fds = Vec::with_capacity(2 + 2 * (nq as usize));
        hello_fds.push(init.shm.as_raw_fd());
        hello_fds.push(irq_wr.as_raw_fd());
        for fd in &tx_rds {
            hello_fds.push(fd.as_raw_fd());
        }
        for fd in &rx_rds {
            hello_fds.push(fd.as_raw_fd());
        }

        let client = NetHelperClient::connect_and_hello(
            helper_socket,
            init.num_queues,
            init.mtu,
            init.mac,
            cfg.host_loopback,
            &hello_fds,
        )?;

        // Drop VMM copies of helper-owned pipe ends immediately so EOF propagates cleanly.
        drop(irq_wr);
        drop(tx_rds);
        drop(rx_rds);

        let stop_pipe = Arc::new(PipePair::new()?);
        let run = prepare_irq_loop(irq_rd, Arc::clone(&stop_pipe), init.num_queues, Arc::clone(&callbacks))?;
        let worker = ServiceWorker::new("kosm-net-irq", stop_pipe, run);

        Ok(Self {
            shm: init.shm,
            doorbells: NetDoorbells::Remote(db_wr),
            reset_flag: Arc::new(AtomicBool::new(false)),
            helper_client: Some(Mutex::new(client)),
            stats: Arc::new(NetStats::default()),
            bound_hostfwd_ports: Vec::new(),
            worker,
            _mac: init.mac,
            _callbacks: callbacks,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_with_test_overrides(
        run_dir: &Path,
        cfg: &NetConfig,
        callbacks: Arc<HostCallbacks>,
        extra_host_ips: Vec<std::net::IpAddr>,
        upstream_dns_override: Option<Vec<std::net::SocketAddr>>,
    ) -> io::Result<Self> {
        let service = Self::prepare_local(run_dir, cfg, callbacks, move |engine| {
            engine.apply_test_overrides(extra_host_ips, upstream_dns_override);
        })?;
        service.start_workers()?;
        Ok(service)
    }

    fn prepare_local<F>(
        run_dir: &Path,
        cfg: &NetConfig,
        callbacks: Arc<HostCallbacks>,
        configure_engine: F,
    ) -> io::Result<Self>
    where
        F: FnOnce(&mut NetEngine),
    {
        let init = init_net_shm(run_dir, cfg)?;
        let mut db_arr: [Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize] =
            [const { None }; KOSM_NET_MAX_DOORBELL_QUEUES as usize];

        for q in 0..u32::from(init.num_queues) {
            let tx_q = net_tx_queue(q).expect("valid tx queue");
            let rx_q = net_rx_queue(q).expect("valid rx queue");
            db_arr[tx_q as usize] = Some(Doorbell::new()?);
            db_arr[rx_q as usize] = Some(Doorbell::new()?);
        }

        let doorbells = Arc::new(db_arr);
        let stop_pipe = Arc::new(PipePair::new()?);
        let reset_flag = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(NetStats::default());

        let rings =
            NetRingSet::new(Arc::clone(&init.shm), Arc::clone(&callbacks), init.num_queues, init.arena_size);

        let mut prepared = NetEngine::prepare(
            cfg,
            init.mtu,
            EthernetAddress(init.mac),
            rings,
            Arc::clone(&doorbells),
            Arc::clone(&stop_pipe),
            Arc::clone(&reset_flag),
            Arc::clone(&stats),
        )?;
        configure_engine(&mut prepared.engine);
        let bound_hostfwd_ports = prepared.bound_hostfwd_ports;
        let engine = prepared.engine;

        let worker = ServiceWorker::new("kosm-net-io", stop_pipe, move || {
            let _ = engine.run();
        });

        Ok(Self {
            shm: init.shm,
            doorbells: NetDoorbells::Local(doorbells),
            reset_flag,
            helper_client: None,
            stats,
            bound_hostfwd_ports,
            worker,
            _mac: init.mac,
            _callbacks: callbacks,
        })
    }

    pub(crate) fn start_workers(&self) -> io::Result<()> {
        self.worker.start()
    }

    #[inline]
    pub fn shm_fd(&self) -> RawFd {
        self.shm.as_raw_fd()
    }

    #[inline]
    pub fn doorbell_write_fd(&self, queue_id: u32) -> Option<RawFd> {
        self.doorbells.write_fd(queue_id)
    }

    #[inline]
    pub fn kick_doorbell(&self, queue_id: u32) {
        self.doorbells.kick(queue_id);
    }

    pub fn reset(&self) {
        if let Some(ref client) = self.helper_client {
            if let Ok(mut guard) = client.lock() {
                let _ = guard.send_reset();
            }
            return;
        }
        self.reset_flag.store(true, Ordering::Release);
        self.kick_doorbell(0);
    }

    /// Sends a synchronous `PING` health check to the out-of-process `NetHelperServer`.
    pub fn ping_helper(&self) -> io::Result<()> {
        let Some(ref client) = self.helper_client else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "NetService is running in-process without a helper",
            ));
        };
        let mut guard = client.lock().map_err(|_| io::Error::other("net helper client mutex poisoned"))?;
        guard.ping()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_dhcp_roundtrip(&self, rx_irqs: &std::sync::atomic::AtomicU64) {
        let mut shm = helper_test_support::GuestShm::map(self.shm_fd());
        helper_test_support::run_dhcpv4_roundtrip(self, &mut shm, 0, EthernetAddress(self._mac), rx_irqs);
    }

    #[cfg(test)]
    pub(crate) fn bound_hostfwd_ports(&self) -> &[(u16, bool)] {
        &self.bound_hostfwd_ports
    }

    #[cfg(test)]
    pub(crate) fn blocked_loopback_count(&self) -> u64 {
        self.stats.blocked_loopback.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn gso_drop_count(&self) -> u64 {
        self.stats.gso_drops.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn dns_invalid_drop_count(&self) -> u64 {
        self.stats.dns_invalid_dropped.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn udp_spoof_drop_count(&self) -> u64 {
        self.stats.udp_spoof_dropped.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn tcp_pump_count(&self) -> u64 {
        self.stats.tcp_pumps.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn smol_poll_count(&self) -> u64 {
        self.stats.smol_polls.load(Ordering::Acquire)
    }
}

impl Drop for NetService {
    fn drop(&mut self) {
        self.shm.net_header().magic.store(0, Ordering::Release);
        self.helper_client.take();
    }
}
