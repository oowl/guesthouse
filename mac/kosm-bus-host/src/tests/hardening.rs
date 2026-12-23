// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Wave 2A WS-E security and performance regression tests:
//! - `PERF-04`: anonymous SHM uses POSIX `shm_open`+`shm_unlink` (`PROX_FDTYPE_PSHM`)
//!   with CSPRNG names, `FD_CLOEXEC`, and zero APFS files left on disk.
//! - `SEC-KB-08`: `run_dir` validation, atomic `0600` socket binding, `getpeereid()`
//!   peer-UID verification, and `VdecBridge` fresh per-client `kick_pipe`/`irq_pipe`
//!   revocation on reconnect.
//! - `SEC-KB-09` & `SEC-KB-13`: atomic SHM payload helpers, host-private clock seqlock
//!   sequence, and host-private stream cursors resistant to guest BAR 4 tampering.

use super::{MappedView, MsixRecorder, TempRunDir, make_host};
use crate::shm::{
    ShmRegion, UnixStreamListener, csprng_u64, set_nosigpipe, shm_read_bytes, shm_write_bytes,
    shm_zero_bytes, verify_peer_uid,
};
use crate::vdec_bridge::VdecBridge;
use crate::{
    HostCallbacks, HostConfig, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_INPUT, KOSM_BUS_HOST_SVC_NET,
    KOSM_BUS_HOST_SVC_STREAM, KosmBusHost, RaiseMsixHandler,
};
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_STREAM_OFFSET, KOSM_BUS_BAR4_VDEC_SIZE, KOSM_BUS_MSIX_STREAM_AGENT,
    KOSM_BUS_MSIX_STREAM_VDEC, KOSM_BUS_PAGE_SIZE, KOSM_BUS_SVC_ADMIN, KOSM_BUS_SVC_AUDIO,
    KOSM_BUS_SVC_INPUT, KOSM_BUS_SVC_NET, KOSM_BUS_SVC_STREAM, KOSM_INPUT_SHM_FILE,
    KOSM_STREAM_AGENT_RX_DATA_SIZE, KOSM_STREAM_AGENT_RX_OFFSET, KOSM_STREAM_AGENT_SOCK,
    KOSM_STREAM_AGENT_TX_DATA_SIZE, KOSM_STREAM_AGENT_TX_OFFSET, KOSM_STREAM_CH_AGENT, KOSM_STREAM_CH_VDEC,
    KOSM_STREAM_RING_DATA_OFFSET, KOSM_STREAM_SHM_FILE, KOSM_STREAM_STATE_HOST_CONN_OFF,
    KOSM_STREAM_VDEC_SOCK, KOSM_STREAM_VDEC_TX_OFFSET, KOSM_VDEC_SHM_MAGIC, KOSM_VDEC_SHM_NUM_FDS,
    KosmVdecShmHello, doorbell_offset,
};
#[cfg(target_os = "macos")]
use std::ffi::{c_int, c_void};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const PROC_PIDLISTFDS: c_int = 1;
#[cfg(target_os = "macos")]
const PROX_FDTYPE_VNODE: u32 = 1;
#[cfg(target_os = "macos")]
const PROX_FDTYPE_PSHM: u32 = 3;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, buffersize: c_int) -> c_int;
}

#[cfg(target_os = "macos")]
fn fd_type_for(target_fd: RawFd) -> Option<u32> {
    let pid = std::process::id() as c_int;
    let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return None;
    }
    let count = (needed as usize / size_of::<ProcFdInfo>()) + 32;
    let mut infos = vec![ProcFdInfo::default(); count];
    let bytes = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDLISTFDS,
            0,
            infos.as_mut_ptr().cast(),
            (infos.len() * size_of::<ProcFdInfo>()) as c_int,
        )
    };
    if bytes <= 0 {
        return None;
    }
    let n = bytes as usize / size_of::<ProcFdInfo>();
    infos[..n].iter().find(|info| info.proc_fd == target_fd).map(|info| info.proc_fdtype)
}

fn check_anonymous(fd: RawFd, size: u64) {
    crate::os_fd::validate_pshm_fd(fd, size).unwrap();
    #[cfg(target_os = "macos")]
    assert_eq!(fd_type_for(fd), Some(PROX_FDTYPE_PSHM));
    #[cfg(target_os = "linux")]
    {
        let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
        let expected = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        assert_eq!(seals & expected, expected);
        assert_eq!(unsafe { libc::ftruncate(fd, 0) }, -1);
        assert_eq!(unsafe { libc::ftruncate(fd, size as i64 + 1) }, -1);
    }
}

fn has_cloexec(fd: RawFd) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    flags >= 0 && (flags & libc::FD_CLOEXEC) != 0
}

fn recv_vdec_hello_fds(sock: &UnixStream) -> (KosmVdecShmHello, [OwnedFd; KOSM_VDEC_SHM_NUM_FDS]) {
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
    assert!(!cmsg.is_null(), "missing SCM_RIGHTS");
    let mut raw_fds = [-1 as libc::c_int; KOSM_VDEC_SHM_NUM_FDS];
    unsafe {
        std::ptr::copy_nonoverlapping(
            libc::CMSG_DATA(cmsg),
            raw_fds.as_mut_ptr().cast::<u8>(),
            KOSM_VDEC_SHM_NUM_FDS * size_of::<libc::c_int>(),
        );
    }
    (
        hello,
        [unsafe { OwnedFd::from_raw_fd(raw_fds[0]) }, unsafe { OwnedFd::from_raw_fd(raw_fds[1]) }, unsafe {
            OwnedFd::from_raw_fd(raw_fds[2])
        }],
    )
}

#[test]
fn shm_anonymous_slices_are_fixed_size_with_cloexec() {
    // Verify CSPRNG naming satisfies Darwin PSHMNAMLEN (<= 31) and is non-repeating.
    let r1 = csprng_u64().expect("getentropy #1");
    let r2 = csprng_u64().expect("getentropy #2");
    assert_ne!(r1, r2);
    #[cfg(target_os = "macos")]
    {
        use crate::shm::format_random_pshm_name;
        let n1 = format_random_pshm_name("kosm-net", r1);
        let n2 = format_random_pshm_name("kosm-vdec", r2);
        assert!(n1.starts_with("/kb_net_"));
        assert!(n1.len() <= 31);
        assert!(n2.len() <= 31);
        assert_ne!(n1, n2);
    }

    // Direct anonymous slice uses PROX_FDTYPE_PSHM, sets FD_CLOEXEC, and leaves 0 files in dir.
    let dir = TempRunDir::new("pshm");
    let region = ShmRegion::create_anonymous_unlinked(dir.path(), "kosm-net", 64 * 1024)
        .expect("create anonymous SHM");
    check_anonymous(region.as_raw_fd(), 64 * 1024);
    assert!(has_cloexec(region.as_raw_fd()));
    let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert!(entries.is_empty(), "anonymous SHM must not leave files in run_dir: {entries:?}");

    // Full host check: net, vdec, audio, admin are PROX_FDTYPE_PSHM; input/stream keep named file backing.
    let host_dir = TempRunDir::new("pshm_host");
    let msix = MsixRecorder::new();
    let host = make_host(
        host_dir.path(),
        KOSM_BUS_HOST_SVC_INPUT | KOSM_BUS_HOST_SVC_STREAM | KOSM_BUS_HOST_SVC_NET | KOSM_BUS_HOST_SVC_AUDIO,
        msix,
        Arc::new(AtomicU64::new(0)),
    );
    for slice in host.slices() {
        assert!(has_cloexec(slice.fd), "slice svc={} lacks FD_CLOEXEC", slice.service_id);
        match (slice.service_id, slice.slice_id) {
            (KOSM_BUS_SVC_NET, _)
            | (KOSM_BUS_SVC_AUDIO, _)
            | (KOSM_BUS_SVC_ADMIN, _)
            | (KOSM_BUS_SVC_STREAM, 0) => {
                check_anonymous(slice.fd, slice.size);
            }
            (KOSM_BUS_SVC_INPUT, _) | (KOSM_BUS_SVC_STREAM, 1) => {
                #[cfg(target_os = "macos")]
                assert_eq!(fd_type_for(slice.fd), Some(PROX_FDTYPE_VNODE));
                #[cfg(target_os = "linux")]
                assert!(crate::os_fd::validate_pshm_fd(slice.fd, slice.size).is_err());
            }
            _ => {}
        }
    }
    assert!(host_dir.path().join(KOSM_INPUT_SHM_FILE).is_file());
    assert!(host_dir.path().join(KOSM_STREAM_SHM_FILE).is_file());
}

#[test]
fn vdec_bridge_revokes_displaced_client_pipes_and_enforces_peer_uid() {
    let dir = TempRunDir::new("vdec_revoke");
    let msix = MsixRecorder::new();
    let host =
        make_host(dir.path(), KOSM_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::new(AtomicU64::new(0)));
    let sock_path = dir.path().join(KOSM_STREAM_VDEC_SOCK);

    // 1. Connect client 1 and keep its socket & pipes OPEN across displacement.
    let client1 = UnixStream::connect(&sock_path).expect("connect vdec #1");
    client1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (h1, [shm1, kick_rx_1, irq_tx_1]) = recv_vdec_hello_fds(&client1);
    assert_eq!(h1.magic, KOSM_VDEC_SHM_MAGIC);
    check_anonymous(shm1.as_raw_fd(), KOSM_BUS_BAR4_VDEC_SIZE);
    set_nosigpipe(irq_tx_1.as_raw_fd()).expect("nosigpipe irq_tx_1");

    let view = MappedView::map_fd(shm1.as_raw_fd(), KOSM_BUS_BAR4_VDEC_SIZE as usize);
    let tx = view.ring_hdr(KOSM_STREAM_VDEC_TX_OFFSET as usize);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_VDEC), 1, Duration::from_secs(2)) >= 1);
    assert_eq!(tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 1);

    // 2. Connect client 2, displacing client 1 while client 1 still holds its old FDs.
    let epoch_before = tx.epoch.load(Ordering::Acquire);
    let client2 = UnixStream::connect(&sock_path).expect("connect vdec #2");
    client2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let (h2, [_shm2, kick_rx_2, irq_tx_2]) = recv_vdec_hello_fds(&client2);
    assert_eq!(h2, h1);
    set_nosigpipe(irq_tx_2.as_raw_fd()).expect("nosigpipe irq_tx_2");

    let deadline = Instant::now() + Duration::from_secs(2);
    while tx.epoch.load(Ordering::Acquire) <= epoch_before
        || tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != 1
    {
        assert!(Instant::now() < deadline, "client2 did not become active");
        thread::sleep(Duration::from_millis(5));
    }

    // 3. Displaced client 1's old irq_tx_1 MUST fail with EPIPE and NOT fire MSI-X 13.
    // The bridge says that a client came or went before it raises the interrupt for it: one for the first
    // client, one for its end and one for the second.
    let irqs_after_connect =
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_VDEC), 3, Duration::from_secs(2));
    assert_eq!(irqs_after_connect, 3);
    let one = [1u8; 1];
    // A program another test is starting has a copy of the pipe's other end until it runs. A byte written
    // meanwhile reaches nobody.
    let deadline = Instant::now() + Duration::from_secs(2);
    let rc = loop {
        let rc = unsafe { libc::write(irq_tx_1.as_raw_fd(), one.as_ptr().cast(), 1) };
        if rc == -1 || Instant::now() >= deadline {
            break rc;
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(rc, -1, "displaced client's old irq_tx must not be writable");
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPIPE));
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        msix.count(u32::from(KOSM_BUS_MSIX_STREAM_VDEC)),
        irqs_after_connect,
        "displaced client must not trigger MSI-X 13"
    );

    // 4. Doorbell kick wakes ONLY client 2's kick_rx_2; displaced kick_rx_1 sees EOF (0).
    host.doorbell_kick(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_VDEC * 2, 0);
    let mut pfd2 = libc::pollfd { fd: kick_rx_2.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    assert_eq!(unsafe { libc::poll(&mut pfd2, 1, 1000) }, 1);
    let mut b2 = [0u8; 8];
    assert!(unsafe { libc::read(kick_rx_2.as_raw_fd(), b2.as_mut_ptr().cast(), b2.len()) } >= 1);

    let mut b1 = [0u8; 8];
    let n1 = unsafe { libc::read(kick_rx_1.as_raw_fd(), b1.as_mut_ptr().cast(), b1.len()) };
    assert_eq!(n1, 0, "displaced client's old kick_rx must observe EOF, got {n1}");

    // 5. Active client 2's irq_tx_2 still triggers MSI-X 13 cleanly.
    assert_eq!(unsafe { libc::write(irq_tx_2.as_raw_fd(), one.as_ptr().cast(), 1) }, 1);
    assert!(
        msix.wait_at_least(
            u32::from(KOSM_BUS_MSIX_STREAM_VDEC),
            irqs_after_connect + 1,
            Duration::from_secs(2),
        ) > irqs_after_connect
    );

    // 6. Peer-UID rejection on VdecBridge: mismatched expected UID rejects client without hello.
    let rej_dir = TempRunDir::new("vdec_uid");
    let bad_uid = unsafe { libc::geteuid() }.wrapping_add(1);
    let rej_msix = MsixRecorder::new();
    let m = Arc::clone(&rej_msix);
    let bridge = VdecBridge::start_with_expected_uid(
        rej_dir.path(),
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.record(v))),
            ..HostCallbacks::default()
        }),
        bad_uid,
    )
    .expect("start VdecBridge with mismatched expected uid");

    let mut rogue = UnixStream::connect(rej_dir.path().join(KOSM_STREAM_VDEC_SOCK)).expect("connect rogue");
    rogue.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 32];
    let read_res = rogue.read(&mut buf);
    assert!(
        matches!(read_res, Ok(0) | Err(_)),
        "unauthorized peer must be closed without receiving hello: {read_res:?}"
    );
    let rej_tx = bridge.shm().ring_hdr_at(KOSM_STREAM_VDEC_TX_OFFSET as usize);
    assert_eq!(rej_tx.svc_state_load_u32(KOSM_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
    assert_eq!(rej_msix.count(u32::from(KOSM_BUS_MSIX_STREAM_VDEC)), 0);
}

#[test]
fn unix_socket_bind_mode_0600_peer_uid_and_run_dir_hardening() {
    let dir = TempRunDir::new("ipc_hard");
    let sock_path = dir.path().join("test.sock");
    let listener = UnixStreamListener::bind(sock_path.clone()).expect("bind 0600 socket");

    // Socket exists with exact 0600 permissions and no leftover staging `.s*` files.
    let meta = std::fs::symlink_metadata(&sock_path).expect("lstat socket");
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let leftover: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".s"))
        .collect();
    assert!(leftover.is_empty(), "leftover staging socket files: {leftover:?}");

    // Matching UID succeeds; mismatched UID fails verify_peer_uid and is rejected on accept.
    let my_uid = unsafe { libc::geteuid() };
    let _client = UnixStream::connect(&sock_path).expect("connect test.sock");
    let accepted = loop {
        if let Some(fd) = listener.accept_nonblocking().expect("accept") {
            break fd;
        }
        thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(verify_peer_uid(accepted.as_raw_fd(), my_uid).expect("match uid"), my_uid);
    assert_eq!(
        verify_peer_uid(accepted.as_raw_fd(), my_uid.wrapping_add(1)).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    let rej_path = dir.path().join("rej.sock");
    let rej_listener = UnixStreamListener::bind_with_expected_uid(rej_path.clone(), my_uid.wrapping_add(1))
        .expect("bind rej.sock");
    let _c2 = UnixStream::connect(&rej_path).expect("connect rej.sock");
    thread::sleep(Duration::from_millis(10));
    assert!(rej_listener.accept_nonblocking().expect("accept rej").is_none());

    // run_dir hardening: refuses /tmp, world-writable 0777 dir, and symlinks; tightens 0755 -> 0700.
    let tmp_res = KosmBusHost::create(HostConfig {
        run_dir: PathBuf::from("/tmp"),
        service_mask: 0,
        callbacks: HostCallbacks::default(),
        fs: None,
        net: None,
        audio: None,
    });
    assert!(tmp_res.is_err(), "/tmp must be rejected as run_dir");

    let wide = TempRunDir::new("wide777");
    std::fs::set_permissions(wide.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let wide_res = KosmBusHost::create(HostConfig {
        run_dir: wide.path().to_path_buf(),
        service_mask: 0,
        callbacks: HostCallbacks::default(),
        fs: None,
        net: None,
        audio: None,
    });
    assert_eq!(wide_res.err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));

    let link_parent = TempRunDir::new("symlink_rd");
    let real_dir = link_parent.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    let link_dir = link_parent.path().join("link");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let link_res = KosmBusHost::create(HostConfig {
        run_dir: link_dir,
        service_mask: 0,
        callbacks: HostCallbacks::default(),
        fs: None,
        net: None,
        audio: None,
    });
    assert!(link_res.is_err(), "symlink run_dir must be rejected");

    let tighten_dir = TempRunDir::new("tighten755");
    std::fs::set_permissions(tighten_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let _host = KosmBusHost::create(HostConfig {
        run_dir: tighten_dir.path().to_path_buf(),
        service_mask: 0,
        callbacks: HostCallbacks::default(),
        fs: None,
        net: None,
        audio: None,
    })
    .expect("owned 0755 run_dir should be tightened to 0700");
    let tightened_mode = std::fs::symlink_metadata(tighten_dir.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(tightened_mode, 0o700);
}

#[test]
fn host_private_clock_seqlock_stream_cursors_and_atomic_shm_helpers() {
    // 1. Atomic SHM payload copy/zero helpers across all alignment offsets (0..16) and sizes.
    let dir = TempRunDir::new("atomic_shm");
    let shm = ShmRegion::create_anonymous_unlinked(dir.path(), "kosm-test", KOSM_BUS_PAGE_SIZE as usize)
        .expect("create test shm");
    let base = shm.ptr_at(0, KOSM_BUS_PAGE_SIZE as usize).unwrap();
    for off in 0..16usize {
        for len in [0usize, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 64, 129] {
            let src: Vec<u8> = (0..len).map(|i| ((i * 37 + off * 13 + 7) & 0xff) as u8).collect();
            let mut dst = vec![0xAAu8; len];
            unsafe {
                shm_write_bytes(base.add(off), &src);
                shm_read_bytes(base.add(off), &mut dst);
            }
            assert_eq!(dst, src, "mismatch at off={off} len={len}");
            unsafe { shm_zero_bytes(base.add(off), len) };
            unsafe { shm_read_bytes(base.add(off), &mut dst) };
            assert!(dst.iter().all(|&b| b == 0), "nonzero after shm_zero_bytes off={off} len={len}");
        }
    }

    // 2. Host-private clock_seq ignores guest corruption of AdminPage.clock_seq to 0xffff_fffe.
    let msix = MsixRecorder::new();
    let clock = Arc::new(AtomicU64::new(0x1234_5678));
    let host = make_host(dir.path(), KOSM_BUS_HOST_SVC_STREAM, Arc::clone(&msix), Arc::clone(&clock));
    let admin_slice = host.slices().iter().find(|s| s.service_id == KOSM_BUS_SVC_ADMIN).unwrap();
    let admin_map = MappedView::map_fd(admin_slice.fd, admin_slice.size as usize);
    let admin = admin_map.admin_page();
    assert_eq!(admin.clock_seq.load(Ordering::Acquire), 2);

    // Guest attempts to poison clock_seq so naive write_clock() would wrap to 0 (uninitialized).
    admin.clock_seq.store(u32::MAX - 1, Ordering::Release);
    clock.store(0x9988_7766, Ordering::Relaxed);
    host.vm_state_change(true);
    assert_eq!(admin.clock_seq.load(Ordering::Acquire), 4);
    let snap = admin.read_clock(8).expect("valid clock snapshot despite guest clock_seq poison");
    assert_eq!(snap.vtimer_offset, 0x9988_7766);

    // 3. Host-private stream cursors ignore guest tampering with tx_hdr.tail and rx_hdr.head.
    let stream_slice = host
        .slices()
        .iter()
        .find(|s| s.service_id == KOSM_BUS_SVC_STREAM && s.bar4_offset == KOSM_BUS_BAR4_STREAM_OFFSET)
        .unwrap();
    let view = MappedView::map_fd(stream_slice.fd, stream_slice.size as usize);
    let tx_hdr = view.ring_hdr(KOSM_STREAM_AGENT_TX_OFFSET as usize);
    let rx_hdr = view.ring_hdr(KOSM_STREAM_AGENT_RX_OFFSET as usize);

    let mut client = UnixStream::connect(dir.path().join(KOSM_STREAM_AGENT_SOCK)).expect("connect agent");
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_STREAM_AGENT), 1, Duration::from_secs(2)) >= 1);

    // Guest writes "hello" to TX ring, then tampers with host-owned tx_hdr.tail.
    let tx_data =
        unsafe { view.ptr.add(KOSM_STREAM_AGENT_TX_OFFSET as usize + KOSM_STREAM_RING_DATA_OFFSET as usize) };
    let msg_tx = b"hello-host-private";
    assert!(msg_tx.len() < KOSM_STREAM_AGENT_TX_DATA_SIZE as usize);
    unsafe { shm_write_bytes(tx_data, msg_tx) };
    tx_hdr.tail.store(0xdead_beef, Ordering::Release); // forged host-owned cursor
    tx_hdr.head.store(msg_tx.len() as u64, Ordering::Release);
    let tx_db = u64::from(doorbell_offset(KOSM_BUS_SVC_STREAM, KOSM_STREAM_CH_AGENT * 2).unwrap());
    host.mmio_write(tx_db, 1, 4);

    let mut got_tx = vec![0u8; msg_tx.len()];
    client.read_exact(&mut got_tx).expect("read tampered TX");
    assert_eq!(got_tx, msg_tx);
    // The host publishes the tail after `send`, so the client can see the bytes first.
    let deadline = Instant::now() + Duration::from_secs(2);
    while tx_hdr.tail.load(Ordering::Acquire) != msg_tx.len() as u64 {
        assert!(Instant::now() < deadline, "tx_hdr.tail did not restore from host-private cursor");
        thread::sleep(Duration::from_millis(1));
    }

    // Guest tampers with host-owned rx_hdr.head before host sends "world" over agent.sock.
    rx_hdr.head.store(0xbadc_0ffe, Ordering::Release);
    let msg_rx = b"world-host-private";
    assert!(msg_rx.len() < KOSM_STREAM_AGENT_RX_DATA_SIZE as usize);
    client.write_all(msg_rx).expect("write RX");

    let deadline = Instant::now() + Duration::from_secs(2);
    while rx_hdr.head.load(Ordering::Acquire) != msg_rx.len() as u64 {
        assert!(Instant::now() < deadline, "rx_hdr.head did not restore from host-private cursor");
        thread::sleep(Duration::from_millis(5));
    }
    let rx_data =
        unsafe { view.ptr.add(KOSM_STREAM_AGENT_RX_OFFSET as usize + KOSM_STREAM_RING_DATA_OFFSET as usize) };
    let mut got_rx = vec![0u8; msg_rx.len()];
    unsafe { shm_read_bytes(rx_data, &mut got_rx) };
    assert_eq!(got_rx, msg_rx);
}
