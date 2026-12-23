// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `smoltcp 0.14` device adapter backed by BAR 4 SHM rings and interface/socket builders.

use crate::net::dhcp_dns::{ETH_HLEN, GW_IPV4, GW_IPV6_LL, GW_IPV6_ULA, GW_MAC};
use crate::net::ring::NetRxRings;
use smoltcp::iface::{Config as IfaceConfig, Interface};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::VecDeque;
use std::net::IpAddr;

/// Maximum pooled reusable ingress buffers (matches `MAX_BATCH_SEGMENTS` for zero allocs).
pub(super) const BUF_POOL_CAP: usize = 256;

/// Maximum deferred egress frames when guest RX ring is temporarily full.
const DEFERRED_EGRESS_CAP: usize = 64;

// ---------------------------------------------------------------------------
// smoltcp Device Adapter Backed by BAR 4 SHM Rings
// ---------------------------------------------------------------------------

pub(super) struct EgressSink {
    pub(super) rings: NetRxRings,
    scratch: Vec<u8>,
    pub(super) deferred: VecDeque<Vec<u8>>,
    deferred_pool: Vec<Vec<u8>>,
}

impl EgressSink {
    fn new(rings: NetRxRings) -> Self {
        Self {
            rings,
            scratch: vec![0u8; 65_568],
            deferred: VecDeque::with_capacity(DEFERRED_EGRESS_CAP),
            deferred_pool: Vec::with_capacity(DEFERRED_EGRESS_CAP),
        }
    }

    fn push_deferred(&mut self, frame: &[u8]) {
        if self.deferred.len() >= DEFERRED_EGRESS_CAP {
            return;
        }
        let mut buf = self.deferred_pool.pop().unwrap_or_else(|| Vec::with_capacity(frame.len()));
        buf.clear();
        buf.extend_from_slice(frame);
        self.deferred.push_back(buf);
    }

    pub(super) fn clear_deferred(&mut self) {
        while let Some(buf) = self.deferred.pop_front() {
            if self.deferred_pool.len() < DEFERRED_EGRESS_CAP {
                self.deferred_pool.push(buf);
            }
        }
    }

    pub(super) fn drain_deferred(&mut self) {
        while let Some(front) = self.deferred.front() {
            let q = self.rings.select_rx_queue(front);
            if self.rings.push_rx(q, front).is_ok() {
                if let Some(buf) = self.deferred.pop_front()
                    && self.deferred_pool.len() < DEFERRED_EGRESS_CAP
                {
                    self.deferred_pool.push(buf);
                }
            } else {
                break;
            }
        }
    }

    pub(super) fn has_space_for(&self, frame_len: usize) -> bool {
        if !self.deferred.is_empty() {
            return false;
        }
        for q in 0..self.rings.num_queues() {
            if self.rings.can_push_rx(q, frame_len) {
                return true;
            }
        }
        false
    }

    pub(super) fn send_frame(&mut self, frame: &[u8]) {
        if !self.deferred.is_empty() {
            self.drain_deferred();
        }
        if self.deferred.is_empty() {
            let q = self.rings.select_rx_queue(frame);
            if self.rings.push_rx(q, frame).is_ok() {
                return;
            }
        }
        self.push_deferred(frame);
    }
}

pub(super) struct SmolShmDevice {
    mtu: usize,
    tcp_tx_csum: bool,
    current_rx: Vec<u8>,
    pub(super) ingress: VecDeque<Vec<u8>>,
    pub(super) buf_pool: Vec<Vec<u8>>,
    pub(super) tx_sink: EgressSink,
}

impl SmolShmDevice {
    pub(super) fn new(mtu: usize, rx_rings: NetRxRings, tcp_tx_csum: bool) -> Self {
        Self {
            mtu,
            tcp_tx_csum,
            current_rx: Vec::new(),
            ingress: VecDeque::with_capacity(BUF_POOL_CAP),
            buf_pool: Vec::with_capacity(BUF_POOL_CAP),
            tx_sink: EgressSink::new(rx_rings),
        }
    }

    pub(super) fn push_ingress(&mut self, frame: &[u8]) {
        let mut buf = self.buf_pool.pop().unwrap_or_else(|| Vec::with_capacity(frame.len()));
        buf.clear();
        buf.extend_from_slice(frame);
        self.ingress.push_back(buf);
    }

    pub(super) fn clear_ingress(&mut self) {
        while let Some(buf) = self.ingress.pop_front() {
            if self.buf_pool.len() < BUF_POOL_CAP {
                self.buf_pool.push(buf);
            }
        }
    }
}

pub(super) struct SmolRxToken<'a> {
    buf: &'a [u8],
}

impl RxToken for SmolRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.buf)
    }
}

pub(super) struct SmolTxToken<'a> {
    sink: &'a mut EgressSink,
}

impl TxToken for SmolTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        if self.sink.scratch.len() < len {
            self.sink.scratch.resize(len, 0);
        }
        let res = f(&mut self.sink.scratch[..len]);
        let q = self.sink.rings.select_rx_queue(&self.sink.scratch[..len]);
        if !self.sink.deferred.is_empty() {
            self.sink.drain_deferred();
        }
        let need_defer = if self.sink.deferred.is_empty() {
            self.sink.rings.push_rx(q, &self.sink.scratch[..len]).is_err()
        } else {
            true
        };
        if need_defer && self.sink.deferred.len() < DEFERRED_EGRESS_CAP {
            let mut buf = self.sink.deferred_pool.pop().unwrap_or_else(|| Vec::with_capacity(len));
            buf.clear();
            buf.extend_from_slice(&self.sink.scratch[..len]);
            self.sink.deferred.push_back(buf);
        }
        res
    }
}

impl Device for SmolShmDevice {
    type RxToken<'a>
        = SmolRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = SmolTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.ingress.pop_front()?;
        let old = std::mem::replace(&mut self.current_rx, pkt);
        if self.buf_pool.len() < BUF_POOL_CAP && old.capacity() > 0 {
            self.buf_pool.push(old);
        }
        Some((SmolRxToken { buf: &self.current_rx }, SmolTxToken { sink: &mut self.tx_sink }))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        if !self.tx_sink.has_space_for(self.mtu + ETH_HLEN) {
            return None;
        }
        Some(SmolTxToken { sink: &mut self.tx_sink })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu + ETH_HLEN;
        caps.max_burst_size = None;
        let mut csum = ChecksumCapabilities::default();
        // Always compute the 20 B IPv4 header checksum (required by Linux ip_rcv_core).
        // Skip software TCP TX checksums for native Kosm-Net (which sets KOSM_NET_DESC_F_DATA_VALID
        // -> CHECKSUM_UNNECESSARY), but compute valid TCP TX checksums for frame bridges such as
        // `virtio-net-pci` that do not negotiate `VIRTIO_NET_F_GUEST_CSUM`.
        csum.ipv4 = Checksum::Tx;
        csum.udp = Checksum::Tx;
        csum.tcp = if self.tcp_tx_csum { Checksum::Tx } else { Checksum::None };
        csum.icmpv4 = Checksum::Tx;
        csum.icmpv6 = Checksum::Tx;
        caps.checksum = csum;
        caps
    }
}

// ---------------------------------------------------------------------------
// smoltcp Interface & Socket Construction Helpers
// ---------------------------------------------------------------------------

/// The gateway's addresses, whose prefixes are also the only ones an answer has a way back to.
const GATEWAY_ADDRESSES: [IpCidr; 3] = [
    IpCidr::new(IpAddress::Ipv4(GW_IPV4), 24),
    IpCidr::new(IpAddress::Ipv6(GW_IPV6_LL), 64),
    IpCidr::new(IpAddress::Ipv6(GW_IPV6_ULA), 64),
];

// smoltcp has room for two unless a feature asks for more. Without the last one a guest's IPv6
// connections open on the host's side and are never answered.
const _: () = assert!(smoltcp::config::IFACE_MAX_ADDR_COUNT >= GATEWAY_ADDRESSES.len());

pub(super) fn build_smoltcp_iface(dev: &mut SmolShmDevice, now: SmolInstant) -> Interface {
    let mut cfg = IfaceConfig::new(HardwareAddress::Ethernet(GW_MAC));
    // CSPRNG seed per boot for unpredictable TCP ISNs.
    cfg.random_seed = crate::net::egress::random_u64();

    let mut iface = Interface::new(cfg, dev, now);
    iface.set_any_ip(true);
    iface.update_ip_addrs(|addrs| {
        addrs.extend(GATEWAY_ADDRESSES);
    });
    iface
}

pub(super) fn new_smoltcp_tcp_socket(buf_size: usize) -> tcp::Socket<'static> {
    let rx = tcp::SocketBuffer::new(vec![0u8; buf_size]);
    let tx = tcp::SocketBuffer::new(vec![0u8; buf_size]);
    let mut sock = tcp::Socket::new(rx, tx);
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
    sock.set_timeout(Some(SmolDuration::from_secs(120)));
    sock.set_keep_alive(Some(SmolDuration::from_secs(120)));
    sock
}

#[inline]
pub(super) fn ip_addr_to_smol(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v4) => IpAddress::Ipv4(v4),
        IpAddr::V6(v6) => IpAddress::Ipv6(v6),
    }
}
