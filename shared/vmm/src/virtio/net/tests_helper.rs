// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! End-to-end VirtIO 1.0 PCI (`VirtioNetDevice` remote helper mode) <-> `BoundNetHelper`
//! integration tests verifying DHCPv4, ARP, pre-bound TCP `hostfwd`, Unix `guestfwd`,
//! and device reset + re-activation over real VirtIO virtqueues.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kosm_bus_host::{BoundNetHelper, NetConfig, NetGuestFwd, NetHelperConfig, NetHostFwd};
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Checksum, ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress, EthernetFrame,
    EthernetProtocol, EthernetRepr, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpProtocol, Ipv4Address,
    Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
};

use super::*;
use crate::error::VmmError;
use crate::layout::{PCIE_MMIO64_BASE, RAM_BASE, host_page_size};
use crate::mem::GuestMemory;
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::traits::{IrqSink, MmioDevice};
use crate::virtio::pci::VirtioPciDevice;
use crate::virtio::queue::VRING_DESC_F_WRITE;

const Q_SIZE: u16 = 32;
const BUF_STRIDE: u64 = 2048;

const RX_DESC_GPA: u64 = RAM_BASE;
const RX_AVAIL_GPA: u64 = RAM_BASE + 0x1000;
const RX_USED_GPA: u64 = RAM_BASE + 0x2000;
const TX_DESC_GPA: u64 = RAM_BASE + 0x4000;
const TX_AVAIL_GPA: u64 = RAM_BASE + 0x5000;
const TX_USED_GPA: u64 = RAM_BASE + 0x6000;
const RX_BUFS_GPA: u64 = RAM_BASE + 0x1_0000;
const TX_BUFS_GPA: u64 = RAM_BASE + 0x2_0000;

struct CountingIrqSink {
    spi_raises: AtomicU64,
}

impl CountingIrqSink {
    fn new() -> Self {
        Self { spi_raises: AtomicU64::new(0) }
    }

    fn raises(&self) -> u64 {
        self.spi_raises.load(Ordering::Acquire)
    }
}

impl IrqSink for CountingIrqSink {
    fn set_irq_line(&self, _intid: u32, level: bool) -> Result<(), VmmError> {
        if level {
            self.spi_raises.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    fn send_msi_message(&self, _msg: crate::traits::MsiMessage) -> Result<(), VmmError> {
        self.spi_raises.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

fn write_u16_le(mem: &GuestMemory, gpa: u64, val: u16) {
    mem.write_bytes(gpa, &val.to_le_bytes()).unwrap();
}

fn read_u16_le(mem: &GuestMemory, gpa: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read_bytes(gpa, &mut b).unwrap();
    u16::from_le_bytes(b)
}

fn write_desc(mem: &GuestMemory, table: u64, idx: u16, addr: u64, len: u32, flags: u16) {
    let gpa = table + 16 * u64::from(idx);
    mem.write_u64_le(gpa, addr).unwrap();
    mem.write_u32_le(gpa + 8, len).unwrap();
    write_u16_le(mem, gpa + 12, flags);
    write_u16_le(mem, gpa + 14, 0);
}

/// Guest-side VirtIO 1.0 split-virtqueue driver operating on `VirtioPciDevice` BAR 4 MMIO.
struct VirtioNetGuestDriver {
    mem: Arc<GuestMemory>,
    mmio64: Arc<dyn MmioDevice>,
    bar4_rel: u64,
    rx_avail_idx: u16,
    rx_last_used: u16,
    tx_avail_idx: u16,
    tx_last_used: u16,
    tx_next_slot: u16,
}

impl VirtioNetGuestDriver {
    fn new(mem: Arc<GuestMemory>, mmio64: Arc<dyn MmioDevice>, bar4_rel: u64) -> Self {
        Self {
            mem,
            mmio64,
            bar4_rel,
            rx_avail_idx: 0,
            rx_last_used: 0,
            tx_avail_idx: 0,
            tx_last_used: 0,
            tx_next_slot: 0,
        }
    }

    fn reset_and_activate(&mut self) {
        // Device reset (STATUS = 0)
        self.mmio64.write(self.bar4_rel + 0x14, 1, 0);
        // Zero ring headers in guest RAM
        let zero_page = vec![0u8; 4096];
        for gpa in [RX_DESC_GPA, RX_AVAIL_GPA, RX_USED_GPA, TX_DESC_GPA, TX_AVAIL_GPA, TX_USED_GPA] {
            self.mem.write_bytes(gpa, &zero_page).unwrap();
        }
        self.rx_avail_idx = 0;
        self.rx_last_used = 0;
        self.tx_avail_idx = 0;
        self.tx_last_used = 0;
        self.tx_next_slot = 0;

        // Feature negotiation: ACKNOWLEDGE | DRIVER
        self.mmio64.write(self.bar4_rel + 0x14, 1, 0x03);
        self.mmio64.write(self.bar4_rel, 4, 0);
        let f_lo = self.mmio64.read(self.bar4_rel + 0x04, 4);
        self.mmio64.write(self.bar4_rel, 4, 1);
        let f_hi = self.mmio64.read(self.bar4_rel + 0x04, 4);
        self.mmio64.write(self.bar4_rel + 0x08, 4, 0);
        self.mmio64.write(self.bar4_rel + 0x0c, 4, f_lo);
        self.mmio64.write(self.bar4_rel + 0x08, 4, 1);
        self.mmio64.write(self.bar4_rel + 0x0c, 4, f_hi);
        self.mmio64.write(self.bar4_rel + 0x14, 1, 0x0b); // FEATURES_OK
        assert_ne!(self.mmio64.read(self.bar4_rel + 0x14, 1) & 0x08, 0);

        for (qi, d, a, u) in
            [(0u64, RX_DESC_GPA, RX_AVAIL_GPA, RX_USED_GPA), (1u64, TX_DESC_GPA, TX_AVAIL_GPA, TX_USED_GPA)]
        {
            self.mmio64.write(self.bar4_rel + 0x16, 2, qi);
            self.mmio64.write(self.bar4_rel + 0x18, 2, u64::from(Q_SIZE));
            self.mmio64.write(self.bar4_rel + 0x20, 8, d);
            self.mmio64.write(self.bar4_rel + 0x28, 8, a);
            self.mmio64.write(self.bar4_rel + 0x30, 8, u);
            self.mmio64.write(self.bar4_rel + 0x1c, 2, 1);
        }

        // Pre-post all Q_SIZE RX descriptor buffers before DRIVER_OK.
        for slot in 0..Q_SIZE {
            self.post_rx_slot(slot);
        }

        // Activate (DRIVER_OK) and kick RX queue so worker observes pre-posted buffers.
        self.mmio64.write(self.bar4_rel + 0x14, 1, 0x0f);
        self.notify(0);
    }

    fn post_rx_slot(&mut self, slot: u16) {
        let buf_gpa = RX_BUFS_GPA + u64::from(slot) * BUF_STRIDE;
        write_desc(&self.mem, RX_DESC_GPA, slot, buf_gpa, BUF_STRIDE as u32, VRING_DESC_F_WRITE);
        let ring_slot = self.rx_avail_idx & (Q_SIZE - 1);
        write_u16_le(&self.mem, RX_AVAIL_GPA + 4 + 2 * u64::from(ring_slot), slot);
        std::sync::atomic::fence(Ordering::Release);
        self.rx_avail_idx = self.rx_avail_idx.wrapping_add(1);
        write_u16_le(&self.mem, RX_AVAIL_GPA + 2, self.rx_avail_idx);
    }

    fn notify(&self, queue_idx: u16) {
        // BAR4_NOTIFY_OFF = 0x1000, NOTIFY_OFF_MULTIPLIER = 4.
        self.mmio64.write(self.bar4_rel + 0x1000 + 4 * u64::from(queue_idx), 2, u64::from(queue_idx));
    }

    fn send_eth_frame(&mut self, eth_frame: &[u8]) {
        assert!(VIRTIO_NET_HDR_LEN + eth_frame.len() <= BUF_STRIDE as usize);
        // Wait if all TX descriptors are in flight.
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.tx_avail_idx.wrapping_sub(self.tx_last_used) >= Q_SIZE {
            let used = read_u16_le(&self.mem, TX_USED_GPA + 2);
            self.tx_last_used = used;
            if self.tx_avail_idx.wrapping_sub(self.tx_last_used) < Q_SIZE {
                break;
            }
            assert!(Instant::now() < deadline, "TX ring did not drain");
            thread::sleep(Duration::from_millis(1));
        }

        let slot = self.tx_next_slot;
        self.tx_next_slot = (self.tx_next_slot + 1) & (Q_SIZE - 1);
        let buf_gpa = TX_BUFS_GPA + u64::from(slot) * BUF_STRIDE;
        let mut wire = vec![0u8; VIRTIO_NET_HDR_LEN + eth_frame.len()];
        wire[VIRTIO_NET_HDR_LEN..].copy_from_slice(eth_frame);
        self.mem.write_bytes(buf_gpa, &wire).unwrap();

        write_desc(&self.mem, TX_DESC_GPA, slot, buf_gpa, wire.len() as u32, 0);
        let ring_slot = self.tx_avail_idx & (Q_SIZE - 1);
        write_u16_le(&self.mem, TX_AVAIL_GPA + 4 + 2 * u64::from(ring_slot), slot);
        std::sync::atomic::fence(Ordering::Release);
        self.tx_avail_idx = self.tx_avail_idx.wrapping_add(1);
        write_u16_le(&self.mem, TX_AVAIL_GPA + 2, self.tx_avail_idx);
        self.notify(1);
    }

    fn try_recv_eth_frame(&mut self) -> Option<Vec<u8>> {
        let used_idx = read_u16_le(&self.mem, RX_USED_GPA + 2);
        std::sync::atomic::fence(Ordering::Acquire);
        if used_idx == self.rx_last_used {
            return None;
        }
        let slot_idx = self.rx_last_used & (Q_SIZE - 1);
        let elem_gpa = RX_USED_GPA + 4 + 8 * u64::from(slot_idx);
        let head = self.mem.read_u32_le(elem_gpa).unwrap() as u16;
        let len = self.mem.read_u32_le(elem_gpa + 4).unwrap() as usize;
        self.rx_last_used = self.rx_last_used.wrapping_add(1);

        assert!(len >= VIRTIO_NET_HDR_LEN, "RX chain shorter than virtio_net_hdr_v1: {len}");
        let mut raw = vec![0u8; len];
        let buf_gpa = RX_BUFS_GPA + u64::from(head) * BUF_STRIDE;
        self.mem.read_bytes(buf_gpa, &mut raw).unwrap();
        assert_eq!(&raw[..VIRTIO_NET_HDR_LEN], &[0u8; VIRTIO_NET_HDR_LEN], "expected zeroed virtio_net_hdr");

        // Recycle the consumed RX descriptor back into the avail ring.
        self.post_rx_slot(head);
        self.notify(0);
        Some(raw[VIRTIO_NET_HDR_LEN..].to_vec())
    }

    fn recv_eth_frame_timeout(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(f) = self.try_recv_eth_frame() {
                return Some(f);
            }
            thread::sleep(Duration::from_millis(1));
        }
        None
    }
}

struct GuestSmolDev {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}

struct GRx(Vec<u8>);
impl RxToken for GRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct GTx<'a>(&'a mut VecDeque<Vec<u8>>);
impl TxToken for GTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        self.0.push_back(b);
        r
    }
}

impl Device for GuestSmolDev {
    type RxToken<'a> = GRx;
    type TxToken<'a> = GTx<'a>;
    fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        Some((GRx(self.rx.pop_front()?), GTx(&mut self.tx)))
    }
    fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(GTx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        let mut csum = ChecksumCapabilities::default();
        csum.ipv4 = Checksum::Both;
        csum.tcp = Checksum::Both;
        csum.udp = Checksum::Both;
        caps.checksum = csum;
        caps
    }
}

fn build_dhcp_request(guest_mac: EthernetAddress, msg_type: DhcpMessageType, xid: u32) -> Vec<u8> {
    let req = DhcpRepr {
        message_type: msg_type,
        transaction_id: xid,
        secs: 0,
        client_hardware_address: guest_mac,
        client_ip: Ipv4Address::UNSPECIFIED,
        your_ip: Ipv4Address::UNSPECIFIED,
        server_ip: Ipv4Address::UNSPECIFIED,
        router: None,
        subnet_mask: None,
        relay_agent_ip: Ipv4Address::UNSPECIFIED,
        broadcast: true,
        requested_ip: Some(GUEST_IP),
        client_identifier: None,
        server_identifier: None,
        parameter_request_list: None,
        dns_servers: None,
        max_size: None,
        lease_duration: None,
        renew_duration: None,
        rebind_duration: None,
        additional_options: &[],
    };
    let mut dhcp_bytes = vec![0u8; req.buffer_len().max(300)];
    req.emit(&mut DhcpPacket::new_unchecked(&mut dhcp_bytes)).unwrap();
    let udp_repr = UdpRepr { src_port: 68, dst_port: 67 };
    let udp_len = udp_repr.header_len() + dhcp_bytes.len();
    let ip_repr = Ipv4Repr {
        src_addr: Ipv4Address::UNSPECIFIED,
        dst_addr: Ipv4Address::BROADCAST,
        next_header: IpProtocol::Udp,
        payload_len: udp_len,
        hop_limit: 64,
    };
    let eth_repr = EthernetRepr {
        src_addr: guest_mac,
        dst_addr: EthernetAddress::BROADCAST,
        ethertype: EthernetProtocol::Ipv4,
    };
    let mut buf = vec![0u8; eth_repr.buffer_len() + ip_repr.buffer_len() + udp_len];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth_repr.emit(&mut eth);
    let mut ip = Ipv4Packet::new_unchecked(eth.payload_mut());
    ip_repr.emit(&mut ip, &ChecksumCapabilities::default());
    let mut udp = UdpPacket::new_unchecked(ip.payload_mut());
    udp_repr.emit(
        &mut udp,
        &IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
        &IpAddress::Ipv4(Ipv4Address::BROADCAST),
        dhcp_bytes.len(),
        |d| d.copy_from_slice(&dhcp_bytes),
        &ChecksumCapabilities::default(),
    );
    buf
}

fn build_arp_request(src_mac: EthernetAddress, spa: Ipv4Address, tpa: Ipv4Address) -> Vec<u8> {
    let arp = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Request,
        source_hardware_addr: src_mac,
        source_protocol_addr: spa,
        target_hardware_addr: EthernetAddress([0; 6]),
        target_protocol_addr: tpa,
    };
    let mut buf = vec![0u8; EthernetFrame::<&[u8]>::buffer_len(arp.buffer_len())];
    let mut eth = EthernetFrame::new_unchecked(&mut buf);
    eth.set_dst_addr(EthernetAddress::BROADCAST);
    eth.set_src_addr(src_mac);
    eth.set_ethertype(EthernetProtocol::Arp);
    arp.emit(&mut ArpPacket::new_unchecked(eth.payload_mut()));
    buf
}

fn verify_dhcp_roundtrip(drv: &mut VirtioNetGuestDriver, guest_mac: EthernetAddress, xid: u32) {
    for (req_t, expect_t) in [
        (DhcpMessageType::Discover, DhcpMessageType::Offer),
        (DhcpMessageType::Request, DhcpMessageType::Ack),
    ] {
        drv.send_eth_frame(&build_dhcp_request(guest_mac, req_t, xid));
        let reply = drv.recv_eth_frame_timeout(Duration::from_secs(3)).expect("DHCP reply over virtqueue");
        let eth = EthernetFrame::new_checked(&reply).unwrap();
        let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
        assert_eq!(ip.src_addr(), GATEWAY_IP);
        let udp = UdpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!((udp.src_port(), udp.dst_port()), (67, 68));
        let dpkt = DhcpPacket::new_checked(udp.payload()).unwrap();
        let drepr = DhcpRepr::parse(&dpkt).unwrap();
        assert_eq!(drepr.message_type, expect_t);
        assert_eq!(drepr.transaction_id, xid);
        assert_eq!(drepr.your_ip, GUEST_IP);
        assert_eq!(drepr.router, Some(GATEWAY_IP));
        assert_eq!(drepr.subnet_mask, Some(SUBNET_MASK));
    }
}

#[test]
fn virtio_net_remote_helper_e2e_dhcp_arp_hostfwd_guestfwd_and_reset() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sup_sock = dir.path().join("net-sup.sock");
    let share_sock = dir.path().join("share.sock");

    // 1. Bind a guestfwd Unix echo server.
    let share_listener = UnixListener::bind(&share_sock).unwrap();
    let share_srv = thread::spawn(move || {
        let (mut s, _) = share_listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0u8; 256];
        let n = s.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"GET /virtio-bridge HTTP/1.1\r\n\r\n");
        s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
    });

    // 2. Pre-bind BoundNetHelper with TCP hostfwd + Unix guestfwd BEFORE running its loop.
    let fwd_ip = Ipv4Addr::new(10, 0, 2, 4);
    let helper_cfg = NetHelperConfig {
        socket_path: sup_sock.clone(),
        bridge_interface: None,
        net: NetConfig {
            mac: DEFAULT_GUEST_MAC,
            num_queues: 1,
            mtu: 1500,
            host_loopback: false,
            host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 5201, udp: false }],
            guest_fwds: vec![NetGuestFwd {
                guest_ipv4: u32::from(fwd_ip),
                guest_port: 80,
                unix_path: share_sock.clone(),
            }],
        },
    };
    let bound = BoundNetHelper::bind(helper_cfg).expect("BoundNetHelper::bind");
    let [(hostfwd_port, is_udp)] = bound.bound_hostfwd_ports().try_into().expect("1 pre-bound TCP hostfwd");
    assert!(!is_udp && hostfwd_port != 0);
    assert!(!bound.host_loopback());
    let helper_thread = thread::spawn(move || bound.run());

    // 3. Construct VirtioNetDevice in remote helper mode and attach to a VirtIO 1.0 PCI bus.
    let spec =
        VirtioNetConfig { mac: DEFAULT_GUEST_MAC, mtu: 1500, host_loopback: false, hostfwds: Vec::new() }
            .with_net_helper_socket(sup_sock.clone())
            .with_run_dir(dir.path().to_path_buf());
    let net_dev = Arc::new(VirtioNetDevice::new(spec));
    assert!(!net_dev.needs_reset());

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (256 * 1024).max(16 * host_page_size())).unwrap());
    let irq = Arc::new(CountingIrqSink::new());
    let bdf = PciBdf::new(0, 3, 0);
    let pci_dev = Arc::new(VirtioPciDevice::new(bdf, net_dev.clone(), mem.clone(), irq.clone()));

    let bus = Arc::new(PciBus::new());
    bus.add_device(pci_dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio64 = bus.mmio64_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;

    let guest_mac = EthernetAddress(DEFAULT_GUEST_MAC);
    let mut drv = VirtioNetGuestDriver::new(mem.clone(), mmio64.clone(), bar4_rel);
    drv.reset_and_activate();

    // 4. DHCPv4 roundtrip (DISCOVER->OFFER + REQUEST->ACK) over VirtIO virtqueues.
    verify_dhcp_roundtrip(&mut drv, guest_mac, 0x2026_3d01);
    assert!(irq.raises() >= 1, "VirtIO RX/TX interrupts must fire");

    // 5. ARP replies for gateway, DNS, and guestfwd IP; silent for guest's own IP (DAD).
    for target in [GATEWAY_IP, DNS_IP, fwd_ip] {
        drv.send_eth_frame(&build_arp_request(guest_mac, GUEST_IP, target));
        let reply = drv.recv_eth_frame_timeout(Duration::from_secs(2)).expect("ARP reply");
        let eth = EthernetFrame::new_checked(&reply).unwrap();
        assert_eq!(eth.ethertype(), EthernetProtocol::Arp);
        let rarp = ArpRepr::parse(&ArpPacket::new_checked(eth.payload()).unwrap()).unwrap();
        assert_eq!(
            rarp,
            ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                source_hardware_addr: GATEWAY_MAC,
                source_protocol_addr: target,
                target_hardware_addr: guest_mac,
                target_protocol_addr: GUEST_IP,
            }
        );
    }
    drv.send_eth_frame(&build_arp_request(guest_mac, Ipv4Address::UNSPECIFIED, GUEST_IP));
    assert!(drv.recv_eth_frame_timeout(Duration::from_millis(80)).is_none(), "DAD must stay silent");

    // 6. TCP hostfwd + TCP guestfwd simultaneously driven by a guest smoltcp stack over virtqueues!
    let mut gdev = GuestSmolDev { rx: VecDeque::new(), tx: VecDeque::new() };
    let t0 = Instant::now();
    let mut giface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
        &mut gdev,
        SmolInstant::from_micros(0),
    );
    giface.update_ip_addrs(|a| {
        a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IP), 24)).unwrap();
    });
    let mut gsockets = SocketSet::new(Vec::new());

    // Guest TCP server listening on :5201 for pre-bound hostfwd.
    let mut srv_sock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 65_536]),
        tcp::SocketBuffer::new(vec![0u8; 65_536]),
    );
    srv_sock.set_nagle_enabled(false);
    srv_sock.set_ack_delay(None);
    srv_sock.listen(5201).unwrap();
    let srv_h = gsockets.add(srv_sock);

    // Guest TCP client connecting to guestfwd 10.0.2.4:80 -> share.sock.
    let mut cli_sock = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
        tcp::SocketBuffer::new(vec![0u8; 16_384]),
    );
    cli_sock.set_nagle_enabled(false);
    cli_sock.set_ack_delay(None);
    cli_sock.connect(giface.context(), IpEndpoint::new(IpAddress::Ipv4(fwd_ip), 80), 48_001).unwrap();
    let cli_h = gsockets.add(cli_sock);

    let hostfwd_payload = b"hello-over-virtio-net-remote-helper-hostfwd-2026";
    let expected_hostfwd = hostfwd_payload.to_vec();
    let host_client = thread::spawn(move || {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, hostfwd_port)).expect("connect hostfwd");
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(&expected_hostfwd).unwrap();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        assert_eq!(got, expected_hostfwd);
    });

    let mut guestfwd_sent = false;
    let mut guestfwd_got = Vec::new();
    let mut hostfwd_echoed = 0usize;
    let mut hostfwd_pending = VecDeque::new();
    let mut scratch = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(8);

    while Instant::now() < deadline {
        while let Some(pkt) = drv.try_recv_eth_frame() {
            gdev.rx.push_back(pkt);
        }
        let now = SmolInstant::from_micros(t0.elapsed().as_micros() as i64);
        let _ = giface.poll(now, &mut gdev, &mut gsockets);

        let cs = gsockets.get_mut::<tcp::Socket>(cli_h);
        if !guestfwd_sent && cs.can_send() {
            cs.send_slice(b"GET /virtio-bridge HTTP/1.1\r\n\r\n").unwrap();
            guestfwd_sent = true;
        }
        if cs.can_recv() {
            let _ = cs.recv(|b| {
                guestfwd_got.extend_from_slice(b);
                (b.len(), ())
            });
        }

        let ss = gsockets.get_mut::<tcp::Socket>(srv_h);
        if ss.can_recv() {
            let n = ss.recv_slice(&mut scratch).unwrap_or(0);
            hostfwd_pending.extend(&scratch[..n]);
        }
        if ss.can_send() && !hostfwd_pending.is_empty() {
            let (a, _) = hostfwd_pending.as_slices();
            let n = ss.send_slice(a).unwrap_or(0);
            hostfwd_pending.drain(..n);
            hostfwd_echoed += n;
        }
        if hostfwd_echoed == hostfwd_payload.len()
            && ss.send_queue() == 0
            && ss.state() == TcpState::CloseWait
        {
            ss.close();
        }

        let _ = giface.poll_egress(now, &mut gdev, &mut gsockets);
        while let Some(pkt) = gdev.tx.pop_front() {
            drv.send_eth_frame(&pkt);
        }

        let hostfwd_done = hostfwd_echoed == hostfwd_payload.len()
            && gsockets.get::<tcp::Socket>(srv_h).state() == TcpState::Closed;
        let guestfwd_done = guestfwd_got == b"HTTP/1.1 200 OK\r\n\r\n";
        if hostfwd_done && guestfwd_done {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(guestfwd_got, b"HTTP/1.1 200 OK\r\n\r\n");
    assert_eq!(hostfwd_echoed, hostfwd_payload.len());
    host_client.join().unwrap();
    share_srv.join().unwrap();

    // 7. Device reset (`STATUS = 0` -> `bridge.reset()`) and re-activation keeps networking live!
    drv.reset_and_activate();
    verify_dhcp_roundtrip(&mut drv, guest_mac, 0x2026_3d02);

    // 8. Drop device & bus -> BoundNetHelper observes EOF and exits cleanly, unlinking net-sup.sock.
    drop(drv);
    drop(mmio64);
    drop(ecam);
    drop(bus);
    drop(net_dev);
    helper_thread.join().unwrap().expect("BoundNetHelper exited cleanly on VirtioNetDevice drop");
    assert!(!sup_sock.exists(), "BoundNetHelper must unlink net-sup.sock on exit");
}
