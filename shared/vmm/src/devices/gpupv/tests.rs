// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::devices::vmbus::{
    GpaRange, InMemoryVmbusChannel, VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE, VmbusDevice, VmbusPacket,
    VmbusPacketKind,
};
use crate::error::VmmError;
use crate::hypervisor::kvm::SlotTable;
use crate::mem::FakeStage2Mapper;
use crate::os::{create_guest_ram_fd, host_page_size};
use crate::traits::Stage2Mapper;
use guesthouse_transport::{FrameFlags, FrameHeader, FrameKind, split_ranges};
use std::any::Any;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

mod files;
mod window;

use files::{window_frame, with_files};

mod at_rest;

// FakeStage2Mapper enforces the ARM 40-bit IPA limit, below the production window.
const BASE: u64 = 0x1_0000_0000;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Every open and reset asks the daemon to answer resets.
const ASKS: u16 = 0x200;

fn memfd(size: usize, offset: usize, value: u8) -> OwnedFd {
    let file = File::from(create_guest_ram_fd(size).unwrap());
    file.write_all_at(&[value], offset as u64).unwrap();
    file.into()
}

fn unsealed_memfd(size: usize) -> OwnedFd {
    // SAFETY: The name is NUL terminated. File takes the newly created descriptor.
    let raw =
        unsafe { libc::memfd_create(c"gpupv-test".as_ptr(), libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC) };
    assert!(raw >= 0);
    let file = unsafe { File::from_raw_fd(raw) };
    file.set_len(size as u64).unwrap();
    file.into()
}

fn window() -> (Arc<GpupvIomemWindow>, Arc<FakeStage2Mapper>) {
    let page = host_page_size();
    let mapper = Arc::new(FakeStage2Mapper::new());
    let fd = memfd(3 * page, page, 0x42);
    let window = GpupvIomemWindow::from_sealed_memfd(fd, BASE, 3 * page, mapper.clone()).unwrap();
    (window, mapper)
}

fn mapped_byte(mapper: &FakeStage2Mapper, gpa: u64) -> u8 {
    let (ptr, base, _, _) = mapper
        .mappings()
        .into_iter()
        .find(|&(_, base, size, _)| (base..base + size as u64).contains(&gpa))
        .unwrap();
    // SAFETY: Tests retain the window and synchronize with the worker before inspecting a live slot.
    unsafe { ((ptr + (gpa - base) as usize) as *const u8).read_volatile() }
}

fn frame(kind: FrameKind, flags: u16, transaction: u64, payload: &[u8]) -> Vec<u8> {
    let header =
        FrameHeader { payload_len: payload.len() as u32, kind, flags: FrameFlags(flags), transaction };
    [&header.encode()[..], payload].concat()
}

fn read_frame(mut socket: &UnixStream) -> (FrameHeader, Vec<u8>) {
    let mut bytes = [0; GPUPV_FRAME_HEADER_SIZE];
    socket.read_exact(&mut bytes).unwrap();
    let header = FrameHeader::parse(&bytes);
    assert!(header.payload_len <= 4 << 20);
    let mut payload = vec![0; header.payload_len as usize];
    socket.read_exact(&mut payload).unwrap();
    (header, payload)
}

fn assert_event(socket: &UnixStream, kind: FrameKind, flags: u16, bytes: &[u8]) {
    let (header, payload) = read_frame(socket);
    assert_eq!(
        header,
        FrameHeader { kind, payload_len: bytes.len() as u32, transaction: 0, flags: FrameFlags(flags) }
    );
    assert_eq!(payload, bytes);
}

fn assert_reset(socket: &UnixStream, number: u64) {
    let wanted =
        FrameHeader { kind: FrameKind::Reset, payload_len: 0, transaction: number, flags: FrameFlags(ASKS) };
    assert_eq!(read_frame(socket).0, wanted);
}

fn packet(kind: VmbusPacketKind, flags: u16, transaction_id: u64, payload: &[u8]) -> VmbusPacket {
    VmbusPacket { kind, flags, transaction_id, ranges: vec![], payload: payload.to_vec() }
}

struct Bridge {
    device: Arc<GpupvChannelDevice>,
    guest: Arc<InMemoryVmbusChannel>,
    daemon: UnixStream,
}

impl Bridge {
    fn open(capacity: usize, window: Option<Arc<GpupvIomemWindow>>) -> Self {
        let (stream, daemon) = UnixStream::pair().unwrap();
        daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
        daemon.set_write_timeout(Some(TIMEOUT)).unwrap();
        let config = GpupvChannelConfig::vgpu("vgpu.sock".into());
        let flags = if window.is_some() { ASKS | 0x100 } else { ASKS };
        let device = GpupvChannelDevice::from_stream_deferred(stream, config, window).unwrap();
        assert_eq!(device.name(), "gpupv-vgpu");
        assert_eq!(device.config().class_id, GPUPV_VGPU_CLASS_GUID);
        assert_eq!(device.config().instance_id, GPUPV_VGPU_INSTANCE_GUID);
        assert_eq!(device.config().mmio_size_mb, 0);
        let guest = InMemoryVmbusChannel::new(1, capacity);
        device.start_worker().unwrap();
        device.on_open(guest.handle(), &[0; 120]).unwrap();
        assert_event(&daemon, FrameKind::ChannelOpened, flags, &[]);
        Self { device, guest, daemon }
    }

    fn notify(&self) {
        self.device.on_notify(&self.guest.handle());
    }

    fn request(&self, tx: u64) -> u64 {
        self.guest.push_from_guest(packet(VmbusPacketKind::Inband, wire::NEED_COMP, tx, b"request"));
        self.notify();
        let (header, _) = read_frame(&self.daemon);
        assert_eq!(header.kind, FrameKind::Inband);
        assert_ne!(header.transaction, 0);
        assert!(header.flags.wants_completion());
        header.transaction
    }

    fn receive(&self) -> VmbusPacket {
        let start = Instant::now();
        loop {
            if let Some(packet) = self.guest.pop_to_guest() {
                return packet;
            }
            assert!(start.elapsed() < TIMEOUT, "guest did not receive a packet");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_closed(&self) {
        assert_eq!((&self.daemon).read(&mut [0]).unwrap(), 0);
        self.device.shutdown();
        assert!(self.device.start_worker().is_err());
    }
}

#[test]
fn deferred_global_connection_and_lifecycle_order() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("global.sock");
    let mut cfg = GpupvChannelConfig::global(path.clone());
    cfg.connect_timeout = Duration::ZERO;
    assert!(
        matches!(GpupvChannelDevice::connect_deferred(cfg.clone(), None), Err(e) if e.kind() == io::ErrorKind::NotFound)
    );
    cfg.connect_timeout = TIMEOUT;
    let listener = thread::spawn(move || {
        thread::sleep(Duration::from_millis(10));
        UnixListener::bind(path).unwrap()
    });
    let device = GpupvChannelDevice::connect_deferred(cfg, None).unwrap();
    let (mut daemon, _) = listener.join().unwrap().accept().unwrap();
    assert_eq!(device.name(), "gpupv-global");
    let offer = device.config();
    assert_eq!(offer.class_id, GPUPV_GLOBAL_CLASS_GUID);
    assert_eq!(offer.instance_id, GPUPV_GLOBAL_INSTANCE_GUID);
    assert_eq!(offer.channel_flags, VMBUS_CHANNEL_ENUMERATE_DEVICE_INTERFACE);
    assert_eq!(offer.mmio_size_mb, 8192);
    let guest = InMemoryVmbusChannel::new(2, 4096);
    device.on_open(guest.handle(), &[0; 120]).unwrap();
    daemon.set_nonblocking(true).unwrap();
    assert_eq!(daemon.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    daemon.set_nonblocking(false).unwrap();
    daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
    device.start_worker().unwrap();
    device.start_worker().unwrap();
    assert_event(&daemon, FrameKind::ChannelOpened, ASKS, &[]);
    device.on_close();
    device.on_reset();
    assert_event(&daemon, FrameKind::ChannelClosed, 0, &[]);
    assert_reset(&daemon, 1);
    device.shutdown();
    device.shutdown();
    assert_eq!(daemon.read(&mut [0]).unwrap(), 0);
    assert!(device.on_open(guest.handle(), &[0; 120]).is_err());
}

fn saturated_channel() -> (Arc<GpupvChannelDevice>, UnixStream, usize) {
    let (mut writer, daemon) = UnixStream::pair().unwrap();
    daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
    let cfg = GpupvChannelConfig::vgpu("vgpu.sock".into());
    let device = GpupvChannelDevice::from_stream_deferred(writer.try_clone().unwrap(), cfg, None).unwrap();
    let guest = InMemoryVmbusChannel::new(1, 1024);
    device.start_worker().unwrap();
    device.on_open(guest.handle(), &[0; 120]).unwrap();
    assert_event(&daemon, FrameKind::ChannelOpened, ASKS, &[]);

    // The duplicate shares the relay's nonblocking send buffer.
    let mut filled = 0;
    loop {
        match writer.write(&[0x5a; 16384]) {
            Ok(0) => panic!("socket closed while filling the send buffer"),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("filling socket: {err}"),
        }
    }
    assert!(filled > 0);
    (device, daemon, filled)
}

#[test]
fn shutdown_flushes_channel_closed_when_the_daemon_resumes_reading() {
    let (device, mut daemon, filled) = saturated_channel();
    let reader = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        let mut bytes = vec![0; filled];
        daemon.read_exact(&mut bytes).unwrap();
        assert!(bytes.iter().all(|&b| b == 0x5a));
        assert_event(&daemon, FrameKind::ChannelClosed, 0, &[]);
        assert_eq!(daemon.read(&mut [0]).unwrap(), 0);
    });
    device.on_close();
    device.shutdown();
    reader.join().unwrap();
}

#[test]
fn shutdown_is_bounded_when_the_daemon_never_reads() {
    let (device, daemon, _) = saturated_channel();
    let (done, wait) = std::sync::mpsc::channel();
    device.on_reset();
    let worker = thread::spawn(move || {
        device.shutdown();
        let _ = done.send(());
    });
    let outcome = wait.recv_timeout(Duration::from_secs(2));
    // Release even a stuck writer before joining the thread on failure.
    drop(daemon);
    worker.join().unwrap();
    outcome.expect("shutdown blocked on a stalled daemon");
}

#[test]
fn guest_packets_relay_in_order_with_transport_ranges_and_one_kick() {
    let bridge = Bridge::open(4096, None);
    let tid = 0x1234_5678_89ab_cdef;
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 1, tid, b"hello"));
    let mut direct = packet(VmbusPacketKind::GpaDirect, 1, tid + 1, b"dxg");
    direct.ranges = vec![
        GpaRange { base: 0x1234_5678_9abc, len: 0x1234_5678_0000 },
        GpaRange { base: 0x3000, len: 0x1000 },
    ];
    bridge.guest.push_from_guest(direct.clone());
    bridge.guest.push_from_guest(packet(VmbusPacketKind::GpaDirect, 0, tid + 2, b"empty"));
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Completion, 0, tid + 3, b"done"));
    bridge.notify();

    let (header, bytes) = read_frame(&bridge.daemon);
    assert_eq!((header.kind, header.flags.0, header.transaction), (FrameKind::Inband, 1, 1));
    assert_eq!(bytes, b"hello");
    let (header, bytes) = read_frame(&bridge.daemon);
    assert_eq!((header.kind, header.flags.0, header.transaction), (FrameKind::GpaDirect, 3, 2));
    let (ranges, message) = split_ranges(&bytes).unwrap();
    assert_eq!(message, b"dxg");
    assert_eq!(
        ranges.iter().map(|r| GpaRange { base: r.base, len: r.length }).collect::<Vec<_>>(),
        direct.ranges
    );
    let (header, bytes) = read_frame(&bridge.daemon);
    assert!(header.flags.has_ranges() && !header.flags.wants_completion());
    assert_eq!(header.transaction, 0);
    let (ranges, message) = split_ranges(&bytes).unwrap();
    assert!(ranges.is_empty());
    assert_eq!(message, b"empty");
    assert_eq!(read_frame(&bridge.daemon), (FrameHeader::completion(0, 4), b"done".to_vec()));
}

#[test]
fn fragmented_and_coalesced_daemon_frames_reach_guest_in_order() {
    let mut bridge = Bridge::open(4096, None);
    let daemon_tx = bridge.request(23);
    let first = frame(FrameKind::Inband, 1, 21, b"notice");
    for byte in &first[..18] {
        bridge.daemon.write_all(&[*byte]).unwrap();
    }
    let rest = [
        &first[18..],
        &frame(FrameKind::GpaDirect, 0, 22, b"bytes"),
        &frame(FrameKind::Completion, 0, daemon_tx, b""),
    ]
    .concat();
    bridge.daemon.write_all(&rest).unwrap();
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::Inband, 1, 21, b"notice"));
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::GpaDirect, 0, 22, b"bytes"));
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::Completion, 0, 23, b""));
}

fn cpu_wait(extended: bool) -> Vec<u8> {
    let mut bytes = vec![0u8; if extended { 36 } else { 20 }];
    if extended {
        bytes[..4].copy_from_slice(&16u32.to_le_bytes());
    }
    bytes.last_chunk_mut::<4>().unwrap().copy_from_slice(&22u32.to_le_bytes());
    bytes
}

#[test]
fn cpu_wait_completes_locally_and_daemon_still_gets_the_wait() {
    let bridge = Bridge::open(4096, None);
    for (tid, extended) in [(0xaa00, false), (0xbb00, true)] {
        let msg = cpu_wait(extended);
        bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 1, tid, &msg));
        bridge.notify();
        assert_eq!(bridge.receive(), packet(VmbusPacketKind::Completion, 0, tid, &[0; 4]));
        let (header, forwarded) = read_frame(&bridge.daemon);
        assert_eq!((header.kind, header.flags.0, header.transaction), (FrameKind::Inband, 0, 0));
        assert_eq!(forwarded, msg);
    }
}

#[test]
fn cpu_wait_falls_back_to_daemon_if_ring_full_and_ignores_short_or_unrequested_waits() {
    let bridge = Bridge::open(4, None);
    assert!(bridge.guest.handle().send_inband(b"busy", 1, false).unwrap());
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 1, 2, &cpu_wait(false)));
    bridge.notify();
    assert!(read_frame(&bridge.daemon).0.flags.wants_completion());
    assert_eq!(bridge.receive().payload, b"busy");
    let mut short = cpu_wait(false);
    short[..4].copy_from_slice(&16u32.to_le_bytes());
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 1, 3, &short));
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 0, 4, &cpu_wait(true)));
    bridge.notify();
    assert!(read_frame(&bridge.daemon).0.flags.wants_completion());
    assert!(!read_frame(&bridge.daemon).0.flags.wants_completion());
    assert!(bridge.guest.pop_to_guest().is_none());
}

// Exercise the real VMBus descriptor, footer and pending_send_sz semantics. The
// in-memory channel counts only payload bytes and has no notification threshold.
mod ring;

#[test]
fn full_guest_ring_pauses_even_the_next_window_event_until_notify() {
    let (window, _) = window();
    let mut bridge = Bridge::open(4, Some(window));
    let [first, second, third] = [1, 2, 3].map(|tx| bridge.request(tx));
    let bytes = [
        frame(FrameKind::Completion, 0, first, b"aaaa"),
        frame(FrameKind::Completion, 0, second, b"bbbb"),
        window_frame(0xf012, BASE, host_page_size() as u64),
        frame(FrameKind::Completion, 0, third, b"cccc"),
    ]
    .concat();
    bridge.daemon.write_all(&bytes).unwrap();
    bridge.daemon.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    assert_eq!(bridge.daemon.read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    bridge.daemon.set_read_timeout(Some(TIMEOUT)).unwrap();
    assert_eq!(bridge.receive().payload, b"aaaa");
    bridge.notify();
    assert_event(&bridge.daemon, FrameKind::Other(0xf013), 0, &BASE.to_le_bytes());
    assert_eq!(bridge.receive().payload, b"bbbb");
    bridge.notify();
    assert_eq!(bridge.receive().payload, b"cccc");
    assert_eq!(bridge.guest.guest_notify_count(), 3);
}

#[test]
fn one_guest_kick_survives_socket_backpressure_and_multiple_batches() {
    let bridge = Bridge::open(4096, None);
    const SIZE: usize = 256 << 10;
    for i in 0..80 {
        let payload = vec![i; SIZE];
        bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 0, i.into(), &payload));
    }
    bridge.notify();
    // The total exceeds both the socket buffer and the 16 MiB daemon queue.
    for i in 0..80 {
        let (header, bytes) = read_frame(&bridge.daemon);
        assert_eq!(header.transaction, 0);
        assert_eq!(bytes.len(), SIZE);
        assert!(bytes.iter().all(|&b| b == i));
    }
}

#[test]
fn oversized_frames_are_rejected_from_the_header_alone() {
    let mut bridge = Bridge::open(4096, None);
    let header = FrameHeader::completion(1, (4 << 20) + 1);
    bridge.daemon.write_all(&header.encode()).unwrap();
    bridge.wait_closed();
    assert!(bridge.guest.pop_to_guest().is_none());
}

#[test]
fn gpa_direct_range_prefix_counts_toward_the_frame_limit() {
    let bridge = Bridge::open(4096, None);
    let mut direct = packet(VmbusPacketKind::GpaDirect, 1, 0x55, &[]);
    direct.payload.resize(4 << 20, 0);
    bridge.guest.push_from_guest(direct);
    bridge.notify();
    bridge.wait_closed();
}

#[test]
fn connect_timeout_also_bounds_a_full_listener_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vgpu.sock");
    let listener = UnixListener::bind(&path).unwrap();
    // SAFETY: Reconfigure the backlog of this live listening socket. Linux allows
    // one pending connection with a zero backlog.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let mut cfg = GpupvChannelConfig::vgpu(path);
    cfg.connect_timeout = Duration::from_millis(20);
    let _pending = GpupvChannelDevice::connect_deferred(cfg.clone(), None).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let attempt = thread::spawn(move || {
        let result = GpupvChannelDevice::connect_deferred(cfg, None);
        let _ = send.send(result.err().map(|err| err.kind()));
    });
    let outcome = receive.recv_timeout(TIMEOUT);
    drop(listener);
    attempt.join().unwrap();
    assert_eq!(outcome.unwrap(), Some(io::ErrorKind::WouldBlock));
}

#[test]
fn receiver_preserves_cloexec_file_across_partial_header_and_payload() {
    let (mut sender, receiver) = UnixStream::pair().unwrap();
    receiver.set_nonblocking(true).unwrap();
    let mut reader = wire::Receiver::default();
    let page = host_page_size();
    let file = memfd(page, 0, 0xac);
    let bytes = window_frame(0xf011, BASE, page as u64);
    with_files(&sender, &bytes[..1], &[file.as_raw_fd()]);
    drop(file);
    for chunk in [&bytes[1..7], &bytes[7..24], &bytes[24..]] {
        assert_eq!(reader.next(&receiver).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        sender.write_all(chunk).unwrap();
    }
    let (frame, file) = reader.next(&receiver).unwrap();
    assert_eq!(frame.payload, &bytes[16..]);
    let file = file.unwrap();
    // SAFETY: Read the descriptor flags while the received OwnedFd is live.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    let mut marker = [0];
    File::from(file).read_exact_at(&mut marker, 0).unwrap();
    assert_eq!(marker, [0xac]);
}

#[test]
fn closing_a_backpressured_channel_drops_the_pending_guest_frame() {
    let mut bridge = Bridge::open(7, None);
    assert!(bridge.guest.handle().send_inband(b"filling", 0, false).unwrap());
    let old_tx = bridge.request(1);
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, old_tx, b"blocked")).unwrap();
    // A guest packet following the daemon write lets us observe the worker's next pass.
    bridge.guest.push_from_guest(packet(VmbusPacketKind::Inband, 0, 2, b"next"));
    bridge.notify();
    assert_eq!(read_frame(&bridge.daemon).1, b"next");
    bridge.device.on_close();
    assert_event(&bridge.daemon, FrameKind::ChannelClosed, 0, &[]);
    bridge.guest = InMemoryVmbusChannel::new(2, 1024);
    bridge.device.on_open(bridge.guest.handle(), &[0; 120]).unwrap();
    assert_event(&bridge.daemon, FrameKind::ChannelOpened, ASKS, &[]);
    let new_tx = bridge.request(3);
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, new_tx, b"fresh")).unwrap();
    assert_eq!(bridge.receive().payload, b"fresh");
}

#[test]
fn reopened_ring_reuses_guest_transaction_without_accepting_the_old_completion() {
    let mut bridge = Bridge::open(1024, None);
    let daemon_tx_1 = bridge.request(42);
    bridge.device.on_close();
    bridge.guest = InMemoryVmbusChannel::new(2, 1024);
    bridge.device.on_open(bridge.guest.handle(), &[0; 120]).unwrap();
    assert_event(&bridge.daemon, FrameKind::ChannelClosed, 0, &[]);
    assert_event(&bridge.daemon, FrameKind::ChannelOpened, ASKS, &[]);
    let daemon_tx_2 = bridge.request(42);
    assert_ne!(daemon_tx_2, daemon_tx_1);

    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, daemon_tx_1, b"old")).unwrap();
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, daemon_tx_2, b"fresh")).unwrap();
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::Completion, 0, 42, b"fresh"));
    assert!(bridge.guest.pop_to_guest().is_none());
}

#[test]
fn late_and_duplicate_completions_cannot_enter_a_reopened_ring() {
    let mut bridge = Bridge::open(1024, None);
    let old_tx = bridge.request(42);
    bridge.device.on_close();
    bridge.guest = InMemoryVmbusChannel::new(2, 1024);
    bridge.device.on_open(bridge.guest.handle(), &[0; 120]).unwrap();
    assert_event(&bridge.daemon, FrameKind::ChannelClosed, 0, &[]);
    assert_event(&bridge.daemon, FrameKind::ChannelOpened, ASKS, &[]);

    // The daemon held this reply until after the new open reached its socket.
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, old_tx, b"late")).unwrap();
    let new_tx = bridge.request(43);
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, new_tx, b"fresh")).unwrap();
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, new_tx, b"duplicate")).unwrap();
    bridge.daemon.write_all(&frame(FrameKind::Inband, 0, 0, b"end")).unwrap();
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::Completion, 0, 43, b"fresh"));
    assert_eq!(bridge.receive(), packet(VmbusPacketKind::Inband, 0, 0, b"end"));
}

#[test]
fn reset_discards_split_old_completions_but_finishes_window_operations() {
    let (window, _) = window();
    let mut bridge = Bridge::open(1024, Some(window));
    for (number, expect_ack) in [(1, false), (2, true)] {
        let old_tx = bridge.request(1);
        let old = if expect_ack {
            window_frame(0xf012, BASE, host_page_size() as u64)
        } else {
            frame(FrameKind::Completion, 0, old_tx, b"old ring")
        };
        bridge.daemon.write_all(&old[..17]).unwrap();
        bridge.device.on_reset();
        assert_reset(&bridge.daemon, number);
        bridge.guest = InMemoryVmbusChannel::new(2, 1024);
        bridge.device.on_open(bridge.guest.handle(), &[0; 120]).unwrap();
        assert_event(&bridge.daemon, FrameKind::ChannelOpened, ASKS | 0x100, &[]);
        let new_tx = bridge.request(1);
        assert_ne!(old_tx, new_tx);
        bridge.daemon.write_all(&old[17..]).unwrap();
        bridge.daemon.write_all(&frame(FrameKind::Completion, 0, new_tx, b"new ring")).unwrap();
        if expect_ack {
            assert_event(&bridge.daemon, FrameKind::Other(0xf013), 0, &BASE.to_le_bytes());
        }
        assert_eq!(bridge.receive().payload, b"new ring");
    }
}
