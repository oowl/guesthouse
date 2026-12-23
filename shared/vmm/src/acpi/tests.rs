// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod aml_parser;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use aml_parser::{AmlCursor, ParsedAmlSummary, ParsedField};

use super::*;
use crate::acpi::loader::{
    CMD_ADD_CHECKSUM, CMD_ADD_POINTER, CMD_ALLOCATE, FILE_PATH_MAX, LOADER_ENTRY_SIZE, ZONE_FSEG, ZONE_HIGH,
};
use crate::devices::FwCfg;
use crate::devices::fw_cfg::FW_CFG_FILE_DIR;
use crate::layout::{
    ACPI_GED_BASE, GICD_BASE, GICM_BASE, GICR_BASE, GICR_SIZE, INTID_ACPI_GED, INTID_PCIE_INTA, INTID_PL011,
    INTID_PMU, INTID_TIMER_NS_EL1, INTID_TIMER_NS_EL2, INTID_TIMER_S_EL1, INTID_TIMER_VIRT, IpaLayout,
    MSI_INTID_BASE, MSI_INTID_COUNT, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, PCIE_MMIO64_BASE, PCIE_MMIO64_SIZE,
    PL011_BASE, PL011_SIZE, RAM_BASE, TPM_CRB_BASE, TPM_CRB_CTRL_AREA_IPA, TPM_CRB_SIZE, host_page_size,
};
use crate::mem::GuestMemory;
use crate::traits::MmioDevice;

fn acpi_sum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

fn read_c_str(buf: &[u8]) -> &str {
    let nul = buf.iter().position(|&b| b == 0).expect("missing NUL terminator in loader path");
    std::str::from_utf8(&buf[..nul]).expect("non-UTF8 loader path")
}

struct AllocatedBlob {
    gpa: u64,
    data: Vec<u8>,
    checksummed_ranges: Vec<(usize, usize)>,
}

/// Synthetic EDK2 `AcpiPlatformDxe` `bios-linker-loader` interpreter.
///
/// Allocates each `fw_cfg` blob at distinct non-zero 64-bit GPAs (including >4 GiB
/// high memory for `etc/acpi/tables`), enforces every QEMU/EDK2 protocol invariant,
/// executes every `ALLOCATE`, `ADD_POINTER`, and `ADD_CHECKSUM` command, and returns
/// the patched guest memory blobs.
fn execute_linker_loader(blobs: &AcpiBlobs) -> BTreeMap<String, AllocatedBlob> {
    let mut fw_files: BTreeMap<&str, &[u8]> = BTreeMap::new();
    fw_files.insert(ACPI_TABLES_FILE, &blobs.tables);
    fw_files.insert(ACPI_RSDP_FILE, &blobs.rsdp);

    let (entries, rem) = blobs.loader.as_chunks::<LOADER_ENTRY_SIZE>();
    assert!(rem.is_empty(), "loader length {} not a multiple of 128", blobs.loader.len());
    assert!(!entries.is_empty(), "empty loader");

    let mut allocated: BTreeMap<String, AllocatedBlob> = BTreeMap::new();
    let mut saw_non_allocate = false;
    // Synthetic non-zero 64-bit base GPAs to verify full 64-bit pointer patching.
    let mut next_high_gpa: u64 = 0x1_2345_0000;
    let mut next_fseg_gpa: u64 = 0x0_7F80_0000;

    for (idx, entry) in entries.iter().enumerate() {
        let cmd = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        match cmd {
            CMD_ALLOCATE => {
                assert!(!saw_non_allocate, "ALLOCATE at index {idx} appeared after non-ALLOCATE command");
                let file = read_c_str(&entry[4..4 + FILE_PATH_MAX]).to_owned();
                let align = u32::from_le_bytes(entry[60..64].try_into().unwrap());
                let zone = entry[64];
                assert!(align.is_power_of_two(), "align {align} not power of two");
                assert!(zone == ZONE_HIGH || zone == ZONE_FSEG, "invalid zone {zone}");
                assert!(!allocated.contains_key(&file), "duplicate ALLOCATE for {file}");

                let src = *fw_files
                    .get(file.as_str())
                    .unwrap_or_else(|| panic!("ALLOCATE references unknown fw_cfg file {file}"));
                let cursor = if zone == ZONE_FSEG { &mut next_fseg_gpa } else { &mut next_high_gpa };
                let align64 = u64::from(align);
                let gpa = cursor.next_multiple_of(align64);
                *cursor = (gpa + src.len() as u64).next_multiple_of(0x1000);

                allocated
                    .insert(file, AllocatedBlob { gpa, data: src.to_vec(), checksummed_ranges: Vec::new() });
            }
            CMD_ADD_POINTER => {
                saw_non_allocate = true;
                let dest_file = read_c_str(&entry[4..60]);
                let src_file = read_c_str(&entry[60..116]);
                let offset = u32::from_le_bytes(entry[116..120].try_into().unwrap()) as usize;
                let size = usize::from(entry[120]);
                assert!(matches!(size, 1 | 2 | 4 | 8), "invalid ADD_POINTER size {size}");

                let src_gpa = allocated
                    .get(src_file)
                    .unwrap_or_else(|| panic!("ADD_POINTER unknown src {src_file}"))
                    .gpa;
                let src_len = allocated[src_file].data.len();

                let dest = allocated
                    .get_mut(dest_file)
                    .unwrap_or_else(|| panic!("ADD_POINTER unknown dest {dest_file}"));
                assert!(offset + size <= dest.data.len(), "ADD_POINTER out of bounds");

                // Verify no prior ADD_CHECKSUM already finalized this byte range.
                for &(cs_start, cs_end) in &dest.checksummed_ranges {
                    assert!(
                        offset + size <= cs_start || offset >= cs_end,
                        "ADD_POINTER at {dest_file}+{offset}..+{} occurred AFTER ADD_CHECKSUM {cs_start}..{cs_end}",
                        size
                    );
                }

                let mut raw = [0u8; 8];
                raw[..size].copy_from_slice(&dest.data[offset..offset + size]);
                let rel_offset = u64::from_le_bytes(raw);
                assert!(
                    (rel_offset as usize) < src_len,
                    "ADD_POINTER relative offset {rel_offset} >= src len {src_len}"
                );
                let patched = src_gpa.checked_add(rel_offset).expect("pointer overflow");
                let patched_bytes = patched.to_le_bytes();
                dest.data[offset..offset + size].copy_from_slice(&patched_bytes[..size]);
            }
            CMD_ADD_CHECKSUM => {
                saw_non_allocate = true;
                let file = read_c_str(&entry[4..60]);
                let csum_off = u32::from_le_bytes(entry[60..64].try_into().unwrap()) as usize;
                let start = u32::from_le_bytes(entry[64..68].try_into().unwrap()) as usize;
                let length = u32::from_le_bytes(entry[68..72].try_into().unwrap()) as usize;

                let target =
                    allocated.get_mut(file).unwrap_or_else(|| panic!("ADD_CHECKSUM unknown file {file}"));
                let end = start + length;
                assert!(end <= target.data.len(), "ADD_CHECKSUM range out of bounds");
                assert!(csum_off >= start && csum_off < end, "checksum offset outside range");

                let sum = acpi_sum(&target.data[start..end]);
                target.data[csum_off] = target.data[csum_off].wrapping_sub(sum);
                assert_eq!(acpi_sum(&target.data[start..end]), 0);
                target.checksummed_ranges.push((start, end));
            }
            other => panic!("unexpected linker command {other} at entry {idx}"),
        }
    }

    allocated
}

fn verify_full_acpi_image(cfg: &AcpiConfig) {
    let blobs = build_acpi_tables(cfg);
    let allocated = execute_linker_loader(&blobs);

    let rsdp_blob = &allocated[ACPI_RSDP_FILE];
    let tables_blob = &allocated[ACPI_TABLES_FILE];
    let rsdp = &rsdp_blob.data;
    let tables = &tables_blob.data;

    // 1. Validate RSDP v1 and v2 checksums, signature, revision, and XsdtAddress.
    assert_eq!(rsdp.len(), 36);
    assert_eq!(&rsdp[0..8], b"RSD PTR ");
    assert_eq!(rsdp[15], 2);
    assert_eq!(u32::from_le_bytes(rsdp[16..20].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(rsdp[20..24].try_into().unwrap()), 36);
    assert_eq!(acpi_sum(&rsdp[0..20]), 0, "RSDP v1 checksum failed");
    assert_eq!(acpi_sum(&rsdp[0..36]), 0, "RSDP v2 extended checksum failed");

    let xsdt_gpa = u64::from_le_bytes(rsdp[24..32].try_into().unwrap());
    assert!(xsdt_gpa >= tables_blob.gpa);
    let xsdt_off = (xsdt_gpa - tables_blob.gpa) as usize;
    assert_eq!(xsdt_off % 8, 0, "XSDT not 8-byte aligned");

    // 2. Validate XSDT header, checksum, and every referenced table.
    let xsdt_len = u32::from_le_bytes(tables[xsdt_off + 4..xsdt_off + 8].try_into().unwrap()) as usize;
    let xsdt = &tables[xsdt_off..xsdt_off + xsdt_len];
    assert_eq!(&xsdt[0..4], b"XSDT");
    assert_eq!(xsdt[8], 1);
    assert_eq!(acpi_sum(xsdt), 0, "XSDT checksum failed");
    assert_eq!((xsdt_len - 36) % 8, 0);

    let mut by_sig: BTreeMap<[u8; 4], &[u8]> = BTreeMap::new();
    let (xsdt_ptrs, xsdt_rem) = xsdt[36..].as_chunks::<8>();
    assert!(xsdt_rem.is_empty());
    for &chunk in xsdt_ptrs {
        let tbl_gpa = u64::from_le_bytes(chunk);
        let tbl_off = (tbl_gpa - tables_blob.gpa) as usize;
        assert_eq!(tbl_off % 8, 0, "table at offset {tbl_off} not 8-byte aligned");
        let sig: [u8; 4] = tables[tbl_off..tbl_off + 4].try_into().unwrap();
        let len = u32::from_le_bytes(tables[tbl_off + 4..tbl_off + 8].try_into().unwrap()) as usize;
        assert!(len >= 36 && tbl_off + len <= tables.len());
        let slice = &tables[tbl_off..tbl_off + len];
        assert_eq!(acpi_sum(slice), 0, "checksum failed for {:?}", std::str::from_utf8(&sig));
        assert!(by_sig.insert(sig, slice).is_none(), "duplicate table {sig:?}");
    }

    let mut expected_sigs: BTreeSet<[u8; 4]> =
        [*b"FACP", *b"APIC", *b"PPTT", *b"GTDT", *b"MCFG", *b"SPCR", *b"DBG2"].into();
    if cfg.tpm_enabled {
        expected_sigs.insert(*b"TPM2");
    }
    assert_eq!(by_sig.keys().copied().collect::<BTreeSet<_>>(), expected_sigs);

    // 3. Validate FADT (`FACP`) rev 6 and `X_DSDT` -> `DSDT`.
    let fadt = by_sig[b"FACP"];
    assert_eq!(fadt.len(), 276);
    assert_eq!(fadt[8], 6); // Revision 6
    assert_eq!(u32::from_le_bytes(fadt[112..116].try_into().unwrap()), 1 << 20); // HW_REDUCED_ACPI
    assert_eq!(u16::from_le_bytes(fadt[129..131].try_into().unwrap()), 0x0003); // PSCI | HVC
    assert_eq!(fadt[131], 4); // Minor rev 4 (ACPI 6.4)
    assert_eq!(&fadt[268..276], b"GTHOUSE\0");

    let dsdt_gpa = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
    let dsdt_off = (dsdt_gpa - tables_blob.gpa) as usize;
    assert_eq!(dsdt_off % 8, 0, "DSDT not 8-byte aligned");
    let dsdt_len = u32::from_le_bytes(tables[dsdt_off + 4..dsdt_off + 8].try_into().unwrap()) as usize;
    let dsdt = &tables[dsdt_off..dsdt_off + dsdt_len];
    assert_eq!(&dsdt[0..4], b"DSDT");
    assert_eq!(dsdt[8], 2);
    assert_eq!(acpi_sum(dsdt), 0, "DSDT checksum failed");

    // 4. Parse DSDT AML completely with zero leftover bytes and verify all devices.
    let aml_body = &dsdt[36..];
    let mut cursor = AmlCursor::new(aml_body);
    let mut aml = ParsedAmlSummary::default();
    cursor.parse_block(aml_body.len(), "", &mut aml);
    assert_eq!(cursor.remaining(), 0, "leftover AML bytes");

    for cpu in 0..cfg.num_cpus {
        let p = format!("\\_SB_.C{cpu:03X}");
        assert!(aml.devices.contains(&p), "missing CPU device {p}");
        assert_eq!(aml.string_names[&format!("{p}._HID")], "ACPI0007");
        assert_eq!(aml.int_names[&format!("{p}._UID")], u64::from(cpu));
        assert_eq!(aml.int_names[&format!("{p}._STA")], 0x0F);
    }

    // COM0 (PL011 UART)
    assert_eq!(aml.string_names["\\_SB_.COM0._HID"], "ARMH0011");
    assert_eq!(aml.int_names["\\_SB_.COM0._UID"], 0);
    let com_crs = &aml.resource_templates["\\_SB_.COM0._CRS"];
    assert_eq!(com_crs[0], 0x86);
    assert_eq!(u32::from_le_bytes(com_crs[4..8].try_into().unwrap()), PL011_BASE as u32);
    assert_eq!(u32::from_le_bytes(com_crs[8..12].try_into().unwrap()), PL011_SIZE as u32);
    assert_eq!(com_crs[12], 0x89);
    assert_eq!(com_crs[15], 0x01); // Consumer | Level | ActiveHigh | Exclusive
    assert_eq!(u32::from_le_bytes(com_crs[17..21].try_into().unwrap()), INTID_PL011);

    // PWRB + GED0
    assert_eq!(aml.string_names["\\_SB_.PWRB._HID"], "PNP0C0C");
    assert_eq!(aml.int_names["\\_SB_.PWRB._STA"], 0x0F);
    assert_eq!(aml.string_names["\\_SB_.GED0._HID"], "ACPI0013");
    let ged_crs = &aml.resource_templates["\\_SB_.GED0._CRS"];
    // GED0._CRS must contain only the Extended Interrupt descriptor (no Memory32Fixed).
    assert_eq!(ged_crs[0], 0x89);
    assert_eq!(ged_crs[3], 0x03); // Consumer | Edge | ActiveHigh | Exclusive
    assert_eq!(u32::from_le_bytes(ged_crs[5..9].try_into().unwrap()), INTID_ACPI_GED);
    assert!(aml.op_regions.contains(&("\\_SB_.GED0.EREG".to_owned(), 0, ACPI_GED_BASE, 4)));
    assert!(aml.fields.contains(&ParsedField {
        region: "\\_SB_.GED0.EREG".to_owned(),
        flags: 0x43,
        entries: vec![("ESEL".to_owned(), 32)],
    }));
    assert!(aml.methods.contains(&("\\_SB_.GED0._EVT".to_owned(), 0x09)));
    assert!(aml.notifies.contains(&("\\_SB_.PWRB".to_owned(), 0x80)));

    // Optional TPM0
    if cfg.tpm_enabled {
        assert_eq!(aml.string_names["\\_SB_.TPM0._HID"], "MSFT0101");
        assert_eq!(aml.string_names["\\_SB_.TPM0._CID"], "MSFT0101");
        let expected_tpm_str: Vec<u8> =
            "TPM 2.0 Device\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(aml.buffer_names["\\_SB_.TPM0._STR"], expected_tpm_str);
        assert_eq!(aml.int_names["\\_SB_.TPM0._UID"], 1);
        assert_eq!(aml.int_names["\\_SB_.TPM0._STA"], 0x0F);
        let tpm_crs = &aml.resource_templates["\\_SB_.TPM0._CRS"];
        assert_eq!(u32::from_le_bytes(tpm_crs[4..8].try_into().unwrap()), TPM_CRB_BASE as u32);
        assert_eq!(u32::from_le_bytes(tpm_crs[8..12].try_into().unwrap()), TPM_CRB_SIZE as u32);
    } else {
        assert!(!aml.devices.iter().any(|d| d.ends_with("TPM0")));
    }

    // PCI0 + L000..L003 + RES0
    assert_eq!(aml.int_names["\\_SB_.PCI0._HID"], 0x080A_D041); // EISAID("PNP0A08")
    assert_eq!(aml.int_names["\\_SB_.PCI0._CID"], 0x030A_D041); // EISAID("PNP0A03")
    let expected_pci_str: Vec<u8> = "PCIe 0 Device\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(aml.buffer_names["\\_SB_.PCI0._STR"], expected_pci_str);
    assert_eq!(aml.int_names["\\_SB_.PCI0._SEG"], 0);
    assert_eq!(aml.int_names["\\_SB_.PCI0._BBN"], 0);
    assert_eq!(aml.int_names["\\_SB_.PCI0._UID"], 0);
    assert_eq!(aml.int_names["\\_SB_.PCI0._CCA"], 1);
    assert!(aml.methods.contains(&("\\_SB_.PCI0._OSC".to_owned(), 4)));
    assert!(aml.methods.contains(&("\\_SB_.PCI0._CBA".to_owned(), 0)));
    assert_eq!(aml.method_returns["\\_SB_.PCI0._CBA"], cfg.ipa_layout.pcie_ecam_base);
    assert_eq!(aml.string_names["\\_SB_.PCI0.RES0._HID"], "PNP0C02");

    // Verify PCI0._CRS windows: Bus 0..255, MMIO32, MMIO64.
    let pci_crs = &aml.resource_templates["\\_SB_.PCI0._CRS"];
    assert_eq!(pci_crs[0], 0x88); // WordBusNumber (16 bytes)
    assert_eq!(u16::from_le_bytes(pci_crs[8..10].try_into().unwrap()), 0);
    assert_eq!(u16::from_le_bytes(pci_crs[10..12].try_into().unwrap()), 255);
    assert_eq!(u16::from_le_bytes(pci_crs[14..16].try_into().unwrap()), 256);
    assert_eq!(pci_crs[16], 0x87); // DWordMemory (26 bytes)
    assert_eq!(u32::from_le_bytes(pci_crs[26..30].try_into().unwrap()), PCIE_MMIO32_BASE as u32);
    assert_eq!(
        u32::from_le_bytes(pci_crs[30..34].try_into().unwrap()),
        (PCIE_MMIO32_BASE + PCIE_MMIO32_SIZE - 1) as u32
    );
    assert_eq!(u32::from_le_bytes(pci_crs[38..42].try_into().unwrap()), PCIE_MMIO32_SIZE as u32);
    assert_eq!(pci_crs[42], 0x8A); // QWordMemory (46 bytes)
    assert_eq!(u64::from_le_bytes(pci_crs[56..64].try_into().unwrap()), cfg.ipa_layout.pcie_mmio64_base);
    assert_eq!(
        u64::from_le_bytes(pci_crs[64..72].try_into().unwrap()),
        cfg.ipa_layout.pcie_mmio64_base + cfg.ipa_layout.pcie_mmio64_size - 1
    );
    assert_eq!(u64::from_le_bytes(pci_crs[80..88].try_into().unwrap()), cfg.ipa_layout.pcie_mmio64_size);

    // Verify RES0._CRS covers ECAM.
    let res0_crs = &aml.resource_templates["\\_SB_.PCI0.RES0._CRS"];
    assert_eq!(res0_crs[0], 0x8A);
    assert_eq!(u64::from_le_bytes(res0_crs[14..22].try_into().unwrap()), cfg.ipa_layout.pcie_ecam_base);
    assert_eq!(u64::from_le_bytes(res0_crs[38..46].try_into().unwrap()), cfg.ipa_layout.pcie_ecam_size);

    // Verify _PRT 32x4 swizzling -> L000..L003 -> GSIs 36..=39 (Level, ActiveHigh).
    assert_eq!(aml.prt_entries.len(), 32 * 4);
    for slot in 0..32u64 {
        for pin in 0..4u64 {
            let (addr, p, ref src, idx) = aml.prt_entries[(slot * 4 + pin) as usize];
            assert_eq!(addr, (slot << 16) | 0xFFFF);
            assert_eq!(p, pin);
            assert_eq!(src, &format!("L00{:X}", (slot + pin) % 4));
            assert_eq!(idx, 0);
        }
    }
    for i in 0..4u32 {
        let crs = &aml.resource_templates[&format!("\\_SB_.L00{i:X}._CRS")];
        assert_eq!(crs[0], 0x89);
        assert_eq!(crs[3], 0x01); // Consumer | Level | ActiveHigh | Exclusive
        assert_eq!(u32::from_le_bytes(crs[5..9].try_into().unwrap()), INTID_PCIE_INTA + i);
    }

    // 5. Validate MADT (`APIC`) rev 5.
    let madt = by_sig[b"APIC"];
    assert_eq!(madt[8], 5);
    let mut pos = 44;
    let mut gicc_uids = Vec::new();
    let mut saw_gicd = false;
    let mut saw_gicr = false;
    let mut saw_gicm = false;
    while pos < madt.len() {
        let sub_type = madt[pos];
        let sub_len = usize::from(madt[pos + 1]);
        let sub = &madt[pos..pos + sub_len];
        match sub_type {
            0x0B => {
                assert_eq!(sub_len, 80);
                let uid = u32::from_le_bytes(sub[8..12].try_into().unwrap());
                let flags = u32::from_le_bytes(sub[12..16].try_into().unwrap());
                let pmu = u32::from_le_bytes(sub[20..24].try_into().unwrap());
                let maint = u32::from_le_bytes(sub[56..60].try_into().unwrap());
                let gicr_base = u64::from_le_bytes(sub[60..68].try_into().unwrap());
                let mpidr = u64::from_le_bytes(sub[68..76].try_into().unwrap());
                assert_eq!(flags, 1);
                assert_eq!(pmu, INTID_PMU);
                assert_eq!(maint, 0);
                assert_eq!(gicr_base, 0);
                assert_eq!(mpidr, u64::from(uid));
                gicc_uids.push(uid);
            }
            0x0C => {
                assert_eq!(sub_len, 24);
                assert_eq!(u64::from_le_bytes(sub[8..16].try_into().unwrap()), GICD_BASE);
                assert_eq!(sub[20], 3);
                saw_gicd = true;
            }
            0x0D => {
                assert_eq!(sub_len, 24);
                assert_eq!(u32::from_le_bytes(sub[4..8].try_into().unwrap()), 0);
                assert_eq!(u64::from_le_bytes(sub[8..16].try_into().unwrap()), GICM_BASE);
                assert_eq!(u32::from_le_bytes(sub[16..20].try_into().unwrap()), 1);
                assert_eq!(u16::from_le_bytes(sub[20..22].try_into().unwrap()), MSI_INTID_COUNT as u16);
                assert_eq!(u16::from_le_bytes(sub[22..24].try_into().unwrap()), MSI_INTID_BASE as u16);
                saw_gicm = true;
            }
            0x0E => {
                assert_eq!(sub_len, 16);
                assert_eq!(u64::from_le_bytes(sub[4..12].try_into().unwrap()), GICR_BASE);
                assert_eq!(u32::from_le_bytes(sub[12..16].try_into().unwrap()), GICR_SIZE as u32);
                saw_gicr = true;
            }
            other => panic!("unexpected MADT subtable type 0x{other:02x}"),
        }
        pos += sub_len;
    }
    assert_eq!(pos, madt.len());
    assert_eq!(gicc_uids, (0..cfg.num_cpus).collect::<Vec<_>>());
    assert!(saw_gicd && saw_gicr && saw_gicm);

    // 6. Validate GTDT rev 3.
    let gtdt = by_sig[b"GTDT"];
    assert_eq!(gtdt.len(), 104);
    assert_eq!(gtdt[8], 3);
    assert_eq!(u64::from_le_bytes(gtdt[36..44].try_into().unwrap()), u64::MAX);
    assert_eq!(u32::from_le_bytes(gtdt[48..52].try_into().unwrap()), INTID_TIMER_S_EL1);
    assert_eq!(u32::from_le_bytes(gtdt[52..56].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(gtdt[56..60].try_into().unwrap()), INTID_TIMER_NS_EL1);
    assert_eq!(u32::from_le_bytes(gtdt[60..64].try_into().unwrap()), 1 << 2);
    assert_eq!(u32::from_le_bytes(gtdt[64..68].try_into().unwrap()), INTID_TIMER_VIRT);
    assert_eq!(u32::from_le_bytes(gtdt[68..72].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(gtdt[72..76].try_into().unwrap()), INTID_TIMER_NS_EL2);
    assert_eq!(u32::from_le_bytes(gtdt[76..80].try_into().unwrap()), 0);
    assert_eq!(u64::from_le_bytes(gtdt[80..88].try_into().unwrap()), u64::MAX);

    // 7. Validate MCFG rev 1.
    let mcfg = by_sig[b"MCFG"];
    assert_eq!(mcfg.len(), 60);
    assert_eq!(mcfg[8], 1);
    assert_eq!(u64::from_le_bytes(mcfg[44..52].try_into().unwrap()), cfg.ipa_layout.pcie_ecam_base);
    assert_eq!(u16::from_le_bytes(mcfg[52..54].try_into().unwrap()), 0);
    assert_eq!(mcfg[54], 0);
    assert_eq!(mcfg[55], 255);

    // 8. Validate PPTT rev 2 (1 shared L2, 1 package, num_cpus cores each with private L1D & L1I).
    let pptt = by_sig[b"PPTT"];
    assert_eq!(pptt[8], 2);
    let mut ppos = 36;
    let mut cache_offsets = BTreeSet::new();
    let mut pkg_offset = None;
    let mut leaf_cpus = Vec::new();
    let mut l1_refs = BTreeSet::new();
    while ppos < pptt.len() {
        let ntype = pptt[ppos];
        let nlen = usize::from(pptt[ppos + 1]);
        let node = &pptt[ppos..ppos + nlen];
        match ntype {
            1 => {
                assert_eq!(nlen, 24);
                let size = u32::from_le_bytes(node[12..16].try_into().unwrap());
                let sets = u32::from_le_bytes(node[16..20].try_into().unwrap());
                let assoc = u32::from(node[20]);
                let line = u32::from(u16::from_le_bytes(node[22..24].try_into().unwrap()));
                assert_eq!(size, sets * assoc * line, "PPTT cache geometry mismatch");
                cache_offsets.insert(ppos as u32);
            }
            0 => {
                let flags = u32::from_le_bytes(node[4..8].try_into().unwrap());
                let parent = u32::from_le_bytes(node[8..12].try_into().unwrap());
                let proc_id = u32::from_le_bytes(node[12..16].try_into().unwrap());
                let priv_cnt = u32::from_le_bytes(node[16..20].try_into().unwrap()) as usize;
                assert_eq!(nlen, 20 + priv_cnt * 4);
                if (flags & 1) != 0 {
                    assert_eq!(parent, 0);
                    assert_eq!(priv_cnt, 1);
                    let l2 = u32::from_le_bytes(node[20..24].try_into().unwrap());
                    assert!(cache_offsets.contains(&l2));
                    pkg_offset = Some(ppos as u32);
                } else {
                    assert_eq!(flags, (1 << 1) | (1 << 3) | (1 << 4));
                    assert_eq!(Some(parent), pkg_offset);
                    assert_eq!(priv_cnt, 2);
                    let r0 = u32::from_le_bytes(node[20..24].try_into().unwrap());
                    let r1 = u32::from_le_bytes(node[24..28].try_into().unwrap());
                    assert!(cache_offsets.contains(&r0) && cache_offsets.contains(&r1));
                    // Private L1D & L1I must be unique per core.
                    assert!(l1_refs.insert(r0) && l1_refs.insert(r1));
                    leaf_cpus.push(proc_id);
                }
            }
            other => panic!("unexpected PPTT node type {other}"),
        }
        ppos += nlen;
    }
    assert_eq!(ppos, pptt.len());
    assert_eq!(leaf_cpus, (0..cfg.num_cpus).collect::<Vec<_>>());

    // 9. Validate SPCR rev 2 & DBG2 rev 0.
    let spcr = by_sig[b"SPCR"];
    assert_eq!(spcr.len(), 80);
    assert_eq!(spcr[8], 2);
    assert_eq!(spcr[36], 3); // PL011
    assert_eq!(u64::from_le_bytes(spcr[44..52].try_into().unwrap()), PL011_BASE);
    assert_eq!(spcr[52], 1 << 3); // ARM GIC
    assert_eq!(u32::from_le_bytes(spcr[54..58].try_into().unwrap()), INTID_PL011);

    let dbg2 = by_sig[b"DBG2"];
    assert_eq!(dbg2.len(), 87);
    assert_eq!(dbg2[8], 0);
    assert_eq!(u32::from_le_bytes(dbg2[36..40].try_into().unwrap()), 44);
    assert_eq!(u32::from_le_bytes(dbg2[40..44].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(dbg2[56..58].try_into().unwrap()), 0x8000);
    assert_eq!(u16::from_le_bytes(dbg2[58..60].try_into().unwrap()), 0x0003);
    assert_eq!(u64::from_le_bytes(dbg2[70..78].try_into().unwrap()), PL011_BASE);
    assert_eq!(u32::from_le_bytes(dbg2[78..82].try_into().unwrap()), PL011_SIZE as u32);
    assert_eq!(&dbg2[82..87], b"COM0\0");

    // 10. Validate optional TPM2 rev 4.
    if cfg.tpm_enabled {
        let tpm2 = by_sig[b"TPM2"];
        assert_eq!(tpm2.len(), 52);
        assert_eq!(tpm2[8], 4);
        assert_eq!(u16::from_le_bytes(tpm2[36..38].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(tpm2[40..48].try_into().unwrap()), TPM_CRB_CTRL_AREA_IPA);
        assert_eq!(u32::from_le_bytes(tpm2[48..52].try_into().unwrap()), 7);
    }
}

#[test]
fn full_linker_loader_and_aml_verification_without_tpm() {
    for num_cpus in [1, 4, 8, 16, 64] {
        verify_full_acpi_image(&AcpiConfig {
            num_cpus,
            ram_size: 4 * 1024 * 1024 * 1024,
            tpm_enabled: false,
            ipa_layout: IpaLayout::IPA40,
            ..AcpiConfig::default()
        });
    }
}

#[test]
fn full_linker_loader_and_aml_verification_with_tpm() {
    for num_cpus in [1, 4, 8] {
        verify_full_acpi_image(&AcpiConfig {
            num_cpus,
            ram_size: 8 * 1024 * 1024 * 1024,
            tpm_enabled: true,
            ipa_layout: IpaLayout::IPA40,
            ..AcpiConfig::default()
        });
    }
}

#[test]
fn install_fw_cfg_registers_all_three_acpi_files_and_dma_reads_back_identically() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 8 * host_page_size()).unwrap());
    let fw = FwCfg::new(4, mem.clone());
    let cfg = AcpiConfig {
        num_cpus: 4,
        ram_size: 4 * 1024 * 1024 * 1024,
        tpm_enabled: true,
        ipa_layout: IpaLayout::IPA40,
        ..AcpiConfig::default()
    };
    let blobs = build_acpi_tables(&cfg);
    install_fw_cfg(&fw, &blobs);

    // Perform a real fw_cfg DMA read of FW_CFG_FILE_DIR.
    let desc_gpa = RAM_BASE + 0x100;
    let dir_gpa = RAM_BASE + 0x1000;
    let dir_len = 4 + 5 * 64; // 2 default boot-wait files + 3 ACPI files
    let dma_read = |selector: u16, len: usize, dst_gpa: u64| {
        let ctrl = (u32::from(selector) << 16) | 0x08 | 0x02; // SELECT | READ
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&ctrl.to_be_bytes());
        req[4..8].copy_from_slice(&(len as u32).to_be_bytes());
        req[8..16].copy_from_slice(&dst_gpa.to_be_bytes());
        mem.write_bytes(desc_gpa, &req).unwrap();
        fw.write(0x10, 8, desc_gpa.swap_bytes());
        let mut status = [0u8; 4];
        mem.read_bytes(desc_gpa, &mut status).unwrap();
        assert_eq!(u32::from_be_bytes(status), 0, "fw_cfg DMA error");
    };

    dma_read(FW_CFG_FILE_DIR, dir_len, dir_gpa);
    let mut dir = vec![0u8; dir_len];
    mem.read_bytes(dir_gpa, &mut dir).unwrap();
    let count = u32::from_be_bytes(dir[0..4].try_into().unwrap()) as usize;
    assert_eq!(count, 5);

    let mut found: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let data_gpa = RAM_BASE + 0x4000;
    for i in 0..count {
        let entry = &dir[4 + i * 64..4 + (i + 1) * 64];
        let sz = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize;
        let sel = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let name = read_c_str(&entry[8..64]).to_owned();
        if name == ACPI_TABLES_FILE || name == ACPI_RSDP_FILE || name == ACPI_LOADER_FILE {
            dma_read(sel, sz, data_gpa);
            let mut payload = vec![0u8; sz];
            mem.read_bytes(data_gpa, &mut payload).unwrap();
            found.insert(name, payload);
        }
    }

    assert_eq!(found.len(), 3);
    assert_eq!(found[ACPI_TABLES_FILE], blobs.tables);
    assert_eq!(found[ACPI_RSDP_FILE], blobs.rsdp);
    assert_eq!(found[ACPI_LOADER_FILE], blobs.loader);

    // Execute the linker-loader directly on the DMA-fetched blobs.
    let fetched = AcpiBlobs {
        tables: found.remove(ACPI_TABLES_FILE).unwrap(),
        rsdp: found.remove(ACPI_RSDP_FILE).unwrap(),
        loader: found.remove(ACPI_LOADER_FILE).unwrap(),
    };
    let allocated = execute_linker_loader(&fetched);
    assert_eq!(acpi_sum(&allocated[ACPI_RSDP_FILE].data[0..20]), 0);
    assert_eq!(acpi_sum(&allocated[ACPI_RSDP_FILE].data[0..36]), 0);
}

#[test]
fn full_linker_loader_and_aml_verification_for_36bit_ipa() {
    verify_full_acpi_image(&AcpiConfig {
        num_cpus: 4,
        ram_size: 4 * 1024 * 1024 * 1024,
        tpm_enabled: true,
        ipa_layout: IpaLayout::IPA36,
        ..AcpiConfig::default()
    });
}

fn linked_tables(image: &BTreeMap<String, AllocatedBlob>) -> BTreeMap<[u8; 4], &[u8]> {
    let blob = &image[ACPI_TABLES_FILE];
    let table = |pointer: &[u8]| {
        let offset = (u64::from_le_bytes(pointer.try_into().unwrap()) - blob.gpa) as usize;
        assert_eq!(offset % 8, 0);
        let data = &blob.data[offset..];
        let len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(acpi_sum(&data[..len]), 0);
        &data[..len]
    };
    let xsdt = table(&image[ACPI_RSDP_FILE].data[24..32]);
    assert_eq!(&xsdt[..4], b"XSDT");
    let mut tables = BTreeMap::new();
    for ptr in xsdt[36..].chunks(8) {
        let data = table(ptr);
        let sig: [u8; 4] = data[..4].try_into().unwrap();
        assert!(tables.insert(sig, data).is_none());
    }
    let dsdt = table(&tables[b"FACP"][140..148]);
    assert_eq!(&dsdt[..4], b"DSDT");
    assert!(tables.insert(*b"DSDT", dsdt).is_none());
    tables
}

#[test]
fn madt_gicc_affinities_follow_kvm_clusters_only_for_its() {
    let its = AcpiGicMsiMode::Its { its_id: 0, base_addr: crate::layout::GIC_ITS_BASE };
    for gic_msi in [its, AcpiGicMsiMode::MsiFrame] {
        let cfg = AcpiConfig { num_cpus: 32, gic_msi, ..AcpiConfig::default() };
        let image = execute_linker_loader(&build_acpi_tables(&cfg));
        let tables = linked_tables(&image);
        let mut entries = &tables[b"APIC"][44..];
        let mut mpidrs = Vec::new();
        while !entries.is_empty() {
            let len = usize::from(entries[1]);
            assert!(len >= 2);
            let (entry, rest) = entries.split_at(len);
            if entry[0] == 0x0b {
                let uid = u32::from_le_bytes(entry[8..12].try_into().unwrap());
                assert_eq!(uid as usize, mpidrs.len());
                mpidrs.push(u64::from_le_bytes(entry[68..76].try_into().unwrap()));
            }
            entries = rest;
        }
        if gic_msi == its {
            assert!(mpidrs.into_iter().eq((0u64..16).chain(0x100..0x110)));
        } else {
            assert!(mpidrs.into_iter().eq(0u64..32));
        }
    }
}

pub(crate) fn assert_its_pci_window(cfg: &AcpiConfig, base: u64, size: u64, bits: u8) {
    let image = execute_linker_loader(&build_acpi_tables(cfg));
    let tables = linked_tables(&image);
    assert_eq!(tables[b"IORT"][104], bits);
    let body = &tables[b"DSDT"][36..];
    let mut cursor = AmlCursor::new(body);
    let mut aml = ParsedAmlSummary::default();
    cursor.parse_block(body.len(), "", &mut aml);
    assert_eq!(cursor.remaining(), 0);
    let crs = &aml.resource_templates["\\_SB_.PCI0._CRS"];
    assert_eq!(crs[42], 0x8a);
    assert_eq!(&crs[56..64], &base.to_le_bytes());
    assert_eq!(&crs[64..72], &(base + size - 1).to_le_bytes());
    assert_eq!(&crs[80..88], &size.to_le_bytes());
}

#[test]
fn pci_window_and_iort_follow_the_selected_ipa_width() {
    let gic_msi = AcpiGicMsiMode::Its { its_id: 0, base_addr: crate::layout::GIC_ITS_BASE };
    let cfg = AcpiConfig { gic_msi, ..AcpiConfig::default() };
    assert_its_pci_window(&cfg, PCIE_MMIO64_BASE, PCIE_MMIO64_SIZE, 40);
    for bits in [44, 48] {
        let base = 1u64 << 40;
        let size = (1u64 << bits) - base;
        let ipa_layout =
            IpaLayout { ipa_bits: bits, pcie_mmio64_base: base, pcie_mmio64_size: size, ..IpaLayout::IPA40 };
        let wide = AcpiConfig { ipa_layout, ..cfg.clone() };
        assert_its_pci_window(&wide, base, size, bits as u8);
    }
}

#[test]
fn pci_rejects_empty_or_wrapping_mmio64_windows() {
    for window in [(PCIE_MMIO64_BASE, 0), (u64::MAX, 2)] {
        let (pcie_mmio64_base, pcie_mmio64_size) = window;
        let ipa_layout = IpaLayout { pcie_mmio64_base, pcie_mmio64_size, ..IpaLayout::IPA40 };
        let cfg = AcpiConfig { ipa_layout, ..AcpiConfig::default() };
        assert!(std::panic::catch_unwind(|| build_acpi_tables(&cfg)).is_err());
    }
}

#[test]
fn its_replaces_msi_frame_and_maps_all_pci_requesters_to_the_madt_its() {
    let its_id = 0x1234_5678;
    for (base_addr, ipa_bits) in [(crate::layout::GIC_ITS_BASE, 40), (1 << 42, 48)] {
        let cfg = AcpiConfig {
            num_cpus: 4,
            tpm_enabled: true,
            gic_msi: AcpiGicMsiMode::Its { its_id, base_addr },
            ipa_layout: IpaLayout { ipa_bits, ..IpaLayout::IPA40 },
            ..AcpiConfig::default()
        };
        let image = execute_linker_loader(&build_acpi_tables(&cfg));
        let tables = linked_tables(&image);
        assert!(tables.contains_key(b"TPM2"));
        assert_eq!(&tables[b"FACP"][268..276], b"GTHOUSE\0");
        let mut entries = &tables[b"APIC"][44..];
        let mut count = 0;
        while !entries.is_empty() {
            let len = usize::from(entries[1]);
            assert!(len >= 2);
            let (entry, rest) = entries.split_at(len);
            assert_ne!(entry[0], 0x0d);
            if entry[0] == 0x0f {
                count += 1;
                assert_eq!(&entry[..4], &[0x0f, 20, 0, 0]);
                assert_eq!(&entry[4..8], &its_id.to_le_bytes());
                assert_eq!(&entry[8..16], &base_addr.to_le_bytes());
                assert_eq!(&entry[16..], &[0; 4]);
            }
            entries = rest;
        }
        assert_eq!(count, 1);

        let iort = tables[b"IORT"];
        let word = |i: usize| u32::from_le_bytes(iort[i..i + 4].try_into().unwrap());
        assert_eq!((iort.len(), iort[8]), (128, 5));
        assert_eq!([word(36), word(40), word(44)], [2, 48, 0]);
        assert_eq!(&iort[48..52], &[0, 24, 0, 1]);
        assert_eq!([word(52), word(56), word(60), word(64), word(68)], [0, 0, 0, 1, its_id]);
        assert_eq!(&iort[72..76], &[2, 56, 0, 3]);
        assert_eq!([word(76), word(80), word(84)], [1, 1, 36]);
        assert_eq!(&iort[88..96], &[1, 0, 0, 0, 0, 0, 0, 3]);
        assert_eq!([word(96), word(100)], [0, 0]); // ATS, segment
        assert_eq!(&iort[104..108], &[ipa_bits as u8, 0, 0, 0]);
        let mapping = 72 + word(84) as usize;
        assert_eq!(word(mapping), 0);
        assert_eq!(word(mapping + 4) + 1, 0x1_0000); // Inclusive ID count
        assert_eq!(word(mapping + 8), 0);
        assert_eq!(word(mapping + 12), 48); // Offset in IORT, independent of relocation
        assert_eq!(word(mapping + 16), 0);
    }
}

#[test]
#[should_panic(expected = "GIC ITS base must be 64 KiB aligned")]
fn its_rejects_misaligned_base() {
    build_acpi_tables(&AcpiConfig {
        gic_msi: AcpiGicMsiMode::Its { its_id: 0, base_addr: crate::layout::GIC_ITS_BASE + 4096 },
        ..AcpiConfig::default()
    });
}

#[test]
fn hyperv_fadt_and_nested_vmbus_resources_are_opt_in_and_independent_of_msi_mode() {
    let its = AcpiGicMsiMode::Its { its_id: 0, base_addr: crate::layout::GIC_ITS_BASE };
    for gic_msi in [AcpiGicMsiMode::MsiFrame, its] {
        for irq in [None, Some(21), Some(300)] {
            let hyperv = irq.map(|vmbus_gsi| Arm64HypervAcpiConfig {
                vmbus_gsi,
                mmio_base: 384 << 30,
                mmio_size: 16 << 30,
            });
            let cfg = AcpiConfig { gic_msi, hyperv, ..AcpiConfig::default() };
            let image = execute_linker_loader(&build_acpi_tables(&cfg));
            let tables = linked_tables(&image);
            assert_eq!(tables.contains_key(b"IORT"), gic_msi == its);
            let vendor = &tables[b"FACP"][268..276];
            let body = &tables[b"DSDT"][36..];
            let mut cursor = AmlCursor::new(body);
            let mut aml = ParsedAmlSummary::default();
            cursor.parse_block(body.len(), "", &mut aml);
            assert_eq!(cursor.remaining(), 0);
            let Some(hv) = hyperv else {
                assert_eq!(vendor, b"GTHOUSE\0");
                assert!(!aml.devices.iter().any(|d| d.ends_with("VMOD") || d.ends_with("VMBS")));
                continue;
            };
            assert_eq!(vendor, b"MsHyperV");
            assert_eq!(aml.string_names["\\_SB_.VMOD._HID"], "ACPI0004");
            assert_eq!(aml.int_names["\\_SB_.VMOD._UID"], 0);
            assert_eq!(aml.int_names["\\_SB_.VMOD._CCA"], 1);
            let mmio = &aml.resource_templates["\\_SB_.VMOD._CRS"];
            assert_eq!(mmio.len(), 48);
            assert_eq!(&mmio[..6], &[0x8a, 43, 0, 0, 0x0c, 1]);
            assert_eq!(&mmio[14..22], &hv.mmio_base.to_le_bytes());
            assert_eq!(&mmio[22..30], &(hv.mmio_base + hv.mmio_size - 1).to_le_bytes());
            assert_eq!(&mmio[38..46], &hv.mmio_size.to_le_bytes());
            assert_eq!(aml.string_names["\\_SB_.VMOD.VMBS._HID"], "VMBus");
            assert_eq!(aml.string_names["\\_SB_.VMOD.VMBS._CID"], "VMBUS");
            assert_eq!(aml.int_names["\\_SB_.VMOD.VMBS._UID"], 0);
            assert_eq!(aml.int_names["\\_SB_.VMOD.VMBS._STA"], 15);
            assert_eq!(aml.int_names["\\_SB_.VMOD.VMBS._CCA"], 1);
            let irq = &aml.resource_templates["\\_SB_.VMOD.VMBS._CRS"];
            assert_eq!(irq.len(), 11);
            assert_eq!(&irq[..5], &[0x89, 6, 0, 3, 1]);
            assert_eq!(&irq[5..9], &hv.vmbus_gsi.to_le_bytes());
        }
    }
}

#[test]
fn vmbus_rejects_invalid_gic_interrupts_and_empty_or_wrapping_windows() {
    for (vmbus_gsi, mmio_base, mmio_size) in [(15, 0, 1), (1020, 0, 1), (21, 0, 0), (42, u64::MAX, 2)] {
        let cfg = AcpiConfig {
            hyperv: Some(Arm64HypervAcpiConfig { vmbus_gsi, mmio_base, mmio_size }),
            ..AcpiConfig::default()
        };
        assert!(std::panic::catch_unwind(|| build_acpi_tables(&cfg)).is_err());
    }
}
