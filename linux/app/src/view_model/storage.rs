//! What the Storage area shows for one machine (the disk, extra disks, host drives, snapshots, copies, import), from what the app knows of it. Its actions
//! are `actions/storage.rs`; the window's side is `shared/ui/src/areas/storage.rs`.
//!
//! What is greyed and why follows the GTK modules (`settings/disk.rs`, `extra_disks.rs`, `drives.rs`,
//! `snapshots.rs`, `copies.rs`); sizes and snapshots come from the area's last read, never from here.

use crate::actions::storage::{NO_ACCESS, Read, files_text, is_off, name_of};
use crate::app::{App, Entry};
use guesthouse_app_core::auto_snapshot::NOT_FOR_THROWAWAY;
use guesthouse_app_core::backend_offer::{Kept, Standing as SwitchStanding};
use guesthouse_app_core::disk_image::format::DiskFormat;
use guesthouse_app_core::extra_disks::{can_have_extra_disks, can_mount_iso};
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::guest_driver_store::BEHIND;
use guesthouse_app_core::host_drives::system_drive::Standing;
use guesthouse_app_core::machine::{Kind, MAX_DRIVES, Machine};
use guesthouse_app_core::native_limits::{check_growing, check_snapshots};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::areas::storage::{
    AutoSnapshotVm, BackendVm, CopiesVm, DiscVm, DiskVm, DrivePartitionVm, DriveRowVm, DrivesVm, EachStartVm,
    ExtraDiskVm, ExtraDisksVm, KeptDisksVm, SnapshotRowVm, SnapshotsVm, StartsFromVm, StorageArea,
};
use std::path::Path;

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const DISKS_SHORT: &str =
    "Extra qcow2 disks for this machine. Snapshots and Throwaway keep to the main disk.";
const RAW_DISKS_SHORT: &str =
    "Extra raw disks for this machine. Snapshots and Throwaway keep to the main disk.";
const DISKS_OFF_ONLY: &str = "Shut the VM down to change virtual disks.";
const DISKS_INSTALLING: &str = "Virtual disks can be added once the install finishes.";
const AT_MOST: &str = "A machine can have 3 drives at most.";
const DRIVES_SHORT: &str = "Disks or their partitions, for the guest alone";
const DRIVES_INSTALLING: &str = "Drives can be added once Windows is installed.";
const DRIVES_NEXT_START: &str = "Changes apply the next time the VM starts.";
const SNAPSHOTS_SHORT: &str = "Kept inside the disk file";
/// A raw disk's. What they take depends on the drive, which only a snapshot finds out.
const RAW_SNAPSHOTS_SHORT: &str =
    "Copies of the disk. On btrfs and XFS they share what hasn't changed, and elsewhere each takes all of it";
const AUTO_SHORT: &str = "Guesthouse keeps one of its own";
const AUTO_DISK: &str = "This disk can't hold snapshots";
const FROM_IMAGE: &str = "Its disk image";
const FROM_DRIVE_OFF_ONLY: &str = "Shut the VM down to change it.";
/// Why what is made of the disk image is greyed for a machine that starts from a drive.
const ON_DRIVE: &str = "It starts from a drive of this PC, and this is about its disk image.";
const KEPT_FIRST: &str = "Go back to what is kept from before the last switch, or have the machine forget it, \
                          before another.";
const ON_VIRTIO: &str = "Windows starts from a virtio disk here, and the other backend's is a device it doesn't \
                         know. Move its disk to NVMe first.";
const LEAVING_VIRTIO: &str = "The next start moves Windows' disk to NVMe. Start the machine once, shut it down, \
                              and switch it then.";
const AUTO_BY: &str = "Taken by Guesthouse before a start";

pub fn fill(app: &App, entry: &Entry, area: &mut StorageArea) {
    let machine = &entry.machine;
    let read = app.areas.storage.reads.get(&machine.id);
    let off = is_off(&entry.status);
    area.explained = app.areas.storage.explained.clone();
    area.disk = Some(disk(machine, read, off));
    area.starts_from = starts_from(machine, read, off);
    area.copies = Some(copies(machine, read, off));
    area.backend = backend(machine, read, off);
    area.disc = (can_mount_iso(machine) || machine.macos()).then(|| disc(machine, off));
    // Ubuntu's machine has no controller to put them on, and Android has no driver for one.
    area.drives = (machine.kind != Kind::Linux && !machine.android()).then(|| {
        // One All Settings made and that has not started takes drives, as GTK's draft did: the install
        // is given none, so they reach the guest from the first start after it.
        let unstarted = app.areas.new_machine.unstarted.contains(&machine.id);
        drives(entry, read, unstarted)
    });
    area.extra_disks = can_have_extra_disks(machine).then(|| extra_disks(machine, read, off));
    // Ubuntu's are left out for now: a snapshot here keeps a firmware file, and it has none.
    area.snapshots = (machine.kind != Kind::Linux).then(|| snapshots(machine, read, off));
    area.asking = app
        .areas
        .storage
        .asking
        .as_ref()
        .filter(|(about, _)| *about == machine.id)
        .map(|(_, question)| question.clone());
}

/// Whether the machine's disks are raw, as on the native backend.
fn is_raw(machine: &Machine) -> bool {
    DiskFormat::of_main(machine) == DiskFormat::Raw
}

fn disk(machine: &Machine, read: Option<&Read>, off: bool) -> DiskVm {
    let size = read.and_then(|read| read.disk.clone());
    let subtitle = match &size {
        None => "Reading the disk".to_owned(),
        Some(Err(problem)) => problem.clone(),
        Some(Ok(gib)) if machine.disk_folder.is_empty() => format!("{gib} GiB"),
        Some(Ok(gib)) => format!("{gib} GiB in {}", machine.disk_folder),
    };
    // Android's data partition is sized when Android formats it, and isn't grown after. A machine on a
    // drive has its image beside it, which nothing is done to.
    let grow_shown = !machine.android() && !machine.starts_from_drive();
    let cannot = check_growing(machine, &machine.disk).err().map(|refused| refused.0);
    let off_only = (!off).then(|| "It can only grow while the VM is off.".to_owned());
    DiskVm {
        title: if machine.android() { "Data Disk" } else { "Disk" }.to_owned(),
        subtitle,
        grow_shown,
        can_grow: off && cannot.is_none() && matches!(size, Some(Ok(_))),
        why_not: cannot.or(off_only).filter(|_| grow_shown),
    }
}

/// Only a Windows on an NVIDIA card can start from a drive. One that is set to is shown on any, so that
/// it can go back.
fn starts_from(machine: &Machine, read: Option<&Read>, off: bool) -> Option<StartsFromVm> {
    let fits = machine.windows_maker() == Some(GpuMaker::Nvidia) && !machine.installing;
    let Some(system) = &machine.system_drive else {
        return fits.then(|| StartsFromVm {
            subtitle: FROM_IMAGE.to_owned(),
            can_change: off,
            why_not: (!off).then(|| FROM_DRIVE_OFF_ONLY.to_owned()),
            ..StartsFromVm::default()
        });
    };
    let title =
        read.and_then(|read| read.listed.iter().find(|host| host.id == system.id)).map(|host| host.title());
    let mut lines: Vec<String> = title.into_iter().chain([system.id.clone()]).collect();
    let standing = read.and_then(|read| read.system_drive.as_ref());
    match standing {
        Some(Standing::Refused(why)) => lines.push(why.clone()),
        Some(Standing::NeedsAccess) => lines.push(NO_ACCESS.to_owned()),
        Some(Standing::Fits) | None => {}
    }
    Some(StartsFromVm {
        subtitle: lines.join("\n"),
        on_drive: true,
        can_change: off,
        why_not: (!off).then(|| FROM_DRIVE_OFF_ONLY.to_owned()),
        needs_access: (standing == Some(&Standing::NeedsAccess)).then(|| system.id.clone()),
    })
}

/// Only there once it was read, as what this PC and this build can run is not in the machine's settings.
fn backend(machine: &Machine, read: Option<&Read>, off: bool) -> Option<BackendVm> {
    let offer = read?.backend.as_ref()?;
    let why_not = match &offer.standing {
        _ if !off => Some(SHUT_DOWN_FIRST),
        _ if offer.kept.is_some() => Some(KEPT_FIRST),
        SwitchStanding::Ready => None,
        SwitchStanding::OnVirtio => Some(ON_VIRTIO),
        SwitchStanding::LeavingVirtio => Some(LEAVING_VIRTIO),
        SwitchStanding::Refused(why) => Some(why.as_str()),
    };
    let kept = |kept: &Kept| KeptDisksVm {
        subtitle: format!("It ran on {} before.\n{}", name_of(kept.backend), files_text(kept)),
        can_change: off,
    };
    Some(BackendVm {
        native: machine.vmm_backend == VmmBackend::Native,
        subtitle: format!("Runs on {}", name_of(machine.vmm_backend)),
        can_change: why_not.is_none(),
        can_leave_virtio: why_not == Some(ON_VIRTIO),
        why_not: why_not.map(str::to_owned),
        kept: offer.kept.as_ref().map(kept),
    })
}

fn disc(machine: &Machine, off: bool) -> DiscVm {
    let macos = machine.macos();
    let plain = machine.kind == Kind::Plain;
    let subtitle = match (machine.iso.is_empty(), macos, plain) {
        (true, true, _) => "Removed, so the Mac boots from its disk",
        (true, false, true) => "Empty, so the machine boots from its disk",
        (true, false, false) => "Empty",
        (false, true, _) => "Apple's installer, to remove once macOS is installed",
        (false, false, _) => machine.iso.as_str(),
    };
    let why_not = if macos {
        None
    } else if machine.installing {
        Some("The ISO can be changed once the install finishes.")
    } else if !off {
        Some("Shut the VM down to change the ISO.")
    } else {
        None
    };
    DiscVm {
        title: if macos { "Installer" } else { "ISO" }.to_owned(),
        subtitle: subtitle.to_owned(),
        choose_shown: !macos,
        can_choose: off && !machine.installing,
        why_not: why_not.map(str::to_owned),
        eject_label: if macos { "Remove" } else { "Eject" }.to_owned(),
        can_eject: !machine.iso.is_empty() && !machine.installing,
    }
}

fn full(machine: &Machine) -> bool {
    machine.drives.len() + machine.extra_disks.len() >= MAX_DRIVES
}

fn drives(entry: &Entry, read: Option<&Read>, unstarted: bool) -> DrivesVm {
    let machine = &entry.machine;
    let running = !is_off(&entry.status);
    let locked = machine.installing && !unstarted;
    let note = if locked {
        DRIVES_INSTALLING
    } else if running {
        DRIVES_NEXT_START
    } else {
        DRIVES_SHORT
    };
    let rows = machine
        .drives
        .iter()
        .map(|drive| {
            let host = read.and_then(|read| read.listed.iter().find(|host| host.id == drive.id));
            let mut lines = vec![drive.id.clone()];
            lines.extend(read.and_then(|read| read.notes.get(&drive.id).cloned()));
            let partitions = drive
                .partitions
                .iter()
                .map(|uuid| DrivePartitionVm {
                    uuid: uuid.clone(),
                    title: host
                        .and_then(|host| host.partitions.iter().find(|part| &part.uuid == uuid))
                        .map_or_else(|| uuid.clone(), |part| part.title()),
                })
                .collect();
            DriveRowVm {
                id: drive.id.clone(),
                title: host.map_or_else(|| drive.id.clone(), |host| host.title()),
                subtitle: lines.join("\n"),
                needs_access: read.is_some_and(|read| read.closed.contains(&drive.id)),
                partitions,
            }
        })
        .collect();
    DrivesVm {
        note: note.to_owned(),
        drives: rows,
        can_add: !full(machine) && !locked,
        why_not: (full(machine) && !locked).then(|| AT_MOST.to_owned()),
    }
}

fn extra_disks(machine: &Machine, read: Option<&Read>, off: bool) -> ExtraDisksVm {
    let note = if machine.installing {
        DISKS_INSTALLING
    } else if !off {
        DISKS_OFF_ONLY
    } else if is_raw(machine) {
        RAW_DISKS_SHORT
    } else {
        DISKS_SHORT
    };
    let editable = off && !machine.installing;
    let disks = machine
        .extra_disks
        .iter()
        .map(|disk| {
            let name = Path::new(&disk.path)
                .file_name()
                .map_or_else(|| disk.path.clone(), |name| name.to_string_lossy().into_owned());
            let size = read.and_then(|read| read.extra.get(&disk.path).copied());
            let size_note = match size {
                None => "Reading".to_owned(),
                Some(None) => "Missing".to_owned(),
                Some(Some(gib)) => format!("{gib} GiB"),
            };
            ExtraDiskVm {
                controller: None,
                title: format!("{name} ({size_note})"),
                path: disk.path.clone(),
                can_grow: editable
                    && check_growing(machine, &disk.path).is_ok()
                    && matches!(size, Some(Some(_))),
                can_remove: off,
            }
        })
        .collect();
    ExtraDisksVm {
        note: note.to_owned(),
        disks,
        can_add: editable && !full(machine),
        why_not: (editable && full(machine)).then(|| AT_MOST.to_owned()),
    }
}

fn snapshots(machine: &Machine, read: Option<&Read>, off: bool) -> SnapshotsVm {
    let on_drive = machine.starts_from_drive();
    let cannot = check_snapshots(machine).err().map(|refused| refused.0);
    let can_change = off && !machine.installing && !on_drive && cannot.is_none();
    let why_not = if on_drive {
        Some(ON_DRIVE)
    } else if machine.installing {
        Some("Windows has not finished installing.")
    } else if !off {
        Some(SHUT_DOWN_FIRST)
    } else {
        None
    };
    // Windows machines only: the other kinds have no change for it to be before.
    let auto = (machine.kind == Kind::Windows).then(|| {
        let why = if on_drive {
            Some(ON_DRIVE)
        } else if machine.throwaway {
            Some(NOT_FOR_THROWAWAY)
        } else {
            read.filter(|read| !read.can_hold).map(|_| AUTO_DISK)
        };
        AutoSnapshotVm {
            on: machine.auto_snapshot_on(),
            can_change: why.is_none(),
            subtitle: why.unwrap_or(AUTO_SHORT).to_owned(),
        }
    });
    let each_start = {
        let why = if on_drive {
            Some(ON_DRIVE.to_owned())
        } else if machine.throwaway {
            Some(NOT_FOR_THROWAWAY.to_owned())
        } else {
            read.filter(|read| !read.can_hold).map(|_| AUTO_DISK.to_owned())
        };
        let kept = machine.start_snapshots;
        let says = match kept {
            0 => "Off".to_owned(),
            1 => "Keeps the last one".to_owned(),
            kept => format!("Keeps the last {kept}"),
        };
        EachStartVm { kept, can_change: why.is_none(), subtitle: why.unwrap_or(says) }
    };
    // The newest first, as Overview names the first one; the read has the oldest first.
    let snapshots = read.map(|read| {
        read.snapshots
            .iter()
            .rev()
            .map(|(snapshot, when)| SnapshotRowVm {
                tag: snapshot.tag.clone(),
                name: snapshot.name.clone(),
                subtitle: if snapshot.automatic { format!("{AUTO_BY}, {when}") } else { when.clone() },
                automatic: snapshot.automatic,
            })
            .collect()
    });
    SnapshotsVm {
        note: if is_raw(machine) { RAW_SNAPSHOTS_SHORT } else { SNAPSHOTS_SHORT }.to_owned(),
        auto,
        each_start: Some(each_start),
        snapshots,
        can_take: can_change,
        can_manage: can_change,
        take_body: "This keeps the disk and the firmware settings as they are now.".into(),
        why_not: cannot.or(why_not.map(str::to_owned)),
    }
}

fn copies(machine: &Machine, read: Option<&Read>, off: bool) -> CopiesVm {
    let on_drive = machine.starts_from_drive();
    let can = off && !machine.installing && !on_drive;
    let why_not = if on_drive {
        Some(ON_DRIVE)
    } else if machine.installing {
        Some("It has not finished installing.")
    } else if !off {
        Some(SHUT_DOWN_FIRST)
    } else {
        None
    };
    CopiesVm {
        can,
        why_not: why_not.map(str::to_owned),
        throwaway: machine.throwaway,
        clean_state_behind: read
            .filter(|read| read.clean_behind && machine.throwaway)
            .map(|_| BEHIND.to_owned()),
    }
}
