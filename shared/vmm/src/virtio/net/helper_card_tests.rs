// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The card between a guest's driver on its PCI registers and a real net helper, whose network is one
//! socket of the test's.

use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use kosm_bus_host::{BoundNetHelper, NetConfig, NetHelperConfig};

use super::*;
use crate::gic::FakeIrqSink;
use crate::layout::{PCIE_MMIO64_BASE, RAM_BASE, host_page_size};
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::traits::MmioDevice;
use crate::virtio::pci::VirtioPciDevice;
use crate::virtio::queue::{VRING_DESC_F_INDIRECT, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
const RAM: usize = 1 << 20;
const RAM_END: u64 = RAM_BASE + RAM as u64;
const SIZE: u16 = 8;
const RINGS: [u64; 2] = [RAM_BASE, RAM_BASE + 0x4000];
const AVAIL: u64 = 0x1000;
const USED: u64 = 0x2000;
const BUFFERS: u64 = RAM_BASE + 0x1_0000;
const BUFFER: u64 = 0x1000;
const PATIENCE: Duration = Duration::from_secs(5);

const STATUS: u64 = 0x14;
const CONFIG: u64 = 0x3000;
const READY_FOR_FEATURES: u64 = 3;
const FEATURES_OK: u64 = 11;
const DRIVER_OK: u64 = 15;

struct Rig {
    lan: UnixDatagram,
    stop: kosm_bus_host::NetHelperStopHandle,
    helper: Option<JoinHandle<()>>,
    card: Arc<HelperNetCard>,
    mem: Arc<GuestMemory>,
    registers: Arc<dyn MmioDevice>,
    bar: u64,
    _folder: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let socket: PathBuf = folder.path().join("net.sock");
        let (tap, lan) = UnixDatagram::pair().unwrap();
        lan.set_read_timeout(Some(PATIENCE)).unwrap();
        let net = NetConfig { num_queues: 1, ..NetConfig::default() };
        let config = NetHelperConfig { socket_path: socket.clone(), net, bridge_interface: None };
        let helper = BoundNetHelper::bind_with_tap(config, tap.into()).unwrap();
        let stop = helper.stop_handle();
        let helper = Some(thread::spawn(move || helper.run().unwrap()));
        let card = Arc::new(HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap());
        card.start_worker().unwrap();

        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, RAM.next_multiple_of(host_page_size())).unwrap());
        let bdf = PciBdf::new(0, 1, 0);
        let device = VirtioPciDevice::new(bdf, card.clone(), mem.clone(), Arc::new(FakeIrqSink::new()));
        let bus = Arc::new(PciBus::new());
        bus.add_device(Arc::new(device)).unwrap();
        bus.ecam_device().write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let bar = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;
        let registers = bus.mmio64_device();
        Self { lan, stop, helper, card, mem, registers, bar, _folder: folder }
    }

    fn write(&self, at: u64, size: usize, value: u64) {
        self.registers.write(self.bar + at, size, value);
    }

    /// [`Self::driver_up`], and the card serves it: what reaches the helper before that isn't this driver's.
    fn driver_up_and_heard(&self) {
        self.driver_up();
        self.send(1, &[0; 60]);
        self.lan_hears(&[0; 60]);
        self.wait_used(TX_QUEUE, 1);
    }

    /// Resets the card and brings a driver up on empty rings.
    fn driver_up(&self) {
        self.write(STATUS, 1, 0);
        for ring in RINGS {
            self.mem.write_bytes(ring, &[0; 0x3000]).unwrap();
        }
        self.write(STATUS, 1, READY_FOR_FEATURES);
        self.write(0x08, 4, 1);
        self.write(0x0c, 4, 1);
        self.write(STATUS, 1, FEATURES_OK);
        for (queue, ring) in (0..).zip(RINGS) {
            self.write(0x16, 2, queue);
            self.write(0x18, 2, u64::from(SIZE));
            for (register, at) in [(0x20, ring), (0x28, ring + AVAIL), (0x30, ring + USED)] {
                self.write(register, 8, at);
            }
            self.write(0x1c, 2, 1);
        }
        self.write(STATUS, 1, DRIVER_OK);
    }

    fn describe(&self, table: u64, at: u16, (addr, len, flags, next): (u64, u32, u16, u16)) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        self.mem.write_bytes(table + 16 * u64::from(at), &raw).unwrap();
    }

    /// Makes the chain at `head` the ring's entry number `count`, and says so.
    fn offer(&self, queue: u16, count: u16, head: u16) {
        let ring = RINGS[usize::from(queue)] + AVAIL;
        let slot = u64::from((count - 1) % SIZE);
        self.mem.write_bytes(ring + 4 + 2 * slot, &head.to_le_bytes()).unwrap();
        self.offer_index(queue, count);
    }

    fn offer_index(&self, queue: u16, index: u16) {
        let ring = RINGS[usize::from(queue)] + AVAIL;
        self.mem.write_bytes(ring + 2, &index.to_le_bytes()).unwrap();
        self.write(0x1000 + 4 * u64::from(queue), 2, u64::from(queue));
    }

    /// Sends `frame` as the ring's entry number `count`.
    fn send(&self, count: u16, frame: &[u8]) {
        let mut buffer = vec![0u8; VIRTIO_NET_HDR_LEN];
        buffer.extend_from_slice(frame);
        self.mem.write_bytes(BUFFERS, &buffer).unwrap();
        self.describe(RINGS[1], 0, (BUFFERS, buffer.len() as u32, 0, 0));
        self.offer(TX_QUEUE, count, 0);
    }

    fn used(&self, queue: u16) -> u16 {
        let mut index = [0u8; 2];
        self.mem.read_bytes(RINGS[usize::from(queue)] + USED + 2, &mut index).unwrap();
        u16::from_le_bytes(index)
    }

    fn wait_used(&self, queue: u16, count: u16) {
        let end = Instant::now() + PATIENCE;
        while self.used(queue) != count {
            assert!(Instant::now() < end, "queue {queue} is at {} and not {count}", self.used(queue));
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn used_len(&self, queue: u16, count: u16) -> u32 {
        let slot = u64::from((count - 1) % SIZE);
        self.mem.read_u32_le(RINGS[usize::from(queue)] + USED + 4 + 8 * slot + 4).unwrap()
    }

    fn lan_hears(&self, frame: &[u8]) {
        let mut buffer = [0u8; 2048];
        let len = self.lan.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], frame);
    }

    fn link(&self) -> u64 {
        self.registers.read(self.bar + CONFIG + 6, 2)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(helper) = self.helper.take() {
            let _ = helper.join();
        }
    }
}

#[test]
fn frames_go_both_ways_whole_and_a_reset_card_works_again() {
    let rig = Rig::new();
    assert_eq!(rig.link(), 1);
    for round in 1..=3u8 {
        rig.driver_up();
        rig.send(1, &[round; 60]);
        rig.lan_hears(&[round; 60]);
        rig.wait_used(TX_QUEUE, 1);

        // Split so that the header and the frame both cross from one descriptor to the next.
        rig.describe(RINGS[0], 0, (BUFFERS, 5, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 3));
        rig.describe(RINGS[0], 3, (BUFFERS + BUFFER, 27, VRING_DESC_F_WRITE | VRING_DESC_F_NEXT, 1));
        rig.describe(RINGS[0], 1, (BUFFERS + 2 * BUFFER, 2000, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, 1, 0);
        let frame: Vec<u8> = (0..1514u32).map(|n| (n as u8) ^ round).collect();
        rig.lan.send(&frame).unwrap();
        rig.wait_used(RX_QUEUE, 1);
        assert_eq!(rig.used_len(RX_QUEUE, 1), 12 + 1514);
        let mut got = vec![0u8; 12 + 1514];
        rig.mem.read_bytes(BUFFERS, &mut got[..5]).unwrap();
        rig.mem.read_bytes(BUFFERS + BUFFER, &mut got[5..32]).unwrap();
        rig.mem.read_bytes(BUFFERS + 2 * BUFFER, &mut got[32..]).unwrap();
        assert_eq!(got[..12], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(got[12..], frame);
    }
}

#[test]
fn the_card_offers_nothing_the_helper_does_not_do() {
    let rig = Rig::new();
    let known = VIRTIO_COMMON_FEATURES | VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS;
    assert_eq!(rig.card.device_features(), known);
    let mut mac = [0u8; 6];
    rig.card.read_config(0, &mut mac);
    assert_eq!(mac, MAC);
    let mut beyond = [0xff; 4];
    rig.card.read_config(u64::MAX - 1, &mut beyond);
    assert_eq!(beyond, [0; 4]);
}

/// A frame bigger than the guest's buffer is lost as a whole, and the buffer is there for the next one.
#[test]
fn a_frame_is_never_cut_short_and_no_buffer_is_lost_with_it() {
    let rig = Rig::new();
    rig.driver_up_and_heard();
    rig.describe(RINGS[0], 0, (BUFFERS, 12 + 100, VRING_DESC_F_WRITE, 0));
    // Not for the card to write, so it's no room either.
    rig.describe(RINGS[0], 1, (BUFFERS + BUFFER, 4096, 0, 0));
    rig.offer(RX_QUEUE, 1, 0);
    rig.lan.send(&[1; 101]).unwrap();
    rig.lan.send(&[2; 100]).unwrap();
    rig.wait_used(RX_QUEUE, 1);
    assert_eq!(rig.used_len(RX_QUEUE, 1), 112);
    let mut first = [0u8; 1];
    rig.mem.read_bytes(BUFFERS + 12, &mut first).unwrap();
    assert_eq!(first, [2]);
}

#[test]
fn a_frame_waits_for_a_buffer_and_the_guest_is_not_asked_twice() {
    let rig = Rig::new();
    rig.driver_up_and_heard();
    for n in 1..=5u8 {
        rig.lan.send(&[n; 80]).unwrap();
    }
    thread::sleep(Duration::from_millis(20));
    for n in 0..5u16 {
        rig.describe(RINGS[0], n, (BUFFERS + BUFFER * u64::from(n), 2048, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, n + 1, n);
        rig.wait_used(RX_QUEUE, n + 1);
        let mut first = [0u8; 1];
        rig.mem.read_bytes(BUFFERS + BUFFER * u64::from(n) + 12, &mut first).unwrap();
        assert_eq!(u16::from(first[0]), n + 1);
    }
}

/// Buffers outside the guest's memory, frames of no length a frame has, and buffers the wrong way round
/// send nothing, and the card goes on with the next.
#[test]
fn a_chain_with_a_bad_buffer_is_answered_and_sends_nothing() {
    let rig = Rig::new();
    rig.driver_up();
    let bad = [
        (RAM_END - 20, 64, 0),
        (u64::MAX - 8, 64, 0),
        (BUFFERS, u32::MAX, 0),
        (BUFFERS, 0, 0),
        (BUFFERS, 12, 0),
        (BUFFERS, 12 + 13, 0),
        (BUFFERS, 64, VRING_DESC_F_WRITE),
    ];
    for (count, (addr, len, flags)) in (1..).zip(bad) {
        rig.describe(RINGS[1], 0, (addr, len, flags, 0));
        rig.offer(TX_QUEUE, count, 0);
        rig.wait_used(TX_QUEUE, count);
    }
    let next = bad.len() as u16 + 1;
    rig.send(next, &[9; 60]);
    rig.lan_hears(&[9; 60]);

    // The same for what the card would write.
    rig.describe(RINGS[0], 0, (RAM_END - 20, 2048, VRING_DESC_F_WRITE, 0));
    rig.offer(RX_QUEUE, 1, 0);
    rig.lan.send(&[1; 60]).unwrap();
    rig.wait_used(RX_QUEUE, 1);
    assert_eq!(rig.used_len(RX_QUEUE, 1), 0);
}

/// A ring that contradicts itself stops that queue, without a thread that spins on it, until a reset.
#[test]
fn a_broken_ring_stops_its_queue_until_the_card_is_reset() {
    let rig = Rig::new();
    let table = BUFFERS + 0x8000;
    type Breaks = fn(&Rig, u64);
    let ways: [(&str, Breaks); 7] = [
        ("a head outside the table", |rig, _| rig.offer(TX_QUEUE, 1, SIZE)),
        ("more entries than the ring has", |rig, _| rig.offer_index(TX_QUEUE, SIZE + 1)),
        ("a chain that never ends", |rig, _| {
            rig.describe(RINGS[1], 0, (BUFFERS, 64, VRING_DESC_F_NEXT, 0));
            rig.offer(TX_QUEUE, 1, 0);
        }),
        ("a next outside the table", |rig, _| {
            rig.describe(RINGS[1], 0, (BUFFERS, 64, VRING_DESC_F_NEXT, u16::MAX));
            rig.offer(TX_QUEUE, 1, 0);
        }),
        ("an indirect table that never ends", |rig, table| {
            rig.describe(table, 0, (BUFFERS, 0, VRING_DESC_F_NEXT, 0));
            rig.describe(RINGS[1], 0, (table, !15, VRING_DESC_F_INDIRECT, 0));
            rig.offer(TX_QUEUE, 1, 0);
        }),
        ("an indirect table outside memory", |rig, _| {
            rig.describe(RINGS[1], 0, (RAM_END, 32, VRING_DESC_F_INDIRECT, 0));
            rig.offer(TX_QUEUE, 1, 0);
        }),
        ("an indirect table in an indirect table", |rig, table| {
            rig.describe(table, 0, (table, 16, VRING_DESC_F_INDIRECT, 0));
            rig.describe(RINGS[1], 0, (table, 16, VRING_DESC_F_INDIRECT, 0));
            rig.offer(TX_QUEUE, 1, 0);
        }),
    ];
    for (what, break_it) in ways {
        rig.driver_up();
        break_it(&rig, table);
        thread::sleep(Duration::from_millis(10));
        let asleep = thread_time(&rig);
        thread::sleep(Duration::from_millis(100));
        assert!(thread_time(&rig) - asleep < 5, "{what}: the card's thread spins");
        assert_eq!(rig.used(TX_QUEUE), 0, "{what}");

        // Receiving goes on beside it, and a reset puts all of it right.
        rig.describe(RINGS[0], 0, (BUFFERS + BUFFER, 2048, VRING_DESC_F_WRITE, 0));
        rig.offer(RX_QUEUE, 1, 0);
        rig.lan.send(&[3; 60]).unwrap();
        rig.wait_used(RX_QUEUE, 1);
        rig.driver_up();
        rig.send(1, &[4; 60]);
        rig.lan_hears(&[4; 60]);
    }
}

/// Rings whose entries lie outside memory while their index doesn't are broken too, and no reason to spin.
#[test]
fn a_ring_that_leaves_memory_is_left_alone() {
    let rig = Rig::new();
    rig.driver_up();
    let mut mem_ring = Virtqueue::new(QUEUE_SIZE);
    mem_ring.ready = true;
    mem_ring.avail_ring = RAM_END - 4;
    rig.mem.write_bytes(RAM_END - 2, &1u16.to_le_bytes()).unwrap();
    let mut descs = Vec::new();
    assert_eq!(rig.card.shared.take_chain(&mut mem_ring, &rig.mem, &mut descs, "send"), None);
    assert!(!mem_ring.ready);
    mem_ring.ready = true;
    mem_ring.avail_ring = u64::MAX;
    assert_eq!(rig.card.shared.take_chain(&mut mem_ring, &rig.mem, &mut descs, "send"), None);
}

#[test]
fn a_helper_that_goes_takes_the_link_down_and_the_guest_can_still_reset() {
    let mut rig = Rig::new();
    rig.driver_up();
    rig.stop.stop();
    rig.helper.take().unwrap().join().unwrap();
    let end = Instant::now() + PATIENCE;
    while rig.link() != 0 {
        assert!(Instant::now() < end, "the link stays up");
        thread::sleep(Duration::from_millis(1));
    }
    // What is sent now goes nowhere, and the guest gets its buffers back.
    for count in 1..=3 {
        rig.send(count, &[1; 60]);
        rig.wait_used(TX_QUEUE, count);
    }
    rig.driver_up();
    rig.send(1, &[1; 60]);
    rig.wait_used(TX_QUEUE, 1);
    let before = thread_time(&rig);
    thread::sleep(Duration::from_millis(100));
    assert!(thread_time(&rig) - before < 5, "the card's thread spins on the helper's end");
}

/// A vCPU that resets the card, or sends by it, doesn't wait for a helper that says nothing.
#[test]
fn a_silent_helper_holds_up_no_vcpu() {
    use std::os::unix::net::UnixListener;

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("net.sock");
    // One that greets the card and then never speaks again.
    let mute = UnixListener::bind(&socket).unwrap();
    let greet = thread::spawn(move || {
        let (mut peer, _) = mute.accept().unwrap();
        let mut hello = [0u8; 32];
        peer.read_exact(&mut hello).unwrap();
        let mut reply = [0u8; 32];
        reply[..6].copy_from_slice(&hello[..6]);
        reply[6] = 1;
        reply[12] = 1;
        peer.write_all(&reply).unwrap();
        peer
    });
    let card = HelperNetCard::connect(folder.path(), &socket, MAC, 1500, false).unwrap();
    let _peer = greet.join().unwrap();
    card.start_worker().unwrap();
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap());
    let card = Arc::new(card);
    let device = VirtioPciDevice::new(PciBdf::new(0, 1, 0), card.clone(), mem, Arc::new(FakeIrqSink::new()));
    let begin = Instant::now();
    for _ in 0..20 {
        use crate::pci::bus::PciDevice;
        for status in [READY_FOR_FEATURES, DRIVER_OK, 0] {
            device.bar_write(4, STATUS, 1, status);
            device.bar_write(4, 0x1000, 2, 0);
        }
    }
    assert!(begin.elapsed() < Duration::from_millis(500), "{:?}", begin.elapsed());
}

/// Clock ticks the card's thread has run, as the kernel counts them.
fn thread_time(rig: &Rig) -> u64 {
    let thread = rig.card.thread.lock().unwrap();
    let id = std::os::unix::thread::JoinHandleExt::as_pthread_t(thread.as_ref().unwrap());
    let mut clock = 0;
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: the thread runs for as long as its handle is held here, and both outputs are the test's own.
    unsafe {
        assert_eq!(libc::pthread_getcpuclockid(id, &mut clock), 0);
        assert_eq!(libc::clock_gettime(clock, &mut time), 0);
    }
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}
