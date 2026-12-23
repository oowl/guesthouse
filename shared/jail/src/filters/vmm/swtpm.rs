// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `swtpm-jail`, and the `swtpm` it becomes.

use super::{
    EVENTS_TIMERS, MEMORY_BASE, MEMORY_EXEC, THREAD_CLONE, THREADS_SIGNALS, UNIX_STREAM_PAIR,
    UNIX_STREAM_SOCKET, push_fcntl_refusals,
};
use crate::filters::{SYS_GETRLIMIT, SYS_RENAMEAT, all};
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// `prctl` options permitted for `swtpm-jail` and its `execv`'d `swtpm` image.
const SWTPM_PRCTL_OPTIONS: [c_int; 10] = [
    PR_SET_NO_NEW_PRIVS,
    PR_GET_NO_NEW_PRIVS,
    PR_SET_NAME,
    PR_GET_NAME,
    PR_GET_SECCOMP,
    PR_GET_PDEATHSIG,
    PR_SET_TIMERSLACK,
    PR_GET_TIMERSLACK,
    PR_GET_DUMPABLE,
    PR_SET_VMA,
];

/// Socket syscalls for `kosm_swtpm` (server-side `AF_UNIX` `SOCK_STREAM` bind/listen/accept +
/// control I/O — explicitly NO `SYS_connect`).
const SWTPM_SOCKET_OPS: &[c_long] = &[
    SYS_bind,
    SYS_listen,
    SYS_accept,
    SYS_accept4,
    SYS_shutdown,
    SYS_recvfrom,
    SYS_sendto,
    SYS_recvmsg,
    SYS_sendmsg,
    SYS_getsockopt,
    SYS_setsockopt,
    SYS_getsockname,
    SYS_getpeername,
];

/// Filesystem and descriptor syscalls for `swtpm-jail` and `swtpm` (Landlock-confined).
/// Allows descriptor-only `SYS_fchmod` on an already-opened FD, NEVER path-based `chmod`,
/// `fchmodat`, `fchmodat2`, or `utimensat`.
const SWTPM_FILES: &[c_long] = &[
    SYS_read,
    SYS_write,
    SYS_pread64,
    SYS_pwrite64,
    SYS_preadv,
    SYS_pwritev,
    SYS_readv,
    SYS_writev,
    SYS_lseek,
    #[cfg(target_arch = "x86_64")]
    SYS_open,
    SYS_openat,
    SYS_openat2,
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
    SYS_access,
    SYS_faccessat,
    SYS_faccessat2,
    SYS_getdents64,
    #[cfg(target_arch = "x86_64")]
    SYS_readlink,
    SYS_readlinkat,
    SYS_getcwd,
    SYS_chdir,
    SYS_fchdir,
    #[cfg(target_arch = "x86_64")]
    SYS_mkdir,
    SYS_mkdirat,
    #[cfg(target_arch = "x86_64")]
    SYS_rmdir,
    #[cfg(target_arch = "x86_64")]
    SYS_unlink,
    SYS_unlinkat,
    #[cfg(target_arch = "x86_64")]
    SYS_rename,
    SYS_RENAMEAT,
    SYS_renameat2,
    SYS_ftruncate,
    SYS_fallocate,
    SYS_fsync,
    SYS_fdatasync,
    SYS_fcntl,
    SYS_flock,
    SYS_fchmod,
    SYS_umask,
    SYS_msync,
    SYS_copy_file_range,
];

/// `select` / `pselect6` used by `swtpm`'s main event loop in addition to `EVENTS_TIMERS`.
const SWTPM_SELECT: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_select,
    SYS_pselect6,
];

/// Process startup (`execve` into `swtpm` + glibc TLS/read-only queries) without `fork`/`vfork`
/// or `kill`.
const SWTPM_PROCESS: &[c_long] = &[
    SYS_execve,
    #[cfg(target_arch = "x86_64")]
    SYS_arch_prctl,
    SYS_set_tid_address,
    SYS_getppid,
    SYS_getresuid,
    SYS_getresgid,
    SYS_getgroups,
    SYS_uname,
    SYS_sysinfo,
    SYS_GETRLIMIT,
    SYS_getrusage,
    SYS_times,
    SYS_sched_getparam,
    SYS_sched_getscheduler,
    SYS_getpriority,
    SYS_get_mempolicy,
    SYS_sched_get_priority_max,
    SYS_sched_get_priority_min,
];

/// How `swtpm` sets the mode of the control socket it has just bound; it exits if that fails.
///
/// Landlock doesn't confine a change of mode, so allowing the call would let it reach every file of
/// the user. The socket is private without it: `swtpm-jail` sets `umask(0o077)`, and the socket's
/// folder is the run's own. So the kernel skips the call and says it worked.
const SWTPM_CHMOD: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_chmod,
    SYS_fchmodat,
];

/// `swtpm` puts a filter of its own on itself, and exits if it can't. The kernel takes the strictest
/// answer of all filters, so one more can't loosen this one. It gets no listener, which could hold
/// calls instead of refusing them.
const SWTPM_OWN_FILTER: &[Condition] = &[
    Condition::Equals(0, SECCOMP_SET_MODE_FILTER),
    Condition::HasNone(1, SECCOMP_FILTER_FLAG_NEW_LISTENER as u32),
];

/// Strict allow-list seccomp-BPF filter for `guesthouse-kosm-helper swtpm-jail` and its in-place
/// `execv`'d `swtpm` process.
///
/// Must be constructed inside the `swtpm-jail` process (its `tgkill` rule pins `tgid` to
/// `std::process::id()`, which is preserved across `execv`). Permits `execve`, dynamic linker
/// memory mapping, Landlock-confined file I/O (including FD-only `fchmod`), and server-side
/// `AF_UNIX` `SOCK_STREAM` `bind`/`listen`/`accept`. Strictly blocks `AF_INET`, `AF_INET6`,
/// `AF_NETLINK`, `AF_PACKET`, `AF_UNIX` `SOCK_DGRAM`, `connect`, path-based metadata mutations
/// (`fchmodat2`/`utimensat`), `fork`/`vfork`, `kill`, `ptrace`, `io_uring_*`, `unshare`/`setns`,
/// `mount`, `bpf`, and GPU/KVM ioctls with `EPERM`. `chmod`/`fchmodat` are not executed either, but
/// report success: see [`SWTPM_CHMOD`].
pub fn kosm_swtpm() -> Filter {
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONREAD as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, TCGETS as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    // Strictly `AF_UNIX` `SOCK_STREAM` (protocol 0) server sockets; never IP, netlink, packet,
    // or datagram sockets, and never `connect`.
    rules.push(Rule::when(SYS_socket, Condition::All(UNIX_STREAM_SOCKET), Action::Allow));
    rules.push(Rule::when(SYS_socketpair, Condition::All(UNIX_STREAM_PAIR), Action::Allow));

    for calls in [
        SWTPM_SOCKET_OPS,
        SWTPM_FILES,
        EVENTS_TIMERS,
        SWTPM_SELECT,
        MEMORY_BASE,
        MEMORY_EXEC,
        THREADS_SIGNALS,
        SWTPM_PROCESS,
    ] {
        rules.extend(all(calls, Action::Allow));
    }

    rules.extend(all(SWTPM_CHMOD, Action::Fail(0)));
    rules.push(Rule::when(SYS_seccomp, Condition::All(SWTPM_OWN_FILTER), Action::Allow));
    rules.push(Rule::when(SYS_seccomp, Condition::Equals(0, SECCOMP_GET_ACTION_AVAIL), Action::Allow));
    // libseccomp asks for strict mode with a bad flag, and takes `EINVAL` for a kernel that has the call.
    rules.push(Rule::when(SYS_seccomp, Condition::Equals(0, SECCOMP_SET_MODE_STRICT), Action::Fail(EINVAL)));

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    // Allow threads without namespace creation, refuse process forks, fallback `clone3` -> `ENOSYS`.
    rules.push(Rule::when(SYS_clone, Condition::All(THREAD_CLONE), Action::Allow));
    rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
    rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));

    // PID is preserved across `execv` into `swtpm`, so self-only `tgkill` stays exact.
    rules.push(Rule::when(SYS_tgkill, Condition::Equals(0, std::process::id()), Action::Allow));

    rules.extend(
        SWTPM_PRCTL_OPTIONS
            .iter()
            .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
    );

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
