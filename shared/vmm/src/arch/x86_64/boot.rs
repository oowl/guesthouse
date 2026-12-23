// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! OVMF memory discovery and Linux x86 64-bit boot protocol.
//!
//! The direct path enters startup_64, bypassing the real-mode setup code.
//! Offsets below refer to Linux asm/bootparam.h and arch/x86/boot/header.S.

use super::acpi::link_direct_acpi;
use super::layout::{X86_HIGH_RAM_BASE, X86_LOW_RAM_MAX, x86_pcie_mmio64_window};
use super::msrs::BOOT_GDT;
use super::{X86AcpiConfig, build_x86_acpi_tables};
use crate::mem::GuestMemory;

const BOOT_PARAMS: u64 = 0x7000;
const ACPI_RSDP_ADDR: usize = 0x070;
const PML4: u64 = 0x9000;
const PDPT: u64 = 0xa000;
const PDT: u64 = 0xb000; // Four consecutive pages, one per GiB
const GDT: u64 = 0xf000;
const CMDLINE: u64 = 0x2_0000;
const EBDA: u64 = 0x9_fc00;
// No BIOS ROM is mapped for direct boot. Reserve the entire F segment so a
// later CPU/TPM configuration can grow without moving any other boot data.
const ACPI_BASE: u64 = 0xf_0000;
const KERNEL_BASE: u64 = 0x10_0000;
const STARTUP_64: u64 = 0x200;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
const E820_ACPI: u32 = 3;
const E820_ENTRY_SIZE: usize = 20;

fn push_e820(out: &mut Vec<u8>, base: u64, length: u64, kind: u32) {
    if length != 0 {
        out.extend_from_slice(&base.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
    }
}

/// QEMU's etc/e820 contains whole RAM spans. OVMF handles conventional memory
/// reservations itself, whereas direct Linux boot must describe the ISA hole.
pub fn build_fw_cfg_e820(low_ram_size: u64, high_ram_size: u64) -> Vec<u8> {
    let mut entries = Vec::with_capacity(2 * E820_ENTRY_SIZE);
    push_e820(&mut entries, 0, low_ram_size, E820_RAM);
    push_e820(&mut entries, X86_HIGH_RAM_BASE, high_ram_size, E820_RAM);
    entries
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectLinuxBootInfo {
    pub entry_rip: u64,
    pub boot_params_gpa: u64,
    pub page_table_gpa: u64,
    pub gdt_gpa: u64,
}

fn write(mem: &GuestMemory, gpa: u64, data: &[u8]) -> Result<(), String> {
    mem.write_bytes(gpa, data).ok_or_else(|| format!("boot data at {gpa:#x} outside RAM"))
}

fn install_identity_map(mem: &GuestMemory) -> Result<(), String> {
    const PRESENT_RW: u64 = 0x03;
    const LARGE: u64 = 0x80;
    let mut root = [0u8; 4096];
    root[..8].copy_from_slice(&(PDPT | PRESENT_RW).to_le_bytes());
    write(mem, PML4, &root)?;

    let mut pointers = [0u8; 4096];
    let mut directory = [0u8; 4096];
    for gib in 0..4 {
        let pdt = PDT + gib * 4096;
        let offset = gib as usize * 8;
        pointers[offset..offset + 8].copy_from_slice(&(pdt | PRESENT_RW).to_le_bytes());
        for (i, pde) in directory.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let frame = (gib << 30) | ((i as u64) << 21);
            pde.copy_from_slice(&(frame | PRESENT_RW | LARGE).to_le_bytes());
        }
        write(mem, pdt, &directory)?;
    }
    write(mem, PDPT, &pointers)?;
    for (i, descriptor) in BOOT_GDT.iter().enumerate() {
        write(mem, GDT + 8 * i as u64, &descriptor.to_le_bytes())?;
    }
    Ok(())
}

struct Kernel<'a> {
    header: &'a [u8],
    payload: &'a [u8],
    load_addr: u64,
    end: u64,
    cmdline_max: usize,
    initrd_limit: u64,
}

impl<'a> Kernel<'a> {
    fn parse(image: &'a [u8], low_end: u64) -> Result<Self, String> {
        if image.get(0x202..0x206) != Some(b"HdrS") {
            return Err("missing Linux bzImage HdrS magic".into());
        }
        // A zero setup_sects denotes the historical default of four sectors
        // in addition to the boot sector.
        let setup_sects = match image[0x1f1] {
            0 => 4,
            n => usize::from(n),
        };
        let payload = image
            .get((setup_sects + 1) * 512..)
            .filter(|bytes| bytes.len() > STARTUP_64 as usize)
            .ok_or("truncated bzImage setup or startup_64")?;
        // At least two complete setup sectors are now present.
        let word = |off| u16::from_le_bytes(image[off..off + 2].try_into().unwrap());
        let dword = |off| u32::from_le_bytes(image[off..off + 4].try_into().unwrap());
        let version = word(0x206);
        if version < 0x206 {
            return Err(format!("Linux boot protocol {version:#x} predates 2.06"));
        }
        // The short jump at 0x200 skips the setup header. Some image builders
        // supply just the fields, with a zero displacement and no setup code.
        let header_end = match image[0x201] {
            0 => 0x26c,
            n => (0x202 + usize::from(n)).min(0x26c),
        };
        if header_end < 0x23c || (version >= 0x20a && header_end < 0x264) {
            return Err("truncated Linux setup header".into());
        }
        if version >= 0x20c && image[0x201] != 0 && word(0x236) & 1 == 0 {
            return Err("bzImage does not support 64-bit entry".into());
        }
        let alignment = u64::from(dword(0x230));
        let (preferred, init_size, alignment) = if version >= 0x20a {
            let init_size = u64::from(dword(0x260));
            if init_size == 0 {
                return Err("invalid bzImage init_size".into());
            }
            (u64::from_le_bytes(image[0x258..0x260].try_into().unwrap()), init_size, alignment)
        } else {
            (0, 0, alignment.max(1))
        };
        if !alignment.is_power_of_two() {
            return Err("invalid bzImage kernel_alignment".into());
        }
        // Even a relocatable startup_64 moves up to LOAD_PHYSICAL_ADDR when
        // loaded below it. Load at the aligned runtime target so init_size
        // covers the actual decompressor workspace, including its upper end.
        let load_addr = preferred
            .max(KERNEL_BASE)
            .checked_next_multiple_of(alignment)
            .ok_or("bzImage runtime address overflows")?;
        if image[0x234] == 0 && preferred != 0 && load_addr != preferred {
            return Err("fixed bzImage pref_address outside low RAM or misaligned".into());
        }
        let end = load_addr
            .checked_add(init_size.max(payload.len() as u64))
            .filter(|&end| end <= low_end)
            .ok_or("bzImage and its initialization area do not fit in low RAM")?;
        let initrd_limit = match dword(0x22c) {
            0 => 0x3800_0000,
            last => u64::from(last) + 1, // initrd_addr_max is inclusive.
        };
        Ok(Self {
            header: &image[0x1f1..header_end],
            payload,
            load_addr,
            end,
            cmdline_max: match dword(0x238) {
                0 => 255,
                n => n as usize,
            },
            initrd_limit: low_end.min(initrd_limit),
        })
    }
}

/// Boot with one CPU and no TPM. Use [`load_direct_linux_bzimage_with_acpi`]
/// for a different Q35 configuration.
pub fn load_direct_linux_bzimage(
    mem: &GuestMemory,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
) -> Result<DirectLinuxBootInfo, String> {
    let high_ram_size = mem.high_size() as u64;
    let (pci_mmio64_base, pci_mmio64_size) = x86_pcie_mmio64_window(X86_HIGH_RAM_BASE + high_ram_size);
    let cfg = X86AcpiConfig {
        num_cpus: 1,
        low_ram_size: mem.low_size() as u64,
        high_ram_size,
        tpm_enabled: false,
        smm_enabled: false,
        pci_mmio64_base,
        pci_mmio64_size,
        vmbus: None,
    };
    load_direct_linux_bzimage_with_acpi(mem, kernel_bytes, initrd_bytes, cmdline, &cfg)
}

fn prepare_acpi(mem: &GuestMemory, cfg: &X86AcpiConfig) -> Result<(Vec<u8>, u64), String> {
    let low_end = mem.low_size() as u64;
    if mem.base_ipa() != 0
        || !(KERNEL_BASE..=X86_LOW_RAM_MAX).contains(&low_end)
        || mem.high_base().is_some_and(|base| base != X86_HIGH_RAM_BASE)
    {
        return Err("expected Q35 RAM at 0 and optional high RAM at 4 GiB".into());
    }
    if cfg.low_ram_size != low_end || cfg.high_ram_size != mem.high_size() as u64 {
        return Err("ACPI RAM sizes differ from guest memory".into());
    }
    cfg.validate()?;
    let mut image = vec![0; (KERNEL_BASE - ACPI_BASE) as usize];
    let rsdp = link_direct_acpi(build_x86_acpi_tables(cfg), ACPI_BASE, &mut image)?;
    Ok((image, rsdp))
}

/// Replace the ACPI tables in the E820 region reserved by [`load_direct_linux_bzimage`]
/// before starting the vCPUs. Return the new RSDP address and update the zero page.
pub fn install_direct_boot_acpi(mem: &GuestMemory, acpi_cfg: &X86AcpiConfig) -> Result<u64, String> {
    let (image, rsdp) = prepare_acpi(mem, acpi_cfg)?;
    write(mem, ACPI_BASE, &image)?;
    write(mem, BOOT_PARAMS + ACPI_RSDP_ADDR as u64, &rsdp.to_le_bytes())?;
    Ok(rsdp)
}

/// Validate placements before touching guest memory. Both the compressed kernel
/// and the initrd are below 4 GiB so the legacy 32-bit boot pointers suffice.
pub fn load_direct_linux_bzimage_with_acpi(
    mem: &GuestMemory,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
    acpi_cfg: &X86AcpiConfig,
) -> Result<DirectLinuxBootInfo, String> {
    let low_end = mem.low_size() as u64;
    let kernel = Kernel::parse(kernel_bytes, low_end)?;
    if cmdline.len() > kernel.cmdline_max
        || cmdline.len() as u64 >= EBDA - CMDLINE
        || cmdline.as_bytes().contains(&0)
    {
        return Err("Linux command line too long or contains a NUL".into());
    }

    let (acpi, rsdp) = prepare_acpi(mem, acpi_cfg)?;
    // Copy only setup_header onto a zeroed page (in particular, leave the
    // boot_params sentinel at 0x1ef clear and do not inherit setup_data).
    let mut params = [0u8; 4096];
    params[ACPI_RSDP_ADDR..ACPI_RSDP_ADDR + 8].copy_from_slice(&rsdp.to_le_bytes());
    params[0x1f1..0x1f1 + kernel.header.len()].copy_from_slice(kernel.header);
    params[0x210] = 0xff; // type_of_loader
    params[0x214..0x218].copy_from_slice(&(kernel.load_addr as u32).to_le_bytes());
    params[0x218..0x220].fill(0);
    params[0x228..0x22c].copy_from_slice(&(CMDLINE as u32).to_le_bytes());
    params[0x250..0x258].fill(0);

    let mut map = Vec::with_capacity(5 * E820_ENTRY_SIZE);
    push_e820(&mut map, 0, EBDA, E820_RAM);
    push_e820(&mut map, EBDA, ACPI_BASE - EBDA, E820_RESERVED);
    push_e820(&mut map, ACPI_BASE, KERNEL_BASE - ACPI_BASE, E820_ACPI);
    push_e820(&mut map, KERNEL_BASE, low_end - KERNEL_BASE, E820_RAM);
    push_e820(&mut map, X86_HIGH_RAM_BASE, mem.high_size() as u64, E820_RAM);
    params[0x1e8] = (map.len() / E820_ENTRY_SIZE) as u8;
    params[0x2d0..0x2d0 + map.len()].copy_from_slice(&map);

    if let Some(initrd) = initrd_bytes.filter(|bytes| !bytes.is_empty()) {
        let addr = kernel
            .initrd_limit
            .checked_sub(initrd.len() as u64)
            .map(|addr| addr & !0xfff)
            .filter(|&addr| addr >= kernel.end)
            .ok_or("initrd does not fit above the kernel and below initrd_addr_max")?;
        params[0x218..0x21c].copy_from_slice(&(addr as u32).to_le_bytes());
        params[0x21c..0x220].copy_from_slice(&(initrd.len() as u32).to_le_bytes());
        write(mem, addr, initrd)?;
    }
    write(mem, kernel.load_addr, kernel.payload)?;
    write(mem, CMDLINE, cmdline.as_bytes())?;
    write(mem, CMDLINE + cmdline.len() as u64, &[0])?;
    write(mem, ACPI_BASE, &acpi)?;
    write(mem, BOOT_PARAMS, &params)?;
    install_identity_map(mem)?;

    Ok(DirectLinuxBootInfo {
        entry_rip: kernel.load_addr + STARTUP_64,
        boot_params_gpa: BOOT_PARAMS,
        page_table_gpa: PML4,
        gdt_gpa: GDT,
    })
}
