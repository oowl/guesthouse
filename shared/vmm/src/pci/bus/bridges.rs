// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Standard PCIe Host Bridge (`00:00.0`) and multi-function placeholder bridge (`00:<slot>.0`).

use super::{BarDef, PciBdf, PciDevice};

/// Minimal PCIe Host Bridge at `00:00.0` (`1b36:0008`, class `06:00:00`, matching QEMU `gpex-root`).
pub struct PciHostBridge {
    bdf: PciBdf,
    header: [u8; 64],
}

impl Default for PciHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PciHostBridge {
    pub fn new() -> Self {
        let mut h = [0u8; 64];
        h[0x00..0x02].copy_from_slice(&0x1b36u16.to_le_bytes()); // Red Hat / QEMU
        h[0x02..0x04].copy_from_slice(&0x0008u16.to_le_bytes()); // PCIe Host Bridge
        h[0x08] = 0x00; // rev
        h[0x09] = 0x00; // prog-if
        h[0x0a] = 0x00; // subclass (Host Bridge)
        h[0x0b] = 0x06; // class (Bridge)
        h[0x0e] = 0x00; // header type 0
        h[0x2c..0x2e].copy_from_slice(&0x1af4u16.to_le_bytes());
        h[0x2e..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        Self { bdf: PciBdf::new(0, 0, 0), header: h }
    }
}

impl PciDevice for PciHostBridge {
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

    fn reset(&self) {}
}

/// Minimal benign Function 0 bridge placeholder when `00:10.1` (`kosm-bus-pci`) is attached
/// without a companion GPU at `00:10.0`, ensuring EDK2 and Linux scan function 1.
pub struct PciDummyFunc0 {
    bdf: PciBdf,
    header: [u8; 64],
}

impl PciDummyFunc0 {
    pub fn new(bus: u8, dev: u8) -> Self {
        let mut h = [0u8; 64];
        h[0x00..0x02].copy_from_slice(&0x1af4u16.to_le_bytes());
        h[0x02..0x04].copy_from_slice(&0x10f0u16.to_le_bytes());
        h[0x0a] = 0x80; // Other bridge
        h[0x0b] = 0x06; // Bridge class
        h[0x0e] = 0x80; // Multi-function bit set
        Self { bdf: PciBdf::new(bus, dev, 0), header: h }
    }
}

impl PciDevice for PciDummyFunc0 {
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

    fn reset(&self) {}
}
