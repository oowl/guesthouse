//! The Storage area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). The preview runs no job, so what the area
//! would read off the disk is made up here too.

use super::{Stage, on};
use crate::actions::storage::{Read, taken_text};

use crate::app::App;
use guesthouse_app_core::backend_offer::{Kept, Offer, Standing as SwitchStanding};
use guesthouse_app_core::host_drives::system_drive::Standing;
use guesthouse_app_core::host_drives::{HostDrive, HostPartition};
use guesthouse_app_core::machine::{Drive, ExtraDisk, SystemDrive};
use guesthouse_app_core::snapshots::Snapshot;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::TabId;
use guesthouse_ui::areas::placement::CardId;
use guesthouse_ui::areas::storage::{OfferedDriveVm, OfferedPartitionVm, StartDriveVm, StorageAsk};

const EXTRA: &str = "/var/lib/guesthouse-vms/w11/disk-2.qcow2";
const DRIVE: &str = "nvme-Samsung_SSD_990_PRO_2TB_S7KHNJ0X123456";
const ESP: &str = "5f0c3a52-61d4-4b8e-9a0c-1d2e3f405162";
const WINDOWS: &str = "a3c1e7d0-2b44-4f6e-8d1a-9c0b7e6f5a41";

pub const STAGES: &[Stage] = &[
    ("storage", |app| {
        app.tab = TabId::Storage;
        made_up(app);
    }),
    ("storage-running", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        if let Some(entry) = app.entry_mut("w11") {
            entry.status = Status { state: State::Running, slot: Some(1), ..Status::default() };
        }
    }),
    ("storage-ask-delete", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let body = "You can no longer go back to it. The machine stays as it is now.".to_owned();
        let question =
            StorageAsk::DeleteSnapshot { tag: "a".into(), title: "Delete Clean install?".into(), body };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("storage-ask-disk", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let question =
            StorageAsk::AddDisk { size: "50".into(), folder: "/var/lib/guesthouse-vms/w11".into() };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("storage-ask-drive", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let offered = vec![
            OfferedDriveVm {
                id: "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K1234567".into(),
                title: "WDC WD40EFRX, 4.0 TB".into(),
                subtitle: "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K1234567".into(),
                can_pick: true,
                partitions: Vec::new(),
            },
            OfferedDriveVm {
                id: "nvme-WD_BLACK_SN850X_1TB".into(),
                title: "WD_BLACK SN850X, 1.0 TB".into(),
                subtitle: "nvme-WD_BLACK_SN850X_1TB\nIn use, as / is mounted from nvme0n1p5.".into(),
                can_pick: false,
                partitions: vec![
                    offered_partition(
                        "Partition 1, 105 MB, EFI system partition, vfat",
                        "nvme0n1p1",
                        Some("In use, as nvme0n1p1 is mounted at /boot."),
                    ),
                    offered_partition("Partition 2, 16 MB, Microsoft reserved partition", "nvme0n1p2", None),
                    offered_partition(
                        "Partition 3, 499 GB, Windows, Basic data partition, ntfs",
                        "nvme0n1p3",
                        None,
                    ),
                    offered_partition(
                        "Partition 5, 500 GB, ext4",
                        "nvme0n1p5",
                        Some("In use, as nvme0n1p5 is mounted at /."),
                    ),
                ],
            },
        ];
        app.areas.storage.asking = Some(("w11".into(), StorageAsk::AddDrive { offered: Some(offered) }));
    }),
    ("storage-from-drive", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        if let Some(entry) = app.entry_mut("w11") {
            entry.machine.drives = Vec::new();
            entry.machine.system_drive = Some(SystemDrive::new(DRIVE, WINDOWS));
        }
        if let Some(read) = app.areas.storage.reads.get_mut("w11") {
            read.system_drive = Some(Standing::NeedsAccess);
        }
    }),
    ("storage-ask-start-drive", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        let drive = |id: &str, title: &str, why: &str, can_pick| StartDriveVm {
            id: id.into(),
            title: title.into(),
            subtitle: if why.is_empty() { id.into() } else { format!("{id}\n{why}") },
            can_pick,
            needs_access: false,
        };
        let offered = vec![
            drive(DRIVE, "Samsung SSD 990 PRO 2TB, 2.0 TB", "", true),
            drive(
                "nvme-WD_BLACK_SN850X_1TB",
                "WD_BLACK SN850X, 1.0 TB",
                "This PC itself runs from the drive nvme-WD_BLACK_SN850X_1TB, so no machine can start from it.",
                false,
            ),
        ];
        app.areas.storage.asking = Some(("w11".into(), StorageAsk::StartDrive { offered: Some(offered) }));
    }),
    ("storage-partitions", |app| {
        app.tab = TabId::Storage;
        made_up(app);
        if let Some(entry) = app.entry_mut("w11") {
            entry.machine.drives = vec![Drive::partitions(DRIVE, vec![ESP.into(), WINDOWS.into()])];
        }
    }),
    ("storage-overview", |app| {
        made_up(app);
        let question = StorageAsk::Duplicate {
            name: "Windows 11 (copy)".into(),
            cost: Some(
                "Its disk of 21.4 GiB shares its blocks with the original's, so this is quick.".into(),
            ),
            throwaway: true,
            throwaway_locked: false,
            delete: false,
        };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("backend", |app| backend(app, SwitchStanding::Ready, false)),
    ("backend-virtio", |app| backend(app, SwitchStanding::OnVirtio, false)),
    ("backend-ask", |app| {
        backend(app, SwitchStanding::Ready, false);
        let cost = "Its disk is written again for the other backend, which takes up to 41.3 GiB and can take \
                    some minutes. The one it has now stays, and the machine can go back to it. Windows sees a \
                    new network card there, so an address set by hand has to be set again.";
        let question = StorageAsk::SwitchBackend { native: true, cost: Some(cost.into()) };
        app.areas.storage.asking = Some(("w11".into(), question));
    }),
    ("backend-kept", |app| backend(app, SwitchStanding::Ready, true)),
    ("storage-plain", |app| {
        app.tab = TabId::Storage;
        app.selected = Some("plain".into());
        if let Some(entry) = app.entry_mut("plain") {
            entry.machine.iso = "/home/me/Downloads/FreeBSD-14.2-RELEASE-amd64-disc1.iso".into();
        }
        app.areas
            .storage
            .reads
            .insert("plain".into(), Read { disk: Some(Ok(32.0)), can_hold: true, ..Read::default() });
    }),
];

/// The Backend card, of a machine on QEMU, or of one on the native backend that keeps its disk from before.
fn backend(app: &mut App, standing: SwitchStanding, switched: bool) {
    app.tab = on(CardId::Backend);
    // The card is one of the page's last.
    app.page_to_end += 1;
    made_up(app);
    let kept = switched.then(|| Kept {
        backend: VmmBackend::Qemu,
        disk: "/mnt/fast/vms/disk.qcow2".into(),
        files: vec![("/mnt/fast/vms/disk.qcow2".into(), 41.3)],
        left: Vec::new(),
        asked: ["/mnt/fast/vms/disk.raw".into(), "/mnt/fast/vms/disk.qcow2".into()],
    });
    if let (true, Some(entry)) = (switched, app.entry_mut("w11")) {
        entry.machine.vmm_backend = VmmBackend::Native;
    }
    if let Some(read) = app.areas.storage.reads.get_mut("w11") {
        read.backend = Some(Offer { standing, kept });
    }
}

/// What a read of the Windows machine would find: a disk, an extra disk, a drive this user can't open,
/// and two snapshots, one of them Guesthouse's own.
fn made_up(app: &mut App) {
    let Some(entry) = app.entry_mut("w11") else { return };
    entry.machine.extra_disks = vec![ExtraDisk::attached(EXTRA.into())];
    entry.machine.drives = vec![Drive::new(DRIVE)];
    entry.machine.disk_folder = "/mnt/fast/vms".into();
    let snapshot = |tag: &str, name: &str, automatic| Snapshot {
        tag: tag.into(),
        name: name.into(),
        taken: 0,
        automatic,
    };
    let read = Read {
        disk: Some(Ok(128.0)),
        extra: [(EXTRA.to_owned(), Some(50.0))].into(),
        snapshots: vec![
            // 1 and 6 December 2026 (UTC), as the read would say them in this PC's zone.
            (snapshot("a", "Clean install", false), taken_text(1_796_149_200)),
            (snapshot("b", "Before the driver update", true), taken_text(1_796_547_720)),
        ],
        can_hold: true,
        listed: vec![HostDrive {
            id: DRIVE.into(),
            kernel_name: "nvme1n1".into(),
            bytes: 2_000_398_934_016,
            model: "Samsung SSD 990 PRO 2TB".into(),
            removable: false,
            in_use: None,
            serial: "S7KHNJ0X123456".into(),
            partitions: vec![
                partition(ESP, 1, 104_857_600, "EFI system partition", "vfat"),
                partition(WINDOWS, 3, 1_999_000_000_000, "Basic data partition", "ntfs"),
            ],
        }],
        closed: [DRIVE.to_owned()].into(),
        ..Read::default()
    };
    app.areas.storage.reads.insert("w11".into(), read);
}

fn offered_partition(title: &str, kernel_name: &str, why: Option<&str>) -> OfferedPartitionVm {
    let mut subtitle = kernel_name.to_owned();
    if let Some(why) = why {
        subtitle = format!("{subtitle}\n{why}");
    }
    OfferedPartitionVm { uuid: kernel_name.into(), title: title.into(), subtitle, can_pick: why.is_none() }
}

fn partition(uuid: &str, number: u32, bytes: u64, name: &str, filesystem: &str) -> HostPartition {
    HostPartition {
        uuid: uuid.into(),
        kernel_name: format!("nvme1n1p{number}"),
        number,
        bytes,
        name: name.into(),
        filesystem: filesystem.into(),
        label: String::new(),
        gpt: true,
        in_use: None,
    }
}
