// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;

#[test]
fn net_and_audio_helper_filters_enforce_least_privilege_boundaries() {
    // 1. Plain NAT `kosm_net_helper()`: AF_INET/AF_INET6 only, ZERO AF_UNIX, W^X memory.
    let net = kosm_net_helper();
    assert_eq!(net.otherwise, Action::Fail(EPERM));
    assert_wx_memory_rules(&net, "kosm_net_helper");
    assert!(!has_unconditional_allow(&net, SYS_socket));
    assert!(!has_any_allow(&net, SYS_socketpair));
    assert!(!has_unconditional_allow(&net, SYS_ioctl));
    assert!(!has_unconditional_allow(&net, SYS_prctl));
    assert!(has_any_allow(&net, SYS_socket));
    assert!(has_any_allow(&net, SYS_connect));
    assert!(has_any_allow(&net, SYS_recvmsg));
    assert!(has_any_allow(&net, SYS_sendmsg));
    #[cfg(target_arch = "x86_64")]
    assert!(has_any_allow(&net, SYS_epoll_wait));
    assert!(has_any_allow(&net, SYS_epoll_pwait));
    assert!(has_any_allow(&net, SYS_eventfd2));
    let net_socket_rules: Vec<&Rule> = net.rules.iter().filter(|r| r.call == SYS_socket).collect();
    assert_eq!(net_socket_rules.len(), NET_HELPER_INET_SOCKETS.len());
    for rule in net_socket_rules {
        assert!(
            matches!(
                rule.when,
                Some(Condition::All(conds))
                    if conds.contains(&Condition::Equals(0, AF_INET as u32))
                        || conds.contains(&Condition::Equals(0, AF_INET6 as u32))
            ),
            "kosm_net_helper must NEVER allow AF_UNIX sockets, got {rule:?}"
        );
    }
    for forbidden in [
        SYS_bind,
        SYS_listen,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
        SYS_execve,
        SYS_execveat,
        SYS_ptrace,
        SYS_mount,
        SYS_unshare,
    ] {
        assert!(!has_any_allow(&net, forbidden), "kosm_net_helper must not allow {forbidden}");
    }
    assert!(net.rules.iter().filter(|r| r.call == SYS_ioctl).all(|r| matches!(
        r.when,
        Some(Condition::Equals(1, v)) if v == FIONBIO as u32 || v == FIOCLEX as u32 || v == FIONREAD as u32
    )));

    // 2. NAT + `--guestfwd`: allows AF_UNIX SOCK_STREAM ONLY (never SOCK_DGRAM/SOCK_SEQPACKET),
    //    and still forbids `bind` and `listen`.
    let net_gf = kosm_net_helper_with_guestfwd();
    assert_eq!(net_gf.otherwise, Action::Fail(EPERM));
    assert_wx_memory_rules(&net_gf, "kosm_net_helper_with_guestfwd");
    assert!(!has_any_allow(&net_gf, SYS_bind));
    assert!(!has_any_allow(&net_gf, SYS_listen));
    let gf_unix_rules: Vec<&Rule> = net_gf
        .rules
        .iter()
        .filter(|r| {
            r.call == SYS_socket
                && matches!(
                    r.when,
                    Some(Condition::All(conds)) if conds.contains(&Condition::Equals(0, AF_UNIX as u32))
                )
        })
        .collect();
    assert_eq!(
        gf_unix_rules,
        vec![&Rule::when(SYS_socket, Condition::All(UNIX_STREAM_SOCKET), Action::Allow)]
    );

    // 2b. Held to one interface: nothing the plain filters don't have, and IPv6 only when told.
    for guestfwd in [false, true] {
        let plain = if guestfwd { kosm_net_helper_with_guestfwd() } else { kosm_net_helper() };
        assert_eq!(kosm_net_helper_only_through(true, guestfwd), plain);
        let ipv4 = kosm_net_helper_only_through(false, guestfwd);
        assert!(ipv4.rules.iter().all(|rule| plain.rules.contains(rule)));
        let socket = |family, kind, protocol| {
            eval_filter(&ipv4, SYS_socket, [family as u64, kind as u64, protocol as u64, 0, 0, 0])
        };
        for (kind, protocol) in [(SOCK_STREAM, 0), (SOCK_DGRAM, 0), (SOCK_DGRAM, IPPROTO_ICMP)] {
            assert_eq!(socket(AF_INET, kind, protocol), Action::Allow);
        }
        assert_eq!(socket(AF_INET6, SOCK_STREAM, 0), Action::Fail(EPERM));
        assert_eq!(socket(AF_INET6, SOCK_DGRAM, 0), Action::Fail(EPERM));
        assert!(has_any_allow(&ipv4, SYS_setsockopt), "the bind to the interface is one");
    }

    // 3. Bridged/TAP `kosm_net_helper_bridged()`: ZERO socket/socketpair/connect/bind/listen.
    let bridged = kosm_net_helper_bridged();
    assert_eq!(bridged.otherwise, Action::Fail(EPERM));
    assert_wx_memory_rules(&bridged, "kosm_net_helper_bridged");
    for forbidden in [
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
        SYS_execve,
        SYS_execveat,
        SYS_ptrace,
        SYS_mount,
        SYS_unshare,
    ] {
        assert!(!has_any_allow(&bridged, forbidden), "kosm_net_helper_bridged must not allow {forbidden}");
    }
    for required in [SYS_accept, SYS_accept4, SYS_getsockopt, SYS_recvmsg, SYS_sendmsg, SYS_shutdown] {
        assert!(has_any_allow(&bridged, required), "kosm_net_helper_bridged must allow {required}");
    }

    // 4. `kosm_audio_helper()`: ZERO socket/socketpair/connect/bind/listen, W^X memory.
    let audio = kosm_audio_helper();
    assert_eq!(audio.otherwise, Action::Fail(EPERM));
    assert_wx_memory_rules(&audio, "kosm_audio_helper");
    assert!(!has_unconditional_allow(&audio, SYS_ioctl));
    assert!(!has_unconditional_allow(&audio, SYS_prctl));
    #[cfg(target_arch = "x86_64")]
    assert!(has_any_allow(&audio, SYS_epoll_wait));
    assert!(has_any_allow(&audio, SYS_epoll_pwait));
    assert!(has_any_allow(&audio, SYS_eventfd2));
    assert!(has_any_allow(&audio, SYS_memfd_create));
    assert!(has_any_allow(&audio, SYS_accept));
    assert!(has_any_allow(&audio, SYS_accept4));
    assert!(has_any_allow(&audio, SYS_getsockopt));
    assert!(has_any_allow(&audio, SYS_recvmsg));
    assert!(has_any_allow(&audio, SYS_sendmsg));
    assert!(has_any_allow(&audio, SYS_shutdown));
    for forbidden in [
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
        SYS_execve,
        SYS_execveat,
        SYS_ptrace,
        SYS_mount,
        SYS_unshare,
    ] {
        assert!(!has_any_allow(&audio, forbidden), "kosm_audio_helper must not allow {forbidden}");
    }
}

#[test]
fn fs_supervisor_and_swtpm_filters_enforce_least_privilege_boundaries() {
    let fs_ro = kosm_fs_supervisor(false);
    let fs_rw = kosm_fs_supervisor(true);
    assert!(!has_any_allow(&fs_ro, SYS_fsetxattr), "read-only kosm_fs_supervisor must omit fsetxattr");
    assert!(!has_any_allow(&fs_ro, SYS_fremovexattr), "read-only kosm_fs_supervisor must omit fremovexattr");
    assert!(has_any_allow(&fs_ro, SYS_fgetxattr));
    assert!(has_any_allow(&fs_ro, SYS_flistxattr));
    assert!(has_any_allow(&fs_rw, SYS_fsetxattr), "writable kosm_fs_supervisor must allow fsetxattr");
    assert!(has_any_allow(&fs_rw, SYS_fremovexattr), "writable kosm_fs_supervisor must allow fremovexattr");

    let fs = fs_ro;
    assert_eq!(fs.otherwise, Action::Fail(EPERM));
    assert!(seccomp::ready(&fs).is_ok());
    assert!(!has_unconditional_allow(&fs, SYS_ioctl));
    assert!(!has_unconditional_allow(&fs, SYS_prctl));
    assert!(!has_unconditional_allow(&fs, SYS_clone));
    assert!(!has_unconditional_allow(&fs, SYS_prlimit64));
    assert!(!has_any_allow(&fs, SYS_clone3));
    assert!(fs.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));
    assert!(fs.rules.contains(&Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow)));

    // Required capabilities for fs-supervisor + guesthouse-fsd children.
    for required in [
        SYS_inotify_init1,
        SYS_inotify_add_watch,
        SYS_memfd_create,
        SYS_openat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_execve,
        SYS_execveat,
        SYS_wait4,
        #[cfg(target_arch = "x86_64")]
        SYS_epoll_wait,
        SYS_epoll_pwait,
        SYS_accept,
        SYS_accept4,
        SYS_getsockopt,
        SYS_setsockopt,
        SYS_recvmsg,
        SYS_sendmsg,
        SYS_shutdown,
    ] {
        assert!(has_any_allow(&fs, required), "kosm_fs_supervisor must allow {required}");
    }

    // Only `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` is allowed (for Rust `Command::spawn`);
    // `socket`, `bind`, `listen`, and `connect` are strictly forbidden.
    assert!(!has_any_allow(&fs, SYS_socket));
    assert!(!has_any_allow(&fs, SYS_bind));
    assert!(!has_any_allow(&fs, SYS_listen));
    assert!(!has_any_allow(&fs, SYS_connect));
    let fs_socketpair_rules: Vec<&Rule> = fs.rules.iter().filter(|r| r.call == SYS_socketpair).collect();
    assert_eq!(
        fs_socketpair_rules,
        vec![&Rule::when(SYS_socketpair, Condition::All(UNIX_SEQPACKET_PAIR), Action::Allow)]
    );

    // `ioctl` MUST strictly allow only FIONBIO, FIOCLEX, FIONREAD, TCGETS (blocking GPU & KVM ioctls).
    let fs_ioctl_rules: Vec<&Rule> = fs.rules.iter().filter(|r| r.call == SYS_ioctl).collect();
    assert_eq!(fs_ioctl_rules.len(), 4);
    assert!(fs_ioctl_rules.iter().all(|r| matches!(
        r.when,
        Some(Condition::Equals(1, v))
            if v == FIONBIO as u32
                || v == FIOCLEX as u32
                || v == FIONREAD as u32
                || v == TCGETS as u32
    )));

    // Strictly blocked privileged/escape syscalls and Landlock-bypassing metadata mutations.
    for forbidden in [
        #[cfg(target_arch = "x86_64")]
        SYS_chmod,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        SYS_utimensat,
        #[cfg(target_arch = "x86_64")]
        SYS_chown,
        SYS_fchownat,
        SYS_truncate,
        SYS_ptrace,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_io_uring_setup,
        SYS_io_uring_enter,
        SYS_io_uring_register,
        SYS_unshare,
        SYS_setns,
        SYS_mount,
        SYS_umount2,
        SYS_pivot_root,
        SYS_bpf,
        SYS_perf_event_open,
        SYS_userfaultfd,
        SYS_kexec_load,
        SYS_KEXEC_FILE_LOAD,
        SYS_init_module,
        SYS_finit_module,
        SYS_delete_module,
        SYS_reboot,
    ] {
        assert!(!has_any_allow(&fs, forbidden), "kosm_fs_supervisor must not allow {forbidden}");
    }

    // `kosm_swtpm()` allow-list invariants.
    let tpm = kosm_swtpm();
    assert_eq!(tpm.otherwise, Action::Fail(EPERM));
    assert!(!has_unconditional_allow(&tpm, SYS_socket));
    assert!(!has_unconditional_allow(&tpm, SYS_ioctl));
    assert!(!has_unconditional_allow(&tpm, SYS_prctl));
    assert!(!has_unconditional_allow(&tpm, SYS_clone));
    assert!(!has_unconditional_allow(&tpm, SYS_prlimit64));
    assert!(!has_unconditional_allow(&tpm, SYS_tgkill));
    assert!(tpm.rules.contains(&Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow)));
    assert!(tpm.rules.contains(&Rule::when(
        SYS_tgkill,
        Condition::Equals(0, std::process::id()),
        Action::Allow,
    )));
    assert_eq!(
        tpm.rules.iter().filter(|r| r.call == SYS_socket).collect::<Vec<_>>(),
        vec![&Rule::when(SYS_socket, Condition::All(UNIX_STREAM_SOCKET), Action::Allow)]
    );
    for required in [
        SYS_execve,
        SYS_bind,
        SYS_listen,
        SYS_accept,
        SYS_accept4,
        SYS_fchmod,
        #[cfg(target_arch = "x86_64")]
        SYS_select,
        SYS_pselect6,
    ] {
        assert!(has_any_allow(&tpm, required), "kosm_swtpm must allow {required}");
    }
    for forbidden in [
        SYS_connect,
        #[cfg(target_arch = "x86_64")]
        SYS_chmod,
        SYS_fchmodat,
        SYS_FCHMODAT2,
        SYS_utimensat,
        #[cfg(target_arch = "x86_64")]
        SYS_chown,
        SYS_fchownat,
        SYS_truncate,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_kill,
        SYS_ptrace,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_io_uring_setup,
        SYS_io_uring_enter,
        SYS_io_uring_register,
        SYS_unshare,
        SYS_setns,
        SYS_mount,
        SYS_umount2,
        SYS_pivot_root,
        SYS_bpf,
        SYS_shmget,
        SYS_shmat,
        SYS_kexec_load,
        SYS_init_module,
        SYS_finit_module,
        SYS_reboot,
    ] {
        assert!(!has_any_allow(&tpm, forbidden), "kosm_swtpm must not allow {forbidden}");
    }
}
