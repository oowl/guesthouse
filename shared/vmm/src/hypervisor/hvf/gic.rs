// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Apple Silicon `Hypervisor.framework` in-kernel ARM GICv3 controller (`GICD`, `GICR`, `GICM`).

use guesthouse_hvf_sys::{Gic, GicConfig, GicParams, Vm};

use crate::error::VmmError;
use crate::hypervisor::{IrqChip, MsiMessage};
use crate::layout::{
    GICD_BASE, GICM_BASE, GICM_DOORBELL_IPA, GICR_BASE, GICR_SIZE, MSI_INTID_BASE, MSI_INTID_COUNT,
};

/// Live Apple `Hypervisor.framework` GICv3 controller implementing lock-free [`IrqChip`].
pub struct GicController {
    gic: Gic,
    params: GicParams,
    msi_doorbell_ipa: u64,
    msi_intid_base: u32,
    msi_intid_count: u32,
}

impl GicController {
    /// Create the VM's in-kernel GICv3 device using the fixed 40-bit IPA layout:
    /// - `GICD` at `0x0800_0000` (64 KiB)
    /// - `GICM` at `0x0802_0000` (64 KiB, SPIs `256..511`, doorbell `0x0802_0040`)
    /// - `GICR` at `0x0A00_0000` (32 MiB)
    ///
    /// Must be invoked after [`Vm::create`] and before creating any vCPU.
    pub fn create(vm: &Vm) -> Result<Self, VmmError> {
        let params = GicParams::query()?;

        if params.redistributor_region_size as u64 > GICR_SIZE {
            return Err(VmmError::NoResources);
        }
        if params.distributor_base_alignment > 0
            && !GICD_BASE.is_multiple_of(params.distributor_base_alignment as u64)
        {
            return Err(VmmError::bad_argument("GICD_BASE misaligned for host GIC"));
        }
        if params.redistributor_base_alignment > 0
            && !GICR_BASE.is_multiple_of(params.redistributor_base_alignment as u64)
        {
            return Err(VmmError::bad_argument("GICR_BASE misaligned for host GIC"));
        }
        if params.msi_region_base_alignment > 0
            && !GICM_BASE.is_multiple_of(params.msi_region_base_alignment as u64)
        {
            return Err(VmmError::bad_argument("GICM_BASE misaligned for host GIC"));
        }

        let mut cfg = GicConfig::new()?;
        cfg.set_distributor_base(GICD_BASE)?;
        cfg.set_redistributor_base(GICR_BASE)?;
        cfg.set_msi_region_base(GICM_BASE)?;
        cfg.set_msi_interrupt_range(MSI_INTID_BASE, MSI_INTID_COUNT)?;

        let gic = vm.create_gic(&cfg)?;
        Ok(Self {
            gic,
            params,
            msi_doorbell_ipa: GICM_DOORBELL_IPA,
            msi_intid_base: MSI_INTID_BASE,
            msi_intid_count: MSI_INTID_COUNT,
        })
    }

    /// Underlying `hv_gic` handle.
    pub fn raw(&self) -> &Gic {
        &self.gic
    }

    /// Host-reported GICv3 geometry and reserved PPI INTIDs.
    pub const fn params(&self) -> GicParams {
        self.params
    }

    /// Guest physical address of `GICM_SET_SPI_NSR` (`0x0802_0040`).
    pub const fn msi_doorbell_ipa(&self) -> u64 {
        self.msi_doorbell_ipa
    }

    /// First MSI INTID and count (`256`, `256`).
    pub const fn msi_range(&self) -> (u32, u32) {
        (self.msi_intid_base, self.msi_intid_count)
    }

    /// Reset GIC distributor, redistributors, and internal pending/active state.
    pub fn reset(&self) -> Result<(), VmmError> {
        self.gic.reset().map_err(VmmError::from)
    }
}

impl IrqChip for GicController {
    #[inline]
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.gic.set_spi(irq, level).map_err(VmmError::from)
    }

    #[inline]
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        self.gic.send_msi(self.msi_doorbell_ipa, msg.data).map_err(VmmError::from)
    }

    #[inline]
    fn pulse_irq_line(&self, irq: u32) -> Result<(), VmmError> {
        self.gic.set_spi(irq, true).map_err(VmmError::from)?;
        self.gic.set_spi(irq, false).map_err(VmmError::from)
    }
}
