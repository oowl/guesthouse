// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest physical addresses, port numbers and global system interrupts on Q35.

pub const X86_LOW_RAM_BASE: u64 = 0;
pub const X86_LOW_RAM_MAX: u64 = 0x8000_0000;
/// 32-bit PCI MMIO window below EDK2 OVMF's Q35 `PcdPciExpressBaseAddress` (`0xE000_0000`).
pub const X86_PCIE_MMIO32_BASE: u64 = 0x8000_0000;
pub const X86_PCIE_MMIO32_SIZE: u64 = 0x6000_0000;
/// Q35 PCIe ECAM (256 MiB) matching EDK2 OVMF `PcdPciExpressBaseAddress = 0xE000_0000`.
pub const X86_PCIE_ECAM_BASE: u64 = 0xe000_0000;
pub const X86_PCIE_ECAM_SIZE: u64 = 0x1000_0000;
pub const X86_IOAPIC_BASE: u64 = 0xfec0_0000;
pub const X86_ACPI_GED_BASE: u64 = 0xfed0_4000;
pub const X86_ACPI_GED_SIZE: u64 = 0x1000;
pub const X86_TPM_CRB_BASE: u64 = 0xfed4_0000;
pub const X86_TPM_CRB_SIZE: u64 = 0x5000;
/// Page shared by OVMF and the OS for physical presence requests, at the address QEMU uses.
pub const X86_TPM_PPI_BASE: u64 = 0xfed4_5000;
pub const X86_TPM_PPI_SIZE: u64 = 0x400;
pub const X86_LAPIC_BASE: u64 = 0xfee0_0000;
pub const X86_HIGH_RAM_BASE: u64 = 0x1_0000_0000;

pub const PORT_PIT_BASE: u16 = 0x0040;
pub const PORT_SPEAKER: u16 = 0x0061;
pub const PORT_I8042_COMMAND: u16 = 0x0064;
pub const PORT_CMOS_BASE: u16 = 0x0070;
pub const PORT_COM1_BASE: u16 = 0x03f8;
pub const PORT_FW_CFG_BASE: u16 = 0x0510;
pub const PORT_PM_BASE: u16 = 0x0600;
pub const PORT_PCI_CFG_BASE: u16 = 0x0cf8;
pub const PORT_RESET_CTRL: u16 = 0x0cf9;

/// Q35 wires ISA IRQ0 to IOAPIC input 2. KVM's PIT still pulses source 0.
pub const GSI_PIT: u32 = 2;
pub const GSI_COM1: u32 = 4;
pub const GSI_RTC: u32 = 8;
pub const GSI_ACPI_SCI: u32 = 9;
pub const GSI_ACPI_GED: u32 = 10;
pub const GSI_PCIE_INTA: u32 = 16;
pub const GSI_PCIE_INTB: u32 = 17;
pub const GSI_PCIE_INTC: u32 = 18;
pub const GSI_PCIE_INTD: u32 = 19;

/// Return (base, size) of the PCI aperture above RAM. The minimum base is 256 GiB.
pub fn x86_pcie_mmio64_window(high_ram_end: u64) -> (u64, u64) {
    const GIB: u64 = 1 << 30;
    (high_ram_end.max(256 * GIB).next_multiple_of(GIB), 512 * GIB)
}

/// Return (pflash0 code base, pflash1 variables base). No padding may separate
/// the images or move the last 16 bytes of code away from the x86 reset vector.
pub fn ovmf_flash_layout(code_size: u64, vars_size: u64) -> Result<(u64, u64), String> {
    if [code_size, vars_size].iter().any(|&size| size == 0 || !size.is_multiple_of(4096)) {
        return Err("OVMF flash images must be nonempty and 4 KiB aligned".into());
    }
    let code = X86_HIGH_RAM_BASE.checked_sub(code_size).ok_or("OVMF code exceeds 4 GiB")?;
    let vars = code
        .checked_sub(vars_size)
        .filter(|&base| base >= X86_LAPIC_BASE + 4096)
        .ok_or("OVMF flash overlaps the Q35 chipset")?;
    Ok((code, vars))
}
