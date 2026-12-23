// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Non-overlapping 40-bit IPA memory map and GICv3 interrupt assignments for `guesthouse-vmm`.
//!
//! All addresses fit within Apple Silicon's 40-bit Intermediate Physical Address (IPA) space
//! (`0x00_0000_0000 .. 0xFF_FFFF_FFFF`, 1 TiB) and satisfy Apple `Hypervisor.framework`'s
//! 16 KiB Stage-2 granule and 32 MiB GICv3 redistributor region requirements.

/// Minimum supported IPA address width in bits (64 GiB, M1-class Apple Silicon).
pub const MIN_IPA_BITS: u32 = 36;
/// Configured IPA address width in bits (1 TiB addressable guest physical space).
pub const IPA_BITS: u32 = 40;
/// Exclusive upper bound of the 40-bit IPA space (`1 TiB`).
pub const IPA_LIMIT: u64 = 1u64 << IPA_BITS;

/// Guest-physical address layout selected from the host's supported IPA width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpaLayout {
    pub ipa_bits: u32,
    pub ipa_limit: u64,
    pub pcie_ecam_base: u64,
    pub pcie_ecam_size: u64,
    pub pcie_mmio64_base: u64,
    pub pcie_mmio64_size: u64,
    pub max_ram_size: u64,
    /// `ID_AA64MMFR0_EL1.PARange` encoding (`1` = 36-bit, `2` = 40-bit).
    pub parange_encoding: u64,
}

impl Default for IpaLayout {
    fn default() -> Self {
        Self::IPA40
    }
}

impl IpaLayout {
    /// 40-bit IPA map (`1 TiB`) used on Macs reporting `max_ipa_size >= 40`.
    pub const IPA40: Self = Self {
        ipa_bits: IPA_BITS,
        ipa_limit: IPA_LIMIT,
        pcie_ecam_base: PCIE_ECAM_BASE,
        pcie_ecam_size: PCIE_ECAM_SIZE,
        pcie_mmio64_base: PCIE_MMIO64_BASE,
        pcie_mmio64_size: PCIE_MMIO64_SIZE,
        max_ram_size: MAX_RAM_SIZE,
        parange_encoding: 2,
    };

    /// 36-bit IPA map (`64 GiB`) used on Macs reporting `max_ipa_size` in `36..40`.
    pub const IPA36: Self = Self {
        ipa_bits: MIN_IPA_BITS,
        ipa_limit: 1u64 << MIN_IPA_BITS,
        pcie_ecam_base: 0x0E_0000_0000,
        pcie_ecam_size: PCIE_ECAM_SIZE,
        pcie_mmio64_base: 0x0F_0000_0000,
        pcie_mmio64_size: 0x01_0000_0000,
        max_ram_size: 0x0E_0000_0000 - RAM_BASE,
        parange_encoding: 1,
    };

    /// Select the widest supported IPA layout that fits inside `host_max_ipa`.
    pub fn for_max_ipa_bits(host_max_ipa: u32) -> Result<Self, String> {
        if host_max_ipa >= IPA_BITS {
            Ok(Self::IPA40)
        } else if host_max_ipa >= MIN_IPA_BITS {
            Ok(Self::IPA36)
        } else {
            Err(format!("host max IPA {host_max_ipa}-bit is below required {MIN_IPA_BITS}-bit"))
        }
    }
}

/// Runtime host virtual memory page size (`sysconf(_SC_PAGESIZE)`: 4 KiB, 16 KiB, or 64 KiB).
pub use crate::os::host_page_size;
/// Minimum ARM64 architectural Stage-1 page size (4 KiB).
pub const ARCH_MIN_PAGE_SIZE: usize = 4 * 1024;

// ---------------------------------------------------------------------------
// Flash ROM & NVRAM (CFI pflash0 / pflash1)
// ---------------------------------------------------------------------------

/// `pflash0` base IPA (64 MiB read-only UEFI firmware `edk2-aarch64-code.fd`).
pub const PFLASH0_BASE: u64 = 0x0000_0000;
/// `pflash0` size (64 MiB).
pub const PFLASH0_SIZE: u64 = 0x0400_0000;

/// `pflash1` base IPA (64 MiB read-write persistent NVRAM `vars.fd`).
pub const PFLASH1_BASE: u64 = 0x0400_0000;
/// `pflash1` size (64 MiB).
pub const PFLASH1_SIZE: u64 = 0x0400_0000;

/// Uniform CFI erase sector size (256 KiB; 256 sectors per 64 MiB bank).
pub const PFLASH_SECTOR_SIZE: usize = 256 * 1024;
/// Number of 256 KiB sectors per 64 MiB flash bank.
pub const PFLASH_SECTOR_COUNT: usize = (PFLASH0_SIZE as usize) / PFLASH_SECTOR_SIZE;

// ---------------------------------------------------------------------------
// In-kernel GICv3 regions (Distributor, MSI Frame, Redistributors)
// ---------------------------------------------------------------------------

/// GICv3 Distributor (`GICD`) base IPA (64 KiB).
pub const GICD_BASE: u64 = 0x0800_0000;
/// GICv3 Distributor (`GICD`) region size (64 KiB).
pub const GICD_SIZE: u64 = 0x0001_0000;

/// GICv3 MSI Frame (`GICM` / `arm,gic-v2m-frame`) base IPA (64 KiB).
pub const GICM_BASE: u64 = 0x0802_0000;
/// GICv3 MSI Frame (`GICM`) region size (64 KiB).
pub const GICM_SIZE: u64 = 0x0001_0000;
/// Offset of `GICM_SET_SPI_NSR` inside the MSI frame.
pub const GICM_SET_SPI_NSR_OFFSET: u64 = 0x0040;
/// Guest physical address of the MSI doorbell register (`GICM_BASE + 0x40`).
pub const GICM_DOORBELL_IPA: u64 = GICM_BASE + GICM_SET_SPI_NSR_OFFSET;

/// GICv3 Interrupt Translation Service (`GIC_ITS`) base IPA (128 KiB: control + translater frames,
/// matching QEMU `virt` `VIRT_GIC_ITS` for Linux KVM ARM64 MSI/MSI-X via `irqfd`).
pub const GIC_ITS_BASE: u64 = 0x0808_0000;
/// GICv3 ITS region size (128 KiB, 64 KiB aligned).
pub const GIC_ITS_SIZE: u64 = 0x0002_0000;

/// GICv3 Redistributors (`GICR`) base IPA (32 MiB, matching `hv_gic_get_redistributor_region_size()`).
pub const GICR_BASE: u64 = 0x0A00_0000;
/// GICv3 Redistributors (`GICR`) region size (32 MiB; `0x20000` per vCPU).
pub const GICR_SIZE: u64 = 0x0200_0000;
/// Per-vCPU GICv3 redistributor stride (128 KiB = two 64 KiB frames).
pub const GICR_STRIDE: u64 = 0x0002_0000;

// ---------------------------------------------------------------------------
// Platform MMIO peripherals
// ---------------------------------------------------------------------------

/// ARM PL011 UART0 base IPA (4 KiB).
pub const PL011_BASE: u64 = 0x0900_0000;
/// ARM PL011 UART0 region size (4 KiB).
pub const PL011_SIZE: u64 = 0x0000_1000;

/// ARM PL031 RTC base IPA (4 KiB).
pub const PL031_BASE: u64 = 0x0901_0000;
/// ARM PL031 RTC region size (4 KiB).
pub const PL031_SIZE: u64 = 0x0000_1000;

/// QEMU `fw_cfg` MMIO+DMA base IPA.
pub const FW_CFG_BASE: u64 = 0x0902_0000;
/// MMIO routing slot size for `fw_cfg` (4 KiB).
pub const FW_CFG_SIZE: u64 = 0x0000_1000;
/// Device-tree `reg` size for `qemu,fw-cfg-mmio` (24 bytes: data, selector, DMA).
pub const FW_CFG_DT_SIZE: u64 = 0x0000_0018;

/// ARM PrimeCell PL061 GPIO / DT power-button controller base IPA (4 KiB).
pub const GED_BASE: u64 = 0x0908_0000;
/// PL061 GPIO MMIO region size (4 KiB).
pub const GED_SIZE: u64 = 0x0000_1000;

/// ACPI Generic Event Device (`ACPI0013`) base IPA (4 KiB).
pub const ACPI_GED_BASE: u64 = 0x0909_0000;
/// ACPI GED MMIO region size (4 KiB).
pub const ACPI_GED_SIZE: u64 = 0x0000_1000;

/// TCG PTP TPM 2.0 CRB (`MSFT0101`) base IPA (4 KiB).
pub const TPM_CRB_BASE: u64 = 0x090A_0000;
/// TPM 2.0 CRB MMIO region size (4 KiB).
pub const TPM_CRB_SIZE: u64 = 0x0000_1000;
/// TPM 2.0 CRB Control Area IPA (`TPM_CRB_BASE + 0x40`, advertised in ACPI `TPM2` table).
pub const TPM_CRB_CTRL_AREA_IPA: u64 = TPM_CRB_BASE + 0x0040;
/// TPM 2.0 CRB command/response data buffer IPA (`TPM_CRB_BASE + 0x80`, 3968 bytes).
pub const TPM_CRB_DATA_BUFFER_IPA: u64 = TPM_CRB_BASE + 0x0080;

// ---------------------------------------------------------------------------
// PCIe MMIO windows, ECAM, and Guest RAM
// ---------------------------------------------------------------------------

/// PCIe 32-bit non-prefetchable MMIO window base IPA.
pub const PCIE_MMIO32_BASE: u64 = 0x1000_0000;
/// PCIe 32-bit MMIO window size (~752 MiB, ending at `0x3EFF_0000`).
pub const PCIE_MMIO32_SIZE: u64 = 0x2EFF_0000;

/// Guest RAM base IPA (1 GiB).
pub const RAM_BASE: u64 = 0x4000_0000;
/// Guest physical address where the Flattened Device Tree (DTB) is loaded for EDK2 `ArmVirtQemu`.
pub const DTB_GPA: u64 = RAM_BASE;
/// Maximum reserved DTB footprint at the start of RAM (2 MiB, EDK2 `ArmVirtQemu` convention).
pub const DTB_MAX_SIZE: usize = 2 * 1024 * 1024;
/// Maximum contiguous guest RAM size below the PCIe ECAM window.
pub const MAX_RAM_SIZE: u64 = PCIE_ECAM_BASE - RAM_BASE;

/// PCIe Enhanced Configuration Access Mechanism (ECAM) base IPA (256 buses × 32 × 8 × 4 KiB).
pub const PCIE_ECAM_BASE: u64 = 0x40_1000_0000;
/// PCIe ECAM window size (256 MiB).
pub const PCIE_ECAM_SIZE: u64 = 0x1000_0000;

/// PCIe 64-bit prefetchable/high MMIO window base IPA (512 GiB: `0x80_0000_0000 .. 0xFF_FFFF_FFFF`).
pub const PCIE_MMIO64_BASE: u64 = 0x80_0000_0000;
/// PCIe 64-bit high MMIO window size (512 GiB).
pub const PCIE_MMIO64_SIZE: u64 = 0x80_0000_0000;

// ---------------------------------------------------------------------------
// GICv3 Interrupt IDs (INTIDs) and Device Tree SPI/PPI conversions
// ---------------------------------------------------------------------------

/// First GIC Private Peripheral Interrupt (PPI) INTID.
pub const GIC_PPI_BASE: u32 = 16;
/// First GIC Shared Peripheral Interrupt (SPI) INTID.
pub const GIC_SPI_BASE: u32 = 32;

/// Convert a GIC SPI INTID (`>= 32`) into its Device Tree SPI cell number (`intid - 32`).
pub const fn intid_to_dt_spi(intid: u32) -> u32 {
    intid - GIC_SPI_BASE
}

/// Convert a GIC PPI INTID (`16..=31`) into its Device Tree PPI cell number (`intid - 16`).
pub const fn intid_to_dt_ppi(intid: u32) -> u32 {
    intid - GIC_PPI_BASE
}

/// ARM PMU virtual overflow PPI INTID (`HV_GIC_INT_PERFORMANCE_MONITOR`, BSA PPI 23).
pub const INTID_PMU: u32 = 23;

/// ARM generic timer PPI INTIDs (BSA / Apple Silicon GICv3).
pub const INTID_TIMER_NS_EL2: u32 = 26;
pub const INTID_TIMER_VIRT: u32 = 27;
pub const INTID_TIMER_S_EL1: u32 = 29;
pub const INTID_TIMER_NS_EL1: u32 = 30;

/// PL011 UART0 GIC INTID (`GIC_SPI 1`).
pub const INTID_PL011: u32 = 33;
/// PL031 RTC GIC INTID (`GIC_SPI 2`).
pub const INTID_PL031: u32 = 34;
/// GED Power Button / Shutdown GIC INTID (`GIC_SPI 3`).
pub const INTID_GED: u32 = 35;

/// PCIe legacy INTx GIC INTIDs (`GIC_SPI 4..=7`).
pub const INTID_PCIE_INTA: u32 = 36;
pub const INTID_PCIE_INTB: u32 = 37;
pub const INTID_PCIE_INTC: u32 = 38;
pub const INTID_PCIE_INTD: u32 = 39;

/// ACPI Generic Event Device (`ACPI0013`) GIC INTID (`GIC_SPI 8`).
pub const INTID_ACPI_GED: u32 = 40;
/// TPM 2.0 CRB (`MSFT0101`) optional GIC INTID (`GIC_SPI 9`).
pub const INTID_TPM_CRB: u32 = 41;

/// First GIC SPI INTID reserved for the GICv2m MSI frame (`256..=511`).
pub const MSI_INTID_BASE: u32 = 256;
/// Number of GIC SPI INTIDs reserved for the GICv2m MSI frame.
pub const MSI_INTID_COUNT: u32 = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipa_map_is_strictly_ordered_non_overlapping_and_within_40bit_limit() {
        let sample_ram_size: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
        let regions: [(&str, u64, u64); 16] = [
            ("pflash0", PFLASH0_BASE, PFLASH0_SIZE),
            ("pflash1", PFLASH1_BASE, PFLASH1_SIZE),
            ("gicd", GICD_BASE, GICD_SIZE),
            ("gicm", GICM_BASE, GICM_SIZE),
            ("gic_its", GIC_ITS_BASE, GIC_ITS_SIZE),
            ("pl011", PL011_BASE, PL011_SIZE),
            ("pl031", PL031_BASE, PL031_SIZE),
            ("fw_cfg", FW_CFG_BASE, FW_CFG_SIZE),
            ("ged", GED_BASE, GED_SIZE),
            ("acpi_ged", ACPI_GED_BASE, ACPI_GED_SIZE),
            ("tpm_crb", TPM_CRB_BASE, TPM_CRB_SIZE),
            ("gicr", GICR_BASE, GICR_SIZE),
            ("pcie_mmio32", PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE),
            ("ram", RAM_BASE, sample_ram_size),
            ("pcie_ecam", PCIE_ECAM_BASE, PCIE_ECAM_SIZE),
            ("pcie_mmio64", PCIE_MMIO64_BASE, PCIE_MMIO64_SIZE),
        ];

        let mut prev_end = 0u64;
        for (name, base, size) in regions {
            assert!(size > 0, "{name}: zero size");
            assert!(base >= prev_end, "{name}: base 0x{base:x} overlaps previous end 0x{prev_end:x}");
            let end = base.checked_add(size).expect("IPA range overflow");
            assert!(end <= IPA_LIMIT, "{name}: end 0x{end:x} exceeds 40-bit IPA limit 0x{IPA_LIMIT:x}");
            prev_end = end;
        }

        // GIC alignment invariants (64 KiB minimum).
        assert_eq!(GICD_BASE % 0x10000, 0);
        assert_eq!(GICM_BASE % 0x10000, 0);
        assert_eq!(GIC_ITS_BASE % 0x10000, 0);
        assert_eq!(GIC_ITS_SIZE, 0x0002_0000);
        assert_eq!(GICR_BASE % 0x10000, 0);
        assert_eq!(GICR_SIZE, 0x0200_0000);
        assert_eq!(GICM_DOORBELL_IPA, 0x0802_0040);

        // SPI / PPI conversions.
        assert_eq!(intid_to_dt_spi(INTID_PL011), 1);
        assert_eq!(intid_to_dt_spi(INTID_PL031), 2);
        assert_eq!(intid_to_dt_spi(INTID_GED), 3);
        assert_eq!(intid_to_dt_spi(INTID_PCIE_INTA), 4);
        assert_eq!(intid_to_dt_spi(INTID_PCIE_INTD), 7);
        assert_eq!(intid_to_dt_spi(INTID_ACPI_GED), 8);
        assert_eq!(intid_to_dt_spi(INTID_TPM_CRB), 9);
        assert_eq!(TPM_CRB_CTRL_AREA_IPA, 0x090A_0040);
        assert_eq!(TPM_CRB_DATA_BUFFER_IPA, 0x090A_0080);
        assert_eq!(intid_to_dt_ppi(INTID_PMU), 7);
        assert_eq!(intid_to_dt_ppi(INTID_TIMER_S_EL1), 13);
        assert_eq!(intid_to_dt_ppi(INTID_TIMER_NS_EL1), 14);
        assert_eq!(intid_to_dt_ppi(INTID_TIMER_VIRT), 11);
        assert_eq!(intid_to_dt_ppi(INTID_TIMER_NS_EL2), 10);
    }

    #[test]
    fn ipa36_and_ipa40_layouts_are_ordered_aligned_and_within_limits() {
        for (layout, sample_ram) in
            [(IpaLayout::IPA36, 4 * 1024 * 1024 * 1024u64), (IpaLayout::IPA40, 4 * 1024 * 1024 * 1024u64)]
        {
            assert!(layout.pcie_ecam_base >= RAM_BASE + sample_ram);
            assert!(layout.pcie_ecam_base % layout.pcie_ecam_size == 0);
            assert_eq!(layout.max_ram_size, layout.pcie_ecam_base - RAM_BASE);
            let ecam_end = layout.pcie_ecam_base + layout.pcie_ecam_size;
            assert!(layout.pcie_mmio64_base >= ecam_end);
            assert!(layout.pcie_mmio64_base >= 1u64 << 32);
            assert!(layout.pcie_mmio64_base % (1u64 << 32) == 0);
            let mmio64_end = layout.pcie_mmio64_base + layout.pcie_mmio64_size;
            assert!(mmio64_end <= layout.ipa_limit);
        }
        assert_eq!(IpaLayout::for_max_ipa_bits(42).unwrap(), IpaLayout::IPA40);
        assert_eq!(IpaLayout::for_max_ipa_bits(40).unwrap(), IpaLayout::IPA40);
        assert_eq!(IpaLayout::for_max_ipa_bits(38).unwrap(), IpaLayout::IPA36);
        assert_eq!(IpaLayout::for_max_ipa_bits(36).unwrap(), IpaLayout::IPA36);
        assert!(IpaLayout::for_max_ipa_bits(35).unwrap_err().contains("below required 36-bit"));
    }
}
