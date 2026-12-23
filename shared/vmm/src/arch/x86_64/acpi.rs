// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ACPI 6.3 for Q35. Firmware and the direct Linux loader both run
//! etc/table-loader to compute checksums after relocating the tables.

use crate::acpi::AcpiBlobs;
use crate::acpi::aml::*;
use crate::acpi::loader::{ACPI_RSDP_FILE, ACPI_TABLES_FILE, BiosLinker, ZONE_FSEG, ZONE_HIGH};
use crate::acpi::tables::{CREATOR_ID, HYPERVISOR_VENDOR_ID, OEM_ID, OEM_TABLE_ID, SDT_HEADER_LEN};

use super::layout::*;
use super::pm::S5;
use super::smm::{ACPI_DISABLE, ACPI_ENABLE, PORT_APM_CTRL};
use super::tpm_ppi::tpm_ppi_aml;

/// Optional Hyper-V VMBus ACPI (`VMOD` / `VMBS`) DSDT descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86VmbusAcpiConfig {
    pub irq: u8,
    pub mmio_base: u64,
    pub mmio_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86AcpiConfig {
    pub num_cpus: u32,
    pub low_ram_size: u64,
    pub high_ram_size: u64,
    pub tpm_enabled: bool,
    pub smm_enabled: bool,
    pub pci_mmio64_base: u64,
    pub pci_mmio64_size: u64,
    pub vmbus: Option<X86VmbusAcpiConfig>,
}

impl X86AcpiConfig {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if !(1..=256).contains(&self.num_cpus) {
            return Err("MADT needs eight-bit local APIC IDs");
        }
        if !(1..=X86_LOW_RAM_MAX).contains(&self.low_ram_size)
            || X86_HIGH_RAM_BASE.checked_add(self.high_ram_size).is_none_or(|end| end > self.pci_mmio64_base)
        {
            return Err("invalid Q35 RAM layout for ACPI");
        }
        if self.pci_mmio64_size == 0 || self.pci_mmio64_base.checked_add(self.pci_mmio64_size).is_none() {
            return Err("invalid Q35 PCI MMIO64 window for ACPI");
        }
        if let Some(bus) = &self.vmbus {
            if !(1..24).contains(&bus.irq) || bus.mmio_size == 0 {
                return Err("invalid Q35 VMBus IRQ or MMIO size");
            }
            let end = bus.mmio_base.checked_add(bus.mmio_size).ok_or("VMBus MMIO window wraps")?;
            for (base, size) in [
                (X86_LOW_RAM_BASE, self.low_ram_size),
                (X86_HIGH_RAM_BASE, self.high_ram_size),
                (X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE),
                (self.pci_mmio64_base, self.pci_mmio64_size),
            ] {
                if size != 0 && bus.mmio_base < base + size && base < end {
                    return Err("VMBus MMIO overlaps Q35 RAM or PCI MMIO");
                }
            }
        }
        Ok(())
    }
}

fn io_window(min: u16, max: u16) -> Vec<u8> {
    // Word address space, ResourceProducer, positive decode, fixed bounds,
    // type-specific flags = entire I/O range (ISA and non-ISA).
    let mut res = vec![0x88, 13, 0, 1, 0x0c, 3];
    for field in [0, min, max, 0, max - min + 1] {
        res.extend_from_slice(&field.to_le_bytes());
    }
    res
}

fn isa_bridge() -> Vec<u8> {
    let [lo, hi] = PORT_COM1_BASE.to_le_bytes();
    let com1 = aml_device(
        "COM1",
        &[
            aml_name_decl("_HID", &aml_eisaid("PNP0501")),
            aml_name_decl("_UID", &encode_int(1)),
            aml_name_decl(
                "_CRS",
                &aml_resource_template(&[
                    vec![0x47, 1, lo, hi, lo, hi, 1, 8], // IO (Decode16)
                    vec![0x22, 1 << GSI_COM1, 0],        // IRQNoFlags, edge triggered
                ]),
            ),
        ],
    );
    aml_device("ISA", &[aml_name_decl("_ADR", &encode_int(31 << 16)), com1])
}

fn pci_root(cfg: &X86AcpiConfig) -> Vec<u8> {
    let mut routes = Vec::with_capacity(128);
    for slot in 0..32 {
        for pin in 0..4 {
            let gsi = GSI_PCIE_INTA + (slot + pin) % 4;
            routes.push(aml_package(&[
                encode_int(u64::from((slot << 16) | 0xffff)),
                encode_int(u64::from(pin)),
                encode_int(0), // Direct GSI, no PCI interrupt link device
                encode_int(u64::from(gsi)),
            ]));
        }
    }
    let crs = aml_resource_template(&[
        aml_word_bus_number(true, true, false, 0, 0, 255, 0, 256),
        io_window(0, PORT_PCI_CFG_BASE - 1),
        io_window(0x0d00, 0xffff),
        aml_dword_memory(
            false,
            true,
            true,
            MEM_NON_CACHEABLE,
            true,
            0,
            X86_PCIE_MMIO32_BASE as u32,
            (X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE - 1) as u32,
            0,
            X86_PCIE_MMIO32_SIZE as u32,
        ),
        aml_qword_memory(
            false,
            true,
            true,
            MEM_NON_CACHEABLE,
            true,
            0,
            cfg.pci_mmio64_base,
            cfg.pci_mmio64_base + cfg.pci_mmio64_size - 1,
            0,
            cfg.pci_mmio64_size,
        ),
    ]);
    let ecam = aml_device(
        "RES0",
        &[
            aml_name_decl("_HID", &aml_eisaid("PNP0C02")),
            aml_name_decl(
                "_CRS",
                &aml_resource_template(&[aml_memory32_fixed(
                    true,
                    X86_PCIE_ECAM_BASE as u32,
                    X86_PCIE_ECAM_SIZE as u32,
                )]),
            ),
        ],
    );
    aml_device(
        "PCI0",
        &[
            aml_name_decl("_HID", &aml_eisaid("PNP0A08")),
            aml_name_decl("_CID", &aml_eisaid("PNP0A03")),
            aml_name_decl("_SEG", &encode_int(0)),
            aml_name_decl("_BBN", &encode_int(0)),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_CRS", &crs),
            aml_name_decl("_PRT", &aml_package(&routes)),
            build_pci_host_bridge_osc_method(),
            ecam,
            isa_bridge(),
        ],
    )
}

fn ged() -> Vec<u8> {
    // The GED driver's resource walk expects only interrupts. Describe the
    // read-to-clear event selector separately as an OperationRegion.
    aml_device(
        "GED0",
        &[
            aml_name_decl("_HID", &aml_string("ACPI0013")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl(
                "_CRS",
                &aml_resource_template(&[aml_interrupt(true, true, false, false, &[GSI_ACPI_GED])]),
            ),
            aml_op_region("EREG", REGION_SYSTEM_MEMORY, X86_ACPI_GED_BASE, 4),
            aml_field("EREG", FIELD_DWORD_NOLOCK_WRITE_AS_ZEROS, &[("ESEL", 32)]),
            aml_method(
                "_EVT",
                1,
                true,
                &[
                    aml_store(&encode_name_string("ESEL"), &aml_local(0)),
                    aml_if(
                        &aml_and(&aml_local(0), &encode_int(u64::from(crate::ACPI_GED_EVT_PWRBTN)), None),
                        &[aml_notify("\\_SB.PWRB", 0x80)],
                    ),
                ],
            ),
        ],
    )
}

fn vmbus_device(bus: &X86VmbusAcpiConfig) -> Vec<u8> {
    let irq = if bus.irq < 16 {
        let [lo, hi] = (1u16 << bus.irq).to_le_bytes();
        vec![0x22, lo, hi] // IRQNoFlags
    } else {
        aml_interrupt(true, true, false, false, &[u32::from(bus.irq)])
    };
    let mmio = aml_qword_memory(
        false,
        true,
        true,
        MEM_NON_CACHEABLE,
        true,
        0,
        bus.mmio_base,
        bus.mmio_base + bus.mmio_size - 1,
        0,
        bus.mmio_size,
    );
    aml_device(
        "VMOD",
        &[
            aml_name_decl("_HID", &aml_string("ACPI0004")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl("_CRS", &aml_resource_template(&[mmio])),
            aml_device(
                "VMBS",
                &[
                    // Match the legacy ID expected by Windows vmbus.sys, as QEMU does
                    // in hw/i386/acpi-build.c, despite the _HID format in ACPI 6.3 §6.1.5.
                    aml_name_decl("_HID", &aml_string("VMBus")),
                    aml_name_decl("_CID", &aml_string("VMBUS")),
                    aml_name_decl("_CRS", &aml_resource_template(&[irq])),
                ],
            ),
        ],
    )
}

fn dsdt(cfg: &X86AcpiConfig) -> Vec<u8> {
    let mut devices =
        vec![pci_root(cfg), aml_device("PWRB", &[aml_name_decl("_HID", &aml_eisaid("PNP0C0C"))]), ged()];
    for cpu in 0..cfg.num_cpus {
        devices.push(aml_device(
            &format!("C{cpu:03X}"),
            &[
                aml_name_decl("_HID", &aml_string("ACPI0007")),
                aml_name_decl("_UID", &encode_int(u64::from(cpu))),
            ],
        ));
    }
    if cfg.tpm_enabled {
        let mut tpm = vec![
            aml_name_decl("_HID", &aml_string("MSFT0101")),
            aml_name_decl("_UID", &encode_int(0)),
            aml_name_decl(
                "_CRS",
                &aml_resource_template(&[aml_memory32_fixed(
                    true,
                    X86_TPM_CRB_BASE as u32,
                    X86_TPM_CRB_SIZE as u32,
                )]),
            ),
        ];
        tpm.extend(tpm_ppi_aml());
        devices.push(aml_device("TPM0", &tpm));
    }
    if let Some(bus) = &cfg.vmbus {
        devices.push(vmbus_device(bus));
    }
    let mut table = sdt(b"DSDT", 2, SDT_HEADER_LEN);
    table.extend(aml_name_decl(
        "_S5",
        &aml_package(&[encode_int(u64::from(S5)), encode_int(0), encode_int(0), encode_int(0)]),
    ));
    table.extend(aml_scope("\\_SB", &devices));
    table
}

// Start with a zero-filled SDT. Length and checksum are finalized on append.
fn sdt(signature: &[u8; 4], revision: u8, size: usize) -> Vec<u8> {
    let mut table = vec![0; size];
    table[..4].copy_from_slice(signature);
    table[8] = revision;
    table[10..16].copy_from_slice(&OEM_ID);
    table[16..24].copy_from_slice(&OEM_TABLE_ID);
    table[24..28].copy_from_slice(&1u32.to_le_bytes());
    table[28..32].copy_from_slice(&CREATOR_ID);
    table[32..36].copy_from_slice(&1u32.to_le_bytes());
    table
}

fn io_gas(port: u16, width: u8, access_size: u8) -> [u8; 12] {
    let mut gas = [0; 12];
    gas[..4].copy_from_slice(&[1, width, 0, access_size]);
    gas[4..].copy_from_slice(&u64::from(port).to_le_bytes());
    gas
}

fn fadt(smm_enabled: bool) -> Vec<u8> {
    let mut t = sdt(b"FACP", 6, 276);
    t[46..48].copy_from_slice(&(GSI_ACPI_SCI as u16).to_le_bytes());
    if smm_enabled {
        t[48..52].copy_from_slice(&u32::from(PORT_APM_CTRL).to_le_bytes());
        t[52] = ACPI_ENABLE;
        t[53] = ACPI_DISABLE;
    }
    t[56..60].copy_from_slice(&u32::from(PORT_PM_BASE).to_le_bytes());
    t[64..68].copy_from_slice(&u32::from(PORT_PM_BASE + 4).to_le_bytes());
    t[76..80].copy_from_slice(&u32::from(PORT_PM_BASE + 8).to_le_bytes());
    t[88] = 4;
    t[89] = 2;
    t[91] = 4;
    t[96..100].fill(0xff); // No C2/C3
    t[108] = 0x32; // CMOS century
    t[109..111].copy_from_slice(&0x05u16.to_le_bytes()); // Legacy devices, no VGA probing
    // WBINVD, PROC_C1, PWR_BUTTON (control method), SLP_BUTTON (no fixed sleep button),
    // FIX_RTC (no fixed RTC wake), RESET_REG_SUP.
    // TMR_VAL_EXT and HW_REDUCED_ACPI both stay clear.
    let flags: u32 = 1 | (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 10);
    t[112..116].copy_from_slice(&flags.to_le_bytes());
    t[116..128].copy_from_slice(&io_gas(PORT_RESET_CTRL, 8, 1));
    t[128] = 6;
    t[131] = 3; // ACPI 6.3
    t[148..160].copy_from_slice(&io_gas(PORT_PM_BASE, 32, 2));
    t[172..184].copy_from_slice(&io_gas(PORT_PM_BASE + 4, 16, 2));
    t[208..220].copy_from_slice(&io_gas(PORT_PM_BASE + 8, 32, 3));
    t[268..276].copy_from_slice(&HYPERVISOR_VENDOR_ID);
    t
}

fn madt(num_cpus: u32) -> Vec<u8> {
    let mut t = sdt(b"APIC", 5, 44);
    t[36..40].copy_from_slice(&(X86_LAPIC_BASE as u32).to_le_bytes());
    t[40] = 1; // PCAT_COMPAT
    for id in 0..num_cpus {
        t.extend_from_slice(&[0, 8, id as u8, id as u8, 1, 0, 0, 0]);
    }
    t.extend_from_slice(&[1, 12, num_cpus as u8, 0]); // I/O APIC
    t.extend_from_slice(&(X86_IOAPIC_BASE as u32).to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());
    for (irq, gsi, flags) in [(0, GSI_PIT, 0u16), (9, GSI_ACPI_SCI, 0x0d)] {
        t.extend_from_slice(&[2, 10, 0, irq]);
        t.extend_from_slice(&gsi.to_le_bytes());
        t.extend_from_slice(&flags.to_le_bytes());
    }
    t.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]); // Local APIC NMI on every LINT1
    t
}

fn mcfg() -> Vec<u8> {
    let mut t = sdt(b"MCFG", 1, 60);
    t[44..52].copy_from_slice(&X86_PCIE_ECAM_BASE.to_le_bytes());
    t[55] = 255; // Segment 0, bus 0 through 255
    t
}

fn tpm2() -> Vec<u8> {
    // Revision 4 includes 12 bytes of method parameters and the optional
    // event log length/address. Leave them zero for CRB without a prebuilt log.
    let mut t = sdt(b"TPM2", 4, 76);
    t[40..48].copy_from_slice(&(X86_TPM_CRB_BASE + 0x40).to_le_bytes());
    t[48..52].copy_from_slice(&7u32.to_le_bytes()); // CRB
    t
}

#[derive(Default)]
struct Tables {
    bytes: Vec<u8>,
    linker: BiosLinker,
}

impl Tables {
    fn append(&mut self, mut table: Vec<u8>, pointers: &[(u32, u32)]) -> u32 {
        self.bytes.resize(self.bytes.len().next_multiple_of(8), 0);
        let start = self.bytes.len() as u32;
        let len = table.len() as u32;
        table[4..8].copy_from_slice(&len.to_le_bytes());
        self.bytes.extend(table);
        for &(field, target) in pointers {
            self.linker.add_pointer(
                ACPI_TABLES_FILE,
                &mut self.bytes,
                start + field,
                8,
                ACPI_TABLES_FILE,
                target,
            );
        }
        self.linker.add_checksum(ACPI_TABLES_FILE, &mut self.bytes, start, len, start + 9);
        start
    }

    fn append_facs(&mut self) -> u32 {
        // The FACS has a 64-byte alignment requirement and no SDT checksum.
        let start = self.bytes.len().next_multiple_of(64);
        self.bytes.resize(start + 64, 0);
        self.bytes[start..start + 4].copy_from_slice(b"FACS");
        self.bytes[start + 4..start + 8].copy_from_slice(&64u32.to_le_bytes());
        self.bytes[start + 32] = 2;
        start as u32
    }

    fn finish(mut self, roots: &[u32]) -> AcpiBlobs {
        let xsdt = sdt(b"XSDT", 1, SDT_HEADER_LEN + 8 * roots.len());
        let refs: Vec<_> =
            roots.iter().enumerate().map(|(i, &off)| ((SDT_HEADER_LEN + i * 8) as u32, off)).collect();
        let xsdt_offset = self.append(xsdt, &refs);

        self.linker.allocate(ACPI_RSDP_FILE, 16, ZONE_FSEG);
        let mut rsdp = vec![0; 36];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(&OEM_ID);
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        self.linker.add_checksum(ACPI_RSDP_FILE, &mut rsdp, 0, 20, 8);
        self.linker.add_pointer(ACPI_RSDP_FILE, &mut rsdp, 24, 8, ACPI_TABLES_FILE, xsdt_offset);
        self.linker.add_checksum(ACPI_RSDP_FILE, &mut rsdp, 0, 36, 32);
        AcpiBlobs { tables: self.bytes, rsdp, loader: self.linker.finish() }
    }
}

/// Generate the three OVMF files for [crate::acpi::install_fw_cfg].
pub fn build_acpi_tables(cfg: &X86AcpiConfig) -> AcpiBlobs {
    cfg.validate().expect("invalid x86 ACPI configuration");

    let mut tables = Tables::default();
    tables.linker.allocate(ACPI_TABLES_FILE, 64, ZONE_HIGH);
    let dsdt = tables.append(dsdt(cfg), &[]);
    let facs = tables.append_facs();
    // Use the extended fields so the entire blob can be allocated above 4 GiB.
    let mut roots = vec![
        tables.append(fadt(cfg.smm_enabled), &[(132, facs), (140, dsdt)]),
        tables.append(madt(cfg.num_cpus), &[]),
        tables.append(mcfg(), &[]),
    ];
    if cfg.tpm_enabled {
        roots.push(tables.append(tpm2(), &[]));
    }
    tables.finish(&roots)
}

/// Run the linker script generated above, before copying anything to guest RAM.
/// The direct loader reserves the F segment for both allocation zones. Only the
/// two local blobs and 64-bit relocations emitted by `Tables` are supported.
pub(super) fn link_direct_acpi(blobs: AcpiBlobs, base: u64, image: &mut [u8]) -> Result<u64, String> {
    use crate::acpi::loader::{CMD_ADD_CHECKSUM, CMD_ADD_POINTER, CMD_ALLOCATE, LOADER_ENTRY_SIZE};
    use std::collections::BTreeMap;
    use std::ffi::CStr;

    fn path(field: &[u8]) -> Result<&[u8], String> {
        CStr::from_bytes_until_nul(field).map(CStr::to_bytes).map_err(|e| e.to_string())
    }

    let (commands, rest) = blobs.loader.as_chunks::<LOADER_ENTRY_SIZE>();
    if !rest.is_empty() {
        return Err("truncated ACPI linker command".into());
    }
    let mut files = BTreeMap::new();
    let mut cursor = 0;
    for cmd in commands {
        let dword = |i| u32::from_le_bytes(cmd[i..i + 4].try_into().unwrap());
        let name = path(&cmd[4..60])?;
        if dword(0) == CMD_ALLOCATE {
            let data = match cmd[64] {
                ZONE_HIGH if name == ACPI_TABLES_FILE.as_bytes() => &blobs.tables,
                ZONE_FSEG if name == ACPI_RSDP_FILE.as_bytes() => &blobs.rsdp,
                _ => return Err("unknown ACPI allocation".into()),
            };
            let align = u64::from(dword(60));
            if !align.is_power_of_two() {
                return Err("invalid ACPI allocation alignment".into());
            }
            let start = ((base + cursor as u64).next_multiple_of(align) - base) as usize;
            cursor = start + data.len();
            image.get_mut(start..cursor).ok_or("ACPI tables exceed the F segment")?.copy_from_slice(data);
            files.insert(name, start..cursor);
            continue;
        }

        let dest = &mut image[files.get(name).ok_or("unallocated ACPI destination")?.clone()];
        match dword(0) {
            CMD_ADD_POINTER if cmd[120] == 8 => {
                let src = files.get(path(&cmd[60..116])?).ok_or("unallocated ACPI source")?;
                let pos = dword(116) as usize;
                let field = dest.get_mut(pos..pos + 8).ok_or("ACPI pointer outside destination")?;
                let offset = u64::from_le_bytes(field.try_into().unwrap());
                if offset >= src.len() as u64 {
                    return Err("ACPI pointer outside source".into());
                }
                field.copy_from_slice(&(base + src.start as u64 + offset).to_le_bytes());
            }
            CMD_ADD_CHECKSUM => {
                let pos = dword(60) as usize;
                let start = dword(64) as usize;
                let end = start + dword(68) as usize;
                if !(start..end).contains(&pos) || end > dest.len() {
                    return Err("invalid ACPI checksum range".into());
                }
                let sum = dest[start..end].iter().copied().fold(0u8, u8::wrapping_add);
                dest[pos] = dest[pos].wrapping_sub(sum);
            }
            _ => return Err("unsupported ACPI linker command".into()),
        }
    }
    Ok(base + files.get(ACPI_RSDP_FILE.as_bytes()).ok_or("missing ACPI RSDP")?.start as u64)
}
