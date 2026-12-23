// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! PCIe AHCI 1.3.1 (`ich9-ahci`, `8086:2922`, class `01:06:01`) controller with 1–2 ATAPI
//! CD/DVD-ROM ports supporting EDK2 `ArmVirtQemu`, Linux (`ahci` + `sr_mod`), and Windows 11
//! ARM64 (`storahci.sys` + `cdrom.sys`), or with one SATA disk ([`disk`]).

pub(crate) mod atapi;
mod disk;
pub(crate) mod media;
mod port;
pub(crate) mod regs;
mod worker;

use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Bounded wait for an in-flight async ATAPI read to finish before `swap_port_media` returns
/// a busy error rather than wedging the control path or clean shutdown.
pub(super) const SWAP_MEDIA_TIMEOUT: Duration = Duration::from_secs(2);

pub use crate::traits::DiscError;
pub use media::CdromMedia;
use port::{AhciPort, drain_port_slots};
use regs::*;
use worker::{AhciShared, AhciWorker, AsyncJob, HbaState, execute_async_job};

use crate::layout::INTID_PCIE_INTA;
use crate::mem::GuestMemory;
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PciBdf, PciDevice};
use crate::pci::msi::{MSI_CAP_SIZE, MsiState};
use crate::storage::BlockBackend;
use crate::storage::patience::last_flush;
use crate::traits::IrqSink;

// ---------------------------------------------------------------------------
// Public Configuration
// ---------------------------------------------------------------------------

/// Configuration for creating an [`AhciPci`] controller (`ich9-ahci`).
#[derive(Clone, Debug)]
pub struct AhciConfig {
    /// PCI Bus/Device/Function address.
    pub bdf: PciBdf,
    /// Legacy INTx GIC SPI INTID (swizzled for `bdf`).
    pub intx_intid: u32,
    /// Configured ATAPI CD-ROM ports (typically 1 or 2; `None` = empty removable tray).
    pub ports: Vec<Option<PathBuf>>,
}

impl Default for AhciConfig {
    fn default() -> Self {
        let bdf = PciBdf::new(0, 3, 0);
        Self { bdf, intx_intid: INTID_PCIE_INTA + (u32::from(bdf.dev) % 4), ports: vec![None] }
    }
}

// ---------------------------------------------------------------------------
// AhciPci Public Controller
// ---------------------------------------------------------------------------

/// PCIe AHCI 1.3.1 (`ich9-ahci`) controller with 1–2 removable ATAPI CD-ROM ports.
///
/// Metadata ATAPI CDBs execute synchronously while sector reads (`READ(10)` / `READ(12)`) are
/// offloaded onto a lazily spawned, long-lived bounded worker thread (joined only on `Drop`;
/// controller/port resets bump per-port generation without stopping the worker).
pub struct AhciPci {
    bdf: PciBdf,
    num_ports: usize,
    bars: [BarDef; 1],
    pci_cfg: Mutex<PciConfigRegs>,
    shared: Arc<AhciShared>,
    worker: Mutex<Option<AhciWorker>>,
}

impl AhciPci {
    /// Construct a new AHCI 1.3.1 controller with the configured ATAPI CD-ROM ports.
    pub fn new(cfg: AhciConfig, mem: Arc<GuestMemory>, irq_sink: Arc<dyn IrqSink>) -> io::Result<Self> {
        let num_ports = cfg.ports.len();
        if num_ports == 0 || num_ports > MAX_AHCI_PORTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ahci: port count {num_ports} must be in 1..={MAX_AHCI_PORTS}"),
            ));
        }

        let mut ports = Vec::with_capacity(num_ports);
        for (idx, path_opt) in cfg.ports.iter().enumerate() {
            let media = match path_opt {
                Some(path) => Some(CdromMedia::open(path)?),
                None => None,
            };
            ports.push(AhciPort::new(idx, media));
        }
        Ok(Self::with_ports(cfg.bdf, cfg.intx_intid, ports, mem, irq_sink))
    }

    /// A controller with one SATA disk and no drive for discs.
    pub fn with_disk(
        bdf: PciBdf,
        intx_intid: u32,
        backend: Arc<dyn BlockBackend>,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
    ) -> io::Result<Self> {
        let port = AhciPort::with_disk(0, disk::AtaDisk::new(backend)?);
        Ok(Self::with_ports(bdf, intx_intid, vec![port], mem, irq_sink))
    }

    fn with_ports(
        bdf: PciBdf,
        intx_intid: u32,
        ports: Vec<AhciPort>,
        mem: Arc<GuestMemory>,
        irq_sink: Arc<dyn IrqSink>,
    ) -> Self {
        let num_ports = ports.len();
        let zeroes = || (0..num_ports).map(|_| AtomicU64::new(0)).collect();
        let bars = [BarDef { index: AHCI_ABAR_INDEX, size: AHCI_ABAR_SIZE, kind: BarKind::Mem32 }];
        let shared = Arc::new(AhciShared {
            intx_intid,
            mem,
            irq_sink,
            msi: MsiState::new(1).with_devid(bdf.requester_id()),
            intx_disabled: AtomicBool::new(false),
            pci_intx_pending: AtomicBool::new(false),
            port_rd_bytes: zeroes(),
            port_io_gen: zeroes(),
            state: Mutex::new(HbaState::new(ports)),
            io_idle_cv: Condvar::new(),
            running: Mutex::new(0),
            running_cv: Condvar::new(),
            ending: AtomicBool::new(false),
            #[cfg(test)]
            read_hook: Mutex::new(None),
        });
        Self {
            bdf,
            num_ports,
            bars,
            pci_cfg: Mutex::new(PciConfigRegs::new(num_ports)),
            shared,
            worker: Mutex::new(None),
        }
    }

    /// Short device identifier matching QEMU's `ich9-ahci`.
    pub const fn name(&self) -> &'static str {
        "ich9-ahci"
    }

    #[cfg(test)]
    pub(super) fn set_read_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.shared.read_hook.lock().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Counts bytes of the disk as moved that no guest has.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn count_disk_bytes(&self, read: u64, written: u64) {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ports[0].disk.as_ref().expect("a disk").count(read, written);
    }

    #[cfg(test)]
    pub(super) fn port_in_flight_mask(&self, port: usize) -> u32 {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ports[port].in_flight_mask
    }

    #[cfg(test)]
    pub(super) fn port_swap_waiters(&self, port: usize) -> usize {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ports[port].swap_waiters
    }

    fn purge_stale_worker_jobs(&self) {
        let guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref w) = *guard {
            w.purge_stale_jobs(&self.shared);
        }
    }

    fn stop_worker(&self) {
        let taken = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut w) = taken {
            w.stop();
        }
    }

    fn dispatch_async_jobs(&self, jobs: Vec<AsyncJob>) {
        for job in jobs {
            let rejected = {
                let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    match AhciWorker::spawn(Arc::clone(&self.shared)) {
                        Ok(w) => *guard = Some(w),
                        Err(_) => {
                            drop(guard);
                            self.run_job_inline(job);
                            continue;
                        }
                    }
                }
                guard.as_ref().expect("worker spawned").enqueue(&self.shared, job)
            };
            if let Err(job) = rejected {
                self.run_job_inline(*job);
            }
        }
    }

    fn run_job_inline(&self, mut job: AsyncJob) {
        let mut io_buf = Box::new([0u8; STREAM_CHUNK_BYTES]);
        let never_stop = AtomicBool::new(false);
        while let Some(next) = execute_async_job(&self.shared, job, &mut io_buf, &never_stop) {
            job = next;
        }
    }

    fn swap_port_media_with_timeout(
        &self,
        port: usize,
        new_media: Option<CdromMedia>,
        force: bool,
        timeout: Duration,
    ) -> Result<(), DiscError> {
        let deferred_job = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.ports[port].swap_waiters += 1;
            let (mut st, _) = self
                .shared
                .io_idle_cv
                .wait_timeout_while(st, timeout, |s| s.ports[port].in_flight_mask != 0)
                .unwrap_or_else(|e| e.into_inner());
            st.ports[port].swap_waiters -= 1;

            if st.ports[port].in_flight_mask != 0 {
                return Err(DiscError::Unsupported("disc drive is busy with pending I/O".into()));
            }

            if !force && st.ports[port].atapi.is_tray_locked() {
                let next = drain_port_slots(port, &mut st.ports[port], &self.shared.mem);
                self.shared.reconcile_irq_locked(&mut st, false);
                drop(st);
                if let Some(job) = next {
                    self.dispatch_async_jobs(vec![job]);
                }
                return Err(DiscError::TrayLocked);
            }

            let p = &mut st.ports[port];
            p.atapi.swap_media(new_media, force);
            let fis = build_d2h_fis(true, ATA_STAT_DRDY | ATA_STAT_DSC, 0x00, 0, 0, 0, 0, 0);
            p.write_rx_fis(&self.shared.mem, RX_FIS_D2H_REG_OFF, &fis);
            p.is |= PXIS_PRCS | PXIS_DHRS;
            let next = drain_port_slots(port, p, &self.shared.mem);
            self.shared.reconcile_irq_locked(&mut st, false);
            next
        };
        if let Some(job) = deferred_job {
            self.dispatch_async_jobs(vec![job]);
        }
        Ok(())
    }

    /// Live-swap or eject the disc mounted on `port` by host path.
    ///
    /// Returns `Err("tray is locked")` if the guest locked the tray via `PREVENT ALLOW MEDIUM
    /// REMOVAL` and `force` is `false`. Synchronizes safely with any in-flight async ATAPI read.
    pub fn change_disc(&self, port: usize, path: Option<&Path>, force: bool) -> Result<(), String> {
        self.change_disc_with_timeout(port, path, force, SWAP_MEDIA_TIMEOUT)
    }

    pub(super) fn change_disc_with_timeout(
        &self,
        port: usize,
        path: Option<&Path>,
        force: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        if port >= self.num_ports {
            return Err(DiscError::PortOutOfRange { port, ports: self.num_ports }.to_string());
        }

        // Fast-path lock check before touching host filesystem.
        if !force {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.ports[port].atapi.is_tray_locked() {
                return Err(DiscError::TrayLocked.to_string());
            }
        }

        // Open and validate replacement media outside the controller lock.
        let new_media = match path {
            Some(p) => Some(CdromMedia::open(p).map_err(|e| format!("ahci: open '{}': {e}", p.display()))?),
            None => None,
        };

        self.swap_port_media_with_timeout(port, new_media, force, timeout).map_err(|e| e.to_string())
    }

    /// Live-swap the disc mounted on Port 0 using a pre-opened regular-file descriptor (e.g.
    /// passed over `SCM_RIGHTS` while `guesthouse-vmm` runs under strict Seatbelt confinement).
    pub fn change_disc_fd(&self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        self.change_disc_fd_on_port(0, fd, force)
    }

    /// Live-swap the disc mounted on `port` using a pre-opened regular-file descriptor.
    pub fn change_disc_fd_on_port(&self, port: usize, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        self.change_disc_fd_with_timeout(port, fd, force, SWAP_MEDIA_TIMEOUT)
    }

    pub(super) fn change_disc_fd_with_timeout(
        &self,
        port: usize,
        fd: OwnedFd,
        force: bool,
        timeout: Duration,
    ) -> Result<(), DiscError> {
        if port >= self.num_ports {
            return Err(DiscError::PortOutOfRange { port, ports: self.num_ports });
        }

        if !force {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.ports[port].atapi.is_tray_locked() {
                return Err(DiscError::TrayLocked);
            }
        }

        let new_media =
            CdromMedia::from_fd(fd).map_err(|e| DiscError::InvalidMedia(format!("ahci: media fd: {e}")))?;

        self.swap_port_media_with_timeout(port, Some(new_media), force, timeout)
    }

    /// Eject the disc mounted on `port` (respecting `tray_locked` unless `force` is `true`).
    pub fn eject_disc(&self, port: usize, force: bool) -> Result<(), String> {
        self.change_disc(port, None, force)
    }

    /// Cumulative 2048-byte sector read bytes on Port 0 (used for installer boot detection).
    pub fn cd_rd_bytes(&self) -> u64 {
        self.shared.port_rd_bytes[0].load(Ordering::Relaxed)
    }

    /// Cumulative 2048-byte sector read bytes summed across all configured ports.
    pub fn total_cd_rd_bytes(&self) -> u64 {
        self.shared.port_rd_bytes.iter().fold(0u64, |acc, c| acc.saturating_add(c.load(Ordering::Relaxed)))
    }

    /// Waits for the disk's commands that are under way, with the vCPUs stopped so that no more come, and
    /// flushes it. What waits behind an error is for the guest to give again. A controller with no disk has
    /// nothing to do. The end of the machine ends the wait, as [`Self::shutdown_disk`] flushes the disk then.
    pub fn sync_disk(&self, patience: Duration) -> io::Result<()> {
        let asked = Instant::now();
        let left = || patience.saturating_sub(asked.elapsed());
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (st, _) = self
            .shared
            .io_idle_cv
            .wait_timeout_while(st, left(), |st| st.ports[0].disk_is_busy() && !self.is_ending())
            .unwrap_or_else(|e| e.into_inner());
        if self.is_ending() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "the machine ends"));
        }
        let Some(disk) = &st.ports[0].disk else { return Ok(()) };
        if st.ports[0].disk_is_busy() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "a command of the disk has not ended"));
        }
        let backend = disk.backend();
        drop(st);
        // A reset takes commands back without waiting for the one under way.
        self.wait_running(left(), || self.is_ending())
            .map_err(|e| io::Error::new(io::ErrorKind::TimedOut, e))?;
        backend.flush()
    }

    fn is_ending(&self) -> bool {
        self.shared.ending.load(Ordering::Acquire)
    }

    fn wait_running(&self, timeout: Duration, given_up: impl Fn() -> bool) -> Result<(), String> {
        let running = self.shared.running.lock().unwrap_or_else(|e| e.into_inner());
        let (running, _) = self
            .shared
            .running_cv
            .wait_timeout_while(running, timeout, |running| *running != 0 && !given_up())
            .unwrap_or_else(|e| e.into_inner());
        if *running == 0 { Ok(()) } else { Err("a disc read has not ended".into()) }
    }

    /// For the end of the machine, once no vCPU runs. Takes back what the guest had asked for, waits for what the
    /// host's disk is still at however long that takes, and flushes it then: nobody can do that later. Whoever
    /// ends the machine has a time limit of its own. Whether the disk took everything.
    pub fn shutdown_disk(&self) -> bool {
        self.shared.end();
        self.stop_worker();
        // Without a worker a command runs on a vCPU, which may still be at it.
        let running = self.shared.running.lock().unwrap_or_else(|e| e.into_inner());
        let ended = self.shared.running_cv.wait_while(running, |running| *running != 0);
        drop(ended.unwrap_or_else(|e| e.into_inner()));
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(backend) = st.ports[0].disk.as_ref().map(disk::AtaDisk::backend) else { return true };
        drop(st);
        last_flush(backend.as_ref())
    }

    /// Bytes the guest has read from its disk and written to it, if this controller has one.
    pub fn disk_bytes(&self) -> Option<(u64, u64)> {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ports[0].disk.as_ref().map(disk::AtaDisk::moved)
    }

    // -----------------------------------------------------------------------
    // PCI Configuration Space (Type 0 + PM 0x40 + MSI 0x50 + ICH9 MAP/PCS)
    // -----------------------------------------------------------------------

    fn build_config_page(&self) -> [u8; 256] {
        let mut cfg = [0u8; 256];
        let p = self.pci_cfg.lock().unwrap_or_else(|e| e.into_inner());

        cfg[0x00..0x02].copy_from_slice(&PCI_VENDOR_INTEL.to_le_bytes());
        cfg[0x02..0x04].copy_from_slice(&PCI_DEVICE_ICH9_AHCI.to_le_bytes());
        let mut status = PCI_STATUS_CAP_LIST;
        if self.shared.pci_intx_pending.load(Ordering::Acquire) {
            status |= PCI_STATUS_INTERRUPT;
        }
        cfg[0x06..0x08].copy_from_slice(&status.to_le_bytes());
        cfg[0x08] = PCI_REVISION_ICH9;
        cfg[0x09] = PCI_PROGIF_AHCI;
        cfg[0x0a] = PCI_SUBCLASS_SATA;
        cfg[0x0b] = PCI_CLASS_MASS_STORAGE;
        cfg[0x0e] = 0x00;
        cfg[0x2c..0x2e].copy_from_slice(&PCI_SUBSYS_VENDOR_QEMU.to_le_bytes());
        cfg[0x2e..0x30].copy_from_slice(&PCI_SUBSYS_DEVICE_QEMU.to_le_bytes());
        cfg[0x34] = CAP_PM_OFF as u8;
        cfg[0x3c] = p.interrupt_line;
        cfg[0x3d] = 0x01; // INTA#

        // Power Management Capability at 0x40 (8 bytes, next = 0x50).
        let pm = usize::from(CAP_PM_OFF);
        cfg[pm] = PCI_CAP_ID_PM;
        cfg[pm + 1] = CAP_MSI_OFF as u8;
        cfg[pm + 2..pm + 4].copy_from_slice(&PCI_PM_CAP_VER_1_2.to_le_bytes());
        cfg[pm + 4..pm + 6].copy_from_slice(&p.pm_csr.to_le_bytes());

        // MSI Capability at 0x50 (24 bytes, 64-bit + PVM, 1 vector, next = 0x00).
        let msi_base = usize::from(CAP_MSI_OFF);
        for dw in 0..(MSI_CAP_SIZE / 4) {
            let v = self.shared.msi.cap_read(dw * 4, 4, 0) as u32;
            let pos = msi_base + usize::from(dw * 4);
            cfg[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
        }

        // Intel ICH9 SATA config registers (MAP at 0x90, PCS at 0x92).
        cfg[ICH9_MAP_OFF] = ICH9_MAP_AHCI;
        let present_mask = ((1u16 << self.num_ports) - 1) << 8;
        let pcs = present_mask | u16::from(p.ich9_pcs_enable);
        cfg[ICH9_PCS_OFF..ICH9_PCS_OFF + 2].copy_from_slice(&pcs.to_le_bytes());

        cfg
    }

    // -----------------------------------------------------------------------
    // BAR 5 (ABAR) 32-bit Register Dispatch
    // -----------------------------------------------------------------------

    fn read_dword(&self, aligned_off: u64) -> u32 {
        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.read_dword_locked(&st, aligned_off)
    }

    fn read_dword_locked(&self, st: &HbaState, aligned_off: u64) -> u32 {
        if aligned_off < PORT_REGS_BASE {
            match aligned_off {
                REG_CAP => st.cap_value(),
                REG_GHC => st.ghc | GHC_AE,
                REG_IS => st.is,
                REG_PI => st.pi_value(),
                REG_VS => AHCI_VERSION_1_3_1,
                REG_CAP2 | REG_BOHC => 0,
                _ => 0,
            }
        } else {
            let rel = aligned_off - PORT_REGS_BASE;
            let port_idx = (rel / PORT_REGS_STRIDE) as usize;
            let reg_off = rel % PORT_REGS_STRIDE;
            st.ports.get(port_idx).map_or(0, |p| p.read_reg(reg_off))
        }
    }

    fn is_rw1c_reg(aligned_off: u64) -> bool {
        if aligned_off == REG_IS {
            return true;
        }
        if aligned_off >= PORT_REGS_BASE {
            let reg_off = (aligned_off - PORT_REGS_BASE) % PORT_REGS_STRIDE;
            return matches!(reg_off, PORT_IS | PORT_SERR);
        }
        false
    }

    fn write_dword(&self, aligned_off: u64, val: u32) {
        let mut jobs = Vec::new();
        let need_purge = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            self.write_dword_locked(&mut st, aligned_off, val, &mut jobs)
        };
        if need_purge {
            self.purge_stale_worker_jobs();
        }
        if !jobs.is_empty() {
            self.dispatch_async_jobs(jobs);
        }
    }

    fn write_dword_locked(
        &self,
        st: &mut HbaState,
        aligned_off: u64,
        val: u32,
        jobs: &mut Vec<AsyncJob>,
    ) -> bool {
        if aligned_off < PORT_REGS_BASE {
            match aligned_off {
                REG_GHC => {
                    if (val & GHC_HR) != 0 {
                        self.shared.reset_hba_locked(st);
                        return true;
                    }
                    let old_ie = (st.ghc & GHC_IE) != 0;
                    let new_ie = (val & GHC_IE) != 0;
                    st.ghc = GHC_AE | (val & GHC_IE);
                    self.shared.reconcile_irq_locked(st, !old_ie && new_ie);
                }
                REG_IS => {
                    let port_mask = st.pi_value();
                    st.is &= !(val & port_mask);
                    self.shared.reconcile_irq_locked(st, true);
                }
                _ => {}
            }
            return false;
        }

        let rel = aligned_off - PORT_REGS_BASE;
        let port_idx = (rel / PORT_REGS_STRIDE) as usize;
        let reg_off = rel % PORT_REGS_STRIDE;
        if port_idx >= st.ports.len() {
            return false;
        }

        match reg_off {
            PORT_CLB => st.ports[port_idx].clb = val & !0x3ff,
            PORT_CLBU => st.ports[port_idx].clbu = val,
            PORT_FB => st.ports[port_idx].fb = val & !0xff,
            PORT_FBU => st.ports[port_idx].fbu = val,
            PORT_IS => {
                st.ports[port_idx].is &= !val;
                self.shared.reconcile_irq_locked(st, false);
            }
            PORT_IE => {
                st.ports[port_idx].ie = val;
                self.shared.reconcile_irq_locked(st, false);
            }
            PORT_CMD => {
                if st.ports[port_idx].write_cmd(val, &self.shared.mem) {
                    let io_gen = st.ports[port_idx].io_gen;
                    self.shared.publish_port_gen(port_idx, io_gen);
                    self.shared.io_idle_cv.notify_all();
                    return true;
                }
            }
            PORT_SCTL => {
                if st.ports[port_idx].write_sctl(val, &self.shared.mem) {
                    let io_gen = st.ports[port_idx].io_gen;
                    self.shared.publish_port_gen(port_idx, io_gen);
                    self.shared.io_idle_cv.notify_all();
                    return true;
                }
            }
            PORT_SERR => st.ports[port_idx].serr &= !val,
            PORT_SACT => st.ports[port_idx].sact |= val,
            PORT_CI if st.ports[port_idx].st_enabled() => {
                st.ports[port_idx].ci |= val;
                if let Some(job) = drain_port_slots(port_idx, &mut st.ports[port_idx], &self.shared.mem) {
                    jobs.push(job);
                }
                self.shared.reconcile_irq_locked(st, false);
            }
            _ => {}
        }
        false
    }
}

impl Drop for AhciPci {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            for (idx, port) in st.ports.iter_mut().enumerate() {
                port.io_gen = port.io_gen.wrapping_add(1);
                port.in_flight_mask = 0;
                self.shared.publish_port_gen(idx, port.io_gen);
            }
            self.shared.io_idle_cv.notify_all();
        }
        self.stop_worker();
    }
}

// ---------------------------------------------------------------------------
// PciDevice Trait Implementation
// ---------------------------------------------------------------------------

impl PciDevice for AhciPci {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        if offset >= 256 {
            return 0;
        }
        let cfg = self.build_config_page();
        crate::pci::read_le_bytes(&cfg, usize::from(offset), size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        if (CAP_MSI_OFF..CAP_MSI_OFF + MSI_CAP_SIZE).contains(&offset) {
            self.shared.msi.cap_write(offset - CAP_MSI_OFF, size, val, self.shared.irq_sink.as_ref());
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.reconcile_irq_locked(&mut st, false);
            return;
        }

        let bytes = val.to_le_bytes();
        let n = size.min(4);
        let mut p = self.pci_cfg.lock().unwrap_or_else(|e| e.into_inner());
        for (i, &b) in bytes.iter().take(n).enumerate() {
            let pos = offset.saturating_add(i as u16);
            match pos {
                0x3c => p.interrupt_line = b,
                0x44 => {
                    let cur = (p.pm_csr & !PCI_PM_CTRL_STATE_MASK) | (u16::from(b) & PCI_PM_CTRL_STATE_MASK);
                    p.pm_csr = cur | PCI_PM_CTRL_NO_SOFT_RESET;
                }
                0x92 => p.ich9_pcs_enable = b & 0x3f,
                _ => {}
            }
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if bar != AHCI_ABAR_INDEX || offset >= AHCI_ABAR_SIZE {
            return 0;
        }
        if size == 8 && offset.is_multiple_of(4) && offset + 4 < AHCI_ABAR_SIZE {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let lo = u64::from(self.read_dword_locked(&st, offset));
            let hi = u64::from(self.read_dword_locked(&st, offset + 4));
            return (hi << 32) | lo;
        }
        let aligned = offset & !3;
        let shift = ((offset & 3) * 8) as u32;
        let dw = self.read_dword(aligned);
        let mask = match size {
            1 => 0xffu64,
            2 => 0xffffu64,
            _ => 0xffff_ffffu64,
        };
        (u64::from(dw) >> shift) & mask
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if bar != AHCI_ABAR_INDEX || offset >= AHCI_ABAR_SIZE {
            return;
        }
        if size == 8 && offset.is_multiple_of(4) && offset + 4 < AHCI_ABAR_SIZE {
            let mut jobs = Vec::new();
            let need_purge = {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let p0 = self.write_dword_locked(&mut st, offset, (val & 0xffff_ffff) as u32, &mut jobs);
                let p1 = self.write_dword_locked(&mut st, offset + 4, (val >> 32) as u32, &mut jobs);
                p0 || p1
            };
            if need_purge {
                self.purge_stale_worker_jobs();
            }
            if !jobs.is_empty() {
                self.dispatch_async_jobs(jobs);
            }
            return;
        }
        let aligned = offset & !3;
        if size == 4 && offset == aligned {
            self.write_dword(aligned, val as u32);
            return;
        }
        let shift = ((offset & 3) * 8) as u32;
        let byte_mask: u32 = match size {
            1 => 0xffu32.checked_shl(shift).unwrap_or(0),
            2 => 0xffffu32.checked_shl(shift).unwrap_or(0),
            _ => u32::MAX,
        };
        let shifted = (val as u32).checked_shl(shift).unwrap_or(0) & byte_mask;
        let mut jobs = Vec::new();
        let need_purge = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let merged = if Self::is_rw1c_reg(aligned) {
                // Never accidentally clear unwritten RW1C bits during sub-dword writes.
                shifted
            } else {
                let cur = self.read_dword_locked(&st, aligned);
                (cur & !byte_mask) | shifted
            };
            self.write_dword_locked(&mut st, aligned, merged, &mut jobs)
        };
        if need_purge {
            self.purge_stale_worker_jobs();
        }
        if !jobs.is_empty() {
            self.dispatch_async_jobs(jobs);
        }
    }

    fn on_command_changed(&self, command: u16) {
        self.shared.intx_disabled.store((command & PCI_COMMAND_INTX_DISABLE) != 0, Ordering::Release);
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.reconcile_irq_locked(&mut st, false);
    }

    fn reset(&self) {
        self.shared.msi.reset();
        self.shared.intx_disabled.store(false, Ordering::Release);
        *self.pci_cfg.lock().unwrap_or_else(|e| e.into_inner()) = PciConfigRegs::new(self.num_ports);
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.reset_hba_locked(&mut st);
        }
        self.purge_stale_worker_jobs();
    }

    /// `reset` cancels a command between two chunks and doesn't wait for the host's I/O, as the guest
    /// resets its HBA from a vCPU and the disc can be slow. That I/O reaches guest memory no more, but a
    /// write of it can still land on the disk.
    fn wait_quiet(&self, timeout: Duration) -> Result<(), String> {
        self.wait_running(timeout, || false).map_err(|err| {
            let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let disk = st.ports[0].disk.as_ref().map(disk::AtaDisk::backend);
            disk.map_or(err, |disk| format!("a request of the disk {} has not ended", disk.serial()))
        })
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_atapi;
#[cfg(test)]
mod tests_disk;
#[cfg(test)]
mod tests_harness;
