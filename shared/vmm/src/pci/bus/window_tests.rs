// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::arch::x86_64::layout::{
    X86_HIGH_RAM_BASE, X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE, x86_pcie_mmio64_window,
};

struct WindowTestDev {
    bdf: PciBdf,
    bars: [BarDef; 2],
    rom_size: u32,
    reg32: Mutex<u64>,
    reg64: Mutex<u64>,
}

impl PciDevice for WindowTestDev {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }
    fn config_read(&self, _offset: u16, _size: usize) -> u64 {
        0
    }
    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }
    fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
        match bar {
            0 => *self.reg32.lock().unwrap(),
            4 => *self.reg64.lock().unwrap(),
            _ => 0,
        }
    }
    fn bar_write(&self, bar: u8, _offset: u64, _size: usize, val: u64) {
        match bar {
            0 => *self.reg32.lock().unwrap() = val,
            4 => *self.reg64.lock().unwrap() = val,
            _ => {}
        }
    }
    fn rom_size(&self) -> u32 {
        self.rom_size
    }
    fn rom_read(&self, _offset: u64, _size: usize) -> u64 {
        0xaa55
    }
    fn reset(&self) {}
}

#[test]
fn q35_x86_64_windows_allocate_inside_bounds_and_reject_out_of_window_bars() {
    let (mmio64_base, mmio64_size) = x86_pcie_mmio64_window(X86_HIGH_RAM_BASE);
    let bus = Arc::new(PciBus::new_with_windows(
        X86_PCIE_MMIO32_BASE,
        X86_PCIE_MMIO32_SIZE,
        mmio64_base,
        mmio64_size,
    ));
    assert_eq!(bus.mmio32_window(), (X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE));
    assert_eq!(bus.mmio64_window(), (mmio64_base, mmio64_size));

    let bdf = PciBdf::new(0, 2, 0);
    let dev = Arc::new(WindowTestDev {
        bdf,
        bars: [
            BarDef { index: 0, size: 0x1_0000, kind: BarKind::Mem32 },
            BarDef { index: 4, size: 0x10_0000, kind: BarKind::Mem64 { prefetchable: true } },
        ],
        rom_size: 0x1_0000,
        reg32: Mutex::new(0x1122_3344),
        reg64: Mutex::new(0x5566_7788),
    });
    bus.add_device(dev).unwrap();

    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let mmio64 = bus.mmio64_device();

    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
    let bar0_off = PciEcamDevice::encode_offset(bdf, 0x10);
    let bar4_lo_off = PciEcamDevice::encode_offset(bdf, 0x20);
    let bar4_hi_off = PciEcamDevice::encode_offset(bdf, 0x24);
    let rom_off = PciEcamDevice::encode_offset(bdf, 0x30);

    // Enable MEMORY decoding and Expansion ROM bit 0 -> pre-assigned BARs land inside Q35 windows.
    let init_rom = ecam.read(rom_off, 4) as u32;
    ecam.write(rom_off, 4, u64::from(init_rom | 1));
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

    let bar0 = bus.mapped_bar_ipa(bdf, 0).expect("BAR 0 mapped in Q35 MMIO32");
    let bar4 = bus.mapped_bar_ipa(bdf, 4).expect("BAR 4 mapped in Q35 MMIO64");
    let rom = bus.mapped_rom_ipa(bdf).expect("ROM mapped in Q35 MMIO32");

    assert!(bar0 >= X86_PCIE_MMIO32_BASE && bar0 + 0x1_0000 <= X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE);
    assert!(rom >= X86_PCIE_MMIO32_BASE && rom + 0x1_0000 <= X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE);
    assert!(bar4 >= mmio64_base && bar4 + 0x10_0000 <= mmio64_base + mmio64_size);

    // MMIO window adapters dispatch using the configured Q35 base addresses.
    assert_eq!(mmio32.read(bar0 - X86_PCIE_MMIO32_BASE, 4), 0x1122_3344);
    mmio32.write(bar0 - X86_PCIE_MMIO32_BASE, 4, 0xaaaa_bbbb);
    assert_eq!(mmio32.read(bar0 - X86_PCIE_MMIO32_BASE, 4), 0xaaaa_bbbb);

    assert_eq!(mmio64.read(bar4 - mmio64_base, 4), 0x5566_7788);
    mmio64.write(bar4 - mmio64_base, 4, 0xcccc_dddd);
    assert_eq!(mmio64.read(bar4 - mmio64_base, 4), 0xcccc_dddd);

    assert_eq!(mmio32.read(rom - X86_PCIE_MMIO32_BASE, 2), 0xaa55);

    // Reject out-of-window addresses (ARM64 PCIE_MMIO32_BASE / below Q35 MMIO64 / above Q35 MMIO32).
    ecam.write(bar0_off, 4, PCIE_MMIO32_BASE);
    assert_eq!(bus.mapped_bar_ipa(bdf, 0), None);
    ecam.write(bar0_off, 4, X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE);
    assert_eq!(bus.mapped_bar_ipa(bdf, 0), None);

    let below_mmio64 = mmio64_base - 0x10_0000;
    ecam.write(bar4_lo_off, 4, below_mmio64 & 0xffff_ffff);
    ecam.write(bar4_hi_off, 4, below_mmio64 >> 32);
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), None);

    ecam.write(rom_off, 4, PCIE_MMIO32_BASE | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Moving back inside the Q35 windows succeeds.
    let target32 = X86_PCIE_MMIO32_BASE + 0x0040_0000;
    let target64 = mmio64_base + 0x0100_0000;
    let target_rom = X86_PCIE_MMIO32_BASE + 0x0050_0000;
    ecam.write(bar0_off, 4, target32);
    ecam.write(bar4_lo_off, 4, target64 & 0xffff_ffff);
    ecam.write(bar4_hi_off, 4, target64 >> 32);
    ecam.write(rom_off, 4, target_rom | 1);

    assert_eq!(bus.mapped_bar_ipa(bdf, 0), Some(target32));
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), Some(target64));
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(target_rom));
    assert_eq!(mmio32.read(target32 - X86_PCIE_MMIO32_BASE, 4), 0xaaaa_bbbb);
    assert_eq!(mmio64.read(target64 - mmio64_base, 4), 0xcccc_dddd);
    assert_eq!(mmio32.read(target_rom - X86_PCIE_MMIO32_BASE, 2), 0xaa55);

    bus.reset_all();
    assert_eq!(bus.mapped_bar_ipa(bdf, 0), None);
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), None);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
}
