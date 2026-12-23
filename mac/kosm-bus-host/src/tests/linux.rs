// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::os_fd::{validate_doorbell_fd, validate_pshm_fd};
use crate::os_poll::{Event, Poller};
use crate::shm::{Doorbell, verify_peer_uid};
use guesthouse_kosm_bus_proto::{KOSM_AUDIO_PLAYBACK_RING_OFF, KOSM_AUDIO_QUEUE_PLAYBACK};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

fn write_ioevent(fd: RawFd) {
    // The same native u64 increment as KVM_IOEVENTFD, bypassing the MMIO handler.
    let one = 1u64;
    assert_eq!(unsafe { libc::write(fd, (&raw const one).cast(), size_of::<u64>()) }, 8);
}

#[test]
fn eventfd_drain_rearms_after_kernel_and_software_kicks() {
    let db = Doorbell::new().unwrap();
    let poller = Poller::new().unwrap();
    poller.add_read(db.read_fd(), 42).unwrap();
    let mut events = [Event::default(); 2];
    for _ in 0..2 {
        db.kick();
        write_ioevent(db.write_fd());
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 1);
        assert_eq!(events[0].tag, 42);
        assert!(db.drain());
        assert!(!db.drain());
        assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);
    }
}

fn start_helpers(dir: &Path, net: &NetConfig, audio: &AudioConfig) -> (NetHelperServer, AudioHelperServer) {
    let net_helper = NetHelperServer::start(NetHelperConfig {
        socket_path: dir.join("net.sock"),
        net: net.clone(),
        bridge_interface: None,
    })
    .unwrap();
    let audio_helper = AudioHelperServer::start(AudioHelperConfig {
        socket_path: dir.join("audio.sock"),
        mic_socket_path: None,
        sample_rate: audio.sample_rate,
        channels: audio.channels,
        initial_volume: audio.initial_volume,
        initial_muted: audio.initial_muted,
        enable_capture: false,
    })
    .unwrap();
    (net_helper, audio_helper)
}

#[test]
fn local_and_helper_queues_export_ioeventfds_and_drain_playback() {
    for remote in [false, true] {
        let dir = TempRunDir::new("ioevent");
        let net = NetConfig { num_queues: 2, ..NetConfig::default() };
        let audio = AudioConfig::default();
        let helpers = remote.then(|| start_helpers(dir.path(), &net, &audio));
        let host = KosmBusHost::create_with_helpers(
            HostConfig {
                run_dir: dir.path().to_owned(),
                service_mask: KOSM_BUS_HOST_SVC_FS
                    | KOSM_BUS_HOST_SVC_STREAM
                    | KOSM_BUS_HOST_SVC_NET
                    | KOSM_BUS_HOST_SVC_AUDIO,
                callbacks: HostCallbacks::default(),
                fs: Some(FsConfig::default()),
                net: Some(net),
                audio: Some(audio),
            },
            helpers.as_ref().map(|(net, _)| net.socket_path()),
            helpers.as_ref().map(|(_, audio)| audio.socket_path()),
        )
        .unwrap();

        let mut expected = std::collections::BTreeSet::new();
        expected.extend((0..KOSM_FS_NUM_QUEUES).map(|q| (KOSM_BUS_SVC_FS, q)));
        expected.extend((0..KOSM_STREAM_NUM_QUEUES).map(|q| (KOSM_BUS_SVC_STREAM, q)));
        expected.extend([0, 1, 4, 5].map(|q| (KOSM_BUS_SVC_NET, q)));
        expected.extend((0..KOSM_AUDIO_NUM_QUEUES).map(|q| (KOSM_BUS_SVC_AUDIO, q)));
        for db in host.doorbells() {
            assert!(expected.remove(&(db.service_id, db.queue_id)));
            assert_eq!(Some(db.bar0_offset), doorbell_offset(db.service_id, db.queue_id));
            validate_doorbell_fd(db.fd).unwrap();
            assert_ne!(unsafe { libc::fcntl(db.fd, libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
            assert_ne!(unsafe { libc::fcntl(db.fd, libc::F_GETFL) } & libc::O_NONBLOCK, 0);
        }
        assert!(expected.is_empty(), "missing doorbells: {expected:?}");
        let pb = host
            .doorbells()
            .iter()
            .find(|db| db.service_id == KOSM_BUS_SVC_AUDIO && db.queue_id == KOSM_AUDIO_QUEUE_PLAYBACK)
            .unwrap();
        let slice = host.slices().iter().find(|s| s.service_id == KOSM_BUS_SVC_AUDIO).unwrap();
        let mapped = MappedView::map_fd(slice.fd, slice.size as usize);
        let ring = mapped.ring_hdr(KOSM_AUDIO_PLAYBACK_RING_OFF as usize);
        // The freshly mapped ring is zeroed, so these 256 stereo S16 frames are silence.
        ring.head.store(1024, Ordering::Release);
        mapped.audio_header().playback_active.store(1, Ordering::Release);
        write_ioevent(pb.fd);
        let deadline = Instant::now() + Duration::from_secs(2);
        while ring.tail.load(Ordering::Acquire) != 1024 {
            assert!(Instant::now() < deadline, "playback eventfd did not wake remote={remote}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn reject_unconnected_peer_and_incompletely_sealed_slab() {
    // SAFETY: socket and memfd_create return fresh descriptors on success.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw >= 0);
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };
    assert_eq!(
        verify_peer_uid(sock.as_raw_fd(), unsafe { libc::geteuid() }).unwrap_err().raw_os_error(),
        Some(libc::ENOTCONN)
    );

    let raw =
        unsafe { libc::memfd_create(c"kosm-test".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    assert!(raw >= 0);
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let fd = fd.as_raw_fd();
    assert_eq!(unsafe { libc::ftruncate(fd, 16384) }, 0);
    assert!(validate_pshm_fd(fd, 16384).is_err());
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) }, 0);
    assert!(validate_pshm_fd(fd, 16384).is_err());
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_GROW) }, 0);
    // Size seals alone are insufficient without F_SEAL_SEAL (peer could add F_SEAL_WRITE).
    assert!(validate_pshm_fd(fd, 16384).is_err());
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SEAL) }, 0);
    validate_pshm_fd(fd, 16384).unwrap();
    assert!(validate_pshm_fd(fd, 32768).is_err());
    assert!(validate_doorbell_fd(fd).is_err());
    assert!(validate_doorbell_fd(sock.as_raw_fd()).is_err());

    // Reject non-eventfd anonymous inodes (epoll, timerfd, inotify) and pipes while accepting
    // both idle and saturated eventfds without modifying their counter or wake readiness.
    let ep_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    assert!(ep_raw >= 0);
    let ep_fd = unsafe { OwnedFd::from_raw_fd(ep_raw) };
    assert!(validate_doorbell_fd(ep_fd.as_raw_fd()).is_err());

    let tfd_raw =
        unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK) };
    assert!(tfd_raw >= 0);
    let tfd = unsafe { OwnedFd::from_raw_fd(tfd_raw) };
    assert!(validate_doorbell_fd(tfd.as_raw_fd()).is_err());

    let db = Doorbell::new().unwrap();
    validate_doorbell_fd(db.read_fd()).unwrap();
    let poller = Poller::new().unwrap();
    poller.add_read(db.read_fd(), 1).unwrap();
    let mut events = [Event::default(); 2];
    assert_eq!(poller.wait(&mut events, Some(Duration::ZERO)).unwrap(), 0);
    let max_minus_one = u64::MAX - 1;
    assert_eq!(unsafe { libc::write(db.write_fd(), (&raw const max_minus_one).cast(), size_of::<u64>()) }, 8);
    validate_doorbell_fd(db.read_fd()).unwrap();
}

fn thread_count() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[test]
fn deferred_host_starts_workers_once() {
    const CHILD: &str = "GH_KOSM_DEFERRED_RUN_DIR";
    let net = NetConfig { num_queues: 1, ..NetConfig::default() };
    let audio = AudioConfig::default();

    // Run only the VMM side in a fresh process. Helper engines start their own
    // threads during HELLO and unrelated libtest threads can come and go.
    let Some(dir) = std::env::var_os(CHILD) else {
        let dir = TempRunDir::new("deferred");
        let _helpers = start_helpers(dir.path(), &net, &audio);
        let _supervisor = FsdSupervisor::start(FsdSupervisorConfig {
            socket_path: dir.path().join("fs.sock"),
            fs: FsConfig::default(),
        })
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::linux::deferred_host_starts_workers_once", "--nocapture"])
            .env(CHILD, dir.path())
            .status()
            .unwrap();
        assert!(status.success(), "deferred host child failed: {status}");
        return;
    };

    let dir = PathBuf::from(dir);
    let baseline = thread_count();
    let fd_count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let initial_fds = fd_count();
    let msix = MsixRecorder::new();
    let rx_irqs = Arc::new(AtomicU64::new(0));
    let prepare = |remote: bool| {
        let recorder = Arc::clone(&msix);
        let rx = Arc::clone(&rx_irqs);
        let cfg = HostConfig {
            run_dir: dir.clone(),
            service_mask: KOSM_BUS_HOST_SVC_INPUT
                | KOSM_BUS_HOST_SVC_FS
                | KOSM_BUS_HOST_SVC_STREAM
                | KOSM_BUS_HOST_SVC_NET
                | KOSM_BUS_HOST_SVC_AUDIO,
            callbacks: HostCallbacks {
                raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| {
                    if v == u32::from(guesthouse_kosm_bus_proto::KOSM_BUS_MSIX_NET_RX_BASE) {
                        rx.fetch_add(1, Ordering::Release);
                    }
                    recorder.record(v);
                })),
                ..HostCallbacks::default()
            },
            fs: Some(FsConfig {
                share_path: dir.clone(),
                fs_supervisor_socket: remote.then(|| dir.join("fs.sock")),
                fsd_bin: (!remote).then(|| PathBuf::from("/bin/true")),
                ..FsConfig::default()
            }),
            net: Some(net.clone()),
            audio: Some(audio),
        };
        let host = KosmBusHost::create_deferred_with_helpers(
            cfg,
            remote.then(|| dir.join("net.sock")).as_deref(),
            remote.then(|| dir.join("audio.sock")).as_deref(),
        )
        .unwrap();
        assert_eq!(thread_count(), baseline, "threads during preparation, remote={remote}");
        assert_eq!(host.slices().len(), 7);
        assert_eq!(
            host.doorbells().len() as u32,
            KOSM_FS_NUM_QUEUES + KOSM_STREAM_NUM_QUEUES + 2 + KOSM_AUDIO_NUM_QUEUES
        );
        for db in host.doorbells() {
            validate_doorbell_fd(db.fd).unwrap();
        }
        host
    };

    // A prepared local service owns a child even before its watcher and I/O thread start.
    let local = prepare(false);
    let pid = local.fs.as_ref().unwrap().fsd_pid();
    assert!(pid > 0);
    drop(local);
    // SAFETY: query only our specific child, with no status output requested.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    assert_eq!(fd_count(), initial_fds);

    let host = prepare(true);
    let slices = host.slices().to_vec();
    let doorbells = host.doorbells().to_vec();
    check_deferred_traffic(&host, &dir, &msix, &rx_irqs, baseline);
    assert_eq!(host.slices(), slices);
    assert_eq!(host.doorbells(), doorbells);
    drop(host);
    let deadline = Instant::now() + Duration::from_secs(2);
    while thread_count() != baseline {
        assert!(Instant::now() < deadline, "host threads survived teardown");
        std::thread::yield_now();
    }
    assert_eq!(fd_count(), initial_fds);
}

fn check_deferred_traffic(
    host: &KosmBusHost,
    dir: &Path,
    msix: &MsixRecorder,
    rx_irqs: &AtomicU64,
    baseline: usize,
) {
    use guesthouse_kosm_bus_proto::{
        KOSM_BUS_MSIX_AUDIO_PLAYBACK, KOSM_BUS_MSIX_FS_REP, KOSM_BUS_MSIX_INPUT_BASE, KOSM_FS_QUEUE_REQ,
        KOSM_FS_REP_RING_OFF, KOSM_FS_REQ_RING_OFF, KOSM_INPUT_WAKE_FILE, KOSM_STREAM_AGENT_RX_DATA_SIZE,
        KOSM_STREAM_AGENT_RX_OFFSET, KOSM_STREAM_AGENT_SOCK, KOSM_STREAM_VDEC_SOCK, KOSM_VDEC_SHM_MAGIC,
    };
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let map = |offset| {
        let slice = host.slices().iter().find(|s| s.bar4_offset == offset).unwrap();
        MappedView::map_fd(slice.fd, slice.size as usize)
    };
    let fs = map(KOSM_BUS_BAR4_FS_OFFSET);
    let stream = map(KOSM_BUS_BAR4_STREAM_OFFSET);
    let audio = map(KOSM_BUS_BAR4_AUDIO_OFFSET);
    let timeout = Duration::from_secs(3);

    // All listeners and the FIFO must already be live. Queue a request for the dry FS backend.
    let mut agent = UnixStream::connect(dir.join(KOSM_STREAM_AGENT_SOCK)).unwrap();
    agent.write_all(b"hello").unwrap();
    let vdec = UnixStream::connect(dir.join(KOSM_STREAM_VDEC_SOCK)).unwrap();
    vdec.set_read_timeout(Some(timeout)).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(KOSM_INPUT_WAKE_FILE))
        .unwrap()
        .write_all(&[1])
        .unwrap();
    fs.ring_hdr(KOSM_FS_REQ_RING_OFF as usize).head.store(1, Ordering::Release);
    host.doorbell_kick(KOSM_BUS_SVC_FS, KOSM_FS_QUEUE_REQ, 1);
    assert_eq!(msix.count(u32::from(KOSM_BUS_MSIX_INPUT_BASE)), 0);

    for _ in 0..2 {
        host.start_workers().unwrap();
        assert_eq!(thread_count(), baseline + 6, "input, FS, stream, VDEC and both IRQ workers");
    }
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_INPUT_BASE), 1, timeout), 1);
    assert_eq!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_REP), 1, timeout), 1);
    assert_eq!(fs.ring_hdr(KOSM_FS_REP_RING_OFF as usize).head.load(Ordering::Acquire), 1);
    assert_eq!(super::services::recv_vdec_hello(&vdec).0.magic, KOSM_VDEC_SHM_MAGIC);
    assert_eq!(
        super::services::guest_stream_read_exact(
            &stream,
            KOSM_STREAM_AGENT_RX_OFFSET as usize,
            KOSM_STREAM_AGENT_RX_DATA_SIZE as usize,
            5,
            || host.doorbell_kick(KOSM_BUS_SVC_STREAM, 1, 1),
        ),
        b"hello"
    );
    host.net.as_ref().unwrap().test_dhcp_roundtrip(rx_irqs);
    let playback = audio.ring_hdr(KOSM_AUDIO_PLAYBACK_RING_OFF as usize);
    playback.head.store(1024, Ordering::Release);
    audio.audio_header().playback_active.store(1, Ordering::Release);
    host.doorbell_kick(KOSM_BUS_SVC_AUDIO, KOSM_AUDIO_QUEUE_PLAYBACK, 1);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_AUDIO_PLAYBACK), 1, timeout) >= 1);
    assert_eq!(playback.tail.load(Ordering::Acquire), 1024);
}
