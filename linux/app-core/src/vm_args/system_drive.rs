//! A Windows machine's line when it starts from a drive of this PC in place of its disk image. The
//! image, its firmware settings and its TPM are not in the line at all, so nothing of a run can reach
//! them.

use super::VmPlan;
use super::arguments::words;
use crate::context::Context;
use crate::gpu_identity::MICROSOFT_RENDER;
use crate::host_drives::system_drive::StartDrive;
use crate::machine::Machine;
use crate::text::qemu_value;

/// Begins the note on the drive's descriptor, after which comes the machine's own disk. Nothing else in
/// QEMU's words names the machine then, and the app finds which one a QEMU runs by this.
pub const SYSTEM_DRIVE_MARK: &str = "guesthouse-system-drive:";
/// The guest has no sleep and no hibernation then, so Windows can't leave the drive half asleep for the
/// PC to start from, and a shutdown by the power button is a whole one.
const NO_SLEEP: [&str; 4] = ["-global", "ICH9-LPC.disable_s3=1", "-global", "ICH9-LPC.disable_s4=1"];

/// The drive on the line, and the machine's own disk, which it stands in for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemDisk {
    pub start: StartDrive,
    pub image: String,
}

impl VmPlan {
    /// This plan with the machine's drive in place of its image, if it starts from one.
    ///
    /// The drive goes where the PC has it, on NVMe or SATA, as Windows has the driver for it. What a
    /// start moves Windows to once its drivers are in, a virtio disk and network card, isn't used, as
    /// nothing is installed in this Windows. The card shows Microsoft's number, which Windows has a
    /// driver for, and there is no TPM: the PC's own has the keys of this Windows, and one of the
    /// machine's would only be another it doesn't know.
    pub(super) fn on_its_drive(self, context: &Context, machine: &Machine) -> Self {
        let Some(system) = machine.system_drive.as_ref().filter(|_| self.is_gpu()) else { return self };
        let start = StartDrive::read(context, system);
        let sectors = start.sectors.map(|sectors| {
            format!(",logical_block_size={},physical_block_size={}", sectors.logical, sectors.physical)
        });
        let mut network = self.network;
        network.virtio_card = false;
        Self {
            nvme: start.nvme,
            virtio_disk: false,
            scratch_disk: None,
            disk_sectors: sectors.unwrap_or_default(),
            disk: String::new(),
            vars: machine.drive_firmware(context).display().to_string(),
            tpm: None,
            render_identity: MICROSOFT_RENDER,
            backing_files: Vec::new(),
            system_drive: Some(SystemDisk { start, image: machine.disk.clone() }),
            network,
            ..self
        }
    }

    /// The machine's disk image, where the line has it. A machine on a drive has it in no part of its
    /// line, so QEMU is given neither the image nor what it is built on.
    pub(super) fn image_in_line(&self) -> Option<&str> {
        match self.system_drive {
            Some(_) => None,
            None => Some(&self.disk),
        }
    }

    /// The note on the drive's descriptor, for [`crate::processes`] to know the machine by.
    pub(super) fn system_drive_note(&self) -> String {
        let image = self.system_drive.as_ref().map(|system| qemu_value(&system.image));
        image.map_or_else(String::new, |image| format!(",opaque={SYSTEM_DRIVE_MARK}{image}"))
    }

    /// What such a machine's line has besides the drive. Nothing for one with an image.
    pub(super) fn no_sleep_arguments(&self) -> Vec<String> {
        if self.system_drive.is_some() { words(&NO_SLEEP) } else { Vec::new() }
    }
}

#[cfg(test)]
mod tests;
