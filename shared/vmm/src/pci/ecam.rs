// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! PCIe ECAM (`0x40_1000_0000`, 256 MiB) and MMIO32/MMIO64 window [`MmioDevice`] adapters.

use std::sync::Arc;

use crate::pci::bus::{PciBdf, PciBus};
use crate::traits::MmioDevice;

/// PCIe Enhanced Configuration Access Mechanism (ECAM) [`MmioDevice`] adapter.
pub struct PciEcamDevice {
    bus: Arc<PciBus>,
}

impl PciEcamDevice {
    pub fn new(bus: Arc<PciBus>) -> Self {
        Self { bus }
    }

    /// Decode an ECAM byte offset into `(PciBdf, register_offset)`.
    #[inline]
    pub const fn decode_offset(offset: u64) -> (PciBdf, u16) {
        let bus = ((offset >> 20) & 0xff) as u8;
        let dev = ((offset >> 15) & 0x1f) as u8;
        let func = ((offset >> 12) & 0x7) as u8;
        let reg = (offset & 0xfff) as u16;
        (PciBdf::new(bus, dev, func), reg)
    }

    /// Encode `(PciBdf, register_offset)` into an ECAM byte offset.
    #[inline]
    pub const fn encode_offset(bdf: PciBdf, reg: u16) -> u64 {
        ((bdf.bus as u64) << 20) | ((bdf.dev as u64) << 15) | ((bdf.func as u64) << 12) | (reg as u64 & 0xfff)
    }
}

impl MmioDevice for PciEcamDevice {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let (bdf, reg) = Self::decode_offset(offset);
        self.bus.config_read(bdf, reg, size)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        let (bdf, reg) = Self::decode_offset(offset);
        self.bus.config_write(bdf, reg, size, value);
    }

    fn name(&self) -> &'static str {
        "pcie-ecam"
    }
}

/// PCIe BAR MMIO window (`PCIE_MMIO32` or `PCIE_MMIO64`) [`MmioDevice`] adapter.
pub struct PciMmioWindow {
    bus: Arc<PciBus>,
    base_ipa: u64,
    name: &'static str,
}

impl PciMmioWindow {
    pub fn new(bus: Arc<PciBus>, base_ipa: u64, name: &'static str) -> Self {
        Self { bus, base_ipa, name }
    }
}

impl MmioDevice for PciMmioWindow {
    fn read(&self, offset: u64, size: usize) -> u64 {
        self.bus.mmio_read(self.base_ipa + offset, size)
    }

    fn write(&self, offset: u64, size: usize, value: u64) {
        self.bus.mmio_write(self.base_ipa + offset, size, value);
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::layout::{PCIE_MMIO64_BASE, RAM_BASE, host_page_size};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_MEMORY, PciDevice, PciDummyFunc0, PciHostBridge};
    use crate::traits::Stage2Mapper;

    struct DummyShmPciDevice {
        bdf: PciBdf,
        header: [u8; 64],
        bars: [BarDef; 2],
        bar0_reg: Mutex<u64>,
        backing: GuestMemory,
        stage2: Arc<FakeStage2Mapper>,
    }

    impl DummyShmPciDevice {
        fn new(bdf: PciBdf, stage2: Arc<FakeStage2Mapper>) -> Self {
            let mut h = [0u8; 64];
            h[0x00..0x02].copy_from_slice(&0x1af4u16.to_le_bytes());
            h[0x02..0x04].copy_from_slice(&0x10f2u16.to_le_bytes());
            Self {
                bdf,
                header: h,
                bars: [
                    BarDef { index: 0, size: 0x1_0000, kind: BarKind::Mem32 },
                    BarDef { index: 4, size: 0x4_0000, kind: BarKind::Mem64 { prefetchable: true } },
                ],
                bar0_reg: Mutex::new(0x1234_5678),
                backing: GuestMemory::new_shm(RAM_BASE, 0x4_0000).unwrap(),
                stage2,
            }
        }
    }

    impl PciDevice for DummyShmPciDevice {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }

        fn config_read(&self, offset: u16, size: usize) -> u64 {
            crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
        }

        fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}

        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }

        fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
            if bar == 0 { *self.bar0_reg.lock().unwrap() } else { 0 }
        }

        fn bar_write(&self, bar: u8, _offset: u64, _size: usize, val: u64) {
            if bar == 0 {
                *self.bar0_reg.lock().unwrap() = val;
            }
        }

        fn on_bar_mapped(&self, bar: u8, ipa: u64) {
            if bar == 4 {
                self.stage2.map(self.backing.host_ptr(), ipa, 0x4_0000, true).expect("stage2 map BAR4");
            }
        }

        fn on_bar_unmapped(&self, bar: u8, old_ipa: u64) {
            if bar == 4 {
                self.stage2.unmap(old_ipa, 0x4_0000).expect("stage2 unmap BAR4");
            }
        }

        fn reset(&self) {}
    }

    #[test]
    fn ecam_bdf_decode_multifunc_bit_bar_sizing_and_stage2_relocation() {
        let bus = Arc::new(PciBus::new());
        let stage2 = Arc::new(FakeStage2Mapper::new());
        bus.add_device(Arc::new(PciHostBridge::new())).unwrap();
        bus.add_device(Arc::new(PciDummyFunc0::new(0, 0x10))).unwrap();
        let dev_bdf = PciBdf::new(0, 0x10, 1);
        let dev = Arc::new(DummyShmPciDevice::new(dev_bdf, stage2.clone()));
        bus.add_device(dev).unwrap();

        let ecam = bus.ecam_device();
        let mmio32 = bus.mmio32_device();

        // Absent BDF returns all-1s.
        let absent = PciEcamDevice::encode_offset(PciBdf::new(0, 5, 0), 0);
        assert_eq!(ecam.read(absent, 4), 0xffff_ffff);
        assert_eq!(ecam.read(absent, 2), 0xffff);
        assert_eq!(ecam.read(absent, 1), 0xff);

        // Function 0 on slot 0x10 has Header Type multi-function bit 7 set.
        let fn0_ht = PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 0), 0x0e);
        assert_ne!(ecam.read(fn0_ht, 1) & 0x80, 0);

        // Device 00:10.1 vendor/device IDs readable via ECAM.
        let dev_id_off = PciEcamDevice::encode_offset(dev_bdf, 0x00);
        assert_eq!(ecam.read(dev_id_off, 4), 0x10f2_1af4);

        // 64-bit BAR 4 sizing probe (write all-1s to BAR4 and BAR5).
        let bar4_off = PciEcamDevice::encode_offset(dev_bdf, 0x20);
        let bar5_off = PciEcamDevice::encode_offset(dev_bdf, 0x24);
        ecam.write(bar4_off, 4, 0xffff_ffff);
        ecam.write(bar5_off, 4, 0xffff_ffff);
        // Size = 0x4_0000 -> mask_lo = 0xfffc_0000 | 0xC (64-bit prefetchable), mask_hi = 0xffff_ffff.
        assert_eq!(ecam.read(bar4_off, 4), 0xfffc_000c);
        assert_eq!(ecam.read(bar5_off, 4), 0xffff_ffff);
        assert!(stage2.mappings().is_empty());

        // Assign BAR 4 to PCIE_MMIO64_BASE + 0x10_0000 and enable PCI_COMMAND_MEMORY.
        let target_bar4 = PCIE_MMIO64_BASE + 0x10_0000;
        assert_eq!(target_bar4 % host_page_size() as u64, 0);
        ecam.write(bar4_off, 4, target_bar4 & 0xffff_ffff);
        ecam.write(bar5_off, 4, target_bar4 >> 32);
        let cmd_off = PciEcamDevice::encode_offset(dev_bdf, 0x04);
        ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

        // Verify Stage-2 mapping triggered for BAR 4!
        let maps = stage2.mappings();
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].1, target_bar4);
        assert_eq!(maps[0].2, 0x4_0000);
        assert!(maps[0].3);

        // Verify BAR 0 MMIO routing through mmio32 window.
        let bar0_ipa = bus.mapped_bar_ipa(dev_bdf, 0).expect("BAR 0 mapped");
        let rel = bar0_ipa - crate::layout::PCIE_MMIO32_BASE;
        assert_eq!(mmio32.read(rel, 4), 0x1234_5678);
        mmio32.write(rel, 4, 0xdead_beef);
        assert_eq!(mmio32.read(rel, 4), 0xdead_beef);

        // Relocate BAR 4 to PCIE_MMIO64_BASE + 0x20_0000 (disable -> reprogram -> enable).
        ecam.write(cmd_off, 2, 0);
        assert!(stage2.mappings().is_empty());
        let new_bar4 = PCIE_MMIO64_BASE + 0x20_0000;
        ecam.write(bar4_off, 4, new_bar4 & 0xffff_ffff);
        ecam.write(bar5_off, 4, new_bar4 >> 32);
        ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

        let maps2 = stage2.mappings();
        assert_eq!(maps2.len(), 1);
        assert_eq!(maps2[0].1, new_bar4);

        bus.reset_all();
        assert!(stage2.mappings().is_empty());
    }
}
