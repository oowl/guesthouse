// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! PCIe bus, device trait, BAR sizing/relocation engine, multi-function header bit
//! management, and active MMIO BAR routing table.

use crate::layout::{IpaLayout, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, host_page_size};
use crate::pci::ecam::{PciEcamDevice, PciMmioWindow};
use crate::traits::MmioDevice;
use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const PCI_COMMAND_MEMORY: u16 = 1 << 1;
pub const PCI_COMMAND_MASTER: u16 = 1 << 2;
pub const PCI_COMMAND_INTX_DISABLE: u16 = 1 << 10;
const PCI_COMMAND_WRITABLE_MASK: u16 = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE;

/// PCI Bus / Device / Function address (`bus:dev.func`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciBdf {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

impl PciBdf {
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        Self { bus, dev, func }
    }

    /// PCI requester ID carried by MSI and MSI-X messages.
    pub const fn requester_id(self) -> u32 {
        ((self.bus as u32) << 8) | ((self.dev as u32) << 3) | self.func as u32
    }
}

/// Memory BAR addressing type.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BarKind {
    /// 32-bit non-prefetchable MMIO BAR (flags `0x0`).
    Mem32,
    /// 64-bit MMIO BAR occupying slots `index` and `index + 1` (flags `0x4` or `0xC`).
    Mem64 { prefetchable: bool },
}

impl BarKind {
    pub const fn is_64bit(self) -> bool {
        matches!(self, Self::Mem64 { .. })
    }

    pub const fn is_prefetchable(self) -> bool {
        matches!(self, Self::Mem64 { prefetchable: true })
    }

    pub const fn flags_low(self) -> u32 {
        match self {
            Self::Mem32 => 0x0,
            Self::Mem64 { prefetchable: false } => 0x4,
            Self::Mem64 { prefetchable: true } => 0xc,
        }
    }
}

/// Static declaration of one PCI Base Address Register owned by a [`PciDevice`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BarDef {
    pub index: u8,
    pub size: u64,
    pub kind: BarKind,
}

/// Thread-safe PCIe endpoint or bridge registered on a [`PciBus`].
pub trait PciDevice: Send + Sync {
    fn bdf(&self) -> PciBdf;

    /// Read `size` (`1`, `2`, or `4`) bytes from PCI configuration space at `offset` (`0..4096`). The bus
    /// has the Command register, and what a device answers there are bits it doesn't let go of.
    fn config_read(&self, offset: u16, size: usize) -> u64;

    /// Write `size` (`1`, `2`, or `4`) bytes to PCI configuration space at `offset` (`0..4096`).
    fn config_write(&self, offset: u16, size: usize, val: u64);

    /// Declare this device's BARs (sizes must be powers of 2 >= 4096).
    fn bar_defs(&self) -> &[BarDef];

    /// Read from BAR `bar` at byte offset `offset` relative to the BAR's current IPA.
    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64;

    /// Write to BAR `bar` at byte offset `offset` relative to the BAR's current IPA.
    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64);

    /// Invoked after BAR `bar` becomes actively mapped at guest physical address `ipa`
    /// (used by Stage-2 direct-SHM devices such as `KosmBusPci` BAR 4).
    fn on_bar_mapped(&self, _bar: u8, _ipa: u64) {}

    /// Invoked right before BAR `bar` is unmapped from `old_ipa` (relocation, disable, or reset).
    fn on_bar_unmapped(&self, _bar: u8, _old_ipa: u64) {}

    /// Invoked whenever the PCI Command register (`0x04`) changes.
    fn on_command_changed(&self, _command: u16) {}

    /// Expansion ROM size in bytes (`0` if absent; otherwise a power of 2 >= 4096).
    fn rom_size(&self) -> u32 {
        0
    }

    /// Read `size` (`1`, `2`, `4`, or `8`) bytes from the PCI Expansion ROM at `offset`.
    fn rom_read(&self, _offset: u64, _size: usize) -> u64 {
        0
    }

    /// Reset internal device state to power-on defaults.
    fn reset(&self);

    /// After [`Self::reset`], wait until nothing the device had under way can still reach guest
    /// memory. An error says that this is not certain. Only for devices whose `reset` returns
    /// before that.
    fn wait_quiet(&self, _timeout: Duration) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ActiveRegionKind {
    Bar(u8),
    Rom,
}

#[derive(Clone)]
struct ActiveBarMapping {
    ipa: u64,
    size: u64,
    kind: ActiveRegionKind,
    dev: Arc<dyn PciDevice>,
}

struct BarSlotState {
    def: BarDef,
    mask_lo: u32,
    mask_hi: u32,
    mapped_ipa: Option<u64>,
}

struct DeviceSlot {
    dev: Arc<dyn PciDevice>,
    command: u16,
    /// Raw PCI BAR registers `0x10..0x28` (6 dwords).
    bar_regs: [u32; 6],
    initial_bar_regs: [u32; 6],
    /// Indexed BAR definitions & current live mapping state.
    bars: Vec<BarSlotState>,
    /// Expansion ROM BAR (`0x30..0x34`) state (size `0` when absent).
    rom_size: u32,
    rom_mask: u32,
    rom_bar_reg: u32,
    initial_rom_bar_reg: u32,
    rom_mapped_ipa: Option<u64>,
    /// True when `bdf.func == 0` and at least one sibling function `1..7` exists in the same slot.
    is_multifunc_fn0: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct PciBarWindows {
    mmio32_base: u64,
    mmio32_size: u64,
    mmio64_base: u64,
    mmio64_size: u64,
}

impl PciBarWindows {
    #[inline]
    const fn mmio32_end(self) -> u64 {
        self.mmio32_base + self.mmio32_size
    }

    #[inline]
    const fn mmio64_end(self) -> u64 {
        self.mmio64_base + self.mmio64_size
    }

    #[inline]
    const fn contains_mmio32(self, start: u64, end: u64) -> bool {
        self.mmio32_size > 0 && start >= self.mmio32_base && end <= self.mmio32_end()
    }

    #[inline]
    const fn contains_mmio64(self, start: u64, end: u64) -> bool {
        self.mmio64_size > 0 && start >= self.mmio64_base && end <= self.mmio64_end()
    }
}

impl DeviceSlot {
    fn compute_desired_ipa(&self, bar: &BarSlotState, windows: PciBarWindows) -> Option<u64> {
        if (self.command & PCI_COMMAND_MEMORY) == 0 {
            return None;
        }
        let idx = usize::from(bar.def.index);
        let lo = self.bar_regs[idx] & !0xf;
        let (addr, is_probe) = if bar.def.kind.is_64bit() {
            let hi = self.bar_regs[idx + 1];
            let full = (u64::from(hi) << 32) | u64::from(lo);
            let probe = lo == bar.mask_lo && hi == bar.mask_hi;
            (full, probe)
        } else {
            let probe = lo == bar.mask_lo;
            (u64::from(lo), probe)
        };
        if addr == 0 || is_probe {
            return None;
        }
        let end = addr.checked_add(bar.def.size)?;
        let in_mmio32 = windows.contains_mmio32(addr, end);
        let in_mmio64 = windows.contains_mmio64(addr, end);
        if in_mmio32 || in_mmio64 { Some(addr) } else { None }
    }

    fn compute_desired_rom_ipa(&self, windows: PciBarWindows) -> Option<u64> {
        if self.rom_size == 0 || (self.command & PCI_COMMAND_MEMORY) == 0 || (self.rom_bar_reg & 1) == 0 {
            return None;
        }
        let base = self.rom_bar_reg & self.rom_mask;
        if base == 0 || base == self.rom_mask {
            return None;
        }
        let addr = u64::from(base);
        let end = addr.checked_add(u64::from(self.rom_size))?;
        if windows.contains_mmio32(addr, end) { Some(addr) } else { None }
    }
}

#[cfg(test)]
struct LiveSnapshotToken(Arc<AtomicUsize>);

#[cfg(test)]
impl LiveSnapshotToken {
    fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(counter))
    }
}

#[cfg(test)]
impl Drop for LiveSnapshotToken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct BarSnapshot {
    entries: Box<[ActiveBarMapping]>,
    #[cfg(test)]
    _live: LiveSnapshotToken,
}

struct PciBusInner {
    devices: BTreeMap<PciBdf, DeviceSlot>,
    active_bars: Vec<ActiveBarMapping>,
    #[cfg(test)]
    live_snapshots: Arc<AtomicUsize>,
    next_mmio32: u64,
    next_mmio64: u64,
}

impl PciBusInner {
    fn rebuild_active_bars(&mut self) -> BarSnapshot {
        self.active_bars.clear();
        for slot in self.devices.values() {
            for bar in &slot.bars {
                if let Some(ipa) = bar.mapped_ipa {
                    self.active_bars.push(ActiveBarMapping {
                        ipa,
                        size: bar.def.size,
                        kind: ActiveRegionKind::Bar(bar.def.index),
                        dev: Arc::clone(&slot.dev),
                    });
                }
            }
            if let Some(ipa) = slot.rom_mapped_ipa {
                self.active_bars.push(ActiveBarMapping {
                    ipa,
                    size: u64::from(slot.rom_size),
                    kind: ActiveRegionKind::Rom,
                    dev: Arc::clone(&slot.dev),
                });
            }
        }
        self.active_bars.sort_by_key(|m| m.ipa);
        self.build_snapshot()
    }

    fn build_snapshot(&self) -> BarSnapshot {
        BarSnapshot {
            entries: self.active_bars.clone().into_boxed_slice(),
            #[cfg(test)]
            _live: LiveSnapshotToken::new(&self.live_snapshots),
        }
    }

    fn collect_other_occupied_ranges(&self, exclude_bdf: PciBdf) -> Vec<(u64, u64)> {
        let mut occupied = Vec::new();
        for (&bdf, slot) in &self.devices {
            if bdf == exclude_bdf {
                continue;
            }
            for bar in &slot.bars {
                if let Some(ipa) = bar.mapped_ipa
                    && let Some(end) = ipa.checked_add(bar.def.size)
                {
                    occupied.push((ipa, end));
                }
            }
            if let Some(ipa) = slot.rom_mapped_ipa
                && let Some(end) = ipa.checked_add(u64::from(slot.rom_size))
            {
                occupied.push((ipa, end));
            }
        }
        occupied
    }

    fn update_multifunc_flags(&mut self) {
        let keys: Vec<PciBdf> = self.devices.keys().copied().collect();
        for bdf in &keys {
            if bdf.func == 0 {
                let has_higher = keys.iter().any(|o| o.bus == bdf.bus && o.dev == bdf.dev && o.func > 0);
                if let Some(slot) = self.devices.get_mut(bdf) {
                    slot.is_multifunc_fn0 = has_higher;
                }
            }
        }
    }
}

/// Root PCIe bus owning devices, ECAM dispatch, dynamic BAR assignment, and Stage-2 BAR callbacks.
pub struct PciBus {
    windows: PciBarWindows,
    /// Serializes PCI command/BAR/ROM Stage-2 transitions and snapshot publications so concurrent
    /// vCPUs cannot reorder `on_bar_unmapped`/`on_bar_mapped` callbacks. Never taken on MMIO.
    bar_transition_lock: Mutex<()>,
    inner: RwLock<PciBusInner>,
    /// Immutable sorted BAR snapshot published on ECAM BAR mutations and read lock-free on MMIO.
    bar_snap: SnapshotCell<BarSnapshot>,
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new()
    }
}

impl PciBus {
    pub fn new() -> Self {
        Self::with_layout(IpaLayout::IPA40)
    }

    /// Create a [`PciBus`] whose 64-bit BAR window is the one of `layout`.
    pub fn with_layout(layout: IpaLayout) -> Self {
        Self::new_with_windows(
            PCIE_MMIO32_BASE,
            PCIE_MMIO32_SIZE,
            layout.pcie_mmio64_base,
            layout.pcie_mmio64_size,
        )
    }

    /// Create a [`PciBus`] configured with explicit 32-bit and 64-bit PCIe BAR MMIO windows
    /// (used on x86_64 Q35 where BAR apertures differ from ARM64 `virt`).
    pub fn new_with_windows(mmio32_base: u64, mmio32_size: u64, mmio64_base: u64, mmio64_size: u64) -> Self {
        assert!(mmio32_base.checked_add(mmio32_size).is_some(), "PCIe MMIO32 window overflows u64");
        assert!(mmio64_base.checked_add(mmio64_size).is_some(), "PCIe MMIO64 window overflows u64");
        #[cfg(test)]
        let live_snapshots = Arc::new(AtomicUsize::new(0));
        let initial = BarSnapshot {
            entries: Box::new([]),
            #[cfg(test)]
            _live: LiveSnapshotToken::new(&live_snapshots),
        };
        Self {
            windows: PciBarWindows { mmio32_base, mmio32_size, mmio64_base, mmio64_size },
            bar_transition_lock: Mutex::new(()),
            inner: RwLock::new(PciBusInner {
                devices: BTreeMap::new(),
                active_bars: Vec::new(),
                #[cfg(test)]
                live_snapshots,
                next_mmio32: mmio32_base,
                next_mmio64: mmio64_base,
            }),
            bar_snap: SnapshotCell::new(initial),
        }
    }

    /// Configured 32-bit PCIe MMIO window `(base, size)`.
    #[inline]
    pub const fn mmio32_window(&self) -> (u64, u64) {
        (self.windows.mmio32_base, self.windows.mmio32_size)
    }

    /// Configured 64-bit PCIe MMIO window `(base, size)`.
    #[inline]
    pub const fn mmio64_window(&self) -> (u64, u64) {
        (self.windows.mmio64_base, self.windows.mmio64_size)
    }

    /// Attach a [`PciDevice`] at its declared BDF, pre-assigning non-overlapping initial BARs
    /// in `PCIE_MMIO32` / `PCIE_MMIO64` and setting Header Type bit 7 on function 0 when
    /// multiple functions share a slot.
    pub fn add_device(&self, dev: Arc<dyn PciDevice>) -> Result<(), String> {
        let bdf = dev.bdf();
        let defs = dev.bar_defs();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.devices.contains_key(&bdf) {
            return Err(format!("duplicate PCI device at {:02x}:{:02x}.{}", bdf.bus, bdf.dev, bdf.func));
        }

        let mut bar_regs = [0u32; 6];
        let mut used_bar_slots = [false; 6];
        let mut bars = Vec::with_capacity(defs.len());

        for &def in defs {
            if !def.size.is_power_of_two() || def.size < 4096 {
                return Err(format!(
                    "PCI BAR {} size 0x{:x} must be a power of 2 >= 4096",
                    def.index, def.size
                ));
            }
            let idx = usize::from(def.index);
            if idx >= 6 || (def.kind.is_64bit() && idx >= 5) {
                return Err(format!("PCI BAR {} index out of range", def.index));
            }
            if used_bar_slots[idx] || (def.kind.is_64bit() && used_bar_slots[idx + 1]) {
                return Err(format!("PCI BAR {} overlaps another BAR slot on {bdf:?}", def.index));
            }
            used_bar_slots[idx] = true;
            if def.kind.is_64bit() {
                used_bar_slots[idx + 1] = true;
            }

            let align = def.size.max(host_page_size() as u64);
            let initial_ipa = if def.kind.is_prefetchable() {
                let addr = align_up(guard.next_mmio64, align);
                let end = addr.checked_add(def.size).ok_or_else(|| "PCIE_MMIO64 overflow".to_string())?;
                if !self.windows.contains_mmio64(addr, end) {
                    return Err("PCIE_MMIO64 window exhausted".to_string());
                }
                guard.next_mmio64 = end;
                addr
            } else {
                let addr = align_up(guard.next_mmio32, align);
                let end = addr.checked_add(def.size).ok_or_else(|| "PCIE_MMIO32 overflow".to_string())?;
                if !self.windows.contains_mmio32(addr, end) {
                    return Err("PCIE_MMIO32 window exhausted".to_string());
                }
                guard.next_mmio32 = end;
                addr
            };

            let full_mask = !(def.size - 1);
            let mask_lo = (full_mask as u32) & !0xf;
            let mask_hi = (full_mask >> 32) as u32;

            bar_regs[idx] = ((initial_ipa as u32) & !0xf) | def.kind.flags_low();
            if def.kind.is_64bit() {
                bar_regs[idx + 1] = (initial_ipa >> 32) as u32;
            }
            bars.push(BarSlotState { def, mask_lo, mask_hi, mapped_ipa: None });
        }

        let rom_size = dev.rom_size();
        let (rom_mask, rom_bar_reg) = if rom_size > 0 {
            if !rom_size.is_power_of_two() || rom_size < 4096 {
                return Err(format!("PCI Expansion ROM size 0x{rom_size:x} must be a power of 2 >= 4096"));
            }
            let size_u64 = u64::from(rom_size);
            let align = size_u64.max(host_page_size() as u64);
            let addr = align_up(guard.next_mmio32, align);
            let end = addr
                .checked_add(size_u64)
                .ok_or_else(|| "PCIE_MMIO32 overflow for Expansion ROM".to_string())?;
            if !self.windows.contains_mmio32(addr, end) {
                return Err("PCIE_MMIO32 window exhausted for Expansion ROM".to_string());
            }
            guard.next_mmio32 = end;
            let mask = !(rom_size - 1);
            // Expansion ROM starts disabled (enable bit 0 = 0).
            (mask, (addr as u32) & mask)
        } else {
            (0, 0)
        };

        guard.devices.insert(
            bdf,
            DeviceSlot {
                dev,
                command: 0,
                bar_regs,
                initial_bar_regs: bar_regs,
                bars,
                rom_size,
                rom_mask,
                rom_bar_reg,
                initial_rom_bar_reg: rom_bar_reg,
                rom_mapped_ipa: None,
                is_multifunc_fn0: false,
            },
        );
        guard.update_multifunc_flags();
        Ok(())
    }

    /// Return the ECAM [`MmioDevice`] adapter covering [`crate::layout::PCIE_ECAM_BASE`].
    pub fn ecam_device(self: &Arc<Self>) -> Arc<dyn MmioDevice> {
        Arc::new(PciEcamDevice::new(Arc::clone(self)))
    }

    /// Return the 32-bit PCIe MMIO window [`MmioDevice`] adapter.
    pub fn mmio32_device(self: &Arc<Self>) -> Arc<dyn MmioDevice> {
        Arc::new(PciMmioWindow::new(Arc::clone(self), self.windows.mmio32_base, "pcie-mmio32"))
    }

    /// Return the 64-bit PCIe MMIO window [`MmioDevice`] adapter.
    pub fn mmio64_device(self: &Arc<Self>) -> Arc<dyn MmioDevice> {
        Arc::new(PciMmioWindow::new(Arc::clone(self), self.windows.mmio64_base, "pcie-mmio64"))
    }

    /// Read from PCI configuration space for `bdf` at register `reg` (`0..4096`).
    pub fn config_read(&self, bdf: PciBdf, reg: u16, size: usize) -> u64 {
        let size = size.clamp(1, 4);
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = guard.devices.get(&bdf) else {
            return match size {
                1 => 0xff,
                2 => 0xffff,
                4 => 0xffff_ffff,
                _ => u64::MAX,
            };
        };

        let mut bytes = slot.dev.config_read(reg, size).to_le_bytes();
        let cmd_bytes = slot.command.to_le_bytes();
        for (i, byte_slot) in bytes.iter_mut().take(size).enumerate() {
            let pos = reg.saturating_add(i as u16);
            match pos {
                0x04 => *byte_slot |= cmd_bytes[0],
                0x05 => *byte_slot |= cmd_bytes[1],
                0x0e if slot.is_multifunc_fn0 => *byte_slot |= 0x80,
                0x10..=0x27 => {
                    let bar_idx = usize::from((pos - 0x10) / 4);
                    let lane = usize::from((pos - 0x10) % 4);
                    *byte_slot = slot.bar_regs[bar_idx].to_le_bytes()[lane];
                }
                0x30..=0x33 if slot.rom_size > 0 => {
                    let lane = usize::from(pos - 0x30);
                    *byte_slot = slot.rom_bar_reg.to_le_bytes()[lane];
                }
                _ => {}
            }
        }
        u64::from_le_bytes(bytes)
    }

    /// Write to PCI configuration space for `bdf` at register `reg` (`0..4096`).
    pub fn config_write(&self, bdf: PciBdf, reg: u16, size: usize, value: u64) {
        let size = size.clamp(1, 4);
        let touches_bus_regs = (0..size).any(|i| {
            let pos = reg.saturating_add(i as u16);
            matches!(pos, 0x04..=0x05 | 0x10..=0x27 | 0x30..=0x33)
        });

        if !touches_bus_regs {
            let dev = {
                let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
                guard.devices.get(&bdf).map(|slot| Arc::clone(&slot.dev))
            };
            if let Some(dev) = dev {
                dev.config_write(reg, size, value);
            }
            return;
        }

        let mut cmd_notify: Option<(Arc<dyn PciDevice>, u16)> = None;
        let mut forward_dev: Option<Arc<dyn PciDevice>> = None;

        {
            let _transition = self.bar_transition_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut unmap_ops: Vec<(Arc<dyn PciDevice>, u8, u64)> = Vec::new();
            let mut map_ops: Vec<(Arc<dyn PciDevice>, u8, u64)> = Vec::new();
            let mut next_snapshot: Option<BarSnapshot> = None;

            {
                let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
                if !guard.devices.contains_key(&bdf) {
                    return;
                }

                let mut occupied = guard.collect_other_occupied_ranges(bdf);
                let mut mapping_changed = false;

                if let Some(slot) = guard.devices.get_mut(&bdf) {
                    let val_bytes = value.to_le_bytes();
                    let mut cmd_bytes = slot.command.to_le_bytes();
                    let mut cmd_changed = false;
                    let mut bars_touched = false;
                    let mut rom_touched = false;

                    for (i, &b) in val_bytes.iter().take(size).enumerate() {
                        let pos = reg.saturating_add(i as u16);
                        match pos {
                            0x04 => {
                                cmd_bytes[0] = b;
                                cmd_changed = true;
                            }
                            0x05 => {
                                cmd_bytes[1] = b;
                                cmd_changed = true;
                            }
                            0x10..=0x27 => {
                                let bar_idx = usize::from((pos - 0x10) / 4);
                                let lane = usize::from((pos - 0x10) % 4);
                                let mut reg_bytes = slot.bar_regs[bar_idx].to_le_bytes();
                                reg_bytes[lane] = b;
                                slot.bar_regs[bar_idx] = u32::from_le_bytes(reg_bytes);
                                bars_touched = true;
                            }
                            0x30..=0x33 if slot.rom_size > 0 => {
                                let lane = usize::from(pos - 0x30);
                                let mut reg_bytes = slot.rom_bar_reg.to_le_bytes();
                                reg_bytes[lane] = b;
                                slot.rom_bar_reg = u32::from_le_bytes(reg_bytes);
                                rom_touched = true;
                            }
                            _ => {}
                        }
                    }

                    if cmd_changed {
                        let new_cmd = u16::from_le_bytes(cmd_bytes) & PCI_COMMAND_WRITABLE_MASK;
                        if new_cmd != slot.command {
                            slot.command = new_cmd;
                            cmd_notify = Some((Arc::clone(&slot.dev), new_cmd));
                            bars_touched = true;
                            if slot.rom_size > 0 {
                                rom_touched = true;
                            }
                        }
                    }

                    if bars_touched || rom_touched {
                        if bars_touched {
                            // Re-apply BAR size masks and immutable type flags to every BAR register.
                            let mut defined_mask = [false; 6];
                            for bar in &slot.bars {
                                let idx = usize::from(bar.def.index);
                                defined_mask[idx] = true;
                                slot.bar_regs[idx] =
                                    (slot.bar_regs[idx] & bar.mask_lo) | bar.def.kind.flags_low();
                                if bar.def.kind.is_64bit() {
                                    defined_mask[idx + 1] = true;
                                    slot.bar_regs[idx + 1] &= bar.mask_hi;
                                }
                            }
                            for (i, &is_def) in defined_mask.iter().enumerate() {
                                if !is_def {
                                    slot.bar_regs[i] = 0;
                                }
                            }
                        }
                        if rom_touched && slot.rom_size > 0 {
                            // Bits 31:log2(rom_size) hold base address, bit 0 is enable; 10:1 reserved 0.
                            slot.rom_bar_reg &= slot.rom_mask | 1;
                        }

                        // Compute desired targets and seed `occupied` with unchanged active regions on `bdf`.
                        let windows = self.windows;
                        let desired_bars: Vec<Option<u64>> = if bars_touched {
                            slot.bars.iter().map(|b| slot.compute_desired_ipa(b, windows)).collect()
                        } else {
                            slot.bars.iter().map(|b| b.mapped_ipa).collect()
                        };
                        let desired_rom = if rom_touched && slot.rom_size > 0 {
                            slot.compute_desired_rom_ipa(windows)
                        } else {
                            slot.rom_mapped_ipa
                        };

                        for (bar, &want) in slot.bars.iter().zip(&desired_bars) {
                            if bar.mapped_ipa == want
                                && let Some(ipa) = want
                                && let Some(end) = ipa.checked_add(bar.def.size)
                            {
                                occupied.push((ipa, end));
                            }
                        }
                        if slot.rom_size > 0
                            && slot.rom_mapped_ipa == desired_rom
                            && let Some(ipa) = desired_rom
                            && let Some(end) = ipa.checked_add(u64::from(slot.rom_size))
                        {
                            occupied.push((ipa, end));
                        }

                        // Reconcile changing BARs while rejecting any overlapping placement.
                        let dev_arc = Arc::clone(&slot.dev);
                        if bars_touched {
                            for (bar, want_ipa) in slot.bars.iter_mut().zip(desired_bars) {
                                if bar.mapped_ipa == want_ipa {
                                    continue;
                                }
                                let effective_want = match want_ipa {
                                    Some(ipa) => {
                                        let end = ipa.checked_add(bar.def.size);
                                        if let Some(end) = end
                                            && !overlaps_any(ipa, end, &occupied)
                                        {
                                            occupied.push((ipa, end));
                                            Some(ipa)
                                        } else {
                                            // Defer mapping while another device/BAR still occupies
                                            // this IPA (e.g. Linux PCIe live BAR swap). Reconciled
                                            // automatically once the conflicting region vacates.
                                            None
                                        }
                                    }
                                    None => None,
                                };
                                if bar.mapped_ipa != effective_want {
                                    if let Some(old) = bar.mapped_ipa.take() {
                                        unmap_ops.push((Arc::clone(&dev_arc), bar.def.index, old));
                                    }
                                    if let Some(new_ipa) = effective_want {
                                        bar.mapped_ipa = Some(new_ipa);
                                        map_ops.push((Arc::clone(&dev_arc), bar.def.index, new_ipa));
                                    }
                                    mapping_changed = true;
                                }
                            }
                        }

                        // Reconcile changing Expansion ROM while rejecting any overlapping placement.
                        if rom_touched && slot.rom_size > 0 && slot.rom_mapped_ipa != desired_rom {
                            let rom_len = u64::from(slot.rom_size);
                            let effective_rom = match desired_rom {
                                Some(ipa) => {
                                    if let Some(end) = ipa.checked_add(rom_len)
                                        && !overlaps_any(ipa, end, &occupied)
                                    {
                                        occupied.push((ipa, end));
                                        Some(ipa)
                                    } else {
                                        None
                                    }
                                }
                                None => None,
                            };
                            if slot.rom_mapped_ipa != effective_rom {
                                slot.rom_mapped_ipa = effective_rom;
                                mapping_changed = true;
                            }
                        }
                    }

                    let has_rom = slot.rom_size > 0;
                    let touches_other = (0..size).any(|i| {
                        let pos = reg.saturating_add(i as u16);
                        !matches!(pos, 0x04..=0x05 | 0x10..=0x27) && !(has_rom && matches!(pos, 0x30..=0x33))
                    });
                    if touches_other {
                        forward_dev = Some(Arc::clone(&slot.dev));
                    }
                }

                // If any BAR/ROM vacated an IPA range, reconcile deferred BARs/ROMs across all
                // devices (including sibling BARs on the same device) whose desired IPA is now
                // free. Guarantees Linux/EDK2 live BAR swaps never leave a BAR stranded unmapped
                // while maintaining the strict no-overlap invariant at every instant.
                if mapping_changed {
                    let mut live_occupied: Vec<(u64, u64)> = Vec::new();
                    for s in guard.devices.values() {
                        for b in &s.bars {
                            if let Some(ipa) = b.mapped_ipa
                                && let Some(end) = ipa.checked_add(b.def.size)
                            {
                                live_occupied.push((ipa, end));
                            }
                        }
                        if s.rom_size > 0
                            && let Some(ipa) = s.rom_mapped_ipa
                            && let Some(end) = ipa.checked_add(u64::from(s.rom_size))
                        {
                            live_occupied.push((ipa, end));
                        }
                    }
                    let windows = self.windows;
                    for s in guard.devices.values_mut() {
                        let desired_bars: Vec<Option<u64>> =
                            s.bars.iter().map(|b| s.compute_desired_ipa(b, windows)).collect();
                        let dev_arc = Arc::clone(&s.dev);
                        for (b, want) in s.bars.iter_mut().zip(desired_bars) {
                            if b.mapped_ipa.is_none()
                                && let Some(ipa) = want
                                && let Some(end) = ipa.checked_add(b.def.size)
                                && !overlaps_any(ipa, end, &live_occupied)
                            {
                                live_occupied.push((ipa, end));
                                b.mapped_ipa = Some(ipa);
                                map_ops.push((Arc::clone(&dev_arc), b.def.index, ipa));
                            }
                        }
                        if s.rom_size > 0
                            && s.rom_mapped_ipa.is_none()
                            && let Some(ipa) = s.compute_desired_rom_ipa(windows)
                            && let Some(end) = ipa.checked_add(u64::from(s.rom_size))
                            && !overlaps_any(ipa, end, &live_occupied)
                        {
                            live_occupied.push((ipa, end));
                            s.rom_mapped_ipa = Some(ipa);
                        }
                    }
                    next_snapshot = Some(guard.rebuild_active_bars());
                }
            }

            // Execute Stage-2 callbacks and publish the new MMIO snapshot while holding
            // `bar_transition_lock` (but outside `self.inner`) so concurrent ECAM transitions
            // never interleave Stage-2 map/unmap operations out of order.
            for (dev, bar, old_ipa) in unmap_ops {
                dev.on_bar_unmapped(bar, old_ipa);
            }
            for (dev, bar, new_ipa) in map_ops {
                dev.on_bar_mapped(bar, new_ipa);
            }
            if let Some(snap) = next_snapshot {
                self.bar_snap.store(snap);
            }
        }

        if let Some((dev, cmd)) = cmd_notify {
            dev.on_command_changed(cmd);
        }
        if let Some(dev) = forward_dev {
            dev.config_write(reg, size, value);
        }
    }

    /// Dispatch a BAR or Expansion ROM MMIO read at full guest physical address `ipa` (lock-free).
    #[inline]
    pub fn mmio_read(&self, ipa: u64, size: usize) -> u64 {
        let snap = self.bar_snap.load();
        let entries = &snap.entries;
        let idx = entries.partition_point(|m| m.ipa <= ipa);
        if idx == 0 {
            return 0;
        }
        let m = &entries[idx - 1];
        let offset = ipa - m.ipa;
        if offset.checked_add(size as u64).is_some_and(|end| end <= m.size) {
            match m.kind {
                ActiveRegionKind::Bar(bar) => m.dev.bar_read(bar, offset, size),
                ActiveRegionKind::Rom => m.dev.rom_read(offset, size),
            }
        } else {
            0
        }
    }

    /// Dispatch a BAR MMIO write at full guest physical address `ipa` (lock-free; ROM writes ignored).
    #[inline]
    pub fn mmio_write(&self, ipa: u64, size: usize, value: u64) {
        let snap = self.bar_snap.load();
        let entries = &snap.entries;
        let idx = entries.partition_point(|m| m.ipa <= ipa);
        if idx == 0 {
            return;
        }
        let m = &entries[idx - 1];
        let offset = ipa - m.ipa;
        if offset.checked_add(size as u64).is_some_and(|end| end <= m.size)
            && let ActiveRegionKind::Bar(bar) = m.kind
        {
            m.dev.bar_write(bar, offset, size, value);
        }
    }

    /// Unmap all active BARs, restore their initial addresses, and reset every registered PCI
    /// device (called on VM shutdown/reset).
    pub fn reset_all(&self) {
        let mut devs: Vec<Arc<dyn PciDevice>> = Vec::new();
        {
            let _transition = self.bar_transition_lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut unmap_ops: Vec<(Arc<dyn PciDevice>, u8, u64)> = Vec::new();
            let snap = {
                let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
                for slot in guard.devices.values_mut() {
                    slot.command = 0;
                    slot.bar_regs = slot.initial_bar_regs;
                    slot.rom_bar_reg = slot.initial_rom_bar_reg;
                    slot.rom_mapped_ipa = None;
                    for bar in &mut slot.bars {
                        if let Some(old) = bar.mapped_ipa.take() {
                            unmap_ops.push((Arc::clone(&slot.dev), bar.def.index, old));
                        }
                    }
                    devs.push(Arc::clone(&slot.dev));
                }
                guard.active_bars.clear();
                guard.build_snapshot()
            };
            for (dev, bar, old_ipa) in unmap_ops {
                dev.on_bar_unmapped(bar, old_ipa);
            }
            self.bar_snap.store(snap);
        }
        for dev in devs {
            dev.reset();
            // Devices cache INTx Disable. Tell them after reset, when no interrupt is pending
            // that clearing the bit could deliver.
            dev.on_command_changed(0);
        }
    }

    /// After [`Self::reset_all`], wait until no device can still reach guest memory with what it
    /// had under way. All of them share `timeout`.
    pub fn wait_quiet(&self, timeout: Duration) -> Result<(), String> {
        let devs: Vec<Arc<dyn PciDevice>> = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            guard.devices.values().map(|slot| Arc::clone(&slot.dev)).collect()
        };
        let deadline = Instant::now() + timeout;
        devs.iter().try_for_each(|dev| {
            let left = deadline.saturating_duration_since(Instant::now());
            dev.wait_quiet(left).map_err(|err| format!("PCI device {:?}: {err}", dev.bdf()))
        })
    }

    /// Query the currently mapped IPA of `(bdf, bar)` (primarily for diagnostics and tests).
    pub fn mapped_bar_ipa(&self, bdf: PciBdf, bar_index: u8) -> Option<u64> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let slot = guard.devices.get(&bdf)?;
        slot.bars.iter().find(|b| b.def.index == bar_index).and_then(|b| b.mapped_ipa)
    }

    /// Query the currently mapped Expansion ROM IPA of `bdf` (primarily for diagnostics and tests).
    pub fn mapped_rom_ipa(&self, bdf: PciBdf) -> Option<u64> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.devices.get(&bdf)?.rom_mapped_ipa
    }

    #[cfg(test)]
    pub(crate) fn live_snapshot_count(&self) -> usize {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).live_snapshots.load(Ordering::Acquire)
    }
}

#[inline]
fn overlaps_any(start: u64, end: u64, occupied: &[(u64, u64)]) -> bool {
    occupied.iter().any(|&(o_start, o_end)| start < o_end && o_start < end)
}

#[inline]
const fn align_up(val: u64, align: u64) -> u64 {
    let rem = val % align;
    if rem == 0 { val } else { val + (align - rem) }
}

mod bridges;
mod snapshot;

pub use bridges::{PciDummyFunc0, PciHostBridge};
pub(crate) use snapshot::SnapshotCell;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod window_tests;
