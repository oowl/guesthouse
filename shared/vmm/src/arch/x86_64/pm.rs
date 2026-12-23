// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Q35 legacy port devices. CF9 is decoded only on byte accesses so the
//! 32-bit CONFIG_ADDRESS latch and reset control share one router region.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use super::layout::{GSI_ACPI_GED, GSI_ACPI_SCI};
use super::smm::{ACPI_DISABLE, ACPI_ENABLE, SmmCoordinator};
use crate::VmmError;
use crate::devices::{AcpiGed, FwCfg};
use crate::hypervisor::VmClock;
use crate::os::{counter_ticks_to_ns, host_counter_ticks};
use crate::pci::{PciBdf, PciBus};
use crate::pio::PioDevice;
use crate::traits::{IrqChip, MmioDevice, MsiMessage};

const GBL_EN: u16 = 1 << 5;
const PWRBTN: u16 = 1 << 8;
const RTC_EN: u16 = 1 << 10;
const PM1_EN_WRITABLE: u16 = GBL_EN | PWRBTN | RTC_EN;
const SCI_EN: u16 = 1;
const SLP_TYP: u16 = 7 << 10;
const SLP_EN: u16 = 1 << 13;
pub(super) const S5: u16 = 5;

const GBL_SMI_EN: u32 = 1;
const APMC_EN: u32 = 1 << 5;
const TCO_EN: u32 = 1 << 13;
const APM_STS: u32 = 1 << 5;

/// Wire the shared, single-line GED to the GSI advertised by the PC DSDT.
/// Register it at X86_ACPI_GED_BASE and use trigger_powerdown for PWRB.
pub fn x86_acpi_ged(irq: Arc<dyn IrqChip>) -> AcpiGed {
    struct GedLine(Arc<dyn IrqChip>);

    impl IrqChip for GedLine {
        fn set_irq_line(&self, _irq: u32, level: bool) -> Result<(), VmmError> {
            self.0.set_irq_line(GSI_ACPI_GED, level)
        }

        fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
            self.0.send_msi_message(msg)
        }
    }

    AcpiGed::new(Arc::new(GedLine(irq)))
}

#[derive(Default)]
pub(super) struct PmState {
    irq: Option<Arc<dyn IrqChip>>,
    status: u16,
    enable: u16,
    control: u16,
    sci: bool,
    smi_en: u32,
    smi_sts: u32,
    pub(super) smi_lock: bool,
    pub(super) apm: [u8; 2],
}

impl PmState {
    fn update_sci(&mut self) {
        let asserted = self.control & SCI_EN != 0 && (self.status & self.enable & PWRBTN) != 0;
        if asserted != self.sci
            && let Some(irq) = &self.irq
            && irq.set_irq_line(GSI_ACPI_SCI, asserted).is_ok()
        {
            self.sci = asserted;
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self { irq: self.irq.take(), sci: self.sci, ..Self::default() };
        self.update_sci();
    }

    pub(super) fn lock_smi_en(&mut self) {
        self.smi_lock = true;
    }

    fn write_smi_en(&mut self, mask: u32, bits: u32) {
        // EOS self-clears. SMI_LOCK protects only the global enable.
        let writable = APMC_EN | TCO_EN | if self.smi_lock { 0 } else { GBL_SMI_EN };
        let mask = mask & writable;
        self.smi_en = (self.smi_en & !mask) | (bits & mask);
    }

    pub(super) fn is_apmc_smi_enabled(&self) -> bool {
        self.smi_en & (GBL_SMI_EN | APMC_EN) == GBL_SMI_EN | APMC_EN
    }

    /// Latch status before injecting the interrupt. The handler may immediately
    /// read the APM ports and acknowledge SMI_STS on another vCPU.
    pub(super) fn apm_command(&mut self) -> bool {
        if self.is_apmc_smi_enabled() {
            self.smi_sts |= APM_STS;
            return true;
        }
        if self.smi_en & GBL_SMI_EN == 0 {
            match self.apm[0] {
                ACPI_ENABLE => self.control |= SCI_EN,
                ACPI_DISABLE => self.control &= !SCI_EN,
                _ => return false,
            }
            self.update_sci();
        }
        false
    }
}

/// PM1 event, control and 24-bit timer registers. Without a virtual SMM
/// handler the platform runs in ACPI mode from reset (SCI_EN reads as one).
pub struct Ich9PmDevice {
    on_poweroff: Arc<dyn Fn() + Send + Sync>,
    state: Arc<Mutex<PmState>>,
    smm_enabled: bool,
    clock: Option<Arc<dyn VmClock>>,
}

impl Ich9PmDevice {
    pub fn new(irq: Arc<dyn IrqChip>, on_poweroff: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::new_with_smm(irq, on_poweroff, None)
    }

    /// The LPC configuration registers, APM ports and PM I/O share the same SMI state.
    pub fn new_with_smm(
        irq: Arc<dyn IrqChip>,
        on_poweroff: Arc<dyn Fn() + Send + Sync>,
        smm: Option<Arc<SmmCoordinator>>,
    ) -> Self {
        let smm_enabled = smm.is_some();
        let state = match smm {
            Some(smm) => Arc::clone(&smm.pm),
            None => Arc::new(Mutex::new(PmState { control: SCI_EN, ..PmState::default() })),
        };
        state.lock().unwrap().irq = Some(irq);
        Self { on_poweroff, state, smm_enabled, clock: None }
    }

    /// Count guest time instead of host time, so that the timer stands still while the VM is
    /// paused. Linux checks its TSC against this timer when it has no better clock. With only one
    /// of the two stopping, it takes the pause for a broken TSC.
    pub fn with_clock(mut self, clock: Arc<dyn VmClock>) -> Self {
        self.clock = Some(clock);
        self
    }

    fn timer(&self) -> u32 {
        Self::timer_at_ns(match &self.clock {
            Some(clock) => clock.guest_time_ns(),
            None => counter_ticks_to_ns(host_counter_ticks()),
        })
    }

    pub fn power_button(&self) {
        let mut st = self.state.lock().unwrap();
        st.status |= PWRBTN;
        st.update_sci();
    }

    pub(super) fn timer_at_ns(ns: u64) -> u32 {
        ((u128::from(ns) * 3_579_545 / 1_000_000_000) as u32) & 0x00ff_ffff
    }
}

fn width_mask(size: usize) -> u32 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => u32::MAX,
        _ => 0,
    }
}

impl PioDevice for Ich9PmDevice {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        let reg = match offset {
            0..=3 => {
                let st = self.state.lock().unwrap();
                u32::from(st.status) | (u32::from(st.enable) << 16)
            }
            4..=5 => u32::from(self.state.lock().unwrap().control),
            8..=11 => self.timer(),
            0x30..=0x33 => self.state.lock().unwrap().smi_en,
            0x34..=0x37 => self.state.lock().unwrap().smi_sts,
            _ => 0,
        };
        (reg >> ((offset & 3) * 8)) & width_mask(size)
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        let shift = (offset & 3) * 8;
        let mask = width_mask(size) << shift;
        let bits = (value << shift) & mask;
        match offset {
            0..=3 => {
                let mut st = self.state.lock().unwrap();
                st.status &= !(bits as u16); // Write-one-to-clear.
                st.enable = (st.enable & !((mask >> 16) as u16)) | ((bits >> 16) as u16 & PM1_EN_WRITABLE);
                st.update_sci();
            }
            4..=5 => {
                let mut st = self.state.lock().unwrap();
                let writable = SLP_TYP | if self.smm_enabled { SCI_EN } else { 0 };
                st.control = (st.control & !(mask as u16 & writable)) | (bits as u16 & writable);
                st.update_sci();
                // OVMF's Q35 reset driver uses type 0. Our DSDT advertises type 5 to the OS.
                let shutdown = bits as u16 & SLP_EN != 0 && matches!((st.control & SLP_TYP) >> 10, 0 | S5);
                drop(st);
                if shutdown {
                    (self.on_poweroff)();
                }
            }
            0x30..=0x33 if self.smm_enabled => self.state.lock().unwrap().write_smi_en(mask, bits),
            0x34..=0x37 => self.state.lock().unwrap().smi_sts &= !bits,
            _ => {}
        }
    }

    fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.reset();
        if !self.smm_enabled {
            st.control = SCI_EN;
        }
    }

    fn name(&self) -> &'static str {
        "ich9-pm"
    }
}

pub struct ResetControlPort {
    value: AtomicU8,
    on_reset: Arc<dyn Fn() + Send + Sync>,
}

impl ResetControlPort {
    pub fn new(on_reset: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { value: AtomicU8::new(0), on_reset }
    }
}

impl PioDevice for ResetControlPort {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        if (offset, size) == (0, 1) { u32::from(self.value.load(Ordering::Relaxed)) } else { u32::MAX }
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        if (offset, size) == (0, 1) {
            self.value.store(value as u8 & 0x0a, Ordering::Relaxed); // RST_CPU self-clears
            if value & 0x06 == 0x06 {
                (self.on_reset)();
            }
        }
    }

    fn reset(&self) {
        self.value.store(0, Ordering::Relaxed);
    }

    fn name(&self) -> &'static str {
        "reset-control"
    }
}

/// PCI configuration mechanism #1. Register just this device over 0xcf8..=0xcff.
pub struct PciLegacyConfigPio {
    bus: Arc<PciBus>,
    address: AtomicU32,
    reset: ResetControlPort,
}

impl PciLegacyConfigPio {
    pub fn new(bus: Arc<PciBus>, on_reset: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { bus, address: AtomicU32::new(0), reset: ResetControlPort::new(on_reset) }
    }

    fn target(&self, offset: u16, size: usize) -> Option<(PciBdf, u16)> {
        let addr = self.address.load(Ordering::Relaxed);
        if addr >> 31 == 0 || !matches!(size, 1 | 2 | 4) || offset < 4 || usize::from(offset) + size > 8 {
            return None;
        }
        let bdf = PciBdf::new((addr >> 16) as u8, (addr >> 11) as u8 & 31, (addr >> 8) as u8 & 7);
        Some((bdf, (addr as u16 & 0xfc) + (offset - 4)))
    }
}

impl PioDevice for PciLegacyConfigPio {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        match (offset, size) {
            (0, 4) => self.address.load(Ordering::Relaxed),
            (1, 1) => self.reset.pio_read(0, 1),
            _ => self
                .target(offset, size)
                .map_or(width_mask(size), |(bdf, reg)| self.bus.config_read(bdf, reg, size) as u32),
        }
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        match (offset, size) {
            (0, 4) => self.address.store(value & 0x80ff_fffc, Ordering::Relaxed),
            (1, 1) => self.reset.pio_write(0, 1, value),
            _ => {
                if let Some((bdf, reg)) = self.target(offset, size) {
                    self.bus.config_write(bdf, reg, size, u64::from(value));
                }
            }
        }
    }

    fn reset(&self) {
        self.address.store(0, Ordering::Relaxed);
        self.reset.reset();
    }

    fn name(&self) -> &'static str {
        "pci-config"
    }
}

/// The x86 selector is little endian. DMA uses the same big-endian wire
/// format as the MMIO interface, including its two signature dwords.
pub struct FwCfgPio {
    fw_cfg: Arc<FwCfg>,
}

impl FwCfgPio {
    pub fn new(fw_cfg: Arc<FwCfg>) -> Self {
        Self { fw_cfg }
    }
}

impl PioDevice for FwCfgPio {
    fn pio_read(&self, offset: u16, size: usize) -> u32 {
        match (offset, size) {
            (1, 1) => self.fw_cfg.read(0, 1) as u32,
            (4, 4) => self.fw_cfg.read(0x10, 4) as u32,
            (8, 4) => self.fw_cfg.read(0x14, 4) as u32,
            _ => width_mask(size),
        }
    }

    fn pio_write(&self, offset: u16, size: usize, value: u32) {
        match (offset, size) {
            (0, 2) => self.fw_cfg.write(0x08, 2, u64::from((value as u16).swap_bytes())),
            (4, 4) => self.fw_cfg.write(0x10, 4, u64::from(value)),
            (8, 4) => self.fw_cfg.write(0x14, 4, u64::from(value)),
            _ => {}
        }
    }

    fn reset(&self) {
        self.fw_cfg.reset();
    }

    fn name(&self) -> &'static str {
        "fw_cfg-pio"
    }
}
