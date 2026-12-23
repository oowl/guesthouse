// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Interrupt controller re-exports ([`GicController`] on macOS Apple Silicon) and deterministic
//! entitlement-free [`FakeIrqSink`] test double implementing [`IrqChip`].

use std::sync::Mutex;

use crate::error::VmmError;
use crate::hypervisor::{IrqChip, MsiMessage};
use crate::layout::{MSI_INTID_BASE, MSI_INTID_COUNT};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use crate::hypervisor::hvf::GicController;

// ---------------------------------------------------------------------------
// Deterministic test IrqChip (entitlement-free)
// ---------------------------------------------------------------------------

/// Recorded interrupt operation captured by [`FakeIrqSink`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IrqEvent {
    Spi { intid: u32, level: bool },
    Msi { address: u64, intid: u32 },
}

/// Thread-safe, entitlement-free [`IrqChip`] validating SPI/MSI bounds identically to ARM GICv3/v2m.
#[derive(Default)]
pub struct FakeIrqSink {
    events: Mutex<Vec<IrqEvent>>,
}

impl FakeIrqSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drain and return all recorded interrupt events.
    pub fn take_events(&self) -> Vec<IrqEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl IrqChip for FakeIrqSink {
    fn set_irq_line(&self, intid: u32, level: bool) -> Result<(), VmmError> {
        const SPI_MIN: u32 = 32;
        const SPI_MAX_EXCL: u32 = 1020;
        let msi_end = MSI_INTID_BASE + MSI_INTID_COUNT;
        if !(SPI_MIN..SPI_MAX_EXCL).contains(&intid) || (MSI_INTID_BASE..msi_end).contains(&intid) {
            return Err(VmmError::bad_argument(format!(
                "SPI intid {intid} outside valid non-MSI range [{SPI_MIN}..{SPI_MAX_EXCL}) \\ [{MSI_INTID_BASE}..{msi_end})"
            )));
        }
        self.events.lock().unwrap().push(IrqEvent::Spi { intid, level });
        Ok(())
    }

    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        let msi_end = MSI_INTID_BASE + MSI_INTID_COUNT;
        if !(MSI_INTID_BASE..msi_end).contains(&msg.data) {
            return Err(VmmError::bad_argument(format!(
                "MSI intid {} outside [{MSI_INTID_BASE}..{msi_end})",
                msg.data
            )));
        }
        self.events.lock().unwrap().push(IrqEvent::Msi { address: msg.address, intid: msg.data });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{GICM_DOORBELL_IPA, INTID_GED, INTID_PL011};

    #[test]
    fn fake_irq_sink_enforces_spi_and_msi_boundaries() {
        let sink = FakeIrqSink::new();
        sink.set_spi(INTID_PL011, true).unwrap();
        sink.pulse_spi(INTID_GED).unwrap();
        sink.send_msi(MSI_INTID_BASE).unwrap();
        sink.send_msi(MSI_INTID_BASE + MSI_INTID_COUNT - 1).unwrap();

        let custom_addr = 0xfee0_1000u64;
        let custom_intid = MSI_INTID_BASE + 7;
        sink.send_msi_message(MsiMessage::new(0x0010, custom_addr, custom_intid)).unwrap();

        // SPI overlapping MSI range or PPI range fails.
        assert!(matches!(sink.set_spi(27, true), Err(VmmError::BadArgument(_))));
        assert!(matches!(sink.set_spi(MSI_INTID_BASE, true), Err(VmmError::BadArgument(_))));
        assert!(matches!(sink.set_irq_line(1020, true), Err(VmmError::BadArgument(_))));
        // MSI outside [256..512) fails (both convenience helper and full MsiMessage).
        assert!(matches!(sink.send_msi(MSI_INTID_BASE - 1), Err(VmmError::BadArgument(_))));
        assert!(matches!(sink.send_msi(MSI_INTID_BASE + MSI_INTID_COUNT), Err(VmmError::BadArgument(_))));
        assert!(matches!(
            sink.send_msi_message(MsiMessage::new(0x0020, custom_addr, MSI_INTID_BASE - 1)),
            Err(VmmError::BadArgument(_))
        ));

        assert_eq!(
            sink.take_events(),
            vec![
                IrqEvent::Spi { intid: INTID_PL011, level: true },
                IrqEvent::Spi { intid: INTID_GED, level: true },
                IrqEvent::Spi { intid: INTID_GED, level: false },
                IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: 256 },
                IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: 511 },
                IrqEvent::Msi { address: custom_addr, intid: custom_intid },
            ]
        );
    }
}
