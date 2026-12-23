// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-nvfwd-worker`, which forwards a Linux guest's NVIDIA calls, and its `nvfwd-sensord`.

use super::{
    DMABUF_IOCTL_TYPE_VALUE, DRM_IOCTL_TYPE_VALUE, EVENTS_TIMERS, GPU_WORKER_EXEC_PRCTL_OPTIONS,
    KVM_IOCTL_TYPE_MASK, MEMORY_BASE, MEMORY_EXEC, NAMESPACE_FLAGS, PREOPENED_SOCKET_OPS, THREADS_SIGNALS,
    UNIX_SEQPACKET_PAIR, push_fcntl_refusals, push_thread_and_prctl_rules, push_wx_memory_rules,
};
use crate::filters::{SYS_GETRLIMIT, all};
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

const NVIDIA_RM_IOCTL_TYPE_VALUE: u32 = 0x0000_4600; // 'F' = 0x46

/// NVIDIA UVM ioctl numbers (`linux/nvfwd-worker/src/tables.rs::UVM_CALLS` / `uvm_tables.h`):
/// exact pinned allow-list of all 65 forwarded UVM commands (`UVM_INITIALIZE`, `UVM_DEINITIALIZE`,
/// `UVM_IS_8_SUPPORTED`, and the 62 exact low-numbered UVM calls in `1..=85`). Every unassigned
/// number — including `0`, gaps such as `8`/`9`/`11`/`86..=127`, and `>= 128` — fails closed.
pub(super) const UVM_INITIALIZE_IOCTL: u32 = 0x3000_0001;

pub(super) const UVM_DEINITIALIZE_IOCTL: u32 = 0x3000_0002;
pub(super) const UVM_IS_8_SUPPORTED_IOCTL: u32 = 2047;

pub(super) const NVFWD_UVM_IOCTLS: [u32; 65] = [
    UVM_INITIALIZE_IOCTL,
    UVM_DEINITIALIZE_IOCTL,
    UVM_IS_8_SUPPORTED_IOCTL,
    1,  // UVM_RESERVE_VA
    2,  // UVM_RELEASE_VA
    3,  // UVM_REGION_COMMIT
    4,  // UVM_REGION_DECOMMIT
    5,  // UVM_REGION_SET_STREAM
    6,  // UVM_SET_STREAM_RUNNING
    7,  // UVM_SET_STREAM_STOPPED
    10, // UVM_ADD_SESSION
    12, // UVM_ENABLE_COUNTERS
    13, // UVM_MAP_COUNTER
    14, // UVM_CREATE_EVENT_QUEUE
    15, // UVM_REMOVE_EVENT_QUEUE
    16, // UVM_MAP_EVENT_QUEUE
    17, // UVM_EVENT_CTRL
    20, // UVM_GET_GPU_UUID_TABLE
    25, // UVM_REGISTER_GPU_VASPACE
    26, // UVM_UNREGISTER_GPU_VASPACE
    27, // UVM_REGISTER_CHANNEL
    28, // UVM_UNREGISTER_CHANNEL
    29, // UVM_ENABLE_PEER_ACCESS
    30, // UVM_DISABLE_PEER_ACCESS
    33, // UVM_MAP_EXTERNAL_ALLOCATION
    34, // UVM_FREE
    35, // UVM_MEM_MAP
    37, // UVM_REGISTER_GPU
    38, // UVM_UNREGISTER_GPU
    39, // UVM_PAGEABLE_MEM_ACCESS
    42, // UVM_SET_PREFERRED_LOCATION
    43, // UVM_UNSET_PREFERRED_LOCATION
    44, // UVM_ENABLE_READ_DUPLICATION
    45, // UVM_DISABLE_READ_DUPLICATION
    46, // UVM_SET_ACCESSED_BY
    47, // UVM_UNSET_ACCESSED_BY
    51, // UVM_MIGRATE
    56, // UVM_TOOLS_INIT_EVENT_TRACKER
    57, // UVM_TOOLS_SET_NOTIFICATION_THRESHOLD
    58, // UVM_TOOLS_EVENT_QUEUE_ENABLE_EVENTS
    59, // UVM_TOOLS_EVENT_QUEUE_DISABLE_EVENTS
    60, // UVM_TOOLS_ENABLE_COUNTERS
    61, // UVM_TOOLS_DISABLE_COUNTERS
    62, // UVM_TOOLS_READ_PROCESS_MEMORY
    63, // UVM_TOOLS_WRITE_PROCESS_MEMORY
    64, // UVM_TOOLS_GET_PROCESSOR_UUID_TABLE
    65, // UVM_MAP_DYNAMIC_PARALLELISM_REGION
    66, // UVM_UNMAP_EXTERNAL
    67, // UVM_TOOLS_FLUSH_EVENTS
    68, // UVM_ALLOC_SEMAPHORE_POOL
    69, // UVM_CLEAN_UP_ZOMBIE_RESOURCES
    70, // UVM_PAGEABLE_MEM_ACCESS_ON_GPU
    71, // UVM_POPULATE_PAGEABLE
    72, // UVM_VALIDATE_VA_RANGE
    73, // UVM_CREATE_EXTERNAL_RANGE
    74, // UVM_MAP_EXTERNAL_SPARSE
    75, // UVM_MM_INITIALIZE
    78, // UVM_ALLOC_DEVICE_P2P
    79, // UVM_CLEAR_ALL_ACCESS_COUNTERS
    80, // UVM_DISCARD
    81, // UVM_QUERY_RESIDENCY
    82, // UVM_IS_DMA_BUF_IMPORT_SUPPORTED
    83, // UVM_IMPORT_DMA_BUF
    84, // UVM_MAP_DMA_BUF
    85, // UVM_UNMAP_DMA_BUF
];

/// Landlock-confined file and descriptor I/O for `guesthouse-nvfwd-worker`.
///
/// Explicitly omits all filesystem mutation and metadata-change syscalls (`chmod`, `fchmod`,
/// `fchmodat`, `fchmodat2`, `chown*`, `utimensat`, `truncate`, `unlink*`, `rmdir`, `rename*`,
/// `mkdir*`, `symlink*`, `link*`, `creat`, `mount`, `umount2`, `chroot`, `pivot_root`).
const NVFWD_WORKER_FILES: &[c_long] = &[
    SYS_openat,
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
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
    #[cfg(target_arch = "x86_64")]
    SYS_pipe,
    SYS_pipe2,
    SYS_memfd_create,
    SYS_ftruncate,
    SYS_lseek,
    SYS_fcntl,
    SYS_getdents64,
    SYS_readlinkat,
    #[cfg(target_arch = "x86_64")]
    SYS_access,
    SYS_faccessat,
    SYS_faccessat2,
];

/// Child reaping and pidfd-scoped signaling for `guesthouse-nvfwd-worker` so it can reap and
/// terminate ONLY its pre-opened `nvfwd-sensord` child pidfd (NEVER open `SYS_kill` and NEVER
/// post-jail `SYS_pidfd_open`).
const NVFWD_WORKER_CHILD_REAP: &[c_long] = &[SYS_wait4, SYS_pidfd_send_signal];

/// Additional process-spawn and dynamic-linker startup syscalls permitted ONLY when
/// `nvfwd_worker(true)` is configured to spawn optional `nvfwd-sensord` (strictly confined by
/// Landlock `Grant::Run`). `SYS_tgkill` is unpinned here so a forked child can signal its own
/// threads / `abort()` without hitting parent-PID `EPERM` (relying on Landlock ABI >= 6
/// `LANDLOCK_SCOPE_SIGNAL`).
const NVFWD_WORKER_EXEC_PROCESS: &[c_long] = &[
    SYS_execve,
    SYS_execveat,
    #[cfg(target_arch = "x86_64")]
    SYS_fork,
    #[cfg(target_arch = "x86_64")]
    SYS_vfork,
    SYS_waitid,
    SYS_tgkill,
    SYS_close_range,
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
];

/// `prctl` options permitted for the standalone `nvfwd-sensord` telemetry child process
/// (read-only queries, thread naming, `no_new_privs` re-assertion, and `PR_GET_DUMPABLE`;
/// `PR_SET_DUMPABLE` is permitted ONLY with arg1 == `0` via [`PRCTL_DISABLE_DUMPABLE`]).
pub(super) const NVFWD_SENSORD_PRCTL_OPTIONS: [c_int; 6] =
    [PR_GET_NO_NEW_PRIVS, PR_SET_NO_NEW_PRIVS, PR_SET_NAME, PR_GET_NAME, PR_GET_SECCOMP, PR_GET_DUMPABLE];

/// Exact `prctl(PR_SET_DUMPABLE, 0)` condition allowing `nvfwd-sensord` to re-disable dumpability
/// after `execve` while strictly forbidding `prctl(PR_SET_DUMPABLE, 1)`.
const PRCTL_DISABLE_DUMPABLE: &[Condition] =
    &[Condition::Equals(0, PR_SET_DUMPABLE as u32), Condition::Equals(1, 0)];

/// Dynamic-linker/glibc read-only file operations and pre-opened fd 3/4 IPC for `nvfwd-sensord`.
///
/// Strictly omits every filesystem-mutation syscall (`unlink*`, `rename*`, `mkdir*`, `rmdir`,
/// `chmod*`, `chown*`, `utimensat`, `ftruncate`, `truncate`, `symlink*`, `link*`, `creat`) and
/// all socket-lifecycle syscalls (`socket`, `socketpair`, `connect`, `bind`, `listen`, `accept*`).
const NVFWD_SENSORD_FILES_IPC: &[c_long] = &[
    SYS_openat,
    SYS_read,
    SYS_pread64,
    SYS_write,
    SYS_pwrite64,
    SYS_readv,
    SYS_writev,
    SYS_recvmsg,
    SYS_sendmsg,
    SYS_fstat,
    SYS_newfstatat,
    SYS_statx,
    SYS_close,
    SYS_lseek,
    #[cfg(target_arch = "x86_64")]
    SYS_access,
    SYS_faccessat,
    SYS_faccessat2,
    SYS_readlinkat,
    SYS_getcwd,
];

/// Immediate `execve` (Landlock `Grant::Run` restricted to `nvfwd-sensord` and its dynamic linker),
/// TLS startup, and unpinned `tgkill` (compiled in the parent before `fork()` and installed in
/// `pre_exec`; scoped by Landlock ABI >= 6 `LANDLOCK_SCOPE_SIGNAL`). Strictly omits `fork`,
/// `vfork`, `clone`, `clone3`, `execveat`, and `kill`.
const NVFWD_SENSORD_PROCESS: &[c_long] = &[
    SYS_execve,
    SYS_tgkill,
    #[cfg(target_arch = "x86_64")]
    SYS_arch_prctl,
    SYS_set_tid_address,
];

/// Strict fail-closed (`EPERM`) allow-list seccomp-BPF filter for out-of-process
/// `guesthouse-nvfwd-worker`.
///
/// When `allow_exec == false` (the standard `nvfwd-worker` policy, including when `nvfwd-sensord`
/// is launched pre-jail with its own `pre_exec` [`nvfwd_sensord`] filter), must be constructed
/// inside the `guesthouse-nvfwd-worker` process because `SYS_tgkill` pins `tgid` to
/// `std::process::id()`. Permits `ioctl` exclusively for NVIDIA RM (`'F'`=`0x46`), the exact 65
/// pinned NVIDIA UVM commands in [`NVFWD_UVM_IOCTLS`], DRM (`'d'`=`0x64`) for render-node
/// DMA-BUF prime/sync, DMA-BUF (`'b'`=`0x62`), `FIONBIO`, and `FIOCLEX`; Landlock-confined file
/// I/O (zero path or metadata mutation syscalls); pre-bound `AF_UNIX` server socket ops;
/// `SYS_wait4` and `SYS_pidfd_send_signal` (to reap and terminate ONLY a pre-opened `sensord`
/// child pidfd without ever permitting `SYS_kill` or post-jail `SYS_pidfd_open`); events/timers;
/// self-only `prlimit64(pid == 0)`; and W^X (`PROT_EXEC == 0`) memory ops when `!allow_exec`.
///
/// When `allow_exec == true`, additionally permits `MEMORY_EXEC` (`mmap`/`mprotect` for a child
/// dynamic linker), `socketpair(AF_UNIX, SOCK_SEQPACKET, 0)` (for Rust `Command::spawn`'s
/// exec-error pipe), `clone` without namespace flags, unpinned `SYS_tgkill` (relying on Landlock
/// ABI >= 6 `LANDLOCK_SCOPE_SIGNAL`), and `execve`/`execveat`/`fork`/`vfork`/`waitid`.
///
/// Strictly denies KVM (`0xAE`), `usbfs` (`'U'`=`0x55`), `TIOCSTI`, `TUNSETIFF` (`'T'`), all
/// unassigned UVM ioctl numbers, all `socket`/`connect`/`bind`/`listen` calls (`AF_INET`,
/// `AF_INET6`, `AF_NETLINK`, `AF_PACKET`, `AF_UNIX`), `SYS_kill`, `SYS_pidfd_open`,
/// `chmod`/`chown`/`unlink`/`rename`, `mount`/`chroot`/`pivot_root`, `ptrace`, `unshare`/`setns`,
/// `bpf`, `kexec*`, `io_uring_*`, and (when `!allow_exec`) `execve`, `execveat`, `socketpair`,
/// `fork`/`vfork`, and `PROT_EXEC` mappings with `EPERM`.
pub fn nvfwd_worker(allow_exec: bool) -> Filter {
    let mut rules = Vec::with_capacity(180);
    rules.extend([
        Rule::when(
            SYS_ioctl,
            Condition::Masked(1, KVM_IOCTL_TYPE_MASK, NVIDIA_RM_IOCTL_TYPE_VALUE),
            Action::Allow,
        ),
        Rule::when(SYS_ioctl, Condition::Masked(1, KVM_IOCTL_TYPE_MASK, DRM_IOCTL_TYPE_VALUE), Action::Allow),
        Rule::when(
            SYS_ioctl,
            Condition::Masked(1, KVM_IOCTL_TYPE_MASK, DMABUF_IOCTL_TYPE_VALUE),
            Action::Allow,
        ),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ]);
    rules.extend(
        NVFWD_UVM_IOCTLS.iter().map(|&cmd| Rule::when(SYS_ioctl, Condition::Equals(1, cmd), Action::Allow)),
    );

    // Refuse `fcntl` async signal-owner steering ahead of `SYS_fcntl` in `NVFWD_WORKER_FILES`.
    push_fcntl_refusals(&mut rules);

    if allow_exec {
        // Rust `Command::spawn` uses `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0)` for
        // its child exec-error pipe when spawning a helper binary.
        rules.push(Rule::when(SYS_socketpair, Condition::All(UNIX_SEQPACKET_PAIR), Action::Allow));
    }

    for calls in
        [NVFWD_WORKER_FILES, NVFWD_WORKER_CHILD_REAP, PREOPENED_SOCKET_OPS, EVENTS_TIMERS, THREADS_SIGNALS]
    {
        rules.extend(all(calls, Action::Allow));
    }

    if allow_exec {
        rules.extend(all(MEMORY_BASE, Action::Allow));
        rules.extend(all(MEMORY_EXEC, Action::Allow));
        rules.extend(all(NVFWD_WORKER_EXEC_PROCESS, Action::Allow));
    } else {
        push_wx_memory_rules(&mut rules);
    }

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    if allow_exec {
        rules.push(Rule::when(SYS_clone, Condition::HasNone(0, NAMESPACE_FLAGS as u32), Action::Allow));
        rules.push(Rule::always(SYS_clone, Action::Fail(EPERM)));
        rules.push(Rule::always(SYS_clone3, Action::Fail(ENOSYS)));
        rules.extend(
            GPU_WORKER_EXEC_PRCTL_OPTIONS
                .iter()
                .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
        );
    } else {
        push_thread_and_prctl_rules(&mut rules);
    }

    Filter { rules, otherwise: Action::Fail(EPERM) }
}

/// Strict fail-closed (`EPERM`) allow-list seccomp-BPF filter for the optional `nvfwd-sensord`
/// telemetry child process, compiled before `fork()` and installed in `pre_exec` alongside a
/// dedicated Landlock ruleset (`Grant::Run` on `nvfwd-sensord` and its dynamic linker).
///
/// Permits immediate `SYS_execve`, dynamic-linker/glibc read-only file lookups, pre-opened fd 3/4
/// IPC (`read`/`write`/`pread64`/`pwrite64`/`readv`/`writev`/`recvmsg`/`sendmsg`/`poll`/`ppoll`),
/// `MEMORY_BASE` + `MEMORY_EXEC` (for loading `libc`), NVIDIA RM ioctls (`'F'`=`0x46`) +
/// `FIONBIO`/`FIOCLEX`, events/timers, signals (with unpinned `SYS_tgkill`, scoped by Landlock
/// ABI >= 6 `LANDLOCK_SCOPE_SIGNAL`), `arch_prctl`/`set_tid_address`, self-only
/// `prlimit64(pid == 0)`, and safe `prctl` options.
///
/// Strictly forbids `socket`, `socketpair`, `connect`, `bind`, `listen`, `accept`/`accept4`,
/// `fork`, `vfork`, `clone`, `clone3`, `execveat`, `kill`, `ptrace`, `bpf`, `io_uring_*`, KVM
/// (`0xAE`), DRM (`'d'`), DMA-BUF (`'b'`), NVIDIA UVM, `mount`/`unshare`/`setns`, and all
/// filesystem mutations (`unlink*`/`rename*`/`mkdir*`/`chmod*`/`chown*`/`ftruncate`) with `EPERM`.
pub fn nvfwd_sensord() -> Filter {
    let mut rules = vec![
        Rule::when(
            SYS_ioctl,
            Condition::Masked(1, KVM_IOCTL_TYPE_MASK, NVIDIA_RM_IOCTL_TYPE_VALUE),
            Action::Allow,
        ),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ];

    for calls in [
        NVFWD_SENSORD_FILES_IPC,
        EVENTS_TIMERS,
        MEMORY_BASE,
        MEMORY_EXEC,
        THREADS_SIGNALS,
        NVFWD_SENSORD_PROCESS,
    ] {
        rules.extend(all(calls, Action::Allow));
    }

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    rules.extend(
        NVFWD_SENSORD_PRCTL_OPTIONS
            .iter()
            .map(|option| Rule::when(SYS_prctl, Condition::Equals(0, *option as u32), Action::Allow)),
    );
    rules.push(Rule::when(SYS_prctl, Condition::All(PRCTL_DISABLE_DUMPABLE), Action::Allow));

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
