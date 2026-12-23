// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! High-performance Multi-Queue NVMe 1.4 PCIe Controller (`1b36:0010`, class `01:08:02`)
//! backed by [`crate::virtio::blk::BlockBackend`].
//!
//! Designed for native boot and high-IOPS storage on EDK2 `NvmExpressDxe`, Linux `nvme`,
//! and Windows 11 ARM64 `stornvme.sys`, with:
//! - Standard PCIe Type 0 header, Power Management (`0x40`), PCIe v2 Endpoint (`0x50`),
//!   and 16-vector MSI-X (`0x90`) capabilities;
//! - Legacy INTx level-triggered fallback with `INTMS`/`INTMC` and `PCI_COMMAND_INTX_DISABLE`
//!   gating, plus lock-free MSI-X delivery;
//! - Full PRP1 / PRP2 / chained PRP list walker with contiguous run coalescing for zero-copy
//!   `preadv`/`pwritev` directly against [`GuestMemory`];
//! - Dedicated per-I/O-SQ worker threads parked on `Mutex`/`Condvar` (zero idle wakeups/s).

mod admin;
mod io;
mod queues;
mod regs;

use std::io as std_io;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use io::{IoScratch, NvmeIoJob, create_nvme_pool};
use queues::{
    AdminWake, AdminWorkerSlot, CoalescingConfig, CompletionQueue, CqePayload, DoorbellSnapshot,
    DoorbellTable, IoSqEntry, IrqCoordinator,
};
use regs::*;

use crate::layout::INTID_PCIE_INTA;
use crate::mem::GuestMemory;
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice, SnapshotCell};
use crate::pci::msix::{MSIX_CAP_SIZE, MsixState};
use crate::storage::patience::{Aside, RESET_PATIENCE, last_flush, settle};
use crate::traits::IrqSink;
use crate::virtio::blk::BlockBackend;
use crate::virtio::blk::backend::IoCounters;
use crate::virtio::blk::pool::BoundedIoPool;

/// Maximum Admin SQ commands drained synchronously on a single vCPU MMIO doorbell trap before
/// offloading the remainder to the lazy `nvme-admin` worker thread (`SEC-VMM-22`).
const ADMIN_SYNC_BUDGET: usize = 32;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum AdminDrainStatus {
    Idle,
    CqFull,
    BudgetExhausted,
}

// ---------------------------------------------------------------------------
// Public Configuration
// ---------------------------------------------------------------------------

/// Configuration for creating a Multi-Queue [`NvmePci`] controller.
#[derive(Clone, Debug)]
pub struct NvmePciConfig {
    pub bdf: PciBdf,
    pub serial: String,
    pub max_io_queues: u16, // clamped 1..=8 (default 4)
    pub intx_intid: u32,    // e.g. layout::INTID_PCIE_INTA (swizzled for BDF)
}

impl Default for NvmePciConfig {
    fn default() -> Self {
        let bdf = PciBdf::new(0, 1, 0);
        Self {
            bdf,
            serial: "GH-NVME-0".to_string(),
            max_io_queues: 4,
            intx_intid: INTID_PCIE_INTA + (u32::from(bdf.dev) % 4),
        }
    }
}

// ---------------------------------------------------------------------------
// NVMe PCIe Device Implementation
// ---------------------------------------------------------------------------

struct NvmeCore {
    bdf: PciBdf,
    serial: String,
    max_io_queues: u16,
    backend: Arc<dyn BlockBackend>,
    mem: Arc<GuestMemory>,
    msix: Arc<MsixState>,
    irq: Arc<IrqCoordinator>,
    counters: Arc<IoCounters>,
    vwc_enabled: Arc<AtomicBool>,
    coalescing: Arc<CoalescingConfig>,
    io_pool: Arc<BoundedIoPool<NvmeIoJob, IoScratch>>,
    /// Outer lock serializing `CC` enable/reset/shutdown, FLR, device reset, and `shutdown`
    /// so `admin_worker` is stopped and joined before `admin_lock` is taken for teardown.
    lifecycle_lock: Mutex<()>,
    /// Serializes Admin queue execution and queue table mutations.
    admin_lock: Mutex<()>,
    admin_sq_pending: AtomicBool,
    admin_wake: Arc<AdminWake>,
    admin_worker: Mutex<AdminWorkerSlot>,
    ctrl: Mutex<CtrlState>,
    doorbells: RwLock<DoorbellTable>,
    /// Lock-free immutable snapshot of active I/O queues with deterministic reclamation.
    doorbell_snap: SnapshotCell<DoorbellSnapshot>,
}

/// Multi-Queue NVMe 1.4 PCIe Controller (`1b36:0010`, class `01:08:02`).
pub struct NvmePci {
    core: Arc<NvmeCore>,
    bars: [BarDef; 2],
    pci_cfg: Mutex<PciConfigRegs>,
    resetting: Aside,
}

impl NvmePci {
    /// Construct a new Multi-Queue NVMe 1.4 PCIe controller backed by `backend`.
    pub fn new(
        cfg: NvmePciConfig,
        backend: Arc<dyn BlockBackend>,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
    ) -> Self {
        let max_io_queues = cfg.max_io_queues.clamp(1, NVME_MAX_IO_QUEUES_HARD);
        let msix = Arc::new(
            MsixState::new(MSIX_VECTORS, 2, BAR2_MSIX_TABLE_OFF, 2, BAR2_MSIX_PBA_OFF)
                .with_devid(cfg.bdf.requester_id()),
        );
        let irq = Arc::new(IrqCoordinator::new(Arc::clone(&msix), irq_sink, cfg.intx_intid));
        let bars = [
            BarDef { index: 0, size: BAR0_SIZE, kind: BarKind::Mem64 { prefetchable: false } },
            BarDef { index: 2, size: BAR2_SIZE, kind: BarKind::Mem64 { prefetchable: false } },
        ];
        #[cfg(test)]
        let live_snapshots = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let initial_snap = DoorbellSnapshot::empty(&live_snapshots);
        #[cfg(not(test))]
        let initial_snap = DoorbellSnapshot::empty();
        #[cfg(test)]
        let doorbells = DoorbellTable::new(live_snapshots);
        #[cfg(not(test))]
        let doorbells = DoorbellTable::new();

        let vwc_present = backend.writeback();
        let io_pool = create_nvme_pool(&cfg.serial);
        let core = Arc::new(NvmeCore {
            bdf: cfg.bdf,
            serial: cfg.serial,
            max_io_queues,
            backend,
            mem,
            msix,
            irq,
            counters: Arc::new(IoCounters::new()),
            vwc_enabled: Arc::new(AtomicBool::new(vwc_present)),
            coalescing: Arc::new(CoalescingConfig::new()),
            io_pool,
            lifecycle_lock: Mutex::new(()),
            admin_lock: Mutex::new(()),
            admin_sq_pending: AtomicBool::new(false),
            admin_wake: Arc::new(AdminWake::new()),
            admin_worker: Mutex::new(AdminWorkerSlot { closing: false, handle: None }),
            ctrl: Mutex::new(CtrlState::new(vwc_present)),
            doorbells: RwLock::new(doorbells),
            doorbell_snap: SnapshotCell::new(initial_snap),
        });

        Self { core, bars, pci_cfg: Mutex::new(PciConfigRegs::default()), resetting: Aside::default() }
    }

    /// Cumulative guest bytes read via NVMe I/O Read commands.
    pub fn rd_bytes(&self) -> u64 {
        self.core.counters.rd_bytes()
    }

    /// Cumulative guest bytes written via NVMe I/O Write commands.
    pub fn wr_bytes(&self) -> u64 {
        self.core.counters.wr_bytes()
    }

    /// Waits for the writes that are under way, with the vCPUs stopped so that no more come, and flushes the
    /// disk.
    pub fn sync(&self, patience: Duration) -> std_io::Result<()> {
        settle(patience, || self.is_quiet())?;
        self.core.backend.flush()
    }

    /// Whether the disk has every write the guest has asked for.
    fn is_quiet(&self) -> bool {
        self.resetting.wait(Duration::ZERO) && self.core.has_written()
    }

    /// Flush storage, stop and join all I/O worker threads, and deassert interrupts. Whether the disk took
    /// everything.
    pub fn shutdown(&self) -> bool {
        let _life = self.core.lifecycle();
        self.core.end_queues(false);
        last_flush(self.core.backend.as_ref())
    }

    fn full_device_reset(&self) {
        *self.pci_cfg.lock().unwrap_or_else(|e| e.into_inner()) = PciConfigRegs::default();
        let core = Arc::clone(&self.core);
        self.resetting.run("nvme-reset", RESET_PATIENCE, move || {
            let _life = core.lifecycle();
            core.end_queues(true);
            core.msix.reset();
        });
    }

    #[cfg(test)]
    fn active_pool_threads(&self) -> usize {
        self.core.io_pool.active_worker_count()
    }

    #[cfg(test)]
    fn build_identify_namespace(&self) -> [u8; 4096] {
        self.core.build_identify_namespace()
    }

    #[cfg(test)]
    fn test_queue_refs(&self, qid: u16) -> (Option<Arc<CompletionQueue>>, Option<Arc<queues::SqWake>>) {
        let idx = usize::from(qid);
        let db = self.core.doorbells.read().unwrap_or_else(|e| e.into_inner());
        let cq = db.cqs.get(idx).and_then(|s| s.as_ref().map(Arc::clone));
        let wake = db.io_sqs.get(idx).and_then(|s| s.as_ref().map(|sq| Arc::clone(&sq.wake)));
        (cq, wake)
    }

    #[cfg(test)]
    fn live_doorbell_snapshots(&self) -> usize {
        self.core.doorbells.read().unwrap_or_else(|e| e.into_inner()).live_snapshots.load(Ordering::Acquire)
    }

    // -----------------------------------------------------------------------
    // PCI Configuration Space (Header + PM + PCIe Endpoint + MSI-X)
    // -----------------------------------------------------------------------

    fn build_config_page(&self) -> [u8; 256] {
        let mut cfg = [0u8; 256];
        let p = self.pci_cfg.lock().unwrap();

        // Standard Type 0 PCI Header (0x00..0x40).
        cfg[0x00..0x02].copy_from_slice(&PCI_VENDOR_REDHAT.to_le_bytes());
        cfg[0x02..0x04].copy_from_slice(&PCI_DEVICE_NVME.to_le_bytes());
        let mut status = PCI_STATUS_CAP_LIST;
        if self.core.irq.is_pci_interrupt_status_set() {
            status |= PCI_STATUS_INTERRUPT;
        }
        cfg[0x06..0x08].copy_from_slice(&status.to_le_bytes());
        cfg[0x08] = PCI_REVISION_NVME;
        cfg[0x09] = PCI_PROGIF_NVME;
        cfg[0x0a] = PCI_SUBCLASS_NVM;
        cfg[0x0b] = PCI_CLASS_MASS_STORAGE;
        cfg[0x0e] = 0x00;
        cfg[0x2c..0x2e].copy_from_slice(&PCI_SUBSYS_VENDOR_VIRTIO.to_le_bytes());
        cfg[0x2e..0x30].copy_from_slice(&PCI_SUBSYS_DEVICE_QEMU.to_le_bytes());
        cfg[0x34] = CAP_PM_OFF as u8;
        cfg[0x3c] = p.interrupt_line;
        cfg[0x3d] = 0x01; // INTA#

        // Power Management Capability at 0x40 (8 bytes).
        let pm = CAP_PM_OFF as usize;
        cfg[pm] = PCI_CAP_ID_PM;
        cfg[pm + 1] = CAP_PCIE_OFF as u8;
        cfg[pm + 2..pm + 4].copy_from_slice(&PCI_PM_CAP_VER_1_2.to_le_bytes());
        cfg[pm + 4..pm + 6].copy_from_slice(&p.pm_csr.to_le_bytes());

        // PCI Express v2 Endpoint Capability at 0x50 (60 bytes).
        let pe = CAP_PCIE_OFF as usize;
        cfg[pe] = PCI_CAP_ID_EXP;
        cfg[pe + 1] = CAP_MSIX_OFF as u8;
        cfg[pe + 2..pe + 4].copy_from_slice(&PCI_EXP_FLAGS_V2_RC_END.to_le_bytes());
        let devcap = PCI_EXP_DEVCAP_MPS_256 | PCI_EXP_DEVCAP_RBER | PCI_EXP_DEVCAP_FLR;
        cfg[pe + 4..pe + 8].copy_from_slice(&devcap.to_le_bytes());
        cfg[pe + 8..pe + 10].copy_from_slice(&p.pcie_devctl.to_le_bytes());
        cfg[pe + 10..pe + 12].copy_from_slice(&p.pcie_devsta.to_le_bytes());
        cfg[pe + 12..pe + 16].copy_from_slice(&PCI_EXP_LNKCAP_GEN3_X4.to_le_bytes());
        cfg[pe + 16..pe + 18].copy_from_slice(&p.pcie_lnkctl.to_le_bytes());
        cfg[pe + 18..pe + 20].copy_from_slice(&PCI_EXP_LNKSTA_GEN3_X4.to_le_bytes());
        cfg[pe + 0x24..pe + 0x28].copy_from_slice(&PCI_EXP_DEVCAP2_CTD.to_le_bytes());
        cfg[pe + 0x28..pe + 0x2a].copy_from_slice(&p.pcie_devctl2.to_le_bytes());
        cfg[pe + 0x2c..pe + 0x30].copy_from_slice(&PCI_EXP_LNKCAP2_GEN3.to_le_bytes());
        cfg[pe + 0x30..pe + 0x32].copy_from_slice(&p.pcie_lnkctl2.to_le_bytes());

        // MSI-X Capability at 0x90 (12 bytes, next = 0).
        let mx = CAP_MSIX_OFF as usize;
        for dw in 0..3u16 {
            let v = self.core.msix.cap_read(dw * 4, 4, 0) as u32;
            let pos = mx + usize::from(dw * 4);
            cfg[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
        }

        cfg
    }

    // -----------------------------------------------------------------------
    // BAR 0 Controller Registers & Doorbells
    // -----------------------------------------------------------------------

    fn read_bar0_regs(&self, offset: u64, size: usize) -> u64 {
        if offset >= 0x40 {
            return 0;
        }
        let mut raw = [0u8; 64];
        {
            let st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            let intms = self.core.irq.intms();
            raw[0x00..0x08].copy_from_slice(&NVME_CAP_VALUE.to_le_bytes());
            raw[0x08..0x0c].copy_from_slice(&NVME_SPEC_VER_1_4.to_le_bytes());
            raw[0x0c..0x10].copy_from_slice(&intms.to_le_bytes());
            raw[0x10..0x14].copy_from_slice(&intms.to_le_bytes());
            raw[0x14..0x18].copy_from_slice(&st.cc.to_le_bytes());
            raw[0x1c..0x20].copy_from_slice(&st.csts.to_le_bytes());
            raw[0x24..0x28].copy_from_slice(&st.aqa.to_le_bytes());
            raw[0x28..0x30].copy_from_slice(&st.asq.to_le_bytes());
            raw[0x30..0x38].copy_from_slice(&st.acq.to_le_bytes());
        }
        crate::pci::read_le_bytes(&raw, offset as usize, size)
    }

    fn write_bar0_regs(&self, offset: u64, size: usize, val: u64) {
        match offset {
            REG_INTMS => self.core.irq.set_intms(val as u32),
            REG_INTMC => self.core.irq.clear_intms(val as u32),
            REG_CC => self.write_cc(val as u32),
            REG_AQA => {
                let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                st.aqa = (val as u32) & 0x0fff_0fff;
            }
            REG_ASQ => {
                let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                if size == 8 {
                    st.asq = val & !0xfff;
                } else {
                    st.asq = (st.asq & 0xffff_ffff_0000_0000) | ((val & 0xffff_ffff) & !0xfff);
                }
            }
            REG_ASQ_HI => {
                let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                st.asq = (st.asq & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
            }
            REG_ACQ => {
                let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                if size == 8 {
                    st.acq = val & !0xfff;
                } else {
                    st.acq = (st.acq & 0xffff_ffff_0000_0000) | ((val & 0xffff_ffff) & !0xfff);
                }
            }
            REG_ACQ_HI => {
                let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                st.acq = (st.acq & 0x0000_0000_ffff_ffff) | ((val & 0xffff_ffff) << 32);
            }
            REG_CAP | REG_VS | REG_CSTS => {}
            _ => {}
        }
    }

    fn write_cc(&self, new_cc: u32) {
        let _life = self.core.lifecycle();

        let (do_shutdown, do_clear_shst, do_enable, do_reset) = {
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            let old_cc = st.cc;
            st.cc = new_cc;

            let old_shn = (old_cc >> CC_SHN_SHIFT) & CC_SHN_MASK;
            let new_shn = (new_cc >> CC_SHN_SHIFT) & CC_SHN_MASK;
            let old_en = (old_cc & CC_EN) != 0;
            let new_en = (new_cc & CC_EN) != 0;

            (new_shn != 0 && old_shn == 0, new_shn == 0 && old_shn != 0, new_en && !old_en, !new_en && old_en)
        };

        if do_reset {
            self.core.stop_admin_worker();
        }

        let _admin = self.core.admin_lock.lock().unwrap_or_else(|e| e.into_inner());

        if do_shutdown {
            self.core.io_pool.wait_pending_writes();
            let _ = self.core.backend.flush();
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            st.csts = (st.csts & !CSTS_SHST_MASK) | CSTS_SHST_COMPLETE;
        } else if do_clear_shst {
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            st.csts &= !CSTS_SHST_MASK;
        }

        if do_reset {
            self.core.end_queues_locked(false);
            return;
        }

        if do_enable {
            self.start_controller_locked(new_cc);
        }
    }

    fn start_controller_locked(&self, cc: u32) {
        let css = (cc >> CC_CSS_SHIFT) & CC_CSS_MASK;
        let mps = (cc >> CC_MPS_SHIFT) & CC_MPS_MASK;

        let (aqa, asq, acq) = {
            let st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            (st.aqa, st.asq, st.acq)
        };

        let asqs = (aqa & 0xfff) as u16;
        let acqs = ((aqa >> 16) & 0xfff) as u16;

        let valid = css == 0
            && (NVME_MPSMIN..=NVME_MPSMAX).contains(&mps)
            && asqs >= 1
            && acqs >= 1
            && asq != 0
            && acq != 0;

        if !valid {
            self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner()).csts = CSTS_CFS;
            return;
        }

        let page_size = 4096u64 << mps;
        let page_mask = page_size - 1;
        let asq_entries = asqs + 1;
        let acq_entries = acqs + 1;

        let aligned_and_mapped = (asq & page_mask) == 0
            && (acq & page_mask) == 0
            && self.core.mem.checked_offset(asq, usize::from(asq_entries) * 64).is_some()
            && self.core.mem.checked_offset(acq, usize::from(acq_entries) * 16).is_some();

        if !aligned_and_mapped {
            self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner()).csts = CSTS_CFS;
            return;
        }

        let admin_cq =
            Arc::new(CompletionQueue::new(0, acq, acq_entries, 0, true, Arc::clone(&self.core.coalescing)));
        {
            let mut db = self.core.doorbells.write().unwrap_or_else(|e| e.into_inner());
            db.cqs[0] = Some(admin_cq);
            db.publish_snapshot(&self.core.doorbell_snap);
        }
        {
            let mut slot = self.core.admin_worker.lock().unwrap_or_else(|e| e.into_inner());
            self.core.admin_wake.reset_for_start();
            slot.closing = false;
        }
        self.core.admin_sq_pending.store(false, Ordering::Release);
        {
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            st.page_size = page_size;
            st.admin_sq = Some(AdminSqState { base_gpa: asq, size: asq_entries, head: 0, tail: 0 });
            st.qs_created = false;
            st.outstanding_aers.clear();
            st.csts = CSTS_RDY;
        }
    }

    fn write_doorbell(&self, offset: u64, val: u64) {
        if (offset & 0x3) != 0 {
            return;
        }
        let db_idx = (offset - REG_DOORBELL_BASE) >> 2;
        let qid = (db_idx >> 1) as u16;
        let is_cq = (db_idx & 1) != 0;
        let ptr = (val & 0xffff) as u16;

        if qid == 0 {
            if is_cq {
                self.write_admin_cq_head(ptr);
            } else {
                self.write_admin_sq_tail(ptr);
            }
            return;
        }

        let idx = usize::from(qid);
        if idx >= NVME_MAX_QUEUES_SLOTS {
            return;
        }

        let snap = self.core.doorbell_snap.load();
        if is_cq {
            if let Some(ref cq) = snap.cqs[idx] {
                cq.update_head_io(ptr, &self.core.irq);
            }
        } else if let Some(ref sq) = snap.io_sqs[idx]
            && ptr < sq.size
        {
            sq.wake.kick(ptr);
        }
    }

    fn write_admin_cq_head(&self, new_head: u16) {
        let advanced = {
            let db = self.core.doorbells.read().unwrap_or_else(|e| e.into_inner());
            let Some(ref admin_cq) = db.cqs[0] else {
                return;
            };
            admin_cq.update_head(new_head, &self.core.irq)
        };
        if advanced && self.core.admin_sq_pending.load(Ordering::Acquire) {
            let _admin = self.core.admin_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.core.drain_admin_sq_locked(ADMIN_SYNC_BUDGET, true);
        }
    }

    fn write_admin_sq_tail(&self, new_tail: u16) {
        let _admin = self.core.admin_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            if (st.csts & CSTS_RDY) == 0 {
                return;
            }
            let Some(ref mut sq) = st.admin_sq else {
                return;
            };
            if new_tail >= sq.size {
                return;
            }
            sq.tail = new_tail;
        }
        let _ = self.core.drain_admin_sq_locked(ADMIN_SYNC_BUDGET, true);
    }
}

impl NvmeCore {
    fn lifecycle(&self) -> MutexGuard<'_, ()> {
        self.lifecycle_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop and join the lazy `nvme-admin` worker before taking `admin_lock` for teardown.
    fn stop_admin_worker(&self) {
        let handle = {
            let mut slot = self.admin_worker.lock().unwrap_or_else(|e| e.into_inner());
            slot.closing = true;
            self.admin_wake.request_stop();
            slot.handle.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    /// Ends every worker, with the lifecycle held. Waits for the requests they are at, however long the host's
    /// disk takes.
    fn end_queues(&self, clear_admin_regs: bool) {
        self.stop_admin_worker();
        let _admin = self.admin_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.end_queues_locked(clear_admin_regs);
    }

    fn end_queues_locked(&self, clear_admin_regs: bool) {
        for worker in self.teardown_queues_locked(clear_admin_regs) {
            let _ = worker.join();
        }
        self.io_pool.shutdown();
        self.irq.reset_intx();
        // Not before, as the guest uses the memory of its last requests for something else then.
        self.ctrl.lock().unwrap_or_else(|e| e.into_inner()).csts = 0;
    }

    /// Stop all I/O SQ workers and clear queue tables while `admin_lock` is held.
    /// Returns thread handles to join outside `ctrl` and `doorbells` locks.
    fn teardown_queues_locked(&self, clear_admin_regs: bool) -> Vec<JoinHandle<()>> {
        let mut handles = Vec::new();
        {
            let mut db = self.doorbells.write().unwrap_or_else(|e| e.into_inner());
            for slot in &mut db.cqs {
                if let Some(cq) = slot.as_ref() {
                    cq.mark_closing();
                }
            }
            for slot in &mut db.io_sqs {
                if let Some(mut sq) = slot.take() {
                    sq.wake.request_stop();
                    sq.cq.wake_waiters();
                    if let Some(h) = sq.worker.take() {
                        handles.push(h);
                    }
                }
            }
            db.cqs.fill(None);
            db.publish_snapshot(&self.doorbell_snap);
        }
        self.io_pool.wake_submitters();
        self.admin_sq_pending.store(false, Ordering::Release);
        let vwc_present = self.backend.writeback();
        self.vwc_enabled.store(vwc_present, Ordering::Release);
        self.coalescing.reset();
        {
            let mut st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            st.admin_sq = None;
            st.qs_created = false;
            st.outstanding_aers.clear();
            st.features = NvmeFeatures::with_vwc(vwc_present);
            if clear_admin_regs {
                st.cc = 0;
                st.aqa = 0;
                st.asq = 0;
                st.acq = 0;
                st.page_size = 4096;
            }
        }
        handles
    }

    /// Whether no worker hands the disk anything more, and the disk has all it was handed.
    fn has_written(&self) -> bool {
        let db = self.doorbells.read().unwrap_or_else(|e| e.into_inner());
        // The workers first, as they are what hands the pool its writes.
        db.io_sqs.iter().flatten().all(IoSqEntry::is_quiet) && self.io_pool.has_written()
    }

    fn drain_admin_sq_locked(self: &Arc<Self>, max_cmds: usize, wake_worker: bool) -> AdminDrainStatus {
        for _ in 0..max_cmds {
            let admin_cq = {
                let db = self.doorbells.read().unwrap_or_else(|e| e.into_inner());
                match db.cqs[0] {
                    Some(ref cq) => Arc::clone(cq),
                    None => {
                        self.admin_sq_pending.store(false, Ordering::Release);
                        return AdminDrainStatus::Idle;
                    }
                }
            };

            let peeked = {
                let st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                if (st.csts & CSTS_RDY) == 0 {
                    self.admin_sq_pending.store(false, Ordering::Release);
                    return AdminDrainStatus::Idle;
                }
                let Some(ref sq) = st.admin_sq else {
                    self.admin_sq_pending.store(false, Ordering::Release);
                    return AdminDrainStatus::Idle;
                };
                if sq.head == sq.tail {
                    self.admin_sq_pending.store(false, Ordering::Release);
                    return AdminDrainStatus::Idle;
                }
                (sq.base_gpa, sq.head, sq.size, st.page_size)
            };

            let (sq_base, sq_idx, sq_size, page_size) = peeked;
            let Some(cmd) = read_nvme_cmd(&self.mem, sq_base, sq_idx) else {
                self.ctrl.lock().unwrap_or_else(|e| e.into_inner()).csts |= CSTS_CFS;
                self.admin_sq_pending.store(false, Ordering::Release);
                return AdminDrainStatus::Idle;
            };

            // `ADM_ABORT` can post up to 2 CQEs (aborted AER + Abort itself). Require both ACQ
            // slots before consuming the SQE so neither CQE is dropped on a nearly-full ACQ.
            let needed_slots = if cmd.opcode == ADM_ABORT { 2u16.min(admin_cq.max_capacity()) } else { 1 };
            if admin_cq.free_slots() < needed_slots {
                self.admin_sq_pending.store(true, Ordering::Release);
                return AdminDrainStatus::CqFull;
            }

            let new_head = {
                let mut st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
                let Some(ref mut sq) = st.admin_sq else {
                    self.admin_sq_pending.store(false, Ordering::Release);
                    return AdminDrainStatus::Idle;
                };
                sq.head = (sq_idx + 1) % sq_size;
                sq.head
            };

            let outcome = self.execute_admin_cmd_locked(&cmd, page_size);
            if let Some(h) = outcome.join_handle {
                let _ = h.join();
            }
            if let Some((cid, dw0, status)) = outcome.extra_cqe {
                let _ = admin_cq.try_post_cqe(
                    &self.mem,
                    CqePayload { sq_head: new_head, sq_id: 0, cid, dw0, status },
                    &self.irq,
                );
            }
            if let Some((dw0, status)) = outcome.primary {
                let _ = admin_cq.try_post_cqe(
                    &self.mem,
                    CqePayload { sq_head: new_head, sq_id: 0, cid: cmd.cid, dw0, status },
                    &self.irq,
                );
            }
        }

        let has_more = {
            let st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            (st.csts & CSTS_RDY) != 0 && st.admin_sq.as_ref().is_some_and(|sq| sq.head != sq.tail)
        };
        if has_more {
            self.admin_sq_pending.store(true, Ordering::Release);
            if wake_worker {
                self.kick_admin_worker();
            }
            AdminDrainStatus::BudgetExhausted
        } else {
            self.admin_sq_pending.store(false, Ordering::Release);
            AdminDrainStatus::Idle
        }
    }

    fn kick_admin_worker(self: &Arc<Self>) {
        let mut slot = self.admin_worker.lock().unwrap_or_else(|e| e.into_inner());
        if slot.closing {
            return;
        }
        if slot.handle.is_none() {
            let core = Arc::clone(self);
            let name = format!("nvme-{}-admin", self.serial);
            match thread::Builder::new().name(name).spawn(move || core.admin_worker_loop()) {
                Ok(h) => slot.handle = Some(h),
                Err(_) => return,
            }
        }
        self.admin_wake.kick();
    }

    fn admin_worker_loop(self: Arc<Self>) {
        while self.admin_wake.wait_for_work() {
            loop {
                if self.admin_wake.is_stopped() {
                    return;
                }
                let status = {
                    let _admin = self.admin_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if self.admin_wake.is_stopped() {
                        return;
                    }
                    self.drain_admin_sq_locked(1, false)
                };
                match status {
                    AdminDrainStatus::BudgetExhausted => continue,
                    AdminDrainStatus::Idle | AdminDrainStatus::CqFull => break,
                }
            }
        }
    }
}

impl Drop for NvmePci {
    fn drop(&mut self) {
        let _life = self.core.lifecycle();
        self.core.end_queues(false);
    }
}

impl PciDevice for NvmePci {
    fn bdf(&self) -> PciBdf {
        self.core.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset >= 256 {
            return 0;
        }
        let cfg = self.build_config_page();
        crate::pci::read_le_bytes(&cfg, usize::from(offset), size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (CAP_MSIX_OFF..CAP_MSIX_OFF + MSIX_CAP_SIZE).contains(&offset) {
            self.core.msix.cap_write(offset - CAP_MSIX_OFF, size, val, self.core.irq.irq_sink.as_ref());
            self.core.irq.reconcile_intx();
            return;
        }

        let mut trigger_flr = false;
        let bytes = val.to_le_bytes();
        let n = size.min(4);
        {
            let mut p = self.pci_cfg.lock().unwrap_or_else(|e| e.into_inner());
            for (i, &b) in bytes.iter().take(n).enumerate() {
                let pos = offset.saturating_add(i as u16);
                match pos {
                    0x3c => p.interrupt_line = b,
                    // PMCSR at 0x44..0x46 (only power state bits 1:0 are writable; NO_SOFT_RESET preserved).
                    0x44 => {
                        let cur =
                            (p.pm_csr & !PCI_PM_CTRL_STATE_MASK) | (u16::from(b) & PCI_PM_CTRL_STATE_MASK);
                        p.pm_csr = cur | PCI_PM_CTRL_NO_SOFT_RESET;
                    }
                    // PCIe DEVCTL at 0x58..0x5A.
                    0x58 => p.pcie_devctl = (p.pcie_devctl & 0xff00) | u16::from(b),
                    0x59 => {
                        let hi = u16::from(b) << 8;
                        if (hi & PCI_EXP_DEVCTL_BCR_FLR) != 0 {
                            trigger_flr = true;
                        }
                        p.pcie_devctl = (p.pcie_devctl & 0x00ff) | (hi & !PCI_EXP_DEVCTL_BCR_FLR);
                    }
                    // PCIe DEVSTA at 0x5A..0x5C (W1C low 4 bits).
                    0x5a => p.pcie_devsta &= !(u16::from(b) & 0x000f),
                    // PCIe LNKCTL at 0x60..0x62.
                    0x60 => p.pcie_lnkctl = (p.pcie_lnkctl & 0xff00) | u16::from(b),
                    0x61 => p.pcie_lnkctl = (p.pcie_lnkctl & 0x00ff) | ((u16::from(b) & 0x0f) << 8),
                    // PCIe DEVCTL2 at 0x78..0x7A.
                    0x78 => p.pcie_devctl2 = (p.pcie_devctl2 & 0xff00) | u16::from(b),
                    0x79 => p.pcie_devctl2 = (p.pcie_devctl2 & 0x00ff) | (u16::from(b) << 8),
                    // PCIe LNKCTL2 at 0x80..0x82.
                    0x80 => p.pcie_lnkctl2 = (p.pcie_lnkctl2 & 0xff00) | u16::from(b),
                    0x81 => p.pcie_lnkctl2 = (p.pcie_lnkctl2 & 0x00ff) | (u16::from(b) << 8),
                    _ => {}
                }
            }
        }

        if trigger_flr {
            let _life = self.core.lifecycle();
            self.core.end_queues(true);
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        match bar {
            0 => {
                if offset < REG_DOORBELL_BASE {
                    self.read_bar0_regs(offset, size)
                } else {
                    0
                }
            }
            2 => {
                let tbl = u64::from(BAR2_MSIX_TABLE_OFF);
                let pba = u64::from(BAR2_MSIX_PBA_OFF);
                if (tbl..tbl + self.core.msix.table_size()).contains(&offset) {
                    self.core.msix.table_read(offset - tbl, size)
                } else if (pba..pba + self.core.msix.pba_size()).contains(&offset) {
                    self.core.msix.pba_read(offset - pba, size)
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        match bar {
            0 => {
                if offset < REG_DOORBELL_BASE {
                    self.write_bar0_regs(offset, size, val);
                } else if offset < BAR0_SIZE {
                    self.write_doorbell(offset, val);
                }
            }
            2 => {
                let tbl = u64::from(BAR2_MSIX_TABLE_OFF);
                if (tbl..tbl + self.core.msix.table_size()).contains(&offset) {
                    self.core.msix.table_write(offset - tbl, size, val, self.core.irq.irq_sink.as_ref());
                }
            }
            _ => {}
        }
    }

    fn on_command_changed(&self, command: u16) {
        self.core.irq.set_intx_disabled((command & PCI_COMMAND_INTX_DISABLE) != 0);
    }

    fn reset(&self) {
        self.full_device_reset();
    }

    /// `reset` returns before its workers have ended if the host's disk doesn't answer them.
    fn wait_quiet(&self, timeout: Duration) -> Result<(), String> {
        if self.resetting.wait(timeout) {
            return Ok(());
        }
        Err(format!("a request of the disk {} has not ended", self.core.serial))
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_io;
#[cfg(test)]
mod tests_perf;
#[cfg(test)]
mod tests_waits;
