// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux `x86_64` [`VmControlTarget`] implementation and quiescent `EventPoller`-based
//! `SIGTERM`/`SIGINT` signal watcher for `guesthouse-vmm`.

use std::io::ErrorKind;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};

use crate::arch::x86_64::{Ich9PmDevice, X86PFlash};
use crate::control::held::InputOrder;
use crate::devices::AcpiGed;
use crate::devices::ramfb::RamFb;
use crate::devices::vmbus::HvTimeSync;
use crate::hypervisor::kvm::KvmVmCoordinator;
use crate::hypervisor::kvm::reset::ResetCause;
use crate::machine::DiskController;
use crate::machine::disks::{pause::flush_disks, saves};
use crate::machine::input::MachineInputRouter;
use crate::machine::linux_x86_64::AssembledQ35Platform;
use crate::os::{EventPoller, PollEvent, create_nonblocking_pipe};
use crate::pci::{AhciPci, HdaPci, KosmBusPci, NvmePci, XhciPci};
use crate::psci::ExitReason;
use crate::sandbox::SandboxReport;
use crate::storage::last_saves::LastSaves;
use crate::storage::patience::PAUSE_PATIENCE;
use crate::traits::{AccelStats, BlockStats, DiscError, VmControlTarget, VmStatus, VmmInputEvent};
use crate::virtio::VirtioBlkDevice;

static LINUX_SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_linux_termination_signal(_sig: libc::c_int) {
    let fd = LINUX_SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is a non-blocking pipe write end.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

/// Runtime control-plane target wired to `<run_dir>/vmm.sock` on Linux `x86_64` KVM.
pub(crate) struct LinuxControlTarget {
    pub(crate) coord: Arc<KvmVmCoordinator>,
    pub(crate) acpi_ged: Arc<AcpiGed>,
    pub(crate) ich9_pm: Arc<Ich9PmDevice>,
    pub(crate) pflash1: Option<Arc<X86PFlash>>,
    /// The controller the machine's own disk is on. That disk is the first of its kind in the lists below.
    pub(crate) primary_disk: Option<DiskController>,
    pub(crate) nvme_primary: Option<Arc<NvmePci>>,
    pub(crate) nvme_extras: Vec<Arc<NvmePci>>,
    pub(crate) blk_devices: Vec<Arc<VirtioBlkDevice>>,
    pub(crate) sata_disks: Vec<Arc<AhciPci>>,
    pub(crate) ahci: Option<Arc<AhciPci>>,
    pub(crate) xhci: Option<Arc<XhciPci>>,
    pub(crate) sound: Option<Arc<HdaPci>>,
    pub(crate) usb_helper: Option<Arc<kosm_bus_host::UsbHelperClient>>,
    pub(crate) kosm_bus: Option<Arc<KosmBusPci>>,
    pub(crate) timesync: Option<Arc<HvTimeSync>>,
    pub(crate) link_bus: Option<Arc<KosmBusPci>>,
    pub(crate) ramfb: Option<Arc<RamFb>>,
    pub(crate) input: MachineInputRouter,
    pub(crate) mixer: Mutex<(u8, bool)>,
    pub(crate) sandbox_report: Arc<OnceLock<SandboxReport>>,
}

pub(crate) fn last_saves(
    platform: &AssembledQ35Platform,
    nvram: Option<&Arc<X86PFlash>>,
) -> Result<Arc<LastSaves>, String> {
    saves::last_saves(
        platform.nvme_primary.iter().chain(&platform.nvme_extras),
        &platform.blk_devices,
        &platform.sata_disks,
        nvram.cloned().map(|nvram| move || nvram.flush()),
        platform.tpm_crb.as_ref(),
    )
}

impl LinuxControlTarget {
    /// Returns `true` when `ramfb` is installed and has an active guest framebuffer configuration.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn ramfb_active(&self) -> bool {
        self.ramfb.as_ref().is_some_and(|fb| fb.current_config().is_some())
    }
}

/// Bytes read from the machine's own disk and written to it, whatever other disks there are.
fn primary_disk_bytes(
    primary: DiskController,
    nvme: Option<&Arc<NvmePci>>,
    virtio: &[Arc<VirtioBlkDevice>],
    sata: &[Arc<AhciPci>],
) -> Option<(u64, u64)> {
    match primary {
        DiskController::Nvme => nvme.map(|disk| (disk.rd_bytes(), disk.wr_bytes())),
        DiskController::Virtio => virtio.first().map(|disk| (disk.rd_bytes(), disk.wr_bytes())),
        DiskController::Sata => sata.first()?.disk_bytes(),
    }
}

impl VmControlTarget for LinuxControlTarget {
    fn status(&self) -> VmStatus {
        self.coord.status()
    }

    fn stop(&self) -> Result<(), String> {
        // 1. Synchronously pause all KVM vCPUs and freeze `KvmVmClock` (`KVM_GET_CLOCK`).
        self.coord.stop().map_err(|e| e.to_string())?;
        if let Some(sound) = &self.sound {
            sound.set_paused(true);
        }
        // 2. Flush all block devices (NVMe + virtio-blk) and optional OVMF NVRAM.
        let nvme = self.nvme_primary.iter().chain(&self.nvme_extras);
        let mut errors = flush_disks(PAUSE_PATIENCE, nvme, &self.blk_devices, &self.sata_disks);
        if let Some(nvram) = &self.pflash1
            && let Err(err) = nvram.flush()
        {
            errors.push(format!("flush OVMF NVRAM failed: {err}"));
        }
        // 3. Notify Kosm-Bus and park the `ramfb` publisher (0 idle wakeups while paused).
        for kb in self.kosm_bus.iter().chain(&self.link_bus) {
            kb.vm_state_change(false);
        }
        if let Some(ref fb) = self.ramfb {
            fb.set_paused(true);
        }
        if !errors.is_empty() {
            return Err(format!("VM remains paused: {}", errors.join(", ")));
        }
        Ok(())
    }

    fn cont(&self) -> Result<(), String> {
        let was_paused = self.coord.status().paused;
        // 1. Restore `KvmVmClock` (`KVM_SET_CLOCK`) and resume all KVM vCPUs.
        self.coord.cont().map_err(|e| e.to_string())?;
        // 2. Strictly AFTER `cont()` refreshes clock offset, notify Kosm-Bus and resume `ramfb`.
        for kb in self.kosm_bus.iter().chain(&self.link_bus) {
            kb.vm_state_change(true);
        }
        if let Some(ref fb) = self.ramfb {
            fb.set_paused(false);
        }
        if let Some(sound) = &self.sound {
            sound.set_paused(false);
        }
        // 3. The guest's wall clock is behind now. A `cont` on a running VM must not touch it.
        if was_paused && let Some(ref timesync) = self.timesync {
            timesync.resumed();
        }
        Ok(())
    }

    fn powerdown(&self) -> Result<(), String> {
        // Trigger both ACPI GED (`ACPI0013`, GSI 10 -> `Notify(\_SB.PWRB, 0x80)`) and fixed-HW
        // ICH9 PM1 power-button (`SCI`, GSI 9) so Linux and Windows guests shut down cleanly.
        self.acpi_ged.trigger_powerdown();
        self.ich9_pm.power_button();
        Ok(())
    }

    fn reset(&self) -> Result<(), String> {
        // Like QEMU, acknowledge once the reset is latched: from here on no old guest code runs.
        // The machine thread carries it out, whether the VM is running or stopped.
        if self.coord.is_shutting_down() {
            return Err("the VM is shutting down".to_string());
        }
        self.coord.request_reset(ResetCause::Host);
        Ok(())
    }

    fn quit(&self) {
        self.coord.request_shutdown(ExitReason::Quit);
    }

    fn send_key(&self, qcode: &str) -> Result<(), String> {
        self.input.send_key(qcode)
    }

    fn has_relative_mouse(&self) -> bool {
        self.input.has_relative_mouse()
    }

    fn select_pointer(&self, relative: bool) -> Result<(), String> {
        self.input.select_pointer(relative)
    }

    fn send_input(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        self.input.send_input(events)
    }

    fn input_order(&self) -> Option<Arc<InputOrder>> {
        Some(Arc::clone(&self.input.order))
    }

    fn block_stats(&self) -> BlockStats {
        let (nvme, virtio, sata) = (self.nvme_primary.as_ref(), &self.blk_devices, &self.sata_disks);
        let moved = self.primary_disk.and_then(|primary| primary_disk_bytes(primary, nvme, virtio, sata));
        let (rd, wr) = moved.unwrap_or_default();
        let cd_rd = self
            .xhci
            .as_ref()
            .filter(|x| x.has_cdrom())
            .map(|x| x.cd_rd_bytes())
            .or_else(|| self.ahci.as_ref().map(|a| a.cd_rd_bytes()))
            .unwrap_or(0);
        BlockStats { hd_wr_bytes: wr, hd_rd_bytes: rd, cd_rd_bytes: cd_rd }
    }

    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc(path.map(Path::new), force).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.change_disc(0, path.map(Path::new), force)
    }

    fn change_disc_fd(&self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc_fd(fd, force);
        }
        let Some(ref ahci) = self.ahci else {
            return Err(DiscError::Unsupported("disc drive is not attached".to_string()));
        };
        ahci.change_disc_fd(fd, force)
    }

    fn eject_disc(&self) -> Result<(), String> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.eject_disc(false).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.eject_disc(0, false)
    }

    fn usb_list(&self) -> Vec<String> {
        self.xhci.as_ref().map(|x| x.usb_list()).unwrap_or_default()
    }

    fn usb_attach(&self, device_id: &str, vendor_id: u16, product_id: u16) -> Result<(), String> {
        let (Some(xhci), Some(client)) = (self.xhci.as_ref(), self.usb_helper.as_ref()) else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.attach_passthrough(client, device_id, vendor_id, product_id).map(|_| ())
    }

    fn usb_detach(&self, device_id: &str) -> Result<(), String> {
        let Some(xhci) = self.xhci.as_ref() else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.detach_passthrough(device_id)
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        if let Some(ref kb) = self.kosm_bus
            && let Some(state) = kb.audio_mixer(desired)
        {
            return Ok(state);
        }
        let mut g = self.mixer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((lvl, muted)) = desired {
            *g = (lvl, muted);
        }
        Ok(*g)
    }

    fn accel_stats(&self) -> AccelStats {
        self.coord.accel_stats()
    }

    fn vcpu_threads(&self) -> Result<Vec<u32>, String> {
        self.coord.vcpu_thread_ids().ok_or_else(|| "a vCPU has no thread".to_string())
    }

    fn tso_enabled(&self) -> bool {
        true
    }

    fn sandbox_status(&self) -> (&'static str, Vec<String>) {
        match self.sandbox_report.get() {
            Some(r) => (r.state, r.reasons.iter().map(|s| (*s).to_string()).collect()),
            None => ("unknown", Vec::new()),
        }
    }
}

/// Async-signal-safe `SIGTERM` / `SIGINT` watcher backed by a self-pipe and [`EventPoller`]
/// (`timeout = None` -> 0 idle wakeups/s).
pub(crate) struct LinuxSignalWatcher {
    write_fd: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl LinuxSignalWatcher {
    pub(crate) fn install(coord: Arc<KvmVmCoordinator>) -> std::io::Result<Self> {
        let (read_fd, write_fd) = create_nonblocking_pipe()?;
        let poller = EventPoller::new()?;
        let read_raw = read_fd.as_raw_fd();
        poller.register(read_raw, read_raw as u64, true, false)?;

        let thread = thread::Builder::new().name("signal-watch".into()).spawn(move || {
            let mut events = [PollEvent::default(); 4];
            let mut buf = [0u8; 16];
            'outer: loop {
                match poller.wait(&mut events, None) {
                    Ok(0) => continue,
                    Ok(_) => {}
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
                loop {
                    // SAFETY: `read_fd` is a valid owned non-blocking pipe read end.
                    let n = unsafe { libc::read(read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        if err.kind() == ErrorKind::WouldBlock {
                            break;
                        }
                        break 'outer;
                    }
                    if n == 0 {
                        break 'outer;
                    }
                    for &b in &buf[..n as usize] {
                        if b == 2 {
                            break 'outer;
                        }
                        if b == 1 {
                            coord.request_shutdown(ExitReason::Quit);
                            break 'outer;
                        }
                    }
                }
            }
        })?;

        // Publish pipe fd and install handlers strictly AFTER thread spawn succeeds.
        LINUX_SIGNAL_PIPE_WR.store(write_fd.as_raw_fd(), Ordering::Release);
        // SAFETY: `handle_linux_termination_signal` only executes async-signal-safe `write(2)`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_linux_termination_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }

        Ok(Self { write_fd, thread: Some(thread) })
    }
}

impl Drop for LinuxSignalWatcher {
    fn drop(&mut self) {
        LINUX_SIGNAL_PIPE_WR.store(-1, Ordering::Release);
        // SAFETY: restoring `SIG_DFL` for `SIGTERM` and `SIGINT`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
        let sentinel = [2u8; 1];
        // SAFETY: non-blocking write of sentinel byte 2 to wake `EventPoller`.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), sentinel.as_ptr().cast(), 1) };
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::arch::x86_64::layout::{GSI_ACPI_GED, GSI_ACPI_SCI, X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE};
    use crate::arch::x86_64::pm::x86_acpi_ged;
    use crate::arch::x86_64::serial::Com1Serial;
    use crate::control::dispatch_rpc;
    use crate::devices::FwCfg;
    use crate::devices::ramfb::{DRM_FORMAT_XRGB8888, RAMFB_FW_CFG_FILE, RamFbConfig, RamFbFrameSink};
    use crate::error::VmmError;
    use crate::mem::GuestMemory;
    use crate::pio::PioDevice;
    use crate::sandbox::SandboxStatus;
    use crate::traits::{IrqChip, MmioDevice, MsiMessage, VmClock};

    struct FailingDisk;

    impl crate::storage::BlockBackend for FailingDisk {
        fn capacity_bytes(&self) -> u64 {
            1 << 20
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
            "flush-error"
        }
        unsafe fn readv(&self, _: u64, _: &mut [(*mut u8, usize)]) -> std::io::Result<()> {
            unreachable!()
        }
        unsafe fn writev(&self, _: u64, _: &[(*const u8, usize)]) -> std::io::Result<()> {
            unreachable!()
        }
        fn flush(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected I/O error"))
        }
        fn discard(&self, _: u64, _: u64) -> std::io::Result<()> {
            unreachable!()
        }
        fn write_zeroes(&self, _: u64, _: u64, _: bool) -> std::io::Result<()> {
            unreachable!()
        }
    }

    #[derive(Default)]
    struct RecordingIrqChip {
        lines: Mutex<Vec<(u32, bool)>>,
    }

    impl RecordingIrqChip {
        fn take_lines(&self) -> Vec<(u32, bool)> {
            std::mem::take(&mut *self.lines.lock().unwrap())
        }
    }

    impl IrqChip for RecordingIrqChip {
        fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
            self.lines.lock().unwrap().push((irq, level));
            Ok(())
        }

        fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
            Ok(())
        }
    }

    struct MockClock {
        paused_calls: AtomicUsize,
        resumed_calls: AtomicUsize,
        now_ns: AtomicU64,
    }

    impl MockClock {
        fn new() -> Self {
            Self {
                paused_calls: AtomicUsize::new(0),
                resumed_calls: AtomicUsize::new(0),
                now_ns: AtomicU64::new(10_000),
            }
        }
    }

    impl VmClock for MockClock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            self.paused_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.now_ns.load(Ordering::SeqCst))
        }

        fn resume_clock(&self, _paused_at: u64) -> Result<(), VmmError> {
            self.resumed_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn clock_offset(&self) -> u64 {
            0
        }
    }

    struct CountingSink {
        frames: AtomicUsize,
    }

    impl RamFbFrameSink for CountingSink {
        fn publish_frame(&self, _width: u32, _height: u32, _stride: u32, _fourcc: u32, _pixels: &[u8]) {
            self.frames.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn write_fw_cfg_ramfb(fw: &FwCfg, mem: &GuestMemory, cfg: &RamFbConfig) {
        // Locate `etc/ramfb` selector via FW_CFG_FILE_DIR (0x0019).
        fw.select_selector(0x0019);
        let count = u32::from_be(fw.read_data_bytes(4) as u32);
        let mut sel = None;
        for _ in 0..count {
            let mut entry = [0u8; 64];
            for chunk in entry.as_chunks_mut::<8>().0 {
                chunk.copy_from_slice(&fw.read_data_bytes(8).to_le_bytes());
            }
            let file_sel = u16::from_be_bytes([entry[4], entry[5]]);
            let name_end = entry[8..].iter().position(|&b| b == 0).unwrap_or(56);
            if &entry[8..8 + name_end] == RAMFB_FW_CFG_FILE.as_bytes() {
                sel = Some(file_sel);
                break;
            }
        }
        let sel = sel.expect("etc/ramfb entry present");
        let wire = cfg.encode();
        let data_gpa = 0x2000u64;
        let desc_gpa = 0x3000u64;
        mem.write_bytes(data_gpa, &wire).unwrap();
        let ctrl = (u32::from(sel) << 16) | 0x08 | 0x10; // SELECT | WRITE
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&ctrl.to_be_bytes());
        desc[4..8].copy_from_slice(&(wire.len() as u32).to_be_bytes());
        desc[8..16].copy_from_slice(&data_gpa.to_be_bytes());
        mem.write_bytes(desc_gpa, &desc).unwrap();
        fw.write(0x10, 8, desc_gpa.to_be());
    }

    #[test]
    fn the_disk_that_is_counted_is_the_machines_own_and_not_one_beside_it() {
        let mem = Arc::new(GuestMemory::new(1 << 20).unwrap());
        let irq = Arc::new(RecordingIrqChip::default());
        let sata = AhciPci::with_disk(crate::pci::PciBdf::new(0, 2, 0), 18, Arc::new(FailingDisk), mem, irq)
            .unwrap();
        sata.count_disk_bytes(3, 4);
        let (sata, virtio) = ([Arc::new(sata)], [Arc::new(VirtioBlkDevice::new(Arc::new(FailingDisk), 1))]);
        let bytes = |primary| primary_disk_bytes(primary, None, &virtio, &sata);
        assert_eq!(bytes(DiskController::Sata), Some((3, 4)));
        assert_eq!(bytes(DiskController::Virtio), Some((0, 0)));
        assert_eq!(bytes(DiskController::Nvme), None);
    }

    #[test]
    fn linux_control_target_drives_status_stop_cont_ramfb_powerdown_input_audio_and_quit() {
        let mem = Arc::new(
            GuestMemory::new_split(X86_LOW_RAM_BASE, 0x10_0000, X86_HIGH_RAM_BASE, 0x10_0000).unwrap(),
        );
        let irq = Arc::new(RecordingIrqChip::default());
        let clock = Arc::new(MockClock::new());
        let coord = Arc::new(KvmVmCoordinator::new(2, Arc::clone(&clock) as Arc<dyn VmClock>));
        let acpi_ged = Arc::new(x86_acpi_ged(Arc::clone(&irq) as Arc<dyn IrqChip>));
        let ich9_pm = Arc::new(Ich9PmDevice::new(Arc::clone(&irq) as Arc<dyn IrqChip>, Arc::new(|| {})));
        let com1 = Arc::new(Com1Serial::new(Arc::clone(&irq) as Arc<dyn IrqChip>, None).unwrap());
        let fw_cfg = Arc::new(FwCfg::new(2, Arc::clone(&mem)));
        let sink = Arc::new(CountingSink { frames: AtomicUsize::new(0) });
        let ramfb = RamFb::install(&fw_cfg, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);
        let mut publisher = ramfb.start_publisher(120);

        let sandbox_report = Arc::new(OnceLock::new());
        let _ = sandbox_report.set(SandboxReport::from_status(&SandboxStatus::Applied { unlink_rules: 0 }));

        let nvme =
            || Arc::new(NvmePci::new(Default::default(), Arc::new(FailingDisk), mem.clone(), irq.clone()));
        let target = LinuxControlTarget {
            coord: Arc::clone(&coord),
            acpi_ged: Arc::clone(&acpi_ged),
            ich9_pm: Arc::clone(&ich9_pm),
            pflash1: None,
            primary_disk: Some(DiskController::Nvme),
            nvme_primary: Some(nvme()),
            nvme_extras: vec![nvme()],
            blk_devices: vec![Arc::new(VirtioBlkDevice::new(Arc::new(FailingDisk), 1))],
            sata_disks: Vec::new(),
            ahci: None,
            xhci: None,
            sound: None,
            usb_helper: None,
            kosm_bus: None,
            timesync: None,
            link_bus: None,
            ramfb: Some(Arc::clone(&ramfb)),
            input: MachineInputRouter::with_com1(None, None, Arc::clone(&com1)),
            mixer: Mutex::new((204, false)),
            sandbox_report,
        };

        // 1. Status & sandbox RPC check.
        assert!(!target.ramfb_active());
        let (st_json, quit_flag) = dispatch_rpc(&json!({"op": "status"}), &target);
        assert!(!quit_flag);
        assert_eq!(st_json["ok"], true);
        assert_eq!(st_json["running"], true);
        assert_eq!(st_json["paused"], false);
        assert_eq!(st_json["cpus"], 2);
        assert_eq!(st_json["tso"], true);
        assert_eq!(st_json["sandbox"], "applied");

        // 2. Configure ramfb framebuffer -> becomes active and publishes initial frame.
        let fb_gpa = 0x1_0000u64;
        mem.write_bytes(fb_gpa, &[0x11u8; 16]).unwrap();
        write_fw_cfg_ramfb(
            &fw_cfg,
            &mem,
            &RamFbConfig {
                addr: fb_gpa,
                fourcc: DRM_FORMAT_XRGB8888,
                flags: 0,
                width: 2,
                height: 2,
                stride: 8,
            },
        );
        assert!(target.ramfb_active());
        for _ in 0..50 {
            if sink.frames.load(Ordering::SeqCst) >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sink.frames.load(Ordering::SeqCst) >= 1, "ramfb should publish initial frame");

        // 3. Every device flush runs. Even on error the clock and ramfb stay paused.
        let err = target.stop().unwrap_err();
        for disk in ["NVMe 0", "NVMe 1", "virtio-blk 0"] {
            assert!(err.contains(&format!("flush {disk} failed: injected I/O error")), "{err}");
        }
        assert!(target.status().paused);
        assert_eq!(clock.paused_calls.load(Ordering::SeqCst), 1);
        let frames_while_paused = sink.frames.load(Ordering::SeqCst);
        mem.write_bytes(fb_gpa, &[0x22u8; 16]).unwrap();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            sink.frames.load(Ordering::SeqCst),
            frames_while_paused,
            "ramfb must not publish frames while VM is stopped"
        );

        // 4. cont() resumes KVM clock AND resumes ramfb publisher (new frame is published).
        target.cont().unwrap();
        assert!(target.status().running);
        assert_eq!(clock.resumed_calls.load(Ordering::SeqCst), 1);
        for _ in 0..50 {
            if sink.frames.load(Ordering::SeqCst) > frames_while_paused {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sink.frames.load(Ordering::SeqCst) > frames_while_paused, "ramfb must resume after cont()");

        // 5. powerdown() triggers both ACPI GED (GSI 10) and ICH9 PM1 SCI (GSI 9 when enabled).
        ich9_pm.pio_write(2, 2, 1 << 8); // enable PM1_EN.PWRBTN
        let _ = irq.take_lines();
        target.powerdown().unwrap();
        let events = irq.take_lines();
        assert!(
            events.contains(&(GSI_ACPI_GED, true)),
            "expected ACPI GED GSI {GSI_ACPI_GED} assertion, got {events:?}"
        );
        assert!(
            events.contains(&(GSI_ACPI_SCI, true)),
            "expected ICH9 PM SCI GSI {GSI_ACPI_SCI} assertion, got {events:?}"
        );

        // 6. send_key routes into COM1 RX.
        target.send_key("ret").unwrap();
        assert_eq!(com1.rx_pending(), 1);
        assert_eq!(com1.pio_read(0, 1), u32::from(b'\r'));

        // 7. audio_mixer roundtrip.
        assert_eq!(target.audio_mixer(None).unwrap(), (204, false));
        assert_eq!(target.audio_mixer(Some((120, true))).unwrap(), (120, true));
        assert_eq!(target.audio_mixer(None).unwrap(), (120, true));

        // 7b. reset() latches a warm reset without ending the VM or changing its reported state.
        let (reset_rep, reset_quit) = dispatch_rpc(&json!({"op": "reset"}), &target);
        assert!(!reset_quit);
        assert_eq!(reset_rep["ok"], true, "unexpected reset reply: {reset_rep}");
        assert_eq!(coord.wait_for_reset(), Some(ResetCause::Host));
        assert!(target.status().running, "reset() must leave the VM running");
        assert_eq!(coord.exit_reason(), None, "reset() must not latch shutdown");

        // 8. quit() latches ExitReason::Quit on coordinator.
        target.quit();
        assert_eq!(coord.exit_reason(), Some(ExitReason::Quit));
        assert!(!target.status().running);

        publisher.stop();
    }

    #[test]
    fn linux_control_target_usb_passthrough_rpcs_attach_list_and_detach() {
        use kosm_bus_host::{
            UsbControlReply, UsbDeviceSpeed, UsbHelperClient, UsbHelperConfig, UsbHelperServer,
            UsbHostBackend, UsbTransferReply,
        };

        use crate::pci::{PciBdf, XhciConfig};

        struct MockUsbBackend(Mutex<Vec<u32>>);

        impl UsbHostBackend for MockUsbBackend {
            fn open(&self, _id: &str, vid: u16, pid: u16) -> Result<(u32, UsbDeviceSpeed), String> {
                assert_eq!((vid, pid), (0x1050, 0x0407));
                Ok((7, UsbDeviceSpeed::High))
            }

            fn close(&self, handle: u32) {
                self.0.lock().unwrap().push(handle);
            }

            fn reset(&self, _handle: u32) -> Result<(), String> {
                Ok(())
            }

            fn control(
                &self,
                _handle: u32,
                _setup: [u8; 8],
                _data_out: &[u8],
            ) -> Result<UsbControlReply, String> {
                Ok(UsbControlReply::Ack)
            }

            fn transfer(
                &self,
                _handle: u32,
                _ep_addr: u8,
                _data_out: &[u8],
                _max_in_len: usize,
            ) -> Result<UsbTransferReply, String> {
                Ok(UsbTransferReply::Nak)
            }
        }

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("usb-sup.sock");
        let backend = Arc::new(MockUsbBackend(Mutex::new(Vec::new())));
        let mut srv = UsbHelperServer::start(UsbHelperConfig {
            socket_path: sock.clone(),
            backend: Arc::clone(&backend) as Arc<dyn UsbHostBackend>,
        })
        .unwrap();
        let client = Arc::new(UsbHelperClient::connect(&sock).unwrap());

        let mem = Arc::new(
            GuestMemory::new_split(X86_LOW_RAM_BASE, 0x10_0000, X86_HIGH_RAM_BASE, 0x10_0000).unwrap(),
        );
        let irq = Arc::new(RecordingIrqChip::default());
        let clock = Arc::new(MockClock::new());
        let coord = Arc::new(KvmVmCoordinator::new(1, clock));
        let acpi_ged = Arc::new(x86_acpi_ged(Arc::clone(&irq) as Arc<dyn IrqChip>));
        let ich9_pm = Arc::new(Ich9PmDevice::new(Arc::clone(&irq) as Arc<dyn IrqChip>, Arc::new(|| {})));
        let com1 = Arc::new(Com1Serial::new(Arc::clone(&irq) as Arc<dyn IrqChip>, None).unwrap());
        let xhci = Arc::new(
            XhciPci::new(
                XhciConfig { bdf: PciBdf::new(0, 7, 0), intx_intid: 19, ..Default::default() },
                Arc::clone(&mem),
                Arc::clone(&irq) as Arc<dyn IrqChip>,
            )
            .unwrap(),
        );
        let nvram = Arc::new(X86PFlash::from_bytes_nvram(vec![0xffu8; 4096], true));

        let target = LinuxControlTarget {
            coord,
            acpi_ged,
            ich9_pm,
            pflash1: Some(nvram),
            primary_disk: None,
            nvme_primary: None,
            nvme_extras: Vec::new(),
            blk_devices: Vec::new(),
            sata_disks: Vec::new(),
            ahci: None,
            xhci: Some(Arc::clone(&xhci)),
            sound: None,
            usb_helper: Some(Arc::clone(&client)),
            kosm_bus: None,
            timesync: None,
            link_bus: None,
            ramfb: None,
            input: MachineInputRouter::with_com1(None, Some(Arc::clone(&xhci)), com1),
            mixer: Mutex::new((204, false)),
            sandbox_report: Arc::new(OnceLock::new()),
        };

        // Initially empty.
        let (list0, _) = dispatch_rpc(&json!({"op": "usb_list"}), &target);
        assert_eq!(list0, json!({"ok": true, "devices": []}));

        // Attach via JSON RPC.
        let (attach_rep, _) = dispatch_rpc(
            &json!({"op": "usb_attach", "device_id": "usb-1-2", "vendor_id": 0x1050, "product_id": 0x0407}),
            &target,
        );
        assert_eq!(attach_rep["ok"], true);
        assert_eq!(target.usb_list(), vec!["usb-1-2"]);

        let (list1, _) = dispatch_rpc(&json!({"op": "usb_list"}), &target);
        assert_eq!(list1, json!({"ok": true, "devices": ["usb-1-2"]}));

        // Duplicate attach fails cleanly.
        assert!(target.usb_attach("usb-1-2", 0x1050, 0x0407).is_err());

        // Detach via JSON RPC closes backend handle.
        let (detach_rep, _) = dispatch_rpc(&json!({"op": "usb_detach", "device_id": "usb-1-2"}), &target);
        assert_eq!(detach_rep["ok"], true);
        assert!(target.usb_list().is_empty());
        assert_eq!(*backend.0.lock().unwrap(), vec![7]);

        // Detaching unknown device fails cleanly.
        let (detach_err, _) = dispatch_rpc(&json!({"op": "usb_detach", "device_id": "usb-missing"}), &target);
        assert_eq!(detach_err["ok"], false);

        // stop() flushes X86PFlash cleanly.
        target.stop().unwrap();
        target.cont().unwrap();

        drop(target);
        drop(client);
        srv.shutdown();
    }
}
