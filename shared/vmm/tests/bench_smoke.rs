// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host-independent smoke tests and micro-benchmarks for `guesthouse-vmm`.
//!
//! All tests run deterministically without `/dev/kvm`, guest firmware, or kernel images.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message};
use guesthouse_vmm::acpi::loader::{
    ACPI_LOADER_FILE, ACPI_RSDP_FILE, ACPI_TABLES_FILE, CMD_ADD_CHECKSUM, CMD_ADD_POINTER, CMD_ALLOCATE,
    LOADER_ENTRY_SIZE, ZONE_FSEG, ZONE_HIGH,
};
use guesthouse_vmm::arch::x86_64::{
    CmosRtc, Com1Serial, FwCfgPio, Ich9LpcBridge, Ich9PmDevice, PORT_CMOS_BASE, PORT_COM1_BASE,
    PORT_FW_CFG_BASE, PORT_PCI_CFG_BASE, PORT_PM_BASE, PciLegacyConfigPio, Q35HostBridge, X86_ACPI_GED_BASE,
    X86_ACPI_GED_SIZE, X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_PCIE_MMIO32_BASE, X86AcpiConfig,
    build_fw_cfg_e820, build_x86_acpi_tables, x86_acpi_ged, x86_pcie_mmio64_window,
};
use guesthouse_vmm::devices::fw_cfg::FW_CFG_FILE_DIR;
use guesthouse_vmm::devices::ramfb::{
    DRM_FORMAT_XRGB8888, FrameSocketRamFbSink, RAMFB_CFG_SIZE, RAMFB_FW_CFG_FILE, RamFb, RamFbConfig,
    RamFbFrameSink,
};
use guesthouse_vmm::smbios::{
    FW_CFG_SMBIOS_ANCHOR, FW_CFG_SMBIOS_TABLES, SMBIOS3_ANCHOR_LEN, SmbiosConfig, build_smbios3,
    install_fw_cfg as install_smbios_fw_cfg,
};
use guesthouse_vmm::storage::{
    BlockBackend, BlockFlushMode, CowOverlayBackend, RawBackendKind, ThrowawayImageMode,
    create_unlinked_delta, open_raw_backend, open_throwaway_backend,
};
use guesthouse_vmm::traits::{AccelStats, BlockStats, VmStatus};
use guesthouse_vmm::{
    ControlServer, DiskCowMode, FwCfg, GuestMemory, IrqChip, MmioDevice, MmioRouter, MsiMessage, PciBus,
    PioRouter, VmmError,
};
use serde_json::Value;

const FW_CFG_REG_DMA_HI: u64 = 0x10;
const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;

struct NoopIrqChip;

impl IrqChip for NoopIrqChip {
    fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), VmmError> {
        Ok(())
    }

    fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
        Ok(())
    }
}

struct ScratchMmio {
    reg: AtomicU64,
}

impl MmioDevice for ScratchMmio {
    fn read(&self, offset: u64, size: usize) -> u64 {
        let shift = (offset & 7) * 8;
        let mask = match size {
            1 => 0xff,
            2 => 0xffff,
            4 => 0xffff_ffff,
            _ => u64::MAX,
        };
        (self.reg.load(Ordering::Relaxed) >> shift) & mask
    }

    fn write(&self, _offset: u64, _size: usize, value: u64) {
        self.reg.store(value, Ordering::Relaxed);
    }

    fn name(&self) -> &'static str {
        "scratch-mmio"
    }
}

#[derive(Default)]
struct PublishedFrame {
    width: u32,
    height: u32,
    stride: u32,
    fourcc: u32,
    pixels: Vec<u8>,
}

struct RecordingFrameSink {
    state: Mutex<(usize, Option<PublishedFrame>)>,
    ready: Condvar,
}

impl RecordingFrameSink {
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new((0, None)), ready: Condvar::new() })
    }

    fn count(&self) -> usize {
        self.state.lock().unwrap().0
    }

    fn wait_for_frame(&self, timeout: Duration) -> Option<PublishedFrame> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap();
        while guard.0 == 0 {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (g, res) = self.ready.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
            if res.timed_out() && guard.0 == 0 {
                return None;
            }
        }
        guard.1.take()
    }
}

impl RamFbFrameSink for RecordingFrameSink {
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
        let mut guard = self.state.lock().unwrap();
        guard.0 += 1;
        guard.1 = Some(PublishedFrame { width, height, stride, fourcc, pixels: pixels.to_vec() });
        self.ready.notify_all();
    }
}

struct IdleControlTarget;

impl guesthouse_vmm::traits::VmControlTarget for IdleControlTarget {
    fn status(&self) -> VmStatus {
        VmStatus { running: true, paused: false, online_vcpus: 4, total_vcpus: 4, exit_reason: None }
    }

    fn stop(&self) -> Result<(), String> {
        Ok(())
    }

    fn cont(&self) -> Result<(), String> {
        Ok(())
    }

    fn powerdown(&self) -> Result<(), String> {
        Ok(())
    }

    fn reset(&self) -> Result<(), String> {
        Ok(())
    }

    fn quit(&self) {}

    fn send_key(&self, _qcode: &str) -> Result<(), String> {
        Ok(())
    }

    fn block_stats(&self) -> BlockStats {
        BlockStats::default()
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        Ok(desired.unwrap_or((128, false)))
    }

    fn accel_stats(&self) -> AccelStats {
        AccelStats::default()
    }
}

fn read_thread_ctxt_switches_by_name(target_name: &str) -> Option<(u64, u64)> {
    let entries = fs::read_dir("/proc/self/task").ok()?;
    for entry in entries.flatten() {
        let status_path = entry.path().join("status");
        let Ok(text) = fs::read_to_string(&status_path) else {
            continue;
        };
        let mut name = None;
        let mut voluntary = None;
        let mut nonvoluntary = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Name:") {
                name = Some(rest.trim());
            } else if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
                voluntary = rest.trim().parse::<u64>().ok();
            } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                nonvoluntary = rest.trim().parse::<u64>().ok();
            }
        }
        if name == Some(target_name) {
            return Some((voluntary?, nonvoluntary?));
        }
    }
    None
}

fn wait_for_thread(name: &str, timeout: Duration) -> (u64, u64) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(counts) = read_thread_ctxt_switches_by_name(name) {
            return counts;
        }
        assert!(Instant::now() < deadline, "timed out waiting for thread '{name}'");
        thread::sleep(Duration::from_millis(5));
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn fw_cfg_dma_exec(fw: &FwCfg, mem: &GuestMemory, desc_gpa: u64, ctrl: u32, len: u32, addr: u64) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).expect("write fw_cfg DMA descriptor");
    fw.write(FW_CFG_REG_DMA_HI, 8, desc_gpa.swap_bytes());
    let mut status = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut status).expect("read fw_cfg DMA status");
    u32::from_be_bytes(status)
}

fn fw_cfg_file_directory(fw: &FwCfg, mem: &GuestMemory) -> BTreeMap<String, (u16, u32)> {
    let desc_gpa = 0x1000;
    let buf_gpa = 0x2000;
    let sel_dir = (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    assert_eq!(fw_cfg_dma_exec(fw, mem, desc_gpa, sel_dir, 4, buf_gpa), 0);
    let mut count_bytes = [0u8; 4];
    mem.read_bytes(buf_gpa, &mut count_bytes).unwrap();
    let count = u32::from_be_bytes(count_bytes) as usize;
    let total_len = 4 + count * 64;
    assert_eq!(fw_cfg_dma_exec(fw, mem, desc_gpa, sel_dir, total_len as u32, buf_gpa), 0);

    let mut raw = vec![0u8; total_len];
    mem.read_bytes(buf_gpa, &mut raw).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..count {
        let entry = &raw[4 + i * 64..4 + (i + 1) * 64];
        let size = u32::from_be_bytes(entry[0..4].try_into().unwrap());
        let selector = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let nul = entry[8..].iter().position(|&b| b == 0).expect("NUL-terminated fw_cfg name");
        let name = std::str::from_utf8(&entry[8..8 + nul]).expect("UTF-8 fw_cfg name");
        out.insert(name.to_owned(), (selector, size));
    }
    out
}

fn fw_cfg_read_file(fw: &FwCfg, mem: &GuestMemory, selector: u16, size: u32) -> Vec<u8> {
    let desc_gpa = 0x1000;
    let buf_gpa = 0x4000;
    let ctrl = (u32::from(selector) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ;
    assert_eq!(fw_cfg_dma_exec(fw, mem, desc_gpa, ctrl, size, buf_gpa), 0);
    let mut out = vec![0u8; size as usize];
    mem.read_bytes(buf_gpa, &mut out).unwrap();
    out
}

fn read_le_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

fn read_le_u64(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(data[off..off + 8].try_into().unwrap())
}

fn sum_u8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

fn run_4k_random_batch(
    backend: &dyn BlockBackend,
    block_count: usize,
    ops: usize,
    seed: u64,
    expected: &mut [u8],
) -> (Duration, Duration, Duration) {
    let mut rng = XorShift64(seed);
    let mut offsets = Vec::with_capacity(ops);
    let mut buf = vec![0u8; 4096];

    let wr_start = Instant::now();
    for i in 0..ops {
        let block_idx = (rng.next_u64() as usize) % block_count;
        let offset = block_idx * 4096;
        let fill = ((seed.wrapping_add(i as u64)) & 0xff) as u8;
        buf.fill(fill);
        buf[0..8].copy_from_slice(&(block_idx as u64).to_le_bytes());
        buf[8..16].copy_from_slice(&(i as u64).to_le_bytes());
        // SAFETY: `buf` is live and readable for all 4096 bytes during the synchronous call.
        unsafe { backend.writev(offset as u64, &[(buf.as_ptr(), buf.len())]) }.expect("4K writev");
        expected[offset..offset + 4096].copy_from_slice(&buf);
        offsets.push(offset);
    }
    let wr_elapsed = wr_start.elapsed();

    let flush_start = Instant::now();
    backend.flush().expect("flush");
    let flush_elapsed = flush_start.elapsed();

    let rd_start = Instant::now();
    for offset in offsets {
        buf.fill(0);
        // SAFETY: `buf` is live and writable for all 4096 bytes during the synchronous call.
        unsafe { backend.readv(offset as u64, &mut [(buf.as_mut_ptr(), buf.len())]) }.expect("4K readv");
        assert_eq!(&buf[..], &expected[offset..offset + 4096], "data mismatch at offset {offset:#x}");
    }
    let rd_elapsed = rd_start.elapsed();

    (wr_elapsed, flush_elapsed, rd_elapsed)
}

#[test]
fn smoke_pio_and_mmio_dispatch_throughput() {
    let irq: Arc<dyn IrqChip> = Arc::new(NoopIrqChip);
    let mem = Arc::new(GuestMemory::new_shm(X86_LOW_RAM_BASE, 64 * 1024).unwrap());
    let fw_cfg = Arc::new(FwCfg::new(4, mem));
    let pci_bus = Arc::new(PciBus::new());
    pci_bus.add_device(Arc::new(Q35HostBridge::new())).unwrap();
    pci_bus.add_device(Arc::new(Ich9LpcBridge::new())).unwrap();

    let com1 = Arc::new(Com1Serial::new(Arc::clone(&irq), None).unwrap());
    let cmos = Arc::new(CmosRtc::new(16 << 20, 0, 4));
    let pm = Arc::new(Ich9PmDevice::new(Arc::clone(&irq), Arc::new(|| {})));
    let fw_cfg_pio = Arc::new(FwCfgPio::new(Arc::clone(&fw_cfg)));
    let pci_cfg_pio = Arc::new(PciLegacyConfigPio::new(pci_bus, Arc::new(|| {})));

    let mut pio_b = PioRouter::builder();
    pio_b
        .register(PORT_CMOS_BASE, 2, cmos)
        .register(PORT_COM1_BASE, 8, com1)
        .register(PORT_FW_CFG_BASE, 12, fw_cfg_pio)
        .register(PORT_PM_BASE, 12, pm)
        .register(PORT_PCI_CFG_BASE, 8, pci_cfg_pio);
    let pio = pio_b.build().unwrap();

    // Verify all five representative x86_64 ports behave properly before looping.
    pio.write(PORT_COM1_BASE + 7, 1, 0x5a);
    assert_eq!(pio.read(PORT_COM1_BASE + 7, 1), 0x5a);
    pio.write(PORT_CMOS_BASE, 1, 0x5f);
    assert_eq!(pio.read(PORT_CMOS_BASE + 1, 1), 3);
    assert_eq!(pio.read(PORT_PM_BASE + 4, 2) & 1, 1);
    assert_eq!(&pio.read(PORT_FW_CFG_BASE + 4, 4).to_le_bytes(), b"QEMU");
    pio.write(PORT_PCI_CFG_BASE, 4, 0x8000_0000);
    assert_eq!(pio.read(PORT_PCI_CFG_BASE + 4, 4), 0x29c0_8086);
    assert_eq!(pio.read(0x80, 1), 0xff);

    let scratch = Arc::new(ScratchMmio { reg: AtomicU64::new(0) });
    let ged = Arc::new(x86_acpi_ged(irq));
    let mut mmio_b = MmioRouter::builder();
    mmio_b.register(0x0902_0000, 0x18, fw_cfg).register(X86_PCIE_MMIO32_BASE, 0x1000, scratch).register(
        X86_ACPI_GED_BASE,
        X86_ACPI_GED_SIZE,
        ged,
    );
    let mmio = mmio_b.build().unwrap();

    assert_eq!(mmio.read(0x0902_0010, 4), Some(u64::from(u32::from_le_bytes(*b"QEMU"))));
    assert!(mmio.write(X86_PCIE_MMIO32_BASE + 8, 8, 0x1234_5678));
    assert_eq!(mmio.read(X86_PCIE_MMIO32_BASE + 8, 8), Some(0x1234_5678));
    assert_eq!(mmio.read(X86_ACPI_GED_BASE, 4), Some(0));
    assert_eq!(mmio.read(0xdead_0000, 4), None);

    const OPS: usize = 100_000;
    let pio_start = Instant::now();
    for i in 0..OPS {
        match i % 5 {
            0 => {
                let v = (i & 0xff) as u32;
                pio.write(PORT_COM1_BASE + 7, 1, v);
                assert_eq!(black_box(pio.read(PORT_COM1_BASE + 7, 1)), v);
            }
            1 => {
                pio.write(PORT_CMOS_BASE, 1, 0x5f);
                assert_eq!(black_box(pio.read(PORT_CMOS_BASE + 1, 1)), 3);
            }
            2 => {
                assert_eq!(black_box(pio.read(PORT_PM_BASE + 4, 2)) & 1, 1);
            }
            3 => {
                assert_eq!(black_box(pio.read(PORT_FW_CFG_BASE + 4, 4)), u32::from_le_bytes(*b"QEMU"));
            }
            _ => {
                pio.write(PORT_PCI_CFG_BASE, 4, 0x8000_0000);
                assert_eq!(black_box(pio.read(PORT_PCI_CFG_BASE + 4, 4)), 0x29c0_8086);
            }
        }
    }
    let pio_elapsed = pio_start.elapsed();

    let mmio_start = Instant::now();
    for i in 0..OPS {
        match i & 3 {
            0 => {
                assert!(mmio.write(X86_PCIE_MMIO32_BASE, 8, i as u64));
            }
            1 => {
                assert_eq!(black_box(mmio.read(X86_PCIE_MMIO32_BASE, 8)), Some((i - 1) as u64));
            }
            2 => {
                assert_eq!(
                    black_box(mmio.read(0x0902_0010, 4)),
                    Some(u64::from(u32::from_le_bytes(*b"QEMU")))
                );
            }
            _ => {
                assert_eq!(black_box(mmio.read(X86_ACPI_GED_BASE, 4)), Some(0));
            }
        }
    }
    let mmio_elapsed = mmio_start.elapsed();

    let pio_ops_s = OPS as f64 / pio_elapsed.as_secs_f64();
    let mmio_ops_s = OPS as f64 / mmio_elapsed.as_secs_f64();
    println!(
        "bench_smoke: PIO {OPS} ops in {:.2} ms ({:.2} Mops/s) | MMIO {OPS} ops in {:.2} ms ({:.2} Mops/s)",
        pio_elapsed.as_secs_f64() * 1000.0,
        pio_ops_s / 1e6,
        mmio_elapsed.as_secs_f64() * 1000.0,
        mmio_ops_s / 1e6,
    );
    assert!(pio_elapsed < Duration::from_secs(5), "PIO dispatch unexpectedly slow: {pio_elapsed:?}");
    assert!(mmio_elapsed < Duration::from_secs(5), "MMIO dispatch unexpectedly slow: {mmio_elapsed:?}");
}

#[test]
fn smoke_storage_raw_uring_and_cow_4k_iops() {
    const DISK_SIZE: usize = 4 * 1024 * 1024;
    const BLOCK_COUNT: usize = DISK_SIZE / 4096;
    const BATCH_OPS: usize = 128;

    let suite_start = Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let base_path = dir.path().join("base.raw");
    let file = File::create(&base_path).unwrap();
    file.set_len(DISK_SIZE as u64).unwrap();

    // Seed sparse deterministic base blocks.
    let mut base_expected = vec![0u8; DISK_SIZE];
    let seed_block = [0xa5u8; 4096];
    for idx in (0..BLOCK_COUNT).step_by(64) {
        let off = idx * 4096;
        file.write_all_at(&seed_block, off as u64).unwrap();
        base_expected[off..off + 4096].copy_from_slice(&seed_block);
    }
    drop(file);

    // 1. Raw backend (io_uring preferred, preadv/pwritev fallback allowed).
    let (raw, raw_kind) =
        open_raw_backend(&base_path, "raw-bench".into(), BlockFlushMode::Barrier, false, false).unwrap();
    assert!(matches!(raw_kind, RawBackendKind::IoUring | RawBackendKind::PreadvFallback));
    let (raw_wr, raw_fl, raw_rd) =
        run_4k_random_batch(raw.as_ref(), BLOCK_COUNT, BATCH_OPS, 0x1111_2222_3333_4444, &mut base_expected);
    drop(raw);

    let base_snapshot = fs::read(&base_path).unwrap();
    assert_eq!(base_snapshot, base_expected, "raw backend persisted state mismatch");

    // 2. Throwaway backend via open_throwaway_backend (Reflink or CowOverlay depending on host FS).
    let (throwaway, throwaway_mode) = open_throwaway_backend(
        &base_path,
        || create_unlinked_delta(dir.path()),
        DiskCowMode::Auto,
        "throwaway-bench".into(),
        BlockFlushMode::Barrier,
        false,
    )
    .unwrap();
    assert!(matches!(throwaway_mode, ThrowawayImageMode::Reflink | ThrowawayImageMode::CowOverlay));
    let mut throwaway_expected = base_snapshot.clone();
    let (th_wr, th_fl, th_rd) = run_4k_random_batch(
        throwaway.as_ref(),
        BLOCK_COUNT,
        BATCH_OPS,
        0x5555_6666_7777_8888,
        &mut throwaway_expected,
    );
    drop(throwaway);
    assert_eq!(fs::read(&base_path).unwrap(), base_snapshot, "throwaway writes must never modify base image");

    // 3. Explicit CowOverlayBackend so CoW overlay logic is always verified even on reflink FS.
    let (ro_base, _) =
        open_raw_backend(&base_path, "cow-base".into(), BlockFlushMode::None, false, true).unwrap();
    let delta = create_unlinked_delta(dir.path()).unwrap();
    let cow = CowOverlayBackend::new(ro_base, delta, BlockFlushMode::Barrier).unwrap();
    let mut cow_expected = base_snapshot.clone();
    let (cow_wr, cow_fl, cow_rd) =
        run_4k_random_batch(&cow, BLOCK_COUNT, BATCH_OPS, 0x9999_aaaa_bbbb_cccc, &mut cow_expected);
    assert!(cow.allocated_clusters() > 0, "expected CoW writes to allocate delta clusters");
    assert_eq!(
        fs::read(&base_path).unwrap(),
        base_snapshot,
        "CoW overlay writes must never modify base image"
    );

    let iops = |ops: usize, d: Duration| ops as f64 / d.as_secs_f64().max(1e-9);
    println!(
        "bench_smoke: raw={raw_kind:?} wr={:.0} rd={:.0} IOPS (flush {:.2}ms) | \
throwaway={throwaway_mode:?} wr={:.0} rd={:.0} IOPS (flush {:.2}ms) | \
cow_explicit clusters={} wr={:.0} rd={:.0} IOPS (flush {:.2}ms)",
        iops(BATCH_OPS, raw_wr),
        iops(BATCH_OPS, raw_rd),
        raw_fl.as_secs_f64() * 1000.0,
        iops(BATCH_OPS, th_wr),
        iops(BATCH_OPS, th_rd),
        th_fl.as_secs_f64() * 1000.0,
        cow.allocated_clusters(),
        iops(BATCH_OPS, cow_wr),
        iops(BATCH_OPS, cow_rd),
        cow_fl.as_secs_f64() * 1000.0,
    );
    assert!(suite_start.elapsed() < Duration::from_secs(5), "storage smoke batch took too long");
}

/// Serializes tests that sample `/proc/self/task/*/status` for the `"ramfb-publisher"` thread.
static RAMFB_PUBLISHER_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn smoke_ramfb_idle_publisher_zero_wakeups() {
    let _guard = RAMFB_PUBLISHER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mem = Arc::new(GuestMemory::new_shm(0, 2 * 1024 * 1024).unwrap());
    let fw_cfg = Arc::new(FwCfg::new(4, Arc::clone(&mem)));
    let sink = RecordingFrameSink::new();
    let ramfb = RamFb::install(&fw_cfg, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);

    let mut publisher = ramfb.start_publisher(60);
    // Allow worker thread to enter its Condvar::wait before sampling context switches.
    thread::sleep(Duration::from_millis(25));
    let (vol_before, nonvol_before) = wait_for_thread("ramfb-publisher", Duration::from_secs(1));

    thread::sleep(Duration::from_millis(250));
    let (vol_after, nonvol_after) =
        read_thread_ctxt_switches_by_name("ramfb-publisher").expect("ramfb-publisher must stay alive");
    assert_eq!(sink.count(), 0, "unconfigured ramfb must publish zero frames");
    assert_eq!(vol_after - vol_before, 0, "idle ramfb-publisher incurred voluntary wakeups");
    assert_eq!(nonvol_after - nonvol_before, 0, "idle ramfb-publisher incurred involuntary switches");

    // Wake the parked publisher immediately via an etc/ramfb fw_cfg DMA write.
    let fb_gpa = 0x10_0000u64;
    let width = 64u32;
    let height = 64u32;
    let stride = width * 4;
    let pixels = vec![0x3cu8; (stride * height) as usize];
    mem.write_bytes(fb_gpa, &pixels).unwrap();

    let dir = fw_cfg_file_directory(&fw_cfg, &mem);
    let &(ramfb_sel, ramfb_size) = dir.get(RAMFB_FW_CFG_FILE).expect("etc/ramfb registered");
    assert_eq!(ramfb_size as usize, RAMFB_CFG_SIZE);

    let cfg = RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width, height, stride };
    let cfg_gpa = 0x3000u64;
    mem.write_bytes(cfg_gpa, &cfg.encode()).unwrap();

    let wake_start = Instant::now();
    let ctrl = (u32::from(ramfb_sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
    assert_eq!(fw_cfg_dma_exec(&fw_cfg, &mem, 0x1000, ctrl, RAMFB_CFG_SIZE as u32, cfg_gpa), 0);

    let frame = sink.wait_for_frame(Duration::from_millis(500)).expect("publisher must wake and publish");
    let wake_latency = wake_start.elapsed();
    assert_eq!(
        (frame.width, frame.height, frame.stride, frame.fourcc),
        (width, height, stride, DRM_FORMAT_XRGB8888)
    );
    assert_eq!(frame.pixels, pixels);

    publisher.stop();
    println!(
        "bench_smoke: ramfb idle wakeups=0 over 250ms | wake-to-publish={:.2} ms",
        wake_latency.as_secs_f64() * 1000.0,
    );
}

#[test]
fn smoke_ramfb_configured_zero_viewers_zero_wakeups_and_late_viewer() {
    let _guard = RAMFB_PUBLISHER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 4 MiB guest RAM accommodates a full 640x480x4 (1.2 MiB) framebuffer.
    let mem = Arc::new(GuestMemory::new_shm(0, 4 * 1024 * 1024).unwrap());
    let fw_cfg = Arc::new(FwCfg::new(4, Arc::clone(&mem)));
    let dir = tempfile::tempdir().unwrap();
    let sink = Arc::new(FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap());
    let ramfb = RamFb::install(&fw_cfg, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);

    let fb_gpa = 0x10_0000u64;
    let width = 640u32;
    let height = 480u32;
    let stride = width * 4;
    let mut pixels = vec![0u8; (stride * height) as usize];
    for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px.copy_from_slice(&[(i & 0xff) as u8, ((i >> 8) & 0xff) as u8, 0x55, 0xff]);
    }
    mem.write_bytes(fb_gpa, &pixels).unwrap();

    let fw_dir = fw_cfg_file_directory(&fw_cfg, &mem);
    let &(ramfb_sel, _) = fw_dir.get(RAMFB_FW_CFG_FILE).expect("etc/ramfb registered");
    let cfg = RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width, height, stride };
    let cfg_gpa = 0x3000u64;
    mem.write_bytes(cfg_gpa, &cfg.encode()).unwrap();
    let ctrl = (u32::from(ramfb_sel) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE;
    assert_eq!(fw_cfg_dma_exec(&fw_cfg, &mem, 0x1000, ctrl, RAMFB_CFG_SIZE as u32, cfg_gpa), 0);

    // Start publisher while `etc/ramfb` is configured (640x480) with 0 viewers -> must incur 0 wakeups.
    let mut publisher = ramfb.start_publisher(60);
    thread::sleep(Duration::from_millis(30));
    let (vol_before, nonvol_before) = wait_for_thread("ramfb-publisher", Duration::from_secs(1));

    thread::sleep(Duration::from_millis(250));
    let (vol_after, nonvol_after) =
        read_thread_ctxt_switches_by_name("ramfb-publisher").expect("ramfb-publisher must stay alive");
    assert_eq!(vol_after - vol_before, 0, "configured ramfb with 0 viewers incurred voluntary wakeups");
    assert_eq!(
        nonvol_after - nonvol_before,
        0,
        "configured ramfb with 0 viewers incurred involuntary switches"
    );

    // Late-connecting viewer immediately receives Ring + static 640x480 Frame.
    let connect_start = Instant::now();
    let viewer = FrameSocket::connect(sink.socket_path()).unwrap();
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    viewer.send(&Message::Hello(hello), &[]).unwrap();

    let ring_pkt = viewer.receive().unwrap().expect("late viewer Ring");
    let Message::Ring(ring) = ring_pkt.message else {
        panic!("expected Ring, got {:?}", ring_pkt.message);
    };
    assert_eq!(ring.slots, 3);
    let slot_files: Vec<File> = ring_pkt.fds.into_iter().map(File::from).collect();

    let frame_pkt = viewer.receive().unwrap().expect("late viewer Frame");
    let wake_latency = connect_start.elapsed();
    let Message::Frame(frame) = frame_pkt.message else {
        panic!("expected Frame, got {:?}", frame_pkt.message);
    };
    assert_eq!(
        (frame.descriptor.width, frame.descriptor.height, frame.descriptor.stride),
        (width, height, stride)
    );
    let mut got = vec![0u8; pixels.len()];
    slot_files[frame.slot as usize].read_exact_at(&mut got, frame.descriptor.offset).unwrap();
    assert_eq!(got, pixels);

    publisher.stop();
    println!(
        "bench_smoke: ramfb configured 640x480 w/ 0 viewers wakeups=0 over 250ms | late-viewer connect-to-frame={:.2} ms",
        wake_latency.as_secs_f64() * 1000.0,
    );
}

#[test]
fn smoke_control_server_idle_zero_wakeups() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("vmm.sock");
    let mut server = ControlServer::start(sock_path.clone(), Arc::new(IdleControlTarget)).unwrap();

    thread::sleep(Duration::from_millis(25));
    let (ctrl_vol_0, ctrl_nonvol_0) = wait_for_thread("vmm-control", Duration::from_secs(1));
    let (op_vol_0, op_nonvol_0) = wait_for_thread("vmm-control-op", Duration::from_secs(1));

    thread::sleep(Duration::from_millis(200));
    let (ctrl_vol_1, ctrl_nonvol_1) =
        read_thread_ctxt_switches_by_name("vmm-control").expect("vmm-control must stay alive");
    let (op_vol_1, op_nonvol_1) =
        read_thread_ctxt_switches_by_name("vmm-control-op").expect("vmm-control-op must stay alive");

    assert_eq!(ctrl_vol_1 - ctrl_vol_0, 0, "idle vmm-control incurred voluntary wakeups");
    assert_eq!(ctrl_nonvol_1 - ctrl_nonvol_0, 0, "idle vmm-control incurred involuntary switches");
    assert_eq!(op_vol_1 - op_vol_0, 0, "idle vmm-control-op incurred voluntary wakeups");
    assert_eq!(op_nonvol_1 - op_nonvol_0, 0, "idle vmm-control-op incurred involuntary switches");

    let rpc_start = Instant::now();
    let mut stream = UnixStream::connect(&sock_path).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    stream.write_all(b"{\"op\":\"status\"}\n").unwrap();
    let mut line = Vec::new();
    for byte in BufReader::new(stream).bytes().take(guesthouse_vmm::control::MAX_REQUEST_BYTES) {
        line.push(byte.unwrap());
        if line.last() == Some(&b'\n') {
            break;
        }
    }
    assert_eq!(line.last(), Some(&b'\n'), "missing or oversized status reply");
    let rpc_elapsed = rpc_start.elapsed();

    let reply: Value = serde_json::from_slice(&line).unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["running"], true);
    assert_eq!(reply["online_vcpus"], 4);
    assert_eq!(reply["total_vcpus"], 4);
    assert!(rpc_elapsed < Duration::from_millis(50), "status RPC exceeded 50ms: {rpc_elapsed:?}");

    server.shutdown();
    assert!(!sock_path.exists(), "control socket should be removed on shutdown");
    println!(
        "bench_smoke: control idle wakeups=0 over 200ms | status RPC={:.3} ms",
        rpc_elapsed.as_secs_f64() * 1000.0,
    );
}

#[test]
fn smoke_x86_64_acpi_smbios_e820_fwcfg_pipeline() {
    const LOW_RAM: u64 = 16 << 20;
    const HIGH_RAM: u64 = 16 << 20;
    let mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            LOW_RAM as usize,
            X86_HIGH_RAM_BASE,
            (LOW_RAM + HIGH_RAM) as usize,
        )
        .unwrap(),
    );
    let fw_cfg = Arc::new(FwCfg::new(4, Arc::clone(&mem)));
    let sink = RecordingFrameSink::new();
    let _ramfb = RamFb::install(&fw_cfg, Arc::clone(&mem), sink as Arc<dyn RamFbFrameSink>);

    let e820 = build_fw_cfg_e820(LOW_RAM, HIGH_RAM);
    fw_cfg.add_file("etc/e820", e820.clone());

    let (pci_mmio64_base, pci_mmio64_size) = x86_pcie_mmio64_window(X86_HIGH_RAM_BASE + HIGH_RAM);
    let acpi_cfg = X86AcpiConfig {
        num_cpus: 4,
        low_ram_size: LOW_RAM,
        high_ram_size: HIGH_RAM,
        tpm_enabled: true,
        smm_enabled: false,
        pci_mmio64_base,
        pci_mmio64_size,
        vmbus: None,
    };
    let acpi_blobs = build_x86_acpi_tables(&acpi_cfg);
    guesthouse_vmm::acpi::install_fw_cfg(&fw_cfg, &acpi_blobs);

    let smbios_cfg = SmbiosConfig { num_cpus: 4, memory_mb: 32, ..SmbiosConfig::default() };
    let smbios_blobs = build_smbios3(&smbios_cfg);
    install_smbios_fw_cfg(&fw_cfg, &smbios_blobs);

    // Verify all expected fw_cfg directory entries and sizes.
    let dir = fw_cfg_file_directory(&fw_cfg, &mem);
    for (name, expected_len) in [
        (RAMFB_FW_CFG_FILE, RAMFB_CFG_SIZE),
        ("etc/e820", e820.len()),
        (ACPI_LOADER_FILE, acpi_blobs.loader.len()),
        (ACPI_TABLES_FILE, acpi_blobs.tables.len()),
        (ACPI_RSDP_FILE, acpi_blobs.rsdp.len()),
        (FW_CFG_SMBIOS_ANCHOR, SMBIOS3_ANCHOR_LEN),
        (FW_CFG_SMBIOS_TABLES, smbios_blobs.tables.len()),
    ] {
        let &(_sel, sz) = dir.get(name).unwrap_or_else(|| panic!("missing fw_cfg file '{name}'"));
        assert_eq!(sz as usize, expected_len, "unexpected size for '{name}'");
    }

    // Read back e820 and verify low/high RAM spans.
    let &(e820_sel, e820_sz) = dir.get("etc/e820").unwrap();
    let e820_read = fw_cfg_read_file(&fw_cfg, &mem, e820_sel, e820_sz);
    assert_eq!(e820_read.len(), 40);
    assert_eq!(
        (read_le_u64(&e820_read, 0), read_le_u64(&e820_read, 8), read_le_u32(&e820_read, 16)),
        (0, LOW_RAM, 1)
    );
    assert_eq!(
        (read_le_u64(&e820_read, 20), read_le_u64(&e820_read, 28), read_le_u32(&e820_read, 36)),
        (X86_HIGH_RAM_BASE, HIGH_RAM, 1)
    );

    // Read back ACPI files via fw_cfg DMA, relocate with bios-linker-loader, and check checksums.
    let &(tables_sel, tables_sz) = dir.get(ACPI_TABLES_FILE).unwrap();
    let &(rsdp_sel, rsdp_sz) = dir.get(ACPI_RSDP_FILE).unwrap();
    let &(loader_sel, loader_sz) = dir.get(ACPI_LOADER_FILE).unwrap();
    let mut tables = fw_cfg_read_file(&fw_cfg, &mem, tables_sel, tables_sz);
    let mut rsdp = fw_cfg_read_file(&fw_cfg, &mem, rsdp_sel, rsdp_sz);
    let loader = fw_cfg_read_file(&fw_cfg, &mem, loader_sel, loader_sz);

    const TABLES_GPA: u64 = 0x1_0080_0000;
    let (cmds, rem) = loader.as_chunks::<LOADER_ENTRY_SIZE>();
    assert!(rem.is_empty(), "loader stream must be multiple of 128 bytes");
    for cmd in cmds {
        let end_name = cmd[4..60].iter().position(|&b| b == 0).unwrap();
        let file_name = std::str::from_utf8(&cmd[4..4 + end_name]).unwrap();
        let (target, expected_align, expected_zone) = match file_name {
            ACPI_TABLES_FILE => (&mut tables, 64, ZONE_HIGH),
            ACPI_RSDP_FILE => (&mut rsdp, 16, ZONE_FSEG),
            other => panic!("unexpected loader target '{other}'"),
        };
        match read_le_u32(cmd, 0) {
            CMD_ALLOCATE => {
                assert_eq!(read_le_u32(cmd, 60), expected_align);
                assert_eq!(cmd[64], expected_zone);
            }
            CMD_ADD_POINTER => {
                assert_eq!(cmd[120], 8);
                let off = read_le_u32(cmd, 116) as usize;
                let patched = TABLES_GPA + read_le_u64(target, off);
                target[off..off + 8].copy_from_slice(&patched.to_le_bytes());
            }
            CMD_ADD_CHECKSUM => {
                let csum_off = read_le_u32(cmd, 60) as usize;
                let start = read_le_u32(cmd, 64) as usize;
                let len = read_le_u32(cmd, 68) as usize;
                target[csum_off] = sum_u8(&target[start..start + len]).wrapping_neg();
            }
            op => panic!("unexpected bios-linker-loader op {op}"),
        }
    }

    assert_eq!(&rsdp[..8], b"RSD PTR ");
    assert_eq!(sum_u8(&rsdp[..20]), 0, "RSDP v1 checksum invalid");
    assert_eq!(sum_u8(&rsdp), 0, "RSDP extended checksum invalid");

    let xsdt_off = (read_le_u64(&rsdp, 24) - TABLES_GPA) as usize;
    let xsdt_len = read_le_u32(&tables, xsdt_off + 4) as usize;
    let xsdt = &tables[xsdt_off..xsdt_off + xsdt_len];
    assert_eq!(&xsdt[..4], b"XSDT");
    assert_eq!(sum_u8(xsdt), 0, "XSDT checksum invalid");

    let (entries, rem) = xsdt[36..].as_chunks::<8>();
    assert!(rem.is_empty());
    let mut seen_sigs = Vec::new();
    for entry in entries {
        let t_off = (u64::from_le_bytes(*entry) - TABLES_GPA) as usize;
        let t_len = read_le_u32(&tables, t_off + 4) as usize;
        let tbl = &tables[t_off..t_off + t_len];
        assert_eq!(sum_u8(tbl), 0, "ACPI table {:?} checksum invalid", &tbl[..4]);
        seen_sigs.push(tbl[..4].to_vec());
        if &tbl[..4] == b"FACP" {
            let facs_off = (read_le_u64(tbl, 132) - TABLES_GPA) as usize;
            assert_eq!(facs_off % 64, 0, "FACS must be 64-byte aligned");
            assert_eq!(&tables[facs_off..facs_off + 4], b"FACS");
            let dsdt_off = (read_le_u64(tbl, 140) - TABLES_GPA) as usize;
            let dsdt_len = read_le_u32(&tables, dsdt_off + 4) as usize;
            assert_eq!(&tables[dsdt_off..dsdt_off + 4], b"DSDT");
            assert_eq!(sum_u8(&tables[dsdt_off..dsdt_off + dsdt_len]), 0, "DSDT checksum invalid");
        }
    }
    for required in [b"FACP", b"APIC", b"MCFG", b"TPM2"] {
        assert!(seen_sigs.iter().any(|s| s == required), "missing ACPI table {required:?}");
    }

    // Read back SMBIOS 3.0 entry point and structure tables via fw_cfg DMA.
    let &(anchor_sel, anchor_sz) = dir.get(FW_CFG_SMBIOS_ANCHOR).unwrap();
    let &(smb_tables_sel, smb_tables_sz) = dir.get(FW_CFG_SMBIOS_TABLES).unwrap();
    let anchor = fw_cfg_read_file(&fw_cfg, &mem, anchor_sel, anchor_sz);
    let smb_tables = fw_cfg_read_file(&fw_cfg, &mem, smb_tables_sel, smb_tables_sz);
    assert_eq!(anchor.len(), SMBIOS3_ANCHOR_LEN);
    assert_eq!(&anchor[..5], b"_SM3_");
    assert_eq!(anchor[6], SMBIOS3_ANCHOR_LEN as u8);
    assert_eq!(anchor[7], 3);
    assert_eq!(sum_u8(&anchor), 0, "SMBIOS3 anchor checksum invalid");
    assert_eq!(read_le_u32(&anchor, 12) as usize, smb_tables.len());

    // Walk SMBIOS tables until Type 127 End-of-Table.
    let mut pos = 0usize;
    let mut saw_end = false;
    while pos < smb_tables.len() {
        let tbl_type = smb_tables[pos];
        let fmt_len = usize::from(smb_tables[pos + 1]);
        assert!(fmt_len >= 4 && pos + fmt_len + 2 <= smb_tables.len());
        let mut cur = pos + fmt_len;
        while !(smb_tables[cur] == 0 && smb_tables[cur + 1] == 0) {
            cur += 1;
            assert!(cur + 1 < smb_tables.len(), "unterminated SMBIOS string set");
        }
        pos = cur + 2;
        if tbl_type == 127 {
            saw_end = true;
            break;
        }
    }
    assert!(saw_end && pos == smb_tables.len(), "SMBIOS tables did not end cleanly at Type 127");
}
