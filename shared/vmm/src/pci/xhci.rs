// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! xHCI 1.1 (`qemu-xhci`, `1b36:000d`, class `0C:03:30`) PCIe controller with:
//! - Ports 1–2: USB 2.0 HID Boot Keyboard and Absolute Tablet (pre-OS, WinPE, pre-`0.4.0` Windows)
//! - Ports 5–6: USB 3.0 BOT Mass Storage CD-ROM (`--cdrom` and `--answer-disc`)
//! - Port 9: Removable USB 3.0 BOT read-write disk (`--usb-stick`)
//! - Port 10, on Linux hosts: a relative USB 2.0 HID mouse, for a pointer a window has captured
//! - Ports 4 and 7–8, and 11–16 on Linux hosts: devices of the PC (`hotplug.rs`)
//!
//! Enables stock EDK2 `edk2-aarch64-code.fd` and Windows 11 ARM64 WinPE to boot ISOs directly
//! over `guesthouse-vmm` with zero QEMU and working USB keyboard/tablet input.

mod camera;
mod device;
mod hid;
mod hotplug;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod passthrough;
mod registers;
mod regs;
mod ring_exec;
mod storage;
#[cfg(test)]
mod storage_tests;
mod trb;
mod usb_stick;

use crate::layout::INTID_PCIE_INTA;
use crate::mem::GuestMemory;
use crate::pci::ahci::media::CdromMedia;
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice};
use crate::pci::msix::{MSIX_CAP_SIZE, MsixState};
use crate::traits::{DiscError, IrqSink, VmmInputEvent};
pub use camera::CameraSocketServer;
use camera::UsbUvcCamera;
use device::UsbDevice;
use hid::{UsbHidKeyboard, UsbHidMouse, UsbHidTablet, WINDOW_INPUT};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use passthrough::AttachedUsbInfo;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use passthrough::{PassthroughWorker, UsbPassthroughDevice};
use regs::*;
use ring_exec::{complete_transfer_td, process_command, wake_ep};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use storage::UsbMassStorageCdrom;
use trb::{ErdpSplit, EventRing, RingCursor, Trb};
use usb_stick::UsbMassStorageStick;

/// Configuration for creating an [`XhciPci`] controller.
#[derive(Clone, Debug)]
pub struct XhciConfig {
    pub bdf: PciBdf,
    pub intx_intid: u32,
    pub cdrom: Option<PathBuf>,
    pub answer_disc: Option<PathBuf>,
    pub usb_stick: Option<PathBuf>,
    /// A mouse that moves by steps, beside the tablet, as QEMU's `usb-mouse`.
    pub relative_mouse: bool,
}

impl Default for XhciConfig {
    fn default() -> Self {
        let bdf = PciBdf::new(0, 6, 0);
        Self {
            bdf,
            intx_intid: INTID_PCIE_INTA + (u32::from(bdf.dev) % 4),
            cdrom: None,
            answer_disc: None,
            usb_stick: None,
            relative_mouse: false,
        }
    }
}

struct PortState {
    portsc: u32,
    portpmsc: u32,
    portli: u32,
    connected_speed: Option<u32>,
}

impl PortState {
    fn disconnected() -> Self {
        Self { portsc: PORTSC_PP | PORTSC_PLS_RXDETECT, portpmsc: 0, portli: 0, connected_speed: None }
    }

    fn connected(speed: u32) -> Self {
        let portsc = if speed == SPEED_SUPER {
            PORTSC_PP | PORTSC_CCS | PORTSC_PED | PORTSC_CSC | PORTSC_PLS_U0 | (speed << PORTSC_SPEED_SHIFT)
        } else {
            PORTSC_PP | PORTSC_CCS | PORTSC_CSC | PORTSC_PLS_POLLING | (speed << PORTSC_SPEED_SHIFT)
        };
        Self { portsc, portpmsc: 0, portli: 0, connected_speed: Some(speed) }
    }

    fn reset_keep_device(&mut self) {
        if let Some(speed) = self.connected_speed {
            self.portsc = if speed == SPEED_SUPER {
                PORTSC_PP
                    | PORTSC_CCS
                    | PORTSC_PED
                    | PORTSC_CSC
                    | PORTSC_PLS_U0
                    | (speed << PORTSC_SPEED_SHIFT)
            } else {
                PORTSC_PP | PORTSC_CCS | PORTSC_CSC | PORTSC_PLS_POLLING | (speed << PORTSC_SPEED_SHIFT)
            };
        } else {
            self.portsc = PORTSC_PP | PORTSC_PLS_RXDETECT;
        }
        self.portpmsc = 0;
        self.portli = 0;
    }
}

#[derive(Clone, Debug, Default)]
struct EndpointState {
    state: u32,
    cursor: RingCursor,
    max_packet: u16,
    ep_type: u8,
}

struct SlotState {
    enabled: bool,
    port_id: u8, // 1-based
    dev_ctx_gpa: u64,
    slot_state: u32,
    eps: [EndpointState; 32], // indexed by DCI 1..=31
}

impl Default for SlotState {
    fn default() -> Self {
        Self {
            enabled: false,
            port_id: 0,
            dev_ctx_gpa: 0,
            slot_state: SLOT_STATE_DISABLED,
            eps: std::array::from_fn(|_| EndpointState::default()),
        }
    }
}

struct XhciState {
    pci_cfg: PciConfigRegs,
    intx_disabled: bool,
    pci_intx_pending: bool,
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    crcr: u64,
    cmd_cursor: RingCursor,
    dcbaap: u64,
    config: u32,
    ports: [PortState; MAX_PORTS],
    slots: [SlotState; MAX_SLOTS],
    event_ring: EventRing,
    keyboard: UsbHidKeyboard,
    tablet: UsbHidTablet,
    mouse: Option<UsbHidMouse>,
    /// The mouse has the buttons and the wheel, and not the tablet.
    mouse_chosen: bool,
    camera: UsbUvcCamera,
    cdrom: Option<UsbMassStorageCdrom>,
    answer_disc: Option<UsbMassStorageCdrom>,
    usb_stick: Option<UsbMassStorageStick>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    passthrough: [Option<Arc<UsbPassthroughDevice>>; PASSTHROUGH_PORTS.len()],
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    worker: PassthroughWorker,
}

impl XhciState {
    fn new(
        cdrom: Option<UsbMassStorageCdrom>,
        answer_disc: Option<UsbMassStorageCdrom>,
        usb_stick: Option<UsbMassStorageStick>,
        relative_mouse: bool,
    ) -> Self {
        let mut ports = std::array::from_fn(|_| PortState::disconnected());
        ports[PORT_HID_KEYBOARD - 1] = PortState::connected(SPEED_HIGH);
        ports[PORT_HID_TABLET - 1] = PortState::connected(SPEED_HIGH);
        if relative_mouse {
            ports[PORT_HID_MOUSE - 1] = PortState::connected(SPEED_HIGH);
        }
        if cdrom.is_some() {
            ports[PORT_CDROM - 1] = PortState::connected(SPEED_SUPER);
        }
        if answer_disc.is_some() {
            ports[PORT_ANSWER_DISC - 1] = PortState::connected(SPEED_SUPER);
        }
        if usb_stick.is_some() {
            ports[PORT_USB_STICK - 1] = PortState::connected(SPEED_SUPER);
        }
        Self {
            pci_cfg: PciConfigRegs::default(),
            intx_disabled: false,
            pci_intx_pending: false,
            usbcmd: 0,
            usbsts: USBSTS_HCH,
            dnctrl: 0,
            crcr: 0,
            cmd_cursor: RingCursor::default(),
            dcbaap: 0,
            config: MAX_SLOTS as u32,
            ports,
            slots: std::array::from_fn(|_| SlotState::default()),
            event_ring: EventRing::default(),
            keyboard: UsbHidKeyboard::new(),
            tablet: UsbHidTablet::new(),
            mouse: relative_mouse.then(UsbHidMouse::new),
            mouse_chosen: false,
            camera: UsbUvcCamera::new(),
            cdrom,
            answer_disc,
            usb_stick,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            passthrough: std::array::from_fn(|_| None),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            worker: PassthroughWorker::default(),
        }
    }

    fn port_count(&self) -> usize {
        port_count(self.mouse.is_some(), MORE_USB2_PORTS)
    }

    fn hard_reset(&mut self) {
        self.usbcmd = 0;
        self.usbsts = USBSTS_HCH;
        self.dnctrl = 0;
        self.crcr = 0;
        self.cmd_cursor = RingCursor::default();
        self.dcbaap = 0;
        self.config = MAX_SLOTS as u32;
        self.event_ring.reset();
        for p in &mut self.ports {
            p.reset_keep_device();
        }
        for s in &mut self.slots {
            *s = SlotState::default();
        }
        self.keyboard.reset();
        self.tablet.reset();
        if let Some(ref mut mouse) = self.mouse {
            mouse.reset();
        }
        self.mouse_chosen = false;
        self.camera.reset();
        if let Some(ref mut cd) = self.cdrom {
            cd.reset();
        }
        if let Some(ref mut ad) = self.answer_disc {
            ad.reset();
        }
        if let Some(ref mut stick) = self.usb_stick {
            stick.reset();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let _ = self.worker.cancel_all(false);
            for dev in self.passthrough.iter().flatten() {
                self.worker.reset(dev.info.port_id);
            }
        }
    }

    fn cancel_slot(&mut self, slot_i: usize) {
        self.cancel_endpoints(slot_i, u32::MAX);
    }

    fn cancel_endpoints(&mut self, slot_i: usize, mask: u32) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let _ = self.worker.cancel(slot_i, mask, false);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = (slot_i, mask);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn retire_uncertain_out(&mut self, mem: &GuestMemory, retired: Vec<((usize, usize), RingCursor)>) {
        for ((slot_i, dci), post_cursor) in retired {
            let slot = &mut self.slots[slot_i];
            if slot.enabled && (1..=31).contains(&dci) {
                slot.eps[dci].cursor = post_cursor;
                if slot.dev_ctx_gpa != 0 {
                    let deq_raw = post_cursor.dequeue | u64::from(post_cursor.cycle);
                    let _ = mem
                        .write_bytes(slot.dev_ctx_gpa + (dci as u64) * 0x20 + 0x08, &deq_raw.to_le_bytes());
                }
            }
        }
    }

    fn cancel_endpoints_retiring_out(&mut self, mem: &GuestMemory, slot_i: usize, mask: u32) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let retired = self.worker.cancel(slot_i, mask, true);
            self.retire_uncertain_out(mem, retired);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = (mem, slot_i, mask);
    }

    fn halt_controller(&mut self, mem: &GuestMemory) {
        self.usbsts |= USBSTS_HCH;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let retired = self.worker.cancel_all(true);
            self.retire_uncertain_out(mem, retired);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = mem;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn passthrough_device(&self, port_id: u8) -> Option<&Arc<UsbPassthroughDevice>> {
        self.passthrough.iter().flatten().find(|dev| dev.info.port_id == port_id)
    }

    fn reset_device(&mut self, port_id: u8) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if self.passthrough_device(port_id).is_some() {
            for (idx, slot) in self.slots.iter().enumerate() {
                if slot.port_id == port_id {
                    let _ = self.worker.cancel(idx, u32::MAX, false);
                }
            }
            self.worker.reset(port_id);
            return;
        }
        if let Some(dev) = self.device_mut(port_id) {
            dev.reset();
        }
    }

    // Only emulated devices may execute synchronously under the controller lock.
    fn device_mut(&mut self, port_id: u8) -> Option<&mut dyn UsbDevice> {
        match usize::from(port_id) {
            PORT_HID_KEYBOARD => Some(&mut self.keyboard),
            PORT_HID_TABLET => Some(&mut self.tablet),
            PORT_HID_MOUSE => self.mouse.as_mut().map(|d| d as &mut dyn UsbDevice),
            PORT_CAMERA => Some(&mut self.camera),
            PORT_CDROM => self.cdrom.as_mut().map(|d| d as &mut dyn UsbDevice),
            PORT_ANSWER_DISC => self.answer_disc.as_mut().map(|d| d as &mut dyn UsbDevice),
            PORT_USB_STICK => self.usb_stick.as_mut().map(|d| d as &mut dyn UsbDevice),
            _ => None,
        }
    }

    fn enqueue_event(&mut self, mem: &GuestMemory, trb: Trb) -> bool {
        let want_irq = self.event_ring.push(mem, trb);
        if want_irq {
            self.usbsts |= USBSTS_EINT;
            (self.usbcmd & USBCMD_INTE) != 0
        } else {
            false
        }
    }
}

// Shared with the lazy passthrough worker. The PCI owner stops and joins the
// worker before releasing the controller's guest memory and interrupt sink.
struct XhciCore {
    state: Mutex<XhciState>,
    mem: Arc<GuestMemory>,
    intx_intid: u32,
    irq_sink: Arc<dyn IrqSink>,
    msix: Arc<MsixState>,
}

impl XhciCore {
    // Keep the state lock through delivery. The KVM and HVF sinks call the
    // hypervisor directly and never re-enter PCI. Thus reset or an ack cannot
    // overtake an assertion, and a late deassertion cannot erase a new event.
    fn deassert_intx(&self, st: &mut XhciState) {
        if std::mem::take(&mut st.pci_intx_pending) {
            let _ = self.irq_sink.set_spi(self.intx_intid, false);
        }
    }

    fn set_irq(&self, st: &mut XhciState, asserted: bool) {
        if !asserted {
            self.msix.clear_pending(0);
            self.deassert_intx(st);
        } else if self.msix.is_enabled() {
            // xHCI 1.1 §4.17.5: MSI-X delivery auto-clears IMAN.IP so guests
            // acknowledging via ERDP.EHB without an IMAN write do not re-trigger.
            let _ = self.msix.raise(0, self.irq_sink.as_ref());
            st.event_ring.iman &= !IMAN_IP;
        } else if !st.intx_disabled {
            st.pci_intx_pending = true;
            let _ = self.irq_sink.set_spi(self.intx_intid, true);
        }
    }

    fn finish_erdp_ehb(&self, st: &mut XhciState) {
        let has_events = st.event_ring.has_pending_events();
        if has_events {
            st.event_ring.iman |= IMAN_IP;
            st.usbsts |= USBSTS_EINT;
        }
        let enabled = (st.usbcmd & USBCMD_INTE) != 0 && (st.event_ring.iman & IMAN_IE) != 0;
        if self.msix.is_enabled() {
            if enabled && has_events {
                self.set_irq(st, true);
            } else {
                st.event_ring.iman &= !IMAN_IP;
                self.set_irq(st, false);
            }
        } else if enabled && ((st.event_ring.iman & IMAN_IP) != 0 || has_events) {
            if !st.pci_intx_pending {
                self.set_irq(st, true);
            }
        } else {
            self.set_irq(st, false);
        }
    }

    fn port_changed(&self, st: &mut XhciState, port_id: u8) {
        if st.usbsts & USBSTS_HCH == 0 {
            st.usbsts |= USBSTS_PCD;
            if st.enqueue_event(&self.mem, Trb::port_status_change(port_id)) {
                self.set_irq(st, true);
            }
        }
    }
}

/// Which HID devices have something new to say.
#[derive(Clone, Copy, Default)]
struct HidChanged {
    keyboard: bool,
    tablet: bool,
    mouse: bool,
}

/// The mouse, if it has the buttons and the guest has set it up.
fn chosen_mouse(st: &mut XhciState) -> Option<&mut UsbHidMouse> {
    let chosen = st.mouse_chosen;
    st.mouse.as_mut().filter(|mouse| chosen && mouse.is_configured())
}

/// Moves the buttons to the other pointer. One still held on the first would never be let go there.
fn choose_pointer(st: &mut XhciState, relative: bool) -> HidChanged {
    let relative = relative && st.mouse.is_some();
    if std::mem::replace(&mut st.mouse_chosen, relative) == relative {
        return HidChanged::default();
    }
    if relative {
        HidChanged { tablet: st.tablet.release_all(), ..HidChanged::default() }
    } else {
        HidChanged { mouse: st.mouse.as_mut().is_some_and(UsbHidMouse::release_all), ..HidChanged::default() }
    }
}

/// PCIe xHCI 1.1 controller (`qemu-xhci`).
pub struct XhciPci {
    core: Arc<XhciCore>,
    bdf: PciBdf,
    bars: [BarDef; 1],
    cd_rd_bytes: Arc<AtomicU64>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for XhciPci {
    fn drop(&mut self) {
        let handle = self.core.state.lock().unwrap_or_else(|e| e.into_inner()).worker.stop();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl XhciPci {
    /// Construct a new xHCI 1.1 controller with USB HID Keyboard/Tablet and optional CD-ROMs.
    pub fn new(cfg: XhciConfig, mem: Arc<GuestMemory>, irq_sink: Arc<dyn IrqSink>) -> io::Result<Self> {
        let cd_rd_bytes = Arc::new(AtomicU64::new(0));
        let answer_rd_bytes = Arc::new(AtomicU64::new(0));
        let cdrom = match cfg.cdrom {
            Some(ref path) => {
                Some(UsbMassStorageCdrom::new(0, Some(CdromMedia::open(path)?), Arc::clone(&cd_rd_bytes)))
            }
            None => None,
        };
        let answer_disc = match cfg.answer_disc {
            Some(ref path) => {
                Some(UsbMassStorageCdrom::new(1, Some(CdromMedia::open(path)?), Arc::clone(&answer_rd_bytes)))
            }
            None => None,
        };
        let usb_stick = match cfg.usb_stick {
            Some(ref path) => Some(UsbMassStorageStick::open(path)?),
            None => None,
        };
        let msix = Arc::new(
            MsixState::new(MSIX_VECTORS, 0, MSIX_TABLE_OFF, 0, MSIX_PBA_OFF)
                .with_devid(cfg.bdf.requester_id()),
        );
        let bars = [BarDef { index: 0, size: BAR0_SIZE, kind: BarKind::Mem64 { prefetchable: false } }];
        Ok(Self {
            bdf: cfg.bdf,
            bars,
            cd_rd_bytes,
            core: Arc::new(XhciCore {
                mem,
                irq_sink,
                msix,
                intx_intid: cfg.intx_intid,
                state: Mutex::new(XhciState::new(cdrom, answer_disc, usb_stick, cfg.relative_mouse)),
            }),
        })
    }

    pub const fn name(&self) -> &'static str {
        "qemu-xhci"
    }

    pub fn has_cdrom(&self) -> bool {
        self.core.state.lock().unwrap_or_else(|e| e.into_inner()).cdrom.is_some()
    }

    pub fn cd_rd_bytes(&self) -> u64 {
        self.cd_rd_bytes.load(Ordering::Relaxed)
    }

    /// True once the guest OS/firmware has configured the USB HID keyboard.
    pub fn has_keyboard_ready(&self) -> bool {
        self.core.state.lock().unwrap_or_else(|e| e.into_inner()).keyboard.is_configured()
    }

    /// True once the guest OS/firmware has configured the USB HID tablet.
    pub fn has_tablet_ready(&self) -> bool {
        self.core.state.lock().unwrap_or_else(|e| e.into_inner()).tablet.is_configured()
    }

    /// Inject a single evdev key press + release into the USB HID keyboard.
    pub fn inject_key(&self, evdev: u16) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keyboard.push_evdev(evdev, true);
        st.keyboard.push_evdev(evdev, false);
        if wake_ep(&mut st, &self.core.mem, PORT_HID_KEYBOARD as u8, 3) {
            self.core.set_irq(&mut st, true);
        }
    }

    pub fn has_relative_mouse(&self) -> bool {
        self.core.state.lock().unwrap_or_else(|e| e.into_inner()).mouse.is_some()
    }

    /// Gives the buttons and the wheel to the relative mouse, or back to the tablet.
    pub fn select_pointer(&self, relative: bool) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let changed = choose_pointer(&mut st, relative);
        self.wake_hid(&mut st, changed);
    }

    fn wake_hid(&self, st: &mut XhciState, changed: HidChanged) {
        let mut irq = false;
        for (changed, port) in [
            (changed.keyboard, PORT_HID_KEYBOARD),
            (changed.tablet, PORT_HID_TABLET),
            (changed.mouse, PORT_HID_MOUSE),
        ] {
            if changed {
                irq |= wake_ep(st, &self.core.mem, port as u8, 3);
            }
        }
        if irq {
            self.core.set_irq(st, true);
        }
    }

    /// Inject input events into the USB HID keyboard, tablet and mouse. Motion goes by its kind, and
    /// buttons and the wheel to whichever moved last or was chosen.
    /// Returns `true` if at least one HID event was queued on a configured device.
    pub fn inject_input(&self, events: &[VmmInputEvent]) -> bool {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut tab_dirty = false;
        let mut changed = HidChanged::default();
        let mut handled = false;
        for &ev in events {
            match ev {
                VmmInputEvent::Key { code, down } => {
                    if st.keyboard.is_configured() {
                        st.keyboard.push_evdev(code, down);
                        changed.keyboard = true;
                        handled = true;
                    }
                }
                VmmInputEvent::Abs { axis, value } => {
                    if st.tablet.is_configured() {
                        changed.mouse |= choose_pointer(&mut st, false).mouse;
                        st.tablet.set_abs(axis, value);
                        tab_dirty = true;
                        changed.tablet = true;
                        handled = true;
                    }
                }
                VmmInputEvent::Rel { axis, value } => {
                    if st.mouse.as_ref().is_some_and(UsbHidMouse::is_configured) {
                        changed.tablet |= choose_pointer(&mut st, true).tablet;
                        if let Some(ref mut mouse) = st.mouse {
                            mouse.push(
                                if axis == 0 { value } else { 0 },
                                if axis == 1 { value } else { 0 },
                                0,
                            );
                        }
                        changed.mouse = true;
                        handled = true;
                    }
                }
                VmmInputEvent::Button { code, down } => {
                    if let Some(mouse) = chosen_mouse(&mut st) {
                        mouse.set_button(code, down);
                        changed.mouse = true;
                        handled = true;
                    } else if st.tablet.is_configured() {
                        st.tablet.set_button(code, down);
                        tab_dirty = true;
                        if WINDOW_INPUT {
                            // Each change is a report, or a click in one batch would come out as nothing.
                            st.tablet.sync();
                            tab_dirty = false;
                        }
                        changed.tablet = true;
                        handled = true;
                    }
                }
                VmmInputEvent::Wheel { axis, value } => {
                    // Neither report has a place for a wheel that turns sideways.
                    let value = if axis == 0 || !WINDOW_INPUT { value } else { 0 };
                    if let Some(mouse) = chosen_mouse(&mut st) {
                        mouse.push(0, 0, value);
                        changed.mouse = true;
                        handled = true;
                    } else if st.tablet.is_configured() {
                        st.tablet.push_wheel(value);
                        changed.tablet = true;
                        handled = true;
                    }
                }
                VmmInputEvent::Sync => {
                    if tab_dirty {
                        st.tablet.sync();
                        tab_dirty = false;
                    }
                }
            }
        }
        if tab_dirty {
            st.tablet.sync();
        }
        self.wake_hid(&mut st, changed);
        handled
    }

    /// Release any held keys, modifiers, and tablet buttons on xHCI HID devices.
    /// Called when input routing hands off to `kosm-input.shm` so keys pressed on xHCI
    /// before the guest driver probed do not remain stuck.
    pub fn release_all_input(&self) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let changed = HidChanged {
            keyboard: st.keyboard.release_all(),
            tablet: st.tablet.release_all(),
            mouse: st.mouse.as_mut().is_some_and(UsbHidMouse::release_all),
        };
        self.wake_hid(&mut st, changed);
    }

    pub fn change_disc(&self, path: Option<&Path>, force: bool) -> Result<(), DiscError> {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut cd) = st.cdrom else {
            return Err(DiscError::Unsupported("disc drive is not attached".to_string()));
        };
        cd.change_disc(path, force)
    }

    pub fn change_disc_fd(&self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut cd) = st.cdrom else {
            return Err(DiscError::Unsupported("disc drive is not attached".to_string()));
        };
        cd.change_disc_fd(fd, force)
    }

    pub fn eject_disc(&self, force: bool) -> Result<(), DiscError> {
        self.change_disc(None, force)
    }

    /// Hot-plug or unplug a root hub port (`speed = Some(...)` connects, `None` disconnects)
    /// and emit a `TRB_PORT_STATUS_CHANGE` event + IRQ when the controller is running.
    pub fn set_port_connected(&self, port_id: u8, speed: Option<u32>) {
        if port_id == 0 || usize::from(port_id) > MAX_PORTS {
            return;
        }
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = usize::from(port_id) - 1;
        let prev = st.ports[idx].connected_speed;
        if prev == speed {
            return;
        }
        st.ports[idx] = match speed {
            Some(sp) => PortState::connected(sp),
            None => PortState {
                portsc: PORTSC_PP | PORTSC_CSC | PORTSC_PLS_RXDETECT,
                portpmsc: 0,
                portli: 0,
                connected_speed: None,
            },
        };
        if speed.is_none() {
            st.reset_device(port_id);
        }
        self.core.port_changed(&mut st, port_id);
    }

    /// Publish a completed `640x480` YUY2 frame into the virtual UVC camera and wake any parked
    /// Bulk IN transfer on Port 3.
    pub fn push_camera_frame(&self, frame: Vec<u8>) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        st.camera.push_frame(frame);
        if wake_ep(&mut st, &self.core.mem, PORT_CAMERA as u8, 3) {
            self.core.set_irq(&mut st, true);
        }
    }

    /// Clear buffered virtual UVC camera state when the viewer disconnects.
    pub fn clear_camera_stream(&self) {
        self.core.state.lock().unwrap_or_else(|e| e.into_inner()).camera.clear_stream();
    }

    fn emit_initial_port_events(&self, st: &mut XhciState) {
        let mut irq = false;
        for i in 0..MAX_PORTS {
            if st.ports[i].connected_speed.is_some() {
                st.usbsts |= USBSTS_PCD;
                irq |= st.enqueue_event(&self.core.mem, Trb::port_status_change((i + 1) as u8));
            }
        }
        if irq {
            self.core.set_irq(st, true);
        }
    }

    fn ring_doorbell(&self, target_slot: usize, db_val: u32) {
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        let notify = if (st.usbsts & USBSTS_HCH) != 0 {
            false
        } else if target_slot == 0 {
            let mut irq = false;
            st.crcr |= CRCR_CRR;
            for _ in 0..MAX_RING_STEPS {
                let Some((gpa, trb)) = st.cmd_cursor.next(&self.core.mem) else { break };
                irq |= process_command(&mut st, &self.core.mem, gpa, trb);
            }
            st.crcr &= !CRCR_CRR;
            irq
        } else if target_slot <= MAX_SLOTS {
            let dci = (db_val & 0x1f) as usize;
            if (1..=31).contains(&dci) {
                complete_transfer_td(&mut st, &self.core.mem, target_slot - 1, dci)
            } else {
                false
            }
        } else {
            false
        };
        if notify {
            self.core.set_irq(&mut st, true);
        }
    }
}

#[cfg(test)]
mod tests;
