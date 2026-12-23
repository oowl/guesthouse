// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! USB 3.0 Bulk-Only Transport (BOT) Mass Storage CD/DVD-ROM device reusing
//! [`crate::pci::ahci::atapi::AtapiState`] and [`crate::pci::ahci::media::CdromMedia`] so EDK2
//! `ArmVirtQemu`, Linux `usb-storage`, and Windows 11 ARM64 WinPE boot ISOs natively.

use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::device::{
    ControlResult, DESC_BOS, DESC_CONFIG, DESC_DEVICE, DESC_ENDPOINT, DESC_INTERFACE, DESC_SS_EP_COMPANION,
    DESC_STRING, REQ_GET_DESCRIPTOR, SetupPacket, TransferResult, UsbDevice, build_usb3_bos_descriptor,
    handle_common_standard_control, string_descriptor,
};
use super::regs::SPEED_SUPER;
use crate::pci::ahci::atapi::{AsyncReadOutcome, AtapiExec, AtapiOutcome, AtapiState};
use crate::pci::ahci::media::{CdromMedia, PrdtWriter};
use crate::pci::ahci::regs::MAX_ATAPI_TRANSFER_BYTES;
use crate::traits::DiscError;

pub(super) const CBW_SIG: u32 = 0x4342_5355; // "USBC"
pub(super) const CSW_SIG: u32 = 0x5342_5355; // "USBS"
const BOT_GET_MAX_LUN: u8 = 0xfe;
const BOT_MASS_STORAGE_RESET: u8 = 0xff;
const MAX_BOT_READ_BYTES: usize = MAX_ATAPI_TRANSFER_BYTES;

const USB_VENDOR_NAME: &str = "Guesthouse";
const USB_PRODUCT_NAME: &str = "USB CD-ROM Drive";
const USB_CDROM_PID: u16 = 0x0003;

pub(super) fn build_bot_device_desc(product_id: u16) -> Vec<u8> {
    let [pid_lo, pid_hi] = product_id.to_le_bytes();
    vec![
        18,
        DESC_DEVICE,
        0x00,
        0x03, // bcdUSB 3.00
        0x00,
        0x00,
        0x00,
        9, // bMaxPacketSize0 = 2^9 = 512 (USB 3.0)
        0x27,
        0x06, // idVendor 0x0627
        pid_lo,
        pid_hi,
        0x01,
        0x00, // bcdDevice
        1,
        2,
        3,
        1,
    ]
}

pub(super) fn build_bot_config_desc() -> Vec<u8> {
    // 9 (cfg) + 9 (intf) + 7 (ep IN) + 6 (ss comp) + 7 (ep OUT) + 6 (ss comp) = 44 bytes.
    vec![
        9,
        DESC_CONFIG,
        44,
        0,
        1,
        1,
        0,
        0xc0, // self-powered
        0,
        // Interface: Mass Storage (0x08), Transparent SCSI (0x06), BOT (0x50).
        9,
        DESC_INTERFACE,
        0,
        0,
        2,
        0x08,
        0x06,
        0x50,
        0,
        // Bulk IN EP 0x81 (1024-byte max packet).
        7,
        DESC_ENDPOINT,
        0x81,
        0x02,
        0x00,
        0x04,
        0,
        // SS Endpoint Companion for EP 0x81.
        6,
        DESC_SS_EP_COMPANION,
        0,
        0,
        0,
        0,
        // Bulk OUT EP 0x02 (1024-byte max packet).
        7,
        DESC_ENDPOINT,
        0x02,
        0x02,
        0x00,
        0x04,
        0,
        // SS Endpoint Companion for EP 0x02.
        6,
        DESC_SS_EP_COMPANION,
        0,
        0,
        0,
        0,
    ]
}

/// USB 3.0 BOT Mass Storage CD-ROM logical unit (`EP 0x81` Bulk IN, `EP 0x02` Bulk OUT).
pub(super) struct UsbMassStorageCdrom {
    config_value: u8,
    serial: String,
    atapi: AtapiState,
    rd_bytes: Arc<AtomicU64>,
    in_buf: Vec<u8>,
    in_pos: usize,
    pending_zlp: bool,
    pending_csw: Option<[u8; 13]>,
}

impl UsbMassStorageCdrom {
    pub(super) fn new(port_idx: usize, media: Option<CdromMedia>, rd_bytes: Arc<AtomicU64>) -> Self {
        Self {
            config_value: 0,
            serial: format!("GH-USBCD-{}", port_idx + 1),
            atapi: AtapiState::new(port_idx, media),
            rd_bytes,
            in_buf: Vec::new(),
            in_pos: 0,
            pending_zlp: false,
            pending_csw: None,
        }
    }

    pub(super) fn swap_media(&mut self, new_media: Option<CdromMedia>, force: bool) -> Result<(), DiscError> {
        if new_media.is_none() && !force && self.atapi.is_tray_locked() {
            return Err(DiscError::TrayLocked);
        }
        self.atapi.swap_media(new_media, force);
        Ok(())
    }

    pub(super) fn change_disc(&mut self, path: Option<&Path>, force: bool) -> Result<(), DiscError> {
        let new_media = match path {
            Some(p) => Some(CdromMedia::open(p).map_err(|e| DiscError::InvalidMedia(e.to_string()))?),
            None => None,
        };
        self.swap_media(new_media, force)
    }

    pub(super) fn change_disc_fd(&mut self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        let media = CdromMedia::from_fd(fd).map_err(|e| DiscError::InvalidMedia(e.to_string()))?;
        self.swap_media(Some(media), force)
    }

    fn reset_bot(&mut self) {
        self.in_buf.clear();
        self.in_pos = 0;
        self.pending_zlp = false;
        self.pending_csw = None;
    }

    fn handle_cbw(&mut self, data: &[u8]) -> TransferResult {
        if data.len() != 31 {
            return TransferResult::Stall;
        }
        let sig = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if sig != CBW_SIG {
            return TransferResult::Stall;
        }
        let tag = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let data_len = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        let flags = data[12];
        let lun = data[13] & 0x0f;
        let cb_len = (data[14] & 0x1f) as usize;
        let dir_in = (flags & 0x80) != 0;
        if lun != 0 || cb_len == 0 || cb_len > 16 {
            self.in_buf.clear();
            self.in_pos = 0;
            self.pending_zlp = dir_in && data_len > 0;
            self.pending_csw = Some(build_csw(tag, data_len as u32, 0x02));
            return TransferResult::Complete(Vec::new());
        }
        let mut cdb = [0u8; 12];
        let copy_len = cb_len.min(12);
        cdb[..copy_len].copy_from_slice(&data[15..15 + copy_len]);

        let cap = data_len.min(MAX_BOT_READ_BYTES);
        let mut writer = PrdtWriter::buffer(if dir_in { cap } else { 0 });

        let exec = self.atapi.execute(&cdb, &mut writer);
        let (outcome, response) = match exec {
            AtapiExec::Done(out) => (out, writer.into_buffer()),
            AtapiExec::AsyncRead(req) => {
                let to_read = req.target_bytes.min(cap);
                let mut buf = vec![0u8; to_read];
                match read_media_full(&req.media, req.byte_offset, &mut buf) {
                    Ok(()) => {
                        self.rd_bytes.fetch_add(to_read as u64, Ordering::Relaxed);
                        (self.atapi.finish_async_read(AsyncReadOutcome::Good), buf)
                    }
                    Err(_) => (self.atapi.finish_async_read(AsyncReadOutcome::MediumReadError), Vec::new()),
                }
            }
        };

        let status = match outcome {
            AtapiOutcome::Good => 0x00, // Command Passed
            AtapiOutcome::CheckCondition(_) | AtapiOutcome::HostBusDataError => 0x01, // Command Failed
        };

        self.in_buf.clear();
        self.in_pos = 0;
        let sent_len = if dir_in { response.len().min(data_len) } else { 0 };
        if sent_len > 0 {
            self.in_buf.extend_from_slice(&response[..sent_len]);
            self.pending_zlp = false;
        } else {
            // Preserve BOT Data-In phase boundary (0-byte short packet) before CSW.
            self.pending_zlp = dir_in && data_len > 0;
        }
        let residue = data_len.saturating_sub(sent_len) as u32;
        self.pending_csw = Some(build_csw(tag, residue, status));
        TransferResult::Complete(Vec::new())
    }
}

fn read_media_full(media: &CdromMedia, offset: u64, dst: &mut [u8]) -> io::Result<()> {
    media.read_at(offset, dst)
}

pub(super) fn build_csw(tag: u32, residue: u32, status: u8) -> [u8; 13] {
    let mut csw = [0u8; 13];
    csw[0..4].copy_from_slice(&CSW_SIG.to_le_bytes());
    csw[4..8].copy_from_slice(&tag.to_le_bytes());
    csw[8..12].copy_from_slice(&residue.to_le_bytes());
    csw[12] = status;
    csw
}

pub(super) fn handle_bot_control(
    setup: SetupPacket,
    config_value: &mut u8,
    product_id: u16,
    product_name: &str,
    serial: &str,
) -> (ControlResult, bool) {
    if let Some(res) = handle_common_standard_control(setup, config_value) {
        return (res, false);
    }
    match (setup.bm_request_type & 0x60, setup.b_request) {
        (0x00, REQ_GET_DESCRIPTOR) => match setup.desc_type() {
            DESC_DEVICE => (ControlResult::DataIn(build_bot_device_desc(product_id)), false),
            DESC_CONFIG => (ControlResult::DataIn(build_bot_config_desc()), false),
            DESC_BOS => (ControlResult::DataIn(build_usb3_bos_descriptor()), false),
            DESC_STRING => {
                let strings = [USB_VENDOR_NAME, product_name, serial];
                (
                    string_descriptor(setup.desc_index(), &strings)
                        .map_or(ControlResult::Stall, ControlResult::DataIn),
                    false,
                )
            }
            _ => (ControlResult::Stall, false),
        },
        (0x20, BOT_GET_MAX_LUN) => {
            if setup.bm_request_type == 0xa1 && setup.w_value == 0 && setup.w_index == 0 {
                (ControlResult::DataIn(vec![0]), false)
            } else {
                (ControlResult::Stall, false)
            }
        }
        (0x20, BOT_MASS_STORAGE_RESET) => {
            if setup.bm_request_type == 0x21
                && setup.w_value == 0
                && setup.w_index == 0
                && setup.w_length == 0
            {
                (ControlResult::Ack, true)
            } else {
                (ControlResult::Stall, false)
            }
        }
        _ => (ControlResult::Stall, false),
    }
}

impl UsbDevice for UsbMassStorageCdrom {
    fn speed(&self) -> u32 {
        SPEED_SUPER
    }

    fn reset(&mut self) {
        self.config_value = 0;
        self.reset_bot();
        self.atapi.reset_transport();
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        let (res, reset_bot) =
            handle_bot_control(setup, &mut self.config_value, USB_CDROM_PID, USB_PRODUCT_NAME, &self.serial);
        if reset_bot {
            self.reset_bot();
        }
        res
    }

    fn handle_transfer(&mut self, ep_addr: u8, data_out: &[u8], max_in_len: usize) -> TransferResult {
        match ep_addr {
            0x02 => {
                // Bulk OUT: CBW (31 bytes) or ignored host-to-device data phase for read-only drive.
                if data_out.len() == 31
                    && u32::from_le_bytes([data_out[0], data_out[1], data_out[2], data_out[3]]) == CBW_SIG
                {
                    self.handle_cbw(data_out)
                } else {
                    TransferResult::Complete(Vec::new())
                }
            }
            0x81 => {
                if self.in_pos < self.in_buf.len() {
                    let rem = self.in_buf.len() - self.in_pos;
                    let n = rem.min(max_in_len.max(1));
                    let chunk = self.in_buf[self.in_pos..self.in_pos + n].to_vec();
                    self.in_pos += n;
                    if self.in_pos >= self.in_buf.len() {
                        self.in_buf.clear();
                        self.in_pos = 0;
                    }
                    return TransferResult::Complete(chunk);
                }
                if self.pending_zlp {
                    self.pending_zlp = false;
                    return TransferResult::Complete(Vec::new());
                }
                if let Some(csw) = self.pending_csw.take() {
                    let n = csw.len().min(max_in_len.max(1));
                    return TransferResult::Complete(csw[..n].to_vec());
                }
                TransferResult::Nak
            }
            _ => TransferResult::Stall,
        }
    }
}
