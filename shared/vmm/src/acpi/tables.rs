// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 ACPI 6.4+ system description table builders (`DSDT`, `FADT`, `MADT`,
//! `PPTT`, `GTDT`, `MCFG`, `SPCR`, `DBG2`, optional `IORT` and `TPM2`, `XSDT`, and `RSDP`).
//!
//! All tables inside `etc/acpi/tables` start at 8-byte aligned offsets and emit
//! `bios-linker-loader` pointer relocations before their `ADD_CHECKSUM` command.

use crate::acpi::aml::build_dsdt_aml;
use crate::acpi::loader::{ACPI_RSDP_FILE, ACPI_TABLES_FILE, BiosLinker, ZONE_FSEG, ZONE_HIGH};
use crate::acpi::{AcpiBlobs, AcpiConfig, AcpiGicMsiMode};
pub use crate::arch::aarch64::hyperv::HYPERV_ARM64_VENDOR_ID as HYPERVISOR_VENDOR_ID_MSHV;
use crate::arch::aarch64::kvm_layout::arm64_kvm_mpidr;
use crate::layout::{
    GICD_BASE, GICM_BASE, GICR_BASE, GICR_SIZE, GICR_STRIDE, INTID_PL011, INTID_PMU, INTID_TIMER_NS_EL1,
    INTID_TIMER_NS_EL2, INTID_TIMER_S_EL1, INTID_TIMER_VIRT, MSI_INTID_BASE, MSI_INTID_COUNT, PL011_BASE,
    PL011_SIZE, TPM_CRB_CTRL_AREA_IPA,
};

/// 6-byte ACPI OEM identifier shared across RSDP and SDT headers.
pub const OEM_ID: [u8; 6] = *b"GTHOUS";
/// 8-byte ACPI OEM table identifier.
pub const OEM_TABLE_ID: [u8; 8] = *b"GHVIRT  ";
/// 4-byte ACPI creator identifier.
pub const CREATOR_ID: [u8; 4] = *b"GHVM";
/// 8-byte FADT hypervisor vendor identity.
pub const HYPERVISOR_VENDOR_ID: [u8; 8] = *b"GTHOUSE\0";

/// Standard ACPI System Description Table header size in bytes.
pub const SDT_HEADER_LEN: usize = 36;
const SDT_LENGTH_OFFSET: usize = 4;
const SDT_CHECKSUM_OFFSET: usize = 9;

// FADT flags & ARM boot architecture flags (ACPI 6.4 Tables 5.9 and 5.10).
const FADT_FLAG_HW_REDUCED_ACPI: u32 = 1 << 20;
const FADT_ARM_PSCI_COMPLIANT: u16 = 1 << 0;
const FADT_ARM_PSCI_USE_HVC: u16 = 1 << 1;
const FADT_X_DSDT_OFFSET: u32 = 140;
const FADT_REV6_LEN: usize = 276;

// MADT subtable types and lengths (ACPI 6.3/6.4 Table 5.21).
const MADT_TYPE_GICC: u8 = 0x0B;
const MADT_TYPE_GICD: u8 = 0x0C;
const MADT_TYPE_GIC_MSI_FRAME: u8 = 0x0D;
const MADT_TYPE_GICR: u8 = 0x0E;
const MADT_TYPE_GIC_ITS: u8 = 0x0F;
const MADT_GICC_LEN: u8 = 80;
const MADT_GICD_LEN: u8 = 24;
const MADT_GIC_MSI_FRAME_LEN: u8 = 24;
const MADT_GICR_LEN: u8 = 16;
const MADT_GIC_ITS_LEN: u8 = 20;

// GTDT timer flags (ACPI 6.4 Table 5.119):
// bit 0 = 0 (Level-triggered), bit 1 = 0 (Active-High), bit 2 = Always-on.
const GTDT_FLAG_LEVEL_ACTIVE_HIGH: u32 = 0;
const GTDT_FLAG_ALWAYS_ON: u32 = 1 << 2;
const GTDT_REV3_LEN: usize = 104;

// PPTT flags and cache geometry (ACPI 6.3/6.4 Section 5.2.29).
const PPTT_TYPE_PROCESSOR: u8 = 0;
const PPTT_TYPE_CACHE: u8 = 1;
const PPTT_PROC_PHYSICAL_PACKAGE: u32 = 1 << 0;
const PPTT_PROC_ID_VALID: u32 = 1 << 1;
const PPTT_PROC_LEAF: u32 = 1 << 3;
const PPTT_PROC_IDENTICAL_IMPL: u32 = 1 << 4;
const PPTT_CACHE_FLAGS_ALL_VALID: u32 = 0x7F;
const PPTT_CACHE_ATTR_DATA_WB: u8 = 0x03; // RW allocate | Data | Write-Back
const PPTT_CACHE_ATTR_INSTR_WB: u8 = 0x07; // RW allocate | Instruction | Write-Back
const PPTT_CACHE_ATTR_UNIFIED_WB: u8 = 0x0F; // RW allocate | Unified | Write-Back

// SPCR / DBG2 PL011 constants.
const GAS_SYSTEM_MEMORY: u8 = 0x00;
const GAS_ACCESS_DWORD: u8 = 0x03;
const SPCR_INTERFACE_PL011: u8 = 0x03;
const SPCR_IRQ_TYPE_ARM_GIC: u8 = 1 << 3;
const SPCR_BAUD_115200: u8 = 7;
const SPCR_REV2_LEN: usize = 80;
const DBG2_PORT_TYPE_SERIAL: u16 = 0x8000;
const DBG2_PORT_SUBTYPE_PL011: u16 = 0x0003;
const DBG2_PL011_LEN: usize = 87;

// TPM2 rev 4 constants (TCG ACPI Specification v1.2 rev 8, Table 7).
const TPM2_PLATFORM_CLASS_CLIENT: u16 = 0;
const TPM2_START_METHOD_CRB: u32 = 7;
const TPM2_REV4_LEN: usize = 52;

// MCFG rev 1 length.
const MCFG_REV1_LEN: usize = 60;

// RSDP rev 2 constants.
const RSDP_V1_LEN: u32 = 20;
const RSDP_V2_LEN: u32 = 36;
const RSDP_V1_CHECKSUM_OFFSET: u32 = 8;
const RSDP_XSDT_ADDR_OFFSET: u32 = 24;
const RSDP_V2_CHECKSUM_OFFSET: u32 = 32;

fn align_blob(blob: &mut Vec<u8>, align: usize) {
    debug_assert!(align.is_power_of_two());
    let padded = blob.len().next_multiple_of(align);
    blob.resize(padded, 0);
}

fn begin_table(blob: &mut Vec<u8>, sig: &[u8; 4], rev: u8) -> u32 {
    align_blob(blob, 8);
    let start = blob.len();
    blob.extend_from_slice(sig);
    blob.extend_from_slice(&0u32.to_le_bytes()); // Length (patched in end_table)
    blob.push(rev);
    blob.push(0); // Checksum (patched via ADD_CHECKSUM)
    blob.extend_from_slice(&OEM_ID);
    blob.extend_from_slice(&OEM_TABLE_ID);
    blob.extend_from_slice(&1u32.to_le_bytes()); // OEM Revision
    blob.extend_from_slice(&CREATOR_ID);
    blob.extend_from_slice(&1u32.to_le_bytes()); // Creator Revision
    debug_assert_eq!(blob.len() - start, SDT_HEADER_LEN);
    u32::try_from(start).expect("ACPI tables blob exceeds 4 GiB")
}

fn end_table(blob: &mut [u8], linker: &mut BiosLinker, start: u32) {
    let start_usize = start as usize;
    let len = blob.len() - start_usize;
    let len_u32 = u32::try_from(len).expect("ACPI table length exceeds u32");
    blob[start_usize + SDT_LENGTH_OFFSET..start_usize + SDT_LENGTH_OFFSET + 4]
        .copy_from_slice(&len_u32.to_le_bytes());
    linker.add_checksum(ACPI_TABLES_FILE, blob, start, len_u32, start + SDT_CHECKSUM_OFFSET as u32);
}

fn push_gas(buf: &mut Vec<u8>, space_id: u8, bit_width: u8, bit_offset: u8, access_size: u8, address: u64) {
    buf.push(space_id);
    buf.push(bit_width);
    buf.push(bit_offset);
    buf.push(access_size);
    buf.extend_from_slice(&address.to_le_bytes());
}

fn append_dsdt(blob: &mut Vec<u8>, linker: &mut BiosLinker, cfg: &AcpiConfig) -> u32 {
    let start = begin_table(blob, b"DSDT", 2);
    let aml = build_dsdt_aml(cfg);
    blob.extend_from_slice(&aml);
    end_table(blob, linker, start);
    start
}

fn append_fadt(blob: &mut Vec<u8>, linker: &mut BiosLinker, dsdt_offset: u32, cfg: &AcpiConfig) -> u32 {
    let start = begin_table(blob, b"FACP", 6);

    // Bytes 36..112: legacy x86 PM/FACS/DSDT32 fields are zero in HW-reduced ARM64 ACPI.
    blob.resize(start as usize + 112, 0);

    // Offset 112 (4B): Flags = HW_REDUCED_ACPI (LOW_POWER_S0_IDLE_CAPABLE = 0, matching QEMU).
    blob.extend_from_slice(&FADT_FLAG_HW_REDUCED_ACPI.to_le_bytes());
    // Offset 116 (12B): RESET_REG (unused; PSCI handles reset).
    push_gas(blob, GAS_SYSTEM_MEMORY, 0, 0, 0, 0);
    // Offset 128 (1B): RESET_VALUE.
    blob.push(0);
    // Offset 129 (2B): ARM_BOOT_ARCH = PSCI_COMPLIANT | PSCI_USE_HVC.
    let arm_boot_arch = FADT_ARM_PSCI_COMPLIANT | FADT_ARM_PSCI_USE_HVC;
    blob.extend_from_slice(&arm_boot_arch.to_le_bytes());
    // Offset 131 (1B): FADT Minor Version = 4 (ACPI 6.4).
    blob.push(4);
    // Offset 132 (8B): X_FIRMWARE_CTRL = 0.
    blob.extend_from_slice(&0u64.to_le_bytes());
    // Offset 140 (8B): X_DSDT (patched to DSDT offset by bios-linker-loader).
    debug_assert_eq!(blob.len() - start as usize, FADT_X_DSDT_OFFSET as usize);
    blob.extend_from_slice(&0u64.to_le_bytes());
    linker.add_pointer(ACPI_TABLES_FILE, blob, start + FADT_X_DSDT_OFFSET, 8, ACPI_TABLES_FILE, dsdt_offset);

    // Offsets 148..268: X_PM1a/b, X_PM2, X_PM_TMR, X_GPE0/1, SLEEP_CONTROL, SLEEP_STATUS (10 GAS).
    for _ in 0..10 {
        push_gas(blob, GAS_SYSTEM_MEMORY, 0, 0, 0, 0);
    }
    // Offset 268 (8B): Hypervisor Vendor Identity.
    blob.extend_from_slice(if cfg.hyperv.is_some() {
        &HYPERVISOR_VENDOR_ID_MSHV
    } else {
        &HYPERVISOR_VENDOR_ID
    });

    debug_assert_eq!(blob.len() - start as usize, FADT_REV6_LEN);
    end_table(blob, linker, start);
    start
}

fn append_madt(blob: &mut Vec<u8>, linker: &mut BiosLinker, cfg: &AcpiConfig) -> u32 {
    let max_cpus = GICR_SIZE / GICR_STRIDE;
    assert!(
        u64::from(cfg.num_cpus) <= max_cpus,
        "num_cpus {} exceeds GICR capacity {max_cpus}",
        cfg.num_cpus
    );

    let start = begin_table(blob, b"APIC", 5);
    // Local Interrupt Controller Address (unused on ARM) + Flags (no 8259).
    blob.extend_from_slice(&0u32.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes());

    // GIC Distributor Structure (Type 0x0C, 24 bytes).
    let gicd_start = blob.len();
    blob.push(MADT_TYPE_GICD);
    blob.push(MADT_GICD_LEN);
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&0u32.to_le_bytes()); // GIC ID
    blob.extend_from_slice(&GICD_BASE.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes()); // System Vector Base
    blob.push(3); // GIC Version = GICv3
    blob.extend_from_slice(&[0u8; 3]); // Reserved
    debug_assert_eq!(blob.len() - gicd_start, usize::from(MADT_GICD_LEN));

    // Per-vCPU GIC CPU Interface Structures (Type 0x0B, 80 bytes each for ACPI 6.3+).
    // Per ACPI 6.4 Table 5.37 and QEMU `virt-acpi-build.c`:
    // - `GICR Base Address` MUST be `0` when MADT `Type 0x0E` GICR discovery is present so the OS
    //   discovers each redistributor via `GICR_TYPER.Affinity_Value` rather than hardcoded offsets.
    // - `Performance Interrupt GSIV` = `INTID_PMU` (23), matching `ID_AA64DFR0_EL1.PMUVer = 1`
    //   and `HV_GIC_INT_PERFORMANCE_MONITOR`.
    // - `VGIC Maintenance IRQ` = `0` because EL2 nested virtualization is disabled.
    for cpu in 0..cfg.num_cpus {
        let gicc_start = blob.len();
        blob.push(MADT_TYPE_GICC);
        blob.push(MADT_GICC_LEN);
        blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
        blob.extend_from_slice(&cpu.to_le_bytes()); // CPU Interface Number
        blob.extend_from_slice(&cpu.to_le_bytes()); // ACPI Processor UID
        blob.extend_from_slice(&1u32.to_le_bytes()); // Flags: Enabled
        blob.extend_from_slice(&0u32.to_le_bytes()); // Parking Protocol Version
        blob.extend_from_slice(&INTID_PMU.to_le_bytes()); // Performance Interrupt GSIV (23)
        blob.extend_from_slice(&0u64.to_le_bytes()); // Parked Address
        blob.extend_from_slice(&0u64.to_le_bytes()); // Physical Base Address (GICv2 only)
        blob.extend_from_slice(&0u64.to_le_bytes()); // GICV
        blob.extend_from_slice(&0u64.to_le_bytes()); // GICH
        blob.extend_from_slice(&0u32.to_le_bytes()); // VGIC Maintenance IRQ (0: EL2 disabled)
        blob.extend_from_slice(&0u64.to_le_bytes()); // GICR Base Address (0: Type 0x0E discovery)
        let mpidr = match cfg.gic_msi {
            AcpiGicMsiMode::MsiFrame => u64::from(cpu),
            AcpiGicMsiMode::Its { .. } => arm64_kvm_mpidr(cpu),
        };
        blob.extend_from_slice(&mpidr.to_le_bytes());
        blob.push(0); // Processor Power Efficiency Class
        blob.push(0); // Reserved
        blob.extend_from_slice(&0u16.to_le_bytes()); // SPE Overflow Interrupt
        debug_assert_eq!(blob.len() - gicc_start, usize::from(MADT_GICC_LEN));
    }

    // GIC Redistributor Structure (Type 0x0E, 16 bytes, 32 MiB discovery range).
    let gicr_start = blob.len();
    blob.push(MADT_TYPE_GICR);
    blob.push(MADT_GICR_LEN);
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&GICR_BASE.to_le_bytes());
    blob.extend_from_slice(&(GICR_SIZE as u32).to_le_bytes());
    debug_assert_eq!(blob.len() - gicr_start, usize::from(MADT_GICR_LEN));

    let msi_start = blob.len();
    match cfg.gic_msi {
        AcpiGicMsiMode::MsiFrame => {
            blob.extend_from_slice(&[MADT_TYPE_GIC_MSI_FRAME, MADT_GIC_MSI_FRAME_LEN, 0, 0]);
            blob.extend_from_slice(&0u32.to_le_bytes()); // GIC MSI Frame ID
            blob.extend_from_slice(&GICM_BASE.to_le_bytes());
            blob.extend_from_slice(&1u32.to_le_bytes()); // SPI Count/Base Select
            blob.extend_from_slice(&(MSI_INTID_COUNT as u16).to_le_bytes());
            blob.extend_from_slice(&(MSI_INTID_BASE as u16).to_le_bytes());
            debug_assert_eq!(blob.len() - msi_start, usize::from(MADT_GIC_MSI_FRAME_LEN));
        }
        AcpiGicMsiMode::Its { its_id, base_addr } => {
            assert!(base_addr.is_multiple_of(0x1_0000), "GIC ITS base must be 64 KiB aligned");
            blob.extend_from_slice(&[MADT_TYPE_GIC_ITS, MADT_GIC_ITS_LEN, 0, 0]);
            blob.extend_from_slice(&its_id.to_le_bytes());
            blob.extend_from_slice(&base_addr.to_le_bytes());
            blob.extend_from_slice(&0u32.to_le_bytes()); // Reserved
            debug_assert_eq!(blob.len() - msi_start, usize::from(MADT_GIC_ITS_LEN));
        }
    }

    end_table(blob, linker, start);
    start
}

// Arm DEN 0049E.d, matching QEMU virt's direct PCI RC -> ITS topology.
// The table is revision 5. The ITS group and root complex have their own revisions.
fn append_iort(blob: &mut Vec<u8>, linker: &mut BiosLinker, its_id: u32, address_bits: u8) -> u32 {
    const ITS_OFFSET: u32 = SDT_HEADER_LEN as u32 + 12;
    const RC_MAPPING_OFFSET: u32 = 36;
    const PCI_RID_COUNT: u32 = 0x1_0000;

    let start = begin_table(blob, b"IORT", 5);
    blob.extend_from_slice(&2u32.to_le_bytes());
    blob.extend_from_slice(&ITS_OFFSET.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes());

    debug_assert_eq!(blob.len() - start as usize, ITS_OFFSET as usize);
    blob.extend_from_slice(&[0, 24, 0, 1]); // ITS group, length (u16), revision
    blob.extend_from_slice(&[0; 12]); // Identifier 0, no outgoing mappings
    blob.extend_from_slice(&1u32.to_le_bytes()); // One ITS
    blob.extend_from_slice(&its_id.to_le_bytes()); // MADT translation ID

    let rc = blob.len();
    blob.extend_from_slice(&[2, 56, 0, 3]); // PCI root complex, length (u16), revision
    blob.extend_from_slice(&1u32.to_le_bytes()); // Identifier
    blob.extend_from_slice(&1u32.to_le_bytes()); // One mapping
    blob.extend_from_slice(&RC_MAPPING_OFFSET.to_le_bytes()); // Node-relative
    blob.extend_from_slice(&1u32.to_le_bytes()); // Cache coherent
    blob.extend_from_slice(&[0, 0, 0, 3]); // No hints, reserved, CPM | DACS
    blob.extend_from_slice(&0u32.to_le_bytes()); // ATS unsupported
    blob.extend_from_slice(&0u32.to_le_bytes()); // MCFG segment 0
    blob.extend_from_slice(&[address_bits, 0, 0, 0]); // No PASID

    debug_assert_eq!(blob.len() - rc, RC_MAPPING_OFFSET as usize);
    blob.extend_from_slice(&0u32.to_le_bytes()); // Input base
    // Number of IDs is zero-based. The inclusive last RID is ff:1f.7.
    blob.extend_from_slice(&(PCI_RID_COUNT - 1).to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes()); // Output base (DeviceID = RID)
    blob.extend_from_slice(&ITS_OFFSET.to_le_bytes()); // Table-relative
    blob.extend_from_slice(&0u32.to_le_bytes()); // Flags
    debug_assert_eq!(blob.len() - rc, 56);

    end_table(blob, linker, start);
    start
}

struct PpttCacheDesc {
    size: u32,
    sets: u32,
    associativity: u8,
    attributes: u8,
    line_size: u16,
}

fn push_pptt_cache(blob: &mut Vec<u8>, pptt_start: usize, next_level: u32, desc: &PpttCacheDesc) -> u32 {
    let off = (blob.len() - pptt_start) as u32;
    let node_start = blob.len();
    blob.push(PPTT_TYPE_CACHE);
    blob.push(24);
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&PPTT_CACHE_FLAGS_ALL_VALID.to_le_bytes());
    blob.extend_from_slice(&next_level.to_le_bytes());
    blob.extend_from_slice(&desc.size.to_le_bytes());
    blob.extend_from_slice(&desc.sets.to_le_bytes());
    blob.push(desc.associativity);
    blob.push(desc.attributes);
    blob.extend_from_slice(&desc.line_size.to_le_bytes());
    debug_assert_eq!(blob.len() - node_start, 24);
    off
}

fn push_pptt_proc(
    blob: &mut Vec<u8>,
    pptt_start: usize,
    flags: u32,
    parent: u32,
    acpi_processor_id: u32,
    private_resources: &[u32],
) -> u32 {
    let off = (blob.len() - pptt_start) as u32;
    let len = 20 + private_resources.len() * 4;
    let node_start = blob.len();
    blob.push(PPTT_TYPE_PROCESSOR);
    blob.push(u8::try_from(len).expect("PPTT processor node length overflow"));
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&flags.to_le_bytes());
    blob.extend_from_slice(&parent.to_le_bytes());
    blob.extend_from_slice(&acpi_processor_id.to_le_bytes());
    blob.extend_from_slice(&(private_resources.len() as u32).to_le_bytes());
    for &res in private_resources {
        blob.extend_from_slice(&res.to_le_bytes());
    }
    debug_assert_eq!(blob.len() - node_start, len);
    off
}

fn append_pptt(blob: &mut Vec<u8>, linker: &mut BiosLinker, cfg: &AcpiConfig) -> u32 {
    let start = begin_table(blob, b"PPTT", 2);
    let pptt_start = start as usize;

    // Shared 2 MiB L2 unified cache (2048 sets * 16 ways * 64 B line).
    let l2_desc = PpttCacheDesc {
        size: 2 * 1024 * 1024,
        sets: 2048,
        associativity: 16,
        attributes: PPTT_CACHE_ATTR_UNIFIED_WB,
        line_size: 64,
    };
    let l2_off = push_pptt_cache(blob, pptt_start, 0, &l2_desc);

    // Single Socket / Physical Package node referencing the shared L2 cache.
    let pkg_off = push_pptt_proc(
        blob,
        pptt_start,
        PPTT_PROC_PHYSICAL_PACKAGE | PPTT_PROC_IDENTICAL_IMPL,
        0,
        0,
        &[l2_off],
    );

    // Per-CPU private 64 KiB L1D + 64 KiB L1I caches (256 sets * 4 ways * 64 B line)
    // and leaf core hierarchy node.
    let l1d_desc = PpttCacheDesc {
        size: 64 * 1024,
        sets: 256,
        associativity: 4,
        attributes: PPTT_CACHE_ATTR_DATA_WB,
        line_size: 64,
    };
    let l1i_desc = PpttCacheDesc {
        size: 64 * 1024,
        sets: 256,
        associativity: 4,
        attributes: PPTT_CACHE_ATTR_INSTR_WB,
        line_size: 64,
    };
    for cpu in 0..cfg.num_cpus {
        let l1d_off = push_pptt_cache(blob, pptt_start, 0, &l1d_desc);
        let l1i_off = push_pptt_cache(blob, pptt_start, 0, &l1i_desc);
        push_pptt_proc(
            blob,
            pptt_start,
            PPTT_PROC_ID_VALID | PPTT_PROC_LEAF | PPTT_PROC_IDENTICAL_IMPL,
            pkg_off,
            cpu,
            &[l1d_off, l1i_off],
        );
    }

    end_table(blob, linker, start);
    start
}

fn append_gtdt(blob: &mut Vec<u8>, linker: &mut BiosLinker) -> u32 {
    let start = begin_table(blob, b"GTDT", 3);

    // CntControlBase Physical Address (not provided).
    blob.extend_from_slice(&u64::MAX.to_le_bytes());
    // Reserved.
    blob.extend_from_slice(&0u32.to_le_bytes());

    // ARM GICv3 PPIs are Level-triggered, Active-High (matches QEMU `virt-acpi-build.c`
    // and `dtb.rs`). Non-Secure EL1 timer sets Always-on Capability (bit 2).
    blob.extend_from_slice(&INTID_TIMER_S_EL1.to_le_bytes());
    blob.extend_from_slice(&GTDT_FLAG_LEVEL_ACTIVE_HIGH.to_le_bytes());

    blob.extend_from_slice(&INTID_TIMER_NS_EL1.to_le_bytes());
    blob.extend_from_slice(&(GTDT_FLAG_LEVEL_ACTIVE_HIGH | GTDT_FLAG_ALWAYS_ON).to_le_bytes());

    blob.extend_from_slice(&INTID_TIMER_VIRT.to_le_bytes());
    blob.extend_from_slice(&GTDT_FLAG_LEVEL_ACTIVE_HIGH.to_le_bytes());

    blob.extend_from_slice(&INTID_TIMER_NS_EL2.to_le_bytes());
    blob.extend_from_slice(&GTDT_FLAG_LEVEL_ACTIVE_HIGH.to_le_bytes());

    // CntReadBase Physical Address (not provided).
    blob.extend_from_slice(&u64::MAX.to_le_bytes());
    // Platform Timer Count & Offset (none).
    blob.extend_from_slice(&0u32.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes());
    // Virtual EL2 Timer GSIV & Flags (rev 3 fields, unused).
    blob.extend_from_slice(&0u32.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes());

    debug_assert_eq!(blob.len() - start as usize, GTDT_REV3_LEN);
    end_table(blob, linker, start);
    start
}

fn append_mcfg(blob: &mut Vec<u8>, linker: &mut BiosLinker, cfg: &AcpiConfig) -> u32 {
    let start = begin_table(blob, b"MCFG", 1);

    blob.extend_from_slice(&0u64.to_le_bytes()); // Reserved
    blob.extend_from_slice(&cfg.ipa_layout.pcie_ecam_base.to_le_bytes()); // ECAM base address
    blob.extend_from_slice(&0u16.to_le_bytes()); // PCI Segment Group 0
    blob.push(0); // Start PCI Bus 0
    blob.push(255); // End PCI Bus 255
    blob.extend_from_slice(&0u32.to_le_bytes()); // Reserved

    debug_assert_eq!(blob.len() - start as usize, MCFG_REV1_LEN);
    end_table(blob, linker, start);
    start
}

fn append_spcr(blob: &mut Vec<u8>, linker: &mut BiosLinker) -> u32 {
    let start = begin_table(blob, b"SPCR", 2);

    blob.push(SPCR_INTERFACE_PL011); // Interface Type: ARM PL011 UART
    blob.extend_from_slice(&[0u8; 3]); // Reserved
    push_gas(blob, GAS_SYSTEM_MEMORY, 32, 0, GAS_ACCESS_DWORD, PL011_BASE);
    blob.push(SPCR_IRQ_TYPE_ARM_GIC); // Interrupt Type: ARM GIC
    blob.push(0); // PC-AT IRQ (unused)
    blob.extend_from_slice(&INTID_PL011.to_le_bytes()); // GSI = 33
    blob.push(SPCR_BAUD_115200); // Baud Rate: 115200
    blob.push(0); // Parity: None
    blob.push(1); // Stop Bits: 1
    blob.push(0); // Flow Control: None (`pl011.rs` does not drive CTS)
    blob.push(0); // Terminal Type: VT100
    blob.push(0); // Language / Reserved
    blob.extend_from_slice(&0xFFFFu16.to_le_bytes()); // PCI Device ID (non-PCI)
    blob.extend_from_slice(&0xFFFFu16.to_le_bytes()); // PCI Vendor ID (non-PCI)
    blob.push(0); // PCI Bus
    blob.push(0); // PCI Device
    blob.push(0); // PCI Function
    blob.extend_from_slice(&0u32.to_le_bytes()); // PCI Flags
    blob.push(0); // PCI Segment
    blob.extend_from_slice(&0u32.to_le_bytes()); // Reserved (rev 2)

    debug_assert_eq!(blob.len() - start as usize, SPCR_REV2_LEN);
    end_table(blob, linker, start);
    start
}

fn append_dbg2(blob: &mut Vec<u8>, linker: &mut BiosLinker) -> u32 {
    const NAMESPACE: &[u8] = b"COM0\0";
    const DEV_INFO_OFFSET: u32 = 44;
    const BAR_OFFSET: u16 = 22;
    const ADDR_SIZE_OFFSET: u16 = BAR_OFFSET + 12;
    const NS_OFFSET: u16 = ADDR_SIZE_OFFSET + 4;
    const DEV_INFO_LEN: u16 = NS_OFFSET + NAMESPACE.len() as u16;

    let start = begin_table(blob, b"DBG2", 0);
    blob.extend_from_slice(&DEV_INFO_OFFSET.to_le_bytes());
    blob.extend_from_slice(&1u32.to_le_bytes()); // NumberDbgDeviceInfo

    // Debug Device Information structure (43 bytes).
    let info_start = blob.len();
    blob.push(0); // Revision
    blob.extend_from_slice(&DEV_INFO_LEN.to_le_bytes());
    blob.push(1); // NumberofGenericAddressRegisters
    blob.extend_from_slice(&(NAMESPACE.len() as u16).to_le_bytes());
    blob.extend_from_slice(&NS_OFFSET.to_le_bytes());
    blob.extend_from_slice(&0u16.to_le_bytes()); // OemDataLength
    blob.extend_from_slice(&0u16.to_le_bytes()); // OemDataOffset
    blob.extend_from_slice(&DBG2_PORT_TYPE_SERIAL.to_le_bytes());
    blob.extend_from_slice(&DBG2_PORT_SUBTYPE_PL011.to_le_bytes());
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&BAR_OFFSET.to_le_bytes());
    blob.extend_from_slice(&ADDR_SIZE_OFFSET.to_le_bytes());
    push_gas(blob, GAS_SYSTEM_MEMORY, 32, 0, GAS_ACCESS_DWORD, PL011_BASE);
    blob.extend_from_slice(&(PL011_SIZE as u32).to_le_bytes());
    blob.extend_from_slice(NAMESPACE);
    debug_assert_eq!(blob.len() - info_start, usize::from(DEV_INFO_LEN));

    debug_assert_eq!(blob.len() - start as usize, DBG2_PL011_LEN);
    end_table(blob, linker, start);
    start
}

fn append_tpm2(blob: &mut Vec<u8>, linker: &mut BiosLinker) -> u32 {
    let start = begin_table(blob, b"TPM2", 4);

    blob.extend_from_slice(&TPM2_PLATFORM_CLASS_CLIENT.to_le_bytes());
    blob.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    blob.extend_from_slice(&TPM_CRB_CTRL_AREA_IPA.to_le_bytes()); // Control Area Address
    blob.extend_from_slice(&TPM2_START_METHOD_CRB.to_le_bytes()); // Start Method = 7 (CRB)

    debug_assert_eq!(blob.len() - start as usize, TPM2_REV4_LEN);
    end_table(blob, linker, start);
    start
}

fn append_xsdt(blob: &mut Vec<u8>, linker: &mut BiosLinker, table_offsets: &[u32]) -> u32 {
    let start = begin_table(blob, b"XSDT", 1);
    for &tbl_off in table_offsets {
        let entry_off = u32::try_from(blob.len()).expect("XSDT entry offset exceeds u32");
        blob.extend_from_slice(&0u64.to_le_bytes());
        linker.add_pointer(ACPI_TABLES_FILE, blob, entry_off, 8, ACPI_TABLES_FILE, tbl_off);
    }
    end_table(blob, linker, start);
    start
}

fn build_rsdp(linker: &mut BiosLinker, xsdt_offset: u32) -> Vec<u8> {
    // Match QEMU `build_rsdp` (`hw/acpi/aml-build.c`): align 16, zone FSEG
    // (accepted alongside ZONE_HIGH by EDK2 `ArmVirtQemu` `AcpiPlatformDxe`).
    linker.allocate(ACPI_RSDP_FILE, 16, ZONE_FSEG);

    let mut rsdp = Vec::with_capacity(RSDP_V2_LEN as usize);
    rsdp.extend_from_slice(b"RSD PTR ");
    rsdp.push(0); // ACPI 1.0 Checksum (offset 8)
    rsdp.extend_from_slice(&OEM_ID);
    rsdp.push(2); // Revision 2 (ACPI 2.0+)
    rsdp.extend_from_slice(&0u32.to_le_bytes()); // RsdtAddress (unused on ARM64)
    rsdp.extend_from_slice(&RSDP_V2_LEN.to_le_bytes()); // Length = 36
    rsdp.extend_from_slice(&0u64.to_le_bytes()); // XsdtAddress (offset 24)
    rsdp.push(0); // Extended Checksum (offset 32)
    rsdp.extend_from_slice(&[0u8; 3]); // Reserved
    debug_assert_eq!(rsdp.len(), RSDP_V2_LEN as usize);

    // Order is critical: v1 checksum (0..20) and XsdtAddress pointer (24..32)
    // must complete before the extended v2 checksum (0..36) is computed.
    linker.add_checksum(ACPI_RSDP_FILE, &mut rsdp, 0, RSDP_V1_LEN, RSDP_V1_CHECKSUM_OFFSET);
    linker.add_pointer(ACPI_RSDP_FILE, &mut rsdp, RSDP_XSDT_ADDR_OFFSET, 8, ACPI_TABLES_FILE, xsdt_offset);
    linker.add_checksum(ACPI_RSDP_FILE, &mut rsdp, 0, RSDP_V2_LEN, RSDP_V2_CHECKSUM_OFFSET);

    rsdp
}

/// Build the complete set of ACPI blobs (`etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`).
pub(crate) fn build_all(cfg: &AcpiConfig) -> AcpiBlobs {
    assert!(cfg.num_cpus >= 1, "ACPI requires at least 1 CPU");
    assert!(cfg.ram_size > 0, "ACPI requires non-zero RAM size");

    let mut tables = Vec::with_capacity(8192);
    let mut linker = BiosLinker::new();
    linker.allocate(ACPI_TABLES_FILE, 64, ZONE_HIGH);

    // DSDT is referenced via FADT.X_DSDT rather than XSDT.
    let dsdt_off = append_dsdt(&mut tables, &mut linker, cfg);

    let mut xsdt_entries = Vec::with_capacity(9);
    xsdt_entries.push(append_fadt(&mut tables, &mut linker, dsdt_off, cfg));
    xsdt_entries.push(append_madt(&mut tables, &mut linker, cfg));
    xsdt_entries.push(append_pptt(&mut tables, &mut linker, cfg));
    xsdt_entries.push(append_gtdt(&mut tables, &mut linker));
    xsdt_entries.push(append_mcfg(&mut tables, &mut linker, cfg));
    if let AcpiGicMsiMode::Its { its_id, .. } = cfg.gic_msi {
        xsdt_entries.push(append_iort(&mut tables, &mut linker, its_id, cfg.ipa_layout.ipa_bits as u8));
    }
    xsdt_entries.push(append_spcr(&mut tables, &mut linker));
    xsdt_entries.push(append_dbg2(&mut tables, &mut linker));
    if cfg.tpm_enabled {
        xsdt_entries.push(append_tpm2(&mut tables, &mut linker));
    }

    let xsdt_off = append_xsdt(&mut tables, &mut linker, &xsdt_entries);
    align_blob(&mut tables, 64);

    let rsdp = build_rsdp(&mut linker, xsdt_off);
    let loader = linker.finish();

    AcpiBlobs { tables, rsdp, loader }
}
