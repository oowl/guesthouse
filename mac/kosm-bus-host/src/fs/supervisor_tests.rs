// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `FsdSupervisor` + `SupervisorClient` end-to-end, security, and
//! strict Seatbelt `(deny default)` regression tests.

use super::limiter::MAX_RESTARTS_PER_WINDOW;
#[cfg(target_os = "macos")]
use super::security_tests::{
    compile_real_fsd, contains_subslice, fuse_create_payload, fuse_init_payload, fuse_io_payload,
    fuse_mkdir_payload, fuse_release_payload, fuse_rpc, read_u64_le,
};
use super::shm::{FUSE_OUT_HEADER_LEN, LINUX_ECONNRESET, PshmRegion};
use super::supervisor::{FsdSupervisor, FsdSupervisorConfig};
use super::supervisor_proto::{
    RESPAWN_REASON_RESET, RecvMsgOutcome, SUP_MSG_BYTES, SUP_REP_ERROR, SUP_REP_SPAWNED, SUP_REP_THROTTLED,
    SendMsgOutcome, SupRepMsg, SupReqMsg, poll_fd, recv_msg_with_fds, send_msg_with_fds,
};
use super::tests::{MappedFs, MsixLog, TempDir, build_mock_fsd};
use super::*;
use crate::RaiseMsixHandler;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR4_FS_SIZE, KOSM_BUS_MSIX_ADMIN, KOSM_BUS_MSIX_FS_NOTIFY, KOSM_BUS_MSIX_FS_REP,
    KOSM_FS_QUEUE_NOTIFY, KOSM_FS_QUEUE_REQ, fs_notify_buf_offset,
};
#[cfg(target_os = "macos")]
use std::ffi::{c_char, c_int, c_void};
use std::io::Read;
#[cfg(target_os = "macos")]
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const SUBPROC_SOCK_ENV: &str = "GH_KFS_SUP_SUBPROC_SOCK";

fn recv_exact_rep(
    sock_fd: RawFd,
    max_fds: usize,
    timeout: Duration,
) -> (SupRepMsg, Vec<std::os::fd::OwnedFd>) {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; SUP_MSG_BYTES];
    let mut used = 0usize;
    let mut fds = Vec::new();
    while used < SUP_MSG_BYTES {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for SupRepMsg");
        assert!(poll_fd(sock_fd, libc::POLLIN, rem).unwrap(), "poll timeout waiting for SupRepMsg");
        match recv_msg_with_fds(sock_fd, &mut buf[used..], max_fds).unwrap() {
            RecvMsgOutcome::WouldBlock => continue,
            RecvMsgOutcome::Eof => panic!("unexpected EOF waiting for SupRepMsg"),
            RecvMsgOutcome::FatalCtrunc => panic!("unexpected MSG_CTRUNC waiting for SupRepMsg"),
            RecvMsgOutcome::Data { bytes, fds: got } => {
                used += bytes;
                fds.extend(got);
            }
        }
    }
    (SupRepMsg::from_bytes(&buf), fds)
}

#[test]
fn supervised_e2e_req_rep_notify_fsevents_crash_reset_and_drop() {
    let work = TempDir::new("sup_e2e");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).unwrap();
    let mock_bin = build_mock_fsd(work.path());
    let sock_path = work.path().join("fsd-sup.sock");

    let sup = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sock_path.clone(),
        fs: FsConfig {
            share_path: share.clone(),
            fsd_bin: Some(mock_bin),
            tag: "supshare".to_owned(),
            cache_ms: 5000,
            writable: true,
            project: false,
            noflush: true,
            quarantine: false,
            fs_supervisor_socket: None,
        },
    })
    .expect("start FsdSupervisor");

    assert_eq!(sup.socket_path(), sock_path.as_path());
    let sock_meta = std::fs::symlink_metadata(&sock_path).expect("lstat sup socket");
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600, "fsd-sup.sock must be 0600");
    assert_eq!(sup.spawn_count(), 0);
    assert_eq!(sup.current_fsd_pid(), 0);

    // Start FsService with ZERO share_path and ZERO fsd_bin — only fs_supervisor_socket!
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let svc_cfg = FsConfig {
        share_path: PathBuf::new(),
        fsd_bin: None,
        tag: "supshare".to_owned(),
        cache_ms: 5000,
        writable: true,
        project: false,
        noflush: true,
        quarantine: false,
        fs_supervisor_socket: Some(sock_path.clone()),
    };
    let svc = FsService::start(
        work.path(),
        &svc_cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start supervised FsService");

    assert!(!svc.has_local_ctrl_shm(), "supervised FsService must not allocate CtrlShmRegion");
    assert!(!svc.has_local_watcher(), "supervised FsService must not start local FSEvents");
    assert_eq!(sup.spawn_count(), 1);
    let pid1 = sup.current_fsd_pid();
    assert!(pid1 > 0);
    assert_eq!(svc.fsd_pid(), pid1);

    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);

    // 1. Standard REQ -> REP roundtrip over BAR 4 slot 3 with MSI-X 6.
    let payload = b"supervised-zero-copy-kosm-fs";
    view.push_req(3, 0x1001, 1, payload);
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep = view.pop_rep(Duration::from_secs(3)).expect("REP received");
    assert_eq!(rep.token, 0x1001);
    assert_eq!(rep.slot, 3);
    assert_eq!(rep.error, 0);
    assert_eq!(view.slot_bytes(3, FUSE_OUT_HEADER_LEN as usize, payload.len()), payload);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_REP), 1, Duration::from_secs(2)) >= 1);

    // 2. Async GHFS_DB_NOTIFY -> MSI-X 8 + NOTIFY_ACK advances supervisor-private notify_consumed.
    view.push_req(4, 0x2002, 9001, b"trigger-notify");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let notify = view.pop_notify(Duration::from_secs(3)).expect("NOTIFY received");
    assert_eq!(notify.notify_code, 2);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_secs(2)) >= 1);
    let n_off = fs_notify_buf_offset(notify.slot).unwrap() as usize;
    // SAFETY: reading u64 inode from notify buffer inside mapped SHM.
    let ino =
        unsafe { std::ptr::read_unaligned(view.ptr.add(n_off + FUSE_OUT_HEADER_LEN as usize).cast::<u64>()) };
    assert_eq!(ino, 42);

    svc.kick_doorbell(KOSM_FS_QUEUE_NOTIFY);
    let deadline = Instant::now() + Duration::from_secs(2);
    while sup.ctrl_shm_notify_consumed() < 1 {
        assert!(Instant::now() < deadline, "supervisor ctrl_shm.notify_consumed did not advance");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(view.ghfs_hdr().notify_consumed.load(Ordering::Acquire), 0);
    let rep2 = view.pop_rep(Duration::from_secs(3)).expect("REP #2 received");
    assert_eq!(rep2.token, 0x2002);

    // 3. Native macOS FSEvents -> Supervisor private CtrlShmRegion -> INVAL_READY -> GHFS_DB_INVAL -> MSI-X 8.
    let prev_notify_irqs =
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_millis(10));
    std::fs::write(share.join("sup_live_edit.txt"), b"hello-from-supervisor-fsevents").unwrap();
    assert!(
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), prev_notify_irqs + 1, Duration::from_secs(5))
            > prev_notify_irqs,
        "Supervisor FSEvents did not trigger MSI-X 8 notification"
    );
    assert!(sup.ctrl_shm_host_epoch() >= 1);
    assert_eq!(view.ghfs_hdr().host_epoch.load(Ordering::Acquire), 0);
    while view.pop_notify(Duration::from_millis(20)).is_some() {}
    svc.kick_doorbell(KOSM_FS_QUEUE_NOTIFY);

    // 4. Crash recovery: trigger mock_fsd _exit(42) -> Supervisor respawns fresh PID on SAME SHM!
    let epoch_before = view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire);
    let restarts_before = view.ctrl_hdr().host_restarts.load(Ordering::Acquire);
    view.push_req(7, 0xdead, 9999, b"crash-now");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let crash_rep = view.pop_rep(Duration::from_secs(3)).expect("crash -ECONNRESET rep");
    assert_eq!(crash_rep.token, 0xdead);
    assert_eq!(crash_rep.error, LINUX_ECONNRESET);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_ADMIN), 1, Duration::from_secs(2)) >= 1);
    assert_eq!(view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire), epoch_before + 1);
    assert_eq!(view.ctrl_hdr().host_restarts.load(Ordering::Acquire), restarts_before + 1);

    let deadline = Instant::now() + Duration::from_secs(3);
    while sup.current_fsd_pid() == 0 || sup.current_fsd_pid() == pid1 {
        assert!(Instant::now() < deadline, "supervisor did not respawn after crash");
        thread::sleep(Duration::from_millis(10));
    }
    let pid2 = sup.current_fsd_pid();
    assert_eq!(sup.spawn_count(), 2);

    view.push_req(2, 0x3003, 1, b"after-sup-respawn");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let post_rep = view.pop_rep(Duration::from_secs(3)).expect("post-respawn REP");
    assert_eq!(post_rep.token, 0x3003);
    assert_eq!(post_rep.error, 0);
    assert_eq!(
        view.slot_bytes(2, FUSE_OUT_HEADER_LEN as usize, b"after-sup-respawn".len()),
        b"after-sup-respawn"
    );

    // 5. Explicit reset() -> supervisor respawns fresh PID and RPC succeeds.
    svc.reset();
    let deadline = Instant::now() + Duration::from_secs(3);
    while sup.current_fsd_pid() == 0 || sup.current_fsd_pid() == pid2 {
        assert!(Instant::now() < deadline, "supervisor did not respawn after reset");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sup.spawn_count(), 3);
    view.push_req(5, 0x4004, 1, b"after-sup-reset");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let reset_rep = view.pop_rep(Duration::from_secs(3)).expect("post-reset REP");
    assert_eq!(reset_rep.token, 0x4004);
    assert_eq!(reset_rep.error, 0);
    assert_eq!(
        view.slot_bytes(5, FUSE_OUT_HEADER_LEN as usize, b"after-sup-reset".len()),
        b"after-sup-reset"
    );

    // 6. Clean Drop: dropping FsService reaps fsd; dropping FsdSupervisor unlinks socket_path.
    drop(view);
    drop(svc);
    let deadline = Instant::now() + Duration::from_secs(2);
    while sup.current_fsd_pid() != 0 {
        assert!(Instant::now() < deadline, "supervisor did not reap fsd after VMM disconnect");
        thread::sleep(Duration::from_millis(10));
    }
    drop(sup);
    assert!(!sock_path.exists(), "FsdSupervisor::drop must unlink fsd-sup.sock");
}

#[cfg(target_os = "macos")]
#[test]
fn supervised_real_fsd_hides_paths_and_rate_limits_100_resets() {
    const FUSE_MKDIR: u32 = 9;
    const FUSE_UNLINK: u32 = 10;
    const FUSE_RMDIR: u32 = 11;
    const FUSE_READ: u32 = 15;
    const FUSE_WRITE: u32 = 16;
    const FUSE_RELEASE: u32 = 18;
    const FUSE_INIT: u32 = 26;
    const FUSE_CREATE: u32 = 35;
    const FUSE_ROOT_ID: u64 = 1;

    let work = TempDir::new("sup_real");
    let share = work.path().join("share");
    std::fs::create_dir_all(share.join(".hidden")).unwrap();
    let real_bin = compile_real_fsd(work.path(), false);
    let sock_path = work.path().join("fsd-sup.sock");

    let sup = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sock_path.clone(),
        fs: FsConfig {
            share_path: share.clone(),
            fsd_bin: Some(real_bin),
            tag: "supreal".to_owned(),
            cache_ms: 1000,
            writable: true,
            project: false,
            noflush: true,
            quarantine: false,
            fs_supervisor_socket: None,
        },
    })
    .expect("start real FsdSupervisor");

    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let svc = FsService::start(
        work.path(),
        &FsConfig {
            tag: "supreal".to_owned(),
            cache_ms: 1000,
            writable: true,
            noflush: true,
            fs_supervisor_socket: Some(sock_path.clone()),
            ..FsConfig::default()
        },
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start supervised FsService");

    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    assert_eq!(fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload()).0, 0);

    // End-to-end MKDIR + CREATE + WRITE + READ + UNLINK + RMDIR through real guesthouse-fsd.
    let (err, dir_body) =
        fuse_rpc(&svc, &view, 1, 2, FUSE_MKDIR, FUSE_ROOT_ID, &fuse_mkdir_payload(0o40700, b"d"));
    assert_eq!(err, 0);
    let dir_ino = read_u64_le(&dir_body, 0);
    let (err, create_body) = fuse_rpc(
        &svc,
        &view,
        2,
        3,
        FUSE_CREATE,
        dir_ino,
        &fuse_create_payload(2 | 0o300, 0o100600, b"f.txt"),
    );
    assert_eq!(err, 0);
    let file_ino = read_u64_le(&create_body, 0);
    let fh = read_u64_le(&create_body, 128);
    let mut write_req = Vec::new();
    write_req.extend_from_slice(&fuse_io_payload(fh, 0, 12, 2));
    write_req.extend_from_slice(b"hello-sup-fs");
    assert_eq!(fuse_rpc(&svc, &view, 3, 4, FUSE_WRITE, file_ino, &write_req).0, 0);
    let (err, read_body) = fuse_rpc(&svc, &view, 4, 5, FUSE_READ, file_ino, &fuse_io_payload(fh, 0, 12, 2));
    assert_eq!(err, 0);
    assert_eq!(read_body, b"hello-sup-fs");
    assert_eq!(fuse_rpc(&svc, &view, 5, 6, FUSE_RELEASE, file_ino, &fuse_release_payload(fh)).0, 0);
    assert_eq!(fuse_rpc(&svc, &view, 6, 7, FUSE_UNLINK, dir_ino, b"f.txt\0").0, 0);
    assert_eq!(fuse_rpc(&svc, &view, 7, 8, FUSE_RMDIR, FUSE_ROOT_ID, b"d\0").0, 0);

    // Touch hidden and visible host files -> confirm hidden paths NEVER leak into BAR 4
    // and BAR 4's reserved inval_paths region [0x4000..0x14000) stays completely zeroed.
    std::fs::write(share.join(".hidden/super-secret"), b"classified").unwrap();
    std::fs::write(share.join("visible-sup-probe.txt"), b"ping").unwrap();
    let _ = msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_secs(3));
    thread::sleep(Duration::from_millis(80));
    let bar4 = view.slice_bytes();
    assert!(!contains_subslice(bar4, b"super-secret"));
    assert!(!contains_subslice(bar4, b".hidden"));
    assert!(bar4[0x4000..0x14000].iter().all(|&b| b == 0));

    // 100 RESET_SVC in 1 second -> supervisor RestartLimiter strictly caps total restarts!
    let start = Instant::now();
    for i in 0..100 {
        svc.reset();
        let target = start + Duration::from_millis((i + 1) * 10);
        if let Some(rem) = target.checked_duration_since(Instant::now()) {
            thread::sleep(rem);
        }
    }
    let restarts = sup.spawn_count().saturating_sub(1);
    assert!(
        restarts <= MAX_RESTARTS_PER_WINDOW as u64,
        "100 supervised RESET_SVC in 1 s spawned {restarts} restarts (limit {MAX_RESTARTS_PER_WINDOW})"
    );
}

#[test]
fn supervisor_security_symlink_single_client_bad_fd_and_throttle_reply() {
    let work = TempDir::new("sup_sec");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).unwrap();
    let mock_bin = build_mock_fsd(work.path());

    // 1. Symlink socket_path and non-socket file at socket_path are rejected on start.
    let real_target = work.path().join("target.txt");
    std::fs::write(&real_target, b"do-not-overwrite").unwrap();
    let sym_sock = work.path().join("link.sock");
    std::os::unix::fs::symlink(&real_target, &sym_sock).unwrap();
    let err = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sym_sock.clone(),
        fs: FsConfig { share_path: share.clone(), fsd_bin: Some(mock_bin.clone()), ..FsConfig::default() },
    })
    .err()
    .expect("symlink socket_path must be rejected");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    let err2 = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: real_target.clone(),
        fs: FsConfig { share_path: share.clone(), fsd_bin: Some(mock_bin.clone()), ..FsConfig::default() },
    })
    .err()
    .expect("regular file socket_path must be rejected");
    assert_eq!(err2.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(&real_target).unwrap(), b"do-not-overwrite");

    // 2. Start real supervisor, verify client also rejects symlink pointing to real socket.
    let sock_path = work.path().join("fsd-sup.sock");
    let sup = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sock_path.clone(),
        fs: FsConfig {
            share_path: share.clone(),
            fsd_bin: Some(mock_bin),
            writable: true,
            ..FsConfig::default()
        },
    })
    .expect("start supervisor");

    let sym_to_sock = work.path().join("alias.sock");
    std::os::unix::fs::symlink(&sock_path, &sym_to_sock).unwrap();
    let cli_err = FsService::start(
        work.path(),
        &FsConfig { fs_supervisor_socket: Some(sym_to_sock), ..FsConfig::default() },
        Arc::new(HostCallbacks::default()),
    )
    .err()
    .expect("client must reject symlink supervisor socket");
    assert_eq!(cli_err.kind(), io::ErrorKind::PermissionDenied);

    // 3. Invalid non-PSHM FD sent in HELLO is rejected with SUP_REP_ERROR and zero spawns.
    {
        let bad_peer = UnixStream::connect(&sock_path).expect("connect bad peer");
        let pipe = PipePair::new().unwrap();
        let hello = SupReqMsg::hello(KOSM_BUS_BAR4_FS_SIZE).to_bytes();
        assert_eq!(
            send_msg_with_fds(bad_peer.as_raw_fd(), &hello, &[pipe.read_fd()]).unwrap(),
            SendMsgOutcome::Sent
        );
        let (rep, fds) = recv_exact_rep(bad_peer.as_raw_fd(), 2, Duration::from_secs(2));
        assert_eq!(rep.kind, SUP_REP_ERROR);
        assert!(fds.is_empty());
        assert_eq!(sup.spawn_count(), 0);
    }

    // 4. Single active client enforcement: connect real FsService, verify second peer is closed.
    let svc = FsService::start(
        work.path(),
        &FsConfig { fs_supervisor_socket: Some(sock_path.clone()), ..FsConfig::default() },
        Arc::new(HostCallbacks::default()),
    )
    .expect("connect primary FsService");
    assert_eq!(sup.spawn_count(), 1);

    let mut second_peer = UnixStream::connect(&sock_path).expect("connect second peer");
    let _ = second_peer.set_read_timeout(Some(Duration::from_secs(2)));
    let mut b = [0u8; 1];
    let n = second_peer.read(&mut b).unwrap_or(0);
    assert_eq!(n, 0, "second concurrent peer must be immediately closed");
    drop(second_peer);

    // Primary FsService remains completely unaffected.
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    view.push_req(0, 0x77, 1, b"still-alive");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep = view.pop_rep(Duration::from_secs(2)).expect("primary REP still works");
    assert_eq!(rep.token, 0x77);
    assert_eq!(rep.error, 0);

    drop(view);
    drop(svc);
    let deadline = Instant::now() + Duration::from_secs(2);
    while sup.current_fsd_pid() != 0 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }

    // 5. Direct wire protocol test on a fresh supervisor: HELLO takes slot 1, then
    //    MAX_RESTARTS_PER_WINDOW - 1 RESPAWNs succeed, and the next returns SUP_REP_THROTTLED.
    let sock_path2 = work.path().join("fsd-sup-throttle.sock");
    let mock_bin2 = build_mock_fsd(work.path());
    let _sup2 = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sock_path2.clone(),
        fs: FsConfig {
            share_path: share.clone(),
            fsd_bin: Some(mock_bin2),
            writable: true,
            ..FsConfig::default()
        },
    })
    .expect("start fresh supervisor for throttle test");

    let raw_peer = UnixStream::connect(&sock_path2).expect("connect raw peer");
    let shm = PshmRegion::create_unlinked(KOSM_BUS_BAR4_FS_SIZE as usize).unwrap();
    assert_eq!(
        send_msg_with_fds(
            raw_peer.as_raw_fd(),
            &SupReqMsg::hello(KOSM_BUS_BAR4_FS_SIZE).to_bytes(),
            &[shm.as_raw_fd()],
        )
        .unwrap(),
        SendMsgOutcome::Sent
    );
    let (rep, fds) = recv_exact_rep(raw_peer.as_raw_fd(), 2, Duration::from_secs(2));
    assert_eq!(rep.kind, SUP_REP_SPAWNED);
    assert_eq!(fds.len(), 2);
    drop(fds);

    for _ in 0..(MAX_RESTARTS_PER_WINDOW - 1) {
        assert_eq!(
            send_msg_with_fds(
                raw_peer.as_raw_fd(),
                &SupReqMsg::respawn(RESPAWN_REASON_RESET).to_bytes(),
                &[],
            )
            .unwrap(),
            SendMsgOutcome::Sent
        );
        let (r, rfds) = recv_exact_rep(raw_peer.as_raw_fd(), 2, Duration::from_secs(3));
        assert_eq!(r.kind, SUP_REP_SPAWNED);
        assert_eq!(rfds.len(), 2);
        drop(rfds);
    }

    // Next RESPAWN inside 10 s window must return SUP_REP_THROTTLED with retry_after_ms > 0.
    assert_eq!(
        send_msg_with_fds(raw_peer.as_raw_fd(), &SupReqMsg::respawn(RESPAWN_REASON_RESET).to_bytes(), &[],)
            .unwrap(),
        SendMsgOutcome::Sent
    );
    let (throttled, tfds) = recv_exact_rep(raw_peer.as_raw_fd(), 2, Duration::from_secs(2));
    assert_eq!(throttled.kind, SUP_REP_THROTTLED);
    assert!(tfds.is_empty());
    assert!(throttled.aux > 0, "retry_after_ms must be > 0");
}

fn send_oversized_scm_fds(sock_fd: RawFd, payload: &[u8; SUP_MSG_BYTES], fd_to_repeat: RawFd, count: usize) {
    let fds = vec![fd_to_repeat; count];
    let fd_bytes = std::mem::size_of_val(fds.as_slice()) as libc::c_uint;
    // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure arithmetic helpers.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes) } as usize;
    // SAFETY: pure arithmetic helper.
    let cmsg_len = unsafe { libc::CMSG_LEN(fd_bytes) } as libc::socklen_t;

    #[repr(C, align(8))]
    struct BigCmsg([u8; 256]);
    assert!(cmsg_space <= std::mem::size_of::<BigCmsg>());
    let mut ctrl = BigCmsg([0u8; 256]);
    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zero-initializing `msghdr` before populating pointers/lengths.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.0.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    // SAFETY: writing `SOL_SOCKET`/`SCM_RIGHTS` cmsg header + `count` FDs into `ctrl`.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(!cmsg.is_null());
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes as usize);
        let sent = libc::sendmsg(sock_fd, &msg, crate::shm::SEND_FLAGS);
        assert_eq!(sent, payload.len() as isize, "oversized sendmsg failed: {}", io::Error::last_os_error());
    }
}

#[test]
fn supervisor_hello_rate_limit_single_session_exit_and_ctrunc() {
    let work = TempDir::new("sup_w3d");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).unwrap();
    let mock_bin = build_mock_fsd(work.path());

    // 1. SEC-W3C-07: HELLO reconnect storm is rate-limited via persistent RestartLimiter.
    {
        let sock_path = work.path().join("hello-limit.sock");
        let sup = FsdSupervisor::start(FsdSupervisorConfig {
            socket_path: sock_path.clone(),
            fs: FsConfig {
                share_path: share.clone(),
                fsd_bin: Some(mock_bin.clone()),
                writable: true,
                ..FsConfig::default()
            },
        })
        .expect("start supervisor");
        let shm = PshmRegion::create_unlinked(KOSM_BUS_BAR4_FS_SIZE as usize).unwrap();
        let hello = SupReqMsg::hello(KOSM_BUS_BAR4_FS_SIZE).to_bytes();

        // First HELLO spawns immediately.
        {
            let p1 = UnixStream::connect(&sock_path).unwrap();
            assert_eq!(
                send_msg_with_fds(p1.as_raw_fd(), &hello, &[shm.as_raw_fd()]).unwrap(),
                SendMsgOutcome::Sent
            );
            let (rep, fds) = recv_exact_rep(p1.as_raw_fd(), 2, Duration::from_secs(2));
            assert_eq!(rep.kind, SUP_REP_SPAWNED);
            assert_eq!(fds.len(), 2);
            assert_eq!(sup.spawn_count(), 1);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while sup.current_fsd_pid() != 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }

        // Advance exponential backoff (50 -> 100 -> 200 -> 400 ms) so the reconnect storm below
        // runs comfortably inside the 400 ms cooldown even under heavy parallel test load.
        for (idx, wait_ms) in [60u64, 115, 215].into_iter().enumerate() {
            thread::sleep(Duration::from_millis(wait_ms));
            let peer = UnixStream::connect(&sock_path).unwrap();
            assert_eq!(
                send_msg_with_fds(peer.as_raw_fd(), &hello, &[shm.as_raw_fd()]).unwrap(),
                SendMsgOutcome::Sent
            );
            let (rep, fds) = recv_exact_rep(peer.as_raw_fd(), 2, Duration::from_secs(2));
            assert_eq!(rep.kind, SUP_REP_SPAWNED, "expected HELLO spawn after {wait_ms}ms cooldown");
            assert_eq!(fds.len(), 2);
            assert_eq!(sup.spawn_count(), (idx + 2) as u64);
            drop(fds);
            drop(peer);
            let dl = Instant::now() + Duration::from_secs(2);
            while sup.current_fsd_pid() != 0 {
                assert!(Instant::now() < dl);
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(sup.spawn_count(), 4);

        // Immediate reconnect storm (5 attempts right away inside 400 ms cooldown) -> EAGAIN, zero new spawns.
        for _ in 0..5 {
            let peer = UnixStream::connect(&sock_path).unwrap();
            assert_eq!(
                send_msg_with_fds(peer.as_raw_fd(), &hello, &[shm.as_raw_fd()]).unwrap(),
                SendMsgOutcome::Sent
            );
            let (rep, fds) = recv_exact_rep(peer.as_raw_fd(), 2, Duration::from_secs(2));
            assert_eq!(rep.kind, SUP_REP_ERROR);
            assert_eq!(rep.len_or_pid as i32, libc::EAGAIN, "expected EAGAIN cooldown rejection");
            assert!(fds.is_empty());
        }
        assert_eq!(sup.spawn_count(), 4, "cooldown-rejected HELLO must not spawn fsd");

        // Waiting out the 400 ms cooldown fills the 5-spawn window.
        thread::sleep(Duration::from_millis(420));
        let peer = UnixStream::connect(&sock_path).unwrap();
        assert_eq!(
            send_msg_with_fds(peer.as_raw_fd(), &hello, &[shm.as_raw_fd()]).unwrap(),
            SendMsgOutcome::Sent
        );
        let (rep, fds) = recv_exact_rep(peer.as_raw_fd(), 2, Duration::from_secs(2));
        assert_eq!(rep.kind, SUP_REP_SPAWNED, "expected HELLO spawn after 420ms cooldown");
        assert_eq!(fds.len(), 2);
        drop(fds);
        drop(peer);
        let dl = Instant::now() + Duration::from_secs(2);
        while sup.current_fsd_pid() != 0 {
            assert!(Instant::now() < dl);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(sup.spawn_count(), MAX_RESTARTS_PER_WINDOW as u64);

        // Next HELLO inside 10 s window is throttled with EBUSY even after backoff!
        thread::sleep(Duration::from_millis(550));
        let peer = UnixStream::connect(&sock_path).unwrap();
        assert_eq!(
            send_msg_with_fds(peer.as_raw_fd(), &hello, &[shm.as_raw_fd()]).unwrap(),
            SendMsgOutcome::Sent
        );
        let (rep, fds) = recv_exact_rep(peer.as_raw_fd(), 2, Duration::from_secs(2));
        assert_eq!(rep.kind, SUP_REP_ERROR);
        assert_eq!(rep.len_or_pid as i32, libc::EBUSY, "expected EBUSY window throttle");
        assert!(fds.is_empty());
        assert_eq!(sup.spawn_count(), MAX_RESTARTS_PER_WINDOW as u64);
    }

    // 2. SEC-W3C-08: start_single_session exits immediately when authenticated VMM disconnects.
    {
        let sock_path = work.path().join("single-sess.sock");
        let sup = FsdSupervisor::start_single_session(FsdSupervisorConfig {
            socket_path: sock_path.clone(),
            fs: FsConfig {
                share_path: share.clone(),
                fsd_bin: Some(mock_bin.clone()),
                writable: true,
                ..FsConfig::default()
            },
        })
        .expect("start single-session supervisor");

        // Pre-HELLO bad peer is rejected WITHOUT prematurely killing the supervisor.
        {
            let bad = UnixStream::connect(&sock_path).unwrap();
            let pipe = PipePair::new().unwrap();
            let hello = SupReqMsg::hello(KOSM_BUS_BAR4_FS_SIZE).to_bytes();
            assert_eq!(
                send_msg_with_fds(bad.as_raw_fd(), &hello, &[pipe.read_fd()]).unwrap(),
                SendMsgOutcome::Sent
            );
            let (rep, _) = recv_exact_rep(bad.as_raw_fd(), 2, Duration::from_secs(2));
            assert_eq!(rep.kind, SUP_REP_ERROR);
        }
        thread::sleep(Duration::from_millis(20));
        assert!(!sup.is_finished(), "rejected pre-HELLO peer must not exit single-session supervisor");

        // Authenticated VMM connects, then disconnects -> supervisor exits and unlinks socket!
        let svc = FsService::start(
            work.path(),
            &FsConfig { fs_supervisor_socket: Some(sock_path.clone()), ..FsConfig::default() },
            Arc::new(HostCallbacks::default()),
        )
        .expect("connect FsService");
        assert_eq!(sup.spawn_count(), 1);
        drop(svc);

        let dl = Instant::now() + Duration::from_secs(2);
        while !sup.is_finished() {
            assert!(Instant::now() < dl, "single-session FsdSupervisor did not exit after VMM disconnect");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sup.current_fsd_pid(), 0);
        assert!(!sock_path.exists(), "single-session exit must unlink fsd-sup.sock");
        assert!(sup.wait().is_ok());
    }

    // 3. SEC-W3C-09: oversized 32-FD SCM_RIGHTS triggers FatalCtrunc and terminates supervisor.
    {
        let (tx, rx) = UnixStream::pair().expect("UnixStream::pair");
        let pipe = PipePair::new().unwrap();
        let hello = SupReqMsg::hello(KOSM_BUS_BAR4_FS_SIZE).to_bytes();
        send_oversized_scm_fds(tx.as_raw_fd(), &hello, pipe.read_fd(), 32);
        let mut buf = [0u8; SUP_MSG_BYTES];
        let outcome = recv_msg_with_fds(rx.as_raw_fd(), &mut buf, 1).expect("recv_msg_with_fds");
        assert!(
            matches!(outcome, RecvMsgOutcome::FatalCtrunc),
            "expected FatalCtrunc on 32-FD SCM_RIGHTS, got {outcome:?}"
        );

        let sock_path = work.path().join("ctrunc.sock");
        let sup = FsdSupervisor::start(FsdSupervisorConfig {
            socket_path: sock_path.clone(),
            fs: FsConfig {
                share_path: share.clone(),
                fsd_bin: Some(mock_bin),
                writable: true,
                ..FsConfig::default()
            },
        })
        .expect("start supervisor for ctrunc test");
        let attacker = UnixStream::connect(&sock_path).unwrap();
        send_oversized_scm_fds(attacker.as_raw_fd(), &hello, pipe.read_fd(), 32);

        let dl = Instant::now() + Duration::from_secs(2);
        while !sup.is_finished() {
            assert!(Instant::now() < dl, "FsdSupervisor did not terminate immediately on MSG_CTRUNC");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sup.exited_due_to_ctrunc());
        assert_eq!(sup.spawn_count(), 0);
        assert!(!sock_path.exists());
        let err = sup.wait().expect_err("wait() must report MSG_CTRUNC error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn supervised_fs_service_operates_and_respawns_inside_deny_default_seatbelt() {
    let work = TempDir::new("sup_seatbelt");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).unwrap();
    let mock_bin = build_mock_fsd(work.path());
    let sock_path = work.path().join("fsd-sup.sock");

    let sup = FsdSupervisor::start(FsdSupervisorConfig {
        socket_path: sock_path.clone(),
        fs: FsConfig {
            share_path: share.clone(),
            fsd_bin: Some(mock_bin),
            tag: "sbshare".to_owned(),
            cache_ms: 5000,
            writable: true,
            ..FsConfig::default()
        },
    })
    .expect("start unconfined FsdSupervisor");

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args(["--exact", "fs::supervisor_tests::supervised_seatbelt_child_helper", "--nocapture"])
        .env(SUBPROC_SOCK_ENV, &sock_path)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sandboxed VMM child");

    // Wait until the child signals on stdout AFTER entering `(deny default)` Seatbelt, then
    // modify a host file so FsdSupervisor pushes an FSEvents INVAL_READY into the sandbox!
    let mut child_out = child.stdout.take().expect("child stdout");
    let mut acc = Vec::new();
    let mut chunk = [0u8; 256];
    let mut saw_ready = false;
    while acc.len() < 4096 {
        let n = child_out.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        acc.extend_from_slice(&chunk[..n]);
        if contains_subslice(&acc, b"SEATBELT_ACTIVE") {
            saw_ready = true;
            break;
        }
    }
    assert!(saw_ready, "sandboxed child did not report SEATBELT_ACTIVE");

    std::fs::write(share.join("from_unconfined_host.txt"), b"trigger-fsevents").unwrap();

    let status = child.wait().expect("wait sandboxed child");
    assert!(status.success(), "sandboxed supervised FsService child failed: {status}");
    // Child triggered 1 initial spawn + 1 crash respawn while trapped inside (deny default)!
    assert!(sup.spawn_count() >= 2, "expected >= 2 spawns, got {}", sup.spawn_count());
}

#[cfg(target_os = "macos")]
#[test]
fn supervised_seatbelt_child_helper() {
    let Ok(sock_env) = std::env::var(SUBPROC_SOCK_ENV) else {
        return;
    };
    let sock_path = PathBuf::from(sock_env);

    // 1. Connect FsService to unconfined FsdSupervisor BEFORE entering Seatbelt.
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let svc = FsService::start(
        sock_path.parent().unwrap(),
        &FsConfig {
            tag: "sbshare".to_owned(),
            cache_ms: 5000,
            writable: true,
            fs_supervisor_socket: Some(sock_path.clone()),
            ..FsConfig::default()
        },
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("connect supervised FsService");
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    let pid1 = svc.fsd_pid();
    assert!(pid1 > 0);

    // 2. Enter pure `(deny default)` Seatbelt sandbox!
    type InitWithParams =
        unsafe extern "C" fn(*const c_char, u64, *const *const c_char, *mut *mut c_char) -> c_int;
    // SAFETY: looking up libSystem's `sandbox_init_with_parameters`.
    let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"sandbox_init_with_parameters".as_ptr()) };
    assert!(!sym.is_null(), "sandbox_init_with_parameters unavailable");
    // SAFETY: symbol signature is stable across macOS 10.5–27.
    let init: InitWithParams = unsafe { std::mem::transmute::<*mut c_void, InitWithParams>(sym) };
    let params: [*const c_char; 1] = [std::ptr::null()];
    let mut err_buf: *mut c_char = std::ptr::null_mut();
    // SAFETY: static NUL-terminated profile and null-terminated params array.
    let rc = unsafe { init(c"(version 1)\n(deny default)\n".as_ptr(), 0, params.as_ptr(), &raw mut err_buf) };
    assert_eq!(rc, 0, "entering (deny default) failed");

    // 3. Verify we are truly trapped in `(deny default)` (no /etc/passwd, no posix_spawn).
    assert_eq!(std::fs::File::open("/etc/passwd").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    let bin = c"/usr/bin/true";
    let argv: [*mut c_char; 2] = [bin.as_ptr().cast_mut(), std::ptr::null_mut()];
    let envp: [*mut c_char; 1] = [std::ptr::null_mut()];
    let mut spawn_pid: libc::pid_t = -1;
    // SAFETY: static path and null-terminated argv/envp.
    let spawn_rc = unsafe {
        libc::posix_spawn(
            &raw mut spawn_pid,
            bin.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(spawn_rc, libc::EPERM, "posix_spawn must fail with EPERM inside (deny default)");

    // Notify parent over inherited stdout pipe strictly AFTER Seatbelt is active.
    println!("SEATBELT_ACTIVE");
    let _ = std::io::stdout().flush();

    // 4. Inside `(deny default)`: REQ -> REP works!
    view.push_req(0, 0x101, 1, b"inside-seatbelt");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep = view.pop_rep(Duration::from_secs(3)).expect("REP inside Seatbelt");
    assert_eq!(rep.token, 0x101);
    assert_eq!(rep.error, 0);
    assert_eq!(
        view.slot_bytes(0, FUSE_OUT_HEADER_LEN as usize, b"inside-seatbelt".len()),
        b"inside-seatbelt"
    );

    // 5. Inside `(deny default)`: receive FSEvents invalidation pushed by unconfined FsdSupervisor!
    assert!(
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_secs(5)) >= 1,
        "FSEvents invalidation via FsdSupervisor did not arrive inside Seatbelt"
    );

    // 6. Inside `(deny default)`: survive mock_fsd crash + out-of-process respawn + fresh RPC!
    view.push_req(1, 0xdead, 9999, b"crash");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let crash_rep = view.pop_rep(Duration::from_secs(3)).expect("crash rep inside Seatbelt");
    assert_eq!(crash_rep.error, LINUX_ECONNRESET);

    view.push_req(2, 0x202, 1, b"respawned-under-seatbelt");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep2 = view.pop_rep(Duration::from_secs(5)).expect("post-respawn REP inside Seatbelt");
    assert_eq!(rep2.token, 0x202);
    assert_eq!(rep2.error, 0);
    assert_eq!(
        view.slot_bytes(2, FUSE_OUT_HEADER_LEN as usize, b"respawned-under-seatbelt".len()),
        b"respawned-under-seatbelt"
    );
    assert_ne!(svc.fsd_pid(), pid1);
}
