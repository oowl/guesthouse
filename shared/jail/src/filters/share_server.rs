// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What `guesthouse-share` may call once the guest can talk to it. It reads HTTP and XML from the guest
//! in the host's own network, so this is an allow-list: it answers the connections it is given and works
//! on the files of the folder, which Landlock keeps it to.
//!
//! Landlock doesn't confine what is done to a file that is open, and a file open only for reading can
//! still be given another mode, owner, attributes and times. A folder the guest may only read is kept as
//! it is by leaving out every call that changes a file.

use super::vmm::{push_thread_and_prctl_rules, push_wx_memory_rules};
use super::{SYS_RENAMEAT, all, share_writes};
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// `SO_RCVTIMEO` and `SO_SNDTIMEO` as they are asked for first, from `asm-generic/socket.h`. `libc` has
/// the older ones' numbers under these names.
const SO_RCVTIMEO_NEW: c_int = 66;
const SO_SNDTIMEO_NEW: c_int = 67;
const TIME_LIMITS: [&[Condition]; 4] = [
    &[Condition::Equals(1, SOL_SOCKET as u32), Condition::Equals(2, SO_RCVTIMEO as u32)],
    &[Condition::Equals(1, SOL_SOCKET as u32), Condition::Equals(2, SO_SNDTIMEO as u32)],
    &[Condition::Equals(1, SOL_SOCKET as u32), Condition::Equals(2, SO_RCVTIMEO_NEW as u32)],
    &[Condition::Equals(1, SOL_SOCKET as u32), Condition::Equals(2, SO_SNDTIMEO_NEW as u32)],
];

/// The connections of the socket it was given, and nothing that makes another one or takes a descriptor
/// from one.
const CONNECTIONS: &[c_long] = &[SYS_accept4, SYS_recvfrom, SYS_sendto];

const READS: &[c_long] = &[
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
    SYS_lseek,
    SYS_openat,
    SYS_openat2,
    SYS_close,
    SYS_fstat,
    SYS_newfstatat,
    SYS_statx,
    SYS_getdents64,
    #[cfg(target_arch = "x86_64")]
    SYS_readlink,
    SYS_readlinkat,
];

/// Links are not among these, as Landlock doesn't let it make one either.
const CHANGES: &[c_long] = &[
    SYS_mkdirat,
    SYS_unlinkat,
    SYS_RENAMEAT,
    SYS_renameat2,
    SYS_ftruncate,
    SYS_copy_file_range,
    // One transaction on the folder at a time.
    SYS_flock,
];

/// The rest can have the kernel signal another process, or hold up whoever opens a file.
const DESCRIPTOR_COMMANDS: [c_int; 5] = [F_GETFD, F_SETFD, F_GETFL, F_SETFL, F_DUPFD_CLOEXEC];

/// It polls the process it serves the folder beside, for its end.
const WAITS: &[c_long] =
    &[SYS_clock_gettime, SYS_clock_nanosleep, SYS_nanosleep, SYS_restart_syscall, SYS_ppoll];

const THREADS: &[c_long] = &[
    SYS_futex,
    SYS_sched_yield,
    // The bounds of a new thread's stack are asked for with it.
    SYS_sched_getaffinity,
    SYS_set_robust_list,
    SYS_rseq,
    SYS_rt_sigaction,
    SYS_rt_sigprocmask,
    SYS_rt_sigreturn,
    SYS_sigaltstack,
    SYS_getpid,
    SYS_gettid,
    SYS_getrandom,
    SYS_exit,
    SYS_exit_group,
];

/// The limit of its own open files, and no other limit or process.
#[allow(clippy::unnecessary_cast, reason = "musl has the resource as an int")]
const OWN_FILE_LIMIT: &[Condition] = &[Condition::Equals(0, 0), Condition::Equals(1, RLIMIT_NOFILE as u32)];

/// The filter for `guesthouse-share`. It has to be made in the process it is for, which is the only one
/// it may signal.
pub fn share_server(writable: bool) -> Filter {
    let mut rules = Vec::new();
    for calls in [READS, CONNECTIONS, WAITS, THREADS] {
        rules.extend(all(calls, Action::Allow));
    }
    if writable {
        rules.extend(all(CHANGES, Action::Allow));
        rules.push(share_writes::TIMES);
    }
    let on = |call, conditions| Rule::when(call, Condition::All(conditions), Action::Allow);
    rules.extend(TIME_LIMITS.map(|limit| on(SYS_setsockopt, limit)));
    rules.push(on(SYS_prlimit64, OWN_FILE_LIMIT));
    rules.extend(
        DESCRIPTOR_COMMANDS
            .map(|command| Rule::when(SYS_fcntl, Condition::Equals(1, command as u32), Action::Allow)),
    );
    push_wx_memory_rules(&mut rules);
    push_thread_and_prctl_rules(&mut rules);
    Filter { rules, otherwise: Action::Fail(EPERM) }
}

#[cfg(test)]
mod tests {
    use super::super::SYS_FCHMODAT2;
    use super::*;

    fn rules_of(filter: &Filter, call: c_long) -> Vec<Rule> {
        filter.rules.iter().filter(|rule| rule.call == call).copied().collect()
    }

    #[test]
    fn a_share_s_server_has_no_way_out_and_none_to_a_file_s_mode_owner_or_attributes() {
        for writable in [false, true] {
            let filter = share_server(writable);
            assert_eq!(filter.otherwise, Action::Fail(EPERM));
            for call in [
                SYS_socket,
                SYS_socketpair,
                SYS_connect,
                SYS_bind,
                SYS_listen,
                SYS_sendmsg,
                SYS_sendmmsg,
                SYS_recvmsg,
                SYS_execve,
                SYS_execveat,
                SYS_ioctl,
                SYS_kill,
                SYS_pidfd_open,
                SYS_pidfd_send_signal,
                SYS_ptrace,
                SYS_memfd_create,
                SYS_io_uring_setup,
                SYS_fchmod,
                SYS_fchmodat,
                SYS_FCHMODAT2,
                SYS_fchown,
                SYS_fchownat,
                SYS_setxattr,
                SYS_fsetxattr,
                SYS_removexattr,
                SYS_fremovexattr,
                SYS_truncate,
                SYS_linkat,
                SYS_symlinkat,
                SYS_mknodat,
            ] {
                assert_eq!(rules_of(&filter, call), [], "{call}");
            }
        }
    }

    #[test]
    fn only_a_writable_share_s_server_has_the_calls_that_change_files() {
        for call in CHANGES.iter().copied().chain([SYS_utimensat]) {
            assert_eq!(rules_of(&share_server(false), call), [], "{call}");
            assert_eq!(rules_of(&share_server(true), call).len(), 1, "{call}");
        }
    }

    #[test]
    fn what_is_allowed_in_part_is_never_allowed_whole() {
        let filter = share_server(true);
        for call in [SYS_setsockopt, SYS_prlimit64, SYS_fcntl, SYS_utimensat, SYS_mmap, SYS_mprotect] {
            let rules = rules_of(&filter, call);
            assert!(!rules.is_empty() && rules.iter().all(|rule| rule.when.is_some()), "{call}");
        }
    }
}
