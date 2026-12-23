// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker for VirGL and Venus.

use super::*;

pub(super) fn virgl_worker_confinement(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }

    let memfd = create_guest_ram_fd(host_page_size()).expect("create memfd for virgl_worker probe");
    let cache_dir = real_dir.join("cache");
    fs::create_dir_all(&cache_dir).expect("create shader cache dir");
    let ungranted_nvidia = real_dir.join("ungranted-nvidia0");
    let ungranted_kvm = real_dir.join("ungranted-kvm");
    fs::write(&ungranted_nvidia, b"nv\n").expect("write ungranted-nvidia0");
    fs::write(&ungranted_kvm, b"kvm\n").expect("write ungranted-kvm");
    let nvidia_exists = Path::new("/dev/nvidia0").exists();
    let kvm_exists = Path::new("/dev/kvm").exists();

    let sock_path = real_dir.join("virgl.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind virgl control socket");
    let mut client = UnixStream::connect(&sock_path).expect("pre-connect virgl client");
    client.write_all(b"vg-ok").expect("queue virgl greeting");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("virgl-new-bind.sock"));

    if support.landlock_abi >= 4 {
        let mut plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        plan.grant(guesthouse_jail::Grant::Own, &cache_dir);
        guesthouse_jail::landlock::apply(&plan).expect("apply virgl_worker Landlock plan");
    }

    let filter = guesthouse_jail::filters::virgl_worker(true);
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install virgl_worker(true) seccomp filter");
    assert_confined_thread_flags();

    // === POSITIVE PROBES ===
    // 1. DRM ('d') and DMA-BUF ('b') ioctls pass seccomp and reach the kernel (ENOTTY, not EPERM).
    let mut scratch = [0u8; 64];
    for (name, cmd) in [("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION), ("DMA_BUF_IOCTL_SYNC", DMA_BUF_IOCTL_SYNC)]
    {
        // SAFETY: `memfd` is open and `scratch` is valid; kernel returns ENOTTY once seccomp allows.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "virgl_worker {name} ({cmd:#x}) on memfd must return -1/ENOTTY");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTTY),
            "virgl_worker must allow {name} ({cmd:#x}) through seccomp (expected ENOTTY, not EPERM)"
        );
    }

    // 2. Pre-bound Unix listener accept + SO_PEERCRED + read, Venus socketpair(STREAM|SEQPACKET),
    //    epoll/eventfd, memfd_create, atomic shader-cache mkdir/rename/unlink inside <run>/cache,
    //    and `PROT_EXEC` mmap (for `dlopen("libvirglrenderer.so.1")` / Mesa shader JIT) work.
    let (mut accepted, _) = listener.accept().expect("virgl_worker must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("virgl_worker must allow SO_PEERCRED");
    let mut greeting = [0u8; 5];
    accepted.read_exact(&mut greeting).expect("read queued virgl greeting");
    assert_eq!(&greeting, b"vg-ok");

    for kind in [libc::SOCK_STREAM | libc::SOCK_CLOEXEC, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC] {
        let mut sp = [-1 as libc::c_int; 2];
        // SAFETY: valid 2-element array; virgl_worker permits AF_UNIX STREAM/SEQPACKET pairs.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, sp.as_mut_ptr()) },
            0,
            "virgl_worker must allow AF_UNIX socketpair({kind}): {}",
            io::Error::last_os_error()
        );
        // SAFETY: both FDs were returned by `socketpair`.
        unsafe {
            libc::close(sp[0]);
            libc::close(sp[1]);
        }
    }
    run_positive_poller_probe();
    let extra_mem = create_guest_ram_fd(host_page_size()).expect("virgl_worker memfd_create");
    drop(extra_mem);

    let sub = cache_dir.join("mesa_shader_cache");
    fs::create_dir(&sub).expect("mkdir inside Landlock-granted shader cache");
    let tmp_shader = sub.join("entry.tmp");
    let final_shader = sub.join("entry.bin");
    fs::write(&tmp_shader, b"spv").expect("write shader cache entry");
    fs::rename(&tmp_shader, &final_shader).expect("atomic rename inside shader cache");
    assert_eq!(fs::read(&final_shader).expect("read shader cache entry"), b"spv");
    fs::remove_file(&final_shader).expect("unlink inside shader cache");

    let page = host_page_size();
    // SAFETY: anonymous RX mapping unmapped immediately below (models dlopen/Mesa JIT).
    let jit = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(jit, libc::MAP_FAILED, "virgl_worker must allow PROT_EXEC mmap for Mesa JIT");
    // SAFETY: `jit` was returned by `mmap` with length `page`.
    assert_eq!(unsafe { libc::munmap(jit, page) }, 0);

    // === NEGATIVE PROBES ===
    // 1. Denied ioctls: KVM (0xAE), NVIDIA RM ('F'), NVIDIA UVM, usbfs ('U'), TIOCSTI, TUN -> EPERM.
    for (name, cmd) in [
        ("KVM", KVM_GET_API_VERSION),
        ("NVIDIA_RM", NVIDIA_RM_IOCTL),
        ("UVM_INITIALIZE", UVM_INITIALIZE_IOCTL),
        ("UVM_RAW_1", 1),
        ("USBDEVFS_BULK", USBDEVFS_BULK),
        ("USBDEVFS_CONTROL", USBDEVFS_CONTROL),
        ("TIOCSTI", libc::TIOCSTI as u32),
        ("TUNSETIFF", TUNSETIFF_IOCTL),
    ] {
        // SAFETY: `memfd` is valid; seccomp blocks forbidden ioctls with EPERM.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "virgl_worker must deny {name} ioctl ({cmd:#x})");
        assert_eperm(&io::Error::last_os_error(), &format!("virgl_worker {name} ioctl"));
    }

    // 2. Denied sockets: AF_INET, AF_INET6, AF_NETLINK, AF_PACKET, AF_UNIX, SOCK_DGRAM pair,
    //    connect, bind, listen -> EPERM.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "virgl_worker must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "virgl_worker forbidden socket");
    }
    let mut dgram_sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element array; seccomp rejects SOCK_DGRAM socketpair.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0, dgram_sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker socketpair(SOCK_DGRAM)");
    // SAFETY: `unconn` and addresses are valid; seccomp rejects connect/bind/listen.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker connect");
    // SAFETY: `unconn` and `bind_sa` are valid; seccomp rejects bind.
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker bind");
    // SAFETY: `unconn` is valid; seccomp rejects listen.
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker listen");

    // 3. Denied escape & metadata syscalls: ptrace, unshare, mount, fcntl(F_SETOWN), chmod, io_uring.
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker ptrace");
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker unshare");
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker mount");
    assert_eq!(unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_SETOWN, libc::getpid()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker fcntl(F_SETOWN)");
    assert_eq!(unsafe { libc::syscall(libc::SYS_fchmod, memfd.as_raw_fd(), 0o600) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker fchmod");
    let uring_err = io_uring::IoUring::new(4).err().expect("virgl_worker must deny io_uring_setup");
    assert_eperm(&uring_err, "virgl_worker io_uring_setup");

    // 4. Ungranted paths (/etc/passwd, /dev/null, ungranted-nvidia0, ungranted-kvm,
    //    /dev/nvidia0, /dev/kvm) and unlink outside `<run>/cache` -> EACCES/EPERM.
    if support.landlock_abi >= 4 {
        for denied in [
            Path::new("/etc/passwd"),
            Path::new("/dev/null"),
            ungranted_nvidia.as_path(),
            ungranted_kvm.as_path(),
        ] {
            let err = File::open(denied)
                .expect_err(&format!("virgl_worker Landlock must deny open({})", denied.display()));
            assert_denied(&err, &format!("virgl_worker open({})", denied.display()));
        }
        let rm_outside = fs::remove_file(&ungranted_nvidia)
            .expect_err("virgl_worker Landlock must deny unlink outside <run>/cache");
        assert_denied(&rm_outside, "virgl_worker unlink outside cache");

        for (path, existed) in [("/dev/nvidia0", nvidia_exists), ("/dev/kvm", kvm_exists)] {
            let err = File::open(path).expect_err(&format!("virgl_worker must not open {path}"));
            if existed {
                assert_denied(&err, &format!("virgl_worker open({path})"));
            } else {
                assert!(
                    matches!(err.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound),
                    "unexpected error opening absent {path}: {err:?}"
                );
            }
        }
    }
}

pub(super) fn virgl_worker_native_confinement(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }

    let memfd = create_guest_ram_fd(host_page_size()).expect("create memfd for virgl_worker(false)");
    let cache_dir = real_dir.join("cache-native");
    fs::create_dir_all(&cache_dir).expect("create native shader cache dir");
    let sock_path = real_dir.join("virgl-native.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind virgl native control socket");
    let mut client = UnixStream::connect(&sock_path).expect("pre-connect virgl native client");
    client.write_all(b"nv-vg").expect("queue virgl native greeting");

    if support.landlock_abi >= 4 {
        let mut plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        plan.grant(guesthouse_jail::Grant::Own, &cache_dir);
        guesthouse_jail::landlock::apply(&plan).expect("apply virgl_worker(false) Landlock plan");
    }

    let filter = guesthouse_jail::filters::virgl_worker(false);
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install virgl_worker(false) seccomp filter");
    assert_confined_thread_flags();

    // Positive probes: DRM/DMA-BUF ioctls, pre-bound accept + SO_PEERCRED, PROT_EXEC (Mesa JIT),
    // thread spawn (thread-only clone), self tgkill, and cache writes all succeed.
    let mut scratch = [0u8; 64];
    for (name, cmd) in [("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION), ("DMA_BUF_IOCTL_SYNC", DMA_BUF_IOCTL_SYNC)]
    {
        // SAFETY: `memfd` is open and `scratch` is valid; kernel returns ENOTTY once seccomp allows.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "virgl_worker(false) {name} must return -1/ENOTTY");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ENOTTY));
    }

    let (mut accepted, _) = listener.accept().expect("virgl_worker(false) must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("virgl_worker(false) must allow SO_PEERCRED");
    let mut greeting = [0u8; 5];
    accepted.read_exact(&mut greeting).expect("read queued virgl native greeting");
    assert_eq!(&greeting, b"nv-vg");

    let page = host_page_size();
    // SAFETY: anonymous RX mapping unmapped immediately below (models dlopen/Mesa JIT).
    let jit = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(jit, libc::MAP_FAILED, "virgl_worker(false) must allow PROT_EXEC mmap for Mesa JIT");
    // SAFETY: `jit` was returned by `mmap` with length `page`.
    assert_eq!(unsafe { libc::munmap(jit, page) }, 0);

    // Self-directed `tgkill` succeeds; foreign-PID `tgkill` fails with EPERM.
    // SAFETY: scalar no-op signal 0 on self.
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), libc::syscall(libc::SYS_gettid), 0) },
        0
    );
    let foreign_pid: libc::pid_t = if std::process::id() == 1 { 2 } else { 1 };
    // SAFETY: seccomp intercepts foreign-PID `tgkill` with EPERM before signal dispatch.
    assert_eq!(unsafe { libc::syscall(libc::SYS_tgkill, foreign_pid, foreign_pid, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker(false) foreign tgkill");

    let handle = std::thread::Builder::new()
        .name("virgl-native-t".to_string())
        .spawn(|| {
            assert_confined_thread_flags();
            0x42_u32
        })
        .expect("virgl_worker(false) must permit thread-only clone");
    assert_eq!(handle.join().expect("thread join"), 0x42_u32);

    // Negative probes: execve, fork, and ALL socketpair variants MUST fail with EPERM!
    assert_execve_eperm("virgl_worker(false)");
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::fork() }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker(false) fork");
    for kind in [
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
    ] {
        let mut sp = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, sp.as_mut_ptr()) }, -1);
        assert_eperm(&io::Error::last_os_error(), "virgl_worker(false) socketpair");
    }
}

pub(super) fn virgl_worker_software_confinement(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }

    let memfd = create_guest_ram_fd(host_page_size()).expect("create memfd for virgl_worker_software");
    let sock_path = real_dir.join("virgl-sw.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind virgl software control socket");
    let mut client = UnixStream::connect(&sock_path).expect("pre-connect virgl software client");
    client.write_all(b"sw-ok").expect("queue virgl software greeting");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just returned by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("virgl-sw-new-bind.sock"));
    let dir_cstr = std::ffi::CString::new(real_dir.join("sub").as_os_str().as_encoded_bytes()).unwrap();
    let file_cstr = std::ffi::CString::new(real_dir.join("a").as_os_str().as_encoded_bytes()).unwrap();
    let renamed_cstr = std::ffi::CString::new(real_dir.join("b").as_os_str().as_encoded_bytes()).unwrap();

    if support.landlock_abi >= 4 {
        let plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        guesthouse_jail::landlock::apply(&plan).expect("apply zero-grant Landlock for virgl software");
    }

    let filter = guesthouse_jail::filters::virgl_worker_software();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install virgl_worker_software seccomp filter");
    assert_confined_thread_flags();

    // === POSITIVE PROBES ===
    // 1. Pre-bound Unix listener accept + SO_PEERCRED + FIONBIO + read, epoll/eventfd,
    //    memfd_create + ftruncate + fallocate + fstatfs, and self prlimit64(0).
    let (mut accepted, _) = listener.accept().expect("virgl_worker_software must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("virgl_worker_software must allow SO_PEERCRED");
    accepted.set_nonblocking(true).expect("virgl_worker_software must allow FIONBIO");
    accepted.set_nonblocking(false).expect("virgl_worker_software must allow FIONBIO off");
    let mut greeting = [0u8; 5];
    accepted.read_exact(&mut greeting).expect("read queued virgl software greeting");
    assert_eq!(&greeting, b"sw-ok");

    run_positive_poller_probe();
    let extra_mem = create_guest_ram_fd(host_page_size()).expect("virgl_worker_software memfd_create");
    // SAFETY: `extra_mem` is open; `fstatfs` populates `sfs`.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstatfs(extra_mem.as_raw_fd(), &raw mut sfs) }, 0);
    // SAFETY: `memfd` is open; `fallocate` allocates inside its page.
    assert_eq!(unsafe { libc::fallocate(memfd.as_raw_fd(), 0, 0, host_page_size() as libc::off_t) }, 0);
    drop(extra_mem);

    let mut self_rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `prlimit64(0, ...)` queries self limits.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                0 as libc::pid_t,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut self_rlim,
            )
        },
        0
    );

    // 2. Strict W^X: `PROT_EXEC` on `mmap` and `mprotect` returns EPERM while RW/RO succeeds.
    assert_wx_denied_and_rw_allowed("virgl_worker_software");

    // 3. Thread spawn via `std::thread::spawn` succeeds (thread-only `clone`, `clone3 -> ENOSYS`)
    //    and inherits W^X + zero GPU ioctls + zero `openat` confinement!
    let memfd_raw = memfd.as_raw_fd();
    let handle = std::thread::Builder::new()
        .name("virgl-sw-worker".to_string())
        .spawn(move || {
            assert_confined_thread_flags();
            assert_wx_denied_and_rw_allowed("virgl_worker_software thread");
            let mut scratch = [0u8; 64];
            // SAFETY: `memfd_raw` remains open until join; seccomp blocks DRM ioctl with EPERM.
            assert_eq!(
                unsafe { libc::ioctl(memfd_raw, DRM_IOCTL_VERSION as libc::Ioctl, scratch.as_mut_ptr()) },
                -1
            );
            assert_eperm(&io::Error::last_os_error(), "virgl_worker_software thread DRM ioctl");
            assert_eperm(&File::open("/etc/passwd").unwrap_err(), "virgl_worker_software thread openat");
            0x50F7_u32
        })
        .expect("std::thread::spawn must succeed under virgl_worker_software");
    assert_eq!(handle.join().expect("virgl_worker_software thread join"), 0x50F7_u32);

    // === NEGATIVE PROBES ===
    // 1. ALL GPU & KVM ioctls return EPERM (NOT ENOTTY!).
    let mut scratch = [0u8; 64];
    for (name, cmd) in [
        ("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION),
        ("DMA_BUF_IOCTL_SYNC", DMA_BUF_IOCTL_SYNC),
        ("NVIDIA_RM", NVIDIA_RM_IOCTL),
        ("UVM_INITIALIZE", UVM_INITIALIZE_IOCTL),
        ("KVM", KVM_GET_API_VERSION),
        ("USBDEVFS_BULK", USBDEVFS_BULK),
        ("TIOCSTI", libc::TIOCSTI as u32),
        ("TUNSETIFF", TUNSETIFF_IOCTL),
    ] {
        // SAFETY: `memfd` is valid; seccomp rejects every GPU/KVM ioctl with EPERM.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "virgl_worker_software must deny {name} ioctl ({cmd:#x})");
        assert_eperm(&io::Error::last_os_error(), &format!("virgl_worker_software {name} ioctl"));
    }

    // 2. Denied execve, fork, all sockets & socketpair, connect/bind/listen -> EPERM.
    assert_execve_eperm("virgl_worker_software");
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::fork() }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software fork");
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        assert_eq!(unsafe { libc::socket(domain, kind, 0) }, -1);
        assert_eperm(&io::Error::last_os_error(), "virgl_worker_software socket");
    }
    for kind in [
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
    ] {
        let mut sp = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, sp.as_mut_ptr()) }, -1);
        assert_eperm(&io::Error::last_os_error(), "virgl_worker_software socketpair");
    }
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software connect");
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software bind");
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software listen");

    // 3. Denied openat, mkdirat, unlinkat, renameat*, kill, ptrace, unshare, mount,
    //    fcntl(F_SETOWN), io_uring_setup, prlimit64(1), prctl(PR_SET_DUMPABLE) -> EPERM.
    for path in ["/etc/passwd", "/dev/dri/renderD128", "/dev/nvidia0", "/dev/kvm"] {
        assert_eperm(&File::open(path).unwrap_err(), &format!("virgl_worker_software open({path})"));
    }
    // SAFETY: NUL-terminated C strings; seccomp intercepts before VFS.
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_mkdirat, libc::AT_FDCWD, dir_cstr.as_ptr(), 0o700 as libc::mode_t) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software mkdirat");
    assert_eq!(unsafe { libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, file_cstr.as_ptr(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software unlinkat");
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                file_cstr.as_ptr(),
                libc::AT_FDCWD,
                renamed_cstr.as_ptr(),
                0 as libc::c_uint,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software renameat2");
    assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software kill");
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software ptrace");
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software unshare");
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software mount");
    assert_eq!(unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_SETOWN, libc::getpid()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software fcntl(F_SETOWN)");
    let uring_err = io_uring::IoUring::new(4).err().expect("virgl_worker_software must deny io_uring_setup");
    assert_eperm(&uring_err, "virgl_worker_software io_uring_setup");
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                1 as libc::pid_t,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut self_rlim,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software prlimit64(1)");
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "virgl_worker_software PR_SET_DUMPABLE");
}
