// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn virgl_worker_filter_enforces_drm_dmabuf_and_blocks_nvidia_kvm_and_network() {
    let native = virgl_worker(false);
    let venus = virgl_worker(true);

    for (name, virgl) in [("virgl_worker(false)", &native), ("virgl_worker(true)", &venus)] {
        assert_eq!(virgl.otherwise, Action::Fail(EPERM), "{name} must fail closed with EPERM");
        assert!(seccomp::ready(virgl).is_ok(), "{name} must compile to valid BPF");
        assert!(!has_unconditional_allow(virgl, SYS_ioctl));
        assert!(!has_unconditional_allow(virgl, SYS_prctl));
        assert!(!has_unconditional_allow(virgl, SYS_clone));
        assert!(!has_unconditional_allow(virgl, SYS_socketpair));
        assert!(!has_any_allow(virgl, SYS_clone3));
        assert!(virgl.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));

        // Allowed ioctls: DRM ('d'=0x64), DMA-BUF ('b'=0x62), FIONBIO, FIOCLEX ONLY.
        for allowed_ioctl in [0xc040_6400u64, 0x4008_6200, FIONBIO, FIOCLEX] {
            assert_eq!(
                eval_filter(virgl, SYS_ioctl, [5, allowed_ioctl, 0, 0, 0, 0]),
                Action::Allow,
                "{name} must allow ioctl {allowed_ioctl:#x}"
            );
        }

        // Strictly denied ioctls: KVM (0xAE), NVIDIA RM ('F'=0x46), NVIDIA UVM, usbfs ('U'=0x55),
        // TIOCSTI, TUNSETIFF ('T'), FIOSETOWN.
        for denied_ioctl in [
            0x0000_AE00u64, // KVM
            0xc020_462a,    // NVIDIA RM 'F'
            u64::from(UVM_INITIALIZE_IOCTL),
            u64::from(UVM_DEINITIALIZE_IOCTL),
            1, // UVM raw cmd
            u64::from(USBDEVFS_BULK),
            TIOCSTI,
            0x4004_54ca, // TUNSETIFF
            0x8901,      // FIOSETOWN
        ] {
            assert_eq!(
                eval_filter(virgl, SYS_ioctl, [5, denied_ioctl, 0, 0, 0, 0]),
                Action::Fail(EPERM),
                "{name} must deny ioctl {denied_ioctl:#x}"
            );
        }

        // `fcntl` signal-owner commands refused ahead of normal `fcntl`.
        for cmd in SIGNAL_OWNER_COMMANDS {
            assert_eq!(eval_filter(virgl, SYS_fcntl, [5, cmd as u64, 1, 0, 0, 0]), Action::Fail(EPERM));
        }
        assert_eq!(eval_filter(virgl, SYS_fcntl, [5, F_GETFD as u64, 0, 0, 0, 0]), Action::Allow);

        // Memory exec allowed for dlopen("libvirglrenderer.so.1") / Mesa JIT; self-only prlimit64.
        assert!(has_unconditional_allow(virgl, SYS_mmap));
        assert!(has_unconditional_allow(virgl, SYS_mprotect));
        assert_eq!(eval_filter(virgl, SYS_prlimit64, [0; 6]), Action::Allow);
        assert_eq!(eval_filter(virgl, SYS_prlimit64, [1, 0, 0, 0, 0, 0]), Action::Fail(EPERM));
        assert_eq!(
            eval_filter(virgl, SYS_clone, [(CLONE_THREAD | CLONE_NEWUSER) as u64, 0, 0, 0, 0, 0]),
            Action::Fail(EPERM)
        );

        // Required Landlock-confined shader-cache & render-node syscalls.
        for required in [
            SYS_openat,
            SYS_read,
            SYS_write,
            SYS_fstat,
            SYS_newfstatat,
            SYS_statx,
            SYS_fstatfs,
            SYS_readlinkat,
            #[cfg(target_arch = "x86_64")]
            SYS_access,
            SYS_faccessat,
            SYS_faccessat2,
            SYS_getdents64,
            SYS_memfd_create,
            SYS_ftruncate,
            SYS_fallocate,
            SYS_lseek,
            SYS_fcntl,
            SYS_unlinkat,
            SYS_mkdirat,
            SYS_RENAMEAT,
            SYS_renameat2,
            SYS_accept,
            SYS_accept4,
            SYS_getsockopt,
            SYS_setsockopt,
            SYS_recvmsg,
            SYS_sendmsg,
            SYS_recvfrom,
            SYS_sendto,
            SYS_shutdown,
        ] {
            assert!(has_any_allow(virgl, required), "{name} must allow {required}");
        }

        // Strictly denied in BOTH modes: all socket creation/bind/listen/connect, metadata
        // mutations, and escapes.
        for forbidden in [
            SYS_socket,
            SYS_bind,
            SYS_listen,
            SYS_connect,
            #[cfg(target_arch = "x86_64")]
            SYS_chmod,
            SYS_fchmod,
            SYS_fchmodat,
            SYS_FCHMODAT2,
            #[cfg(target_arch = "x86_64")]
            SYS_chown,
            SYS_fchown,
            SYS_fchownat,
            SYS_utimensat,
            SYS_truncate,
            SYS_mount,
            SYS_umount2,
            SYS_chroot,
            SYS_pivot_root,
            SYS_ptrace,
            SYS_process_vm_readv,
            SYS_process_vm_writev,
            SYS_bpf,
            SYS_kexec_load,
            SYS_KEXEC_FILE_LOAD,
            SYS_init_module,
            SYS_finit_module,
            SYS_delete_module,
            SYS_reboot,
            SYS_unshare,
            SYS_setns,
            SYS_io_uring_setup,
            SYS_io_uring_enter,
            SYS_io_uring_register,
        ] {
            assert!(!has_any_allow(virgl, forbidden), "{name} must not allow {forbidden}");
        }
    }

    // `virgl_worker(false)` (Mode::Native / Mode::Auto): self-pinned `tgkill`, thread-only
    // `clone`, and zero `execve`/`fork`/`vfork`/`wait4`/`waitid`/`socketpair`.
    let own_pid = u64::from(std::process::id());
    assert!(!has_unconditional_allow(&native, SYS_tgkill));
    assert_eq!(eval_filter(&native, SYS_tgkill, [own_pid, own_pid, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&native, SYS_tgkill, [own_pid.wrapping_add(1), own_pid, 0, 0, 0, 0]),
        Action::Fail(EPERM),
        "virgl_worker(false) must pin tgkill to own PID"
    );
    assert_eq!(eval_filter(&native, SYS_clone, [CLONE_THREAD as u64, 0, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&native, SYS_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]),
        Action::Fail(EPERM),
        "virgl_worker(false) must refuse non-thread clone"
    );
    for denied in [
        SYS_execve,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_wait4,
        SYS_waitid,
        SYS_socketpair,
        SYS_signalfd4,
        SYS_kill,
    ] {
        assert!(!has_any_allow(&native, denied), "virgl_worker(false) must deny {denied}");
    }

    // `virgl_worker(true)` (Mode::Venus): allows `socketpair(AF_UNIX, STREAM|SEQPACKET, 0)`,
    // `execve`/`fork`/`vfork`/`wait4`/`waitid`, non-namespace `clone`, and unpinned `tgkill`.
    for ok_pair in [
        [AF_UNIX as u64, (SOCK_STREAM | SOCK_CLOEXEC) as u64, 0, 0, 0, 0],
        [AF_UNIX as u64, (SOCK_SEQPACKET | SOCK_CLOEXEC) as u64, 0, 0, 0, 0],
    ] {
        assert_eq!(eval_filter(&venus, SYS_socketpair, ok_pair), Action::Allow);
    }
    for bad_pair in
        [[AF_UNIX as u64, SOCK_DGRAM as u64, 0, 0, 0, 0], [AF_INET as u64, SOCK_STREAM as u64, 0, 0, 0, 0]]
    {
        assert_eq!(eval_filter(&venus, SYS_socketpair, bad_pair), Action::Fail(EPERM));
    }
    assert_eq!(eval_filter(&venus, SYS_signalfd4, [u64::from(u32::MAX), 0, 8, 0, 0, 0]), Action::Allow);
    assert_eq!(eval_filter(&venus, SYS_signalfd4, [5, 0, 8, 0, 0, 0]), Action::Fail(EPERM));
    assert_eq!(eval_filter(&venus, SYS_kill, [own_pid, SIGKILL as u64, 0, 0, 0, 0]), Action::Allow);
    // The kernel takes the low half of `pid`: groups, every process, and the caller's own group.
    let several = [u64::MAX, 1 << 31, 0, 1 << 32].map(|pid| [pid, SIGKILL as u64]);
    for refused in [[own_pid, SIGTERM as u64]].into_iter().chain(several) {
        let args = [refused[0], refused[1], 0, 0, 0, 0];
        assert_eq!(eval_filter(&venus, SYS_kill, args), Action::Fail(EPERM));
    }
    assert!(has_unconditional_allow(&venus, SYS_execve));
    assert!(has_unconditional_allow(&venus, SYS_tgkill));
    assert_eq!(eval_filter(&venus, SYS_tgkill, [own_pid, own_pid, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&venus, SYS_tgkill, [own_pid.wrapping_add(1), own_pid.wrapping_add(1), 0, 0, 0, 0]),
        Action::Allow,
        "virgl_worker(true) must allow unpinned tgkill for forked virgl_render_server"
    );
    assert_eq!(eval_filter(&venus, SYS_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]), Action::Allow);

    // Confirm `vmm_strict()` remains completely unloosened for GPU devices.
    let strict = vmm_strict();
    for gpu_ioctl in [0xc040_6400u64, 0xc020_462a, 0x4008_6200, u64::from(UVM_INITIALIZE_IOCTL)] {
        assert_eq!(
            eval_filter(&strict, SYS_ioctl, [5, gpu_ioctl, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "vmm_strict must continue denying GPU ioctl {gpu_ioctl:#x}"
        );
    }
    assert!(!has_any_allow(&strict, SYS_openat));
    assert!(!has_any_allow(&strict, SYS_socket));
}

#[test]
fn virgl_worker_software_enforces_strict_wx_thread_only_clone_and_zero_gpu_ioctls() {
    let sw = virgl_worker_software();
    assert_eq!(sw.otherwise, Action::Fail(EPERM));
    assert!(seccomp::ready(&sw).is_ok(), "virgl_worker_software must compile to valid BPF");
    assert_wx_memory_rules(&sw, "virgl_worker_software");

    // `ioctl` strictly allows ONLY FIONBIO and FIOCLEX — zero GPU/KVM/USB/TTY ioctls.
    assert!(!has_unconditional_allow(&sw, SYS_ioctl));
    let ioctl_rules: Vec<&Rule> = sw.rules.iter().filter(|r| r.call == SYS_ioctl).collect();
    assert_eq!(
        ioctl_rules,
        vec![
            &Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
            &Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
        ]
    );
    for blocked_ioctl in [
        0xc040_6400u64, // DRM ('d')
        0x4008_6200,    // DMA-BUF ('b')
        0xc020_462a,    // NVIDIA RM ('F')
        u64::from(UVM_INITIALIZE_IOCTL),
        1,           // UVM raw
        0x0000_AE00, // KVM (0xAE)
        u64::from(USBDEVFS_BULK),
        TIOCSTI,
        0x4004_54ca, // TUNSETIFF
    ] {
        assert_eq!(
            eval_filter(&sw, SYS_ioctl, [5, blocked_ioctl, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "virgl_worker_software must deny ioctl {blocked_ioctl:#x}"
        );
    }

    // `fcntl` signal-owner commands refused ahead of normal `fcntl`.
    for cmd in SIGNAL_OWNER_COMMANDS {
        assert_eq!(eval_filter(&sw, SYS_fcntl, [5, cmd as u64, 1, 0, 0, 0]), Action::Fail(EPERM));
    }
    assert_eq!(eval_filter(&sw, SYS_fcntl, [5, F_GETFD as u64, 0, 0, 0, 0]), Action::Allow);

    // Thread-only `clone`, `clone3 -> ENOSYS`, self-pinned `tgkill`, self-only `prlimit64(0)`,
    // and safe `VMM_PRCTL_OPTIONS`.
    assert_eq!(eval_filter(&sw, SYS_clone, [CLONE_THREAD as u64, 0, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(eval_filter(&sw, SYS_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]), Action::Fail(EPERM));
    assert_eq!(
        eval_filter(&sw, SYS_clone, [(CLONE_THREAD | CLONE_NEWUSER) as u64, 0, 0, 0, 0, 0]),
        Action::Fail(EPERM)
    );
    assert!(sw.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));
    assert_eq!(eval_filter(&sw, SYS_prlimit64, [0; 6]), Action::Allow);
    assert_eq!(eval_filter(&sw, SYS_prlimit64, [1, 0, 0, 0, 0, 0]), Action::Fail(EPERM));
    let own_pid = u64::from(std::process::id());
    assert_eq!(eval_filter(&sw, SYS_tgkill, [own_pid, own_pid, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&sw, SYS_tgkill, [own_pid.wrapping_add(1), own_pid, 0, 0, 0, 0]),
        Action::Fail(EPERM)
    );
    for opt in VMM_PRCTL_OPTIONS {
        assert_eq!(eval_filter(&sw, SYS_prctl, [opt as u64, 0, 0, 0, 0, 0]), Action::Allow);
    }
    assert_eq!(eval_filter(&sw, SYS_prctl, [PR_SET_DUMPABLE as u64, 1, 0, 0, 0, 0]), Action::Fail(EPERM));

    // Required descriptor-only syscalls for software scanout & FrameSocket IPC.
    for required in [
        SYS_read,
        SYS_write,
        SYS_pread64,
        SYS_pwrite64,
        SYS_fstat,
        SYS_fstatfs,
        SYS_memfd_create,
        SYS_ftruncate,
        SYS_fallocate,
        SYS_fcntl,
        SYS_accept,
        SYS_accept4,
        SYS_getsockopt,
        SYS_recvmsg,
        SYS_sendmsg,
        #[cfg(target_arch = "x86_64")]
        SYS_epoll_wait,
        SYS_epoll_pwait,
        SYS_eventfd2,
        SYS_getrandom,
    ] {
        assert!(has_any_allow(&sw, required), "virgl_worker_software must allow {required}");
    }

    // Strictly forbidden: ALL path opens/mutations, execve/fork/vfork, socket/socketpair/
    // connect/bind/listen, kill, ptrace, mount/unshare/setns, bpf, io_uring_*.
    for forbidden in [
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
        SYS_newfstatat,
        SYS_statx,
        SYS_getdents64,
        #[cfg(target_arch = "x86_64")]
        SYS_mkdir,
        SYS_mkdirat,
        #[cfg(target_arch = "x86_64")]
        SYS_unlink,
        SYS_unlinkat,
        #[cfg(target_arch = "x86_64")]
        SYS_rename,
        SYS_RENAMEAT,
        SYS_renameat2,
        SYS_execve,
        SYS_execveat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        SYS_kill,
        SYS_ptrace,
        SYS_bpf,
        SYS_mount,
        SYS_umount2,
        SYS_unshare,
        SYS_setns,
        SYS_io_uring_setup,
        SYS_io_uring_enter,
        SYS_io_uring_register,
    ] {
        assert!(!has_any_allow(&sw, forbidden), "virgl_worker_software must not allow {forbidden}");
    }
}
