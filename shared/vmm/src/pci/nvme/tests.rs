// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared test harness and PCI/Admin/INTx/MSI-X unit tests for NVMe 1.4.

use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

use super::admin::derive_ns_uuid;
use super::regs::*;
use super::{NvmePci, NvmePciConfig};
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{GICM_DOORBELL_IPA, INTID_PCIE_INTA, MSI_INTID_BASE, RAM_BASE};
use crate::mem::GuestMemory;
use crate::pci::bus::{
    PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus, PciDevice,
};
use crate::pci::ecam::PciEcamDevice;
use crate::traits::IrqSink;
use crate::virtio::blk::{BlockBackend, BlockFlushMode, FileBlockBackend};

pub(super) const DISK_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB temp raw disk
pub(super) const MEM_SIZE: usize = 8 * 1024 * 1024; // 8 MiB guest RAM

// Guest RAM layout inside RAM_BASE..RAM_BASE+MEM_SIZE (4 KiB aligned).
pub(super) const ASQ_GPA: u64 = RAM_BASE + 0x0001_0000;
pub(super) const ACQ_GPA: u64 = RAM_BASE + 0x0002_0000;
pub(super) const IO_SQ1_GPA: u64 = RAM_BASE + 0x0003_0000;
pub(super) const IO_CQ1_GPA: u64 = RAM_BASE + 0x0004_0000;
pub(super) const IO_SQ2_GPA: u64 = RAM_BASE + 0x0005_0000;
pub(super) const IO_CQ2_GPA: u64 = RAM_BASE + 0x0006_0000;
pub(super) const IDENT_BUF_GPA: u64 = RAM_BASE + 0x0008_0000;
pub(super) const PRP_LIST1_GPA: u64 = RAM_BASE + 0x0009_0000;
pub(super) const PRP_LIST2_GPA: u64 = RAM_BASE + 0x000A_0000;
pub(super) const DSM_BUF_GPA: u64 = RAM_BASE + 0x000B_0000;
pub(super) const WR_DATA_BASE: u64 = RAM_BASE + 0x0010_0000;
pub(super) const RD_DATA_BASE: u64 = RAM_BASE + 0x0030_0000;

pub(super) struct NvmeTestHarness {
    _dir: Option<tempfile::TempDir>,
    pub(super) bus: Arc<PciBus>,
    pub(super) nvme: Arc<NvmePci>,
    pub(super) mem: Arc<GuestMemory>,
    pub(super) irq: Arc<FakeIrqSink>,
    pub(super) bdf: PciBdf,
    bar0_ipa: u64,
    bar2_ipa: u64,
    asq_tail: u16,
    acq_head: u16,
    acq_phase: u16,
    asq_size: u16,
    acq_size: u16,
    next_cid: u16,
}

impl NvmeTestHarness {
    pub(super) fn new(max_io_queues: u16) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let disk_path = dir.path().join("nvme-test.raw");
        let file = std::fs::File::create(&disk_path).unwrap();
        file.set_len(DISK_SIZE).unwrap();
        drop(file);

        let backend = Arc::new(
            FileBlockBackend::open(
                &disk_path,
                "GH-TEST-001".to_string(),
                BlockFlushMode::Barrier,
                false,
                false,
            )
            .unwrap(),
        );
        Self::with_backend_and_dir(max_io_queues, backend, Some(dir))
    }

    pub(super) fn with_backend(max_io_queues: u16, backend: Arc<dyn BlockBackend>) -> Self {
        Self::with_backend_and_dir(max_io_queues, backend, None)
    }

    fn with_backend_and_dir(
        max_io_queues: u16,
        backend: Arc<dyn BlockBackend>,
        dir: Option<tempfile::TempDir>,
    ) -> Self {
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, MEM_SIZE).unwrap());
        let irq = Arc::new(FakeIrqSink::new());
        let bdf = PciBdf::new(0, 3, 0);
        let intx_intid = INTID_PCIE_INTA + (u32::from(bdf.dev) % 4);
        let nvme = Arc::new(NvmePci::new(
            NvmePciConfig { bdf, serial: "GH-TEST-001".to_string(), max_io_queues, intx_intid },
            backend,
            Arc::clone(&mem),
            Arc::clone(&irq) as Arc<dyn IrqSink>,
        ));

        let bus = Arc::new(PciBus::new());
        bus.add_device(Arc::clone(&nvme) as Arc<dyn PciDevice>).unwrap();
        let ecam = bus.ecam_device();
        ecam.write(
            PciEcamDevice::encode_offset(bdf, 0x04),
            2,
            u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
        );
        let bar0_ipa = bus.mapped_bar_ipa(bdf, 0).expect("BAR 0 mapped");
        let bar2_ipa = bus.mapped_bar_ipa(bdf, 2).expect("BAR 2 mapped");

        Self {
            _dir: dir,
            bus,
            nvme,
            mem,
            irq,
            bdf,
            bar0_ipa,
            bar2_ipa,
            asq_tail: 0,
            acq_head: 0,
            acq_phase: 1,
            asq_size: 32,
            acq_size: 32,
            next_cid: 1,
        }
    }

    pub(super) fn reg_read(&self, off: u64, size: usize) -> u64 {
        self.bus.mmio_read(self.bar0_ipa + off, size)
    }

    pub(super) fn reg_write(&self, off: u64, size: usize, val: u64) {
        self.bus.mmio_write(self.bar0_ipa + off, size, val);
    }

    fn bar2_write(&self, off: u64, size: usize, val: u64) {
        self.bus.mmio_write(self.bar2_ipa + off, size, val);
    }

    pub(super) fn enable_controller(&mut self, mps: u32) {
        self.asq_tail = 0;
        self.acq_head = 0;
        self.acq_phase = 1;
        let aqa = (u32::from(self.acq_size - 1) << 16) | u32::from(self.asq_size - 1);
        self.reg_write(REG_AQA, 4, u64::from(aqa));
        // Exercise split 32-bit writes on ASQ and 64-bit write on ACQ.
        self.reg_write(REG_ASQ, 4, ASQ_GPA & 0xffff_ffff);
        self.reg_write(REG_ASQ_HI, 4, ASQ_GPA >> 32);
        self.reg_write(REG_ACQ, 8, ACQ_GPA);

        let cc = CC_EN | (mps << CC_MPS_SHIFT) | (6 << CC_IOSQES_SHIFT) | (4 << CC_IOCQES_SHIFT);
        self.reg_write(REG_CC, 4, u64::from(cc));
        assert_eq!(self.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY));
    }

    pub(super) fn enable_msix(&self, vectors: &[(u16, u32)]) {
        for &(vec_idx, intid) in vectors {
            let off = u64::from(vec_idx) * 16;
            self.bar2_write(off, 8, GICM_DOORBELL_IPA);
            self.bar2_write(off + 8, 4, u64::from(intid));
            self.bar2_write(off + 12, 4, 0); // unmask
        }
        let ecam = self.bus.ecam_device();
        ecam.write(PciEcamDevice::encode_offset(self.bdf, CAP_MSIX_OFF + 2), 2, 1 << 15);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_sqe(
        &self,
        sq_gpa: u64,
        slot: u16,
        opcode: u8,
        cid: u16,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        dw10: u32,
        dw11: u32,
        dw12: u32,
        dw13: u32,
    ) {
        let mut raw = [0u8; 64];
        let dw0 = (u32::from(cid) << 16) | u32::from(opcode);
        raw[0..4].copy_from_slice(&dw0.to_le_bytes());
        raw[4..8].copy_from_slice(&nsid.to_le_bytes());
        raw[24..32].copy_from_slice(&prp1.to_le_bytes());
        raw[32..40].copy_from_slice(&prp2.to_le_bytes());
        raw[40..44].copy_from_slice(&dw10.to_le_bytes());
        raw[44..48].copy_from_slice(&dw11.to_le_bytes());
        raw[48..52].copy_from_slice(&dw12.to_le_bytes());
        raw[52..56].copy_from_slice(&dw13.to_le_bytes());
        self.mem.write_bytes(sq_gpa + u64::from(slot) * 64, &raw).unwrap();
    }

    fn reap_admin_cqe(&mut self) -> (u16, u32, u16) {
        let mut head = self.acq_head;
        let mut phase = self.acq_phase;
        let res = self.reap_cqe(ACQ_GPA, 0, &mut head, &mut phase, self.acq_size);
        self.acq_head = head;
        self.acq_phase = phase;
        self.reg_write(REG_DOORBELL_BASE + 4, 4, u64::from(self.acq_head));
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_admin(
        &mut self,
        opcode: u8,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        dw10: u32,
        dw11: u32,
        dw12: u32,
        dw13: u32,
    ) -> (u32, u16) {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1);
        let slot = self.asq_tail;
        self.write_sqe(ASQ_GPA, slot, opcode, cid, nsid, prp1, prp2, dw10, dw11, dw12, dw13);
        self.asq_tail = (self.asq_tail + 1) % self.asq_size;
        self.reg_write(REG_DOORBELL_BASE, 4, u64::from(self.asq_tail));

        let (cqe_cid, dw0, status) = self.reap_admin_cqe();
        assert_eq!(cqe_cid, cid);
        (dw0, status)
    }

    pub(super) fn reap_cqe(
        &self,
        cq_gpa: u64,
        cqid: u16,
        head: &mut u16,
        phase: &mut u16,
        size: u16,
    ) -> (u16, u32, u16) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let entry_gpa = cq_gpa + u64::from(*head) * 16;
        loop {
            fence(Ordering::Acquire);
            let dw3 = self.mem.read_u32_le(entry_gpa + 12).unwrap();
            let status_phase = (dw3 >> 16) as u16;
            if (status_phase & 1) == *phase {
                let dw0 = self.mem.read_u32_le(entry_gpa).unwrap();
                let cid = (dw3 & 0xffff) as u16;
                let status = status_phase >> 1;
                *head += 1;
                if *head >= size {
                    *head = 0;
                    *phase ^= 1;
                }
                if cqid > 0 {
                    let db_off = REG_DOORBELL_BASE + 4 * (2 * u64::from(cqid) + 1);
                    self.reg_write(db_off, 4, u64::from(*head));
                }
                return (cid, dw0, status);
            }
            assert!(Instant::now() < deadline, "timed out waiting for CQE on CQ {cqid}");
            thread::sleep(Duration::from_micros(50));
        }
    }
}

#[test]
fn pci_config_caps_register_access_reset_and_shutdown() {
    let mut h = NvmeTestHarness::new(4);
    let ecam = h.bus.ecam_device();

    // Verify PCI identity & class code.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x00), 4), 0x0010_1b36);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x08), 4), 0x0108_0202);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x2c), 4), 0x1100_1af4);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x3c), 2), 0x0100); // Pin=1, Line=0

    // Walk capability chain: 0x40 (PM 0x01) -> 0x50 (PCIe 0x10) -> 0x90 (MSI-X 0x11) -> 0x00.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x34), 1), 0x40);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x40), 2), 0x5001);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x50), 2), 0x9010);
    // Root Complex Integrated Endpoint (type 0x9, cap v2) on bus 0 (required by Windows pci.sys).
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x52), 2), u64::from(PCI_EXP_FLAGS_V2_RC_END));
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x90), 2), 0x0011);
    // MSI-X table size = 15 (16 vectors), BAR 2 offset 0, PBA BAR 2 offset 0x2000.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x92), 2), 15);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x94), 4), 0x0000_0002);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x98), 4), 0x0000_2002);

    // Verify 64-bit and split 32-bit reads of CAP and VS.
    let cap64 = h.reg_read(REG_CAP, 8);
    let cap_lo = h.reg_read(REG_CAP, 4);
    let cap_hi = h.reg_read(REG_CAP + 4, 4);
    assert_eq!(cap64, (cap_hi << 32) | cap_lo);
    assert_eq!(cap64, NVME_CAP_VALUE);
    assert_eq!(h.reg_read(REG_VS, 4), u64::from(NVME_SPEC_VER_1_4));

    // Verify INTMS / INTMC W1S and W1C behavior.
    h.reg_write(REG_INTMS, 4, 0x5);
    assert_eq!(h.reg_read(REG_INTMS, 4), 0x5);
    assert_eq!(h.reg_read(REG_INTMC, 4), 0x5);
    h.reg_write(REG_INTMC, 4, 0x1);
    assert_eq!(h.reg_read(REG_INTMS, 4), 0x4);
    h.reg_write(REG_INTMC, 4, 0x4);
    assert_eq!(h.reg_read(REG_INTMS, 4), 0);

    // Enable controller, check CSTS.RDY = 1, test split ASQ readback.
    h.enable_controller(0);
    assert_eq!(h.reg_read(REG_ASQ, 8), ASQ_GPA);
    assert_eq!(h.reg_read(REG_ASQ, 4), ASQ_GPA & 0xffff_ffff);
    assert_eq!(h.reg_read(REG_ASQ_HI, 4), ASQ_GPA >> 32);
    assert_eq!(h.reg_read(REG_ACQ, 8), ACQ_GPA);

    // Shutdown notification (CC.SHN = 1) flushes and sets CSTS.SHST = 2.
    let cc_shn = h.reg_read(REG_CC, 4) | (1 << CC_SHN_SHIFT);
    h.reg_write(REG_CC, 4, cc_shn);
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_COMPLETE));

    // Controller reset (CC.EN 1 -> 0) clears CSTS.RDY while preserving ASQ/ACQ/AQA.
    h.reg_write(REG_CC, 4, 0);
    assert_eq!(h.reg_read(REG_CSTS, 4), 0);
    assert_eq!(h.reg_read(REG_ASQ, 8), ASQ_GPA);
    assert_eq!(h.reg_read(REG_ACQ, 8), ACQ_GPA);

    // Re-enable works cleanly after controller reset.
    h.enable_controller(0);
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY));
    h.nvme.sync(crate::storage::held_disk::SOON).unwrap();
    h.nvme.shutdown();
}

#[test]
fn admin_identify_features_log_aer_and_intx_vs_msix_delivery() {
    let mut h = NvmeTestHarness::new(4);
    let expected_spi = INTID_PCIE_INTA + (u32::from(h.bdf.dev) % 4);
    h.enable_controller(0);

    // 1. Admin IDENTIFY Controller (CNS = 0x01) under legacy INTx!
    let (_, st) = h.submit_admin(ADM_IDENTIFY, 0, IDENT_BUF_GPA, 0, u32::from(CNS_IDENTIFY_CTRL), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    // Verify legacy INTx asserted on CQE post and deasserted when Admin CQ head caught up.
    assert_eq!(
        h.irq.take_events(),
        vec![
            IrqEvent::Spi { intid: expected_spi, level: true },
            IrqEvent::Spi { intid: expected_spi, level: false },
        ]
    );

    let mut id_ctrl = [0u8; 4096];
    h.mem.read_bytes(IDENT_BUF_GPA, &mut id_ctrl).unwrap();
    assert_eq!(u16::from_le_bytes(id_ctrl[0..2].try_into().unwrap()), PCI_VENDOR_REDHAT);
    assert_eq!(u16::from_le_bytes(id_ctrl[2..4].try_into().unwrap()), PCI_SUBSYS_VENDOR_VIRTIO);
    assert_eq!(&id_ctrl[4..15], b"GH-TEST-001");
    assert_eq!(&id_ctrl[24..39], b"Guesthouse NVMe");
    assert_eq!(&id_ctrl[64..72], b"1.4.0   ");
    assert_eq!(id_ctrl[77], NVME_MDTS);
    assert_eq!(u32::from_le_bytes(id_ctrl[80..84].try_into().unwrap()), NVME_SPEC_VER_1_4);
    assert_eq!(id_ctrl[512], 0x66);
    assert_eq!(id_ctrl[513], 0x44);
    assert_eq!(u32::from_le_bytes(id_ctrl[516..520].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(id_ctrl[520..522].try_into().unwrap()), (1 << 2) | (1 << 3));
    assert_eq!(id_ctrl[525], 1);
    assert!(id_ctrl[768..].starts_with(b"nqn.2026-12.com.guesthouse:GH-TEST-001\0"));

    // 2. Verify INTMS masking suppresses legacy INTx until INTMC clears it.
    h.reg_write(REG_INTMS, 4, 1);
    let (_, st) = h.submit_admin(ADM_IDENTIFY, 1, IDENT_BUF_GPA, 0, u32::from(CNS_IDENTIFY_NS), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert!(h.irq.take_events().is_empty());
    h.reg_write(REG_INTMC, 4, 1);

    let mut id_ns = [0u8; 4096];
    h.mem.read_bytes(IDENT_BUF_GPA, &mut id_ns).unwrap();
    let expected_sectors = DISK_SIZE / NVME_SECTOR_SIZE;
    assert_eq!(u64::from_le_bytes(id_ns[0..8].try_into().unwrap()), expected_sectors);
    assert_eq!(u64::from_le_bytes(id_ns[8..16].try_into().unwrap()), expected_sectors);
    assert_eq!(u64::from_le_bytes(id_ns[16..24].try_into().unwrap()), expected_sectors);
    assert_eq!(u32::from_le_bytes(id_ns[128..132].try_into().unwrap()), 9 << 16);

    // Invalid NSID returns NVME_INVALID_NSID | NVME_DNR.
    let (_, st) = h.submit_admin(ADM_IDENTIFY, 2, IDENT_BUF_GPA, 0, u32::from(CNS_IDENTIFY_NS), 0, 0, 0);
    assert_eq!(st, NVME_INVALID_NSID | NVME_DNR);
    let _ = h.irq.take_events();

    // 3. Active NS list (CNS = 0x02) & NS Identification Descriptors (CNS = 0x03).
    let (_, st) = h.submit_admin(ADM_IDENTIFY, 0, IDENT_BUF_GPA, 0, u32::from(CNS_ACTIVE_NS_LIST), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(h.mem.read_u32_le(IDENT_BUF_GPA), Some(1));
    assert_eq!(h.mem.read_u32_le(IDENT_BUF_GPA + 4), Some(0));

    let (_, st) = h.submit_admin(ADM_IDENTIFY, 1, IDENT_BUF_GPA, 0, u32::from(CNS_NS_DESCR_LIST), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let mut descr = [0u8; 24];
    h.mem.read_bytes(IDENT_BUF_GPA, &mut descr).unwrap();
    assert_eq!(descr[0], 0x03); // UUID type
    assert_eq!(descr[1], 16);
    assert_eq!(&descr[4..20], &derive_ns_uuid("GH-TEST-001"));
    let _ = h.irq.take_events();

    // 4. SET_FEATURES / GET_FEATURES (Number of Queues + VWC + Async Event Config).
    let (dw0, st) =
        h.submit_admin(ADM_SET_FEATURES, 0, 0, 0, u32::from(FID_NUMBER_OF_QUEUES), (7 << 16) | 7, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(dw0, (3 << 16) | 3); // 4 queues -> 0-based 3

    let (dw0, st) = h.submit_admin(ADM_GET_FEATURES, 0, 0, 0, u32::from(FID_NUMBER_OF_QUEUES), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(dw0, (3 << 16) | 3);

    let (dw0, st) = h.submit_admin(ADM_GET_FEATURES, 0, 0, 0, u32::from(FID_VOLATILE_WRITE_CACHE), 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(dw0, 1);

    // 5. GET_LOG_PAGE for Error (0x01), SMART (0x02), FW Slot (0x03).
    for lid in [LID_ERROR_INFO, LID_SMART_HEALTH, LID_FW_SLOT_INFO] {
        let dw10 = u32::from(lid) | ((128 - 1) << 16); // 512 bytes = 128 dwords
        let (_, st) = h.submit_admin(ADM_GET_LOG_PAGE, NVME_NSID_BROADCAST, IDENT_BUF_GPA, 0, dw10, 0, 0, 0);
        assert_eq!(st, NVME_SUCCESS);
    }

    // 6. ASYNC_EVENT_REQUEST must stay parked without completing until aborted (or >4 exceeds AERL).
    let _ = h.irq.take_events();
    let aer_cid = h.next_cid;
    h.next_cid += 1;
    let slot = h.asq_tail;
    h.write_sqe(ASQ_GPA, slot, ADM_ASYNC_EVENT_REQ, aer_cid, 0, 0, 0, 0, 0, 0, 0);
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));
    // No CQE posted and no IRQ fired!
    assert!(h.irq.take_events().is_empty());
    let dw3 = h.mem.read_u32_le(ACQ_GPA + u64::from(h.acq_head) * 16 + 12).unwrap();
    assert_ne!((dw3 >> 16) as u16 & 1, h.acq_phase);

    // Switch to MSI-X and verify vector 0 delivers Admin completions lock-free!
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1), (2, MSI_INTID_BASE + 2)]);
    let _ = h.irq.take_events();

    // Create I/O CQ 1 (vector 1) and I/O SQ 1.
    let dw10 = 1u32 | (63u32 << 16); // qid=1, 64 entries
    let dw11 = 0x3u32 | (1u32 << 16); // PC=1, IEN=1, IV=1
    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, dw10, dw11, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(
        h.irq.take_events(),
        vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]
    );

    let dw11_sq = 0x1u32 | (1u32 << 16); // PC=1, CQID=1
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, dw10, dw11_sq, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let _ = h.irq.take_events();

    // Issue a FLUSH on SQ 1 and verify MSI-X vector 1 (MSI_INTID_BASE + 1) fires!
    h.write_sqe(IO_SQ1_GPA, 0, IO_FLUSH, 0x42, 1, 0, 0, 0, 0, 0, 0);
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 1); // SQ1 tail = 1
    let mut cq1_head = 0u16;
    let mut cq1_phase = 1u16;
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 64);
    assert_eq!(cid, 0x42);
    assert_eq!(st, NVME_SUCCESS);
    // The worker posts the entry first and interrupts after it.
    let posted = Instant::now();
    let mut events = h.irq.take_events();
    while events.is_empty() && posted.elapsed() < Duration::from_secs(5) {
        std::thread::yield_now();
        events = h.irq.take_events();
    }
    assert_eq!(events, vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 1 }]);

    // Cleanly delete SQ 1 then CQ 1 (deleting CQ 1 while SQ 1 exists must fail).
    let (_, st) = h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0);
    assert_eq!(st, NVME_INVALID_QUEUE_DEL | NVME_DNR);
    let (_, st) = h.submit_admin(ADM_DELETE_IO_SQ, 0, 0, 0, 1, 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    h.nvme.shutdown();
}

#[test]
fn intx_command_disable_unmask_reassert_and_aer_abort_limit() {
    let mut h = NvmeTestHarness::new(4);
    let expected_spi = INTID_PCIE_INTA + (u32::from(h.bdf.dev) % 4);
    let ecam = h.bus.ecam_device();
    h.enable_controller(0);

    // Disable INTx via PCI_COMMAND_INTX_DISABLE before posting a completion.
    ecam.write(
        PciEcamDevice::encode_offset(h.bdf, 0x04),
        2,
        u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE),
    );

    // Post IDENTIFY without ringing Admin CQ head yet!
    let cid = h.next_cid;
    h.next_cid += 1;
    h.write_sqe(
        ASQ_GPA,
        h.asq_tail,
        ADM_IDENTIFY,
        cid,
        0,
        IDENT_BUF_GPA,
        0,
        u32::from(CNS_IDENTIFY_CTRL),
        0,
        0,
        0,
    );
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));

    // INTx is suppressed by PCI_COMMAND_INTX_DISABLE, yet PCI Status Interrupt Status bit is set!
    assert!(h.irq.take_events().is_empty());
    let pci_status = ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x06), 2) as u16;
    assert_ne!(pci_status & PCI_STATUS_INTERRUPT, 0);

    // Clearing PCI_COMMAND_INTX_DISABLE immediately asserts INTx because Admin CQ has pending CQE!
    ecam.write(
        PciEcamDevice::encode_offset(h.bdf, 0x04),
        2,
        u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
    );
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: expected_spi, level: true }]);

    // Reap Admin CQ entry -> deasserts INTx and clears PCI Status Interrupt Status!
    h.acq_head += 1;
    h.reg_write(REG_DOORBELL_BASE + 4, 4, u64::from(h.acq_head));
    assert_eq!(h.irq.take_events(), vec![IrqEvent::Spi { intid: expected_spi, level: false }]);
    let pci_status = ecam.read(PciEcamDevice::encode_offset(h.bdf, 0x06), 2) as u16;
    assert_eq!(pci_status & PCI_STATUS_INTERRUPT, 0);

    // Submit 4 AERs (all parked), then 5th AER must immediately fail with AER_LIMIT_EXCEEDED!
    let first_aer_cid = h.next_cid;
    for _ in 0..4 {
        let aer_cid = h.next_cid;
        h.next_cid += 1;
        h.write_sqe(ASQ_GPA, h.asq_tail, ADM_ASYNC_EVENT_REQ, aer_cid, 0, 0, 0, 0, 0, 0, 0);
        h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    }
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));
    assert!(h.irq.take_events().is_empty());

    let (_, st) = h.submit_admin(ADM_ASYNC_EVENT_REQ, 0, 0, 0, 0, 0, 0, 0);
    assert_eq!(st, NVME_AER_LIMIT_EXCEEDED | NVME_DNR);

    // ABORT the first parked AER -> emits aborted AER CQE + ABORT CQE (DW0 = 0)!
    let abort_cid = h.next_cid;
    h.next_cid += 1;
    let dw10 = u32::from(first_aer_cid) << 16; // sqid = 0, cid = first_aer_cid
    h.write_sqe(ASQ_GPA, h.asq_tail, ADM_ABORT, abort_cid, 0, 0, 0, dw10, 0, 0, 0);
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));

    let (c1, _, st1) = h.reap_admin_cqe();
    let (c2, dw0_2, st2) = h.reap_admin_cqe();
    assert_eq!((c1, st1), (first_aer_cid, NVME_CMD_ABORT_REQ));
    assert_eq!((c2, dw0_2, st2), (abort_cid, 0, NVME_SUCCESS));

    // ABORT of an unknown CID returns SUCCESS with DW0 = 1 (not aborted).
    let (dw0, st) = h.submit_admin(ADM_ABORT, 0, 0, 0, 0x9999u32 << 16, 0, 0, 0);
    assert_eq!((dw0, st), (1, NVME_SUCCESS));

    h.nvme.shutdown();
}

#[test]
fn t_pci_1_nvme_io_queue_create_delete_cycles_reclaim_snapshots_and_queues() {
    use std::sync::atomic::AtomicBool;

    let mut h = NvmeTestHarness::new(4);
    h.enable_controller(0);
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1)]);

    // 1,000 sequential I/O queue create/delete cycles: every deleted queue's `Arc::strong_count`
    // must immediately return to 1 (no leaked `DoorbellSnapshot` holding `CompletionQueue`/`SqWake`).
    for cycle in 0..1_000u32 {
        let (_, st) =
            h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, 1 | (15 << 16), 0x3 | (1 << 16), 0, 0);
        assert_eq!(st, NVME_SUCCESS, "cycle {cycle}: create CQ failed");
        let (_, st) =
            h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (15 << 16), 0x1 | (1 << 16), 0, 0);
        assert_eq!(st, NVME_SUCCESS, "cycle {cycle}: create SQ failed");

        let (cq, wake) = h.nvme.test_queue_refs(1);
        let cq = cq.expect("CQ 1 must exist");
        let wake = wake.expect("SQ 1 wake must exist");
        assert!(Arc::strong_count(&cq) >= 3);
        assert!(Arc::strong_count(&wake) >= 3);

        let (_, st) = h.submit_admin(ADM_DELETE_IO_SQ, 0, 0, 0, 1, 0, 0, 0);
        assert_eq!(st, NVME_SUCCESS, "cycle {cycle}: delete SQ failed");
        assert_eq!(
            Arc::strong_count(&wake),
            1,
            "cycle {cycle}: deleted SqWake leaked outside test reference"
        );
        drop(wake);

        let (_, st) = h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0);
        assert_eq!(st, NVME_SUCCESS, "cycle {cycle}: delete CQ failed");
        assert_eq!(
            Arc::strong_count(&cq),
            1,
            "cycle {cycle}: deleted CompletionQueue leaked outside test reference"
        );
        drop(cq);

        assert_eq!(h.nvme.live_doorbell_snapshots(), 1);
    }

    // Exercise concurrent I/O CQ doorbell reader racing against queue create/delete cycles.
    let stop_reader = Arc::new(AtomicBool::new(false));
    let bus_r = Arc::clone(&h.bus);
    let bar0_ipa = h.bar0_ipa;
    let stop_r = Arc::clone(&stop_reader);
    let reader = thread::spawn(move || {
        let cq1_db = bar0_ipa + REG_DOORBELL_BASE + 12;
        while !stop_r.load(Ordering::Relaxed) {
            bus_r.mmio_write(cq1_db, 4, 0);
        }
    });

    let mut last_refs = None;
    for _ in 0..100 {
        let (_, st) =
            h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, 1 | (15 << 16), 0x3 | (1 << 16), 0, 0);
        assert_eq!(st, NVME_SUCCESS);
        let (_, st) =
            h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (15 << 16), 0x1 | (1 << 16), 0, 0);
        assert_eq!(st, NVME_SUCCESS);
        let (cq, wake) = h.nvme.test_queue_refs(1);
        let (_, st) = h.submit_admin(ADM_DELETE_IO_SQ, 0, 0, 0, 1, 0, 0, 0);
        assert_eq!(st, NVME_SUCCESS);
        let (_, st) = h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0);
        assert_eq!(st, NVME_SUCCESS);
        last_refs = Some((cq.unwrap(), wake.unwrap()));
    }

    stop_reader.store(true, Ordering::Relaxed);
    reader.join().unwrap();

    let (last_cq, last_wake) = last_refs.unwrap();
    assert_eq!(Arc::strong_count(&last_wake), 1);
    assert_eq!(Arc::strong_count(&last_cq), 1);
    assert_eq!(h.nvme.live_doorbell_snapshots(), 1);

    h.nvme.shutdown();
}

#[test]
fn sec_vmm_22_adm_abort_waits_for_two_acq_slots_without_dropping_cqe() {
    let mut h = NvmeTestHarness::new(4);
    // Tiny ACQ of 4 entries (max 3 unconsumed CQEs) so 2 pending CQEs leave exactly 1 free slot.
    h.asq_size = 16;
    h.acq_size = 4;
    h.enable_controller(0);

    // 1. Park 1 AER (consumes 0 ACQ slots).
    let aer_cid = h.next_cid;
    h.next_cid += 1;
    h.write_sqe(ASQ_GPA, h.asq_tail, ADM_ASYNC_EVENT_REQ, aer_cid, 0, 0, 0, 0, 0, 0, 0);
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));

    // 2. Post 2 GET_FEATURES commands without reaping ACQ -> 2 CQEs occupy ACQ (1 free slot left).
    let gf1_cid = h.next_cid;
    h.next_cid += 1;
    h.write_sqe(
        ASQ_GPA,
        h.asq_tail,
        ADM_GET_FEATURES,
        gf1_cid,
        0,
        0,
        0,
        u32::from(FID_VOLATILE_WRITE_CACHE),
        0,
        0,
        0,
    );
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;

    let gf2_cid = h.next_cid;
    h.next_cid += 1;
    h.write_sqe(
        ASQ_GPA,
        h.asq_tail,
        ADM_GET_FEATURES,
        gf2_cid,
        0,
        0,
        0,
        u32::from(FID_VOLATILE_WRITE_CACHE),
        0,
        0,
        0,
    );
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;

    // 3. Queue ADM_ABORT for the parked AER while only 1 free ACQ slot remains.
    let abort_cid = h.next_cid;
    h.next_cid += 1;
    let dw10 = u32::from(aer_cid) << 16;
    h.write_sqe(ASQ_GPA, h.asq_tail, ADM_ABORT, abort_cid, 0, 0, 0, dw10, 0, 0, 0);
    h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));

    // Slot 2 of ACQ must still have phase != 1 (ADM_ABORT paused waiting for a 2nd free slot).
    let slot2_dw3 = h.mem.read_u32_le(ACQ_GPA + 2 * 16 + 12).unwrap();
    assert_ne!(((slot2_dw3 >> 16) as u16) & 1, h.acq_phase);

    // 4. Reap 1st GET_FEATURES CQE and ring ACQ head doorbell -> 2 free slots open -> ADM_ABORT runs!
    let (c1, dw1, st1) = h.reap_admin_cqe();
    assert_eq!((c1, dw1, st1), (gf1_cid, 1, NVME_SUCCESS));

    // Reap 2nd GET_FEATURES CQE, then BOTH the aborted AER CQE and ADM_ABORT primary CQE.
    let (c2, dw2, st2) = h.reap_admin_cqe();
    assert_eq!((c2, dw2, st2), (gf2_cid, 1, NVME_SUCCESS));
    let (c3, _, st3) = h.reap_admin_cqe();
    assert_eq!((c3, st3), (aer_cid, NVME_CMD_ABORT_REQ));
    let (c4, dw4, st4) = h.reap_admin_cqe();
    assert_eq!((c4, dw4, st4), (abort_cid, 0, NVME_SUCCESS));

    h.nvme.shutdown();
}

#[test]
fn sec_vmm_22_get_log_page_sparse_streaming_and_admin_burst_over_sync_budget() {
    let mut h = NvmeTestHarness::new(4);
    h.asq_size = 128;
    h.acq_size = 128;
    h.enable_controller(0);

    // 1. Large 256 KiB GET_LOG_PAGE (LID_SMART_HEALTH) with LPO = 0 streams SMART + zero tail
    // directly into guest PRPs without allocating a 256 KiB host staging buffer.
    let total_len = 256 * 1024usize;
    let num_pages = total_len / 4096;
    h.mem.write_bytes(RD_DATA_BASE, &vec![0xeeu8; total_len]).unwrap();
    for p in 1..num_pages {
        h.mem.write_u64_le(PRP_LIST1_GPA + ((p - 1) as u64) * 8, RD_DATA_BASE + (p as u64) * 4096).unwrap();
    }
    let numd = (total_len / 4) as u32 - 1;
    let dw10 = u32::from(LID_SMART_HEALTH) | ((numd & 0xffff) << 16);
    let dw11 = numd >> 16;
    let (_, st) =
        h.submit_admin(ADM_GET_LOG_PAGE, NVME_NSID_BROADCAST, RD_DATA_BASE, PRP_LIST1_GPA, dw10, dw11, 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let mut head_bytes = [0u8; 512];
    h.mem.read_bytes(RD_DATA_BASE, &mut head_bytes).unwrap();
    assert_eq!(u16::from_le_bytes(head_bytes[1..3].try_into().unwrap()), NVME_TEMP_DEFAULT_K);
    assert_eq!(head_bytes[3], 100);
    let mut tail_page = [0u8; 4096];
    h.mem.read_bytes(RD_DATA_BASE + (total_len - 4096) as u64, &mut tail_page).unwrap();
    assert!(tail_page.iter().all(|&b| b == 0), "trailing pages beyond 512B SMART log must be zeroed");

    // 2. Submit 96 Admin commands in a single doorbell (> ADMIN_SYNC_BUDGET = 32), exercising
    // deferred completion via the lazy `nvme-admin` worker thread.
    let mut expected_cids = Vec::with_capacity(96);
    for _ in 0..96 {
        let cid = h.next_cid;
        h.next_cid = h.next_cid.wrapping_add(1);
        expected_cids.push(cid);
        h.write_sqe(
            ASQ_GPA,
            h.asq_tail,
            ADM_GET_FEATURES,
            cid,
            0,
            0,
            0,
            u32::from(FID_VOLATILE_WRITE_CACHE),
            0,
            0,
            0,
        );
        h.asq_tail = (h.asq_tail + 1) % h.asq_size;
    }
    h.reg_write(REG_DOORBELL_BASE, 4, u64::from(h.asq_tail));

    for expected_cid in expected_cids {
        let (cid, dw0, st) = h.reap_admin_cqe();
        assert_eq!((cid, dw0, st), (expected_cid, 1, NVME_SUCCESS));
    }

    // Verify controller reset cleanly stops & joins the lazy admin worker and allows re-enable.
    h.reg_write(REG_CC, 4, 0);
    assert_eq!(h.reg_read(REG_CSTS, 4), 0);
    h.enable_controller(0);
    let (dw0, st) = h.submit_admin(ADM_GET_FEATURES, 0, 0, 0, u32::from(FID_VOLATILE_WRITE_CACHE), 0, 0, 0);
    assert_eq!((dw0, st), (1, NVME_SUCCESS));

    h.nvme.shutdown();
}

#[test]
fn nvme_msix_carries_pci_requester_devid() {
    use crate::error::VmmError;
    use crate::traits::{IrqChip, MsiMessage};
    use std::sync::Mutex;

    struct MsiRecorder(Mutex<Vec<MsiMessage>>);
    impl IrqChip for MsiRecorder {
        fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), VmmError> {
            Ok(())
        }
        fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
            self.0.lock().unwrap().push(msg);
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("nvme-devid.raw");
    std::fs::write(&img, vec![0u8; 64 * 1024]).unwrap();
    let backend = Arc::new(
        FileBlockBackend::open(&img, "devid-test".into(), BlockFlushMode::None, false, false).unwrap(),
    );
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 64 * 1024).unwrap());
    let rec = Arc::new(MsiRecorder(Mutex::new(Vec::new())));
    let bdf = PciBdf::new(0, 7, 2);
    let nvme = NvmePci::new(
        NvmePciConfig {
            bdf,
            intx_intid: INTID_PCIE_INTA,
            max_io_queues: 1,
            serial: "devid-test".to_string(),
        },
        backend,
        mem,
        rec.clone(),
    );
    nvme.core.msix.table_write(0, 8, GICM_DOORBELL_IPA, rec.as_ref());
    nvme.core.msix.table_write(8, 4, u64::from(MSI_INTID_BASE), rec.as_ref());
    nvme.core.msix.table_write(12, 4, 0, rec.as_ref());
    nvme.core.msix.cap_write(2, 2, 1 << 15, rec.as_ref());
    assert!(nvme.core.msix.raise(0, rec.as_ref()));

    let msgs = rec.0.lock().unwrap().clone();
    assert_eq!(msgs, vec![MsiMessage::new(bdf.requester_id(), GICM_DOORBELL_IPA, MSI_INTID_BASE)]);
    assert_ne!(msgs[0].devid, 0);
    nvme.shutdown();
}

#[test]
fn no_two_disks_have_the_same_subsystem_and_the_first_keeps_its_name() {
    let names = ["win0", "extra1", "extra2", "gh-a", "gh-b"].map(super::admin::subsystem_nqn);
    let expected = ["nvme-0", "extra1", "extra2", "gh-a", "gh-b"];
    assert_eq!(names, expected.map(|name| format!("nqn.2026-12.com.guesthouse:{name}")));
}
