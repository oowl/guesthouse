// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The publisher sleeps while nobody looks at the screen.

use std::fs::{self, File};
use std::os::unix::fs::FileExt;

use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message};

use super::*;

fn read_publisher_ctxt() -> Option<(u64, u64)> {
    for entry in fs::read_dir("/proc/self/task").ok()?.flatten() {
        let Ok(text) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let (mut name, mut vol, mut nonvol) = (None, None, None);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Name:") {
                name = Some(rest.trim());
            } else if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
                vol = rest.trim().parse::<u64>().ok();
            } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                nonvol = rest.trim().parse::<u64>().ok();
            }
        }
        if name == Some("ramfb-publisher") {
            return Some((vol?, nonvol?));
        }
    }
    None
}

/// Waits until the publisher has done what it was woken for and sleeps. A busy or an emulated CPU
/// can take long over that, and a new thread has its name only once it runs. One that never sleeps for
/// so long fails here.
fn settled_ctxt(sink: &FrameSocketRamFbSink) -> (u64, u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut before = None;
    loop {
        let now = read_publisher_ctxt();
        if let Some(now) = now
            && !sink.has_viewers()
            && before == Some(now)
        {
            return now;
        }
        assert!(Instant::now() < deadline, "the publisher isn't there, has a viewer still, or never sleeps");
        before = now;
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn linux_ramfb_publisher_zero_wakeups_configured_no_viewers_and_late_viewer_receives_static_frame() {
    let _guard = RAMFB_PUBLISHER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // 4 MiB guest RAM holds a full 640x480x4 (1,228,800-byte) framebuffer.
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * 1024 * 1024).unwrap());
    let fw = FwCfg::new(2, Arc::clone(&mem));
    let dir = tempfile::tempdir().unwrap();
    let sink = Arc::new(FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap());
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);
    let (sel, _) = find_ramfb_selector(&fw, &mem);

    let fb_gpa = RAM_BASE + 0x10_0000;
    let width = 640u32;
    let height = 480u32;
    let stride = width * 4;
    let mut pixels = vec![0u8; (stride * height) as usize];
    for (i, chunk) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        chunk.copy_from_slice(&[(i & 0xff) as u8, ((i >> 8) & 0xff) as u8, 0x77, 0xff]);
    }
    mem.write_bytes(fb_gpa, &pixels).unwrap();

    let cfg = RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width, height, stride };
    assert_eq!(write_ramfb_cfg(&fw, &mem, sel, &cfg), 0);
    // Capture once before starting publisher to simulate a static screen already cached.
    assert!(ramfb.capture_once());
    assert!(!sink.has_viewers());

    let mut publisher = ramfb.start_publisher(60);
    let (vol0, nonvol0) = settled_ctxt(&sink);
    thread::sleep(Duration::from_millis(250));
    let (vol1, nonvol1) = read_publisher_ctxt().expect("ramfb-publisher thread must stay alive");
    assert_eq!(vol1 - vol0, 0, "configured 640x480 ramfb with 0 viewers incurred voluntary wakeups");
    assert_eq!(nonvol1 - nonvol0, 0, "configured 640x480 ramfb with 0 viewers incurred involuntary switches");

    // Late-connecting viewer on a static framebuffer must be accepted immediately and receive
    // the Ring + Frame without any further guest RAM writes.
    let client = FrameSocket::connect(sink.socket_path()).unwrap();
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    client.send(&Message::Hello(hello), &[]).unwrap();

    let ring_pkt = client.receive().unwrap().expect("late viewer must receive Ring");
    let Message::Ring(ring) = ring_pkt.message else {
        panic!("expected Ring, got {:?}", ring_pkt.message);
    };
    assert_eq!(ring.slots, 3);
    let slot_files: Vec<File> = ring_pkt.fds.into_iter().map(File::from).collect();

    let frame_pkt = client.receive().unwrap().expect("late viewer must receive static Frame");
    let Message::Frame(frame) = frame_pkt.message else {
        panic!("expected Frame, got {:?}", frame_pkt.message);
    };
    assert_eq!(
        (frame.descriptor.width, frame.descriptor.height, frame.descriptor.stride),
        (width, height, stride)
    );
    let mut got = vec![0u8; pixels.len()];
    slot_files[frame.slot as usize].read_exact_at(&mut got, frame.descriptor.offset).unwrap();
    assert_eq!(got, pixels);

    // Disconnecting the viewer returns the publisher to 0 idle wakeups/s.
    drop(client);
    let (vol2, nonvol2) = settled_ctxt(&sink);
    thread::sleep(Duration::from_millis(200));
    let (vol3, nonvol3) = read_publisher_ctxt().expect("ramfb-publisher alive after idle wait");
    assert_eq!(vol3 - vol2, 0, "ramfb-publisher woke after viewer disconnected");
    assert_eq!(nonvol3 - nonvol2, 0, "ramfb-publisher involuntary switch after viewer disconnected");

    publisher.stop();
}
