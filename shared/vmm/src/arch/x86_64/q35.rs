// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Q35 MCH and ICH9 LPC PCI functions. The platform supplies fixed ECAM and
//! PM I/O decoders. Firmware may probe and toggle their configuration bits,
//! but writing a new BAR base cannot move a live router region.

use std::sync::{Arc, Mutex, MutexGuard};

use super::layout::{PORT_PM_BASE, X86_PCIE_ECAM_BASE};
use super::smm::{SmmCoordinator, SmmMemoryLayout};
use crate::pci::{BarDef, PciBdf, PciDevice, read_le_bytes, write_le_bytes};

pub type Q35HostBridge = Q35Bridge<false>;
pub type Ich9LpcBridge = Q35Bridge<true>;

const EXT_TSEG_MBYTES: usize = 0x50;
const SMRAM: usize = 0x9d;
const D_OPEN: u8 = 0x40;
const D_CLS: u8 = 0x20;
const D_LCK: u8 = 0x10;
const G_SMRAME: u8 = 0x08;
const C_BASE_SEG: u8 = 0x02;
const ESMRAMC: usize = 0x9e;
const H_SMRAME: u8 = 0x80;
const E_SMERR: u8 = 0x40;
const SM_CACHE_L1_L2: u8 = 0x38;
const TSEG_SZ: u8 = 0x06;
const T_EN: u8 = 0x01;
const TSEGMB: usize = 0xac;
const GEN_PMCON_1: usize = 0xa0;
const SMI_LOCK: u8 = 0x10;

fn memory_layout(cfg: &[u8; 256], low_ram_size: u64) -> SmmMemoryLayout {
    let smram = cfg[SMRAM];
    let esmramc = cfg[ESMRAMC];
    let smram_enabled = smram & G_SMRAME != 0;
    let aseg_open = smram & (D_OPEN | D_CLS) == D_OPEN;
    let tseg_enabled = smram_enabled && esmramc & T_EN != 0;
    // T_EN only changes visibility. Keep the AS 0 slot boundary while TSEG is open.
    let tseg_size = if smram_enabled {
        let mib = match (esmramc & TSEG_SZ) >> 1 {
            0 => 1,
            1 => 2,
            2 => 8,
            _ => read_le_bytes(cfg, EXT_TSEG_MBYTES, 2),
        };
        mib << 20
    } else {
        0
    };
    SmmMemoryLayout {
        smram_enabled,
        smram_locked: smram & D_LCK != 0,
        aseg_visible_normal: !smram_enabled || aseg_open,
        tseg_base: low_ram_size.saturating_sub(tseg_size),
        tseg_size,
        tseg_visible_normal: !tseg_enabled,
    }
}

struct BridgeConfig {
    regs: [u8; 256],
    mch_updating: bool,
}

/// Both Q35 functions have a type-0 header with no PCI memory BARs.
pub struct Q35Bridge<const LPC: bool> {
    config: Mutex<BridgeConfig>,
    smm: Option<Arc<SmmCoordinator>>,
}

impl<const LPC: bool> Default for Q35Bridge<LPC> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const LPC: bool> Q35Bridge<LPC> {
    pub fn new() -> Self {
        Self::with_coordinator(None)
    }

    /// Attach the MCH or LPC function to the platform's shared SMM coordinator.
    pub fn new_with_smm(smm: Arc<SmmCoordinator>) -> Self {
        Self::with_coordinator(Some(smm))
    }

    fn with_coordinator(smm: Option<Arc<SmmCoordinator>>) -> Self {
        let regs = Self::initial_config(smm.as_deref());
        Self { config: Mutex::new(BridgeConfig { regs, mch_updating: false }), smm }
    }

    fn initial_config(smm: Option<&SmmCoordinator>) -> [u8; 256] {
        let mut cfg = [0; 256];
        cfg[..2].copy_from_slice(&0x8086u16.to_le_bytes());
        cfg[0x0b] = 0x06;
        if LPC {
            cfg[2..4].copy_from_slice(&0x2918u16.to_le_bytes());
            // I/O, memory and bus master are always on in this chip. The firmware takes the bridge for
            // one with a serial port behind it only then, and says each boot there.
            cfg[0x04] = 0x07;
            cfg[0x0a] = 1;
            cfg[0x0e] = 0x80; // Multifunction
            cfg[0x40..0x44].copy_from_slice(&(u32::from(PORT_PM_BASE) | 1).to_le_bytes());
            cfg[0x44] = 0x80; // ACPI_EN
            cfg[0xf0..0xf4].copy_from_slice(&0xfed1_c001u32.to_le_bytes()); // RCBA
        } else {
            cfg[2..4].copy_from_slice(&0x29c0u16.to_le_bytes());
            cfg[0x60..0x68].copy_from_slice(&(X86_PCIE_ECAM_BASE | 1).to_le_bytes());
            cfg[SMRAM] = C_BASE_SEG;
            if let Some(smm) = smm {
                // SmmAccessPei probes these read-only capability bits before using TSEG.
                cfg[ESMRAMC] = SM_CACHE_L1_L2;
                let low = smm.low_ram_size();
                write_le_bytes(&mut cfg, 0xa0, 2, low >> 26); // TOM in 64 MiB units
                write_le_bytes(&mut cfg, TSEGMB, 4, low);
                write_le_bytes(&mut cfg, 0xb0, 2, (low >> 20) << 4); // TOLUD[15:4]
            }
        }
        cfg
    }

    fn write_mch(&self, offset: usize, size: usize, val: u64) {
        let mut config = self.config.lock().unwrap();
        let cfg = &mut config.regs;
        let mut next = *cfg;
        let locked = cfg[SMRAM] & D_LCK != 0;
        for (i, &byte) in val.to_le_bytes().iter().take(size).enumerate() {
            let reg = offset + i;
            match reg {
                0x60 => {
                    // This independent register cannot overlap any SMRAM write.
                    cfg[reg] = (cfg[reg] & !1) | (byte & 1);
                    return;
                }
                0x50..=0x51 if !locked => next[reg] = byte,
                SMRAM if !locked => {
                    let mut bits = C_BASE_SEG | (byte & (D_OPEN | D_CLS | D_LCK | G_SMRAME));
                    if bits & (D_LCK | D_CLS) != 0 {
                        bits &= !D_OPEN;
                    }
                    next[reg] = bits;
                }
                ESMRAMC if self.smm.is_some() => {
                    cfg[reg] &= !(byte & E_SMERR); // W1C even after locking
                    next[reg] = cfg[reg];
                    if !locked {
                        let mask = H_SMRAME | TSEG_SZ | T_EN;
                        next[reg] = (next[reg] & !mask) | (byte & mask);
                    }
                }
                _ => {}
            }
        }

        let low = self.smm.as_ref().map_or(0, |smm| smm.low_ram_size());
        let ext = read_le_bytes(&next, EXT_TSEG_MBYTES, 2);
        let max = ((low / 4) >> 20).min(16);
        // OVMF can use the size returned by the query directly without a second write.
        if ext == 0xffff {
            write_le_bytes(&mut next, EXT_TSEG_MBYTES, 2, max);
        } else if ext == 0 || ext > max {
            next[0x50..0x52].copy_from_slice(&cfg[0x50..0x52]);
        }

        if next != *cfg {
            self.commit_mch(config, next, false);
        }
    }

    fn commit_mch(&self, mut config: MutexGuard<'_, BridgeConfig>, mut next: [u8; 256], reset: bool) {
        let Some(smm) = &self.smm else {
            config.regs = next;
            return;
        };
        if config.mch_updating {
            config.regs[ESMRAMC] |= E_SMERR;
            return;
        }
        let low = smm.low_ram_size();
        let layout = memory_layout(&next, low);
        write_le_bytes(&mut next, TSEGMB, 4, layout.tseg_base);
        if !reset && layout == memory_layout(&config.regs, low) {
            config.regs = next;
            return;
        }

        // Peers must finish their config exits before the mapper can park them.
        // Reserve the SMRAM registers, leaving reads and independent writes live.
        config.mch_updating = true;
        drop(config);
        let result = if reset { smm.reset_mch() } else { smm.apply_layout(layout) };
        let mut config = self.config.lock().unwrap();
        config.mch_updating = false;
        if result.is_err() {
            // Never advertise a successful close/lock when the mapping failed.
            config.regs[ESMRAMC] |= E_SMERR;
            return;
        }
        if !reset {
            // Preserve ECAM and W1C/error changes made while the lock was released.
            next[0x60] = config.regs[0x60];
            next[ESMRAMC] = (next[ESMRAMC] & !E_SMERR) | (config.regs[ESMRAMC] & E_SMERR);
        }
        config.regs = next;
    }
}

impl<const LPC: bool> PciDevice for Q35Bridge<LPC> {
    fn bdf(&self) -> PciBdf {
        PciBdf::new(0, if LPC { 31 } else { 0 }, 0)
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        read_le_bytes(&self.config.lock().unwrap().regs, usize::from(offset), size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if !LPC {
            self.write_mch(usize::from(offset), size, val);
            return;
        }
        let mut config = self.config.lock().unwrap();
        let cfg = &mut config.regs;
        for (i, &byte) in val.to_le_bytes().iter().take(size).enumerate() {
            let reg = usize::from(offset) + i;
            let mask = match reg {
                0xf0 => 1,
                0x44 => 0x87,
                GEN_PMCON_1 if byte & SMI_LOCK != 0 => {
                    if let Some(smm) = &self.smm {
                        smm.lock_smi_en();
                    }
                    SMI_LOCK
                }
                _ => continue,
            };
            cfg[reg] = (cfg[reg] & !mask) | (byte & mask);
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &[]
    }
    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }
    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}

    fn reset(&self) {
        let mut config = self.config.lock().unwrap();
        let initial = Self::initial_config(self.smm.as_deref());
        if !LPC {
            self.commit_mch(config, initial, true);
            return;
        }
        if let Some(smm) = &self.smm {
            smm.reset_lpc();
        }
        config.regs = initial;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::PciBus;

    /// EDK2 takes the bridge for one with a serial port only with these on, and says each boot there.
    #[test]
    fn the_lpc_bridge_has_its_decoders_on_whatever_is_written_and_after_a_reset() {
        let bus = PciBus::new();
        let bridge = Arc::new(Ich9LpcBridge::new());
        let bdf = bridge.bdf();
        bus.add_device(bridge).unwrap();
        assert_eq!(bus.config_read(bdf, 0x04, 2), 0x0007);
        bus.config_write(bdf, 0x04, 2, 0x0400);
        assert_eq!(bus.config_read(bdf, 0x04, 4), 0x0407);
        bus.reset_all();
        assert_eq!(bus.config_read(bdf, 0x04, 2), 0x0007);
    }
}
