// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn nvfwd_worker_filters_enforce_nvidia_rm_uvm_drm_and_wx_boundaries() {
    let no_exec = nvfwd_worker(false);
    let with_exec = nvfwd_worker(true);

    for (name, filter) in [("nvfwd_worker(false)", &no_exec), ("nvfwd_worker(true)", &with_exec)] {
        assert_eq!(filter.otherwise, Action::Fail(EPERM), "{name} must fail closed with EPERM");
        assert!(seccomp::ready(filter).is_ok(), "{name} must compile to valid BPF");
        assert!(!has_unconditional_allow(filter, SYS_ioctl), "{name} must not unconditionally allow ioctl");
        assert!(!has_unconditional_allow(filter, SYS_prctl), "{name} must not unconditionally allow prctl");
        assert!(!has_unconditional_allow(filter, SYS_clone), "{name} must not unconditionally allow clone");
        assert!(!has_any_allow(filter, SYS_clone3), "{name} must not allow clone3");
        assert!(filter.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));

        // Allowed ioctls: NVIDIA RM ('F'=0x46), exact 65 pinned UVM commands from
        // `tables::UVM_CALLS` (covering UVM_INITIALIZE, UVM_DEINITIALIZE, UVM_IS_8_SUPPORTED,
        // and exact raw numbers in 1..=85), DRM ('d'=0x64), DMA-BUF ('b'=0x62), FIONBIO, FIOCLEX.
        for allowed_ioctl in [
            0xc020_462au64, // NVIDIA RM 'F'
            0xc008_4600,    // NVIDIA RM 'F' nr=0
            u64::from(UVM_INITIALIZE_IOCTL),
            u64::from(UVM_DEINITIALIZE_IOCTL),
            u64::from(UVM_IS_8_SUPPORTED_IOCTL),
            1,           // UVM_RESERVE_VA
            33,          // UVM_MAP_EXTERNAL_ALLOCATION
            74,          // UVM_MAP_EXTERNAL_SPARSE
            80,          // UVM_DISCARD
            85,          // UVM_UNMAP_DMA_BUF
            0xc040_6400, // DRM_IOCTL_VERSION ('d')
            0x4008_6200, // DMA_BUF_IOCTL_SYNC ('b')
            FIONBIO,
            FIOCLEX,
        ] {
            assert_eq!(
                eval_filter(filter, SYS_ioctl, [5, allowed_ioctl, 0, 0, 0, 0]),
                Action::Allow,
                "{name} must allow ioctl {allowed_ioctl:#x}"
            );
        }
        for &uvm_cmd in &NVFWD_UVM_IOCTLS {
            assert_eq!(
                eval_filter(filter, SYS_ioctl, [5, u64::from(uvm_cmd), 0, 0, 0, 0]),
                Action::Allow,
                "{name} must allow pinned UVM ioctl {uvm_cmd:#x}"
            );
        }

        // Strictly denied ioctls: unassigned UVM numbers (0, 8, 9, 11, 86, 127, 128, 2048,
        // 0x3000_0003), KVM (0xAE), usbfs ('U'=0x55), TIOCSTI (0x5412), TUNSETIFF ('T'),
        // FIOSETOWN (0x8901).
        for denied_ioctl in [
            0u64,
            8,
            9,
            11,
            86,
            127,
            128,
            2048,
            0x3000_0003,
            0x0000_AE00, // KVM_GET_API_VERSION
            0x4020_AE76, // KVM_IRQFD
            u64::from(USBDEVFS_BULK),
            u64::from(USBDEVFS_CONTROL),
            TIOCSTI,
            0x4004_54ca, // TUNSETIFF ('T')
            0x8901,      // FIOSETOWN
        ] {
            assert_eq!(
                eval_filter(filter, SYS_ioctl, [5, denied_ioctl, 0, 0, 0, 0]),
                Action::Fail(EPERM),
                "{name} must deny ioctl {denied_ioctl:#x}"
            );
        }

        // `fcntl` signal-owner commands refused ahead of normal `fcntl`.
        for cmd in SIGNAL_OWNER_COMMANDS {
            assert_eq!(
                eval_filter(filter, SYS_fcntl, [5, cmd as u64, 1, 0, 0, 0]),
                Action::Fail(EPERM),
                "{name} must deny fcntl({cmd})"
            );
        }
        assert_eq!(
            eval_filter(filter, SYS_fcntl, [5, F_GETFD as u64, 0, 0, 0, 0]),
            Action::Allow,
            "{name} must allow normal fcntl(F_GETFD)"
        );

        // Self-only `prlimit64(pid == 0)`.
        assert_eq!(eval_filter(filter, SYS_prlimit64, [0; 6]), Action::Allow);
        assert_eq!(eval_filter(filter, SYS_prlimit64, [1, 0, 0, 0, 0, 0]), Action::Fail(EPERM));

        // Required pre-bound socket ops, child pidfd reaping/signaling, and Landlock-confined
        // file/event syscalls.
        for required in [
            SYS_openat,
            SYS_read,
            SYS_write,
            SYS_pread64,
            SYS_pwrite64,
            SYS_fstat,
            SYS_newfstatat,
            SYS_statx,
            SYS_fstatfs,
            SYS_close,
            SYS_dup,
            #[cfg(target_arch = "x86_64")]
            SYS_dup2,
            SYS_dup3,
            SYS_pipe2,
            SYS_memfd_create,
            SYS_ftruncate,
            SYS_lseek,
            SYS_fcntl,
            SYS_getdents64,
            SYS_wait4,
            SYS_pidfd_send_signal,
            SYS_accept,
            SYS_accept4,
            SYS_getsockopt,
            SYS_setsockopt,
            SYS_recvmsg,
            SYS_sendmsg,
            SYS_recvfrom,
            SYS_sendto,
            SYS_shutdown,
            #[cfg(target_arch = "x86_64")]
            SYS_epoll_wait,
            SYS_epoll_pwait,
            SYS_eventfd2,
        ] {
            assert!(has_any_allow(filter, required), "{name} must allow {required}");
        }

        // Strictly denied across BOTH `allow_exec == false` and `allow_exec == true`:
        // network/Unix socket creation, connect/bind/listen, fs mutations, open `kill`,
        // post-jail `pidfd_open`, and escape syscalls.
        for forbidden in [
            SYS_socket,
            SYS_connect,
            SYS_bind,
            SYS_listen,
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
            #[cfg(target_arch = "x86_64")]
            SYS_unlink,
            SYS_unlinkat,
            #[cfg(target_arch = "x86_64")]
            SYS_rmdir,
            #[cfg(target_arch = "x86_64")]
            SYS_rename,
            SYS_RENAMEAT,
            SYS_renameat2,
            #[cfg(target_arch = "x86_64")]
            SYS_mkdir,
            SYS_mkdirat,
            SYS_mount,
            SYS_umount2,
            SYS_chroot,
            SYS_pivot_root,
            SYS_ptrace,
            SYS_process_vm_readv,
            SYS_process_vm_writev,
            SYS_unshare,
            SYS_setns,
            SYS_bpf,
            SYS_kexec_load,
            SYS_KEXEC_FILE_LOAD,
            SYS_init_module,
            SYS_finit_module,
            SYS_delete_module,
            SYS_reboot,
            SYS_io_uring_setup,
            SYS_io_uring_enter,
            SYS_io_uring_register,
            SYS_kill,
            SYS_pidfd_open,
        ] {
            assert!(!has_any_allow(filter, forbidden), "{name} must not allow {forbidden}");
        }

        // Namespace flags on `clone` are always denied in both modes.
        assert_eq!(
            eval_filter(filter, SYS_clone, [(CLONE_THREAD | CLONE_NEWUSER) as u64, 0, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "{name} must deny CLONE_NEWUSER"
        );
        assert_eq!(
            eval_filter(filter, SYS_clone, [(CLONE_THREAD | CLONE_NEWNET) as u64, 0, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "{name} must deny CLONE_NEWNET"
        );
    }

    // `nvfwd_worker(false)` enforces W^X, zero `execve`/`fork`/`socketpair`, thread-only
    // `clone`, self-pinned `tgkill`, and `wait4` + `pidfd_send_signal` (never `kill`).
    let own_pid = u64::from(std::process::id());
    assert_wx_memory_rules(&no_exec, "nvfwd_worker(false)");
    assert!(has_unconditional_allow(&no_exec, SYS_wait4));
    assert!(has_unconditional_allow(&no_exec, SYS_pidfd_send_signal));
    assert!(!has_any_allow(&no_exec, SYS_kill));
    assert!(!has_any_allow(&no_exec, SYS_pidfd_open));
    assert!(!has_unconditional_allow(&no_exec, SYS_tgkill));
    assert_eq!(eval_filter(&no_exec, SYS_tgkill, [own_pid, own_pid, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&no_exec, SYS_tgkill, [own_pid.wrapping_add(1), own_pid, 0, 0, 0, 0]),
        Action::Fail(EPERM),
        "nvfwd_worker(false) must pin tgkill to own PID"
    );
    for denied in [
        SYS_execve,
        SYS_execveat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_socketpair,
    ] {
        assert!(!has_any_allow(&no_exec, denied), "nvfwd_worker(false) must deny {denied}");
    }
    assert_eq!(eval_filter(&no_exec, SYS_clone, [CLONE_THREAD as u64, 0, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(&no_exec, SYS_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]),
        Action::Fail(EPERM),
        "nvfwd_worker(false) must refuse non-thread clone"
    );

    // `nvfwd_worker(true)` allows `execve`, `MEMORY_EXEC`, non-namespace `clone`, unpinned
    // `tgkill` (so forked children can signal their own threads / abort), `wait4` +
    // `pidfd_send_signal`, and `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` ONLY.
    assert!(has_unconditional_allow(&with_exec, SYS_execve));
    assert!(has_unconditional_allow(&with_exec, SYS_mmap));
    assert!(has_unconditional_allow(&with_exec, SYS_mprotect));
    assert!(has_unconditional_allow(&with_exec, SYS_tgkill));
    assert_eq!(
        eval_filter(&with_exec, SYS_tgkill, [own_pid.wrapping_add(1), own_pid.wrapping_add(1), 0, 0, 0, 0]),
        Action::Allow,
        "nvfwd_worker(true) must not pin tgkill to parent PID"
    );
    assert_eq!(eval_filter(&with_exec, SYS_clone, [SIGCHLD as u64, 0, 0, 0, 0, 0]), Action::Allow);
    assert_eq!(
        eval_filter(
            &with_exec,
            SYS_socketpair,
            [AF_UNIX as u64, (SOCK_SEQPACKET | SOCK_CLOEXEC) as u64, 0, 0, 0, 0]
        ),
        Action::Allow
    );
    for bad_pair in [
        [AF_UNIX as u64, SOCK_STREAM as u64, 0, 0, 0, 0],
        [AF_UNIX as u64, SOCK_DGRAM as u64, 0, 0, 0, 0],
        [AF_INET as u64, SOCK_SEQPACKET as u64, 0, 0, 0, 0],
    ] {
        assert_eq!(
            eval_filter(&with_exec, SYS_socketpair, bad_pair),
            Action::Fail(EPERM),
            "nvfwd_worker(true) must deny socketpair {bad_pair:?}"
        );
    }
}

#[test]
fn nvfwd_sensord_filter_enforces_minimal_rm_only_child_surface() {
    let sensord = nvfwd_sensord();
    assert_eq!(sensord.otherwise, Action::Fail(EPERM));
    assert!(seccomp::ready(&sensord).is_ok(), "nvfwd_sensord must compile to valid BPF");
    assert!(!has_unconditional_allow(&sensord, SYS_ioctl));
    assert!(!has_unconditional_allow(&sensord, SYS_prctl));
    assert!(!has_unconditional_allow(&sensord, SYS_prlimit64));

    // Allowed ioctls: ONLY NVIDIA RM ('F' = 0x46), FIONBIO, FIOCLEX.
    for allowed_ioctl in [0xc020_462au64, 0xc008_4600, FIONBIO, FIOCLEX] {
        assert_eq!(
            eval_filter(&sensord, SYS_ioctl, [5, allowed_ioctl, 0, 0, 0, 0]),
            Action::Allow,
            "nvfwd_sensord must allow ioctl {allowed_ioctl:#x}"
        );
    }

    // Denied ioctls: KVM (0xAE), DRM ('d'), DMA-BUF ('b'), ALL UVM ioctls, usbfs, TIOCSTI.
    for denied_ioctl in [
        0x0000_AE00u64, // KVM
        0xc040_6400,    // DRM ('d')
        0x4008_6200,    // DMA-BUF ('b')
        u64::from(UVM_INITIALIZE_IOCTL),
        u64::from(UVM_DEINITIALIZE_IOCTL),
        u64::from(UVM_IS_8_SUPPORTED_IOCTL),
        1,  // UVM_RESERVE_VA
        33, // UVM_MAP_EXTERNAL_ALLOCATION
        u64::from(USBDEVFS_BULK),
        TIOCSTI,
        0x4004_54ca, // TUNSETIFF
    ] {
        assert_eq!(
            eval_filter(&sensord, SYS_ioctl, [5, denied_ioctl, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "nvfwd_sensord must deny ioctl {denied_ioctl:#x}"
        );
    }

    // Required syscalls: immediate `execve`, dynamic linker/glibc reads, fd 3/4 IPC,
    // MEMORY_BASE + MEMORY_EXEC, EVENTS_TIMERS, THREADS_SIGNALS, unpinned `tgkill`,
    // `arch_prctl`, `set_tid_address`, self-only `prlimit64(pid == 0)`, safe `prctl`.
    for required in [
        SYS_execve,
        SYS_openat,
        SYS_read,
        SYS_pread64,
        SYS_write,
        SYS_pwrite64,
        SYS_readv,
        SYS_writev,
        SYS_recvmsg,
        SYS_sendmsg,
        #[cfg(target_arch = "x86_64")]
        SYS_poll,
        SYS_ppoll,
        SYS_fstat,
        SYS_newfstatat,
        SYS_statx,
        SYS_close,
        SYS_lseek,
        #[cfg(target_arch = "x86_64")]
        SYS_access,
        SYS_faccessat,
        SYS_readlinkat,
        SYS_getcwd,
        SYS_mmap,
        SYS_mprotect,
        SYS_munmap,
        SYS_brk,
        SYS_tgkill,
        #[cfg(target_arch = "x86_64")]
        SYS_arch_prctl,
        SYS_rseq,
        SYS_set_tid_address,
        SYS_set_robust_list,
        SYS_exit,
        SYS_exit_group,
        SYS_getpid,
        SYS_gettid,
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
    ] {
        assert!(has_unconditional_allow(&sensord, required), "nvfwd_sensord must allow {required}");
    }

    // `tgkill` must NOT be pinned to parent PID because `nvfwd_sensord()` is compiled in the
    // parent before `fork()` and installed in the child in `pre_exec`.
    let child_pid = u64::from(std::process::id()).wrapping_add(17);
    assert_eq!(eval_filter(&sensord, SYS_tgkill, [child_pid, child_pid, 0, 0, 0, 0]), Action::Allow);

    // Self-only `prlimit64(pid == 0)`.
    assert_eq!(eval_filter(&sensord, SYS_prlimit64, [0; 6]), Action::Allow);
    assert_eq!(eval_filter(&sensord, SYS_prlimit64, [1, 0, 0, 0, 0, 0]), Action::Fail(EPERM));

    // Safe `prctl` options allowed; `PR_SET_DUMPABLE` allowed ONLY with arg1 == 0.
    for opt in NVFWD_SENSORD_PRCTL_OPTIONS {
        assert_eq!(eval_filter(&sensord, SYS_prctl, [opt as u64, 0, 0, 0, 0, 0]), Action::Allow);
    }
    assert_eq!(eval_filter(&sensord, SYS_prctl, [PR_SET_DUMPABLE as u64, 0, 0, 0, 0, 0]), Action::Allow);
    for bad_dumpable in [1u64, 2] {
        assert_eq!(
            eval_filter(&sensord, SYS_prctl, [PR_SET_DUMPABLE as u64, bad_dumpable, 0, 0, 0, 0]),
            Action::Fail(EPERM)
        );
    }

    // Strictly forbidden syscalls: all socket creation/accept, all process/thread spawning,
    // open `kill`, `ptrace`, `bpf`, `io_uring_*`, mount/ns, and all filesystem mutations.
    for forbidden in [
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        SYS_accept,
        SYS_accept4,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_clone,
        SYS_clone3,
        SYS_execveat,
        SYS_kill,
        SYS_pidfd_open,
        SYS_pidfd_send_signal,
        SYS_ptrace,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_bpf,
        SYS_io_uring_setup,
        SYS_io_uring_enter,
        SYS_io_uring_register,
        SYS_mount,
        SYS_umount2,
        SYS_unshare,
        SYS_setns,
        #[cfg(target_arch = "x86_64")]
        SYS_unlink,
        SYS_unlinkat,
        #[cfg(target_arch = "x86_64")]
        SYS_rename,
        SYS_RENAMEAT,
        SYS_renameat2,
        #[cfg(target_arch = "x86_64")]
        SYS_mkdir,
        SYS_mkdirat,
        #[cfg(target_arch = "x86_64")]
        SYS_rmdir,
        #[cfg(target_arch = "x86_64")]
        SYS_chmod,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        #[cfg(target_arch = "x86_64")]
        SYS_chown,
        SYS_fchown,
        SYS_fchownat,
        SYS_ftruncate,
        SYS_truncate,
    ] {
        assert!(!has_any_allow(&sensord, forbidden), "nvfwd_sensord must not allow {forbidden}");
    }
}
