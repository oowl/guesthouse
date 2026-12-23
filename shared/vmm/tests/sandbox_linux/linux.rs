// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod drives;
mod files;
mod ioctls;
mod net_audio;
mod nvfwd;
mod probes;
mod usb;
mod virgl;
mod vmm;

use drives::{handed_drives_and_moved_threads, run_handed_drives_and_moved_threads_child};
use files::run_kosm_fs_supervisor_child;
use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message};
use guesthouse_kosm_bus_proto::KOSM_BUS_MSIX_TABLE_OFFSET;
use guesthouse_nbd_server::{BlockDevice, BlockError, serve};
use guesthouse_vmm::control::qmp_input::BoundInputSocket;
use guesthouse_vmm::devices::gpupv::{
    GPUPV_VMBUS_WINDOW_BASE, GPUPV_VMBUS_WINDOW_SIZE, GpupvChannelConfig, GpupvChannelDevice,
    GpupvIomemWindow,
};
use guesthouse_vmm::devices::ramfb::{
    DRM_FORMAT_XRGB8888, FrameSocketRamFbSink, RAMFB_CFG_SIZE, RAMFB_FW_CFG_FILE, RamFb, RamFbConfig,
    RamFbFrameSink,
};
use guesthouse_vmm::devices::vmbus::{
    HvTimeSync, NoopSynicBackend, VMBUS_DEFAULT_IRQ, VmbusBridge, VmbusDevice,
};
use guesthouse_vmm::machine::{HandedDrive, HandedDriveKind};
use guesthouse_vmm::os::{
    EventPoller, PollEvent, WakePipe, create_guest_ram_fd, discard_guest_ram, host_page_size,
    punch_hole_file, sync_file_barrier, verify_peer_euid,
};
use guesthouse_vmm::pci::{NvfwdProxyConfig, NvfwdProxyPci, PCI_COMMAND_MEMORY, PciEcamDevice};
use guesthouse_vmm::sandbox::{
    NamespaceIsolation, SandboxStatus, enter_strict, enter_strict_with_drives, try_unshare_vmm_namespaces,
};
use guesthouse_vmm::storage::{BlockBackend, BlockFlushMode, IoUringBlockBackend, open_handed_drive};
use guesthouse_vmm::traits::{
    AccelStats, BlockStats, Stage2Mapper, VmClock, VmControlTarget, VmStatus, VmmInputEvent,
};
use guesthouse_vmm::virtio::{VirtioGpuConfig, VirtioGpuDevice, VirtioPciDevice};
use guesthouse_vmm::{
    FakeIrqSink, FakeStage2Mapper, FwCfg, GuestMemory, IrqEvent, KosmBusPci, KosmBusPciConfig, MmioDevice,
    PciBdf, PciBus, VmmError,
};
use ioctls::{
    DMA_BUF_IOCTL_SYNC, DRM_IOCTL_VERSION, KVM_GET_API_VERSION, KVM_HYPERV_EVENTFD, KVM_IRQFD,
    KVM_SET_GSI_ROUTING, NVIDIA_RM_IOCTL, TUNSETIFF_IOCTL, USBDEVFS_ARBITRARY_99, USBDEVFS_BULK,
    USBDEVFS_CLAIMINTERFACE, USBDEVFS_CONNECT, USBDEVFS_CONTROL, USBDEVFS_DISCARDURB,
    USBDEVFS_DISCONNECT_CLAIM, USBDEVFS_DISCSIGNAL, USBDEVFS_GET_SPEED, USBDEVFS_IOCTL,
    USBDEVFS_REAPURBNDELAY, USBDEVFS_RELEASEINTERFACE, USBDEVFS_RESET, USBDEVFS_RESETEP,
    USBDEVFS_SETCONFIGURATION, USBDEVFS_SETINTERFACE, USBDEVFS_SUBMITURB, UVM_DEINITIALIZE_IOCTL,
    UVM_INITIALIZE_IOCTL, UVM_IS_8_SUPPORTED_IOCTL,
};
use kosm_bus_host::{
    AudioConfig, AudioHelperConfig, AudioHelperServer, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_INPUT,
    KOSM_BUS_HOST_SVC_NET, KOSM_BUS_HOST_SVC_STREAM, NetConfig, NetHelperConfig, NetHelperServer,
};
use net_audio::{
    run_kosm_audio_helper_child, run_kosm_net_helper_bridged_child, run_kosm_net_helper_child,
    run_kosm_net_helper_with_guestfwd_child,
};
use nvfwd::{nvfwd_sensord_confinement, nvfwd_worker_confinement};
use probes::{
    run_negative_probes, run_positive_disk_probe, run_positive_ipc_probe, run_positive_memfd_probe,
    run_positive_poller_probe, run_positive_thread_inheritance_probe,
};
use std::ffi::c_char;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use usb::run_kosm_usb_helper_child;
use virgl::{virgl_worker_confinement, virgl_worker_native_confinement, virgl_worker_software_confinement};
use vmm::{
    run_kosm_bus_deferred_enter_strict_child, run_positive_preopened_io_uring_probe,
    run_positive_ramfb_frame_socket_probe, vmm_strict_gpu_worker_deferred_start_workers,
    vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices,
    vmm_strict_vmbus_deferred_start_workers,
};

/// Linux `fchmodat2` (same number on every architecture; `libc` lacks it on some targets).
const SYS_FCHMODAT2: libc::c_long = 452;

/// `chmod`, or `fchmodat` where the kernel has no `chmod` (`aarch64`).
///
/// # Safety
/// Every path must be a valid NUL-terminated string.
unsafe fn sys_chmod(path: *const c_char, mode: libc::mode_t) -> libc::c_long {
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(target_arch = "x86_64")]
    return unsafe { libc::syscall(libc::SYS_chmod, path, mode) };
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(not(target_arch = "x86_64"))]
    return unsafe { libc::syscall(libc::SYS_fchmodat, libc::AT_FDCWD, path, mode) };
}

/// `mkdir`, or `mkdirat` where the kernel has no `mkdir` (`aarch64`).
///
/// # Safety
/// Every path must be a valid NUL-terminated string.
unsafe fn sys_mkdir(path: *const c_char, mode: libc::mode_t) -> libc::c_long {
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(target_arch = "x86_64")]
    return unsafe { libc::syscall(libc::SYS_mkdir, path, mode) };
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(not(target_arch = "x86_64"))]
    return unsafe { libc::syscall(libc::SYS_mkdirat, libc::AT_FDCWD, path, mode) };
}

/// `rename`, or `renameat2` where the kernel has no `rename` (`aarch64`).
///
/// # Safety
/// Every path must be a valid NUL-terminated string.
unsafe fn sys_rename(from: *const c_char, to: *const c_char) -> libc::c_long {
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(target_arch = "x86_64")]
    return unsafe { libc::syscall(libc::SYS_rename, from, to) };
    // SAFETY: the caller passes valid NUL-terminated paths.
    #[cfg(not(target_arch = "x86_64"))]
    return unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from, libc::AT_FDCWD, to, 0) };
}

const SUBPROC_ENV: &str = "GH_VMM_SANDBOX_LINUX_MODE";
const SUBPROC_DIR_ENV: &str = "GH_VMM_SANDBOX_LINUX_DIR";
const JAIL_ENV_VAR: &str = "GUESTHOUSE_JAIL";
const JAIL_ENV_OFF: &str = "off";

pub(super) fn main() {
    if let Ok(mode) = std::env::var(SUBPROC_ENV) {
        run_child(&mode);
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");

    // Subprocess 1: real strict Landlock + vmm_strict seccomp-BPF enforcement (negative + positive).
    let dir1 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "enforce", dir1.path(), None);
    assert!(dir1.path().join("other.pid").exists(), "sibling other.pid must not have been unlinked");
    assert!(
        !dir1.path().join("created-in-jail.txt").exists(),
        "jail must have prevented creating files in tempdir"
    );

    // Subprocess 2: optional best-effort unprivileged namespaces + strict Landlock + seccomp.
    let dir2 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "namespaces_and_enforce", dir2.path(), None);
    assert!(dir2.path().join("other.pid").exists(), "sibling other.pid must not have been unlinked");

    // Subprocess 3: GUESTHOUSE_JAIL=off disables ONLY in debug builds; release ignores it.
    let dir3 = tempfile::tempdir().expect("tempdir");
    let mode3 = if cfg!(debug_assertions) { "disabled" } else { "enforce" };
    run_subprocess(&exe, mode3, dir3.path(), Some(JAIL_ENV_OFF));

    // Subprocess 4..9: real kernel verification of `kosm_net_helper`,
    // `kosm_net_helper_bridged`, `kosm_net_helper_with_guestfwd`, `kosm_audio_helper`,
    // `kosm_fs_supervisor`, and `kosm_usb_helper`.
    let dir4 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_net_helper", dir4.path(), None);
    let dir4b = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_net_helper_bridged", dir4b.path(), None);
    let dir4g = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_net_helper_with_guestfwd", dir4g.path(), None);
    let dir5 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_audio_helper", dir5.path(), None);
    let dir6 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_fs_supervisor", dir6.path(), None);
    let dir6u = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "kosm_usb_helper", dir6u.path(), None);

    // Subprocess 7: deferred KosmBusPci (`INPUT | STREAM | NET | AUDIO`) backed by
    // out-of-process `NetHelperServer` + `AudioHelperServer` running in this parent process,
    // proving zero threads exist in the child before `enter_strict()` and `start_workers()`,
    // `audio_mixer`, and `vm_state_change` operate cleanly inside `vmm_strict`.
    {
        let dir7 = tempfile::tempdir().expect("tempdir");
        let helper_dir = dir7.path().join("helpers");
        fs::create_dir_all(&helper_dir).expect("create helper_dir");
        let net_sock = helper_dir.join("net-sup.sock");
        let audio_sock = helper_dir.join("audio-sup.sock");
        let _net_helper = NetHelperServer::start(NetHelperConfig {
            socket_path: net_sock,
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: None,
        })
        .expect("start parent NetHelperServer");
        let _audio_helper = AudioHelperServer::start(AudioHelperConfig {
            socket_path: audio_sock,
            mic_socket_path: None,
            sample_rate: 48_000,
            channels: 2,
            initial_volume: 204,
            initial_muted: false,
            enable_capture: false,
        })
        .expect("start parent AudioHelperServer");
        run_subprocess(&exe, "kosm_bus_deferred_enter_strict", dir7.path(), None);
    }

    // Subprocess 8: GPU-PV `MAP_FIXED` DMA-BUF overlay + `recvmsg(MSG_CMSG_CLOEXEC)`
    // `SCM_RIGHTS` reception inside live `vmm_strict`, while `PROT_EXEC`, GPU devices,
    // `/etc/passwd`, new sockets, and DRM/NVIDIA ioctls all fail closed.
    let dir8 = tempfile::tempdir().expect("tempdir");
    run_subprocess(
        &exe,
        "vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices",
        dir8.path(),
        None,
    );

    // Subprocess 9: Deferred `VmbusBridge` + `HvTimeSync` + GPU-PV channels preserve
    // single-threaded pre-jail invariant (`only_thread() == Ok(true)`), then start workers
    // and shut down cleanly inside live `vmm_strict`.
    let dir9 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "vmm_strict_vmbus_deferred_start_workers", dir9.path(), None);

    // Subprocess 10: `nvfwd_worker_confinement` (Landlock + `filters::nvfwd_worker(false)`).
    let dir10 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "nvfwd_worker_confinement", dir10.path(), None);

    // Subprocess 10b: `nvfwd_sensord_confinement` (Landlock + `filters::nvfwd_sensord()`).
    let dir10b = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "nvfwd_sensord_confinement", dir10b.path(), None);

    // Subprocess 11: `virgl_worker_confinement` (Landlock + `filters::virgl_worker(true)`).
    let dir11 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "virgl_worker_confinement", dir11.path(), None);

    // Subprocess 11a: Native `virgl_worker_native_confinement`
    // (Landlock + `filters::virgl_worker(false)` — pinned `tgkill`, no exec/fork/socketpair).
    let dir11a = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "virgl_worker_native_confinement", dir11a.path(), None);

    // Subprocess 11b: `virgl_worker_software_confinement`
    // (zero-grant Landlock + strict W^X `filters::virgl_worker_software()`).
    let dir11b = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "virgl_worker_software_confinement", dir11b.path(), None);

    // Subprocess 12: `vmm_strict_gpu_worker_deferred_start_workers` — proves deferred
    // `NvfwdProxyPci` and `VirtioGpuDevice` keep `only_thread() == Ok(true)`, enter `vmm_strict`,
    // start workers cleanly, and keep GPU device paths & ioctls denied with EPERM inside VMM.
    let dir12 = tempfile::tempdir().expect("tempdir");
    run_subprocess(&exe, "vmm_strict_gpu_worker_deferred_start_workers", dir12.path(), None);

    // Subprocess 13: a VMM handed whole drives and partitions, whose vCPU threads the app moves from
    // outside, in and out of namespaces of its own.
    for mode in ["handed_drives_and_moved_threads", "handed_drives_and_moved_threads_in_namespaces"] {
        handed_drives_and_moved_threads(&exe, mode);
    }

    println!(
        "sandbox_linux: enforce + namespaces_and_enforce + env-override ({mode3}) + kosm_net_helper + kosm_net_helper_bridged + kosm_net_helper_with_guestfwd + kosm_audio_helper + kosm_fs_supervisor + kosm_usb_helper + kosm_bus_deferred_enter_strict + vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices + vmm_strict_vmbus_deferred_start_workers + nvfwd_worker_confinement + nvfwd_sensord_confinement + virgl_worker_confinement + virgl_worker_native_confinement + virgl_worker_software_confinement + vmm_strict_gpu_worker_deferred_start_workers + handed_drives_and_moved_threads passed"
    );
}

fn run_subprocess(exe: &Path, mode: &str, dir: &Path, jail_env: Option<&str>) {
    let mut cmd = Command::new(exe);
    cmd.env(SUBPROC_ENV, mode).env(SUBPROC_DIR_ENV, dir);
    match jail_env {
        Some(val) => {
            cmd.env(JAIL_ENV_VAR, val);
        }
        None => {
            cmd.env_remove(JAIL_ENV_VAR);
        }
    }
    let out = cmd.output().unwrap_or_else(|e| panic!("spawn linux sandbox {mode} subprocess: {e}"));
    assert!(
        out.status.success(),
        "{mode} subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_eperm(err: &io::Error, context: &str) {
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EPERM),
        "{context}: expected EPERM ({}), got {err:?}",
        libc::EPERM
    );
}

fn assert_denied(err: &io::Error, context: &str) {
    assert!(
        matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)),
        "{context}: expected EPERM/EACCES, got {err:?}"
    );
    assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{context}: expected PermissionDenied");
}

fn run_child(mode: &str) {
    let raw_dir = PathBuf::from(std::env::var_os(SUBPROC_DIR_ENV).expect("SUBPROC_DIR_ENV"));
    let real_dir = fs::canonicalize(&raw_dir).expect("canonicalize dir");
    let own_file = real_dir.join("vmm.pid");
    let other_file = real_dir.join("other.pid");
    fs::write(&own_file, "42\n").expect("write own_file");
    fs::write(&other_file, "99\n").expect("write other_file");

    if mode == "disabled" {
        let status = enter_strict(&[own_file.as_path()]).expect("enter_strict disabled");
        assert_eq!(status, SandboxStatus::DisabledByEnv);
        assert!(File::open("/etc/passwd").is_ok());
        return;
    }

    if mode.starts_with("handed_drives_and_moved_threads") {
        run_handed_drives_and_moved_threads_child(mode.ends_with("_in_namespaces"));
        return;
    }
    if mode == "kosm_net_helper" {
        run_kosm_net_helper_child(&real_dir);
        return;
    }
    if mode == "kosm_net_helper_bridged" {
        run_kosm_net_helper_bridged_child(&real_dir);
        return;
    }
    if mode == "kosm_net_helper_with_guestfwd" {
        run_kosm_net_helper_with_guestfwd_child(&real_dir);
        return;
    }
    if mode == "kosm_audio_helper" {
        run_kosm_audio_helper_child(&real_dir);
        return;
    }
    if mode == "kosm_fs_supervisor" {
        run_kosm_fs_supervisor_child(&real_dir);
        return;
    }
    if mode == "kosm_usb_helper" {
        run_kosm_usb_helper_child(&real_dir);
        return;
    }
    if mode == "kosm_bus_deferred_enter_strict" {
        run_kosm_bus_deferred_enter_strict_child(&real_dir);
        return;
    }
    if mode == "vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices" {
        vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices();
        return;
    }
    if mode == "vmm_strict_vmbus_deferred_start_workers" {
        vmm_strict_vmbus_deferred_start_workers();
        return;
    }
    if mode == "nvfwd_worker_confinement" {
        nvfwd_worker_confinement(&real_dir);
        return;
    }
    if mode == "nvfwd_sensord_confinement" {
        nvfwd_sensord_confinement(&real_dir);
        return;
    }
    if mode == "virgl_worker_confinement" {
        virgl_worker_confinement(&real_dir);
        return;
    }
    if mode == "virgl_worker_native_confinement" {
        virgl_worker_native_confinement(&real_dir);
        return;
    }
    if mode == "virgl_worker_software_confinement" {
        virgl_worker_software_confinement(&real_dir);
        return;
    }
    if mode == "vmm_strict_gpu_worker_deferred_start_workers" {
        vmm_strict_gpu_worker_deferred_start_workers();
        return;
    }

    assert!(mode == "enforce" || mode == "namespaces_and_enforce", "unknown sandbox_linux test mode: {mode}");

    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        let err = enter_strict(&[own_file.as_path()])
            .expect_err("must fail closed without Landlock ABI >= 4 and seccomp");
        assert!(err.contains("Landlock") || err.contains("seccomp"), "unexpected error: {err}");
        return;
    }

    // Pre-open every resource a confined `guesthouse-vmm` receives prior to entering jail:
    // 1. Raw disk FD (64 KiB)
    let disk_path = real_dir.join("disk.raw");
    let disk_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&disk_path)
        .expect("open pre-opened raw disk");
    let disk_len: u64 = 64 * 1024;
    disk_file.set_len(disk_len).expect("size raw disk");

    // 2. Sealed guest RAM memfd
    let mem_size = 4 * host_page_size();
    let memfd = create_guest_ram_fd(mem_size).expect("create sealed memfd");

    // 3. Loopback TCP listener for the negative connect probe
    let tcp_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let tcp_addr = tcp_listener.local_addr().expect("local_addr");

    // 4. Pre-bound Unix listener with a pre-connected client queued in the listen backlog,
    //    plus a pre-connected Unix stream pair for post-jail IPC probes.
    let unix_sock_path = real_dir.join("vmm.sock");
    let unix_listener = UnixListener::bind(&unix_sock_path).expect("bind UnixListener");
    let mut unix_client = UnixStream::connect(&unix_sock_path).expect("pre-connect Unix client");
    unix_client.write_all(b"hello-vmm").expect("queue greeting before jail");
    let (pair_a, pair_b) = UnixStream::pair().expect("UnixStream::pair before jail");

    // 5. Pre-open a restricted `IoUringBlockBackend` BEFORE `enter_strict()` so post-jail
    //    I/O works solely via `io_uring_enter` while `io_uring_setup` is blocked with EPERM.
    let uring_disk_path = real_dir.join("uring-disk.raw");
    fs::write(&uring_disk_path, vec![0u8; 64 * 1024]).expect("create uring disk");
    let uring_backend =
        IoUringBlockBackend::open(&uring_disk_path, "jail-uring".into(), BlockFlushMode::Full, false, false)
            .ok();

    // 6. Pre-bind `FrameSocketRamFbSink` BEFORE `enter_strict()` and queue a viewer connection
    //    so `accept4` + `SO_PEERCRED` + `Hello` + `memfd_create` + `mmap` + `sendmsg(SCM_RIGHTS)`
    //    execute end-to-end inside `vmm_strict`.
    let frame_sock_path = real_dir.join("frames.sock");
    let frame_sink = Arc::new(
        FrameSocketRamFbSink::bind(&frame_sock_path).expect("bind FrameSocketRamFbSink before jail"),
    );
    let frame_viewer =
        FrameSocket::connect(&frame_sock_path).expect("connect FrameSocket viewer before jail");

    if mode == "namespaces_and_enforce" {
        // SAFETY: `geteuid` takes no arguments and never fails.
        let uid_before = unsafe { libc::geteuid() };
        let net_ns_before = fs::read_link("/proc/self/ns/net").ok();
        let user_ns_before = fs::read_link("/proc/self/ns/user").ok();
        let ns = try_unshare_vmm_namespaces().expect("try_unshare_vmm_namespaces must not error");
        match ns {
            NamespaceIsolation::Active { user, net, ipc, uts } => {
                assert!(user && net && ipc && uts);
                // SAFETY: `geteuid` takes no arguments and never fails.
                let uid_after = unsafe { libc::geteuid() };
                assert_eq!(uid_after, uid_before, "1:1 uid_map must preserve calling euid");
                if let (Some(before), Ok(after)) = (net_ns_before, fs::read_link("/proc/self/ns/net")) {
                    assert_ne!(before, after, "CLONE_NEWNET must switch network namespace");
                }
                if let (Some(before), Ok(after)) = (user_ns_before, fs::read_link("/proc/self/ns/user")) {
                    assert_ne!(before, after, "CLONE_NEWUSER must switch user namespace");
                }
                // Verify all capabilities inside the user namespace were dropped via capset(0).
                let status_text = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
                for cap_key in ["CapEff:", "CapPrm:", "CapInh:"] {
                    let val = status_text
                        .lines()
                        .find_map(|line| line.strip_prefix(cap_key))
                        .map(str::trim)
                        .unwrap_or_else(|| panic!("missing {cap_key} in /proc/self/status"));
                    assert_eq!(
                        val, "0000000000000000",
                        "try_unshare_vmm_namespaces must drop {cap_key} to 0, got {val}"
                    );
                }
            }
            NamespaceIsolation::Unavailable { reason } => {
                assert!(!reason.is_empty(), "Unavailable must carry a diagnostic reason");
            }
        }
    }

    // Enter strict confinement (zero-grant Landlock + vmm_strict seccomp-BPF).
    let raw_own = raw_dir.join("vmm.pid");
    let status = enter_strict(&[raw_own.as_path()]).expect("enter_strict applied");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });

    // Verify kernel confinement flags on the main thread (including non-dumpable).
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // === NEGATIVE PROBES ===
    let disk_fd = disk_file.as_raw_fd();
    run_negative_probes(&real_dir, &other_file, tcp_addr, disk_fd);

    // === POSITIVE PROBES ===
    run_positive_disk_probe(&disk_file, disk_len);
    run_positive_poller_probe();
    if let Some(ref backend) = uring_backend {
        run_positive_preopened_io_uring_probe(backend);
    }
    run_positive_ramfb_frame_socket_probe(&frame_sink, &frame_viewer);
    run_positive_memfd_probe(&memfd, mem_size);
    run_positive_ipc_probe(&unix_listener, &mut unix_client, &pair_a, &pair_b);
    run_positive_thread_inheritance_probe(disk_fd);

    drop(tcp_listener);
}

fn make_unix_sockaddr(path: &Path) -> (libc::sockaddr_un, libc::socklen_t) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: zeroed `sockaddr_un` is valid before setting `sun_family` and `sun_path`.
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    assert!(bytes.len() < sa.sun_path.len(), "unix path too long: {}", path.display());
    for (dst, &src) in sa.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    (sa, len)
}

fn assert_wx_denied_and_rw_allowed(context: &str) {
    let page = host_page_size();

    // Denied: `mmap` with `PROT_EXEC` (both RX and RWX) must return `EPERM`.
    for prot in [libc::PROT_READ | libc::PROT_EXEC, libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC] {
        // SAFETY: anonymous mapping rejected by seccomp with EPERM before allocation.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), page, prot, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0)
        };
        assert_eq!(ptr, libc::MAP_FAILED, "{context}: mmap(prot={prot:#x}) must fail");
        assert_eperm(&io::Error::last_os_error(), &format!("{context} mmap(PROT_EXEC)"));
    }

    // Allowed: normal `PROT_READ | PROT_WRITE` anonymous mapping succeeds.
    // SAFETY: anonymous RW page mapping unmapped cleanly below.
    let rw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(rw, libc::MAP_FAILED, "{context}: mmap(PROT_READ|PROT_WRITE) must succeed");

    // Denied: `mprotect` adding `PROT_EXEC` must return `EPERM`.
    for prot in [libc::PROT_READ | libc::PROT_EXEC, libc::PROT_EXEC] {
        // SAFETY: `rw` is a valid page-aligned mapping; seccomp rejects with EPERM.
        let rc = unsafe { libc::mprotect(rw, page, prot) };
        assert_eq!(rc, -1, "{context}: mprotect(prot={prot:#x}) must fail");
        assert_eperm(&io::Error::last_os_error(), &format!("{context} mprotect(PROT_EXEC)"));
    }

    // Allowed: `mprotect(..., PROT_READ)` without `PROT_EXEC` succeeds.
    // SAFETY: `rw` is a valid page-aligned mapping.
    assert_eq!(
        unsafe { libc::mprotect(rw, page, libc::PROT_READ) },
        0,
        "{context}: mprotect(PROT_READ) must succeed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: `rw` was returned by `mmap` with length `page`.
    assert_eq!(unsafe { libc::munmap(rw, page) }, 0);
}

fn assert_execve_eperm(context: &str) {
    let bin = c"/bin/true";
    let argv: [*const c_char; 2] = [bin.as_ptr(), std::ptr::null()];
    let envp: [*const c_char; 1] = [std::ptr::null()];
    // SAFETY: static NUL-terminated path and null-terminated argv/envp arrays.
    let exec_rc = unsafe { libc::execve(bin.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
    assert_eq!(exec_rc, -1, "{context}: execve(/bin/true) must fail");
    assert_eperm(&io::Error::last_os_error(), context);
}

fn assert_confined_thread_flags() {
    // SAFETY: read-only prctl queries taking no pointers.
    let nnp = unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) };
    assert_eq!(nnp, 1, "PR_GET_NO_NEW_PRIVS must be 1 inside strict Linux jail");

    // SAFETY: read-only prctl query taking no pointers.
    let seccomp_mode = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) };
    assert_eq!(seccomp_mode, 2, "PR_GET_SECCOMP must be 2 (SECCOMP_MODE_FILTER) inside strict jail");
}

fn assert_vmm_non_dumpable() {
    // SAFETY: read-only prctl query taking no pointers.
    let dumpable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
    assert_eq!(dumpable, 0, "PR_GET_DUMPABLE must be 0 inside strict VMM jail");
}
