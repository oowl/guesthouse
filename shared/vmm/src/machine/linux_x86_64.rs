// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux `x86_64` KVM virtual machine assembler (`Machine::run`), Q35 platform device wiring,
//! OVMF UEFI & direct Linux bzImage boot, single-threaded pre-jail resource binding, Landlock +
//! strict seccomp-BPF confinement, and deterministic teardown.

use crate::acpi as acpi_fw;
use crate::arch::x86_64::layout::{
    GSI_PCIE_INTA, GSI_PCIE_INTD, PORT_CMOS_BASE, PORT_COM1_BASE, PORT_FW_CFG_BASE, PORT_I8042_COMMAND,
    PORT_PCI_CFG_BASE, PORT_PIT_BASE, PORT_PM_BASE, PORT_SPEAKER, X86_ACPI_GED_BASE, X86_ACPI_GED_SIZE,
    X86_HIGH_RAM_BASE, X86_LAPIC_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE,
    X86_PCIE_ECAM_SIZE, X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE, X86_TPM_CRB_BASE, X86_TPM_CRB_SIZE,
    X86_TPM_PPI_BASE, X86_TPM_PPI_SIZE, ovmf_flash_layout, x86_pcie_mmio64_window,
};
use crate::arch::x86_64::{
    ApmSmiPort, CmosRtc, Com1Serial, CpuidEntry, FwCfgPio, HypervConfig, Ich9LpcBridge, Ich9PmDevice,
    PORT_APM_CTRL, PciLegacyConfigPio, PitSpeakerPort, Q35HostBridge, SmiInjector, SmiTarget, SmmCoordinator,
    SmmMemoryController, TPM_PPI_CONFIG_FILE, TpmPpi, X86AcpiConfig, X86PFlash, X86VmbusAcpiConfig,
    build_fw_cfg_e820, build_x86_acpi_tables, cpuid_from_kvm, igvm_parameter_areas, tpm_ppi_config,
    x86_acpi_ged,
};
use crate::control::ControlServer;
use crate::control::qmp_input::BoundInputSocket;
use crate::devices::fw_cfg::{
    ofw_pci_nvme_path, ofw_pci_sata_path, ofw_pci_usb_storage_path, ofw_pci_virtio_blk_path,
};
use crate::devices::gpupv::{
    GPUPV_VGPU_INSTANCE_GUID, GPUPV_VMBUS_WINDOW_BASE, GpupvChannelConfig, GpupvChannelDevice,
    GpupvIomemWindow,
};
use crate::devices::ramfb::{FrameSocketRamFbSink, RamFb, RamFbFrameSink};
use crate::devices::vmbus::{
    HvTimeSync, NoopSynicBackend, SynicBackend, VMBUS_DEFAULT_IRQ, VmbusBridge, VmbusDevice,
    VmbusExitHandler, VmbusGuid,
};
use crate::devices::{AcpiGed, BuiltinTpm2Backend, FwCfg, SwtpmBackend, TpmBackend, TpmCrb};
use crate::error::VmmError;
use crate::hypervisor::kvm::reset::{KvmChipState, ResetCause, query_reset_msrs};
use crate::hypervisor::kvm::{
    CpuAffinity, KvmSynicBackend, KvmVcpuConfig, KvmVcpuInit, KvmVcpuManager, KvmVm, KvmVmConfig,
    KvmVmCoordinator,
};
use crate::layout::{INTID_PCIE_INTA, INTID_PCIE_INTD, host_page_size};
use crate::machine::input::MachineInputRouter;
use crate::machine::linux_control_target::{LinuxControlTarget, LinuxSignalWatcher, last_saves};
use crate::machine::{
    BootOrder, DiskController, MachineConfig, PciSlotPlan, net_cards, resolve_smm_enabled,
    validate_or_create_run_dir,
};
use crate::mem::GuestMemory;
use crate::mmio::MmioRouter;
use crate::pci::{
    AhciConfig, AhciPci, GPUPV_RENDER_DEFAULT_DEVICE_ID, GPUPV_RENDER_DEFAULT_HOSTCAPS,
    GPUPV_RENDER_DEFAULT_LUID, GPUPV_RENDER_DEFAULT_VENDOR_ID, GPUPV_RENDER_DEFAULT_VERSION,
    GpupvRenderConfig, GpupvRenderPci, HdaConfig, HdaPci, KosmBusPci, KosmBusPciConfig, NvfwdProxyConfig,
    NvfwdProxyPci, NvmePci, NvmePciConfig, PciBdf, PciBus, PciDummyFunc0, SoundLink, XhciConfig, XhciPci,
    parse_kosm_bus_services,
};
use crate::pio::{PioDevice, PioRouter};
use crate::psci::ExitReason;
use crate::sandbox::{HelperIsolation, NamespaceIsolation, SandboxReport, SandboxStatus};
use crate::smbios::{self, SmbiosConfig};
use crate::storage::open_machine_disk;
use crate::traits::{IoeventRegistry, IrqChip, MsiMessage, Stage2Mapper, VmClock, VmControlTarget};
use crate::virtio::{
    HelperNetCard, RamSwapBackend, VirtioBalloonDevice, VirtioBlkDevice, VirtioGpuConfig, VirtioGpuDevice,
    VirtioPciDevice, VirtioRngDevice, VirtioSerialDevice, serial,
};
use guesthouse_kosm_bus_proto::{
    KOSM_DROP_SPACE_WAKE_FILE, KOSM_INPUT_SHM_FILE, KOSM_INPUT_WAKE_FILE, KOSM_STREAM_AGENT_SOCK,
    KOSM_STREAM_APPS_SOCK, KOSM_STREAM_CLIP_SOCK, KOSM_STREAM_SHM_FILE, KOSM_STREAM_VDEC_SOCK,
    KOSM_STREAM_WAKE_FILE,
};
use kosm_bus_host::{
    AudioConfig, FsConfig, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_FS, KOSM_BUS_HOST_SVC_INPUT,
    KOSM_BUS_HOST_SVC_NET, KOSM_BUS_HOST_SVC_STREAM, NetConfig, UsbHelperClient,
};
use kvm_bindings::{KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

mod assemble;
mod boot;
mod devices;
mod flash;
mod high_mmio;
mod reset;

pub(crate) use assemble::{assemble_q35_platform, build_x86_acpi_config};
use boot::{DirectLinuxBoot, X86Boot, X86KvmVcpuInit};
use devices::{I8042Reset, LateSmiInjector, OvmfDebugCon, Q35PciIrqs};
pub(crate) use flash::load_ovmf_flash;
use flash::read_fw_cfg_file;
pub(crate) use high_mmio::resolve_q35_high_mmio_layout;
#[cfg(test)]
pub(crate) use high_mmio::resolve_vmbus_mmio_window;
use high_mmio::{install_ovmf_mmio64, ovmf_gpa_limit};
use reset::WarmReset;

/// 1-page KVM real-mode identity map address (safely above LAPIC `0xfee0_1000` and below the
/// 16 MiB OVMF flash reservation `[0xff00_0000, 0x1_0000_0000)`).
pub(crate) const X86_KVM_IDENTITY_MAP_ADDR: u64 = 0xfeef_b000;

/// 3-page KVM Intel VMX TSS address (`0xfeef_c000..0xfeef_f000`).
pub(crate) const X86_KVM_TSS_ADDR: u64 = 0xfeef_c000;

/// Maximum combined OVMF flash size (`OVMF_CODE.fd` + optional `OVMF_VARS.fd`, 16 MiB).
const MAX_OVMF_FLASH_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum payload size accepted by `--fw-cfg-file <opt/...=path>` (1 MiB).
const MAX_FW_CFG_FILE_BYTES: usize = 1024 * 1024;

const OVMF_MMIO64_MB: &str = "opt/ovmf/X-PciMmio64Mb";

/// PCI device slot mask reserving `00:1f.0` for the Q35 ICH9 LPC bridge.
const Q35_RESERVED_PCI_SLOTS: u32 = 1u32 << 31;

/// Quiescent `ramfb` frame polling frequency while guest framebuffer is active and unpaused.
const RAMFB_REFRESH_HZ: u32 = 30;

/// KVM address limit and optional Hyper-V / VMBus / GPU-PV platform dependencies.
pub(crate) struct Q35HypervPlatformDeps {
    pub(crate) ovmf_gpa_limit: u64,
    pub(crate) synic: Option<Arc<dyn SynicBackend>>,
    pub(crate) vm_clock: Arc<dyn VmClock>,
    pub(crate) is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    pub(crate) gpupv_iomem_fd: Option<OwnedFd>,
}

#[cfg(test)]
struct NoopTestVmClock;

#[cfg(test)]
impl VmClock for NoopTestVmClock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        Ok(0)
    }

    fn resume_clock(&self, _paused_at: u64) -> Result<(), VmmError> {
        Ok(())
    }

    fn clock_offset(&self) -> u64 {
        0
    }
}

#[cfg(test)]
impl Q35HypervPlatformDeps {
    pub(crate) fn for_test(gpupv_iomem_fd: Option<OwnedFd>) -> Self {
        Self {
            ovmf_gpa_limit: 1 << 40,
            synic: None,
            vm_clock: Arc::new(NoopTestVmClock),
            is_paused: Arc::new(|| false),
            gpupv_iomem_fd,
        }
    }
}

/// Complete host-independent Q35 platform device graph (usable both by live [`Machine::run`] and
/// by unit tests running without `/dev/kvm`).
pub(crate) struct AssembledQ35Platform {
    pub(crate) pci_bus: Arc<PciBus>,
    pub(crate) mmio: Arc<MmioRouter>,
    pub(crate) pio: Arc<PioRouter>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fw_cfg: Arc<FwCfg>,
    pub(crate) ramfb: Option<Arc<RamFb>>,
    pub(crate) com1: Arc<Com1Serial>,
    pub(crate) acpi_ged: Arc<AcpiGed>,
    pub(crate) ich9_pm: Arc<Ich9PmDevice>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) smm: Option<Arc<SmmCoordinator>>,
    pub(crate) tpm_crb: Option<Arc<TpmCrb>>,
    pub(crate) tpm_ppi: Option<Arc<TpmPpi>>,
    pub(crate) nvme_primary: Option<Arc<NvmePci>>,
    pub(crate) nvme_extras: Vec<Arc<NvmePci>>,
    pub(crate) blk_devices: Vec<Arc<VirtioBlkDevice>>,
    /// Each SATA disk's controller.
    pub(crate) sata_disks: Vec<Arc<AhciPci>>,
    pub(crate) xhci: Option<Arc<XhciPci>>,
    pub(crate) sound: Option<Arc<HdaPci>>,
    pub(crate) ahci: Option<Arc<AhciPci>>,
    pub(crate) kosm_bus: Option<Arc<KosmBusPci>>,
    pub(crate) net_cards: Vec<Arc<HelperNetCard>>,
    pub(crate) link_bus: Option<Arc<KosmBusPci>>,
    pub(crate) vmbus: Option<Arc<VmbusBridge>>,
    pub(crate) timesync: Option<Arc<HvTimeSync>>,
    pub(crate) gpupv_window: Option<Arc<GpupvIomemWindow>>,
    pub(crate) gpupv_global: Option<Arc<GpupvChannelDevice>>,
    pub(crate) gpupv_vgpu: Option<Arc<GpupvChannelDevice>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) gpupv_render: Option<Arc<GpupvRenderPci>>,
    pub(crate) nvfwd: Option<Arc<NvfwdProxyPci>>,
    pub(crate) virtio_gpu: Option<Arc<VirtioGpuDevice>>,
    pub(crate) virtio_serial: Option<Arc<VirtioSerialDevice>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) acpi_cfg: X86AcpiConfig,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) mmio64_window: (u64, u64),
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) gpupv_arena_bounds: Option<Range<u64>>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) slot_plan: PciSlotPlan,
}

impl AssembledQ35Platform {
    /// Start deferred VMBus, `HvTimeSync`, and GPU-PV channel worker threads post-jail.
    pub(crate) fn start_hyperv_workers(&self) -> Result<(), String> {
        if let Some(ref vmbus) = self.vmbus {
            vmbus.start_workers().map_err(|e| format!("start VMBus workers: {e}"))?;
        }
        if let Some(ref ts) = self.timesync {
            ts.start_worker().map_err(|e| format!("start HvTimeSync worker: {e}"))?;
        }
        if let Some(ref g) = self.gpupv_global {
            g.start_worker().map_err(|e| format!("start gpupv-global worker: {e}"))?;
        }
        if let Some(ref v) = self.gpupv_vgpu {
            v.start_worker().map_err(|e| format!("start gpupv-vgpu worker: {e}"))?;
        }
        Ok(())
    }

    /// Start deferred Linux out-of-process GPU worker proxy threads (`nvfwd` / `virtio-gpu`) and the
    /// serial ports' and the sound card's own post-jail.
    pub(crate) fn start_gpu_workers(&self) -> Result<(), String> {
        if let Some(ref nvfwd) = self.nvfwd {
            nvfwd.start_worker().map_err(|e| format!("start nvfwd worker: {e}"))?;
        }
        if let Some(ref gpu) = self.virtio_gpu {
            gpu.start_worker().map_err(|e| format!("start virtio-gpu worker: {e}"))?;
        }
        if let Some(ref serial) = self.virtio_serial {
            serial.start_worker().map_err(|e| format!("start virtio-serial: {e}"))?;
        }
        if let Some(ref sound) = self.sound {
            sound.start_worker().map_err(|e| format!("start the sound card: {e}"))?;
        }
        Ok(())
    }

    /// Deterministically stop the threads [`Self::start_gpu_workers`] started.
    pub(crate) fn shutdown_gpu_devices(&self) {
        self.nvfwd.iter().for_each(|nvfwd| nvfwd.shutdown());
        self.virtio_gpu.iter().for_each(|gpu| gpu.shutdown());
        self.virtio_serial.iter().for_each(|serial| serial.shutdown());
    }

    /// Deterministically stop VMBus, `HvTimeSync`, GPU-PV channels, and unmap GPU-PV IOMEM.
    ///
    /// `vmbus.shutdown()` runs FIRST so `on_close()` enqueues `GPUPV_EVT_CLOSE` onto active
    /// `gpupv-global` and `gpupv-vgpu` daemon sockets while their relay workers are still alive,
    /// followed by `timesync`, a brief bounded flush window, `gpupv_global`/`gpupv_vgpu`, and
    /// finally `gpupv_window.unmap_all()`.
    pub(crate) fn shutdown_hyperv_devices(&self) {
        let has_gpupv = self.gpupv_global.is_some() || self.gpupv_vgpu.is_some();
        if let Some(ref vmbus) = self.vmbus {
            vmbus.shutdown();
        }
        if let Some(ref ts) = self.timesync {
            ts.shutdown();
        }
        if self.vmbus.is_some() && has_gpupv {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(ref g) = self.gpupv_global {
            g.shutdown();
        }
        if let Some(ref v) = self.gpupv_vgpu {
            v.shutdown();
        }
        if let Some(ref window) = self.gpupv_window {
            window.unmap_all();
        }
    }
}

/// Duplicate an inherited file descriptor with `F_DUPFD_CLOEXEC` (`>= 3`) so the launcher's
/// descriptor and its close-on-exec flag remain untouched (including on error) and stdio FDs
/// can never be adopted.
fn adopt_inherited_fd(flag: &str, raw_fd: i32) -> Result<OwnedFd, String> {
    if raw_fd <= 2 {
        return Err(format!("{flag} {raw_fd} must be >= 3"));
    }
    // SAFETY: `F_DUPFD_CLOEXEC` takes an integer lower bound and validates `raw_fd`.
    let duplicate = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate < 0 {
        return Err(format!("duplicate {flag} {raw_fd}: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `fcntl` returned a new descriptor owned exclusively by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

/// Close raw inherited CLI file descriptor numbers after all of them have been duplicated with
/// `F_DUPFD_CLOEXEC`, so no non-`CLOEXEC` duplicate remains open in the VMM process.
///
/// Only called by [`Machine::run`] after every inherited FD adoption succeeds (never on failure
/// and never in unit-test helpers that borrow caller FDs).
fn close_adopted_raw_fds(fds: [Option<i32>; 3]) {
    for raw_fd in fds.into_iter().flatten() {
        // SAFETY: `cfg.validate()` ensured each raw FD is `>= 3` and distinct, and all of them
        // were already duplicated via `F_DUPFD_CLOEXEC` before this call.
        unsafe {
            libc::close(raw_fd);
        }
    }
}

/// Keep the launcher's descriptor and its close-on-exec flag untouched, including on failure.
fn adopt_kvm_fd(raw_fd: i32) -> Result<OwnedFd, String> {
    let fd = adopt_inherited_fd("--kvm-fd", raw_fd)?;
    // KVM_GET_API_VERSION = _IO(KVMIO, 0x00) on Linux x86_64.
    const GET_API_VERSION: libc::Ioctl = (kvm_bindings::KVMIO << 8) as libc::Ioctl;
    // SAFETY: KVM_GET_API_VERSION takes no pointer argument. Probe only the owned duplicate.
    let version = unsafe { libc::ioctl(fd.as_raw_fd(), GET_API_VERSION, 0) };
    if version < 0 {
        return Err(format!("--kvm-fd {raw_fd} KVM_GET_API_VERSION: {}", std::io::Error::last_os_error()));
    }
    if version as u32 != kvm_bindings::KVM_API_VERSION {
        return Err(format!("--kvm-fd {raw_fd} has unsupported KVM API version {version}"));
    }
    Ok(fd)
}

fn write_pid_file(path: &Path) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open --pid-file {}: {e}", path.display()))?;
    let metadata = file.metadata().map_err(|e| format!("stat --pid-file {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("--pid-file {} must be a regular file", path.display()));
    }
    file.set_len(0).map_err(|e| format!("truncate --pid-file {}: {e}", path.display()))?;
    writeln!(file, "{}", std::process::id()).map_err(|e| format!("write --pid-file {}: {e}", path.display()))
}

fn namespaces_disabled_reason(
    cfg: &MachineConfig,
    helpers: HelperIsolation,
    jail_wanted: bool,
) -> Option<&'static str> {
    if cfg.no_namespaces {
        Some("--no-namespaces")
    } else if !jail_wanted {
        Some("sandbox disabled")
    } else if crate::sandbox::check_strict_eligibility_with_helpers(cfg, helpers).is_err() {
        // A deferred jail must also leave in-process services in the host namespaces.
        Some("strict sandbox deferred")
    } else {
        None
    }
}

/// Assembled and runnable native Linux `x86_64` KVM virtual machine.
pub struct Machine;

impl Machine {
    /// Run until shutdown. Preserve `Fatal` through teardown so the CLI can
    /// report the failing vCPU and return a nonzero exit status.
    pub fn run(mut cfg: MachineConfig) -> Result<ExitReason, String> {
        cfg.validate()?;
        let helpers = HelperIsolation {
            has_fs_supervisor: cfg.fs_supervisor_sock.is_some(),
            has_audio_helper: cfg.audio_helper_sock.is_some(),
            has_net_helper: cfg.net_helper_sock.is_some(),
        };
        if cfg.require_sandbox
            && let Err(reasons) = crate::sandbox::check_strict_eligibility_with_helpers(&cfg, helpers)
        {
            return Err(format!(
                "--require-sandbox 1 refused startup: strict sandbox deferred ({})",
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
        cfg.input_sock = cfg.input_sock.take().map(canonicalize_parent_for_unlink);
        if let Some(sock) = cfg.frame_sock.take() {
            cfg.frame_sock = Some(canonicalize_parent_for_unlink(sock));
        }

        // 1. Adopt all inherited FDs BEFORE opening `/dev/kvm` or any files/sockets so no new
        //    descriptor can accidentally alias a caller-supplied FD number.
        let adopted_kvm_fd = cfg.kvm_fd.map(adopt_kvm_fd).transpose()?;
        let adopted_ram_fd = cfg.ram_fd.map(|fd| adopt_inherited_fd("--ram-fd", fd)).transpose()?;
        let adopted_gpupv_iomem_fd =
            cfg.gpupv_iomem_fd.map(|fd| adopt_inherited_fd("--gpupv-iomem-fd", fd)).transpose()?;
        close_adopted_raw_fds([cfg.kvm_fd, cfg.ram_fd, cfg.gpupv_iomem_fd]);

        // Open or adopt `/dev/kvm` and initialize in-kernel IRQCHIP, PIT2, TSS, identity map,
        // and optional per-VM halt-poll cap.
        let kvm_cfg = KvmVmConfig {
            create_irqchip: true,
            create_pit2: true,
            pit_flags: KVM_PIT_SPEAKER_DUMMY,
            halt_poll_ns: cfg.halt_poll_ns,
            tss_addr: Some(X86_KVM_TSS_ADDR),
            identity_map_addr: Some(X86_KVM_IDENTITY_MAP_ADDR),
            ipa_bits: None,
        };
        let vm = match adopted_kvm_fd {
            Some(owned) => {
                KvmVm::from_kvm_fd(owned, kvm_cfg).map_err(|e| format!("KvmVm::from_kvm_fd: {e}"))?
            }
            None => KvmVm::new(kvm_cfg).map_err(|e| format!("KvmVm::new: {e}"))?,
        };
        let caps = vm.caps();
        if caps.max_vcpus > 0 && cfg.cpus > caps.max_vcpus {
            return Err(format!("--cpus {} exceeds host KVM max_vcpus ({})", cfg.cpus, caps.max_vcpus));
        }
        let smm_enabled = resolve_smm_enabled(&cfg, caps.supports_full_smm())?;
        let hyperv_enabled = cfg.hyperv_enabled();
        let hv_caps = KvmSynicBackend::probe_caps(vm.kvm());
        let hyperv_cfg = if hyperv_enabled {
            HypervConfig::windows_default(cfg.tpm_enabled() || smm_enabled)
        } else {
            HypervConfig::disabled()
        };
        let supported_cpuid = vm
            .kvm()
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(|e| format!("KVM_GET_SUPPORTED_CPUID: {e}"))?;
        let base_cpuid = cpuid_from_kvm(&supported_cpuid);
        let reset_msrs =
            query_reset_msrs(vm.kvm(), hyperv_enabled).map_err(|e| format!("KVM_GET_MSR_INDEX_LIST: {e}"))?;
        let chips = KvmChipState::capture(vm.vm_fd()).map_err(|e| format!("read KVM irqchip state: {e}"))?;

        // 2. Adopt pre-opened sealed RAM memfd (`--ram-fd`) or allocate split x86_64 guest RAM
        //    (2-MiB aligned sealed memfd + MADV_HUGEPAGE) and map into KVM memory slots.
        let ram_size = usize::try_from(cfg.memory_mb * 1024 * 1024)
            .map_err(|_| "RAM size overflows usize".to_string())?;
        let mem = Arc::new(match adopted_ram_fd {
            Some(owned_ram_fd) => GuestMemory::from_sealed_memfd_split(
                X86_LOW_RAM_BASE,
                X86_LOW_RAM_MAX as usize,
                X86_HIGH_RAM_BASE,
                ram_size,
                owned_ram_fd,
            )
            .map_err(|e| format!("GuestMemory::from_sealed_memfd_split ({} MiB): {e}", cfg.memory_mb))?,
            None => GuestMemory::new_split(
                X86_LOW_RAM_BASE,
                X86_LOW_RAM_MAX as usize,
                X86_HIGH_RAM_BASE,
                ram_size,
            )
            .map_err(|e| format!("GuestMemory::new_split ({} MiB): {e}", cfg.memory_mb))?,
        });
        let stage2 = Arc::new(vm.stage2_mapper());
        let irq_chip: Arc<dyn IrqChip> = Arc::new(vm.irq_chip());
        let ioevent: Arc<dyn IoeventRegistry> = Arc::new(vm.ioevent_registry());
        let vm_clock = Arc::new(vm.vm_clock());
        stage2
            .map_guest_memory_with_smm(&mem, smm_enabled)
            .map_err(|e| format!("map guest memory (smm={smm_enabled}): {e}"))?;

        let kvm_synic: Option<Arc<KvmSynicBackend>> = if hyperv_enabled {
            Some(
                KvmSynicBackend::new(Arc::clone(vm.vm_fd()), Arc::clone(&mem), cfg.cpus, hv_caps)
                    .map_err(|e| format!("KvmSynicBackend::new: {e}"))?,
            )
        } else {
            None
        };
        let synic_backend: Option<Arc<dyn SynicBackend>> =
            kvm_synic.as_ref().map(|s| Arc::clone(s) as Arc<dyn SynicBackend>);

        // 3. Load boot payload BEFORE entering sandbox (direct Linux bzImage or OVMF UEFI flash).
        let mut ovmf_code_mapped = None;
        let mut ovmf_vars_for_mmio: Option<(u64, u64, Arc<X86PFlash>)> = None;
        let mut pflash1_handle: Option<Arc<X86PFlash>> = None;
        let mut smm_flash_range: Option<(u64, u64)> = None;

        let boot = Arc::new(if let Some(ref kernel_path) = cfg.kernel {
            let cmdline = cfg.append.as_deref().unwrap_or("");
            let acpi_cfg = build_x86_acpi_config(&cfg, &mem, false)?;
            let linux = DirectLinuxBoot::open(kernel_path, cfg.initrd.as_deref(), cmdline, acpi_cfg)?;
            X86Boot::direct(linux, &mem)?
        } else {
            let flash = load_ovmf_flash(&cfg.code_path, &cfg.vars_path, smm_enabled)?;
            let code_size = usize::try_from(flash.code_flash.size())
                .map_err(|_| "OVMF code size overflows usize".to_string())?;
            stage2
                .map_rom_owned(flash.code_flash.backing_arc(), flash.code_base)
                .map_err(|e| format!("map OVMF code ROM at 0x{:x}: {e}", flash.code_base))?;
            ovmf_code_mapped = Some((flash.code_base, code_size));
            let parameter_areas = igvm_parameter_areas((*flash.code_flash.backing_arc()).as_ref());
            if let Some((vbase, vsize, nvram)) = flash.vars {
                pflash1_handle = Some(Arc::clone(&nvram));
                if smm_enabled {
                    smm_flash_range = Some((vbase, vsize));
                }
                ovmf_vars_for_mmio = Some((vbase, vsize, nvram));
            }
            X86Boot::Ovmf { parameter_areas }
        });

        // 4. Bind optional `ramfb` frame socket BEFORE entering jail (0 threads spawned).
        let ramfb_sink: Option<Arc<dyn RamFbFrameSink>> = match cfg.frame_sock.as_deref() {
            Some(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)
                        .map_err(|e| format!("mkdir --frame-sock parent: {e}"))?;
                }
                let sink = FrameSocketRamFbSink::bind(path)
                    .map_err(|e| format!("bind --frame-sock {}: {e}", path.display()))?;
                Some(Arc::new(sink))
            }
            None => None,
        };

        // 5. Assemble Q35 PCIe / MMIO / PIO platform (disks, fw_cfg, ACPI, SMBIOS, COM1 unstarted).
        let coord_slot: Arc<OnceLock<Weak<KvmVmCoordinator>>> = Arc::new(OnceLock::new());
        let coord_fatal = Arc::clone(&coord_slot);
        stage2.set_on_fatal(Arc::new(move |msg| {
            eprintln!("guesthouse-vmm: fatal KVM memory error: {msg}");
            if let Some(coord) = coord_fatal.get().and_then(Weak::upgrade) {
                coord.request_shutdown(ExitReason::Fatal(msg));
            }
        }));
        let coord_quiesce_pause = Arc::clone(&coord_slot);
        let coord_quiesce_resume = Arc::clone(&coord_slot);
        stage2.set_quiesce_hooks(
            Arc::new(move || match coord_quiesce_pause.get().and_then(Weak::upgrade) {
                Some(coord) => coord.pause_peers(),
                None => Ok(()),
            }),
            Arc::new(move || match coord_quiesce_resume.get().and_then(Weak::upgrade) {
                Some(coord) => coord.resume_peers(),
                None => Ok(()),
            }),
        );
        let coord_poweroff = Arc::clone(&coord_slot);
        let on_poweroff: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(coord) = coord_poweroff.get().and_then(Weak::upgrade) {
                coord.request_shutdown(ExitReason::PowerOff);
            }
        });
        let coord_reset = Arc::clone(&coord_slot);
        let on_reset: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(coord) = coord_reset.get().and_then(Weak::upgrade) {
                coord.request_reset(ResetCause::GuestPort);
            }
        });
        let clock_for_kb = Arc::clone(&vm_clock);
        let clock_offset: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(move || clock_for_kb.clock_offset());

        let smi_injector: Arc<dyn SmiInjector> = Arc::new(LateSmiInjector(Arc::clone(&coord_slot)));
        let coord_paused = Arc::clone(&coord_slot);
        let is_paused: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            coord_paused.get().and_then(Weak::upgrade).is_some_and(|coord| coord.status().paused)
        });

        let platform = assemble_q35_platform(
            &cfg,
            Arc::clone(&mem),
            Arc::clone(&irq_chip),
            Arc::clone(&stage2) as Arc<dyn Stage2Mapper>,
            Arc::clone(&ioevent),
            clock_offset,
            on_poweroff,
            on_reset,
            ramfb_sink,
            ovmf_vars_for_mmio,
            false,
            smm_enabled,
            Arc::clone(&stage2) as Arc<dyn SmmMemoryController>,
            smi_injector,
            Q35HypervPlatformDeps {
                ovmf_gpa_limit: ovmf_gpa_limit(&base_cpuid),
                synic: synic_backend,
                vm_clock: Arc::clone(&vm_clock) as Arc<dyn VmClock>,
                is_paused,
                gpupv_iomem_fd: adopted_gpupv_iomem_fd,
            },
        )?;

        // 5b. Pre-connect optional out-of-process `usb-helper` BEFORE entering namespaces/jail
        //     (synchronous UnixStream::connect, zero threads spawned).
        let usb_helper = match (platform.xhci.as_ref(), cfg.usb_helper_sock.as_deref()) {
            (Some(_), Some(sock)) => Some(Arc::new(
                UsbHelperClient::connect(sock)
                    .map_err(|e| format!("connect --usb-helper-sock {}: {e}", sock.display()))?,
            )),
            _ => None,
        };

        // 6. Bind interactive COM1 serial socket and control socket (`vmm.sock`) BEFORE jail
        //    while the process is still strictly single-threaded.
        let bound_serial = match cfg.serial_sock.as_deref() {
            Some(sock) => Some(
                platform
                    .com1
                    .bind_socket(sock)
                    .map_err(|e| format!("bind --serial-sock {}: {e}", sock.display()))?,
            ),
            None => None,
        };
        let vmm_sock_path = cfg.resolved_vmm_sock().map(canonicalize_parent_for_unlink);
        let bound_control = match vmm_sock_path.clone() {
            Some(sock) => Some(ControlServer::bind(sock).map_err(|e| format!("bind ControlServer: {e}"))?),
            None => None,
        };

        let bound_input = match cfg.input_sock.as_deref() {
            Some(path) => Some(
                BoundInputSocket::bind(path)
                    .map_err(|e| format!("bind --input-sock {}: {e}", path.display()))?,
            ),
            None => None,
        };

        // 7. Write PID file before entering strict jail.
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
            write_pid_file(pf)?;
        }

        // 8. Enter optional unprivileged Linux namespaces and strict Landlock + `vmm_strict`
        //    seccomp-BPF confinement while single-threaded, strictly BEFORE spawning any threads.
        if let Some(reason) = namespaces_disabled_reason(&cfg, helpers, crate::sandbox::jail_wanted()) {
            eprintln!("guesthouse-vmm: namespaces=disabled ({reason})");
        } else {
            match crate::sandbox::try_unshare_vmm_namespaces()? {
                NamespaceIsolation::Active { .. } => {
                    eprintln!("guesthouse-vmm: namespaces=active(user,net,ipc,uts)");
                }
                NamespaceIsolation::Unavailable { reason } => {
                    eprintln!("guesthouse-vmm: namespaces=unavailable ({reason})");
                }
            }
        }

        let kosm_svc_mask = cfg.kosm_bus_service_mask();
        let unlink_owned =
            collect_strict_unlink_paths(&cfg, kosm_svc_mask, pid_file.as_deref(), vmm_sock_path.as_deref());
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
        let sandbox_report = Arc::new(OnceLock::new());
        let _ = sandbox_report.set(report);
        let last_saves = last_saves(&platform, pflash1_handle.as_ref())?;

        // 9. Create and initialize all KVM vCPUs while held behind `start_guard` inside
        //    confinement (`clone(CLONE_THREAD)` inherits Landlock + `vmm_strict` seccomp across
        //    every thread). `X86KvmVcpuInit::init_vcpu` enables `KVM_CAP_HYPERV_SYNIC2` on every
        //    vCPU before `spawn_held` returns.
        let cpu_affinity = match cfg.cpu_pin.as_deref() {
            Some(spec) => match CpuAffinity::parse(spec) {
                Ok(aff) => aff.for_vcpus(cfg.cpus as usize),
                Err(e) => {
                    platform.shutdown_gpu_devices();
                    platform.shutdown_hyperv_devices();
                    return Err(format!("parse --cpu-pin '{spec}': {e}"));
                }
            },
            None => Vec::new(),
        };
        let vcpu_init: Arc<dyn KvmVcpuInit> = Arc::new(X86KvmVcpuInit::new(
            cfg.cpus,
            base_cpuid,
            Arc::clone(&boot),
            hyperv_cfg,
            hv_caps,
            reset_msrs,
            Arc::clone(&vm_clock),
        ));

        let (vcpus, start_guard) = match KvmVcpuManager::spawn_held(
            Arc::clone(vm.vm_fd()),
            KvmVcpuConfig {
                num_vcpus: cfg.cpus,
                cpu_affinity,
                halt_poll_ns: None,
                smm_enabled,
                smm_flash_range,
                hyperv_handler: platform.vmbus.as_ref().map(|v| Arc::clone(v) as Arc<dyn VmbusExitHandler>),
            },
            Arc::clone(&platform.pio),
            Arc::clone(&platform.mmio),
            Arc::clone(&vm_clock) as Arc<dyn VmClock>,
            vcpu_init,
        ) {
            Ok(pair) => pair,
            Err(e) => {
                platform.shutdown_gpu_devices();
                platform.shutdown_hyperv_devices();
                return Err(format!("spawn KVM vCPUs: {e}"));
            }
        };
        let _ = coord_slot.set(Arc::downgrade(vcpus.coordinator()));
        vcpus.coordinator().limit_the_end(Arc::clone(&last_saves));

        // 10. Activate KVM SynIC GSI routing and resample irqfds strictly AFTER every vCPU has
        //     enabled SynIC and BEFORE starting VMBus / Hyper-V workers so `VmbusBridge` picks
        //     up `synic.eom_resample_fds()`.
        if let Some(ref synic) = kvm_synic
            && let Err(e) = synic.activate_routing()
        {
            drop(start_guard);
            let _ = vcpus.wait();
            platform.shutdown_gpu_devices();
            platform.shutdown_hyperv_devices();
            return Err(format!("activate KVM SynIC routing: {e}"));
        }

        // 11. Spawn the background workers inside confinement, before the vCPU start gate opens.
        if let Err(err) = platform.start_hyperv_workers().and_then(|()| platform.start_gpu_workers()) {
            drop(start_guard);
            let _ = vcpus.wait();
            platform.shutdown_gpu_devices();
            platform.shutdown_hyperv_devices();
            return Err(err);
        }
        let mut kosm_hubs = platform.kosm_bus.iter().chain(&platform.link_bus);
        let started = kosm_hubs.try_for_each(|kb| kb.start_workers());
        if let Err(e) = started.and_then(|()| net_cards::start(&platform.net_cards)) {
            drop(start_guard);
            let _ = vcpus.wait();
            platform.shutdown_gpu_devices();
            platform.shutdown_hyperv_devices();
            return Err(format!("start kosm-bus and network workers: {e}"));
        }
        if let Err(e) = platform.com1.start_rx_timer() {
            drop(start_guard);
            let _ = vcpus.wait();
            platform.shutdown_gpu_devices();
            platform.shutdown_hyperv_devices();
            return Err(format!("start COM1 RX timer: {e}"));
        }
        let serial_sock_guard = match bound_serial {
            Some(bound) => match bound.start() {
                Ok(guard) => Some(guard),
                Err(e) => {
                    drop(start_guard);
                    let _ = vcpus.wait();
                    platform.shutdown_gpu_devices();
                    platform.shutdown_hyperv_devices();
                    return Err(format!("start COM1 socket thread: {e}"));
                }
            },
            None => None,
        };
        let mut ramfb_publisher = platform.ramfb.as_ref().map(|fb| fb.start_publisher(RAMFB_REFRESH_HZ));

        let control_target: Arc<dyn VmControlTarget> = Arc::new(LinuxControlTarget {
            coord: Arc::clone(vcpus.coordinator()),
            acpi_ged: Arc::clone(&platform.acpi_ged),
            ich9_pm: Arc::clone(&platform.ich9_pm),
            pflash1: pflash1_handle.clone(),
            primary_disk: cfg.disks.first().map(|disk| disk.effective_controller(cfg.disk_controller)),
            nvme_primary: platform.nvme_primary.clone(),
            nvme_extras: platform.nvme_extras.clone(),
            blk_devices: platform.blk_devices.clone(),
            sata_disks: platform.sata_disks.clone(),
            ahci: platform.ahci.clone(),
            xhci: platform.xhci.clone(),
            sound: platform.sound.clone(),
            usb_helper: usb_helper.clone(),
            kosm_bus: platform.kosm_bus.clone(),
            timesync: platform.timesync.clone(),
            link_bus: platform.link_bus.clone(),
            ramfb: platform.ramfb.clone(),
            input: MachineInputRouter::with_com1(
                platform.kosm_bus.clone(),
                platform.xhci.clone(),
                Arc::clone(&platform.com1),
            ),
            mixer: Mutex::new((cfg.audio_volume, cfg.audio_muted)),
            sandbox_report,
        });
        let mut input_socket = None;
        let started = bound_control
            .map(|bound| bound.start(Arc::clone(&control_target)))
            .transpose()
            .map_err(|e| format!("start ControlServer: {e}"))
            .and_then(|control| {
                let input = bound_input.map(|bound| bound.start(control_target)).transpose();
                input_socket = input.map_err(|e| format!("start --input-sock: {e}"))?;
                Ok(control)
            });
        let mut control = match started {
            Ok(control) => control,
            Err(e) => {
                drop(start_guard);
                let _ = vcpus.wait();
                if let Some(ref mut pub_handle) = ramfb_publisher {
                    pub_handle.stop();
                }
                platform.shutdown_gpu_devices();
                platform.shutdown_hyperv_devices();
                return Err(e);
            }
        };
        let sig_guard = LinuxSignalWatcher::install(Arc::clone(vcpus.coordinator()))
            .inspect_err(|err| {
                eprintln!("guesthouse-vmm: a SIGTERM will end the VM without its last saves: {err}");
            })
            .ok();

        // 12. Release vCPUs (with routing, resamplers, and workers live) and block until exit,
        //     carrying out resets on this thread in between.
        start_guard.release();
        let exit_reason = WarmReset { platform: &platform, chips: &chips, vm: &vm, boot: &boot, mem: &mem }
            .run_until_exit(&vcpus, || {
                if let Some(input) = &input_socket {
                    input.guest_reset();
                }
            });
        reset::log_exit(&exit_reason);

        // 13. Deterministic teardown order. Nothing here may wait for a disk that `last_saves` still waits for.
        last_saves.vcpus_have_ended();
        drop(input_socket);
        if let Some(ref mut srv) = control {
            srv.shutdown();
        }
        drop(control);
        if let Some(ref mut pub_handle) = ramfb_publisher {
            pub_handle.stop();
        }
        drop(ramfb_publisher);
        drop(serial_sock_guard);
        last_saves.wait();
        // Not before, as a second SIGTERM would end the process with a flush under way.
        drop(sig_guard);

        platform.pci_bus.reset_all();
        platform.shutdown_gpu_devices();
        platform.shutdown_hyperv_devices();
        platform.com1.flush();

        // Drop all PCIe/platform devices (unbinding ioeventfds and Stage-2 slices) before unmapping RAM/ROM.
        drop(platform);
        drop(usb_helper);
        drop(pflash1_handle);

        if let Some((code_base, code_size)) = ovmf_code_mapped
            && let Err(err) = stage2.unmap(code_base, code_size)
        {
            eprintln!("guesthouse-vmm: unmap OVMF code ROM: {err}");
        }
        if let Err(err) = stage2.unmap_guest_memory(&mem) {
            eprintln!("guesthouse-vmm: unmap guest memory: {err}");
        }

        if let Some(ref pf) = pid_file {
            let _ = fs::remove_file(pf);
        }
        if let Some(ref fsock) = cfg.frame_sock {
            let _ = fs::remove_file(fsock);
        }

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
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = pid_file {
        paths.push(p.to_path_buf());
    }
    if let Some(p) = vmm_sock {
        paths.push(p.to_path_buf());
    }
    if let Some(ref p) = cfg.serial_sock {
        paths.push(p.clone());
    }
    paths.extend(cfg.input_sock.iter().chain(&cfg.frame_sock).cloned());
    paths.extend(cfg.virtio_serial.socket_paths().map(Path::to_path_buf));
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

#[cfg(test)]
mod tests;
