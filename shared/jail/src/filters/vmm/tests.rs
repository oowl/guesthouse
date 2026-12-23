// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the filters let through, checked rule by rule.

mod helpers;
mod nvfwd;
mod usb;
mod virgl;

use super::super::{SYS_FCHMODAT2, SYS_KEXEC_FILE_LOAD, SYS_RENAMEAT};
use super::net_audio::NET_HELPER_INET_SOCKETS;
use super::nvfwd::{
    NVFWD_SENSORD_PRCTL_OPTIONS, NVFWD_UVM_IOCTLS, UVM_DEINITIALIZE_IOCTL, UVM_INITIALIZE_IOCTL,
    UVM_IS_8_SUPPORTED_IOCTL,
};
use super::usbfs::*;
use super::*;
use crate::seccomp;

fn assert_no_duplicate_unconditional_syscalls(filter: &Filter, name: &str) {
    let mut unconditional: Vec<c_long> =
        filter.rules.iter().filter(|rule| rule.when.is_none()).map(|rule| rule.call).collect();
    let count = unconditional.len();
    unconditional.sort_unstable();
    unconditional.dedup();
    assert_eq!(unconditional.len(), count, "{name} has duplicate unconditional syscall rules");
}

fn has_any_allow(filter: &Filter, call: c_long) -> bool {
    filter.rules.iter().any(|rule| rule.call == call && rule.action == Action::Allow)
}

fn has_unconditional_allow(filter: &Filter, call: c_long) -> bool {
    filter.rules.iter().any(|rule| rule.call == call && rule.when.is_none() && rule.action == Action::Allow)
}

fn assert_wx_memory_rules(filter: &Filter, name: &str) {
    let expected_cond = Some(Condition::Masked(2, PROT_EXEC as u32, 0));
    for call in [SYS_mmap, SYS_mprotect] {
        assert!(!has_unconditional_allow(filter, call), "{name} must not unconditionally allow {call}");
        let rules: Vec<&Rule> = filter.rules.iter().filter(|r| r.call == call).collect();
        assert_eq!(
            rules,
            vec![&Rule { call, when: expected_cond, action: Action::Allow }],
            "{name} must guard {call} with PROT_EXEC == 0"
        );
    }
}

#[test]
fn no_duplicate_unconditional_syscalls() {
    assert_no_duplicate_unconditional_syscalls(&vmm_strict(), "vmm_strict");
    assert_no_duplicate_unconditional_syscalls(&vmm_strict_with_drives(), "vmm_strict_with_drives");
    assert_no_duplicate_unconditional_syscalls(&kosm_net_helper(), "kosm_net_helper");
    assert_no_duplicate_unconditional_syscalls(&kosm_net_helper_bridged(), "kosm_net_helper_bridged");
    assert_no_duplicate_unconditional_syscalls(
        &kosm_net_helper_with_guestfwd(),
        "kosm_net_helper_with_guestfwd",
    );
    assert_no_duplicate_unconditional_syscalls(&kosm_audio_helper(), "kosm_audio_helper");
    assert_no_duplicate_unconditional_syscalls(&kosm_usb_helper(), "kosm_usb_helper");
    assert_no_duplicate_unconditional_syscalls(&kosm_fs_supervisor(false), "kosm_fs_supervisor(false)");
    assert_no_duplicate_unconditional_syscalls(&kosm_fs_supervisor(true), "kosm_fs_supervisor(true)");
    assert_no_duplicate_unconditional_syscalls(&kosm_swtpm(), "kosm_swtpm");
    assert_no_duplicate_unconditional_syscalls(&nvfwd_worker(false), "nvfwd_worker(false)");
    assert_no_duplicate_unconditional_syscalls(&nvfwd_worker(true), "nvfwd_worker(true)");
    assert_no_duplicate_unconditional_syscalls(&nvfwd_sensord(), "nvfwd_sensord");
    assert_no_duplicate_unconditional_syscalls(&virgl_worker(false), "virgl_worker(false)");
    assert_no_duplicate_unconditional_syscalls(&virgl_worker(true), "virgl_worker(true)");
    assert_no_duplicate_unconditional_syscalls(&virgl_worker_software(), "virgl_worker_software");
}

#[test]
fn all_vmm_and_helper_filters_compile_to_valid_bpf() {
    assert!(seccomp::ready(&vmm_strict()).is_ok(), "vmm_strict BPF compilation failed");
    assert!(
        seccomp::ready(&vmm_strict_with_drives()).is_ok(),
        "vmm_strict_with_drives BPF compilation failed"
    );
    assert!(seccomp::ready(&kosm_net_helper()).is_ok(), "kosm_net_helper BPF compilation failed");
    assert!(
        seccomp::ready(&kosm_net_helper_bridged()).is_ok(),
        "kosm_net_helper_bridged BPF compilation failed"
    );
    assert!(
        seccomp::ready(&kosm_net_helper_with_guestfwd()).is_ok(),
        "kosm_net_helper_with_guestfwd BPF compilation failed"
    );
    assert!(seccomp::ready(&kosm_audio_helper()).is_ok(), "kosm_audio_helper BPF compilation failed");
    assert!(seccomp::ready(&kosm_usb_helper()).is_ok(), "kosm_usb_helper BPF compilation failed");
    assert!(
        seccomp::ready(&kosm_fs_supervisor(false)).is_ok(),
        "kosm_fs_supervisor(false) BPF compilation failed"
    );
    assert!(
        seccomp::ready(&kosm_fs_supervisor(true)).is_ok(),
        "kosm_fs_supervisor(true) BPF compilation failed"
    );
    assert!(seccomp::ready(&kosm_swtpm()).is_ok(), "kosm_swtpm BPF compilation failed");
    assert!(seccomp::ready(&nvfwd_worker(false)).is_ok(), "nvfwd_worker(false) BPF compilation failed");
    assert!(seccomp::ready(&nvfwd_worker(true)).is_ok(), "nvfwd_worker(true) BPF compilation failed");
    assert!(seccomp::ready(&nvfwd_sensord()).is_ok(), "nvfwd_sensord BPF compilation failed");
    assert!(seccomp::ready(&virgl_worker(false)).is_ok(), "virgl_worker(false) BPF compilation failed");
    assert!(seccomp::ready(&virgl_worker(true)).is_ok(), "virgl_worker(true) BPF compilation failed");
    assert!(seccomp::ready(&virgl_worker_software()).is_ok(), "virgl_worker_software BPF compilation failed");
}

#[test]
fn vmm_strict_defaults_to_eperm_and_omits_forbidden_syscalls() {
    let filter = vmm_strict();
    assert_eq!(filter.otherwise, Action::Fail(EPERM));
    assert_wx_memory_rules(&filter, "vmm_strict");

    // Pre-allocated restricted io_uring rings use `io_uring_enter` only; `memfd_create` is
    // permitted for guest `etc/ramfb` frame rings.
    assert!(has_unconditional_allow(&filter, SYS_io_uring_enter));
    assert!(has_unconditional_allow(&filter, SYS_memfd_create));

    for call in [
        SYS_io_uring_setup,
        SYS_io_uring_register,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
        #[cfg(target_arch = "x86_64")]
        SYS_creat,
        #[cfg(target_arch = "x86_64")]
        SYS_stat,
        #[cfg(target_arch = "x86_64")]
        SYS_lstat,
        SYS_newfstatat,
        SYS_statx,
        #[cfg(target_arch = "x86_64")]
        SYS_access,
        SYS_faccessat,
        SYS_faccessat2,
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
        SYS_symlink,
        SYS_symlinkat,
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        SYS_execve,
        SYS_execveat,
        #[cfg(target_arch = "x86_64")]
        SYS_fork,
        #[cfg(target_arch = "x86_64")]
        SYS_vfork,
        SYS_ptrace,
        SYS_process_vm_readv,
        SYS_process_vm_writev,
        SYS_mount,
        SYS_umount2,
        SYS_unshare,
        SYS_setns,
        SYS_bpf,
        SYS_perf_event_open,
        SYS_userfaultfd,
        SYS_kexec_load,
        SYS_init_module,
        SYS_finit_module,
    ] {
        assert!(!has_any_allow(&filter, call), "vmm_strict must not allow syscall {call}");
    }
}

#[test]
fn vmm_strict_restricts_ioctl_prctl_clone_and_tgkill() {
    let filter = vmm_strict();

    // `ioctl` must NEVER be unconditionally allowed — only KVM type 0xAE, FIONBIO, FIOCLEX.
    assert!(!has_unconditional_allow(&filter, SYS_ioctl), "SYS_ioctl must not be unconditionally allowed");
    let ioctl_rules: Vec<&Rule> = filter.rules.iter().filter(|r| r.call == SYS_ioctl).collect();
    assert_eq!(ioctl_rules.len(), 3);
    assert_eq!(
        ioctl_rules[0],
        &Rule::when(
            SYS_ioctl,
            Condition::Masked(1, KVM_IOCTL_TYPE_MASK, KVM_IOCTL_TYPE_VALUE),
            Action::Allow,
        )
    );
    assert!(ioctl_rules.contains(&&Rule::when(
        SYS_ioctl,
        Condition::Equals(1, FIONBIO as u32),
        Action::Allow,
    )));
    assert!(ioctl_rules.contains(&&Rule::when(
        SYS_ioctl,
        Condition::Equals(1, FIOCLEX as u32),
        Action::Allow,
    )));

    // `prctl` must NEVER be unconditionally allowed — only explicit safe options.
    assert!(!has_unconditional_allow(&filter, SYS_prctl), "SYS_prctl must not be unconditionally allowed");
    let prctl_rules: Vec<&Rule> = filter.rules.iter().filter(|r| r.call == SYS_prctl).collect();
    assert!(prctl_rules.contains(&&Rule::when(
        SYS_prctl,
        Condition::Equals(0, PR_GET_NO_NEW_PRIVS as u32),
        Action::Allow,
    )));
    assert!(prctl_rules.contains(&&Rule::when(
        SYS_prctl,
        Condition::Equals(0, PR_SET_NAME as u32),
        Action::Allow,
    )));
    assert!(prctl_rules.iter().all(|r| r.when.is_some()));

    // `clone` is thread-only without namespaces (including CLONE_NEWTIME); `clone3` returns ENOSYS.
    assert_ne!(NAMESPACE_FLAGS & CLONE_NEWTIME, 0, "NAMESPACE_FLAGS must include CLONE_NEWTIME");
    assert!(!has_unconditional_allow(&filter, SYS_clone));
    assert!(!has_any_allow(&filter, SYS_clone3));
    assert!(filter.rules.contains(&Rule::always(SYS_clone3, Action::Fail(ENOSYS))));

    // `tgkill` is pinned to the current PID.
    assert!(!has_unconditional_allow(&filter, SYS_tgkill));
    assert!(filter.rules.contains(&Rule::when(
        SYS_tgkill,
        Condition::Equals(0, std::process::id()),
        Action::Allow,
    )));
}

fn condition_matches(cond: Condition, args: [u64; 6]) -> bool {
    match cond {
        Condition::Equals(arg, val) => (args[arg as usize] as u32) == val,
        Condition::UpperEquals(arg, val) => (args[arg as usize] >> 32) as u32 == val,
        Condition::HasAll(arg, mask) => ((args[arg as usize] as u32) & mask) == mask,
        Condition::HasAny(arg, mask) => ((args[arg as usize] as u32) & mask) != 0,
        Condition::HasNone(arg, mask) => ((args[arg as usize] as u32) & mask) == 0,
        Condition::Masked(arg, mask, val) => ((args[arg as usize] as u32) & mask) == val,
        Condition::All(conds) => conds.iter().all(|&c| condition_matches(c, args)),
    }
}

fn eval_filter(filter: &Filter, call: c_long, args: [u64; 6]) -> Action {
    for rule in &filter.rules {
        if rule.call == call && rule.when.is_none_or(|c| condition_matches(c, args)) {
            return rule.action;
        }
    }
    filter.otherwise
}

#[test]
fn only_the_graphics_driver_places_threads_by_their_number() {
    let on = |filter: &Filter, thread| eval_filter(filter, SYS_sched_setaffinity, [thread, 128, 0, 0, 0, 0]);
    for filter in [vmm_strict(), vmm_strict_with_drives()] {
        assert_eq!(on(&filter, 0), Action::Allow, "a vCPU's thread places itself");
        assert_eq!(on(&filter, 1), Action::Fail(EPERM), "and no other");
    }
    for filter in [
        kosm_net_helper(),
        kosm_net_helper_with_guestfwd(),
        kosm_net_helper_bridged(),
        kosm_audio_helper(),
        kosm_usb_helper(),
        kosm_fs_supervisor(true),
        kosm_swtpm(),
        nvfwd_worker(false),
        nvfwd_worker(true),
        nvfwd_sensord(),
        virgl_worker_software(),
    ] {
        assert_eq!(on(&filter, 0), Action::Fail(EPERM));
        assert_eq!(on(&filter, 1), Action::Fail(EPERM));
    }
    assert_eq!(on(&virgl_worker(false), 1), Action::Allow);
}

#[test]
fn drives_add_the_one_discard_ioctl_and_nothing_else() {
    let (plain, drives) = (vmm_strict(), vmm_strict_with_drives());
    assert_eq!(drives.otherwise, plain.otherwise);
    assert_eq!(drives.rules[..plain.rules.len()], plain.rules[..]);
    assert_eq!(drives.rules.len(), plain.rules.len() + 1);
    let block = |filter: &Filter, request: u64| eval_filter(filter, SYS_ioctl, [5, request, 0, 0, 0, 0]);
    assert_eq!(block(&drives, 0x1277), Action::Allow);
    assert_eq!(block(&plain, 0x1277), Action::Fail(EPERM));
    // BLKROSET, BLKRRPART, BLKFLSBUF, BLKSECDISCARD, BLKZEROOUT and BLKPG stay shut, and so do the
    // sizes, which are asked before confinement.
    for other in [0x125d, 0x125f, 0x1261, 0x127d, 0x127f, 0x1269, 0x1268, 0x127b, 0x8008_1272] {
        assert_eq!(block(&drives, other), Action::Fail(EPERM), "{other:#x}");
    }
}

#[test]
fn vmm_strict_wave3_hyperv_vmbus_gpupv_syscalls_and_gpu_denials() {
    let filter = vmm_strict();
    assert!(seccomp::ready(&filter).is_ok(), "vmm_strict BPF compilation failed");

    // 1. KVM Hyper-V / VMBus ioctls (`0xAE` type) are allowed:
    //    - `KVM_HYPERV_EVENTFD` = `_IOW(0xAE, 0xbd, struct kvm_hyperv_eventfd [24B])`
    //    - `KVM_SET_GSI_ROUTING` = `_IOW(0xAE, 0x6a, struct kvm_irq_routing [8B])`
    //    - `KVM_IRQFD` = `_IOW(0xAE, 0x76, struct kvm_irqfd [32B])`
    //    - `KVM_ENABLE_CAP` = `_IOW(0xAE, 0xa3, struct kvm_enable_cap [104B])`
    //    - `KVM_GET_SUPPORTED_HV_CPUID` = `_IOWR(0xAE, 0xc1, struct kvm_cpuid2 [8B])`
    let kvm_hyperv_eventfd: u64 = _IOW::<[u8; 24]>(0xAE, 0xbd);
    let kvm_set_gsi_routing: u64 = _IOW::<[u8; 8]>(0xAE, 0x6a);
    let kvm_irqfd: u64 = _IOW::<[u8; 32]>(0xAE, 0x76);
    let kvm_enable_cap: u64 = _IOW::<[u8; 104]>(0xAE, 0xa3);
    let kvm_get_supported_hv_cpuid: u64 = _IOWR::<[u8; 8]>(0xAE, 0xc1);
    for cmd in
        [kvm_hyperv_eventfd, kvm_set_gsi_routing, kvm_irqfd, kvm_enable_cap, kvm_get_supported_hv_cpuid]
    {
        assert_eq!(
            eval_filter(&filter, SYS_ioctl, [5, cmd, 0, 0, 0, 0]),
            Action::Allow,
            "vmm_strict must allow KVM Hyper-V ioctl {cmd:#x}"
        );
    }

    // GPU, TTY, and usbfs ioctls MUST remain denied with EPERM.
    for blocked_cmd in [
        0xc040_6400u64, // DRM_IOCTL_VERSION ('d')
        0xc020_462au64, // NVIDIA RM ioctl ('F')
        TIOCSTI,
        u64::from(USBDEVFS_BULK),
    ] {
        assert_eq!(
            eval_filter(&filter, SYS_ioctl, [5, blocked_cmd, 0, 0, 0, 0]),
            Action::Fail(EPERM),
            "vmm_strict must deny non-KVM ioctl {blocked_cmd:#x}"
        );
    }

    // 2. GPU-PV DMA-BUF / window `MAP_SHARED | MAP_FIXED` overlay is allowed with RW/RO
    //    protections and strictly denied whenever `PROT_EXEC` is requested.
    let rw_prot = (PROT_READ | PROT_WRITE) as u64;
    let rx_prot = (PROT_READ | PROT_EXEC) as u64;
    let rwx_prot = (PROT_READ | PROT_WRITE | PROT_EXEC) as u64;
    let map_fixed_shared = (MAP_SHARED | MAP_FIXED) as u64;
    assert_eq!(
        eval_filter(&filter, SYS_mmap, [0x7000_0000, 0x1000, rw_prot, map_fixed_shared, 12, 0]),
        Action::Allow,
        "vmm_strict must permit MAP_SHARED | MAP_FIXED with PROT_READ | PROT_WRITE"
    );
    for exec_prot in [rx_prot, rwx_prot] {
        assert_eq!(
            eval_filter(&filter, SYS_mmap, [0x7000_0000, 0x1000, exec_prot, map_fixed_shared, 12, 0]),
            Action::Fail(EPERM),
            "vmm_strict W^X must reject MAP_SHARED | MAP_FIXED with PROT_EXEC ({exec_prot:#x})"
        );
    }

    // 3. Pre-connected `recvmsg` / `sendmsg` (SCM_RIGHTS), FD-only `fstatfs` (for
    //    `DMA_BUF_MAGIC` validation), and dynamic `eventfd2` are allowed, while path-taking
    //    `statfs`, new sockets, binds/connects/listens, and path opens remain denied with EPERM.
    for allowed in [
        SYS_recvmsg,
        SYS_sendmsg,
        SYS_fstatfs,
        SYS_eventfd2,
        SYS_epoll_ctl,
        #[cfg(target_arch = "x86_64")]
        SYS_epoll_wait,
        SYS_epoll_pwait,
    ] {
        assert_eq!(
            eval_filter(&filter, allowed, [0; 6]),
            Action::Allow,
            "vmm_strict must allow syscall {allowed}"
        );
    }
    for denied in [
        SYS_statfs,
        SYS_socket,
        SYS_socketpair,
        SYS_connect,
        SYS_bind,
        SYS_listen,
        #[cfg(target_arch = "x86_64")]
        SYS_open,
        SYS_openat,
        SYS_openat2,
    ] {
        assert_eq!(
            eval_filter(&filter, denied, [0; 6]),
            Action::Fail(EPERM),
            "vmm_strict must deny syscall {denied}"
        );
    }
}

#[test]
fn vmm_strict_allows_arm64_kvm_ioctls_and_generic_syscalls() {
    let filter = vmm_strict();
    assert!(seccomp::ready(&filter).is_ok(), "vmm_strict BPF compilation failed");

    // All ARM64 KVM ioctls use KVMIO = 0xAE as `_IOC_TYPE` (bits 8..=15).
    let kvm_run: u64 = _IO(0xAE, 0x80);
    let kvm_get_one_reg: u64 = _IOW::<[u8; 16]>(0xAE, 0xab);
    let kvm_set_one_reg: u64 = _IOW::<[u8; 16]>(0xAE, 0xac);
    let kvm_arm_vcpu_init: u64 = _IOW::<[u8; 32]>(0xAE, 0xae);
    let kvm_arm_preferred_target: u64 = _IOR::<[u8; 32]>(0xAE, 0xaf);
    let kvm_arm_vcpu_finalize: u64 = _IOW::<c_int>(0xAE, 0xc2);
    let kvm_create_device: u64 = _IOWR::<[u8; 12]>(0xAE, 0xe0);
    let kvm_set_device_attr: u64 = _IOW::<[u8; 24]>(0xAE, 0xe1);
    let kvm_get_device_attr: u64 = _IOW::<[u8; 24]>(0xAE, 0xe2);
    let kvm_has_device_attr: u64 = _IOW::<[u8; 24]>(0xAE, 0xe3);
    let kvm_set_gsi_routing: u64 = _IOW::<[u8; 8]>(0xAE, 0x6a);
    let kvm_irq_line: u64 = _IOW::<[u8; 8]>(0xAE, 0x61);
    let kvm_signal_msi: u64 = _IOW::<[u8; 32]>(0xAE, 0xa5);
    let kvm_irqfd: u64 = _IOW::<[u8; 32]>(0xAE, 0x76);
    let kvm_ioeventfd: u64 = _IOW::<[u8; 64]>(0xAE, 0x79);
    let kvm_set_user_memory_region: u64 = _IOW::<[u8; 32]>(0xAE, 0x46);
    let kvm_set_user_memory_region2: u64 = _IOW::<[u8; 56]>(0xAE, 0x49);

    for cmd in [
        kvm_run,
        kvm_get_one_reg,
        kvm_set_one_reg,
        kvm_arm_vcpu_init,
        kvm_arm_preferred_target,
        kvm_arm_vcpu_finalize,
        kvm_create_device,
        kvm_set_device_attr,
        kvm_get_device_attr,
        kvm_has_device_attr,
        kvm_set_gsi_routing,
        kvm_irq_line,
        kvm_signal_msi,
        kvm_irqfd,
        kvm_ioeventfd,
        kvm_set_user_memory_region,
        kvm_set_user_memory_region2,
    ] {
        assert_eq!(
            eval_filter(&filter, SYS_ioctl, [5, cmd, 0, 0, 0, 0]),
            Action::Allow,
            "vmm_strict must allow ARM64 KVM ioctl {cmd:#x}"
        );
    }

    // Modern asm-generic polling and FD syscalls required on aarch64.
    for allowed in [SYS_epoll_pwait, SYS_epoll_pwait2, SYS_ppoll, SYS_dup3, SYS_pipe2] {
        assert_eq!(
            eval_filter(&filter, allowed, [0; 6]),
            Action::Allow,
            "vmm_strict must allow generic syscall {allowed}"
        );
    }
}
