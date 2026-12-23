// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared Ethernet bridge for Darwin vmnet and Linux TAP.
//! Bypasses `smoltcp` NAT entirely and relays raw Ethernet frames directly between
//! the BAR 4 SHM packet rings (`NetTxRings` / `NetRxRings`) and the physical LAN
//! interface. GSO/TSO super-frames are segmented in software and L3/L4 checksums
//! are completed for offloaded descriptors before transmission.

use super::dhcp_dns::{
    ETH_HLEN, ETH_P_IP, ETH_P_IPV6, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, checksum_add, checksum_finish,
    internet_checksum, ipv6_pseudo_checksum, udp_v4_checksum,
};
use super::nat::NetStats;
use super::ring::{
    MAX_ACCEPT_FRAME_LEN, MAX_BATCH_SEGMENTS, NetRingSet, NetRxRings, NetTxRings, RX_BATCH_LIMIT,
    TxDrainAction, segment_gso_frame, validate_gso_segment_count,
};
use crate::os_poll::Poller;
use crate::shm::{Doorbell, PipePair};
use guesthouse_kosm_bus_proto::{
    KOSM_NET_DESC_F_GSO_TCPV4, KOSM_NET_DESC_F_GSO_TCPV6, KOSM_NET_DESC_F_NEEDS_CSUM,
    KOSM_NET_MAX_DOORBELL_QUEUES, KOSM_NET_MIN_FRAME_LEN, KOSM_NET_RX_QUEUE_BASE,
};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::RawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const TAG_STOP: usize = 1;
const TAG_BACKEND: usize = 2;
const TAG_DB_BASE: usize = 16; // 16..24 map to queue_id 0..8

const ETH_P_8021Q: u16 = 0x8100;
const ETH_P_8021AD: u16 = 0x88a8;
const IPV6_NEXT_HOP_BY_HOP: u8 = 0;
const IPV6_NEXT_ROUTING: u8 = 43;
const IPV6_NEXT_FRAGMENT: u8 = 44;
const IPV6_NEXT_DEST_OPTS: u8 = 60;

pub(super) const MIN_RX_BUF_LEN: usize = 2048;

/// Nonblocking layer-2 packet source and sink for a bridged network helper.
pub trait BridgedBackend: Send + 'static {
    fn wake_fd(&self) -> RawFd;
    fn drain_wake(&self);
    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;
    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()>;
    fn max_packet_size(&self) -> usize;
    fn mtu(&self) -> u32;
}

/// Computes RFC 1071 TCP checksum over an IPv4 pseudo-header and TCP segment.
#[inline]
fn tcp_v4_checksum(src: Ipv4Addr, dst: Ipv4Addr, tcp_pkt: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum = checksum_add(sum, &src.octets());
    sum = checksum_add(sum, &dst.octets());
    sum = sum.wrapping_add(u32::from(IPPROTO_TCP));
    sum = sum.wrapping_add(tcp_pkt.len() as u32);
    sum = checksum_add(sum, tcp_pkt);
    checksum_finish(sum)
}

/// Complete a Linux CHECKSUM_PARTIAL packet. The checksum field already holds
/// the folded pseudo-header sum, so include it in the checksum of the segment.
#[cfg(target_os = "linux")]
pub(super) fn complete_partial_checksum(frame: &mut [u8], start: u16, offset: u16) -> io::Result<()> {
    let offset = usize::from(offset);
    let Some(segment) = frame.get_mut(usize::from(start)..).filter(|s| offset + 2 <= s.len()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "TAP checksum outside frame"));
    };
    let mut checksum = internet_checksum(segment);
    // UDP's checksum is at byte 6, where zero on the wire means no checksum.
    // Using the transport-relative offset also covers VLAN and IPv6 extension headers.
    if offset == 6 && checksum == 0 {
        checksum = 0xffff;
    }
    segment[offset..offset + 2].copy_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Recomputes IPv4 header checksum and IPv4/IPv6 TCP/UDP/ICMPv6 checksums in place so
/// GSO-segmented or `KOSM_NET_DESC_F_NEEDS_CSUM` frames carry valid L3/L4 checksums
/// before transmission onto a bridged physical interface. Supports up to two
/// 802.1Q/802.1ad VLAN tags and standard IPv6 extension headers.
pub(crate) fn complete_l3_l4_checksums(frame: &mut [u8]) {
    if frame.len() < ETH_HLEN {
        return;
    }
    let mut l3_off = ETH_HLEN;
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    for _ in 0..2 {
        if ethertype != ETH_P_8021Q && ethertype != ETH_P_8021AD {
            break;
        }
        if l3_off + 4 > frame.len() {
            return;
        }
        ethertype = u16::from_be_bytes([frame[l3_off + 2], frame[l3_off + 3]]);
        l3_off += 4;
    }
    match ethertype {
        ETH_P_IP => {
            let ip_off = l3_off;
            if ip_off + 20 > frame.len() || (frame[ip_off] >> 4) != 4 {
                return;
            }
            let ihl = usize::from(frame[ip_off] & 0x0f) * 4;
            let total_len = usize::from(u16::from_be_bytes([frame[ip_off + 2], frame[ip_off + 3]]));
            if ihl < 20 || total_len < ihl || ip_off + total_len > frame.len() {
                return;
            }
            let proto = frame[ip_off + 9];
            let frag_field = u16::from_be_bytes([frame[ip_off + 6], frame[ip_off + 7]]);
            let is_fragment = (frag_field & 0x3fff) != 0;
            let src =
                Ipv4Addr::new(frame[ip_off + 12], frame[ip_off + 13], frame[ip_off + 14], frame[ip_off + 15]);
            let dst =
                Ipv4Addr::new(frame[ip_off + 16], frame[ip_off + 17], frame[ip_off + 18], frame[ip_off + 19]);

            frame[ip_off + 10] = 0;
            frame[ip_off + 11] = 0;
            let hdr_csum = internet_checksum(&frame[ip_off..ip_off + ihl]);
            frame[ip_off + 10..ip_off + 12].copy_from_slice(&hdr_csum.to_be_bytes());

            if is_fragment {
                return;
            }
            let l4 = &mut frame[ip_off + ihl..ip_off + total_len];
            match proto {
                IPPROTO_TCP if l4.len() >= 20 => {
                    l4[16] = 0;
                    l4[17] = 0;
                    let csum = tcp_v4_checksum(src, dst, l4);
                    l4[16..18].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_UDP if l4.len() >= 8 => {
                    l4[6] = 0;
                    l4[7] = 0;
                    let csum = udp_v4_checksum(src, dst, l4);
                    l4[6..8].copy_from_slice(&csum.to_be_bytes());
                }
                _ => {}
            }
        }
        ETH_P_IPV6 => {
            let ip_off = l3_off;
            if ip_off + 40 > frame.len() || (frame[ip_off] >> 4) != 6 {
                return;
            }
            let plen = usize::from(u16::from_be_bytes([frame[ip_off + 4], frame[ip_off + 5]]));
            let Some(payload_end) = (ip_off + 40).checked_add(plen) else {
                return;
            };
            if payload_end > frame.len() {
                return;
            }
            let src = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 8..ip_off + 24]).unwrap());
            let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&frame[ip_off + 24..ip_off + 40]).unwrap());

            let mut next_hdr = frame[ip_off + 6];
            let mut l4_off = ip_off + 40;
            loop {
                match next_hdr {
                    IPV6_NEXT_HOP_BY_HOP | IPV6_NEXT_ROUTING | IPV6_NEXT_DEST_OPTS => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let ext_next = frame[l4_off];
                        let ext_len = (usize::from(frame[l4_off + 1]) + 1) * 8;
                        if l4_off + ext_len > payload_end {
                            return;
                        }
                        next_hdr = ext_next;
                        l4_off += ext_len;
                    }
                    IPV6_NEXT_FRAGMENT => {
                        if l4_off + 8 > payload_end {
                            return;
                        }
                        let frag_field = u16::from_be_bytes([frame[l4_off + 2], frame[l4_off + 3]]);
                        // Non-zero fragment offset or More-Fragments bit means we lack the full L4 payload.
                        if (frag_field & 0xfff9) != 0 {
                            return;
                        }
                        next_hdr = frame[l4_off];
                        l4_off += 8;
                    }
                    _ => break,
                }
            }

            let l4 = &mut frame[l4_off..payload_end];
            match next_hdr {
                IPPROTO_TCP if l4.len() >= 20 => {
                    l4[16] = 0;
                    l4[17] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_TCP, l4);
                    l4[16..18].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_UDP if l4.len() >= 8 => {
                    l4[6] = 0;
                    l4[7] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_UDP, l4);
                    l4[6..8].copy_from_slice(&csum.to_be_bytes());
                }
                IPPROTO_ICMPV6 if l4.len() >= 4 => {
                    l4[2] = 0;
                    l4[3] = 0;
                    let csum = ipv6_pseudo_checksum(src, dst, IPPROTO_ICMPV6, l4);
                    l4[2..4].copy_from_slice(&csum.to_be_bytes());
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Raw L2 bridged packet pump connecting BAR 4 SHM rings to a [`BridgedBackend`].
/// Tells the helper's loop that the engine's thread has ended, also by a panic.
pub(super) struct ExitKick(pub(super) Arc<PipePair>);

impl Drop for ExitKick {
    fn drop(&mut self) {
        self.0.kick();
    }
}

pub(crate) struct BridgedNetEngine {
    kq: Poller,
    stop_pipe: Arc<PipePair>,
    stop_flag: Arc<AtomicBool>,
    doorbells: Arc<[Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize]>,
    reset_flag: Arc<AtomicBool>,
    stats: Arc<NetStats>,
    tx_rings: NetTxRings,
    rx_rings: NetRxRings,
    backend: Box<dyn BridgedBackend>,
    max_frame_len: usize,
    tx_scratch: Vec<u8>,
    seg_scratch: Vec<u8>,
    csum_scratch: Vec<u8>,
    rx_scratch: Vec<u8>,
}

impl BridgedNetEngine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        rings: NetRingSet,
        doorbells: Arc<[Option<Doorbell>; KOSM_NET_MAX_DOORBELL_QUEUES as usize]>,
        stop_pipe: Arc<PipePair>,
        stop_flag: Arc<AtomicBool>,
        reset_flag: Arc<AtomicBool>,
        stats: Arc<NetStats>,
        backend: Box<dyn BridgedBackend>,
        mtu: u32,
    ) -> Result<Self, (Box<dyn BridgedBackend>, io::Error)> {
        let kq = match Poller::new() {
            Ok(k) => k,
            Err(e) => return Err((backend, e)),
        };
        if let Err(e) = kq.add_read(stop_pipe.read_fd(), TAG_STOP) {
            return Err((backend, e));
        }
        if let Err(e) = kq.add_read(backend.wake_fd(), TAG_BACKEND) {
            return Err((backend, e));
        }
        for (q, slot) in doorbells.iter().enumerate() {
            if let Some(db) = slot
                && let Err(e) = kq.add_read(db.read_fd(), TAG_DB_BASE + q)
            {
                return Err((backend, e));
            }
        }

        let (tx_rings, rx_rings) = rings.into_parts();
        let mtu_frame_cap = (mtu as usize).saturating_add(22);
        let max_frame_len = backend.max_packet_size().min(mtu_frame_cap).min(MAX_ACCEPT_FRAME_LEN);
        // Reserve one guard byte beyond the backend's packet ceiling (and at least
        // `MIN_RX_BUF_LEN`) so backends that fill it signal oversize instead of clipping.
        let rx_buf_len = backend.max_packet_size().max(MIN_RX_BUF_LEN).saturating_add(1);
        Ok(Self {
            kq,
            stop_pipe,
            stop_flag,
            doorbells,
            reset_flag,
            stats,
            tx_rings,
            rx_rings,
            backend,
            max_frame_len,
            tx_scratch: Vec::with_capacity(MIN_RX_BUF_LEN),
            seg_scratch: Vec::with_capacity(MIN_RX_BUF_LEN),
            csum_scratch: Vec::with_capacity(MIN_RX_BUF_LEN),
            rx_scratch: vec![0u8; rx_buf_len],
        })
    }

    pub(crate) fn into_backend(self) -> Box<dyn BridgedBackend> {
        self.backend
    }

    pub(crate) fn run(mut self) -> Box<dyn BridgedBackend> {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }
            if self.reset_flag.swap(false, Ordering::AcqRel) {
                self.tx_rings.reset_all();
                self.rx_rings.reset_all();
            }

            self.tx_rings.clear_tx_sleeping();
            let (_drained, tx_truncated) = self.drain_guest_tx_batch();
            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }
            let rx_truncated = self.drain_host_rx_batch();
            self.rx_rings.flush_rx_irqs();

            if self.stop_flag.load(Ordering::Acquire) {
                break;
            }

            // Always poll `TAG_STOP`, backend EOF, and doorbells between batches,
            // even under sustained RX/TX saturation, using a zero timeout when more
            // work is already pending.
            let busy = tx_truncated || rx_truncated || self.reset_flag.load(Ordering::Acquire);
            let timeout =
                if busy || self.tx_rings.prepare_sleep_check_tx() { Some(Duration::ZERO) } else { None };

            let Ok(n) = self.kq.wait(&mut events, timeout) else {
                break;
            };
            let mut should_stop = false;
            for ev in &events[..n] {
                let tag = ev.tag;
                match tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_BACKEND => {
                        #[cfg(target_os = "linux")]
                        if ev.eof {
                            should_stop = true;
                            break;
                        }
                        self.backend.drain_wake();
                    }
                    t if (TAG_DB_BASE..TAG_DB_BASE + KOSM_NET_MAX_DOORBELL_QUEUES as usize).contains(&t) => {
                        let q = t - TAG_DB_BASE;
                        if let Some(Some(db)) = self.doorbells.get(q) {
                            db.drain();
                        }
                        if q >= KOSM_NET_RX_QUEUE_BASE as usize {
                            let rx_idx = q - KOSM_NET_RX_QUEUE_BASE as usize;
                            self.rx_rings.on_rx_replenish(rx_idx);
                        }
                    }
                    _ => {}
                }
            }
            if should_stop {
                break;
            }
        }
        self.backend
    }

    fn drain_guest_tx_batch(&mut self) -> (usize, bool) {
        let mut tx_scratch = std::mem::take(&mut self.tx_scratch);
        let mut seg_scratch = std::mem::take(&mut self.seg_scratch);
        let mut csum_scratch = std::mem::take(&mut self.csum_scratch);
        let stats = Arc::clone(&self.stats);
        let backend = &mut self.backend;
        let mut batch_segments = 0usize;

        let (drained, hit_stop) = self.tx_rings.drain_tx(&mut tx_scratch, |frame, meta| {
            let needed = match validate_gso_segment_count(frame, meta) {
                Ok(n) => n,
                Err(_) => {
                    stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                    return TxDrainAction::DropInvalid;
                }
            };
            if batch_segments > 0 && batch_segments.saturating_add(needed) > MAX_BATCH_SEGMENTS {
                return TxDrainAction::StopBatch;
            }
            let is_gso = (meta.flags & (KOSM_NET_DESC_F_GSO_TCPV4 | KOSM_NET_DESC_F_GSO_TCPV6)) != 0;
            let needs_csum = (meta.flags & KOSM_NET_DESC_F_NEEDS_CSUM) != 0 || is_gso;

            let res = segment_gso_frame(frame, meta, &mut seg_scratch, |seg| {
                batch_segments += 1;
                if needs_csum {
                    csum_scratch.clear();
                    csum_scratch.extend_from_slice(seg);
                    complete_l3_l4_checksums(&mut csum_scratch);
                    let _ = backend.write_packet(&csum_scratch);
                } else {
                    let _ = backend.write_packet(seg);
                }
            });
            if res.is_err() {
                stats.gso_drops.fetch_add(1, Ordering::Relaxed);
                return TxDrainAction::DropInvalid;
            }
            TxDrainAction::Consumed
        });

        self.tx_scratch = tx_scratch;
        self.seg_scratch = seg_scratch;
        self.csum_scratch = csum_scratch;
        (drained, hit_stop)
    }

    fn drain_host_rx_batch(&mut self) -> bool {
        let mut count = 0usize;
        while count < RX_BATCH_LIMIT {
            count += 1;
            match self.backend.read_packet(&mut self.rx_scratch) {
                Ok(Some(len)) => {
                    if len < KOSM_NET_MIN_FRAME_LEN as usize || len > self.max_frame_len {
                        continue;
                    }
                    let frame = &self.rx_scratch[..len];
                    let q = self.rx_rings.select_rx_queue(frame);
                    let _ = self.rx_rings.push_rx(q, frame);
                }
                Ok(None) => return false,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                Err(_) => return false,
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetConfig;
    use crate::net::bridge::NetHelperFrameBridge;
    use crate::net::helper::{BoundNetHelper, NetHelperConfig};
    use crate::net::helper_test_support::{TempDir, wait_until};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    struct MockShared {
        rx_from_lan: Mutex<VecDeque<Vec<u8>>>,
        tx_to_lan: Mutex<VecDeque<Vec<u8>>>,
        wake_wr: PipePair,
    }

    struct MockBridgedBackend {
        shared: Arc<MockShared>,
        max_pkt: usize,
        mtu: u32,
    }

    impl MockBridgedBackend {
        fn new_pair() -> (Arc<MockShared>, Box<dyn BridgedBackend>) {
            let wake_wr = PipePair::new().expect("mock wake pipe");
            let shared = Arc::new(MockShared {
                rx_from_lan: Mutex::new(VecDeque::new()),
                tx_to_lan: Mutex::new(VecDeque::new()),
                wake_wr,
            });
            let backend = Box::new(Self { shared: Arc::clone(&shared), max_pkt: 1514, mtu: 1500 });
            (shared, backend)
        }
    }

    impl BridgedBackend for MockBridgedBackend {
        fn wake_fd(&self) -> RawFd {
            self.shared.wake_wr.read_fd()
        }

        fn drain_wake(&self) {
            self.shared.wake_wr.drain();
        }

        fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let Some(pkt) = self.shared.rx_from_lan.lock().unwrap().pop_front() else {
                return Ok(None);
            };
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(Some(n))
        }

        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            self.shared.tx_to_lan.lock().unwrap().push_back(frame.to_vec());
            Ok(())
        }

        fn max_packet_size(&self) -> usize {
            self.max_pkt
        }

        fn mtu(&self) -> u32 {
            self.mtu
        }
    }

    fn build_ipv4_frame(proto: u8, payload: &[u8]) -> Vec<u8> {
        let total_len = (20 + payload.len()) as u16;
        let mut frame = vec![0u8; ETH_HLEN + 20 + payload.len()];
        frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
        frame[ETH_HLEN] = 0x45;
        frame[ETH_HLEN + 2..ETH_HLEN + 4].copy_from_slice(&total_len.to_be_bytes());
        frame[ETH_HLEN + 8] = 64;
        frame[ETH_HLEN + 9] = proto;
        frame[ETH_HLEN + 12..ETH_HLEN + 16].copy_from_slice(&[192, 168, 1, 10]);
        frame[ETH_HLEN + 16..ETH_HLEN + 20].copy_from_slice(&[192, 168, 1, 1]);
        frame[ETH_HLEN + 20..].copy_from_slice(payload);
        frame
    }

    fn build_ipv6_frame(next_hdr: u8, payload: &[u8]) -> Vec<u8> {
        let plen = payload.len() as u16;
        let mut frame = vec![0u8; ETH_HLEN + 40 + payload.len()];
        frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        frame[ETH_HLEN] = 0x60;
        frame[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&plen.to_be_bytes());
        frame[ETH_HLEN + 6] = next_hdr;
        frame[ETH_HLEN + 7] = 64;
        frame[ETH_HLEN + 8..ETH_HLEN + 24].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
        frame[ETH_HLEN + 24..ETH_HLEN + 40].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
        frame[ETH_HLEN + 40..].copy_from_slice(payload);
        frame
    }

    #[test]
    fn checksum_completion_produces_valid_v4_and_v6_tcp_udp_checksums() {
        let mut tcp_hdr = vec![0u8; 24];
        tcp_hdr[0..2].copy_from_slice(&12345u16.to_be_bytes());
        tcp_hdr[2..4].copy_from_slice(&80u16.to_be_bytes());
        tcp_hdr[12] = 0x50;
        tcp_hdr[20..24].copy_from_slice(b"test");

        let mut v4_tcp = build_ipv4_frame(IPPROTO_TCP, &tcp_hdr);
        complete_l3_l4_checksums(&mut v4_tcp);
        assert_eq!(internet_checksum(&v4_tcp[ETH_HLEN..ETH_HLEN + 20]), 0);
        let src4 = Ipv4Addr::new(192, 168, 1, 10);
        let dst4 = Ipv4Addr::new(192, 168, 1, 1);
        assert_eq!(tcp_v4_checksum(src4, dst4, &v4_tcp[ETH_HLEN + 20..]), 0);

        let mut udp_hdr = vec![0u8; 12];
        udp_hdr[0..2].copy_from_slice(&5000u16.to_be_bytes());
        udp_hdr[2..4].copy_from_slice(&53u16.to_be_bytes());
        udp_hdr[4..6].copy_from_slice(&12u16.to_be_bytes());
        udp_hdr[8..12].copy_from_slice(b"ping");

        let mut v4_udp = build_ipv4_frame(IPPROTO_UDP, &udp_hdr);
        complete_l3_l4_checksums(&mut v4_udp);
        assert_eq!(internet_checksum(&v4_udp[ETH_HLEN..ETH_HLEN + 20]), 0);
        let udp_csum = u16::from_be_bytes([v4_udp[ETH_HLEN + 26], v4_udp[ETH_HLEN + 27]]);
        assert_ne!(udp_csum, 0);
        let mut verify = 0u32;
        verify = checksum_add(verify, &src4.octets());
        verify = checksum_add(verify, &dst4.octets());
        verify = verify.wrapping_add(u32::from(IPPROTO_UDP));
        verify = verify.wrapping_add(udp_hdr.len() as u32);
        verify = checksum_add(verify, &v4_udp[ETH_HLEN + 20..]);
        assert_eq!(checksum_finish(verify), 0);

        let mut v6_tcp = build_ipv6_frame(IPPROTO_TCP, &tcp_hdr);
        complete_l3_l4_checksums(&mut v6_tcp);
        assert_eq!(
            ipv6_pseudo_checksum(
                Ipv6Addr::LOCALHOST,
                Ipv6Addr::LOCALHOST,
                IPPROTO_TCP,
                &v6_tcp[ETH_HLEN + 40..]
            ),
            0
        );

        let mut v6_udp = build_ipv6_frame(IPPROTO_UDP, &udp_hdr);
        complete_l3_l4_checksums(&mut v6_udp);
        assert_eq!(
            ipv6_pseudo_checksum(
                Ipv6Addr::LOCALHOST,
                Ipv6Addr::LOCALHOST,
                IPPROTO_UDP,
                &v6_udp[ETH_HLEN + 40..]
            ),
            0xffff
        );
    }

    fn insert_vlan_tags(frame: &[u8], tags: &[(u16, u16)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(frame.len() + tags.len() * 4);
        out.extend_from_slice(&frame[..12]);
        for &(tpid, tci) in tags {
            out.extend_from_slice(&tpid.to_be_bytes());
            out.extend_from_slice(&tci.to_be_bytes());
        }
        out.extend_from_slice(&frame[12..]);
        out
    }

    #[test]
    fn checksum_completion_handles_vlan_qinq_and_ipv6_extension_headers_and_icmpv6() {
        let mut tcp_hdr = vec![0u8; 24];
        tcp_hdr[0..2].copy_from_slice(&12345u16.to_be_bytes());
        tcp_hdr[2..4].copy_from_slice(&443u16.to_be_bytes());
        tcp_hdr[12] = 0x50;
        tcp_hdr[20..24].copy_from_slice(b"vlan");

        // 1. Single 802.1Q VLAN tag over IPv4 TCP.
        let mut v4_vlan = insert_vlan_tags(&build_ipv4_frame(IPPROTO_TCP, &tcp_hdr), &[(ETH_P_8021Q, 100)]);
        complete_l3_l4_checksums(&mut v4_vlan);
        let ip4_off = ETH_HLEN + 4;
        assert_eq!(internet_checksum(&v4_vlan[ip4_off..ip4_off + 20]), 0);
        let src4 = Ipv4Addr::new(192, 168, 1, 10);
        let dst4 = Ipv4Addr::new(192, 168, 1, 1);
        assert_eq!(tcp_v4_checksum(src4, dst4, &v4_vlan[ip4_off + 20..]), 0);

        // 2. Double QinQ (802.1ad + 802.1Q) over IPv6 with Hop-by-Hop -> Routing -> atomic Fragment
        //    -> Destination Options -> TCP.
        let mut v6_chain = Vec::new();
        // Hop-by-Hop (8 B, next=Routing)
        v6_chain.extend_from_slice(&[IPV6_NEXT_ROUTING, 0, 0, 0, 0, 0, 0, 0]);
        // Routing (16 B, hdr_ext_len=1, next=Fragment)
        let mut routing = [0u8; 16];
        routing[0] = IPV6_NEXT_FRAGMENT;
        routing[1] = 1;
        v6_chain.extend_from_slice(&routing);
        // Atomic Fragment (8 B, offset=0, M=0, next=DestOpts)
        v6_chain.extend_from_slice(&[IPV6_NEXT_DEST_OPTS, 0, 0, 0, 0, 0, 0, 1]);
        // Destination Options (8 B, next=TCP)
        v6_chain.extend_from_slice(&[IPPROTO_TCP, 0, 0, 0, 0, 0, 0, 0]);
        let ext_bytes = v6_chain.len();
        v6_chain.extend_from_slice(&tcp_hdr);

        let mut v6_qinq = insert_vlan_tags(
            &build_ipv6_frame(IPV6_NEXT_HOP_BY_HOP, &v6_chain),
            &[(ETH_P_8021AD, 200), (ETH_P_8021Q, 300)],
        );
        complete_l3_l4_checksums(&mut v6_qinq);
        let l4_off = ETH_HLEN + 8 + 40 + ext_bytes;
        assert_eq!(
            ipv6_pseudo_checksum(Ipv6Addr::LOCALHOST, Ipv6Addr::LOCALHOST, IPPROTO_TCP, &v6_qinq[l4_off..]),
            0
        );

        // 3. ICMPv6 echo request after 802.1Q VLAN + Destination Options extension header.
        let mut icmp6_chain = vec![IPPROTO_ICMPV6, 0, 0, 0, 0, 0, 0, 0];
        icmp6_chain.extend_from_slice(&[128, 0, 0xde, 0xad, 0x00, 0x01, 0x00, 0x02, b'o', b'k']);
        let mut v6_icmp =
            insert_vlan_tags(&build_ipv6_frame(IPV6_NEXT_DEST_OPTS, &icmp6_chain), &[(ETH_P_8021Q, 42)]);
        complete_l3_l4_checksums(&mut v6_icmp);
        let icmp_off = ETH_HLEN + 4 + 40 + 8;
        assert_eq!(
            ipv6_pseudo_checksum(
                Ipv6Addr::LOCALHOST,
                Ipv6Addr::LOCALHOST,
                IPPROTO_ICMPV6,
                &v6_icmp[icmp_off..]
            ),
            0
        );

        // 4. Non-atomic IPv6 fragment (M=1) must not overwrite the transport checksum slot.
        let mut frag_payload = vec![IPPROTO_TCP, 0, 0x00, 0x01, 0, 0, 0, 7];
        let mut seeded_tcp = tcp_hdr.clone();
        seeded_tcp[16..18].copy_from_slice(&[0xbe, 0xef]);
        frag_payload.extend_from_slice(&seeded_tcp);
        let mut v6_frag = build_ipv6_frame(IPV6_NEXT_FRAGMENT, &frag_payload);
        complete_l3_l4_checksums(&mut v6_frag);
        assert_eq!(&v6_frag[ETH_HLEN + 40 + 8 + 16..ETH_HLEN + 40 + 8 + 18], &[0xbe, 0xef]);

        // 5. Truncated VLAN and extension headers return safely without panicking.
        let mut short_vlan = vec![0u8; ETH_HLEN + 2];
        short_vlan[12..14].copy_from_slice(&ETH_P_8021Q.to_be_bytes());
        complete_l3_l4_checksums(&mut short_vlan);
        let mut short_ext = build_ipv6_frame(IPV6_NEXT_HOP_BY_HOP, &[IPPROTO_TCP, 4, 0, 0, 0, 0, 0, 0]);
        complete_l3_l4_checksums(&mut short_ext);
    }

    #[test]
    fn bridged_helper_relays_tx_rx_and_reset_end_to_end() {
        let dir = TempDir::new("bridged_e2e");
        let sock_path = dir.path().join("net-sup.sock");
        let (shared, backend) = MockBridgedBackend::new_pair();

        let bound = BoundNetHelper::bind_with_bridged(
            NetHelperConfig {
                socket_path: sock_path.clone(),
                net: NetConfig { num_queues: 1, ..NetConfig::default() },
                bridge_interface: Some("mock0".to_owned()),
            },
            backend,
        )
        .expect("bind bridged helper");
        assert!(bound.is_bridged());
        let stop = bound.stop_handle();
        let worker = thread::spawn(move || bound.run());

        let rx_wakes = Arc::new(AtomicBool::new(false));
        let rx_wakes_cb = Arc::clone(&rx_wakes);
        let bridge = NetHelperFrameBridge::connect(
            dir.path(),
            &sock_path,
            [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
            1500,
            false,
            Arc::new(move || rx_wakes_cb.store(true, Ordering::Release)),
        )
        .expect("connect frame bridge to bridged helper");

        // TX guest -> LAN
        let tx_frame = vec![0xaa; 64];
        assert!(bridge.send_frame(&tx_frame));
        wait_until("tx frame reaches mock backend", Duration::from_secs(2), || {
            shared.tx_to_lan.lock().unwrap().front().is_some()
        });
        assert_eq!(shared.tx_to_lan.lock().unwrap().pop_front().unwrap(), tx_frame);

        // RX LAN -> guest
        let rx_frame = vec![0xbb; 64];
        shared.rx_from_lan.lock().unwrap().push_back(rx_frame.clone());
        shared.wake_wr.kick();
        wait_until("rx frame reaches guest bridge", Duration::from_secs(2), || bridge.has_rx_frames());
        let mut got = Vec::new();
        assert!(bridge.recv_frame(&mut got));
        assert_eq!(got, rx_frame);

        // Reset bumps epochs cleanly and helper stays operational.
        bridge.reset();
        let tx_after = vec![0xcc; 64];
        assert!(bridge.send_frame(&tx_after));
        wait_until("post-reset tx frame reaches mock backend", Duration::from_secs(2), || {
            shared.tx_to_lan.lock().unwrap().front().is_some()
        });
        assert_eq!(shared.tx_to_lan.lock().unwrap().pop_front().unwrap(), tx_after);

        drop(bridge);
        stop.stop();
        assert!(worker.join().expect("join helper").is_ok());
    }

    struct FloodBridgedBackend {
        wake: PipePair,
        rx_count: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BridgedBackend for FloodBridgedBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }

        fn drain_wake(&self) {
            self.wake.drain();
        }

        fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let n = 64.min(buf.len());
            buf[..n].fill(0x42);
            self.rx_count.fetch_add(1, Ordering::Release);
            Ok(Some(n))
        }

        fn write_packet(&mut self, _frame: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn max_packet_size(&self) -> usize {
            1514
        }

        fn mtu(&self) -> u32 {
            1500
        }
    }

    #[test]
    fn bridged_engine_stops_promptly_under_continuous_rx_flood() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        let dir = TempDir::new("bridged_rx_flood_stop");
        let sock_path = dir.path().join("net-sup.sock");
        let rx_count = Arc::new(AtomicUsize::new(0));
        let wake = PipePair::new().expect("flood wake pipe");
        wake.kick();
        let backend = Box::new(FloodBridgedBackend { wake, rx_count: Arc::clone(&rx_count) });

        let bound = BoundNetHelper::bind_with_bridged(
            NetHelperConfig {
                socket_path: sock_path.clone(),
                net: NetConfig { num_queues: 1, ..NetConfig::default() },
                bridge_interface: Some("mock0".to_owned()),
            },
            backend,
        )
        .expect("bind bridged helper");
        let stop = bound.stop_handle();
        let worker = thread::spawn(move || bound.run());

        let bridge = NetHelperFrameBridge::connect(
            dir.path(),
            &sock_path,
            [0x52, 0x54, 0x00, 0x11, 0x22, 0x33],
            1500,
            false,
            Arc::new(|| {}),
        )
        .expect("connect frame bridge");

        wait_until("continuous RX flood active", Duration::from_secs(2), || {
            rx_count.load(Ordering::Acquire) >= RX_BATCH_LIMIT * 4
        });

        let start = Instant::now();
        stop.stop();
        assert!(worker.join().expect("join helper").is_ok());
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "bridged helper took {:?} to stop under RX flood",
            start.elapsed()
        );
        drop(bridge);
    }
}
