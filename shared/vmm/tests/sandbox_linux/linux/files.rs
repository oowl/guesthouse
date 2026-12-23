// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The helper that starts the file service.

use super::*;

pub(super) fn run_kosm_fs_supervisor_child(real_dir: &Path) {
    if !guesthouse_jail::Support::probe().seccomp {
        return;
    }
    let probe_path = real_dir.join("fs-probe.bin");
    let preopened = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&probe_path)
        .expect("open pre-opened fd");
    let dir_cstr = std::ffi::CString::new(real_dir.as_os_str().as_encoded_bytes()).unwrap();
    let probe_cstr = std::ffi::CString::new(probe_path.as_os_str().as_encoded_bytes()).unwrap();

    let sock_path = real_dir.join("fsd-sup.sock");
    let listener = UnixListener::bind(&sock_path).expect("pre-bind fs-supervisor control socket");
    let _client = UnixStream::connect(&sock_path).expect("pre-connect fs-supervisor client");
    // SAFETY: scalar socket args.
    let raw_unconn = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw_unconn >= 0);
    // SAFETY: `raw_unconn` was just created by `socket`.
    let unconn = unsafe { OwnedFd::from_raw_fd(raw_unconn) };
    let (target_sa, target_len) = make_unix_sockaddr(&sock_path);
    let (bind_sa, bind_len) = make_unix_sockaddr(&real_dir.join("fs-new-bind.sock"));

    let filter = guesthouse_jail::filters::kosm_fs_supervisor(false);
    guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All)
        .expect("install kosm_fs_supervisor(false) seccomp filter");
    assert_confined_thread_flags();

    // Allowed: accept + SO_PEERCRED on pre-bound socket, inotify, memfd_create, epoll,
    // self-only prlimit64(pid == 0), and child spawn/execve.
    let (accepted, _) = listener.accept().expect("kosm_fs_supervisor must allow accept");
    verify_peer_euid(accepted.as_raw_fd()).expect("kosm_fs_supervisor must allow SO_PEERCRED");

    // SAFETY: scalar inotify flags and valid NUL-terminated directory path.
    let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(inotify_fd >= 0, "kosm_fs_supervisor must allow inotify_init1");
    // SAFETY: `inotify_fd` is valid and `dir_cstr` is NUL-terminated.
    let wd = unsafe { libc::inotify_add_watch(inotify_fd, dir_cstr.as_ptr(), libc::IN_CREATE) };
    assert!(wd >= 0, "kosm_fs_supervisor must allow inotify_add_watch");
    // SAFETY: `inotify_fd` was returned by `inotify_init1`.
    unsafe { libc::close(inotify_fd) };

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
        "kosm_fs_supervisor must allow self prlimit64(pid=0)"
    );

    let shm = create_guest_ram_fd(host_page_size()).expect("kosm_fs_supervisor memfd_create");
    drop(shm);
    run_positive_poller_probe();

    let true_bin = if Path::new("/bin/true").exists() { "/bin/true" } else { "/usr/bin/true" };
    let status = Command::new(true_bin)
        .status()
        .expect("kosm_fs_supervisor must permit fork/clone + execve for child binary");
    assert!(status.success(), "child {true_bin} exited with {status}");
    // Also exercise Rust's `pre_exec` spawn path (`socketpair(AF_UNIX, SOCK_SEQPACKET)` +
    // `fork` + `recvfrom` on the exec-error pipe, matching `FsdChild::spawn`).
    {
        use std::os::unix::process::CommandExt;
        let mut pre_exec_cmd = Command::new(true_bin);
        // SAFETY: empty closure performs zero non-async-signal-safe operations.
        unsafe {
            pre_exec_cmd.pre_exec(|| Ok(()));
        }
        let pe_status =
            pre_exec_cmd.status().expect("kosm_fs_supervisor must permit pre_exec Command::spawn");
        assert!(pe_status.success(), "pre_exec child {true_bin} exited with {pe_status}");
    }

    // Denied with EPERM: ALL socket() calls (including AF_UNIX!), SOCK_STREAM socketpair,
    // connect/bind/listen, chmod/fchmod/fchmodat/fchmodat2/utimensat, prlimit64(getppid()),
    // ptrace, io_uring_setup, unshare, mount, and GPU/KVM ioctls.
    for (domain, kind) in [
        (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
        (libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
        (libc::AF_INET, libc::SOCK_STREAM),
        (libc::AF_INET6, libc::SOCK_DGRAM),
        (libc::AF_NETLINK, libc::SOCK_RAW),
        (libc::AF_PACKET, libc::SOCK_RAW),
    ] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        assert_eq!(fd, -1, "kosm_fs_supervisor must deny socket({domain}, {kind})");
        assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor forbidden socket");
    }
    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element output array; seccomp rejects SOCK_STREAM socketpair with EPERM.
    assert_eq!(
        unsafe {
            libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, sp.as_mut_ptr())
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor socketpair(SOCK_STREAM)");

    // SAFETY: `unconn` and `target_sa` are valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::connect(unconn.as_raw_fd(), (&raw const target_sa).cast(), target_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor connect");
    // SAFETY: `unconn` and `bind_sa` are valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::bind(unconn.as_raw_fd(), (&raw const bind_sa).cast(), bind_len) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor bind");
    // SAFETY: `unconn` is valid; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::listen(unconn.as_raw_fd(), 4) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor listen");

    // Metadata mutations: chmod, fchmod, fchmodat, fchmodat2, utimensat -> EPERM.
    // SAFETY: valid NUL-terminated path; seccomp intercepts before VFS.
    assert_eq!(unsafe { sys_chmod(probe_cstr.as_ptr(), 0o600) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor chmod");
    // SAFETY: `preopened` is open; seccomp rejects `fchmod` with EPERM.
    assert_eq!(unsafe { libc::syscall(libc::SYS_fchmod, preopened.as_raw_fd(), 0o600 as libc::mode_t) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor fchmod");
    // SAFETY: valid NUL-terminated path; seccomp rejects `fchmodat` with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, probe_cstr.as_ptr(), 0o600 as libc::mode_t, 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor fchmodat");
    // SAFETY: valid NUL-terminated path; seccomp rejects `fchmodat2` with EPERM.
    assert_eq!(
        unsafe {
            libc::syscall(SYS_FCHMODAT2, libc::AT_FDCWD, probe_cstr.as_ptr(), 0o600 as libc::mode_t, 0)
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor fchmodat2");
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
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor utimensat");

    // Read-only `kosm_fs_supervisor(false)` must deny `fsetxattr` and `fremovexattr` with EPERM.
    let xattr_val = b"v";
    // SAFETY: `preopened` is open and pointers are valid; seccomp rejects with EPERM.
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                preopened.as_raw_fd(),
                c"user.gh_test".as_ptr(),
                xattr_val.as_ptr().cast(),
                xattr_val.len(),
                0,
            )
        },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor(false) fsetxattr");
    // SAFETY: `preopened` is open and name is NUL-terminated; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::fremovexattr(preopened.as_raw_fd(), c"user.gh_test".as_ptr()) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor(false) fremovexattr");

    // Cross-PID `prlimit64(getppid(), ...)` -> EPERM.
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
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor prlimit64(getppid())");

    // SAFETY: scalar ptrace call; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor ptrace");

    let uring_err = io_uring::IoUring::new(4).err().expect("kosm_fs_supervisor must deny io_uring_setup");
    assert_eperm(&uring_err, "kosm_fs_supervisor io_uring_setup");

    // SAFETY: scalar unshare call; seccomp rejects with EPERM.
    assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWUSER) }, -1);
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor unshare");

    // SAFETY: null pointers never dereferenced because seccomp intercepts `mount` with EPERM.
    assert_eq!(
        unsafe { libc::mount(std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) },
        -1
    );
    assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor mount");

    let mut scratch = [0u8; 64];
    for cmd in [DRM_IOCTL_VERSION, NVIDIA_RM_IOCTL, KVM_GET_API_VERSION] {
        // SAFETY: `preopened` is valid; seccomp rejects GPU and KVM ioctls with EPERM.
        let rc = unsafe { libc::ioctl(preopened.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "kosm_fs_supervisor must deny ioctl {cmd:#x}");
        assert_eperm(&io::Error::last_os_error(), "kosm_fs_supervisor forbidden ioctl");
    }
}
