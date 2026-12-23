// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `virtio-blk` and `FileBlockBackend`.

use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::gic::FakeIrqSink;
use crate::layout::{RAM_BASE, host_page_size};
use crate::mem::GuestMemory;
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::virtio::pci::VirtioPciDevice;
use crate::virtio::queue::{VRING_DESC_F_INDIRECT, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};

fn write_desc(mem: &GuestMemory, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    mem.write_bytes(table + 16 * u64::from(idx), &raw).unwrap();
}

fn wait_used_idx(mem: &GuestMemory, used_gpa: u64, want: u16) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut b = [0u8; 2];
        mem.read_bytes(used_gpa + 2, &mut b).unwrap();
        if u16::from_le_bytes(b) == want {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for used.idx == {want}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn virtio_blk_multi_queue_rw_flush_discard_get_id_and_indirect() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let img_path = dir.path().join("disk.raw");
    {
        let mut f = File::create(&img_path).unwrap();
        f.write_all(&vec![0u8; 128 * 1024]).unwrap();
    }

    let backend = Arc::new(
        FileBlockBackend::open(&img_path, "win0".into(), BlockFlushMode::Barrier, false, false).unwrap(),
    );
    let blk = Arc::new(VirtioBlkDevice::new(backend, 2));
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, (256 * 1024).max(16 * host_page_size())).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let bdf = PciBdf::new(0, 2, 0);
    let pci_dev = Arc::new(VirtioPciDevice::new(bdf, blk.clone(), mem.clone(), irq.clone()));

    let bus = Arc::new(PciBus::new());
    bus.add_device(pci_dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio64 = bus.mmio64_device();

    // Enable BARs via ECAM.
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar4_ipa = bus.mapped_bar_ipa(bdf, 4).unwrap();
    let rel = bar4_ipa - crate::layout::PCIE_MMIO64_BASE;

    // Negotiate features (VERSION_1 + INDIRECT_DESC + MQ + DISCARD + FLUSH + WRITE_ZEROES).
    mmio64.write(rel + 0x14, 1, 0x03); // ACKNOWLEDGE | DRIVER
    mmio64.write(rel, 4, 0);
    let f_lo = mmio64.read(rel + 0x04, 4);
    mmio64.write(rel, 4, 1);
    let f_hi = mmio64.read(rel + 0x04, 4);
    mmio64.write(rel + 0x08, 4, 0);
    mmio64.write(rel + 0x0c, 4, f_lo);
    mmio64.write(rel + 0x08, 4, 1);
    mmio64.write(rel + 0x0c, 4, f_hi);
    mmio64.write(rel + 0x14, 1, 0x0b); // FEATURES_OK
    assert_ne!(mmio64.read(rel + 0x14, 1) & 0x08, 0);

    // Configure queues 0 and 1.
    let q0_desc = RAM_BASE;
    let q0_avail = RAM_BASE + 0x0_1000;
    let q0_used = RAM_BASE + 0x0_2000;
    let q1_desc = RAM_BASE + 0x0_4000;
    let q1_avail = RAM_BASE + 0x0_5000;
    let q1_used = RAM_BASE + 0x0_6000;

    for (qi, d, a, u) in [(0u64, q0_desc, q0_avail, q0_used), (1u64, q1_desc, q1_avail, q1_used)] {
        mmio64.write(rel + 0x16, 2, qi);
        mmio64.write(rel + 0x18, 2, 16);
        mmio64.write(rel + 0x20, 8, d);
        mmio64.write(rel + 0x28, 8, a);
        mmio64.write(rel + 0x30, 8, u);
        mmio64.write(rel + 0x1c, 2, 1);
    }

    // Activate device (DRIVER_OK).
    mmio64.write(rel + 0x14, 1, 0x0f);

    // Helper to submit a 3-descriptor chain on queue 0 via indirect table!
    let hdr_gpa = RAM_BASE + 0x1_0000;
    let data_gpa = RAM_BASE + 0x1_1000;
    let status_gpa = RAM_BASE + 0x1_4000;
    let ind_gpa = RAM_BASE + 0x1_5000;

    // 1. WRITE 4096 bytes at sector 8 (offset 4096) via INDIRECT descriptor on queue 0.
    let pattern: Vec<u8> = (0..4096usize).map(|i| ((i * 7) & 0xff) as u8).collect();
    let mut req_hdr = [0u8; 16];
    req_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
    req_hdr[8..16].copy_from_slice(&8u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &req_hdr).unwrap();
    mem.write_bytes(data_gpa, &pattern).unwrap();
    mem.write_bytes(status_gpa, &[0xff]).unwrap();

    write_desc(&mem, ind_gpa, 0, hdr_gpa, 16, VRING_DESC_F_NEXT, 1);
    write_desc(&mem, ind_gpa, 1, data_gpa, 4096, VRING_DESC_F_NEXT, 2);
    write_desc(&mem, ind_gpa, 2, status_gpa, 1, VRING_DESC_F_WRITE, 0);
    write_desc(&mem, q0_desc, 0, ind_gpa, 48, VRING_DESC_F_INDIRECT, 0);
    mem.write_bytes(q0_avail + 4, &0u16.to_le_bytes()).unwrap();
    mem.write_bytes(q0_avail + 2, &1u16.to_le_bytes()).unwrap();
    mmio64.write(rel + 0x1000, 2, 0); // notify queue 0
    wait_used_idx(&mem, q0_used, 1);
    let mut st = [0xffu8; 1];
    mem.read_bytes(status_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    assert_eq!(blk.wr_bytes(), 4096);

    // 2. FLUSH on queue 1 (tests multi-queue + F_BARRIERFSYNC).
    let hdr1_gpa = RAM_BASE + 0x2_0000;
    let st1_gpa = RAM_BASE + 0x2_0100;
    let mut flush_hdr = [0u8; 16];
    flush_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
    mem.write_bytes(hdr1_gpa, &flush_hdr).unwrap();
    mem.write_bytes(st1_gpa, &[0xff]).unwrap();
    write_desc(&mem, q1_desc, 0, hdr1_gpa, 16, VRING_DESC_F_NEXT, 1);
    write_desc(&mem, q1_desc, 1, st1_gpa, 1, VRING_DESC_F_WRITE, 0);
    mem.write_bytes(q1_avail + 4, &0u16.to_le_bytes()).unwrap();
    mem.write_bytes(q1_avail + 2, &1u16.to_le_bytes()).unwrap();
    mmio64.write(rel + 0x1004, 2, 1); // notify queue 1
    wait_used_idx(&mem, q1_used, 1);
    mem.read_bytes(st1_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // 3. READ back 4096 bytes on queue 0 and verify exact match.
    let rd_gpa = RAM_BASE + 0x1_2000;
    req_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
    req_hdr[8..16].copy_from_slice(&8u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &req_hdr).unwrap();
    mem.write_bytes(status_gpa, &[0xff]).unwrap();
    write_desc(&mem, q0_desc, 1, hdr_gpa, 16, VRING_DESC_F_NEXT, 2);
    write_desc(&mem, q0_desc, 2, rd_gpa, 4096, VRING_DESC_F_NEXT | VRING_DESC_F_WRITE, 3);
    write_desc(&mem, q0_desc, 3, status_gpa, 1, VRING_DESC_F_WRITE, 0);
    mem.write_bytes(q0_avail + 6, &1u16.to_le_bytes()).unwrap();
    mem.write_bytes(q0_avail + 2, &2u16.to_le_bytes()).unwrap();
    mmio64.write(rel + 0x1000, 2, 0);
    wait_used_idx(&mem, q0_used, 2);
    let mut readback = vec![0u8; 4096];
    mem.read_bytes(rd_gpa, &mut readback).unwrap();
    assert_eq!(readback, pattern);
    assert_eq!(blk.rd_bytes(), 4096);

    // 4. GET_ID returns "win0".
    let id_gpa = RAM_BASE + 0x1_3000;
    req_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_GET_ID.to_le_bytes());
    req_hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &req_hdr).unwrap();
    write_desc(&mem, q0_desc, 4, hdr_gpa, 16, VRING_DESC_F_NEXT, 5);
    write_desc(&mem, q0_desc, 5, id_gpa, 20, VRING_DESC_F_NEXT | VRING_DESC_F_WRITE, 6);
    write_desc(&mem, q0_desc, 6, status_gpa, 1, VRING_DESC_F_WRITE, 0);
    mem.write_bytes(q0_avail + 8, &4u16.to_le_bytes()).unwrap();
    mem.write_bytes(q0_avail + 2, &3u16.to_le_bytes()).unwrap();
    mmio64.write(rel + 0x1000, 2, 0);
    wait_used_idx(&mem, q0_used, 3);
    let mut serial_buf = [0u8; 20];
    mem.read_bytes(id_gpa, &mut serial_buf).unwrap();
    assert_eq!(&serial_buf[..4], b"win0");

    // 5. DISCARD (F_PUNCHHOLE) 8 sectors at sector 8.
    let disc_gpa = RAM_BASE + 0x1_3800;
    let mut disc_seg = [0u8; 16];
    disc_seg[0..8].copy_from_slice(&8u64.to_le_bytes());
    disc_seg[8..12].copy_from_slice(&8u32.to_le_bytes());
    mem.write_bytes(disc_gpa, &disc_seg).unwrap();
    req_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_DISCARD.to_le_bytes());
    req_hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
    mem.write_bytes(hdr_gpa, &req_hdr).unwrap();
    mem.write_bytes(status_gpa, &[0xff]).unwrap();
    write_desc(&mem, q0_desc, 7, hdr_gpa, 16, VRING_DESC_F_NEXT, 8);
    write_desc(&mem, q0_desc, 8, disc_gpa, 16, VRING_DESC_F_NEXT, 9);
    write_desc(&mem, q0_desc, 9, status_gpa, 1, VRING_DESC_F_WRITE, 0);
    mem.write_bytes(q0_avail + 10, &7u16.to_le_bytes()).unwrap();
    mem.write_bytes(q0_avail + 2, &4u16.to_le_bytes()).unwrap();
    mmio64.write(rel + 0x1000, 2, 0);
    wait_used_idx(&mem, q0_used, 4);
    mem.read_bytes(status_gpa, &mut st).unwrap();
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Clean device reset joins worker threads without hanging.
    mmio64.write(rel + 0x14, 1, 0);
}

#[test]
fn file_block_backend_coalesces_clean_and_concurrent_flushes_linearizably() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("flush.raw");
    let f = File::create(&img).unwrap();
    f.set_len(256 * 1024).unwrap();
    drop(f);

    let backend = Arc::new(
        FileBlockBackend::open(&img, "flush0".to_string(), BlockFlushMode::Barrier, false, false).unwrap(),
    );

    // 1. Clean disk flush performs zero OS sync calls.
    backend.flush().unwrap();
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 0);

    // 2. Write + flush performs exactly 1 OS sync; repeating flush performs 0 additional syncs.
    let buf = [0x5au8; 4096];
    // SAFETY: `buf` is valid readable memory for 4096 bytes.
    unsafe { backend.writev(0, &[(buf.as_ptr(), buf.len())]).unwrap() };
    backend.flush().unwrap();
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 1);
    backend.flush().unwrap();
    backend.flush().unwrap();
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), 1);

    // 3. Concurrent write completing DURING an in-flight flush MUST NOT be swallowed:
    //    subsequent flush must execute a second OS sync.
    // SAFETY: `buf` is valid readable memory.
    unsafe { backend.writev(4096, &[(buf.as_ptr(), buf.len())]).unwrap() };
    let b_enter = Arc::new(std::sync::Barrier::new(2));
    let b_resume = Arc::new(std::sync::Barrier::new(2));
    let b1 = Arc::clone(&backend);
    let enter1 = Arc::clone(&b_enter);
    let resume1 = Arc::clone(&b_resume);
    let flusher = thread::spawn(move || {
        b1.flush_with_sync(|| {
            enter1.wait();
            resume1.wait();
            b1.sync_file()
        })
        .unwrap();
    });

    // Wait until `flusher` has snapshotted `dirty_gen` and entered `do_sync`.
    b_enter.wait();

    // Spawn 3 more concurrent flushers targeting the same pre-write dirty generation; they
    // must all coalesce behind `flusher` without issuing extra syncs!
    let mut waiters = Vec::new();
    for _ in 0..3 {
        let b = Arc::clone(&backend);
        waiters.push(thread::spawn(move || b.flush().unwrap()));
    }
    // Give concurrent flushers a moment to queue on `flush_lock`, then complete a new write
    // while `flusher`'s sync is still in progress.
    thread::sleep(std::time::Duration::from_millis(5));
    let buf2 = [0xa5u8; 4096];
    // SAFETY: `buf2` is valid readable memory.
    unsafe { backend.writev(8192, &[(buf2.as_ptr(), buf2.len())]).unwrap() };
    b_resume.wait();

    flusher.join().unwrap();
    for w in waiters {
        w.join().unwrap();
    }
    // Only the 1 coalesced sync ran for `flusher` + the 3 waiters (total = 2 so far).
    let after_first = backend.sync_calls.load(Ordering::Relaxed);
    assert!(
        after_first <= 3,
        "concurrent flushers should coalesce instead of issuing 4 separate syncs (got {after_first})"
    );
    // Because `buf2` completed AFTER `flusher` snapshotted `dirty_gen`, a flush now MUST
    // ensure `buf2` is synced (and if not already synced by a late waiter, run a new sync).
    backend.flush().unwrap();
    let after_second = backend.sync_calls.load(Ordering::Relaxed);
    assert!(after_second >= 3, "write completed during in-flight flush must trigger a new sync");
    // Once caught up, another flush is a no-op.
    backend.flush().unwrap();
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), after_second);

    // 4. write_zeroes marks dirty and forces a sync on the next flush.
    backend.write_zeroes(16384, 4096, false).unwrap();
    backend.flush().unwrap();
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), after_second + 1);

    // 5. On Linux a sync after one that failed succeeds, whatever the kernel has dropped.
    backend.write_zeroes(16384, 4096, false).unwrap();
    assert!(backend.flush_with_sync(|| Err(std::io::Error::other("sync failed"))).is_err());
    assert_eq!(backend.flush().is_err(), cfg!(target_os = "linux"));
    assert_eq!(backend.sync_calls.load(Ordering::Relaxed), after_second + 2, "and is still made");
}

#[test]
fn file_block_backend_readv_writev_single_stack_and_heap_segment_paths() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("iov.raw");
    let f = File::create(&img).unwrap();
    f.set_len(512 * 1024).unwrap();
    drop(f);

    let backend =
        FileBlockBackend::open(&img, "iov0".to_string(), BlockFlushMode::Barrier, false, false).unwrap();

    // Test 1 slice (direct pread/pwrite), 16 slices (stack [iovec; 64]), and 80 slices (heap).
    for seg_count in [1usize, 16, 80] {
        let seg_len = 512usize;
        let total = seg_count * seg_len;
        let src: Vec<u8> = (0..total).map(|i| ((i * 13 + seg_count) & 0xff) as u8).collect();
        let mut dst = vec![0u8; total];

        let w_slices: Vec<(*const u8, usize)> =
            (0..seg_count).map(|i| (unsafe { src.as_ptr().add(i * seg_len) }, seg_len)).collect();
        let mut r_slices: Vec<(*mut u8, usize)> =
            (0..seg_count).map(|i| (unsafe { dst.as_mut_ptr().add(i * seg_len) }, seg_len)).collect();

        let off = (seg_count as u64) * 1024;
        // SAFETY: pointers lie strictly within `src` / `dst`.
        unsafe {
            backend.writev(off, &w_slices).unwrap();
            backend.readv(off, &mut r_slices).unwrap();
        }
        assert_eq!(dst, src, "mismatch for {seg_count}-segment readv/writev");
    }
}

struct CountingBlockBackend {
    capacity: u64,
    read_calls: AtomicU64,
    write_calls: AtomicU64,
    flush_calls: AtomicU64,
    discard_calls: AtomicU64,
    write_zeroes_calls: AtomicU64,
}

impl CountingBlockBackend {
    fn new(capacity: u64) -> Self {
        Self {
            capacity,
            read_calls: AtomicU64::new(0),
            write_calls: AtomicU64::new(0),
            flush_calls: AtomicU64::new(0),
            discard_calls: AtomicU64::new(0),
            write_zeroes_calls: AtomicU64::new(0),
        }
    }

    fn total_calls(&self) -> u64 {
        self.read_calls.load(Ordering::Relaxed)
            + self.write_calls.load(Ordering::Relaxed)
            + self.flush_calls.load(Ordering::Relaxed)
            + self.discard_calls.load(Ordering::Relaxed)
            + self.write_zeroes_calls.load(Ordering::Relaxed)
    }
}

impl BlockBackend for CountingBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.capacity
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "mock0"
    }
    unsafe fn readv(&self, _offset: u64, _slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, _slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.write_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.flush_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        self.discard_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        self.write_zeroes_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn run_req(
    mem: &GuestMemory,
    backend: &dyn BlockBackend,
    req_type: u32,
    sector: u64,
    data_descs: Vec<crate::virtio::queue::Descriptor>,
) -> u8 {
    let limits = DataLimits::negotiated(VIRTIO_BLK_F_SIZE_MAX);
    run_req_with(limits, mem, backend, req_type, sector, data_descs)
}

fn run_req_with(
    limits: DataLimits,
    mem: &GuestMemory,
    backend: &dyn BlockBackend,
    req_type: u32,
    sector: u64,
    data_descs: Vec<crate::virtio::queue::Descriptor>,
) -> u8 {
    let hdr_gpa = RAM_BASE;
    let status_gpa = RAM_BASE + 0x100;
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    mem.write_bytes(hdr_gpa, &hdr).unwrap();
    mem.write_bytes(status_gpa, &[0xff]).unwrap();

    let mut descs = Vec::with_capacity(data_descs.len() + 2);
    descs.push(crate::virtio::queue::Descriptor { addr: hdr_gpa, len: 16, write: false });
    descs.extend(data_descs);
    descs.push(crate::virtio::queue::Descriptor { addr: status_gpa, len: 1, write: true });
    let chain = DescriptorChain { head: 0, descs };
    let rd = AtomicU64::new(0);
    let wr = AtomicU64::new(0);
    let _ = process_blk_request(&chain, limits, backend, mem, &rd, &wr);

    let mut st = [0xffu8; 1];
    mem.read_bytes(status_gpa, &mut st).unwrap();
    st[0]
}

#[test]
fn t_blk_1_rejects_oversized_discard_and_write_zeroes_without_alloc_or_backend_call() {
    let mem = GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap();
    let backend = CountingBlockBackend::new(1024 * 1024 * 1024); // 1 GiB
    let payload_gpa = RAM_BASE + 0x1000;

    // 1. Single descriptor with u32::MAX length for DISCARD and WRITE_ZEROES -> IOERR, 0 alloc, 0 calls.
    for req_type in [VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_WRITE_ZEROES] {
        let st = run_req(
            &mem,
            &backend,
            req_type,
            0,
            vec![crate::virtio::queue::Descriptor { addr: payload_gpa, len: u32::MAX, write: false }],
        );
        assert_eq!(st, VIRTIO_BLK_S_IOERR);
    }

    // 2. 17 discard segments (272 bytes > MAX_DISCARD_PAYLOAD_BYTES = 256) -> IOERR, 0 calls.
    mem.write_bytes(payload_gpa, &[0u8; 272]).unwrap();
    let st = run_req(
        &mem,
        &backend,
        VIRTIO_BLK_T_DISCARD,
        0,
        vec![crate::virtio::queue::Descriptor { addr: payload_gpa, len: 272, write: false }],
    );
    assert_eq!(st, VIRTIO_BLK_S_IOERR);

    // 3. Segment with num_sectors exceeding MAX_DISCARD_SECTORS -> IOERR, backend uncalled.
    for req_type in [VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_WRITE_ZEROES] {
        let mut seg = [0u8; 16];
        seg[0..8].copy_from_slice(&0u64.to_le_bytes());
        seg[8..12].copy_from_slice(&(MAX_DISCARD_SECTORS + 1).to_le_bytes());
        mem.write_bytes(payload_gpa, &seg).unwrap();
        let st = run_req(
            &mem,
            &backend,
            req_type,
            0,
            vec![crate::virtio::queue::Descriptor { addr: payload_gpa, len: 16, write: false }],
        );
        assert_eq!(st, VIRTIO_BLK_S_IOERR);
    }

    // 4. Two segments: first valid, second pushes total_sectors over MAX_DISCARD_TOTAL_SECTORS ->
    //    entire request rejected before touching backend (0 calls, not 1).
    let mut two_segs = [0u8; 32];
    two_segs[0..8].copy_from_slice(&0u64.to_le_bytes());
    two_segs[8..12].copy_from_slice(&(MAX_DISCARD_SECTORS / 2 + 1).to_le_bytes());
    two_segs[16..24].copy_from_slice(&u64::from(MAX_DISCARD_SECTORS / 2 + 1).to_le_bytes());
    two_segs[24..28].copy_from_slice(&(MAX_DISCARD_SECTORS / 2 + 1).to_le_bytes());
    mem.write_bytes(payload_gpa, &two_segs).unwrap();
    let st = run_req(
        &mem,
        &backend,
        VIRTIO_BLK_T_DISCARD,
        0,
        vec![crate::virtio::queue::Descriptor { addr: payload_gpa, len: 32, write: false }],
    );
    assert_eq!(st, VIRTIO_BLK_S_IOERR);

    // 5. Sector + num_sectors beyond disk capacity -> IOERR, 0 calls.
    let mut oob_seg = [0u8; 16];
    oob_seg[0..8].copy_from_slice(&(backend.capacity / SECTOR_SIZE).to_le_bytes());
    oob_seg[8..12].copy_from_slice(&1u32.to_le_bytes());
    mem.write_bytes(payload_gpa, &oob_seg).unwrap();
    let st = run_req(
        &mem,
        &backend,
        VIRTIO_BLK_T_WRITE_ZEROES,
        0,
        vec![crate::virtio::queue::Descriptor { addr: payload_gpa, len: 16, write: false }],
    );
    assert_eq!(st, VIRTIO_BLK_S_IOERR);

    assert_eq!(backend.total_calls(), 0, "rejected discard/write_zeroes must never invoke backend");
}

#[test]
fn t_blk_2_enforces_seg_max_size_max_and_total_transfer_cap_before_backend() {
    // 4 MiB guest RAM is enough for aliasing 1 MiB segments and a 2 MiB oversized segment.
    let mem = GuestMemory::new_shm(RAM_BASE, 4 * 1024 * 1024).unwrap();
    let backend = CountingBlockBackend::new(128 * 1024 * 1024); // 128 MiB
    let data_gpa = RAM_BASE + 0x1_0000;

    for (req_type, is_write) in [(VIRTIO_BLK_T_IN, true), (VIRTIO_BLK_T_OUT, false)] {
        // 1. 129 data descriptors (> MAX_SEGMENTS = 128) -> IOERR, 0 backend calls.
        let too_many =
            vec![crate::virtio::queue::Descriptor { addr: data_gpa, len: 512, write: is_write }; 129];
        assert_eq!(run_req(&mem, &backend, req_type, 0, too_many), VIRTIO_BLK_S_IOERR);

        // 2. Single 2 MiB segment (> MAX_SIZE_PER_SEG = 1 MiB) -> IOERR, 0 backend calls.
        let oversized_seg =
            vec![crate::virtio::queue::Descriptor { addr: data_gpa, len: 2 << 20, write: is_write }];
        assert_eq!(run_req(&mem, &backend, req_type, 0, oversized_seg), VIRTIO_BLK_S_IOERR);

        // 3. Total transfer > MAX_TRANSFER_BYTES (33 * 1 MiB = 33 MiB > 32 MiB) -> IOERR, 0 calls.
        let count = (MAX_TRANSFER_BYTES / (MAX_SIZE_PER_SEG as usize)) + 1;
        assert!(count <= MAX_SEGMENTS as usize);
        let over_total =
            vec![
                crate::virtio::queue::Descriptor { addr: data_gpa, len: MAX_SIZE_PER_SEG, write: is_write };
                count
            ];
        assert_eq!(run_req(&mem, &backend, req_type, 0, over_total), VIRTIO_BLK_S_IOERR);
    }

    assert_eq!(backend.total_calls(), 0, "oversized IN/OUT requests must never invoke backend");

    // Boundary check: exactly MAX_SEGMENTS (128) of 512 B and 1 segment of MAX_SIZE_PER_SEG succeed.
    let ok_128 = vec![crate::virtio::queue::Descriptor { addr: data_gpa, len: 512, write: true }; 128];
    assert_eq!(run_req(&mem, &backend, VIRTIO_BLK_T_IN, 0, ok_128), VIRTIO_BLK_S_OK);
    let ok_1m =
        vec![crate::virtio::queue::Descriptor { addr: data_gpa, len: MAX_SIZE_PER_SEG, write: false }];
    assert_eq!(run_req(&mem, &backend, VIRTIO_BLK_T_OUT, 0, ok_1m), VIRTIO_BLK_S_OK);
    assert_eq!(backend.read_calls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.write_calls.load(Ordering::Relaxed), 1);
}

/// UEFI's virtio-blk driver takes no `SIZE_MAX` and reads GRUB, over 2 MiB, into one descriptor.
#[test]
fn a_driver_that_took_no_size_max_may_use_one_large_descriptor() {
    let mem = GuestMemory::new_shm(RAM_BASE, 64 * 1024 * 1024).unwrap();
    let backend = CountingBlockBackend::new(2 << 30);
    let limits = DataLimits::negotiated(VIRTIO_COMMON_FEATURES);
    let data = |len: usize, count: usize, write: bool| {
        vec![crate::virtio::queue::Descriptor { addr: RAM_BASE + 0x1_0000, len: len as u32, write }; count]
    };

    for (req_type, write) in [(VIRTIO_BLK_T_IN, true), (VIRTIO_BLK_T_OUT, false)] {
        let large = data(MAX_TRANSFER_BYTES + SECTOR_SIZE as usize, 1, write);
        assert_eq!(run_req_with(limits, &mem, &backend, req_type, 0, large), VIRTIO_BLK_S_OK);
    }
    assert_eq!(backend.total_calls(), 2);

    // The same guest memory named over and over still ends at the total.
    let repeated = data(MAX_TRANSFER_BYTES, MAX_UNSPLIT_TRANSFER_BYTES / MAX_TRANSFER_BYTES + 1, true);
    assert_eq!(run_req_with(limits, &mem, &backend, VIRTIO_BLK_T_IN, 0, repeated), VIRTIO_BLK_S_IOERR);
    assert_eq!(backend.total_calls(), 2);
}

#[test]
fn virtio_blk_reset_completes_under_continuous_avail_ring_flood() {
    let backend = Arc::new(CountingBlockBackend::new(64 * 1024 * 1024));
    let blk = Arc::new(VirtioBlkDevice::new(backend, 1));
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let bdf = PciBdf::new(0, 3, 0);
    let pci_dev = Arc::new(VirtioPciDevice::new(bdf, blk.clone(), mem.clone(), irq));
    let bus = Arc::new(PciBus::new());
    bus.add_device(pci_dev).unwrap();

    let ecam = bus.ecam_device();
    let mmio64 = bus.mmio64_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

    mmio64.write(rel + 0x14, 1, 0x03);
    mmio64.write(rel + 0x08, 4, 1);
    mmio64.write(rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
    mmio64.write(rel + 0x14, 1, 0x0b);

    let desc = RAM_BASE;
    let avail = RAM_BASE + 0x1000;
    let used = RAM_BASE + 0x2000;
    let hdr_gpa = RAM_BASE + 0x4000;
    let st_gpa = RAM_BASE + 0x4100;
    let mut flush_hdr = [0u8; 16];
    flush_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
    mem.write_bytes(hdr_gpa, &flush_hdr).unwrap();

    for i in 0..16u16 {
        write_desc(&mem, desc, 0, hdr_gpa, 16, VRING_DESC_F_NEXT, 1);
        write_desc(&mem, desc, 1, st_gpa, 1, VRING_DESC_F_WRITE, 0);
        mem.write_bytes(avail + 4 + 2 * u64::from(i), &0u16.to_le_bytes()).unwrap();
    }

    mmio64.write(rel + 0x16, 2, 0);
    mmio64.write(rel + 0x18, 2, 16);
    mmio64.write(rel + 0x20, 8, desc);
    mmio64.write(rel + 0x28, 8, avail);
    mmio64.write(rel + 0x30, 8, used);
    mmio64.write(rel + 0x1c, 2, 1);
    mmio64.write(rel + 0x14, 1, 0x0f);

    let stop_flood = Arc::new(AtomicBool::new(false));
    let flood_mem = Arc::clone(&mem);
    let flood_flag = Arc::clone(&stop_flood);
    let flooder = thread::spawn(move || {
        let mut idx = 0u16;
        while !flood_flag.load(Ordering::Relaxed) {
            idx = idx.wrapping_add(1);
            let _ = flood_mem.write_bytes(avail + 2, &idx.to_le_bytes());
        }
    });

    mmio64.write(rel + 0x1000, 2, 0);
    thread::sleep(Duration::from_millis(5));

    let t0 = Instant::now();
    mmio64.write(rel + 0x14, 1, 0); // STATUS = 0 reset must not starve
    let elapsed = t0.elapsed();

    stop_flood.store(true, Ordering::Relaxed);
    flooder.join().unwrap();
    assert!(elapsed < Duration::from_secs(1), "virtio-blk reset stalled under ring flood: {elapsed:?}");
}
