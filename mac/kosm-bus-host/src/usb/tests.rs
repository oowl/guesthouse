// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Mock-backend tests for `usb-helper` wire framing, lifecycle, and handle cleanup.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use super::helper::{BoundUsbHelper, UsbHelperConfig, UsbHelperServer, UsbHelperStop};
use super::proto::{
    MAX_USB_CONTROL_PAYLOAD_BYTES, MAX_USB_MSG_BYTES, MAX_USB_TRANSFER_PAYLOAD_BYTES, UsbRequest,
    UsbResponse, read_frame, write_frame,
};
use super::{UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHelperClient, UsbHostBackend, UsbTransferReply};

pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new() -> Self {
        // Keep sun_path short even on Darwin with a long TMPDIR.
        let dir = PathBuf::from(format!("/tmp/gh-usb-{:016x}", crate::shm::csprng_u64().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct MockState {
    opened: Vec<(u32, String, u16, u16)>,
    closed: Vec<u32>,
    reset_count: usize,
    nak_once: bool,
    stop_on_reset: Option<UsbHelperStop>,
}

struct MockBackend {
    st: Mutex<MockState>,
}

impl MockBackend {
    fn new() -> Self {
        Self { st: Mutex::new(MockState { nak_once: true, ..Default::default() }) }
    }
}

impl UsbHostBackend for MockBackend {
    fn open(
        &self,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(u32, UsbDeviceSpeed), String> {
        let mut st = self.st.lock().unwrap();
        let handle = (st.opened.len() as u32) + 1;
        st.opened.push((handle, device_id.to_owned(), vendor_id, product_id));
        Ok((handle, UsbDeviceSpeed::Super))
    }

    fn close(&self, handle: u32) {
        self.st.lock().unwrap().closed.push(handle);
    }

    fn reset(&self, _handle: u32) -> Result<(), String> {
        let mut st = self.st.lock().unwrap();
        st.reset_count += 1;
        if let Some(stop) = st.stop_on_reset.take() {
            stop.stop();
        }
        Ok(())
    }

    fn control(&self, _handle: u32, setup: [u8; 8], _data_out: &[u8]) -> Result<UsbControlReply, String> {
        if setup[1] == 0x06 {
            Ok(UsbControlReply::DataIn(vec![18, 0x01, 0x00, 0x03]))
        } else if setup[1] == 0xff {
            Ok(UsbControlReply::Stall)
        } else {
            Ok(UsbControlReply::Ack)
        }
    }

    fn transfer(
        &self,
        _handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        if ep_addr == 0x81 {
            let mut st = self.st.lock().unwrap();
            if st.nak_once {
                st.nak_once = false;
                return Ok(UsbTransferReply::Nak);
            }
            return Ok(UsbTransferReply::Data(vec![0xde, 0xad, 0xbe, 0xef]));
        }
        if ep_addr == 0x02 && !data_out.is_empty() {
            return Ok(UsbTransferReply::Data(Vec::new()));
        }
        if ep_addr == 0x83 {
            return Ok(UsbTransferReply::Data(vec![0; max_in_len]));
        }
        Ok(UsbTransferReply::Stall)
    }
}

#[test]
fn proto_roundtrip_and_oversize_frame_rejection() {
    let req = UsbRequest::Control { handle: 7, setup: [0x80, 6, 0, 1, 0, 0, 18, 0], data_out: vec![1, 2, 3] };
    let enc = req.encode().unwrap();
    assert_eq!(UsbRequest::decode(&enc).unwrap(), req);

    for req in [
        UsbRequest::Cancel { handle: 7, ep_addr: 0x81, keep: true },
        UsbRequest::Wait { millis: 1000 },
        UsbRequest::Kick,
    ] {
        assert_eq!(UsbRequest::decode(&req.encode().unwrap()).unwrap(), req);
    }
    let done = |reply| UsbResponse::Event(UsbEvent::Done { handle: 9, ep_addr: 0x81, reply });
    for rsp in [
        UsbResponse::Opened { handle: 9, speed: UsbDeviceSpeed::Super },
        UsbResponse::Pending,
        UsbResponse::Gone,
        done(UsbTransferReply::Data(vec![1, 2])),
        done(UsbTransferReply::Stall),
        UsbResponse::Event(UsbEvent::Unplugged { handle: 9 }),
        UsbResponse::Event(UsbEvent::Idle),
    ] {
        let bytes = rsp.encode().unwrap();
        assert_eq!(UsbResponse::decode(&bytes).unwrap(), rsp);
        assert!(bytes.len() < 6 || UsbResponse::decode(&bytes[..5]).is_err(), "cut short: {rsp:?}");
    }

    let oversized_len = ((MAX_USB_MSG_BYTES + 1) as u32).to_le_bytes();
    let mut cur = std::io::Cursor::new(oversized_len);
    assert!(read_frame(&mut cur).is_err());
}

#[test]
fn largest_transfer_and_control_payloads_fill_the_frame_exactly() {
    let transfer = |n| UsbRequest::Transfer { handle: 1, ep_addr: 2, data_out: vec![0; n], max_in_len: 0 };
    let control = |n| UsbRequest::Control { handle: 1, setup: [0; 8], data_out: vec![0; n] };
    assert_eq!(transfer(MAX_USB_TRANSFER_PAYLOAD_BYTES).encode().unwrap().len(), MAX_USB_MSG_BYTES);
    assert!(transfer(MAX_USB_TRANSFER_PAYLOAD_BYTES + 1).encode().is_err());
    assert_eq!(control(MAX_USB_CONTROL_PAYLOAD_BYTES).encode().unwrap().len(), MAX_USB_MSG_BYTES);
    assert!(control(MAX_USB_CONTROL_PAYLOAD_BYTES + 1).encode().is_err());
    assert!(UsbResponse::Data(vec![0; MAX_USB_TRANSFER_PAYLOAD_BYTES]).encode().is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn usbfs_endpoint_recipients_use_the_composite_owner_and_never_default_to_zero() {
    let endpoints = super::usbfs::parse_endpoints(&[
        9, 4, 0, 0, 1, 3, 0, 0, 0, // Interface 0
        7, 5, 0x01, 3, 8, 0, 1, // Endpoint 1 OUT
        9, 4, 2, 0, 1, 8, 6, 80, 0, // Interface 2
        7, 5, 0x81, 2, 0, 2, 0,
    ]);
    for setup in [
        [0x02, 1, 0, 0, 0x81, 0, 0, 0],    // CLEAR_FEATURE(ENDPOINT_HALT)
        [0x82, 0, 0, 0, 0x81, 0, 2, 0],    // GET_STATUS
        [0xc2, 0, 0, 0, 0x81, 0xaa, 2, 0], // Vendor request, high wIndex byte is unrelated.
    ] {
        assert_eq!(endpoints.control_interface(setup).unwrap(), Some(2));
    }
    assert_eq!(endpoints.control_interface([0x02, 1, 0, 0, 1, 0, 0, 0]).unwrap(), Some(0));
    for addr in [0, 0x80] {
        assert_eq!(endpoints.control_interface([0x82, 0, 0, 0, addr, 0, 2, 0]).unwrap(), None);
    }
    assert!(endpoints.control_interface([0x82, 0, 0, 0, 0x82, 0, 2, 0]).is_err());
    assert_eq!(endpoints.get(0x82).unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn usb_helper_server_and_client_roundtrip_and_auto_close_on_disconnect() {
    let dir = TestDir::new();
    let sock = dir.0.join("usb-sup.sock");
    let backend = Arc::new(MockBackend::new());
    let mut srv =
        UsbHelperServer::start(UsbHelperConfig { socket_path: sock.clone(), backend: backend.clone() })
            .unwrap();

    let client = UsbHelperClient::connect(&sock).unwrap();
    let (h, speed) = client.open("usb-0781-5581-0x01210000", 0x0781, 0x5581).unwrap();
    assert_eq!(h, 1);
    assert_eq!(speed, UsbDeviceSpeed::Super);

    assert_eq!(
        client.control(h, [0x80, 6, 0, 1, 0, 0, 4, 0], &[]).unwrap(),
        UsbControlReply::DataIn(vec![18, 0x01, 0x00, 0x03])
    );
    assert_eq!(client.control(h, [0x80, 0xff, 0, 0, 0, 0, 0, 0], &[]).unwrap(), UsbControlReply::Stall);
    assert_eq!(client.control(h, [0x00, 0x09, 1, 0, 0, 0, 0, 0], &[]).unwrap(), UsbControlReply::Ack);

    assert_eq!(client.transfer(h, 0x81, &[], 4).unwrap(), UsbTransferReply::Nak);
    assert_eq!(
        client.transfer(h, 0x81, &[], 4).unwrap(),
        UsbTransferReply::Data(vec![0xde, 0xad, 0xbe, 0xef])
    );
    assert_eq!(client.transfer(h, 0x02, b"hi", 0).unwrap(), UsbTransferReply::Data(Vec::new()));
    assert_eq!(client.transfer(h, 0x84, &[], 4).unwrap(), UsbTransferReply::Stall);
    client.reset(h).unwrap();
    client.close(h);
    client.close(h);
    assert!(client.reset(h).is_err());
    assert_eq!(backend.st.lock().unwrap().closed, vec![1]);

    // A second session can only be served once the first one's remaining handles are closed.
    assert_eq!(client.open("1:4", 1, 2).unwrap().0, 2);
    drop(client);
    let next = UsbHelperClient::connect(&sock).unwrap();
    assert!(next.transfer(2, 0x81, &[], 4).is_err());
    assert_eq!(next.open("1:4", 1, 2).unwrap().0, 3);
    assert_eq!(backend.st.lock().unwrap().closed, vec![1, 2]);
    srv.shutdown();
    assert!(!sock.exists());

    let st = backend.st.lock().unwrap();
    assert_eq!(st.reset_count, 1);
    assert_eq!(st.closed, vec![1, 2, 3]);
}

pub(super) fn with_mock_session(test: impl FnOnce(&UsbHelperClient)) {
    let dir = TestDir::new();
    let socket_path = dir.0.join("usb.sock");
    let backend = Arc::new(MockBackend::new());
    let mut server = UsbHelperServer::start(UsbHelperConfig {
        socket_path: socket_path.clone(),
        backend: backend.clone(),
    })
    .unwrap();
    let client = UsbHelperClient::connect(&socket_path).unwrap();
    test(&client);
    server.shutdown();
    let st = backend.st.lock().unwrap();
    assert_eq!(st.closed, st.opened.iter().map(|(h, ..)| *h).collect::<Vec<_>>());
}

#[test]
fn session_rejects_duplicate_devices_before_open() {
    with_mock_session(|client| {
        let first = client.open("1:1", 1, 2).unwrap().0;
        assert!(client.open("1:1", 1, 2).unwrap_err().contains("already open"));
        client.close(first);
        assert_eq!(client.open("1:1", 1, 2).unwrap().0, first + 1);
    });
}

#[test]
fn stop_takes_priority_over_pipelined_requests() {
    let dir = TestDir::new();
    let socket_path = dir.0.join("usb.sock");
    let backend = Arc::new(MockBackend::new());
    let bound =
        BoundUsbHelper::bind(UsbHelperConfig { socket_path: socket_path.clone(), backend: backend.clone() })
            .unwrap();
    backend.st.lock().unwrap().stop_on_reset = Some(bound.stop_handle());
    let mut peer = UnixStream::connect(&socket_path).unwrap();
    for request in [
        UsbRequest::Open { device_id: "1:1".into(), vendor_id: 1, product_id: 2 },
        UsbRequest::Reset { handle: 1 },
        UsbRequest::Reset { handle: 1 },
    ] {
        write_frame(&mut peer, &request.encode().unwrap()).unwrap();
    }
    bound.run().unwrap();
    let st = backend.st.lock().unwrap();
    assert_eq!(st.reset_count, 1);
    assert_eq!(st.closed, vec![1]);
}

#[test]
fn client_times_out_and_discards_a_stalled_session() {
    let dir = TestDir::new();
    let socket_path = dir.0.join("usb.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    let mut client = UsbHelperClient::connect(&socket_path).unwrap();
    client.rpc_timeout = Duration::from_millis(500);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let (tx, rx) = mpsc::channel();
    let call = std::thread::spawn(move || {
        tx.send(client.reset(42)).unwrap();
        client
    });
    assert!(read_frame(&mut peer).unwrap().is_some());
    peer.write_all(&[1, 0]).unwrap(); // Partial reply, then no further progress.
    let result = rx.recv_timeout(Duration::from_secs(3));
    drop(peer);
    let client = call.join().unwrap();
    assert!(result.expect("stalled usb-helper blocked the client").is_err());
    assert!(client.reset(42).unwrap_err().contains("disconnected"));
}

#[test]
fn frame_writes_resume_after_interrupted_writes_and_flushes() {
    #[derive(Default)]
    struct InterruptedWriter {
        bytes: Vec<u8>,
        interrupt: bool,
        flushed: bool,
    }

    impl Write for InterruptedWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.bytes.push(data[0]);
            Ok(1)
        }

        fn flush(&mut self) -> io::Result<()> {
            if !self.flushed {
                self.flushed = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        }
    }

    let mut writer = InterruptedWriter::default();
    write_frame(&mut writer, b"USB").unwrap();
    assert_eq!(writer.bytes, b"\x03\0\0\0USB");
}

#[test]
fn bind_publishes_private_socket_and_refuses_symlinks_and_regular_files() {
    let dir = TestDir::new();
    let sock = dir.0.join("run/usb.sock");
    let config = || UsbHelperConfig { socket_path: sock.clone(), backend: Arc::new(MockBackend::new()) };
    let bound = BoundUsbHelper::bind(config()).unwrap();
    assert_eq!(bound.socket_path(), sock);
    let meta = fs::symlink_metadata(&sock).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_dir(sock.parent().unwrap()).unwrap().count(), 1);
    #[cfg(target_os = "linux")]
    {
        // Linux remembers the address used for bind even after the socket was renamed.
        let peer = UnixStream::connect(&sock).unwrap().peer_addr().unwrap();
        let staging = peer.as_pathname().unwrap();
        assert_eq!(staging.parent(), sock.parent());
        assert_ne!(staging, sock);
        assert!(!staging.exists());
    }
    drop(bound);
    assert!(!sock.exists());

    let target = dir.0.join("target");
    symlink(&target, &sock).unwrap();
    assert_eq!(BoundUsbHelper::bind(config()).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(UsbHelperClient::connect(&sock).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read_link(&sock).unwrap(), target);
    fs::remove_file(&sock).unwrap();
    fs::write(&sock, b"keep").unwrap();
    assert_eq!(BoundUsbHelper::bind(config()).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&sock).unwrap(), b"keep");
}

#[cfg(target_os = "linux")]
fn thread_count() -> usize {
    fs::read_dir("/proc/self/task").unwrap().count()
}

#[cfg(target_os = "macos")]
fn thread_count() -> usize {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let len = size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: proc_pidinfo can write len bytes to info for the current process.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as i32,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            len,
        )
    };
    assert_eq!(written, len);
    // SAFETY: proc_pidinfo filled the complete structure.
    unsafe { info.assume_init() }.pti_threadnum as usize
}

#[test]
fn bind_does_not_start_threads_before_run() {
    // An isolated test process keeps other libtest workers out of the thread count.
    const CHILD: &str = "GH_USB_BIND_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "usb::tests::bind_does_not_start_threads_before_run"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let dir = TestDir::new();
    let config =
        UsbHelperConfig { socket_path: dir.0.join("usb.sock"), backend: Arc::new(MockBackend::new()) };
    let baseline = thread_count();
    let bound = BoundUsbHelper::bind(config).unwrap();
    let stop = bound.stop_handle();
    assert_eq!(thread_count(), baseline);
    stop.stop();
    bound.run().unwrap();
}

#[test]
fn stop_interrupts_partial_request_and_blocked_response() {
    for block_write in [false, true] {
        let dir = TestDir::new();
        let socket_path = dir.0.join("usb.sock");
        let backend = Arc::new(MockBackend::new());
        let bound = BoundUsbHelper::bind(UsbHelperConfig {
            socket_path: socket_path.clone(),
            backend: backend.clone(),
        })
        .unwrap();
        let stop = bound.stop_handle();
        let (done, finished) = mpsc::channel();
        let worker = std::thread::spawn(move || done.send(bound.run()).unwrap());
        let mut peer = UnixStream::connect(&socket_path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = UsbRequest::Open { device_id: "1:4".into(), vendor_id: 1, product_id: 2 };
        write_frame(&mut peer, &req.encode().unwrap()).unwrap();
        assert!(read_frame(&mut peer).unwrap().is_some());
        if block_write {
            let req = UsbRequest::Transfer {
                handle: 1,
                ep_addr: 0x83,
                data_out: vec![],
                max_in_len: 2 * 1024 * 1024,
            };
            write_frame(&mut peer, &req.encode().unwrap()).unwrap();
            peer.read_exact(&mut [0; 4]).unwrap(); // Leave the large reply unread.
        } else {
            peer.write_all(&[5, 0, 0, 0, 2]).unwrap(); // Close with the handle still missing.
        }
        stop.stop();
        let result = finished.recv_timeout(Duration::from_secs(2));
        drop(peer);
        worker.join().unwrap();
        result.expect("shutdown waited for the peer").unwrap();
        assert_eq!(backend.st.lock().unwrap().closed, vec![1]);
        assert!(!socket_path.exists());
    }
}
