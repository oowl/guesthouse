// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The network and sound helpers.

use super::*;

pub(super) fn run_kosm_net_helper_child(real_dir: &Path) {
    if !guesthouse_jail::Support::probe().seccomp {
        return;
    }
    let preopened = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(real_dir.join("tap-sim.bin"))
        .expect("open pre-opened fd");
    let (pair_a, pair_b) = UnixStream::pair().expect("UnixStream::pair");

    let filter = guesthouse_jail::filters::kosm_net_helper();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_net_helper seccomp filter");
    assert_confined_thread_flags();

    // Allowed: AF_INET, AF_INET6 sockets + epoll + eventfd + pre-connected FD I/O + RW mmap.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
    ] {
        // SAFETY: scalar socket arguments.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert!(
            fd >= 0,
            "kosm_net_helper must allow socket({domain}, {kind}): {}",
            io::Error::last_os_error()
        );
        // SAFETY: `fd` was just returned by `socket`.
        unsafe { libc::close(fd) };
    }
    run_positive_poller_probe();
    assert_wx_denied_and_rw_allowed("kosm_net_helper");
    let msg = b"net-frame";
    // SAFETY: `pair_a`/`pair_b` are connected Unix stream sockets.
    assert_eq!(
        unsafe { libc::send(pair_a.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) } as usize,
        msg.len()
    );
    let mut buf = [0u8; 9];
    // SAFETY: `pair_b` is connected and `buf` is valid writable storage.
    assert_eq!(
        unsafe { libc::recv(pair_b.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) } as usize,
        msg.len()
    );
    assert_eq!(&buf, msg);

    // Denied: `bind` and `listen` (all hostfwds and net-sup.sock are pre-bound before jail).
    // SAFETY: creating an AF_INET SOCK_STREAM socket (allowed) to probe bind/listen denial.
    let probe_inet_raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(probe_inet_raw >= 0);
    // SAFETY: `probe_inet_raw` was just returned by `socket`.
    let probe_inet = unsafe { OwnedFd::from_raw_fd(probe_inet_raw) };
    // SAFETY: zeroed `sockaddr_in` populated with 127.0.0.1:0.
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = 0;
    sin.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes([127, 0, 0, 1]) };
    // SAFETY: `probe_inet` and `sin` are valid; seccomp rejects `bind` and `listen` with EPERM.
    assert_eq!(
        unsafe {
            libc::bind(
                probe_inet.as_raw_fd(),
                (&raw const sin).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper bind");
    // SAFETY: `probe_inet` is open; seccomp rejects `listen` with EPERM.
    assert_eq!(unsafe { libc::listen(probe_inet.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper listen");

    // Denied: ALL AF_UNIX sockets in plain NAT mode, socketpair, raw/packet/netlink sockets,
    // file/GPU opens, GPU & KVM ioctls, execve, ptrace.
    for (domain, kind, proto) in [
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0),
        (libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0),
        (libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0),
        (libc::AF_PACKET, libc::SOCK_RAW, 0),
        (libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_KOBJECT_UEVENT),
        (libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_RAW),
    ] {
        // SAFETY: scalar socket arguments; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, proto) };
        assert_eq!(fd, -1, "kosm_net_helper must deny socket({domain}, {kind}, {proto})");
        assert_eperm(&io::Error::last_os_error(), "kosm_net_helper forbidden socket");
    }
    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element output array; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper socketpair");
    assert_eperm(&File::open("/dev/nvidia0").unwrap_err(), "kosm_net_helper open(/dev/nvidia0)");
    assert_eperm(&File::open("/etc/passwd").unwrap_err(), "kosm_net_helper open(/etc/passwd)");
    let mut scratch = [0u8; 64];
    for cmd in [DRM_IOCTL_VERSION, NVIDIA_RM_IOCTL, KVM_GET_API_VERSION] {
        // SAFETY: `preopened` is valid; seccomp rejects GPU and KVM ioctls with EPERM.
        let rc = unsafe { libc::ioctl(preopened.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "kosm_net_helper must deny ioctl {cmd:#x}");
        assert_eperm(&io::Error::last_os_error(), "kosm_net_helper forbidden ioctl");
    }
    // SAFETY: scalar ptrace call; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper ptrace");
    assert_execve_eperm("kosm_net_helper");
}

pub(super) fn run_kosm_net_helper_bridged_child(real_dir: &Path) {
    if !guesthouse_jail::Support::probe().seccomp {
        return;
    }
    let preopened = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(real_dir.join("tap-bridged.bin"))
        .expect("open pre-opened tap fd");
    let sock_path = real_dir.join("net-bridged.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind bridged control socket");
    let mut client = UnixStream::connect(&sock_path).expect("pre-connect bridged client");
    client.write_all(b"hi").expect("queue greeting");
    // Pre-create an unconnected AF_UNIX socket before seccomp to prove `connect`/`bind`/`listen`
    // are individually blocked with EPERM even when a socket FD already exists.
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("new-bind.sock"));

    let filter = guesthouse_jail::filters::kosm_net_helper_bridged();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_net_helper_bridged seccomp filter");
    assert_confined_thread_flags();

    // Allowed: accept + getsockopt(SO_PEERCRED) on pre-bound socket, epoll/eventfd, FD I/O.
    let (mut accepted, _) = listener.accept().expect("bridged helper must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("bridged helper must allow SO_PEERCRED");
    let mut buf = [0u8; 2];
    accepted.read_exact(&mut buf).expect("read accepted greeting");
    assert_eq!(&buf, b"hi");
    run_positive_poller_probe();
    assert_wx_denied_and_rw_allowed("kosm_net_helper_bridged");

    // Denied: ALL socket creation (AF_INET, AF_INET6, AF_UNIX), socketpair, connect, bind, listen.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "kosm_net_helper_bridged must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_bridged socket");
    }
    // SAFETY: `unconn` and `target_sa` are valid; seccomp rejects `connect` with EPERM.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_bridged connect");
    // SAFETY: `unconn` and `bind_sa` are valid; seccomp rejects `bind` with EPERM.
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_bridged bind");
    // SAFETY: `unconn` is valid; seccomp rejects `listen` with EPERM.
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_bridged listen");

    assert_eperm(&File::open("/etc/passwd").unwrap_err(), "kosm_net_helper_bridged open(/etc/passwd)");
    let mut scratch = [0u8; 64];
    for cmd in [DRM_IOCTL_VERSION, NVIDIA_RM_IOCTL, KVM_GET_API_VERSION] {
        // SAFETY: `preopened` is valid; seccomp rejects GPU and KVM ioctls with EPERM.
        let rc = unsafe { libc::ioctl(preopened.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1);
        assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_bridged forbidden ioctl");
    }
    assert_execve_eperm("kosm_net_helper_bridged");
}

pub(super) fn run_kosm_net_helper_with_guestfwd_child(real_dir: &Path) {
    if !guesthouse_jail::Support::probe().seccomp {
        return;
    }
    let target_path = real_dir.join("guestfwd-target.sock");
    let _listener = UnixListener::bind(&target_path).expect("pre-bind guestfwd target");

    let filter = guesthouse_jail::filters::kosm_net_helper_with_guestfwd();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_net_helper_with_guestfwd seccomp filter");
    assert_confined_thread_flags();

    // Allowed: AF_INET + AF_UNIX SOCK_STREAM connect to guestfwd target.
    // SAFETY: scalar socket args.
    let inet_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(inet_fd >= 0);
    // SAFETY: `inet_fd` was just returned by `socket`.
    let probe_inet = unsafe { OwnedFd::from_raw_fd(inet_fd) };
    // SAFETY: zeroed `sockaddr_in` populated with 127.0.0.1:0; seccomp rejects bind/listen.
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes([127, 0, 0, 1]) };
    assert_eq!(
        unsafe {
            libc::bind(
                probe_inet.as_raw_fd(),
                (&raw const sin).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_with_guestfwd bind");
    assert_eq!(unsafe { libc::listen(probe_inet.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_with_guestfwd listen");
    drop(probe_inet);
    let stream = UnixStream::connect(&target_path)
        .expect("kosm_net_helper_with_guestfwd must allow AF_UNIX SOCK_STREAM connect");
    drop(stream);
    assert_wx_denied_and_rw_allowed("kosm_net_helper_with_guestfwd");

    // Denied: AF_UNIX SOCK_DGRAM, AF_UNIX SOCK_SEQPACKET, AF_NETLINK, AF_PACKET.
    for (domain, kind) in [
        (libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "kosm_net_helper_with_guestfwd must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "kosm_net_helper_with_guestfwd forbidden socket");
    }
}

pub(super) fn run_kosm_audio_helper_child(real_dir: &Path) {
    if !guesthouse_jail::Support::probe().seccomp {
        return;
    }
    let preopened = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(real_dir.join("audio-shm.bin"))
        .expect("open pre-opened fd");
    let sock_path = real_dir.join("audio-sup.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind audio control socket");
    let _client = UnixStream::connect(&sock_path).expect("pre-connect audio client");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);

    let filter = guesthouse_jail::filters::kosm_audio_helper();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_audio_helper seccomp filter");
    assert_confined_thread_flags();

    // Allowed: accept + SO_PEERCRED on pre-bound socket, memfd_create, epoll, eventfd, RW mmap.
    let (accepted, _) = listener.accept().expect("kosm_audio_helper must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("kosm_audio_helper must allow SO_PEERCRED");
    let shm = create_guest_ram_fd(host_page_size()).expect("kosm_audio_helper memfd_create");
    drop(shm);
    run_positive_poller_probe();
    assert_wx_denied_and_rw_allowed("kosm_audio_helper");

    // Denied: ALL sockets (including AF_UNIX!), connect, file/GPU opens, GPU/KVM ioctls.
    for (domain, kind) in [
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC),
        (libc::AF_INET, libc::SOCK_STREAM),
        (libc::AF_INET6, libc::SOCK_DGRAM),
        (libc::AF_NETLINK, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket arguments; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "kosm_audio_helper must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "kosm_audio_helper forbidden socket");
    }
    // SAFETY: `unconn` and `target_sa` are valid; seccomp rejects `connect` with EPERM.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_audio_helper connect");
    assert_eperm(&File::open("/dev/nvidia0").unwrap_err(), "kosm_audio_helper open(/dev/nvidia0)");
    assert_eperm(
        &File::open("/dev/dri/renderD128").unwrap_err(),
        "kosm_audio_helper open(/dev/dri/renderD128)",
    );
    let mut scratch = [0u8; 64];
    for cmd in [DRM_IOCTL_VERSION, NVIDIA_RM_IOCTL, KVM_GET_API_VERSION] {
        // SAFETY: `preopened` is valid; seccomp rejects GPU and KVM ioctls with EPERM.
        let rc = unsafe { libc::ioctl(preopened.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "kosm_audio_helper must deny ioctl {cmd:#x}");
        assert_eperm(&io::Error::last_os_error(), "kosm_audio_helper forbidden ioctl");
    }
    // SAFETY: scalar unshare call; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_audio_helper unshare");
    assert_execve_eperm("kosm_audio_helper");
}
