// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wire-level tests using real guest RAM. The guest side constructs its own
//! messages, page lists and packet descriptors independently of the bridge.

mod connection;
mod guest_buffers;

use super::proto::{le16, le32, le64};
use super::*;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use connection::check_resampled_offers;
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::{fs::File, io::Write, os::fd::AsRawFd};

const POST: u64 = 0x1000;
const SIGNAL: u64 = 0x2000;
const HANDLE: u32 = 0x1_0001;
const PFNS: [u64; 6] = [8, 24, 13, 17, 26, 19];
const TX: u64 = PFNS[0] << 12;
const RX: u64 = PFNS[3] << 12;
const DATA_SIZE: usize = 8192;

#[derive(Default)]
struct Synic {
    omit_topology: AtomicBool,
    replies: Mutex<VecDeque<Vec<u8>>>,
    events: Mutex<Vec<(u32, u16)>>,
    slot_busy: AtomicBool,
    single_slot: AtomicBool,
    eventfd_supported: AtomicBool,
    eventfd: Mutex<Option<(u32, RawFd)>>,
    #[cfg(target_os = "linux")]
    message_irq: Option<(File, File)>,
}

impl SynicBackend for Synic {
    fn num_vcpus(&self) -> Option<u32> {
        (!self.omit_topology.load(Ordering::Acquire)).then_some(2)
    }

    fn post_message(&self, vp: u32, sint: u8, ty: u32, bytes: &[u8]) -> Result<(), VmmError> {
        assert_eq!((vp, sint, ty), (1, 2, 1));
        assert!(bytes.len() <= 240);
        if self.slot_busy.load(Ordering::Acquire) {
            return Err(VmmError::Busy);
        }
        self.replies.lock().unwrap().push_back(bytes.to_vec());
        self.slot_busy.store(self.single_slot.load(Ordering::Acquire), Ordering::Release);
        #[cfg(target_os = "linux")]
        if let Some(mut irqfd) = self.message_irq.as_ref().map(|(irq, _)| irq) {
            irqfd.write_all(&1u64.to_ne_bytes())?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn eom_resample_fds(&self) -> Vec<(u32, RawFd)> {
        self.message_irq.iter().map(|(_, resample)| (1, resample.as_raw_fd())).collect()
    }

    fn signal_event_flag(&self, vp: u32, sint: u8, flag: u16) -> Result<(), VmmError> {
        assert_eq!(sint, 2);
        self.events.lock().unwrap().push((vp, flag));
        Ok(())
    }

    fn register_eventfd(&self, id: u32, fd: RawFd) -> Result<(), VmmError> {
        if !self.eventfd_supported.load(Ordering::Acquire) {
            return Err(VmmError::unsupported("no eventfd"));
        }
        assert!(self.eventfd.lock().unwrap().replace((id, fd)).is_none());
        Ok(())
    }

    fn unregister_eventfd(&self, id: u32, fd: RawFd) -> Result<(), VmmError> {
        assert_eq!(self.eventfd.lock().unwrap().take(), Some((id, fd)));
        Ok(())
    }

    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        if update.msr == HV_X64_MSR_EOM {
            self.slot_busy.store(false, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct Device {
    handle: Mutex<Option<VmbusChannelHandle>>,
    notifications: Mutex<usize>,
    notified: std::sync::Condvar,
    closes: Mutex<usize>,
    fail_open: AtomicBool,
}

impl VmbusDevice for Device {
    fn name(&self) -> &'static str {
        "test"
    }

    fn config(&self) -> VmbusChannelConfig {
        VmbusChannelConfig {
            class_id: VmbusGuid([0xab; 16]),
            instance_id: VmbusGuid([0xcd; 16]),
            channel_flags: 0x10,
            mmio_size_mb: 123,
            user_data: [42; 120],
            subchannel_count: 0,
            monitor_allocated: false,
        }
    }

    fn on_open(&self, channel: VmbusChannelHandle, data: &[u8; 120]) -> Result<(), VmmError> {
        assert_eq!(data, &[0x5a; 120]);
        *self.handle.lock().unwrap() = Some(channel);
        if self.fail_open.load(Ordering::Acquire) { Err(VmmError::NoResources) } else { Ok(()) }
    }

    fn on_close(&self) {
        *self.closes.lock().unwrap() += 1;
    }

    fn on_notify(&self, channel: &VmbusChannelHandle) {
        assert!(channel.is_open());
        *self.notifications.lock().unwrap() += 1;
        self.notified.notify_all();
    }
}

struct Guest {
    bridge: Arc<VmbusBridge>,
    mem: Arc<GuestMemory>,
    synic: Arc<Synic>,
    device: Arc<Device>,
}

fn message(kind: u32, words: &[u32]) -> Vec<u8> {
    [kind, 0].into_iter().chain(words.iter().copied()).flat_map(u32::to_le_bytes).collect()
}

fn contact(version: u32, sint: u32) -> Vec<u8> {
    message(14, &[version, 1, sint, 0, 0x3000, 0, 0x4000, 0])
}

fn header(pages: &[u64], first: usize) -> Vec<u8> {
    let len = (8 + 8 * pages.len()) as u32;
    let mut msg = message(8, &[1, HANDLE, (1 << 16) | len, 4096 * pages.len() as u32, 0]);
    for page in &pages[..first] {
        msg.extend(page.to_le_bytes());
    }
    msg
}

fn open(split: u32, target: u32) -> Vec<u8> {
    let mut msg = message(5, &[1, 99, HANDLE, target, split]);
    msg.extend([0x5a; 120]);
    msg
}

impl Guest {
    fn new() -> Self {
        let mem = Arc::new(GuestMemory::new_shm(0, 2 << 20).unwrap());
        let synic = Arc::new(Synic::default());
        let bridge = VmbusBridge::new(mem.clone(), synic.clone(), 7, 768 << 30, 16 << 30).unwrap();
        let device = Arc::new(Device::default());
        assert_eq!(bridge.register_device(device.clone()), Ok(1));
        assert_eq!(bridge.irq(), 7);
        assert_eq!(bridge.mmio_window(), (768 << 30, 16 << 30));
        assert!(bridge.bus.lock().unwrap().worker.is_none());
        Self { bridge, mem, synic, device }
    }

    fn hypercall(&self, input: u64, arg: u64) -> u16 {
        self.bridge.on_hypercall(HypercallInfo {
            vcpu_idx: 0,
            input,
            params: [arg, 0],
            longmode: true,
            signal_event_inlined: false,
        }) as u16
    }

    fn post_on(&self, connection: u32, msg: &[u8]) -> u16 {
        let mut post = message(connection, &[1, msg.len() as u32]);
        post.extend(msg);
        self.mem.write_bytes(POST, &post).unwrap();
        self.hypercall(0x5c, POST)
    }

    fn post(&self, msg: &[u8]) {
        assert_eq!(self.post_on(1, msg), HV_STATUS_SUCCESS, "message {msg:?}");
    }

    fn reply(&self, kind: u32) -> Vec<u8> {
        let reply = self.synic.replies.lock().unwrap().pop_front().expect("expected reply");
        assert_eq!(le32(&reply, 0), kind);
        reply
    }

    fn no_replies(&self) {
        assert!(self.synic.replies.lock().unwrap().is_empty());
    }

    fn connect(&self, version: u32) {
        let conn = if version >= 0x50000 { 4 } else { 1 };
        let sint = if version >= 0x50000 { 2 } else { 0x5000 };
        assert_eq!(self.post_on(conn, &contact(version, sint)), 0);
        let response = self.reply(15);
        assert_eq!(&response[8..10], &[1, 0]);
        assert_eq!(response, message(15, &[1, conn]));
        assert_eq!(self.post_on(conn, &message(3, &[])), 0);
        let offer = self.reply(1);
        assert_eq!(offer.len(), 196);
        assert_eq!(&offer[8..24], &[0xab; 16]);
        assert_eq!(&offer[24..40], &[0xcd; 16]);
        assert_eq!(le16(&offer, 56), 0x10);
        assert_eq!(le16(&offer, 58), 123);
        assert_eq!(&offer[60..180], &[42; 120]);
        assert_eq!(le32(&offer, 184), 1);
        assert_eq!(&offer[188..192], &[0, 0, 1, 0]);
        assert_eq!(le32(&offer, 192), 1);
        assert_eq!(self.reply(4), message(4, &[]));
        self.no_replies();
    }

    fn establish(&self) {
        self.post(&header(&PFNS, 2));
        self.no_replies();
        for (i, pages) in PFNS[2..].as_chunks::<2>().0.iter().enumerate() {
            let mut msg = message(9, &[i as u32, HANDLE]);
            for page in pages {
                msg.extend(page.to_le_bytes());
            }
            self.post(&msg);
        }
        assert_eq!(self.reply(10), message(10, &[1, HANDLE, 0]));
        self.no_replies();
    }

    fn opened(&self, version: u32) -> VmbusChannelHandle {
        self.connect(version);
        self.establish();
        self.post(&open(3, 0));
        assert_eq!(self.reply(6), message(6, &[1, 99, 0]));
        let channel = self.device.handle.lock().unwrap().clone().unwrap();
        assert_eq!((channel.channel_id(), channel.connection_id(), channel.open_id()), (1, 1, 99));
        assert!(channel.is_open());
        assert_eq!(self.mem.read_u32_le(TX + 64), Some(1));
        assert_eq!(self.mem.read_u32_le(RX + 64), Some(1));
        channel
    }

    fn eom(&self) {
        self.bridge.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_EOM, vcpu_idx: 1, ..Default::default() });
    }

    fn tx(&self, start: usize, packet: &[u8]) {
        for (i, &byte) in packet.iter().enumerate() {
            let pos = (start + i) % DATA_SIZE;
            let gpa = PFNS[1 + pos / 4096] * 4096 + (pos % 4096) as u64;
            self.mem.write_bytes(gpa, &[byte]).unwrap();
        }
        self.mem.write_u32_le(TX + 4, start as u32).unwrap();
        self.mem.write_u32_le(TX, ((start + packet.len()) % DATA_SIZE) as u32).unwrap();
    }

    fn rx(&self, start: usize, len: usize) -> Vec<u8> {
        (start..start + len)
            .map(|pos| {
                let pos = pos % DATA_SIZE;
                let mut byte = [0];
                self.mem.read_bytes(PFNS[4 + pos / 4096] * 4096 + (pos % 4096) as u64, &mut byte).unwrap();
                byte[0]
            })
            .collect()
    }
}

fn packet(kind: u16, extra: &[u8], payload: &[u8], id: u64, start: usize) -> Vec<u8> {
    let header = 16 + extra.len();
    let len = (header + payload.len()).next_multiple_of(8);
    let mut data = Vec::new();
    for field in [kind, (header / 8) as u16, (len / 8) as u16, 0] {
        data.extend(field.to_le_bytes());
    }
    data.extend(id.to_le_bytes());
    data.extend(extra);
    data.extend(payload);
    data.resize(len, 0);
    data.extend(((start as u64) << 32).to_le_bytes());
    data
}

#[test]
fn lifecycle_and_bidirectional_ring_traffic() {
    for version in [0x50003, 0x40000] {
        let g = Guest::new();
        let channel = g.opened(version);
        assert!(channel.try_recv_packet().unwrap().is_none());
        channel.set_host_interrupt_mask(true);
        assert_eq!(g.mem.read_u32_le(TX + 8), Some(1));
        channel.set_host_interrupt_mask(false);
        assert_eq!(g.mem.read_u32_le(TX + 8), Some(0));

        let id = 0x1234_5678_9abc_def0;
        for (start, ty) in [(4088, 6), (8184, 11)] {
            let mut buf = packet(ty, &[], b"request!", id, start);
            buf[6] = 1;
            g.tx(start, &buf);
            let received = channel.try_recv_packet().unwrap().unwrap();
            assert_eq!(received.kind as u16, ty);
            assert_eq!(received.flags, 1);
            assert_eq!(received.transaction_id, id);
            assert_eq!(received.payload, b"request!");
            assert!(received.ranges.is_empty());
            assert_eq!(g.mem.read_u32_le(TX + 4), Some(((start + 32) % DATA_SIZE) as u32));
        }

        let mut direct = Vec::new();
        direct.extend(0u32.to_le_bytes());
        direct.extend(2u32.to_le_bytes());
        for (len, offset, pfn) in [(100u32, 15u32, 0x32u64), (4096, 0, 0x31)] {
            direct.extend(len.to_le_bytes());
            direct.extend(offset.to_le_bytes());
            direct.extend(pfn.to_le_bytes());
        }
        g.tx(8168, &packet(9, &direct, b"metadata", id, 8168));
        g.mem.write_u32_le(TX + 12, 8176).unwrap();
        let received = channel.try_recv_packet().unwrap().unwrap();
        assert_eq!(received.kind, VmbusPacketKind::GpaDirect);
        assert_eq!(received.payload, b"metadata");
        assert_eq!(
            received.ranges,
            [GpaRange { base: 0x3200f, len: 100 }, GpaRange { base: 0x31000, len: 4096 }]
        );
        assert_eq!(*g.synic.events.lock().unwrap(), [(0, 1)]);

        for (start, ty) in [(4088, 6), (8184, 11)] {
            g.mem.write_u32_le(RX, start).unwrap();
            g.mem.write_u32_le(RX + 4, start).unwrap();
            if ty == 6 {
                assert!(channel.send_inband(b"hello", id, false).unwrap());
            } else {
                assert!(channel.send_completion(b"hello", id).unwrap());
            }
            assert_eq!(g.rx(start as usize, 32), packet(ty, &[], b"hello", id, start as usize));
            assert_eq!(g.mem.read_u32_le(RX), Some((start + 32) % 8192));
        }
        assert_eq!(*g.synic.events.lock().unwrap(), [(0, 1), (0, 1), (0, 1)]);
        assert!(channel.send_completion(&[], id).unwrap());
        assert_eq!(g.synic.events.lock().unwrap().len(), 3);

        g.post(&message(7, &[1]));
        assert!(!channel.is_open() && !channel.can_send(4));
        assert!(channel.send_inband(&[], 0, false).is_err());
        assert!(channel.try_recv_packet().is_err());
        assert_eq!(*g.device.closes.lock().unwrap(), 1);
        g.post(&message(11, &[1, HANDLE]));
        assert_eq!(g.reply(12), message(12, &[HANDLE]));
        g.post(&open(3, 0));
        assert_ne!(le32(&g.reply(6), 16), 0);
        g.post(&message(16, &[]));
        assert_eq!(g.reply(17), message(17, &[]));
        assert_eq!(g.post_on(1, &message(3, &[])), HV_STATUS_INVALID_CONNECTION_ID);
        g.no_replies();
    }
}

#[test]
fn modify_channel_retargets_from_4_1_and_replies_only_from_5_3() {
    for version in [0x30000, 0x40000, 0x40001, 0x50000, 0x50001, 0x50002, 0x50003] {
        let g = Guest::new();
        let channel = g.opened(version);
        let result = g.post_on(1, &message(22, &[1, 1]));
        if version < 0x40001 {
            assert_eq!(result, HV_STATUS_INVALID_PARAMETER);
        } else {
            assert_eq!(result, HV_STATUS_SUCCESS);
            if version == 0x50003 {
                assert_eq!(g.reply(24), message(24, &[1, 0]));
            }
            g.post(&message(22, &[1, 2])); // invalid VP leaves the previous target intact
            if version == 0x50003 {
                assert_eq!(g.reply(24), message(24, &[1, 1]));
            }
        }
        g.no_replies();
        channel.notify_guest().unwrap();
        assert_eq!(*g.synic.events.lock().unwrap(), [(u32::from(version >= 0x40001), 1)]);
    }
}

#[test]
fn guid_rejects_non_ascii_before_slicing_byte_pairs() {
    for s in ["9527e630-d0ae-497b-aé0-e80ab0175caf", "9527e630-d0ae-497b-adce-0中b0175caf"] {
        assert!(matches!(VmbusGuid::parse(s), Err(VmmError::BadArgument(_))));
    }
    assert_eq!(VmbusGuid::parse("9527e630-d0ae-497b-adce-e80ab0175caf"), Ok(HV_TIMESYNC_CLASS_GUID));
}

#[test]
fn full_ring_pending_send_recovery_mask_and_padding() {
    let g = Guest::new();
    let channel = g.opened(0x50003);
    assert!(!channel.can_send(usize::MAX));
    assert!(channel.can_send(8160));
    assert!(!channel.can_send(8161));
    for len in [8161, 524288] {
        assert_eq!(
            channel.send_inband(&vec![0; len], 5, true),
            Err(VmmError::bad_argument("VMBus packet exceeds ring buffer capacity"))
        );
    }
    assert_eq!(g.mem.read_u32_le(RX + 12), Some(0));
    assert!(channel.send_inband(&[0xcc; 8160], 5, true).unwrap());
    assert_eq!(g.mem.read_u32_le(RX), Some(8184));
    assert_eq!(le16(&g.rx(0, 16), 6), 1);
    assert_eq!(channel.send_completion(b"a", 6), Ok(false));
    assert!(!channel.can_send(1));
    assert_eq!(g.mem.read_u32_le(RX + 12), Some(32));
    assert_eq!(g.mem.read_u32_le(RX), Some(8184));
    g.mem.write_u32_le(RX + 4, 8184).unwrap();
    assert!(channel.send_completion(b"a", 6).unwrap());
    assert_eq!(g.mem.read_u32_le(RX + 12), Some(0));
    assert_eq!(g.mem.read_u32_le(RX), Some(24));
    let bytes = g.rx(8184, 32);
    assert_eq!(&bytes[16..24], b"a\0\0\0\0\0\0\0");
    assert_eq!(le64(&bytes, 24), 8184u64 << 32);
    assert_eq!(g.synic.events.lock().unwrap().len(), 2);

    g.mem.write_u32_le(RX + 4, 24).unwrap();
    g.mem.write_u32_le(RX + 8, 1).unwrap();
    assert!(channel.send_inband(&[], 0, false).unwrap());
    assert_eq!(g.synic.events.lock().unwrap().len(), 2);
    channel.notify_guest().unwrap();
    assert_eq!(g.synic.events.lock().unwrap().len(), 3);
}

#[test]
fn corrupt_indices_and_descriptors_do_not_advance_the_consumer() {
    let g = Guest::new();
    let channel = g.opened(0x40000);
    for value in [7, 8192, u32::MAX] {
        for field in [0, 4] {
            g.mem.write_u32_le(TX + field, value).unwrap();
            assert!(matches!(channel.try_recv_packet(), Err(VmmError::BadArgument(_))));
            g.mem.write_u32_le(TX + field, 0).unwrap();
            g.mem.write_u32_le(RX + field, value).unwrap();
            assert!(matches!(channel.send_inband(b"x", 1, false), Err(VmmError::BadArgument(_))));
            assert!(!channel.can_send(1));
            g.mem.write_u32_le(RX + field, 0).unwrap();
        }
    }
    let valid = packet(6, &[], b"test", 0, 0);
    for (field, value) in [(0, 99u16), (2, 1), (2, 4), (4, 1), (4, 4), (4, u16::MAX)] {
        let mut bad = valid.clone();
        bad[field..field + 2].copy_from_slice(&value.to_le_bytes());
        g.tx(0, &bad);
        assert!(matches!(channel.try_recv_packet(), Err(VmmError::BadArgument(_))));
        assert_eq!(g.mem.read_u32_le(TX + 4), Some(0));
    }
    g.tx(0, &valid[..24]); // no footer
    assert!(channel.try_recv_packet().is_err());
    for (count, offset, pfn) in [(257u32, 0u32, 2u64), (2, 0, 2), (1, 4096, 2), (1, 7, u64::MAX)] {
        let mut direct = [0; 24];
        direct[4..8].copy_from_slice(&count.to_le_bytes());
        direct[8..12].copy_from_slice(&100u32.to_le_bytes());
        direct[12..16].copy_from_slice(&offset.to_le_bytes());
        direct[16..].copy_from_slice(&pfn.to_le_bytes());
        g.tx(0, &packet(9, &direct, &[], 0, 0));
        assert!(channel.try_recv_packet().is_err());
        assert_eq!(g.mem.read_u32_le(TX + 4), Some(0));
    }
    g.tx(0, &valid);
    assert!(channel.try_recv_packet().unwrap().is_some());
}

#[test]
fn concurrent_control_exclusion_never_reports_a_committed_packet_as_failed() {
    let g = Guest::new();
    let channel = g.opened(VMBUS_VERSION_WIN10_V5_3);
    let incoming = packet(6, &[], b"test", 0, 0);
    g.tx(0, &incoming);
    g.mem.write_u32_le(TX + 12, DATA_SIZE as u32 - 1).unwrap();
    let start = std::sync::Barrier::new(2);
    let (mut sent, mut received) = (0, 0);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..2048 {
                for page in [TX, RX] {
                    g.mem.set_smm_dma_exclusions(false, Some((page, 4096)));
                    g.mem.drain_inflight_dma();
                }
            }
            g.mem.set_smm_dma_exclusions(false, None);
        });
        start.wait();
        for _ in 0..256 {
            match channel.try_recv_packet() {
                Ok(Some(_)) => received += incoming.len(),
                Ok(None) | Err(VmmError::Denied) => {}
                other => panic!("unexpected recv result {other:?}"),
            }
            match channel.send_completion(&[], 0) {
                Ok(true) => sent += 24,
                Err(VmmError::Denied) => {}
                other => panic!("unexpected send result {other:?}"),
            }
        }
    });
    assert_eq!(g.mem.read_u32_le(TX + 4), Some(received as u32));
    assert_eq!(g.mem.read_u32_le(RX), Some(sent));
}

#[test]
fn slow_inlined_signal_event_dispatches_without_dereferencing_the_connection_id() {
    let g = Guest::new();
    let _channel = g.opened(0x50003);
    assert!(g.synic.eventfd.lock().unwrap().is_none());
    let signal = HypercallInfo {
        input: u64::from(HVCALL_SIGNAL_EVENT),
        params: [(17 << 32) | 1, 0],
        signal_event_inlined: true,
        ..Default::default()
    };
    assert_eq!(g.bridge.on_hypercall(signal), u64::from(HV_STATUS_SUCCESS));
    assert_eq!(
        g.bridge.on_hypercall(HypercallInfo { params: [(2048 << 32) | 1, 0], ..signal }),
        u64::from(HV_STATUS_INVALID_PARAMETER)
    );
    assert_eq!(*g.device.notifications.lock().unwrap(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn eventfd_worker_drains_counter_reopens_and_joins() {
    use std::time::Duration;

    let g = Guest::new();
    g.synic.eventfd_supported.store(true, Ordering::Release);
    let first = g.opened(0x50003);
    g.bridge.start_workers().unwrap(); // also pick up pre-existing channels
    g.bridge.start_workers().unwrap();
    for i in 1..=2 {
        let (id, fd) = g.synic.eventfd.lock().unwrap().unwrap();
        assert_eq!(id, 1);
        let count = 9u64.to_ne_bytes();
        // SAFETY: fd is borrowed while the binding remains open and count has eight bytes.
        assert_eq!(unsafe { libc::write(fd, count.as_ptr().cast(), 8) }, 8);
        let (n, _) = g
            .device
            .notified
            .wait_timeout_while(g.device.notifications.lock().unwrap(), Duration::from_secs(2), |n| *n < i)
            .unwrap();
        assert_eq!(*n, i);
        drop(n);
        if i == 1 {
            g.post(&message(7, &[1]));
            assert!(!first.is_open());
            assert!(g.synic.eventfd.lock().unwrap().is_none());
            g.device.fail_open.store(true, Ordering::Release);
            g.post(&open(3, 0));
            assert_ne!(le32(&g.reply(6), 16), 0);
            assert!(g.synic.eventfd.lock().unwrap().is_none());
            g.device.fail_open.store(false, Ordering::Release);
            g.post(&open(3, 0));
            assert_eq!(le32(&g.reply(6), 16), 0);
        }
    }
    assert_eq!(g.hypercall(0x1005d, 1), 0);
    assert_eq!(*g.device.notifications.lock().unwrap(), 3);
    g.bridge.shutdown();
    assert!(g.synic.eventfd.lock().unwrap().is_none());
    assert_eq!(Arc::strong_count(&g.bridge.bus), 1);
    assert!(g.bridge.bus.lock().unwrap().worker.is_none());
    assert!(!g.device.handle.lock().unwrap().as_ref().unwrap().is_open());
}

#[test]
fn timesync_negotiates_over_gpadl_and_targets_observed_vps() {
    struct Clock;
    impl crate::hypervisor::VmClock for Clock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            Ok(0)
        }
        fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
            Ok(())
        }
        fn clock_offset(&self) -> u64 {
            7200
        }
    }

    let g = Guest::new();
    let timesync = HvTimeSync::new(Arc::new(Clock), Arc::new(|| false));
    assert_eq!(g.bridge.register_device(timesync.clone()), Ok(2));
    g.synic.omit_topology.store(true, Ordering::Release);
    // An untrusted contact requesting VP 1 cannot increase the VP limit.
    assert_eq!(g.post_on(4, &contact(0x50003, 2)), HV_STATUS_INVALID_PARAMETER);
    g.bridge.on_synic_msr(SynicMsrUpdate { msr: HV_X64_MSR_SIMP, vcpu_idx: 1, ..Default::default() });
    assert_eq!(g.post_on(4, &contact(0x50003, 2)), 0);
    g.reply(15);
    g.post(&message(3, &[]));
    g.reply(1);
    let offer = g.reply(1);
    assert_eq!(&offer[8..24], HV_TIMESYNC_CLASS_GUID.as_bytes());
    assert_eq!(&offer[24..40], HV_TIMESYNC_INSTANCE_GUID.as_bytes());
    assert_eq!(le16(&offer, 56), 0x11); // device interface + named pipe on the wire
    assert_eq!(le32(&offer, 60), 4);
    assert_eq!(le32(&offer, 192), 2);
    g.reply(4);

    let mut list = header(&PFNS, 6);
    list[8] = 2;
    list.extend([0; 4]); // rounded-up POST_MESSAGE payload
    g.post(&list);
    assert_eq!(g.reply(10), message(10, &[2, HANDLE, 0]));
    let mut request = open(3, 0);
    request[8] = 2;
    g.post(&request);
    assert_eq!(g.reply(6), message(6, &[2, 99, 0]));
    g.post(&message(22, &[2, 2]));
    assert_eq!(g.reply(24), message(24, &[2, 1]));
    g.post(&message(22, &[2, 1]));
    assert_eq!(g.reply(24), message(24, &[2, 0]));

    let mut negotiate = vec![0; 32];
    negotiate[0] = 1;
    negotiate[4] = 40;
    negotiate[18] = 16;
    negotiate[24] = 55;
    negotiate[25] = 3;
    negotiate.extend([1, 0, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0]);
    g.tx(0, &packet(6, &[], &negotiate, 0xfe, 0));
    assert_eq!(g.hypercall(0x1005d, 2), 0);
    assert_eq!(g.mem.read_u32_le(TX + 4), Some(72));
    assert_eq!(g.mem.read_u32_le(RX), Some(152));
    let reply = g.rx(0, 72);
    assert_eq!(le64(&reply, 8), 0xfe);
    assert_eq!(&reply[40..42], &[55, 3]);
    assert_eq!(&reply[48..64], &negotiate[32..]);
    let sample = g.rx(72, 80);
    assert_eq!(le16(&sample, 16 + 12), 2);
    assert_eq!(le64(&sample, 16 + 32 + 8), 72);
    assert_eq!(sample[16 + 32 + 16], 1);
    assert_eq!(*g.synic.events.lock().unwrap(), [(1, 2)]);
    g.bridge.shutdown();
    timesync.shutdown();
}
