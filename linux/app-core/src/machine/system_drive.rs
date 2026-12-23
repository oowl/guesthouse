//! The drive of this PC a Windows machine starts from in place of its disk image, as its settings have
//! it. The image and all that goes with it stay as they are, for when the machine is set back to it.

use super::drive::drive_name_problem;
use super::{Drive, Kind, Machine};
use crate::context::Context;
use crate::host_drives::partitions::guid_bytes;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// In the machine's folder, a folder for each drive it was set to start from, by the drive's table. Each
/// has what belongs to that drive's Windows and not to the image's: its firmware settings, its agent's
/// token, and what Guesthouse noted of it. It stays when the machine is set back to its image, so the
/// drive can be chosen again and its Windows still knows its token.
pub const DRIVES_FOLDER: &str = "system-drive";
const DRIVE_FIRMWARE_FILE: &str = "vars.fd";
const FOR_WINDOWS: &str = "Only an installed Windows machine can start from a drive of this PC.";
const NOT_THROWAWAY: &str =
    "A throwaway machine can't start from a drive of this PC, as what a run writes to the drive stays.";
const NOT_A_TABLE: &str = "The drive to start from has something else than a GUID for its partition table.";

/// A whole drive, by what stays with it from one boot of the PC to the next. A file of 0.20 to 0.22 has
/// only the name, and can have some partitions of the drive: it's read as it is, so the machine isn't
/// lost, and its start asks for the drive to be chosen again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemDrive {
    /// Its name under `/dev/disk/by-id`.
    pub id: String,
    /// The GUID of its partition table when it was chosen. Some docks and copied drives share a name,
    /// so a start goes on only with the drive that has this table. Empty in a file from before it.
    #[serde(default)]
    pub table: String,
    /// The partitions an earlier version gave in place of the whole drive. Nothing starts with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<String>,
}

impl SystemDrive {
    pub fn new(id: impl Into<String>, table: impl Into<String>) -> Self {
        Self { id: id.into(), table: table.into(), partitions: Vec::new() }
    }

    /// Whether this version chose it, and so knows which drive it is and that all of it was meant.
    pub fn is_whole_and_known(&self) -> bool {
        self.partitions.is_empty() && guid_bytes(&self.table).is_some()
    }

    /// It as a drive a machine has, which is always the whole of it.
    pub fn drive(&self) -> Drive {
        Drive::new(self.id.clone())
    }
}

impl Machine {
    pub fn starts_from_drive(&self) -> bool {
        self.system_drive.is_some()
    }

    /// Every drive of this PC the machine has: the one it starts from first, then those beside it.
    pub fn every_drive(&self) -> Vec<Drive> {
        self.system_drive.iter().map(SystemDrive::drive).chain(self.drives.iter().cloned()).collect()
    }

    /// Where what belongs to the Windows this machine starts now is kept: the machine's folder for its
    /// image's, and a folder of its own for a drive's. A drive from an earlier version's file has none
    /// yet, and its Windows the image's token.
    pub fn windows_folder(&self, context: &Context) -> PathBuf {
        let folder = self.folder(context);
        match &self.system_drive {
            Some(system) if system.is_whole_and_known() => folder.join(DRIVES_FOLDER).join(&system.table),
            _ => folder,
        }
    }

    /// The firmware settings a start from the drive has. The image's Windows keeps its own.
    pub fn drive_firmware(&self, context: &Context) -> PathBuf {
        let table = self.system_drive.as_ref().map_or("", |system| &system.table);
        self.folder(context).join(DRIVES_FOLDER).join(table).join(DRIVE_FIRMWARE_FILE)
    }

    /// What is wrong with starting from a drive with these settings, whatever the host has.
    pub(super) fn system_drive_problems(&self) -> Vec<String> {
        let Some(system) = &self.system_drive else { return Vec::new() };
        let mut found = Vec::new();
        if self.kind != Kind::Windows || self.installing {
            found.push(FOR_WINDOWS.to_owned());
        }
        if self.throwaway {
            found.push(NOT_THROWAWAY.to_owned());
        }
        if let Some(problem) = drive_name_problem(&system.id) {
            found.push(problem);
        } else if self.drives.iter().any(|drive| drive.id == system.id) {
            found.push(format!(
                "This machine starts from the drive {}, so it can't have it beside its disk too.",
                system.id
            ));
        }
        if !system.table.is_empty() && guid_bytes(&system.table).is_none() {
            found.push(NOT_A_TABLE.to_owned());
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{MACHINE_FILE, load};
    use crate::testing::{Scratch, scratch_context};
    use std::fs;

    const DRIVE: &str = "nvme-Samsung_SSD_970_S4EW";
    const TABLE: &str = "c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33";

    fn on_a_drive() -> Machine {
        let system_drive = Some(SystemDrive::new(DRIVE, TABLE));
        Machine { system_drive, ..Machine::new("win", "Win", "/d.qcow2", "/v.fd") }
    }

    fn first_problem(machine: &Machine) -> String {
        machine.problems(0).into_iter().next().unwrap_or_default()
    }

    #[test]
    fn it_is_saved_and_read_back_and_left_out_of_the_file_of_a_machine_without_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut machine = on_a_drive();
        machine.save(&context).unwrap();
        assert_eq!(load(&context, "win").unwrap(), machine);
        machine.system_drive = None;
        machine.save(&context).unwrap();
        let text = fs::read_to_string(machine.folder(&context).join(MACHINE_FILE)).unwrap();
        assert!(!text.contains("system_drive"), "{text}");
        assert_eq!(load(&context, "win").unwrap(), machine);
    }

    #[test]
    fn a_file_from_before_the_setting_starts_from_its_image() {
        let old: Machine =
            serde_json::from_str(r#"{"name": "Old", "disk": "/d.qcow2", "vars": "/v.fd"}"#).unwrap();
        assert!(!old.starts_from_drive());
        assert!(old.every_drive().is_empty());
    }

    /// 0.20 to 0.22 wrote the name alone, or the name and some partitions. Either must be read, and
    /// neither says enough to start from.
    #[test]
    fn an_earlier_versions_drive_is_read_and_kept_as_it_is() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let folder = context.paths.machines.join("old");
        fs::create_dir_all(&folder).unwrap();
        for theirs in [r#"{"id":"nvme-Disk_1"}"#, r#"{"id":"nvme-Disk_1","partitions":["aaaa-1"]}"#] {
            let text =
                format!(r#"{{"name":"Old","disk":"/d.qcow2","vars":"/v.fd","system_drive":{theirs}}}"#);
            fs::write(folder.join(MACHINE_FILE), text).unwrap();
            let old = load(&context, "old").unwrap();
            assert!(!old.system_drive.as_ref().unwrap().is_whole_and_known(), "{theirs}");
            assert_eq!(old.windows_folder(&context), old.folder(&context), "its token was the image's");
            old.save(&context).unwrap();
            let again = load(&context, "old").unwrap();
            assert_eq!(again.system_drive, old.system_drive);
        }
    }

    #[test]
    fn only_an_installed_windows_starts_from_a_drive() {
        assert_eq!(on_a_drive().problems(0), Vec::<String>::new());
        assert_eq!(first_problem(&Machine { installing: true, ..on_a_drive() }), FOR_WINDOWS);
        for kind in [Kind::Plain, Kind::Linux] {
            assert_eq!(first_problem(&Machine { kind, ..on_a_drive() }), FOR_WINDOWS);
        }
    }

    #[test]
    fn a_throwaway_and_a_drive_it_has_twice_are_refused() {
        assert_eq!(first_problem(&Machine { throwaway: true, ..on_a_drive() }), NOT_THROWAWAY);
        let twice = Machine { drives: vec![Drive::new(DRIVE)], ..on_a_drive() };
        assert!(first_problem(&twice).contains("can't have it beside its disk too"));
    }

    #[test]
    fn a_name_or_a_table_that_leads_elsewhere_is_refused() {
        for id in ["", "..", "../../sda", "/dev/sda"] {
            let system_drive = Some(SystemDrive::new(id, TABLE));
            let said = first_problem(&Machine { system_drive, ..on_a_drive() });
            assert!(said.contains("names under /dev/disk/by-id"), "{id}: {said}");
        }
        for table in ["..", "1a2b3c4d", "../../../../../../../../x"] {
            let system_drive = Some(SystemDrive::new(DRIVE, table));
            assert_eq!(first_problem(&Machine { system_drive, ..on_a_drive() }), NOT_A_TABLE);
        }
    }

    #[test]
    fn the_drives_windows_has_a_folder_of_its_own() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = on_a_drive();
        let own = machine.folder(&context).join(DRIVES_FOLDER).join(TABLE);
        assert_eq!(machine.windows_folder(&context), own);
        assert_eq!(machine.token_file(&context), own.join("guest.token"), "a token of its own");
        let image = Machine { system_drive: None, ..machine.clone() };
        assert_eq!(image.windows_folder(&context), image.folder(&context));
        assert_eq!(image.token_file(&context), image.folder(&context).join("guest.token"));
        assert_eq!(machine.every_drive(), [Drive::new(DRIVE)]);
    }
}
