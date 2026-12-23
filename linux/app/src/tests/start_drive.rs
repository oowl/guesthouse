//! The Storage page's Starts From row: a machine set to a whole drive of this PC and back, on a made-up
//! PC whose one drive is a file in the scratch store.

use super::{act, app_with, machines, run_jobs};
use crate::app::App;
use guesthouse_app_core::machine::load;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::storage::{StorageAction, StorageArea, StorageAsk};
use guesthouse_ui::{AppModel, TabId, UiAction};
use std::os::unix::fs::{PermissionsExt, symlink};

const DRIVE: &str = "nvme-Lab_SSD_1";
const TABLE: &str = "c4a1d5f2-0b7e-4c36-9b52-6a0f8d1e2c33";
const EFI: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

/// One NVMe drive with a Windows on it, which nothing uses.
fn drive_with_windows(scratch: &Scratch) {
    let disk = "block/nvme7n1";
    for (file, text) in [
        ("dev", "259:70\n"),
        ("size", "2000000\n"),
        ("removable", "0\n"),
        ("device/model", "Lab SSD\n"),
        ("queue/logical_block_size", "512\n"),
        ("queue/physical_block_size", "4096\n"),
        ("nvme7n1p1/partition", "1\n"),
        ("nvme7n1p1/dev", "259:71\n"),
        ("nvme7n1p1/size", "1000\n"),
        ("nvme7n1p2/partition", "2\n"),
        ("nvme7n1p2/dev", "259:72\n"),
        ("nvme7n1p2/size", "1900000\n"),
    ] {
        scratch.write(&format!("{disk}/{file}"), text);
    }
    let table = format!("E:ID_SERIAL=Lab_SSD_1\nE:ID_PART_TABLE_TYPE=gpt\nE:ID_PART_TABLE_UUID={TABLE}\n");
    scratch.write("udev/b259:70", table);
    scratch.write("udev/b259:71", format!("E:ID_FS_TYPE=vfat\nE:ID_PART_ENTRY_TYPE={EFI}\n"));
    scratch.write("udev/b259:72", "E:ID_FS_TYPE=ntfs\n");
    scratch.write("dev/nvme7n1", "");
    std::fs::create_dir_all(scratch.path("drive-ids")).unwrap();
    symlink(scratch.path("dev/nvme7n1"), scratch.path(&format!("drive-ids/{DRIVE}"))).unwrap();
}

fn app_on_storage(scratch: &Scratch) -> App {
    drive_with_windows(scratch);
    let mut app = app_with(scratch, machines(scratch));
    app.tab = TabId::Storage;
    std::fs::create_dir_all(app.context.paths.firmware.vars.parent().unwrap()).unwrap();
    std::fs::write(&app.context.paths.firmware.vars, "blank firmware settings").unwrap();
    app
}

fn storage(app: &mut App, action: StorageAction) -> AppModel {
    act(app, UiAction::Storage(action));
    // What a look or an answer asks for next is done too, as the window's threads would.
    run_jobs(app);
    run_jobs(app);
    crate::view_model::build(app)
}

fn area(model: &AppModel) -> &StorageArea {
    &model.machines[0].areas.storage
}

#[test]
fn a_machine_is_set_to_a_drive_and_back_to_its_image() {
    let scratch = Scratch::new();
    let mut app = app_on_storage(&scratch);
    let before = load(&app.context, "w11").unwrap();
    let model = crate::view_model::build(&app);
    let from = area(&model).starts_from.clone().unwrap();
    assert_eq!((from.subtitle.as_str(), from.on_drive, from.can_change), ("Its disk image", false, true));
    assert!(model.machines[1].areas.storage.starts_from.is_none(), "Windows only");

    let model = act(&mut app, UiAction::Storage(StorageAction::ChooseStartDrive));
    assert_eq!(area(&model).asking, Some(StorageAsk::StartDrive { offered: None }));
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    let Some(StorageAsk::StartDrive { offered: Some(offered) }) = &area(&model).asking else {
        panic!("no drives")
    };
    assert_eq!(offered.len(), 1);
    assert!(offered[0].can_pick && offered[0].id == DRIVE, "{offered:?}");

    let model = storage(&mut app, StorageAction::PickStartDrive(DRIVE.into()));
    let Some(StorageAsk::StartDriveStep { body, copy, .. }) = &area(&model).asking else {
        panic!("not what to do first: {:?}", model.toast)
    };
    let machine = load(&app.context, "w11").unwrap();
    assert!(body.contains("powercfg /hibernate off"), "{body}");
    assert_eq!(*copy, std::fs::read_to_string(machine.token_file(&app.context)).unwrap().trim());
    assert_eq!(machine.system_drive.as_ref().map(|system| system.id.as_str()), Some(DRIVE));

    // What is about the image is greyed with the reason, and what would change Windows isn't there.
    let from = area(&model).starts_from.clone().unwrap();
    assert!(from.on_drive && from.subtitle.contains(DRIVE) && from.needs_access.is_none(), "{from:?}");
    assert!(!area(&model).disk.as_ref().unwrap().grow_shown);
    let (snapshots, copies) =
        (area(&model).snapshots.as_ref().unwrap(), area(&model).copies.as_ref().unwrap());
    assert!(!snapshots.can_take && !snapshots.can_manage && !copies.can);
    for why in [&snapshots.why_not, &copies.why_not] {
        assert!(why.as_ref().unwrap().starts_with("It starts from a drive of this PC"), "{why:?}");
    }
    let areas = &model.machines[0].areas;
    assert!(areas.network.remote_access.is_none() && areas.network.remote_view.is_none());
    let graphics = format!("{:?}", areas.display.graphics);
    assert!(!graphics.contains("DLSS") && !graphics.contains("Faster Programs"), "{graphics}");

    storage(&mut app, StorageAction::UseDiskImage);
    assert_eq!(load(&app.context, "w11").unwrap(), before);
}

#[test]
fn it_changes_only_while_the_machine_is_off() {
    let scratch = Scratch::new();
    let mut app = app_on_storage(&scratch);
    app.entry_mut("w11").unwrap().status =
        Status { state: State::Running, slot: Some(1), ..Status::default() };
    let model = crate::view_model::build(&app);
    let from = area(&model).starts_from.clone().unwrap();
    assert!(!from.can_change);
    assert_eq!(from.why_not.as_deref(), Some("Shut the VM down to change it."));
}

#[test]
fn a_drive_that_is_in_use_or_not_this_users_says_so() {
    let scratch = Scratch::new();
    let mut app = app_on_storage(&scratch);
    scratch.write("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n");
    let model = storage(&mut app, StorageAction::ChooseStartDrive);
    let Some(StorageAsk::StartDrive { offered: Some(offered) }) = &area(&model).asking else {
        panic!("no drives")
    };
    assert!(!offered[0].can_pick && offered[0].subtitle.contains("is mounted at /mnt/win"), "{offered:?}");
    // One picked all the same, as the list was read a while ago, is refused.
    let model = storage(&mut app, StorageAction::PickStartDrive(DRIVE.into()));
    assert!(model.toast.as_ref().unwrap().message.contains("is mounted at /mnt/win"));
    assert!(area(&model).asking.is_none());
    assert!(load(&app.context, "w11").unwrap().system_drive.is_none());

    scratch.write("mountinfo", "");
    let node = scratch.path("dev/nvme7n1");
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o400)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&node).is_ok() {
        return; // Root opens anything.
    }
    let model = storage(&mut app, StorageAction::ChooseStartDrive);
    let Some(StorageAsk::StartDrive { offered: Some(offered) }) = &area(&model).asking else {
        panic!("no drives")
    };
    assert!(offered[0].needs_access && !offered[0].can_pick, "{offered:?}");
    let model = storage(&mut app, StorageAction::GiveStartDriveAccess(DRIVE.into()));
    let Some(StorageAsk::StartDriveStep { copy, .. }) = &area(&model).asking else { panic!("no step") };
    assert!(copy.contains("ID_SERIAL}==\"Lab_SSD_1\""), "{copy}");
}

/// A printer added there would stay when that Windows starts the PC.
#[test]
fn this_pcs_printers_are_not_offered_to_a_windows_on_a_drive() {
    let scratch = Scratch::new();
    let mut app = app_on_storage(&scratch);
    let entry = app.entry_mut("w11").unwrap();
    entry.status = Status { state: State::Running, slot: Some(1), ..Status::default() };
    assert!(crate::actions::devices::printers::offered(entry));
    entry.machine.system_drive = Some(guesthouse_app_core::machine::SystemDrive::new(DRIVE, TABLE));
    assert!(!crate::actions::devices::printers::offered(entry));
}
