// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Removable USB 3.0 Bulk-Only Transport (BOT) read-write disk (`--usb-stick`) backed by a
//! regular 512-byte-sector image file, exposing `RMB = 1` so Windows WinPE discovers
//! `autounattend.xml` and `RUXN` as removable USB media and persists status writes back to host.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use super::device::{ControlResult, SetupPacket, TransferResult, UsbDevice};
use super::regs::SPEED_SUPER;
use super::storage::{CBW_SIG, build_csw, handle_bot_control};

const SECTOR_SIZE: u64 = 512;
const MAX_BOT_TRANSFER_BYTES: usize = 4 * 1024 * 1024;
const USB_STICK_PID: u16 = 0x0004;
const USB_STICK_PRODUCT_NAME: &str = "USB Flash Drive";
pub(super) const USB_STICK_SERIAL: &str = "GH-USBSTICK-1";

// SCSI Sense Keys / ASC / ASCQ.
const SK_NOT_READY: u8 = 0x02;
const SK_MEDIUM_ERROR: u8 = 0x03;
const SK_ILLEGAL_REQUEST: u8 = 0x05;
const ASC_UNRECOVERED_READ_ERROR: u8 = 0x11;
const ASC_WRITE_ERROR: u8 = 0x0c;
const ASC_INVALID_COMMAND: u8 = 0x20;
const ASC_LBA_OUT_OF_RANGE: u8 = 0x21;
const ASC_INVALID_FIELD_IN_CDB: u8 = 0x24;
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3a;

// BOT CSW bCSWStatus values.
const CSW_STATUS_GOOD: u8 = 0x00;
const CSW_STATUS_FAILED: u8 = 0x01;
const CSW_STATUS_PHASE_ERROR: u8 = 0x02;

struct WriteTarget {
    byte_offset: u64,
    expected_bytes: usize,
    fua: bool,
    buf: Vec<u8>,
}

enum OutState {
    ExpectCbw,
    DataOut {
        tag: u32,
        cbw_data_len: usize,
        received: usize,
        write_target: Option<WriteTarget>,
        fail_status: u8,
    },
}

/// Removable USB 3.0 BOT Mass Storage read-write disk (`EP 0x81` Bulk IN, `EP 0x02` Bulk OUT).
pub(super) struct UsbMassStorageStick {
    config_value: u8,
    file: File,
    sector_count: u64,
    sense: Option<(u8, u8, u8)>,
    out_state: OutState,
    in_buf: Vec<u8>,
    in_pos: usize,
    pending_zlp: bool,
    pending_csw: Option<[u8; 13]>,
}

impl Drop for UsbMassStorageStick {
    fn drop(&mut self) {
        let _ = self.file.sync_all();
    }
}

impl UsbMassStorageStick {
    /// Open a regular read-write disk image without following symlinks.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("USB stick path {} is not a regular file", path.display()),
            ));
        }
        let byte_len = meta.len();
        if byte_len < SECTOR_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("USB stick image {} must be at least {SECTOR_SIZE} bytes", path.display()),
            ));
        }
        Ok(Self {
            config_value: 0,
            file,
            sector_count: byte_len / SECTOR_SIZE,
            sense: None,
            out_state: OutState::ExpectCbw,
            in_buf: Vec::new(),
            in_pos: 0,
            pending_zlp: false,
            pending_csw: None,
        })
    }

    fn reset_bot(&mut self) {
        self.sense = None;
        self.out_state = OutState::ExpectCbw;
        self.in_buf.clear();
        self.in_pos = 0;
        self.pending_zlp = false;
        self.pending_csw = None;
    }

    fn finish_data_in(&mut self, tag: u32, data_len: usize, dir_in: bool, data: Vec<u8>, status: u8) {
        self.in_buf.clear();
        self.in_pos = 0;
        let sent_len = if dir_in { data.len().min(data_len) } else { 0 };
        if sent_len > 0 {
            self.in_buf.extend_from_slice(&data[..sent_len]);
            self.pending_zlp = false;
        } else {
            self.pending_zlp = dir_in && data_len > 0;
        }
        let residue = data_len.saturating_sub(sent_len) as u32;
        self.pending_csw = Some(build_csw(tag, residue, status));
    }

    fn fail_command(&mut self, tag: u32, data_len: usize, dir_in: bool, status: u8, sense: (u8, u8, u8)) {
        self.sense = Some(sense);
        if !dir_in && data_len > 0 {
            self.in_buf.clear();
            self.in_pos = 0;
            self.pending_zlp = false;
            self.pending_csw = None;
            self.out_state = OutState::DataOut {
                tag,
                cbw_data_len: data_len,
                received: 0,
                write_target: None,
                fail_status: status,
            };
        } else {
            self.finish_data_in(tag, data_len, dir_in, Vec::new(), status);
        }
    }

    fn finish_no_data_ok(&mut self, tag: u32, data_len: usize, dir_in: bool) {
        self.sense = None;
        if !dir_in && data_len > 0 {
            self.in_buf.clear();
            self.in_pos = 0;
            self.pending_zlp = false;
            self.pending_csw = None;
            self.out_state = OutState::DataOut {
                tag,
                cbw_data_len: data_len,
                received: 0,
                write_target: None,
                fail_status: CSW_STATUS_GOOD,
            };
        } else {
            self.finish_data_in(tag, data_len, dir_in, Vec::new(), CSW_STATUS_GOOD);
        }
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
        let dir_in = (data[12] & 0x80) != 0;
        let lun = data[13] & 0x0f;
        let cb_len = (data[14] & 0x1f) as usize;
        if lun != 0 || cb_len == 0 || cb_len > 16 {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_PHASE_ERROR,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return TransferResult::Complete(Vec::new());
        }

        let mut cdb = [0u8; 16];
        cdb[..cb_len].copy_from_slice(&data[15..15 + cb_len]);

        match cdb[0] {
            0x00 | 0x1b | 0x1e => {
                // TEST UNIT READY / START STOP UNIT / PREVENT ALLOW MEDIUM REMOVAL.
                self.finish_no_data_ok(tag, data_len, dir_in);
            }
            0x03 => {
                // REQUEST SENSE (18-byte fixed format; clears pending sense).
                let alloc_len = usize::from(cdb[4]);
                let (key, asc, ascq) = self.sense.take().unwrap_or((0x00, 0x00, 0x00));
                let mut sense = [0u8; 18];
                sense[0] = 0x70;
                sense[2] = key & 0x0f;
                sense[7] = 10;
                sense[12] = asc;
                sense[13] = ascq;
                let n = alloc_len.min(sense.len());
                if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    self.finish_data_in(tag, data_len, dir_in, sense[..n].to_vec(), CSW_STATUS_GOOD);
                }
            }
            0x12 => {
                // INQUIRY (direct-access block device 0x00, RMB = 1).
                let evpd = (cdb[1] & 0x01) != 0;
                let page_code = cdb[2];
                let alloc_len = usize::from(u16::from_be_bytes([cdb[3], cdb[4]]));
                let resp = if !evpd {
                    if page_code != 0 {
                        self.fail_command(
                            tag,
                            data_len,
                            dir_in,
                            CSW_STATUS_FAILED,
                            (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                        );
                        return TransferResult::Complete(Vec::new());
                    }
                    let mut std_inq = [0u8; 36];
                    std_inq[0] = 0x00; // Direct-access block device
                    std_inq[1] = 0x80; // RMB = 1 (removable media)
                    std_inq[2] = 0x06; // SPC-4
                    std_inq[3] = 0x02; // Response data format = 2
                    std_inq[4] = 31; // Additional length (36 - 5)
                    std_inq[8..16].copy_from_slice(b"GH      ");
                    std_inq[16..32].copy_from_slice(b"USB Flash Drive ");
                    std_inq[32..36].copy_from_slice(b"0001");
                    std_inq.to_vec()
                } else {
                    match page_code {
                        0x00 => vec![0x00, 0x00, 0x00, 0x02, 0x00, 0x80],
                        0x80 => {
                            let serial = USB_STICK_SERIAL.as_bytes();
                            let mut vpd = Vec::with_capacity(4 + serial.len());
                            vpd.extend_from_slice(&[0x00, 0x80, 0x00, serial.len() as u8]);
                            vpd.extend_from_slice(serial);
                            vpd
                        }
                        _ => {
                            self.fail_command(
                                tag,
                                data_len,
                                dir_in,
                                CSW_STATUS_FAILED,
                                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                            );
                            return TransferResult::Complete(Vec::new());
                        }
                    }
                };
                if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    self.sense = None;
                    let n = alloc_len.min(resp.len());
                    self.finish_data_in(tag, data_len, dir_in, resp[..n].to_vec(), CSW_STATUS_GOOD);
                }
            }
            0x1a => {
                // MODE SENSE(6): header only, WP = 0 (read-write).
                let alloc_len = usize::from(cdb[4]);
                let hdr = [3u8, 0x00, 0x00, 0x00];
                if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    self.sense = None;
                    self.finish_data_in(
                        tag,
                        data_len,
                        dir_in,
                        hdr[..alloc_len.min(hdr.len())].to_vec(),
                        CSW_STATUS_GOOD,
                    );
                }
            }
            0x5a => {
                // MODE SENSE(10): header only, WP = 0 (read-write).
                let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                let hdr = [0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
                if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    self.sense = None;
                    self.finish_data_in(
                        tag,
                        data_len,
                        dir_in,
                        hdr[..alloc_len.min(hdr.len())].to_vec(),
                        CSW_STATUS_GOOD,
                    );
                }
            }
            0x25 => {
                // READ CAPACITY(10).
                if self.sector_count == 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_FAILED,
                        (SK_NOT_READY, ASC_MEDIUM_NOT_PRESENT, 0x00),
                    );
                } else if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    let last_lba = u32::try_from(self.sector_count.saturating_sub(1)).unwrap_or(u32::MAX);
                    let mut resp = [0u8; 8];
                    resp[0..4].copy_from_slice(&last_lba.to_be_bytes());
                    resp[4..8].copy_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
                    self.sense = None;
                    self.finish_data_in(tag, data_len, dir_in, resp.to_vec(), CSW_STATUS_GOOD);
                }
            }
            0x28 => self.handle_read10(tag, data_len, dir_in, &cdb),
            0x2a => self.handle_write10(tag, data_len, dir_in, &cdb),
            0x35 => {
                // SYNCHRONIZE CACHE(10).
                match self.file.sync_data() {
                    Ok(()) => self.finish_no_data_ok(tag, data_len, dir_in),
                    Err(_) => self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_FAILED,
                        (SK_MEDIUM_ERROR, ASC_WRITE_ERROR, 0x00),
                    ),
                }
            }
            0x9e if (cdb[1] & 0x1f) == 0x10 => {
                // SERVICE ACTION IN(16) -> READ CAPACITY(16).
                if self.sector_count == 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_FAILED,
                        (SK_NOT_READY, ASC_MEDIUM_NOT_PRESENT, 0x00),
                    );
                } else if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    let alloc_len = u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]]) as usize;
                    let mut resp = [0u8; 32];
                    resp[0..8].copy_from_slice(&self.sector_count.saturating_sub(1).to_be_bytes());
                    resp[8..12].copy_from_slice(&(SECTOR_SIZE as u32).to_be_bytes());
                    self.sense = None;
                    let n = alloc_len.min(resp.len());
                    self.finish_data_in(tag, data_len, dir_in, resp[..n].to_vec(), CSW_STATUS_GOOD);
                }
            }
            0xa0 => {
                // REPORT LUNS (1 LUN: LUN 0).
                if !dir_in && data_len > 0 {
                    self.fail_command(
                        tag,
                        data_len,
                        dir_in,
                        CSW_STATUS_PHASE_ERROR,
                        (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
                    );
                } else {
                    let alloc_len = u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]) as usize;
                    let mut resp = [0u8; 16];
                    resp[0..4].copy_from_slice(&8u32.to_be_bytes());
                    self.sense = None;
                    let n = alloc_len.min(resp.len());
                    self.finish_data_in(tag, data_len, dir_in, resp[..n].to_vec(), CSW_STATUS_GOOD);
                }
            }
            _ => {
                self.fail_command(
                    tag,
                    data_len,
                    dir_in,
                    CSW_STATUS_FAILED,
                    (SK_ILLEGAL_REQUEST, ASC_INVALID_COMMAND, 0x00),
                );
            }
        }
        TransferResult::Complete(Vec::new())
    }

    fn handle_read10(&mut self, tag: u32, data_len: usize, dir_in: bool, cdb: &[u8; 16]) {
        let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
        let blocks = u64::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        if blocks == 0 {
            self.finish_no_data_ok(tag, data_len, dir_in);
            return;
        }
        if !dir_in {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_PHASE_ERROR,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        }
        let Some(end_lba) = lba.checked_add(blocks) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        };
        if end_lba > self.sector_count {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        }
        let Some(byte_offset) = lba.checked_mul(SECTOR_SIZE) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        };
        let Some(byte_len) = blocks.checked_mul(SECTOR_SIZE) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        };
        if byte_len > MAX_BOT_TRANSFER_BYTES as u64 {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        }
        let to_read = (byte_len as usize).min(data_len);
        let mut buf = vec![0u8; to_read];
        match self.file.read_exact_at(&mut buf, byte_offset) {
            Ok(()) => {
                self.sense = None;
                self.finish_data_in(tag, data_len, dir_in, buf, CSW_STATUS_GOOD);
            }
            Err(_) => {
                self.fail_command(
                    tag,
                    data_len,
                    dir_in,
                    CSW_STATUS_FAILED,
                    (SK_MEDIUM_ERROR, ASC_UNRECOVERED_READ_ERROR, 0x00),
                );
            }
        }
    }

    fn handle_write10(&mut self, tag: u32, data_len: usize, dir_in: bool, cdb: &[u8; 16]) {
        let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
        let blocks = u64::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        if blocks == 0 {
            self.finish_no_data_ok(tag, data_len, dir_in);
            return;
        }
        if dir_in || data_len == 0 {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_PHASE_ERROR,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        }
        let Some(end_lba) = lba.checked_add(blocks) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        };
        if end_lba > self.sector_count {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        }
        let Some(byte_offset) = lba.checked_mul(SECTOR_SIZE) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_LBA_OUT_OF_RANGE, 0x00),
            );
            return;
        };
        let Some(byte_len) = blocks.checked_mul(SECTOR_SIZE) else {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        };
        if byte_len > MAX_BOT_TRANSFER_BYTES as u64 || (data_len as u64) < byte_len {
            self.fail_command(
                tag,
                data_len,
                dir_in,
                CSW_STATUS_FAILED,
                (SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00),
            );
            return;
        }

        let expected_bytes = byte_len as usize;
        let fua = (cdb[1] & 0x08) != 0;
        self.in_buf.clear();
        self.in_pos = 0;
        self.pending_zlp = false;
        self.pending_csw = None;
        self.out_state = OutState::DataOut {
            tag,
            cbw_data_len: data_len,
            received: 0,
            write_target: Some(WriteTarget {
                byte_offset,
                expected_bytes,
                fua,
                buf: Vec::with_capacity(expected_bytes),
            }),
            fail_status: CSW_STATUS_GOOD,
        };
    }

    fn handle_out_data(&mut self, data: &[u8]) -> TransferResult {
        if data.is_empty() {
            return TransferResult::Complete(Vec::new());
        }
        let OutState::DataOut { tag, cbw_data_len, received, write_target, fail_status } =
            &mut self.out_state
        else {
            return TransferResult::Stall;
        };
        let remaining = cbw_data_len.saturating_sub(*received);
        if data.len() > remaining {
            let err_tag = *tag;
            let err_len = *cbw_data_len;
            self.out_state = OutState::ExpectCbw;
            self.sense = Some((SK_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00));
            // USB BOT 6.7.3 cases 11/13: host sent more data than dCBWDataTransferLength.
            self.pending_csw = Some(build_csw(err_tag, err_len as u32, CSW_STATUS_PHASE_ERROR));
            return TransferResult::Complete(Vec::new());
        }

        *received += data.len();
        if let Some(target) = write_target.as_mut() {
            let need = target.expected_bytes.saturating_sub(target.buf.len());
            let take = need.min(data.len());
            target.buf.extend_from_slice(&data[..take]);
        }

        if *received == *cbw_data_len {
            let done_tag = *tag;
            let done_len = *cbw_data_len;
            let done_status = *fail_status;
            let target = write_target.take();
            self.out_state = OutState::ExpectCbw;

            if let Some(t) = target {
                let res = self
                    .file
                    .write_all_at(&t.buf, t.byte_offset)
                    .and_then(|()| if t.fua { self.file.sync_data() } else { Ok(()) });
                match res {
                    Ok(()) => {
                        self.sense = None;
                        let residue = done_len.saturating_sub(t.expected_bytes) as u32;
                        self.pending_csw = Some(build_csw(done_tag, residue, CSW_STATUS_GOOD));
                    }
                    Err(_) => {
                        self.sense = Some((SK_MEDIUM_ERROR, ASC_WRITE_ERROR, 0x00));
                        self.pending_csw = Some(build_csw(done_tag, done_len as u32, CSW_STATUS_FAILED));
                    }
                }
            } else {
                self.pending_csw = Some(build_csw(done_tag, done_len as u32, done_status));
            }
        }
        TransferResult::Complete(Vec::new())
    }
}

impl UsbDevice for UsbMassStorageStick {
    fn speed(&self) -> u32 {
        SPEED_SUPER
    }

    fn reset(&mut self) {
        self.config_value = 0;
        self.reset_bot();
    }

    fn handle_control(&mut self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        let (res, reset_bot) = handle_bot_control(
            setup,
            &mut self.config_value,
            USB_STICK_PID,
            USB_STICK_PRODUCT_NAME,
            USB_STICK_SERIAL,
        );
        if reset_bot {
            self.reset_bot();
        }
        res
    }

    fn handle_transfer(&mut self, ep_addr: u8, data_out: &[u8], max_in_len: usize) -> TransferResult {
        match ep_addr {
            0x02 => match self.out_state {
                OutState::ExpectCbw => self.handle_cbw(data_out),
                OutState::DataOut { .. } => self.handle_out_data(data_out),
            },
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
