// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-virgl-worker`: VirGL and Venus on the host's driver, and the software renderer.

use super::{
    DMABUF_IOCTL_TYPE_VALUE, DRM_IOCTL_TYPE_VALUE, EVENTS_TIMERS, GPU_WORKER_EXEC_PRCTL_OPTIONS,
    KVM_IOCTL_TYPE_MASK, MEMORY_BASE, MEMORY_EXEC, NAMESPACE_FLAGS, PREOPENED_SOCKET_OPS, THREAD_CLONE,
    THREADS_SIGNALS, UNIX_SEQPACKET_PAIR, UNIX_STREAM_PAIR, push_fcntl_refusals, push_thread_and_prctl_rules,
    push_wx_memory_rules,
};
use crate::filters::{SYS_GETRLIMIT, SYS_RENAMEAT, all};
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// `prctl` options permitted for `virgl_worker(false)` (`Mode::Native` / `Mode::Auto` without
/// subprocess `execve`, preserving Mesa/glibc `PR_SET_VMA` and timer-slack controls).
const VIRGL_WORKER_NATIVE_PRCTL_OPTIONS: [c_int; 8] = [
    PR_GET_NO_NEW_PRIVS,
    PR_SET_NAME,
    PR_GET_NAME,
    PR_GET_SECCOMP,
    PR_SET_TIMERSLACK,
    PR_GET_TIMERSLACK,
    PR_GET_DUMPABLE,
    PR_SET_VMA,
];

/// Descriptor-only I/O for `guesthouse-virgl-worker --mode software` (zero path-taking syscalls).
const VIRGL_WORKER_SOFTWARE_FD_IO: &[c_long] = &[
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
    SYS_pread64,
    SYS_pwrite64,
    SYS_preadv,
    SYS_pwritev,
    SYS_lseek,
    SYS_fstat,
    SYS_fstatfs,
    SYS_ftruncate,
    SYS_fallocate,
    SYS_fcntl,
    SYS_close,
    SYS_dup,
    #[cfg(target_arch = "x86_64")]
    SYS_dup2,
    SYS_dup3,
    #[cfg(target_arch = "x86_64")]
    SYS_pipe,
    SYS_pipe2,
    SYS_memfd_create,
];

/// Landlock-confined file and descriptor I/O for `guesthouse-virgl-worker` (`libvirglrenderer` +
/// Mesa Vulkan/EGL drivers + atomic shader cache writes strictly inside `<run>/cache`).
///
/// Explicitly omits path-based metadata mutations (`chmod`, `fchmod`, `fchmodat`, `fchmodat2`,
/// `chown*`, `utimensat`, `truncate`, `setxattr`), links/symlinks (`symlink*`, `link*`), and
/// mount/root changes (`mount`, `umount2`, `chroot`, `pivot_root`).
const VIRGL_WORKER_FILES: &[c_long] = &[
    SYS_openat,
    #[cfg(target_arch = "x86_64")]
    SYS_open,
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
    SYS_pread64,
    SYS_pwrite64,
    SYS_preadv,
    SYS_pwritev,
    SYS_fstat,
    #[cfg(target_arch = "x86_64")]
    SYS_stat,
    #[cfg(target_arch = "x86_64")]
    SYS_lstat,
    SYS_newfstatat,
    SYS_statx,
    SYS_statfs,
    SYS_fstatfs,
    #[cfg(target_arch = "x86_64")]
    SYS_readlink,
    SYS_readlinkat,
    #[cfg(target_arch = "x86_64")]
    SYS_access,
    SYS_faccessat,
    SYS_faccessat2,
    SYS_getdents64,
    SYS_getcwd,
    SYS_close,
    SYS_close_range,
    SYS_dup,
    #[cfg(target_arch = "x86_64")]
    SYS_dup2,
    SYS_dup3,
    #[cfg(target_arch = "x86_64")]
    SYS_pipe,
    SYS_pipe2,
    SYS_memfd_create,
    SYS_ftruncate,
    SYS_fallocate,
    SYS_fsync,
    SYS_fdatasync,
    SYS_lseek,
    SYS_fcntl,
    SYS_flock,
    SYS_msync,
    #[cfg(target_arch = "x86_64")]
    SYS_unlink,
    SYS_unlinkat,
    #[cfg(target_arch = "x86_64")]
    SYS_mkdir,
    SYS_mkdirat,
    #[cfg(target_arch = "x86_64")]
    SYS_rename,
    SYS_RENAMEAT,
    SYS_renameat2,
];

/// System/scheduler queries, thread placement and TLS startup used by Mesa/LLVM/libdrm in both
/// `virgl_worker(false)` (DRM native) and `virgl_worker(true)` (Venus).
const VIRGL_WORKER_SYS_INFO: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_arch_prctl,
    SYS_set_tid_address,
    SYS_getppid,
    SYS_getresuid,
    SYS_getresgid,
    SYS_getgroups,
    SYS_GETRLIMIT,
    SYS_uname,
    SYS_sysinfo,
    SYS_getrusage,
    SYS_sched_getparam,
    SYS_sched_getscheduler,
    SYS_getpriority,
    SYS_get_mempolicy,
    SYS_sched_get_priority_max,
    SYS_sched_get_priority_min,
    // Mesa puts its threads on CPUs by their numbers, which a filter can't tell from another process's.
    SYS_sched_setaffinity,
];

/// `kill(pid, SIGKILL)` for one process: a negative `pid` would name a group, or every process, and
/// zero the caller's own group.
const KILL_ONE_PROCESS: &[Condition] =
    &[Condition::HasNone(0, 1 << 31), Condition::HasAny(0, !(1 << 31)), Condition::Equals(1, SIGKILL as u32)];

/// Subprocess spawn/reap and unpinned `SYS_tgkill` permitted ONLY for `virgl_worker(true)`
/// (`Mode::Venus` launching Landlock-confined `virgl_render_server`, relying on Landlock ABI >= 6
/// `LANDLOCK_SCOPE_SIGNAL` so the child can signal its own threads / `abort()` without `EPERM`).
const VIRGL_WORKER_EXEC_PROCESS: &[c_long] = &[
    SYS_execve,
    #[cfg(target_arch = "x86_64")]
    SYS_fork,
    #[cfg(target_arch = "x86_64")]
    SYS_vfork,
    SYS_wait4,
    SYS_waitid,
    SYS_tgkill,
];

/// Strict fail-closed (`EPERM`) allow-list seccomp-BPF filter for out-of-process
/// `guesthouse-virgl-worker`.
///
/// Permits `ioctl` exclusively for DRM (`'d'`=`0x64`), DMA-BUF (`'b'`=`0x62`), `FIONBIO`, and
/// `FIOCLEX`; Landlock-confined file I/O (including atomic shader cache
/// `mkdirat`/`renameat`/`renameat2`/`unlinkat` strictly confined by Landlock to `<run>/cache`);
/// pre-bound `AF_UNIX` server socket ops; events/timers; self-only `prlimit64(pid == 0)`; and
/// restricted `prctl`.
///
/// When `allow_exec == false` (`Mode::Native` / `Mode::Auto`), must be constructed inside the
/// `guesthouse-virgl-worker` process because `SYS_tgkill` pins `tgid` to `std::process::id()`.
/// Enforces thread-only `clone` (`CLONE_THREAD`, no namespace flags; `clone3 -> ENOSYS`) and
/// strictly omits `execve`, `fork`, `vfork`, `wait4`, `waitid`, and `socketpair`.
///
/// When `allow_exec == true` (`Mode::Venus` launching `virgl_render_server`), additionally permits
/// `socketpair(AF_UNIX, SOCK_STREAM|SOCK_SEQPACKET, 0)`, `execve`/`fork`/`vfork`/`wait4`/`waitid`,
/// a new `signalfd4`, `kill(pid, SIGKILL)`, non-namespace `clone`, and unpinned `SYS_tgkill`
/// (relying on Landlock ABI >= 6 `LANDLOCK_SCOPE_SIGNAL` so forked `virgl_render_server` can signal
/// its own threads / `abort()` without `EPERM`).
///
/// `MEMORY_EXEC` (`mmap`/`mprotect` allowing `PROT_EXEC`) is intentionally permitted inside this
/// isolated worker because `dlopen("libvirglrenderer.so.1")` and Mesa's RADV/ANV Vulkan/EGL
/// drivers (LLVM/ACO shader JIT compilation) require executable mappings, while `guesthouse-vmm`
/// itself retains strict W^X (`PROT_EXEC == 0`) with zero GPU drivers or devices.
///
/// Strictly denies KVM (`0xAE`), NVIDIA RM (`'F'`=`0x46`), NVIDIA UVM, `usbfs` (`'U'`=`0x55`),
/// `TIOCSTI`, `TUNSETIFF` (`'T'`), all `socket`/`connect`/`bind`/`listen` calls (`AF_INET`,
/// `AF_INET6`, `AF_NETLINK`, `AF_PACKET`, `AF_UNIX`), `socketpair(SOCK_DGRAM)`, path-based
/// metadata mutations (`chmod`/`chown`/`utimensat`/`truncate`), `mount`/`chroot`/`pivot_root`,
/// `ptrace`, `bpf`, `kexec*`, `unshare`/`setns`, and `io_uring_*` with `EPERM`.
pub fn virgl_worker(allow_exec: bool) -> Filter {
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Masked(1, KVM_IOCTL_TYPE_MASK, DRM_IOCTL_TYPE_VALUE), Action::Allow),
        Rule::when(
            SYS_ioctl,
            Condition::Masked(1, KVM_IOCTL_TYPE_MASK, DMABUF_IOCTL_TYPE_VALUE),
            Action::Allow,
        ),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ];

    // Refuse `fcntl` async signal-owner steering ahead of `SYS_fcntl` in `VIRGL_WORKER_FILES`.
    push_fcntl_refusals(&mut rules);

    if allow_exec {
        // Venus `virgl_render_server` IPC uses `socketpair(AF_UNIX, SOCK_STREAM | SOCK_SEQPACKET, 0)`.
        // Never `SOCK_DGRAM`, and never `socket`/`connect`/`bind`/`listen` (headless render-node mode).
        rules.push(Rule::when(SYS_socketpair, Condition::All(UNIX_STREAM_PAIR), Action::Allow));
        rules.push(Rule::when(SYS_socketpair, Condition::All(UNIX_SEQPACKET_PAIR), Action::Allow));
        // `virgl_render_server` learns of its workers' end from a `signalfd`, and won't start without
        // one. It only makes new ones (`fd == -1`).
        rules.push(Rule::when(SYS_signalfd4, Condition::Equals(0, u32::MAX), Action::Allow));
        // virglrenderer ends its render server this way and then waits for it, for good if the signal
        // was refused. Landlock keeps the signal within this worker and what it started.
        rules.push(Rule::when(SYS_kill, Condition::All(KILL_ONE_PROCESS), Action::Allow));
    }

    for calls in [
        VIRGL_WORKER_FILES,
        PREOPENED_SOCKET_OPS,
        EVENTS_TIMERS,
        MEMORY_BASE,
        MEMORY_EXEC,
        THREADS_SIGNALS,
        VIRGL_WORKER_SYS_INFO,
    ] {
        rules.extend(all(calls, Action::Allow));
    }
    if allow_exec {
        rules.extend(all(VIRGL_WORKER_EXEC_PROCESS, Action::Allow));
    }

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    if allow_exec {
        // Permit threads and Venus `virgl_render_server` child fork without namespace creation;
        // `clone3` returns `ENOSYS` so glibc falls back to `clone`.
        rules.push(Rule::when(SYS_clone, Condition::HasNone(0, NAMESPACE_FLAGS as u32), Action::Allow));
        rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
        rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));

        rules.extend(
            GPU_WORKER_EXEC_PRCTL_OPTIONS
                .iter()
                .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
        );
    } else {
        // Native / Auto mode: thread-only `clone`, self-pinned `tgkill`, and non-exec `prctl`.
        rules.push(Rule::when(SYS_clone, Condition::All(THREAD_CLONE), Action::Allow));
        rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
        rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));
        rules.push(Rule::when(SYS_tgkill, Condition::Equals(0, std::process::id()), Action::Allow));

        rules.extend(
            VIRGL_WORKER_NATIVE_PRCTL_OPTIONS
                .iter()
                .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
        );
    }

    Filter { rules, otherwise: Action::Fail(EPERM) }
}

/// Strict fail-closed (`EPERM`), strict W^X (`PROT_EXEC == 0`) allow-list seccomp-BPF filter for
/// `guesthouse-virgl-worker` in `--mode software` (no GPU render node, no `libvirglrenderer`
/// `dlopen`, no shader cache, and no `virgl_render_server` subprocess).
///
/// Must be constructed inside the `guesthouse-virgl-worker` process (its `tgkill` rule pins `tgid`
/// to `std::process::id()`). Permits descriptor-only I/O (`memfd_create`, `ftruncate`,
/// `fallocate`, safe `fcntl`), pre-opened socket ops, events/timers, W^X memory ops, thread-only
/// `clone` without namespaces (`clone3 -> ENOSYS`), self-only `prlimit64(pid == 0)` and `tgkill`,
/// `ioctl` strictly limited to `FIONBIO`/`FIOCLEX`, and safe `prctl` options.
///
/// Strictly forbids ALL GPU and KVM ioctls (DRM `'d'`, DMA-BUF `'b'`, NVIDIA `'F'`, UVM, KVM
/// `0xAE`), `PROT_EXEC` mappings, `execve`/`execveat`, `fork`/`vfork`, `socket`/`socketpair`/
/// `connect`/`bind`/`listen`, `open`/`openat`/`openat2`, `mkdir*`/`unlink*`/`rename*`, `kill`,
/// `ptrace`, `bpf`, `mount`/`unshare`/`setns`, and `io_uring_*` with `EPERM`.
pub fn virgl_worker_software() -> Filter {
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    for calls in [VIRGL_WORKER_SOFTWARE_FD_IO, PREOPENED_SOCKET_OPS, EVENTS_TIMERS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }

    push_wx_memory_rules(&mut rules);

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
