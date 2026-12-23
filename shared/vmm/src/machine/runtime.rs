// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live Apple Silicon Hypervisor.framework virtual machine assembly, control target,
//! signal handling, and clean teardown.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use guesthouse_hvf_sys::{Vm, VmConfig};
use guesthouse_kosm_bus_proto::{
    KOSM_DROP_SPACE_WAKE_FILE, KOSM_INPUT_SHM_FILE, KOSM_INPUT_WAKE_FILE, KOSM_STREAM_AGENT_SOCK,
    KOSM_STREAM_APPS_SOCK, KOSM_STREAM_CLIP_SOCK, KOSM_STREAM_SHM_FILE, KOSM_STREAM_VDEC_SOCK,
    KOSM_STREAM_WAKE_FILE,
};
use kosm_bus_host::{
    AudioConfig, FsConfig, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_FS, KOSM_BUS_HOST_SVC_INPUT,
    KOSM_BUS_HOST_SVC_NET, KOSM_BUS_HOST_SVC_STREAM, NetConfig,
};

use crate::acpi::{self, AcpiConfig};
use crate::control::ControlServer;
use crate::devices::fw_cfg::{
    ofw_pci_nvme_path, ofw_pci_sata_path, ofw_pci_usb_storage_path, ofw_pci_virtio_blk_path,
};
use crate::devices::{
    AcpiGed, BuiltinTpm2Backend, FwCfg, Ged, Pl011, Pl031, SwtpmBackend, TpmBackend, TpmCrb, pl031,
};
use crate::dtb::{DtbConfig, build_guest_dtb};
use crate::firmware::{PFlashNvram, PFlashRom};
use crate::hypervisor::hvf::{GicController, HvfStage2Mapper, VcpuManager};
use crate::layout::{
    ACPI_GED_BASE, ACPI_GED_SIZE, DTB_GPA, FW_CFG_BASE, FW_CFG_SIZE, GED_BASE, GED_SIZE, INTID_PCIE_INTA,
    IPA_BITS, IpaLayout, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, PFLASH0_BASE, PFLASH0_SIZE, PFLASH1_BASE,
    PFLASH1_SIZE, PL011_BASE, PL011_SIZE, PL031_BASE, PL031_SIZE, RAM_BASE, TPM_CRB_BASE, TPM_CRB_SIZE,
};
use crate::machine::control_target::{MachineControlTarget, SignalWatcher};
use crate::machine::input::MachineInputRouter;
use crate::machine::{
    BootOrder, DiskController, GuestOs, MachineConfig, PciSlotPlan, validate_or_create_run_dir,
};
use crate::mem::GuestMemory;
use crate::mmio::MmioRouter;
use crate::pci::{
    AhciConfig, AhciPci, CameraSocketServer, KosmBusPci, KosmBusPciConfig, NvmePci, NvmePciConfig, PciBdf,
    PciBus, PciDummyFunc0, PciHostBridge, PvgFwdConfig, PvgFwdPci, XhciConfig, XhciPci,
    parse_kosm_bus_services,
};
use crate::psci::ExitReason;
use crate::sandbox::{HelperIsolation, SandboxReport, SandboxStatus};
use crate::smbios::{self, SmbiosConfig};
use crate::traits::{IrqSink, Stage2Mapper, VmControlTarget};
use crate::vcpu::{GuestPhysMap, VcpuRunConfig, VmSyncState, host_counter_ticks};
use crate::virtio::{
    FileBlockBackend, RamSwapBackend, VirtioBalloonDevice, VirtioBlkDevice, VirtioNetConfig, VirtioNetDevice,
    VirtioPciDevice, VirtioRngDevice,
};

/// Assembled and runnable native ARM64 virtual machine.
pub struct Machine;

impl Machine {
    /// Create, boot, and run the VM until shutdown (`PowerOff`, `Reset`, `Quit`, or signal).
    pub fn run(mut cfg: MachineConfig) -> Result<ExitReason, String> {
        cfg.validate()?;
        super::disks::refuse_what_only_linux_does(&cfg.disks, cfg.disk_cow)?;
        let helpers = HelperIsolation {
            has_fs_supervisor: cfg.fs_supervisor_sock.is_some(),
            has_audio_helper: cfg.audio_helper_sock.is_some(),
            has_net_helper: cfg.net_helper_sock.is_some(),
        };
        if cfg.require_sandbox
            && let Err(reasons) = crate::sandbox::check_strict_eligibility_with_helpers(&cfg, helpers)
        {
            return Err(format!(
                "--require-sandbox 1 refused startup: strict Seatbelt deferred ({})",
                reasons.join(", ")
            ));
        }
        validate_or_create_run_dir(&cfg.run_dir)?;
        if !cfg.run_dir.as_os_str().is_empty()
            && let Ok(canon) = fs::canonicalize(&cfg.run_dir)
        {
            cfg.run_dir = canon;
        }
        if let Some(sock) = cfg.serial_sock.take() {
            cfg.serial_sock = Some(canonicalize_parent_for_unlink(sock));
        }

        // 1. Create Hypervisor.framework VM with the widest supported IPA layout (36- or 40-bit).
        let mut vm_cfg = VmConfig::new().map_err(|e| format!("VmConfig::new: {e}"))?;
        let host_max_ipa = VmConfig::max_ipa_size().unwrap_or(IPA_BITS);
        let ipa_layout = match cfg.ipa_bits {
            Some(req) => {
                if req > host_max_ipa {
                    return Err(format!("--ipa-bits {req} exceeds host max IPA {host_max_ipa}-bit"));
                }
                IpaLayout::for_max_ipa_bits(req)?
            }
            None => IpaLayout::for_max_ipa_bits(host_max_ipa)?,
        };
        if ipa_layout.ipa_bits < IPA_BITS {
            eprintln!(
                "guesthouse-vmm: using {}-bit IPA layout (host max {host_max_ipa}-bit)",
                ipa_layout.ipa_bits
            );
        }
        vm_cfg
            .set_ipa_size(ipa_layout.ipa_bits)
            .map_err(|e| format!("set_ipa_size({}): {e}", ipa_layout.ipa_bits))?;
        let vm = Arc::new(Vm::create(Some(&vm_cfg)).map_err(|e| format!("hv_vm_create: {e}"))?);

        // 2. Create in-kernel GICv3 controller.
        let gic: Arc<dyn IrqSink> =
            Arc::new(GicController::create(&vm).map_err(|e| format!("GicController::create: {e}"))?);
        let stage2: Arc<dyn Stage2Mapper> =
            Arc::new(HvfStage2Mapper::with_ipa_limit(Arc::clone(&vm), ipa_layout.ipa_limit));

        // 3. Allocate and map guest physical RAM.
        // Prefer anonymous POSIX SHM (`shm_open` + `shm_unlink`) over a disk-backed file in
        // `run_dir`: macOS backs POSIX SHM with anonymous VM objects instead of APFS file
        // vnodes, avoiding UBC dirty-page SSD writeback and enabling `MADV_FREE_REUSABLE`
        // balloon reclaim while preserving `SCM_RIGHTS` FD sharing with `pvg-host`.
        let ram_size = usize::try_from(cfg.memory_mb * 1024 * 1024)
            .map_err(|_| "RAM size overflows usize".to_string())?;
        if (ram_size as u64) > ipa_layout.max_ram_size {
            return Err(format!(
                "--memory-mb {} exceeds {}-bit IPA RAM ceiling",
                cfg.memory_mb, ipa_layout.ipa_bits
            ));
        }
        let mem = match GuestMemory::new(ram_size) {
            Ok(m) => m,
            Err(shm_err) if !cfg.run_dir.as_os_str().is_empty() => {
                eprintln!(
                    "guesthouse-vmm: POSIX SHM guest RAM allocation failed ({shm_err}); falling back to run_dir file"
                );
                GuestMemory::new_in_dir(&cfg.run_dir, RAM_BASE, ram_size)
                    .map_err(|e| format!("GuestMemory allocation ({} MiB): {e}", cfg.memory_mb))?
            }
            Err(e) => return Err(format!("GuestMemory allocation ({} MiB): {e}", cfg.memory_mb)),
        };
        let mem = Arc::new(mem);
        mem.map_into_vm(&vm).map_err(|e| format!("GuestMemory::map_into_vm: {e}"))?;

        // 4. Load pflash0 (UEFI code ROM, Stage-2 RO+EXEC) and pflash1 (persistent vars.fd).
        let pflash0 = Arc::new(
            PFlashRom::from_file(&cfg.code_path)
                .map_err(|e| format!("load --code {}: {e}", cfg.code_path.display()))?,
        );
        pflash0.map_into_vm(&vm).map_err(|e| format!("PFlashRom::map_into_vm: {e}"))?;

        let pflash1 = Arc::new(
            PFlashNvram::open(&cfg.vars_path)
                .map_err(|e| format!("open --vars {}: {e}", cfg.vars_path.display()))?,
        );

        // 5. Build Flattened Device Tree (FDT v17) and place at RAM_BASE (0x4000_0000).
        let mut kaslr_bytes = [0u8; 8];
        crate::os::get_random_bytes(&mut kaslr_bytes)
            .map_err(|e| format!("get_random_bytes failed for KASLR seed: {e}"))?;
        let dtb = build_guest_dtb(&DtbConfig {
            num_vcpus: cfg.cpus,
            ram_size: ram_size as u64,
            bootargs: None,
            kaslr_seed: Some(u64::from_le_bytes(kaslr_bytes)),
            ipa_layout,
        })?;
        mem.write_bytes(DTB_GPA, &dtb).ok_or_else(|| "failed to write DTB into guest RAM".to_string())?;

        // 6. Instantiate platform devices: PL011, PL031, fw_cfg (+ ACPI/SMBIOS),
        //    GED/PL061, optional ACPI GED (`ACPI0013`), and optional TPM 2.0 CRB (`MSFT0101`).
        let console_path = cfg.resolved_console_log();
        let pl011 = Arc::new(
            Pl011::new(Arc::clone(&gic), console_path.as_deref())
                .map_err(|e| format!("open console log: {e}"))?,
        );
        let serial_sock_guard = match cfg.serial_sock {
            Some(ref sock) => Some(
                pl011
                    .attach_socket(sock)
                    .map_err(|e| format!("attach --serial-sock {}: {e}", sock.display()))?,
            ),
            None => None,
        };
        let rtc_base = match cfg.guest {
            GuestOs::Windows => pl031::local_time_offset_secs(),
            GuestOs::Linux => 0,
        };
        let pl031 = Arc::new(Pl031::new(Arc::clone(&gic), rtc_base));
        let fw_cfg = Arc::new(FwCfg::new(cfg.cpus, Arc::clone(&mem)));
        if let Some(ref kernel) = cfg.kernel {
            fw_cfg
                .set_direct_boot(kernel, cfg.initrd.as_deref(), cfg.append.as_deref())
                .map_err(|e| format!("configure direct boot --kernel {}: {e}", kernel.display()))?;
        }
        let tpm_enabled = cfg.tpm_enabled();
        if cfg.acpi {
            let acpi_blobs = acpi::build_acpi_tables(&AcpiConfig {
                num_cpus: cfg.cpus,
                ram_size: ram_size as u64,
                tpm_enabled,
                ipa_layout,
                ..AcpiConfig::default()
            });
            acpi::install_fw_cfg(&fw_cfg, &acpi_blobs);
        }
        if cfg.smbios {
            let smbios_cfg = SmbiosConfig {
                num_cpus: cfg.cpus,
                memory_mb: cfg.memory_mb,
                oem_strings: cfg.smbios_oem.clone(),
                ..SmbiosConfig::default()
            };
            let smbios_blobs = smbios::build_smbios3(&smbios_cfg);
            smbios::install_fw_cfg(&fw_cfg, &smbios_blobs);
        }
        for (name, data) in &cfg.fw_cfg {
            fw_cfg.add_file(name, data.clone());
        }
        let ged = Arc::new(Ged::new(Arc::clone(&gic)));
        let acpi_ged = if cfg.acpi { Some(Arc::new(AcpiGed::new(Arc::clone(&gic)))) } else { None };
        let tpm_crb = if let Some(ref sock) = cfg.tpm_socket {
            let backend: Arc<dyn TpmBackend> = Arc::new(
                SwtpmBackend::connect(sock)
                    .map_err(|e| format!("connect --tpm-socket {}: {e}", sock.display()))?,
            );
            Some(Arc::new(TpmCrb::new(backend)))
        } else if cfg.tpm_builtin {
            let backend: Arc<dyn TpmBackend> =
                Arc::new(BuiltinTpm2Backend::try_new().map_err(|e| format!("init builtin TPM2: {e}"))?);
            Some(Arc::new(TpmCrb::new(backend)))
        } else {
            None
        };

        // 7. Create shared `VmSyncState` BEFORE PCIe devices so `PvgFwdPci` and `KosmBusPci`
        //    observe the live `vtimer_offset` from initial handshake through every pause/resume.
        let sync = Arc::new(VmSyncState::new(cfg.cpus, host_counter_ticks()));

        let kosm_svc_mask = match cfg.kosm_bus.as_deref() {
            Some(spec) => parse_kosm_bus_services(spec)?,
            None => 0,
        };
        let kosm_net_active = (kosm_svc_mask & KOSM_BUS_HOST_SVC_NET) != 0;
        let slot_plan = PciSlotPlan::from_config(&cfg)?;

        // 8. Assemble PCIe Root Complex and exact non-overlapping Profil B devices.
        let pci_bus = Arc::new(PciBus::with_layout(ipa_layout));
        // 00:00.0 PCIe host bridge
        pci_bus.add_device(Arc::new(PciHostBridge::new()))?;

        // 00:01.0 virtio-net-pci (omitted when Kosm-Net is active so guest has one clean eth0)
        if let Some(net_bdf) = slot_plan.net_bdf {
            let mut net_spec = VirtioNetConfig {
                mac: cfg.mac,
                mtu: cfg.mtu,
                host_loopback: cfg.net_host_loopback,
                hostfwds: Vec::new(),
            }
            .with_net_hostfwds(&cfg.hostfwds)
            .with_guest_fwds(cfg.net_guestfwds.clone())
            .with_run_dir(cfg.run_dir.clone());
            if let Some(ref helper_sock) = cfg.net_helper_sock {
                net_spec = net_spec.with_net_helper_socket(helper_sock.clone());
            }
            let net_dev = Arc::new(VirtioNetDevice::new(net_spec));
            if cfg.net_helper_sock.is_some() {
                net_dev.connect_helper().map_err(|e| format!("connect virtio-net helper: {e}"))?;
            }
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                net_bdf,
                net_dev,
                Arc::clone(&mem),
                Arc::clone(&gic),
            )))?;
        }

        // Primary boot disk at 00:02.0 (NVMe 1.4 or virtio-blk-pci) + secondary disks
        // on unused slots (always skipping `cfg.pvg_slot`), honoring per-disk `--disk-spec`
        // `read_only`, `controller`, and `serial` overrides.
        let mut nvme_primary: Option<Arc<NvmePci>> = None;
        let mut nvme_extras: Vec<Arc<NvmePci>> = Vec::new();
        let mut blk_devices: Vec<Arc<VirtioBlkDevice>> = Vec::new();
        for (idx, disk) in cfg.disks.iter().enumerate() {
            let controller = disk.effective_controller(cfg.disk_controller);
            let (bdf, serial) = if idx == 0 {
                (
                    slot_plan.primary_disk_bdf.expect("primary_disk_bdf present"),
                    disk.serial.clone().unwrap_or_else(|| cfg.disk_serial.clone()),
                )
            } else {
                (
                    slot_plan.extra_disk_bdfs[idx - 1],
                    disk.serial.clone().unwrap_or_else(|| format!("extra{idx}")),
                )
            };
            let backend = Arc::new(
                FileBlockBackend::open(
                    &disk.path,
                    serial.clone(),
                    cfg.disk_flush,
                    cfg.disk_nocache,
                    disk.read_only,
                )
                .map_err(|e| format!("open --disk {}: {e}", disk.path.display()))?,
            );
            match controller {
                DiskController::Nvme => {
                    let intx_intid = INTID_PCIE_INTA + (u32::from(bdf.dev) % 4);
                    let nvme = Arc::new(NvmePci::new(
                        NvmePciConfig { bdf, serial, max_io_queues: cfg.disk_queues, intx_intid },
                        backend,
                        Arc::clone(&mem),
                        Arc::clone(&gic),
                    ));
                    pci_bus.add_device(nvme.clone())?;
                    if idx == 0 {
                        nvme_primary = Some(nvme);
                    } else {
                        nvme_extras.push(nvme);
                    }
                }
                DiskController::Virtio => {
                    let blk = Arc::new(VirtioBlkDevice::new(backend, cfg.disk_queues));
                    pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                        bdf,
                        blk.clone(),
                        Arc::clone(&mem),
                        Arc::clone(&gic),
                    )))?;
                    blk_devices.push(blk);
                }
                DiskController::Sata => return Err("a SATA disk is only there on Linux".to_string()),
            }
        }

        // 00:03.0 optional built-in ram-swap (pv-hswap)
        if let Some(swap_bdf) = slot_plan.ram_swap_bdf {
            let swap_bytes = cfg
                .ram_swap_mb
                .checked_mul(1024 * 1024)
                .ok_or_else(|| "--ram-swap-mb overflow".to_string())?;
            let swap_backend = Arc::new(
                RamSwapBackend::new(swap_bytes)
                    .map_err(|e| format!("create ram-swap ({} MiB): {e}", cfg.ram_swap_mb))?,
            );
            let swap_queues = (cfg.cpus.clamp(1, 4)) as u16;
            let swap_blk = Arc::new(VirtioBlkDevice::new(swap_backend, swap_queues));
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                swap_bdf,
                swap_blk,
                Arc::clone(&mem),
                Arc::clone(&gic),
            )))?;
        }

        // 00:04.0 virtio-rng-pci
        let rng_dev = Arc::new(VirtioRngDevice::new());
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            slot_plan.rng_bdf,
            rng_dev,
            Arc::clone(&mem),
            Arc::clone(&gic),
        )))?;

        // 00:05.0 optional virtio-balloon-pci (free-page reporting + deflate-on-oom)
        if let Some(balloon_bdf) = slot_plan.balloon_bdf {
            let balloon_dev = Arc::new(VirtioBalloonDevice::new());
            pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                balloon_bdf,
                balloon_dev,
                Arc::clone(&mem),
                Arc::clone(&gic),
            )))?;
        }

        // Optional xHCI 1.1 controller (USB HID Keyboard/Tablet + USB 3.0 BOT CD-ROM)
        // or fallback AHCI 1.3.1 ATAPI CD-ROM controller (when `--xhci 0`).
        let xhci = if let Some(xhci_bdf) = slot_plan.xhci_bdf {
            let intx_intid = INTID_PCIE_INTA + (u32::from(xhci_bdf.dev) % 4);
            let ctrl = Arc::new(
                XhciPci::new(
                    XhciConfig {
                        bdf: xhci_bdf,
                        intx_intid,
                        cdrom: cfg.cdrom.clone(),
                        answer_disc: cfg.answer_disc.clone(),
                        usb_stick: cfg.usb_stick.clone(),
                        relative_mouse: false,
                    },
                    Arc::clone(&mem),
                    Arc::clone(&gic),
                )
                .map_err(|e| format!("create xHCI controller: {e}"))?,
            );
            pci_bus.add_device(ctrl.clone())?;
            Some(ctrl)
        } else {
            None
        };
        let camera_sock_path = cfg.camera_sock.clone().map(canonicalize_parent_for_unlink);
        let mut camera_server = match (xhci.as_ref(), camera_sock_path.clone()) {
            (Some(ctrl), Some(sock)) => Some(
                CameraSocketServer::start(sock, Arc::clone(ctrl))
                    .map_err(|e| format!("start CameraSocketServer: {e}"))?,
            ),
            _ => None,
        };
        let usb_helper = match cfg.usb_helper_sock.as_deref() {
            Some(sock) => Some(Arc::new(
                kosm_bus_host::UsbHelperClient::connect(sock)
                    .map_err(|e| format!("connect usb-helper {}: {e}", sock.display()))?,
            )),
            None => None,
        };
        let ahci = if let Some(ahci_bdf) = slot_plan.ahci_bdf {
            let mut ports = vec![cfg.cdrom.clone()];
            if cfg.answer_disc.is_some() {
                ports.push(cfg.answer_disc.clone());
            }
            let intx_intid = INTID_PCIE_INTA + (u32::from(ahci_bdf.dev) % 4);
            let ctrl = Arc::new(
                AhciPci::new(
                    AhciConfig { bdf: ahci_bdf, intx_intid, ports },
                    Arc::clone(&mem),
                    Arc::clone(&gic),
                )
                .map_err(|e| format!("create AHCI CD-ROM controller: {e}"))?,
            );
            pci_bus.add_device(ctrl.clone())?;
            Some(ctrl)
        } else {
            None
        };

        if let Some(order) = cfg.boot_order {
            let cd_ofw = if cfg.cdrom.is_some() {
                slot_plan
                    .xhci_bdf
                    .map(|bdf| ofw_pci_usb_storage_path(bdf, 5))
                    .or_else(|| slot_plan.ahci_bdf.map(|bdf| ofw_pci_sata_path(bdf, 0)))
            } else {
                None
            };
            let hd_ofw = slot_plan.primary_disk_bdf.map(|bdf| {
                let ctrl = cfg
                    .disks
                    .first()
                    .map_or(cfg.disk_controller, |d| d.effective_controller(cfg.disk_controller));
                match ctrl {
                    DiskController::Nvme => ofw_pci_nvme_path(bdf, 1),
                    DiskController::Virtio => ofw_pci_virtio_blk_path(bdf),
                    DiskController::Sata => ofw_pci_sata_path(bdf, 0),
                }
            });
            let mut entries = Vec::with_capacity(2);
            match order {
                BootOrder::CdHd => {
                    if let Some(cd) = cd_ofw {
                        entries.push(cd);
                    }
                    if let Some(hd) = hd_ofw {
                        entries.push(hd);
                    }
                }
                BootOrder::HdCd => {
                    if let Some(hd) = hd_ofw {
                        entries.push(hd);
                    }
                    if let Some(cd) = cd_ofw {
                        entries.push(cd);
                    }
                }
            }
            fw_cfg.set_bootorder(&entries);
        }

        // 00:<pvg_slot>.0 pvg-fwd (Profil B Function 0) or benign multi-function stub when
        // only 00:<pvg_slot>.1 is attached.
        let pvg_fwd = if let Some(ref pvg_socket) = cfg.pvg_socket {
            let hostmem_size = cfg
                .pvg_hostmem_mb
                .checked_mul(1024 * 1024)
                .ok_or_else(|| "--pvg-hostmem-mb overflow".to_string())?;
            let sync_pvg = Arc::clone(&sync);
            let pvg = Arc::new(
                PvgFwdPci::connect(
                    PvgFwdConfig {
                        bdf: PciBdf::new(0, slot_plan.pvg_slot, 0),
                        socket_path: pvg_socket.clone(),
                        kosm_only: cfg.pvg_kosm_only,
                        hostmem_size,
                        rom_path: cfg.pvg_rom.clone(),
                        rom_bytes: None,
                        connect_timeout: Duration::from_secs(5),
                        max_ipa_bits: ipa_layout.ipa_bits,
                    },
                    Arc::clone(&mem),
                    Arc::clone(&gic),
                    Arc::clone(&stage2),
                    Arc::new(move || sync_pvg.vtimer_offset()),
                )
                .map_err(|e| format!("connect pvg-fwd ({}): {e}", pvg_socket.display()))?,
            );
            pci_bus.add_device(pvg.clone())?;
            Some(pvg)
        } else {
            if cfg.kosm_bus.is_some() {
                // Attach benign multi-function function 0 at `00:<pvg_slot>.0` so EDK2 and
                // guest PCIe enumeration scan function 1 (`kosm-bus-pci`).
                pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, slot_plan.pvg_slot)))?;
            }
            None
        };

        // 00:<pvg_slot>.1 optional native Kosm-Bus PCIe hub (Profil B Function 1)
        let kosm_bus = if cfg.kosm_bus.is_some() {
            let fs_cfg = if (kosm_svc_mask & KOSM_BUS_HOST_SVC_FS) != 0 {
                let share_path = match (&cfg.fs_path, &cfg.fs_supervisor_sock) {
                    (Some(p), _) => p.clone(),
                    (None, Some(_)) => PathBuf::new(),
                    (None, None) => {
                        return Err(
                            "--kosm-bus includes 'fs' which requires --fs-path <path> or --fs-supervisor-sock <path>"
                                .to_string(),
                        );
                    }
                };
                Some(FsConfig {
                    share_path,
                    fsd_bin: cfg.fs_bin.clone(),
                    tag: cfg.fs_tag.clone(),
                    cache_ms: cfg.fs_cache_ms,
                    writable: cfg.fs_writable,
                    project: cfg.fs_project,
                    noflush: cfg.fs_noflush,
                    quarantine: cfg.fs_quarantine,
                    fs_supervisor_socket: cfg.fs_supervisor_sock.clone(),
                })
            } else {
                None
            };
            let net_cfg = if kosm_net_active {
                Some(NetConfig {
                    mac: cfg.mac,
                    num_queues: cfg.net_queues.clamp(1, 4),
                    mtu: u32::from(cfg.mtu),
                    host_loopback: cfg.net_host_loopback,
                    host_fwds: cfg.hostfwds.clone(),
                    guest_fwds: cfg.net_guestfwds.clone(),
                })
            } else {
                None
            };
            let audio_cfg = if (kosm_svc_mask & KOSM_BUS_HOST_SVC_AUDIO) != 0 {
                Some(AudioConfig {
                    sample_rate: cfg.audio_rate,
                    channels: cfg.audio_channels,
                    initial_volume: cfg.audio_volume,
                    initial_muted: cfg.audio_muted,
                    enable_capture: cfg.audio_capture,
                })
            } else {
                None
            };
            let sync_kb = Arc::clone(&sync);
            let kb = Arc::new(
                KosmBusPci::create_with_helpers(
                    KosmBusPciConfig {
                        bdf: PciBdf::new(0, slot_plan.pvg_slot, 1),
                        run_dir: cfg.run_dir.clone(),
                        service_mask: kosm_svc_mask,
                        fs: fs_cfg,
                        net: net_cfg,
                        audio: audio_cfg,
                        clock_offset: Some(Arc::new(move || sync_kb.vtimer_offset())),
                    },
                    cfg.net_helper_sock.as_deref(),
                    cfg.audio_helper_sock.as_deref(),
                    Arc::clone(&gic),
                    Arc::clone(&stage2),
                )
                .map_err(|e| format!("create kosm-bus-pci: {e}"))?,
            );
            pci_bus.add_device(kb.clone())?;
            Some(kb)
        } else {
            None
        };

        // 9. Build lock-free MMIO router.
        let mut router_b = MmioRouter::builder();
        router_b
            .register(PFLASH0_BASE, PFLASH0_SIZE, pflash0.clone())
            .register(PFLASH1_BASE, PFLASH1_SIZE, pflash1.clone())
            .register(PL011_BASE, PL011_SIZE, pl011.clone())
            .register(PL031_BASE, PL031_SIZE, pl031)
            .register(FW_CFG_BASE, FW_CFG_SIZE, fw_cfg)
            .register(GED_BASE, GED_SIZE, ged.clone())
            .register(ipa_layout.pcie_ecam_base, ipa_layout.pcie_ecam_size, pci_bus.ecam_device())
            .register(PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, pci_bus.mmio32_device())
            .register(ipa_layout.pcie_mmio64_base, ipa_layout.pcie_mmio64_size, pci_bus.mmio64_device());
        if let Some(ref ag) = acpi_ged {
            router_b.register(ACPI_GED_BASE, ACPI_GED_SIZE, ag.clone());
        }
        if let Some(ref tpm) = tpm_crb {
            router_b.register(TPM_CRB_BASE, TPM_CRB_SIZE, tpm.clone());
        }
        let mmio = Arc::new(router_b.build().map_err(|e| format!("MmioRouter: {e}"))?);

        // 10. Write PID file before starting vCPUs/control server.
        let pid_file = cfg.resolved_pid_file().map(canonicalize_parent_for_unlink);
        if let Some(ref pf) = pid_file {
            if let Some(parent) = pf.parent()
                && !parent.as_os_str().is_empty()
            {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(|e| format!("mkdir pid_file parent: {e}"))?;
            }
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(pf)
                .map_err(|e| format!("open pid_file {}: {e}", pf.display()))?;
            writeln!(f, "{}", std::process::id())
                .map_err(|e| format!("write pid_file {}: {e}", pf.display()))?;
        }

        // 11. Spawn vCPU threads parked behind `start_guard` so control-socket bind and strict
        //     Seatbelt confinement finish strictly BEFORE guest instruction 0 executes.
        let phys = Arc::new(GuestPhysMap::new(Arc::clone(&mem), Some(Arc::clone(&pflash0))));
        let (vcpus, start_guard) = VcpuManager::spawn_with_sync_held(
            Arc::clone(&vm),
            VcpuRunConfig {
                num_vcpus: cfg.cpus,
                entry_pc: PFLASH0_BASE,
                boot_x0: DTB_GPA,
                tso: cfg.tso,
                require_tso: cfg.tso,
                parange_encoding: ipa_layout.parange_encoding,
            },
            phys,
            mmio,
            Arc::clone(&sync),
        )?;
        let vcpus = Arc::new(vcpus);

        // 12. Start quiescent `<run_dir>/vmm.sock` control server.
        let sandbox_report = Arc::new(OnceLock::new());
        let control_target: Arc<dyn VmControlTarget> = Arc::new(MachineControlTarget {
            vcpus: Arc::clone(&vcpus),
            ram: Arc::clone(&mem),
            ged: Arc::clone(&ged),
            acpi_ged: acpi_ged.clone(),
            pflash1: Arc::clone(&pflash1),
            nvme_primary: nvme_primary.clone(),
            nvme_extras: nvme_extras.clone(),
            blk_devices: blk_devices.clone(),
            ahci: ahci.clone(),
            xhci: xhci.clone(),
            usb_helper: usb_helper.clone(),
            pvg_fwd: pvg_fwd.clone(),
            kosm_bus: kosm_bus.clone(),
            input: MachineInputRouter::with_xhci(kosm_bus.clone(), xhci.clone(), Arc::clone(&pl011)),
            mixer: Mutex::new((cfg.audio_volume, cfg.audio_muted)),
            sandbox_report: Arc::clone(&sandbox_report),
        });
        let vmm_sock_path = cfg.resolved_vmm_sock().map(canonicalize_parent_for_unlink);
        let mut control = match vmm_sock_path.clone() {
            Some(sock) => Some(
                ControlServer::start(sock, control_target)
                    .map_err(|e| format!("start ControlServer: {e}"))?,
            ),
            None => None,
        };

        // 13. Install async-signal-safe SIGTERM/SIGINT handler via self-pipe (0 idle wakeups/s).
        let sig_guard = SignalWatcher::install(Arc::clone(&vcpus));

        // 13b. Enter strict `(deny default)` Seatbelt confinement if all active subsystems are
        //      sandbox-eligible, strictly BEFORE releasing vCPU 0 to execute guest code.
        let unlink_owned = collect_strict_unlink_paths(
            &cfg,
            kosm_svc_mask,
            pid_file.as_deref(),
            vmm_sock_path.as_deref(),
            camera_sock_path.as_deref(),
        );
        let unlink_refs: Vec<&Path> = unlink_owned.iter().map(PathBuf::as_path).collect();
        let sandbox_status =
            match crate::sandbox::enter_strict_if_eligible_with_helpers(&cfg, helpers, &unlink_refs) {
                Ok(status) => status,
                Err(err) => {
                    if let Some(ref pf) = pid_file {
                        let _ = fs::remove_file(pf);
                    }
                    return Err(err);
                }
            };
        let report = SandboxReport::from_status(&sandbox_status);
        let unlink_rules = match sandbox_status {
            SandboxStatus::Applied { unlink_rules } => Some(unlink_rules),
            _ => None,
        };
        eprintln!("{}", report.startup_log_line(unlink_rules));
        let _ = sandbox_report.set(report);

        // 14. Release vCPUs and block until guest powers off, resets, or host requests quit/signal.
        start_guard.release();
        let exit_reason = vcpus.wait();

        // 15. Clean deterministic teardown order.
        drop(sig_guard);
        if let Some(ref mut cam) = camera_server {
            cam.shutdown();
        }
        drop(camera_server);
        if let Some(ref mut srv) = control {
            srv.shutdown();
        }
        drop(control);
        drop(serial_sock_guard);
        ged.shutdown();
        if let Some(ref pvg) = pvg_fwd {
            pvg.begin_shutdown();
        }
        pci_bus.reset_all();
        if let Some(ref nvme) = nvme_primary {
            nvme.shutdown();
        }
        for nvme in &nvme_extras {
            nvme.shutdown();
        }
        for blk in &blk_devices {
            blk.shutdown();
        }
        if let Some(ref tpm) = tpm_crb {
            tpm.shutdown();
        }
        if let Err(e) = pflash1.sync() {
            eprintln!("guesthouse-vmm: the last flush of the NVRAM failed: {e}");
        }
        pl011.flush();

        // Keep `host.sock` open across slow Stage-2 unmap / `hv_vm_destroy()` so
        // `guesthouse-pvg-host` only observes EOF when the kernel reaps this process at exit.
        let pvg_exit_hold = pvg_fwd.as_ref().and_then(|p| p.defer_socket_close_for_exit());

        // Drop PCIe & platform devices (unmapping BAR 2/4 and joining helper threads) before unmapping RAM.
        drop(ahci);
        drop(xhci);
        drop(usb_helper);
        drop(nvme_extras);
        drop(nvme_primary);
        drop(pvg_fwd);
        drop(kosm_bus);
        drop(pci_bus);
        drop(tpm_crb);
        drop(acpi_ged);

        // Unmap Stage-2 RAM and ROM before dropping VM.
        let _ = pflash0.unmap_from_vm(&vm);
        let _ = mem.unmap_from_vm(&vm);

        if let Some(ref pf) = pid_file {
            let _ = fs::remove_file(pf);
        }

        std::mem::forget(pvg_exit_hold);
        Ok(exit_reason)
    }
}

fn canonicalize_parent_for_unlink(path: PathBuf) -> PathBuf {
    let Some(name) = path.file_name() else {
        return path;
    };
    let Some(parent) = path.parent() else {
        return path;
    };
    if parent.as_os_str().is_empty() {
        return path;
    }
    match fs::canonicalize(parent) {
        Ok(real_parent) => real_parent.join(name),
        Err(_) => path,
    }
}

fn collect_strict_unlink_paths(
    cfg: &MachineConfig,
    kosm_svc_mask: u32,
    pid_file: Option<&Path>,
    vmm_sock: Option<&Path>,
    camera_sock: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = pid_file {
        paths.push(p.to_path_buf());
    }
    if let Some(p) = vmm_sock {
        paths.push(p.to_path_buf());
    }
    if let Some(p) = camera_sock {
        paths.push(p.to_path_buf());
    }
    if let Some(ref p) = cfg.serial_sock {
        paths.push(p.clone());
    }
    if !cfg.run_dir.as_os_str().is_empty() {
        if (kosm_svc_mask & KOSM_BUS_HOST_SVC_INPUT) != 0 {
            paths.push(cfg.run_dir.join(KOSM_INPUT_SHM_FILE));
            paths.push(cfg.run_dir.join(KOSM_INPUT_WAKE_FILE));
        }
        if (kosm_svc_mask & KOSM_BUS_HOST_SVC_STREAM) != 0 {
            paths.push(cfg.run_dir.join(KOSM_STREAM_SHM_FILE));
            paths.push(cfg.run_dir.join(KOSM_STREAM_WAKE_FILE));
            paths.push(cfg.run_dir.join(KOSM_DROP_SPACE_WAKE_FILE));
            paths.push(cfg.run_dir.join(KOSM_STREAM_AGENT_SOCK));
            paths.push(cfg.run_dir.join(KOSM_STREAM_CLIP_SOCK));
            paths.push(cfg.run_dir.join(KOSM_STREAM_APPS_SOCK));
            paths.push(cfg.run_dir.join(KOSM_STREAM_VDEC_SOCK));
        }
    }
    paths
}
