// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn usb_helper_filter_enforces_least_privilege_boundaries() {
    let usb = kosm_usb_helper();
    assert_eq!(usb.otherwise, Action::Fail(EPERM));
    assert!(seccomp::ready(&usb).is_ok(), "kosm_usb_helper must compile to valid BPF");
    assert_wx_memory_rules(&usb, "kosm_usb_helper");

    // `ioctl` must NEVER be unconditionally allowed or use a broad `'U'` type mask — ONLY the
    // exact pinned `USBDEVFS_*` ioctl numbers plus FIONBIO and FIOCLEX.
    assert!(!has_unconditional_allow(&usb, SYS_ioctl));
    assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
    assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550a);
    assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550b);
    assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008_550d);
    assert_eq!(USBDEVFS_RESETEP, 0x8004_5503);
    assert_eq!(USBDEVFS_SETINTERFACE, 0x8008_5504);
    assert_eq!(USBDEVFS_SETCONFIGURATION, 0x8004_5505);
    assert_eq!(USBDEVFS_CLAIMINTERFACE, 0x8004_550f);
    assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
    assert_eq!(USBDEVFS_IOCTL, 0xc010_5512);
    assert_eq!(USBDEVFS_RESET, 0x0000_5514);
    assert_eq!(USBDEVFS_DISCONNECT_CLAIM, 0x8108_551b);
    assert_eq!(USBDEVFS_GET_SPEED, 0x0000_551f);

    let ioctl_rules: Vec<Rule> = usb.rules.iter().copied().filter(|r| r.call == SYS_ioctl).collect();
    let expected_ioctl_rules: Vec<Rule> = USB_HELPER_IOCTLS
        .iter()
        .map(|&cmd| Rule::when(SYS_ioctl, Condition::Equals(1, cmd), Action::Allow))
        .collect();
    assert_eq!(ioctl_rules, expected_ioctl_rules);

    let ioctl_allowed = |cmd: u32| USB_HELPER_IOCTLS.contains(&cmd);
    for allowed_cmd in USB_HELPER_IOCTLS {
        assert!(ioctl_allowed(allowed_cmd), "kosm_usb_helper must allow pinned ioctl {allowed_cmd:#x}");
    }
    // Unpinned `'U'` ioctls (`USBDEVFS_BULK`, `USBDEVFS_DISCSIGNAL`, `USBDEVFS_CONNECT`,
    // arbitrary `_IO('U', 99)`), plus KVM (`0xAE`), DRM (`'d'`), NVIDIA (`'F'`), TUN (`'T'`),
    // and `TIOCSTI`, must all be rejected.
    let usbdevfs_discsignal = _IOR::<[u8; 16]>(USB_IOCTL_TYPE, 14) as u32;
    let usbdevfs_connect = _IO(USB_IOCTL_TYPE, 23) as u32;
    let usbdevfs_arbitrary = _IO(USB_IOCTL_TYPE, 99) as u32;
    for blocked_cmd in [
        USBDEVFS_BULK,
        usbdevfs_discsignal,
        usbdevfs_connect,
        usbdevfs_arbitrary,
        0x0000_AE00u32,
        0xc040_6400,
        0xc020_462a,
        0x4004_54ca,
        TIOCSTI as u32,
    ] {
        assert!(!ioctl_allowed(blocked_cmd), "kosm_usb_helper must reject ioctl {blocked_cmd:#x}");
    }

    // `fcntl` signal-owner commands must be refused ahead of the general `SYS_fcntl` allow rule.
    let fcntl_allow_idx = usb
        .rules
        .iter()
        .position(|r| r.call == SYS_fcntl && r.when.is_none() && r.action == Action::Allow)
        .expect("SYS_fcntl allow rule");
    for cmd in SIGNAL_OWNER_COMMANDS {
        let deny_idx = usb
            .rules
            .iter()
            .position(|r| {
                r.call == SYS_fcntl
                    && r.when == Some(Condition::Equals(1, cmd as u32))
                    && r.action == Action::Fail(EPERM)
            })
            .unwrap_or_else(|| panic!("missing EPERM refusal for fcntl cmd {cmd}"));
        assert!(deny_idx < fcntl_allow_idx, "fcntl refusal for {cmd} must precede SYS_fcntl allow");
    }

    // Thread-only `clone`, `clone3 -> ENOSYS`, self-only `tgkill` & `prlimit64`, restricted `prctl`.
    assert!(!has_unconditional_allow(&usb, SYS_clone));
    assert!(!has_any_allow(&usb, SYS_clone3));
    assert!(usb.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));
    assert!(!has_unconditional_allow(&usb, SYS_tgkill));
    assert!(usb.rules.contains(&Rule::when(
        SYS_tgkill,
        Condition::Equals(0, std::process::id()),
        Action::Allow,
    )));
    assert!(!has_unconditional_allow(&usb, SYS_prlimit64));
    assert!(usb.rules.contains(&Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow)));
    assert!(!has_unconditional_allow(&usb, SYS_prctl));
    let prctl_rules: Vec<&Rule> = usb.rules.iter().filter(|r| r.call == SYS_prctl).collect();
    assert_eq!(prctl_rules.len(), VMM_PRCTL_OPTIONS.len());
    for option in VMM_PRCTL_OPTIONS {
        assert!(prctl_rules.contains(&&Rule::when(
            SYS_prctl,
            Condition::Equals(0, option as u32),
            Action::Allow,
        )));
    }

    // Required syscalls for Landlock-confined usbfs access and pre-bound Unix socket IPC.
    for required in [
        SYS_openat,
        SYS_read,
        SYS_pread64,
        SYS_write,
        SYS_close,
        SYS_lseek,
        SYS_fstat,
        SYS_fcntl,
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
        SYS_epoll_ctl,
        SYS_epoll_create1,
        #[cfg(target_arch = "x86_64")]
        SYS_poll,
        SYS_ppoll,
        SYS_futex,
        SYS_clock_gettime,
        SYS_nanosleep,
        SYS_clock_nanosleep,
        SYS_rt_sigreturn,
        SYS_rt_sigprocmask,
        SYS_rt_sigaction,
        SYS_sigaltstack,
        SYS_exit,
        SYS_exit_group,
        SYS_getpid,
        SYS_gettid,
        SYS_getuid,
        SYS_geteuid,
    ] {
        assert!(has_any_allow(&usb, required), "kosm_usb_helper must allow {required}");
    }

    // Strictly omitted syscalls (must fail closed with EPERM).
    for forbidden in [
        #[cfg(target_arch = "x86_64")]
        SYS_stat,
        #[cfg(target_arch = "x86_64")]
        SYS_lstat,
        SYS_newfstatat,
        SYS_statx,
        SYS_getdents64,
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        #[cfg(target_arch = "x86_64")]
        SYS_chmod,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        SYS_utimensat,
        #[cfg(target_arch = "x86_64")]
        SYS_chown,
        SYS_fchown,
        SYS_fchownat,
        SYS_truncate,
        SYS_ftruncate,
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
        #[cfg(target_arch = "x86_64")]
        SYS_symlink,
        SYS_symlinkat,
        #[cfg(target_arch = "x86_64")]
        SYS_link,
        SYS_linkat,
        #[cfg(target_arch = "x86_64")]
        SYS_creat,
        SYS_execve,
        SYS_execveat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_ptrace,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_unshare,
        SYS_setns,
        SYS_mount,
        SYS_umount2,
        SYS_pivot_root,
        SYS_io_uring_setup,
        SYS_io_uring_enter,
        SYS_io_uring_register,
        SYS_kill,
        SYS_bpf,
        SYS_memfd_create,
        SYS_perf_event_open,
        SYS_userfaultfd,
        SYS_kexec_load,
        SYS_KEXEC_FILE_LOAD,
        SYS_init_module,
        SYS_finit_module,
        SYS_delete_module,
        SYS_reboot,
    ] {
        assert!(!has_any_allow(&usb, forbidden), "kosm_usb_helper must not allow {forbidden}");
    }
}
