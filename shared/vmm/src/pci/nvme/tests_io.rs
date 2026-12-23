// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! I/O path, PRP chaining, multi-queue, 16 KiB page, read-only, and CQ backpressure tests for NVMe 1.4.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use super::io::{IoScratch, execute_io_cmd};
use super::regs::*;
use super::tests::*;
use super::{NvmePci, NvmePciConfig};
use crate::gic::FakeIrqSink;
use crate::layout::{MSI_INTID_BASE, RAM_BASE};
use crate::mem::GuestMemory;
use crate::virtio::blk::{BlockBackend, BlockFlushMode, FileBlockBackend};

#[test]
fn chained_prp_list_64k_and_256k_write_read_roundtrip_and_counters() {
    let mut h = NvmeTestHarness::new(4);
    h.enable_controller(0); // 4 KiB pages
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1)]);

    // Create I/O CQ 1 and I/O SQ 1 (64 entries).
    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, 1 | (63 << 16), 0x3 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (63 << 16), 0x1 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let mut sq1_tail = 0u16;
    let mut cq1_head = 0u16;
    let mut cq1_phase = 1u16;

    // 1) 64 KiB (16 x 4 KiB pages) write + read using a single PRP list starting at an offset!
    let len_64k = 64 * 1024usize;
    let pat_64k: Vec<u8> = (0..len_64k).map(|i| ((i.wrapping_mul(37) ^ (i >> 8)) & 0xff) as u8).collect();
    // Place pages in non-contiguous reverse order to prove scatter-gather PRP walking!
    let mut wr_pages_64k = Vec::with_capacity(16);
    let mut rd_pages_64k = Vec::with_capacity(16);
    for p in 0..16u64 {
        let wr_gpa = WR_DATA_BASE + (15 - p) * 4096;
        let rd_gpa = RD_DATA_BASE + (15 - p) * 4096;
        h.mem.write_bytes(wr_gpa, &pat_64k[(p as usize) * 4096..(p as usize + 1) * 4096]).unwrap();
        wr_pages_64k.push(wr_gpa);
        rd_pages_64k.push(rd_gpa);
    }

    // Write PRP2 list starting at offset 0x0FF0 (last 2 slots of PRP_LIST1_GPA!) so it MUST chain
    // into PRP_LIST2_GPA after 1 entry — exercises chained PRP list even on 64 KiB!
    let prp2_offset_start = PRP_LIST1_GPA + 4096 - 16;
    h.mem.write_u64_le(prp2_offset_start, wr_pages_64k[1]).unwrap();
    h.mem.write_u64_le(prp2_offset_start + 8, PRP_LIST2_GPA).unwrap(); // chain pointer!
    for (idx, &gpa) in wr_pages_64k[2..].iter().enumerate() {
        h.mem.write_u64_le(PRP_LIST2_GPA + (idx as u64) * 8, gpa).unwrap();
    }

    let nlb_64k = (len_64k / 512) as u32 - 1;
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_WRITE, 101, 1, wr_pages_64k[0], prp2_offset_start, 0, 0, nlb_64k, 0);
    sq1_tail = (sq1_tail + 1) % 64;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 64);
    assert_eq!(cid, 101);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(h.nvme.wr_bytes(), len_64k as u64);

    // Read back 64 KiB via chained PRP list.
    h.mem.write_u64_le(prp2_offset_start, rd_pages_64k[1]).unwrap();
    h.mem.write_u64_le(prp2_offset_start + 8, PRP_LIST2_GPA).unwrap();
    for (idx, &gpa) in rd_pages_64k[2..].iter().enumerate() {
        h.mem.write_u64_le(PRP_LIST2_GPA + (idx as u64) * 8, gpa).unwrap();
    }
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_READ, 102, 1, rd_pages_64k[0], prp2_offset_start, 0, 0, nlb_64k, 0);
    sq1_tail = (sq1_tail + 1) % 64;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 64);
    assert_eq!(cid, 102);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(h.nvme.rd_bytes(), len_64k as u64);

    let mut got_64k = vec![0u8; len_64k];
    for (p, &gpa) in rd_pages_64k.iter().enumerate() {
        h.mem.read_bytes(gpa, &mut got_64k[p * 4096..(p + 1) * 4096]).unwrap();
    }
    assert_eq!(got_64k, pat_64k);

    // 2) 256 KiB (64 x 4 KiB pages) write + read with unaligned PRP1 (+512 bytes) and
    // multi-hop chained PRP list!
    let len_256k = 256 * 1024usize;
    let pat_256k: Vec<u8> =
        (0..len_256k).map(|i| ((i.wrapping_mul(131) ^ (i >> 5) ^ 0x5a) & 0xff) as u8).collect();
    // 256 KiB starting at +512 into page 0 spans 65 physical 4 KiB pages:
    // page 0 (3584 bytes) + pages 1..63 (63 * 4096 bytes) + page 64 (512 bytes).
    h.mem.write_bytes(WR_DATA_BASE + 512, &pat_256k).unwrap();

    // Place first 4 entries at the end of PRP_LIST1_GPA (3 data pages + 1 chain ptr),
    // remaining 61 entries in PRP_LIST2_GPA.
    let prp2_256k = PRP_LIST1_GPA + 4096 - 32; // 4 slots left in page
    h.mem.write_u64_le(prp2_256k, WR_DATA_BASE + 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 8, WR_DATA_BASE + 2 * 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 16, WR_DATA_BASE + 3 * 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 24, PRP_LIST2_GPA).unwrap(); // chain!
    for p in 4..65u64 {
        h.mem.write_u64_le(PRP_LIST2_GPA + (p - 4) * 8, WR_DATA_BASE + p * 4096).unwrap();
    }

    let slba_256k = 256u32; // sector 256 (128 KiB offset on disk)
    let nlb_256k = (len_256k / 512) as u32 - 1;
    h.write_sqe(
        IO_SQ1_GPA,
        sq1_tail,
        IO_WRITE,
        201,
        1,
        WR_DATA_BASE + 512,
        prp2_256k,
        slba_256k,
        0,
        nlb_256k,
        0,
    );
    sq1_tail = (sq1_tail + 1) % 64;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 64);
    assert_eq!(cid, 201);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(h.nvme.wr_bytes(), (len_64k + len_256k) as u64);

    // Read back 256 KiB into RD_DATA_BASE + 512 via chained PRP list.
    h.mem.write_u64_le(prp2_256k, RD_DATA_BASE + 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 8, RD_DATA_BASE + 2 * 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 16, RD_DATA_BASE + 3 * 4096).unwrap();
    h.mem.write_u64_le(prp2_256k + 24, PRP_LIST2_GPA).unwrap();
    for p in 4..65u64 {
        h.mem.write_u64_le(PRP_LIST2_GPA + (p - 4) * 8, RD_DATA_BASE + p * 4096).unwrap();
    }

    h.write_sqe(
        IO_SQ1_GPA,
        sq1_tail,
        IO_READ,
        202,
        1,
        RD_DATA_BASE + 512,
        prp2_256k,
        slba_256k,
        0,
        nlb_256k,
        0,
    );
    sq1_tail = (sq1_tail + 1) % 64;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 64);
    assert_eq!(cid, 202);
    assert_eq!(st, NVME_SUCCESS);
    assert_eq!(h.nvme.rd_bytes(), (len_64k + len_256k) as u64);

    let mut got_256k = vec![0u8; len_256k];
    h.mem.read_bytes(RD_DATA_BASE + 512, &mut got_256k).unwrap();
    assert_eq!(got_256k, pat_256k);

    h.nvme.shutdown();
}

#[test]
fn flush_write_zeroes_dsm_trim_multiqueue_phase_wrap_and_clean_reset() {
    let mut h = NvmeTestHarness::new(4);
    h.enable_controller(0);
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1), (2, MSI_INTID_BASE + 2)]);

    // Create TWO I/O queue pairs (Q1 size 4 to exercise CQ phase bit wrap, Q2 size 16).
    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, 1 | (3 << 16), 0x3 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (3 << 16), 0x1 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ2_GPA, 0, 2 | (15 << 16), 0x3 | (2 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ2_GPA, 0, 2 | (15 << 16), 0x1 | (2 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let mut sq1_tail = 0u16;
    let mut cq1_head = 0u16;
    let mut cq1_phase = 1u16;
    let mut sq2_tail = 0u16;
    let mut cq2_head = 0u16;
    let mut cq2_phase = 1u16;

    // Fill 16 KiB (32 sectors) on disk at LBA 0 with 0xAB.
    let filled = vec![0xabu8; 16 * 1024];
    h.mem.write_bytes(WR_DATA_BASE, &filled).unwrap();
    let prp2 = PRP_LIST1_GPA;
    for p in 1..4u64 {
        h.mem.write_u64_le(prp2 + (p - 1) * 8, WR_DATA_BASE + p * 4096).unwrap();
    }
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_WRITE, 1, 1, WR_DATA_BASE, prp2, 0, 0, 31, 0);
    sq1_tail = (sq1_tail + 1) % 4;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 4).2, NVME_SUCCESS);

    // FLUSH on Q1.
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_FLUSH, 2, 1, 0, 0, 0, 0, 0, 0);
    sq1_tail = (sq1_tail + 1) % 4;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 4).2, NVME_SUCCESS);

    // WRITE_ZEROES on Q1 with DEAC bit set for sectors 0..8 (4 KiB).
    let dw12_wz = 7u32 | (1u32 << 25); // 8 sectors + DEAC
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_WRITE_ZEROES, 3, 1, 0, 0, 0, 0, dw12_wz, 0);
    sq1_tail = (sq1_tail + 1) % 4;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 4).2, NVME_SUCCESS);

    // DATASET_MANAGEMENT Deallocate (TRIM) on Q2 for sectors 8..16 (4 KiB aligned APFS block).
    let mut dsm = [0u8; 16];
    dsm[0..4].copy_from_slice(&0u32.to_le_bytes()); // cattr
    dsm[4..8].copy_from_slice(&8u32.to_le_bytes()); // nlb = 8 sectors (4 KiB)
    dsm[8..16].copy_from_slice(&8u64.to_le_bytes()); // slba = 8
    h.mem.write_bytes(DSM_BUF_GPA, &dsm).unwrap();
    h.write_sqe(IO_SQ2_GPA, sq2_tail, IO_DATASET_MANAGEMENT, 4, 1, DSM_BUF_GPA, 0, 0, 1 << 2, 0, 0);
    sq2_tail = (sq2_tail + 1) % 16;
    h.reg_write(REG_DOORBELL_BASE + 16, 4, u64::from(sq2_tail));
    assert_eq!(h.reap_cqe(IO_CQ2_GPA, 2, &mut cq2_head, &mut cq2_phase, 16).2, NVME_SUCCESS);

    // Read back all 16 KiB on Q1 (this also wraps CQ1 past entry 3 -> phase flips 1 -> 0!).
    for p in 1..4u64 {
        h.mem.write_u64_le(prp2 + (p - 1) * 8, RD_DATA_BASE + p * 4096).unwrap();
    }
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_READ, 5, 1, RD_DATA_BASE, prp2, 0, 0, 31, 0);
    sq1_tail = (sq1_tail + 1) % 4;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 4).2, NVME_SUCCESS);
    // Verify phase flipped to 0 after 4 completions on size-4 CQ1!
    assert_eq!(cq1_head, 0);
    assert_eq!(cq1_phase, 0);

    // One more FLUSH on Q1 to confirm phase=0 completions work properly!
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_FLUSH, 6, 1, 0, 0, 0, 0, 0, 0);
    sq1_tail = (sq1_tail + 1) % 4;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    let (cid, _, st) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 4);
    assert_eq!(cid, 6);
    assert_eq!(st, NVME_SUCCESS);

    let mut got = vec![0u8; 16 * 1024];
    h.mem.read_bytes(RD_DATA_BASE, &mut got).unwrap();
    // Sectors 0..8 (0..4096) zeroed by WRITE_ZEROES.
    assert!(got[0..4096].iter().all(|&b| b == 0));
    // Sectors 8..16 (4096..8192) punched by DSM Deallocate (APFS F_PUNCHHOLE / Linux fallocate).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(got[4096..8192].iter().all(|&b| b == 0));
    // Sectors 16..32 (8192..16384) remain untouched 0xAB.
    assert!(got[8192..16384].iter().all(|&b| b == 0xab));

    // Delete Q1 cleanly via Admin commands, leave Q2 running to verify CC.EN reset joins Q2!
    let (_, st) = h.submit_admin(ADM_DELETE_IO_SQ, 0, 0, 0, 1, 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    // Controller reset (CC.EN 1 -> 0) stops & joins Q2 worker thread with no leaks.
    h.reg_write(REG_CC, 4, 0);
    assert_eq!(h.reg_read(REG_CSTS, 4), 0);

    // PCI bus reset_all completes cleanly.
    h.bus.reset_all();
}

#[test]
fn page_size_16k_mps2_and_error_handling_bounds_prp_and_readonly() {
    // 1) Test CC.MPS = 2 (16 KiB pages, matching ARM64 16K kernels) with 48 KiB PRP transfer.
    let mut h = NvmeTestHarness::new(2);
    h.enable_controller(2); // 16 KiB controller pages!
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1)]);

    // IO_CQ1_GPA (0x4004_0000) and IO_SQ1_GPA (0x4003_0000) are 64 KiB aligned -> valid 16K pages.
    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, 1 | (15 << 16), 0x3 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (15 << 16), 0x1 | (1 << 16), 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let mut sq1_tail = 0u16;
    let mut cq1_head = 0u16;
    let mut cq1_phase = 1u16;

    // 48 KiB = 3 x 16 KiB pages (PRP1 = page 0, PRP2 = PRP list of 2 x 16 KiB entries!).
    let len_48k = 48 * 1024usize;
    let pat: Vec<u8> = (0..len_48k).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
    h.mem.write_bytes(WR_DATA_BASE, &pat).unwrap();
    h.mem.write_u64_le(PRP_LIST1_GPA, WR_DATA_BASE + 16384).unwrap();
    h.mem.write_u64_le(PRP_LIST1_GPA + 8, WR_DATA_BASE + 32768).unwrap();

    let nlb_48k = (len_48k / 512) as u32 - 1;
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_WRITE, 1, 1, WR_DATA_BASE, PRP_LIST1_GPA, 0, 0, nlb_48k, 0);
    sq1_tail = (sq1_tail + 1) % 16;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 16).2, NVME_SUCCESS);

    h.mem.write_u64_le(PRP_LIST1_GPA, RD_DATA_BASE + 16384).unwrap();
    h.mem.write_u64_le(PRP_LIST1_GPA + 8, RD_DATA_BASE + 32768).unwrap();
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_READ, 2, 1, RD_DATA_BASE, PRP_LIST1_GPA, 0, 0, nlb_48k, 0);
    sq1_tail = (sq1_tail + 1) % 16;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 16).2, NVME_SUCCESS);

    let mut got = vec![0u8; len_48k];
    h.mem.read_bytes(RD_DATA_BASE, &mut got).unwrap();
    assert_eq!(got, pat);

    // Out-of-bounds LBA -> NVME_LBA_RANGE | NVME_DNR.
    let total_sectors = (DISK_SIZE / NVME_SECTOR_SIZE) as u32;
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_READ, 3, 1, RD_DATA_BASE, 0, total_sectors, 0, 0, 0);
    sq1_tail = (sq1_tail + 1) % 16;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 16).2, NVME_LBA_RANGE | NVME_DNR);

    // Misaligned PRP2 for direct 2-page transfer -> NVME_INVALID_PRP_OFFSET | NVME_DNR.
    let nlb_32k = (32 * 1024 / 512) as u32 - 1;
    h.write_sqe(IO_SQ1_GPA, sq1_tail, IO_READ, 4, 1, RD_DATA_BASE, RD_DATA_BASE + 4096, 0, 0, nlb_32k, 0);
    sq1_tail = (sq1_tail + 1) % 16;
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq1_tail));
    assert_eq!(
        h.reap_cqe(IO_CQ1_GPA, 1, &mut cq1_head, &mut cq1_phase, 16).2,
        NVME_INVALID_PRP_OFFSET | NVME_DNR
    );

    h.nvme.shutdown();

    // 2) Read-only backend exposes NSATTR bit 0 and rejects writes with NVME_WRITE_TO_RO.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let ro_path = dir.path().join("ro.raw");
    std::fs::File::create(&ro_path).unwrap().set_len(64 * 1024).unwrap();
    let ro_backend = Arc::new(
        FileBlockBackend::open(&ro_path, "RO-1".to_string(), BlockFlushMode::None, false, true).unwrap(),
    );
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, MEM_SIZE).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let nvme = NvmePci::new(NvmePciConfig::default(), ro_backend, Arc::clone(&mem), irq);
    let id_ns = nvme.build_identify_namespace();
    assert_eq!(id_ns[99] & 1, 1);

    let write_cmd = NvmeCmd {
        opcode: IO_WRITE,
        cid: 1,
        nsid: 1,
        prp1: WR_DATA_BASE,
        prp2: 0,
        dw10: 0,
        dw11: 0,
        dw12: 0,
        dw13: 0,
    };
    let rd_cnt = AtomicU64::new(0);
    let wr_cnt = AtomicU64::new(0);
    let mut scratch = IoScratch::new();
    assert_eq!(
        execute_io_cmd(&write_cmd, 4096, nvme.core.backend.as_ref(), &mem, &rd_cnt, &wr_cnt, &mut scratch).1,
        NVME_WRITE_TO_RO | NVME_DNR
    );
}

#[test]
fn lock_free_io_cq_head_update_wakes_blocked_worker_without_lost_wakeups() {
    // Use a tiny CQ (4 slots -> max 3 unconsumed CQEs) and a larger SQ (32 slots) under MSI-X
    // so the I/O worker repeatedly hits CQ-full backpressure and relies on Dekker `SeqCst`
    // handoff in `update_head_io` to wake up without deadlocking.
    let mut h = NvmeTestHarness::new(4);
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1)]);
    h.enable_controller(0); // 4 KiB pages

    // Create I/O CQ 1 with 4 entries (qsize = 3) and I/O SQ 1 with 32 entries (qsize = 31).
    let (_, st) = h.submit_admin(ADM_CREATE_IO_CQ, 0, IO_CQ1_GPA, 0, (3 << 16) | 1, (1 << 16) | 0b11, 0, 0);
    assert_eq!(st, NVME_SUCCESS);
    let (_, st) = h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, (31 << 16) | 1, (1 << 16) | 1, 0, 0);
    assert_eq!(st, NVME_SUCCESS);

    let mut sq_tail = 0u16;
    let mut cq_head = 0u16;
    let mut cq_phase = 1u16;

    // Submit 8 waves of 16 4-KiB writes (= 128 commands total, > 40x CQ capacity), verifying
    // every wave forces repeated CQ-full blocking and wakes cleanly via lock-free doorbells.
    for wave in 0..8u32 {
        for i in 0..16u32 {
            let lba = (wave * 16 + i) * 8;
            let buf = WR_DATA_BASE + u64::from(i) * 4096;
            let byte = ((wave * 16 + i) & 0xff) as u8;
            h.mem.write_bytes(buf, &vec![byte; 4096]).unwrap();
            let cid = (wave * 16 + i + 1) as u16;
            h.write_sqe(IO_SQ1_GPA, sq_tail, IO_WRITE, cid, 1, buf, 0, lba, 0, 7, 0);
            sq_tail = (sq_tail + 1) % 32;
        }
        // Ring SQ1 tail doorbell once for all 16 commands -> overflows 3-slot CQ immediately.
        h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq_tail));

        // Parallel pool workers may complete commands within a wave in any NVMe-valid order;
        // verify all 16 unique CIDs in the wave complete exactly once with NVME_SUCCESS.
        let mut seen = [false; 16];
        for _ in 0..16u32 {
            let (cid, _, status) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq_head, &mut cq_phase, 4);
            assert_eq!(status, NVME_SUCCESS);
            let base = (wave * 16 + 1) as u16;
            let idx = usize::from(cid.checked_sub(base).expect("CID in current wave"));
            assert!(idx < 16 && !seen[idx], "duplicate or out-of-range CID {cid} in wave {wave}");
            seen[idx] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }

    // Spot-check the first and last written blocks via IO_READ to confirm scratch reuse integrity.
    for &idx in &[0u32, 63, 127] {
        let lba = idx * 8;
        let cid = 900 + idx as u16;
        h.write_sqe(IO_SQ1_GPA, sq_tail, IO_READ, cid, 1, RD_DATA_BASE, 0, lba, 0, 7, 0);
        sq_tail = (sq_tail + 1) % 32;
        h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from(sq_tail));
        let (got_cid, _, status) = h.reap_cqe(IO_CQ1_GPA, 1, &mut cq_head, &mut cq_phase, 4);
        assert_eq!(got_cid, cid);
        assert_eq!(status, NVME_SUCCESS);
        let mut got = [0u8; 4096];
        h.mem.read_bytes(RD_DATA_BASE, &mut got).unwrap();
        assert!(got.iter().all(|&b| b == (idx & 0xff) as u8));
    }

    h.nvme.shutdown();
}

/// An image that says it has 4096-byte sectors, as a host drive may.
struct LargeSectors(FileBlockBackend);

impl BlockBackend for LargeSectors {
    fn capacity_bytes(&self) -> u64 {
        self.0.capacity_bytes()
    }
    fn logical_block_size(&self) -> u32 {
        4096
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        self.0.writeback()
    }
    fn read_only(&self) -> bool {
        self.0.read_only()
    }
    fn serial(&self) -> &str {
        self.0.serial()
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> std::io::Result<()> {
        // SAFETY: the caller's promise is passed on.
        unsafe { self.0.readv(offset, slices) }
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> std::io::Result<()> {
        // SAFETY: the caller's promise is passed on.
        unsafe { self.0.writev(offset, slices) }
    }
    fn flush(&self) -> std::io::Result<()> {
        self.0.flush()
    }
    fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
        self.0.discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> std::io::Result<()> {
        self.0.write_zeroes(offset, len, unmap)
    }
}

#[test]
fn a_drive_with_4096_byte_sectors_is_addressed_in_them() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("4k.raw");
    std::fs::File::create(&path).unwrap().set_len(DISK_SIZE).unwrap();
    let file = FileBlockBackend::open(&path, "4K-1".to_string(), BlockFlushMode::None, false, false).unwrap();
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, MEM_SIZE).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let nvme = NvmePci::new(NvmePciConfig::default(), Arc::new(LargeSectors(file)), Arc::clone(&mem), irq);

    let ns = nvme.build_identify_namespace();
    let blocks = DISK_SIZE / 4096;
    assert_eq!(u64::from_le_bytes(ns[0..8].try_into().unwrap()), blocks);
    assert_eq!(u128::from_le_bytes(ns[48..64].try_into().unwrap()), u128::from(DISK_SIZE));
    assert_eq!(u16::from_le_bytes(ns[64..66].try_into().unwrap()), 0, "a page is one block");
    assert_eq!(u32::from_le_bytes(ns[128..132].try_into().unwrap()), 12 << 16);

    let (reads, writes) = (AtomicU64::new(0), AtomicU64::new(0));
    let mut scratch = IoScratch::new();
    let mut run = |opcode, prp1, prp2, block: u64, count: u32| {
        let cmd = NvmeCmd {
            opcode,
            cid: 1,
            nsid: 1,
            prp1,
            prp2,
            dw10: block as u32,
            dw11: 0,
            dw12: count - 1,
            dw13: 0,
        };
        execute_io_cmd(&cmd, 4096, nvme.core.backend.as_ref(), &mem, &reads, &writes, &mut scratch).1
    };
    mem.write_bytes(WR_DATA_BASE, &[0xa5; 8192]).unwrap();
    assert_eq!(run(IO_WRITE, WR_DATA_BASE, WR_DATA_BASE + 4096, 3, 2), NVME_SUCCESS);
    assert_eq!(run(IO_READ, RD_DATA_BASE, 0, blocks - 1, 1), NVME_SUCCESS);
    assert_eq!(run(IO_READ, RD_DATA_BASE, 0, blocks, 1), NVME_LBA_RANGE | NVME_DNR);
    assert_eq!(run(IO_WRITE_ZEROES, 0, 0, 4, 1), NVME_SUCCESS);
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes[..3 * 4096].iter().all(|byte| *byte == 0));
    assert!(bytes[3 * 4096..4 * 4096].iter().all(|byte| *byte == 0xa5));
    assert!(bytes[4 * 4096..].iter().all(|byte| *byte == 0));
}
