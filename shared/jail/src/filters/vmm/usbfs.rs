// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What `guesthouse-kosm-helper usb-helper` may ask the kernel: USB devices, and nothing else.

use super::*;

/// Linux `usbfs` ioctl magic (`'U'` = `0x55`) and exact `usbdevice_fs.h` ioctl numbers used by
/// `UsbFsBackend` (matching `mac/kosm-bus-host/src/usb/usbfs.rs`, plus `USBDEVFS_IOCTL` for
/// kernel driver reattach via `USBDEVFS_CONNECT`), alongside `FIONBIO` and `FIOCLEX`.
pub(super) const USB_IOCTL_TYPE: u32 = b'U' as u32;
pub(super) const USBDEVFS_CONTROL: u32 = _IOWR::<[u8; 24]>(USB_IOCTL_TYPE, 0) as u32;
/// Not allowed: it can't wait for a device without a time limit.
#[cfg(test)]
pub(super) const USBDEVFS_BULK: u32 = _IOWR::<[u8; 24]>(USB_IOCTL_TYPE, 2) as u32;
pub(super) const USBDEVFS_RESETEP: u32 = _IOR::<u32>(USB_IOCTL_TYPE, 3) as u32;
pub(super) const USBDEVFS_SETINTERFACE: u32 = _IOR::<[u8; 8]>(USB_IOCTL_TYPE, 4) as u32;
pub(super) const USBDEVFS_SETCONFIGURATION: u32 = _IOR::<u32>(USB_IOCTL_TYPE, 5) as u32;
pub(super) const USBDEVFS_SUBMITURB: u32 = _IOR::<[u8; 56]>(USB_IOCTL_TYPE, 10) as u32;
pub(super) const USBDEVFS_DISCARDURB: u32 = _IO(USB_IOCTL_TYPE, 11) as u32;
pub(super) const USBDEVFS_REAPURBNDELAY: u32 = _IOW::<[u8; 8]>(USB_IOCTL_TYPE, 13) as u32;
pub(super) const USBDEVFS_CLAIMINTERFACE: u32 = _IOR::<u32>(USB_IOCTL_TYPE, 15) as u32;
pub(super) const USBDEVFS_RELEASEINTERFACE: u32 = _IOR::<u32>(USB_IOCTL_TYPE, 16) as u32;
pub(super) const USBDEVFS_IOCTL: u32 = _IOWR::<[u8; 16]>(USB_IOCTL_TYPE, 18) as u32;
pub(super) const USBDEVFS_RESET: u32 = _IO(USB_IOCTL_TYPE, 20) as u32;
pub(super) const USBDEVFS_DISCONNECT_CLAIM: u32 = _IOR::<[u8; 264]>(USB_IOCTL_TYPE, 27) as u32;
pub(super) const USBDEVFS_GET_SPEED: u32 = _IO(USB_IOCTL_TYPE, 31) as u32;

pub(super) const USB_HELPER_IOCTLS: [u32; 15] = [
    USBDEVFS_SUBMITURB,
    USBDEVFS_DISCARDURB,
    USBDEVFS_REAPURBNDELAY,
    USBDEVFS_CONTROL,
    USBDEVFS_RESETEP,
    USBDEVFS_SETINTERFACE,
    USBDEVFS_SETCONFIGURATION,
    USBDEVFS_CLAIMINTERFACE,
    USBDEVFS_RELEASEINTERFACE,
    USBDEVFS_IOCTL,
    USBDEVFS_RESET,
    USBDEVFS_DISCONNECT_CLAIM,
    USBDEVFS_GET_SPEED,
    FIONBIO as u32,
    FIOCLEX as u32,
];

/// File and descriptor I/O for `guesthouse-kosm-helper usb-helper`.
///
/// `openat` is strictly Landlock-confined to `/dev/bus/usb` device nodes (or zero paths when no
/// USB bus exists). Explicitly omits host path-stat and directory-listing syscalls (`newfstatat`,
/// `statx`, `getdents64` — closing read-only host path-existence oracles), `memfd_create`, all
/// path-mutation calls (`unlink*`, `rename*`, `mkdir*`, `rmdir`, `symlink*`, `link*`, `creat`),
/// and all metadata-mutation calls (`chmod`, `fchmod`, `fchmodat`, `fchmodat2`, `utimensat`,
/// `chown*`, `truncate*`).
const USB_HELPER_FILE_IO: &[c_long] = &[
    SYS_openat,
    SYS_read,
    SYS_pread64,
    SYS_readv,
    SYS_write,
    SYS_pwrite64,
    SYS_writev,
    SYS_lseek,
    SYS_close,
    SYS_fstat,
    SYS_fcntl,
    SYS_dup,
    #[cfg(target_arch = "x86_64")]
    SYS_dup2,
    SYS_dup3,
    #[cfg(target_arch = "x86_64")]
    SYS_pipe,
    SYS_pipe2,
];

/// Strict allow-list seccomp-BPF filter for the out-of-process `guesthouse-kosm-helper`
/// `usb-helper` worker (`usb-sup.sock` is pre-bound before jail entry).
///
/// Must be constructed inside the `usb-helper` process (its `tgkill` rule pins `tgid` to
/// `std::process::id()`). Permits `ioctl` exclusively for the exact Linux `usbdevice_fs.h`
/// request numbers used by `UsbFsBackend` (`USBDEVFS_CONTROL`, `USBDEVFS_SUBMITURB`,
/// `USBDEVFS_DISCARDURB`, `USBDEVFS_REAPURBNDELAY`, `USBDEVFS_RESETEP`, `USBDEVFS_SETINTERFACE`, `USBDEVFS_SETCONFIGURATION`,
/// `USBDEVFS_CLAIMINTERFACE`, `USBDEVFS_RELEASEINTERFACE`, `USBDEVFS_IOCTL`, `USBDEVFS_RESET`,
/// `USBDEVFS_DISCONNECT_CLAIM`, `USBDEVFS_GET_SPEED`), `FIONBIO`, and `FIOCLEX`; Landlock-confined
/// `openat` + descriptor I/O (zero path-stat/dir-listing syscalls, zero path or metadata
/// mutations, zero `memfd_create`); pre-bound Unix socket ops (`accept`/`accept4`/`getsockopt`/
/// `setsockopt`/`recvmsg`/`sendmsg`/`recvfrom`/`sendto`/`shutdown`) with **zero** `socket`/
/// `socketpair`/`connect`/`bind`/`listen`; W^X (`PROT_EXEC == 0`) memory ops; self-only
/// `prlimit64(pid == 0)` and `tgkill`; thread-only `clone` without namespaces (`clone3` ->
/// `ENOSYS`); and read-only/naming `prctl`. Blocks all unpinned `'U'` ioctls, network and Unix
/// socket creation, outbound connections, KVM/DRM/NVIDIA/TUN ioctls, `newfstatat`/`statx`/
/// `getdents64`, `execve`/`execveat`, `fork`/`vfork`, `ptrace`, `io_uring_*`, `unshare`/`setns`,
/// `mount`/`umount2`, `kill`, `bpf`, and `PROT_EXEC` mappings with `EPERM`.
pub fn kosm_usb_helper() -> Filter {
    // Only the exact pinned Linux `usbfs` ioctl numbers used by `UsbFsBackend` plus
    // non-blocking/CLOEXEC flags. Every other ioctl — including unpinned `'U'` ioctls
    // (`USBDEVFS_BULK`, `USBDEVFS_DISCSIGNAL`), KVM (`0xAE`), DRM (`'d'`), NVIDIA (`'F'`),
    // TUN (`'T'`), and `TIOCSTI` — fails closed with `EPERM`.
    let mut rules: Vec<Rule> = USB_HELPER_IOCTLS
        .iter()
        .map(|&cmd| Rule::when(SYS_ioctl, Condition::Equals(1, cmd), Action::Allow))
        .collect();

    push_fcntl_refusals(&mut rules);

    for calls in [USB_HELPER_FILE_IO, PREOPENED_SOCKET_OPS, EVENTS_TIMERS, THREADS_SIGNALS] {
        rules.extend(all(calls, Action::Allow));
    }

    push_wx_memory_rules(&mut rules);

    // Permit `prlimit64` only on self (`pid == 0`).
    rules.push(Rule::when(SYS_prlimit64, Condition::Equals(0, 0), Action::Allow));

    push_thread_and_prctl_rules(&mut rules);

    Filter { rules, otherwise: Action::Fail(EPERM) }
}
