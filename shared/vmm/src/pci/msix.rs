// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lock-free PCIe MSI-X capability, vector table, and Pending Bit Array (PBA)
//! supporting up to 64 vectors delivered directly via [`IrqSink::send_msi_message`].

use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering, fence};

use crate::traits::{IrqSink, MsiMessage};

/// PCI Capability ID for MSI-X.
pub const PCI_CAP_ID_MSIX: u8 = 0x11;
/// Size of the MSI-X PCI configuration capability structure in bytes.
pub const MSIX_CAP_SIZE: u16 = 12;
/// Maximum number of MSI-X vectors supported by [`MsixState`].
pub const MSIX_MAX_VECTORS: u16 = 64;

const MSIX_CTRL_ENABLE: u16 = 1 << 15;
const MSIX_CTRL_FUNC_MASK: u16 = 1 << 14;
const MSIX_CTRL_SIZE_MASK: u16 = 0x07ff;
const MSIX_VEC_CTRL_MASKED: u32 = 1 << 0;

struct MsixEntry {
    msg_addr_lo: AtomicU32,
    msg_addr_hi: AtomicU32,
    msg_data: AtomicU32,
    vector_ctrl: AtomicU32,
}

impl MsixEntry {
    fn new() -> Self {
        Self {
            msg_addr_lo: AtomicU32::new(0),
            msg_addr_hi: AtomicU32::new(0),
            msg_data: AtomicU32::new(0),
            // Per PCIe spec, every vector starts masked after reset.
            vector_ctrl: AtomicU32::new(MSIX_VEC_CTRL_MASKED),
        }
    }

    fn reset(&self) {
        self.msg_addr_lo.store(0, Ordering::Release);
        self.msg_addr_hi.store(0, Ordering::Release);
        self.msg_data.store(0, Ordering::Release);
        self.vector_ctrl.store(MSIX_VEC_CTRL_MASKED, Ordering::Release);
    }
}

/// Lock-free MSI-X state shared between PCIe config/BAR handlers and device worker threads.
pub struct MsixState {
    devid: u32,
    num_vectors: u16,
    table_bar: u8,
    table_offset: u32,
    pba_bar: u8,
    pba_offset: u32,
    control: AtomicU16,
    entries: Box<[MsixEntry]>,
    pba: AtomicU64,
}

impl MsixState {
    /// Construct a new MSI-X state for `num_vectors` (`1..=64`).
    pub fn new(num_vectors: u16, table_bar: u8, table_offset: u32, pba_bar: u8, pba_offset: u32) -> Self {
        assert!(
            (1..=MSIX_MAX_VECTORS).contains(&num_vectors),
            "MSI-X vector count {num_vectors} must be in 1..={MSIX_MAX_VECTORS}"
        );
        let mut entries = Vec::with_capacity(usize::from(num_vectors));
        for _ in 0..num_vectors {
            entries.push(MsixEntry::new());
        }
        Self {
            devid: 0,
            num_vectors,
            table_bar: table_bar & 0x7,
            table_offset: table_offset & !0x7,
            pba_bar: pba_bar & 0x7,
            pba_offset: pba_offset & !0x7,
            control: AtomicU16::new(num_vectors - 1),
            entries: entries.into_boxed_slice(),
            pba: AtomicU64::new(0),
        }
    }

    /// Set the PCI requester ID before sharing this capability with device workers.
    #[must_use]
    pub fn with_devid(mut self, devid: u32) -> Self {
        self.devid = devid;
        self
    }

    #[inline]
    fn deliver(&self, entry: &MsixEntry, irq_sink: &dyn IrqSink) {
        let lo = u64::from(entry.msg_addr_lo.load(Ordering::Acquire));
        let hi = u64::from(entry.msg_addr_hi.load(Ordering::Acquire));
        let data = entry.msg_data.load(Ordering::Acquire);
        let _ = irq_sink.send_msi_message(MsiMessage::new(self.devid, (hi << 32) | lo, data));
    }

    /// Number of configured MSI-X vectors.
    #[inline]
    pub const fn num_vectors(&self) -> u16 {
        self.num_vectors
    }

    /// Size of the MSI-X table MMIO region in bytes (`16 * num_vectors`).
    #[inline]
    pub const fn table_size(&self) -> u64 {
        (self.num_vectors as u64) * 16
    }

    /// Size of the MSI-X PBA MMIO region in bytes (`ceil(num_vectors / 64) * 8`).
    #[inline]
    pub const fn pba_size(&self) -> u64 {
        8
    }

    /// Whether MSI-X is currently enabled in the capability Message Control register.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        (self.control.load(Ordering::Acquire) & MSIX_CTRL_ENABLE) != 0
    }

    /// Whether function-wide MSI-X masking is currently active.
    #[inline]
    pub fn is_function_masked(&self) -> bool {
        (self.control.load(Ordering::Acquire) & MSIX_CTRL_FUNC_MASK) != 0
    }

    /// Reset MSI-X capability, table entries, and pending bits to power-on defaults.
    pub fn reset(&self) {
        self.control.store(self.num_vectors - 1, Ordering::Release);
        self.pba.store(0, Ordering::Release);
        for entry in &self.entries {
            entry.reset();
        }
    }

    /// Clear a latched PBA pending bit for `vector` when the underlying device
    /// interrupt condition has been acknowledged or reset while masked.
    #[inline]
    pub fn clear_pending(&self, vector: u16) {
        if usize::from(vector) < self.entries.len() {
            self.pba.fetch_and(!(1u64 << vector), Ordering::AcqRel);
        }
    }

    /// Lock-free interrupt trigger for `vector`.
    ///
    /// Returns `false` if MSI-X is disabled (allowing VirtIO devices to fall back to INTx),
    /// or `true` if MSI-X is enabled (either delivered immediately via [`IrqSink::send_msi_message`]
    /// or latched in the PBA because the function or vector is masked).
    #[inline]
    pub fn raise(&self, vector: u16, irq_sink: &dyn IrqSink) -> bool {
        let Some(entry) = self.entries.get(usize::from(vector)) else {
            return false;
        };
        let ctrl = self.control.load(Ordering::Acquire);
        if (ctrl & MSIX_CTRL_ENABLE) == 0 {
            return false;
        }
        let bit = 1u64 << vector;
        let vctrl = entry.vector_ctrl.load(Ordering::Acquire);
        if (ctrl & MSIX_CTRL_FUNC_MASK) != 0 || (vctrl & MSIX_VEC_CTRL_MASKED) != 0 {
            self.pba.fetch_or(bit, Ordering::AcqRel);
            fence(Ordering::SeqCst);
            // Re-check global and per-vector masks in case a concurrent unmask raced with
            // setting the PBA bit on weakly-ordered ARM64.
            let ctrl_after = self.control.load(Ordering::Acquire);
            let vctrl_after = entry.vector_ctrl.load(Ordering::Acquire);
            if (ctrl_after & MSIX_CTRL_ENABLE) != 0
                && (ctrl_after & MSIX_CTRL_FUNC_MASK) == 0
                && (vctrl_after & MSIX_VEC_CTRL_MASKED) == 0
                && (self.pba.fetch_and(!bit, Ordering::AcqRel) & bit) != 0
            {
                self.deliver(entry, irq_sink);
            }
            return true;
        }
        self.deliver(entry, irq_sink);
        true
    }

    /// Flush any pending PBA bits for vectors that are currently enabled and unmasked.
    fn flush_pending(&self, irq_sink: &dyn IrqSink) {
        fence(Ordering::SeqCst);
        let ctrl = self.control.load(Ordering::Acquire);
        if (ctrl & MSIX_CTRL_ENABLE) == 0 || (ctrl & MSIX_CTRL_FUNC_MASK) != 0 {
            return;
        }
        let mut pending = self.pba.load(Ordering::Acquire);
        while pending != 0 {
            let v = pending.trailing_zeros() as u16;
            pending &= pending - 1;
            let Some(entry) = self.entries.get(usize::from(v)) else {
                break;
            };
            if (entry.vector_ctrl.load(Ordering::Acquire) & MSIX_VEC_CTRL_MASKED) == 0 {
                let bit = 1u64 << v;
                if (self.pba.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
                    self.deliver(entry, irq_sink);
                }
            }
        }
    }

    /// Read from the 12-byte MSI-X PCI configuration capability (`rel_off` in `0..12`).
    pub fn cap_read(&self, rel_off: u16, size: usize, next_cap: u8) -> u64 {
        let mut cap = [0u8; 12];
        cap[0] = PCI_CAP_ID_MSIX;
        cap[1] = next_cap;
        let ctrl = self.control.load(Ordering::Acquire);
        cap[2..4].copy_from_slice(&ctrl.to_le_bytes());
        let table_bir = self.table_offset | u32::from(self.table_bar);
        cap[4..8].copy_from_slice(&table_bir.to_le_bytes());
        let pba_bir = self.pba_offset | u32::from(self.pba_bar);
        cap[8..12].copy_from_slice(&pba_bir.to_le_bytes());
        crate::pci::read_le_bytes(&cap, usize::from(rel_off), size)
    }

    /// Write to the 12-byte MSI-X PCI configuration capability (`rel_off` in `0..12`).
    pub fn cap_write(&self, rel_off: u16, size: usize, value: u64, irq_sink: &dyn IrqSink) {
        let mut ctrl = self.control.load(Ordering::Acquire);
        let mut ctrl_bytes = ctrl.to_le_bytes();
        let val_bytes = value.to_le_bytes();
        let mut touched = false;
        for (i, &b) in val_bytes.iter().take(size.min(8)).enumerate() {
            let pos = usize::from(rel_off) + i;
            if pos == 2 || pos == 3 {
                ctrl_bytes[pos - 2] = b;
                touched = true;
            }
        }
        if !touched {
            return;
        }
        let raw_new = u16::from_le_bytes(ctrl_bytes);
        // Only ENABLE (bit 15) and FUNC_MASK (bit 14) are writable; Table Size is read-only.
        ctrl = (raw_new & (MSIX_CTRL_ENABLE | MSIX_CTRL_FUNC_MASK))
            | ((self.num_vectors - 1) & MSIX_CTRL_SIZE_MASK);
        self.control.store(ctrl, Ordering::Release);
        if (ctrl & MSIX_CTRL_ENABLE) != 0 && (ctrl & MSIX_CTRL_FUNC_MASK) == 0 {
            self.flush_pending(irq_sink);
        }
    }

    /// Read from the MSI-X Table MMIO aperture (`offset` relative to table start).
    pub fn table_read(&self, offset: u64, size: usize) -> u64 {
        let idx = (offset / 16) as usize;
        let Some(entry) = self.entries.get(idx) else {
            return 0;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.load(Ordering::Acquire).to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.load(Ordering::Acquire).to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.load(Ordering::Acquire).to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.load(Ordering::Acquire).to_le_bytes());
        crate::pci::read_le_bytes(&raw, (offset % 16) as usize, size)
    }

    /// Write to the MSI-X Table MMIO aperture (`offset` relative to table start).
    pub fn table_write(&self, offset: u64, size: usize, value: u64, irq_sink: &dyn IrqSink) {
        let idx = (offset / 16) as usize;
        let Some(entry) = self.entries.get(idx) else {
            return;
        };
        let field_off = (offset % 16) as usize;
        match (field_off, size) {
            (0, 4) => entry.msg_addr_lo.store(value as u32, Ordering::Release),
            (4, 4) => entry.msg_addr_hi.store(value as u32, Ordering::Release),
            (0, 8) => {
                entry.msg_addr_lo.store(value as u32, Ordering::Release);
                entry.msg_addr_hi.store((value >> 32) as u32, Ordering::Release);
            }
            (8, 4) => entry.msg_data.store(value as u32, Ordering::Release),
            (12, 4) => {
                let vctrl = (value as u32) & MSIX_VEC_CTRL_MASKED;
                entry.vector_ctrl.store(vctrl, Ordering::Release);
                if vctrl == 0 {
                    self.flush_pending(irq_sink);
                }
            }
            (8, 8) => {
                entry.msg_data.store(value as u32, Ordering::Release);
                let vctrl = ((value >> 32) as u32) & MSIX_VEC_CTRL_MASKED;
                entry.vector_ctrl.store(vctrl, Ordering::Release);
                if vctrl == 0 {
                    self.flush_pending(irq_sink);
                }
            }
            _ => {
                // Sub-dword fallback via read-modify-write on entry bytes.
                let mut raw = [0u8; 16];
                raw[0..4].copy_from_slice(&entry.msg_addr_lo.load(Ordering::Acquire).to_le_bytes());
                raw[4..8].copy_from_slice(&entry.msg_addr_hi.load(Ordering::Acquire).to_le_bytes());
                raw[8..12].copy_from_slice(&entry.msg_data.load(Ordering::Acquire).to_le_bytes());
                raw[12..16].copy_from_slice(&entry.vector_ctrl.load(Ordering::Acquire).to_le_bytes());
                crate::pci::write_le_bytes(&mut raw, field_off, size, value);
                entry.msg_addr_lo.store(u32::from_le_bytes(raw[0..4].try_into().unwrap()), Ordering::Release);
                entry.msg_addr_hi.store(u32::from_le_bytes(raw[4..8].try_into().unwrap()), Ordering::Release);
                entry.msg_data.store(u32::from_le_bytes(raw[8..12].try_into().unwrap()), Ordering::Release);
                let vctrl = u32::from_le_bytes(raw[12..16].try_into().unwrap()) & MSIX_VEC_CTRL_MASKED;
                entry.vector_ctrl.store(vctrl, Ordering::Release);
                if vctrl == 0 {
                    self.flush_pending(irq_sink);
                }
            }
        }
    }

    /// Read from the read-only MSI-X Pending Bit Array (PBA) MMIO aperture.
    pub fn pba_read(&self, offset: u64, size: usize) -> u64 {
        let bits = self.pba.load(Ordering::Acquire).to_le_bytes();
        crate::pci::read_le_bytes(&bits, offset as usize, size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::{FakeIrqSink, IrqEvent};
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    #[test]
    fn msix_masking_pba_and_lock_free_delivery() {
        let irq = FakeIrqSink::new();
        let msix = MsixState::new(4, 0, 0x0000, 0, 0x2000);

        // Capability header: ID 0x11, next 0x50, table_size = 3 (4 vectors).
        assert_eq!(msix.cap_read(0, 4, 0x50), 0x0003_5011);
        assert_eq!(msix.cap_read(4, 4, 0x50), 0x0000_0000);
        assert_eq!(msix.cap_read(8, 4, 0x50), 0x0000_2000);

        // Disabled MSI-X returns false on raise().
        assert!(!msix.raise(0, &irq));
        assert!(irq.take_events().is_empty());

        // Program vector 0 and vector 1 table entries; vector 0 stays masked, vector 1 unmasked.
        msix.table_write(0, 8, GICM_DOORBELL_IPA, &irq);
        msix.table_write(8, 4, u64::from(MSI_INTID_BASE), &irq);
        // vector 0 remains masked (vector_ctrl = 1).

        msix.table_write(16, 8, GICM_DOORBELL_IPA, &irq);
        msix.table_write(24, 4, u64::from(MSI_INTID_BASE + 1), &irq);
        msix.table_write(28, 4, 0, &irq); // unmask vector 1

        // Enable MSI-X with function mask still set.
        msix.cap_write(2, 2, u64::from(MSIX_CTRL_ENABLE | MSIX_CTRL_FUNC_MASK), &irq);
        assert!(msix.is_enabled());
        assert!(msix.is_function_masked());

        // Raising vector 1 while function-masked sets PBA bit 1 without firing.
        assert!(msix.raise(1, &irq));
        assert_eq!(msix.pba_read(0, 8), 1 << 1);
        assert!(irq.take_events().is_empty());

        // Clearing function mask fires pending vector 1 immediately and clears PBA bit 1.
        msix.cap_write(2, 2, u64::from(MSIX_CTRL_ENABLE), &irq);
        assert_eq!(msix.pba_read(0, 8), 0);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 1 }]
        );

        // Raising masked vector 0 latches PBA bit 0; unmasking vector 0 delivers it immediately.
        assert!(msix.raise(0, &irq));
        assert_eq!(msix.pba_read(0, 8), 1 << 0);
        assert!(irq.take_events().is_empty());

        msix.table_write(12, 4, 0, &irq);
        assert_eq!(msix.pba_read(0, 8), 0);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]
        );

        // Unmasked direct raise fires immediately without touching PBA.
        assert!(msix.raise(0, &irq));
        assert_eq!(msix.pba_read(0, 8), 0);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]
        );
    }

    #[test]
    fn msix_concurrent_raise_and_unmask_never_loses_or_duplicates_interrupts() {
        use std::sync::{Arc, Barrier};

        let irq = Arc::new(FakeIrqSink::new());
        let msix = Arc::new(MsixState::new(4, 0, 0x0000, 0, 0x2000));
        msix.table_write(0, 8, GICM_DOORBELL_IPA, irq.as_ref());
        msix.table_write(8, 4, u64::from(MSI_INTID_BASE), irq.as_ref());
        msix.cap_write(2, 2, u64::from(MSIX_CTRL_ENABLE), irq.as_ref());

        const ROUNDS: usize = 5_000;
        let start = Arc::new(Barrier::new(2));
        let end = Arc::new(Barrier::new(2));

        let msix_w = Arc::clone(&msix);
        let irq_w = Arc::clone(&irq);
        let start_w = Arc::clone(&start);
        let end_w = Arc::clone(&end);
        let worker = std::thread::spawn(move || {
            for _ in 0..ROUNDS {
                start_w.wait();
                assert!(msix_w.raise(0, irq_w.as_ref()));
                end_w.wait();
            }
        });

        for r in 0..ROUNDS {
            if r % 2 == 0 {
                // Race per-vector unmask against raise().
                msix.table_write(12, 4, u64::from(MSIX_VEC_CTRL_MASKED), irq.as_ref());
                start.wait();
                msix.table_write(12, 4, 0, irq.as_ref());
            } else {
                // Race function-mask clear against raise().
                msix.table_write(12, 4, 0, irq.as_ref());
                msix.cap_write(2, 2, u64::from(MSIX_CTRL_ENABLE | MSIX_CTRL_FUNC_MASK), irq.as_ref());
                start.wait();
                msix.cap_write(2, 2, u64::from(MSIX_CTRL_ENABLE), irq.as_ref());
            }
            end.wait();
            assert_eq!(msix.pba_read(0, 8), 0, "round {r}: PBA bit stranded after unmask");
            let events = irq.take_events();
            assert_eq!(events.len(), 1, "round {r}: expected exactly 1 MSI delivery, got {}", events.len());
        }

        worker.join().unwrap();
    }
}
