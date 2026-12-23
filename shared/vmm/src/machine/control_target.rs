// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Runtime `VmControlTarget` implementation and async-signal-safe `SIGTERM`/`SIGINT` watcher
//! for `guesthouse-vmm`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use crate::devices::{AcpiGed, Ged};
use crate::firmware::PFlashNvram;
use crate::hypervisor::hvf::VcpuManager;
use crate::machine::disks::pause::flush_disks;
use crate::machine::input::MachineInputRouter;
use crate::mem::GuestMemory;
use crate::pci::{AhciPci, KosmBusPci, NvmePci, PvgFwdPci, XhciPci};
use crate::psci::ExitReason;
use crate::sandbox::SandboxReport;
use crate::storage::patience::PAUSE_PATIENCE;
use crate::traits::{AccelStats, BlockStats, DiscError, VmControlTarget, VmStatus, VmmInputEvent};
use crate::virtio::VirtioBlkDevice;

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is non-blocking.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

pub(super) struct MachineControlTarget {
    pub(super) vcpus: Arc<VcpuManager>,
    pub(super) ram: Arc<GuestMemory>,
    pub(super) ged: Arc<Ged>,
    pub(super) acpi_ged: Option<Arc<AcpiGed>>,
    pub(super) pflash1: Arc<PFlashNvram>,
    pub(super) nvme_primary: Option<Arc<NvmePci>>,
    pub(super) nvme_extras: Vec<Arc<NvmePci>>,
    pub(super) blk_devices: Vec<Arc<VirtioBlkDevice>>,
    pub(super) ahci: Option<Arc<AhciPci>>,
    pub(super) xhci: Option<Arc<XhciPci>>,
    pub(super) usb_helper: Option<Arc<kosm_bus_host::UsbHelperClient>>,
    pub(super) pvg_fwd: Option<Arc<PvgFwdPci>>,
    pub(super) kosm_bus: Option<Arc<KosmBusPci>>,
    pub(super) input: MachineInputRouter,
    pub(super) mixer: Mutex<(u8, bool)>,
    pub(super) sandbox_report: Arc<OnceLock<SandboxReport>>,
}

impl VmControlTarget for MachineControlTarget {
    fn status(&self) -> VmStatus {
        self.vcpus.status()
    }

    fn guest_ram_resident_bytes(&self) -> Option<u64> {
        self.ram.resident_bytes()
    }

    fn stop(&self) -> Result<(), String> {
        // 1. Synchronously pause all vCPUs.
        self.vcpus.stop()?;
        // 2. Flush all block devices (NVMe + virtio-blk) and persistent UEFI NVRAM. The machine stands still
        //    whatever comes of it, and the host takes an error for a machine that runs on.
        let nvme = self.nvme_primary.iter().chain(&self.nvme_extras);
        for error in flush_disks(PAUSE_PATIENCE, nvme, &self.blk_devices, &[]) {
            eprintln!("guesthouse-vmm: a pause did not save everything: {error}");
        }
        if let Err(e) = self.pflash1.sync() {
            eprintln!("guesthouse-vmm: a pause did not save everything: flush NVRAM: {e}");
        }
        // 3. Notify Kosm-Bus and pvg-fwd that the VM is paused.
        if let Some(ref kb) = self.kosm_bus {
            kb.vm_state_change(false);
        }
        if let Some(ref pvg) = self.pvg_fwd {
            pvg.vm_state_change(false);
        }
        Ok(())
    }

    fn cont(&self) -> Result<(), String> {
        // 1. Resume all vCPUs and advance `vtimer_offset` for the paused interval.
        self.vcpus.cont()?;
        // 2. Strictly AFTER `vtimer_offset` is updated, resync pvg-fwd and Kosm-Bus clocks.
        if let Some(ref pvg) = self.pvg_fwd {
            pvg.vm_state_change(true);
        }
        if let Some(ref kb) = self.kosm_bus {
            kb.vm_state_change(true);
        }
        Ok(())
    }

    fn powerdown(&self) -> Result<(), String> {
        if let Some(ref ag) = self.acpi_ged {
            ag.trigger_powerdown();
        }
        self.ged.trigger_powerdown();
        Ok(())
    }

    fn reset(&self) -> Result<(), String> {
        self.vcpus.request_shutdown(ExitReason::Reset);
        Ok(())
    }

    fn quit(&self) {
        self.vcpus.request_shutdown(ExitReason::Quit);
    }

    fn send_key(&self, qcode: &str) -> Result<(), String> {
        self.input.send_key(qcode)
    }

    fn send_input(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        self.input.send_input(events)
    }

    fn block_stats(&self) -> BlockStats {
        let mut wr = 0u64;
        let mut rd = 0u64;
        if let Some(ref nvme) = self.nvme_primary {
            wr = nvme.wr_bytes();
            rd = nvme.rd_bytes();
        } else if let Some(primary) = self.blk_devices.first() {
            wr = primary.wr_bytes();
            rd = primary.rd_bytes();
        }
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
        let mut g = self.mixer.lock().unwrap();
        if let Some((lvl, muted)) = desired {
            *g = (lvl, muted);
        }
        Ok(*g)
    }

    fn accel_stats(&self) -> AccelStats {
        self.vcpus.accel_stats()
    }

    fn tso_enabled(&self) -> bool {
        self.vcpus.tso_enabled()
    }

    fn sandbox_status(&self) -> (&'static str, Vec<String>) {
        match self.sandbox_report.get() {
            Some(r) => (r.state, r.reasons.iter().map(|s| (*s).to_string()).collect()),
            None => ("unknown", Vec::new()),
        }
    }
}

pub(super) struct SignalWatcher {
    write_fd: OwnedFd,
    thread: Option<thread::JoinHandle<()>>,
}

impl SignalWatcher {
    pub(super) fn install(vcpus: Arc<VcpuManager>) -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: valid 2-int array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: descriptors came from `pipe()`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        unsafe {
            let flags = libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let thread = thread::Builder::new()
            .name("signal-watch".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                loop {
                    // SAFETY: blocking read of 1 byte on owned read_fd.
                    let n = unsafe { libc::read(read_fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
                    if n < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if n == 0 || byte[0] == 2 {
                        // Normal shutdown sentinel.
                        break;
                    }
                    // Byte 1 = SIGTERM/SIGINT received -> clean VM quit.
                    vcpus.request_shutdown(ExitReason::Quit);
                    break;
                }
            })
            .ok()?;

        // Publish pipe fd and install handlers strictly AFTER thread spawn succeeds so a
        // failed spawn can never leave a closed fd published in `SIGNAL_PIPE_WR`.
        SIGNAL_PIPE_WR.store(write_fd.as_raw_fd(), Ordering::Release);
        // SAFETY: `handle_termination_signal` only calls async-signal-safe `write(2)`.
        unsafe {
            libc::signal(libc::SIGTERM, handle_termination_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, handle_termination_signal as *const () as libc::sighandler_t);
        }

        Some(Self { write_fd, thread: Some(thread) })
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        SIGNAL_PIPE_WR.store(-1, Ordering::Release);
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
        let sentinel = [2u8; 1];
        // SAFETY: non-blocking write to wake the watcher thread with sentinel 2.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), sentinel.as_ptr().cast(), 1) };
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
