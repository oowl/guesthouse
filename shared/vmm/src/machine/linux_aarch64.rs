// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux ARM64 KVM machine. Planning, boot image loading and device assembly
//! have no host CPU dependencies and use the same paths in host-side tests.

mod control;
mod plan;
mod signals;
mod sockets;

pub use self::signals::Arm64TerminationSignals;
use crate::acpi::{self, AcpiConfig, AcpiGicMsiMode};
use crate::arch::aarch64::kvm_layout::{
    Arm64IpaLayout, arm64_kvm_mpidr, select_ipa_bits, validate_arm64_memory_config, vm_type_for_ipa,
};
use crate::devices::capped_log::CappedLog;
use crate::devices::fw_cfg::{
    MAX_CMDLINE_BYTES, MAX_INITRD_BYTES, MAX_KERNEL_BYTES, ofw_pci_nvme_path, ofw_pci_sata_path,
    ofw_pci_usb_storage_path, ofw_pci_virtio_blk_path,
};
use crate::devices::pl011::DEFAULT_CONSOLE_LOG_MAX_BYTES;
use crate::devices::ramfb::{RamFb, RamFbFrameSink};
use crate::devices::{
    AcpiGed, BuiltinTpm2Backend, FwCfg, Ged, Pl011, Pl031, SwtpmBackend, TpmBackend, TpmCrb,
};
use crate::dtb::{DtbConfig, FdtBuilder, PHANDLE_APB_PCLK, PHANDLE_GIC, PHANDLE_GPIO};
use crate::error::VmmError;
use crate::firmware::{PFlashNvram, PFlashRom};
use crate::hypervisor::kvm::aarch64::{Arm64KvmCoordinator, Arm64VcpuInitPlan, arm64_cpu_affinity};
use crate::layout::*;
use crate::machine::disks::pause::flush_disks;
#[cfg(any(test, target_arch = "aarch64"))]
use crate::machine::disks::saves::last_saves;
use crate::machine::input::MachineInputRouter;
use crate::machine::{
    BootOrder, DiskController, HypervMode, IPA_BITS_ON_KVM, MachineConfig, PciSlotPlan, net_cards,
};
use crate::mem::GuestMemory;
use crate::mmio::MmioRouter;
use crate::pci::{
    AhciConfig, AhciPci, KosmBusPci, KosmBusPciConfig, NvfwdProxyConfig, NvfwdProxyPci, NvmePci,
    NvmePciConfig, PciBdf, PciBus, PciDummyFunc0, PciHostBridge, XhciConfig, XhciPci,
};
use crate::psci::ExitReason;
use crate::sandbox::SandboxReport;
use crate::smbios::{self, SmbiosConfig};
#[cfg(any(test, target_arch = "aarch64"))]
use crate::storage::last_saves::LastSaves;
use crate::storage::open_machine_disk;
use crate::storage::patience::PAUSE_PATIENCE;
use crate::traits::{
    AccelStats, BlockStats, DiscError, IoeventRegistry, IrqChip, MmioDevice, MsiMessage, Stage2Mapper,
    VmControlTarget, VmStatus, VmmInputEvent,
};
use crate::virtio::{
    HelperNetCard, RamSwapBackend, VirtioBalloonDevice, VirtioBlkDevice, VirtioGpuConfig, VirtioGpuDevice,
    VirtioPciDevice, VirtioRngDevice, VirtioSerialDevice, serial,
};
pub use control::Arm64LinuxControlTarget;
use kosm_bus_host::{
    AudioConfig, FsConfig, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_FS, KOSM_BUS_HOST_SVC_NET, NetConfig,
    UsbHelperClient,
};
pub use plan::{Arm64BootInfo, Arm64KvmPlatformPlan, load_arm64_linux_image, plan_arm64_kvm_platform};
use plan::{build_arm64_kvm_dtb, read_image};
#[cfg(target_arch = "aarch64")]
use sockets::RuntimePath;
pub use sockets::{ArmPlatformWorker, BoundArmSocket};
use sockets::{InteractiveUart, SerialTx, StreamDevice};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// KVM has one level per shared PCI pin. Track all functions driving that level.
struct PciIrqs {
    sink: Arc<dyn IrqChip>,
    lines: [Mutex<Vec<PciBdf>>; 4],
}

impl PciIrqs {
    fn for_device(self: &Arc<Self>, bdf: PciBdf) -> Arc<dyn IrqChip> {
        Arc::new(FunctionIrq { bus: self.clone(), bdf })
    }
}

struct FunctionIrq {
    bus: Arc<PciIrqs>,
    bdf: PciBdf,
}

impl IrqChip for FunctionIrq {
    fn set_irq_line(&self, intid: u32, level: bool) -> Result<(), VmmError> {
        if !(INTID_PCIE_INTA..=INTID_PCIE_INTD).contains(&intid) {
            return self.bus.sink.set_irq_line(intid, level);
        }
        let mut sources = self.bus.lines[(intid - INTID_PCIE_INTA) as usize].lock().unwrap();
        match (level, sources.iter().position(|&bdf| bdf == self.bdf)) {
            (true, None) => {
                if sources.is_empty() {
                    self.bus.sink.set_irq_line(intid, true)?;
                }
                sources.push(self.bdf);
            }
            (false, Some(index)) => {
                if sources.len() == 1 {
                    self.bus.sink.set_irq_line(intid, false)?;
                }
                sources.swap_remove(index);
            }
            _ => {}
        }
        Ok(())
    }
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.bus.sink.send_msi_message(MsiMessage { devid: self.bdf.requester_id(), ..msg })
    }
    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.bus.sink.register_irqfd(fd, gsi)
    }
    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.bus.sink.unregister_irqfd(fd, gsi)
    }
}

pub struct Arm64KvmPlatformDeps {
    pub mem: Arc<GuestMemory>,
    pub irq: Arc<dyn IrqChip>,
    pub stage2: Arc<dyn Stage2Mapper>,
    pub ioevent: Arc<dyn IoeventRegistry>,
    pub clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub ramfb_sink: Option<Arc<dyn RamFbFrameSink>>,
}

pub struct Arm64KvmAssembledTopology {
    pub plan: Arm64KvmPlatformPlan,
    pub boot: Arm64BootInfo,
    pub dtb: Vec<u8>,
    pub mem: Arc<GuestMemory>,
    pub pci_bus: Arc<PciBus>,
    pub mmio: Arc<MmioRouter>,
    pub fw_cfg: Arc<FwCfg>,
    pub ramfb: Option<Arc<RamFb>>,
    pub pl011: Arc<Pl011>,
    pub pl031: Arc<Pl031>,
    pub ged: Arc<Ged>,
    pub acpi_ged: Option<Arc<AcpiGed>>,
    pub tpm_crb: Option<Arc<TpmCrb>>,
    pub nvme: Vec<Arc<NvmePci>>,
    pub blk_devices: Vec<Arc<VirtioBlkDevice>>,
    /// Each SATA disk's controller.
    pub sata_disks: Vec<Arc<AhciPci>>,
    pub xhci: Option<Arc<XhciPci>>,
    pub ahci: Option<Arc<AhciPci>>,
    pub kosm_bus: Option<Arc<KosmBusPci>>,
    net_cards: Vec<Arc<HelperNetCard>>,
    pub link_bus: Option<Arc<KosmBusPci>>,
    pub nvfwd: Option<Arc<NvfwdProxyPci>>,
    pub virtio_gpu: Option<Arc<VirtioGpuDevice>>,
    pub virtio_serial: Option<Arc<VirtioSerialDevice>>,
    pub pflash0: Option<Arc<PFlashRom>>,
    pub pflash1: Option<Arc<PFlashNvram>>,
    stage2: Arc<dyn Stage2Mapper>,
    serial_tx: Option<Arc<SerialTx>>,
}

impl Arm64KvmAssembledTopology {
    pub fn start_workers(&self) -> Result<(), String> {
        if let Some(dev) = &self.nvfwd {
            dev.start_worker().map_err(|e| format!("nvfwd: {e}"))?;
        }
        if let Some(dev) = &self.virtio_gpu {
            dev.start_worker().map_err(|e| format!("virgl: {e}"))?;
        }
        if let Some(dev) = &self.virtio_serial {
            dev.start_worker().map_err(|e| format!("virtio-serial: {e}"))?;
        }
        for dev in self.kosm_bus.iter().chain(&self.link_bus) {
            dev.start_workers().map_err(|e| format!("Kosm-Bus: {e}"))?;
        }
        net_cards::start(&self.net_cards).map_err(|e| format!("virtio-net: {e}"))
    }

    fn flush(&self) -> Result<(), String> {
        let mut errors = flush_disks(PAUSE_PATIENCE, self.nvme.iter(), &self.blk_devices, &self.sata_disks);
        if let Some(vars) = &self.pflash1
            && let Err(e) = vars.sync()
        {
            errors.push(format!("NVRAM: {e}"));
        }
        self.pl011.flush();
        if errors.is_empty() { Ok(()) } else { Err(errors.join(", ")) }
    }

    #[cfg(any(test, target_arch = "aarch64"))]
    fn last_saves(&self) -> Result<Arc<LastSaves>, String> {
        let nvram = self.pflash1.clone().map(|vars| move || vars.sync());
        last_saves(self.nvme.iter(), &self.blk_devices, &self.sata_disks, nvram, self.tpm_crb.as_ref())
    }
}

/// Saves nothing: [`Self::last_saves`] does, once, with a time limit. Here a dead disk would hang for good.
impl Drop for Arm64KvmAssembledTopology {
    fn drop(&mut self) {
        self.ged.shutdown();
        self.pci_bus.reset_all();
        self.nvfwd.iter().for_each(|device| device.shutdown());
        self.virtio_gpu.iter().for_each(|device| device.shutdown());
        self.virtio_serial.iter().for_each(|device| device.shutdown());
        self.pl011.flush();
        if let Some(rom) = &self.pflash0
            && let Err(e) = self.stage2.unmap(PFLASH0_BASE, rom.size())
        {
            eprintln!("guesthouse-vmm: unmap ARM64 firmware: {e}");
        }
    }
}

fn install_fw_cfg(cfg: &MachineConfig, plan: &Arm64KvmPlatformPlan, fw: &FwCfg) -> Result<(), String> {
    if plan.firmware
        && let Some(kernel) = &cfg.kernel
    {
        fw.set_direct_boot(kernel, cfg.initrd.as_deref(), cfg.append.as_deref())
            .map_err(|e| format!("EDK2 Linux loader: {e}"))?;
    }
    if let Some(acpi) = &plan.acpi {
        acpi::install_fw_cfg(fw, &acpi::build_acpi_tables(acpi));
    }
    if cfg.smbios {
        let smbios = smbios::build_smbios3(&SmbiosConfig {
            num_cpus: cfg.cpus,
            memory_mb: cfg.memory_mb,
            oem_strings: cfg.smbios_oem.clone(),
            ..Default::default()
        });
        smbios::install_fw_cfg(fw, &smbios);
    }
    if let Some(order) = cfg.boot_order {
        let cd = cfg.cdrom.as_ref().and_then(|_| {
            plan.slots
                .xhci_bdf
                .map(|bdf| ofw_pci_usb_storage_path(bdf, 5))
                .or_else(|| plan.slots.ahci_bdf.map(|bdf| ofw_pci_sata_path(bdf, 0)))
        });
        let hd = plan.slots.primary_disk_bdf.map(|bdf| {
            match cfg.disks[0].effective_controller(cfg.disk_controller) {
                DiskController::Nvme => ofw_pci_nvme_path(bdf, 1),
                DiskController::Virtio => ofw_pci_virtio_blk_path(bdf),
                DiskController::Sata => ofw_pci_sata_path(bdf, 0),
            }
        });
        let paths = match order {
            BootOrder::CdHd => [cd, hd],
            BootOrder::HdCd => [hd, cd],
        };
        fw.set_bootorder(&paths.into_iter().flatten().collect::<Vec<_>>());
    }
    for (name, data) in &cfg.fw_cfg {
        fw.add_file(name, data.clone());
    }
    for (name, value) in &cfg.fw_cfg_strings {
        fw.add_file(name, value.as_bytes().to_vec());
    }
    for (name, path) in &cfg.fw_cfg_files {
        fw.add_file(name, read_image(path, "--fw-cfg-file", 1 << 20)?);
    }
    Ok(())
}

fn create_kosm_bus(
    cfg: &MachineConfig,
    bdf: PciBdf,
    deps: &Arm64KvmPlatformDeps,
    irq: Arc<dyn IrqChip>,
) -> Result<Arc<KosmBusPci>, String> {
    let mask = cfg.kosm_bus_service_mask();
    let fs = (mask & KOSM_BUS_HOST_SVC_FS != 0).then(|| FsConfig {
        share_path: cfg.fs_path.clone().unwrap_or_default(),
        fsd_bin: cfg.fs_bin.clone(),
        tag: cfg.fs_tag.clone(),
        cache_ms: cfg.fs_cache_ms,
        writable: cfg.fs_writable,
        project: cfg.fs_project,
        noflush: cfg.fs_noflush,
        quarantine: cfg.fs_quarantine,
        fs_supervisor_socket: cfg.fs_supervisor_sock.clone(),
    });
    let net = (mask & KOSM_BUS_HOST_SVC_NET != 0).then(|| NetConfig {
        mac: cfg.mac,
        num_queues: cfg.net_queues,
        mtu: u32::from(cfg.mtu),
        host_loopback: cfg.net_host_loopback,
        host_fwds: cfg.hostfwds.clone(),
        guest_fwds: cfg.net_guestfwds.clone(),
    });
    let audio = (mask & KOSM_BUS_HOST_SVC_AUDIO != 0).then_some(AudioConfig {
        sample_rate: cfg.audio_rate,
        channels: cfg.audio_channels,
        initial_volume: cfg.audio_volume,
        initial_muted: cfg.audio_muted,
        enable_capture: cfg.audio_capture,
    });
    let bus = KosmBusPci::create_deferred_with_helpers(
        KosmBusPciConfig {
            bdf,
            run_dir: cfg.run_dir.clone(),
            service_mask: mask,
            fs,
            net,
            audio,
            clock_offset: Some(deps.clock_offset.clone()),
        },
        cfg.net_helper_sock.as_deref(),
        cfg.audio_helper_sock.as_deref(),
        irq,
        deps.stage2.clone(),
    )
    .map_err(|e| format!("create Kosm-Bus: {e}"))?;
    Ok(Arc::new(bus.with_ioevent(deps.ioevent.clone())))
}

/// All connections, disk images and firmware are acquired on the single startup thread.
/// The caller maps RAM. This function owns the optional read-only pflash0 mapping.
pub fn assemble_arm64_kvm_platform(
    cfg: &MachineConfig,
    mut plan: Arm64KvmPlatformPlan,
    mut deps: Arm64KvmPlatformDeps,
) -> Result<Arm64KvmAssembledTopology, String> {
    let mem = deps.mem.clone();
    if mem.base_ipa() != RAM_BASE
        || mem.high_size() != 0
        || mem.size() as u64 != plan.ipa.ram_size
        || plan.dtb.num_vcpus != cfg.cpus
        || plan.disk_bdfs.len() != cfg.disks.len()
    {
        return Err("guest configuration does not match ARM64 platform plan".into());
    }
    let (boot, pflash0, pflash1) = if plan.firmware {
        let rom = PFlashRom::from_file(&cfg.code_path).map_err(|e| format!("load --code: {e}"))?;
        let vars = PFlashNvram::open(&cfg.vars_path).map_err(|e| format!("open --vars: {e}"))?;
        (
            Arm64BootInfo { entry_pc: PFLASH0_BASE, dtb_gpa: DTB_GPA, initrd: None },
            Some(Arc::new(rom)),
            Some(Arc::new(vars)),
        )
    } else {
        let kernel = read_image(
            cfg.kernel.as_deref().ok_or("missing --kernel")?,
            "--kernel",
            MAX_KERNEL_BYTES.min(mem.size()),
        )?;
        let initrd = cfg
            .initrd
            .as_deref()
            .map(|p| read_image(p, "--initrd", MAX_INITRD_BYTES.min(mem.size())))
            .transpose()?;
        (load_arm64_linux_image(&mem, &kernel, initrd.as_deref())?, None, None)
    };
    if plan.dtb.kaslr_seed.is_none() {
        let mut random = [0; 8];
        crate::os::get_random_bytes(&mut random).map_err(|e| format!("ARM64 KASLR seed: {e}"))?;
        plan.dtb.kaslr_seed = Some(u64::from_ne_bytes(random));
    }
    let dtb = build_arm64_kvm_dtb(&plan, boot, cfg.tpm_enabled())?;
    mem.write_bytes(boot.dtb_gpa, &dtb).ok_or("write ARM64 DTB")?;
    let fw_cfg = Arc::new(FwCfg::new(cfg.cpus, mem.clone()));
    install_fw_cfg(cfg, &plan, &fw_cfg)?;
    let ramfb = deps.ramfb_sink.take().map(|sink| RamFb::install(&fw_cfg, mem.clone(), sink));
    let console_log = cfg.resolved_console_log();
    let console_log = console_log
        .map(|path| CappedLog::start(&path, DEFAULT_CONSOLE_LOG_MAX_BYTES))
        .transpose()
        .map_err(|e| format!("PL011 console: {e}"))?
        .map(|log| Box::new(log) as Box<dyn Write + Send>);
    // The file holds itself to its size.
    let pl011 = Arc::new(Pl011::with_writer_and_cap(deps.irq.clone(), console_log, u64::MAX));
    let serial_tx = cfg.serial_sock.as_ref().map(|_| Arc::new(SerialTx::default()));
    // UTC for Windows guests as well. See the RTC of the x86_64 machine for the reason.
    let pl031 = Arc::new(Pl031::new(deps.irq.clone(), 0));
    let ged = Arc::new(Ged::new(deps.irq.clone()));
    let acpi_ged = plan.acpi.as_ref().map(|_| Arc::new(AcpiGed::new(deps.irq.clone())));
    let tpm: Option<Arc<dyn TpmBackend>> = if let Some(sock) = &cfg.tpm_socket {
        Some(Arc::new(SwtpmBackend::connect(sock).map_err(|e| format!("connect swtpm: {e}"))?))
    } else if cfg.tpm_builtin {
        Some(Arc::new(BuiltinTpm2Backend::try_new().map_err(|e| format!("init TPM2: {e}"))?))
    } else {
        None
    };
    let tpm_crb = tpm.map(|backend| Arc::new(TpmCrb::new(backend)));

    let pci_bus = Arc::new(PciBus::new_with_windows(
        PCIE_MMIO32_BASE,
        PCIE_MMIO32_SIZE,
        plan.ipa.mmio64_base,
        plan.ipa.mmio64_size,
    ));
    pci_bus.add_device(Arc::new(PciHostBridge::new()))?;
    let irqs = Arc::new(PciIrqs { sink: deps.irq.clone(), lines: Default::default() });
    let intx = |bdf: PciBdf| INTID_PCIE_INTA + u32::from(bdf.dev) % 4;
    let add_virtio = |bdf, device: Arc<dyn crate::virtio::VirtioDevice>| {
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(bdf, device, mem.clone(), irqs.for_device(bdf))))
    };
    let mut nvme = Vec::new();
    let mut blk_devices = Vec::new();
    let mut sata_disks = Vec::new();
    for (index, (disk, &bdf)) in cfg.disks.iter().zip(&plan.disk_bdfs).enumerate() {
        let serial = disk
            .serial
            .clone()
            .unwrap_or_else(|| if index == 0 { cfg.disk_serial.clone() } else { format!("extra{index}") });
        let backend = open_machine_disk(cfg, disk, serial.clone())?;
        match disk.effective_controller(cfg.disk_controller) {
            DiskController::Nvme => {
                let device = Arc::new(NvmePci::new(
                    NvmePciConfig { bdf, serial, max_io_queues: cfg.disk_queues, intx_intid: intx(bdf) },
                    backend,
                    mem.clone(),
                    irqs.for_device(bdf),
                ));
                pci_bus.add_device(device.clone())?;
                nvme.push(device);
            }
            DiskController::Virtio => {
                let disk = Arc::new(VirtioBlkDevice::new(backend, cfg.disk_queues));
                add_virtio(bdf, disk.clone())?;
                blk_devices.push(disk);
            }
            DiskController::Sata => {
                let device = AhciPci::with_disk(bdf, intx(bdf), backend, mem.clone(), irqs.for_device(bdf));
                let device = Arc::new(device.map_err(|e| format!("SATA disk {index}: {e}"))?);
                pci_bus.add_device(device.clone())?;
                sata_disks.push(device);
            }
        }
    }
    let slots = &plan.slots;
    if let Some(bdf) = slots.ram_swap_bdf {
        let size = cfg.ram_swap_mb.checked_mul(1 << 20).ok_or("--ram-swap-mb overflow")?;
        let swap = RamSwapBackend::new(size).map_err(|e| format!("ram-swap: {e}"))?;
        add_virtio(bdf, Arc::new(VirtioBlkDevice::new(Arc::new(swap), cfg.cpus.clamp(1, 4) as u16)))?;
    }
    add_virtio(slots.rng_bdf, Arc::new(VirtioRngDevice::new()))?;
    if let Some(bdf) = slots.balloon_bdf {
        add_virtio(bdf, Arc::new(VirtioBalloonDevice::new()))?;
    }
    let xhci = if let Some(bdf) = slots.xhci_bdf {
        let dev = Arc::new(
            XhciPci::new(
                XhciConfig {
                    bdf,
                    intx_intid: intx(bdf),
                    cdrom: cfg.cdrom.clone(),
                    answer_disc: cfg.answer_disc.clone(),
                    usb_stick: cfg.usb_stick.clone(),
                    relative_mouse: true,
                },
                mem.clone(),
                irqs.for_device(bdf),
            )
            .map_err(|e| format!("xHCI: {e}"))?,
        );
        pci_bus.add_device(dev.clone())?;
        Some(dev)
    } else {
        None
    };
    let ahci = if let Some(bdf) = slots.ahci_bdf {
        let mut ports = vec![cfg.cdrom.clone()];
        if cfg.answer_disc.is_some() {
            ports.push(cfg.answer_disc.clone());
        }
        let dev = Arc::new(
            AhciPci::new(AhciConfig { bdf, intx_intid: intx(bdf), ports }, mem.clone(), irqs.for_device(bdf))
                .map_err(|e| format!("AHCI: {e}"))?,
        );
        pci_bus.add_device(dev.clone())?;
        Some(dev)
    } else {
        None
    };
    let kosm_bus = if let Some(bdf) = plan.kosm_bdf {
        pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, bdf.dev)))?;
        let bus = create_kosm_bus(cfg, bdf, &deps, irqs.for_device(bdf))?;
        pci_bus.add_device(bus.clone())?;
        Some(bus)
    } else {
        None
    };
    let irq_of = |bdf| irqs.for_device(bdf);
    let net_cards = net_cards::add_virtio(cfg, slots, &pci_bus, &mem, irq_of)?;
    let clock = deps.clock_offset.clone();
    let link_bus =
        net_cards::add_kosm_link(cfg, slots, &pci_bus, clock, irq_of, &deps.stage2, &deps.ioevent)?;
    if cfg.nvfwd_sock.is_some() || cfg.virgl_sock.is_some() {
        mem.mark_shared_with_external_worker().map_err(|e| format!("share GPU RAM: {e}"))?;
    }
    let nvfwd = if let (Some(bdf), Some(sock)) = (slots.nvfwd_bdf, &cfg.nvfwd_sock) {
        let mut config = NvfwdProxyConfig::new(bdf, sock.clone());
        config.win_size = cfg.nvfwd_win_bytes();
        let dev =
            NvfwdProxyPci::connect_deferred(config, mem.clone(), irqs.for_device(bdf), deps.stage2.clone())
                .map_err(|e| format!("connect --nvfwd-sock {}: {e}", sock.display()))?;
        pci_bus.add_device(dev.clone())?;
        Some(dev)
    } else {
        None
    };
    let virtio_gpu = if let (Some(bdf), Some(sock)) = (slots.virtio_gpu_bdf, &cfg.virgl_sock) {
        let mut config = VirtioGpuConfig::new(sock.clone());
        config.hostmem_size = cfg.virgl_hostmem_bytes();
        config.width = cfg.virgl_width;
        config.height = cfg.virgl_height;
        let dev = VirtioGpuDevice::connect_deferred(config, mem.clone(), deps.stage2.clone())
            .map_err(|e| format!("connect --virgl-sock {}: {e}", sock.display()))?;
        add_virtio(bdf, dev.clone())?;
        Some(dev)
    } else {
        None
    };
    let virtio_serial = serial::attach(&cfg.virtio_serial, slots.virtio_serial_bdf, add_virtio)?;

    let mut router = MmioRouter::builder();
    if let Some(tx) = &serial_tx {
        router.register(PL011_BASE, PL011_SIZE, Arc::new(InteractiveUart(pl011.clone(), tx.clone())));
    } else {
        router.register(PL011_BASE, PL011_SIZE, pl011.clone());
    }
    router
        .register(PL031_BASE, PL031_SIZE, pl031.clone())
        .register(FW_CFG_BASE, FW_CFG_SIZE, fw_cfg.clone())
        .register(GED_BASE, GED_SIZE, ged.clone())
        .register(PCIE_ECAM_BASE, PCIE_ECAM_SIZE, pci_bus.ecam_device())
        .register(PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, pci_bus.mmio32_device())
        .register(plan.ipa.mmio64_base, plan.ipa.mmio64_size, pci_bus.mmio64_device());
    if let Some(dev) = &acpi_ged {
        router.register(ACPI_GED_BASE, ACPI_GED_SIZE, dev.clone());
    }
    if let Some(dev) = &tpm_crb {
        router.register(TPM_CRB_BASE, TPM_CRB_SIZE, dev.clone());
    }
    if let (Some(code), Some(vars)) = (&pflash0, &pflash1) {
        router.register(PFLASH0_BASE, PFLASH0_SIZE, code.clone()).register(
            PFLASH1_BASE,
            PFLASH1_SIZE,
            vars.clone(),
        );
    }
    let mmio = Arc::new(router.build().map_err(|e| format!("ARM64 MMIO: {e}"))?);
    if let Some(rom) = &pflash0 {
        // SAFETY: PFlashRom owns the page-aligned immutable mapping, retained both
        // by the topology and the KVM slot. Writes trap into the CFI device above.
        unsafe { deps.stage2.map_shared_slice(rom.host_ptr(), PFLASH0_BASE, rom.size(), false, rom.clone()) }
            .map_err(|e| format!("map pflash0 ROM: {e}"))?;
    }
    Ok(Arm64KvmAssembledTopology {
        plan,
        boot,
        dtb,
        mem,
        pci_bus,
        mmio,
        fw_cfg,
        ramfb,
        pl011,
        pl031,
        ged,
        acpi_ged,
        tpm_crb,
        nvme,
        blk_devices,
        sata_disks,
        xhci,
        ahci,
        kosm_bus,
        net_cards,
        link_bus,
        nvfwd,
        virtio_gpu,
        virtio_serial,
        pflash0,
        pflash1,
        stage2: deps.stage2,
        serial_tx,
    })
}

impl Arm64KvmAssembledTopology {
    pub fn bind_streams(&self, cfg: &MachineConfig) -> Result<Vec<BoundArmSocket>, String> {
        let mut sockets = Vec::new();
        if let (Some(path), Some(tx)) = (&cfg.serial_sock, &self.serial_tx) {
            sockets.push(
                BoundArmSocket::bind(path, StreamDevice::Serial(self.pl011.clone(), tx.clone()))
                    .map_err(|e| format!("bind --serial-sock: {e}"))?,
            );
        }
        if let Some(path) = &cfg.camera_sock {
            let xhci = self.xhci.clone().ok_or("--camera-sock requires xHCI")?;
            sockets.push(
                BoundArmSocket::bind(path, StreamDevice::Camera(xhci))
                    .map_err(|e| format!("bind --camera-sock: {e}"))?,
            );
        }
        Ok(sockets)
    }
}

impl Arm64KvmAssembledTopology {
    /// MachineConfig currently has no PMU or SVE switches. The feature policy
    /// stays explicit so callers configuring these extensions can opt in.
    pub fn vcpu_plans(
        &self,
        caps: &crate::hypervisor::kvm::KvmCaps,
        pmu: bool,
        sve: bool,
    ) -> Result<Vec<Arm64VcpuInitPlan>, VmmError> {
        (0..self.plan.dtb.num_vcpus)
            .map(|i| Arm64VcpuInitPlan::new(i, caps, pmu, sve, self.boot.entry_pc, self.boot.dtb_gpa))
            .collect()
    }
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub struct Machine;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
impl Machine {
    /// Run one VM through the first PSCI shutdown, reset, host quit or fatal exit.
    pub fn run(mut cfg: MachineConfig) -> Result<ExitReason, String> {
        use crate::control::ControlServer;
        use crate::control::qmp_input::BoundInputSocket;
        use crate::devices::ramfb::FrameSocketRamFbSink;
        use crate::hypervisor::kvm::aarch64::{Arm64KvmIrqChip, Arm64KvmVcpuManager};
        use crate::hypervisor::kvm::{KvmCaps, KvmVm, KvmVmConfig};
        use crate::sandbox::{self, HelperIsolation, NamespaceIsolation, SandboxStatus};
        use crate::traits::VmClock;
        use std::os::fd::{FromRawFd, IntoRawFd};
        use std::sync::OnceLock;

        cfg.validate()?;
        let helpers = HelperIsolation {
            has_fs_supervisor: cfg.fs_supervisor_sock.is_some(),
            has_audio_helper: cfg.audio_helper_sock.is_some(),
            has_net_helper: cfg.net_helper_sock.is_some(),
        };
        let eligible = sandbox::check_strict_eligibility_with_helpers(&cfg, helpers);
        if cfg.require_sandbox
            && let Err(reasons) = &eligible
        {
            return Err(format!("strict sandbox required but unavailable ({})", reasons.join(", ")));
        }

        // Validate every inherited number before opening any new descriptor. An
        // absent --ram-fd must never alias a freshly opened KVM or signal fd.
        for raw in [cfg.kvm_fd, cfg.ram_fd].into_iter().flatten() {
            // SAFETY: F_GETFD has no pointer argument and validates raw.
            if unsafe { libc::fcntl(raw, libc::F_GETFD) } < 0 {
                return Err(format!("invalid inherited fd {raw}: {}", io::Error::last_os_error()));
            }
        }
        let adopt = |raw: RawFd| -> Result<OwnedFd, String> {
            // SAFETY: the CLI transfers ownership, and cfg.validate() enforces
            // distinct non-stdio descriptor numbers checked above.
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: F_SETFD sets descriptor flags on this exclusively owned fd.
            if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(format!("set close-on-exec on fd {raw}: {}", io::Error::last_os_error()));
            }
            Ok(owned)
        };
        let ram_fd = cfg.ram_fd.map(adopt).transpose()?;
        let kvm_fd = match cfg.kvm_fd {
            Some(raw) => adopt(raw)?,
            None => OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open("/dev/kvm")
                .map_err(|e| format!("open /dev/kvm: {e}"))?
                .into(),
        };
        let probe_fd = kvm_fd.try_clone().map_err(|e| format!("dup /dev/kvm: {e}"))?;
        // SAFETY: the probe owns a distinct descriptor and closes it before KVM_CREATE_VM.
        let probe = unsafe { kvm_ioctls::Kvm::from_raw_fd(probe_fd.into_raw_fd()) };
        if probe.get_api_version() != kvm_bindings::KVM_API_VERSION as i32 {
            return Err("unsupported /dev/kvm API or invalid --kvm-fd".into());
        }
        let host = KvmCaps::query(&probe);
        drop(probe);
        let plan = plan_arm64_kvm_platform(&cfg, host.arm_vm_ipa_size, host_page_size())?;
        let vm = KvmVm::from_kvm_fd(
            kvm_fd,
            KvmVmConfig {
                ipa_bits: plan.vm_type,
                halt_poll_ns: cfg.halt_poll_ns,
                create_irqchip: false,
                create_pit2: false,
                ..Default::default()
            },
        )
        .map_err(|e| format!("create ARM64 KVM VM: {e}"))?;
        let caps = vm.caps();
        if caps.max_vcpus != 0 && cfg.cpus > caps.max_vcpus {
            return Err(format!("--cpus {} exceeds KVM limit {}", cfg.cpus, caps.max_vcpus));
        }
        let bytes = plan.ipa.ram_size as usize;
        let mem = Arc::new(
            match ram_fd {
                Some(fd) => GuestMemory::from_sealed_memfd_split(RAM_BASE, bytes, PCIE_ECAM_BASE, bytes, fd),
                None => GuestMemory::new(bytes),
            }
            .map_err(|e| format!("allocate ARM64 RAM: {e}"))?,
        );
        let stage2 = Arc::new(vm.stage2_mapper());
        stage2.map_guest_memory(&mem).map_err(|e| format!("register ARM64 RAM: {e}"))?;

        crate::machine::validate_or_create_run_dir(&cfg.run_dir)?;
        if !cfg.run_dir.as_os_str().is_empty() {
            cfg.run_dir =
                fs::canonicalize(&cfg.run_dir).map_err(|e| format!("canonicalize --run-dir: {e}"))?;
            // A virgl worker or a daemon has that socket itself, and binding it would take its place.
            if cfg.virgl_sock.is_none() && !cfg.gpupv_enabled() {
                cfg.frame_sock.get_or_insert_with(|| cfg.run_dir.join("frames.sock"));
            }
        }
        let signals =
            Arm64TerminationSignals::block().map_err(|e| format!("block termination signals: {e}"))?;
        let mut paths = Vec::new();
        let ramfb_sink = if let Some(path) = &cfg.frame_sock {
            let sink =
                FrameSocketRamFbSink::bind(path).map_err(|e| format!("bind {}: {e}", path.display()))?;
            let inode = fs::symlink_metadata(path).map_err(|e| format!("stat frames socket: {e}"))?.ino();
            paths.push(RuntimePath { path: path.clone(), inode });
            Some(Arc::new(sink) as Arc<dyn RamFbFrameSink>)
        } else {
            None
        };
        let clock = Arc::new(OnceLock::<Arc<dyn VmClock>>::new());
        let counter = clock.clone();
        let platform = Arc::new(assemble_arm64_kvm_platform(
            &cfg,
            plan,
            Arm64KvmPlatformDeps {
                mem: mem.clone(),
                stage2: stage2.clone(),
                irq: Arc::new(Arm64KvmIrqChip::new(vm.vm_fd().clone())),
                ioevent: Arc::new(vm.ioevent_registry()),
                ramfb_sink,
                clock_offset: Arc::new(move || counter.get().map_or(0, |clock| clock.clock_offset())),
            },
        )?);
        let plans = platform.vcpu_plans(&caps, false, false).map_err(|e| format!("plan ARM64 vCPUs: {e}"))?;
        let manager = Arm64KvmVcpuManager::new(&vm, platform.plan.ipa.vgic, &plans)
            .map_err(|e| format!("initialize ARM64 vCPUs and vGICv3: {e}"))?;
        let coord = manager.coordinator().clone();
        let _ = clock.set(coord.clock().clone());
        let weak = Arc::downgrade(&coord);
        stage2.set_on_fatal(Arc::new(move |msg| {
            if let Some(coord) = weak.upgrade() {
                coord.request_shutdown(ExitReason::Fatal(msg));
            }
        }));

        let usb = cfg
            .usb_helper_sock
            .as_deref()
            .map(|sock| UsbHelperClient::connect(sock).map(Arc::new))
            .transpose()
            .map_err(|e| format!("connect --usb-helper-sock: {e}"))?;
        let sockets = platform.bind_streams(&cfg)?;
        let control_path = cfg.resolved_vmm_sock();
        let bound = control_path
            .clone()
            .map(ControlServer::bind)
            .transpose()
            .map_err(|e| format!("bind vmm.sock: {e}"))?;
        let bound_input = cfg
            .input_sock
            .as_deref()
            .map(BoundInputSocket::bind)
            .transpose()
            .map_err(|e| format!("bind --input-sock: {e}"))?;
        if let Some(path) = cfg.resolved_pid_file() {
            if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| format!("create PID directory: {e}"))?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .map_err(|e| format!("open --pid-file: {e}"))?;
            let meta = file.metadata().map_err(|e| format!("stat --pid-file: {e}"))?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err("invalid --pid-file".into());
            }
            file.set_len(0)
                .and_then(|_| writeln!(file, "{}", std::process::id()))
                .map_err(|e| format!("write --pid-file: {e}"))?;
            paths.push(RuntimePath { path, inode: meta.ino() });
        }

        // No userspace workers exist yet. All device, control and vCPU threads
        // below inherit the same namespaces, Landlock rules and seccomp filter.
        if eligible.is_ok()
            && !cfg.no_namespaces
            && sandbox::jail_wanted()
            && let NamespaceIsolation::Unavailable { reason } = sandbox::try_unshare_vmm_namespaces()?
        {
            eprintln!("guesthouse-vmm: namespaces=unavailable ({reason})");
        }
        let unlink: Vec<_> = paths
            .iter()
            .map(|p| p.path.as_path())
            .chain(control_path.as_deref())
            .chain(cfg.serial_sock.as_deref())
            .chain(cfg.input_sock.as_deref())
            .chain(cfg.camera_sock.as_deref())
            .chain(cfg.virtio_serial.socket_paths())
            .collect();
        let status = sandbox::enter_strict_if_eligible_with_helpers(&cfg, helpers, &unlink)?;
        let report = SandboxReport::from_status(&status);
        let rules = match status {
            SandboxStatus::Applied { unlink_rules } => Some(unlink_rules),
            _ => None,
        };
        eprintln!("{}", report.startup_log_line(rules));

        let last_saves = platform.last_saves()?;
        coord.limit_the_end(Arc::clone(&last_saves));
        let watcher = signals.start(coord.clone()).map_err(|e| format!("start signal watcher: {e}"))?;
        platform.start_workers()?;
        let streams = sockets
            .into_iter()
            .map(BoundArmSocket::start)
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| format!("start ARM sockets: {e}"))?;
        let publisher = platform.ramfb.as_ref().map(|fb| fb.start_publisher(30));
        let target: Arc<dyn VmControlTarget> =
            Arc::new(Arm64LinuxControlTarget::new(&cfg, coord, platform.clone(), usb, report));
        let control = bound
            .map(|server| server.start(Arc::clone(&target)))
            .transpose()
            .map_err(|e| format!("start vmm.sock: {e}"))?;
        let input = bound_input
            .map(|bound| bound.start(target))
            .transpose()
            .map_err(|e| format!("start --input-sock: {e}"))?;
        let phys = crate::vcpu::GuestPhysMap::new(mem.clone(), platform.pflash0.clone());
        let result = manager
            .run(&phys, &platform.mmio, &platform.plan.cpu_affinity)
            .inspect(|reason| eprintln!("{}", reason.last_line()))
            .map_err(|e| format!("run ARM64 vCPUs: {e}"));
        // In this order. Nothing before the wait may wait for a disk.
        last_saves.vcpus_have_ended();
        drop((control, input, publisher, streams));
        last_saves.wait();
        drop((watcher, platform));
        if let Err(e) = stage2.unmap_guest_memory(&mem) {
            eprintln!("guesthouse-vmm: unregister ARM64 RAM: {e}");
        }
        result
    }
}

#[cfg(test)]
mod tests;
