// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Files that travel with a frame, and the replies to them.

use super::*;

pub(super) fn with_files(socket: &UnixStream, bytes: &[u8], fds: &[RawFd]) {
    let len = size_of_val(fds) as u32;
    let mut control = [0u64; 8];
    let mut iov = libc::iovec { iov_base: bytes.as_ptr().cast_mut().cast(), iov_len: bytes.len() };
    // SAFETY: The control buffer is aligned and big enough for a header and the supplied
    // raw descriptors. Both it and the data slice remain live for sendmsg.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        let size = libc::CMSG_SPACE(len) as usize;
        assert!(size <= size_of_val(&control));
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size as _;
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(len) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(cmsg).cast(), fds.len());
        assert_eq!(
            libc::sendmsg(socket.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL),
            bytes.len() as isize
        );
    }
}

pub(super) fn window_frame(event: u16, gpa: u64, size: u64) -> Vec<u8> {
    frame(FrameKind::Other(event), 0, 0, &[gpa.to_le_bytes(), size.to_le_bytes()].concat())
}

#[test]
fn files_travel_with_their_own_frames_and_restore_ack_follows_remap() {
    let (window, mapper) = window();
    let mut bridge = Bridge::open(4096, Some(window));
    let daemon_tx = bridge.request(7);
    let page = host_page_size() as u64;
    let gpa = BASE + page;
    let arena = BASE + 5 * page;
    let dmabuf = memfd(page as usize, 0, 0x71);
    let backing = memfd(page as usize, 0, 0x82);
    bridge.daemon.write_all(&frame(FrameKind::Inband, 0, 0, b"start")).unwrap();
    let overlay = window_frame(0xf011, gpa, page);
    with_files(&bridge.daemon, &overlay[..1], &[dmabuf.as_raw_fd()]);
    bridge.daemon.write_all(&overlay[1..]).unwrap();
    with_files(&bridge.daemon, &window_frame(0xf010, arena, page), &[backing.as_raw_fd()]);
    drop((dmabuf, backing));
    bridge.daemon.write_all(&frame(FrameKind::Completion, 0, daemon_tx, b"locked")).unwrap();
    assert_eq!(bridge.receive().payload, b"start");
    assert_eq!(bridge.receive().payload, b"locked");
    assert_eq!(mapper.mappings().len(), 2);
    assert_eq!(mapped_byte(&mapper, gpa), 0x71);
    assert_eq!(mapped_byte(&mapper, arena), 0x82);
    bridge.daemon.write_all(&window_frame(0xf012, gpa, page)).unwrap();
    assert_event(&bridge.daemon, FrameKind::Other(0xf013), 0, &gpa.to_le_bytes());
    assert_eq!(mapped_byte(&mapper, gpa), 0x42);
    drop(bridge);
    assert!(mapper.mappings().is_empty());
}

#[test]
fn bad_restore_never_releases_the_range_to_the_daemon() {
    let (window, mapper) = window();
    let mut bridge = Bridge::open(4096, Some(window));
    bridge.daemon.write_all(&window_frame(0xf012, BASE + 1, host_page_size() as u64)).unwrap();
    bridge.wait_closed();
    assert_eq!(mapper.mappings().len(), 1);
}

#[test]
fn unexpected_duplicate_or_truncated_rights_close_every_fd() {
    for count in [1, 2, 8] {
        let bridge = Bridge::open(4096, None);
        let (passed, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        with_files(&bridge.daemon, &frame(FrameKind::Inband, 0, 0, &[]), &vec![passed.as_raw_fd(); count]);
        drop(passed);
        bridge.wait_closed();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0, "leaked one of {count} received files");
        assert!(bridge.guest.pop_to_guest().is_none());
    }
}

#[test]
fn missing_rights_rejects_a_window_map() {
    let (window, _) = window();
    let mut bridge = Bridge::open(4096, Some(window));
    bridge.daemon.write_all(&window_frame(0xf011, BASE, host_page_size() as u64)).unwrap();
    bridge.wait_closed();
}

#[test]
fn global_and_vgpu_use_the_same_window_and_reply_on_the_requesting_socket() {
    let (window, mapper) = window();
    let (stream, mut global) = UnixStream::pair().unwrap();
    global.set_read_timeout(Some(TIMEOUT)).unwrap();
    let device = GpupvChannelDevice::from_stream_deferred(
        stream,
        GpupvChannelConfig::global("global.sock".into()),
        Some(window.clone()),
    )
    .unwrap();
    let guest = InMemoryVmbusChannel::new(1, 1024);
    device.start_worker().unwrap();
    device.on_open(guest.handle(), &[0; 120]).unwrap();
    assert_event(&global, FrameKind::ChannelOpened, ASKS | 0x100, &[]);
    let mut vgpu = Bridge::open(1024, Some(window));
    let page = host_page_size() as u64;
    let gpa = BASE + page;
    let fd = memfd(page as usize, 0, 0x75);
    let first = BASE + 3 * page;
    with_files(&global, &window_frame(0xf010, first, page), &[fd.as_raw_fd()]);
    global.write_all(&window_frame(0xf012, BASE, page)).unwrap();
    assert_event(&global, FrameKind::Other(0xf013), 0, &BASE.to_le_bytes());
    let daemon_tx = vgpu.request(1);
    for arena in [first + page, first + 2 * page] {
        with_files(&vgpu.daemon, &window_frame(0xf010, arena, page), &[fd.as_raw_fd()]);
    }
    with_files(&vgpu.daemon, &window_frame(0xf011, gpa, page), &[fd.as_raw_fd()]);
    vgpu.daemon.write_all(&frame(FrameKind::Completion, 0, daemon_tx, b"ready")).unwrap();
    assert_eq!(vgpu.receive().payload, b"ready");
    drop(vgpu);
    assert_eq!(mapped_byte(&mapper, gpa), 0x75);
    assert_eq!(mapper.mappings().len(), 3);
    assert_eq!(mapped_byte(&mapper, first), 0x75);
    assert_eq!(mapped_byte(&mapper, first + 2 * page), 0x75);
    global.write_all(&window_frame(0xf012, gpa, page)).unwrap();
    assert_event(&global, FrameKind::Other(0xf013), 0, &gpa.to_le_bytes());
    assert_eq!(mapped_byte(&mapper, gpa), 0x42);
    drop(device);
    assert!(mapper.mappings().is_empty());
}
