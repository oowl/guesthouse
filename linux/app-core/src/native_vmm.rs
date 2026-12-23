//! Launch planner for the native Linux x86_64 KVM hypervisor (`guesthouse-vmm`) and its
//! out-of-process companion workers (`guesthouse-kosm-helper`, `guesthouse-nvfwd-worker`, and
//! `guesthouse-virgl-worker`).
//!
//! Every CLI flag emitted here is verified against `shared/vmm/src/machine/cli.rs` (including
//! the Hyper-V / VMBus / GPU-PV flags and those of the graphics workers),
//! `mac/kosm-bus-host/src/bin/kosm_helper/linux.rs`, `linux/nvfwd-worker`, and
//! `linux/virgl-worker`. Nothing in this module spawns processes, so launch plans can be
//! thoroughly unit-tested as data.

use crate::daemon;
use crate::disk_image::header::looks_like_qcow2;
use crate::failure::{Failure, Result};
use crate::gpu_identity::PciIdentity;
use crate::gpu_maker::GpuMaker;
use crate::input::INPUT_SOCKET;
use crate::linux::amd::AmdMode;
use crate::linux::card::ForwardedCard;
use crate::machine::{Kind, Machine};
use crate::network::{DEFAULT_MAC, GUEST_AGENT_PORT, GUEST_APP_WINDOWS_PORT, GUEST_FILES_PORT, Protocol};
use crate::vcpu_pin::cpu_list_in_order;
use crate::vm_args::{
    AmdBoot, Boot, FRAMES_PREFIX, RENDER_SERVER, UbuntuBoot, VmPlan, program_on_path, ssh_port,
};
use crate::vmm_backend::{NativeVmmBinaries, is_executable_file};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::guest_memory::{WINDOW_BASE, WINDOW_SIZE, window_base};
use guesthouse_daemon::handover::Part;
use guesthouse_plugins_core::PortKind;
use guesthouse_remote_view_core::PORT as REMOTEMAN_PORT;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

mod bwrap;
mod disks;
mod firmware;
mod net;
mod ports;
mod reach;
mod serial;
pub(crate) mod serial_ports;
pub(crate) mod share;
mod workers;

use bwrap::{apparmor_restricts_unprivileged_userns, find_bwrap};
pub(crate) use disks::has_host_drive;
use disks::{disk_arguments, is_qcow2_extension, resolve_raw_extra_disk, validate_raw_disks};
use firmware::{build_native_tpm, resolve_fw_cfg_file};
pub(crate) use firmware::{resolve_native_firmware_path, validate_and_resolve_firmware};
use net::Card;
pub(crate) use net::card_problem;
use ports::allocate_native_forwards;
use reach::{GuestReach, build_bridge_helper, build_net_helper};
use serial::serial_log;
use workers::{
    build_audio_helper, build_fs_helper, build_nvfwd_worker, build_usb_helper, build_virgl_worker,
};

/// Native `guesthouse-vmm` self-managed PID file inside `<run>`.
pub const VMM_PID_FILE: &str = "vmm.pid";

/// App-owned `(pid, start_time)` note for the native `guesthouse-vmm` process in `<notes>`.
pub const VMM_NOTE_FILE: &str = "vmm.note";

/// Private host-to-guest forward table for a native `guesthouse-vmm` run inside `<run>`.
pub const NATIVE_FORWARDS_FILE: &str = "native-forwards.json";

/// The guest's screen as `guesthouse-screen` and `mcp-screen` look for it inside `<run>`. It has one owner:
/// `guesthouse-daemon` for a Windows guest on the card, `guesthouse-virgl-worker` for a guest on that one,
/// and otherwise `guesthouse-vmm` with its `ramfb`.
pub const FRAME_SOCKET: &str = "frames.sock";

/// Where `guesthouse-vmm` shows its `ramfb`, the firmware's and the boot's picture, beside a daemon that
/// has [`FRAME_SOCKET`]. A VMM given that one too finds it in use and does not start.
pub const BOOT_FRAME_SOCKET: &str = "boot-frames.sock";

/// Interactive COM1 serial Unix stream socket inside `<run>`.
pub const SERIAL_SOCKET: &str = "serial.sock";

/// Dedicated `0o700` subdirectory inside `<run>` isolating native `swtpm`'s socket and log
/// from sibling VMM and helper sockets under Landlock directory grants.
pub const TPM_SUBDIR: &str = "tpm";

/// `swtpm` Unix control socket filename inside `<run>/tpm/`.
pub const TPM_SOCKET: &str = "tpm.sock";

/// `swtpm` internal log filename inside `<run>/tpm/`.
pub const SWTPM_LOG: &str = "swtpm.log";

/// Capped stdout/stderr log for native `swtpm` / `swtpm-jail` inside `<run>`.
pub const KOSM_SWTPM_LOG: &str = "kosm-swtpm.log";

/// App-owned `(pid, start_time)` note files for companion helpers and GPU workers inside `<notes>`.
pub const KOSM_NET_PID_FILE: &str = "kosm-net.pid";

pub const KOSM_BRIDGE_PID_FILE: &str = "kosm-bridge.pid";
pub const KOSM_AUDIO_PID_FILE: &str = "kosm-audio.pid";
pub const KOSM_FS_PID_FILE: &str = "kosm-fs.pid";
pub const KOSM_USB_PID_FILE: &str = "kosm-usb.pid";
pub const KOSM_SWTPM_PID_FILE: &str = "kosm-swtpm.pid";
pub const NVFWD_PID_FILE: &str = "nvfwd.pid";
pub const VIRGL_PID_FILE: &str = "virgl.pid";

/// Out-of-process `guesthouse-kosm-helper` and GPU worker socket filenames inside `<run>`.
/// The net helper with the host's forwards has this socket whatever the machine's network, as
/// [`crate::guest_end`] knows it by that. A bridge's helper is a second one, with its own.
pub const NET_HELPER_SOCKET: &str = "kosm-net.sock";

pub const BRIDGE_HELPER_SOCKET: &str = "kosm-bridge.sock";

/// Capped stdout/stderr log for a bridge's net helper inside `<run>`.
pub const KOSM_BRIDGE_LOG: &str = "kosm-bridge.log";

pub const AUDIO_HELPER_SOCKET: &str = "kosm-audio.sock";
pub const FS_HELPER_SOCKET: &str = "kosm-fs.sock";
pub const USB_HELPER_SOCKET: &str = "kosm-usb.sock";
pub const NVFWD_WORKER_SOCKET: &str = "nvfwd.sock";
pub const VIRGL_WORKER_SOCKET: &str = "virgl.sock";

/// Capped stdout/stderr logs for companion Linux GPU workers inside `<run>`.
pub const NVFWD_WORKER_LOG: &str = "nvfwd-worker.log";

pub const VIRGL_WORKER_LOG: &str = "virgl-worker.log";

/// `guesthouse-nvfwd-worker` RM/UVM call log inside `<run>`.
pub const NVFWD_CALLS_LOG: &str = "calls.log";

/// `guesthouse-nvfwd-worker` frame socket and display page inside `<run>`.
pub const NVFWD_SHOW_SOCKET: &str = "show.sock";

pub const NVFWD_SHOW_DISPLAY: &str = "show.display";

/// Shader cache subdirectory inside `<run>` for `guesthouse-virgl-worker` (matches `amd.rs`).
pub const VIRGL_SHADER_CACHE_DIR: &str = "cache";

/// Default `nvfwd` PCIe BAR 4 window size in GiB (`--nvfwd-win-gb`).
pub const NVFWD_WINDOW_GIB: u64 = 64;

/// Default VirtIO-GPU host-visible SHM BAR size in MiB (8 GiB, matching `amd.rs` `hostmem=8G`).
pub const VIRGL_HOSTMEM_MB: u64 = 8192;

/// Default GPU-PV render adapter LUID (matches `shared/vmm/src/pci/gpupv.rs`).
pub const GPUPV_RENDER_DEFAULT_LUID: u64 = 0x0000_0001_0000_0abc;

/// Default GPU-PV render interface version (matches `shared/vmm/src/pci/gpupv.rs` & QEMU args).
pub const GPUPV_RENDER_INTERFACE_VERSION: u32 = 43;

/// Default GPU-PV host capabilities bitmask (bit 0: page-list mapping instead of GPADL).
pub const GPUPV_RENDER_HOST_CAPABILITIES: u32 = 1;

/// Default GPU-PV vGPU VMBus channel instance GUID (matches `shared/vmm/src/devices/gpupv/mod.rs`).
pub const GPUPV_VGPU_INSTANCE_GUID: &str = "7a1e2f30-4c55-4d6e-9f10-0123456789ab";

/// Wide-address default VMBus 64 GiB GPU-PV MMIO aperture base (1 TiB, matches `guesthouse-daemon`).
pub const VMBUS_MMIO_BASE: u64 = WINDOW_BASE;

/// VMBus 64 GiB GPU-PV MMIO aperture size (64 GiB, matches `guesthouse-daemon`).
pub const VMBUS_MMIO_SIZE: u64 = WINDOW_SIZE;

const UBUNTU_INSTALL_CMDLINE: &str = "autoinstall ds=nocloud console=tty0 console=ttyS0,115200";
const KOSM_FS_TAG: &str = "guesthouse-fs";
const KOSM_FS_CACHE_MS: u32 = 5000;
const GUEST_SSH_PORT: u16 = 22;
const SWTPM_BINARY: &str = "swtpm";
const TASKSET: &str = "taskset";
const PORT_ALLOC_ATTEMPTS: usize = 32;
const OFF_REASON_FW_CFG: &str = "opt/nvfwd/gpu-off-reason";
const AMD_MODE_FW_CFG: &str = "opt/guesthouse/amd-mode";
const GPU_MAKER_FW_CFG: &str = "opt/guesthouse/gpu-maker";
const INTEL_GPU_MAKER: &str = "intel";
const NVDRIVER_SERIAL: &str = "nvdriver";
const SETUP_DRIVE_SERIAL: &str = "gsetup";
const SCRATCH_DISK_SERIAL: &str = "scratch";

/// Where a release has the libraries of the program beside it.
const PROGRAM_LIBRARIES: &str = "lib";

const VIRGLRENDERER: &str = "libvirglrenderer.so.1";

/// Computes the VMBus 64 GiB GPU-PV MMIO aperture base for a host CPU with `phys_bits` physical
/// address bits, matching `linux/backend/src/memory.rs::window_base_for`.
pub fn window_base_for_phys_bits(phys_bits: u32) -> u64 {
    if phys_bits > 40 { WINDOW_BASE } else { 1u64 << (phys_bits.clamp(37, 40) - 1) }
}

/// Parses CPU physical address width in bits from Linux `/proc/cpuinfo`
/// (`address sizes : N bits physical, ...`).
pub fn parse_cpuinfo_phys_bits(cpuinfo: &str) -> Option<u32> {
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() != "address sizes" {
            return None;
        }
        value.split_whitespace().next()?.parse::<u32>().ok().filter(|&bits| (32..=64).contains(&bits))
    })
}

/// Computes the VMBus 64 GiB GPU-PV MMIO aperture base for this host CPU, matching
/// `guesthouse-daemon::guest_memory::window_base()`.
pub fn vmbus_mmio_base() -> u64 {
    window_base()
}

/// One host-to-guest loopback forward configured for a native `guesthouse-vmm` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeForward {
    pub protocol: Protocol,
    pub host_port: u16,
    pub guest_port: u16,
}

/// Persisted `<run>/native-forwards.json` mapping active loopback forwards alongside the verified
/// `net-helper` `(pid, start_time)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeForwardsNote {
    pub net_helper_pid: Option<u32>,
    pub net_helper_start_time: Option<u64>,
    pub forwards: Vec<NativeForward>,
}

/// Kind of out-of-process companion worker spawned beside `guesthouse-vmm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeHelperKind {
    /// The NAT, or with no internet or on a bridge the private link, which has the host's forwards.
    Net,
    /// The way onto the host's bridge.
    Bridge,
    Audio,
    Fs,
    Usb,
    Nvfwd,
    Virgl,
}

impl NativeHelperKind {
    /// Short canonical role label (`"net"`, `"audio"`, `"fs"`, `"usb"`, `"nvfwd"`, or `"virgl"`).
    pub fn role(self) -> &'static str {
        match self {
            Self::Net => "net",
            Self::Bridge => "bridge",
            Self::Audio => "audio",
            Self::Fs => "fs",
            Self::Usb => "usb",
            Self::Nvfwd => "nvfwd",
            Self::Virgl => "virgl",
        }
    }

    pub fn subcommand(self) -> &'static str {
        match self {
            Self::Net | Self::Bridge => "net-helper",
            Self::Audio => "sound-helper",
            Self::Fs => "fs-supervisor",
            Self::Usb => "usb-helper",
            Self::Nvfwd => "nvfwd",
            Self::Virgl => "virgl",
        }
    }

    /// Human-readable executable/subcommand name for startup diagnostics.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Net => "guesthouse-kosm-helper net-helper",
            Self::Bridge => "guesthouse-kosm-helper net-helper --bridge",
            Self::Audio => "guesthouse-kosm-helper sound-helper",
            Self::Fs => "guesthouse-kosm-helper fs-supervisor",
            Self::Usb => "guesthouse-kosm-helper usb-helper",
            Self::Nvfwd => "guesthouse-nvfwd-worker",
            Self::Virgl => "guesthouse-virgl-worker",
        }
    }

    pub fn log_name(self) -> &'static str {
        match self {
            Self::Net => "kosm-net.log",
            Self::Bridge => KOSM_BRIDGE_LOG,
            Self::Audio => "kosm-audio.log",
            Self::Fs => "kosm-fs.log",
            Self::Usb => "kosm-usb.log",
            Self::Nvfwd => NVFWD_WORKER_LOG,
            Self::Virgl => VIRGL_WORKER_LOG,
        }
    }

    pub fn pid_file_name(self) -> &'static str {
        match self {
            Self::Net => KOSM_NET_PID_FILE,
            Self::Bridge => KOSM_BRIDGE_PID_FILE,
            Self::Audio => KOSM_AUDIO_PID_FILE,
            Self::Fs => KOSM_FS_PID_FILE,
            Self::Usb => KOSM_USB_PID_FILE,
            Self::Nvfwd => NVFWD_PID_FILE,
            Self::Virgl => VIRGL_PID_FILE,
        }
    }
}

/// Complete launch specification for one companion worker process (`guesthouse-kosm-helper`,
/// `guesthouse-nvfwd-worker`, or `guesthouse-virgl-worker`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeHelperSpec {
    pub kind: NativeHelperKind,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub socket: PathBuf,
    pub log_file: PathBuf,
    pub cache_dir: Option<PathBuf>,
}

/// Complete launch specification for a native run's virtual TPM (`swtpm`), jailed via
/// `guesthouse-kosm-helper swtpm-jail` or `guesthouse-jail --tpm` when sandboxing is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTpmSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub state_dir: PathBuf,
    pub socket: PathBuf,
    pub swtpm_log: PathBuf,
    pub log_file: PathBuf,
    pub jailed: bool,
}

/// Sealed memfd descriptor inherited by `guesthouse-vmm` across `exec` without `O_CLOEXEC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InheritedFd {
    pub part: Part,
    pub target_fd: RawFd,
}

/// Windows GPU-PV configuration passed to `guesthouse-vmm` alongside `guesthouse-daemon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpupvLaunchConfig {
    pub ram_fd: RawFd,
    pub iomem_fd: RawFd,
    pub global_sock: PathBuf,
    pub vgpu_sock: PathBuf,
    pub render_identity: PciIdentity,
    pub render_luid: u64,
    pub render_version: u32,
    pub render_hostcaps: u32,
    pub vgpu_guid: String,
    pub vmbus_mmio_base: u64,
    pub vmbus_mmio_size: u64,
}

/// Complete, pure launch plan for starting a native `guesthouse-vmm` VM and its companion helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeVmmLaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub helpers: Vec<NativeHelperSpec>,
    pub tpm: Option<NativeTpmSpec>,
    pub forwards: Vec<NativeForward>,
    pub inherited_fds: Vec<InheritedFd>,
    pub control_sock: PathBuf,
    pub pid_file: PathBuf,
    pub frame_sock: PathBuf,
    pub serial_sock: PathBuf,
    pub tpm_sock: Option<PathBuf>,
    pub gpupv: Option<GpupvLaunchConfig>,
    pub require_sandbox: bool,
    pub jail_note: String,
}

fn linux_gpu_boot(boot: &Boot) -> Option<&UbuntuBoot> {
    match boot {
        Boot::Ubuntu(gpu) | Boot::OwnLinux { gpu, .. } => Some(gpu),
        _ => None,
    }
}

impl NativeVmmLaunchPlan {
    /// Builds the full launch plan for `plan` and `machine` using discovered `binaries`.
    pub fn build(plan: &VmPlan, machine: &Machine, binaries: &NativeVmmBinaries) -> Result<Self> {
        // Fail closed up front for guest types and host features not supported on native KVM.
        if matches!(plan.boot, Boot::Macos(_)) {
            return Err(Failure::new(
                "Native guesthouse-vmm does not support macOS guests; use the QEMU backend.",
            ));
        }
        if matches!(plan.boot, Boot::Android(_)) {
            return Err(Failure::new(
                "Native guesthouse-vmm does not support Android guests; use the QEMU backend.",
            ));
        }
        let guest_reach = GuestReach::of(plan)?;

        // Fail closed on any `.qcow2` disk or firmware image before allocating ports or planning helpers.
        validate_raw_disks(plan)?;
        let resolved_firmware = validate_and_resolve_firmware(plan)?;

        let run_dir = &plan.run_folder;
        let is_windows = machine.kind == Kind::Windows;
        let is_gpu = plan.is_gpu();
        let is_throwaway = (machine.throwaway && !machine.installing) || plan.throwaway.is_some();
        let linux_gpu = linux_gpu_boot(&plan.boot);

        // Fail closed immediately when a Linux GPU boot requires an out-of-process worker that is
        // not installed (`guesthouse-vmm` has no in-process NVIDIA/virgl GPU backend).
        let linux_gpu_worker = match linux_gpu {
            Some(UbuntuBoot::WithGpu { .. }) => Some(binaries.nvfwd_worker.as_deref().ok_or_else(|| {
                Failure::new(
                    "guesthouse-nvfwd-worker was not found beside guesthouse-vmm; cannot start a Linux NVIDIA GPU guest on the native backend.",
                )
            })?),
            Some(UbuntuBoot::Amd(_)) => Some(binaries.virgl_worker.as_deref().ok_or_else(|| {
                Failure::new(
                    "guesthouse-virgl-worker was not found beside guesthouse-vmm; cannot start an AMD/Intel Linux GPU guest on the native backend.",
                )
            })?),
            _ => None,
        };

        let is_bridged = guest_reach == GuestReach::Bridge;
        let card = Card::of(machine, binaries.kosm_helper.is_some());
        let forwards = allocate_native_forwards(plan, is_windows)?;
        // The VMM's own NAT lets a guest go anywhere, so without the helper it would break the
        // machine's network settings and not only its isolation. A guest that's to reach nothing
        // and isn't reached either can do without a card.
        let net_enabled = binaries.kosm_helper.is_some() || guest_reach == GuestReach::Anywhere;
        if !net_enabled && !(guest_reach == GuestReach::HostOnly && forwards.is_empty()) {
            return Err(Failure(format!(
                "guesthouse-kosm-helper was not found beside guesthouse-vmm; {} can't be kept without it.",
                guest_reach.setting()
            )));
        }
        let audio_enabled = machine.sound;
        let fs_enabled = plan.share.is_some();
        // Windows enables xHCI + USB passthrough by default; Linux/Plain can opt in when helper exists.
        let usb_enabled = is_windows && binaries.kosm_helper.is_some();

        let needs_mandatory_helper = net_enabled || audio_enabled || fs_enabled;
        if needs_mandatory_helper && binaries.kosm_helper.is_none() && !machine.start_without_jail {
            return Err(Failure::new(
                "guesthouse-kosm-helper was not found beside guesthouse-vmm; refusing to start without helper isolation unless Start without a jail is enabled.",
            ));
        }

        let (has_helper, jailed) = (binaries.kosm_helper.is_some(), !machine.start_without_jail);
        let share_problem = share::problem(plan, &guest_reach, has_helper, jailed);
        // Windows' agent says itself that the folder didn't come, and an install needs none.
        if let Some(problem) = share_problem.as_ref().filter(|_| !is_windows && !machine.installing) {
            return Err(Failure::new(problem));
        }

        let mut helpers = Vec::new();
        let mut net_sock: Option<PathBuf> = None;
        let mut link_sock: Option<PathBuf> = None;
        let mut audio_sock: Option<PathBuf> = None;
        let mut fs_sock: Option<PathBuf> = None;
        let mut usb_sock: Option<PathBuf> = None;

        if let Some(helper_bin) = binaries.kosm_helper.as_deref() {
            let mut spec = build_net_helper(helper_bin, run_dir, plan, &guest_reach, card, &forwards);
            if share_problem.is_none() {
                share::serve_beside(&mut spec, plan, jailed);
            }
            if is_bridged {
                let bridge = build_bridge_helper(helper_bin, run_dir, plan, card);
                net_sock = Some(bridge.socket.clone());
                link_sock = Some(spec.socket.clone());
                helpers.push(bridge);
            } else {
                net_sock = Some(spec.socket.clone());
            }
            helpers.push(spec);
            if audio_enabled {
                let spec = build_audio_helper(helper_bin, run_dir, plan, machine);
                audio_sock = Some(spec.socket.clone());
                helpers.push(spec);
            }
            if let Some(share_path) = plan.share.as_deref() {
                let spec = build_fs_helper(helper_bin, run_dir, share_path, plan.share_read_only);
                fs_sock = Some(spec.socket.clone());
                helpers.push(spec);
            }
            if usb_enabled {
                let spec = build_usb_helper(helper_bin, run_dir);
                usb_sock = Some(spec.socket.clone());
                helpers.push(spec);
            }
        }

        // Internal Landlock + seccomp confinement policy (`guesthouse-vmm` jails itself and opens
        // zero `/dev/nvidia*` or `/dev/dri/*` nodes; GPU device access is isolated in the workers).
        let helpers_cover_all = (!net_enabled || net_sock.is_some())
            && (!audio_enabled || audio_sock.is_some())
            && (!fs_enabled || fs_sock.is_some());
        let require_sandbox = !machine.start_without_jail && helpers_cover_all;

        let tpm = build_native_tpm(plan, binaries, require_sandbox)?;

        let control_sock = run_dir.join(VMM_CONTROL_SOCKET);
        let pid_file = run_dir.join(VMM_PID_FILE);
        let frame_sock = run_dir.join(FRAME_SOCKET);
        let vmm_frame_sock = if is_gpu { run_dir.join(BOOT_FRAME_SOCKET) } else { frame_sock.clone() };
        let serial_sock = run_dir.join(SERIAL_SOCKET);
        let tpm_sock = tpm.as_ref().map(|spec| spec.socket.clone());

        let mut nvfwd_sock: Option<PathBuf> = None;
        let mut virgl_sock: Option<PathBuf> = None;
        let mut extra_disk_specs: Vec<(PathBuf, &'static str, bool)> = Vec::new();
        let mut fw_cfg_strings: Vec<String> = Vec::new();
        let mut fw_cfg_files: Vec<String> = Vec::new();

        if let Some(scratch) = plan.scratch_disk.as_deref().filter(|p| !p.is_empty()) {
            let resolved = resolve_raw_extra_disk(Path::new(scratch), "scratch disk")?;
            extra_disk_specs.push((resolved, SCRATCH_DISK_SERIAL, true));
        }

        match (linux_gpu, linux_gpu_worker) {
            (Some(UbuntuBoot::WithGpu { image, allow_list, sensor_daemon, card }), Some(worker_bin)) => {
                let spec =
                    build_nvfwd_worker(worker_bin, plan, allow_list, sensor_daemon, card, require_sandbox);
                nvfwd_sock = Some(spec.socket.clone());
                helpers.push(spec);
                if !image.as_os_str().is_empty() {
                    let resolved = resolve_raw_extra_disk(image, "NVIDIA driver image")?;
                    extra_disk_specs.push((resolved, NVDRIVER_SERIAL, true));
                }
            }
            (Some(UbuntuBoot::Amd(amd)), Some(worker_bin)) => {
                let spec = build_virgl_worker(worker_bin, plan, amd, &frame_sock, require_sandbox);
                virgl_sock = Some(spec.socket.clone());
                helpers.push(spec);
                fw_cfg_strings.push(format!("{AMD_MODE_FW_CFG}={}", amd.mode.word()));
                if amd.maker == GpuMaker::Intel {
                    fw_cfg_strings.push(format!("{GPU_MAKER_FW_CFG}={INTEL_GPU_MAKER}"));
                }
                if let Some(setup_image) = amd.setup_image.as_deref().filter(|p| !p.as_os_str().is_empty()) {
                    let resolved = resolve_raw_extra_disk(setup_image, "Linux GPU setup image")?;
                    extra_disk_specs.push((resolved, SETUP_DRIVE_SERIAL, true));
                }
            }
            (Some(UbuntuBoot::NoGpu { reason_file }), _) if !reason_file.as_os_str().is_empty() => {
                let resolved = resolve_fw_cfg_file(reason_file)?;
                fw_cfg_files.push(format!("{OFF_REASON_FW_CFG}={}", resolved.display()));
            }
            _ => {}
        }

        let mut args = Vec::new();
        let mut push = |flag: &str, value: String| {
            args.push(flag.to_owned());
            args.push(value);
        };

        push("--guest", if is_windows { "windows" } else { "linux" }.to_owned());
        push("--acpi", bool01(is_windows));
        push("--smbios", "1".to_owned());
        push("--run-dir", run_dir.display().to_string());
        push("--cpus", plan.cores.to_string());
        push("--memory-mb", memory_mb(plan, machine).to_string());

        // Firmware or direct Linux kernel boot + SMM policy.
        match &plan.boot {
            Boot::UbuntuInstall(install) => {
                push("--kernel", install.kernel.display().to_string());
                push("--initrd", install.initrd.display().to_string());
                push("--append", UBUNTU_INSTALL_CMDLINE.to_owned());
                push("--smm", "off".to_owned());
            }
            _ => {
                if let Some((code, vars)) = resolved_firmware {
                    push("--code", code.display().to_string());
                    if let Some(vars_path) = vars {
                        push("--vars", vars_path.display().to_string());
                    }
                }
                // Out-of-process Linux GPU workers (`nvfwd-worker` / `virgl-worker`) map the
                // shared guest RAM `memfd` directly for zero-copy DMA and do not execute inside
                // the VMM's dynamic SMRAM exclusion barrier, so force `--smm off`. Windows + TPM
                // (including GPU-PV, where VMBus reads guest RAM in-process through
                // `GuestMemory::checked_offset` + `begin_dma()`) stays strictly `--smm on`.
                let has_linux_gpu_worker = nvfwd_sock.is_some() || virgl_sock.is_some();
                let smm = if is_windows && plan.tpm.is_some() {
                    "on"
                } else if has_linux_gpu_worker {
                    "off"
                } else {
                    "auto"
                };
                push("--smm", smm.to_owned());
            }
        }

        let disks = disk_arguments(plan, is_throwaway, &extra_disk_specs);
        for (flag, value) in disks.into_iter().chain(serial_ports::arguments(plan)) {
            push(flag, value);
        }

        // Removable ISO / answer discs and boot order.
        match &plan.boot {
            Boot::Plain { iso } | Boot::OwnLinux { iso, .. } if !iso.is_empty() => {
                push("--cdrom", iso.clone());
                push("--boot-order", "cd,hd".to_owned());
            }
            Boot::Install { iso, answer } => {
                if !iso.is_empty() {
                    push("--cdrom", iso.clone());
                    push("--boot-order", "cd,hd".to_owned());
                }
                push("--answer-disc", answer.display().to_string());
            }
            Boot::UbuntuInstall(install) => {
                if !install.iso.is_empty() {
                    push("--cdrom", install.iso.clone());
                }
                push("--answer-disc", install.seed.display().to_string());
            }
            Boot::Gpu => {
                if let Some(iso) = &plan.mounted_iso {
                    push("--cdrom", iso.clone());
                }
                if let Some(disc) = plan.driver_disc.as_ref().or(plan.tools_disc.as_ref()) {
                    push("--answer-disc", disc.display().to_string());
                }
            }
            _ => {}
        }

        // Control, PID, boot framebuffer (`ramfb`), and serial sockets.
        // When `guesthouse-virgl-worker` is active, it owns `<run>/frames.sock` and publishes
        // VirtIO-GPU scanouts directly to `guesthouse-screen`, so omit `--frame-sock` from
        // `guesthouse-vmm` to prevent both processes from binding the same Unix socket path.
        push("--vmm-sock", control_sock.display().to_string());
        push("--pid-file", pid_file.display().to_string());
        if virgl_sock.is_none() {
            push("--frame-sock", vmm_frame_sock.display().to_string());
        }
        push("--serial-sock", serial_sock.display().to_string());
        push("--console-log", serial_log(plan).display().to_string());
        push("--input-sock", run_dir.join(INPUT_SOCKET).display().to_string());

        // Out-of-process Linux GPU proxy workers and guest fw_cfg notes.
        if let Some(ref sock) = nvfwd_sock {
            push("--nvfwd-sock", sock.display().to_string());
            push("--nvfwd-win-gb", NVFWD_WINDOW_GIB.to_string());
        }
        if let Some(ref sock) = virgl_sock {
            push("--virgl-sock", sock.display().to_string());
            push("--virgl-hostmem-mb", VIRGL_HOSTMEM_MB.to_string());
        }
        for entry in fw_cfg_strings {
            push("--fw-cfg-string", entry);
        }
        for entry in fw_cfg_files {
            push("--fw-cfg-file", entry);
        }

        // Virtual TPM 2.0 backed by the managed `swtpm` socket.
        if let Some(ref tpm) = tpm_sock {
            push("--tpm-socket", tpm.display().to_string());
        }

        if !net_enabled {
            push("--no-net", "1".to_owned());
        } else {
            for (flag, value) in net::arguments(plan, card, is_bridged, &forwards, &net_sock, &link_sock) {
                push(flag, value);
            }
        }

        // Kosm-Bus services and split-helper wiring.
        let mut kosm_services = vec!["input", "stream"];
        if fs_enabled {
            kosm_services.push("fs");
        }
        if net_enabled && card == Card::KosmNet {
            kosm_services.push("net");
        }
        push("--kosm-bus", kosm_services.join("+"));

        if let Some(share_path) = plan.share.as_deref() {
            if let Some(ref sock) = fs_sock {
                push("--fs-supervisor-sock", sock.display().to_string());
            } else {
                push("--fs-path", share_path.to_owned());
            }
            push("--fs-tag", KOSM_FS_TAG.to_owned());
            push("--fs-writable", bool01(!plan.share_read_only));
            push("--fs-project", "0".to_owned());
            push("--fs-noflush", "0".to_owned());
            push("--fs-quarantine", "0".to_owned());
            push("--fs-cache-ms", KOSM_FS_CACHE_MS.to_string());
        }
        if let Some(sock) = &audio_sock {
            push("--sound-sock", sock.display().to_string());
            push("--sound-microphone", bool01(machine.microphone && machine.sound));
        }

        // xHCI 1.1 + out-of-process USB passthrough helper. Every guest gets the controller, for its
        // keyboard, tablet and mouse: there is no PS/2 here, and a guest without a Kosm driver has no other.
        push("--xhci", "1".to_owned());
        if let Some(ref sock) = usb_sock {
            push("--usb-helper-sock", sock.display().to_string());
        }

        // Per-vCPU host CPU pinning.
        if let Some(cpu_pin) = cpu_pin_spec(plan) {
            push("--cpu-pin", cpu_pin);
        }

        push("--require-sandbox", bool01(require_sandbox));

        let mut env = Vec::new();
        let jail_note = if require_sandbox {
            String::new()
        } else {
            env.push(("GUESTHOUSE_JAIL".to_owned(), "off".to_owned()));
            "Not jailed: Start without a jail is enabled for native guesthouse-vmm.".to_owned()
        };

        // Windows GPU-PV Hyper-V / VMBus / sealed memfd handover flags.
        let mut inherited_fds = Vec::new();
        let gpupv = if is_gpu {
            let iomem_fd = Part::Window.descriptor();
            let ram_fd = Part::Ram.descriptor();
            inherited_fds.push(InheritedFd { part: Part::Window, target_fd: iomem_fd });
            inherited_fds.push(InheritedFd { part: Part::Ram, target_fd: ram_fd });
            let mmio_base = vmbus_mmio_base();
            let cfg = GpupvLaunchConfig {
                ram_fd,
                iomem_fd,
                global_sock: run_dir.join(daemon::SOCKETS[1]),
                vgpu_sock: run_dir.join(daemon::SOCKETS[0]),
                render_identity: plan.render_identity,
                render_luid: GPUPV_RENDER_DEFAULT_LUID,
                render_version: GPUPV_RENDER_INTERFACE_VERSION,
                render_hostcaps: GPUPV_RENDER_HOST_CAPABILITIES,
                vgpu_guid: GPUPV_VGPU_INSTANCE_GUID.to_owned(),
                vmbus_mmio_base: mmio_base,
                vmbus_mmio_size: VMBUS_MMIO_SIZE,
            };
            push("--hyperv", "on".to_owned());
            push("--ram-fd", cfg.ram_fd.to_string());
            push("--gpupv-iomem-fd", cfg.iomem_fd.to_string());
            push("--gpupv-global-sock", cfg.global_sock.display().to_string());
            push("--gpupv-vgpu-sock", cfg.vgpu_sock.display().to_string());
            push("--gpupv-render-vendor", format!("{:#06x}", cfg.render_identity.vendor));
            push("--gpupv-render-device", format!("{:#06x}", cfg.render_identity.device));
            push("--gpupv-render-luid", format!("{:#018x}", cfg.render_luid));
            push("--gpupv-render-version", cfg.render_version.to_string());
            push("--gpupv-render-hostcaps", cfg.render_hostcaps.to_string());
            push("--gpupv-vgpu-guid", cfg.vgpu_guid.clone());
            push("--vmbus-mmio-base", format!("{:#x}", cfg.vmbus_mmio_base));
            push("--vmbus-mmio-size", format!("{:#x}", cfg.vmbus_mmio_size));
            Some(cfg)
        } else {
            None
        };

        let mut launch = Self {
            program: binaries.vmm.clone(),
            args,
            env,
            helpers,
            tpm,
            forwards,
            inherited_fds,
            control_sock,
            pid_file,
            frame_sock,
            serial_sock,
            tpm_sock,
            gpupv,
            require_sandbox,
            jail_note,
        };
        if require_sandbox
            && plan.jail.as_ref().is_some_and(|j| j.namespaces)
            && apparmor_restricts_unprivileged_userns()
            && let Some(bwrap) = find_bwrap()
        {
            launch.wrap_in_bwrap(&bwrap, run_dir);
        }
        // One pool for all of it, as with QEMU, whose own threads do what the helpers do here. A vCPU with
        // a CPU of its own then moves there itself (`--cpu-pin`).
        if let Some(cpus) = plan.pin.as_deref().map(str::trim).filter(|cpus| !cpus.is_empty()) {
            keep_on(cpus, &mut launch.program, &mut launch.args);
            for helper in &mut launch.helpers {
                keep_on(cpus, &mut helper.program, &mut helper.args);
            }
        }
        Ok(launch)
    }

    /// Returns the full command line (`[program, args...]`).
    pub fn command_words(&self) -> Vec<String> {
        let mut words = Vec::with_capacity(self.args.len() + 1);
        words.push(self.program.display().to_string());
        words.extend(self.args.iter().cloned());
        words
    }
}

fn effective_mac(plan: &VmPlan) -> &str {
    if plan.network.mac.is_empty() { DEFAULT_MAC } else { &plan.network.mac }
}

fn memory_mb(plan: &VmPlan, machine: &Machine) -> u64 {
    if let Some(gib) = plan.ram.strip_suffix('G').and_then(|v| v.parse::<u64>().ok()) {
        return gib * 1024;
    }
    if let Some(mib) = plan.ram.strip_suffix('M').and_then(|v| v.parse::<u64>().ok()) {
        return mib;
    }
    u64::from(machine.ram_gib) * 1024
}

fn cpu_pin_spec(plan: &VmPlan) -> Option<String> {
    (!plan.vcpu_pins.is_empty()).then(|| cpu_list_in_order(&plan.vcpu_pins))
}

/// Has `taskset` run this on `cpus`, as it runs QEMU ([`VmPlan::qemu_command`]). It becomes the program
/// it is given, which keeps the process, and every thread and program that starts from it stays there too.
fn keep_on(cpus: &str, program: &mut PathBuf, args: &mut Vec<String>) {
    // By its path, as these programs are started with no environment to find it by.
    let taskset = program_on_path(TASKSET).unwrap_or_else(|| PathBuf::from(TASKSET));
    let wrapped = std::mem::replace(program, taskset);
    args.splice(0..0, ["-c".to_owned(), cpus.to_owned(), wrapped.display().to_string()]);
}

fn bool01(v: bool) -> String {
    if v { "1".to_owned() } else { "0".to_owned() }
}

#[cfg(test)]
mod tests;
