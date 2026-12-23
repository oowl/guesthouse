// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-kosm-helper`'s network and audio workers.

use super::{
    DATAGRAM, EVENTS_TIMERS, PREOPENED_SOCKET_OPS, STREAM, THREADS_SIGNALS, UNIX_STREAM_SOCKET,
    push_fcntl_refusals, push_thread_and_prctl_rules, push_wx_memory_rules,
};
use crate::filters::all;
use crate::seccomp::{Action, Condition, Filter, Rule};
use libc::*;

/// Internet socket domains/types permitted for `guesthouse-kosm-helper` net-helper in NAT mode
/// (IPv4/IPv6 TCP, UDP, and unprivileged ICMP ping only). Explicitly excludes `AF_UNIX`,
/// `AF_PACKET`, `AF_NETLINK`, `AF_VSOCK`, and `SOCK_RAW`.
pub(super) const NET_HELPER_INET_SOCKETS: [&[Condition]; 10] = [
    &[Condition::Equals(0, AF_INET as u32), STREAM, Condition::Equals(2, 0)],
    &[Condition::Equals(0, AF_INET as u32), STREAM, Condition::Equals(2, IPPROTO_TCP as u32)],
    &[Condition::Equals(0, AF_INET as u32), DATAGRAM, Condition::Equals(2, 0)],
    &[Condition::Equals(0, AF_INET as u32), DATAGRAM, Condition::Equals(2, IPPROTO_UDP as u32)],
    &[Condition::Equals(0, AF_INET as u32), DATAGRAM, Condition::Equals(2, IPPROTO_ICMP as u32)],
    &[Condition::Equals(0, AF_INET6 as u32), STREAM, Condition::Equals(2, 0)],
    &[Condition::Equals(0, AF_INET6 as u32), STREAM, Condition::Equals(2, IPPROTO_TCP as u32)],
    &[Condition::Equals(0, AF_INET6 as u32), DATAGRAM, Condition::Equals(2, 0)],
    &[Condition::Equals(0, AF_INET6 as u32), DATAGRAM, Condition::Equals(2, IPPROTO_UDP as u32)],
    &[Condition::Equals(0, AF_INET6 as u32), DATAGRAM, Condition::Equals(2, IPPROTO_ICMPV6 as u32)],
];

/// How many of [`NET_HELPER_INET_SOCKETS`] are IPv4's, which come first.
const IPV4_SOCKETS: usize = 5;

/// Descriptor I/O shared by `guesthouse-kosm-helper` network and audio workers (pre-opened TAP,
/// shared-memory ring buffers, pipes, and eventfds).
const HELPER_FD_IO: &[c_long] = &[
    SYS_read,
    SYS_write,
    SYS_readv,
    SYS_writev,
    SYS_pread64,
    SYS_pwrite64,
    SYS_lseek,
    SYS_fstat,
    SYS_ftruncate,
    SYS_fcntl,
    SYS_close,
    SYS_dup,
    #[cfg(target_arch = "x86_64")]
    SYS_dup2,
    SYS_dup3,
    #[cfg(target_arch = "x86_64")]
    SYS_pipe,
    SYS_pipe2,
];

/// Socket syscalls for `kosm_net_helper` NAT modes (after conditional `socket` rules).
///
/// `net-sup.sock` and all configured `hostfwd` sockets are pre-bound before entering confinement,
/// so `SYS_bind` and `SYS_listen` are strictly omitted post-jail (keeping `SYS_connect` plus
/// pre-opened socket operations and batched datagram I/O).
const NET_HELPER_SOCKET_OPS: &[c_long] = &[
    SYS_recvfrom,
    SYS_sendto,
    SYS_recvmsg,
    SYS_sendmsg,
    SYS_recvmmsg,
    SYS_sendmmsg,
    SYS_connect,
    SYS_accept,
    SYS_accept4,
    SYS_shutdown,
    SYS_getsockopt,
    SYS_setsockopt,
    SYS_getsockname,
    SYS_getpeername,
];

fn build_kosm_net_helper(inet_sockets: &[&'static [Condition]], allow_unix_stream: bool) -> Filter {
    // Descriptor flags and socket-buffer length queries only — no GPU, KVM, or TTY ioctls.
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONREAD as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    for &kind in inet_sockets {
        rules.push(Rule::when(SYS_socket, Condition::All(kind), Action::Allow));
    }
    if allow_unix_stream {
        rules.push(Rule::when(SYS_socket, Condition::All(UNIX_STREAM_SOCKET), Action::Allow));
    }

    for calls in [NET_HELPER_SOCKET_OPS, HELPER_FD_IO, EVENTS_TIMERS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }

    push_wx_memory_rules(&mut rules);
    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}

/// Strict allow-list seccomp-BPF filter for the out-of-process `guesthouse-kosm-helper` network
/// worker in plain NAT mode (zero `AF_UNIX` socket creation).
///
/// Permits `socket` exclusively for `AF_INET`/`AF_INET6` (TCP, UDP, and unprivileged ICMP ping),
/// `connect`/`recvmsg`/`sendmsg`, `epoll_*`/`eventfd2`, W^X (`PROT_EXEC == 0`) memory ops, and
/// I/O on pre-opened descriptors. Blocks `bind`, `listen`, `AF_UNIX` `socket()`, `AF_NETLINK`,
/// `AF_PACKET`, `SOCK_RAW`, filesystem opens, `execve`, `ptrace`, `mount`, namespaces, KVM
/// ioctls, and GPU ioctls with `EPERM`.
pub fn kosm_net_helper() -> Filter {
    build_kosm_net_helper(&NET_HELPER_INET_SOCKETS, false)
}

/// Strict allow-list seccomp-BPF filter for `guesthouse-kosm-helper` net-helper in NAT mode when
/// explicit `--guestfwd` Unix stream targets are configured.
///
/// Identical to [`kosm_net_helper`], plus `socket(AF_UNIX, SOCK_STREAM, 0)` only (explicitly
/// excluding `SOCK_DGRAM` and `SOCK_SEQPACKET`). Landlock confines target paths to the exact
/// pre-existing `--guestfwd` socket files.
pub fn kosm_net_helper_with_guestfwd() -> Filter {
    build_kosm_net_helper(&NET_HELPER_INET_SOCKETS, true)
}

/// The filter of a net-helper in NAT mode that holds its guest to one host interface: that of
/// [`kosm_net_helper`] (or [`kosm_net_helper_with_guestfwd`]), and without `ipv6` no `AF_INET6`
/// sockets either.
///
/// The bind of each socket to the interface is a `setsockopt`, which those filters already have, so
/// this one adds nothing. A filter can't tell a bound socket from another: that no unbound one is
/// ever connected is the helper's own promise, as is that it gives up a socket it can't bind.
pub fn kosm_net_helper_only_through(ipv6: bool, guestfwd: bool) -> Filter {
    let sockets = if ipv6 { &NET_HELPER_INET_SOCKETS[..] } else { &NET_HELPER_INET_SOCKETS[..IPV4_SOCKETS] };
    build_kosm_net_helper(sockets, guestfwd)
}

/// Strict allow-list seccomp-BPF filter for `guesthouse-kosm-helper` net-helper in bridged / TAP
/// mode (`--tap-fd`, `--bridge`, or `--bridge-helper`).
///
/// Because `net-sup.sock` and the TAP descriptor are both pre-opened before jail entry, this
/// filter permits **zero** `socket`, `socketpair`, `connect`, `bind`, or `listen` calls — only
/// `accept`/`accept4`/`getsockopt`/`setsockopt`/`recvmsg`/`sendmsg`/`shutdown` on the pre-bound
/// control socket, pre-opened TAP FD I/O, `epoll_*`/`eventfd2`, and W^X (`PROT_EXEC == 0`)
/// memory ops.
///
/// It's also the filter of a NAT that only carries the host's forwards into the guest
/// (`--restrict 1`): their listeners are bound before jail entry too, so what a guest without
/// internet can't reach, its helper can't open a socket for either.
pub fn kosm_net_helper_bridged() -> Filter {
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONREAD as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    for calls in [PREOPENED_SOCKET_OPS, HELPER_FD_IO, EVENTS_TIMERS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }

    push_wx_memory_rules(&mut rules);
    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}

/// Strict allow-list seccomp-BPF filter for the out-of-process `guesthouse-kosm-helper` audio
/// worker (`audio-sup.sock` and optional `mic.sock` are pre-bound before jail entry).
///
/// Permits **zero** `socket`, `socketpair`, `connect`, `bind`, or `listen` calls — only
/// `accept`/`accept4`/`getsockopt`/`setsockopt`/`recvmsg`/`sendmsg`/`shutdown` on pre-bound
/// sockets, `memfd_create` for audio buffer handoff, `epoll_*`/`eventfd2`, W^X (`PROT_EXEC == 0`)
/// memory ops, and I/O on pre-opened shared memory. Blocks all network and Unix socket creation,
/// filesystem opens, `execve`, `ptrace`, `mount`, namespaces, KVM ioctls, and GPU ioctls with
/// `EPERM`.
pub fn kosm_audio_helper() -> Filter {
    // Descriptor flags only — no GPU, KVM, or TTY ioctls.
    let mut rules = vec![
        Rule::when(SYS_ioctl, Condition::Equals(1, FIONBIO as u32), Action::Allow),
        Rule::when(SYS_ioctl, Condition::Equals(1, FIOCLEX as u32), Action::Allow),
    ];

    push_fcntl_refusals(&mut rules);

    for calls in [PREOPENED_SOCKET_OPS, HELPER_FD_IO, EVENTS_TIMERS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }
    rules.push(Rule::always(SYS_memfd_create, Action::Allow));

    push_wx_memory_rules(&mut rules);
    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
