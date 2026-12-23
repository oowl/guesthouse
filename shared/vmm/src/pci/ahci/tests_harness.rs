// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared guest-memory test harness for AHCI unit tests (`tests.rs` and `tests_atapi.rs`).

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::regs::*;
use super::{AhciConfig, AhciPci};
use crate::gic::FakeIrqSink;
use crate::layout::{INTID_PCIE_INTA, RAM_BASE};
use crate::mem::GuestMemory;
use crate::pci::bus::{PciBdf, PciDevice};
use crate::storage::BlockBackend;
use crate::traits::IrqSink;

pub(super) const TEST_RAM_SIZE: usize = 8 * 1024 * 1024;
pub(super) const CLB_BASE_P0: u64 = RAM_BASE + 0x01_0000;
pub(super) const FB_BASE_P0: u64 = RAM_BASE + 0x02_0000;
pub(super) const CT_BASE_P0: u64 = RAM_BASE + 0x03_0000;
pub(super) const DATA_BASE_P0: u64 = RAM_BASE + 0x10_0000;

pub(super) const CLB_BASE_P1: u64 = RAM_BASE + 0x04_0000;
pub(super) const FB_BASE_P1: u64 = RAM_BASE + 0x05_0000;
pub(super) const CT_BASE_P1: u64 = RAM_BASE + 0x06_0000;
pub(super) const DATA_BASE_P1: u64 = RAM_BASE + 0x50_0000;

pub(super) struct AhciHarness {
    pub(super) ahci: Arc<AhciPci>,
    pub(super) mem: Arc<GuestMemory>,
    pub(super) irq: Arc<FakeIrqSink>,
    pub(super) _dir: TempDir,
}

pub(super) fn write_pattern_iso(dir: &TempDir, name: &str, size: usize, seed: u8) -> PathBuf {
    let path = dir.path().join(name);
    let mut data = vec![0u8; size];
    for (i, b) in data.iter_mut().enumerate() {
        *b = seed.wrapping_add((i % 251) as u8).wrapping_add(((i / 2048) & 0xff) as u8);
    }
    let mut f = File::create(&path).expect("create iso");
    f.write_all(&data).expect("write iso");
    f.sync_all().expect("sync iso");
    path
}

impl AhciHarness {
    pub(super) fn new(port_specs: &[Option<(&str, usize, u8)>]) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let mut ports = Vec::with_capacity(port_specs.len());
        for spec in port_specs {
            match spec {
                Some((name, size, seed)) => ports.push(Some(write_pattern_iso(&dir, name, *size, *seed))),
                None => ports.push(None),
            }
        }
        let mem = Arc::new(GuestMemory::new(TEST_RAM_SIZE).expect("guest ram"));
        let irq = Arc::new(FakeIrqSink::new());
        let cfg = AhciConfig { bdf: PciBdf::new(0, 3, 0), intx_intid: INTID_PCIE_INTA + 3, ports };
        let ahci = Arc::new(
            AhciPci::new(cfg, Arc::clone(&mem), Arc::clone(&irq) as Arc<dyn IrqSink>).expect("ahci new"),
        );
        Self { ahci, mem, irq, _dir: dir }
    }

    pub(super) fn with_disk(backend: Arc<dyn BlockBackend>) -> Self {
        let mem = Arc::new(GuestMemory::new(TEST_RAM_SIZE).expect("guest ram"));
        let irq = Arc::new(FakeIrqSink::new());
        let bdf = PciBdf::new(0, 2, 0);
        let ahci = AhciPci::with_disk(bdf, INTID_PCIE_INTA + 2, backend, Arc::clone(&mem), irq.clone());
        Self { ahci: Arc::new(ahci.expect("disk")), mem, irq, _dir: TempDir::new().expect("tempdir") }
    }

    pub(super) fn read32(&self, off: u64) -> u32 {
        self.ahci.bar_read(AHCI_ABAR_INDEX, off, 4) as u32
    }

    pub(super) fn write32(&self, off: u64, val: u32) {
        self.ahci.bar_write(AHCI_ABAR_INDEX, off, 4, u64::from(val));
    }

    pub(super) fn port_off(port: usize, reg: u64) -> u64 {
        PORT_REGS_BASE + (port as u64) * PORT_REGS_STRIDE + reg
    }

    pub(super) fn clb_for(port: usize) -> u64 {
        if port == 0 { CLB_BASE_P0 } else { CLB_BASE_P1 }
    }

    pub(super) fn fb_for(port: usize) -> u64 {
        if port == 0 { FB_BASE_P0 } else { FB_BASE_P1 }
    }

    pub(super) fn ct_for(port: usize) -> u64 {
        if port == 0 { CT_BASE_P0 } else { CT_BASE_P1 }
    }

    pub(super) fn data_for(port: usize) -> u64 {
        if port == 0 { DATA_BASE_P0 } else { DATA_BASE_P1 }
    }

    pub(super) fn start_port(&self, port: usize, enable_irq: bool) {
        let clb = Self::clb_for(port);
        let fb = Self::fb_for(port);
        self.write32(Self::port_off(port, PORT_CLB), clb as u32);
        self.write32(Self::port_off(port, PORT_CLBU), (clb >> 32) as u32);
        self.write32(Self::port_off(port, PORT_FB), fb as u32);
        self.write32(Self::port_off(port, PORT_FBU), (fb >> 32) as u32);
        self.write32(Self::port_off(port, PORT_IS), u32::MAX);
        self.write32(REG_IS, 1u32 << port);
        if enable_irq {
            self.write32(
                Self::port_off(port, PORT_IE),
                PXIS_DHRS | PXIS_PSS | PXIS_DPS | PXIS_PRCS | PXIS_TFES | PXIS_HBFS | PXIS_HBDS,
            );
            self.write32(REG_GHC, GHC_AE | GHC_IE);
        }
        self.write32(
            Self::port_off(port, PORT_CMD),
            PXCMD_POD | PXCMD_SUD | PXCMD_FRE | PXCMD_ATAPI | PXCMD_ST,
        );
    }

    /// Program slot `slot` on `port` in guest RAM without ringing `PxCI`.
    pub(super) fn stage_cmd_slot(
        &self,
        port: usize,
        slot: u32,
        cfis: &[u8; 20],
        cdb: Option<&[u8; 12]>,
        prds: &[(u64, usize, bool)],
    ) -> u64 {
        let clb = Self::clb_for(port);
        let ct = Self::ct_for(port) + u64::from(slot) * 0x200;
        let hdr_gpa = clb + u64::from(slot) * 32;

        // Command header (32 bytes): CFL = 5 dwords, A bit if CDB present, PRDTL = prds.len().
        let mut hdr = [0u8; 32];
        let dw0 = 5u32 | if cdb.is_some() { 1 << 5 } else { 0 } | ((prds.len() as u32) << 16);
        hdr[0..4].copy_from_slice(&dw0.to_le_bytes());
        hdr[4..8].copy_from_slice(&0xffff_ffffu32.to_le_bytes()); // Sentinel overwritten by PRDBC.
        hdr[8..12].copy_from_slice(&(ct as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&((ct >> 32) as u32).to_le_bytes());
        self.mem.write_bytes(hdr_gpa, &hdr).expect("write hdr");

        // Command FIS at ct + 0x00.
        self.mem.write_bytes(ct, cfis).expect("write cfis");
        if let Some(acmd) = cdb {
            self.mem.write_bytes(ct + 0x40, acmd).expect("write acmd");
        }
        for (i, &(dba, len, intr)) in prds.iter().enumerate() {
            assert!(len > 0 && len <= 4 * 1024 * 1024);
            let mut prd = [0u8; 16];
            prd[0..4].copy_from_slice(&(dba as u32).to_le_bytes());
            prd[4..8].copy_from_slice(&((dba >> 32) as u32).to_le_bytes());
            let dbc_i = ((len - 1) as u32) | if intr { 1 << 31 } else { 0 };
            prd[12..16].copy_from_slice(&dbc_i.to_le_bytes());
            self.mem.write_bytes(ct + 0x80 + (i as u64) * 16, &prd).expect("write prd");
        }
        hdr_gpa
    }

    /// Program slot `slot` on `port` and issue `PxCI` without waiting for async completion.
    pub(super) fn submit_cmd_nowait(
        &self,
        port: usize,
        slot: u32,
        cfis: &[u8; 20],
        cdb: Option<&[u8; 12]>,
        prds: &[(u64, usize, bool)],
    ) -> u64 {
        let hdr_gpa = self.stage_cmd_slot(port, slot, cfis, cdb, prds);
        self.write32(Self::port_off(port, PORT_IS), u32::MAX);
        self.write32(REG_IS, 1u32 << port);
        self.write32(Self::port_off(port, PORT_CI), 1u32 << slot);
        hdr_gpa
    }

    /// Takes `ST` back, as a driver does to stop the port or to go on after an error.
    pub(super) fn stop_port(&self, port: usize) {
        let cmd = self.read32(Self::port_off(port, PORT_CMD));
        self.write32(Self::port_off(port, PORT_CMD), cmd & !PXCMD_ST);
    }

    /// Waits for the command to succeed, or a drive for discs to fail it.
    pub(super) fn wait_slot_done(&self, port: usize, slot: u32) {
        self.wait_slot_ended(port, slot);
        assert_eq!(self.read32(Self::port_off(port, PORT_CI)) & (1u32 << slot), 0, "the command failed");
    }

    pub(super) fn wait_slot_ended(&self, port: usize, slot: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while (self.read32(Self::port_off(port, PORT_CI)) & (1u32 << slot)) != 0
            && (self.read32(Self::port_off(port, PORT_IS)) & PXIS_TFES) == 0
        {
            assert!(Instant::now() < deadline, "timed out waiting for AHCI port {port} slot {slot}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Program slot `slot` on `port` with an H2D FIS, optional ATAPI CDB, and PRDT descriptors,
    /// issue `PxCI`, wait for completion, and return `(px_is, px_tfd, prdbc)`. A disk's port that an error
    /// halted is started again.
    pub(super) fn submit_cmd(
        &self,
        port: usize,
        slot: u32,
        cfis: &[u8; 20],
        cdb: Option<&[u8; 12]>,
        prds: &[(u64, usize, bool)],
    ) -> (u32, u32, u32) {
        let hdr_gpa = self.submit_cmd_nowait(port, slot, cfis, cdb, prds);
        self.wait_slot_ended(port, slot);
        let px_is = self.read32(Self::port_off(port, PORT_IS));
        let px_tfd = self.read32(Self::port_off(port, PORT_TFD));
        let prdbc = self.mem.read_u32_le(hdr_gpa + 4).expect("read prdbc");
        if self.read32(Self::port_off(port, PORT_CI)) != 0 {
            self.stop_port(port);
            let cmd = self.read32(Self::port_off(port, PORT_CMD));
            self.write32(Self::port_off(port, PORT_CMD), cmd | PXCMD_ST);
        }
        (px_is, px_tfd, prdbc)
    }

    pub(super) fn issue_atapi(
        &self,
        port: usize,
        cdb: [u8; 12],
        buf_len: usize,
        dma: bool,
    ) -> (u32, u32, u32, Vec<u8>) {
        let mut cfis = [0u8; 20];
        cfis[0] = FIS_TYPE_REG_H2D;
        cfis[1] = H2D_FLAG_CMD;
        cfis[2] = ATA_CMD_PACKET;
        cfis[3] = u8::from(dma);
        let data_gpa = Self::data_for(port);
        let prds = if buf_len > 0 { vec![(data_gpa, buf_len, false)] } else { vec![] };
        let (px_is, px_tfd, prdbc) = self.submit_cmd(port, 0, &cfis, Some(&cdb), &prds);
        let mut out = vec![0u8; prdbc as usize];
        if !out.is_empty() {
            self.mem.read_bytes(data_gpa, &mut out).expect("read data");
        }
        (px_is, px_tfd, prdbc, out)
    }

    pub(super) fn request_sense(&self, port: usize) -> (u8, u8, u8) {
        let mut cdb = [0u8; 12];
        cdb[0] = 0x03;
        cdb[4] = 18;
        let (px_is, px_tfd, prdbc, data) = self.issue_atapi(port, cdb, 18, true);
        assert_eq!(px_is & PXIS_TFES, 0);
        assert_eq!(px_tfd, PXTFD_READY);
        assert_eq!(prdbc, 18);
        assert_eq!(data[0], 0x70);
        assert_eq!(data[7], 10);
        (data[2] & 0x0f, data[12], data[13])
    }
}
