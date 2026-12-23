// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Strict Linux seccomp-BPF allow-list filters for `guesthouse-vmm` and `guesthouse-kosm-helper`.
//!
//! Unlike QEMU's deny-list filter in [`super::qemu`], `guesthouse-vmm` and its out-of-process
//! helpers are controlled binaries with narrow, well-defined syscall surfaces. Once startup
//! descriptors (`/dev/kvm`, sealed `memfd`s, raw disk FDs, and pre-bound helper Unix sockets)
//! are open, each process locks itself into a fail-closed allow-list (`otherwise: EPERM`) that
//! blocks unauthorized filesystem access, network sockets, binary execution, W^X `PROT_EXEC`
//! mappings (where no `execve` occurs), and all GPU device ioctls (`/dev/nvidia*` `'F'`=`0x46`
//! and `/dev/dri/*` `'d'`=`0x64`) before the kernel even touches VFS or device drivers.

mod fs_supervisor;
mod net_audio;
mod nvfwd;
mod swtpm;
#[cfg(test)]
mod tests;
mod usbfs;
mod virgl;

pub use fs_supervisor::kosm_fs_supervisor;
pub use net_audio::{
    kosm_audio_helper, kosm_net_helper, kosm_net_helper_bridged, kosm_net_helper_only_through,
    kosm_net_helper_with_guestfwd,
};
pub use nvfwd::{nvfwd_sensord, nvfwd_worker};
pub use swtpm::kosm_swtpm;
pub use usbfs::kosm_usb_helper;
pub use virgl::{virgl_worker, virgl_worker_software};

use super::all;
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// Linux ioctl `_IOC_TYPE` mask (bits 8..=15) and KVM / GPU / DMA-BUF driver magics.
const KVM_IOCTL_TYPE_MASK: u32 = 0x0000_FF00;

const KVM_IOCTL_TYPE_VALUE: u32 = 0x0000_AE00;
const DRM_IOCTL_TYPE_VALUE: u32 = 0x0000_6400; // 'd' = 0x64
const DMABUF_IOCTL_TYPE_VALUE: u32 = 0x0000_6200; // 'b' = 0x62

/// Descriptor-owner signal commands (`F_SETOWN`, `F_SETOWN_EX`, `F_SETSIG`) that could name an
/// arbitrary PID for async I/O signals. Refused ahead of the general `fcntl` allow rule.
const SIGNAL_OWNER_COMMANDS: [c_int; 3] = [F_SETOWN, 15, 10];

/// Namespace creation flags forbidden on `clone` (even if combined with `CLONE_THREAD`).
const NAMESPACE_FLAGS: c_int = CLONE_NEWUSER
    | CLONE_NEWNS
    | CLONE_NEWPID
    | CLONE_NEWNET
    | CLONE_NEWIPC
    | CLONE_NEWUTS
    | CLONE_NEWCGROUP
    | CLONE_NEWTIME;

/// Read-only queries and thread naming permitted through `prctl`.
const VMM_PRCTL_OPTIONS: [c_int; 5] =
    [PR_GET_NO_NEW_PRIVS, PR_SET_NAME, PR_GET_NAME, PR_GET_SECCOMP, PR_GET_DUMPABLE];

/// `io_uring` syscall permitted post-jail for the NVMe raw-I/O pool.
///
/// Rings are pre-allocated and locked to `{Readv, Writev, Fsync, Fallocate}` via
/// `IORING_SETUP_R_DISABLED` + `IORING_REGISTER_RESTRICTIONS` BEFORE entering `vmm_strict`, so
/// `io_uring_setup` and `io_uring_register` are strictly forbidden post-jail.
const VMM_IO_URING: &[c_long] = &[SYS_io_uring_enter];

/// File I/O on pre-opened descriptors only — no path-taking open/stat/unlink/rename/mkdir calls.
/// `memfd_create` creates anonymous RAM-backed descriptors only (zero path/net/GPU access) and is
/// required when the guest dynamically configures or resizes `etc/ramfb`.
const VMM_FILE_IO: &[c_long] = &[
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
    SYS_fstat,
    SYS_fstatfs,
    SYS_fdatasync,
    SYS_fsync,
    SYS_fallocate,
    SYS_ftruncate,
    SYS_fcntl,
    SYS_flock,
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

/// Event polling, timers, and monotonic clocks (hottest calls first).
const EVENTS_TIMERS: &[c_long] = &[
    #[cfg(target_arch = "x86_64")]
    SYS_epoll_wait,
    SYS_epoll_pwait,
    SYS_epoll_pwait2,
    SYS_epoll_ctl,
    SYS_epoll_create1,
    SYS_ppoll,
    #[cfg(target_arch = "x86_64")]
    SYS_poll,
    SYS_eventfd2,
    SYS_timerfd_create,
    SYS_timerfd_settime,
    SYS_timerfd_gettime,
    SYS_clock_gettime,
    SYS_clock_getres,
    SYS_clock_nanosleep,
    SYS_nanosleep,
    SYS_gettimeofday,
    SYS_restart_syscall,
];

/// Non-exec virtual-memory management shared by all strict filters.
const MEMORY_BASE: &[c_long] = &[SYS_munmap, SYS_mremap, SYS_madvise, SYS_brk, SYS_membarrier];

/// Unconditional `mmap` / `mprotect` reserved exclusively for filters that `execve` binaries
/// (`kosm_fs_supervisor`, `kosm_swtpm`) whose dynamic linker maps shared libraries `PROT_EXEC`.
const MEMORY_EXEC: &[c_long] = &[SYS_mmap, SYS_mprotect];

/// IPC on pre-opened Unix sockets only — explicitly NO `socket`, `socketpair`, `connect`, `bind`,
/// or `listen`.
const PREOPENED_SOCKET_OPS: &[c_long] = &[
    SYS_recvfrom,
    SYS_sendto,
    SYS_recvmsg,
    SYS_sendmsg,
    SYS_accept,
    SYS_accept4,
    SYS_shutdown,
    SYS_getsockopt,
    SYS_setsockopt,
    SYS_getsockname,
    SYS_getpeername,
];

/// Thread synchronization, signal handling, identity queries, entropy, and exit.
const THREADS_SIGNALS: &[c_long] = &[
    SYS_futex,
    SYS_futex_waitv,
    SYS_sched_yield,
    SYS_sched_getaffinity,
    SYS_set_robust_list,
    SYS_get_robust_list,
    SYS_rseq,
    SYS_rt_sigaction,
    SYS_rt_sigprocmask,
    SYS_rt_sigreturn,
    SYS_sigaltstack,
    SYS_getpid,
    SYS_gettid,
    SYS_geteuid,
    SYS_getuid,
    SYS_getgid,
    SYS_getegid,
    SYS_getrandom,
    SYS_exit,
    SYS_exit_group,
];

/// Socket type bitmask and common type conditions.
const TYPE_MASK: u32 = 0xf;

const STREAM: Condition = Condition::Masked(1, TYPE_MASK, SOCK_STREAM as u32);
const DATAGRAM: Condition = Condition::Masked(1, TYPE_MASK, SOCK_DGRAM as u32);
const SEQPACKET: Condition = Condition::Masked(1, TYPE_MASK, SOCK_SEQPACKET as u32);

const THREAD_CLONE: &[Condition] =
    &[Condition::HasAll(0, CLONE_THREAD as u32), Condition::HasNone(0, NAMESPACE_FLAGS as u32)];

/// `AF_UNIX` `SOCK_STREAM` (protocol 0) socket — explicitly excludes `SOCK_DGRAM` and
/// `SOCK_SEQPACKET`.
const UNIX_STREAM_SOCKET: &[Condition] =
    &[Condition::Equals(0, AF_UNIX as u32), STREAM, Condition::Equals(2, 0)];

const UNIX_STREAM_PAIR: &[Condition] = UNIX_STREAM_SOCKET;

/// `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0)` used by Rust's `Command::spawn` on
/// Linux for the child exec-error pipe.
const UNIX_SEQPACKET_PAIR: &[Condition] =
    &[Condition::Equals(0, AF_UNIX as u32), SEQPACKET, Condition::Equals(2, 0)];

/// Appends W^X memory rules: `mmap` and `mprotect` require `PROT_EXEC == 0` (blocking executable
/// mappings post-jail while preserving normal RO/RW anonymous, memfd, and SHM mappings), plus the
/// non-exec memory syscalls in [`MEMORY_BASE`].
pub(super) fn push_wx_memory_rules(rules: &mut Vec<Rule>) {
    rules.push(Rule::when(SYS_mmap, Condition::Masked(2, PROT_EXEC as u32, 0), Action::Allow));
    rules.push(Rule::when(SYS_mprotect, Condition::Masked(2, PROT_EXEC as u32, 0), Action::Allow));
    rules.extend(all(MEMORY_BASE, Action::Allow));
}

/// Appends the shared strict thread-creation (`clone` thread-only, `clone3` -> `ENOSYS`),
/// self-only `tgkill`, and restricted `prctl` rules.
pub(super) fn push_thread_and_prctl_rules(rules: &mut Vec<Rule>) {
    // Allow thread creation (`CLONE_THREAD`, no namespace flags) but refuse process forks and
    // namespace creation. `clone3` carries its flags in userspace memory where BPF cannot inspect
    // them, so return `ENOSYS` to make glibc fall back to `clone`.
    rules.push(Rule::when(SYS_clone, Condition::All(THREAD_CLONE), Action::Allow));
    rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
    rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));

    // Permit thread-directed signals (e.g. vCPU SIGUSR1 kicks and abort) only within our own PID.
    rules.push(Rule::when(SYS_tgkill, Condition::Equals(0, std::process::id()), Action::Allow));

    // Only read-only queries and thread naming are allowed through `prctl`.
    rules.extend(
        VMM_PRCTL_OPTIONS
            .iter()
            .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
    );
}

/// Appends `fcntl` owner-signal refusal rules ahead of the general `SYS_fcntl` allow rule.
fn push_fcntl_refusals(rules: &mut Vec<Rule>) {
    rules.extend(
        SIGNAL_OWNER_COMMANDS
            .iter()
            .map(|command| Rule::when(SYS_fcntl, Condition::Equals(1, *command as u32), Action::Fail(EPERM))),
    );
}

/// Strict allow-list seccomp-BPF filter for `guesthouse-vmm` on Linux.
///
/// Must be constructed inside the `guesthouse-vmm` process (its `tgkill` rule pins `tgid` to
/// `std::process::id()`). Every unlisted syscall — including all path-taking filesystem calls,
/// socket creation/connect/bind, `execve`/`execveat`, `fork`/`vfork`, `ptrace`, `mount`,
/// `unshare`/`setns`, `bpf`, `PROT_EXEC` mappings, and non-KVM ioctls (including NVIDIA
/// `'F'`=`0x46` and DRM `'d'`=`0x64`) — fails closed with `EPERM`.
pub fn vmm_strict() -> Filter {
    // Hot path #1: KVM ioctls (type 0xAE) plus non-blocking/CLOEXEC flags. Every other ioctl
    // (including GPU drivers `'F'`/`'d'`, TIOCSTI, FIOSETOWN) falls through to `EPERM`.
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Masked(1, KVM_IOCTL_TYPE_MASK, KVM_IOCTL_TYPE_VALUE), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ];

    // Refuse `fcntl` async signal-owner steering before allowing normal `fcntl` commands.
    push_fcntl_refusals(&mut rules);

    for calls in [VMM_IO_URING, VMM_FILE_IO, EVENTS_TIMERS, PREOPENED_SOCKET_OPS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }

    // A vCPU's thread puts itself on its CPU. By number it could do that to any process of the user.
    rules.push(Rule::when(SYS_sched_setaffinity, Condition::Equals(0, 0), Action::Allow));

    push_wx_memory_rules(&mut rules);
    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}

/// `BLKDISCARD` of `linux/fs.h`, `_IO(0x12, 119)`. `libc` has no name for it.
const BLOCK_DISCARD: u32 = 0x1277;

/// [`vmm_strict`] for a VMM that was handed whole drives of the host's: with `BLKDISCARD`, and no other
/// block ioctl. Sizes are asked before confinement, zeroing is `fallocate`, and a drive can only be
/// discarded through a descriptor that can overwrite it anyway.
pub fn vmm_strict_with_drives() -> Filter {
    let mut filter = vmm_strict();
    filter.rules.push(Rule::when(SYS_ioctl, Condition::Equals(1, BLOCK_DISCARD), Action::Allow));
    filter
}

/// `prctl` options permitted for out-of-process GPU workers that may `execve` a Landlock-granted
/// helper binary (`nvfwd_worker(true)` for optional `nvfwd-sensord`, and `virgl_worker(true)` for
/// Venus `virgl_render_server` + Mesa/glibc `PR_SET_VMA`).
const GPU_WORKER_EXEC_PRCTL_OPTIONS: [c_int; 10] = [
    PR_GET_NO_NEW_PRIVS,
    PR_SET_NO_NEW_PRIVS,
    PR_SET_NAME,
    PR_GET_NAME,
    PR_GET_SECCOMP,
    PR_SET_PDEATHSIG,
    PR_SET_TIMERSLACK,
    PR_GET_TIMERSLACK,
    PR_GET_DUMPABLE,
    PR_SET_VMA,
];
