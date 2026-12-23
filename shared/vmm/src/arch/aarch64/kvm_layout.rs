// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest physical address planning shared by the ARM64 KVM runtime and the host-side tests.

use crate::error::VmmError;
use crate::layout::{
    GIC_ITS_BASE, GIC_ITS_SIZE, GICD_BASE, GICD_SIZE, GICR_BASE, GICR_SIZE, GICR_STRIDE, IPA_BITS, IpaLayout,
    PCIE_ECAM_BASE, PCIE_ECAM_SIZE, PCIE_MMIO64_BASE, PL011_BASE, PL011_SIZE, RAM_BASE,
};

const MAX_GUEST_IPA_BITS: u32 = 48;
const MAX_HOST_IPA_BITS: u32 = 52;

/// Match KVM's reset_mpidr() for our 256-vCPU limit. Aff0 must fit in
/// ICC_SGI1R_EL1's 16-bit TargetList, so each group of 16 uses a new Aff1.
pub const fn arm64_kvm_mpidr(vcpu_index: u32) -> u64 {
    let cpu = vcpu_index as u64;
    ((cpu >> 4) << 8) | (cpu & 0x0f)
}

/// Hold the low-memory ABI fixed even when KVM supports a wider stage 2.
/// RAM is one contiguous memslot. Growing it through ECAM would shadow PCI config reads.
fn ram_end(ram_size: u64) -> Result<u64, VmmError> {
    RAM_BASE
        .checked_add(ram_size)
        .filter(|&end| end > RAM_BASE && end <= PCIE_ECAM_BASE)
        .ok_or_else(|| VmmError::bad_argument(format!("invalid ARM64 RAM size {ram_size} below ECAM")))
}

/// KVM_CAP_ARM_VM_IPA_SIZE is a host maximum, or zero for a fixed 40-bit IPA.
/// Avoid extra translation levels for guests that only need the standard aperture.
pub fn select_ipa_bits(
    host_cap_ipa_size: u32,
    ram_size: u64,
    needs_high_mmio: bool,
) -> Result<u32, VmmError> {
    ram_end(ram_size)?;
    match host_cap_ipa_size {
        0 => Ok(IPA_BITS),
        IPA_BITS..=MAX_HOST_IPA_BITS => {
            Ok(if needs_high_mmio { host_cap_ipa_size.min(MAX_GUEST_IPA_BITS) } else { IPA_BITS })
        }
        32..IPA_BITS => Err(VmmError::unsupported(format!(
            "host IPA width {host_cap_ipa_size} is below the {IPA_BITS}-bit ARM64 platform minimum"
        ))),
        bits => Err(VmmError::bad_argument(format!("invalid KVM_CAP_ARM_VM_IPA_SIZE {bits}"))),
    }
}

/// KVM_VM_TYPE_ARM_IPA_SIZE encodes the width in the low eight bits. Legacy kernels require type 0.
pub const fn vm_type_for_ipa(host_cap_ipa_size: u32, chosen_bits: u32) -> Option<u32> {
    if host_cap_ipa_size == 0 { None } else { Some(chosen_bits) }
}

/// Preserve the firmware's standard 512 GiB aperture and extend its upper end for wider IPAs.
pub fn compute_arm64_pci_mmio64(ipa_bits: u32) -> (u64, u64) {
    if !(IPA_BITS..=MAX_GUEST_IPA_BITS).contains(&ipa_bits) {
        return (0, 0);
    }
    (PCIE_MMIO64_BASE, (1u64 << ipa_bits) - PCIE_MMIO64_BASE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64VgicLayout {
    pub dist_base: u64,
    pub dist_size: u64,
    pub redist_base: u64,
    /// Number of bytes actually occupied by redistributors.
    pub redist_size: u64,
    pub its_base: u64,
    pub its_size: u64,
}

impl Arm64VgicLayout {
    pub fn new(num_cpus: u32) -> Result<Self, VmmError> {
        let layout = Self {
            dist_base: GICD_BASE,
            dist_size: GICD_SIZE,
            redist_base: GICR_BASE,
            redist_size: u64::from(num_cpus) * GICR_STRIDE,
            its_base: GIC_ITS_BASE,
            its_size: GIC_ITS_SIZE,
        };
        layout.validate(num_cpus)?;
        Ok(layout)
    }

    pub fn validate(&self, num_cpus: u32) -> Result<(), VmmError> {
        if num_cpus == 0
            || self.redist_size != u64::from(num_cpus) * GICR_STRIDE
            || self.redist_size > GICR_SIZE
        {
            return Err(VmmError::bad_argument(format!("invalid GICv3 redistributor count {num_cpus}")));
        }
        if self.dist_size != GICD_SIZE || self.its_size != GIC_ITS_SIZE {
            return Err(VmmError::bad_argument("invalid GICv3 frame size"));
        }
        let mut previous_end = 0;
        for (start, size) in [
            (self.dist_base, self.dist_size),
            (self.its_base, self.its_size),
            (PL011_BASE, PL011_SIZE),
            (self.redist_base, GICR_SIZE),
        ] {
            if !start.is_multiple_of(0x1_0000) || start < previous_end {
                return Err(VmmError::bad_argument("unaligned or overlapping GICv3 / UART windows"));
            }
            previous_end =
                start.checked_add(size).ok_or_else(|| VmmError::bad_argument("GICv3 window overflow"))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64IpaLayout {
    pub ipa_bits: u32,
    pub ram_size: u64,
    pub ram_end: u64,
    pub mmio64_base: u64,
    pub mmio64_size: u64,
    pub vgic: Arm64VgicLayout,
}

impl Arm64IpaLayout {
    /// What the ACPI and DTB builders read of this plan. KVM keeps the low memory map of
    /// [`IpaLayout::IPA40`] and only grows the 64-bit PCI window. PARange stays at that layout's
    /// value because KVM derives the guest's from the VM type itself.
    pub fn guest_layout(&self) -> IpaLayout {
        IpaLayout {
            ipa_bits: self.ipa_bits,
            ipa_limit: 1 << self.ipa_bits,
            pcie_mmio64_base: self.mmio64_base,
            pcie_mmio64_size: self.mmio64_size,
            ..IpaLayout::IPA40
        }
    }
}

pub fn validate_arm64_memory_config(
    ram_size: u64,
    num_cpus: u32,
    ipa_bits: u32,
    host_page_size: usize,
) -> Result<Arm64IpaLayout, VmmError> {
    let ram_end = ram_end(ram_size)?;
    if !matches!(host_page_size, 4096 | 16384 | 65536)
        || !RAM_BASE.is_multiple_of(host_page_size as u64)
        || !ram_size.is_multiple_of(host_page_size as u64)
    {
        return Err(VmmError::bad_argument(format!(
            "invalid ARM64 RAM/page geometry ({ram_size} bytes, host pages {host_page_size})"
        )));
    }
    let (mmio64_base, mmio64_size) = compute_arm64_pci_mmio64(ipa_bits);
    if mmio64_base < PCIE_ECAM_BASE + PCIE_ECAM_SIZE || mmio64_size == 0 {
        return Err(VmmError::bad_argument(format!("invalid ARM64 IPA width {ipa_bits}")));
    }
    Ok(Arm64IpaLayout {
        ipa_bits,
        ram_size,
        ram_end,
        mmio64_base,
        mmio64_size,
        vgic: Arm64VgicLayout::new(num_cpus)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{MAX_RAM_SIZE, PCIE_MMIO64_SIZE};

    #[test]
    fn kvm_mpidrs_use_sixteen_sgi_targets_per_cluster() {
        let expected = (0u64..16).chain(0x100..0x110);
        assert!((0..32).map(arm64_kvm_mpidr).eq(expected));
        assert_eq!(arm64_kvm_mpidr(255), 0xf0f);
    }

    #[test]
    fn legacy_and_configurable_ipa_types_cover_high_bars() {
        for (cap, bits, vm_type) in [
            (0, 40, None),
            (40, 40, Some(40)),
            (44, 44, Some(44)),
            (48, 48, Some(48)),
            (49, 48, Some(48)),
            (52, 48, Some(48)),
        ] {
            assert_eq!(select_ipa_bits(cap, MAX_RAM_SIZE, true), Ok(bits));
            assert_eq!(select_ipa_bits(cap, 1 << 30, false), Ok(40));
            assert_eq!(vm_type_for_ipa(cap, bits), vm_type);
            let layout = validate_arm64_memory_config(MAX_RAM_SIZE, 256, bits, 65536).unwrap();
            assert_eq!(layout.ram_end, PCIE_ECAM_BASE);
            assert!(layout.mmio64_base >= PCIE_ECAM_BASE + PCIE_ECAM_SIZE);
            assert_eq!(layout.mmio64_base + layout.mmio64_size, 1u64 << bits);
            assert_eq!(layout.vgic.redist_size, GICR_SIZE);
        }
        assert_eq!(compute_arm64_pci_mmio64(40), (PCIE_MMIO64_BASE, PCIE_MMIO64_SIZE));
    }

    #[test]
    fn checks_runtime_granule_and_rejects_bad_ranges() {
        for page in [4096, 16384, 65536] {
            let size = (64 << 20) + page as u64;
            assert!(validate_arm64_memory_config(size, 1, 40, page).is_ok());
            assert!(validate_arm64_memory_config(size - 1, 1, 40, page).is_err());
            if page > 4096 {
                assert!(validate_arm64_memory_config(size + 4096, 1, 40, page).is_err());
            }
        }
        for page in [0, 8192, 131072] {
            assert!(validate_arm64_memory_config(1 << 30, 2, 40, page).is_err());
        }
        for bits in [1, 31, 32, 39, 53, 64, u32::MAX] {
            assert!(select_ipa_bits(bits, 1 << 30, true).is_err());
            assert!(select_ipa_bits(bits, 1 << 30, false).is_err());
        }
        for bits in [1, 31, 32, 39, 49, 52, 64, u32::MAX] {
            assert!(validate_arm64_memory_config(1 << 30, 1, bits, 4096).is_err());
        }
        for size in [0, MAX_RAM_SIZE + 4096, u64::MAX] {
            assert!(select_ipa_bits(48, size, true).is_err());
            assert!(validate_arm64_memory_config(size, 1, 48, 4096).is_err());
        }
    }

    #[test]
    fn frame_alignment_and_overlap_are_checked_before_device_creation() {
        for cpus in [0, 257, u32::MAX] {
            assert!(Arm64VgicLayout::new(cpus).is_err());
        }
        let good = Arm64VgicLayout::new(4).unwrap();
        assert_eq!(good.redist_size, 4 * GICR_STRIDE);
        assert!(good.dist_base + good.dist_size <= good.its_base);
        assert!(good.its_base + good.its_size <= PL011_BASE);
        assert!(PL011_BASE + PL011_SIZE <= good.redist_base);
        for its_base in [GICD_BASE, GIC_ITS_BASE + 1, PL011_BASE - 65536, GICR_BASE] {
            assert!(Arm64VgicLayout { its_base, ..good }.validate(4).is_err());
        }
        assert!(good.validate(5).is_err());
    }
}
