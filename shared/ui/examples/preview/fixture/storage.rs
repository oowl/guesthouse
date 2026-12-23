//! What the Storage page shows of a made-up machine: its disk, its snapshots and extra disks, this
//! PC's drives on Linux, its disc, and its copies.
//!
//! `GUESTHOUSE_APP_PREVIEW` also takes the names of the questions this page asks, each about the
//! first machine, off: `grow`, `add-disk`, `remove-disk`, `take-snapshot`, `go-back`,
//! `delete-snapshot`, `duplicate`, and on Linux `grow-extra`, `add-drive`, `drive-access`,
//! `start-drive`, `start-steps` and `switch-backend`.
//! `storage-help` opens an explanation, `throwaway` has a machine that starts clean every time,
//! `storage-empty` one with no snapshots, disks or drives, and on the Mac `disk-controller` gives the
//! first machine's extra disk the choice a Linux guest's has.

use guesthouse_ui::{
    MachineStatus, MachineVm,
    areas::storage::{
        AutoSnapshotVm, BackendVm, CopiesVm, DiscVm, DiskControllerVm, DiskVm, DrivePartitionVm, DriveRowVm,
        DrivesVm, EachStartVm, ExtraDiskVm, ExtraDisksVm, OfferedDriveVm, OfferedPartitionVm, SnapshotRowVm,
        SnapshotsVm, StartDriveVm, StartsFromVm, StorageAsk,
    },
};

const DRIVE: &str = "nvme-Samsung_SSD_990_PRO_2TB_S7KHNJ0X123456";
const OTHER_DRIVE: &str = "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K1234567";
const AT_MOST: &str = "A machine can have 3 drives at most.";
const NOT_FOR_THROWAWAY: &str = "A throwaway starts clean each time, so it takes none.";

/// The question a state's name stands for.
fn asked(state: &str, mac: bool, folder: &str, extra: &str) -> Option<StorageAsk> {
    Some(match state {
        "grow" => StorageAsk::Grow { path: None, smallest: 129, size: "256".to_owned() },
        // The Mac app can't grow an extra disk.
        "grow-extra" if !mac => {
            StorageAsk::Grow { path: Some(extra.to_owned()), smallest: 51, size: String::new() }
        }
        "add-disk" => StorageAsk::AddDisk { size: "50".to_owned(), folder: folder.to_owned() },
        "remove-disk" => StorageAsk::RemoveDisk { path: extra.to_owned() },
        "add-drive" if !mac => StorageAsk::AddDrive { offered: Some(offered()) },
        "drive-access" if !mac => StorageAsk::DriveAccess {
            body: "This user can't open Samsung SSD 990 PRO 2TB. A udev rule gives access to it, and only \
                   root can write one. Run this, then start the machine."
                .to_owned(),
            command: format!(
                "sudo guesthouse-vm drive-access {DRIVE}\nsudo udevadm control --reload\nsudo udevadm trigger"
            ),
        },
        "start-drive" if !mac => StorageAsk::StartDrive { offered: Some(start_drives()) },
        "start-steps" if !mac => StorageAsk::StartDriveStep {
            title: "Before Its First Start".to_owned(),
            body: "Before its first start here, start this PC from the drive, and in that Windows:\n1. Run \
                   powercfg /hibernate off as administrator, which turns Fast Startup off too."
                .to_owned(),
            copy: "made-up-token".to_owned(),
        },
        "switch-backend" if !mac => StorageAsk::SwitchBackend {
            native: true,
            cost: Some(
                "Its disk is written again for the other backend, which takes up to 41.3 GiB and can take some \
                 minutes. The one it has now stays, and the machine can go back to it."
                    .to_owned(),
            ),
        },
        "take-snapshot" => StorageAsk::TakeSnapshot { name: "Before the driver update".to_owned() },
        "go-back" => StorageAsk::GoBack {
            tag: "2".to_owned(),
            title: if mac { "Revert to Snapshot?" } else { "Go Back to Work tools set up?" }.to_owned(),
            body: "Replaces the current disk and firmware settings. Changes made since this snapshot will \
                   be lost. This also restores the virtual TPM."
                .to_owned(),
        },
        "delete-snapshot" => StorageAsk::DeleteSnapshot {
            tag: "2".to_owned(),
            title: if mac { "Delete Snapshot?" } else { "Delete Work tools set up?" }.to_owned(),
            body: "You can no longer go back to it. The machine stays as it is now.".to_owned(),
        },
        "duplicate" => StorageAsk::Duplicate {
            name: "Windows 11 Copy".to_owned(),
            cost: Some(
                "Its disk of 41 GiB shares its blocks with the original's, so this is quick.".to_owned(),
            ),
            throwaway: true,
            throwaway_locked: false,
            delete: false,
        },
        _ => return None,
    })
}

/// This PC's drives as Add Drive offers them: one free, and one it runs from.
fn offered() -> Vec<OfferedDriveVm> {
    let part = |title: &str, name: &str, why: Option<&str>| OfferedPartitionVm {
        uuid: name.to_owned(),
        title: title.to_owned(),
        subtitle: why.map_or_else(|| name.to_owned(), |why| format!("{name}\n{why}")),
        can_pick: why.is_none(),
    };
    vec![
        OfferedDriveVm {
            id: OTHER_DRIVE.to_owned(),
            title: "WDC WD40EFRX, 4.0 TB".to_owned(),
            subtitle: OTHER_DRIVE.to_owned(),
            can_pick: true,
            partitions: Vec::new(),
        },
        OfferedDriveVm {
            id: "nvme-WD_BLACK_SN850X_1TB".to_owned(),
            title: "WD_BLACK SN850X, 1.0 TB".to_owned(),
            subtitle: "nvme-WD_BLACK_SN850X_1TB\nIn use, as / is mounted from nvme0n1p5.".to_owned(),
            can_pick: false,
            partitions: vec![
                part("Partition 3, 499 GB, Windows, Basic data partition, ntfs", "nvme0n1p3", None),
                part("Partition 5, 500 GB, ext4", "nvme0n1p5", Some("In use, as nvme0n1p5 is mounted at /.")),
            ],
        },
    ]
}

/// The same drives, as Choose Drive offers them to start a machine from.
fn start_drives() -> Vec<StartDriveVm> {
    let drives = offered().into_iter();
    drives
        .map(|drive| StartDriveVm {
            id: drive.id,
            title: drive.title,
            subtitle: drive.subtitle,
            can_pick: drive.can_pick,
            needs_access: false,
        })
        .collect()
}

/// Fills the area as the Mac app does where `mac`, else as the Linux app does.
pub fn dress(m: &mut MachineVm, mac: bool) {
    let state = std::env::var("GUESTHOUSE_APP_PREVIEW").unwrap_or_default();
    let folder = if mac {
        format!("/Users/me/Library/Application Support/Guesthouse/Machines/{}", m.name)
    } else {
        "/mnt/fast/vms".to_owned()
    };
    let extra = format!("{folder}/disk-2.{}", if mac { "raw" } else { "qcow2" });
    let asking = asked(&state, mac, &folder, &extra);
    if asking.is_some()
        || matches!(state.as_str(), "storage-help" | "storage-empty" | "throwaway" | "disk-controller")
    {
        super::network::turn_off(m);
    }
    let off = m.status == MachineStatus::Off;
    let empty = state == "storage-empty";
    let throwaway = state == "throwaway";
    // The extra disk and two drives are as many as a machine can have, so what adds one has less.
    let full = !matches!(state.as_str(), "storage-empty" | "add-disk" | "add-drive");
    let first = |words: &str| (!off).then(|| words.to_owned());

    let area = &mut m.areas.storage;
    area.explained = match (state.as_str(), mac) {
        ("storage-help", true) => Some("st-throwaway-row".to_owned()),
        ("storage-help", false) => Some("st-snapshots-info".to_owned()),
        _ => None,
    };
    area.disk = Some(DiskVm {
        title: if mac { "Main Disk" } else { "Disk" }.to_owned(),
        subtitle: if mac { format!("41 GiB ({folder}/disk.raw)") } else { format!("128 GiB in {folder}") },
        grow_shown: true,
        can_grow: off,
        why_not: first(if mac {
            "Shut down the machine first to grow the disk."
        } else {
            "It can only grow while the VM is off."
        }),
    });
    area.starts_from = (!mac && m.is_windows).then(|| StartsFromVm {
        subtitle: "Its disk image".to_owned(),
        can_change: off,
        why_not: first("Shut the VM down to change it."),
        ..StartsFromVm::default()
    });
    area.snapshots = Some(snapshots(mac, off, m.is_windows, empty, throwaway));
    area.extra_disks = Some(extra_disks(mac, off, m.is_windows && state != "disk-controller", &extra, empty));
    area.drives = (!mac).then(|| drives(off, if empty { 0 } else { 1 + usize::from(full) }));
    if let (false, true, true, Some(disks)) = (mac, off, full, &mut area.extra_disks) {
        disks.can_add = false;
        disks.why_not = Some(AT_MOST.to_owned());
    }
    area.disc = Some(if empty {
        DiscVm {
            title: "ISO".to_owned(),
            subtitle: if mac { "No disc inserted" } else { "Empty" }.to_owned(),
            choose_shown: true,
            can_choose: true,
            why_not: None,
            eject_label: "Eject".to_owned(),
            can_eject: false,
        }
    } else {
        DiscVm {
            title: "ISO".to_owned(),
            subtitle: if mac {
                "virtio-win-0.1.271.iso"
            } else {
                "/home/me/Downloads/virtio-win-0.1.271.iso"
            }
            .to_owned(),
            choose_shown: true,
            can_choose: mac || off,
            // A running guest can hold the disc, which only the Mac app can take from it.
            why_not: first(if mac {
                "The guest has locked the disc. Unmount it in the guest or choose Force Eject."
            } else {
                "Shut the VM down to change the ISO."
            }),
            eject_label: if mac && !off { "Force Eject" } else { "Eject" }.to_owned(),
            can_eject: true,
        }
    });
    area.copies = Some(CopiesVm {
        can: off,
        why_not: first(if mac {
            "Shut down the machine to duplicate or export."
        } else {
            "Shut the VM down first."
        }),
        throwaway,
        clean_state_behind: (!mac && throwaway).then(|| {
            "Its clean state has an older NVIDIA driver than this PC's, so each start copies the new one in \
             and restarts Windows."
                .to_owned()
        }),
    });
    area.backend = (!mac).then(|| BackendVm {
        subtitle: "Runs on QEMU".to_owned(),
        can_change: off,
        why_not: first("Shut the VM down first."),
        ..BackendVm::default()
    });
    area.asking = asking;
}

fn snapshots(mac: bool, off: bool, windows: bool, empty: bool, throwaway: bool) -> SnapshotsVm {
    let row = |tag: &str, name: &str, mac_line: &str, linux_line: &str| SnapshotRowVm {
        tag: tag.to_owned(),
        name: name.to_owned(),
        subtitle: if mac { mac_line } else { linux_line }.to_owned(),
        automatic: linux_line.starts_with("Taken by"),
    };
    let taken = vec![
        row("1", "Clean install", "ID 1 · 212.4 MB own", "1 December 2026 at 18:20"),
        row(
            "2",
            "Work tools set up",
            "ID 2 · 1840.2 MB own · While running · Guest disks not flushed",
            "6 December 2026 at 09:02",
        ),
        row(
            "3",
            "Auto before a start",
            "ID 3 · 96.0 MB own",
            "Taken by Guesthouse before a start, 14 December 2026 at 12:40",
        ),
    ];
    SnapshotsVm {
        note: if mac {
            "APFS clone snapshots stored inside the machine folder."
        } else {
            "Kept inside the disk file"
        }
        .to_owned(),
        auto: (mac || windows).then(|| AutoSnapshotVm {
            on: true,
            can_change: if mac { off } else { !throwaway },
            subtitle: if mac {
                "Takes a fallback snapshot automatically before startup if configuration changes."
            } else if throwaway {
                NOT_FOR_THROWAWAY
            } else {
                "Guesthouse keeps one of its own"
            }
            .to_owned(),
        }),
        each_start: (!mac).then(|| EachStartVm {
            kept: 3,
            can_change: !throwaway,
            subtitle: if throwaway { NOT_FOR_THROWAWAY } else { "Keeps the last 3" }.to_owned(),
        }),
        snapshots: Some(if empty { Vec::new() } else { taken }),
        can_take: mac || off,
        can_manage: off,
        take_body: if mac {
            "This saves the disks and firmware settings as they are now."
        } else {
            "This keeps the disk and the firmware settings as they are now."
        }
        .to_owned(),
        why_not: (!off).then(|| {
            if mac {
                "Shut down the machine before reverting or deleting a snapshot."
            } else {
                "Shut the VM down first."
            }
            .to_owned()
        }),
    }
}

fn extra_disks(mac: bool, off: bool, windows: bool, extra: &str, empty: bool) -> ExtraDisksVm {
    // Only a Linux guest that is off can have a disk's controller switched, and only by the Mac app.
    let controller = (mac && off && !windows).then_some(DiskControllerVm::Nvme);
    let disk = ExtraDiskVm {
        title: if mac { "disk-2.raw" } else { "disk-2.qcow2 (50 GiB)" }.to_owned(),
        path: extra.to_owned(),
        can_grow: !mac && off,
        can_remove: off,
        controller,
    };
    ExtraDisksVm {
        note: if controller.is_some() {
            "In Linux tests, VirtIO with an I/O thread made small random reads and writes 36% faster. Large \
             sequential transfers varied between runs. Changing controllers changes Linux device names."
        } else if mac {
            "New virtual disks use NVMe by default."
        } else if off {
            "Extra qcow2 disks for this machine. Snapshots and Throwaway keep to the main disk."
        } else {
            "Shut the VM down to change virtual disks."
        }
        .to_owned(),
        disks: if empty { Vec::new() } else { vec![disk] },
        can_add: off,
        why_not: (mac && !off).then(|| "Shut down the machine first to change extra disks.".to_owned()),
    }
}

/// A whole drive this user can't open, and two partitions of another, or the first `count` of them.
fn drives(off: bool, count: usize) -> DrivesVm {
    let part = |uuid: &str, title: &str| DrivePartitionVm { uuid: uuid.to_owned(), title: title.to_owned() };
    let mut given = vec![
        DriveRowVm {
            id: DRIVE.to_owned(),
            title: "Samsung SSD 990 PRO 2TB, 2.0 TB".to_owned(),
            subtitle: format!("{DRIVE}\nThis user can't open it."),
            needs_access: true,
            partitions: Vec::new(),
        },
        DriveRowVm {
            id: OTHER_DRIVE.to_owned(),
            title: "WDC WD40EFRX, 4.0 TB".to_owned(),
            subtitle: OTHER_DRIVE.to_owned(),
            needs_access: false,
            partitions: vec![
                part(
                    "5f0c3a52-61d4-4b8e-9a0c-1d2e3f405162",
                    "Partition 1, 105 MB, EFI system partition, vfat",
                ),
                part(
                    "a3c1e7d0-2b44-4f6e-8d1a-9c0b7e6f5a41",
                    "Partition 3, 4.0 TB, Basic data partition, ntfs",
                ),
            ],
        },
    ];
    given.truncate(count);
    let full = count == 2;
    DrivesVm {
        note: if off {
            "Disks or their partitions, for the guest alone"
        } else {
            "Changes apply the next time the VM starts."
        }
        .to_owned(),
        drives: given,
        can_add: !full,
        why_not: full.then(|| AT_MOST.to_owned()),
    }
}
