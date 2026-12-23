// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::{MappedView, MsixRecorder, TempRunDir, make_host};
use crate::ffi::{
    KosmBusAudioConfig, KosmBusFsConfig, KosmBusHostConfig, KosmBusNetConfig, KosmBusNetGuestFwd,
    KosmBusNetHostFwd, KosmBusSliceInfo, kosm_bus_host_audio_mixer, kosm_bus_host_create,
    kosm_bus_host_destroy, kosm_bus_host_list_doorbells, kosm_bus_host_list_slices, kosm_bus_host_mmio_read,
};
use crate::{
    KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_FS, KOSM_BUS_HOST_SVC_INPUT, KOSM_BUS_HOST_SVC_NET,
    KOSM_BUS_HOST_SVC_STREAM,
};
use guesthouse_kosm_bus_proto::{
    KOSM_AUDIO_MAGIC, KOSM_BUS_BAR4_INPUT_OFFSET, KOSM_BUS_BAR4_INPUT_SIZE, KOSM_BUS_BAR4_STREAM_OFFSET,
    KOSM_BUS_BAR4_VDEC_SIZE, KOSM_BUS_F_SVC_AUDIO, KOSM_BUS_F_SVC_FS, KOSM_BUS_F_SVC_NET,
    KOSM_BUS_MSIX_INPUT_BASE, KOSM_BUS_MSIX_STREAM_AGENT, KOSM_BUS_MSIX_STREAM_DROP,
    KOSM_BUS_MSIX_STREAM_VDEC, KOSM_BUS_REG_FEATURES_LO, KOSM_BUS_RING_MAGIC, KOSM_BUS_SVC_AUDIO,
    KOSM_BUS_SVC_FS, KOSM_BUS_SVC_INPUT, KOSM_BUS_SVC_NET, KOSM_BUS_SVC_STREAM, KOSM_DROP_SPACE_WAKE_FILE,
    KOSM_FS_CTRL_MAGIC, KOSM_INPUT_CAP_KBD, KOSM_INPUT_CAP_MOUSE, KOSM_INPUT_CAP_TABLET, KOSM_INPUT_SHM_FILE,
    KOSM_INPUT_SLICE_CAPACITY, KOSM_INPUT_SLICE_DESC_OFFSET, KOSM_INPUT_SLICE_ENTRY_SIZE,
    KOSM_INPUT_SVC_STATE_CAPS_OFF, KOSM_INPUT_WAKE_FILE, KOSM_IRQ_ALWAYS, KOSM_IRQ_FIRED,
    KOSM_NET_DEFAULT_GUEST_IPV4, KOSM_NET_MAGIC, KOSM_STREAM_AGENT_RX_DATA_SIZE, KOSM_STREAM_AGENT_RX_OFFSET,
    KOSM_STREAM_AGENT_SOCK, KOSM_STREAM_AGENT_TX_DATA_SIZE, KOSM_STREAM_AGENT_TX_OFFSET,
    KOSM_STREAM_CH_AGENT, KOSM_STREAM_CH_DROP, KOSM_STREAM_CH_VDEC, KOSM_STREAM_DROP_RX_DATA_SIZE,
    KOSM_STREAM_DROP_RX_OFFSET, KOSM_STREAM_DROP_TX_OFFSET, KOSM_STREAM_RING_DATA_OFFSET,
    KOSM_STREAM_SHM_FILE, KOSM_STREAM_STATE_DIRECT_SHM_OFF, KOSM_STREAM_STATE_HOST_CONN_OFF,
    KOSM_STREAM_VDEC_RX_DATA_SIZE, KOSM_STREAM_VDEC_RX_OFFSET, KOSM_STREAM_VDEC_SOCK,
    KOSM_STREAM_VDEC_TX_DATA_SIZE, KOSM_STREAM_VDEC_TX_OFFSET, KOSM_STREAM_WAKE_FILE, KOSM_VDEC_SHM_MAGIC,
    KOSM_VDEC_SHM_NUM_FDS, KOSM_VDEC_SHM_VERSION, KosmInputEvent, KosmVdecShmHello, dekker_mark_sleeping,
    dekker_try_wake, doorbell_offset, irq_arm, irq_try_fire,
};
use std::ffi::{CStr, CString, c_char};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn input_slice_wake_raises_msix_4_with_coalescing() {
    let dir = TempRunDir::new("input");
    let msix = MsixRecorder::new();
    let host = make_host(dir.path(), KOSM_BUS_HOST_SVC_INPUT, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let inp_slice = host.slices().iter().find(|s| s.service_id == KOSM_BUS_SVC_INPUT).expect("input slice");
    assert_eq!(inp_slice.bar4_offset, KOSM_BUS_BAR4_INPUT_OFFSET);
    assert_eq!(inp_slice.size, KOSM_BUS_BAR4_INPUT_SIZE);
    assert!(dir.path().join(KOSM_INPUT_SHM_FILE).is_file());

    let view = MappedView::map_fd(inp_slice.fd, inp_slice.size as usize);
    let hdr = view.ring_hdr(0);
    assert_eq!(hdr.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(hdr.capacity.load(Ordering::Relaxed), KOSM_INPUT_SLICE_CAPACITY);
    assert_eq!(hdr.entry_size.load(Ordering::Relaxed), KOSM_INPUT_SLICE_ENTRY_SIZE);
    assert_eq!(hdr.desc_offset.load(Ordering::Relaxed), KOSM_INPUT_SLICE_DESC_OFFSET);
    assert_eq!(hdr.msix_vector.load(Ordering::Relaxed), u32::from(KOSM_BUS_MSIX_INPUT_BASE));
    assert_eq!(
        hdr.svc_state_load_u32(KOSM_INPUT_SVC_STATE_CAPS_OFF, Ordering::Acquire),
        KOSM_INPUT_CAP_MOUSE | KOSM_INPUT_CAP_TABLET | KOSM_INPUT_CAP_KBD
    );

    // Write a KosmInputEvent into slot 0 and wake via kosm-input.wake
    let ev = KosmInputEvent { kind: 8, flags: 1, pad: 0, code: 12, value: -7, seq_or_ts: 1 };
    unsafe {
        std::ptr::write(view.ptr.add(KOSM_INPUT_SLICE_DESC_OFFSET as usize).cast::<KosmInputEvent>(), ev);
    }
    hdr.head.store(1, Ordering::Release);

    let c_wake = CString::new(dir.path().join(KOSM_INPUT_WAKE_FILE).as_os_str().as_bytes()).expect("c_wake");
    let wake_fd = unsafe {
        let raw = libc::open(c_wake.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open kosm-input.wake failed: {}", io::Error::last_os_error());
        OwnedFd::from_raw_fd(raw)
    };

    // 1. Default KOSM_IRQ_ALWAYS fires MSI-X 4
    let one = [1u8; 1];
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_INPUT_BASE), 1, Duration::from_secs(2)), 1);

    // 2. Direct wake while ARMED transitions ARMED -> FIRED and raises MSI-X 4.
    irq_arm(&hdr.irq_state);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_INPUT_BASE), 2, Duration::from_secs(2)), 2);
    assert_eq!(hdr.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);

    // 3. Producer-side ARMED -> FIRED CAS (matching mac/host InputRingWriter) followed
    //    by writing `kosm-input.wake` MUST still deliver MSI-X 4 (no double-CAS drop).
    irq_arm(&hdr.irq_state);
    assert!(irq_try_fire(&hdr.irq_state));
    assert_eq!(hdr.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_INPUT_BASE), 3, Duration::from_secs(2)), 3);
}

/// Guest-side helper writing `data` into a byte-stream TX ring with Dekker wakeup.
fn guest_stream_write_all(view: &MappedView, ring_off: usize, cap: usize, data: &[u8], kick_tx: impl Fn()) {
    let hdr = view.ring_hdr(ring_off);
    let data_base = unsafe { view.ptr.add(ring_off + KOSM_STREAM_RING_DATA_OFFSET as usize) };
    let mask = (cap - 1) as u64;
    let mut written = 0usize;

    while written < data.len() {
        let head = hdr.head.load(Ordering::Relaxed);
        let tail = hdr.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail) as usize;
        let free = cap - used;
        if free == 0 {
            dekker_mark_sleeping(&hdr.prod_sleeping);
            if (head.wrapping_sub(hdr.tail.load(Ordering::Acquire)) as usize) < cap {
                hdr.prod_sleeping.store(0, Ordering::Release);
                continue;
            }
            kick_tx();
            thread::sleep(Duration::from_micros(200));
            continue;
        }
        let chunk = free.min(data.len() - written);
        let pos = (head & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr().add(written), data_base.add(pos), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(data.as_ptr().add(written + first), data_base, second);
            }
        }
        hdr.head.store(head.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.cons_sleeping) {
            kick_tx();
        }
        written += chunk;
    }
}

/// Guest-side helper reading exactly `total` bytes from a byte-stream RX ring.
pub(super) fn guest_stream_read_exact(
    view: &MappedView,
    ring_off: usize,
    cap: usize,
    total: usize,
    kick_rx: impl Fn(),
) -> Vec<u8> {
    let hdr = view.ring_hdr(ring_off);
    let data_base = unsafe { view.ptr.add(ring_off + KOSM_STREAM_RING_DATA_OFFSET as usize) };
    let mask = (cap - 1) as u64;
    let mut out = vec![0u8; total];
    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);

    while got < total {
        assert!(Instant::now() < deadline, "timed out reading stream RX ring ({got}/{total})");
        let tail = hdr.tail.load(Ordering::Relaxed);
        let head = hdr.head.load(Ordering::Acquire);
        let avail = head.wrapping_sub(tail) as usize;
        if avail == 0 {
            thread::sleep(Duration::from_micros(100));
            continue;
        }
        let chunk = avail.min(total - got);
        let pos = (tail & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        unsafe {
            std::ptr::copy_nonoverlapping(data_base.add(pos), out.as_mut_ptr().add(got), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(data_base, out.as_mut_ptr().add(got + first), second);
            }
        }
        hdr.tail.store(tail.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.prod_sleeping) {
            kick_rx();
        }
        got += chunk;
    }
    out
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)).wrapping_add((i >> 8) as u8)).collect()
}

#[test]
fn agent_socket_bidirectional_loopback_64k_and_4m() {
    let dir = TempRunDir::new("agent");
    let msix = MsixRecorder::new();
    let host = Arc::new(make_host(
        dir.path(),
        KOSM_BUS_HOST_SVC_STREAM,
        Arc::clone(&msix),
        Arc::new(AtomicU64::new(0)),
    ));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == KOSM_BUS_SVC_STREAM && s.bar4_offset == KOSM_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    let view = Arc::new(MappedView::map_fd(stream_slice.fd, stream_slice.size as usize));
    let tx_hdr = view.ring_hdr(KOSM_STREAM_AGENT_TX_OFFSET as usize);
    let rx_hdr = view.ring_hdr(KOSM_STREAM_AGENT_RX_OFFSET as usize);
    assert_eq!(tx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
    assert_eq!(tx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 0);

    let sock_path = dir.path().join(KOSM_STREAM_AGENT_SOCK);
    let mut client = UnixStream::connect(&sock_path).expect("connect agent.sock");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();

    // Wait for host_connected = 1 and MSI-X 10
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_AGENT), 1, Duration::from_secs(2)) >= 1);
    assert_eq!(tx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(rx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    let tx_db_off = u64::from(doorbell_offset(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_AGENT * 2).unwrap());
    let rx_db_off = u64::from(doorbell_offset(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_AGENT * 2 + 1).unwrap());

    // Phase 1: 64 KiB bidirectional test
    let tx_64k = pattern_bytes(64 * 1024, 0x17);
    let rx_64k = pattern_bytes(64 * 1024, 0xA3);
    guest_stream_write_all(
        &view,
        KOSM_STREAM_AGENT_TX_OFFSET as usize,
        KOSM_STREAM_AGENT_TX_DATA_SIZE as usize,
        &tx_64k,
        || host.mmio_write(tx_db_off, 1, 4),
    );
    let mut host_got_64k = vec![0u8; tx_64k.len()];
    client.read_exact(&mut host_got_64k).expect("host read 64k");
    assert_eq!(host_got_64k, tx_64k);

    client.write_all(&rx_64k).expect("host write 64k");
    let guest_got_64k = guest_stream_read_exact(
        &view,
        KOSM_STREAM_AGENT_RX_OFFSET as usize,
        KOSM_STREAM_AGENT_RX_DATA_SIZE as usize,
        rx_64k.len(),
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(guest_got_64k, rx_64k);

    // Phase 2: 4 MiB simultaneous full-duplex stream (8x ring capacity -> wrap + backpressure)
    let tx_4m = pattern_bytes(4 * 1024 * 1024, 0x55);
    let rx_4m = pattern_bytes(4 * 1024 * 1024, 0xCC);

    let mut client_reader = client.try_clone().expect("clone socket");
    let tx_4m_expected = tx_4m.clone();
    let rx_4m_to_send = rx_4m.clone();

    let host_rx_thr = thread::spawn(move || {
        let mut got = vec![0u8; tx_4m_expected.len()];
        client_reader.read_exact(&mut got).expect("host read 4m");
        assert_eq!(got, tx_4m_expected);
    });
    let host_tx_thr = thread::spawn(move || {
        client.write_all(&rx_4m_to_send).expect("host write 4m");
        // Drop socket after write completes to test clean EOF detection below.
        drop(client);
    });

    let view_tx = Arc::clone(&view);
    let host_tx = Arc::clone(&host);
    let guest_tx_thr = thread::spawn(move || {
        guest_stream_write_all(
            &view_tx,
            KOSM_STREAM_AGENT_TX_OFFSET as usize,
            KOSM_STREAM_AGENT_TX_DATA_SIZE as usize,
            &tx_4m,
            || host_tx.mmio_write(tx_db_off, 1, 4),
        );
    });

    let guest_got_4m = guest_stream_read_exact(
        &view,
        KOSM_STREAM_AGENT_RX_OFFSET as usize,
        KOSM_STREAM_AGENT_RX_DATA_SIZE as usize,
        rx_4m.len(),
        || host.mmio_write(rx_db_off, 1, 4),
    );
    assert_eq!(guest_got_4m, rx_4m);

    guest_tx_thr.join().expect("guest tx join");
    host_rx_thr.join().expect("host rx join");
    host_tx_thr.join().expect("host tx join");

    // Once both ends of the host UnixStream are dropped, host_connected must return to 0.
    let deadline = Instant::now() + Duration::from_secs(2);
    while tx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "host_connected did not clear after disconnect");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(rx_hdr.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
}

#[test]
fn stream_wake_drop_ch2_raises_msix_12_and_space_wake() {
    let dir = TempRunDir::new("drop");
    let msix = MsixRecorder::new();
    let host =
        make_host(dir.path(), KOSM_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == KOSM_BUS_SVC_STREAM && s.bar4_offset == KOSM_BUS_BAR4_STREAM_OFFSET)
        .expect("stream slice");
    assert!(dir.path().join(KOSM_STREAM_SHM_FILE).is_file());

    let view = MappedView::map_fd(stream_slice.fd, stream_slice.size as usize);
    let drop_tx = view.ring_hdr(KOSM_STREAM_DROP_TX_OFFSET as usize);
    let drop_rx = view.ring_hdr(KOSM_STREAM_DROP_RX_OFFSET as usize);
    assert_eq!(drop_rx.capacity.load(Ordering::Relaxed), KOSM_STREAM_DROP_RX_DATA_SIZE);
    assert_eq!(drop_tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_rx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_tx.svc_state_load_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);
    assert_eq!(drop_rx.svc_state_load_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);

    let c_wake = CString::new(dir.path().join(KOSM_STREAM_WAKE_FILE).as_os_str().as_bytes()).expect("c_wake");
    let wake_fd = unsafe {
        let raw = libc::open(c_wake.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open kosm-stream.wake failed");
        OwnedFd::from_raw_fd(raw)
    };

    // 1. Direct wake while ARMED transitions ARMED -> FIRED and raises MSI-X 12.
    irq_arm(&drop_rx.irq_state);
    let ch_byte = [KOSM_STREAM_CH_DROP as u8];
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_DROP), 1, Duration::from_secs(2)), 1);
    assert_eq!(drop_rx.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);

    // 2. Producer-side ARMED -> FIRED CAS (matching mac/host guest_files.rs DropShmWriter)
    //    followed by wake byte 2 MUST still raise MSI-X 12 (no double-CAS drop).
    irq_arm(&drop_rx.irq_state);
    assert!(irq_try_fire(&drop_rx.irq_state));
    assert_eq!(drop_rx.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_DROP), 2, Duration::from_secs(2)), 2);

    // 3. Switch back to ALWAYS -> fires immediately
    drop_rx.irq_state.store(KOSM_IRQ_ALWAYS, Ordering::Release);
    assert_eq!(unsafe { libc::write(wake_fd.as_raw_fd(), ch_byte.as_ptr().cast(), 1) }, 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_DROP), 3, Duration::from_secs(2)), 3);

    // Verify VMM->host space wakeup via kosm-drop-space.wake when prod_sleeping == 1
    let c_space =
        CString::new(dir.path().join(KOSM_DROP_SPACE_WAKE_FILE).as_os_str().as_bytes()).expect("c_space");
    let space_fd = unsafe {
        let raw = libc::open(c_space.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC);
        assert!(raw >= 0, "open kosm-drop-space.wake failed");
        OwnedFd::from_raw_fd(raw)
    };
    dekker_mark_sleeping(&drop_rx.prod_sleeping);
    host.doorbell_kick(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_DROP * 2 + 1, 0);

    let mut pfd = libc::pollfd { fd: space_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 2000) }, 1);
    let mut got = [0u8; 4];
    let n = unsafe { libc::read(space_fd.as_raw_fd(), got.as_mut_ptr().cast(), got.len()) };
    assert_eq!(n, 1);
    assert_eq!(got[0], (KOSM_STREAM_CH_DROP * 2 + 1) as u8);
    assert_eq!(drop_rx.prod_sleeping.load(Ordering::Acquire), 0);
}

pub(super) fn recv_vdec_hello(sock: &UnixStream) -> (KosmVdecShmHello, [OwnedFd; KOSM_VDEC_SHM_NUM_FDS]) {
    let mut hello = KosmVdecShmHello::default();
    let mut iov = libc::iovec {
        iov_base: (&mut hello as *mut KosmVdecShmHello).cast(),
        iov_len: size_of::<KosmVdecShmHello>(),
    };

    #[repr(C, align(8))]
    struct Ctrl([u8; 128]);
    let mut ctrl = Ctrl([0u8; 128]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = ctrl.0.len() as _;

    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
    assert_eq!(n, size_of::<KosmVdecShmHello>() as isize, "recvmsg failed: {}", io::Error::last_os_error());

    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    assert!(!cmsg.is_null(), "missing SCM_RIGHTS control message");
    let (level, ty, len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len) };
    assert_eq!(level, libc::SOL_SOCKET);
    assert_eq!(ty, libc::SCM_RIGHTS);
    let expected_len =
        unsafe { libc::CMSG_LEN((KOSM_VDEC_SHM_NUM_FDS * size_of::<libc::c_int>()) as libc::c_uint) };
    assert_eq!(len, expected_len as _);

    let mut raw_fds = [-1 as libc::c_int; KOSM_VDEC_SHM_NUM_FDS];
    unsafe {
        let data = libc::CMSG_DATA(cmsg);
        std::ptr::copy_nonoverlapping(
            data,
            raw_fds.as_mut_ptr().cast::<u8>(),
            KOSM_VDEC_SHM_NUM_FDS * size_of::<libc::c_int>(),
        );
    }
    let owned =
        [unsafe { OwnedFd::from_raw_fd(raw_fds[0]) }, unsafe { OwnedFd::from_raw_fd(raw_fds[1]) }, unsafe {
            OwnedFd::from_raw_fd(raw_fds[2])
        }];
    (hello, owned)
}

#[test]
fn vdec_scm_rights_handshake_irq_and_crash_restart() {
    let dir = TempRunDir::new("vdec");
    let msix = MsixRecorder::new();
    let host =
        make_host(dir.path(), KOSM_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));

    let sock_path = dir.path().join(KOSM_STREAM_VDEC_SOCK);
    let client1 = UnixStream::connect(&sock_path).expect("connect vdec.sock #1");
    client1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (hello, [vdec_shm_fd, kick_rx_fd, irq_tx_fd]) = recv_vdec_hello(&client1);

    assert_eq!(hello.magic, KOSM_VDEC_SHM_MAGIC);
    assert_eq!(hello.version, KOSM_VDEC_SHM_VERSION);
    assert_eq!(hello.slice_size, KOSM_BUS_BAR4_VDEC_SIZE);

    // Verify vdec_shm_fd is 4 MiB and maps valid VDEC TX/RX rings
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(vdec_shm_fd.as_raw_fd(), &mut st) }, 0);
    assert_eq!(st.st_size as u64, KOSM_BUS_BAR4_VDEC_SIZE);

    let view = MappedView::map_fd(vdec_shm_fd.as_raw_fd(), KOSM_BUS_BAR4_VDEC_SIZE as usize);
    let tx = view.ring_hdr(KOSM_STREAM_VDEC_TX_OFFSET as usize);
    let rx = view.ring_hdr(KOSM_STREAM_VDEC_RX_OFFSET as usize);
    assert_eq!(tx.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(tx.capacity.load(Ordering::Relaxed), KOSM_STREAM_VDEC_TX_DATA_SIZE);
    assert_eq!(rx.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(rx.capacity.load(Ordering::Relaxed), KOSM_STREAM_VDEC_RX_DATA_SIZE);
    assert_eq!(tx.svc_state_load_u32(KOSM_STREAM_STATE_DIRECT_SHM_OFF, Ordering::Acquire), 1);

    // Wait for host_connected = 1 and initial connect MSI-X 13
    let c1 = msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_VDEC), 1, Duration::from_secs(2));
    assert!(c1 >= 1);
    assert_eq!(tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    // Doorbell Page 4 queue 6 & queue 7 wake kick_rx_fd
    host.doorbell_kick(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_VDEC * 2, 0);
    let mut pfd = libc::pollfd { fd: kick_rx_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1);
    let mut b = [0u8; 8];
    assert!(unsafe { libc::read(kick_rx_fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } >= 1);

    host.doorbell_kick(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_VDEC * 2 + 1, 0);
    assert_eq!(unsafe { libc::poll(&mut pfd, 1, 1000) }, 1);
    assert!(unsafe { libc::read(kick_rx_fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) } >= 1);

    // Writing irq_tx_fd raises MSI-X 13
    let prev_irqs = msix.count(u32::from(KOSM_BUS_MSIX_STREAM_VDEC));
    let wake = [1u8; 1];
    assert_eq!(unsafe { libc::write(irq_tx_fd.as_raw_fd(), wake.as_ptr().cast(), 1) }, 1);
    assert!(
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_VDEC), prev_irqs + 1, Duration::from_secs(2),)
            > prev_irqs
    );

    // Simulate crash-restart: drop client1 and its FDs -> host_connected -> 0, epoch bumps
    let epoch_before = tx.epoch.load(Ordering::Acquire);
    drop(irq_tx_fd);
    drop(kick_rx_fd);
    drop(client1);

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 0 {
        assert!(Instant::now() < deadline, "vdec host_connected did not clear on crash");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(tx.epoch.load(Ordering::Acquire) > epoch_before);

    // Reconnect client2 -> fresh SCM_RIGHTS handshake + working IRQ path
    let client2 = UnixStream::connect(&sock_path).expect("connect vdec.sock #2");
    client2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (hello2, [_shm2, _kick2, irq_tx2]) = recv_vdec_hello(&client2);
    assert_eq!(hello2, hello);

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 1 {
        assert!(Instant::now() < deadline, "vdec host_connected did not restore on reconnect");
        thread::sleep(Duration::from_millis(5));
    }
    let prev2 = msix.count(u32::from(KOSM_BUS_MSIX_STREAM_VDEC));
    assert_eq!(unsafe { libc::write(irq_tx2.as_raw_fd(), wake.as_ptr().cast(), 1) }, 1);
    assert!(
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_VDEC), prev2 + 1, Duration::from_secs(2),) > prev2
    );
}

#[test]
fn fs_net_audio_config_ffi_slices_and_audio_mixer() {
    let dir = TempRunDir::new("w2cfg");
    let c_dir = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let c_share = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
    let c_tag = CString::new("share0").unwrap();
    let c_unix = CString::new("/tmp/guestfwd.sock").unwrap();

    let fs_cfg = KosmBusFsConfig {
        share_path: c_share.as_ptr(),
        fsd_bin: std::ptr::null(),
        tag: c_tag.as_ptr(),
        cache_ms: 1000,
        writable: true,
        project: false,
        noflush: true,
        quarantine: false,
    };
    let host_fwds = [KosmBusNetHostFwd { host_port: 2223, guest_port: 22, udp: false, _pad: [0; 3] }];
    let guest_fwds = [KosmBusNetGuestFwd {
        guest_ipv4: KOSM_NET_DEFAULT_GUEST_IPV4,
        guest_port: 80,
        _pad: 0,
        unix_path: c_unix.as_ptr(),
    }];
    let net_cfg = KosmBusNetConfig {
        mac: [0x52, 0x54, 0x00, 0xde, 0xad, 0xbe],
        num_queues: 2,
        mtu: 32_768,
        host_loopback: false,
        _pad: [0; 3],
        host_fwds: host_fwds.as_ptr(),
        host_fwd_count: host_fwds.len(),
        guest_fwds: guest_fwds.as_ptr(),
        guest_fwd_count: guest_fwds.len(),
    };
    let audio_cfg = KosmBusAudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 180,
        initial_muted: false,
        enable_capture: true,
        _pad: [0; 3],
    };
    let cfg = KosmBusHostConfig {
        run_dir: c_dir.as_ptr(),
        service_mask: KOSM_BUS_HOST_SVC_FS | KOSM_BUS_HOST_SVC_NET | KOSM_BUS_HOST_SVC_AUDIO,
        _reserved: 0,
        raise_msix: None,
        clock_offset: None,
        opaque: std::ptr::null_mut(),
        fs: &fs_cfg,
        net: &net_cfg,
        audio: &audio_cfg,
    };

    let mut err_buf = [0 as c_char; 256];
    let host = unsafe { kosm_bus_host_create(&cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    assert!(!host.is_null(), "create failed: {:?}", unsafe { CStr::from_ptr(err_buf.as_ptr()) });

    // Offered features advertise FS, Net, and Audio
    let offered = unsafe { kosm_bus_host_mmio_read(host, u64::from(KOSM_BUS_REG_FEATURES_LO), 8) };
    assert_ne!(offered & KOSM_BUS_F_SVC_FS, 0);
    assert_ne!(offered & KOSM_BUS_F_SVC_NET, 0);
    assert_ne!(offered & KOSM_BUS_F_SVC_AUDIO, 0);

    // 4 slices: FS, Net, Audio, Admin
    let mut slices = [KosmBusSliceInfo { fd: -1, bar4_offset: 0, size: 0, service_id: 0, slice_id: 0 }; 8];
    let n_slices = unsafe { kosm_bus_host_list_slices(host, slices.as_mut_ptr(), slices.len()) };
    assert_eq!(n_slices, 4);

    // Doorbells: FS (2) + Net (2 TX + 2 RX = 4) + Audio (2) = 8
    let n_dbs = unsafe { kosm_bus_host_list_doorbells(host, std::ptr::null_mut(), 0) };
    assert_eq!(n_dbs, 8);

    // Inspect mapped FS, Net, Audio headers
    let fs_slice = slices[..n_slices].iter().find(|s| s.service_id == KOSM_BUS_SVC_FS).unwrap();
    let fs_view = MappedView::map_fd(fs_slice.fd, fs_slice.size as usize);
    let fs_hdr = fs_view.fs_ctrl_header();
    assert_eq!(fs_hdr.magic.load(Ordering::Acquire), KOSM_FS_CTRL_MAGIC);
    assert_eq!(&fs_hdr.tag_bytes()[..7], b"share0\0");

    let net_slice = slices[..n_slices].iter().find(|s| s.service_id == KOSM_BUS_SVC_NET).unwrap();
    let net_view = MappedView::map_fd(net_slice.fd, net_slice.size as usize);
    let net_hdr = net_view.net_header();
    assert_eq!(net_hdr.magic.load(Ordering::Acquire), KOSM_NET_MAGIC);
    assert_eq!(net_hdr.mac_bytes(), [0x52, 0x54, 0x00, 0xde, 0xad, 0xbe]);
    assert_eq!(net_hdr.num_queues.load(Ordering::Acquire), 2);

    let audio_slice = slices[..n_slices].iter().find(|s| s.service_id == KOSM_BUS_SVC_AUDIO).unwrap();
    let audio_view = MappedView::map_fd(audio_slice.fd, audio_slice.size as usize);
    let audio_hdr = audio_view.audio_header();
    assert_eq!(audio_hdr.magic.load(Ordering::Acquire), KOSM_AUDIO_MAGIC);

    // Atomic mixer read + write via C FFI
    let mut out_lvl = 0u8;
    let mut out_muted = true;
    assert!(unsafe { kosm_bus_host_audio_mixer(host, false, 0, false, &mut out_lvl, &mut out_muted) });
    assert_eq!(out_lvl, 180);
    assert!(!out_muted);

    assert!(unsafe { kosm_bus_host_audio_mixer(host, true, 96, true, &mut out_lvl, &mut out_muted) });
    assert_eq!(out_lvl, 96);
    assert!(out_muted);
    assert_eq!(audio_hdr.mixer_volume.load(Ordering::Acquire), 96);
    assert_eq!(audio_hdr.mixer_muted.load(Ordering::Acquire), 1);

    unsafe {
        kosm_bus_host_destroy(host);
    }
}
