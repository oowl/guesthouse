// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-kosm-helper fs-supervisor` and the `guesthouse-fsd` processes it starts.

use super::{
    EVENTS_TIMERS, MEMORY_BASE, MEMORY_EXEC, NAMESPACE_FLAGS, THREADS_SIGNALS, UNIX_SEQPACKET_PAIR,
    push_fcntl_refusals,
};
use crate::filters::{SYS_GETRLIMIT, SYS_RENAMEAT, SYS_SETRLIMIT, all, share_writes};
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// `prctl` options permitted for `guesthouse-kosm-helper fs-supervisor` and its `guesthouse-fsd`
/// child processes (`PR_SET_NO_NEW_PRIVS` is re-asserted in `pre_exec`, `PR_SET_PDEATHSIG` for
/// parent-death cleanup, plus thread naming and read-only queries).
const FS_SUPERVISOR_PRCTL_OPTIONS: [c_int; 9] = [
    PR_GET_NO_NEW_PRIVS,
    PR_SET_NO_NEW_PRIVS,
    PR_SET_NAME,
    PR_GET_NAME,
    PR_GET_SECCOMP,
    PR_SET_PDEATHSIG,
    PR_SET_TIMERSLACK,
    PR_GET_TIMERSLACK,
    PR_GET_DUMPABLE,
];

/// Socket syscalls for `kosm_fs_supervisor` on its pre-bound `fsd-sup.sock` listener and Rust
/// `Command::spawn`'s connected `SOCK_SEQPACKET` exec-error pipe (`recv`/`send` -> `recvfrom`/
/// `sendto`). Explicitly omits `socket`, `bind`, `listen`, and `connect` (`BoundFsdSupervisor::bind`
/// runs before Landlock + seccomp).
const FS_SUPERVISOR_SOCKET_OPS: &[c_long] = &[
    SYS_accept,
    SYS_accept4,
    SYS_getsockopt,
    SYS_setsockopt,
    SYS_recvfrom,
    SYS_sendto,
    SYS_recvmsg,
    SYS_sendmsg,
    SYS_shutdown,
];

/// `inotify` syscalls for `kosm_fs_supervisor` host share directory change notifications.
const FS_SUPERVISOR_INOTIFY: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_inotify_init,
    SYS_inotify_init1,
    SYS_inotify_add_watch,
    SYS_inotify_rm_watch,
];

/// Filesystem and descriptor syscalls for `kosm_fs_supervisor` and its `guesthouse-fsd` children
/// (Landlock confines every path operation strictly to the exported share directory).
///
/// Explicitly excludes path-based metadata mutation syscalls (`chmod`, `fchmod`, `fchmodat`,
/// `fchmodat2`, `utimensat`, `chown`, `fchownat`, `truncate`, `setxattr`) that bypass Landlock
/// path confinement. `UnixStreamListener::bind`'s `chmod 0600` executes pre-jail.
const FS_SUPERVISOR_FILES: &[c_long] = &[
    SYS_read,
    SYS_write,
    SYS_pread64,
    SYS_pwrite64,
    SYS_preadv,
    SYS_pwritev,
    SYS_preadv2,
    SYS_pwritev2,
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
];

/// Read-only extended-attribute (FD-only), umask, `msync`, and `copy_file_range` calls used by
/// `guesthouse-fsd`.
const FS_SUPERVISOR_XATTR_RO_MISC: &[c_long] =
    &[SYS_fgetxattr, SYS_flistxattr, SYS_umask, SYS_msync, SYS_copy_file_range];

/// Process spawn, `execve` for `guesthouse-fsd`, reaping, and dynamic-linker startup syscalls.
///
/// `SYS_kill` is retained exclusively because `FsdProcess::terminate_and_reap` signals a wedged
/// `guesthouse-fsd` child (`SIGTERM` / `SIGKILL`) during crash recovery and shutdown cleanup; on
/// Linux kernels with Landlock ABI >= 6, `LANDLOCK_SCOPE_SIGNAL` automatically restricts signal
/// delivery to processes inside the same Landlock domain. `SYS_prlimit64` is NOT listed here and
/// is permitted only for self (`pid == 0`).
const FS_SUPERVISOR_PROCESS: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_fork,
    #[cfg(target_arch = "x86_64")]
    SYS_vfork,
    SYS_execve,
    SYS_execveat,
    SYS_wait4,
    SYS_waitid,
    SYS_kill,
    SYS_tgkill,
    #[cfg(target_arch = "x86_64")]
    SYS_arch_prctl,
    SYS_set_tid_address,
    SYS_GETRLIMIT,
    SYS_SETRLIMIT,
    SYS_getppid,
    SYS_getresuid,
    SYS_getresgid,
];

/// Additional read-only process/system queries needed by glibc / `guesthouse-fsd` after `execve`.
const FS_SUPERVISOR_SYS_INFO: &[c_long] = &[SYS_getgroups, SYS_uname, SYS_sysinfo];

/// Strict allow-list seccomp-BPF filter for the out-of-process `guesthouse-kosm-helper`
/// `fs-supervisor` worker and its `guesthouse-fsd` child processes (`BoundFsdSupervisor::bind`
/// pre-binds `fsd-sup.sock` before jail entry).
///
/// Permits `inotify`, `accept`/`recvmsg`/`sendmsg` on the pre-bound control socket,
/// `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` for Rust `Command::spawn`, `memfd_create`, file I/O
/// (path-confined by Landlock to the exported share), `fork`/`vfork`/`clone` without namespace
/// flags, `execve`/`execveat` for spawning `guesthouse-fsd`, and self-only `prlimit64(pid == 0)`.
/// Only when `writable` are there the calls on open files of [`crate::filters::share_writes`], for extended
/// attributes and times. Explicitly blocks `socket`, `connect`, `bind`, `listen`, path-based metadata
/// mutations (`chmod`/`fchmod`/`fchmodat`/`fchmodat2`/`utimensat`), `ptrace`, `io_uring_*`,
/// `unshare`, `setns`, `mount`/`umount2`/`pivot_root`, `bpf`, `kexec_load`, `init_module`/
/// `finit_module`, `reboot`, and GPU/KVM ioctls with `EPERM`.
pub fn kosm_fs_supervisor(writable: bool) -> Filter {
    // Descriptor flags, buffer-length queries, and glibc `isatty` (`TCGETS`) only — strictly no
    // GPU (`'F'`/`'d'`), KVM (`0xAE`), or `TIOCSTI` ioctls.
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONREAD as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, TCGETS as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    // `fsd-sup.sock` is pre-bound before jail; no `socket`, `bind`, `listen`, or `connect`.
    // Only `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` is allowed for Rust `Command::spawn`'s child
    // exec-error pipe.
    rules.push(Rule::when(SYS_socketpair, Condition::All(UNIX_SEQPACKET_PAIR), Action::Allow));

    for calls in [
        FS_SUPERVISOR_SOCKET_OPS,
        FS_SUPERVISOR_INOTIFY,
        FS_SUPERVISOR_FILES,
        FS_SUPERVISOR_XATTR_RO_MISC,
        EVENTS_TIMERS,
        MEMORY_BASE,
        MEMORY_EXEC,
        THREADS_SIGNALS,
        FS_SUPERVISOR_PROCESS,
        FS_SUPERVISOR_SYS_INFO,
    ] {
        rules.extend(all(calls, Action::Allow));
    }
    if writable {
        rules.extend(share_writes::rules());
    }

    // Permit `prlimit64` only on self (`pid == 0`), matching `filters::daemon`.
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    // Permit thread creation and child forks via `clone`, while refusing any namespace creation
    // flags (including `CLONE_NEWTIME`). `clone3` returns `ENOSYS` so glibc falls back to `clone`.
    rules.push(Rule::when(SYS_clone, Condition::HasNone(0, NAMESPACE_FLAGS as u32), Action::Allow));
    rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
    rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));

    rules.extend(
        FS_SUPERVISOR_PRCTL_OPTIONS
            .iter()
            .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
    );

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
