// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The tables a guest reads about its machine.

use super::*;

const TABLES_BASE: u64 = 0x1_1234_0000;

/// Execute the firmware script at a nonzero, above-4G address. Check the
/// relocated structures independently, including pointers in the FADT.
fn link_acpi(blobs: &mut AcpiBlobs) {
    let (cmds, rem) = blobs.loader.as_chunks::<LOADER_ENTRY_SIZE>();
    assert!(rem.is_empty());
    let filename = |field: &[u8]| {
        let n = field.iter().position(|&b| b == 0).unwrap();
        String::from_utf8(field[..n].to_vec()).unwrap()
    };
    for (i, cmd) in cmds.iter().enumerate() {
        let file = filename(&cmd[4..60]);
        let (data, align, zone) = match file.as_str() {
            ACPI_TABLES_FILE => (&mut blobs.tables, 64, ZONE_HIGH),
            ACPI_RSDP_FILE => (&mut blobs.rsdp, 16, ZONE_FSEG),
            _ => panic!("unknown loader file {file}"),
        };
        let op = dword(cmd, 0);
        assert_eq!(i < 2, op == CMD_ALLOCATE);
        match op {
            CMD_ALLOCATE => assert_eq!((dword(cmd, 60), cmd[64]), (align, zone)),
            CMD_ADD_POINTER => {
                assert_eq!(filename(&cmd[60..116]), ACPI_TABLES_FILE);
                assert_eq!(cmd[120], 8);
                let pos = dword(cmd, 116) as usize;
                let absolute = TABLES_BASE + qword(data, pos);
                data[pos..pos + 8].copy_from_slice(&absolute.to_le_bytes());
            }
            CMD_ADD_CHECKSUM => {
                let pos = dword(cmd, 60) as usize;
                let start = dword(cmd, 64) as usize;
                let end = start + dword(cmd, 68) as usize;
                assert!((start..end).contains(&pos));
                assert_eq!(data[pos], 0);
                data[pos] = sum(&data[start..end]).wrapping_neg();
            }
            _ => panic!("unknown BIOS linker op {op}"),
        }
    }
}

pub(super) fn contains(bytes: &[u8], pattern: &[u8]) -> bool {
    bytes.windows(pattern.len()).any(|w| w == pattern)
}

fn check_dsdt(t: &[u8], cfg: &X86AcpiConfig) {
    assert_eq!(&t[..4], b"DSDT");
    assert_eq!(t[8], 2);
    assert!(contains(
        t,
        &aml::aml_name_decl("_S5", &aml::aml_package(&[aml::encode_int(5), vec![0], vec![0], vec![0]]))
    ));
    for name in [b"PCI0", b"ISA_", b"COM1", b"GED0", b"_EVT", b"PWRB"] {
        assert!(contains(t, name));
    }
    for id in ["PNP0A08", "PNP0A03", "PNP0501", "PNP0C0C"] {
        assert!(contains(t, &aml::aml_eisaid(id)));
    }
    assert!(contains(t, &[0x47, 1, 0xf8, 3, 0xf8, 3, 1, 8, 0x22, 16, 0]));
    assert!(contains(t, b"ACPI0013"));
    assert!(contains(t, &aml::aml_notify("\\_SB.PWRB", 0x80)));
    assert!(contains(t, &aml::aml_interrupt(true, true, false, false, &[10])));
    assert!(contains(t, &aml::aml_op_region("EREG", 0, X86_ACPI_GED_BASE, 4)));
    assert_eq!(contains(t, b"TPM0"), cfg.tpm_enabled);
    assert_eq!(contains(t, b"VMOD"), cfg.vmbus.is_some());
    assert_eq!(contains(t, b"VMBS"), cfg.vmbus.is_some());
    assert_eq!(contains(t, b"MSFT0101"), cfg.tpm_enabled);
    assert_eq!(contains(t, &aml::aml_memory32_fixed(true, 0xfed4_0000, 0x5000)), cfg.tpm_enabled);
    // tpm.sys logs a hardware error for every _DSM call of these two that finds no method.
    for uuid in ["3dddfaa6-361b-4eb4-a424-8d10089d1653", "376054ed-cc13-4675-901c-4756d7f2d45d"] {
        assert_eq!(contains(t, &aml::aml_touuid(uuid)), cfg.tpm_enabled);
    }
    assert!(contains(t, &aml::aml_word_bus_number(true, true, false, 0, 0, 255, 0, 256)));
    for (min, max) in [(0u16, 0xcf7u16), (0xd00, 0xffff)] {
        let mut io = vec![0x88, 13, 0, 1, 12, 3, 0, 0];
        io.extend(min.to_le_bytes());
        io.extend(max.to_le_bytes());
        io.extend([0, 0]);
        io.extend((max - min + 1).to_le_bytes());
        assert!(contains(t, &io));
    }
    assert!(contains(
        t,
        &aml::aml_dword_memory(
            false,
            true,
            true,
            0,
            true,
            0,
            X86_PCIE_MMIO32_BASE as u32,
            (X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE - 1) as u32,
            0,
            X86_PCIE_MMIO32_SIZE as u32,
        )
    ));
    let (base, len) = (cfg.pci_mmio64_base, cfg.pci_mmio64_size);
    assert!(contains(t, &aml::aml_qword_memory(false, true, true, 0, true, 0, base, base + len - 1, 0, len)));
    // A hard-wired route uses a zero source and puts the GSI in SourceIndex.
    let mut routes = Vec::new();
    for dev in 0..32 {
        for pin in 0..4 {
            routes.push(aml::aml_package(&[
                aml::encode_int(dev * 65536 + 65535),
                aml::encode_int(pin),
                vec![0],
                aml::encode_int(16 + ((dev + pin) & 3)),
            ]));
        }
    }
    assert!(contains(t, &aml::aml_name_decl("_PRT", &aml::aml_package(&routes))));
}

fn check_madt(t: &[u8], cpus: u32) {
    assert_eq!(dword(t, 36), 0xfee0_0000);
    assert_eq!(dword(t, 40), 1);
    let mut pos = 44;
    for id in 0..cpus {
        assert_eq!(&t[pos..pos + 8], &[0, 8, id as u8, id as u8, 1, 0, 0, 0]);
        pos += 8;
    }
    assert_eq!(&t[pos..pos + 2], &[1, 12]);
    assert_eq!(dword(t, pos + 4), 0xfec0_0000);
    assert_eq!(dword(t, pos + 8), 0);
    pos += 12;
    assert_eq!(&t[pos..pos + 10], &[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
    assert_eq!(&t[pos + 10..pos + 20], &[2, 10, 0, 9, 9, 0, 0, 0, 13, 0]);
    assert_eq!(&t[pos + 20..], &[4, 6, 255, 0, 0, 1]);
}

#[test]
fn acpi_loader_relocates_and_checksums_every_table_with_and_without_tpm_and_smm() {
    for (num_cpus, tpm_enabled, smm_enabled) in
        [(1, false, false), (5, true, false), (5, false, true), (64, true, true)]
    {
        let cfg = X86AcpiConfig {
            num_cpus,
            low_ram_size: 2 << 30,
            high_ram_size: 4 << 30,
            tpm_enabled,
            smm_enabled,
            pci_mmio64_base: 300 << 30,
            pci_mmio64_size: 512 << 30,
            vmbus: None,
        };
        let mut blobs = build_x86_acpi_tables(&cfg);
        link_acpi(&mut blobs);
        let AcpiBlobs { tables, rsdp, .. } = blobs;
        check_acpi(&tables, TABLES_BASE, &rsdp, &cfg);
    }
}

fn vmbus_acpi(irq: u8, mmio_base: u64, mmio_size: u64) -> X86AcpiConfig {
    X86AcpiConfig {
        num_cpus: 2,
        low_ram_size: 2 << 30,
        high_ram_size: 4 << 30,
        tpm_enabled: true,
        smm_enabled: true,
        pci_mmio64_base: 256 << 30,
        pci_mmio64_size: 512 << 30,
        vmbus: Some(X86VmbusAcpiConfig { irq, mmio_base, mmio_size }),
    }
}

#[test]
fn vmbus_acpi_checks_both_ends_of_the_window_and_irq() {
    for (irq, base, size) in [
        (0, 8 << 30, 4096),
        (24, 8 << 30, 4096),
        (7, 8 << 30, 0),
        (7, u64::MAX - 4095, 4096),
        (7, (2 << 30) - 1, 4096),
        (7, (8 << 30) - 1, 4096),
        (7, X86_HIGH_RAM_BASE - 1, 2),
        (7, X86_PCIE_MMIO32_BASE - 1, 2),
        (7, (256 << 30) - 1, 2),
        (7, (768 << 30) - 1, 4096),
    ] {
        assert!(vmbus_acpi(irq, base, size).validate().is_err(), "{irq} {base:#x} {size:#x}");
    }
    assert!(vmbus_acpi(1, 8 << 30, 248 << 30).validate().is_ok());
    assert!(vmbus_acpi(23, 768 << 30, 4096).validate().is_ok());
}

#[test]
fn vmbus_dsdt_contains_mmio_parent_and_interrupt_child() {
    let base = 768u64 << 30;
    let size = 16u64 << 30;
    for (irq, descriptor) in
        [(7, vec![0x22, 0x80, 0]), (15, vec![0x22, 0, 0x80]), (16, vec![0x89, 6, 0, 3, 1, 16, 0, 0, 0])]
    {
        let cfg = vmbus_acpi(irq, base, size);
        let mut blobs = build_x86_acpi_tables(&cfg);
        link_acpi(&mut blobs);
        check_acpi(&blobs.tables, TABLES_BASE, &blobs.rsdp, &cfg);
        let dsdt = &blobs.tables[..dword(&blobs.tables, 4) as usize];
        let mut crs = vec![0x8a, 43, 0, 0, 0x0c, 1];
        for field in [0, base, base + size - 1, 0, size] {
            crs.extend(field.to_le_bytes());
        }
        let mut remaining = dsdt;
        for pattern in [
            &b"VMOD"[..],
            b"_HID\x0dACPI0004\0",
            b"_UID\0",
            &crs,
            b"VMBS",
            b"_HID\x0dVMBus\0",
            b"_CID\x0dVMBUS\0",
            &descriptor,
        ] {
            let offset = remaining.windows(pattern.len()).position(|w| w == pattern).unwrap();
            remaining = &remaining[offset + pattern.len()..];
        }

        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("dsdt.aml"), dsdt).unwrap();
        let result =
            std::process::Command::new("iasl").current_dir(tmp.path()).args(["-d", "dsdt.aml"]).output();
        if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            continue;
        }
        let output = result.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let asl = fs::read_to_string(tmp.path().join("dsdt.dsl")).unwrap();
        assert!(asl.contains("Device (VMOD)") && asl.contains("Device (VMBS)"));
        assert!(asl.contains("QWordMemory (ResourceProducer"));
    }
}

pub(super) fn check_acpi(tables: &[u8], base: u64, rsdp: &[u8], cfg: &X86AcpiConfig) {
    let table = |gpa: u64| {
        let start = (gpa - base) as usize;
        let t = &tables[start..start + dword(tables, start + 4) as usize];
        assert_eq!(sum(t), 0, "bad checksum on {:?}", &t[..4]);
        t
    };
    assert_eq!(&rsdp[..8], b"RSD PTR ");
    assert_eq!(rsdp[15], 2);
    assert_eq!(dword(rsdp, 20), 36);
    assert_eq!((sum(&rsdp[..20]), sum(rsdp)), (0, 0));
    let xsdt = table(qword(rsdp, 24));
    assert_eq!(&xsdt[..4], b"XSDT");
    let (refs, rem) = xsdt[36..].as_chunks::<8>();
    assert!(rem.is_empty());
    assert_eq!(refs.len(), if cfg.tpm_enabled { 4 } else { 3 });
    let roots: BTreeMap<_, _> = refs
        .iter()
        .map(|addr| {
            let t = table(u64::from_le_bytes(*addr));
            (&t[..4], t)
        })
        .collect();

    let fadt = roots[&b"FACP"[..]];
    assert_eq!((fadt.len(), fadt[8], fadt[131]), (276, 6, 3));
    assert_eq!(&fadt[46..48], &[9, 0]);
    let smi = if cfg.smm_enabled { (0xb2, 0xf1, 0xf0) } else { (0, 0, 0) };
    assert_eq!((dword(fadt, 48), fadt[52], fadt[53]), smi);
    assert_eq!([56, 64, 76].map(|i| dword(fadt, i)), [0x600, 0x604, 0x608]);
    assert_eq!(&fadt[88..92], &[4, 2, 0, 4]);
    assert_eq!(&fadt[109..111], &[5, 0]);
    assert_eq!(dword(fadt, 112), 0x475);
    assert_eq!(&fadt[116..120], &[1, 8, 0, 1]);
    assert_eq!((qword(fadt, 120), fadt[128]), (0xcf9, 6));
    assert_eq!([152, 176, 212].map(|i| qword(fadt, i)), [0x600, 0x604, 0x608]);
    let facs = (qword(fadt, 132) - base) as usize;
    assert_eq!(facs % 64, 0);
    assert_eq!(&tables[facs..facs + 4], b"FACS");
    check_dsdt(table(qword(fadt, 140)), cfg);
    check_madt(roots[&b"APIC"[..]], cfg.num_cpus);
    let mcfg = roots[&b"MCFG"[..]];
    assert_eq!(mcfg.len(), 60);
    assert_eq!(qword(mcfg, 44), X86_PCIE_ECAM_BASE);
    assert_eq!(&mcfg[52..56], &[0, 0, 0, 255]);
    assert_eq!(roots.contains_key(&b"TPM2"[..]), cfg.tpm_enabled);
    if cfg.tpm_enabled {
        let tpm = roots[&b"TPM2"[..]];
        assert_eq!(tpm.len(), 76);
        assert_eq!(&tpm[52..], &[0; 24]);
        assert_eq!(qword(tpm, 40), 0xfed4_0040);
        assert_eq!(dword(tpm, 48), 7);
    }
}

pub(super) fn e820_records(data: &[u8]) -> Vec<(u64, u64, u32)> {
    let (records, rem) = data.as_chunks::<20>();
    assert!(rem.is_empty());
    records.iter().map(|r| (qword(r, 0), qword(r, 8), dword(r, 16))).collect()
}

#[test]
fn ovmf_e820_is_packed_and_skips_empty_high_memory() {
    assert_eq!(
        e820_records(&build_fw_cfg_e820(0x8000_0000, 0x1_8000_0000)),
        [(0, 0x8000_0000, 1), (0x1_0000_0000, 0x1_8000_0000, 1)]
    );
    assert_eq!(e820_records(&build_fw_cfg_e820(128 << 20, 0)), [(0, 128 << 20, 1)]);
}
