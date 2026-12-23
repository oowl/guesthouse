// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM PrimeCell PL061 GPIO controller (`0x0908_0000`, GIC SPI 35) wired to
//! `/gpio-keys/poweroff` (pin 3, Linux `KEY_POWER = 116`) for graceful guest powerdown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::layout::INTID_GED;
use crate::traits::{IrqSink, MmioDevice};

/// GPIO pin wired to `/gpio-keys/poweroff` in `dtb.rs` (matches QEMU `virt`).
pub const POWER_BUTTON_PIN: u8 = 3;

const GPIODATA_END: u64 = 0x400;
const GPIODIR: u64 = 0x400;
const GPIOIS: u64 = 0x404;
const GPIOIBE: u64 = 0x408;
const GPIOIEV: u64 = 0x40c;
const GPIOIE: u64 = 0x410;
const GPIORIS: u64 = 0x414;
const GPIOMIS: u64 = 0x418;
const GPIOIC: u64 = 0x41c;
const GPIOAFSEL: u64 = 0x420;

/// ARM PrimeCell Peripheral ID and PrimeCell ID bytes for PL061.
const PL061_IDS: [u8; 8] = [0x61, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

struct Pl061State {
    data_out: u8,
    data_in: u8,
    dir: u8,
    is: u8,
    ibe: u8,
    iev: u8,
    ie: u8,
    ris: u8,
    afsel: u8,
    irq_level: bool,
}

impl Pl061State {
    fn new() -> Self {
        Self {
            data_out: 0,
            data_in: 0,
            dir: 0,
            is: 0,
            ibe: 0,
            iev: 0,
            ie: 0,
            ris: 0,
            afsel: 0,
            irq_level: false,
        }
    }

    fn effective_data(&self) -> u8 {
        (self.data_out & self.dir) | (self.data_in & !self.dir)
    }

    fn update_level_irqs_and_sink(&mut self, irq_sink: &dyn IrqSink) {
        // Level-sensitive pins (`is` bit = 1): match against `iev` (1=high, 0=low).
        let level_pins = self.is & !self.dir;
        let cur = self.effective_data();
        let level_match = level_pins & !(cur ^ self.iev);
        self.ris = (self.ris & !level_pins) | level_match;

        let asserted = (self.ris & self.ie) != 0;
        if asserted != self.irq_level {
            self.irq_level = asserted;
            let _ = irq_sink.set_spi(INTID_GED, asserted);
        }
    }

    fn set_input_pin(&mut self, pin: u8, high: bool, irq_sink: &dyn IrqSink) {
        if pin >= 8 {
            return;
        }
        let bit = 1u8 << pin;
        let old = (self.data_in & bit) != 0;
        if high {
            self.data_in |= bit;
        } else {
            self.data_in &= !bit;
        }
        if old != high && (self.dir & bit) == 0 && (self.is & bit) == 0 {
            let rising = !old && high;
            let both = (self.ibe & bit) != 0;
            let want_rising = (self.iev & bit) != 0;
            if both || (rising == want_rising) {
                self.ris |= bit;
            }
        }
        self.update_level_irqs_and_sink(irq_sink);
    }
}

/// Graceful powerdown controller implementing ARM PrimeCell PL061 GPIO.
pub struct Ged {
    irq_sink: Arc<dyn IrqSink>,
    state: Arc<Mutex<Pl061State>>,
    press_in_flight: Arc<AtomicBool>,
    shutdown_sync: Arc<(Mutex<bool>, Condvar)>,
    release_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Ged {
    pub fn new(irq_sink: Arc<dyn IrqSink>) -> Self {
        Self {
            irq_sink,
            state: Arc::new(Mutex::new(Pl061State::new())),
            press_in_flight: Arc::new(AtomicBool::new(false)),
            shutdown_sync: Arc::new((Mutex::new(false), Condvar::new())),
            release_thread: Mutex::new(None),
        }
    }

    /// Synchronously set an input pin level (used by powerdown press/release and unit tests).
    pub fn set_pin(&self, pin: u8, high: bool) {
        let mut st = self.state.lock().unwrap();
        st.set_input_pin(pin, high, self.irq_sink.as_ref());
    }

    /// Press the virtual ACPI/GPIO power button (pin 3 active-high) and release after 100 ms
    /// so Linux `gpio-keys` debounce registers a clean `KEY_POWER` press + release event.
    ///
    /// Concurrent/rapid presses are debounced so at most one release thread runs at a time.
    pub fn trigger_powerdown(&self) {
        if *self.shutdown_sync.0.lock().unwrap() {
            return;
        }
        if self.press_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        self.set_pin(POWER_BUTTON_PIN, true);
        let state = Arc::clone(&self.state);
        let irq_sink = Arc::clone(&self.irq_sink);
        let in_flight = Arc::clone(&self.press_in_flight);
        let shutdown_sync = Arc::clone(&self.shutdown_sync);

        let mut slot = self.release_thread.lock().unwrap();
        if let Some(prev) = slot.take() {
            let _ = prev.join();
        }
        match std::thread::Builder::new().name("ged-power-release".into()).spawn(move || {
            let (mu, cv) = &*shutdown_sync;
            let guard = mu.lock().unwrap();
            let (guard, _) = cv.wait_timeout_while(guard, Duration::from_millis(100), |s| !*s).unwrap();
            let aborted = *guard;
            drop(guard);
            if !aborted && let Ok(mut st) = state.lock() {
                st.set_input_pin(POWER_BUTTON_PIN, false, irq_sink.as_ref());
            }
            in_flight.store(false, Ordering::Release);
        }) {
            Ok(h) => *slot = Some(h),
            Err(_) => {
                self.press_in_flight.store(false, Ordering::Release);
            }
        }
    }

    /// Cancel any pending power-button release thread before VM/GIC teardown.
    pub fn shutdown(&self) {
        {
            let (mu, cv) = &*self.shutdown_sync;
            let mut shut = mu.lock().unwrap();
            *shut = true;
            cv.notify_all();
        }
        if let Some(h) = self.release_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl Drop for Ged {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl MmioDevice for Ged {
    fn read(&self, offset: u64, _size: usize) -> u64 {
        let st = self.state.lock().unwrap();
        let val: u32 = if offset < GPIODATA_END {
            let mask = ((offset >> 2) & 0xff) as u8;
            u32::from(st.effective_data() & mask)
        } else {
            match offset {
                GPIODIR => u32::from(st.dir),
                GPIOIS => u32::from(st.is),
                GPIOIBE => u32::from(st.ibe),
                GPIOIEV => u32::from(st.iev),
                GPIOIE => u32::from(st.ie),
                GPIORIS => u32::from(st.ris),
                GPIOMIS => u32::from(st.ris & st.ie),
                GPIOAFSEL => u32::from(st.afsel),
                0xfe0..=0xffc if offset.is_multiple_of(4) => {
                    let idx = ((offset - 0xfe0) >> 2) as usize;
                    u32::from(PL061_IDS[idx])
                }
                _ => 0,
            }
        };
        u64::from(val)
    }

    fn write(&self, offset: u64, _size: usize, value: u64) {
        let mut st = self.state.lock().unwrap();
        let v = (value & 0xff) as u8;
        if offset < GPIODATA_END {
            let mask = ((offset >> 2) & 0xff) as u8;
            st.data_out = (st.data_out & !mask) | (v & mask);
            st.update_level_irqs_and_sink(self.irq_sink.as_ref());
            return;
        }
        match offset {
            GPIODIR => st.dir = v,
            GPIOIS => st.is = v,
            GPIOIBE => st.ibe = v,
            GPIOIEV => st.iev = v,
            GPIOIE => st.ie = v,
            GPIOIC => {
                // Edge-sensitive interrupts are cleared by writing 1s to GPIOIC.
                st.ris &= !(v & !st.is);
            }
            GPIOAFSEL => st.afsel = v,
            _ => return,
        }
        st.update_level_irqs_and_sink(self.irq_sink.as_ref());
    }

    fn name(&self) -> &'static str {
        "pl061-ged"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gic::{FakeIrqSink, IrqEvent};

    #[test]
    fn pl061_ged_power_button_edge_irq_and_primecell_ids() {
        let irq = Arc::new(FakeIrqSink::new());
        let ged = Ged::new(irq.clone());

        for (i, &expected) in PL061_IDS.iter().enumerate() {
            assert_eq!(ged.read(0xfe0 + (i as u64) * 4, 4), u64::from(expected));
        }

        // Configure pin 3 as input, both-edge triggered, interrupt enabled (matching Linux gpio-keys).
        let bit3 = u64::from(1u8 << POWER_BUTTON_PIN);
        ged.write(GPIODIR, 4, 0);
        ged.write(GPIOIS, 4, 0);
        ged.write(GPIOIBE, 4, bit3);
        ged.write(GPIOIE, 4, bit3);
        assert!(irq.take_events().is_empty());

        // Press power button -> raises SPI 35 and reads high at masked GPIODATA offset.
        ged.set_pin(POWER_BUTTON_PIN, true);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_GED, level: true }]);
        assert_eq!(ged.read(GPIOMIS, 4), bit3);
        // Masked read for pin 3: address bits [9:2] == bit3 => offset = bit3 << 2.
        assert_eq!(ged.read(bit3 << 2, 4), bit3);

        // Guest clears interrupt via GPIOIC -> SPI 35 deasserts.
        ged.write(GPIOIC, 4, bit3);
        assert_eq!(ged.read(GPIOMIS, 4), 0);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_GED, level: false }]);

        // Release power button -> falling edge raises SPI 35 again.
        ged.set_pin(POWER_BUTTON_PIN, false);
        assert_eq!(ged.read(bit3 << 2, 4), 0);
        assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_GED, level: true }]);
    }

    #[test]
    fn pl061_ged_debounces_powerdown_and_cancels_cleanly_on_shutdown() {
        let irq = Arc::new(FakeIrqSink::new());
        let ged = Ged::new(irq);
        let start = std::time::Instant::now();
        for _ in 0..10 {
            ged.trigger_powerdown();
        }
        ged.shutdown();
        assert!(start.elapsed() < Duration::from_millis(80), "shutdown must cancel 100ms release promptly");
    }
}
