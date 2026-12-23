// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native `guesthouse-vmm` CLI argument builder and guest policy helpers.

use crate::extra_disks::DiskController;
use crate::launch::{self, DiskFlush, KosmBusServices, Launch, ShareWay, SharedFolder};
use crate::vmm::{NATIVE_CONTROL_SOCKET, NATIVE_PID_FILE};
use serde::Serialize;
use std::ffi::OsStr;
use std::path::Path;

/// JSON payload emitted for `--disk-spec` when an extra disk is read-only or uses NVMe,
/// or when a Linux `stick` image is attached.
#[derive(Serialize)]
struct DiskSpecArg<'a> {
    path: String,
    read_only: bool,
    controller: &'a str,
    serial: String,
}

/// Environment variable forcing ACPI tables on native `guesthouse-vmm` for Linux testing (`1` enables).
pub const VMM_ACPI_ENV: &str = "GUESTHOUSE_VMM_ACPI";
/// Environment variable selecting `guesthouse-vmm`'s built-in TPM 2.0 backend instead of `swtpm` (`1` enables).
pub const VMM_TPM_BUILTIN_ENV: &str = "GUESTHOUSE_VMM_TPM_BUILTIN";
/// Debug-only environment variable controlling Seatbelt confinement (`off` disables in debug builds).
const JAIL_ENV: &str = "GUESTHOUSE_JAIL";
/// Profil B PCI slot (`00:06.0`/`00:06.1`) used by Windows (`ruxnwddm`) on native `guesthouse-vmm`.
pub const WINDOWS_PVG_SLOT: &str = "0x06";
/// Profil B PCI slot (`00:10.0`/`00:10.1`) used by Linux on native `guesthouse-vmm`.
pub const LINUX_PVG_SLOT: &str = "0x10";
/// SMBIOS Type 11 OEM string telling Linux cloud-init to read the NoCloud seed disc.
const NOCLOUD_SMBIOS_OEM: &str = "ds=nocloud";

fn dev_env(name: &str) -> Option<String> {
    crate::environment::development(name)?.into_string().ok()
}

fn env_flag_enabled(raw: Option<&str>) -> bool {
    matches!(raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("1" | "true" | "on" | "yes"))
}

/// Returns whether `GUESTHOUSE_VMM_TPM_BUILTIN` explicitly requests built-in TPM 2.0 emulation.
pub fn tpm_builtin_from_env() -> bool {
    env_flag_enabled(dev_env(VMM_TPM_BUILTIN_ENV).as_deref())
}

/// Returns whether native `guesthouse-vmm` should attach the Kosm-Bus Profil B PCIe hub
/// (`00:10.1` on Linux, `00:06.1` on Windows). Enabled by default for Linux and Windows;
/// opt-out via `GUESTHOUSE_KOSM_BUS=0` in debug builds.
pub fn kosm_bus_for(kind: &str) -> bool {
    kosm_bus_for_with_override(kind, dev_env(launch::KOSM_BUS_ENV).as_deref())
}

pub(crate) fn kosm_bus_for_with_override(kind: &str, env_override: Option<&str>) -> bool {
    if kind != launch::LINUX && kind != launch::WINDOWS {
        return false;
    }
    !matches!(
        env_override.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Native `guesthouse-vmm` CLI launch builder.
#[derive(Debug, Clone)]
pub struct NativeLaunch<'a> {
    pub launch: &'a Launch,
    pub run_dir: &'a Path,
    pub fsd_bin: Option<&'a Path>,
    pub kosm_services: KosmBusServices,
}

impl<'a> NativeLaunch<'a> {
    pub fn new(
        launch: &'a Launch,
        run_dir: &'a Path,
        fsd_bin: Option<&'a Path>,
        kosm_services: KosmBusServices,
    ) -> Self {
        Self { launch, run_dir, fsd_bin, kosm_services }
    }

    /// Produces the CLI arguments for `guesthouse-vmm`.
    pub fn build_args(&self) -> Vec<String> {
        command_args(self.launch, self.run_dir, self.fsd_bin, self.kosm_services)
    }

    /// Alias for [`Self::build_args`].
    pub fn command_args(&self) -> Vec<String> {
        self.build_args()
    }
}

/// Optional out-of-process `guesthouse-kosm-helper` socket paths enabling strict
/// `(deny default)` Seatbelt confinement for `guesthouse-vmm`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeHelperSockets<'a> {
    pub fs: Option<&'a Path>,
    pub audio: Option<&'a Path>,
    pub net: Option<&'a Path>,
    pub usb: Option<&'a Path>,
}

/// Pure host/env inputs for [`command_args_with_env`], avoiding process env reads in unit tests.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct NativeArgsEnv<'a> {
    pub host_ram_mb: u64,
    pub hostmem_env: Option<&'a str>,
    pub acpi_env: Option<&'a str>,
    pub tpm_builtin_env: Option<&'a str>,
    pub jail_env: Option<&'a str>,
    pub helpers: NativeHelperSockets<'a>,
}

/// Builds the frozen CLI arguments for launching native `guesthouse-vmm` for `launch` in `run_dir`.
pub fn command_args(
    launch: &Launch,
    run_dir: &Path,
    fsd_bin: Option<&Path>,
    kosm_services: KosmBusServices,
) -> Vec<String> {
    command_args_with_helpers(launch, run_dir, fsd_bin, kosm_services, NativeHelperSockets::default())
}

/// Builds CLI arguments for launching native `guesthouse-vmm`, wiring out-of-process helper sockets
/// (`--fs-supervisor-sock`, `--audio-helper-sock`, `--net-helper-sock`) when provided.
pub fn command_args_with_helpers(
    launch: &Launch,
    run_dir: &Path,
    fsd_bin: Option<&Path>,
    kosm_services: KosmBusServices,
    helpers: NativeHelperSockets<'_>,
) -> Vec<String> {
    let host_ram_mb = crate::telemetry::host_total_memory_bytes() / (1024 * 1024);
    let hostmem_env = dev_env(launch::HOSTMEM_ENV);
    let acpi_env = dev_env(VMM_ACPI_ENV);
    let tpm_builtin_env = dev_env(VMM_TPM_BUILTIN_ENV);
    let jail_env = dev_env(JAIL_ENV);
    command_args_with_env(
        launch,
        run_dir,
        fsd_bin,
        kosm_services,
        NativeArgsEnv {
            host_ram_mb,
            hostmem_env: hostmem_env.as_deref(),
            acpi_env: acpi_env.as_deref(),
            tpm_builtin_env: tpm_builtin_env.as_deref(),
            jail_env: jail_env.as_deref(),
            helpers,
        },
    )
}

#[cfg(test)]
pub(crate) fn command_args_with_host_ram(
    launch: &Launch,
    run_dir: &Path,
    fsd_bin: Option<&Path>,
    kosm_services: KosmBusServices,
    host_ram_mb: u64,
    hostmem_env: Option<&str>,
) -> Vec<String> {
    command_args_with_env(
        launch,
        run_dir,
        fsd_bin,
        kosm_services,
        NativeArgsEnv {
            host_ram_mb,
            hostmem_env,
            acpi_env: None,
            tpm_builtin_env: None,
            jail_env: None,
            helpers: NativeHelperSockets::default(),
        },
    )
}

pub(crate) fn command_args_with_env(
    launch: &Launch,
    run_dir: &Path,
    fsd_bin: Option<&Path>,
    kosm_services: KosmBusServices,
    env: NativeArgsEnv<'_>,
) -> Vec<String> {
    let mut args = Vec::new();
    let mut push = |flag: &str, value: String| {
        args.push(flag.to_owned());
        args.push(value);
    };
    let bool01 = |v: bool| if v { "1".to_owned() } else { "0".to_owned() };

    let linux = launch.kind == launch::LINUX;
    let windows = launch.kind == launch::WINDOWS;
    let graphics_enabled = !launch.host_socket.as_os_str().is_empty();

    let fs_share = if linux && kosm_services.fs {
        match &launch.shared_folder {
            Some(share @ SharedFolder { way: ShareWay::VirtioFs { .. }, .. }) => Some(share),
            _ => None,
        }
    } else {
        None
    };
    let kosm_fs_active = fs_share.is_some();
    let kosm_net_active = kosm_services.net && launch.network.mode == crate::network::NetworkMode::Nat;
    let kosm_audio_active = kosm_services.audio && launch.sound;

    push("--guest", if windows { "windows" } else { "linux" }.to_owned());
    let acpi = windows || env_flag_enabled(env.acpi_env);
    push("--acpi", bool01(acpi));
    push("--smbios", "1".to_owned());
    if linux && !launch.manual_linux && launch.answer_disc.is_some() {
        push("--smbios-oem", NOCLOUD_SMBIOS_OEM.to_owned());
    }

    push("--run-dir", run_dir.display().to_string());
    push("--cpus", launch.cores.to_string());
    push("--memory-mb", launch.memory_mb.to_string());
    push("--code", launch.firmware_code.display().to_string());
    push("--vars", launch.firmware_vars.display().to_string());

    push("--disk", launch.disk.display().to_string());
    for (idx, extra) in launch.extra_disks.iter().enumerate() {
        let is_nvme = extra.controller == DiskController::Nvme;
        if extra.read_only || is_nvme {
            let spec = DiskSpecArg {
                path: extra.path.display().to_string(),
                read_only: extra.read_only,
                controller: if is_nvme { "nvme" } else { "virtio-blk" },
                serial: format!("extra{}", idx + 1),
            };
            push("--disk-spec", serde_json::to_string(&spec).expect("disk spec serializes to JSON"));
        } else {
            push("--disk", extra.path.display().to_string());
        }
    }
    if let Some(stick) = &launch.stick {
        if windows {
            push("--usb-stick", stick.display().to_string());
        } else {
            let spec = DiskSpecArg {
                path: stick.display().to_string(),
                read_only: false,
                controller: "virtio-blk",
                serial: "stick".to_owned(),
            };
            push("--disk-spec", serde_json::to_string(&spec).expect("disk spec serializes to JSON"));
        }
    }
    let disk_controller = if linux && launch.system_disk_virtio { "virtio" } else { "nvme" };
    push("--disk-controller", disk_controller.to_owned());
    push("--disk-serial", "win0".to_owned());
    push("--disk-queues", launch.cores.clamp(1, 4).to_string());
    let flush = match launch.disk_flush {
        DiskFlush::Fsync => "barrier",
        DiskFlush::Full => "full",
        DiskFlush::None => "none",
    };
    push("--disk-flush", flush.to_owned());
    push("--disk-nocache", "0".to_owned());

    if let Some(cdrom) = launch.installer.as_deref().or(launch.disc.as_deref()) {
        push("--cdrom", cdrom.display().to_string());
    }
    if let Some(answer_disc) = &launch.answer_disc {
        // A cloud image (Debian, Fedora) has no installer, and its cloud-init looks for the seed
        // disc once, about a second into the start. Linux waits a second before it reads a USB
        // disc, so there it would come too late, and the setup would never run. A disk is there.
        if linux && !launch.manual_linux && launch.installer.is_none() {
            let spec = DiskSpecArg {
                path: answer_disc.display().to_string(),
                read_only: true,
                controller: "virtio-blk",
                serial: "answers".to_owned(),
            };
            push("--disk-spec", serde_json::to_string(&spec).expect("disk spec serializes to JSON"));
        } else {
            push("--answer-disc", answer_disc.display().to_string());
        }
    }
    if launch.installer.is_some() && launch.installer_boot.is_none() {
        push("--boot-order", if launch.disk_first { "hd,cd" } else { "cd,hd" }.to_owned());
    }
    if windows
        || launch.installer.is_some()
        || launch.disc.is_some()
        || launch.answer_disc.is_some()
        || env.helpers.usb.is_some()
    {
        push("--xhci", "1".to_owned());
        push("--camera-sock", run_dir.join("camera.sock").display().to_string());
    }
    if let Some(usb_sock) = env.helpers.usb {
        push("--usb-helper-sock", usb_sock.display().to_string());
    }
    if let Some(boot) = &launch.installer_boot {
        push("--kernel", boot.kernel.display().to_string());
        push("--initrd", boot.initrd.display().to_string());
        if !boot.command_line.is_empty() {
            push("--append", boot.command_line.clone());
        }
    }

    if linux && launch.host_swap_mb > 0 {
        push("--ram-swap-mb", launch.host_swap_mb.to_string());
    }

    if launch.network.mode == crate::network::NetworkMode::None {
        push("--no-net", "1".to_owned());
    } else {
        let bridged = launch.network.mode == crate::network::NetworkMode::Bridged;
        let mac =
            launch.network.mac.as_deref().filter(|s| !s.is_empty()).unwrap_or(crate::network::DEFAULT_MAC);
        push("--mac", mac.to_owned());
        if !bridged {
            for fwd in &launch.network.forwards {
                push("--hostfwd", format!("{}:{}:{}", fwd.protocol.name(), fwd.host, fwd.guest));
            }
            if matches!(
                &launch.shared_folder,
                Some(SharedFolder { way: ShareWay::WebDav { socket: true, .. }, .. })
            ) {
                let sock = run_dir.join(launch::WEBDAV_SOCKET);
                push(
                    "--net-guestfwd",
                    format!("{}:80:{}", guesthouse_share_core::SHARE_ADDRESS, sock.display()),
                );
            }
        }
        let mtu = if kosm_net_active && !bridged { launch::KOSM_BUS_DEFAULT_NET_MTU } else { 1500 };
        push("--mtu", mtu.to_string());
        // Split helper applies to NAT (Kosm-Net and virtio-net-pci) and vmnet-bridged modes.
        if matches!(
            launch.network.mode,
            crate::network::NetworkMode::Nat | crate::network::NetworkMode::Bridged
        ) && let Some(net_sock) = env.helpers.net
        {
            push("--net-helper-sock", net_sock.display().to_string());
        }
    }

    if linux {
        push("--fw-cfg", format!("{}={}", launch::SCALE_FILE, launch.scale));
        if let Some(keyboard) = launch.keyboard.as_deref().filter(|k| !k.is_empty()) {
            push("--fw-cfg", format!("{}={keyboard}", launch::KEYBOARD_FILE));
        }
        if launch.tso {
            push("--fw-cfg", format!("{}=1", launch::TSO_FILE));
        }
        if graphics_enabled {
            push("--fw-cfg", format!("{}={}", launch::GRAPHICS_FILE, launch::GRAPHICS_KOSM));
        }
        if let Some(SharedFolder { read_only, .. }) = fs_share {
            let mode = if *read_only { "" } else { "-rw" };
            push("--fw-cfg", format!("{}={}{mode}", launch::SHARE_FILE, launch::VIRTIOFS_TAG));
        }
    }

    push("--tso", bool01(linux && launch.tso));
    push("--balloon", bool01(linux && launch.memory_give_back));
    if launch.manual_linux {
        push("--serial-sock", run_dir.join("serial.sock").display().to_string());
    } else {
        push("--console-log", run_dir.join("serial.log").display().to_string());
    }
    push("--vmm-sock", run_dir.join(NATIVE_CONTROL_SOCKET).display().to_string());
    push("--pid-file", run_dir.join(NATIVE_PID_FILE).display().to_string());

    if env_flag_enabled(env.tpm_builtin_env) {
        push("--tpm-builtin", "1".to_owned());
    } else if let Some(tpm_socket) = &launch.tpm_socket {
        let sock = if tpm_socket.parent() == Some(launch.run_dir.as_path()) {
            run_dir.join(tpm_socket.file_name().unwrap_or_else(|| OsStr::new(crate::security::TPM_SOCKET)))
        } else {
            tpm_socket.clone()
        };
        push("--tpm-socket", sock.display().to_string());
    }

    push("--pvg-slot", if windows { WINDOWS_PVG_SLOT } else { LINUX_PVG_SLOT }.to_owned());

    if graphics_enabled {
        let pvg_socket = if launch.host_socket.parent() == Some(launch.run_dir.as_path()) {
            run_dir.join(launch.host_socket.file_name().unwrap_or_else(|| OsStr::new("host.sock")))
        } else {
            launch.host_socket.clone()
        };
        push("--pvg-socket", pvg_socket.display().to_string());
        if let Some(rom) = &launch.kosm_rom {
            push("--pvg-rom", rom.display().to_string());
        }
        let explicit = (launch.hostmem_mb > 0).then_some(launch.hostmem_mb);
        let budget = launch::budget_for_launch_with_override(
            &launch.kind,
            true,
            launch.memory_mb,
            launch.host_swap_mb,
            explicit,
            env.host_ram_mb,
            env.hostmem_env,
        );
        push("--pvg-hostmem-mb", budget.hostmem_bar2_mb.to_string());
        push("--pvg-kosm-only", "1".to_owned());
    }

    let mut active_services: Vec<&'static str> = Vec::with_capacity(5);
    if kosm_services.input {
        active_services.push("input");
    }
    if kosm_services.stream {
        active_services.push("stream");
    }
    if kosm_fs_active {
        active_services.push("fs");
    }
    if kosm_net_active {
        active_services.push("net");
    }
    if kosm_audio_active {
        active_services.push("audio");
    }

    if !active_services.is_empty() {
        push("--kosm-bus", active_services.join("+"));
        if let Some(SharedFolder {
            path,
            read_only,
            quarantine,
            way: ShareWay::VirtioFs { project_files, cache_ms, .. },
        }) = fs_share
        {
            if let Some(sup_sock) = env.helpers.fs {
                push("--fs-supervisor-sock", sup_sock.display().to_string());
            } else {
                push("--fs-path", path.display().to_string());
                if let Some(bin) = fsd_bin.or(launch.kosm_fs_bin.as_deref()) {
                    push("--fs-bin", bin.display().to_string());
                }
            }
            push("--fs-tag", launch::VIRTIOFS_TAG.to_owned());
            push("--fs-writable", bool01(!*read_only));
            push("--fs-project", bool01(*project_files));
            push("--fs-noflush", "0".to_owned());
            push("--fs-quarantine", bool01(*quarantine && !*read_only));
            push("--fs-cache-ms", cache_ms.to_string());
        }
        if kosm_net_active {
            push("--net-queues", launch::KOSM_BUS_DEFAULT_NET_QUEUES.to_string());
            push("--net-host-loopback", "0".to_owned());
        }
        if kosm_audio_active {
            push("--audio-rate", launch::KOSM_BUS_DEFAULT_AUDIO_RATE.to_string());
            push("--audio-channels", launch::KOSM_BUS_DEFAULT_AUDIO_CHANNELS.to_string());
            push("--audio-volume", launch::KOSM_BUS_DEFAULT_AUDIO_VOLUME.to_string());
            push("--audio-muted", "0".to_owned());
            // Gate microphone capture strictly on Kosm-Audio being enabled (`launch.sound`).
            push("--audio-capture", "1".to_owned());
            if let Some(audio_sock) = env.helpers.audio {
                push("--audio-helper-sock", audio_sock.display().to_string());
            }
        }
    }

    let helpers_cover_all = (launch.network.mode == crate::network::NetworkMode::None
        || env.helpers.net.is_some())
        && (fs_share.is_none() || env.helpers.fs.is_some())
        && (!kosm_audio_active || env.helpers.audio.is_some());
    let jail_off = env.jail_env.is_some_and(|v| v.trim().eq_ignore_ascii_case("off"));
    if helpers_cover_all && !jail_off {
        push("--require-sandbox", "1".to_owned());
    }

    args
}
