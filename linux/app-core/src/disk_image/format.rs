//! Which format a machine's disks are in. The machine's settings say, and never the file: a guest
//! writes every byte of a raw disk, so it can make one begin as a qcow2 does that is built on any
//! file of the user's, and a program left to guess would open that file.
//!
//! QEMU is only ever given qcow2 disks, and the native backend only raw ones. A machine on the native
//! backend can still name a qcow2, as it does right after it was moved there. The backend starts from
//! none named so, which means no guest has written that file's header, and it is read as what it is.
//!
//! `GUESTHOUSE_VMM_BACKEND` can send a start elsewhere all the same, for one program and not for the next.
//! What a disk is, or is made as, outlasts that, so only the backend in the settings counts here.

use crate::disk_image::backing::DISK_FORMAT;
use crate::machine::Machine;
use crate::vmm_backend::VmmBackend;
use std::path::Path;

/// What a raw disk is called in its machine's folder.
pub const RAW_DISK_FILE: &str = "disk.raw";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskFormat {
    Qcow2,
    Raw,
}

impl DiskFormat {
    /// The format of `disk`, one of this machine's.
    pub fn of(machine: &Machine, disk: &str) -> Self {
        let named_qcow2 =
            Path::new(disk).extension().is_some_and(|name| name.eq_ignore_ascii_case(DISK_FORMAT));
        if named_qcow2 { Self::Qcow2 } else { Self::on(machine.vmm_backend) }
    }

    /// The format of the disk the machine starts from.
    pub fn of_main(machine: &Machine) -> Self {
        Self::of(machine, &machine.disk)
    }

    /// The one a machine's disks are in on `backend`.
    pub fn on(backend: VmmBackend) -> Self {
        if backend == VmmBackend::Native { Self::Raw } else { Self::Qcow2 }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Qcow2 => Self::Raw,
            Self::Raw => Self::Qcow2,
        }
    }

    /// qemu-img's word for it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Qcow2 => DISK_FORMAT,
            Self::Raw => "raw",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_image::{disk_info, disk_size_gib};
    use crate::testing::Scratch;
    use std::fs;
    use std::process::Command;

    fn on(backend: VmmBackend, disk: &str) -> Machine {
        Machine { vmm_backend: backend, ..Machine::new("vm", "VM", disk, "/v") }
    }

    #[test]
    fn the_settings_say_the_format_whatever_a_disk_holds() {
        let of = |backend, disk: &str| DiskFormat::of_main(&on(backend, disk));
        assert_eq!(of(VmmBackend::Qemu, "/m/disk.qcow2"), DiskFormat::Qcow2);
        assert_eq!(of(VmmBackend::Qemu, "/m/disk.img"), DiskFormat::Qcow2, "QEMU is told qcow2 of any name");
        assert_eq!(of(VmmBackend::Auto, "/m/disk.img"), DiskFormat::Qcow2, "auto is QEMU");
        assert_eq!(of(VmmBackend::Native, "/m/disk.raw"), DiskFormat::Raw);
        assert_eq!(of(VmmBackend::Native, "/m/disk"), DiskFormat::Raw);
        assert_eq!(
            of(VmmBackend::Native, "/m/disk.QCOW2"),
            DiskFormat::Qcow2,
            "moved, and not converted yet"
        );
    }

    #[test]
    fn a_raw_disk_its_guest_made_look_like_a_qcow2_is_still_read_as_raw() {
        let scratch = Scratch::new();
        let secret = scratch.write("secret.img", vec![1; 4096]).display().to_string();
        let forged = scratch.path("forged.raw").display().to_string();
        let made = Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b", &secret, &forged, "64G"])
            .status();
        assert!(made.unwrap().success());
        let format = DiskFormat::of_main(&on(VmmBackend::Native, &forged));
        let info = disk_info(&forged, format).unwrap();
        assert_eq!(info["format"], "raw");
        assert!(info.get("backing-filename").is_none(), "{info}");
        let bytes = fs::metadata(&forged).unwrap().len() as f64;
        assert!(disk_size_gib(&forged, format).unwrap() <= bytes / crate::host::GIB as f64 + 0.001);
    }
}
