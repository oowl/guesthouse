// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::sync::Condvar;
use std::sync::atomic::AtomicUsize;

use super::*;
use crate::devices::fw_cfg::{FW_CFG_FILE_DIR, FwCfg};
use crate::layout::{RAM_BASE, host_page_size};
use crate::traits::MmioDevice;

const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;
const REG_DMA_HI: u64 = 0x10;

fn dma_exec(fw: &FwCfg, mem: &GuestMemory, desc_gpa: u64, ctrl: u32, len: u32, addr: u64) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());
    let mut status = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut status).unwrap();
    u32::from_be_bytes(status)
}

fn find_ramfb_selector(fw: &FwCfg, mem: &GuestMemory) -> (u16, u32) {
    let desc_gpa = RAM_BASE + 0x100;
    let dir_gpa = RAM_BASE + 0x1000;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc_gpa,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            4,
            dir_gpa,
        ),
        0
    );
    let mut count_be = [0u8; 4];
    mem.read_bytes(dir_gpa, &mut count_be).unwrap();
    let count = u32::from_be_bytes(count_be) as usize;
    let dir_len = 4 + count * 64;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc_gpa,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            dir_len as u32,
            dir_gpa,
        ),
        0
    );
    let mut dir_bytes = vec![0u8; dir_len];
    mem.read_bytes(dir_gpa, &mut dir_bytes).unwrap();
    for i in 0..count {
        let entry = &dir_bytes[4 + i * 64..4 + (i + 1) * 64];
        let sz = u32::from_be_bytes(entry[0..4].try_into().unwrap());
        let sel = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let nul = entry[8..].iter().position(|&b| b == 0).unwrap();
        let name = std::str::from_utf8(&entry[8..8 + nul]).unwrap();
        if name == RAMFB_FW_CFG_FILE {
            return (sel, sz);
        }
    }
    panic!("etc/ramfb entry not found in FW_CFG_FILE_DIR");
}

fn write_ramfb_cfg(fw: &FwCfg, mem: &GuestMemory, sel: u16, cfg: &RamFbConfig) -> u32 {
    let desc_gpa = RAM_BASE + 0x100;
    let cfg_gpa = RAM_BASE + 0x200;
    mem.write_bytes(cfg_gpa, &cfg.encode()).unwrap();
    dma_exec(
        fw,
        mem,
        desc_gpa,
        (u32::from(sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
        RAMFB_CFG_SIZE as u32,
        cfg_gpa,
    )
}

struct RecordedFrame {
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    pixels: Vec<u8>,
}

struct RecordingSink {
    frames: Mutex<Vec<RecordedFrame>>,
    count: AtomicUsize,
    wake: Condvar,
}

impl RecordingSink {
    fn new() -> Self {
        Self { frames: Mutex::new(Vec::new()), count: AtomicUsize::new(0), wake: Condvar::new() }
    }

    fn wait_for_count(&self, target: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.frames.lock().unwrap();
        while guard.len() < target {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, res) = self.wake.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
            if res.timed_out() && guard.len() < target {
                return false;
            }
        }
        true
    }
}

impl RamFbFrameSink for RecordingSink {
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
        let mut frames = self.frames.lock().unwrap();
        frames.push(RecordedFrame { width, height, stride, fourcc, pixels: pixels.to_vec() });
        self.count.fetch_add(1, Ordering::Release);
        self.wake.notify_all();
    }
}

#[test]
fn ramfb_cfg_big_endian_roundtrip_and_validation() {
    let mem = GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap();

    let cfg = RamFbConfig {
        addr: RAM_BASE + 0x4000,
        fourcc: DRM_FORMAT_XRGB8888,
        flags: 0,
        width: 8,
        height: 4,
        stride: 0,
    };
    let wire = cfg.encode();
    assert_eq!(wire.len(), 28);
    assert_eq!(u64::from_be_bytes(wire[0..8].try_into().unwrap()), cfg.addr);
    assert_eq!(u32::from_be_bytes(wire[8..12].try_into().unwrap()), DRM_FORMAT_XRGB8888);
    assert_eq!(RamFbConfig::decode(&wire), Some(cfg));
    assert_eq!(RamFbConfig::decode(&wire[..27]), None);

    // Supported formats & default stride (0 -> width * 4).
    for fourcc in [DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_ABGR8888] {
        let c = RamFbConfig { fourcc, ..cfg };
        assert_eq!(
            validate_config(&c, &mem),
            Ok(ValidatedRamFb::Active {
                addr: cfg.addr,
                fourcc,
                width: 8,
                height: 4,
                stride: 32,
                byte_len: 128,
            })
        );
    }

    // addr == 0 disables cleanly regardless of remaining fields.
    let disabled = RamFbConfig { addr: 0, flags: 99, fourcc: 0, width: 0, height: 0, stride: 0 };
    assert_eq!(validate_config(&disabled, &mem), Ok(ValidatedRamFb::Disabled));

    // Reject invalid flags, fourcc, dimensions, stride alignment/overflow, and OOB GPA.
    assert!(validate_config(&RamFbConfig { flags: 1, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { fourcc: u32::from_le_bytes(*b"RG16"), ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { width: 0, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { height: 0, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { width: MAX_RAMFB_WIDTH + 1, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { height: MAX_RAMFB_HEIGHT + 1, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { width: u32::MAX, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { stride: 28, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { stride: 34, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { stride: u32::MAX - 3, height: 4, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { stride: 64 * 1024, height: 4096, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { addr: mem.end_ipa() - 64, ..cfg }, &mem).is_err());
    assert!(validate_config(&RamFbConfig { addr: u64::MAX - 4, ..cfg }, &mem).is_err());
}

#[test]
fn fw_cfg_ramfb_dma_capture_stride_dedup_and_disable() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 8 * host_page_size()).unwrap());
    let fw = FwCfg::new(2, Arc::clone(&mem));
    let sink = Arc::new(RecordingSink::new());
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), sink.clone());

    assert_eq!(ramfb.current_config(), None);
    assert!(!ramfb.capture_once());

    let (sel, sz) = find_ramfb_selector(&fw, &mem);
    assert_eq!(sz as usize, RAMFB_CFG_SIZE);

    // 4x2 framebuffer with padded stride 24 (16 active bytes + 8 padding bytes per row).
    let fb_gpa = RAM_BASE + 0x2000;
    let row0: [u8; 16] = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    let row1: [u8; 16] = [21, 22, 23, 255, 24, 25, 26, 255, 27, 28, 29, 255, 30, 31, 32, 255];
    let mut guest_fb = [0xeeu8; 48];
    guest_fb[0..16].copy_from_slice(&row0);
    guest_fb[24..40].copy_from_slice(&row1);
    mem.write_bytes(fb_gpa, &guest_fb).unwrap();

    let cfg =
        RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width: 4, height: 2, stride: 24 };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &cfg), 0);
    assert_eq!(ramfb.current_config(), Some(cfg));

    assert!(ramfb.capture_once());
    let mut expected = Vec::with_capacity(32);
    expected.extend_from_slice(&row0);
    expected.extend_from_slice(&row1);
    {
        let frames = sink.frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].width, 4);
        assert_eq!(frames[0].height, 2);
        assert_eq!(frames[0].stride, 16);
        assert_eq!(frames[0].fourcc, DRM_FORMAT_XRGB8888);
        assert_eq!(frames[0].pixels, expected);
    }

    // Unchanged capture is skipped; changing only row padding bytes is also skipped.
    assert!(!ramfb.capture_once());
    mem.write_bytes(fb_gpa + 16, &[0x99u8; 8]).unwrap();
    assert!(!ramfb.capture_once());

    // Modifying a visible pixel triggers exactly one new publish.
    mem.write_bytes(fb_gpa + 24, &[0x7f, 0x80, 0x81, 0xff]).unwrap();
    assert!(ramfb.capture_once());
    assert_eq!(sink.count.load(Ordering::Acquire), 2);
    assert_eq!(&sink.frames.lock().unwrap()[1].pixels[16..20], &[0x7f, 0x80, 0x81, 0xff]);

    // Invalid write leaves active config intact.
    let bad_cfg = RamFbConfig { flags: 0xdead_beef, ..cfg };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &bad_cfg), 0);
    assert_eq!(ramfb.current_config(), Some(cfg));

    // addr == 0 disables cleanly.
    let off_cfg = RamFbConfig { addr: 0, ..cfg };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &off_cfg), 0);
    assert_eq!(ramfb.current_config(), None);
    assert!(!ramfb.capture_once());
}

static RAMFB_PUBLISHER_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn ramfb_publisher_parks_when_unconfigured_or_paused_and_stops_promptly() {
    let _guard = RAMFB_PUBLISHER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 8 * host_page_size()).unwrap());
    let fw = FwCfg::new(2, Arc::clone(&mem));
    let sink = Arc::new(RecordingSink::new());
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), sink.clone());
    let (sel, _) = find_ramfb_selector(&fw, &mem);

    let fb_gpa = RAM_BASE + 0x2000;
    mem.write_bytes(fb_gpa, &[0x33u8; 16]).unwrap();

    // 1 Hz period guarantees waking immediately is proven by short timeouts.
    let mut publisher = ramfb.start_publisher(1);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(sink.count.load(Ordering::Acquire), 0);

    let cfg =
        RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width: 2, height: 2, stride: 8 };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &cfg), 0);
    assert!(sink.wait_for_count(1, Duration::from_millis(300)));

    // Pause prevents publishing even when guest RAM changes.
    publisher.set_paused(true);
    mem.write_bytes(fb_gpa, &[0x55u8; 16]).unwrap();
    thread::sleep(Duration::from_millis(80));
    assert_eq!(sink.count.load(Ordering::Acquire), 1);

    // Resume wakes immediately and publishes the updated frame.
    publisher.set_paused(false);
    assert!(sink.wait_for_count(2, Duration::from_millis(300)));

    // Stop wakes from the 1-second sleep and exits promptly.
    let start = Instant::now();
    publisher.stop();
    assert!(start.elapsed() < Duration::from_millis(300));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_frame_socket_is_private_and_replaces_only_sockets() {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    fs::write(&file, b"preserve").unwrap();
    let path = dir.path().join("frames.sock");
    symlink(&file, &path).unwrap();
    assert!(FrameSocketRamFbSink::bind(&path).is_err());
    assert!(FrameSocketRamFbSink::bind(&file).is_err());
    assert_eq!(fs::read_link(&path).unwrap(), file);
    assert_eq!(fs::read(file).unwrap(), b"preserve");
    fs::remove_file(&path).unwrap();
    drop(guesthouse_frame_socket::FrameListener::bind(&path).unwrap());
    let _sink = FrameSocketRamFbSink::bind(&path).unwrap();
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_frame_socket_sink_handshake_swizzle_and_nonblocking_backpressure() {
    use std::fs::File;
    use std::os::unix::fs::FileExt;

    use guesthouse_frame_socket::{Colour, Format, FrameSocket, Hello, Message, Release, SOCKET_NAME};

    let dir = tempfile::tempdir().unwrap();
    let sink = FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap();
    assert_eq!(sink.socket_path(), dir.path().join(SOCKET_NAME));

    let pixels: Vec<u8> = vec![
        0x10, 0x20, 0x30, 0xff, 0x40, 0x50, 0x60, 0xff, // row 0
        0x70, 0x80, 0x90, 0xff, 0xa0, 0xb0, 0xc0, 0xff, // row 1
        0x11, 0x22, 0x33, 0xff, 0x44, 0x55, 0x66, 0xff, // row 2
        0x77, 0x88, 0x99, 0xff, 0xaa, 0xbb, 0xcc, 0xff, // row 3
    ];

    // Publishing with no viewer connected must never block.
    sink.publish_frame(2, 4, 8, DRM_FORMAT_XRGB8888, &pixels);

    // Connect a viewer offering XR24 + AR24 (matching guesthouse-screen).
    let client = FrameSocket::connect(sink.socket_path()).unwrap();
    let hello = Hello {
        formats: vec![
            Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 },
            Format { fourcc: DRM_FORMAT_ARGB8888, modifier: 0 },
        ],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    client.send(&Message::Hello(hello), &[]).unwrap();
    client.send(&Message::CursorWanted, &[]).unwrap();

    // `service()` accepts the viewer, processes Hello + CursorWanted, and pushes cached frame.
    sink.service();

    let ring_pkt = client.receive().unwrap().expect("ring packet");
    let Message::Ring(ring) = ring_pkt.message else {
        panic!("expected Ring, got {:?}", ring_pkt.message);
    };
    assert_eq!(ring.slots, 3);
    assert!(ring.size >= pixels.len() as u64);
    assert_eq!(ring_pkt.fds.len(), 3);
    let slot_files: Vec<File> = ring_pkt.fds.into_iter().map(File::from).collect();

    let frame_pkt = client.receive().unwrap().expect("frame packet");
    let Message::Frame(frame) = frame_pkt.message else {
        panic!("expected Frame, got {:?}", frame_pkt.message);
    };
    assert_eq!(frame.generation, ring.generation);
    assert_eq!(frame.descriptor.width, 2);
    assert_eq!(frame.descriptor.height, 4);
    assert_eq!(frame.descriptor.stride, 8);
    assert_eq!(frame.descriptor.offset, 0);
    assert_eq!(frame.descriptor.format, Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 });
    assert_eq!(frame.descriptor.colour, Colour::SRGB);

    let mut got = vec![0u8; pixels.len()];
    slot_files[frame.slot as usize].read_exact_at(&mut got, frame.descriptor.offset).unwrap();
    assert_eq!(got, pixels);

    // XBGR8888 converts R<->B to XR24 for XR24-only viewers.
    let xbgr_pixels = vec![0xaa, 0xbb, 0xcc, 0xff, 0x11, 0x22, 0x33, 0xff];
    let expected_xrgb = vec![0xcc, 0xbb, 0xaa, 0xff, 0x33, 0x22, 0x11, 0xff];
    sink.publish_frame(2, 1, 8, DRM_FORMAT_XBGR8888, &xbgr_pixels);
    let frame2_pkt = client.receive().unwrap().expect("frame 2 packet");
    let Message::Frame(frame2) = frame2_pkt.message else {
        panic!("expected Frame 2, got {:?}", frame2_pkt.message);
    };
    assert_ne!(frame2.slot, frame.slot);
    assert_eq!(frame2.descriptor.format, Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 });
    let mut got2 = vec![0u8; xbgr_pixels.len()];
    slot_files[frame2.slot as usize].read_exact_at(&mut got2, frame2.descriptor.offset).unwrap();
    assert_eq!(got2, expected_xrgb);

    // Fill the 3rd slot, then coalesce frames 4 and 5 without blocking.
    sink.publish_frame(2, 1, 8, DRM_FORMAT_XRGB8888, &expected_xrgb);
    let frame3_pkt = client.receive().unwrap().expect("frame 3 packet");
    let Message::Frame(frame3) = frame3_pkt.message else {
        panic!("expected Frame 3, got {:?}", frame3_pkt.message);
    };
    client.set_nonblocking(true).unwrap();
    sink.publish_frame(2, 1, 8, DRM_FORMAT_XRGB8888, &expected_xrgb);
    sink.publish_frame(2, 1, 8, DRM_FORMAT_XRGB8888, &xbgr_pixels);
    assert!(client.receive().unwrap().is_none());
    assert!(sink.poll_interests().iter().all(|&(_, writable)| !writable));

    // Releasing slot 0 delivers the newest pending pixels without another capture.
    client.send(&Message::Release(Release { generation: ring.generation, slot: frame.slot }), &[]).unwrap();
    sink.service();
    let frame4_pkt = client.receive().unwrap().expect("frame 4 after release");
    let Message::Frame(frame4) = frame4_pkt.message else {
        panic!("expected Frame 4, got {:?}", frame4_pkt.message);
    };
    assert_eq!(frame4.slot, frame.slot);
    assert_ne!(frame4.slot, frame2.slot);
    assert_ne!(frame4.slot, frame3.slot);
    slot_files[frame4.slot as usize].read_exact_at(&mut got2, frame4.descriptor.offset).unwrap();
    assert_eq!(got2, xbgr_pixels);
    client.send(&Message::Release(Release { generation: ring.generation, slot: frame2.slot }), &[]).unwrap();
    sink.service();
    assert!(client.receive().unwrap().is_none(), "latest frame delivered twice");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_ramfb_release_wakes_parked_publisher_and_delivers_fourth_capture() {
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::FileExt;

    use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message, Release};

    let _guard = RAMFB_PUBLISHER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 8 * host_page_size()).unwrap());
    let fw = FwCfg::new(1, mem.clone());
    let dir = tempfile::tempdir().unwrap();
    let sink = Arc::new(FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap());
    let ramfb = RamFb::install(&fw, mem.clone(), sink.clone());
    let (sel, _) = find_ramfb_selector(&fw, &mem);
    let cfg = RamFbConfig {
        addr: RAM_BASE + 0x2000,
        fourcc: DRM_FORMAT_XRGB8888,
        flags: 0,
        width: 1,
        height: 1,
        stride: 4,
    };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &cfg), 0);
    // Disable the periodic capture timer. Only socket events can wake the publisher.
    ramfb.set_paused(true);
    mem.write_bytes(cfg.addr, &[1; 4]).unwrap();
    assert!(ramfb.capture_once());
    let _publisher = ramfb.start_publisher(1);
    let client = FrameSocket::connect(sink.socket_path()).unwrap();
    client.set_nonblocking(true).unwrap();
    let poller = EventPoller::new().unwrap();
    poller.register(client.as_fd().as_raw_fd(), 1, true, false).unwrap();
    let receive = || {
        let mut events = [PollEvent::default()];
        assert_eq!(poller.wait(&mut events, Some(Duration::from_secs(2))).unwrap(), 1);
        client.receive().unwrap().expect("expected publisher packet")
    };
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    client.send(&Message::Hello(hello), &[]).unwrap();
    let packet = receive();
    let Message::Ring(ring) = packet.message else { panic!("expected Ring") };
    let files: Vec<_> = packet.fds.into_iter().map(File::from).collect();
    for seq in 1..=3 {
        if seq > 1 {
            mem.write_bytes(cfg.addr, &[seq as u8; 4]).unwrap();
            assert!(ramfb.capture_once());
        }
        let Message::Frame(frame) = receive().message else { panic!("expected Frame") };
        assert_eq!(frame.sequence, seq);
        assert_eq!(frame.slot, seq as u32 - 1);
    }
    mem.write_bytes(cfg.addr, &[4; 4]).unwrap();
    assert!(ramfb.capture_once());
    assert!(!ramfb.capture_once(), "unchanged screen must still deduplicate");
    assert!(client.receive().unwrap().is_none());
    let mut pixels = [0; 4];
    files[1].read_exact_at(&mut pixels, 0).unwrap();
    assert_eq!(pixels, [2; 4], "busy slot overwritten before Release");
    client.send(&Message::Release(Release { generation: ring.generation, slot: 1 }), &[]).unwrap();
    let Message::Frame(frame) = receive().message else { panic!("expected deferred Frame") };
    assert_eq!((frame.sequence, frame.slot), (4, 1));
    files[1].read_exact_at(&mut pixels, 0).unwrap();
    assert_eq!(pixels, [4; 4]);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_frame_socket_enforces_peer_euid_on_accept() {
    use std::io::ErrorKind;
    use std::sync::atomic::AtomicUsize;

    use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message};

    static VERIFY_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn reject_peer(_fd: RawFd) -> io::Result<()> {
        VERIFY_CALLS.fetch_add(1, Ordering::SeqCst);
        Err(io::Error::new(ErrorKind::PermissionDenied, "uid mismatch"))
    }

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("reject.sock");
    let sink = FrameSocketRamFbSink::bind_with_peer_verifier(&sock_path, reject_peer).unwrap();
    assert!(!sink.has_viewers());
    assert_eq!(sink.poll_fds().len(), 1);

    let client = FrameSocket::connect(&sock_path).unwrap();
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    client.send(&Message::Hello(hello), &[]).unwrap();
    sink.service();

    assert_eq!(VERIFY_CALLS.load(Ordering::SeqCst), 1, "peer_verifier must be called on accept");
    assert!(!sink.has_viewers(), "rejected peer must never become an active viewer");
    assert_eq!(sink.poll_fds().len(), 1, "rejected peer socket must be dropped");
    let err = client.receive().unwrap_err();
    assert!(
        matches!(err.kind(), ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof),
        "rejected peer must see immediate disconnect, got {err:?}"
    );
}

#[cfg(target_os = "linux")]
mod idle;
