// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `gpupv-render` synthetic PCIe render adapter (`1414:008E` or vendor-identified GPU-PV PCI ID)
//! exposing config-space offsets `192..224` (vGPU GUID, version, host LUID, hostcaps) to Windows.

use std::sync::Mutex;

use crate::devices::vmbus::VmbusGuid;
use crate::pci::bus::{
    BarDef, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciDevice,
};

pub const GPUPV_RENDER_DEFAULT_VENDOR_ID: u16 = 0x1414;
pub const GPUPV_RENDER_DEFAULT_DEVICE_ID: u16 = 0x008E;
/// What QEMU gives the device, which sets no subsystem of its own. Windows tells devices apart by these too:
/// with others, a machine that changes from one VMM to the other finds a new card, and sets it up again.
const SUBSYSTEM_VENDOR_ID: u16 = 0x1af4;
const SUBSYSTEM_DEVICE_ID: u16 = 0x1100;
pub const GPUPV_RENDER_DEFAULT_LUID: u64 = 0x0000_0001_0000_0abc;
pub const GPUPV_RENDER_DEFAULT_VERSION: u32 = 43;
pub const GPUPV_RENDER_DEFAULT_HOSTCAPS: u32 = 1;

/// Configuration for the `gpupv-render` PCI device function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpupvRenderConfig {
    pub bdf: PciBdf,
    pub vendor_id: u16,
    pub device_id: u16,
    pub luid: u64,
    pub version: u32,
    pub hostcaps: u32,
    pub instance_guid: VmbusGuid,
}

impl GpupvRenderConfig {
    pub fn default_at(bdf: PciBdf) -> Self {
        Self {
            bdf,
            vendor_id: GPUPV_RENDER_DEFAULT_VENDOR_ID,
            device_id: GPUPV_RENDER_DEFAULT_DEVICE_ID,
            luid: GPUPV_RENDER_DEFAULT_LUID,
            version: GPUPV_RENDER_DEFAULT_VERSION,
            hostcaps: GPUPV_RENDER_DEFAULT_HOSTCAPS,
            instance_guid: VmbusGuid::from_fields(
                0x7a1e_2f30,
                0x4c55,
                0x4d6e,
                [0x9f, 0x10, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab],
            ),
        }
    }
}

const CHANNEL: usize = 0xc0;
const VERSION: usize = 0xd0;
const LUID: usize = 0xd4;
const HOSTCAPS: usize = 0xdc;
const END: usize = 0xe0;
const COMMAND_MASK: u16 = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE;

/// Synthetic PCIe Display 3D (`0x0302`) function paired with the GPU-PV VMBus vGPU channel.
pub struct GpupvRenderPci {
    cfg: GpupvRenderConfig,
    config: Mutex<[u8; END]>,
}

impl GpupvRenderPci {
    pub fn new(cfg: GpupvRenderConfig) -> Self {
        let config = Mutex::new(Self::power_on_config(&cfg));
        Self { cfg, config }
    }

    fn power_on_config(cfg: &GpupvRenderConfig) -> [u8; END] {
        let mut bytes = [0; END];
        bytes[0..2].copy_from_slice(&cfg.vendor_id.to_le_bytes());
        bytes[2..4].copy_from_slice(&cfg.device_id.to_le_bytes());
        bytes[0x0a..0x0c].copy_from_slice(&0x0302u16.to_le_bytes());
        bytes[0x2c..0x2e].copy_from_slice(&SUBSYSTEM_VENDOR_ID.to_le_bytes());
        bytes[0x2e..0x30].copy_from_slice(&SUBSYSTEM_DEVICE_ID.to_le_bytes());
        bytes[CHANNEL..VERSION].copy_from_slice(cfg.instance_guid.as_bytes());
        bytes[VERSION..LUID].copy_from_slice(&cfg.version.to_le_bytes());
        bytes[LUID..HOSTCAPS].copy_from_slice(&cfg.luid.to_le_bytes());
        bytes[HOSTCAPS..END].copy_from_slice(&cfg.hostcaps.to_le_bytes());
        bytes
    }
}

impl PciDevice for GpupvRenderPci {
    fn bdf(&self) -> PciBdf {
        self.cfg.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        crate::pci::read_le_bytes(&*self.config.lock().unwrap(), usize::from(offset), size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        let mut bytes = self.config.lock().unwrap();
        if usize::from(offset) == VERSION && size == 4 {
            bytes[VERSION..LUID].copy_from_slice(&(val as u32).to_le_bytes());
            return;
        }
        for (i, byte) in val.to_le_bytes().into_iter().take(size).enumerate() {
            let pos = usize::from(offset) + i;
            match pos {
                4 | 5 => bytes[pos] = byte & COMMAND_MASK.to_le_bytes()[pos - 4],
                0x0c | 0x3c => bytes[pos] = byte,
                // No status errors to clear. Writes over the host LUID are guest capabilities.
                _ => {}
            }
        }
    }

    fn on_command_changed(&self, command: u16) {
        self.config_write(4, 2, u64::from(command));
    }

    fn bar_defs(&self) -> &[BarDef] {
        &[]
    }

    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}

    fn reset(&self) {
        *self.config.lock().unwrap() = Self::power_on_config(&self.cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::PciBus;
    use std::sync::Arc;

    const BDF: PciBdf = PciBdf::new(0, 7, 0);

    #[test]
    fn default_header_and_dxg_registers_in_all_access_widths() {
        let dev = GpupvRenderPci::new(GpupvRenderConfig::default_at(BDF));
        assert_eq!(dev.bdf(), BDF);
        assert!(dev.bar_defs().is_empty());
        let mut expected = [0u8; 228];
        expected[0..4].copy_from_slice(&[0x14, 0x14, 0x8e, 0]);
        expected[10..12].copy_from_slice(&[2, 3]);
        expected[44..48].copy_from_slice(&[0xf4, 0x1a, 0, 0x11]);
        expected[192..208].copy_from_slice(&[
            0x30, 0x2f, 0x1e, 0x7a, 0x55, 0x4c, 0x6e, 0x4d, 0x9f, 0x10, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
        ]);
        expected[208] = 43;
        expected[212..220].copy_from_slice(&[0xbc, 0x0a, 0, 0, 1, 0, 0, 0]);
        expected[220] = 1;
        for offset in 0..=224 {
            for size in [1, 2, 4] {
                assert_eq!(
                    &dev.config_read(offset, size).to_le_bytes()[..size],
                    &expected[usize::from(offset)..][..size],
                    "offset {offset}, size {size}"
                );
            }
        }
        assert_eq!(dev.config_read(4095, 4), 0);
    }

    #[test]
    fn negotiation_requires_a_version_dword_and_reset_restores_the_config() {
        let mut cfg = GpupvRenderConfig::default_at(BDF);
        cfg.version = 0x1122_3344;
        cfg.instance_guid = VmbusGuid([0xab; 16]);
        cfg.luid = 0xaabb_ccdd_1234_5678;
        cfg.hostcaps = 0x5555_6666;
        let dev = GpupvRenderPci::new(cfg.clone());
        for width in [1, 2, 4] {
            for offset in (192..224).step_by(width) {
                dev.config_write(offset, width, u64::MAX);
            }
        }
        assert_eq!(dev.config_read(192, 8), 0xabab_abab_abab_abab);
        assert_eq!(dev.config_read(200, 8), 0xabab_abab_abab_abab);
        assert_eq!(dev.config_read(212, 8), cfg.luid);
        assert_eq!(dev.config_read(220, 4), u64::from(cfg.hostcaps));
        dev.config_write(208, 4, 0xaabb_ccdd);
        assert_eq!(dev.config_read(208, 4), 0xaabb_ccdd);
        for (offset, size) in [(207, 4), (208, 1), (208, 2), (208, 8), (209, 1), (210, 2), (211, 1), (211, 4)]
        {
            dev.config_write(offset, size, 0);
            assert_eq!(dev.config_read(208, 4), 0xaabb_ccdd, "offset {offset}, size {size}");
        }
        assert_eq!(dev.config_read(212, 8), cfg.luid);
        dev.reset();
        assert_eq!(dev.config_read(208, 4), u64::from(cfg.version));
        assert_eq!(dev.config_read(212, 8), cfg.luid);
    }

    #[test]
    fn vendor_matched_ids_and_pci_enumeration() {
        for (vendor_id, device_id) in [(0x10de, 0x2684), (0x1002, 0x744c), (0x8086, 0x56a0)] {
            let cfg = GpupvRenderConfig { vendor_id, device_id, ..GpupvRenderConfig::default_at(BDF) };
            let dev = Arc::new(GpupvRenderPci::new(cfg));
            dev.config_write(4, 1, 6);
            dev.config_write(5, 1, 4);
            assert_eq!(dev.config_read(4, 4), 0x406);
            dev.reset();
            assert_eq!(dev.config_read(4, 4), 0);
            let bus = PciBus::new();
            bus.add_device(dev.clone()).unwrap();
            // The subsystem is the one Windows knows the card by on QEMU, whatever the vendor.
            for (reg, vendor, device) in [(0, vendor_id, device_id), (0x2c, 0x1af4, 0x1100)] {
                bus.config_write(BDF, reg, 4, u64::MAX);
                assert_eq!(bus.config_read(BDF, reg, 2), u64::from(vendor));
                assert_eq!(bus.config_read(BDF, reg + 2, 2), u64::from(device));
            }
            bus.config_write(BDF, 4, 4, u64::MAX);
            assert_eq!(bus.config_read(BDF, 4, 4), 0x406);
            assert_eq!(dev.config_read(4, 4), 0x406);
            for bar in (0x10..0x28).step_by(4) {
                bus.config_write(BDF, bar, 4, u64::MAX);
                assert_eq!(bus.config_read(BDF, bar, 4), 0);
            }
        }
    }
}
