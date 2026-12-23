// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! USB device trait, standard SETUP request decoding, and descriptor encoding helpers.

/// Result of a USB control transfer (`EP0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ControlResult {
    /// Device-to-host response bytes (truncated to `wLength` by caller).
    DataIn(Vec<u8>),
    /// Status-only ACK (or accepted host-to-device DATA OUT).
    Ack,
    /// Protocol stall (STALL completion code).
    Stall,
}

/// Result of a non-EP0 bulk or interrupt endpoint transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TransferResult {
    /// Completed with data bytes (for IN) or consumed bytes (for OUT).
    Complete(Vec<u8>),
    /// No data ready yet; park the Interrupt IN TD until the device has input.
    Nak,
    /// Endpoint protocol stall.
    Stall,
}

/// Decoded 8-byte USB SETUP packet.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug)]
pub(super) struct SetupPacket {
    pub(super) bm_request_type: u8,
    pub(super) b_request: u8,
    pub(super) w_value: u16,
    pub(super) w_index: u16,
    pub(super) w_length: u16,
}

impl SetupPacket {
    pub(super) fn from_bytes(b: [u8; 8]) -> Self {
        Self {
            bm_request_type: b[0],
            b_request: b[1],
            w_value: u16::from_le_bytes([b[2], b[3]]),
            w_index: u16::from_le_bytes([b[4], b[5]]),
            w_length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    #[inline]
    pub(super) const fn desc_type(&self) -> u8 {
        (self.w_value >> 8) as u8
    }

    #[inline]
    pub(super) const fn desc_index(&self) -> u8 {
        (self.w_value & 0xff) as u8
    }
}

// Standard USB request codes.
pub(super) const REQ_GET_STATUS: u8 = 0x00;
pub(super) const REQ_CLEAR_FEATURE: u8 = 0x01;
pub(super) const REQ_SET_FEATURE: u8 = 0x03;
pub(super) const REQ_SET_ADDRESS: u8 = 0x05;
pub(super) const REQ_GET_DESCRIPTOR: u8 = 0x06;
pub(super) const REQ_GET_CONFIGURATION: u8 = 0x08;
pub(super) const REQ_SET_CONFIGURATION: u8 = 0x09;
pub(super) const REQ_GET_INTERFACE: u8 = 0x0a;
pub(super) const REQ_SET_INTERFACE: u8 = 0x0b;
pub(super) const REQ_SET_SEL: u8 = 0x30;
pub(super) const REQ_SET_ISOCH_DELAY: u8 = 0x31;

// Standard USB descriptor types.
pub(super) const DESC_DEVICE: u8 = 0x01;
pub(super) const DESC_CONFIG: u8 = 0x02;
pub(super) const DESC_STRING: u8 = 0x03;
pub(super) const DESC_INTERFACE: u8 = 0x04;
pub(super) const DESC_ENDPOINT: u8 = 0x05;
pub(super) const DESC_BOS: u8 = 0x0f;
pub(super) const DESC_DEVICE_CAP: u8 = 0x10;
pub(super) const DESC_HID: u8 = 0x21;
pub(super) const DESC_HID_REPORT: u8 = 0x22;
pub(super) const DESC_SS_EP_COMPANION: u8 = 0x30;

/// Virtual USB device attached to an xHCI root hub port.
pub(super) trait UsbDevice: Send {
    /// xHCI port speed ID (`SPEED_HIGH` or `SPEED_SUPER`).
    #[allow(dead_code)]
    fn speed(&self) -> u32;

    /// Reset protocol state (address/config/pending reports); keep physical media.
    fn reset(&mut self);

    /// Handle one EP0 control transfer.
    fn handle_control(&mut self, setup: SetupPacket, data_out: &[u8]) -> ControlResult;

    /// Handle one non-EP0 transfer (`ep_addr` like `0x81` for IN EP1, `0x02` for OUT EP2).
    fn handle_transfer(&mut self, ep_addr: u8, data_out: &[u8], max_in_len: usize) -> TransferResult;
}

/// Encode a UTF-16LE USB String descriptor (`index = 0` returns US-English language ID).
pub(super) fn string_descriptor(index: u8, strings: &[&str]) -> Option<Vec<u8>> {
    if index == 0 {
        return Some(vec![4, DESC_STRING, 0x09, 0x04]);
    }
    let text = *strings.get(usize::from(index - 1))?;
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let len = (2 + utf16.len() * 2).min(254);
    let mut out = Vec::with_capacity(len);
    out.push(len as u8);
    out.push(DESC_STRING);
    for ch in utf16.into_iter().take((len - 2) / 2) {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    Some(out)
}

/// Handle standard `GET_STATUS`, `CLEAR_FEATURE`, `SET_FEATURE`, `GET_INTERFACE`, `SET_INTERFACE`,
/// `SET_SEL`, `SET_ISOCH_DELAY`, `SET_ADDRESS` requests common across all USB devices.
pub(super) fn handle_common_standard_control(
    setup: SetupPacket,
    config_value: &mut u8,
) -> Option<ControlResult> {
    if (setup.bm_request_type & 0x60) != 0x00 {
        return None;
    }
    match setup.b_request {
        REQ_GET_STATUS => Some(ControlResult::DataIn(vec![0, 0])),
        REQ_CLEAR_FEATURE | REQ_SET_FEATURE | REQ_SET_ADDRESS | REQ_SET_SEL | REQ_SET_ISOCH_DELAY => {
            Some(ControlResult::Ack)
        }
        REQ_GET_CONFIGURATION => Some(ControlResult::DataIn(vec![*config_value])),
        REQ_SET_CONFIGURATION => {
            *config_value = (setup.w_value & 0xff) as u8;
            Some(ControlResult::Ack)
        }
        REQ_GET_INTERFACE => Some(ControlResult::DataIn(vec![0])),
        REQ_SET_INTERFACE => Some(ControlResult::Ack),
        _ => None,
    }
}

/// Build a minimal USB 3.0 BOS descriptor (USB 2.0 Extension + SuperSpeed USB Device Capability).
pub(super) fn build_usb3_bos_descriptor() -> Vec<u8> {
    vec![
        // BOS header (5 bytes), total length = 5 + 7 + 10 = 22.
        5,
        DESC_BOS,
        22,
        0,
        2,
        // USB 2.0 Extension Capability (7 bytes).
        7,
        DESC_DEVICE_CAP,
        0x02,
        0x02,
        0x00,
        0x00,
        0x00,
        // SuperSpeed USB Device Capability (10 bytes).
        10,
        DESC_DEVICE_CAP,
        0x03,
        0x00, // bmAttributes
        0x0e, // wSpeedsSupported: FS | HS | SS
        0x00,
        0x01, // bFunctionalitySupport: FS
        0x00, // bU1DevExitLat
        0x00, // wU2DevExitLat
        0x00,
    ]
}
