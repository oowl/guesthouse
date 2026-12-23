// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What usbfs is asked, and what its answers become.

use super::descriptors::*;
use super::*;
use crate::usb::proto::MAX_USB_MSG_BYTES;
use std::os::unix::net::UnixStream;

#[test]
#[cfg(all(target_pointer_width = "64", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn linux_usbdevice_fs_abi() {
    use std::mem::offset_of;

    assert_eq!(size_of::<CtrlTransfer>(), 24);
    assert_eq!(offset_of!(CtrlTransfer, value), 2);
    assert_eq!(offset_of!(CtrlTransfer, index), 4);
    assert_eq!(offset_of!(CtrlTransfer, length), 6);
    assert_eq!(offset_of!(CtrlTransfer, timeout), 8);
    assert_eq!(offset_of!(CtrlTransfer, data), 16);
    assert_eq!(size_of::<SetInterface>(), 8);
    assert_eq!(size_of::<DisconnectClaim>(), 264);
    assert_eq!(offset_of!(DisconnectClaim, driver), 8);
    assert_eq!(size_of::<UsbdevfsIoctl>(), 16);
    assert_eq!(offset_of!(UsbdevfsIoctl, ifno), 0);
    assert_eq!(offset_of!(UsbdevfsIoctl, ioctl_code), 4);
    assert_eq!(offset_of!(UsbdevfsIoctl, data), 8);

    assert_eq!(USBDEVFS_CONTROL as u32, 0xc018_5500);
    assert_eq!(USBDEVFS_RESETEP as u32, 0x8004_5503);
    assert_eq!(USBDEVFS_SETINTERFACE as u32, 0x8008_5504);
    assert_eq!(USBDEVFS_SETCONFIGURATION as u32, 0x8004_5505);
    assert_eq!(USBDEVFS_CLAIMINTERFACE as u32, 0x8004_550f);
    assert_eq!(USBDEVFS_RELEASEINTERFACE as u32, 0x8004_5510);
    assert_eq!(USBDEVFS_IOCTL as u32, 0xc010_5512);
    assert_eq!(USBDEVFS_RESET as u32, 0x5514);
    assert_eq!(USBDEVFS_CONNECT as u32, 0x5517);
    assert_eq!(USBDEVFS_DISCONNECT_CLAIM as u32, 0x8108_551b);
    assert_eq!(USBDEVFS_GET_SPEED as u32, 0x551f);
}

#[test]
fn session_caps_simultaneous_usbfs_handles_and_reuses_capacity_after_close() {
    crate::usb::tests::with_mock_session(|client| {
        for i in 1..=32 {
            assert_eq!(client.open(&format!("1:{i}"), 1, 2).unwrap().0, i);
        }
        assert!(client.open("1:33", 1, 2).unwrap_err().contains("limit"));
        client.close(1);
        assert_eq!(client.open("1:33", 1, 2).unwrap().0, 33);
    });
}

#[test]
fn composite_endpoints_belong_to_the_active_configuration_and_interface() {
    let dir = crate::usb::tests::TestDir::new();
    let path = dir.0.join("descriptors");
    let mut bytes = vec![0; 18];
    bytes.extend([9, 2, 25, 0, 1, 1, 0, 0x80, 50]);
    bytes.extend([9, 4, 9, 0, 1, 3, 0, 0, 0]);
    bytes.extend([7, 5, 0x81, 3, 64, 0, 1]);
    bytes.extend([9, 2, 52, 0, 2, 7, 0, 0x80, 50]);
    bytes.extend([9, 4, 1, 0, 1, 3, 0, 0, 0]);
    bytes.extend([4, 0x24, 1, 2]); // Class-specific descriptor.
    bytes.extend([7, 5, 0x81, 3, 64, 0, 1]);
    bytes.extend([9, 4, 3, 0, 2, 8, 6, 80, 0]);
    bytes.extend([7, 5, 0x01, 2, 64, 0, 0]);
    bytes.extend([7, 5, 0x82, 2, 64, 0, 0]);
    std::fs::write(&path, bytes).unwrap();
    let file = File::open(path).unwrap();
    let owners = |config| {
        read_endpoints(&file, 2, config)
            .unwrap()
            .active
            .into_iter()
            .map(|(addr, ep)| (addr, ep.interface))
            .collect::<HashMap<_, _>>()
    };
    assert_eq!(owners(Some(1)), HashMap::from([(0x81, 9)]));
    assert_eq!(owners(Some(7)), HashMap::from([(0x81, 1), (0x01, 3), (0x82, 3)]));
    assert_eq!(parse_interfaces(&read_config_descriptors(&file, 2, Some(7)).unwrap().unwrap()), vec![1, 3]);
    assert!(owners(Some(0)).is_empty());
    assert!(owners(None).is_empty());
    assert!(parse_endpoints(&[0, 4, 0, 5]).active.is_empty());
    assert!(parse_endpoints(&[9, 4, 1]).active.is_empty());
    assert!(parse_endpoints(&[2, 4, 7, 5, 0x81, 3, 64, 0, 1]).active.is_empty());
}

#[test]
fn set_configuration_detach_releases_and_records_detached_interfaces_or_fails_on_usbfs_ebusy() {
    let mut detached = HashSet::new();
    let ops = std::cell::RefCell::new(Vec::new());
    detach_interfaces_with(
        &[0, 2, 5],
        &mut detached,
        |iface| {
            ops.borrow_mut().push(("disconnect_claim", iface));
            if iface == 2 {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            }
            Ok(())
        },
        |iface| ops.borrow_mut().push(("release", iface)),
    )
    .unwrap();
    assert_eq!(
        *ops.borrow(),
        vec![
            ("disconnect_claim", 0),
            ("release", 0),
            ("disconnect_claim", 2),
            ("disconnect_claim", 5),
            ("release", 5),
        ]
    );
    assert_eq!(detached, HashSet::from([0, 5]));

    // Another usbfs client holding interface 3 returns EBUSY: fail closed without releasing
    // interface 3 or adding it to `detached`, while preserving interface 1 for Drop reattach.
    let mut detached = HashSet::new();
    let ops = std::cell::RefCell::new(Vec::new());
    let err = detach_interfaces_with(
        &[1, 3, 4],
        &mut detached,
        |iface| {
            ops.borrow_mut().push(("disconnect_claim", iface));
            if iface == 3 {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            Ok(())
        },
        |iface| ops.borrow_mut().push(("release", iface)),
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EBUSY));
    assert_eq!(*ops.borrow(), vec![("disconnect_claim", 1), ("release", 1), ("disconnect_claim", 3)]);
    assert_eq!(detached, HashSet::from([1]));
}

#[test]
fn interface_claims_include_vendor_requests_in_both_directions() {
    let endpoints = Endpoints::default();
    for request_type in [0x01, 0x81, 0x21, 0xa1, 0x41, 0xc1] {
        assert_eq!(endpoints.control_interface([request_type, 0, 0, 0, 7, 0xaa, 0, 0]).unwrap(), Some(7));
    }
    for request_type in [0x00, 0x80, 0x40] {
        assert_eq!(endpoints.control_interface([request_type, 0, 0, 0, 7, 0, 0, 0]).unwrap(), None);
    }
}

#[test]
fn usbfs_paths_only_accept_bus_and_device_numbers() {
    for (id, path) in [
        ("1:4", "/dev/bus/usb/001/004"),
        ("001:004", "/dev/bus/usb/001/004"),
        ("002:015", "/dev/bus/usb/002/015"),
        ("/dev/bus/usb/001/004", "/dev/bus/usb/001/004"),
        ("255:127", "/dev/bus/usb/255/127"),
    ] {
        assert_eq!(parse_usbfs_device_path(id).unwrap(), Path::new(path));
    }
    for id in [
        "",
        "../etc/passwd",
        "/dev/null",
        "0:1",
        "1:0",
        "1:128",
        "256:1",
        "+1:4",
        "1:+4",
        "1:4 ",
        "１:4",
        "1:4\0",
        "1:4:5",
        "dev/bus/usb/001/004",
        "/dev/bus/usb/1/4",
        "/dev/bus/usb/001/004/extra",
        "/dev/bus/usb/001/004/",
        "/dev/bus/usb/001/../004",
        "/dev/bus/usb/001//004",
        "/dev/bus/usb/000/004",
        "/dev/bus/usb/001/128",
    ] {
        assert!(parse_usbfs_device_path(id).is_err(), "accepted {id:?}");
    }
}

#[test]
fn opens_only_character_devices_without_following_symlinks() {
    let dir = crate::usb::tests::TestDir::new();
    let file = dir.0.join("004");
    std::fs::write(&file, [18, 1, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    let err = OpenUsbDevice::open(&file, 1, 2).err().unwrap();
    assert!(err.contains("character device"), "{err}");
    let link = dir.0.join("005");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let err = OpenUsbDevice::open(&link, 1, 2).err().unwrap();
    assert!(err.starts_with("open "), "{err}");
    let fifo = dir.0.join("006");
    let name = crate::shm::c_path(&fifo).unwrap();
    // SAFETY: name points to a NUL-terminated path in the private test directory.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(OpenUsbDevice::open(&fifo, 1, 2).err().unwrap().contains("character device"));
    let socket = dir.0.join("007");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert!(OpenUsbDevice::open(&socket, 1, 2).is_err());
    // A character device that cannot supply a complete descriptor fails before GET_SPEED.
    assert!(OpenUsbDevice::open(Path::new("/dev/null"), 0, 0).is_err());
}

#[test]
fn descriptor_requires_matching_little_endian_vid_pid_and_header() {
    let mut desc = [0; 18];
    desc[..2].copy_from_slice(&[18, 1]);
    desc[8..12].copy_from_slice(&[0x81, 0x07, 0x34, 0x12]);
    verify_descriptor(&desc, 0x0781, 0x1234).unwrap();
    assert!(verify_descriptor(&desc, 0x8107, 0x1234).is_err());
    assert!(verify_descriptor(&desc, 0x0781, 0x3412).is_err());
    desc[1] = 2;
    assert!(verify_descriptor(&desc, 0x0781, 0x1234).is_err());
    desc[..2].copy_from_slice(&[17, 1]);
    assert!(verify_descriptor(&desc, 0x0781, 0x1234).is_err());
}

fn failure(errno: i32) -> io::Result<usize> {
    Err(io::Error::from_raw_os_error(errno))
}

#[test]
fn kernel_speed_ids_and_unsupported_ioctl_fallback() {
    use UsbDeviceSpeed::*;
    for (raw, expected) in [(1, Low), (2, Full), (3, High), (5, Super), (6, Super)] {
        assert_eq!(device_speed(Ok(raw)).unwrap(), expected);
    }
    for errno in [libc::ENOTTY, libc::EINVAL] {
        assert_eq!(device_speed(failure(errno)).unwrap(), High);
    }
    assert_eq!(device_speed(failure(libc::ENODEV)).unwrap_err().raw_os_error(), Some(libc::ENODEV));
}

#[test]
fn requests_made_at_once_tell_a_stall_from_a_failure() {
    assert_eq!(control_reply(Ok(0), 0).unwrap(), UsbControlReply::Ack);
    assert_eq!(control_reply(failure(libc::EPIPE), 0).unwrap(), UsbControlReply::Stall);
    assert!(control_reply(Ok(1), 2).is_err());
    assert!(control_reply(failure(libc::ETIMEDOUT), 0).is_err());
    assert!(is_gone(&control_reply(failure(libc::ENODEV), 0).unwrap_err()));
}

#[test]
fn the_largest_read_fits_the_event_that_tells_of_it() {
    let reply = UsbTransferReply::Data(vec![0; MAX_USB_TRANSFER_PAYLOAD_BYTES]);
    let event = UsbEvent::Done { handle: u32::MAX, ep_addr: 0x8f, reply };
    let frame = crate::usb::proto::UsbResponse::Event(event).encode().unwrap();
    assert!(frame.len() <= MAX_USB_MSG_BYTES);
}

#[test]
fn endpoints_are_asked_as_their_descriptors_say_and_isochronous_ones_not_at_all() {
    let endpoints = parse_endpoints(&[
        9, 4, 0, 0, 3, 0xff, 0, 0, 0, // Interface 0, and its endpoints
        7, 5, 0x81, 3, 8, 0, 1, // interrupt
        7, 5, 0x82, 2, 0, 2, 0, // bulk
        7, 5, 0x83, 5, 0, 2, 1, // isochronous, asynchronous
    ]);
    for (addr, kind, packet) in
        [(0x81, Some(Kind::Interrupt), 8), (0x82, Some(Kind::Bulk), 512), (0x83, None, 512)]
    {
        let endpoint = endpoints.get(addr).unwrap();
        assert_eq!((endpoint.kind(), endpoint.packet()), (kind, packet));
    }
    // Three of 1024 bytes at a time.
    let fast = parse_endpoints(&[9, 4, 0, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x81, 3, 0, 0x14, 1]);
    assert_eq!(fast.get(0x81).unwrap().packet(), 3072);
}

#[test]
fn only_devices_that_stream_sound_or_video_are_refused() {
    let device = |class, attributes| {
        [
            &[9, 4, 0, 0, 1, 3, 1, 1, 0][..], // A keyboard beside it.
            &[7, 5, 0x81, 3, 8, 0, 1],
            &[9, 4, 1, 1, 1, class, 2, 0, 0],
            &[7, 5, 0x82, attributes, 0, 1, 1],
        ]
        .concat()
    };
    assert!(streams(&device(0x01, 0x05)), "a headset");
    assert!(streams(&device(0x0e, 0x01)), "a camera");
    assert!(!streams(&device(0x0e, 0x02)), "a camera that sends its picture as bulk data");
    assert!(!streams(&device(0xe0, 0x01)), "a Bluetooth adapter");
    assert!(!streams(&device(0x0b, 0x02)), "a smart card reader");
    assert!(!streams(&[9, 4, 0, 0]) && !streams(&[2, 5, 9, 4]) && !streams(&[0, 0]), "a broken one");
}

#[test]
fn what_waits_for_all_devices_together_is_bounded() {
    let backend = UsbFsBackend::new();
    let mut device = test_device(File::open("/dev/null").unwrap());
    device.endpoints = parse_endpoints(&[9, 4, 0, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x81, 2, 0, 2, 0]);
    let handle = backend.insert(device).unwrap();
    assert!(room_for(&backend.devices(), handle, 0x81, MAX_PENDING_BYTES).is_ok());
    assert!(room_for(&backend.devices(), handle, 0x81, MAX_PENDING_BYTES + 1).is_err());
    // It would be given to the kernel, which has no usbfs behind this file.
    let error = backend.transfer(handle, 0x81, &[], usize::MAX).unwrap_err();
    assert!(error.contains(&io::Error::from_raw_os_error(libc::ENOTTY).to_string()), "{error}");
}

#[test]
fn a_guest_that_holds_all_it_may_can_still_go_on_with_what_it_stopped() {
    let backend = UsbFsBackend::new();
    let length = MAX_USB_TRANSFER_PAYLOAD_BYTES;
    let handles: Vec<u32> = (0..MAX_PENDING_BYTES / length)
        .map(|_| {
            let mut device = test_device(File::open("/dev/null").unwrap());
            device.endpoints = parse_endpoints(&[
                9, 4, 0, 0, 2, 0xff, 0, 0, 0, // Interface 0, and its endpoints
                7, 5, 0x81, 2, 0, 2, 0, 7, 5, 0x82, 2, 0, 2, 0,
            ]);
            device.claimed.push(0);
            urbs::tests::stopped_read(&mut device.urbs, 0x81, length);
            backend.insert(device).unwrap()
        })
        .collect();
    let more = backend.transfer(handles[0], 0x82, &[], length).unwrap_err();
    assert!(more.contains("too much data"), "{more}");
    for handle in handles {
        let UsbTransferReply::Data(data) = backend.transfer(handle, 0x81, &[], length).unwrap() else {
            panic!("the read had ended")
        };
        assert_eq!(data.len(), length);
    }
    assert_eq!(backend.devices().values().map(|device| device.urbs.bytes()).sum::<usize>(), 0);
}

#[test]
fn the_kernel_s_room_is_shared_by_all_devices_of_a_guest() {
    let backend = UsbFsBackend::new();
    let handles = [0; 2].map(|_| {
        let mut device = test_device(File::open("/dev/null").unwrap());
        urbs::tests::open_read(&mut device.urbs, 0x81, 1024 * 1024);
        backend.insert(device).unwrap()
    });
    let devices = backend.devices();
    for handle in handles {
        assert_eq!(kernel_limit(&devices, handle), MAX_KERNEL_BYTES - 1024 * 1024);
    }
    assert_eq!(kernel_limit(&devices, 9), MAX_KERNEL_BYTES - 2 * 1024 * 1024);
    // Far less than the kernel has for all.
    const { assert!(MAX_KERNEL_BYTES <= 16 * 1024 * 1024 / 4) };
}

#[test]
fn rejects_invalid_lengths_endpoints_and_stale_handles() {
    let backend = UsbFsBackend::new();
    for (setup, payload) in [
        ([0, 9, 1, 0, 0, 0, 0, 0], &[1][..]),
        ([0, 0, 0, 0, 0, 0, 1, 0], &[]),
        ([0x80, 6, 0, 1, 0, 0, 1, 0], &[1]),
    ] {
        assert!(backend.control(1, setup, payload).unwrap_err().contains("wLength"));
    }
    for ep in [0, 0x80, 0xf1] {
        assert!(backend.transfer(1, ep, &[], 0).unwrap_err().contains("endpoint address"));
    }
    let oversized = vec![0; MAX_USB_MSG_BYTES + 1];
    assert!(backend.transfer(1, 1, &oversized, 0).unwrap_err().contains("payload"));
    assert!(backend.reset(0).is_err());
    assert!(backend.control(1, [0; 8], &[]).is_err());
    assert!(backend.transfer(1, 0x81, &[], usize::MAX).is_err());
}

fn test_device(fd: File) -> OpenUsbDevice {
    OpenUsbDevice {
        fd,
        config_count: 0,
        endpoints: Endpoints::default(),
        claimed: Vec::new(),
        detached: HashSet::new(),
        urbs: Urbs::default(),
    }
}

#[test]
fn unknown_endpoints_fail_before_any_claim_ioctl() {
    let backend = UsbFsBackend::new();
    let handle = backend.insert(test_device(File::open("/dev/null").unwrap())).unwrap();
    // Any actual claim on this dummy fd would return ENOTTY instead.
    let error = backend.transfer(handle, 0x82, &[], 4).unwrap_err();
    assert!(error.contains("missing from active configuration"), "{error}");
    let error = backend.control(handle, [0x02, 1, 0, 0, 0x82, 0, 0, 0], &[]).unwrap_err();
    assert!(error.contains("missing from active configuration"), "{error}");
    assert!(backend.devices()[&handle].claimed.is_empty());
}

#[test]
fn handles_are_monotonic_and_close_and_drop_release_the_fd() {
    use std::io::Read;
    use std::time::Duration;

    let backend = UsbFsBackend::default();
    let add_device = || {
        let (fd, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let id = backend.insert(test_device(std::os::fd::OwnedFd::from(fd).into())).unwrap();
        (id, peer)
    };
    let (first, mut peer) = add_device();
    assert_eq!(first, 1);
    backend.close(first);
    backend.close(first);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    let (second, mut peer) = add_device();
    assert_eq!(second, 2);
    assert!(backend.reset(first).is_err());
    drop(backend);
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
}
