// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lock-free PCI Message Signaled Interrupts (MSI) capability (`0x05`, 64-bit address +
//! Per-Vector Masking, 24 bytes) supporting `1..=32` vectors via [`IrqSink::send_msi_message`].

use std::sync::atomic::{AtomicU16, AtomicU32, Ordering, fence};

use crate::traits::{IrqSink, MsiMessage};

/// PCI Capability ID for MSI.
pub const PCI_CAP_ID_MSI: u8 = 0x05;
/// Size of the 64-bit + Per-Vector-Masking MSI capability structure in bytes.
pub const MSI_CAP_SIZE: u16 = 24;
/// Maximum number of MSI vectors permitted by the PCI specification.
pub const MSI_MAX_VECTORS: u32 = 32;

const MSI_CTRL_ENABLE: u16 = 1 << 0;
const MSI_CTRL_MMC_SHIFT: u16 = 1;
const MSI_CTRL_MME_SHIFT: u16 = 4;
const MSI_CTRL_MME_MASK: u16 = 0x7 << MSI_CTRL_MME_SHIFT;
const MSI_CTRL_64BIT: u16 = 1 << 7;
const MSI_CTRL_PVM: u16 = 1 << 8;

/// Lock-free PCI MSI capability state shared between PCIe ECAM handlers and device threads.
pub struct MsiState {
    devid: u32,
    max_vectors: u32,
    /// `log2(max_vectors)` in `0..=5` (MMC field).
    mmc: u16,
    /// Read-only Message Control bits (`MMC | 64BIT | PVM`).
    ctrl_ro_bits: u16,
    /// Valid vector bitmask (`(1 << max_vectors) - 1` without shift overflow).
    valid_mask: u32,
    msg_ctrl: AtomicU16,
    msg_addr_lo: AtomicU32,
    msg_addr_hi: AtomicU32,
    msg_data: AtomicU16,
    mask_bits: AtomicU32,
    pending_bits: AtomicU32,
}

#[inline]
const fn vector_bitmask(count: u32) -> u32 {
    if count >= 32 {
        u32::MAX
    } else if count == 0 {
        0
    } else {
        (1u32 << count) - 1
    }
}

impl MsiState {
    /// Construct a new 64-bit + Per-Vector-Masking MSI capability supporting `max_vectors`
    /// (`1`, `2`, `4`, `8`, `16`, or `32`).
    pub fn new(max_vectors: u32) -> Self {
        assert!(
            max_vectors.is_power_of_two() && (1..=MSI_MAX_VECTORS).contains(&max_vectors),
            "MSI max_vectors {max_vectors} must be a power of 2 in 1..={MSI_MAX_VECTORS}"
        );
        let mmc = max_vectors.trailing_zeros() as u16;
        let ctrl_ro_bits = (mmc << MSI_CTRL_MMC_SHIFT) | MSI_CTRL_64BIT | MSI_CTRL_PVM;
        Self {
            devid: 0,
            max_vectors,
            mmc,
            ctrl_ro_bits,
            valid_mask: vector_bitmask(max_vectors),
            msg_ctrl: AtomicU16::new(ctrl_ro_bits),
            msg_addr_lo: AtomicU32::new(0),
            msg_addr_hi: AtomicU32::new(0),
            msg_data: AtomicU16::new(0),
            mask_bits: AtomicU32::new(0),
            pending_bits: AtomicU32::new(0),
        }
    }

    /// Set the PCI requester ID before sharing this capability with device workers.
    #[must_use]
    pub fn with_devid(mut self, devid: u32) -> Self {
        self.devid = devid;
        self
    }

    #[inline]
    fn deliver(&self, vector: u32, irq_sink: &dyn IrqSink) {
        let data = u32::from(self.msg_data()).wrapping_add(vector);
        let _ = irq_sink.send_msi_message(MsiMessage::new(self.devid, self.msg_addr(), data));
    }

    /// Maximum number of vectors advertised in Message Control `MMC`.
    #[inline]
    pub const fn max_vectors(&self) -> u32 {
        self.max_vectors
    }

    /// Whether MSI Enable (bit 0 of Message Control) is currently set.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        (self.msg_ctrl.load(Ordering::Acquire) & MSI_CTRL_ENABLE) != 0
    }

    /// Number of vectors currently allocated via Message Control `MME` (`1..=max_vectors`).
    #[inline]
    pub fn enabled_vectors(&self) -> u32 {
        let ctrl = self.msg_ctrl.load(Ordering::Acquire);
        let mme = ((ctrl & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
        1u32 << mme
    }

    /// Configured 64-bit MSI target address (`msg_addr_hi << 32 | msg_addr_lo`).
    #[inline]
    pub fn msg_addr(&self) -> u64 {
        let lo = u64::from(self.msg_addr_lo.load(Ordering::Acquire));
        let hi = u64::from(self.msg_addr_hi.load(Ordering::Acquire));
        (hi << 32) | lo
    }

    /// Configured 16-bit base MSI Message Data word.
    #[inline]
    pub fn msg_data(&self) -> u16 {
        self.msg_data.load(Ordering::Acquire)
    }

    /// Current read-only Pending Bits register value.
    #[inline]
    pub fn pending_bits(&self) -> u32 {
        self.pending_bits.load(Ordering::Acquire)
    }

    /// Reset all writable MSI capability fields and pending bits to power-on defaults.
    pub fn reset(&self) {
        self.msg_ctrl.store(self.ctrl_ro_bits, Ordering::Release);
        self.msg_addr_lo.store(0, Ordering::Release);
        self.msg_addr_hi.store(0, Ordering::Release);
        self.msg_data.store(0, Ordering::Release);
        self.mask_bits.store(0, Ordering::Release);
        self.pending_bits.store(0, Ordering::Release);
    }

    /// Lock-free interrupt trigger for MSI `vector` (`0..enabled_vectors`).
    ///
    /// Returns `false` if MSI is disabled (so the caller may fall back to legacy INTx).
    /// Returns `true` when MSI is enabled:
    /// - vectors `>= 2^MME` are suppressed per PCI MSI semantics;
    /// - masked vectors latch their bit in `pending_bits` and fire upon unmask;
    /// - unmasked vectors deliver `msg_data + vector` via [`IrqSink::send_msi_message`], matching
    ///   Linux `irq-gic-v2m` multi-vector SPI allocation.
    #[inline]
    pub fn raise(&self, vector: u32, irq_sink: &dyn IrqSink) -> bool {
        let ctrl = self.msg_ctrl.load(Ordering::Acquire);
        if (ctrl & MSI_CTRL_ENABLE) == 0 {
            return false;
        }
        let mme = ((ctrl & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
        let enabled_count = 1u32 << mme;
        if vector >= enabled_count {
            return true;
        }
        let bit = 1u32 << vector;
        if (self.mask_bits.load(Ordering::Acquire) & bit) != 0 {
            self.pending_bits.fetch_or(bit, Ordering::AcqRel);
            fence(Ordering::SeqCst);
            // Re-check in case a concurrent unmask raced with setting the pending bit.
            if (self.mask_bits.load(Ordering::Acquire) & bit) == 0
                && (self.pending_bits.fetch_and(!bit, Ordering::AcqRel) & bit) != 0
            {
                self.deliver(vector, irq_sink);
            }
            return true;
        }
        self.deliver(vector, irq_sink);
        true
    }

    /// Deliver all pending vectors that are enabled and currently unmasked.
    fn flush_pending(&self, irq_sink: &dyn IrqSink) {
        fence(Ordering::SeqCst);
        let ctrl = self.msg_ctrl.load(Ordering::Acquire);
        if (ctrl & MSI_CTRL_ENABLE) == 0 {
            return;
        }
        let mme = ((ctrl & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
        let enabled_mask = vector_bitmask(1u32 << mme);
        let mask = self.mask_bits.load(Ordering::Acquire);
        let mut ready = self.pending_bits.load(Ordering::Acquire) & !mask & enabled_mask;
        while ready != 0 {
            let vector = ready.trailing_zeros();
            let bit = 1u32 << vector;
            ready &= !bit;
            if (self.pending_bits.fetch_and(!bit, Ordering::AcqRel) & bit) != 0 {
                self.deliver(vector, irq_sink);
            }
        }
    }

    fn snapshot_bytes(&self, next_cap: u8) -> [u8; MSI_CAP_SIZE as usize] {
        let mut cap = [0u8; MSI_CAP_SIZE as usize];
        cap[0] = PCI_CAP_ID_MSI;
        cap[1] = next_cap;
        cap[2..4].copy_from_slice(&self.msg_ctrl.load(Ordering::Acquire).to_le_bytes());
        cap[4..8].copy_from_slice(&self.msg_addr_lo.load(Ordering::Acquire).to_le_bytes());
        cap[8..12].copy_from_slice(&self.msg_addr_hi.load(Ordering::Acquire).to_le_bytes());
        cap[12..14].copy_from_slice(&self.msg_data.load(Ordering::Acquire).to_le_bytes());
        // Bytes 14..16 are reserved (0).
        cap[16..20].copy_from_slice(&self.mask_bits.load(Ordering::Acquire).to_le_bytes());
        cap[20..24].copy_from_slice(&self.pending_bits.load(Ordering::Acquire).to_le_bytes());
        cap
    }

    /// Read `size` (`1`, `2`, or `4`) bytes from the 24-byte MSI capability at `rel_off`.
    pub fn cap_read(&self, rel_off: u16, size: usize, next_cap: u8) -> u64 {
        let cap = self.snapshot_bytes(next_cap);
        crate::pci::read_le_bytes(&cap, usize::from(rel_off), size)
    }

    /// Write `size` (`1`, `2`, or `4`) bytes to the 24-byte MSI capability at `rel_off`.
    pub fn cap_write(&self, rel_off: u16, size: usize, value: u64, irq_sink: &dyn IrqSink) {
        let mut cap = self.snapshot_bytes(0);
        let val_bytes = value.to_le_bytes();
        let n = size.min(4);
        let mut touched_ctrl = false;
        let mut touched_addr_lo = false;
        let mut touched_addr_hi = false;
        let mut touched_data = false;
        let mut touched_mask = false;

        for (i, &b) in val_bytes.iter().take(n).enumerate() {
            let pos = usize::from(rel_off).saturating_add(i);
            if pos >= MSI_CAP_SIZE as usize {
                break;
            }
            cap[pos] = b;
            match pos {
                2..=3 => touched_ctrl = true,
                4..=7 => touched_addr_lo = true,
                8..=11 => touched_addr_hi = true,
                12..=13 => touched_data = true,
                16..=19 => touched_mask = true,
                _ => {}
            }
        }

        if touched_addr_lo {
            let lo = u32::from_le_bytes(cap[4..8].try_into().unwrap()) & !0x3;
            self.msg_addr_lo.store(lo, Ordering::Release);
        }
        if touched_addr_hi {
            let hi = u32::from_le_bytes(cap[8..12].try_into().unwrap());
            self.msg_addr_hi.store(hi, Ordering::Release);
        }
        if touched_data {
            let data = u16::from_le_bytes(cap[12..14].try_into().unwrap());
            self.msg_data.store(data, Ordering::Release);
        }
        if touched_mask {
            let mask = u32::from_le_bytes(cap[16..20].try_into().unwrap()) & self.valid_mask;
            self.mask_bits.store(mask, Ordering::Release);
        }
        if touched_ctrl {
            let raw = u16::from_le_bytes(cap[2..4].try_into().unwrap());
            let enable = raw & MSI_CTRL_ENABLE;
            let req_mme = ((raw & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
            let new_ctrl = self.ctrl_ro_bits | enable | (req_mme << MSI_CTRL_MME_SHIFT);
            self.msg_ctrl.store(new_ctrl, Ordering::Release);
        }

        if touched_ctrl || touched_mask {
            self.flush_pending(irq_sink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::{FakeIrqSink, IrqEvent};
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};

    #[test]
    fn msi_and_msix_preserve_requester_and_address_on_direct_and_pending_delivery() {
        use crate::error::VmmError;
        use crate::pci::{MsixState, PciBdf};
        use std::sync::Mutex;

        #[derive(Default)]
        struct Recorder(Mutex<Vec<MsiMessage>>);
        impl IrqSink for Recorder {
            fn set_irq_line(&self, _: u32, _: bool) -> Result<(), VmmError> {
                panic!("unexpected legacy IRQ")
            }

            fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
                self.0.lock().unwrap().push(msg);
                Ok(())
            }
        }

        let irq = Recorder::default();
        let devid = PciBdf::new(1, 2, 3).requester_id();
        let address = 0x1234_5678_fee0_0000u64;
        let msi = MsiState::new(1).with_devid(devid);
        msi.cap_write(4, 4, address, &irq);
        msi.cap_write(8, 4, address >> 32, &irq);
        msi.cap_write(12, 2, 0x42, &irq);
        msi.cap_write(2, 2, 1, &irq);
        assert!(msi.raise(0, &irq));
        msi.cap_write(16, 4, 1, &irq);
        assert!(msi.raise(0, &irq));
        msi.cap_write(16, 4, 0, &irq);

        let msix = MsixState::new(1, 0, 0, 0, 0x2000).with_devid(devid);
        msix.table_write(0, 8, address, &irq);
        msix.table_write(8, 4, 0x1234_5678, &irq);
        msix.cap_write(2, 2, 1 << 15, &irq);
        assert!(msix.raise(0, &irq)); // Initially masked.
        msix.table_write(12, 4, 0, &irq);
        assert!(msix.raise(0, &irq));

        let a = MsiMessage::new(0x113, address, 0x42);
        let b = MsiMessage::new(0x113, address, 0x1234_5678);
        assert_eq!(*irq.0.lock().unwrap(), [a, a, b, b]);
    }

    #[test]
    fn msi_64bit_multi_vector_delivery_and_address_masking() {
        let irq = FakeIrqSink::new();
        let msi = MsiState::new(4); // MMC = 2 (4 vectors)

        // Header: cap_id = 0x05, next = 0x60, msg_ctrl = MMC(2<<1) | 64BIT(0x80) | PVM(0x100) = 0x0184.
        assert_eq!(msi.cap_read(0, 4, 0x60), 0x0184_6005);
        assert!(!msi.is_enabled());
        assert_eq!(msi.enabled_vectors(), 1);

        // Disabled MSI returns false (allowing legacy INTx fallback).
        assert!(!msi.raise(0, &irq));
        assert!(irq.take_events().is_empty());

        // Write 64-bit address with low 2 bits set -> low 2 bits must read back 0.
        msi.cap_write(0x04, 4, (GICM_DOORBELL_IPA & 0xffff_ffff) | 0x3, &irq);
        msi.cap_write(0x08, 4, 0x0000_0001, &irq);
        assert_eq!(msi.cap_read(0x04, 4, 0), GICM_DOORBELL_IPA & 0xffff_ffff);
        assert_eq!(msi.cap_read(0x08, 4, 0), 1);
        assert_eq!(msi.msg_addr(), (1u64 << 32) | GICM_DOORBELL_IPA);

        // Program base GICv2m SPI in msg_data and enable 4 vectors (MME = 2, enable = 1).
        msi.cap_write(0x0c, 2, u64::from(MSI_INTID_BASE), &irq);
        msi.cap_write(0x02, 2, u64::from(MSI_CTRL_ENABLE | (2 << MSI_CTRL_MME_SHIFT)), &irq);
        assert!(msi.is_enabled());
        assert_eq!(msi.enabled_vectors(), 4);

        // Raise vectors 0, 2, 3 -> msg_data + vector delivered lock-free!
        assert!(msi.raise(0, &irq));
        assert!(msi.raise(2, &irq));
        assert!(msi.raise(3, &irq));
        // Out-of-range vector 4 is suppressed (returns true since MSI is enabled).
        assert!(msi.raise(4, &irq));

        assert_eq!(
            irq.take_events(),
            vec![
                IrqEvent::Msi { address: (1u64 << 32) | GICM_DOORBELL_IPA, intid: MSI_INTID_BASE },
                IrqEvent::Msi { address: (1u64 << 32) | GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 2 },
                IrqEvent::Msi { address: (1u64 << 32) | GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 3 },
            ]
        );
    }

    #[test]
    fn msi_per_vector_masking_and_pending_flush_on_unmask_and_enable() {
        let irq = FakeIrqSink::new();
        let msi = MsiState::new(32); // Exercises full 32-vector mask without shift overflow.

        msi.cap_write(0x04, 4, GICM_DOORBELL_IPA, &irq);
        msi.cap_write(0x08, 4, 0, &irq);
        msi.cap_write(0x0c, 2, u64::from(MSI_INTID_BASE), &irq);

        // Enable 8 vectors (MME = 3), mask vectors 1 and 5.
        msi.cap_write(0x10, 4, (1 << 1) | (1 << 5), &irq);
        msi.cap_write(0x02, 2, u64::from(MSI_CTRL_ENABLE | (3 << MSI_CTRL_MME_SHIFT)), &irq);
        assert_eq!(msi.enabled_vectors(), 8);

        // Raise masked vectors 1 and 5 -> pending bits set, no immediate delivery.
        assert!(msi.raise(1, &irq));
        assert!(msi.raise(5, &irq));
        assert_eq!(msi.cap_read(0x14, 4, 0), (1 << 1) | (1 << 5));
        assert!(irq.take_events().is_empty());

        // Pending bits register is read-only from guest writes.
        msi.cap_write(0x14, 4, 0, &irq);
        assert_eq!(msi.pending_bits(), (1 << 1) | (1 << 5));

        // Unmask vector 1 only -> vector 1 fires immediately, vector 5 stays pending.
        msi.cap_write(0x10, 4, 1 << 5, &irq);
        assert_eq!(msi.pending_bits(), 1 << 5);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 1 }]
        );

        // Disable MSI, unmask vector 5 (still disabled -> stays pending), then re-enable MSI -> fires!
        msi.cap_write(0x02, 2, u64::from(3u16 << MSI_CTRL_MME_SHIFT), &irq);
        msi.cap_write(0x10, 4, 0, &irq);
        assert_eq!(msi.pending_bits(), 1 << 5);
        assert!(irq.take_events().is_empty());

        msi.cap_write(0x02, 2, u64::from(MSI_CTRL_ENABLE | (3 << MSI_CTRL_MME_SHIFT)), &irq);
        assert_eq!(msi.pending_bits(), 0);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 5 }]
        );

        // Reset clears enable, MME, mask, pending, address, data, while preserving RO MMC/64BIT/PVM.
        msi.reset();
        assert!(!msi.is_enabled());
        assert_eq!(msi.cap_read(0x02, 2, 0), u64::from((5 << 1) | MSI_CTRL_64BIT | MSI_CTRL_PVM));
        assert_eq!(msi.msg_addr(), 0);
        assert_eq!(msi.msg_data(), 0);
        assert_eq!(msi.cap_read(0x10, 4, 0), 0);
        assert_eq!(msi.pending_bits(), 0);
    }
}
