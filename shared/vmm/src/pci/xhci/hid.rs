// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtual USB 2.0 HID Boot Keyboard (Port 1) and Absolute Tablet (Port 2) for pre-OS UEFI
//! menus, Windows 11 Setup (WinPE), manual Linux ISOs, and pre-`0.4.0` Windows guests.

use std::collections::{BTreeSet, VecDeque};

use super::device::{
    ControlResult, DESC_CONFIG, DESC_DEVICE, DESC_ENDPOINT, DESC_HID, DESC_HID_REPORT, DESC_INTERFACE,
    DESC_STRING, REQ_GET_DESCRIPTOR, SetupPacket, TransferResult, UsbDevice, handle_common_standard_control,
    string_descriptor,
};
use super::regs::SPEED_HIGH;

// HID class-specific requests.
const HID_GET_REPORT: u8 = 0x01;
const HID_GET_IDLE: u8 = 0x02;
const HID_GET_PROTOCOL: u8 = 0x03;
const HID_SET_REPORT: u8 = 0x09;
const HID_SET_IDLE: u8 = 0x0a;
const HID_SET_PROTOCOL: u8 = 0x0b;

const MAX_QUEUED_REPORTS: usize = 64;

/// Standard 63-byte USB HID Boot Keyboard report descriptor (8-byte report).
const KEYBOARD_REPORT_DESC: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75,
    0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01, 0x05, 0x08,
    0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15,
    0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

/// Absolute USB HID Tablet report descriptor (6 bytes: buttons, x u16, y u16, wheel i8).
#[rustfmt::skip]
const TABLET_REPORT_DESC: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xa1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xa1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, TABLET_BUTTONS, // Usage Maximum (3, or 5 with the two at the side)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, TABLET_BUTTONS, // Report Count (one for each button)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data,Var,Abs)
    0x95, 0x01, //     Report Count (1)
    0x75, 8 - TABLET_BUTTONS, // Report Size (the rest of the byte)
    0x81, 0x01, //     Input (Const)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xff, 0x7f, // Logical Maximum (32767)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xff, 0x7f, // Physical Maximum (32767)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data,Var,Abs)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7f, //     Logical Maximum (127)
    // Without these X's and Y's still hold, and Windows takes a wheel at rest for one that turns.
    0x35, 0x00, //     Physical Minimum (0, with the next one: as the logical ones)
    0x45, 0x00, //     Physical Maximum (0)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data,Var,Rel)
    0xc0, //   End Collection
    0xc0, // End Collection
];

/// The window of a Linux host sends the side buttons, the keypad and whole clicks through these devices.
/// Guests on a Mac keep the devices they had.
pub(super) const WINDOW_INPUT: bool = cfg!(target_os = "linux");
const TABLET_BUTTONS: u8 = if WINDOW_INPUT { 5 } else { 3 };

/// Relative USB HID mouse, as QEMU's `usb-mouse` (4 bytes: buttons, x i8, y i8, wheel i8).
const MOUSE_REPORT_DESC: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15,
    0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01, 0x05, 0x01,
    0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x03, 0x81, 0x06, 0xc0,
    0xc0,
];

const KBD_STRINGS: &[&str] = &["Guesthouse", "USB HID Keyboard", "GH-KBD-1"];
const TAB_STRINGS: &[&str] = &["Guesthouse", "USB HID Tablet", "GH-TAB-1"];
const MOUSE_STRINGS: &[&str] = &["Guesthouse", "USB HID Mouse", "GH-MOU-1"];

fn build_hid_device_desc(product_id: u16) -> Vec<u8> {
    vec![
        18,
        DESC_DEVICE,
        0x00,
        0x02, // bcdUSB 2.00
        0x00,
        0x00,
        0x00,
        64, // bMaxPacketSize0
        0x27,
        0x06, // idVendor 0x0627 (QEMU/Adomax convention)
        (product_id & 0xff) as u8,
        (product_id >> 8) as u8,
        0x01,
        0x00, // bcdDevice 0.01
        1,
        2,
        3,
        1, // bNumConfigurations
    ]
}

fn build_hid_config_desc(subclass: u8, protocol: u8, report_len: u16, max_pkt: u16) -> Vec<u8> {
    vec![
        // Configuration (9)
        9,
        DESC_CONFIG,
        34,
        0,
        1,
        1,
        0,
        0xa0,
        50,
        // Interface (9)
        9,
        DESC_INTERFACE,
        0,
        0,
        1,
        0x03,
        subclass,
        protocol,
        0,
        // HID (9)
        9,
        DESC_HID,
        0x11,
        0x01,
        0,
        1,
        DESC_HID_REPORT,
        (report_len & 0xff) as u8,
        (report_len >> 8) as u8,
        // Endpoint IN 0x81 Interrupt (7)
        7,
        DESC_ENDPOINT,
        0x81,
        0x03,
        (max_pkt & 0xff) as u8,
        (max_pkt >> 8) as u8,
        10, // bInterval
    ]
}

/// USB 2.0 HID Boot Keyboard (`EP 0x81` Interrupt IN, 8-byte boot reports).
pub(super) struct UsbHidKeyboard {
    config_value: u8,
    idle: u8,
    protocol: u8,
    modifiers: u8,
    pressed: BTreeSet<u8>,
    reports: VecDeque<[u8; 8]>,
}

impl UsbHidKeyboard {
    pub(super) fn new() -> Self {
        Self {
            config_value: 0,
            idle: 0,
            protocol: 1,
            modifiers: 0,
            pressed: BTreeSet::new(),
            reports: VecDeque::new(),
        }
    }

    pub(super) fn is_configured(&self) -> bool {
        self.config_value != 0
    }

    pub(super) fn push_evdev(&mut self, evdev: u16, down: bool) {
        if let Some(bit) = evdev_to_modifier_bit(evdev) {
            if down {
                self.modifiers |= bit;
            } else {
                self.modifiers &= !bit;
            }
            self.enqueue_report();
            return;
        }
        if let Some(usage) = evdev_to_hid_usage(evdev) {
            if down {
                if self.pressed.len() < 6 {
                    self.pressed.insert(usage);
                }
            } else {
                self.pressed.remove(&usage);
            }
            self.enqueue_report();
        }
    }

    pub(super) fn release_all(&mut self) -> bool {
        if self.modifiers == 0 && self.pressed.is_empty() {
            return false;
        }
        self.modifiers = 0;
        self.pressed.clear();
        self.enqueue_report();
        true
    }

    fn current_report(&self) -> [u8; 8] {
        let mut r = [0u8; 8];
        r[0] = self.modifiers;
        for (i, &usage) in self.pressed.iter().take(6).enumerate() {
            r[2 + i] = usage;
        }
        r
    }

    fn enqueue_report(&mut self) {
        if self.reports.len() >= MAX_QUEUED_REPORTS {
            self.reports.pop_front();
        }
        self.reports.push_back(self.current_report());
    }
}

impl UsbDevice for UsbHidKeyboard {
    fn speed(&self) -> u32 {
        SPEED_HIGH
    }

    fn reset(&mut self) {
        self.config_value = 0;
        self.idle = 0;
        self.protocol = 1;
        self.modifiers = 0;
        self.pressed.clear();
        self.reports.clear();
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        if let Some(res) = handle_common_standard_control(setup, &mut self.config_value) {
            return res;
        }
        match (setup.bm_request_type & 0x60, setup.b_request) {
            (0x00, REQ_GET_DESCRIPTOR) => match setup.desc_type() {
                DESC_DEVICE => ControlResult::DataIn(build_hid_device_desc(0x0001)),
                DESC_CONFIG => {
                    ControlResult::DataIn(build_hid_config_desc(1, 1, KEYBOARD_REPORT_DESC.len() as u16, 8))
                }
                DESC_STRING => string_descriptor(setup.desc_index(), KBD_STRINGS)
                    .map_or(ControlResult::Stall, ControlResult::DataIn),
                DESC_HID_REPORT => ControlResult::DataIn(KEYBOARD_REPORT_DESC.to_vec()),
                _ => ControlResult::Stall,
            },
            (0x20, HID_GET_REPORT) => ControlResult::DataIn(self.current_report().to_vec()),
            (0x20, HID_GET_IDLE) => ControlResult::DataIn(vec![self.idle]),
            (0x20, HID_GET_PROTOCOL) => ControlResult::DataIn(vec![self.protocol]),
            (0x20, HID_SET_REPORT) => ControlResult::Ack,
            (0x20, HID_SET_IDLE) => {
                self.idle = (setup.w_value >> 8) as u8;
                ControlResult::Ack
            }
            (0x20, HID_SET_PROTOCOL) => {
                self.protocol = (setup.w_value & 0xff) as u8;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn handle_transfer(&mut self, ep_addr: u8, _data_out: &[u8], _max_in_len: usize) -> TransferResult {
        if ep_addr != 0x81 {
            return TransferResult::Stall;
        }
        match self.reports.pop_front() {
            Some(r) => TransferResult::Complete(r.to_vec()),
            None => TransferResult::Nak,
        }
    }
}

/// USB 2.0 HID Absolute Tablet (`EP 0x81` Interrupt IN, 6-byte reports in `0..32767`).
pub(super) struct UsbHidTablet {
    config_value: u8,
    idle: u8,
    protocol: u8,
    buttons: u8,
    x: u16,
    y: u16,
    reports: VecDeque<[u8; 6]>,
}

impl UsbHidTablet {
    pub(super) fn new() -> Self {
        Self { config_value: 0, idle: 0, protocol: 1, buttons: 0, x: 0, y: 0, reports: VecDeque::new() }
    }

    pub(super) fn is_configured(&self) -> bool {
        self.config_value != 0
    }

    pub(super) fn set_abs(&mut self, axis: u32, value: i32) {
        let clamped = value.clamp(0, 32767) as u16;
        match axis {
            0 => self.x = clamped,
            1 => self.y = clamped,
            _ => {}
        }
    }

    pub(super) fn set_button(&mut self, code: u32, down: bool) {
        let Some(bit) = button_bit(code) else { return };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
    }

    pub(super) fn push_wheel(&mut self, delta: i32) {
        self.enqueue_report(delta.clamp(-127, 127) as i8);
    }

    pub(super) fn sync(&mut self) {
        self.enqueue_report(0);
    }

    pub(super) fn release_all(&mut self) -> bool {
        if self.buttons == 0 {
            return false;
        }
        self.buttons = 0;
        self.sync();
        true
    }

    fn current_report(&self, wheel: i8) -> [u8; 6] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [self.buttons, x[0], x[1], y[0], y[1], wheel as u8]
    }

    fn enqueue_report(&mut self, wheel: i8) {
        if self.reports.len() >= MAX_QUEUED_REPORTS {
            self.reports.pop_front();
        }
        self.reports.push_back(self.current_report(wheel));
    }
}

impl UsbDevice for UsbHidTablet {
    fn speed(&self) -> u32 {
        SPEED_HIGH
    }

    fn reset(&mut self) {
        self.config_value = 0;
        self.idle = 0;
        self.protocol = 1;
        self.buttons = 0;
        self.x = 0;
        self.y = 0;
        self.reports.clear();
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        if let Some(res) = handle_common_standard_control(setup, &mut self.config_value) {
            return res;
        }
        match (setup.bm_request_type & 0x60, setup.b_request) {
            (0x00, REQ_GET_DESCRIPTOR) => match setup.desc_type() {
                DESC_DEVICE => ControlResult::DataIn(build_hid_device_desc(0x0002)),
                DESC_CONFIG => {
                    ControlResult::DataIn(build_hid_config_desc(0, 0, TABLET_REPORT_DESC.len() as u16, 8))
                }
                DESC_STRING => string_descriptor(setup.desc_index(), TAB_STRINGS)
                    .map_or(ControlResult::Stall, ControlResult::DataIn),
                DESC_HID_REPORT => ControlResult::DataIn(TABLET_REPORT_DESC.to_vec()),
                _ => ControlResult::Stall,
            },
            (0x20, HID_GET_REPORT) => ControlResult::DataIn(self.current_report(0).to_vec()),
            (0x20, HID_GET_IDLE) => ControlResult::DataIn(vec![self.idle]),
            (0x20, HID_GET_PROTOCOL) => ControlResult::DataIn(vec![self.protocol]),
            (0x20, HID_SET_REPORT) => ControlResult::Ack,
            (0x20, HID_SET_IDLE) => {
                self.idle = (setup.w_value >> 8) as u8;
                ControlResult::Ack
            }
            (0x20, HID_SET_PROTOCOL) => {
                self.protocol = (setup.w_value & 0xff) as u8;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn handle_transfer(&mut self, ep_addr: u8, _data_out: &[u8], _max_in_len: usize) -> TransferResult {
        if ep_addr != 0x81 {
            return TransferResult::Stall;
        }
        match self.reports.pop_front() {
            Some(r) => TransferResult::Complete(r.to_vec()),
            None => TransferResult::Nak,
        }
    }
}

/// A button's bit in a HID mouse's report: left, right, middle, back, forward. It comes by its Linux code
/// (`BTN_LEFT` 0x110, right, middle, side, extra), or by Kosm-Input's, whose 1 is the middle and 2 the right.
fn button_bit(code: u32) -> Option<u8> {
    Some(match code {
        0x110 | 0 => 1 << 0,
        0x111 | 2 => 1 << 1,
        0x112 | 1 => 1 << 2,
        0x113 | 5 if WINDOW_INPUT => 1 << 3,
        0x114 | 6 if WINDOW_INPUT => 1 << 4,
        _ => return None,
    })
}

/// Steps of the pointer and wheel with one set of buttons held.
#[derive(Clone, Copy, Default)]
struct MouseReport {
    buttons: u8,
    x: i32,
    y: i32,
    wheel: i32,
}

/// USB 2.0 HID relative mouse (`EP 0x81` Interrupt IN, 4-byte reports), for a captured pointer.
pub(super) struct UsbHidMouse {
    config_value: u8,
    idle: u8,
    protocol: u8,
    buttons: u8,
    reports: VecDeque<MouseReport>,
}

impl UsbHidMouse {
    pub(super) fn new() -> Self {
        Self { config_value: 0, idle: 0, protocol: 1, buttons: 0, reports: VecDeque::new() }
    }

    pub(super) fn is_configured(&self) -> bool {
        self.config_value != 0
    }

    pub(super) fn set_button(&mut self, code: u32, down: bool) {
        let Some(bit) = button_bit(code) else { return };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        // One for each change, so that a click between two reports is still a click.
        self.push(0, 0, 0);
    }

    /// Steps are never lost: those the guest has not asked for yet add up.
    pub(super) fn push(&mut self, x: i32, y: i32, wheel: i32) {
        let full = self.reports.len() >= MAX_QUEUED_REPORTS;
        match self.reports.back_mut() {
            Some(last) if full || last.buttons == self.buttons => {
                last.buttons = self.buttons;
                last.x = last.x.saturating_add(x);
                last.y = last.y.saturating_add(y);
                last.wheel = last.wheel.saturating_add(wheel);
            }
            _ => self.reports.push_back(MouseReport { buttons: self.buttons, x, y, wheel }),
        }
    }

    pub(super) fn release_all(&mut self) -> bool {
        let held = std::mem::take(&mut self.buttons) != 0;
        if held {
            self.push(0, 0, 0);
        }
        held
    }

    /// As much of the first report as fits in one, leaving the rest of its steps for the next.
    fn next_report(&mut self) -> Option<[u8; 4]> {
        let first = self.reports.front_mut()?;
        let buttons = first.buttons;
        let part = |left: &mut i32| {
            let step = (*left).clamp(-127, 127);
            *left -= step;
            step as i8 as u8
        };
        let report = [buttons, part(&mut first.x), part(&mut first.y), part(&mut first.wheel)];
        if (first.x, first.y, first.wheel) == (0, 0, 0) {
            self.reports.pop_front();
        }
        Some(report)
    }
}

impl UsbDevice for UsbHidMouse {
    fn speed(&self) -> u32 {
        SPEED_HIGH
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        if let Some(res) = handle_common_standard_control(setup, &mut self.config_value) {
            return res;
        }
        match (setup.bm_request_type & 0x60, setup.b_request) {
            (0x00, REQ_GET_DESCRIPTOR) => match setup.desc_type() {
                DESC_DEVICE => ControlResult::DataIn(build_hid_device_desc(0x0003)),
                DESC_CONFIG => {
                    ControlResult::DataIn(build_hid_config_desc(1, 2, MOUSE_REPORT_DESC.len() as u16, 4))
                }
                DESC_STRING => string_descriptor(setup.desc_index(), MOUSE_STRINGS)
                    .map_or(ControlResult::Stall, ControlResult::DataIn),
                DESC_HID_REPORT => ControlResult::DataIn(MOUSE_REPORT_DESC.to_vec()),
                _ => ControlResult::Stall,
            },
            (0x20, HID_GET_REPORT) => ControlResult::DataIn(vec![self.buttons, 0, 0, 0]),
            (0x20, HID_GET_IDLE) => ControlResult::DataIn(vec![self.idle]),
            (0x20, HID_GET_PROTOCOL) => ControlResult::DataIn(vec![self.protocol]),
            (0x20, HID_SET_REPORT) => ControlResult::Ack,
            (0x20, HID_SET_IDLE) => {
                self.idle = (setup.w_value >> 8) as u8;
                ControlResult::Ack
            }
            (0x20, HID_SET_PROTOCOL) => {
                self.protocol = (setup.w_value & 0xff) as u8;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn handle_transfer(&mut self, ep_addr: u8, _data_out: &[u8], _max_in_len: usize) -> TransferResult {
        if ep_addr != 0x81 {
            return TransferResult::Stall;
        }
        self.next_report().map_or(TransferResult::Nak, |report| TransferResult::Complete(report.to_vec()))
    }
}

fn evdev_to_modifier_bit(code: u16) -> Option<u8> {
    match code {
        29 => Some(1 << 0),  // KEY_LEFTCTRL
        42 => Some(1 << 1),  // KEY_LEFTSHIFT
        56 => Some(1 << 2),  // KEY_LEFTALT
        125 => Some(1 << 3), // KEY_LEFTMETA
        97 => Some(1 << 4),  // KEY_RIGHTCTRL
        54 => Some(1 << 5),  // KEY_RIGHTSHIFT
        100 => Some(1 << 6), // KEY_RIGHTALT
        126 => Some(1 << 7), // KEY_RIGHTMETA
        _ => None,
    }
}

fn evdev_to_hid_usage(code: u16) -> Option<u8> {
    match code {
        1 => Some(0x29),                           // ESC
        2..=10 => Some((code - 2 + 0x1e) as u8),   // 1..9
        11 => Some(0x27),                          // 0
        12 => Some(0x2d),                          // -
        13 => Some(0x2e),                          // =
        14 => Some(0x2a),                          // Backspace
        15 => Some(0x2b),                          // Tab
        16 => Some(0x14),                          // Q
        17 => Some(0x1a),                          // W
        18 => Some(0x08),                          // E
        19 => Some(0x15),                          // R
        20 => Some(0x17),                          // T
        21 => Some(0x1c),                          // Y
        22 => Some(0x18),                          // U
        23 => Some(0x0c),                          // I
        24 => Some(0x12),                          // O
        25 => Some(0x13),                          // P
        26 => Some(0x2f),                          // [
        27 => Some(0x30),                          // ]
        28 => Some(0x28),                          // Enter
        30 => Some(0x04),                          // A
        31 => Some(0x16),                          // S
        32 => Some(0x07),                          // D
        33 => Some(0x09),                          // F
        34 => Some(0x0a),                          // G
        35 => Some(0x0b),                          // H
        36 => Some(0x0d),                          // J
        37 => Some(0x0e),                          // K
        38 => Some(0x0f),                          // L
        39 => Some(0x33),                          // ;
        40 => Some(0x34),                          // '
        41 => Some(0x35),                          // `
        43 => Some(0x31),                          // \
        44 => Some(0x1d),                          // Z
        45 => Some(0x1b),                          // X
        46 => Some(0x06),                          // C
        47 => Some(0x19),                          // V
        48 => Some(0x05),                          // B
        49 => Some(0x11),                          // N
        50 => Some(0x10),                          // M
        51 => Some(0x36),                          // ,
        52 => Some(0x37),                          // .
        53 => Some(0x38),                          // /
        57 => Some(0x2c),                          // Space
        58 => Some(0x39),                          // CapsLock
        59..=68 => Some((code - 59 + 0x3a) as u8), // F1..F10
        87 => Some(0x44),                          // F11
        88 => Some(0x45),                          // F12
        102 => Some(0x4a),                         // Home
        103 => Some(0x52),                         // Up
        104 => Some(0x4b),                         // PageUp
        105 => Some(0x50),                         // Left
        106 => Some(0x4f),                         // Right
        107 => Some(0x4d),                         // End
        108 => Some(0x51),                         // Down
        109 => Some(0x4e),                         // PageDown
        110 => Some(0x49),                         // Insert
        111 => Some(0x4c),                         // Delete
        _ if WINDOW_INPUT => window_key_usage(code),
        _ => None,
    }
}

/// The keys a window sends beyond those above: the keypad, the 105th key and the ones over the arrows.
fn window_key_usage(code: u16) -> Option<u8> {
    match code {
        55 => Some(0x55),                          // Keypad *
        69 => Some(0x53),                          // NumLock
        70 => Some(0x47),                          // ScrollLock
        71..=73 => Some((code - 71 + 0x5f) as u8), // Keypad 7..9
        74 => Some(0x56),                          // Keypad -
        75..=77 => Some((code - 75 + 0x5c) as u8), // Keypad 4..6
        78 => Some(0x57),                          // Keypad +
        79..=81 => Some((code - 79 + 0x59) as u8), // Keypad 1..3
        82 => Some(0x62),                          // Keypad 0
        83 => Some(0x63),                          // Keypad .
        86 => Some(0x64),                          // The key beside the left Shift that ANSI keyboards lack
        96 => Some(0x58),                          // Keypad Enter
        98 => Some(0x54),                          // Keypad /
        99 => Some(0x46),                          // PrintScreen
        119 => Some(0x48),                         // Pause
        127 => Some(0x65),                         // Menu
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_buttons(tablet: &mut UsbHidTablet) -> u8 {
        tablet.sync();
        match tablet.handle_transfer(0x81, &[], 6) {
            TransferResult::Complete(bytes) => bytes[0],
            other => panic!("expected Complete tablet report, got {other:?}"),
        }
    }

    /// The physical range that holds at each relative input of a report descriptor. Ranges are globals, which
    /// hold until they are set again, and nought to nought says the logical range.
    fn physical_ranges_of_steps(descriptor: &[u8]) -> Vec<(u32, u32)> {
        const PHYSICAL_MINIMUM: u8 = 0x34;
        const PHYSICAL_MAXIMUM: u8 = 0x44;
        const INPUT: u8 = 0x80;
        const RELATIVE: u32 = 1 << 2;
        let (mut rest, mut range, mut found) = (descriptor, (0, 0), Vec::new());
        while let [prefix, after @ ..] = rest {
            let (data, next) = after.split_at([0, 1, 2, 4][usize::from(prefix & 3)]);
            let value = data.iter().rev().fold(0, |value, byte| value << 8 | u32::from(*byte));
            match prefix & !3 {
                PHYSICAL_MINIMUM => range.0 = value,
                PHYSICAL_MAXIMUM => range.1 = value,
                INPUT if value & RELATIVE != 0 => found.push(range),
                _ => {}
            }
            rest = next;
        }
        found
    }

    #[test]
    fn a_wheel_at_rest_is_not_scaled_into_one_that_turns() {
        assert_eq!(physical_ranges_of_steps(TABLET_REPORT_DESC), [(0, 0)], "the tablet's wheel");
        assert_eq!(physical_ranges_of_steps(MOUSE_REPORT_DESC), [(0, 0)], "the mouse's steps and wheel");
    }

    #[test]
    fn tablet_set_button_maps_kosm_and_evdev_codes_to_hid_bits() {
        let mut tablet = UsbHidTablet::new();

        // Canonical Kosm-Input codes: LEFT=0, MIDDLE=1, RIGHT=2.
        tablet.set_button(0, true);
        assert_eq!(next_buttons(&mut tablet), 1 << 0);
        tablet.set_button(0, false);
        assert_eq!(next_buttons(&mut tablet), 0);

        tablet.set_button(1, true);
        assert_eq!(next_buttons(&mut tablet), 1 << 2);
        tablet.set_button(1, false);
        assert_eq!(next_buttons(&mut tablet), 0);

        tablet.set_button(2, true);
        assert_eq!(next_buttons(&mut tablet), 1 << 1);
        tablet.set_button(2, false);
        assert_eq!(next_buttons(&mut tablet), 0);

        // Linux evdev codes: BTN_LEFT=0x110, BTN_RIGHT=0x111, BTN_MIDDLE=0x112.
        tablet.set_button(0x110, true);
        assert_eq!(next_buttons(&mut tablet), 1 << 0);
        tablet.set_button(0x111, true);
        assert_eq!(next_buttons(&mut tablet), (1 << 0) | (1 << 1));
        tablet.set_button(0x112, true);
        assert_eq!(next_buttons(&mut tablet), (1 << 0) | (1 << 1) | (1 << 2));
        tablet.set_button(0x111, false);
        assert_eq!(next_buttons(&mut tablet), (1 << 0) | (1 << 2));
        tablet.set_button(0x112, false);
        assert_eq!(next_buttons(&mut tablet), 1 << 0);
        tablet.set_button(0x110, false);
        assert_eq!(next_buttons(&mut tablet), 0);

        // Unknown button codes are ignored.
        tablet.set_button(99, true);
        assert_eq!(next_buttons(&mut tablet), 0);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn each_button_has_its_own_bit_by_either_numbering() {
        // Left, right, middle, back, forward: the order of the bits.
        for (bit, codes) in
            [[0x110, 0], [0x111, 2], [0x112, 1], [0x113, 5], [0x114, 6]].into_iter().enumerate()
        {
            for code in codes {
                let mut tablet = UsbHidTablet::new();
                tablet.set_button(code, true);
                assert_eq!(tablet.buttons, 1 << bit, "{code:#x}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_keys_of_a_whole_keyboard_have_usages_and_no_two_the_same() {
        // F1 to F12, the letters and digits, the keypad, and the 105th key, which German has < and > on.
        let missing: Vec<u16> = (1..=88)
            .chain(96..=111)
            .chain([119, 125, 126, 127])
            .filter(|code| ![84, 85, 101].contains(code))
            .filter(|code| evdev_to_hid_usage(*code).is_none() && evdev_to_modifier_bit(*code).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
        let usages: Vec<u8> = (1..=767).filter_map(evdev_to_hid_usage).collect();
        let different: BTreeSet<u8> = usages.iter().copied().collect();
        assert_eq!(different.len(), usages.len());
        assert!(usages.iter().all(|usage| *usage <= 0x65), "the descriptor ends there");
        assert_eq!((evdev_to_hid_usage(86), evdev_to_hid_usage(72)), (Some(0x64), Some(0x60)));
    }

    #[test]
    fn a_mouse_loses_no_step_and_no_click() {
        let mut mouse = UsbHidMouse::new();
        mouse.push(300, -130, 0);
        mouse.push(5, 0, 0);
        mouse.set_button(2, true);
        mouse.set_button(2, false);
        mouse.push(0, 0, -1);
        let reports: Vec<[u8; 4]> = std::iter::from_fn(|| mouse.next_report()).collect();
        assert_eq!(
            reports,
            [[0, 127, 129, 0], [0, 127, 253, 0], [0, 51, 0, 0], [2, 0, 0, 0], [0, 0, 0, 255]],
            "305 to the right and 130 up in parts, a right click, and a notch of the wheel"
        );
        // A guest that asks for nothing: the queue ends, the steps and the state don't.
        for turn in 0..1000 {
            mouse.set_button(0, turn % 2 == 0);
            mouse.push(1, 0, 0);
        }
        assert!(mouse.reports.len() <= MAX_QUEUED_REPORTS);
        let reports: Vec<[u8; 4]> = std::iter::from_fn(|| mouse.next_report()).collect();
        assert_eq!(reports.iter().map(|report| i32::from(report[1] as i8)).sum::<i32>(), 1000);
        assert_eq!(reports.last().unwrap()[0], 0, "no button is held at the end");
    }
}
