// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker for NVIDIA cards and its sensor process.

use super::*;

pub(super) fn nvfwd_worker_confinement(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }

    let memfd = create_guest_ram_fd(host_page_size()).expect("create memfd for nvfwd_worker probe");
    let mut pipe_fds = [-1 as libc::c_int; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
    // SAFETY: both descriptors were returned by `pipe2`.
    let pipe_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let _pipe_wr = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    let granted_file = real_dir.join("allow.txt");
    let ungranted_kvm = real_dir.join("ungranted-kvm");
    fs::write(&granted_file, b"allow-ok\n").expect("write granted allow.txt");
    fs::write(&ungranted_kvm, b"secret-kvm\n").expect("write ungranted-kvm");
    let granted_cstr = std::ffi::CString::new(granted_file.as_os_str().as_encoded_bytes()).unwrap();
    let renamed_cstr =
        std::ffi::CString::new(real_dir.join("renamed.txt").as_os_str().as_encoded_bytes()).unwrap();
    let kvm_exists = Path::new("/dev/kvm").exists();

    let sock_path = real_dir.join("nvfwd.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind nvfwd control socket");
    let mut client = UnixStream::connect(&sock_path).expect("pre-connect nvfwd client");
    client.write_all(b"nv-ok").expect("queue nvfwd greeting");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("nvfwd-new-bind.sock"));

    if support.landlock_abi >= 4 {
        let mut plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        plan.grant(guesthouse_jail::Grant::Read, &granted_file);
        guesthouse_jail::landlock::apply(&plan).expect("apply nvfwd_worker Landlock plan");
    }

    // Spawn a dummy child inside the same Landlock domain (models `nvfwd-sensord` managed via
    // a pre-opened pidfd) and open its pidfd BEFORE installing `nvfwd_worker(false)` seccomp
    // so we can prove `SYS_pidfd_send_signal` + `SYS_wait4` succeed while `SYS_kill` and
    // post-jail `SYS_pidfd_open` fail closed with EPERM.
    // SAFETY: process is strictly single-threaded; child only calls async-signal-safe `pause`/`_exit`.
    let child_pid = unsafe { libc::fork() };
    assert!(child_pid >= 0, "fork dummy child before seccomp failed: {}", io::Error::last_os_error());
    if child_pid == 0 {
        // SAFETY: async-signal-safe syscalls in freshly forked child.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            loop {
                libc::pause();
            }
        }
    }
    // SAFETY: `child_pid` is our live child process; `pidfd_open` returns a new fd.
    let raw_pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child_pid, 0 as libc::c_uint) };
    assert!(raw_pidfd >= 0, "pre-jail pidfd_open failed: {}", io::Error::last_os_error());
    // SAFETY: `raw_pidfd` was just returned by `pidfd_open`.
    let child_pidfd = unsafe { OwnedFd::from_raw_fd(raw_pidfd as libc::c_int) };

    let filter = guesthouse_jail::filters::nvfwd_worker(false);
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install nvfwd_worker(false) seccomp filter");
    assert_confined_thread_flags();

    // === POSITIVE PROBES ===
    // 1. NVIDIA RM ('F'), UVM (UVM_INITIALIZE / UVM_DEINITIALIZE / UVM_IS_8_SUPPORTED /
    //    raw 1..=85), DRM ('d'), and DMA-BUF ('b') ioctls pass seccomp and reach the kernel
    //    (returning ENOTTY, NOT EPERM, on a memfd; UVM_RESERVE_VA = 1 is probed on a non-S_ISREG
    //    pipe FD because VFS `file_ioctl` intercepts cmd 1 as `FIBMAP` -> CAP_SYS_RAWIO/EPERM on
    //    regular files such as memfd).
    let mut scratch = [0u8; 64];
    for (name, cmd) in [
        ("NVIDIA_RM_IOCTL", NVIDIA_RM_IOCTL),
        ("UVM_INITIALIZE", UVM_INITIALIZE_IOCTL),
        ("UVM_DEINITIALIZE", UVM_DEINITIALIZE_IOCTL),
        ("UVM_IS_8_SUPPORTED", UVM_IS_8_SUPPORTED_IOCTL),
        ("UVM_REGION_COMMIT", 3),
        ("UVM_MAP_EXTERNAL_ALLOCATION", 33),
        ("UVM_UNMAP_DMA_BUF", 85),
        ("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION),
        ("DMA_BUF_IOCTL_SYNC", DMA_BUF_IOCTL_SYNC),
    ] {
        // SAFETY: `memfd` is open and `scratch` is valid; kernel returns ENOTTY once seccomp allows.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "nvfwd_worker {name} ({cmd:#x}) on memfd must return -1/ENOTTY");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTTY),
            "nvfwd_worker must allow {name} ({cmd:#x}) through seccomp (expected ENOTTY, not EPERM)"
        );
    }
    // SAFETY: `pipe_rd` is non-S_ISREG so VFS `FIBMAP` does not shadow `UVM_RESERVE_VA` (1).
    assert_eq!(unsafe { libc::ioctl(pipe_rd.as_raw_fd(), 1 as libc::Ioctl, scratch.as_mut_ptr()) }, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ENOTTY),
        "nvfwd_worker must allow UVM_RESERVE_VA (1) through seccomp on non-regular FD (expected ENOTTY)"
    );

    // 2. Pre-bound Unix listener accept + SO_PEERCRED + FIONBIO + read, epoll/eventfd,
    //    memfd_create, self prlimit64(0), granted file read, and W^X RW mapping all work.
    let (mut accepted, _) = listener.accept().expect("nvfwd_worker must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("nvfwd_worker must allow SO_PEERCRED");
    accepted.set_nonblocking(true).expect("nvfwd_worker must allow FIONBIO");
    accepted.set_nonblocking(false).expect("nvfwd_worker must allow FIONBIO off");
    let mut greeting = [0u8; 5];
    accepted.read_exact(&mut greeting).expect("read queued greeting");
    assert_eq!(&greeting, b"nv-ok");
    run_positive_poller_probe();
    let extra_mem = create_guest_ram_fd(host_page_size()).expect("nvfwd_worker memfd_create");
    drop(extra_mem);
    assert_eq!(fs::read(&granted_file).expect("read Landlock-granted file"), b"allow-ok\n");
    let mut self_rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `prlimit64(0, ...)` queries self limits into `self_rlim`.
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
    // W^X probe: verifies `mmap(PROT_EXEC)` and `mprotect(PROT_EXEC)` return EPERM, while RW succeeds.
    assert_wx_denied_and_rw_allowed("nvfwd_worker");

    // 3. Open `SYS_kill` and post-jail `SYS_pidfd_open` are strictly DENIED with EPERM, while
    //    `SYS_pidfd_send_signal` + `SYS_wait4` cleanly terminate and reap ONLY the pre-opened
    //    child pidfd!
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::kill(child_pid, libc::SIGTERM) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker(false) kill(child)");
    assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker(false) kill(self)");
    assert_eq!(unsafe { libc::syscall(libc::SYS_pidfd_open, child_pid, 0 as libc::c_uint) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker(false) post-jail pidfd_open");

    // SAFETY: `child_pidfd` is a valid pre-opened pidfd for our child in the same Landlock domain.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                child_pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            )
        },
        0,
        "nvfwd_worker(false) must allow pidfd_send_signal on pre-opened child pidfd: {}",
        io::Error::last_os_error()
    );
    let mut child_status: libc::c_int = 0;
    // SAFETY: `child_pid` is our child and `&mut child_status` is writable.
    assert_eq!(
        unsafe { libc::waitpid(child_pid, &raw mut child_status, 0) },
        child_pid,
        "nvfwd_worker(false) must allow wait4 reaping of child: {}",
        io::Error::last_os_error()
    );
    assert!(
        libc::WIFSIGNALED(child_status) && libc::WTERMSIG(child_status) == libc::SIGKILL,
        "expected child terminated by SIGKILL, got status {child_status:#x}"
    );
    drop(child_pidfd);

    // === NEGATIVE PROBES ===
    // 1. Denied ioctls: KVM (0xAE), usbfs ('U'), TIOCSTI, TUNSETIFF ('T'), and unassigned UVM
    //    numbers (0, 8, 9, 11, 86, 127, 128) -> EPERM.
    for (name, cmd) in [
        ("KVM", KVM_GET_API_VERSION),
        ("USBDEVFS_BULK", USBDEVFS_BULK),
        ("USBDEVFS_CONTROL", USBDEVFS_CONTROL),
        ("TIOCSTI", libc::TIOCSTI as u32),
        ("TUNSETIFF", TUNSETIFF_IOCTL),
        ("UVM_ZERO", 0),
        ("UVM_UNASSIGNED_8", 8),
        ("UVM_UNASSIGNED_9", 9),
        ("UVM_UNASSIGNED_11", 11),
        ("UVM_UNASSIGNED_86", 86),
        ("UVM_UNASSIGNED_127", 127),
        ("UVM_128", 128),
    ] {
        // SAFETY: `memfd` is valid; seccomp blocks forbidden ioctls with EPERM.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "nvfwd_worker must deny {name} ioctl ({cmd:#x})");
        assert_eperm(&io::Error::last_os_error(), &format!("nvfwd_worker {name} ioctl"));
    }

    // 2. Denied sockets: AF_INET, AF_INET6, AF_UNIX, AF_NETLINK, AF_PACKET, socketpair,
    //    connect, bind, listen -> EPERM.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "nvfwd_worker must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "nvfwd_worker forbidden socket");
    }
    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element array; seccomp rejects socketpair when allow_exec == false.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker(false) socketpair");
    // SAFETY: `unconn` and socket addresses are valid; seccomp rejects connect/bind/listen.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker connect");
    // SAFETY: `unconn` and `bind_sa` are valid; seccomp rejects bind.
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker bind");
    // SAFETY: `unconn` is valid; seccomp rejects listen.
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker listen");

    // 3. Denied execve, fork, ptrace, unshare, mount, fcntl(F_SETOWN), fs mutations -> EPERM.
    assert_execve_eperm("nvfwd_worker");
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::fork() }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker fork");
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker ptrace");
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker unshare");
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker mount");
    assert_eq!(unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_SETOWN, libc::getpid()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker fcntl(F_SETOWN)");
    assert_eq!(unsafe { sys_chmod(granted_cstr.as_ptr(), 0o600) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker chmod");
    assert_eq!(unsafe { libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, granted_cstr.as_ptr(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker unlinkat");
    assert_eq!(unsafe { sys_rename(granted_cstr.as_ptr(), renamed_cstr.as_ptr()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_worker rename");

    // 4. Ungranted paths (/etc/passwd, /dev/null, ungranted-kvm, and /dev/kvm) -> EACCES/EPERM.
    if support.landlock_abi >= 4 {
        for denied in [Path::new("/etc/passwd"), Path::new("/dev/null"), ungranted_kvm.as_path()] {
            let err = File::open(denied)
                .expect_err(&format!("nvfwd_worker Landlock must deny open({})", denied.display()));
            assert_denied(&err, &format!("nvfwd_worker open({})", denied.display()));
        }
        let kvm_err = File::open("/dev/kvm").expect_err("nvfwd_worker must not open /dev/kvm");
        if kvm_exists {
            assert_denied(&kvm_err, "nvfwd_worker open(/dev/kvm)");
        } else {
            assert!(
                matches!(kvm_err.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound),
                "unexpected error opening absent /dev/kvm: {kvm_err:?}"
            );
        }
    }
}

pub(super) fn nvfwd_sensord_confinement(real_dir: &Path) {
    use std::os::unix::process::CommandExt;

    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }

    // Part A: Live `pre_exec` Landlock + `disable_dumpable()` + `filters::nvfwd_sensord()`
    // `execve` proof using a real dynamically-linked ELF binary (`/bin/true` / `/usr/bin/true`).
    if let Some(true_bin) = ["/bin/true", "/usr/bin/true"].into_iter().find(|p| Path::new(p).exists()) {
        let mut exec_plan =
            guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        for path in [true_bin, "/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
            if Path::new(path).exists() {
                exec_plan.grant(guesthouse_jail::Grant::Run, path);
            }
        }
        for ro in ["/etc/ld.so.cache", "/usr/share/locale"] {
            if Path::new(ro).exists() {
                exec_plan.grant(guesthouse_jail::Grant::Read, ro);
            }
        }
        let prepared_ll = if support.landlock_abi >= 4 {
            Some(guesthouse_jail::landlock::prepare(&exec_plan).expect("prepare sensord Landlock"))
        } else {
            None
        };
        let mut ready_seccomp = guesthouse_jail::seccomp::ready(&guesthouse_jail::filters::nvfwd_sensord())
            .expect("compile nvfwd_sensord seccomp filter");

        let mut cmd = Command::new(true_bin);
        // SAFETY: closure runs only async-signal-safe syscalls (Landlock restrict_self,
        // PR_SET_DUMPABLE=0, seccomp install) with zero heap allocations between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if let Some(ref ll) = prepared_ll {
                    ll.restrict_self()?;
                }
                guesthouse_jail::disable_dumpable()?;
                ready_seccomp.install()
            });
        }
        let status = cmd.status().expect("spawn dynamically-linked binary under nvfwd_sensord pre_exec");
        assert!(
            status.success(),
            "real execve({true_bin}) under nvfwd_sensord() + Landlock must exit 0, got {status:?}"
        );
    }

    // Part B: Direct in-process kernel probes under Landlock + `filters::nvfwd_sensord()`.
    let memfd = create_guest_ram_fd(host_page_size()).expect("create sensor page memfd");
    let (pair_a, pair_b) = UnixStream::pair().expect("pre-open fd 3 IPC pair");
    let granted_file = real_dir.join("nvidia-version");
    let ungranted_file = real_dir.join("ungranted-secret");
    fs::write(&granted_file, b"615.78.08\n").expect("write granted_file");
    fs::write(&ungranted_file, b"secret\n").expect("write ungranted_file");
    let granted_cstr = std::ffi::CString::new(granted_file.as_os_str().as_encoded_bytes()).unwrap();
    let renamed_cstr =
        std::ffi::CString::new(real_dir.join("sensord-renamed").as_os_str().as_encoded_bytes()).unwrap();
    let subdir_cstr =
        std::ffi::CString::new(real_dir.join("sensord-subdir").as_os_str().as_encoded_bytes()).unwrap();

    let sock_path = real_dir.join("sensord-blocked.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind listener for accept denial probe");
    let _queued = UnixStream::connect(&sock_path).expect("queue client for accept denial probe");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just returned by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("sensord-new.sock"));

    if support.landlock_abi >= 4 {
        let mut plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        plan.grant(guesthouse_jail::Grant::Read, &granted_file);
        guesthouse_jail::landlock::apply(&plan).expect("apply nvfwd_sensord Landlock plan");
    }
    guesthouse_jail::disable_dumpable().expect("disable_dumpable for nvfwd_sensord");

    let filter = guesthouse_jail::filters::nvfwd_sensord();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install nvfwd_sensord seccomp filter");
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // === POSITIVE PROBES ===
    // 1. NVIDIA RM ('F') passes seccomp (ENOTTY on memfd, NOT EPERM); FIONBIO works.
    let mut scratch = [0u8; 64];
    // SAFETY: `memfd` is open and `scratch` is valid; kernel returns ENOTTY once seccomp allows.
    let rm_rc =
        unsafe { libc::ioctl(memfd.as_raw_fd(), NVIDIA_RM_IOCTL as libc::Ioctl, scratch.as_mut_ptr()) };
    assert_eq!(rm_rc, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ENOTTY),
        "nvfwd_sensord must allow NVIDIA RM ioctl 'F' through seccomp"
    );
    pair_a.set_nonblocking(true).expect("nvfwd_sensord must allow FIONBIO");
    pair_a.set_nonblocking(false).expect("nvfwd_sensord must allow FIONBIO off");

    // 2. Pre-opened fd IPC (`write`/`read`/`sendmsg`/`recvmsg`/`poll`/`pwrite64`/`pread64`),
    //    Landlock-granted read, `mmap(PROT_READ | PROT_EXEC)` (dynamic linker), self
    //    `prlimit64(0)`, and `tgkill(self)`.
    let ping = b"ping";
    // SAFETY: `pair_a` is an open connected socket fd and `ping` is a valid readable buffer.
    assert_eq!(
        unsafe { libc::write(pair_a.as_raw_fd(), ping.as_ptr().cast(), ping.len()) },
        ping.len() as isize,
        "nvfwd_sensord write on pre-opened fd failed: {}",
        io::Error::last_os_error()
    );
    let mut pfd = libc::pollfd { fd: pair_b.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: `pfd` points to one live `pollfd`.
    assert_eq!(unsafe { libc::poll(&raw mut pfd, 1, 200) }, 1);
    let mut ipc_buf = [0u8; 4];
    // SAFETY: `pair_b` is open and `ipc_buf` is writable.
    assert_eq!(
        unsafe { libc::read(pair_b.as_raw_fd(), ipc_buf.as_mut_ptr().cast(), ipc_buf.len()) },
        ipc_buf.len() as isize,
        "nvfwd_sensord read on pre-opened fd failed: {}",
        io::Error::last_os_error()
    );
    assert_eq!(&ipc_buf, ping);
    // Also prove `sendmsg` / `recvmsg` succeed on pre-opened fd 3.
    let pong = b"pong";
    let mut tx_iov = libc::iovec { iov_base: pong.as_ptr().cast_mut().cast(), iov_len: pong.len() };
    // SAFETY: zeroed `msghdr` populated with a live iovec.
    let mut tx_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    tx_hdr.msg_iov = &raw mut tx_iov;
    tx_hdr.msg_iovlen = 1;
    assert_eq!(
        unsafe { libc::sendmsg(pair_b.as_raw_fd(), &raw const tx_hdr, 0) },
        pong.len() as isize,
        "nvfwd_sensord sendmsg on pre-opened fd failed: {}",
        io::Error::last_os_error()
    );
    let mut rx_buf = [0u8; 4];
    let mut rx_iov = libc::iovec { iov_base: rx_buf.as_mut_ptr().cast(), iov_len: rx_buf.len() };
    // SAFETY: zeroed `msghdr` populated with a live writable iovec.
    let mut rx_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    rx_hdr.msg_iov = &raw mut rx_iov;
    rx_hdr.msg_iovlen = 1;
    assert_eq!(
        unsafe { libc::recvmsg(pair_a.as_raw_fd(), &raw mut rx_hdr, 0) },
        rx_buf.len() as isize,
        "nvfwd_sensord recvmsg on pre-opened fd failed: {}",
        io::Error::last_os_error()
    );
    assert_eq!(&rx_buf, pong);
    let sensor_byte = [0x5Au8];
    // SAFETY: `memfd` is open and sized to one page.
    assert_eq!(unsafe { libc::pwrite(memfd.as_raw_fd(), sensor_byte.as_ptr().cast(), 1, 0x908) }, 1);
    let mut read_byte = [0u8; 1];
    assert_eq!(unsafe { libc::pread(memfd.as_raw_fd(), read_byte.as_mut_ptr().cast(), 1, 0x908) }, 1);
    assert_eq!(read_byte[0], 0x5A);
    assert_eq!(fs::read(&granted_file).expect("read granted nvidia-version"), b"615.78.08\n");

    let page = host_page_size();
    // SAFETY: anonymous RX mapping unmapped immediately below (models ld.so loading libc).
    let rx = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(rx, libc::MAP_FAILED, "nvfwd_sensord must allow PROT_EXEC mmap for dynamic linker");
    // SAFETY: `rx` was returned by `mmap` with length `page`.
    assert_eq!(unsafe { libc::munmap(rx, page) }, 0);

    let mut rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `prlimit64(0, ...)` queries self limits.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                0 as libc::pid_t,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut rlim,
            )
        },
        0
    );
    // SAFETY: `tgkill(getpid(), gettid(), 0)` is a no-op signal check on self.
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), libc::syscall(libc::SYS_gettid), 0) },
        0
    );
    // `prctl(PR_SET_DUMPABLE, 0)` is explicitly allowed so `nvfwd-sensord` can re-disable
    // dumpability after `execve`, while `PR_SET_DUMPABLE, 1` remains denied below.
    // SAFETY: scalar prctl arguments only.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) },
        0,
        "nvfwd_sensord must allow prctl(PR_SET_DUMPABLE, 0)"
    );

    // === NEGATIVE PROBES ===
    // 1. Denied ioctls: KVM, DRM, DMA-BUF, ALL UVM, usbfs, TIOCSTI -> EPERM.
    for (name, cmd) in [
        ("KVM", KVM_GET_API_VERSION),
        ("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION),
        ("DMA_BUF_IOCTL_SYNC", DMA_BUF_IOCTL_SYNC),
        ("UVM_INITIALIZE", UVM_INITIALIZE_IOCTL),
        ("UVM_DEINITIALIZE", UVM_DEINITIALIZE_IOCTL),
        ("UVM_IS_8_SUPPORTED", UVM_IS_8_SUPPORTED_IOCTL),
        ("UVM_RAW_1", 1),
        ("USBDEVFS_BULK", USBDEVFS_BULK),
        ("TIOCSTI", libc::TIOCSTI as u32),
    ] {
        // SAFETY: `memfd` is valid; seccomp rejects forbidden ioctl with EPERM.
        let rc = unsafe { libc::ioctl(memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "nvfwd_sensord must deny {name} ioctl ({cmd:#x})");
        assert_eperm(&io::Error::last_os_error(), &format!("nvfwd_sensord {name} ioctl"));
    }

    // 2. Denied sockets: socket, socketpair, connect, bind, listen, accept -> EPERM.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        assert_eq!(unsafe { libc::socket(domain, kind, 0) }, -1);
        assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord socket");
    }
    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element array; seccomp rejects socketpair with EPERM.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord socketpair");
    // SAFETY: `unconn` and addresses are valid; seccomp rejects connect/bind/listen/accept.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord connect");
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord bind");
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord listen");
    assert_eperm(&listener.accept().unwrap_err(), "nvfwd_sensord accept");

    // 3. Denied fork, thread spawn (clone/clone3), kill, ptrace, unshare, mount, io_uring,
    //    prlimit64(other), prctl(PR_SET_DUMPABLE), and all filesystem mutations -> EPERM.
    // SAFETY: scalar syscalls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::fork() }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord fork");
    let spawn_err = std::thread::Builder::new()
        .spawn(|| {})
        .expect_err("nvfwd_sensord must deny clone/clone3 thread spawning");
    assert_eperm(&spawn_err, "nvfwd_sensord std::thread::spawn");
    assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord kill");
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord ptrace");
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord unshare");
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord mount");
    let uring_err = io_uring::IoUring::new(4).err().expect("nvfwd_sensord must deny io_uring_setup");
    assert_eperm(&uring_err, "nvfwd_sensord io_uring_setup");
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                1 as libc::pid_t,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut rlim,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord prlimit64(1)");
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord PR_SET_DUMPABLE");
    assert_eq!(unsafe { libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, granted_cstr.as_ptr(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord unlinkat");
    assert_eq!(unsafe { sys_rename(granted_cstr.as_ptr(), renamed_cstr.as_ptr()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord rename");
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_mkdirat, libc::AT_FDCWD, subdir_cstr.as_ptr(), 0o700 as libc::mode_t)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord mkdirat");
    assert_eq!(unsafe { sys_chmod(granted_cstr.as_ptr(), 0o600) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord chmod");
    assert_eq!(unsafe { libc::ftruncate(memfd.as_raw_fd(), 8192) }, -1);
    assert_eperm(&io::Error::last_os_error(), "nvfwd_sensord ftruncate");

    if support.landlock_abi >= 4 {
        for denied in [ungranted_file.as_path(), Path::new("/etc/passwd")] {
            let err = File::open(denied).expect_err("nvfwd_sensord Landlock must deny ungranted read");
            assert_denied(&err, &format!("nvfwd_sensord open({})", denied.display()));
        }
    }
}
