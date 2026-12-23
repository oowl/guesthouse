// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! CLI argument parser and usage help text for `guesthouse-vmm`.

use super::{
    BootOrder, DEFAULT_LINUX_PVG_SLOT, DEFAULT_VIRTIO_NET_MTU, DiskController, DiskCowMode, DiskSpec,
    GuestOs, HypervMode, MachineConfig, SmmMode,
};
use crate::virtio::blk::BlockFlushMode;
use crate::virtio::net::parse_mac;
use kosm_bus_host::{NetGuestFwd, NetHostFwd};
use std::net::Ipv4Addr;
use std::path::PathBuf;

const DEFAULT_KOSM_NET_MTU: u16 = 32_768;
const DEFAULT_PVG_HOSTMEM_MB: u64 = 512;
const DEFAULT_WINDOWS_PVG_SLOT: u8 = 0x06;

/// Result of parsing `guesthouse-vmm` CLI flags.
#[derive(Debug)]
pub enum CliParseOutcome {
    Version,
    Help,
    ProbeKvm { json: bool },
    Run(Box<MachineConfig>),
}

impl MachineConfig {
    /// Parse CLI arguments (excluding argv[0]) into a [`MachineConfig`] or an early exit notice.
    pub fn parse_args<I, S>(args: I) -> Result<CliParseOutcome, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut cfg = Self::default();
        let mut iter = args.into_iter().map(|s| s.as_ref().to_owned()).peekable();
        let mut guest_opt: Option<GuestOs> = None;
        let mut acpi_opt: Option<bool> = None;
        let mut smbios_opt: Option<bool> = None;
        let mut disk_controller_opt: Option<DiskController> = None;
        let mut pvg_slot_opt: Option<u8> = None;
        let mut tpm_builtin_opt: Option<bool> = None;
        let mut mtu_explicit = false;
        let mut pvg_hostmem_explicit = false;

        let next_val = |flag: &str, it: &mut dyn Iterator<Item = String>| -> Result<String, String> {
            it.next().ok_or_else(|| format!("missing value for {flag}"))
        };

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--version" | "-V" => return Ok(CliParseOutcome::Version),
                "--help" | "-h" => return Ok(CliParseOutcome::Help),
                "--probe-kvm" => return Ok(CliParseOutcome::ProbeKvm { json: false }),
                "--probe-kvm-json" => return Ok(CliParseOutcome::ProbeKvm { json: true }),
                "--guest" => {
                    let v = next_val("--guest", &mut iter)?;
                    guest_opt = Some(GuestOs::parse(&v)?);
                }
                "--acpi" => {
                    let v = next_val("--acpi", &mut iter)?;
                    acpi_opt = Some(parse_bool_flag("--acpi", &v)?);
                }
                "--smbios" => {
                    let v = next_val("--smbios", &mut iter)?;
                    smbios_opt = Some(parse_bool_flag("--smbios", &v)?);
                }
                "--smbios-oem" => {
                    cfg.smbios_oem.push(next_val("--smbios-oem", &mut iter)?);
                }
                "--run-dir" => cfg.run_dir = PathBuf::from(next_val("--run-dir", &mut iter)?),
                "--cpus" => {
                    let v = next_val("--cpus", &mut iter)?;
                    cfg.cpus = v.parse::<u32>().map_err(|_| format!("invalid --cpus '{v}'"))?;
                }
                "--memory-mb" => {
                    let v = next_val("--memory-mb", &mut iter)?;
                    cfg.memory_mb = v.parse::<u64>().map_err(|_| format!("invalid --memory-mb '{v}'"))?;
                }
                "--ipa-bits" => {
                    let v = next_val("--ipa-bits", &mut iter)?;
                    cfg.ipa_bits = Some(v.parse::<u32>().map_err(|_| format!("invalid --ipa-bits '{v}'"))?);
                }
                "--code" => cfg.code_path = PathBuf::from(next_val("--code", &mut iter)?),
                "--vars" => cfg.vars_path = PathBuf::from(next_val("--vars", &mut iter)?),
                "--disk" => {
                    cfg.disks.push(DiskSpec::from_path(PathBuf::from(next_val("--disk", &mut iter)?)))
                }
                "--disk-spec" => {
                    let v = next_val("--disk-spec", &mut iter)?;
                    cfg.disks.push(DiskSpec::parse(&v)?);
                }
                "--cdrom" => cfg.cdrom = Some(PathBuf::from(next_val("--cdrom", &mut iter)?)),
                "--answer-disc" => {
                    cfg.answer_disc = Some(PathBuf::from(next_val("--answer-disc", &mut iter)?))
                }
                "--usb-stick" => cfg.usb_stick = Some(PathBuf::from(next_val("--usb-stick", &mut iter)?)),
                "--xhci" => {
                    let v = next_val("--xhci", &mut iter)?;
                    cfg.xhci = Some(parse_bool_flag("--xhci", &v)?);
                }
                "--camera-sock" => {
                    cfg.camera_sock = Some(PathBuf::from(next_val("--camera-sock", &mut iter)?));
                }
                "--usb-helper-sock" => {
                    cfg.usb_helper_sock = Some(PathBuf::from(next_val("--usb-helper-sock", &mut iter)?));
                }
                "--boot-order" => {
                    let v = next_val("--boot-order", &mut iter)?;
                    cfg.boot_order = Some(BootOrder::parse(&v)?);
                }
                "--kernel" => cfg.kernel = Some(PathBuf::from(next_val("--kernel", &mut iter)?)),
                "--initrd" => cfg.initrd = Some(PathBuf::from(next_val("--initrd", &mut iter)?)),
                "--append" => cfg.append = Some(next_val("--append", &mut iter)?),
                "--disk-controller" => {
                    let v = next_val("--disk-controller", &mut iter)?;
                    disk_controller_opt = Some(DiskController::parse(&v)?);
                }
                "--disk-serial" => cfg.disk_serial = next_val("--disk-serial", &mut iter)?,
                "--disk-queues" => {
                    let v = next_val("--disk-queues", &mut iter)?;
                    cfg.disk_queues = v.parse::<u16>().map_err(|_| format!("invalid --disk-queues '{v}'"))?;
                }
                "--disk-flush" => {
                    let v = next_val("--disk-flush", &mut iter)?;
                    cfg.disk_flush = BlockFlushMode::parse(&v)?;
                }
                "--disk-nocache" => {
                    let v = next_val("--disk-nocache", &mut iter)?;
                    cfg.disk_nocache = parse_bool_flag("--disk-nocache", &v)?;
                }
                "--ram-swap-mb" => {
                    let v = next_val("--ram-swap-mb", &mut iter)?;
                    cfg.ram_swap_mb = v.parse::<u64>().map_err(|_| format!("invalid --ram-swap-mb '{v}'"))?;
                }
                "--no-net" => {
                    let v = next_val("--no-net", &mut iter)?;
                    cfg.no_net = parse_bool_flag("--no-net", &v)?;
                }
                "--mac" => {
                    let v = next_val("--mac", &mut iter)?;
                    cfg.mac = parse_mac(&v)?;
                }
                "--hostfwd" => {
                    let v = next_val("--hostfwd", &mut iter)?;
                    cfg.hostfwds.push(parse_hostfwd(&v)?);
                }
                "--mtu" => {
                    let v = next_val("--mtu", &mut iter)?;
                    cfg.mtu = v.parse::<u16>().map_err(|_| format!("invalid --mtu '{v}'"))?;
                    mtu_explicit = true;
                }
                "--fw-cfg" => {
                    let v = next_val("--fw-cfg", &mut iter)?;
                    let (name, val) = v
                        .split_once('=')
                        .ok_or_else(|| format!("invalid --fw-cfg '{v}' (expected name=value)"))?;
                    if name.is_empty() {
                        return Err("--fw-cfg name must not be empty".to_string());
                    }
                    cfg.fw_cfg.push((name.to_owned(), val.as_bytes().to_vec()));
                }
                "--fw-cfg-file" => {
                    let v = next_val("--fw-cfg-file", &mut iter)?;
                    let (name, path) = v
                        .split_once('=')
                        .ok_or_else(|| format!("invalid --fw-cfg-file '{v}' (expected opt/...=path)"))?;
                    Self::validate_fw_cfg_opt_name("--fw-cfg-file", name)?;
                    if path.is_empty() {
                        return Err(format!("--fw-cfg-file '{name}' path must not be empty"));
                    }
                    cfg.fw_cfg_files.push((name.to_owned(), PathBuf::from(path)));
                }
                "--fw-cfg-string" => {
                    let v = next_val("--fw-cfg-string", &mut iter)?;
                    let (name, val) = v
                        .split_once('=')
                        .ok_or_else(|| format!("invalid --fw-cfg-string '{v}' (expected opt/...=value)"))?;
                    Self::validate_fw_cfg_opt_name("--fw-cfg-string", name)?;
                    cfg.fw_cfg_strings.push((name.to_owned(), val.to_owned()));
                }
                "--tso" => {
                    let v = next_val("--tso", &mut iter)?;
                    cfg.tso = parse_bool_flag("--tso", &v)?;
                }
                "--kosm-bus" => {
                    let v = next_val("--kosm-bus", &mut iter)?;
                    // Validate service tokens eagerly.
                    let _ = crate::pci::parse_kosm_bus_services(&v)?;
                    cfg.kosm_bus = Some(v);
                }
                "--console-log" => {
                    cfg.console_log = Some(PathBuf::from(next_val("--console-log", &mut iter)?));
                }
                "--serial-sock" => {
                    cfg.serial_sock = Some(PathBuf::from(next_val("--serial-sock", &mut iter)?));
                }
                "--vmm-sock" => {
                    cfg.vmm_sock = Some(PathBuf::from(next_val("--vmm-sock", &mut iter)?));
                }
                "--pid-file" => {
                    cfg.pid_file = Some(PathBuf::from(next_val("--pid-file", &mut iter)?));
                }
                "--tpm-socket" => {
                    cfg.tpm_socket = Some(PathBuf::from(next_val("--tpm-socket", &mut iter)?));
                }
                "--tpm-builtin" => {
                    let v = next_val("--tpm-builtin", &mut iter)?;
                    tpm_builtin_opt = Some(parse_bool_flag("--tpm-builtin", &v)?);
                }
                "--pvg-slot" => {
                    let v = next_val("--pvg-slot", &mut iter)?;
                    pvg_slot_opt = Some(parse_pci_slot("--pvg-slot", &v)?);
                }
                "--pvg-socket" => {
                    cfg.pvg_socket = Some(PathBuf::from(next_val("--pvg-socket", &mut iter)?));
                }
                "--pvg-rom" => {
                    cfg.pvg_rom = Some(PathBuf::from(next_val("--pvg-rom", &mut iter)?));
                }
                "--pvg-hostmem-mb" => {
                    let v = next_val("--pvg-hostmem-mb", &mut iter)?;
                    cfg.pvg_hostmem_mb =
                        v.parse::<u64>().map_err(|_| format!("invalid --pvg-hostmem-mb '{v}'"))?;
                    pvg_hostmem_explicit = true;
                }
                "--pvg-kosm-only" => {
                    let v = next_val("--pvg-kosm-only", &mut iter)?;
                    cfg.pvg_kosm_only = parse_bool_flag("--pvg-kosm-only", &v)?;
                }
                "--fs-path" => cfg.fs_path = Some(PathBuf::from(next_val("--fs-path", &mut iter)?)),
                "--fs-bin" => cfg.fs_bin = Some(PathBuf::from(next_val("--fs-bin", &mut iter)?)),
                "--fs-supervisor-sock" => {
                    cfg.fs_supervisor_sock =
                        Some(PathBuf::from(next_val("--fs-supervisor-sock", &mut iter)?));
                }
                "--audio-helper-sock" => {
                    cfg.audio_helper_sock = Some(PathBuf::from(next_val("--audio-helper-sock", &mut iter)?));
                }
                "--sound-sock" => {
                    cfg.sound_sock = Some(PathBuf::from(next_val("--sound-sock", &mut iter)?));
                }
                "--sound-microphone" => {
                    let v = next_val("--sound-microphone", &mut iter)?;
                    cfg.sound_microphone = parse_bool_flag("--sound-microphone", &v)?;
                }
                "--net-helper-sock" => {
                    cfg.net_helper_sock = Some(PathBuf::from(next_val("--net-helper-sock", &mut iter)?));
                }
                "--link-net-helper-sock" => {
                    cfg.link_net_helper_sock =
                        Some(PathBuf::from(next_val("--link-net-helper-sock", &mut iter)?));
                }
                "--link-net-mac" => {
                    cfg.link_net_mac = Some(parse_mac(&next_val("--link-net-mac", &mut iter)?)?);
                }
                "--fs-tag" => cfg.fs_tag = next_val("--fs-tag", &mut iter)?,
                "--fs-writable" => {
                    let v = next_val("--fs-writable", &mut iter)?;
                    cfg.fs_writable = parse_bool_flag("--fs-writable", &v)?;
                }
                "--fs-project" => {
                    let v = next_val("--fs-project", &mut iter)?;
                    cfg.fs_project = parse_bool_flag("--fs-project", &v)?;
                }
                "--fs-noflush" => {
                    let v = next_val("--fs-noflush", &mut iter)?;
                    cfg.fs_noflush = parse_bool_flag("--fs-noflush", &v)?;
                }
                "--fs-quarantine" => {
                    let v = next_val("--fs-quarantine", &mut iter)?;
                    cfg.fs_quarantine = parse_bool_flag("--fs-quarantine", &v)?;
                }
                "--fs-cache-ms" => {
                    let v = next_val("--fs-cache-ms", &mut iter)?;
                    cfg.fs_cache_ms = v.parse::<u32>().map_err(|_| format!("invalid --fs-cache-ms '{v}'"))?;
                }
                "--net-queues" => {
                    let v = next_val("--net-queues", &mut iter)?;
                    cfg.net_queues =
                        v.parse::<u16>().map_err(|_| format!("invalid --net-queues '{v}'"))?.clamp(1, 4);
                }
                "--net-host-loopback" => {
                    let v = next_val("--net-host-loopback", &mut iter)?;
                    cfg.net_host_loopback = parse_bool_flag("--net-host-loopback", &v)?;
                }
                "--net-guestfwd" => {
                    let v = next_val("--net-guestfwd", &mut iter)?;
                    cfg.net_guestfwds.push(parse_net_guestfwd(&v)?);
                }
                "--audio-rate" => {
                    let v = next_val("--audio-rate", &mut iter)?;
                    cfg.audio_rate = v.parse::<u32>().map_err(|_| format!("invalid --audio-rate '{v}'"))?;
                }
                "--audio-channels" => {
                    let v = next_val("--audio-channels", &mut iter)?;
                    cfg.audio_channels =
                        v.parse::<u16>().map_err(|_| format!("invalid --audio-channels '{v}'"))?;
                }
                "--audio-volume" => {
                    let v = next_val("--audio-volume", &mut iter)?;
                    cfg.audio_volume =
                        v.parse::<u8>().map_err(|_| format!("invalid --audio-volume '{v}'"))?;
                }
                "--audio-muted" => {
                    let v = next_val("--audio-muted", &mut iter)?;
                    cfg.audio_muted = parse_bool_flag("--audio-muted", &v)?;
                }
                "--audio-capture" => {
                    let v = next_val("--audio-capture", &mut iter)?;
                    cfg.audio_capture = parse_bool_flag("--audio-capture", &v)?;
                }
                "--balloon" => {
                    let v = next_val("--balloon", &mut iter)?;
                    cfg.balloon = parse_bool_flag("--balloon", &v)?;
                }
                "--require-sandbox" => {
                    let v = next_val("--require-sandbox", &mut iter)?;
                    cfg.require_sandbox = parse_bool_flag("--require-sandbox", &v)?;
                }
                "--cpu-pin" => {
                    cfg.cpu_pin = Some(next_val("--cpu-pin", &mut iter)?);
                }
                "--halt-poll-ns" => {
                    let v = next_val("--halt-poll-ns", &mut iter)?;
                    cfg.halt_poll_ns =
                        Some(v.parse::<u32>().map_err(|_| format!("invalid --halt-poll-ns '{v}'"))?);
                }
                "--disk-cow" => {
                    let v = next_val("--disk-cow", &mut iter)?;
                    cfg.disk_cow = DiskCowMode::parse(&v)?;
                }
                "--input-sock" => {
                    cfg.input_sock = Some(PathBuf::from(next_val("--input-sock", &mut iter)?));
                }
                "--frame-sock" => {
                    cfg.frame_sock = Some(PathBuf::from(next_val("--frame-sock", &mut iter)?));
                }
                "--kvm-fd" => {
                    let v = next_val("--kvm-fd", &mut iter)?;
                    cfg.kvm_fd = Some(v.parse::<i32>().map_err(|_| format!("invalid --kvm-fd '{v}'"))?);
                }
                "--no-namespaces" => {
                    if let Some(next) = iter.peek()
                        && !next.starts_with('-')
                    {
                        let v = iter.next().unwrap();
                        cfg.no_namespaces = parse_bool_flag("--no-namespaces", &v)?;
                    } else {
                        cfg.no_namespaces = true;
                    }
                }
                "--smm" => {
                    let v = next_val("--smm", &mut iter)?;
                    cfg.smm = SmmMode::parse(&v)?;
                }
                "--hyperv" => {
                    if let Some(next) = iter.peek()
                        && !next.starts_with('-')
                    {
                        let v = iter.next().unwrap();
                        cfg.hyperv = HypervMode::parse(&v)?;
                    } else {
                        cfg.hyperv = HypervMode::On;
                    }
                }
                "--ram-fd" => {
                    let v = next_val("--ram-fd", &mut iter)?;
                    cfg.ram_fd = Some(v.parse::<i32>().map_err(|_| format!("invalid --ram-fd '{v}'"))?);
                }
                "--gpupv-iomem-fd" => {
                    let v = next_val("--gpupv-iomem-fd", &mut iter)?;
                    cfg.gpupv_iomem_fd =
                        Some(v.parse::<i32>().map_err(|_| format!("invalid --gpupv-iomem-fd '{v}'"))?);
                }
                "--gpupv-global-sock" => {
                    cfg.gpupv_global_sock = Some(PathBuf::from(next_val("--gpupv-global-sock", &mut iter)?));
                }
                "--gpupv-vgpu-sock" => {
                    cfg.gpupv_vgpu_sock = Some(PathBuf::from(next_val("--gpupv-vgpu-sock", &mut iter)?));
                }
                "--gpupv-render-vendor" => {
                    let v = next_val("--gpupv-render-vendor", &mut iter)?;
                    cfg.gpupv_render_vendor = Some(parse_u16_hex_or_dec("--gpupv-render-vendor", &v)?);
                }
                "--gpupv-render-device" => {
                    let v = next_val("--gpupv-render-device", &mut iter)?;
                    cfg.gpupv_render_device = Some(parse_u16_hex_or_dec("--gpupv-render-device", &v)?);
                }
                "--gpupv-render-luid" => {
                    let v = next_val("--gpupv-render-luid", &mut iter)?;
                    cfg.gpupv_render_luid = Some(parse_u64_hex_or_dec("--gpupv-render-luid", &v)?);
                }
                "--gpupv-render-version" => {
                    let v = next_val("--gpupv-render-version", &mut iter)?;
                    cfg.gpupv_render_version = Some(parse_u32_hex_or_dec("--gpupv-render-version", &v)?);
                }
                "--gpupv-render-hostcaps" => {
                    let v = next_val("--gpupv-render-hostcaps", &mut iter)?;
                    cfg.gpupv_render_hostcaps = Some(parse_u32_hex_or_dec("--gpupv-render-hostcaps", &v)?);
                }
                "--gpupv-vgpu-guid" => {
                    cfg.gpupv_vgpu_guid = Some(next_val("--gpupv-vgpu-guid", &mut iter)?);
                }
                "--vmbus-mmio-base" => {
                    let v = next_val("--vmbus-mmio-base", &mut iter)?;
                    cfg.vmbus_mmio_base = parse_u64_hex_or_dec("--vmbus-mmio-base", &v)?;
                    cfg.vmbus_mmio_base_explicit = true;
                }
                "--vmbus-mmio-size" => {
                    let v = next_val("--vmbus-mmio-size", &mut iter)?;
                    cfg.vmbus_mmio_size = parse_u64_hex_or_dec("--vmbus-mmio-size", &v)?;
                }
                "--nvfwd-sock" => {
                    cfg.nvfwd_sock = Some(PathBuf::from(next_val("--nvfwd-sock", &mut iter)?));
                }
                "--nvfwd-win-gb" => {
                    let v = next_val("--nvfwd-win-gb", &mut iter)?;
                    cfg.nvfwd_win_gb =
                        v.parse::<u32>().map_err(|_| format!("invalid --nvfwd-win-gb '{v}'"))?;
                }
                "--virgl-sock" => {
                    cfg.virgl_sock = Some(PathBuf::from(next_val("--virgl-sock", &mut iter)?));
                }
                "--virgl-hostmem-mb" => {
                    let v = next_val("--virgl-hostmem-mb", &mut iter)?;
                    cfg.virgl_hostmem_mb =
                        v.parse::<u64>().map_err(|_| format!("invalid --virgl-hostmem-mb '{v}'"))?;
                }
                "--virgl-width" => {
                    let v = next_val("--virgl-width", &mut iter)?;
                    cfg.virgl_width = v.parse::<u32>().map_err(|_| format!("invalid --virgl-width '{v}'"))?;
                }
                "--virgl-height" => {
                    let v = next_val("--virgl-height", &mut iter)?;
                    cfg.virgl_height =
                        v.parse::<u32>().map_err(|_| format!("invalid --virgl-height '{v}'"))?;
                }
                other if cfg.virtio_serial.take_flag(other, &mut iter)? => {}
                other => return Err(format!("unknown argument '{other}' (try --help)")),
            }
        }

        // Apply `--guest` defaults for any unset option regardless of flag order.
        cfg.guest = guest_opt.unwrap_or(GuestOs::Linux);
        cfg.acpi = acpi_opt.unwrap_or(matches!(cfg.guest, GuestOs::Windows));
        cfg.smbios = smbios_opt.unwrap_or(true);
        cfg.disk_controller = disk_controller_opt.unwrap_or(match cfg.guest {
            GuestOs::Linux => DiskController::Virtio,
            GuestOs::Windows => DiskController::Nvme,
        });
        cfg.pvg_slot = pvg_slot_opt.unwrap_or(match cfg.guest {
            GuestOs::Linux => DEFAULT_LINUX_PVG_SLOT,
            GuestOs::Windows => DEFAULT_WINDOWS_PVG_SLOT,
        });
        cfg.tpm_builtin = tpm_builtin_opt.unwrap_or(false);

        if !mtu_explicit {
            cfg.mtu = if cfg.kosm_net_active() { DEFAULT_KOSM_NET_MTU } else { DEFAULT_VIRTIO_NET_MTU };
        }
        if !pvg_hostmem_explicit {
            cfg.pvg_hostmem_mb =
                if cfg.pvg_socket.is_some() && cfg.pvg_kosm_only && matches!(cfg.guest, GuestOs::Linux) {
                    DEFAULT_PVG_HOSTMEM_MB
                } else {
                    0
                };
        }

        cfg.validate()?;
        Ok(CliParseOutcome::Run(Box::new(cfg)))
    }
}

fn parse_bool_flag(flag: &str, v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        other => Err(format!("invalid {flag} '{other}' (expected 0 or 1)")),
    }
}

fn parse_u16_hex_or_dec(flag: &str, v: &str) -> Result<u16, String> {
    let number = parse_u64_hex_or_dec(flag, v).ok().and_then(|number| u16::try_from(number).ok());
    number.ok_or_else(|| format!("invalid {flag} '{v}' (expected decimal or 0x-prefixed hex u16)"))
}

fn parse_u32_hex_or_dec(flag: &str, v: &str) -> Result<u32, String> {
    let number = parse_u64_hex_or_dec(flag, v).ok().and_then(|number| u32::try_from(number).ok());
    number.ok_or_else(|| format!("invalid {flag} '{v}' (expected decimal or 0x-prefixed hex u32)"))
}

fn parse_u64_hex_or_dec(flag: &str, v: &str) -> Result<u64, String> {
    let s = v.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        s.parse::<u64>()
    }
    .map_err(|_| format!("invalid {flag} '{v}' (expected decimal or 0x-prefixed hex u64)"))
}

fn parse_pci_slot(flag: &str, v: &str) -> Result<u8, String> {
    let s = v.trim();
    let parsed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16)
    } else {
        s.parse::<u8>()
    }
    .map_err(|_| format!("invalid {flag} '{v}' (expected PCI slot 1..=31 or 0x01..=0x1f)"))?;
    if !(1..=31).contains(&parsed) {
        return Err(format!("{flag} {parsed} (0x{parsed:02x}) must be in 1..=31"));
    }
    Ok(parsed)
}

fn parse_hostfwd(spec: &str) -> Result<NetHostFwd, String> {
    let parts: Vec<&str> = spec.split(':').collect();
    match parts.as_slice() {
        [proto, host_s, guest_s] if *proto == "tcp" || *proto == "udp" => {
            let host_port = host_s
                .parse::<u16>()
                .map_err(|_| format!("invalid --hostfwd host port '{host_s}' in '{spec}'"))?;
            let guest_port = guest_s
                .parse::<u16>()
                .map_err(|_| format!("invalid --hostfwd guest port '{guest_s}' in '{spec}'"))?;
            Ok(NetHostFwd { host_port, guest_port, udp: *proto == "udp" })
        }
        _ => Err(format!(
            "invalid --hostfwd '{spec}' (expected tcp:<host_port>:<guest_port> or udp:<host_port>:<guest_port>)"
        )),
    }
}

fn parse_net_guestfwd(spec: &str) -> Result<NetGuestFwd, String> {
    let mut parts = spec.splitn(3, ':');
    let Some(ip_s) = parts.next() else {
        return Err(format!("invalid --net-guestfwd '{spec}' (expected <ipv4>:<port>:<unix_path>)"));
    };
    let Some(port_s) = parts.next() else {
        return Err(format!("invalid --net-guestfwd '{spec}' (expected <ipv4>:<port>:<unix_path>)"));
    };
    let Some(path_s) = parts.next() else {
        return Err(format!("invalid --net-guestfwd '{spec}' (expected <ipv4>:<port>:<unix_path>)"));
    };
    let ip: Ipv4Addr =
        ip_s.parse().map_err(|_| format!("invalid --net-guestfwd IPv4 '{ip_s}' in '{spec}'"))?;
    let guest_port: u16 =
        port_s.parse().map_err(|_| format!("invalid --net-guestfwd port '{port_s}' in '{spec}'"))?;
    if guest_port == 0 {
        return Err(format!("invalid --net-guestfwd port 0 in '{spec}'"));
    }
    if path_s.is_empty() {
        return Err(format!("invalid --net-guestfwd empty unix path in '{spec}'"));
    }
    Ok(NetGuestFwd { guest_ipv4: ip.to_bits(), guest_port, unix_path: PathBuf::from(path_s) })
}

/// Usage help text printed by `--help`.
pub const CLI_USAGE: &str = "\
Usage: guesthouse-vmm [OPTIONS]

Options:
  --version, -V                   Print guesthouse-vmm version and exit
  --help, -h                      Print this usage message and exit
  --probe-kvm                     Probe host KVM/EL2/IPA/GICv3-ITS/SMCCC/Landlock caps (Markdown)
  --probe-kvm-json                Probe host KVM/EL2/IPA/GICv3-ITS/SMCCC/Landlock caps (JSON)
  --guest <linux|windows>         Guest OS profile controlling ACPI/NVMe/pvg-slot defaults (default: linux)
  --acpi <0|1>                    Expose ARM64 ACPI 6.4+ tables + ACPI GED (default: 0 Linux, 1 Windows)
  --smbios <0|1>                  Expose SMBIOS 3.0 tables via fw_cfg (default: 1)
  --smbios-oem <str>              Append SMBIOS Type 11 OEM string, e.g. ds=nocloud (repeatable)
  --run-dir <path>                Runtime directory (default for vmm.sock, vmm.pid, console.log)
  --cpus <N>                      Number of vCPUs (1..=64, default: 4)
  --memory-mb <MiB>               Guest RAM size in MiB (default: 2048)
  --ipa-bits <36|40>              Guest IPA width override, macOS only (default: host max up to 40)
  --code <path>                   Read-only UEFI code flash image (edk2-aarch64-code.fd)
  --vars <path>                   Persistent UEFI NVRAM flash image (vars.fd)
  --disk <path>                   Raw disk image (repeatable; first is primary boot disk)
  --disk-spec <json>              Structured disk JSON: {\"path\",\"read_only\",\"controller\",\"serial\",\"cow\",\"flush\"} (repeatable);
                                  \"cow\", \"flush\" and, for a host drive left open, {\"fd\",\"kind\":\"block\"|\"nbd\"} for \"path\" are Linux only
  --cdrom <path>                  Attach USB 3.0 CD-ROM ISO on xHCI port 5 (or AHCI with --xhci 0)
  --answer-disc <path>            Attach secondary answer ISO on xHCI port 6 (or AHCI with --xhci 0)
  --usb-stick <path>              Attach removable RW USB 3.0 stick image on xHCI port 9
  --xhci <0|1>                    Attach xHCI 1.1 controller with USB HID + CD-ROM (default: 1 Windows/CD-ROM/USB)
  --usb-helper-sock <path>        Out-of-process UsbHelper Unix socket for sandboxed host USB passthrough
  --boot-order <cd,hd|hd,cd>      Expose UEFI fw_cfg bootorder prioritizing CD-ROM or primary disk
  --kernel <path>                 Direct-boot ARM64 Linux kernel image via fw_cfg
  --initrd <path>                 Initrd image paired with --kernel via fw_cfg
  --append <cmdline>              Kernel command line paired with --kernel via fw_cfg
  --disk-controller <virtio|nvme> Primary boot disk controller, on Linux also sata (default: virtio Linux, nvme Windows)
  --disk-serial <str>             Primary disk serial (default: win0)
  --disk-queues <N>               Primary disk I/O queue count (1..=8, default: 4)
  --disk-flush <mode>             Flush mode: barrier | full | none (default: barrier)
  --disk-nocache <0|1>            Use Darwin F_NOCACHE on disk files (default: 0)
  --ram-swap-mb <MiB>             Built-in ram-swap (pv-hswap) size in MiB (default: 0)
  --no-net <0|1>                  Disable networking (omit 00:01.0 virtio-net-pci; default: 0)
  --mac <xx:xx:xx:xx:xx:xx>       Guest MAC address
  --hostfwd <tcp|udp:host:guest>  Forward 127.0.0.1:host -> 10.0.2.15:guest (repeatable)
  --mtu <bytes>                   NIC MTU (default: 32768 with Kosm-Net, else 1500)
  --fw-cfg <name=value>           Register fw_cfg file entry (repeatable)
  --fw-cfg-file <opt/...=path>    Register fw_cfg file loaded pre-jail with O_NOFOLLOW, <= 1 MiB (repeatable)
  --fw-cfg-string <opt/...=val>   Register fw_cfg string entry under opt/ (repeatable)
  --tso <0|1>                     Enable Apple Silicon ACTLR_EL1.EnTSO (default: 1)
  --balloon <0|1>                 Attach virtio-balloon-pci at 00:05.0 (default: 1)
  --tpm-socket <path>             Attach TPM 2.0 CRB backed by external swtpm Unix control socket
  --tpm-builtin <0|1>             Attach TPM 2.0 CRB backed by built-in in-process emulator (default: 0)
  --pvg-slot <slot>               Profil B PCI slot 1..=31 or hex (default: 0x10 Linux, 0x06 Windows)
  --pvg-socket <path>             Attach pvg-fwd at 00:<pvg-slot>.0 connected to host.sock
  --pvg-rom <path>                PCI Option ROM (kosmfb.rom) for pvg-fwd
  --pvg-hostmem-mb <MiB>          pvg-fwd BAR 2 hostmem in MiB (default: 512 Linux, 0 Windows; 0 disables)
  --pvg-kosm-only <0|1>           Expose Kosmodrom-only 1af4:10f1 identity (default: 1)
  --kosm-bus <services>           Attach kosm-bus-pci at 00:<pvg-slot>.1 (input+stream+fs+net+audio)
  --fs-path <path>                Shared folder root path for Kosm-FS
  --fs-bin <path>                 Optional path to guesthouse-fsd helper binary
  --fs-supervisor-sock <path>     Out-of-process FsdSupervisor Unix socket for zero-spawn Kosm-FS
  --audio-helper-sock <path>      Out-of-process AudioHelper Unix socket for sandboxed CoreAudio
  --net-helper-sock <path>        NetHelper Unix socket the guest's network goes through, Kosm-Net's or virtio-net's
  --link-net-helper-sock <path>   NetHelper Unix socket of a second card, the private link to the host (Linux)
  --link-net-mac <mac>            MAC address of the private link's card
  --fs-tag <str>                  Kosm-FS mount tag (default: guesthouse-fs)
  --fs-writable <0|1>             Allow writes in Kosm-FS (default: 0)
  --fs-project <0|1>              Project-files optimization in Kosm-FS (default: 0)
  --fs-noflush <0|1>              Disable fsync in Kosm-FS (default: 0)
  --fs-quarantine <0|1>           Quarantine guest-created files in Kosm-FS (default: 0)
  --fs-cache-ms <ms>              Kosm-FS metadata cache timeout in ms (default: 5000)
  --net-queues <N>                Kosm-Net queue pairs (1..=4, default: 2)
  --net-host-loopback <0|1>       Allow guest access to host loopback (default: 0)
  --net-guestfwd <ip:port:sock>   Forward guest TCP IP:port to host Unix socket (repeatable)
  --audio-rate <hz>               Kosm-Audio sample rate in Hz (default: 48000)
  --audio-channels <N>            Kosm-Audio channel count (1 or 2, default: 2)
  --audio-volume <0..255>         Kosm-Audio initial volume (default: 204)
  --audio-muted <0|1>             Kosm-Audio initial mute state (default: 0)
  --audio-capture <0|1>           Enable Kosm-Audio capture ring (default: 0)
  --console-log <path>            Serial console log file path (up to 16 MiB; on Linux with its newest end, on a Mac appended to)
  --serial-sock <path>            Interactive PL011 Unix stream socket path (0600, getpeereid)
  --virtio-serial <0|1>           Linux: attach a virtio-serial-pci controller, also without a port (default: 0)
  --virtio-serial-port <name=sock> Linux: named port on that controller, served on a Unix socket (0600; repeatable)
  --vmm-sock <path>               Control Unix socket path (default: <run-dir>/vmm.sock)
  --pid-file <path>               PID file path (default: <run-dir>/vmm.pid)
  --require-sandbox <0|1>         Fail startup if strict OS sandbox cannot be entered (default: 0)
  --cpu-pin <spec>                Pin vCPUs to host CPUs, e.g. 0-3 or 2,3,6,7 (Linux KVM)
  --halt-poll-ns <ns>             Per-VM KVM halt-poll cap in nanoseconds (0 disables; Linux KVM)
  --disk-cow <mode>               Throwaway disk CoW mode, Linux only: off | auto | reflink | overlay (default: off).
                                  Writes go to a nameless file beside the image, or to a disk spec's \"scratch_fd\"
  --input-sock <path>             Linux: the window's keyboard and pointer, in QMP (0600, peer euid)
  --frame-sock <path>             Linux ramfb guesthouse-frame-socket listener path
  --kvm-fd <fd>                   Pre-opened /dev/kvm file descriptor (>= 3; Linux KVM)
  --ram-fd <fd>                   Pre-opened sealed memfd for guest RAM handover (>= 3; Linux KVM)
  --no-namespaces [0|1]           Skip unprivileged Linux user/net/ipc/uts namespace isolation
  --smm <auto|on|off>             x86_64 Q35 System Management Mode policy (default: auto)
  --hyperv [auto|on|off]          Hyper-V enlightenments and VMBus policy (default: auto)
  --gpupv-iomem-fd <fd>           Pre-opened sealed memfd for GPU-PV VMBus IOMEM window (>= 3)
  --gpupv-global-sock <path>      Unix socket path for GPU-PV Global VMBus channel
  --gpupv-vgpu-sock <path>        Unix socket path for GPU-PV vGPU VMBus channel
  --gpupv-render-vendor <id>      PCI vendor ID for gpupv-render (hex or dec, default: 0x1414)
  --gpupv-render-device <id>      PCI device ID for gpupv-render (hex or dec, default: 0x008E)
  --gpupv-render-luid <u64>       Host GPU adapter LUID for gpupv-render (hex or dec)
  --gpupv-render-version <u32>    GPU-PV protocol version for gpupv-render (default: 43)
  --gpupv-render-hostcaps <u32>   GPU-PV host capability mask for gpupv-render (default: 1)
  --gpupv-vgpu-guid <uuid>        Override vGPU instance GUID for gpupv-vgpu and gpupv-render
  --vmbus-mmio-base <addr>        VMBus MMIO window guest physical base (default: 0x10000000000)
  --vmbus-mmio-size <bytes>       VMBus MMIO window size in bytes (default: 0x1000000000)
  --nvfwd-sock <path>             Out-of-process guesthouse-nvfwd-worker Unix socket (Linux NVIDIA guest)
  --nvfwd-win-gb <GiB>            nvfwd BAR 4 window size in GiB (power of 2 in 1..=256, default: 64)
  --virgl-sock <path>             Out-of-process guesthouse-virgl-worker Unix socket (Linux AMD/Intel guest)
  --virgl-hostmem-mb <MiB>        VirtIO-GPU BAR 2 hostmem in MiB (power of 2 in 64..=65536, default: 8192)
  --virgl-width <px>              VirtIO-GPU initial scanout width (64..=16384, default: 1920)
  --virgl-height <px>             VirtIO-GPU initial scanout height (64..=16384, default: 1080)
  -V, --version                   Print version
  -h, --help                      Show this help";

#[cfg(test)]
mod tests;
