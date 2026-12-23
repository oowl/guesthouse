// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::pci::ecam::PciEcamDevice;

struct OptionRomTestDevice {
    bdf: PciBdf,
    header: [u8; 64],
    rom: Vec<u8>,
    rom_size: u32,
}

impl OptionRomTestDevice {
    fn new(bdf: PciBdf, rom_size: u32) -> Self {
        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&0x1af4u16.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&0x10f1u16.to_le_bytes());
        header[0x0a] = 0x80;
        header[0x0b] = 0x03;

        let mut rom = vec![0u8; 512];
        // Standard PCI Option ROM signature 0x55 0xAA + PCIR header.
        rom[0] = 0x55;
        rom[1] = 0xaa;
        rom[24..26].copy_from_slice(&0x001cu16.to_le_bytes());
        rom[0x1c..0x20].copy_from_slice(b"PCIR");
        rom[0x100..0x108].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());

        Self { bdf, header, rom, rom_size }
    }
}

impl PciDevice for OptionRomTestDevice {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
    }

    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}

    fn bar_defs(&self) -> &[BarDef] {
        &[]
    }

    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}

    fn rom_size(&self) -> u32 {
        self.rom_size
    }

    fn rom_read(&self, offset: u64, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.rom, offset as usize, size)
    }

    fn reset(&self) {}
}

#[test]
fn expansion_rom_bar_sizing_enable_relocation_and_read_dispatch() {
    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 0x10, 0);
    let rom_size = 0x1_0000u32; // 64 KiB
    let dev = Arc::new(OptionRomTestDevice::new(bdf, rom_size));
    bus.add_device(dev).unwrap();

    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let rom_reg_off = PciEcamDevice::encode_offset(bdf, 0x30);
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);

    // Pre-allocated base is inside PCIE_MMIO32, 64 KiB aligned, and initially disabled (bit 0 = 0).
    let initial_reg = ecam.read(rom_reg_off, 4) as u32;
    assert_eq!(initial_reg & 1, 0);
    assert!(u64::from(initial_reg) >= PCIE_MMIO32_BASE);
    assert_eq!(initial_reg % rom_size, 0);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Standard PCI Expansion ROM size probe (0xFFFF_F800): returns ~(rom_size - 1) | 0.
    ecam.write(rom_reg_off, 4, 0xffff_f800);
    assert_eq!(ecam.read(rom_reg_off, 4) as u32, !(rom_size - 1));
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Size probe with bit 0 set (0xFFFF_FFFF): returns ~(rom_size - 1) | 1, never mapped.
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    ecam.write(rom_reg_off, 4, 0xffff_ffff);
    assert_eq!(ecam.read(rom_reg_off, 4) as u32, (!(rom_size - 1)) | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Program base without enable bit -> still inactive.
    let addr1 = PCIE_MMIO32_BASE + 0x0010_0000;
    ecam.write(rom_reg_off, 4, addr1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr1 - PCIE_MMIO32_BASE, 2), 0);

    // Set enable bit (bit 0 = 1) with PCI_COMMAND_MEMORY disabled -> still inactive.
    ecam.write(cmd_off, 2, 0);
    ecam.write(rom_reg_off, 4, addr1 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr1 - PCIE_MMIO32_BASE, 2), 0);

    // Enable PCI_COMMAND_MEMORY -> ROM becomes active and readable at addr1!
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr1));
    let rel1 = addr1 - PCIE_MMIO32_BASE;
    assert_eq!(mmio32.read(rel1, 1), 0x55);
    assert_eq!(mmio32.read(rel1 + 1, 1), 0xaa);
    assert_eq!(mmio32.read(rel1, 2), 0xaa55);
    assert_eq!(mmio32.read(rel1 + 0x1c, 4), u64::from(u32::from_le_bytes(*b"PCIR")));
    assert_eq!(mmio32.read(rel1 + 0x100, 8), 0xdead_beef_cafe_babe);

    // Writes to ROM aperture are ignored (ROM is read-only).
    mmio32.write(rel1, 4, 0x1234_5678);
    assert_eq!(mmio32.read(rel1, 2), 0xaa55);

    // Dynamic relocation while enabled.
    let addr2 = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(rom_reg_off, 4, addr2 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr2));
    assert_eq!(mmio32.read(rel1, 2), 0);
    assert_eq!(mmio32.read(addr2 - PCIE_MMIO32_BASE, 2), 0xaa55);

    // Disable via bit 0 = 0 (as EDK2 PciBusDxe does after copying the ROM).
    ecam.write(rom_reg_off, 4, addr2);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr2 - PCIE_MMIO32_BASE, 2), 0);

    // Re-enable and verify reset_all() disables ROM cleanly.
    ecam.write(rom_reg_off, 4, addr2 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr2));
    bus.reset_all();
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(ecam.read(rom_reg_off, 4) & 1, 0);
}

#[test]
fn expansion_rom_rejects_invalid_sizes() {
    let bus = PciBus::new();
    assert!(bus.add_device(Arc::new(OptionRomTestDevice::new(PciBdf::new(0, 1, 0), 2048))).is_err());
    assert!(bus.add_device(Arc::new(OptionRomTestDevice::new(PciBdf::new(0, 2, 0), 6000))).is_err());
}

#[test]
fn lock_free_mmio_bar_dispatch_handles_concurrent_relocations_safely() {
    use std::sync::atomic::{AtomicBool, AtomicU64};

    struct AtomicBarTestDevice {
        bdf: PciBdf,
        bars: [BarDef; 1],
        reg: AtomicU64,
    }

    impl PciDevice for AtomicBarTestDevice {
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
        fn bar_read(&self, bar: u8, offset: u64, _size: usize) -> u64 {
            if bar == 0 && offset == 0x10 { self.reg.load(Ordering::Acquire) } else { 0 }
        }
        fn bar_write(&self, bar: u8, offset: u64, _size: usize, val: u64) {
            if bar == 0 && offset == 0x10 {
                self.reg.store(val, Ordering::Release);
            }
        }
        fn reset(&self) {
            self.reg.store(0, Ordering::Release);
        }
    }

    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 3, 0);
    let dev = Arc::new(AtomicBarTestDevice {
        bdf,
        bars: [BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
        reg: AtomicU64::new(0),
    });
    bus.add_device(dev).unwrap();

    let ecam = bus.ecam_device();
    let addr_a = PCIE_MMIO32_BASE + 0x0010_0000;
    let addr_b = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x10), 4, addr_a);
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    let done = Arc::new(AtomicBool::new(false));
    let start = Arc::new(std::sync::Barrier::new(5));
    let mut readers = Vec::new();
    for t in 0..4u64 {
        let b = Arc::clone(&bus);
        let d = Arc::clone(&done);
        let s = Arc::clone(&start);
        readers.push(std::thread::spawn(move || {
            s.wait();
            let mut ops = 0u64;
            while !d.load(Ordering::Relaxed) || ops < 64 {
                let target = if (ops + t).is_multiple_of(2) { addr_a } else { addr_b };
                b.mmio_write(target + 0x10, 4, 0x55aa_0000 | (ops & 0xffff));
                let _ = b.mmio_read(target + 0x10, 4);
                ops += 1;
            }
            assert!(ops >= 64);
        }));
    }

    // Start relocations only once all 4 reader threads are running concurrently.
    start.wait();
    for i in 0..64u32 {
        let next = if i % 2 == 0 { addr_b } else { addr_a };
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x10), 4, next);
        assert_eq!(bus.mapped_bar_ipa(bdf, 0), Some(next));
        std::thread::yield_now();
    }

    done.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().unwrap();
    }
    assert_eq!(bus.mmio_read(addr_a + 0x10, 4) & 0xffff_0000, 0x55aa_0000);
    assert_eq!(bus.live_snapshot_count(), 1);
}

#[test]
fn t_pci_1_bar_toggle_reclamation_leaves_single_live_snapshot() {
    struct SimpleBarDev {
        bdf: PciBdf,
        bars: [BarDef; 1],
    }

    impl PciDevice for SimpleBarDev {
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
        fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
            0x1234
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 4, 0);
    bus.add_device(Arc::new(SimpleBarDev {
        bdf,
        bars: [BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
    }))
    .unwrap();

    let ecam = bus.ecam_device();
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
    let bar0_off = PciEcamDevice::encode_offset(bdf, 0x10);
    let addr_a = PCIE_MMIO32_BASE + 0x0010_0000;
    let addr_b = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(bar0_off, 4, addr_a);

    assert_eq!(bus.live_snapshot_count(), 1);
    for i in 0..100_000u32 {
        if i % 2 == 0 {
            ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
        } else {
            ecam.write(cmd_off, 2, 0);
        }
        if i % 10 == 0 {
            let next = if (i / 10) % 2 == 0 { addr_b } else { addr_a };
            ecam.write(bar0_off, 4, next);
        }
    }
    assert_eq!(bus.live_snapshot_count(), 1);
}

#[test]
fn overlapping_bar_and_rom_placements_are_rejected() {
    use std::sync::atomic::AtomicU64;

    struct TaggedBarDev {
        bdf: PciBdf,
        bars: Vec<BarDef>,
        tag: u64,
        rom_size: u32,
        map_calls: AtomicU64,
    }

    impl PciDevice for TaggedBarDev {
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
            (self.tag << 8) | u64::from(bar)
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn on_bar_mapped(&self, _bar: u8, _ipa: u64) {
            self.map_calls.fetch_add(1, Ordering::Relaxed);
        }
        fn rom_size(&self) -> u32 {
            self.rom_size
        }
        fn rom_read(&self, _offset: u64, _size: usize) -> u64 {
            0xaa55
        }
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf_a = PciBdf::new(0, 5, 0);
    let bdf_b = PciBdf::new(0, 6, 0);
    let dev_a = Arc::new(TaggedBarDev {
        bdf: bdf_a,
        bars: vec![
            BarDef { index: 0, size: 0x20000, kind: BarKind::Mem32 },
            BarDef { index: 2, size: 0x10000, kind: BarKind::Mem32 },
        ],
        tag: 0xaa,
        rom_size: 0x10000,
        map_calls: AtomicU64::new(0),
    });
    let dev_b = Arc::new(TaggedBarDev {
        bdf: bdf_b,
        bars: vec![BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
        tag: 0xbb,
        rom_size: 0,
        map_calls: AtomicU64::new(0),
    });
    bus.add_device(dev_a.clone()).unwrap();
    bus.add_device(dev_b.clone()).unwrap();

    let ecam = bus.ecam_device();
    let base = PCIE_MMIO32_BASE + 0x0040_0000;

    // Map dev_a BAR 0 at base..base+0x20000, and attempt to overlap dev_a BAR 2 at base+0x10000.
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, base);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, base + 0x10000);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x30), 4, base | 1);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(base));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), None);
    assert_eq!(bus.mapped_rom_ipa(bdf_a), None);
    assert_eq!(dev_a.map_calls.load(Ordering::Relaxed), 1);
    assert_eq!(bus.mmio_read(base, 4), 0xaa00);

    // Attempt to map dev_b BAR 0 overlapping the upper half of dev_a BAR 0 -> rejected!
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base + 0x10000);
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), None);
    assert_eq!(dev_b.map_calls.load(Ordering::Relaxed), 0);
    assert_eq!(bus.mmio_read(base + 0x10000, 4), 0xaa00);

    // Adjacent non-overlapping placement at base+0x20000 succeeds.
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base + 0x20000);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(base + 0x20000));
    assert_eq!(dev_b.map_calls.load(Ordering::Relaxed), 1);
    assert_eq!(bus.mmio_read(base + 0x20000, 4), 0xbb00);

    // Moving dev_b BAR 0 onto dev_a BAR 0 unmaps dev_b BAR 0 and rejects the overlap.
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), None);
    assert_eq!(bus.mmio_read(base + 0x20000, 4), 0);
    assert_eq!(bus.mmio_read(base, 4), 0xaa00);
}

#[test]
fn live_pci_bar_swap_across_devices_and_sibling_bars_reconciles_deferred_bars() {
    struct SwapDev {
        bdf: PciBdf,
        bars: Vec<BarDef>,
        tag: u64,
    }
    impl PciDevice for SwapDev {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }
        fn config_read(&self, _reg: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _reg: u16, _size: usize, _val: u64) {}
        fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
            (self.tag << 8) | u64::from(bar)
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf_a = PciBdf::new(0, 1, 0);
    let bdf_b = PciBdf::new(0, 5, 0);
    let dev_a = Arc::new(SwapDev {
        bdf: bdf_a,
        bars: vec![
            BarDef { index: 0, size: 0x4000, kind: BarKind::Mem32 },
            BarDef { index: 2, size: 0x4000, kind: BarKind::Mem32 },
        ],
        tag: 0x11,
    });
    let dev_b = Arc::new(SwapDev {
        bdf: bdf_b,
        bars: vec![BarDef { index: 0, size: 0x4000, kind: BarKind::Mem32 }],
        tag: 0x55,
    });
    bus.add_device(dev_a).unwrap();
    bus.add_device(dev_b).unwrap();

    let ecam = bus.ecam_device();
    let addr0 = PCIE_MMIO32_BASE;
    let addr1 = PCIE_MMIO32_BASE + 0x8000;
    let addr2 = PCIE_MMIO32_BASE + 0x1_0000;

    // Initial EDK2 layout: dev_a BAR0=addr1, BAR2=addr2; dev_b BAR0=addr0 (both MEM enabled).
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr1);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, addr2);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, addr0);
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr1));
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr0));

    // Step 1 (Linux reassign): move dev_a BAR0 onto addr0 while dev_b still holds addr0.
    // dev_a BAR0 is deferred (never overlaps dev_b), vacating addr1.
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr0);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), None);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr0));
    assert_eq!(bus.mmio_read(addr0, 4), 0x5500);

    // Step 2: move dev_b BAR0 onto addr1 -> vacates addr0 -> deferred dev_a BAR0 reconciles!
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, addr1);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr1));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr0));
    assert_eq!(bus.mmio_read(addr0, 4), 0x1100);
    assert_eq!(bus.mmio_read(addr1, 4), 0x5500);

    // Sibling BAR swap on dev_a (BAR0 addr0 <-> BAR2 addr2) while MEM enabled:
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr2);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), None);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), Some(addr2));
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, addr0);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr2));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), Some(addr0));
    assert_eq!(bus.mmio_read(addr2, 4), 0x1100);
    assert_eq!(bus.mmio_read(addr0, 4), 0x1102);
}

#[test]
fn ipa36_pci_bus_places_64bit_bars_inside_36bit_window_and_rejects_above_limit() {
    struct Pref64Dev(PciBdf, [BarDef; 1]);
    impl PciDevice for Pref64Dev {
        fn bdf(&self) -> PciBdf {
            self.0
        }
        fn config_read(&self, _reg: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _reg: u16, _size: usize, _value: u64) {}
        fn bar_defs(&self) -> &[BarDef] {
            &self.1
        }
        fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
            0xfeed_face
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let layout = crate::layout::IpaLayout::IPA36;
    let bus = Arc::new(PciBus::with_layout(layout));
    let bdf = PciBdf::new(0, 3, 0);
    bus.add_device(Arc::new(Pref64Dev(
        bdf,
        [BarDef { index: 4, size: 0x10_0000, kind: BarKind::Mem64 { prefetchable: true } }],
    )))
    .unwrap();
    let ecam = bus.ecam_device();
    let lo = ecam.read(PciEcamDevice::encode_offset(bdf, 0x20), 4) as u32 & !0xf;
    let hi = ecam.read(PciEcamDevice::encode_offset(bdf, 0x24), 4) as u32;
    let assigned = (u64::from(hi) << 32) | u64::from(lo);
    assert_eq!(assigned, layout.pcie_mmio64_base);
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), Some(layout.pcie_mmio64_base));
    assert_eq!(bus.mmio64_device().read(0, 4), 0xfeed_face);

    // Moving BAR 4 past the 36-bit IPA limit must not map.
    let oob = layout.ipa_limit;
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x20), 4, u64::from(oob as u32));
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x24), 4, u64::from((oob >> 32) as u32));
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), None);
}
