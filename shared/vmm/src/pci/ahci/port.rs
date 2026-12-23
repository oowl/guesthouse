// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-port AHCI 1.3.1 register state (`AhciPort`), COMRESET/SRST handling, and
//! Command List / Command Header / H2D FIS / PRDT execution engine.

use super::atapi::{AtapiExec, AtapiOutcome, AtapiState};
use super::disk::{self, AtaDisk};
use super::media::{CdromMedia, PrdtError, PrdtWriter};
use super::regs::*;
use super::worker::{AsyncJob, JobWork};
use crate::mem::GuestMemory;

/// Register, FIS, and ATAPI logical unit state for one implemented AHCI port.
pub(super) struct AhciPort {
    pub(super) clb: u32,
    pub(super) clbu: u32,
    pub(super) fb: u32,
    pub(super) fbu: u32,
    pub(super) is: u32,
    pub(super) ie: u32,
    pub(super) cmd: u32,
    pub(super) tfd: u32,
    pub(super) sig: u32,
    pub(super) ssts: u32,
    pub(super) sctl: u32,
    pub(super) serr: u32,
    pub(super) sact: u32,
    pub(super) ci: u32,
    pub(super) in_flight_mask: u32,
    pub(super) io_gen: u64,
    pub(super) swap_waiters: usize,
    /// A disk's command failed. The port then does nothing more until the guest has taken `ST` back, and
    /// `PxCI`, `PxTFD` and the current slot stay as they are for the guest to see which one it was.
    halted: bool,
    pub(super) srst: bool,
    pub(super) init_fis_pending: bool,
    pub(super) atapi: AtapiState,
    /// The disk on this port, in place of the drive for discs.
    pub(super) disk: Option<AtaDisk>,
}

impl AhciPort {
    pub(super) fn new(port_idx: usize, media: Option<CdromMedia>) -> Self {
        Self {
            clb: 0,
            clbu: 0,
            fb: 0,
            fbu: 0,
            is: 0,
            ie: 0,
            cmd: PXCMD_POD | PXCMD_SUD,
            tfd: PXTFD_READY,
            sig: PXSIG_ATAPI,
            ssts: PXSSTS_PRESENT_GEN3_ACTIVE,
            sctl: 0,
            serr: 0,
            sact: 0,
            ci: 0,
            in_flight_mask: 0,
            io_gen: 0,
            swap_waiters: 0,
            halted: false,
            srst: false,
            init_fis_pending: true,
            atapi: AtapiState::new(port_idx, media),
            disk: None,
        }
    }

    pub(super) fn with_disk(port_idx: usize, disk: AtaDisk) -> Self {
        Self { sig: PXSIG_ATA, disk: Some(disk), ..Self::new(port_idx, None) }
    }

    /// What tells a disk from a drive for discs, in the port's register and in a FIS.
    fn signature(&self) -> u32 {
        if self.disk.is_some() { PXSIG_ATA } else { PXSIG_ATAPI }
    }

    #[inline]
    pub(super) fn clb_gpa(&self) -> u64 {
        (u64::from(self.clbu) << 32) | u64::from(self.clb)
    }

    #[inline]
    pub(super) fn fb_gpa(&self) -> u64 {
        (u64::from(self.fbu) << 32) | u64::from(self.fb)
    }

    #[inline]
    pub(super) const fn fre_enabled(&self) -> bool {
        (self.cmd & PXCMD_FRE) != 0
    }

    #[inline]
    pub(super) const fn st_enabled(&self) -> bool {
        (self.cmd & PXCMD_ST) != 0
    }

    /// A disk with commands of the guest's that will end without the guest doing anything.
    pub(super) const fn disk_is_busy(&self) -> bool {
        self.disk.is_some() && self.ci != 0 && !self.halted
    }

    /// To call for each error a command ends with. The drive for discs goes on after one.
    pub(super) const fn halt_disk(&mut self) {
        self.halted = self.disk.is_some();
    }

    /// Takes the command in `slot` off the guest's list, unless it is what halted the port.
    pub(super) const fn end_command(&mut self, slot: u32) {
        if !self.halted {
            self.ci &= !(1 << slot);
        }
    }

    pub(super) fn write_rx_fis(&self, mem: &GuestMemory, offset: u64, fis: &[u8; 20]) {
        let fb = self.fb_gpa();
        if self.fre_enabled()
            && fb != 0
            && let Some(gpa) = fb.checked_add(offset)
        {
            let _ = mem.write_bytes(gpa, fis);
        }
    }

    pub(super) fn write_signature_fis(&mut self, mem: &GuestMemory, interrupt: bool) {
        let [count, lba0, lba1, lba2] = self.signature().to_le_bytes();
        let fis = build_d2h_fis(interrupt, ATA_STAT_DRDY | ATA_STAT_DSC, 0x01, lba0, lba1, lba2, 0x00, count);
        self.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &fis);
        self.init_fis_pending = false;
    }

    pub(super) fn reset_hba(&mut self) {
        self.clb = 0;
        self.clbu = 0;
        self.fb = 0;
        self.fbu = 0;
        self.is = 0;
        self.ie = 0;
        self.cmd = PXCMD_POD | PXCMD_SUD;
        self.tfd = PXTFD_READY;
        self.sig = self.signature();
        self.ssts = PXSSTS_PRESENT_GEN3_ACTIVE;
        self.sctl = 0;
        self.serr = 0;
        self.sact = 0;
        self.ci = 0;
        self.in_flight_mask = 0;
        self.io_gen = self.io_gen.wrapping_add(1);
        self.halted = false;
        self.srst = false;
        self.init_fis_pending = true;
        self.atapi.reset_transport();
        if let Some(disk) = &mut self.disk {
            disk.reset();
        }
    }

    pub(super) fn finish_comreset(&mut self, mem: &GuestMemory) {
        self.tfd = PXTFD_READY;
        self.sig = self.signature();
        self.ssts = PXSSTS_PRESENT_GEN3_ACTIVE;
        self.serr = 0;
        self.sact = 0;
        self.ci = 0;
        self.in_flight_mask = 0;
        self.io_gen = self.io_gen.wrapping_add(1);
        self.halted = false;
        self.srst = false;
        self.atapi.reset_transport();
        if self.fre_enabled() && self.fb_gpa() != 0 {
            self.write_signature_fis(mem, false);
        } else {
            self.init_fis_pending = true;
        }
    }

    pub(super) fn read_reg(&self, reg_off: u64) -> u32 {
        match reg_off {
            PORT_CLB => self.clb,
            PORT_CLBU => self.clbu,
            PORT_FB => self.fb,
            PORT_FBU => self.fbu,
            PORT_IS => self.is,
            PORT_IE => self.ie,
            PORT_CMD => self.cmd,
            PORT_TFD => self.tfd,
            PORT_SIG => self.sig,
            PORT_SSTS => self.ssts,
            PORT_SCTL => self.sctl,
            PORT_SERR => self.serr,
            PORT_SACT => self.sact,
            PORT_CI => self.ci,
            _ => 0,
        }
    }

    /// Returns `true` if stopping the command engine cancelled in-flight I/O (bumping `io_gen`).
    pub(super) fn write_cmd(&mut self, val: u32, mem: &GuestMemory) -> bool {
        let old_cmd = self.cmd;
        let old_st = (old_cmd & PXCMD_ST) != 0;
        let old_fre = (old_cmd & PXCMD_FRE) != 0;

        let new_st = (val & PXCMD_ST) != 0;
        let new_fre = (val & PXCMD_FRE) != 0;
        let ccs = old_cmd & PXCMD_CCS_MASK;

        let mut next = (val & PXCMD_WRITABLE_MASK) | ccs;
        if new_fre {
            next |= PXCMD_FR;
        }
        if new_st {
            next |= PXCMD_CR;
        }
        self.cmd = next;

        // CLO (Command List Override, self-clearing): clears BSY and DRQ in PxTFD.
        if (val & PXCMD_CLO) != 0 {
            self.tfd &= !u32::from(ATA_STAT_BSY | ATA_STAT_DRQ);
        }

        // Stopping command engine clears PxCI and PxSACT per AHCI 1.3.1 Section 10.1.2.
        let mut gen_bumped = false;
        if old_st && !new_st {
            self.ci = 0;
            self.sact = 0;
            self.in_flight_mask = 0;
            self.halted = false;
            self.io_gen = self.io_gen.wrapping_add(1);
            gen_bumped = true;
        }

        // Enabling FIS Receive delivers pending initial D2H signature FIS if PxFB is programmed.
        if !old_fre && new_fre && self.init_fis_pending && self.fb_gpa() != 0 {
            self.write_signature_fis(mem, false);
        }
        gen_bumped
    }

    /// Returns `true` if COMRESET completed and bumped `io_gen`.
    pub(super) fn write_sctl(&mut self, val: u32, mem: &GuestMemory) -> bool {
        let old_det = self.sctl & PXSCTL_DET_MASK;
        let new_det = val & PXSCTL_DET_MASK;
        self.sctl = val & 0x0fff;

        match new_det {
            PXSCTL_DET_COMRESET => {
                self.ssts = 0;
                false
            }
            PXSCTL_DET_DISABLE => {
                self.ssts = PXSSTS_OFFLINE;
                false
            }
            0 if old_det == PXSCTL_DET_COMRESET => {
                self.finish_comreset(mem);
                true
            }
            0 if old_det == PXSCTL_DET_DISABLE => {
                self.ssts = PXSSTS_PRESENT_GEN3_ACTIVE;
                false
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Command Header / H2D FIS / ATA & ATAPI Execution Engine
// ---------------------------------------------------------------------------

pub(super) fn write_prdbc(mem: &GuestMemory, hdr_gpa: u64, prdbc: u32) {
    if let Some(gpa) = hdr_gpa.checked_add(4) {
        let _ = mem.write_u32_le(gpa, prdbc);
    }
}

pub(super) fn fail_host_bus(port: &mut AhciPort, mem: &GuestMemory, is_bits: u32) {
    let status = ATA_STAT_DRDY | ATA_STAT_ERR;
    port.tfd = (u32::from(ATA_ERR_ABRT) << 8) | u32::from(status);
    let d2h = build_d2h_fis(true, status, ATA_ERR_ABRT, 0, 0, 0, 0, 0);
    port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
    port.is |= is_bits | PXIS_TFES | PXIS_DHRS;
    port.halt_disk();
}

/// Write PRDBC, `PxTFD`, optional PIO Setup FIS, D2H Register FIS, and `PxIS` for a completed
/// ATAPI `PACKET` command (used by both synchronous metadata CDBs and async read completions).
pub(super) fn complete_atapi_packet(
    port: &mut AhciPort,
    mem: &GuestMemory,
    hdr_gpa: u64,
    is_dma: bool,
    written: usize,
    saw_interrupt: bool,
    outcome: AtapiOutcome,
) {
    write_prdbc(mem, hdr_gpa, written as u32);
    match outcome {
        AtapiOutcome::Good => {
            port.tfd = PXTFD_READY;
            let mut is_bits = PXIS_DHRS;
            if !is_dma && written > 0 {
                let pio = build_pio_setup_fis(
                    true,
                    ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_DRQ,
                    0,
                    ATA_STAT_DRDY | ATA_STAT_DSC,
                    written.min(usize::from(u16::MAX)) as u16,
                    0x02,
                );
                port.write_rx_fis(mem, RX_FIS_PIO_SETUP_OFF, &pio);
                is_bits |= PXIS_PSS;
            }
            let d2h = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0, 0, 0, 0, 0, 0x03);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            if saw_interrupt {
                is_bits |= PXIS_DPS;
            }
            port.is |= is_bits;
        }
        AtapiOutcome::CheckCondition(sk) => {
            let status = ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_ERR;
            let error = if sk == 0 { ATA_ERR_ABRT } else { (sk & 0x0f) << 4 };
            port.tfd = (u32::from(error) << 8) | u32::from(status);
            let d2h = build_d2h_fis(true, status, error, 0, 0, 0, 0, 0x03);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS | PXIS_TFES;
        }
        AtapiOutcome::HostBusDataError => {
            fail_host_bus(port, mem, PXIS_HBDS);
        }
    }
}

/// Drain ready slots from `port.ci` in slot order until `port.ci == 0`, an error halts the port or a command
/// goes to the worker (at most one in flight per port, preserving the order of the commands).
pub(super) fn drain_port_slots(port_idx: usize, port: &mut AhciPort, mem: &GuestMemory) -> Option<AsyncJob> {
    if !port.st_enabled() || port.halted || port.in_flight_mask != 0 || port.swap_waiters > 0 || port.ci == 0
    {
        return None;
    }
    for slot in 0u32..32 {
        let bit = 1u32 << slot;
        if (port.ci & bit) == 0 {
            continue;
        }
        port.cmd = (port.cmd & !PXCMD_CCS_MASK) | ((slot << PXCMD_CCS_SHIFT) & PXCMD_CCS_MASK);
        if let Some(job) = execute_command_slot(port_idx, slot, port, mem) {
            return Some(job);
        }
        port.end_command(slot);
        if port.halted {
            break;
        }
    }
    None
}

/// Execute one AHCI command header in `slot` on `port_idx`.
///
/// Returns `Some(AsyncJob)` when a non-zero ATAPI `READ(10)` / `READ(12)` or a disk's command has been
/// validated and handed off to the AHCI worker thread (leaving `PxCI` bit `slot` set until
/// completion), or `None` when the command completed synchronously.
fn execute_command_slot(
    port_idx: usize,
    slot: u32,
    port: &mut AhciPort,
    mem: &GuestMemory,
) -> Option<AsyncJob> {
    let clb = port.clb_gpa();
    let Some(hdr_gpa) = (clb != 0).then(|| clb.checked_add(u64::from(slot) * 32)).flatten() else {
        fail_host_bus(port, mem, PXIS_HBFS);
        return None;
    };

    let mut hdr = [0u8; 16];
    if mem.read_bytes(hdr_gpa, &mut hdr).is_none() {
        fail_host_bus(port, mem, PXIS_HBFS);
        return None;
    }

    let dw0 = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let cfl = (dw0 & 0x1f) as usize;
    let prdtl = (dw0 >> 16) as u16;
    let ctba_lo = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) & !0x7f;
    let ctba_hi = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let ctba = (u64::from(ctba_hi) << 32) | u64::from(ctba_lo);

    if !(5..=16).contains(&cfl) || ctba == 0 {
        write_prdbc(mem, hdr_gpa, 0);
        fail_host_bus(port, mem, PXIS_HBFS);
        return None;
    }

    let mut cfis = [0u8; 20];
    if mem.read_bytes(ctba, &mut cfis).is_none() {
        write_prdbc(mem, hdr_gpa, 0);
        fail_host_bus(port, mem, PXIS_HBFS);
        return None;
    }

    if cfis[0] != FIS_TYPE_REG_H2D {
        write_prdbc(mem, hdr_gpa, 0);
        let status = ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_ERR;
        port.tfd = (u32::from(ATA_ERR_ABRT) << 8) | u32::from(status);
        let d2h = build_d2h_fis(true, status, ATA_ERR_ABRT, 0, 0, 0, 0, 0);
        port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
        port.is |= PXIS_DHRS | PXIS_TFES;
        port.halt_disk();
        return None;
    }

    // Device Control update (`C == 0`): handle Software Reset (`SRST`) cleanly.
    if (cfis[1] & H2D_FLAG_CMD) == 0 {
        write_prdbc(mem, hdr_gpa, 0);
        if (cfis[15] & ATA_CTL_SRST) != 0 {
            port.srst = true;
            port.tfd = PXTFD_READY;
        } else if port.srst {
            port.srst = false;
            port.sig = port.signature();
            port.tfd = PXTFD_READY;
            port.atapi.device_reset();
            port.write_signature_fis(mem, false);
        }
        return None;
    }

    // Validate PRDT bounds and descriptors before executing any ATA/ATAPI command.
    let Some(mut prdt) = PrdtWriter::parse(mem, ctba, prdtl) else {
        write_prdbc(mem, hdr_gpa, 0);
        fail_host_bus(port, mem, PXIS_HBFS);
        return None;
    };

    if port.disk.is_some() {
        let job = disk::execute(port, mem, hdr_gpa, &cfis, &mut prdt)?;
        port.in_flight_mask |= 1u32 << slot;
        let (io_gen, prdt) = (port.io_gen, prdt.into_disk_cursor());
        return Some(AsyncJob { port_idx, slot, io_gen, hdr_gpa, work: JobWork::Disk(job), prdt });
    }

    match cfis[2] {
        ATA_CMD_IDENTIFY_PACKET => {
            let id = build_identify_packet_data(port_idx);
            match prdt.write(&id) {
                Ok(written) => {
                    write_prdbc(mem, hdr_gpa, written as u32);
                    port.tfd = PXTFD_READY;
                    let pio = build_pio_setup_fis(
                        true,
                        ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_DRQ,
                        0,
                        ATA_STAT_DRDY | ATA_STAT_DSC,
                        written.min(usize::from(u16::MAX)) as u16,
                        0x02,
                    );
                    port.write_rx_fis(mem, RX_FIS_PIO_SETUP_OFF, &pio);
                    let d2h = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0, 0, 0, 0, 0, 0);
                    port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
                    port.is |= PXIS_PSS | PXIS_DHRS | if prdt.saw_interrupt() { PXIS_DPS } else { 0 };
                }
                Err(PrdtError::HostBusDataError) => {
                    write_prdbc(mem, hdr_gpa, prdt.bytes_written() as u32);
                    fail_host_bus(port, mem, PXIS_HBDS);
                }
            }
            None
        }
        ATA_CMD_IDENTIFY => {
            // Abort ATA IDENTIFY DEVICE and re-advertise ATAPI signature (`0xEB140101`).
            write_prdbc(mem, hdr_gpa, 0);
            port.sig = PXSIG_ATAPI;
            let status = ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_ERR;
            port.tfd = (u32::from(ATA_ERR_ABRT) << 8) | u32::from(status);
            let d2h = build_d2h_fis(true, status, ATA_ERR_ABRT, 0x01, 0x14, 0xeb, 0x00, 0x01);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS | PXIS_TFES;
            None
        }
        ATA_CMD_DEVICE_RESET => {
            write_prdbc(mem, hdr_gpa, 0);
            port.sig = PXSIG_ATAPI;
            port.tfd = PXTFD_READY;
            port.atapi.device_reset();
            let d2h = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0x01, 0x01, 0x14, 0xeb, 0x00, 0x01);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS;
            None
        }
        ATA_CMD_SET_FEATURES
        | ATA_CMD_STANDBY_IMMEDIATE
        | ATA_CMD_IDLE_IMMEDIATE
        | ATA_CMD_FLUSH_CACHE
        | ATA_CMD_FLUSH_CACHE_EXT => {
            write_prdbc(mem, hdr_gpa, 0);
            port.tfd = PXTFD_READY;
            let d2h = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0, 0, 0, 0, cfis[7], 0);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS;
            None
        }
        ATA_CMD_CHECK_POWER_MODE => {
            write_prdbc(mem, hdr_gpa, 0);
            port.tfd = PXTFD_READY;
            let d2h = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0, 0, 0, 0, cfis[7], 0xff);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS;
            None
        }
        ATA_CMD_PACKET => {
            let Some(acmd_gpa) = ctba.checked_add(0x40) else {
                write_prdbc(mem, hdr_gpa, 0);
                fail_host_bus(port, mem, PXIS_HBFS);
                return None;
            };
            let mut cdb = [0u8; 12];
            if mem.read_bytes(acmd_gpa, &mut cdb).is_none() {
                write_prdbc(mem, hdr_gpa, 0);
                fail_host_bus(port, mem, PXIS_HBFS);
                return None;
            }
            let is_dma = (cfis[3] & 0x01) != 0;
            match port.atapi.execute(&cdb, &mut prdt) {
                AtapiExec::Done(outcome) => {
                    complete_atapi_packet(
                        port,
                        mem,
                        hdr_gpa,
                        is_dma,
                        prdt.bytes_written(),
                        prdt.saw_interrupt(),
                        outcome,
                    );
                    None
                }
                AtapiExec::AsyncRead(prepared) => {
                    port.in_flight_mask |= 1u32 << slot;
                    port.tfd = (port.tfd & !0xff) | u32::from(ATA_STAT_BSY | ATA_STAT_DRDY);
                    Some(AsyncJob {
                        port_idx,
                        slot,
                        io_gen: port.io_gen,
                        hdr_gpa,
                        work: JobWork::Disc { read: prepared, is_dma },
                        prdt: prdt.into_owned(),
                    })
                }
            }
        }
        _ => {
            write_prdbc(mem, hdr_gpa, 0);
            let status = ATA_STAT_DRDY | ATA_STAT_DSC | ATA_STAT_ERR;
            port.tfd = (u32::from(ATA_ERR_ABRT) << 8) | u32::from(status);
            let d2h = build_d2h_fis(true, status, ATA_ERR_ABRT, 0, 0, 0, cfis[7], 0);
            port.write_rx_fis(mem, RX_FIS_D2H_REG_OFF, &d2h);
            port.is |= PXIS_DHRS | PXIS_TFES;
            None
        }
    }
}
