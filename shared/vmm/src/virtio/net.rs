// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Modern VirtIO 1.0 Network device (`virtio-net-pci`, `1af4:1041`) powered by
//! `smoltcp 0.14` (IPv4 + IPv6) and a quiescent `kqueue`-dispatched BSD socket proxy
//! (0 idle wakeups/s).
//!
//! Virtual IPv4 subnet (`10.0.2.0/24`) & IPv6 subnet (`fd00:10:0:2::/64` + `fe80::/64`):
//! - Guest IPv4: `10.0.2.15` (assigned via built-in DHCPv4 server)
//! - Gateway IPv4: `10.0.2.2` (ARP, DHCPv4, ICMPv4 Echo, TCP/UDP `hostfwd` peer)
//! - DNS IPv4: `10.0.2.3` (wire-validated UDP DNS proxy forwarding to host `/etc/resolv.conf`)
//! - Gateway IPv6: `fe80::2` / `fd00:10:0:2::2` (SLAAC RA `fd00:10:0:2::/64`, NDP, ICMPv6)
//! - DNS IPv6: `fd00:10:0:2::3` (RDNSS + wire-validated UDP DNS proxy)
//! - `guestfwd` TCP -> host Unix domain socket (verified via `getpeereid()`, bounded under `NatBudget`)
//! - Shared `kosm_bus_host::net::egress::EgressPolicy` blocks loopback, unspecified,
//!   link-local, multicast/broadcast, IPv6 transition prefixes, and host interface IPs
//!   when `host_loopback = false`.
//!
//! A Linux host has none of this in its VMM: its card is [`HelperNetCard`], whose network is the net
//! helper's.

#[cfg(target_os = "linux")]
mod helper_card;
#[cfg(target_os = "macos")]
mod ipv6;
#[cfg(target_os = "macos")]
mod proxy;
#[cfg(target_os = "macos")]
mod stack;
#[cfg(target_os = "macos")]
mod sys;

#[cfg(target_os = "linux")]
pub use helper_card::HelperNetCard;
#[cfg(target_os = "macos")]
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[cfg(target_os = "macos")]
use kosm_bus_host::net::{NetHelperFrameBridge, egress};
#[cfg(target_os = "macos")]
pub use kosm_bus_host::{NetGuestFwd, NetHostFwd};
#[cfg(target_os = "macos")]
use smoltcp::wire::{EthernetAddress, Ipv4Address, Ipv6Address};
#[cfg(target_os = "macos")]
pub use stack::NetStack;
#[cfg(target_os = "macos")]
use sys::{KqueueFd, TAG_WAKE, WakePipe, make_tag};

#[cfg(target_os = "macos")]
use crate::virtio::{
    VIRTIO_COMMON_FEATURES,
    pci::{VirtioActivateContext, VirtioDevice, VirtioInterrupt},
    queue::Virtqueue,
};
use crate::{mem::GuestMemory, virtio::queue::Descriptor};

const VIRTIO_ID_NET: u16 = 1;
const PCI_CLASS_NET_ETHERNET: u32 = 0x02_00_00;

// VirtIO-Net feature bits (VirtIO 1.0 spec 5.1.3).
const VIRTIO_NET_F_MTU: u64 = 1 << 3;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

const VIRTIO_NET_S_LINK_UP: u16 = 1;
/// Modern VirtIO 1.0 `struct virtio_net_hdr_v1` is always 12 bytes.
pub const VIRTIO_NET_HDR_LEN: usize = 12;
/// Hard upper bound on a single guest TX descriptor chain (64 KiB + virtio-net header).
pub const MAX_FRAME_LEN: usize = 65_536 + VIRTIO_NET_HDR_LEN;
#[cfg(target_os = "macos")]
const NET_QUEUE_SIZE: u16 = 256;
#[cfg(target_os = "macos")]
const TX_BATCH_LIMIT: usize = 64;
#[cfg(target_os = "macos")]
const RX_BATCH_LIMIT: usize = 64;

/// Default virtual IPv4 LAN addresses matching QEMU user-mode networking.
#[cfg(target_os = "macos")]
pub const GUEST_IP: Ipv4Address = Ipv4Address::new(10, 0, 2, 15);
#[cfg(target_os = "macos")]
pub const GATEWAY_IP: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);
#[cfg(target_os = "macos")]
pub const DNS_IP: Ipv4Address = Ipv4Address::new(10, 0, 2, 3);
#[cfg(target_os = "macos")]
pub const SUBNET_MASK: Ipv4Address = Ipv4Address::new(255, 255, 255, 0);
#[cfg(target_os = "macos")]
pub const GATEWAY_MAC: EthernetAddress = EthernetAddress([0x52, 0x55, 0x0a, 0x00, 0x02, 0x02]);
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// Virtual IPv6 link-local & SLAAC ULA subnet (`fd00:10:0:2::/64`), unified with Kosm-Net.
#[cfg(target_os = "macos")]
pub const GATEWAY_IPV6_LL: Ipv6Address = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
#[cfg(target_os = "macos")]
pub const GUEST_IPV6_PREFIX: Ipv6Address = egress::GUEST_IPV6_ULA_PREFIX;
#[cfg(target_os = "macos")]
pub const GATEWAY_IPV6: Ipv6Address = egress::GUEST_GW_IPV6_ULA;
#[cfg(target_os = "macos")]
pub const DNS_IPV6: Ipv6Address = egress::GUEST_DNS_IPV6_ULA;

/// Inbound port forward rule (`127.0.0.1:<host_port> -> 10.0.2.15:<guest_port>`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct HostFwd {
    pub host_port: u16,
    pub guest_port: u16,
}

impl HostFwd {
    /// Parse `--hostfwd tcp:<host_port>:<guest_port>`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let parts: Vec<&str> = spec.split(':').collect();
        match parts.as_slice() {
            ["tcp", host_s, guest_s] => {
                let host_port =
                    host_s.parse::<u16>().map_err(|_| format!("invalid hostfwd host port '{host_s}'"))?;
                let guest_port =
                    guest_s.parse::<u16>().map_err(|_| format!("invalid hostfwd guest port '{guest_s}'"))?;
                Ok(Self { host_port, guest_port })
            }
            _ => Err(format!("invalid --hostfwd '{spec}' (expected tcp:<host_port>:<guest_port>)")),
        }
    }
}

/// Core configuration for [`VirtioNetDevice`] and [`NetStack`].
///
/// Use [`Self::with_guest_fwds`], [`Self::with_udp_hostfwds`], or [`Self::with_net_hostfwds`]
/// to attach Unix `guestfwd` rules and UDP `hostfwd` rules while preserving struct-literal
/// compatibility for existing callers.
#[derive(Clone, Debug)]
#[cfg(target_os = "macos")]
pub struct VirtioNetConfig {
    pub mac: [u8; 6],
    pub mtu: u16,
    pub host_loopback: bool,
    pub hostfwds: Vec<HostFwd>,
}

#[cfg(target_os = "macos")]
impl Default for VirtioNetConfig {
    fn default() -> Self {
        Self { mac: DEFAULT_GUEST_MAC, mtu: 1500, host_loopback: false, hostfwds: Vec::new() }
    }
}

#[cfg(target_os = "macos")]
impl VirtioNetConfig {
    /// Attach TCP -> host Unix domain socket `guestfwd` rules (e.g. `10.0.2.4:80 -> share.sock`).
    pub fn with_guest_fwds(self, guest_fwds: Vec<NetGuestFwd>) -> VirtioNetSpec {
        VirtioNetSpec::from(self).with_guest_fwds(guest_fwds)
    }

    /// Attach inbound UDP `hostfwd` rules (`127.0.0.1:<host_port> -> 10.0.2.15:<guest_port>`).
    pub fn with_udp_hostfwds(self, udp_hostfwds: Vec<HostFwd>) -> VirtioNetSpec {
        VirtioNetSpec::from(self).with_udp_hostfwds(udp_hostfwds)
    }

    /// Append mixed TCP/UDP `NetHostFwd` rules from CLI / `MachineConfig`.
    pub fn with_net_hostfwds(self, fwds: &[NetHostFwd]) -> VirtioNetSpec {
        VirtioNetSpec::from(self).with_net_hostfwds(fwds)
    }

    /// Connect `virtio-net-pci` to an out-of-process `net-helper` control socket so
    /// `guesthouse-vmm` runs without host sockets or `smoltcp` inside strict Seatbelt.
    pub fn with_net_helper_socket(self, socket: PathBuf) -> VirtioNetSpec {
        VirtioNetSpec::from(self).with_net_helper_socket(socket)
    }

    /// Set the runtime directory used for SHM fallback when talking to `net-helper`.
    pub fn with_run_dir(self, run_dir: PathBuf) -> VirtioNetSpec {
        VirtioNetSpec::from(self).with_run_dir(run_dir)
    }
}

/// Full configuration for [`VirtioNetDevice`] and [`NetStack`], including UDP `hostfwd`,
/// TCP -> Unix `guestfwd` rules, and optional out-of-process `net-helper` remote bridge mode.
#[derive(Clone, Debug)]
#[cfg(target_os = "macos")]
pub struct VirtioNetSpec {
    pub mac: [u8; 6],
    pub mtu: u16,
    pub host_loopback: bool,
    pub hostfwds: Vec<HostFwd>,
    pub udp_hostfwds: Vec<HostFwd>,
    pub guest_fwds: Vec<NetGuestFwd>,
    pub net_helper_socket: Option<PathBuf>,
    pub run_dir: PathBuf,
}

#[cfg(target_os = "macos")]
impl Default for VirtioNetSpec {
    fn default() -> Self {
        Self::from(VirtioNetConfig::default())
    }
}

#[cfg(target_os = "macos")]
impl From<VirtioNetConfig> for VirtioNetSpec {
    fn from(cfg: VirtioNetConfig) -> Self {
        Self {
            mac: cfg.mac,
            mtu: cfg.mtu,
            host_loopback: cfg.host_loopback,
            hostfwds: cfg.hostfwds,
            udp_hostfwds: Vec::new(),
            guest_fwds: Vec::new(),
            net_helper_socket: None,
            run_dir: std::env::temp_dir(),
        }
    }
}

#[cfg(target_os = "macos")]
impl VirtioNetSpec {
    /// Replace TCP -> Unix domain socket `guestfwd` rules.
    pub fn with_guest_fwds(mut self, guest_fwds: Vec<NetGuestFwd>) -> Self {
        self.guest_fwds = guest_fwds;
        self
    }

    /// Replace inbound UDP `hostfwd` rules.
    pub fn with_udp_hostfwds(mut self, udp_hostfwds: Vec<HostFwd>) -> Self {
        self.udp_hostfwds = udp_hostfwds;
        self
    }

    /// Append mixed TCP and UDP `NetHostFwd` rules.
    pub fn with_net_hostfwds(mut self, fwds: &[NetHostFwd]) -> Self {
        for f in fwds {
            let entry = HostFwd { host_port: f.host_port, guest_port: f.guest_port };
            if f.udp {
                self.udp_hostfwds.push(entry);
            } else {
                self.hostfwds.push(entry);
            }
        }
        self
    }

    /// Set the out-of-process `net-helper` control socket path (enables remote helper mode).
    pub fn with_net_helper_socket(mut self, socket: PathBuf) -> Self {
        self.net_helper_socket = Some(socket);
        self
    }

    /// Set the runtime directory used for SHM allocation in remote helper mode.
    pub fn with_run_dir(mut self, run_dir: PathBuf) -> Self {
        self.run_dir = run_dir;
        self
    }
}

/// Parse a `xx:xx:xx:xx:xx:xx` MAC address string.
pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC address '{s}' (expected xx:xx:xx:xx:xx:xx)"));
    }
    let mut mac = [0u8; 6];
    for (dst, part) in mac.iter_mut().zip(parts) {
        *dst = u8::from_str_radix(part, 16)
            .map_err(|_| format!("invalid hex octet '{part}' in MAC address '{s}'"))?;
    }
    // Reject multicast / all-zero MACs.
    if (mac[0] & 1) != 0 || mac == [0; 6] {
        return Err(format!("MAC address '{s}' must be unicast and non-zero"));
    }
    Ok(mac)
}

/// Returns `true` if `frame` targets a host loopback or unspecified address
/// (`127.0.0.0/8`, `0.0.0.0/8`, `::`, `::1`, IPv4-mapped loopback, or IPv4-compatible
/// loopback), delegating to the shared `egress` policy module.
#[cfg(target_os = "macos")]
pub fn frame_targets_host_loopback(frame: &[u8]) -> bool {
    egress::is_frame_to_host_loopback(frame)
}

/// Reads a guest TX descriptor chain into `buf`, enforcing `total_len <= MAX_FRAME_LEN`
/// strictly BEFORE resizing `buf` so oversized or overflowing chains perform zero allocation.
pub(crate) fn read_tx_chain(mem: &GuestMemory, descs: &[Descriptor], buf: &mut Vec<u8>) -> Option<usize> {
    let mut total_len = 0usize;
    for d in descs {
        if d.write || d.len == 0 {
            continue;
        }
        total_len = total_len.checked_add(d.len as usize)?;
        if total_len > MAX_FRAME_LEN {
            return None;
        }
    }
    if total_len == 0 {
        buf.clear();
        return Some(0);
    }

    buf.clear();
    buf.resize(total_len, 0);
    let mut offset = 0usize;
    for d in descs {
        if d.write || d.len == 0 {
            continue;
        }
        let len = d.len as usize;
        if mem.read_bytes(d.addr, &mut buf[offset..offset + len]).is_none() {
            buf.clear();
            return None;
        }
        offset += len;
    }
    Some(total_len)
}

// ---------------------------------------------------------------------------
// Modern VirtIO 1.0 Network Device
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
struct NetWorker {
    wake: Arc<WakePipe>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Modern VirtIO 1.0 Network device (`1af4:1041`) supporting either an in-process
/// `kqueue` + `smoltcp` NAT thread or zero-socket out-of-process `NetHelperFrameBridge` mode.
#[cfg(target_os = "macos")]
pub struct VirtioNetDevice {
    cfg: VirtioNetSpec,
    wake: Arc<Mutex<Option<Arc<WakePipe>>>>,
    worker: Mutex<Option<NetWorker>>,
    bridge: Mutex<Option<Arc<NetHelperFrameBridge>>>,
    needs_reset: AtomicBool,
}

#[cfg(target_os = "macos")]
impl VirtioNetDevice {
    pub fn new(cfg: impl Into<VirtioNetSpec>) -> Self {
        let dev = Self {
            cfg: cfg.into(),
            wake: Arc::new(Mutex::new(None)),
            worker: Mutex::new(None),
            bridge: Mutex::new(None),
            needs_reset: AtomicBool::new(false),
        };
        if dev.cfg.net_helper_socket.is_some() {
            // Pre-connect before strict VMM Seatbelt entry when the helper is already listening.
            let _ = dev.connect_helper();
        }
        dev
    }

    /// Connects the out-of-process [`NetHelperFrameBridge`] if `net_helper_socket` is
    /// configured and not yet connected (idempotent). Call before entering strict VMM Seatbelt
    /// if the caller needs to surface connection errors immediately.
    pub fn connect_helper(&self) -> io::Result<()> {
        let Some(ref sock) = self.cfg.net_helper_socket else {
            return Ok(());
        };
        let mut guard = self.bridge.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        let wake_slot = Arc::clone(&self.wake);
        let on_rx_ready: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(w) = wake_slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                w.wake();
            }
        });
        let bridge = NetHelperFrameBridge::connect(
            &self.cfg.run_dir,
            sock,
            self.cfg.mac,
            u32::from(self.cfg.mtu),
            self.cfg.host_loopback,
            on_rx_ready,
        )?;
        *guard = Some(Arc::new(bridge));
        self.needs_reset.store(false, Ordering::Release);
        Ok(())
    }

    /// Attach TCP -> Unix `guestfwd` rules before device activation.
    pub fn with_guest_fwds(mut self, guest_fwds: Vec<NetGuestFwd>) -> Self {
        self.cfg.guest_fwds = guest_fwds;
        self
    }

    /// Attach inbound UDP `hostfwd` rules before device activation.
    pub fn with_udp_hostfwds(mut self, udp_hostfwds: Vec<HostFwd>) -> Self {
        self.cfg.udp_hostfwds = udp_hostfwds;
        self
    }

    /// Append mixed TCP/UDP `NetHostFwd` rules before device activation.
    pub fn with_net_hostfwds(mut self, fwds: &[NetHostFwd]) -> Self {
        for f in fwds {
            let entry = HostFwd { host_port: f.host_port, guest_port: f.guest_port };
            if f.udp {
                self.cfg.udp_hostfwds.push(entry);
            } else {
                self.cfg.hostfwds.push(entry);
            }
        }
        self
    }

    fn stop_worker(&self) {
        self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            w.stop.store(true, Ordering::Release);
            w.wake.wake();
            let _ = w.thread.join();
        }
    }

    fn build_config_bytes(&self) -> [u8; 12] {
        let mut buf = [0u8; 12];
        buf[0..6].copy_from_slice(&self.cfg.mac);
        buf[6..8].copy_from_slice(&VIRTIO_NET_S_LINK_UP.to_le_bytes());
        buf[8..10].copy_from_slice(&1u16.to_le_bytes()); // max_virtqueue_pairs = 1
        buf[10..12].copy_from_slice(&self.cfg.mtu.to_le_bytes());
        buf
    }
}

#[cfg(target_os = "macos")]
impl Drop for VirtioNetDevice {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

#[cfg(target_os = "macos")]
impl VirtioDevice for VirtioNetDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_NET
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_NET_ETHERNET
    }

    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS | VIRTIO_NET_F_MTU
    }

    fn num_queues(&self) -> u16 {
        2 // 0 = RX, 1 = TX
    }

    fn queue_max_size(&self, _q: u16) -> u16 {
        NET_QUEUE_SIZE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let cfg = self.build_config_bytes();
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = (offset as usize).saturating_add(i);
            *dst = cfg.get(pos).copied().unwrap_or(0);
        }
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        self.stop_worker();
        let mut it = ctx.queues.into_iter();
        let (Some(rx_q), Some(tx_q)) = (it.next(), it.next()) else {
            return;
        };

        let Ok(wake) = WakePipe::new().map(Arc::new) else {
            eprintln!("guesthouse-vmm: failed to create virtio-net wake pipe");
            self.needs_reset.store(true, Ordering::Release);
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mem = ctx.mem;
        let interrupt = ctx.interrupt;
        let wake_t = Arc::clone(&wake);
        let stop_t = Arc::clone(&stop);

        // Publish `wake` before spawning so `on_rx_ready` callbacks wake the new worker immediately.
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&wake));

        let thread = if self.cfg.net_helper_socket.is_some() {
            if let Err(err) = self.connect_helper() {
                eprintln!("guesthouse-vmm: virtio-net failed to connect net-helper bridge: {err}");
                self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
                self.needs_reset.store(true, Ordering::Release);
                return;
            }
            let Some(bridge) = self.bridge.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
                self.needs_reset.store(true, Ordering::Release);
                return;
            };
            let mtu = self.cfg.mtu;
            thread::Builder::new().name("virtio-net".into()).spawn(move || {
                net_bridge_worker_main(bridge, mtu, rx_q, tx_q, mem, interrupt, wake_t, stop_t);
            })
        } else {
            let cfg = self.cfg.clone();
            thread::Builder::new().name("virtio-net".into()).spawn(move || {
                net_worker_main(cfg, rx_q, tx_q, mem, interrupt, wake_t, stop_t);
            })
        };

        let thread = match thread {
            Ok(t) => t,
            Err(err) => {
                eprintln!("guesthouse-vmm: failed to spawn virtio-net worker thread: {err}");
                self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
                self.needs_reset.store(true, Ordering::Release);
                return;
            }
        };

        self.needs_reset.store(false, Ordering::Release);
        *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(NetWorker { wake, stop, thread });
    }

    fn notify_queue(&self, _queue_idx: u16) {
        if let Some(wake) = self.wake.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            wake.wake();
        }
    }

    fn reset(&self) {
        self.stop_worker();
        if let Some(ref bridge) = *self.bridge.lock().unwrap_or_else(|e| e.into_inner()) {
            bridge.reset();
        }
        self.needs_reset.store(false, Ordering::Release);
    }

    fn needs_reset(&self) -> bool {
        self.needs_reset.load(Ordering::Acquire)
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "macos")]
fn net_bridge_worker_main(
    bridge: Arc<NetHelperFrameBridge>,
    mtu: u16,
    mut rx_q: Virtqueue,
    mut tx_q: Virtqueue,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    wake: Arc<WakePipe>,
    stop: Arc<AtomicBool>,
) {
    let kq = match KqueueFd::new() {
        Ok(kq) => kq,
        Err(err) => {
            eprintln!("guesthouse-vmm: virtio-net remote worker failed to create kqueue: {err}");
            return;
        }
    };
    kq.add_tagged(wake.read_raw(), libc::EVFILT_READ, 0, make_tag(TAG_WAKE, 0));

    let mut events =
        [libc::kevent { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: core::ptr::null_mut() }; 8];
    let buf_cap = (usize::from(mtu) + 64).min(MAX_FRAME_LEN);
    let mut tx_frame = Vec::with_capacity(buf_cap);
    let mut rx_frame = Vec::with_capacity(buf_cap);
    let mut has_pending_rx = false;

    while !stop.load(Ordering::Acquire) {
        wake.drain();

        // 1. Drain guest VirtIO TX chains -> out-of-process net-helper queue 0 TX SHM ring.
        let old_tx_used = tx_q.next_used;
        let mut tx_count = 0usize;
        while tx_count < TX_BATCH_LIMIT && !stop.load(Ordering::Acquire) {
            let Some(chain) = tx_q.pop_avail(&mem) else {
                break;
            };
            if let Some(len) = read_tx_chain(&mem, &chain.descs, &mut tx_frame)
                && len > VIRTIO_NET_HDR_LEN
            {
                let _ = bridge.send_frame(&tx_frame[VIRTIO_NET_HDR_LEN..len]);
            }
            tx_q.push_used_no_notify(&mem, chain.head, 0);
            tx_count += 1;
        }
        if tx_count > 0 && tx_q.should_notify_since(&mem, old_tx_used) {
            interrupt.notify_queue(1);
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        // 2. Drain helper queue 0 RX SHM ring -> guest VirtIO RX chains (+ 12 B virtio_net_hdr_v1).
        let old_rx_used = rx_q.next_used;
        let mut rx_count = 0usize;
        while rx_count < RX_BATCH_LIMIT && !stop.load(Ordering::Acquire) {
            if !rx_q.has_avail(&mem) {
                break;
            }
            if !has_pending_rx && !bridge.recv_frame(&mut rx_frame) {
                break;
            }
            let Some(chain) = rx_q.pop_avail(&mem) else {
                has_pending_rx = true;
                break;
            };
            has_pending_rx = false;
            let written = write_rx_chain(&mem, &chain.descs, &rx_frame);
            rx_q.push_used_no_notify(&mem, chain.head, written);
            rx_count += 1;
        }
        if rx_count > 0 && rx_q.should_notify_since(&mem, old_rx_used) {
            interrupt.notify_queue(0);
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        // 3. Re-arm coalesced helper RX IRQs + VirtIO EVENT_IDX and verify no late TX/RX arrived
        //    before blocking (Dekker protocol: 0 lost wakeups, 0 idle wakeups/s).
        bridge.arm_rx_irq();
        tx_q.arm_notification(&mem);
        rx_q.arm_notification(&mem);
        if tx_count >= TX_BATCH_LIMIT
            || rx_count >= RX_BATCH_LIMIT
            || tx_q.has_avail(&mem)
            || ((has_pending_rx || bridge.has_rx_frames()) && rx_q.has_avail(&mem))
        {
            continue;
        }

        let _ = kq.wait(&mut events, None);
    }
}

#[cfg(target_os = "macos")]
fn net_worker_main(
    cfg: VirtioNetSpec,
    mut rx_q: Virtqueue,
    mut tx_q: Virtqueue,
    mem: Arc<GuestMemory>,
    interrupt: Arc<VirtioInterrupt>,
    wake: Arc<WakePipe>,
    stop: Arc<AtomicBool>,
) {
    let mut stack = match NetStack::new(cfg) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("guesthouse-vmm: virtio-net failed to initialize stack: {err}");
            return;
        }
    };

    // Register wake pipe on NetStack's kqueue so doorbell kicks wake kevent immediately.
    stack.kq.add_tagged(wake.read_raw(), libc::EVFILT_READ, 0, make_tag(TAG_WAKE, 0));

    let mut events =
        [libc::kevent { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: core::ptr::null_mut() };
            64];
    let mut ready_count = 0usize;
    let mut tx_frame = Vec::with_capacity((usize::from(stack.cfg.mtu) + 64).min(MAX_FRAME_LEN));

    while !stop.load(Ordering::Acquire) {
        wake.drain();

        // 1. Dispatch ONLY ready host sockets returned by kevent (O(ready), not O(N)).
        let host_smol_dirty =
            if ready_count > 0 { stack.dispatch_kevents(&events[..ready_count]) } else { false };

        // 2. Drain guest TX virtqueue -> NetStack (bounded batch + stop check each iteration).
        let old_tx_used = tx_q.next_used;
        let mut tx_count = 0usize;
        while tx_count < TX_BATCH_LIMIT && !stop.load(Ordering::Acquire) {
            let Some(chain) = tx_q.pop_avail(&mem) else {
                break;
            };
            match read_tx_chain(&mem, &chain.descs, &mut tx_frame) {
                Some(len) if len > VIRTIO_NET_HDR_LEN => {
                    stack.ingest_guest_frame(&tx_frame[VIRTIO_NET_HDR_LEN..len]);
                }
                Some(_) => {}
                None => {
                    stack.record_tx_oversized_drop();
                }
            }
            tx_q.push_used_no_notify(&mem, chain.head, 0);
            tx_count += 1;
        }
        if tx_count > 0 && tx_q.should_notify_since(&mem, old_tx_used) {
            interrupt.notify_queue(1);
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        // 3. Advance smoltcp and pump only guest-dirty / state-transitioning TCP proxies.
        stack.poll_after_tx(tx_count > 0, host_smol_dirty);

        // 4. Deliver queued host->guest frames into RX virtqueue (with 12-byte virtio_net_hdr_v1).
        let old_rx_used = rx_q.next_used;
        let mut rx_count = 0usize;
        while rx_count < RX_BATCH_LIMIT && !stop.load(Ordering::Acquire) && !stack.tx_to_guest_is_empty() {
            let Some(chain) = rx_q.pop_avail(&mem) else {
                break;
            };
            let Some(frame) = stack.pop_tx_to_guest() else {
                break;
            };
            let written = write_rx_chain(&mem, &chain.descs, &frame);
            stack.recycle_tx_frame(frame);
            rx_q.push_used_no_notify(&mem, chain.head, written);
            rx_count += 1;
        }
        if rx_count > 0 && rx_q.should_notify_since(&mem, old_rx_used) {
            interrupt.notify_queue(0);
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        // Re-arm EVENT_IDX notifications and verify no late TX/RX arrived before sleeping.
        tx_q.arm_notification(&mem);
        rx_q.arm_notification(&mem);
        if tx_count >= TX_BATCH_LIMIT
            || rx_count >= RX_BATCH_LIMIT
            || tx_q.has_avail(&mem)
            || (!stack.tx_to_guest_is_empty() && rx_q.has_avail(&mem))
        {
            ready_count = stack.kq.wait(&mut events, Some(Duration::ZERO));
            continue;
        }

        // Sleep in kqueue with timeout = NULL when idle -> 0 idle wakeups/s!
        let timeout = stack.poll_timeout();
        ready_count = stack.kq.wait(&mut events, timeout);
    }
}

#[cfg(target_os = "macos")]
fn write_rx_chain(mem: &GuestMemory, descs: &[Descriptor], frame: &[u8]) -> u32 {
    let hdr = [0u8; VIRTIO_NET_HDR_LEN];
    let mut hdr_off = 0usize;
    let mut frame_off = 0usize;
    let mut total_written = 0usize;

    for d in descs {
        if !d.write || d.len == 0 {
            continue;
        }
        let mut desc_off = 0usize;
        let cap = d.len as usize;

        if hdr_off < hdr.len() {
            let n = (hdr.len() - hdr_off).min(cap);
            if mem.write_bytes(d.addr, &hdr[hdr_off..hdr_off + n]).is_none() {
                break;
            }
            hdr_off += n;
            desc_off += n;
            total_written += n;
        }

        if desc_off < cap && frame_off < frame.len() {
            let n = (frame.len() - frame_off).min(cap - desc_off);
            let Some(dst_addr) = d.addr.checked_add(desc_off as u64) else {
                break;
            };
            if mem.write_bytes(dst_addr, &frame[frame_off..frame_off + n]).is_none() {
                break;
            }
            frame_off += n;
            total_written += n;
        }

        if frame_off >= frame.len() && hdr_off >= hdr.len() {
            break;
        }
    }
    total_written as u32
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
#[cfg(all(test, target_os = "macos"))]
mod tests_helper;
#[cfg(all(test, target_os = "macos"))]
mod tests_v6;

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn hostfwd_parses_tcp_ports() {
        assert_eq!(HostFwd::parse("tcp:2222:22").unwrap(), HostFwd { host_port: 2222, guest_port: 22 });
        assert!(HostFwd::parse("udp:2222:22").is_err());
        assert!(HostFwd::parse("tcp:65536:22").is_err());
    }

    #[test]
    fn mac_must_be_nonzero_unicast() {
        assert_eq!(parse_mac("52:54:00:12:34:56").unwrap(), DEFAULT_GUEST_MAC);
        assert!(parse_mac("00:00:00:00:00:00").is_err());
        assert!(parse_mac("01:00:00:00:00:01").is_err());
        assert!(parse_mac("52:54:00:12:34").is_err());
    }
}
