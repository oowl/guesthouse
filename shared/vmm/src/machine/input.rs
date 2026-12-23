// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host-to-guest input routing for `MachineControlTarget` (`send_key` and `send_input`):
//! injects directly into `<run_dir>/kosm-input.shm` (under advisory `flock` + direct MSI-X 4)
//! once the guest Kosm-Input driver is active, and falls back to PL011 serial RX injection
//! during pre-OS UEFI boot.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use guesthouse_kosm_bus_proto::KosmInputEvent;

use crate::arch::x86_64::Com1Serial;
use crate::control::held::InputOrder;
use crate::control::qcode_to_evdev;
use crate::devices::pl011::{Pl011, uefi_evdev_to_bytes, uefi_qcode_to_bytes};
use crate::pci::{KosmBusPci, XhciPci};
use crate::traits::VmmInputEvent;

const KOSM_INPUT_FLAG_SYNC: u8 = 1 << 0;
const KOSM_INPUT_POINTER_TABLET: u32 = 0;
const KOSM_INPUT_POINTER_MOUSE: u32 = 1;

const KOSM_INPUT_KIND_KEY: u8 = 1;
const KOSM_INPUT_KIND_BTN: u8 = 2;
const KOSM_INPUT_KIND_REL: u8 = 3;
const KOSM_INPUT_KIND_ABS: u8 = 4;
const KOSM_INPUT_KIND_WHEEL: u8 = 5;
const KOSM_INPUT_KIND_POINTER_TARGET: u8 = 6;
const KOSM_INPUT_KIND_SYNC: u8 = 7;

enum SerialRxFallback {
    #[cfg_attr(not(any(test, all(target_os = "macos", target_arch = "aarch64"))), allow(dead_code))]
    Pl011(Arc<Pl011>),
    #[cfg_attr(not(any(test, all(target_os = "linux", target_arch = "x86_64"))), allow(dead_code))]
    Com1(Arc<Com1Serial>),
}

impl SerialRxFallback {
    fn inject_rx(&self, bytes: &[u8]) {
        match self {
            Self::Pl011(uart) => uart.inject_rx(bytes),
            Self::Com1(com1) => com1.inject_rx(bytes),
        }
    }
}

/// Routes `vmm.sock` `send_key` / `send_input` calls to Kosm-Input BAR 4 SHM, xHCI USB HID,
/// or serial console RX (PL011 on ARM64, COM1 on x86_64).
pub(crate) struct MachineInputRouter {
    kosm_bus: Option<Arc<KosmBusPci>>,
    xhci: Option<Arc<XhciPci>>,
    serial: SerialRxFallback,
    xhci_had_input: AtomicBool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) order: Arc<InputOrder>,
}

impl MachineInputRouter {
    #[cfg(test)]
    pub(crate) fn new(kosm_bus: Option<Arc<KosmBusPci>>, pl011: Arc<Pl011>) -> Self {
        Self::with_serial(kosm_bus, None, SerialRxFallback::Pl011(pl011))
    }

    #[cfg_attr(not(all(target_os = "macos", target_arch = "aarch64")), allow(dead_code))]
    pub(crate) fn with_xhci(
        kosm_bus: Option<Arc<KosmBusPci>>,
        xhci: Option<Arc<XhciPci>>,
        pl011: Arc<Pl011>,
    ) -> Self {
        Self::with_serial(kosm_bus, xhci, SerialRxFallback::Pl011(pl011))
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", target_arch = "x86_64"))), allow(dead_code))]
    pub(crate) fn with_com1(
        kosm_bus: Option<Arc<KosmBusPci>>,
        xhci: Option<Arc<XhciPci>>,
        com1: Arc<Com1Serial>,
    ) -> Self {
        Self::with_serial(kosm_bus, xhci, SerialRxFallback::Com1(com1))
    }

    fn with_serial(
        kosm_bus: Option<Arc<KosmBusPci>>,
        xhci: Option<Arc<XhciPci>>,
        serial: SerialRxFallback,
    ) -> Self {
        Self { kosm_bus, xhci, serial, xhci_had_input: AtomicBool::new(false), order: Arc::default() }
    }

    fn release_xhci_if_used(&self) {
        if self.xhci_had_input.swap(false, Ordering::AcqRel)
            && let Some(ref xhci) = self.xhci
        {
            xhci.release_all_input();
        }
    }

    pub(crate) fn send_key(&self, qcode: &str) -> Result<(), String> {
        let evdev = qcode_to_evdev(qcode).ok_or_else(|| format!("unknown qcode '{qcode}'"))?;

        if let Some(ref kb) = self.kosm_bus
            && kb.host().input_guest_ready()
        {
            self.release_xhci_if_used();
            let batch = [
                KosmInputEvent {
                    kind: KOSM_INPUT_KIND_KEY,
                    flags: KOSM_INPUT_FLAG_SYNC,
                    pad: 0,
                    code: u32::from(evdev),
                    value: 1,
                    seq_or_ts: 0,
                },
                KosmInputEvent {
                    kind: KOSM_INPUT_KIND_KEY,
                    flags: KOSM_INPUT_FLAG_SYNC,
                    pad: 0,
                    code: u32::from(evdev),
                    value: 0,
                    seq_or_ts: 0,
                },
            ];
            return push_whole(kb, &batch);
        }

        // Pre-OS UEFI / WinPE / pre-0.4.0 Windows: use xHCI USB HID keyboard if configured.
        if let Some(ref xhci) = self.xhci
            && xhci.has_keyboard_ready()
        {
            self.xhci_had_input.store(true, Ordering::Release);
            xhci.inject_key(evdev);
            return Ok(());
        }

        // Pre-OS UEFI boot (or USB/Kosm-Input absent): route common boot/ASCII keys to serial RX.
        if let Some(bytes) = uefi_qcode_to_bytes(qcode) {
            self.serial.inject_rx(bytes);
        }
        Ok(())
    }

    fn send_usb(&self, events: &[VmmInputEvent]) -> bool {
        let sent = self.xhci.as_ref().is_some_and(|xhci| xhci.inject_input(events));
        if sent {
            self.xhci_had_input.store(true, Ordering::Release);
        }
        sent
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn has_relative_mouse(&self) -> bool {
        let kosm = self.kosm_bus.as_ref().is_some_and(|kb| kb.host().input_guest_ready());
        kosm || self.xhci.as_ref().is_some_and(|xhci| xhci.has_relative_mouse())
    }

    /// Whom buttons and the wheel go to until the pointer next moves the other way.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn select_pointer(&self, relative: bool) -> Result<(), String> {
        if let Some(ref kb) = self.kosm_bus
            && kb.host().input_guest_ready()
        {
            let target = if relative { KOSM_INPUT_POINTER_MOUSE } else { KOSM_INPUT_POINTER_TABLET };
            let event = |kind, code| KosmInputEvent { kind, flags: 0, pad: 0, code, value: 0, seq_or_ts: 0 };
            let batch = [event(KOSM_INPUT_KIND_POINTER_TARGET, target), event(KOSM_INPUT_KIND_SYNC, 0)];
            return kb.host().push_input_batch(&batch).map(drop).map_err(|e| format!("kosm-input: {e}"));
        }
        if let Some(ref xhci) = self.xhci {
            xhci.select_pointer(relative);
        }
        Ok(())
    }

    pub(crate) fn send_input(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }

        if let Some(ref kb) = self.kosm_bus
            && kb.host().has_input_service()
        {
            if kb.host().input_guest_ready() {
                self.release_xhci_if_used();
                let kosm_events = translate_to_kosm_events(events, kb.host().input_active_pointer());
                return push_whole(kb, &kosm_events);
            }

            // Pre-OS UEFI / WinPE: prefer xHCI USB HID keyboard/tablet when configured.
            if self.send_usb(events) {
                return Ok(());
            }

            // Pre-OS UEFI boot: deliver key-down events to serial RX without leaving stale events
            // queued in `kosm-input.shm` for the OS to replay later.
            for &ev in events {
                if let VmmInputEvent::Key { code, down: true } = ev
                    && let Some(bytes) = uefi_evdev_to_bytes(code)
                {
                    self.serial.inject_rx(bytes);
                }
            }
            return Ok(());
        }

        if self.send_usb(events) {
            return Ok(());
        }

        // No Kosm-Input service attached: support key-only serial injection, reject pointer ops. To let go what
        // could never be pressed is no error, or it would be tried again for good.
        let mut saw_non_key = false;
        for &ev in events {
            match ev {
                VmmInputEvent::Key { code, down: true } => {
                    if let Some(bytes) = uefi_evdev_to_bytes(code) {
                        self.serial.inject_rx(bytes);
                    }
                }
                VmmInputEvent::Key { down: false, .. }
                | VmmInputEvent::Button { down: false, .. }
                | VmmInputEvent::Sync => {}
                _ => saw_non_key = true,
            }
        }
        if saw_non_key { Err("kosm-bus input service is not attached".to_string()) } else { Ok(()) }
    }
}

/// All of it or an error: a caller that is refused sends the whole batch again, or takes none of its
/// keys for held.
fn push_whole(kb: &KosmBusPci, events: &[KosmInputEvent]) -> Result<(), String> {
    match kb.host().push_whole_input(events) {
        Ok(true) => Ok(()),
        Ok(false) => Err("kosm-input ring is full".to_string()),
        Err(e) => Err(format!("kosm-input push failed: {e}")),
    }
}

fn translate_to_kosm_events(events: &[VmmInputEvent], active_pointer: u32) -> Vec<KosmInputEvent> {
    let has_abs = events.iter().any(|e| matches!(e, VmmInputEvent::Abs { .. }));
    let has_rel = events.iter().any(|e| matches!(e, VmmInputEvent::Rel { .. }));
    let needs_trailing_sync = !matches!(events.last(), Some(VmmInputEvent::Sync));

    let mut out = Vec::with_capacity(events.len() + 2);
    if has_abs && !has_rel && active_pointer != KOSM_INPUT_POINTER_TABLET {
        out.push(KosmInputEvent {
            kind: KOSM_INPUT_KIND_POINTER_TARGET,
            flags: 0,
            pad: 0,
            code: KOSM_INPUT_POINTER_TABLET,
            value: 0,
            seq_or_ts: 0,
        });
    } else if has_rel && !has_abs && active_pointer != KOSM_INPUT_POINTER_MOUSE {
        out.push(KosmInputEvent {
            kind: KOSM_INPUT_KIND_POINTER_TARGET,
            flags: 0,
            pad: 0,
            code: KOSM_INPUT_POINTER_MOUSE,
            value: 0,
            seq_or_ts: 0,
        });
    }

    for &ev in events {
        let raw = match ev {
            // Windows' driver reports what is held at a sync, so a key pressed and let go before the next
            // one would never have been pressed. Each change is a report of its own, as with QEMU.
            VmmInputEvent::Key { code, down } => KosmInputEvent {
                kind: KOSM_INPUT_KIND_KEY,
                flags: KOSM_INPUT_FLAG_SYNC,
                pad: 0,
                code: u32::from(code),
                value: i32::from(down),
                seq_or_ts: 0,
            },
            VmmInputEvent::Button { code, down } => KosmInputEvent {
                kind: KOSM_INPUT_KIND_BTN,
                flags: KOSM_INPUT_FLAG_SYNC,
                pad: 0,
                code,
                value: i32::from(down),
                seq_or_ts: 0,
            },
            VmmInputEvent::Rel { axis, value } => KosmInputEvent {
                kind: KOSM_INPUT_KIND_REL,
                flags: 0,
                pad: 0,
                code: axis,
                value,
                seq_or_ts: 0,
            },
            VmmInputEvent::Abs { axis, value } => KosmInputEvent {
                kind: KOSM_INPUT_KIND_ABS,
                flags: 0,
                pad: 0,
                code: axis,
                value: value.clamp(0, 32767),
                seq_or_ts: 0,
            },
            VmmInputEvent::Wheel { axis, value } => KosmInputEvent {
                kind: KOSM_INPUT_KIND_WHEEL,
                flags: 0,
                pad: 0,
                code: axis,
                value,
                seq_or_ts: 0,
            },
            VmmInputEvent::Sync => KosmInputEvent {
                kind: KOSM_INPUT_KIND_SYNC,
                flags: 0,
                pad: 0,
                code: 0,
                value: 0,
                seq_or_ts: 0,
            },
        };
        out.push(raw);
    }

    if needs_trailing_sync {
        out.push(KosmInputEvent {
            kind: KOSM_INPUT_KIND_SYNC,
            flags: 0,
            pad: 0,
            code: 0,
            value: 0,
            seq_or_ts: 0,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    #[cfg(target_os = "macos")]
    use std::io::{Read, Seek, SeekFrom};

    use guesthouse_kosm_bus_proto::{
        KOSM_BUS_BAR4_INPUT_SIZE, KOSM_INPUT_SHM_FILE, KOSM_INPUT_SLICE_CAPACITY, KOSM_IRQ_ARMED, KosmRingHdr,
    };
    #[cfg(target_os = "macos")]
    use guesthouse_kosm_bus_proto::{
        KOSM_BUS_MSIX_INPUT_BASE, KOSM_BUS_MSIX_TABLE_OFFSET, KOSM_INPUT_SLICE_DESC_OFFSET,
        KOSM_INPUT_SLICE_ENTRY_SIZE, KOSM_IRQ_FIRED,
    };

    use super::*;
    use crate::gic::FakeIrqSink;
    #[cfg(target_os = "macos")]
    use crate::gic::IrqEvent;
    #[cfg(target_os = "macos")]
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE, PCIE_MMIO32_BASE};
    use crate::mem::FakeStage2Mapper;
    use crate::pci::bus::PciBdf;
    #[cfg(target_os = "macos")]
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};
    #[cfg(target_os = "macos")]
    use crate::pci::ecam::PciEcamDevice;
    use crate::pci::parse_kosm_bus_services;
    use crate::traits::MmioDevice;

    fn read_pl011_rx(uart: &Pl011, count: usize) -> Vec<u8> {
        (0..count).map(|_| uart.read(0x000, 4) as u8).collect()
    }

    #[test]
    fn send_key_routes_to_pl011_when_no_kosm_input_is_attached() {
        let irq = Arc::new(FakeIrqSink::new());
        let pl011 = Arc::new(Pl011::with_writer(irq.clone(), None));
        let router = MachineInputRouter::new(None, pl011.clone());

        router.send_key("spc").unwrap();
        router.send_key("ret").unwrap();
        router.send_key("up").unwrap();
        assert_eq!(pl011.rx_pending(), 5);
        assert_eq!(read_pl011_rx(&pl011, 5), b" \r\x1b[A");
        assert!(router.send_key("no_such_key").is_err());

        // Verify Kosm event translation logic cross-platform.
        let translated = translate_to_kosm_events(
            &[VmmInputEvent::Abs { axis: 0, value: 16384 }, VmmInputEvent::Button { code: 0, down: true }],
            KOSM_INPUT_POINTER_MOUSE,
        );
        assert!(translated.len() >= 4);
        assert_eq!(translated.last().unwrap().kind, KOSM_INPUT_KIND_SYNC);
    }

    #[test]
    fn a_key_or_button_pressed_and_let_go_in_one_batch_is_seen_by_the_guest() {
        let batch = [
            VmmInputEvent::Key { code: 48, down: true },
            VmmInputEvent::Key { code: 48, down: false },
            VmmInputEvent::Button { code: 0, down: true },
            VmmInputEvent::Button { code: 0, down: false },
        ];
        let sent = translate_to_kosm_events(&batch, KOSM_INPUT_POINTER_MOUSE);
        let reports: Vec<_> = sent.iter().filter(|e| e.flags == KOSM_INPUT_FLAG_SYNC).collect();
        assert_eq!(reports.iter().map(|e| e.value).collect::<Vec<_>>(), [1, 0, 1, 0]);

        // The two axes of one move stay one report.
        let sent = translate_to_kosm_events(
            &[VmmInputEvent::Rel { axis: 0, value: 4 }, VmmInputEvent::Rel { axis: 1, value: 2 }],
            KOSM_INPUT_POINTER_MOUSE,
        );
        assert!(sent.iter().all(|e| e.flags == 0), "{sent:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn send_key_and_send_input_use_pl011_pre_os_then_kosm_input_once_guest_ready() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let irq = Arc::new(FakeIrqSink::new());
        let stage2 = Arc::new(FakeStage2Mapper::new());
        let pl011 = Arc::new(Pl011::with_writer(irq.clone(), None));
        let bdf = PciBdf::new(0, 0x10, 1);

        let kb = Arc::new(
            KosmBusPci::create(
                bdf,
                dir.path().to_path_buf(),
                parse_kosm_bus_services("input").unwrap(),
                irq.clone(),
                stage2.clone(),
                Arc::new(|| 0),
            )
            .unwrap(),
        );
        let bus = Arc::new(PciBus::new());
        bus.add_device(kb.clone()).unwrap();
        let ecam = bus.ecam_device();
        let mmio32 = bus.mmio32_device();

        // Enable MEMORY decoding + MSI-X vector 4 (Kosm-Input).
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let bar0_rel = bus.mapped_bar_ipa(bdf, 0).unwrap() - PCIE_MMIO32_BASE;
        let vec4_off =
            bar0_rel + u64::from(KOSM_BUS_MSIX_TABLE_OFFSET) + u64::from(KOSM_BUS_MSIX_INPUT_BASE) * 16;
        mmio32.write(vec4_off, 8, GICM_DOORBELL_IPA);
        mmio32.write(vec4_off + 8, 4, u64::from(MSI_INTID_BASE + u32::from(KOSM_BUS_MSIX_INPUT_BASE)));
        mmio32.write(vec4_off + 12, 4, 0);
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x42), 2, 1 << 15);

        let router = MachineInputRouter::new(Some(kb.clone()), pl011.clone());

        // 1. Pre-OS UEFI boot (`guest_ready() == false`): `send_key` routes to PL011 RX!
        assert!(!kb.host().input_guest_ready());
        router.send_key("spc").unwrap();
        router.send_key("ret").unwrap();
        router.send_key("up").unwrap();
        assert_eq!(pl011.rx_pending(), 5);
        assert_eq!(read_pl011_rx(&pl011, 5), b" \r\x1b[A");
        assert!(irq.take_events().is_empty(), "pre-OS send_key must not fire Kosm-Input MSI-X");

        // Unknown qcode is rejected cleanly.
        assert!(router.send_key("no_such_key").is_err());

        // 2. Simulate guest `kosm_input` driver arming `irq_state = KOSM_IRQ_ARMED`.
        let shm_path = dir.path().join(KOSM_INPUT_SHM_FILE);
        let shm_file = OpenOptions::new().read(true).write(true).open(&shm_path).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: mapping existing 64 KiB `kosm-input.shm` created by `KosmBusPci`.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                KOSM_BUS_BAR4_INPUT_SIZE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shm_file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapped, libc::MAP_FAILED);
        // SAFETY: page-aligned 64 KiB SHM starts with `KosmRingHdr`.
        let hdr = unsafe { &*(mapped.cast::<KosmRingHdr>()) };
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);
        assert!(kb.host().input_guest_ready());

        // `send_key("ret")` now injects into `kosm-input.shm` (press + release) and raises MSI-X 4!
        router.send_key("ret").unwrap();
        assert_eq!(pl011.rx_pending(), 0, "guest-ready send_key must not touch PL011");
        assert_eq!(hdr.head.load(Ordering::Acquire), 2);
        assert_eq!(hdr.irq_state.load(Ordering::Acquire), KOSM_IRQ_FIRED);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi {
                address: GICM_DOORBELL_IPA,
                intid: MSI_INTID_BASE + u32::from(KOSM_BUS_MSIX_INPUT_BASE),
            }]
        );

        // Re-arm and test `send_input` with abs + btn + wheel (auto-sync appended).
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);
        router
            .send_input(&[
                VmmInputEvent::Abs { axis: 0, value: 16384 },
                VmmInputEvent::Abs { axis: 1, value: 8192 },
                VmmInputEvent::Button { code: 0, down: true },
            ])
            .unwrap();
        // 2 previous key events + 3 input events + 1 auto-sync = 6 total events.
        assert_eq!(hdr.head.load(Ordering::Acquire), 6);
        assert_eq!(
            irq.take_events(),
            vec![IrqEvent::Msi {
                address: GICM_DOORBELL_IPA,
                intid: MSI_INTID_BASE + u32::from(KOSM_BUS_MSIX_INPUT_BASE),
            }]
        );

        // Read back the 6 slots from disk/SHM and verify exact 16-byte wire format.
        let mut f = shm_file;
        f.seek(SeekFrom::Start(u64::from(KOSM_INPUT_SLICE_DESC_OFFSET))).unwrap();
        let mut raw = vec![0u8; 6 * KOSM_INPUT_SLICE_ENTRY_SIZE as usize];
        f.read_exact(&mut raw).unwrap();
        let kind_at = |i: usize| raw[i * 16];
        let code_at = |i: usize| u32::from_le_bytes(raw[i * 16 + 4..i * 16 + 8].try_into().unwrap());
        let val_at = |i: usize| i32::from_le_bytes(raw[i * 16 + 8..i * 16 + 12].try_into().unwrap());
        assert_eq!((kind_at(0), code_at(0), val_at(0)), (KOSM_INPUT_KIND_KEY, 28, 1));
        assert_eq!((kind_at(1), code_at(1), val_at(1)), (KOSM_INPUT_KIND_KEY, 28, 0));
        assert_eq!((kind_at(2), code_at(2), val_at(2)), (KOSM_INPUT_KIND_ABS, 0, 16384));
        assert_eq!((kind_at(3), code_at(3), val_at(3)), (KOSM_INPUT_KIND_ABS, 1, 8192));
        assert_eq!((kind_at(4), code_at(4), val_at(4)), (KOSM_INPUT_KIND_BTN, 0, 1));
        assert_eq!(kind_at(5), KOSM_INPUT_KIND_SYNC);

        // SAFETY: `mapped` was returned by `mmap`.
        unsafe { libc::munmap(mapped, KOSM_BUS_BAR4_INPUT_SIZE as usize) };
        bus.reset_all();
    }

    #[test]
    fn send_key_without_kosm_bus_injects_into_pl011() {
        let irq = Arc::new(FakeIrqSink::new());
        let pl011 = Arc::new(Pl011::with_writer(irq, None));
        let router = MachineInputRouter::new(None, pl011.clone());

        router.send_key("esc").unwrap();
        router.send_key("tab").unwrap();
        router.send_key("backspace").unwrap();
        assert_eq!(read_pl011_rx(&pl011, 3), b"\x1b\t\x08");

        // Non-key pointer events without Kosm-Input return a clear error.
        assert!(router.send_input(&[VmmInputEvent::Abs { axis: 0, value: 100 }]).is_err());
    }

    #[test]
    fn send_key_and_send_input_route_to_com1_fallback_on_x86_64() {
        use crate::pio::PioDevice;

        let irq = Arc::new(FakeIrqSink::new());
        let com1 = Arc::new(Com1Serial::new(irq, None).unwrap());
        let router = MachineInputRouter::with_com1(None, None, com1.clone());

        router.send_key("spc").unwrap();
        router.send_key("ret").unwrap();
        router
            .send_input(&[
                VmmInputEvent::Key { code: 1, down: true }, // KEY_ESC
                VmmInputEvent::Key { code: 1, down: false },
                VmmInputEvent::Sync,
            ])
            .unwrap();
        assert_eq!(com1.rx_pending(), 3);
        let got: Vec<u8> = (0..3).map(|_| com1.pio_read(0, 1) as u8).collect();
        assert_eq!(got, b" \r\x1b");
        let button = |down| [VmmInputEvent::Button { code: 0, down }, VmmInputEvent::Sync];
        assert!(router.send_input(&button(true)).is_err());
        router.send_input(&button(false)).unwrap();
        assert!(router.send_input(&[VmmInputEvent::Abs { axis: 0, value: 100 }]).is_err());
    }

    #[test]
    fn handoff_to_kosm_input_releases_held_xhci_keys_and_buttons() {
        use crate::mem::GuestMemory;
        use crate::pci::xhci::XhciConfig;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let mem = Arc::new(GuestMemory::new(0x100000).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let stage2 = Arc::new(FakeStage2Mapper::new());
        let pl011 = Arc::new(Pl011::with_writer(irq.clone(), None));
        let kb = Arc::new(
            KosmBusPci::create(
                PciBdf::new(0, 0x10, 1),
                dir.path().to_path_buf(),
                parse_kosm_bus_services("input").unwrap(),
                irq.clone(),
                stage2,
                Arc::new(|| 0),
            )
            .unwrap(),
        );
        let xhci = Arc::new(XhciPci::new(XhciConfig::default(), mem, irq).unwrap());
        let router = MachineInputRouter::with_xhci(Some(kb.clone()), Some(xhci.clone()), pl011);

        // Mark xhci_had_input via state transition check: simulate guest arming kosm-input.shm.
        assert!(!kb.host().input_guest_ready());
        router.xhci_had_input.store(true, Ordering::Release);
        let shm_path = dir.path().join(KOSM_INPUT_SHM_FILE);
        let shm_file = OpenOptions::new().read(true).write(true).open(&shm_path).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: mapping existing 64 KiB `kosm-input.shm`.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                KOSM_BUS_BAR4_INPUT_SIZE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shm_file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapped, libc::MAP_FAILED);
        // SAFETY: page-aligned SHM starts with `KosmRingHdr`.
        let hdr = unsafe { &*(mapped.cast::<KosmRingHdr>()) };
        hdr.irq_state.store(KOSM_IRQ_ARMED, Ordering::Release);

        router.send_input(&[VmmInputEvent::Key { code: 30, down: false }, VmmInputEvent::Sync]).unwrap();
        assert!(!router.xhci_had_input.load(Ordering::Acquire));

        // With room for one event a batch is refused whole, so sending it again presses nothing twice.
        let head = hdr.head.load(Ordering::Acquire);
        hdr.tail.store(head.wrapping_sub(u64::from(KOSM_INPUT_SLICE_CAPACITY) - 1), Ordering::Release);
        let tap = [VmmInputEvent::Key { code: 30, down: true }, VmmInputEvent::Key { code: 30, down: false }];
        assert!(router.send_input(&tap).is_err());
        assert!(router.send_key("a").is_err());
        assert_eq!(hdr.head.load(Ordering::Acquire), head);
        hdr.tail.store(head, Ordering::Release);
        router.send_input(&tap).unwrap();
        assert_eq!(hdr.head.load(Ordering::Acquire), head + 3, "down, up and a sync");

        // SAFETY: `mapped` was returned by `mmap`.
        unsafe { libc::munmap(mapped, KOSM_BUS_BAR4_INPUT_SIZE as usize) };
        let _ = xhci;
    }
}
