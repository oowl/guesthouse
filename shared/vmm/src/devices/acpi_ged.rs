// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ACPI Generic Event Device (`ACPI0013`) MMIO event-status controller
//! (`0x0909_0000`, GIC SPI 40) matching QEMU `hw/acpi/generic_event_device.c`.
//!
//! Platform events (such as virtual power button presses) latch bits into the
//! 32-bit `ESEL` status register at offset `+0x00` and raise [`INTID_ACPI_GED`].
//! The guest ACPI `_EVT` method reads `+0x00`, atomically draining pending bits
//! and deasserting the interrupt line.

use std::sync::{Arc, Mutex};

use crate::layout::INTID_ACPI_GED;
use crate::traits::{IrqSink, MmioDevice};

/// Bit 0 in ACPI GED event status register (`ACPI0013` `_EVT`): power button pressed.
pub const ACPI_GED_EVT_PWRBTN: u32 = 1 << 0;

/// MMIO offset of the 32-bit read-to-clear GED event selector register (`ESEL`).
const REG_EVT_SEL: u64 = 0x00;

struct AcpiGedState {
    sel: u32,
    irq_asserted: bool,
}

/// ACPI Generic Event Device (`ACPI0013`) MMIO controller.
pub struct AcpiGed {
    irq_sink: Arc<dyn IrqSink>,
    state: Mutex<AcpiGedState>,
}

impl AcpiGed {
    /// Create a new ACPI GED controller wired to `irq_sink` on [`INTID_ACPI_GED`] (SPI 40).
    pub fn new(irq_sink: Arc<dyn IrqSink>) -> Self {
        Self { irq_sink, state: Mutex::new(AcpiGedState { sel: 0, irq_asserted: false }) }
    }

    /// Atomically OR `mask` into the pending GED event bitmask and assert [`INTID_ACPI_GED`].
    ///
    /// If the interrupt line is already asserted (e.g. a repeated press before the guest
    /// serviced the prior event), the line is briefly lowered before re-asserting so
    /// edge-triggered ARM GICv3 handlers observe a fresh rising edge while level-triggered
    /// handlers remain asserted until `_EVT` reads offset `0x00`.
    pub fn trigger_event(&self, mask: u32) {
        if mask == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.sel |= mask;
        if st.irq_asserted {
            let _ = self.irq_sink.set_spi(INTID_ACPI_GED, false);
        }
        let _ = self.irq_sink.set_spi(INTID_ACPI_GED, true);
        st.irq_asserted = true;
    }

    /// Trigger the ACPI power button event ([`ACPI_GED_EVT_PWRBTN`]).
    pub fn trigger_powerdown(&self) {
        self.trigger_event(ACPI_GED_EVT_PWRBTN);
    }

    /// Return the currently latched, unread GED event bitmask without clearing it.
    pub fn pending_events(&self) -> u32 {
        self.state.lock().unwrap().sel
    }
}

impl MmioDevice for AcpiGed {
    fn read(&self, offset: u64, size: usize) -> u64 {
        if offset != REG_EVT_SEL {
            return 0;
        }
        let mut st = self.state.lock().unwrap();
        let prev = std::mem::replace(&mut st.sel, 0);
        if st.irq_asserted {
            st.irq_asserted = false;
            let _ = self.irq_sink.set_spi(INTID_ACPI_GED, false);
        }
        let masked = match size {
            1 => prev & 0xFF,
            2 => prev & 0xFFFF,
            _ => prev,
        };
        u64::from(masked)
    }

    fn write(&self, _offset: u64, _size: usize, _value: u64) {
        // GED event status register is read-to-clear only; guest writes are ignored.
    }

    fn reset(&self) {
        // Reading the selector drains it and lowers the line.
        let _ = self.read(REG_EVT_SEL, 4);
    }

    fn name(&self) -> &'static str {
        "acpi-ged"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::{FakeIrqSink, IrqEvent};

    #[test]
    fn powerdown_asserts_spi40_and_mmio_read_atomically_clears_and_deasserts() {
        let irq = Arc::new(FakeIrqSink::new());
        let ged = AcpiGed::new(irq.clone());

        assert_eq!(ged.name(), "acpi-ged");
        assert_eq!(ged.pending_events(), 0);
        assert!(irq.take_events().is_empty());

        // Reading when idle returns 0 and emits no spurious IRQ transitions.
        assert_eq!(ged.read(0x00, 4), 0);
        assert!(irq.take_events().is_empty());

        // Trigger power button -> latches bit 0 and asserts SPI 40.
        ged.trigger_powerdown();
        assert_eq!(ged.pending_events(), ACPI_GED_EVT_PWRBTN);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: true }]);

        // Reads at other offsets and writes do not disturb latched events or IRQ state.
        assert_eq!(ged.read(0x04, 4), 0);
        ged.write(0x00, 4, 0xDEAD_BEEF);
        assert_eq!(ged.pending_events(), ACPI_GED_EVT_PWRBTN);
        assert!(irq.take_events().is_empty());

        // 4-byte MMIO read at offset 0x00 atomically returns bitmask, clears pending, lowers SPI 40.
        assert_eq!(ged.read(0x00, 4), u64::from(ACPI_GED_EVT_PWRBTN));
        assert_eq!(ged.pending_events(), 0);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: false }]);

        // Subsequent read returns 0 and does not emit redundant IRQ deassertions.
        assert_eq!(ged.read(0x00, 4), 0);
        assert!(irq.take_events().is_empty());
    }

    #[test]
    fn repeated_presses_and_coalesced_events_produce_fresh_rising_edges() {
        let irq = Arc::new(FakeIrqSink::new());
        let ged = AcpiGed::new(irq.clone());

        // Zero mask is a no-op.
        ged.trigger_event(0);
        assert_eq!(ged.pending_events(), 0);
        assert!(irq.take_events().is_empty());

        // First press raises SPI 40.
        ged.trigger_powerdown();
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: true }]);

        // Second event before guest reads coalesces bitmask and creates a fresh rising edge.
        let extra_evt: u32 = 1 << 3;
        ged.trigger_event(extra_evt);
        assert_eq!(ged.pending_events(), ACPI_GED_EVT_PWRBTN | extra_evt);
        assert_eq!(
            irq.take_events(),
            vec![
                IrqEvent::Spi { intid: INTID_ACPI_GED, level: false },
                IrqEvent::Spi { intid: INTID_ACPI_GED, level: true },
            ]
        );

        // Single read drains both coalesced bits and deasserts SPI 40.
        assert_eq!(ged.read(0x00, 4), u64::from(ACPI_GED_EVT_PWRBTN | extra_evt));
        assert_eq!(ged.pending_events(), 0);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: false }]);

        // A later press after servicing raises SPI 40 cleanly again.
        ged.trigger_powerdown();
        assert_eq!(ged.pending_events(), ACPI_GED_EVT_PWRBTN);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: true }]);
        assert_eq!(ged.read(0x00, 4), u64::from(ACPI_GED_EVT_PWRBTN));
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: false }]);
    }

    #[test]
    fn concurrent_triggers_and_reads_preserve_irq_and_event_atomicity() {
        let irq = Arc::new(FakeIrqSink::new());
        let ged = Arc::new(AcpiGed::new(irq.clone()));

        let mut handles = Vec::new();
        for bit in 0..8u32 {
            let g = Arc::clone(&ged);
            handles.push(std::thread::spawn(move || {
                g.trigger_event(1u32 << bit);
            }));
        }

        let mut observed = 0u32;
        for _ in 0..32 {
            observed |= ged.read(0x00, 4) as u32;
            std::thread::yield_now();
        }
        for h in handles {
            h.join().unwrap();
        }
        observed |= ged.read(0x00, 4) as u32;

        assert_eq!(observed, 0xFF, "every distinct triggered event bit must be observed");
        assert_eq!(ged.pending_events(), 0);
        let events = irq.take_events();
        assert!(!events.is_empty());
        assert_eq!(
            events.last(),
            Some(&IrqEvent::Spi { intid: INTID_ACPI_GED, level: false }),
            "SPI 40 must end deasserted after final drain"
        );
    }
}
