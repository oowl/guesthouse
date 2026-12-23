//! The host's drives a guest has beside its disk, on the controller's free ports.

use super::arguments::words;
use super::disk_node::{Cache, DiskOptions, disk_node};
use super::{Boot, VmPlan};
use crate::host_drives::FIRST_DRIVE_FD;
use crate::machine::{Drive, ExtraDisk, Machine};
use crate::text::qemu_value;

/// The disk has the controller's first port, and the two discs the next two.
const FIRST_FREE_PORT: usize = 3;
const CONTROLLER: &str = "ahci";
/// A macOS guest's controller, where OpenCore, the disk and the installer have ports 2 to 4.
const MACOS_CONTROLLER: &str = "sata";
const MACOS_FIRST_FREE_PORT: usize = 5;
/// Returns a direct `host_device` blockdev specification for `node_name`.
fn host_device_node(node_name: &str, filename: &str) -> String {
    format!("driver=host_device,node-name={node_name},filename={filename},cache.direct=on,discard=unmap")
}

/// Builds an NBD blockdev specification backed by a pre-opened socket fd.
fn partitions_node(node_name: &str, fd: i32) -> String {
    format!("driver=nbd,node-name={node_name},server.type=fd,server.str={fd}")
}

fn supports_extra_drives(machine: &Machine, boot: &Boot) -> bool {
    let has_controller =
        matches!(boot, Boot::Plain { .. } | Boot::Gpu | Boot::OwnLinux { .. } | Boot::Macos(_));
    !machine.installing && has_controller
}

impl VmPlan {
    /// The drives this start gives the guest. Not during an install, so Windows setup can't offer a
    /// drive of the host's as a place to put Windows. Ubuntu's machine line has no controller for them.
    pub(super) fn drives_for(machine: &Machine, boot: &Boot) -> Vec<Drive> {
        if supports_extra_drives(machine, boot) { machine.drives.clone() } else { Vec::new() }
    }

    /// Extra virtual disks (`qcow2`), attached beside `drives` on the controller's free ports.
    pub(super) fn extra_disks_for(machine: &Machine, boot: &Boot) -> Vec<ExtraDisk> {
        if supports_extra_drives(machine, boot) { machine.extra_disks.clone() } else { Vec::new() }
    }

    /// The drives the app opens itself and hands to QEMU as open files. A drive's place in the list
    /// gives its number: the first is [`FIRST_DRIVE_FD`], each next one higher. A drive the machine
    /// starts from comes first, then the drives added beside its disk.
    pub fn opened_drives(&self) -> Vec<Drive> {
        let system = self.system_drive.iter().map(|system| system.start.drive.clone());
        system.chain(self.drives.iter().cloned()).collect()
    }

    /// The node `name` of the disk the guest starts from: the machine's image, or the drive in its place.
    pub(super) fn system_node(&self, name: &str) -> Vec<String> {
        match &self.system_drive {
            Some(system) => self.drive_node(name, &system.start.drive, 0, &self.system_drive_note()),
            None => {
                let how = DiskOptions { discard: true, cache: Some(self.disk_cache()) };
                let image = disk_node(name, &self.disk, &self.disk_chain(), how);
                vec!["-blockdev".to_owned(), image]
            }
        }
    }

    /// The node named `name` for `drive`, which is at `at` in [`VmPlan::opened_drives`], as QEMU's
    /// words. A whole drive is a file the app handed over, which QEMU finds in a set of its own by
    /// number, or for a QEMU the app didn't start, a path. Some of its partitions are a socket. `note`
    /// goes on the drive's descriptor.
    fn drive_node(&self, name: &str, drive: &Drive, at: usize, note: &str) -> Vec<String> {
        let number = (FIRST_DRIVE_FD..).nth(at).expect("a machine has a few drives at most");
        if !drive.partitions.is_empty() {
            return words(&["-blockdev", &partitions_node(name, number)]);
        }
        match &self.drives_by_path {
            Some(folder) => {
                let path = qemu_value(&folder.join(&drive.id).to_string_lossy());
                words(&["-blockdev", &host_device_node(name, &path)])
            }
            None => {
                let set = format!("fd={number},set={number}{note}");
                let node = host_device_node(name, &format!("/dev/fdset/{number}"));
                words(&["-add-fd", &set, "-blockdev", &node])
            }
        }
    }

    /// Each drive as [`VmPlan::drive_node`] makes it. Extra virtual disks follow on the remaining ports.
    /// Last in the line, so every device a guest was installed with keeps its place.
    pub(super) fn drive_arguments(&self) -> Vec<String> {
        let mut arguments = Vec::new();
        let (controller, first_port) = match &self.boot {
            Boot::Macos(_) => (MACOS_CONTROLLER, MACOS_FIRST_FREE_PORT),
            _ => (CONTROLLER, FIRST_FREE_PORT),
        };
        // They are the last of the opened drives, after the one the machine starts from.
        let first_opened = self.opened_drives().len() - self.drives.len();
        for (port, (at, drive)) in (first_port..).zip(self.drives.iter().enumerate()) {
            // The guest's drives count from 1, as a person would.
            let name = format!("drive{}", at + 1);
            arguments.extend(self.drive_node(&name, drive, first_opened + at, ""));
            arguments.extend(words(&["-device", &format!("ide-hd,bus={controller}.{port},drive={name}")]));
        }
        let options = DiskOptions { cache: Some(Cache::Writeback), discard: true };
        for (at, disk) in self.extra_disks.iter().enumerate() {
            let number = at + 1;
            let node_name = format!("extra{number}");
            let port = first_port + self.drives.len() + at;
            let node = disk_node(&node_name, &disk.path, &[], options);
            let device = format!("ide-hd,bus={controller}.{port},drive={node_name}");
            arguments.extend(words(&["-blockdev", &node, "-device", &device]));
        }
        arguments
    }
}
