// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a jailed process may and may not do.

use super::*;

pub(super) fn run_negative_probes(
    real_dir: &Path,
    other_file: &Path,
    tcp_addr: std::net::SocketAddr,
    disk_fd: libc::c_int,
) {
    // 1. Opening /etc/passwd must fail with EPERM/EACCES (seccomp blocks openat -> EPERM).
    let passwd = File::open("/etc/passwd").expect_err("open(/etc/passwd) must be denied");
    assert_denied(&passwd, "File::open(/etc/passwd)");
    assert_eperm(&passwd, "File::open(/etc/passwd)");

    // 2. Creating a new file in tempdir must fail with EPERM/EACCES.
    let create_err = File::create(real_dir.join("created-in-jail.txt"))
        .expect_err("creating a new file in tempdir must be denied");
    assert_denied(&create_err, "File::create(tempdir)");
    assert_eperm(&create_err, "File::create(tempdir)");

    // 3. Unlinking sibling file `other.pid` must fail with EPERM/EACCES.
    let rm_err = fs::remove_file(other_file).expect_err("unlinking sibling other.pid must be denied");
    assert_denied(&rm_err, "fs::remove_file(other.pid)");
    assert_eperm(&rm_err, "fs::remove_file(other.pid)");

    // 4. Creating AF_INET TCP socket -> EPERM (and TcpStream::connect fails too).
    // SAFETY: syscall with scalar arguments; seccomp rejects with EPERM.
    let inet_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert_eq!(inet_fd, -1, "socket(AF_INET, SOCK_STREAM) must fail");
    assert_eperm(&io::Error::last_os_error(), "socket(AF_INET, SOCK_STREAM)");

    let tcp_err = TcpStream::connect(tcp_addr).expect_err("TcpStream::connect must be denied");
    assert_denied(&tcp_err, "TcpStream::connect");
    assert_eperm(&tcp_err, "TcpStream::connect");

    // 5. Creating AF_INET6 UDP socket -> EPERM.
    // SAFETY: syscall with scalar arguments; seccomp rejects with EPERM.
    let inet6_fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) };
    assert_eq!(inet6_fd, -1, "socket(AF_INET6, SOCK_DGRAM) must fail");
    assert_eperm(&io::Error::last_os_error(), "socket(AF_INET6, SOCK_DGRAM)");

    // 6. Creating AF_NETLINK (and AF_UNIX / socketpair) sockets -> EPERM.
    // SAFETY: syscall with scalar arguments; seccomp rejects with EPERM.
    let nl_fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_KOBJECT_UEVENT) };
    assert_eq!(nl_fd, -1, "socket(AF_NETLINK) must fail");
    assert_eperm(&io::Error::last_os_error(), "socket(AF_NETLINK)");

    // SAFETY: syscall with scalar arguments; seccomp rejects with EPERM.
    let unix_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    assert_eq!(unix_fd, -1, "socket(AF_UNIX) must fail");
    assert_eperm(&io::Error::last_os_error(), "socket(AF_UNIX)");

    let mut sp = [0 as libc::c_int; 2];
    // SAFETY: valid 2-element output array; seccomp rejects with EPERM.
    let sp_rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sp.as_mut_ptr()) };
    assert_eq!(sp_rc, -1, "socketpair(AF_UNIX, SOCK_STREAM) must fail");
    assert_eperm(&io::Error::last_os_error(), "socketpair(AF_UNIX)");

    // 7. GPU device opens MUST fail with EPERM (never ENOENT!), proving seccomp intercepts
    //    `openat` before VFS even resolves the path on disk.
    for gpu_path in ["/dev/nvidia0", "/dev/nvidiactl", "/dev/dri/renderD128", "/dev/dri/card0"] {
        match File::open(gpu_path) {
            Ok(_) => panic!("open({gpu_path}) must be denied"),
            Err(err) => assert_eperm(&err, gpu_path),
        }
    }

    // 8. Non-KVM GPU ioctls on a pre-opened FD MUST fail with EPERM (NOT ENOTTY!).
    let mut scratch = [0u8; 64];
    // SAFETY: `disk_fd` is open and `scratch` is a valid buffer; seccomp blocks before driver dispatch.
    let drm_rc = unsafe { libc::ioctl(disk_fd, DRM_IOCTL_VERSION as libc::Ioctl, scratch.as_mut_ptr()) };
    assert_eq!(drm_rc, -1, "DRM_IOCTL_VERSION must fail");
    assert_eperm(&io::Error::last_os_error(), "ioctl(DRM_IOCTL_VERSION)");

    // SAFETY: `disk_fd` is open and `scratch` is a valid buffer; seccomp blocks before driver dispatch.
    let nv_rc = unsafe { libc::ioctl(disk_fd, NVIDIA_RM_IOCTL as libc::Ioctl, scratch.as_mut_ptr()) };
    assert_eq!(nv_rc, -1, "NVIDIA RM ioctl must fail");
    assert_eperm(&io::Error::last_os_error(), "ioctl(NVIDIA_RM_IOCTL)");

    let byte = 0u8;
    // SAFETY: `disk_fd` is open and `&byte` is valid; seccomp blocks TIOCSTI with EPERM.
    let tiocsti_rc = unsafe { libc::ioctl(disk_fd, libc::TIOCSTI, &raw const byte) };
    assert_eq!(tiocsti_rc, -1, "TIOCSTI must fail");
    assert_eperm(&io::Error::last_os_error(), "ioctl(TIOCSTI)");

    // Contrast check: a KVM-typed ioctl (type 0xAE) passes seccomp and reaches the kernel,
    // returning ENOTTY on a non-KVM regular file descriptor rather than EPERM.
    // SAFETY: `KVM_GET_API_VERSION` takes no pointer argument; regular file returns ENOTTY.
    let kvm_rc = unsafe { libc::ioctl(disk_fd, KVM_GET_API_VERSION as libc::Ioctl, 0 as libc::c_ulong) };
    assert_eq!(kvm_rc, -1, "KVM_GET_API_VERSION on a regular file must fail with ENOTTY");
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ENOTTY),
        "KVM-type 0xAE ioctl should pass seccomp and receive ENOTTY from kernel"
    );

    // 9. `execve("/bin/true", ...)` and `execveat` -> EPERM.
    assert_execve_eperm("execve(/bin/true)");

    let bin = c"/bin/true";
    let argv: [*const c_char; 2] = [bin.as_ptr(), std::ptr::null()];
    let envp: [*const c_char; 1] = [std::ptr::null()];
    // SAFETY: static NUL-terminated path and null-terminated argv/envp arrays.
    let execat_rc = unsafe {
        libc::syscall(libc::SYS_execveat, libc::AT_FDCWD, bin.as_ptr(), argv.as_ptr(), envp.as_ptr(), 0)
    };
    assert_eq!(execat_rc, -1, "execveat(/bin/true) must fail");
    assert_eperm(&io::Error::last_os_error(), "execveat(/bin/true)");

    // 10. `ptrace(PTRACE_TRACEME)` and `unshare(CLONE_NEWUSER)` -> EPERM, plus `fork`,
    //     disallowed `prctl`, and `fcntl(F_SETOWN)`.
    // SAFETY: scalar ptrace call; seccomp rejects with EPERM.
    let ptrace_rc = unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
    assert_eq!(ptrace_rc, -1, "ptrace(PTRACE_TRACEME) must fail");
    assert_eperm(&io::Error::last_os_error(), "ptrace(PTRACE_TRACEME)");

    // SAFETY: scalar unshare call; seccomp rejects with EPERM.
    let unshare_rc = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
    assert_eq!(unshare_rc, -1, "unshare(CLONE_NEWUSER) must fail");
    assert_eperm(&io::Error::last_os_error(), "unshare(CLONE_NEWUSER)");

    // SAFETY: fork has no pointers; glibc calls clone without CLONE_THREAD -> EPERM.
    let fork_rc = unsafe { libc::fork() };
    assert_eq!(fork_rc, -1, "fork() must fail inside strict jail");
    assert_eperm(&io::Error::last_os_error(), "fork()");

    // SAFETY: scalar prctl option disallowed by vmm_strict -> EPERM.
    let prctl_rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) };
    assert_eq!(prctl_rc, -1, "prctl(PR_SET_DUMPABLE) must fail");
    assert_eperm(&io::Error::last_os_error(), "prctl(PR_SET_DUMPABLE)");

    // SAFETY: `disk_fd` is open; `F_SETOWN` is explicitly refused with EPERM.
    let fcntl_rc = unsafe { libc::fcntl(disk_fd, libc::F_SETOWN, libc::getpid()) };
    assert_eq!(fcntl_rc, -1, "fcntl(F_SETOWN) must fail");
    assert_eperm(&io::Error::last_os_error(), "fcntl(F_SETOWN)");

    // 11. `io_uring_setup` and `io_uring_register` MUST fail with EPERM inside `vmm_strict`
    //     (new rings cannot be created post-jail; only pre-allocated restricted rings work via
    //     `io_uring_enter`).
    let uring_err = io_uring::IoUring::new(4).err().expect("io_uring_setup must fail inside vmm_strict");
    assert_eperm(&uring_err, "io_uring_setup inside vmm_strict");

    // SAFETY: seccomp intercepts `SYS_io_uring_register` before kernel inspects arguments.
    let reg_rc = unsafe { libc::syscall(libc::SYS_io_uring_register, 0, 0, std::ptr::null::<u8>(), 0) };
    assert_eq!(reg_rc, -1, "io_uring_register must fail inside vmm_strict");
    assert_eperm(&io::Error::last_os_error(), "io_uring_register inside vmm_strict");

    // 12. W^X defense-in-depth: `mmap(..., PROT_EXEC)` and `mprotect(..., PROT_EXEC)` MUST
    //     fail with `EPERM`, while normal RW/RO mappings succeed.
    assert_wx_denied_and_rw_allowed("vmm_strict");
}

pub(super) fn run_positive_disk_probe(disk_file: &File, expected_len: u64) {
    let pattern = vec![0xAB_u8; 16 * 1024];
    disk_file.write_all_at(&pattern, 4096).expect("pwrite64 on pre-opened disk FD inside jail");

    let mut readback = vec![0u8; pattern.len()];
    disk_file.read_exact_at(&mut readback, 4096).expect("pread64 on pre-opened disk FD inside jail");
    assert_eq!(readback, pattern, "pread64 must match pwrite64 payload");

    sync_file_barrier(disk_file).expect("fdatasync on pre-opened disk FD inside jail");

    let punched = punch_hole_file(disk_file.as_raw_fd(), 4096, 16 * 1024)
        .expect("fallocate(PUNCH_HOLE) on pre-opened disk FD inside jail");
    if punched {
        disk_file.read_exact_at(&mut readback, 4096).expect("pread64 after punch_hole");
        assert!(readback.iter().all(|&b| b == 0), "punched region must read back as zeroes");
    }

    // SAFETY: zeroed `libc::stat` is valid POD storage initialized by `fstat(2)` below.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `disk_file` is open and `stat` is valid writable storage for `fstat(2)`.
    let fstat_rc = unsafe { libc::fstat(disk_file.as_raw_fd(), &raw mut stat) };
    assert_eq!(fstat_rc, 0, "fstat on pre-opened disk FD must succeed");
    assert_eq!(stat.st_size as u64, expected_len);
}

pub(super) fn run_positive_poller_probe() {
    let poller = EventPoller::new().expect("EventPoller::new inside jail");
    let wake = WakePipe::new().expect("WakePipe::new inside jail");

    const WAKE_TOKEN: u64 = 0x1111;
    const EFD_TOKEN: u64 = 0x2222;
    poller.register(wake.read_raw(), WAKE_TOKEN, true, false).expect("epoll_ctl ADD WakePipe");

    wake.wake();
    let mut events = [PollEvent::default(); 4];
    let n = poller.wait(&mut events, Some(Duration::from_millis(200))).expect("epoll_wait WakePipe");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, WAKE_TOKEN);
    assert!(events[0].readable);
    wake.drain();
    poller.deregister(wake.read_raw()).expect("epoll_ctl DEL WakePipe");

    // SAFETY: `eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)` takes scalar args and returns a new fd.
    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(raw_efd >= 0, "eventfd2 inside jail failed: {}", io::Error::last_os_error());
    // SAFETY: `raw_efd` is a newly created valid eventfd descriptor.
    let efd = unsafe { OwnedFd::from_raw_fd(raw_efd) };

    poller.register(efd.as_raw_fd(), EFD_TOKEN, true, false).expect("epoll_ctl ADD eventfd");
    let val: u64 = 1;
    // SAFETY: `efd` is valid and `&val` is an 8-byte counter increment.
    assert_eq!(unsafe { libc::write(efd.as_raw_fd(), (&raw const val).cast(), 8) }, 8);

    let n = poller.wait(&mut events, Some(Duration::from_millis(200))).expect("epoll_wait eventfd");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, EFD_TOKEN);
    assert!(events[0].readable);

    let mut got: u64 = 0;
    // SAFETY: `efd` is valid and `&mut got` is an 8-byte buffer for reading the counter.
    assert_eq!(unsafe { libc::read(efd.as_raw_fd(), (&raw mut got).cast(), 8) }, 8);
    assert_eq!(got, 1);
    poller.deregister(efd.as_raw_fd()).expect("epoll_ctl DEL eventfd");
}

pub(super) fn run_positive_memfd_probe(memfd: &OwnedFd, mem_size: usize) {
    // SAFETY: `memfd` is a valid sealed memfd sized to `mem_size` bytes.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mem_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            memfd.as_raw_fd(),
            0,
        )
    };
    assert_ne!(mapped, libc::MAP_FAILED, "mmap(memfd) inside jail failed: {}", io::Error::last_os_error());
    let ptr = mapped.cast::<u8>();

    // SAFETY: `[ptr, ptr + mem_size)` is a valid page-aligned shared mapping of `memfd`.
    unsafe {
        std::ptr::write_bytes(ptr, 0x5A, mem_size);
        let slice = std::slice::from_raw_parts(ptr, mem_size);
        assert!(slice.iter().all(|&b| b == 0x5A));

        assert_eq!(
            libc::madvise(mapped, mem_size, libc::MADV_WILLNEED),
            0,
            "madvise(MADV_WILLNEED) inside jail failed: {}",
            io::Error::last_os_error()
        );

        discard_guest_ram(ptr, mem_size, memfd.as_raw_fd(), 0);
        let zeroed = std::slice::from_raw_parts(ptr, mem_size);
        assert!(zeroed.iter().all(|&b| b == 0), "discarded memfd pages must read back as zero");

        assert_eq!(
            libc::munmap(mapped, mem_size),
            0,
            "munmap(memfd) inside jail failed: {}",
            io::Error::last_os_error()
        );
    }
}

pub(super) fn run_positive_ipc_probe(
    unix_listener: &UnixListener,
    unix_client: &mut UnixStream,
    pair_a: &UnixStream,
    pair_b: &UnixStream,
) {
    let (mut accepted, _) = unix_listener.accept().expect("accept on pre-bound UnixListener inside jail");
    verify_peer_euid(accepted.as_raw_fd()).expect("SO_PEERCRED verify_peer_euid inside jail");

    // Exercise `ioctl(FIONBIO)` via `set_nonblocking`.
    accepted.set_nonblocking(true).expect("set_nonblocking(true) inside jail");
    accepted.set_nonblocking(false).expect("set_nonblocking(false) inside jail");

    let mut greeting = [0u8; 9];
    accepted.read_exact(&mut greeting).expect("read from accepted Unix client inside jail");
    assert_eq!(&greeting, b"hello-vmm");
    accepted.write_all(b"ack-vmm").expect("write to accepted Unix client inside jail");

    let mut reply = [0u8; 7];
    unix_client.read_exact(&mut reply).expect("read reply on pre-connected Unix client inside jail");
    assert_eq!(&reply, b"ack-vmm");

    // Direct `send` / `recv` (`sendto` / `recvfrom`) on a pre-connected Unix stream pair.
    let msg = b"kosm-ping";
    // SAFETY: `pair_a` is connected and `msg` is a valid readable slice.
    let sent = unsafe { libc::send(pair_a.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) };
    assert_eq!(sent as usize, msg.len(), "send on pre-connected Unix pair inside jail");

    let mut buf = [0u8; 9];
    // SAFETY: `pair_b` is connected and `buf` is a valid writable slice.
    let recvd = unsafe { libc::recv(pair_b.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
    assert_eq!(recvd as usize, msg.len(), "recv on pre-connected Unix pair inside jail");
    assert_eq!(&buf, msg);
}

pub(super) fn run_positive_thread_inheritance_probe(disk_fd: libc::c_int) {
    let handle = std::thread::Builder::new()
        .name("vcpu-jail-test".to_string())
        .spawn(move || {
            assert_confined_thread_flags();
            assert_vmm_non_dumpable();

            let passwd =
                File::open("/etc/passwd").expect_err("spawned thread must inherit openat EPERM restriction");
            assert_eperm(&passwd, "spawned thread File::open(/etc/passwd)");

            let gpu = File::open("/dev/nvidia0")
                .expect_err("spawned thread must inherit GPU path EPERM restriction");
            assert_eperm(&gpu, "spawned thread File::open(/dev/nvidia0)");

            // SAFETY: scalar socket call; seccomp rejects with EPERM in child thread too.
            let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
            assert_eq!(sock, -1, "spawned thread must inherit socket EPERM restriction");
            assert_eperm(&io::Error::last_os_error(), "spawned thread socket(AF_INET)");

            let mut scratch = [0u8; 64];
            // SAFETY: `disk_fd` remains open while main thread joins; seccomp blocks DRM ioctl.
            let drm_rc =
                unsafe { libc::ioctl(disk_fd, DRM_IOCTL_VERSION as libc::Ioctl, scratch.as_mut_ptr()) };
            assert_eq!(drm_rc, -1, "spawned thread must inherit GPU ioctl EPERM restriction");
            assert_eperm(&io::Error::last_os_error(), "spawned thread ioctl(DRM_IOCTL_VERSION)");

            0xCAFE_u32
        })
        .expect("std::thread::spawn must succeed inside strict VMM jail");

    let result = handle.join().expect("spawned thread must exit cleanly inside strict VMM jail");
    assert_eq!(result, 0xCAFE_u32);
}
