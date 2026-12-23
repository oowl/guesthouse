// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! x86_64 System Management Mode (SMM) shared contracts, per-thread trapping context,
//! and Q35/ICH9 SMM coordinator interfaces.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use super::pm::PmState;
use crate::devices::FwCfg;
use crate::error::VmmError;
use crate::pio::PioDevice;

/// APM Control PIO port (`0xB2`): guest writes trigger an SW-SMI when `GBL_SMI_EN | APMC_EN` are set.
pub const PORT_APM_CTRL: u16 = 0x00b2;
/// APM Status PIO port (`0xB3`): scratchpad status byte shared between guest OS and SMM handler.
pub const PORT_APM_STS: u16 = 0x00b3;
pub(super) const ACPI_ENABLE: u8 = 0xf1;
pub(super) const ACPI_DISABLE: u8 = 0xf0;
/// QEMU `fw_cfg` `"etc/smi/supported-features"` bit 0: broadcast SW-SMI across all vCPUs.
pub const SMI_FEATURE_BROADCAST: u64 = 1 << 0;
/// QEMU Q35 standard ASEG range (`0xA0000..0xC0000`, 128 KiB).
pub const X86_SMRAM_ASEG_BASE: u64 = 0x000a_0000;
pub const X86_SMRAM_ASEG_SIZE: u64 = 0x0002_0000;

/// Effective guest-physical SMRAM/TSEG visibility state reported by Q35 MCH to KVM address spaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SmmMemoryLayout {
    /// Whether `SMRAM.G_SMRAME` (`0x08`) is enabled.
    pub smram_enabled: bool,
    /// Whether `SMRAM.D_LCK` (`0x10`) is permanently locked until reset.
    pub smram_locked: bool,
    /// Whether `ASEG` (`0xA0000..0xC0000`) is visible in Normal Address Space 0.
    pub aseg_visible_normal: bool,
    /// Base GPA of TSEG at the top of low RAM (`low_ram_size - tseg_size`).
    pub tseg_base: u64,
    /// Configured TSEG size in bytes. Clearing `T_EN` exposes the configured window.
    pub tseg_size: u64,
    /// Whether TSEG is visible in Normal Address Space 0 (hidden when `G_SMRAME` and `T_EN` are set).
    pub tseg_visible_normal: bool,
}

impl SmmMemoryLayout {
    fn initial(low_ram_size: u64) -> Self {
        Self {
            aseg_visible_normal: true,
            tseg_base: low_ram_size,
            tseg_visible_normal: true,
            ..Self::default()
        }
    }
}

/// Hypervisor hook updating KVM Address Space 0 (Normal) vs. Address Space 1 (SMM) memory slots.
pub trait SmmMemoryController: Send + Sync {
    fn apply_smm_memory_map(&self, layout: &SmmMemoryLayout) -> Result<(), VmmError>;

    /// Install the power-on `layout` and destroy the contents of closed SMRAM. Reset clears
    /// `D_LCK`, so handing the bytes back would give them to whatever boots next.
    fn reset_smm_memory_map(&self, layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        self.apply_smm_memory_map(layout)
    }
}

/// No-op [`SmmMemoryController`] used when SMM is disabled or in non-KVM unit tests.
pub struct NoopSmmMemoryController;

impl SmmMemoryController for NoopSmmMemoryController {
    fn apply_smm_memory_map(&self, _layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        Ok(())
    }
}

/// Target vCPU scope for injecting a System Management Interrupt (`KVM_SMI`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmiTarget {
    /// Inject SMI only on the vCPU that performed the `0xB2` I/O write (or vCPU 0 if outside a vCPU).
    CurrentVcpu,
    /// Broadcast SMI to all online vCPUs (negotiated by OVMF via `"etc/smi/requested-features"`).
    Broadcast,
}

/// Hypervisor hook injecting an x86_64 SMI (`KVM_SMI`) into one or all vCPUs.
pub trait SmiInjector: Send + Sync {
    fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError>;
}

/// No-op [`SmiInjector`] used when SMM is disabled or in unit tests.
pub struct NoopSmiInjector;

impl SmiInjector for NoopSmiInjector {
    fn inject_smi(&self, _target: SmiTarget) -> Result<(), VmmError> {
        Ok(())
    }
}

thread_local! {
    static VCPU_SMM_CTX: Cell<Option<(u32, bool)>> = const { Cell::new(None) };
}

/// Execute `f` with the current thread annotated as handling an exit for `vcpu_index` in SMM state `in_smm`.
pub fn with_vcpu_smm_context<R>(vcpu_index: u32, in_smm: bool, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<(u32, bool)>);
    impl Drop for Guard {
        fn drop(&mut self) {
            VCPU_SMM_CTX.with(|c| c.set(self.0));
        }
    }
    let prev = VCPU_SMM_CTX.with(|c| c.replace(Some((vcpu_index, in_smm))));
    let _guard = Guard(prev);
    f()
}

/// Returns `true` if the currently executing vCPU exit handler is in SMM (`KVM_GET_VCPU_EVENTS.smi.smm != 0`).
#[inline]
pub fn current_vcpu_in_smm() -> bool {
    VCPU_SMM_CTX.with(|c| c.get().is_some_and(|(_, in_smm)| in_smm))
}

/// Returns the index of the currently executing vCPU, if called from inside a vCPU exit handler.
#[inline]
pub fn current_vcpu_index() -> Option<u32> {
    VCPU_SMM_CTX.with(|c| c.get().map(|(idx, _)| idx))
}

/// OVMF sets SMI_LOCK before negotiating. Only a successful features-ok
/// selection freezes the fw_cfg request and response until LPC reset.
#[derive(Default)]
struct SmiFeatures {
    requested: [u8; 8],
    features_locked: bool,
    features_ok: u8,
    broadcast: bool,
}

impl SmiFeatures {
    fn negotiate(&mut self) -> u8 {
        if self.features_locked {
            return self.features_ok;
        }
        let req = u64::from_le_bytes(self.requested);
        if req & !SMI_FEATURE_BROADCAST != 0 {
            return 0;
        }
        self.broadcast = req & SMI_FEATURE_BROADCAST != 0;
        self.features_ok = 1;
        self.features_locked = true;
        self.features_ok
    }
}

/// Shared Q35/ICH9 SMM coordinator bridging Q35 MCH SMRAM/TSEG registers, ICH9 PM `SMI_EN`/`SMI_STS`,
/// `fw_cfg` `"etc/smi/*"` feature negotiation, and KVM memory/SMI hooks.
pub struct SmmCoordinator {
    mem_ctrl: Arc<dyn SmmMemoryController>,
    smi_injector: Arc<dyn SmiInjector>,
    low_ram_size: u64,
    // Only try_lock this gate. A peer may need to finish its exit before the
    // memory controller can park it. Readers always see the committed layout.
    layout_update: Mutex<()>,
    layout: Mutex<SmmMemoryLayout>,
    features: Arc<Mutex<SmiFeatures>>,
    pub(super) pm: Arc<Mutex<PmState>>,
}

impl SmmCoordinator {
    pub fn new(
        mem_ctrl: Arc<dyn SmmMemoryController>,
        smi_injector: Arc<dyn SmiInjector>,
        low_ram_size: u64,
    ) -> Self {
        Self {
            mem_ctrl,
            smi_injector,
            low_ram_size,
            layout_update: Mutex::new(()),
            layout: Mutex::new(SmmMemoryLayout::initial(low_ram_size)),
            features: Arc::default(),
            pm: Arc::default(),
        }
    }

    #[inline]
    pub fn low_ram_size(&self) -> u64 {
        self.low_ram_size
    }

    pub fn current_layout(&self) -> SmmMemoryLayout {
        *self.layout.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn apply_layout(&self, layout: SmmMemoryLayout) -> Result<(), VmmError> {
        self.commit_layout(layout, |ctrl| ctrl.apply_smm_memory_map(&layout))
    }

    fn commit_layout(
        &self,
        layout: SmmMemoryLayout,
        install: impl FnOnce(&dyn SmmMemoryController) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let _update = self.layout_update.try_lock().map_err(|_| VmmError::Busy)?;
        install(self.mem_ctrl.as_ref())?;
        *self.layout.lock().unwrap_or_else(|e| e.into_inner()) = layout;
        Ok(())
    }

    /// Whether SMRAM is open and unlocked as after power-on. The PCI reset path cannot report
    /// a failed remap, so a machine reset checks the outcome here.
    pub fn is_power_on_layout(&self) -> bool {
        self.current_layout() == SmmMemoryLayout::initial(self.low_ram_size)
    }

    pub fn lock_smi_en(&self) {
        self.pm.lock().unwrap().lock_smi_en();
    }

    /// Reset both chipset functions. A rejected mapping leaves the locks intact.
    pub fn reset(&self) -> Result<(), VmmError> {
        self.reset_mch()?;
        self.reset_lpc();
        Ok(())
    }

    pub(super) fn reset_mch(&self) -> Result<(), VmmError> {
        let layout = SmmMemoryLayout::initial(self.low_ram_size);
        self.commit_layout(layout, |ctrl| ctrl.reset_smm_memory_map(&layout))
    }

    pub(super) fn reset_lpc(&self) {
        self.pm.lock().unwrap().reset();
        *self.features.lock().unwrap() = SmiFeatures::default();
    }

    pub fn is_apmc_smi_enabled(&self) -> bool {
        self.pm.lock().unwrap().is_apmc_smi_enabled()
    }

    pub fn smi_broadcast_enabled(&self) -> bool {
        self.features.lock().unwrap().broadcast
    }

    pub fn trigger_sw_smi(&self) -> Result<(), VmmError> {
        let target = if self.smi_broadcast_enabled() { SmiTarget::Broadcast } else { SmiTarget::CurrentVcpu };
        self.smi_injector.inject_smi(target)
    }

    /// Install OVMF `"etc/smi/supported-features"`, writable `"etc/smi/requested-features"`,
    /// and `"etc/smi/features-ok"` files into `fw_cfg`.
    pub fn install_fw_cfg(&self, fw_cfg: &FwCfg) {
        fw_cfg.add_file("etc/smi/supported-features", SMI_FEATURE_BROADCAST.to_le_bytes().to_vec());
        let reader = Arc::clone(&self.features);
        let writer = Arc::clone(&self.features);
        fw_cfg.add_dynamic_file(
            "etc/smi/requested-features",
            8,
            move |bytes| bytes.copy_from_slice(&reader.lock().unwrap().requested),
            Some(Box::new(move |offset, bytes| {
                let mut features = writer.lock().unwrap();
                if !features.features_locked {
                    features.requested[offset..offset + bytes.len()].copy_from_slice(bytes);
                }
            })),
        );
        let features = Arc::clone(&self.features);
        fw_cfg.add_dynamic_file(
            "etc/smi/features-ok",
            1,
            move |bytes| bytes[0] = features.lock().unwrap().negotiate(),
            None,
        );
    }
}

/// APM Control/Status PIO ports (`0xB2`/`0xB3`) triggering SW-SMIs via [`SmmCoordinator`].
pub struct ApmSmiPort {
    smm: Arc<SmmCoordinator>,
}

impl ApmSmiPort {
    pub fn new(smm: Arc<SmmCoordinator>) -> Self {
        Self { smm }
    }
}

impl PioDevice for ApmSmiPort {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        let pm = self.smm.pm.lock().unwrap();
        crate::pci::read_le_bytes(&pm.apm, usize::from(offset), size.min(2)) as u32
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        let inject = {
            let mut pm = self.smm.pm.lock().unwrap();
            crate::pci::write_le_bytes(&mut pm.apm, usize::from(offset), size.min(2), u64::from(value));
            offset == 0 && size != 0 && pm.apm_command()
        };
        if inject {
            let _ = self.smm.trigger_sw_smi();
        }
    }

    fn reset(&self) {
        // The APM bytes live with the LPC state. Repeating its reset is harmless.
        self.smm.reset_lpc();
    }

    fn name(&self) -> &'static str {
        "apm-smi"
    }
}
