// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The USB helper.

use super::*;

pub(super) fn run_kosm_usb_helper_child(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if !support.seccomp {
        return;
    }
    let probe_path = real_dir.join("usb-probe.bin");
    let preopened = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&probe_path)
        .expect("open pre-opened fd");
    let preopened_dir = File::open(real_dir).expect("open pre-opened dir fd");
    let probe_cstr = std::ffi::CString::new(probe_path.as_os_str().as_encoded_bytes()).unwrap();
    let dir_cstr = std::ffi::CString::new(real_dir.join("usb-mkdir").as_os_str().as_encoded_bytes()).unwrap();
    let rename_cstr =
        std::ffi::CString::new(real_dir.join("usb-renamed.bin").as_os_str().as_encoded_bytes()).unwrap();

    let mut pipe_fds = [-1 as libc::c_int; 2];
    // SAFETY: `pipe_fds` is a valid 2-element array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) }, 0);
    // SAFETY: both descriptors were returned by `pipe2`.
    let pipe_rd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let pipe_wr = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

    let sock_path = real_dir.join("usb-sup.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind usb-helper control socket");
    let client = UnixStream::connect(&sock_path).expect("pre-connect usb-helper client");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("usb-new-bind.sock"));
    let has_usb_bus = Path::new("/dev/bus/usb").is_dir();
    let readable_usb_node: Option<PathBuf> = if has_usb_bus {
        fs::read_dir("/dev/bus/usb").ok().and_then(|buses| {
            for bus in buses.flatten() {
                if let Ok(devs) = fs::read_dir(bus.path()) {
                    for dev in devs.flatten() {
                        let p = dev.path();
                        if File::open(&p).is_ok() {
                            return Some(p);
                        }
                    }
                }
            }
            None
        })
    } else {
        None
    };

    if support.landlock_abi >= 4 {
        let mut plan = guesthouse_jail::Plan { paths: Vec::new(), network: guesthouse_jail::Network::none() };
        if let Ok(real_usb) = fs::canonicalize("/dev/bus/usb")
            && real_usb.is_dir()
        {
            plan.grant(guesthouse_jail::Grant::Device, &real_usb);
        }
        guesthouse_jail::landlock::apply(&plan).expect("apply usb-helper Landlock plan");
    }

    let filter = guesthouse_jail::filters::kosm_usb_helper();
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_usb_helper seccomp filter");
    assert_confined_thread_flags();

    // === POSITIVE PROBES ===
    // 1. `accept4` + `SO_PEERCRED` + `FIONBIO` + `sendmsg`/`recvmsg` on pre-bound Unix socket.
    let (accepted, _) = listener.accept().expect("kosm_usb_helper must allow accept4");
    verify_peer_euid(accepted.as_raw_fd()).expect("kosm_usb_helper must allow SO_PEERCRED");
    accepted.set_nonblocking(true).expect("kosm_usb_helper must allow FIONBIO true");
    accepted.set_nonblocking(false).expect("kosm_usb_helper must allow FIONBIO false");

    let payload = *b"usb-msg!";
    let mut send_iov =
        libc::iovec { iov_base: (&raw const payload).cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zeroed `msghdr` populated with a live iovec for `sendmsg`.
    let mut send_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    send_hdr.msg_iov = &raw mut send_iov;
    send_hdr.msg_iovlen = 1;
    // SAFETY: `client` is connected and `send_hdr` points to `payload`.
    assert_eq!(
        unsafe { libc::sendmsg(client.as_raw_fd(), &raw const send_hdr, 0) } as usize,
        payload.len(),
        "kosm_usb_helper must allow sendmsg on pre-bound Unix socket: {}",
        io::Error::last_os_error()
    );

    let mut recv_buf = [0u8; 8];
    let mut recv_iov = libc::iovec { iov_base: recv_buf.as_mut_ptr().cast(), iov_len: recv_buf.len() };
    // SAFETY: zeroed `msghdr` populated with writable `recv_buf` for `recvmsg`.
    let mut recv_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    recv_hdr.msg_iov = &raw mut recv_iov;
    recv_hdr.msg_iovlen = 1;
    // SAFETY: `accepted` is connected and `recv_hdr` points to writable `recv_buf`.
    assert_eq!(
        unsafe { libc::recvmsg(accepted.as_raw_fd(), &raw mut recv_hdr, 0) } as usize,
        payload.len(),
        "kosm_usb_helper must allow recvmsg on pre-bound Unix socket: {}",
        io::Error::last_os_error()
    );
    assert_eq!(recv_buf, payload);

    // 2. `epoll` + `poll` both succeed inside `kosm_usb_helper`.
    run_positive_poller_probe();
    let wake_byte = [1u8];
    // SAFETY: `pipe_wr` is a live non-blocking pipe write end.
    assert_eq!(unsafe { libc::write(pipe_wr.as_raw_fd(), wake_byte.as_ptr().cast(), 1) }, 1);
    let mut pfd = libc::pollfd { fd: pipe_rd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: `pfd` is a valid 1-element pollfd array.
    assert_eq!(unsafe { libc::poll(&raw mut pfd, 1, 100) }, 1, "kosm_usb_helper must allow poll");
    assert_ne!(pfd.revents & libc::POLLIN, 0);

    // 3. The pinned `usbfs` ioctls reach the kernel, which says `ENOTTY` to a file and a pipe, and
    //    `fstat` still works.
    // SAFETY: zeroed `libc::stat` is valid POD storage initialized by `fstat`.
    let mut fstat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `preopened` is open and `fstat_buf` is valid writable storage.
    assert_eq!(unsafe { libc::fstat(preopened.as_raw_fd(), &raw mut fstat_buf) }, 0);

    let mut ioctl_scratch = [0u8; 264];
    let pinned_usbfs_ioctls = [
        ("USBDEVFS_CONTROL", USBDEVFS_CONTROL),
        ("USBDEVFS_SUBMITURB", USBDEVFS_SUBMITURB),
        ("USBDEVFS_DISCARDURB", USBDEVFS_DISCARDURB),
        ("USBDEVFS_REAPURBNDELAY", USBDEVFS_REAPURBNDELAY),
        ("USBDEVFS_RESETEP", USBDEVFS_RESETEP),
        ("USBDEVFS_SETINTERFACE", USBDEVFS_SETINTERFACE),
        ("USBDEVFS_SETCONFIGURATION", USBDEVFS_SETCONFIGURATION),
        ("USBDEVFS_CLAIMINTERFACE", USBDEVFS_CLAIMINTERFACE),
        ("USBDEVFS_RELEASEINTERFACE", USBDEVFS_RELEASEINTERFACE),
        ("USBDEVFS_IOCTL", USBDEVFS_IOCTL),
        ("USBDEVFS_RESET", USBDEVFS_RESET),
        ("USBDEVFS_DISCONNECT_CLAIM", USBDEVFS_DISCONNECT_CLAIM),
        ("USBDEVFS_GET_SPEED", USBDEVFS_GET_SPEED),
    ];
    for (label, fd) in [("regular", preopened.as_raw_fd()), ("pipe", pipe_rd.as_raw_fd())] {
        for (name, cmd) in pinned_usbfs_ioctls {
            // SAFETY: `fd` is open and `ioctl_scratch` is valid storage; kernel returns ENOTTY
            // for non-usbfs descriptors once seccomp allows the exact request number.
            let rc = unsafe { libc::ioctl(fd, cmd as libc::Ioctl, ioctl_scratch.as_mut_ptr()) };
            assert_eq!(rc, -1, "{name} ({cmd:#x}) on {label} FD must return -1/ENOTTY");
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOTTY),
                "kosm_usb_helper must permit pinned {name} ({cmd:#x}) on {label} FD (expected ENOTTY, not EPERM)"
            );
        }
    }

    // 4. Self-only `prlimit64(pid == 0)` succeeds.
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
        0,
        "kosm_usb_helper must allow self prlimit64(pid=0)"
    );

    // 5. Landlock confines `openat` strictly to `/dev/bus/usb` (zero `run_dir` / `/etc` / `/dev/null`).
    if support.landlock_abi >= 4 {
        for denied in [Path::new("/etc/passwd"), Path::new("/dev/null"), probe_path.as_path()] {
            match File::open(denied) {
                Ok(_) => panic!("kosm_usb_helper Landlock must deny open({})", denied.display()),
                Err(err) => assert_denied(&err, &format!("kosm_usb_helper open({})", denied.display())),
            }
        }
        if has_usb_bus {
            let err = fs::read_dir("/dev/bus/usb")
                .expect_err("kosm_usb_helper must deny listing /dev/bus/usb without Grant::List");
            assert_denied(&err, "kosm_usb_helper read_dir(/dev/bus/usb)");
        }
        if let Some(ref usb_node) = readable_usb_node {
            let mut dev = File::open(usb_node).unwrap_or_else(|e| {
                panic!(
                    "kosm_usb_helper Landlock must allow opening {} beneath /dev/bus/usb: {e}",
                    usb_node.display()
                )
            });
            let mut desc = [0u8; 18];
            let n = dev.read(&mut desc).expect("read USB device descriptor under Landlock");
            assert!(n > 0, "expected non-empty USB descriptor read from {}", usb_node.display());
        }
    }

    // 6. W^X defense-in-depth (`PROT_EXEC` -> `EPERM`, normal RW/RO allowed).
    assert_wx_denied_and_rw_allowed("kosm_usb_helper");

    // 7. Spawned threads inherit confinement.
    let regular_fd = preopened.as_raw_fd();
    let thread_res = std::thread::Builder::new()
        .name("usb-jail-test".to_owned())
        .spawn(move || {
            assert_confined_thread_flags();
            // SAFETY: scalar socket args; seccomp rejects with EPERM.
            assert_eq!(unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) }, -1);
            assert_eperm(&io::Error::last_os_error(), "usb helper thread socket(AF_INET)");
            // SAFETY: `regular_fd` stays open until join; seccomp rejects KVM ioctl with EPERM.
            assert_eq!(
                unsafe { libc::ioctl(regular_fd, KVM_GET_API_VERSION as libc::Ioctl, 0 as libc::c_ulong) },
                -1
            );
            assert_eperm(&io::Error::last_os_error(), "usb helper thread KVM ioctl");
            0x55_u32
        })
        .expect("std::thread::spawn must succeed under kosm_usb_helper")
        .join()
        .expect("usb helper child thread must exit cleanly");
    assert_eq!(thread_res, 0x55_u32);

    // === NEGATIVE PROBES (ALL MUST RETURN EPERM) ===
    // 1. Forbidden ioctls: other `usbfs` ones, and those of every other driver.
    let mut scratch = [0u8; 64];
    for (name, cmd) in [
        ("USBDEVFS_BULK", USBDEVFS_BULK),
        ("USBDEVFS_DISCSIGNAL", USBDEVFS_DISCSIGNAL),
        ("USBDEVFS_CONNECT", USBDEVFS_CONNECT),
        ("USBDEVFS_ARBITRARY_99", USBDEVFS_ARBITRARY_99),
        ("KVM", KVM_GET_API_VERSION),
        ("DRM", DRM_IOCTL_VERSION),
        ("NVIDIA", NVIDIA_RM_IOCTL),
        ("TUNSETIFF", TUNSETIFF_IOCTL),
        ("TIOCSTI", libc::TIOCSTI as u32),
    ] {
        for (label, fd) in [("regular", preopened.as_raw_fd()), ("pipe", pipe_rd.as_raw_fd())] {
            // SAFETY: `fd` is open and `scratch` is valid; seccomp rejects with EPERM.
            let rc = unsafe { libc::ioctl(fd, cmd as libc::Ioctl, scratch.as_mut_ptr()) };
            assert_eq!(rc, -1, "kosm_usb_helper must deny {name} ioctl {cmd:#x} on {label} FD");
            assert_eperm(&io::Error::last_os_error(), &format!("kosm_usb_helper {name} ioctl on {label} FD"));
        }
    }

    // 1b. Syscalls that would say which paths the host has.
    // SAFETY: valid NUL-terminated path and writable `stat` buffer; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_newfstatat, libc::AT_FDCWD, probe_cstr.as_ptr(), &raw mut fstat_buf, 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper newfstatat");

    // SAFETY: zeroed `libc::statx` is valid POD output storage; seccomp rejects with EPERM.
    let mut statx_buf: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: valid NUL-terminated path and writable `statx` buffer; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_statx,
                libc::AT_FDCWD,
                probe_cstr.as_ptr(),
                0,
                libc::STATX_BASIC_STATS,
                &raw mut statx_buf,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper statx");

    let mut dents = [0u8; 256];
    // SAFETY: `preopened_dir` is a live directory FD and `dents` is writable; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_getdents64, preopened_dir.as_raw_fd(), dents.as_mut_ptr(), dents.len())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper getdents64");

    // 2. Forbidden sockets: AF_INET, AF_INET6, AF_UNIX, AF_NETLINK, AF_PACKET, socketpair.
    for (domain, kind) in [
        (libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "kosm_usb_helper must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper forbidden socket");
    }
    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element output array; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper socketpair");

    // 3. Forbidden connect / bind / listen on pre-created socket.
    // SAFETY: `unconn` and `target_sa` are valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper connect");
    // SAFETY: `unconn` and `bind_sa` are valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper bind");
    // SAFETY: `unconn` is valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper listen");

    // 4. Forbidden execve / execveat, ptrace, io_uring_setup, memfd_create.
    assert_execve_eperm("kosm_usb_helper");
    let bin = c"/bin/true";
    let argv: [*const c_char; 2] = [bin.as_ptr(), std::ptr::null()];
    let envp: [*const c_char; 1] = [std::ptr::null()];
    // SAFETY: static NUL-terminated strings; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_execveat, libc::AT_FDCWD, bin.as_ptr(), argv.as_ptr(), envp.as_ptr(), 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper execveat");

    // SAFETY: scalar ptrace call; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper ptrace");

    let uring_err = io_uring::IoUring::new(4).err().expect("kosm_usb_helper must deny io_uring_setup");
    assert_eperm(&uring_err, "kosm_usb_helper io_uring_setup");

    // SAFETY: static NUL-terminated name; seccomp rejects `memfd_create` with EPERM.
    assert_eq!(unsafe { libc::syscall(libc::SYS_memfd_create, c"usb-test".as_ptr(), libc::MFD_CLOEXEC) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper memfd_create");

    // 5. Forbidden metadata & path mutations: chmod, fchmod, fchmodat, fchmodat2, utimensat,
    //    unlink, unlinkat, mkdir, rename.
    // SAFETY: valid NUL-terminated path; seccomp intercepts before VFS.
    assert_eq!(unsafe { sys_chmod(probe_cstr.as_ptr(), 0o600) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper chmod");
    // SAFETY: `preopened` is open; seccomp rejects `fchmod` with EPERM.
    assert_eq!(unsafe { libc::syscall(libc::SYS_fchmod, preopened.as_raw_fd(), 0o600 as libc::mode_t) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper fchmod");
    // SAFETY: valid NUL-terminated path; seccomp rejects `fchmodat` with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, probe_cstr.as_ptr(), 0o600 as libc::mode_t, 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper fchmodat");
    // SAFETY: valid NUL-terminated path; seccomp rejects `fchmodat2` with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, probe_cstr.as_ptr(), 0o600 as libc::mode_t, 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper fchmodat2");
    // SAFETY: valid NUL-terminated path; seccomp rejects `utimensat` with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_utimensat,
                libc::AT_FDCWD,
                probe_cstr.as_ptr(),
                std::ptr::null::<libc::timespec>(),
                0,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper utimensat");
    // SAFETY: valid NUL-terminated path; seccomp rejects `unlinkat` with EPERM.
    assert_eq!(unsafe { libc::syscall(libc::SYS_unlinkat, libc::AT_FDCWD, probe_cstr.as_ptr(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper unlinkat");
    // SAFETY: valid NUL-terminated path; seccomp rejects `mkdir` with EPERM.
    assert_eq!(unsafe { sys_mkdir(dir_cstr.as_ptr(), 0o700) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper mkdir");
    // SAFETY: valid NUL-terminated paths; seccomp rejects `rename` with EPERM.
    assert_eq!(unsafe { sys_rename(probe_cstr.as_ptr(), rename_cstr.as_ptr()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper rename");

    // 6. Forbidden cross-PID `prlimit64(getppid())`, `fcntl(F_SETOWN)`, `fork`, `unshare`, `mount`, `kill`.
    // SAFETY: `getppid` is always safe; seccomp rejects non-zero PID in `prlimit64`.
    let ppid = unsafe { libc::getppid() };
    let mut parent_rlim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `parent_rlim` is valid writable storage; seccomp intercepts with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_prlimit64,
                ppid,
                libc::RLIMIT_NOFILE,
                std::ptr::null::<libc::rlimit>(),
                &raw mut parent_rlim,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper prlimit64(getppid())");

    // SAFETY: `preopened` is open; `F_SETOWN` is explicitly refused with EPERM.
    assert_eq!(unsafe { libc::fcntl(preopened.as_raw_fd(), libc::F_SETOWN, libc::getpid()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper fcntl(F_SETOWN)");

    // SAFETY: scalar calls intercepted by seccomp with EPERM.
    assert_eq!(unsafe { libc::fork() }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper fork");
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper unshare");
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper mount");
    assert_eq!(unsafe { libc::kill(libc::getpid(), 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_usb_helper kill");
}
