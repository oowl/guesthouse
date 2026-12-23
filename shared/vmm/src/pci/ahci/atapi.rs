// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ATAPI / SCSI MMC-5 CD/DVD-ROM command state machine for AHCI `PACKET` (`0xA0`) commands.
//!
//! All control responses use fixed stack buffers and all sector reads stream in bounded 64 KiB
//! chunks directly into the validated PRDT writer (zero guest-controlled allocations).

use std::sync::Arc;

use super::media::{CdromMedia, PrdtError, PrdtWriter};
use super::regs::{CDROM_SECTOR_SIZE, MAX_ATAPI_TRANSFER_BYTES, port_serial_bytes};

// ---------------------------------------------------------------------------
// SCSI / MMC-5 Opcodes & Constants
// ---------------------------------------------------------------------------

const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_MODE_SENSE_6: u8 = 0x1a;
const SCSI_START_STOP_UNIT: u8 = 0x1b;
const SCSI_PREVENT_ALLOW_MEDIUM_REMOVAL: u8 = 0x1e;
const SCSI_READ_CAPACITY_10: u8 = 0x25;
const SCSI_READ_10: u8 = 0x28;
const SCSI_SEEK_10: u8 = 0x2b;
const SCSI_SYNCHRONIZE_CACHE_10: u8 = 0x35;
const SCSI_READ_TOC: u8 = 0x43;
const SCSI_GET_CONFIGURATION: u8 = 0x46;
const SCSI_GET_EVENT_STATUS_NOTIFICATION: u8 = 0x4a;
const SCSI_READ_DISC_INFO: u8 = 0x51;
const SCSI_READ_TRACK_INFO: u8 = 0x52;
const SCSI_MODE_SENSE_10: u8 = 0x5a;
const SCSI_READ_12: u8 = 0xa8;
const SCSI_MECHANISM_STATUS: u8 = 0xbd;

/// Approximate 700 MiB CD-ROM sector ceiling above which we advertise the DVD-ROM profile
/// (`0x0010`) so Windows 11 ARM64 ISOs (5+ GiB) match MMC-5 capacity expectations.
const CD_MAX_SECTORS: u64 = 360_000;

const PROFILE_NONE: u16 = 0x0000;
const PROFILE_CD_ROM: u16 = 0x0008;
const PROFILE_DVD_ROM: u16 = 0x0010;

// ---------------------------------------------------------------------------
// Sense Data & Media Status Events
// ---------------------------------------------------------------------------

/// Fixed-format SCSI sense tuple `(Sense Key, ASC, ASCQ)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct SenseData {
    pub(super) key: u8,
    pub(super) asc: u8,
    pub(super) ascq: u8,
}

pub(super) const SENSE_NONE: SenseData = SenseData { key: 0x00, asc: 0x00, ascq: 0x00 };
pub(super) const SENSE_NOT_READY_NO_MEDIA: SenseData = SenseData { key: 0x02, asc: 0x3a, ascq: 0x00 };
pub(super) const SENSE_MEDIUM_READ_ERROR: SenseData = SenseData { key: 0x03, asc: 0x11, ascq: 0x00 };
pub(super) const SENSE_ILLEGAL_OPCODE: SenseData = SenseData { key: 0x05, asc: 0x20, ascq: 0x00 };
pub(super) const SENSE_LBA_OUT_OF_RANGE: SenseData = SenseData { key: 0x05, asc: 0x21, ascq: 0x00 };
pub(super) const SENSE_INVALID_FIELD_IN_CDB: SenseData = SenseData { key: 0x05, asc: 0x24, ascq: 0x00 };
pub(super) const SENSE_MEDIUM_REMOVAL_PREVENTED: SenseData = SenseData { key: 0x05, asc: 0x53, ascq: 0x02 };
pub(super) const SENSE_UNIT_ATTENTION_MEDIA_CHANGED: SenseData =
    SenseData { key: 0x06, asc: 0x28, ascq: 0x00 };

/// Pending MMC-5 Class 4 (Media) event reported by `GET EVENT STATUS NOTIFICATION` (`0x4A`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum MediaEvent {
    NoChange = 0x00,
    NewMedia = 0x02,
    MediaRemoval = 0x03,
}

/// Execution outcome of a single ATAPI `PACKET` command.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum AtapiOutcome {
    /// SCSI GOOD completion; PRDT holds the transferred response bytes.
    Good,
    /// SCSI CHECK CONDITION with the given 4-bit Sense Key (`error = sk << 4`).
    CheckCondition(u8),
    /// Guest PRDT pointed outside valid guest RAM (`HBDS | TFES`).
    HostBusDataError,
}

/// Validated ATAPI sector read ready to run off the vCPU MMIO thread on the AHCI worker.
pub(crate) struct PreparedRead {
    pub(crate) media: Arc<CdromMedia>,
    pub(crate) byte_offset: u64,
    pub(crate) target_bytes: usize,
}

/// Immediate or offloaded result of starting an ATAPI `PACKET` command.
pub(crate) enum AtapiExec {
    Done(AtapiOutcome),
    AsyncRead(PreparedRead),
}

/// Completion status returned by the AHCI worker after executing a [`PreparedRead`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum AsyncReadOutcome {
    Good,
    MediumReadError,
    HostBusDataError,
}

// ---------------------------------------------------------------------------
// Per-Port ATAPI Logical Unit State
// ---------------------------------------------------------------------------

pub(crate) struct AtapiState {
    port_idx: usize,
    media: Option<Arc<CdromMedia>>,
    sense: SenseData,
    unit_attention: Option<SenseData>,
    media_event: MediaEvent,
    tray_locked: bool,
}

impl AtapiState {
    pub(crate) fn new(port_idx: usize, media: Option<CdromMedia>) -> Self {
        Self {
            port_idx,
            media: media.map(Arc::new),
            sense: SENSE_NONE,
            unit_attention: None,
            media_event: MediaEvent::NoChange,
            tray_locked: false,
        }
    }

    /// Reset transient ATAPI state on HBA reset / COMRESET / PCI reset while keeping
    /// the physically mounted medium intact.
    pub(crate) fn reset_transport(&mut self) {
        self.sense = SENSE_NONE;
        self.unit_attention = None;
        self.media_event = MediaEvent::NoChange;
        self.tray_locked = false;
    }

    /// Clear transient sense on ATA `DEVICE RESET` (`0x08`) without discarding a pending
    /// media-change event or ejecting the mounted disc.
    pub(super) fn device_reset(&mut self) {
        self.sense = SENSE_NONE;
    }

    #[inline]
    pub(crate) fn is_tray_locked(&self) -> bool {
        self.tray_locked
    }

    #[inline]
    fn has_readable_media(&self) -> bool {
        self.media.as_ref().is_some_and(|m| m.sector_count() > 0)
    }

    #[inline]
    fn current_profile(&self) -> u16 {
        match self.media.as_ref() {
            Some(m) if m.sector_count() > CD_MAX_SECTORS => PROFILE_DVD_ROM,
            Some(m) if m.sector_count() > 0 => PROFILE_CD_ROM,
            _ => PROFILE_NONE,
        }
    }

    /// Swap or eject the mounted medium (called by `AhciPci::change_disc` / `eject_disc`).
    pub(crate) fn swap_media(&mut self, new_media: Option<CdromMedia>, force: bool) {
        let inserted = new_media.is_some();
        self.media = new_media.map(Arc::new);
        if force {
            self.tray_locked = false;
        }
        self.unit_attention = Some(SENSE_UNIT_ATTENTION_MEDIA_CHANGED);
        self.media_event = if inserted { MediaEvent::NewMedia } else { MediaEvent::MediaRemoval };
    }

    /// Finalize sense state for a completed offloaded ATAPI sector read.
    pub(crate) fn finish_async_read(&mut self, outcome: AsyncReadOutcome) -> AtapiOutcome {
        match outcome {
            AsyncReadOutcome::Good => {
                self.sense = SENSE_NONE;
                AtapiOutcome::Good
            }
            AsyncReadOutcome::MediumReadError => self.fail(SENSE_MEDIUM_READ_ERROR),
            AsyncReadOutcome::HostBusDataError => AtapiOutcome::HostBusDataError,
        }
    }

    fn fail(&mut self, sense: SenseData) -> AtapiOutcome {
        self.sense = sense;
        AtapiOutcome::CheckCondition(sense.key)
    }

    fn check_unit_attention(&mut self) -> Option<AtapiOutcome> {
        let ua = self.unit_attention.take()?;
        Some(self.fail(ua))
    }

    fn write_response(&mut self, prdt: &mut PrdtWriter<'_>, data: &[u8], alloc_len: usize) -> AtapiOutcome {
        let len = data.len().min(alloc_len);
        match prdt.write(&data[..len]) {
            Ok(_) => {
                self.sense = SENSE_NONE;
                AtapiOutcome::Good
            }
            Err(PrdtError::HostBusDataError) => AtapiOutcome::HostBusDataError,
        }
    }

    /// Execute one 12-byte ATAPI SCSI CDB against this logical unit.
    ///
    /// Small control/metadata CDBs complete synchronously; non-zero validated `READ(10)` /
    /// `READ(12)` sector reads return [`AtapiExec::AsyncRead`] to run on the AHCI worker thread.
    pub(crate) fn execute(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiExec {
        match cdb[0] {
            SCSI_TEST_UNIT_READY => AtapiExec::Done(self.cmd_test_unit_ready()),
            SCSI_REQUEST_SENSE => AtapiExec::Done(self.cmd_request_sense(cdb, prdt)),
            SCSI_INQUIRY => AtapiExec::Done(self.cmd_inquiry(cdb, prdt)),
            SCSI_MODE_SENSE_6 => AtapiExec::Done(self.cmd_mode_sense_6(cdb, prdt)),
            SCSI_MODE_SENSE_10 => AtapiExec::Done(self.cmd_mode_sense_10(cdb, prdt)),
            SCSI_START_STOP_UNIT => AtapiExec::Done(self.cmd_start_stop_unit(cdb)),
            SCSI_PREVENT_ALLOW_MEDIUM_REMOVAL => AtapiExec::Done(self.cmd_prevent_allow(cdb)),
            SCSI_READ_CAPACITY_10 => AtapiExec::Done(self.cmd_read_capacity_10(prdt)),
            SCSI_READ_10 => {
                let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let blocks = u64::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                self.prepare_read_sectors(lba, blocks, prdt)
            }
            SCSI_READ_12 => {
                let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
                let blocks = u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]));
                self.prepare_read_sectors(lba, blocks, prdt)
            }
            SCSI_SEEK_10 => AtapiExec::Done(self.cmd_seek_10(cdb)),
            SCSI_SYNCHRONIZE_CACHE_10 => {
                self.sense = SENSE_NONE;
                AtapiExec::Done(AtapiOutcome::Good)
            }
            SCSI_READ_TOC => AtapiExec::Done(self.cmd_read_toc(cdb, prdt)),
            SCSI_GET_CONFIGURATION => AtapiExec::Done(self.cmd_get_configuration(cdb, prdt)),
            SCSI_GET_EVENT_STATUS_NOTIFICATION => {
                AtapiExec::Done(self.cmd_get_event_status_notification(cdb, prdt))
            }
            SCSI_READ_DISC_INFO => AtapiExec::Done(self.cmd_read_disc_info(cdb, prdt)),
            SCSI_READ_TRACK_INFO => AtapiExec::Done(self.cmd_read_track_info(cdb, prdt)),
            SCSI_MECHANISM_STATUS => AtapiExec::Done(self.cmd_mechanism_status(cdb, prdt)),
            _ => AtapiExec::Done(self.fail(SENSE_ILLEGAL_OPCODE)),
        }
    }

    // -----------------------------------------------------------------------
    // SCSI Command Implementations
    // -----------------------------------------------------------------------

    fn cmd_test_unit_ready(&mut self) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        if !self.has_readable_media() {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }
        self.sense = SENSE_NONE;
        AtapiOutcome::Good
    }

    fn cmd_request_sense(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let alloc_len = usize::from(cdb[4]);
        let reported = if self.sense.key != 0 {
            self.sense
        } else if let Some(ua) = self.unit_attention.take() {
            ua
        } else {
            SENSE_NONE
        };
        self.sense = SENSE_NONE;

        let mut buf = [0u8; 18];
        buf[0] = 0x70; // Current errors, fixed format.
        buf[2] = reported.key & 0x0f;
        buf[7] = 10; // Additional sense length (18 - 8).
        buf[12] = reported.asc;
        buf[13] = reported.ascq;

        let len = buf.len().min(alloc_len);
        match prdt.write(&buf[..len]) {
            Ok(_) => AtapiOutcome::Good,
            Err(PrdtError::HostBusDataError) => AtapiOutcome::HostBusDataError,
        }
    }

    fn cmd_inquiry(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let evpd = (cdb[1] & 0x01) != 0;
        let page_code = cdb[2];
        let alloc_len = usize::from(u16::from_be_bytes([cdb[3], cdb[4]]));

        if !evpd {
            if page_code != 0 {
                return self.fail(SENSE_INVALID_FIELD_IN_CDB);
            }
            let mut buf = [0u8; 36];
            buf[0] = 0x05; // Peripheral device type: CD/DVD-ROM.
            buf[1] = 0x80; // RMB = 1 (removable).
            buf[2] = 0x05; // SPC-3 compliance.
            buf[3] = 0x02; // Response data format = 2.
            buf[4] = 31; // Additional length (36 - 5).
            buf[8..16].copy_from_slice(b"GUESTHS ");
            buf[16..32].copy_from_slice(b"CD-ROM          ");
            buf[32..36].copy_from_slice(b"1.0 ");
            // INQUIRY never clears pending Unit Attention or sense per SPC-3.
            let len = buf.len().min(alloc_len);
            return match prdt.write(&buf[..len]) {
                Ok(_) => AtapiOutcome::Good,
                Err(PrdtError::HostBusDataError) => AtapiOutcome::HostBusDataError,
            };
        }

        // EVPD = 1: Vital Product Data pages 0x00, 0x80, 0x83.
        let mut buf = [0u8; 64];
        let total = match page_code {
            0x00 => {
                // Supported VPD Pages list.
                buf[0] = 0x05;
                buf[1] = 0x00;
                buf[3] = 3;
                buf[4] = 0x00;
                buf[5] = 0x80;
                buf[6] = 0x83;
                7
            }
            0x80 => {
                // Unit Serial Number VPD page.
                let serial = port_serial_bytes(self.port_idx);
                buf[0] = 0x05;
                buf[1] = 0x80;
                buf[3] = serial.len() as u8;
                buf[4..4 + serial.len()].copy_from_slice(&serial);
                4 + serial.len()
            }
            0x83 => {
                // Device Identification VPD page: T10 Vendor ID based ASCII designator.
                let id_str = format!("GUESTHS CD-ROM-{}", self.port_idx);
                let id_bytes = id_str.as_bytes();
                let id_len = id_bytes.len().min(48);
                let desc_len = 4 + id_len;
                buf[0] = 0x05;
                buf[1] = 0x83;
                buf[3] = desc_len as u8;
                buf[4] = 0x02; // Code set: ASCII.
                buf[5] = 0x01; // Association: Logical Unit (0), Type: T10 Vendor ID (1).
                buf[6] = 0x00;
                buf[7] = id_len as u8;
                buf[8..8 + id_len].copy_from_slice(&id_bytes[..id_len]);
                4 + desc_len
            }
            _ => return self.fail(SENSE_INVALID_FIELD_IN_CDB),
        };

        let len = total.min(alloc_len);
        match prdt.write(&buf[..len]) {
            Ok(_) => AtapiOutcome::Good,
            Err(PrdtError::HostBusDataError) => AtapiOutcome::HostBusDataError,
        }
    }

    fn cmd_mode_sense_6(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let dbd = (cdb[1] & 0x08) != 0;
        let pc = (cdb[2] >> 6) & 0x03;
        let page_code = cdb[2] & 0x3f;
        let alloc_len = usize::from(cdb[4]);
        self.build_and_send_mode_sense(false, dbd, pc, page_code, alloc_len, prdt)
    }

    fn cmd_mode_sense_10(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let dbd = (cdb[1] & 0x08) != 0;
        let pc = (cdb[2] >> 6) & 0x03;
        let page_code = cdb[2] & 0x3f;
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        self.build_and_send_mode_sense(true, dbd, pc, page_code, alloc_len, prdt)
    }

    fn build_and_send_mode_sense(
        &mut self,
        is_10: bool,
        dbd: bool,
        pc: u8,
        page_code: u8,
        alloc_len: usize,
        prdt: &mut PrdtWriter<'_>,
    ) -> AtapiOutcome {
        if pc == 3 {
            // Saved mode pages are not supported.
            return self.fail(SENSE_INVALID_FIELD_IN_CDB);
        }
        let changeable = pc == 1;

        let mut pages = [0u8; 48];
        let pages_len = match page_code {
            0x01 => write_mode_page_01(&mut pages, 0, changeable),
            0x2a => write_mode_page_2a(&mut pages, 0, changeable, self.tray_locked),
            0x3f => {
                let n = write_mode_page_01(&mut pages, 0, changeable);
                n + write_mode_page_2a(&mut pages, n, changeable, self.tray_locked)
            }
            _ => return self.fail(SENSE_INVALID_FIELD_IN_CDB),
        };

        let medium_type = match self.current_profile() {
            PROFILE_NONE => 0x70, // Door closed, no disc present.
            PROFILE_DVD_ROM => 0x40,
            _ => 0x01, // 120mm CD-ROM data.
        };
        let block_desc_len: usize = if dbd { 0 } else { 8 };
        let hdr_len: usize = if is_10 { 8 } else { 4 };
        let total = hdr_len + block_desc_len + pages_len;

        let mut buf = [0u8; 64];
        if is_10 {
            let mdl = (total - 2) as u16;
            buf[0..2].copy_from_slice(&mdl.to_be_bytes());
            buf[2] = medium_type;
            buf[6..8].copy_from_slice(&(block_desc_len as u16).to_be_bytes());
        } else {
            buf[0] = (total - 1) as u8;
            buf[1] = medium_type;
            buf[3] = block_desc_len as u8;
        }

        if block_desc_len == 8 {
            let blocks = self.media.as_ref().map(|m| m.sector_count().min(0x00ff_ffff) as u32).unwrap_or(0);
            let bd = &mut buf[hdr_len..hdr_len + 8];
            bd[0] = 0x00; // Density code.
            bd[1] = ((blocks >> 16) & 0xff) as u8;
            bd[2] = ((blocks >> 8) & 0xff) as u8;
            bd[3] = (blocks & 0xff) as u8;
            bd[4] = 0x00;
            // 2048-byte block length (`0x000800` BE).
            bd[5] = 0x00;
            bd[6] = 0x08;
            bd[7] = 0x00;
        }

        buf[hdr_len + block_desc_len..total].copy_from_slice(&pages[..pages_len]);
        self.write_response(prdt, &buf[..total], alloc_len)
    }

    fn cmd_start_stop_unit(&mut self, cdb: &[u8; 12]) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        let start = (cdb[4] & 0x01) != 0;
        let loej = (cdb[4] & 0x02) != 0;
        if loej && !start {
            if self.tray_locked {
                return self.fail(SENSE_MEDIUM_REMOVAL_PREVENTED);
            }
            if self.media.take().is_some() {
                self.media_event = MediaEvent::MediaRemoval;
            }
        }
        self.sense = SENSE_NONE;
        AtapiOutcome::Good
    }

    fn cmd_prevent_allow(&mut self, cdb: &[u8; 12]) -> AtapiOutcome {
        self.tray_locked = (cdb[4] & 0x01) != 0;
        self.sense = SENSE_NONE;
        AtapiOutcome::Good
    }

    fn cmd_read_capacity_10(&mut self, prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        let Some(ref media) = self.media else {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        };
        let sectors = media.sector_count();
        if sectors == 0 {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }
        let last_lba = (sectors - 1).min(u64::from(u32::MAX)) as u32;
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&last_lba.to_be_bytes());
        buf[4..8].copy_from_slice(&(CDROM_SECTOR_SIZE as u32).to_be_bytes());
        self.write_response(prdt, &buf, buf.len())
    }

    fn prepare_read_sectors(&mut self, lba: u64, blocks: u64, prdt: &PrdtWriter<'_>) -> AtapiExec {
        if let Some(ua) = self.check_unit_attention() {
            return AtapiExec::Done(ua);
        }
        let Some(ref media) = self.media else {
            return AtapiExec::Done(self.fail(SENSE_NOT_READY_NO_MEDIA));
        };
        let total_sectors = media.sector_count();
        if total_sectors == 0 {
            return AtapiExec::Done(self.fail(SENSE_NOT_READY_NO_MEDIA));
        }
        if blocks == 0 {
            self.sense = SENSE_NONE;
            return AtapiExec::Done(AtapiOutcome::Good);
        }
        let Some(end_lba) = lba.checked_add(blocks) else {
            return AtapiExec::Done(self.fail(SENSE_LBA_OUT_OF_RANGE));
        };
        if end_lba > total_sectors {
            return AtapiExec::Done(self.fail(SENSE_LBA_OUT_OF_RANGE));
        }
        let Some(total_bytes_u64) = blocks.checked_mul(CDROM_SECTOR_SIZE as u64) else {
            return AtapiExec::Done(self.fail(SENSE_INVALID_FIELD_IN_CDB));
        };
        if total_bytes_u64 > MAX_ATAPI_TRANSFER_BYTES as u64 {
            return AtapiExec::Done(self.fail(SENSE_INVALID_FIELD_IN_CDB));
        }
        let Some(byte_offset) = lba.checked_mul(CDROM_SECTOR_SIZE as u64) else {
            return AtapiExec::Done(self.fail(SENSE_LBA_OUT_OF_RANGE));
        };

        let target_bytes = (total_bytes_u64 as usize).min(prdt.remaining_capacity());
        if target_bytes == 0 {
            self.sense = SENSE_NONE;
            return AtapiExec::Done(AtapiOutcome::Good);
        }
        AtapiExec::AsyncRead(PreparedRead { media: Arc::clone(media), byte_offset, target_bytes })
    }

    fn cmd_seek_10(&mut self, cdb: &[u8; 12]) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        let Some(ref media) = self.media else {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        };
        let lba = u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
        if media.sector_count() == 0 {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }
        if lba >= media.sector_count() {
            return self.fail(SENSE_LBA_OUT_OF_RANGE);
        }
        self.sense = SENSE_NONE;
        AtapiOutcome::Good
    }

    fn cmd_read_toc(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        let Some(ref media) = self.media else {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        };
        let sectors = media.sector_count();
        if sectors == 0 {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }

        let msf = (cdb[1] & 0x02) != 0;
        let format = if (cdb[2] & 0x0f) != 0 { cdb[2] & 0x0f } else { (cdb[9] >> 6) & 0x03 };
        let start_track = cdb[6];
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        let lead_out = sectors.min(u64::from(u32::MAX)) as u32;

        let mut buf = [0u8; 64];
        let total = match format {
            0 => {
                // Formatted TOC: Track 1 + Lead-out (0xAA).
                if start_track > 1 && start_track != 0xaa {
                    return self.fail(SENSE_INVALID_FIELD_IN_CDB);
                }
                buf[2] = 0x01; // First track number.
                buf[3] = 0x01; // Last track number.
                let mut pos = 4usize;
                if start_track <= 1 {
                    buf[pos + 1] = 0x14; // ADR=1, CTRL=4 (data track).
                    buf[pos + 2] = 0x01; // Track 1.
                    buf[pos + 4..pos + 8].copy_from_slice(&encode_toc_addr(0, msf));
                    pos += 8;
                }
                buf[pos + 1] = 0x14;
                buf[pos + 2] = 0xaa; // Lead-out track.
                buf[pos + 4..pos + 8].copy_from_slice(&encode_toc_addr(lead_out, msf));
                pos += 8;
                let data_len = (pos - 2) as u16;
                buf[0..2].copy_from_slice(&data_len.to_be_bytes());
                pos
            }
            1 => {
                // Multi-session information: single session starting at Track 1 / LBA 0.
                buf[0..2].copy_from_slice(&10u16.to_be_bytes());
                buf[2] = 0x01; // First complete session.
                buf[3] = 0x01; // Last complete session.
                buf[5] = 0x14;
                buf[6] = 0x01;
                buf[8..12].copy_from_slice(&encode_toc_addr(0, msf));
                12
            }
            2 => {
                // Full TOC (Raw TOC, 4 descriptors x 11 bytes, always MSF per MMC-5).
                buf[0..2].copy_from_slice(&46u16.to_be_bytes());
                buf[2] = 0x01;
                buf[3] = 0x01;
                let [_, lo_m, lo_s, lo_f] = lba_to_msf(lead_out);
                let [_, t1_m, t1_s, t1_f] = lba_to_msf(0);
                // Descriptor 1: POINT 0xA0 (first track number).
                buf[4..15].copy_from_slice(&[1, 0x14, 0, 0xa0, 0, 0, 0, 0, 1, 0, 0]);
                // Descriptor 2: POINT 0xA1 (last track number).
                buf[15..26].copy_from_slice(&[1, 0x14, 0, 0xa1, 0, 0, 0, 0, 1, 0, 0]);
                // Descriptor 3: POINT 0xA2 (lead-out MSF).
                buf[26..37].copy_from_slice(&[1, 0x14, 0, 0xa2, 0, 0, 0, 0, lo_m, lo_s, lo_f]);
                // Descriptor 4: POINT 0x01 (track 1 start MSF).
                buf[37..48].copy_from_slice(&[1, 0x14, 0, 0x01, 0, 0, 0, 0, t1_m, t1_s, t1_f]);
                48
            }
            _ => return self.fail(SENSE_INVALID_FIELD_IN_CDB),
        };

        self.write_response(prdt, &buf[..total], alloc_len)
    }

    fn cmd_get_configuration(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let rt = cdb[1] & 0x03;
        if rt == 3 {
            return self.fail(SENSE_INVALID_FIELD_IN_CDB);
        }
        let start_feature = u16::from_be_bytes([cdb[2], cdb[3]]);
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        let profile = self.current_profile();
        let has_media = profile != PROFILE_NONE;

        let mut buf = [0u8; 96];
        buf[6..8].copy_from_slice(&profile.to_be_bytes());
        let mut pos = 8usize;

        let mut emit = |code: u16, is_current: bool, desc: &[u8]| {
            let include = match rt {
                0 => code >= start_feature,
                1 => code >= start_feature && is_current,
                2 => code == start_feature,
                _ => false,
            };
            if include && pos + desc.len() <= buf.len() {
                buf[pos..pos + desc.len()].copy_from_slice(desc);
                pos += desc.len();
            }
        };

        // 0x0000: Profile List (DVD-ROM + CD-ROM).
        let dvd_cur = u8::from(profile == PROFILE_DVD_ROM);
        let cd_cur = u8::from(profile == PROFILE_CD_ROM);
        emit(0x0000, true, &[0x00, 0x00, 0x03, 0x08, 0x00, 0x10, dvd_cur, 0x00, 0x00, 0x08, cd_cur, 0x00]);
        // 0x0001: Core (Physical Interface = ATAPI 0x00000002, DBE = 1).
        emit(0x0001, true, &[0x00, 0x01, 0x0b, 0x08, 0x00, 0x00, 0x00, 0x02, 0x01, 0x00, 0x00, 0x00]);
        // 0x0002: Morphing (OCEvent = 1).
        emit(0x0002, true, &[0x00, 0x02, 0x07, 0x04, 0x02, 0x00, 0x00, 0x00]);
        // 0x0003: Removable Medium (Tray = 1<<5 | Eject = 1<<3 | Lock = 1<<0 = 0x29).
        emit(0x0003, true, &[0x00, 0x03, 0x03, 0x04, 0x29, 0x00, 0x00, 0x00]);
        // 0x0010: Random Readable (2048-byte logical blocks, blocking = 1).
        emit(
            0x0010,
            has_media,
            &[0x00, 0x10, u8::from(has_media), 0x08, 0x00, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00, 0x00],
        );
        // 0x001E: CD Read.
        let cd_flags = 0x08 | u8::from(profile == PROFILE_CD_ROM);
        emit(0x001e, profile == PROFILE_CD_ROM, &[0x00, 0x1e, cd_flags, 0x04, 0, 0, 0, 0]);
        // 0x001F: DVD Read.
        let dvd_flags = u8::from(profile == PROFILE_DVD_ROM);
        emit(0x001f, profile == PROFILE_DVD_ROM, &[0x00, 0x1f, dvd_flags, 0x04, 0, 0, 0, 0]);

        let data_len = (pos - 4) as u32;
        buf[0..4].copy_from_slice(&data_len.to_be_bytes());
        self.write_response(prdt, &buf[..pos], alloc_len)
    }

    fn cmd_get_event_status_notification(
        &mut self,
        cdb: &[u8; 12],
        prdt: &mut PrdtWriter<'_>,
    ) -> AtapiOutcome {
        let polled = (cdb[1] & 0x01) != 0;
        if !polled {
            return self.fail(SENSE_INVALID_FIELD_IN_CDB);
        }
        let class_req = cdb[4];
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        const CLASS_MEDIA_BIT: u8 = 1 << 4;

        let mut buf = [0u8; 8];
        let total = if (class_req & CLASS_MEDIA_BIT) != 0 {
            let can_deliver_event = alloc_len >= 8 && prdt.remaining_capacity() >= 8;
            let event_code = if can_deliver_event {
                let ev = self.media_event;
                self.media_event = MediaEvent::NoChange;
                ev as u8
            } else {
                self.media_event as u8
            };
            let media_status = if self.media.is_some() { 0x02 } else { 0x00 };
            buf[0..2].copy_from_slice(&4u16.to_be_bytes()); // Event data length = 4.
            buf[2] = 0x04; // Notification class 4 (Media), NEA = 0.
            buf[3] = CLASS_MEDIA_BIT;
            buf[4] = event_code;
            buf[5] = media_status;
            8
        } else {
            // No requested event class supported -> NEA = 1, 4-byte header only.
            buf[0..2].copy_from_slice(&0u16.to_be_bytes());
            buf[2] = 0x80; // NEA = 1.
            buf[3] = CLASS_MEDIA_BIT;
            4
        };

        let len = total.min(alloc_len);
        match prdt.write(&buf[..len]) {
            Ok(_) => AtapiOutcome::Good,
            Err(PrdtError::HostBusDataError) => AtapiOutcome::HostBusDataError,
        }
    }

    fn cmd_read_disc_info(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        if !self.has_readable_media() {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
        let mut buf = [0u8; 34];
        buf[0..2].copy_from_slice(&32u16.to_be_bytes()); // Disc information length (34 - 2).
        buf[2] = 0x0e; // Complete disc (0x02) + Complete last session (0x0c).
        buf[3] = 0x01; // First track = 1.
        buf[4] = 0x01; // Number of sessions = 1.
        buf[5] = 0x01; // First track in last session = 1.
        buf[6] = 0x01; // Last track in last session = 1.
        self.write_response(prdt, &buf, alloc_len)
    }

    fn cmd_read_track_info(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        if let Some(ua) = self.check_unit_attention() {
            return ua;
        }
        let Some(ref media) = self.media else {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        };
        let sectors = media.sector_count();
        if sectors == 0 {
            return self.fail(SENSE_NOT_READY_NO_MEDIA);
        }
        let addr_type = cdb[1] & 0x03;
        let addr = u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]);
        let alloc_len = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));

        let valid = match addr_type {
            0 => u64::from(addr) < sectors,
            1 | 2 => addr == 1,
            _ => false,
        };
        if !valid {
            return self.fail(SENSE_INVALID_FIELD_IN_CDB);
        }

        let track_blocks = sectors.min(u64::from(u32::MAX)) as u32;
        let mut buf = [0u8; 36];
        buf[0..2].copy_from_slice(&34u16.to_be_bytes()); // Track information length (36 - 2).
        buf[2] = 0x01; // Logical track number = 1.
        buf[3] = 0x01; // Session number = 1.
        buf[5] = 0x04; // Track mode: uninterrupted data.
        buf[6] = 0x01; // Data mode: Mode 1.
        buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // Logical track start LBA = 0.
        buf[24..28].copy_from_slice(&track_blocks.to_be_bytes()); // Logical track size in 2048B blocks.
        self.write_response(prdt, &buf, alloc_len)
    }

    fn cmd_mechanism_status(&mut self, cdb: &[u8; 12], prdt: &mut PrdtWriter<'_>) -> AtapiOutcome {
        let alloc_len = usize::from(u16::from_be_bytes([cdb[8], cdb[9]]));
        let mut buf = [0u8; 8];
        buf[5] = 0x01; // Number of slots available = 1.
        self.write_response(prdt, &buf, alloc_len)
    }
}

// ---------------------------------------------------------------------------
// Mode Page & TOC Address Helpers
// ---------------------------------------------------------------------------

fn write_mode_page_01(dst: &mut [u8], off: usize, changeable: bool) -> usize {
    dst[off] = 0x01;
    dst[off + 1] = 0x0a;
    dst[off + 2..off + 12].fill(0);
    if !changeable {
        dst[off + 3] = 0x05; // Read retry count = 5.
    }
    12
}

fn write_mode_page_2a(dst: &mut [u8], off: usize, changeable: bool, tray_locked: bool) -> usize {
    dst[off] = 0x2a;
    dst[off + 1] = 0x1a; // 26 bytes follow (28 bytes total).
    dst[off + 2..off + 28].fill(0);
    if !changeable {
        dst[off + 2] = 0x3b; // CD-R, CD-RW, Method 2, DVD-ROM, DVD-R, DVD-RAM read.
        dst[off + 3] = 0x00; // Read-only (no write capabilities).
        dst[off + 4] = 0x71; // Audio play, composite, digital port, Mode 2 Form 1/2, multi-session.
        dst[off + 6] = 0x29 | if tray_locked { 0x02 } else { 0x00 }; // Tray | Eject | Lock [| LockState].
        dst[off + 8..off + 10].copy_from_slice(&706u16.to_be_bytes());
        dst[off + 10..off + 12].copy_from_slice(&2u16.to_be_bytes());
        dst[off + 12..off + 14].copy_from_slice(&512u16.to_be_bytes());
        dst[off + 14..off + 16].copy_from_slice(&706u16.to_be_bytes());
    }
    28
}

#[inline]
fn lba_to_msf(lba: u32) -> [u8; 4] {
    let total_frames = lba.saturating_add(150);
    let m = (total_frames / (60 * 75)).min(255) as u8;
    let s = ((total_frames / 75) % 60) as u8;
    let f = (total_frames % 75) as u8;
    [0x00, m, s, f]
}

#[inline]
fn encode_toc_addr(lba: u32, msf: bool) -> [u8; 4] {
    if msf { lba_to_msf(lba) } else { lba.to_be_bytes() }
}
