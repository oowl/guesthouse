//! The Storage area: the disk, extra disks, host drives, snapshots, and copies (duplicate, throwaway, export), and import.
//!
//! GTK source to match: `linux/app-gtk/src/settings/` disk, extra_disks, drives, snapshots, copies; `import.rs`. The view is `storage_view.rs`; `shared/ui/README.md` says how to add to
//! both.
//!
//! As in the GTK app, the disk's size and the copies are on the Overview tab; the disc, the drives,
//! the virtual disks and the snapshots on the Storage tab. A question the GTK app asks in a dialog
//! of its own (grow the disk, delete a snapshot) is drawn in the card it is about: `asking`.

use crate::model::{AppModel, UiAction};

/// What the area shows for one machine, in `MachineVm::areas.storage`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StorageArea {
    /// Overview: the Disk row, its size and Grow (GTK: `settings/disk.rs`).
    pub disk: Option<DiskVm>,
    /// Under the disk: whether the machine starts from its disk image or a drive of this PC, where a
    /// host can start it from one.
    pub starts_from: Option<StartsFromVm>,
    /// Overview: Duplicate, Throwaway, the clean state, Export (GTK: `settings/copies.rs`).
    pub copies: Option<CopiesVm>,
    /// Storage: the Disc group, the ISO or a Mac's installer (GTK: `settings/disk.rs`).
    pub disc: Option<DiscVm>,
    /// Storage: Drives of This PC (GTK: `settings/drives.rs`).
    pub drives: Option<DrivesVm>,
    /// Storage: Virtual Disks (GTK: `settings/extra_disks.rs`).
    pub extra_disks: Option<ExtraDisksVm>,
    /// Storage: Snapshots (GTK: `settings/snapshots.rs`).
    pub snapshots: Option<SnapshotsVm>,
    /// Advanced: what runs the machine, where a host has more than one that can.
    pub backend: Option<BackendVm>,
    /// The question open about this machine's storage, drawn in the card it is about.
    pub asking: Option<StorageAsk>,
    /// Which card's or row's longer explanation is open, as GTK's info buttons have them.
    pub explained: Option<String>,
}

/// The disk's size, and whether it can grow now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskVm {
    /// "Disk", or "Data Disk" for Android, whose apps go on it.
    pub title: String,
    /// Its size and folder, "Reading the disk", what went wrong, or the drive it starts from.
    pub subtitle: String,
    /// False for Android and a machine on a drive, which don't grow here.
    pub grow_shown: bool,
    pub can_grow: bool,
    /// Why Grow is greyed, when it is.
    pub why_not: Option<String>,
}

/// What the machine starts from: its disk image, or a whole drive of this PC in its place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartsFromVm {
    /// "Its disk image", or the drive, and why it can't be used now.
    pub subtitle: String,
    pub on_drive: bool,
    pub can_change: bool,
    /// Why it can't change now, when it can't.
    pub why_not: Option<String>,
    /// The drive this user can't open, by its id.
    pub needs_access: Option<String>,
}

/// What runs the machine: QEMU, or the native backend, which is an experiment. It is with the storage as
/// each has disks of its own, so a switch writes them again and keeps the ones from before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendVm {
    pub native: bool,
    /// What runs it now.
    pub subtitle: String,
    pub can_change: bool,
    /// Why it can't change now, when it can't.
    pub why_not: Option<String>,
    /// Its disk is on a controller the other backend hasn't got, and can be moved off it.
    pub can_leave_virtio: bool,
    pub kept: Option<KeptDisksVm>,
}

/// The disks a machine keeps from before the last switch of its backend.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeptDisksVm {
    /// What it ran on with them, and each file with what it takes.
    pub subtitle: String,
    pub can_change: bool,
}

/// A drive of this PC, as Choose Drive offers it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartDriveVm {
    pub id: String,
    pub title: String,
    /// Its id, and why the machine can't start from it.
    pub subtitle: String,
    pub can_pick: bool,
    /// Only this user's access to it is missing.
    pub needs_access: bool,
}

/// The ISO in the machine's drive, or a Mac's installer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscVm {
    /// "ISO", or "Installer" for a Mac.
    pub title: String,
    /// The file, or what an empty drive means.
    pub subtitle: String,
    /// A Mac's installer is Apple's, and can't be chosen.
    pub choose_shown: bool,
    pub can_choose: bool,
    /// Why Choose is greyed, when it is.
    pub why_not: Option<String>,
    /// "Eject", or "Remove" for a Mac's installer.
    pub eject_label: String,
    pub can_eject: bool,
}

/// The machine's extra qcow2 disks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtraDisksVm {
    /// What the group is, or why it can't change now.
    pub note: String,
    pub disks: Vec<ExtraDiskVm>,
    pub can_add: bool,
    /// Why Add Disk is greyed, when it is and the note doesn't say.
    pub why_not: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtraDiskVm {
    /// "name.qcow2 (40 GiB)", "(Reading)" or "(Missing)".
    pub title: String,
    pub path: String,
    pub can_grow: bool,
    pub can_remove: bool,
    /// Only a host that can switch a stopped data disk's controller sets this.
    pub controller: Option<DiskControllerVm>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskControllerVm {
    Nvme,
    VirtioThread,
    /// A controller set outside the app. Neither choice should look selected.
    Other,
}

/// The drives of this PC the guest has beside its disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrivesVm {
    /// What the group is, or what a change does now.
    pub note: String,
    pub drives: Vec<DriveRowVm>,
    pub can_add: bool,
    pub why_not: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DriveRowVm {
    pub id: String,
    /// Its make and size, or its id while the PC hasn't been looked at.
    pub title: String,
    /// Its id, and why it can't be used now.
    pub subtitle: String,
    /// This user can't open it: Give Access shows the one step that needs root.
    pub needs_access: bool,
    /// The partitions of it the guest has, when not the whole drive.
    pub partitions: Vec<DrivePartitionVm>,
}

/// One partition of a drive the guest has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrivePartitionVm {
    /// Its GUID in the drive's table.
    pub uuid: String,
    /// Its number, size and what's on it, or its GUID while the PC hasn't been looked at.
    pub title: String,
}

/// A drive of this PC, as Add Drive offers it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfferedDriveVm {
    pub id: String,
    pub title: String,
    /// Its id, "Removable", and why it can't be given.
    pub subtitle: String,
    pub can_pick: bool,
    /// Its partitions, each of which can be given alone.
    pub partitions: Vec<OfferedPartitionVm>,
}

/// A partition of a drive of this PC, as Add Drive offers it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfferedPartitionVm {
    pub uuid: String,
    pub title: String,
    /// Its name on this PC, and why it can't be given.
    pub subtitle: String,
    pub can_pick: bool,
}

/// The snapshots in the disk, and the switch for Guesthouse's own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotsVm {
    pub note: String,
    /// Windows machines only.
    pub auto: Option<AutoSnapshotVm>,
    /// A snapshot before every start, where the host takes them.
    pub each_start: Option<EachStartVm>,
    /// The newest first, as Overview names the first. `None` while the disk is read.
    pub snapshots: Option<Vec<SnapshotRowVm>>,
    pub can_take: bool,
    /// Go Back and Delete can require a stopped machine even when taking is allowed.
    pub can_manage: bool,
    pub take_body: String,
    /// Why some or all of the snapshot actions are unavailable.
    pub why_not: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoSnapshotVm {
    pub on: bool,
    pub can_change: bool,
    /// What it does, or why a disk or a throwaway takes none.
    pub subtitle: String,
}

/// How many snapshots the host keeps of those it takes before every start: the counts offered.
pub const EACH_START_CHOICES: [u32; 5] = [0, 1, 3, 5, 10];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EachStartVm {
    /// How many are kept; 0 is off. A count that is none of the choices marks none of them.
    pub kept: u32,
    pub can_change: bool,
    /// What it does as set, or why this machine takes none.
    pub subtitle: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotRowVm {
    pub tag: String,
    pub name: String,
    /// When it was taken, and by whom if Guesthouse took it.
    pub subtitle: String,
    pub automatic: bool,
}

/// Duplicate, Throwaway and Export.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopiesVm {
    /// The machine is off and installed.
    pub can: bool,
    pub why_not: Option<String>,
    pub throwaway: bool,
    /// A throwaway whose clean state has an older NVIDIA driver than this PC's: what that costs.
    pub clean_state_behind: Option<String>,
}

/// A question about this machine's storage, as the GTK app asks it in a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageAsk {
    /// Grow the disk, or the extra disk at `path`, to `size` GiB (typed), no smaller than `smallest`.
    Grow {
        path: Option<String>,
        smallest: u32,
        size: String,
    },
    /// A new virtual disk of `size` GiB in `folder`, or an existing one attached.
    AddDisk {
        size: String,
        folder: String,
    },
    /// Detach the disk at `path`, or delete its file too.
    RemoveDisk {
        path: String,
    },
    /// The drives of this PC to give the machine; `None` while they are read.
    AddDrive {
        offered: Option<Vec<OfferedDriveVm>>,
    },
    /// The step that needs root for a drive this user can't open.
    DriveAccess {
        body: String,
        command: String,
    },
    /// The drives of this PC to start the machine from; `None` while they are read.
    StartDrive {
        offered: Option<Vec<StartDriveVm>>,
    },
    /// What the user has to do before a start from the drive, with a command or a token to copy.
    StartDriveStep {
        title: String,
        body: String,
        copy: String,
    },
    /// Switch the machine to the native backend, or to QEMU: `cost` is `None` while it is worked out.
    SwitchBackend {
        native: bool,
        cost: Option<String>,
    },
    /// Go back to the disk from before the last switch, or have the machine forget it. What is asked for is
    /// what was shown here, as it can be another by the time of the answer.
    PutOldDiskBack {
        disk: String,
        body: String,
    },
    ForgetOldDisk {
        asked: [String; 2],
        body: String,
    },
    /// A snapshot named `name` (typed).
    TakeSnapshot {
        name: String,
    },
    /// Go back to a snapshot, or delete it: `title` and `body` say which, and what it costs.
    GoBack {
        tag: String,
        title: String,
        body: String,
    },
    DeleteSnapshot {
        tag: String,
        title: String,
        body: String,
    },
    /// A copy: `cost` is `None` while it is worked out.
    Duplicate {
        name: String,
        cost: Option<String>,
        throwaway: bool,
        throwaway_locked: bool,
        delete: bool,
    },
}

/// What the area's controls ask of the host, as `UiAction::Storage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageAction {
    /// Opens a card's or row's longer explanation, or closes it.
    Explain(String),
    /// Opens the question for the disk's new size.
    AskGrowDisk,
    /// Opens the chooser for an ISO.
    ChooseIso,
    Eject,
    /// Opens the question for a new virtual disk.
    AddDisk,
    /// The folder a new virtual disk goes in, through the chooser.
    ChooseDiskFolder,
    CreateDisk,
    /// Closes the question and opens the chooser for an existing qcow2 disk.
    AttachDisk,
    AskGrowExtra(String),
    AskRemoveDisk(String),
    SetDiskController {
        path: String,
        io_thread: bool,
    },
    /// Removes the disk the open question is about, and its file with `delete`.
    RemoveDisk {
        delete: bool,
    },
    /// Reads this PC's drives and offers them.
    AddDrive,
    PickDrive(String),
    /// One partition of a drive, beside any others of it the machine has.
    PickPartition {
        drive: String,
        partition: String,
    },
    RemoveDrive(String),
    RemovePartition {
        drive: String,
        partition: String,
    },
    GiveAccess(String),
    /// Reads this PC's drives and offers them to start the machine from.
    ChooseStartDrive,
    PickStartDrive(String),
    /// Shows the step that needs root for a drive to start from.
    GiveStartDriveAccess(String),
    /// Back from a drive to the machine's disk image.
    UseDiskImage,
    /// Works out what a switch to the other backend takes, then asks.
    AskSwitchBackend,
    /// Has the next start move the disk off virtio, which a switch needs.
    LeaveVirtio,
    AskPutOldDiskBack,
    AskForgetOldDisk,
    /// Opens the question for a snapshot's name.
    TakeSnapshot,
    AskGoBack(String),
    AskDeleteSnapshot(String),
    ToggleAutoSnapshot,
    /// Keep this many of the snapshots taken before every start; 0 takes none.
    KeepStartSnapshots(u32),
    /// Works out what a copy costs, then asks.
    Duplicate,
    ToggleCopyThrowaway,
    ToggleCopyDelete,
    ToggleThrowaway,
    RefreshCleanState,
    /// Opens the chooser for where the export goes.
    Export,
    /// The main menu's Import Machine: the chooser for an exported machine.
    Import,
    /// The open question's yes: Grow, Create Disk, Take Snapshot, Go Back, Delete, Duplicate, Switch, Forget.
    Confirm,
    /// Closes the open question.
    Cancel,
}

/// The area's text fields, as `TextFieldId::Storage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageField {
    /// The size in GiB, in Grow.
    GrowSize,
    /// The size in GiB, in Add Disk. Its own field, so what was typed in Grow never shows in it.
    DiskSize,
    SnapshotName,
    CopyName,
}

/// The text a field shows, in the open question.
fn field_text(ask: &mut StorageAsk, field: StorageField) -> Option<&mut String> {
    match (ask, field) {
        (StorageAsk::Grow { size, .. }, StorageField::GrowSize) => Some(size),
        (StorageAsk::AddDisk { size, .. }, StorageField::DiskSize) => Some(size),
        (StorageAsk::TakeSnapshot { name }, StorageField::SnapshotName) => Some(name),
        (StorageAsk::Duplicate { name, .. }, StorageField::CopyName) => Some(name),
        _ => None,
    }
}

/// The value a field shows.
pub(crate) fn read_field(model: &AppModel, field: StorageField) -> String {
    let mut ask = model.current_machine().and_then(|m| m.areas.storage.asking.clone());
    ask.as_mut().and_then(|ask| field_text(ask, field).cloned()).unwrap_or_default()
}

/// Whether the open question shows the field: once it is answered or another one opens, the field
/// is gone, and the window lets go of what was typed in it.
pub(crate) fn shows_field(model: &AppModel, field: StorageField) -> bool {
    let mut ask = model.current_machine().and_then(|m| m.areas.storage.asking.clone());
    ask.as_mut().is_some_and(|ask| field_text(ask, field).is_some())
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(model: &mut AppModel, field: StorageField, value: String) {
    let ask = model.current_machine_mut().and_then(|m| m.areas.storage.asking.as_mut());
    if let Some(text) = ask.and_then(|ask| field_text(ask, field)) {
        *text = value;
    }
}

/// What Enter in a field asks for: the open question's yes.
pub(crate) fn submit(_field: StorageField) -> Option<UiAction> {
    Some(UiAction::Storage(StorageAction::Confirm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MachineVm;

    fn asking(ask: Option<StorageAsk>) -> AppModel {
        let mut machine = MachineVm { name: "w11".into(), ..MachineVm::default() };
        machine.areas.storage.asking = ask;
        AppModel { machines: vec![machine], ..AppModel::default() }
    }

    #[test]
    fn a_size_field_is_shown_only_by_its_own_question() {
        let grow = asking(Some(StorageAsk::Grow { path: None, smallest: 33, size: "40".into() }));
        assert!(shows_field(&grow, StorageField::GrowSize));
        assert!(!shows_field(&grow, StorageField::DiskSize));
        let add = asking(Some(StorageAsk::AddDisk { size: "50".into(), folder: "/m".into() }));
        assert!(!shows_field(&add, StorageField::GrowSize));
        assert_eq!(read_field(&add, StorageField::DiskSize), "50");
        assert!(!shows_field(&asking(None), StorageField::SnapshotName));
    }
}
