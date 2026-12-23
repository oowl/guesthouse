// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the control socket asks of the machine.

use super::*;

/// Linux control operations are synchronous with the vCPU pause barrier. The
/// offset supplied to Kosm-Bus always reflects the most recent completed resume.
pub struct Arm64LinuxControlTarget {
    pub(super) coord: Arc<Arm64KvmCoordinator>,
    pub(super) platform: Arc<Arm64KvmAssembledTopology>,
    pub(super) transition: Mutex<()>,
    pub(super) input: MachineInputRouter,
    pub(super) mixer: Mutex<(u8, bool)>,
    pub(super) usb_helper: Option<Arc<UsbHelperClient>>,
    pub(super) sandbox_report: SandboxReport,
}

impl Arm64LinuxControlTarget {
    pub fn new(
        cfg: &MachineConfig,
        coord: Arc<Arm64KvmCoordinator>,
        platform: Arc<Arm64KvmAssembledTopology>,
        usb_helper: Option<Arc<UsbHelperClient>>,
        sandbox_report: SandboxReport,
    ) -> Self {
        let (kosm_bus, xhci) = (platform.kosm_bus.clone(), platform.xhci.clone());
        Self {
            coord,
            input: MachineInputRouter::with_xhci(kosm_bus, xhci, platform.pl011.clone()),
            platform,
            transition: Mutex::new(()),
            mixer: Mutex::new((cfg.audio_volume, cfg.audio_muted)),
            usb_helper,
            sandbox_report,
        }
    }

    fn notify_devices(&self, running: bool) {
        for kb in self.platform.kosm_bus.iter().chain(&self.platform.link_bus) {
            kb.vm_state_change(running);
        }
        if let Some(fb) = &self.platform.ramfb {
            fb.set_paused(!running);
        }
    }
}

impl VmControlTarget for Arm64LinuxControlTarget {
    fn status(&self) -> VmStatus {
        self.coord.status()
    }
    fn vcpu_threads(&self) -> Result<Vec<u32>, String> {
        self.coord.vcpu_thread_ids().ok_or_else(|| "a vCPU has no thread".to_string())
    }
    fn stop(&self) -> Result<(), String> {
        let _transition = self.transition.lock().unwrap();
        self.coord.stop().map_err(|e| e.to_string())?;
        self.notify_devices(false);
        self.platform.flush().map_err(|e| format!("VM remains paused: {e}"))
    }
    fn cont(&self) -> Result<(), String> {
        let _transition = self.transition.lock().unwrap();
        self.coord.cont().map_err(|e| e.to_string())?;
        self.notify_devices(true);
        Ok(())
    }
    fn powerdown(&self) -> Result<(), String> {
        self.platform.ged.trigger_powerdown();
        if let Some(ged) = &self.platform.acpi_ged {
            ged.trigger_powerdown();
        }
        Ok(())
    }
    fn reset(&self) -> Result<(), String> {
        self.coord.request_shutdown(ExitReason::Reset);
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
    fn input_order(&self) -> Option<Arc<crate::control::held::InputOrder>> {
        Some(self.input.order.clone())
    }
    fn block_stats(&self) -> BlockStats {
        let mut stats = BlockStats::default();
        for (wr, rd) in self
            .platform
            .nvme
            .iter()
            .map(|d| (d.wr_bytes(), d.rd_bytes()))
            .chain(self.platform.blk_devices.iter().map(|d| (d.wr_bytes(), d.rd_bytes())))
            .chain(self.platform.sata_disks.iter().filter_map(|d| d.disk_bytes()).map(|(rd, wr)| (wr, rd)))
        {
            stats.hd_wr_bytes = stats.hd_wr_bytes.saturating_add(wr);
            stats.hd_rd_bytes = stats.hd_rd_bytes.saturating_add(rd);
        }
        stats.cd_rd_bytes = self
            .platform
            .xhci
            .as_ref()
            .filter(|x| x.has_cdrom())
            .map(|x| x.cd_rd_bytes())
            .or_else(|| self.platform.ahci.as_ref().map(|a| a.cd_rd_bytes()))
            .unwrap_or(0);
        stats
    }
    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        if let Some(ref xhci) = self.platform.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc(path.map(Path::new), force).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.platform.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.change_disc(0, path.map(Path::new), force)
    }

    fn change_disc_fd(&self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        if let Some(ref xhci) = self.platform.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc_fd(fd, force);
        }
        let Some(ref ahci) = self.platform.ahci else {
            return Err(DiscError::Unsupported("disc drive is not attached".to_string()));
        };
        ahci.change_disc_fd(fd, force)
    }

    fn eject_disc(&self) -> Result<(), String> {
        if let Some(ref xhci) = self.platform.xhci
            && xhci.has_cdrom()
        {
            return xhci.eject_disc(false).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.platform.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.eject_disc(0, false)
    }

    fn usb_list(&self) -> Vec<String> {
        self.platform.xhci.as_ref().map(|x| x.usb_list()).unwrap_or_default()
    }

    fn usb_attach(&self, device_id: &str, vendor_id: u16, product_id: u16) -> Result<(), String> {
        let (Some(xhci), Some(client)) = (self.platform.xhci.as_ref(), self.usb_helper.as_ref()) else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.attach_passthrough(client, device_id, vendor_id, product_id).map(|_| ())
    }

    fn usb_detach(&self, device_id: &str) -> Result<(), String> {
        let Some(xhci) = self.platform.xhci.as_ref() else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.detach_passthrough(device_id)
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        if let Some(ref kb) = self.platform.kosm_bus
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

    fn tso_enabled(&self) -> bool {
        false
    }
    fn sandbox_status(&self) -> (&'static str, Vec<String>) {
        (self.sandbox_report.state, self.sandbox_report.reasons.iter().map(|s| (*s).to_string()).collect())
    }
}
