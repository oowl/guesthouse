//! The Storage area's model tests: feed its `UiAction`s to `super::app_with`, look at
//! `view_model::build`. `display.rs` is the pattern. Disks are real qcow2 files `qemu-img` makes in the
//! scratch store; tasks (grow, snapshots, duplicate, export) are only seen asked for, never run.

use super::{act, app_with, machines, run_jobs};
use crate::actions::storage::{Read, StorageMsg, keep_up};
use crate::app::{App, Message};
use guesthouse_app_core::machine::load;
use guesthouse_app_core::snapshots::Snapshot;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::storage::{StorageAction, StorageAsk, StorageField};
use guesthouse_ui::{AppModel, PathKind, TabId, TextFieldId, UiAction};
use std::process::Command;

fn storage(action: StorageAction) -> UiAction {
    UiAction::Storage(action)
}

/// A 1 GiB qcow2 disk for the Windows machine, where its file says its disk is.
/// The app on the Storage tab, where the disk's card is, with w11's disk made.
fn with_disk(scratch: &Scratch) -> App {
    let mut app = app_with(scratch, machines(scratch));
    app.tab = TabId::Storage;
    let disk = app.entry("w11").unwrap().machine.disk.clone();
    std::fs::create_dir_all(std::path::Path::new(&disk).parent().unwrap()).unwrap();
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &disk, "1G"]).status().unwrap();
    assert!(made.success());
    app
}

fn area(model: &AppModel, n: usize) -> &guesthouse_ui::areas::storage::StorageArea {
    &model.machines[n].areas.storage
}

fn typed(app: &mut App, field: StorageField, value: &str) -> AppModel {
    act(app, UiAction::TextChanged { field: TextFieldId::Storage(field), value: value.to_owned() })
}

#[test]
fn the_disk_is_read_on_its_tab_and_its_size_shown() {
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    let model = crate::view_model::build(&app);
    assert_eq!(area(&model, 0).disk.as_ref().unwrap().subtitle, "Reading the disk");
    keep_up(&mut app);
    assert_eq!(app.jobs.whats(), ["read storage w11"]);
    // A second look while it reads asks for nothing more.
    keep_up(&mut app);
    assert_eq!(app.jobs.whats().len(), 1);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    let disk = area(&model, 0).disk.clone().unwrap();
    assert_eq!(disk.subtitle, "1 GiB");
    assert!(disk.can_grow && disk.grow_shown);
    // Read once: nothing changed, so nothing is read again.
    keep_up(&mut app);
    assert!(app.jobs.whats().is_empty());
    // Another tab reads nothing.
    act(&mut app, UiAction::SelectTab(TabId::Network));
    app.entry_mut("w11").unwrap().status.busy = true;
    keep_up(&mut app);
    assert!(app.jobs.whats().is_empty());
}

#[test]
fn overview_has_the_disk_read_for_its_card() {
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    app.tab = TabId::Overview;
    keep_up(&mut app);
    assert_eq!(app.jobs.whats(), ["read storage w11"]);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert_eq!(model.machines[0].specs.disk, "1 GB");
    // Once, until something it depends on changes.
    keep_up(&mut app);
    assert!(app.jobs.whats().is_empty());
}

#[test]
fn growing_the_disk_asks_its_size_then_launches_the_task() {
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    keep_up(&mut app);
    run_jobs(&mut app);
    let model = act(&mut app, storage(StorageAction::AskGrowDisk));
    assert_eq!(area(&model, 0).asking, Some(StorageAsk::Grow { path: None, smallest: 2, size: "2".into() }));
    // Smaller than it is now is refused, and the question stays.
    typed(&mut app, StorageField::GrowSize, "1");
    let model = act(&mut app, storage(StorageAction::Confirm));
    assert!(model.toast.as_ref().unwrap().is_error);
    assert!(area(&model, 0).asking.is_some());
    typed(&mut app, StorageField::GrowSize, "20");
    let model = act(&mut app, storage(StorageAction::Confirm));
    assert_eq!(area(&model, 0).asking, None);
    assert!(app.jobs.whats().contains(&"grow w11".to_owned()), "{:?}", app.jobs.whats());
}

#[test]
fn a_running_machine_s_storage_is_greyed_with_the_reason() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.entry_mut("w11").unwrap().status = Status { state: State::Running, ..Status::default() };
    let model = crate::view_model::build(&app);
    let area = area(&model, 0);
    let disk = area.disk.as_ref().unwrap();
    assert!(!disk.can_grow);
    assert_eq!(disk.why_not.as_deref(), Some("It can only grow while the VM is off."));
    let snapshots = area.snapshots.as_ref().unwrap();
    assert!(!snapshots.can_take);
    assert_eq!(snapshots.why_not.as_deref(), Some("Shut the VM down first."));
    assert!(!area.copies.as_ref().unwrap().can);
    let disc = area.disc.as_ref().unwrap();
    assert!(!disc.can_choose);
    assert_eq!(disc.why_not.as_deref(), Some("Shut the VM down to change the ISO."));
    assert_eq!(area.extra_disks.as_ref().unwrap().note, "Shut the VM down to change virtual disks.");
    // Drives can still change, for the next start.
    let drives = area.drives.as_ref().unwrap();
    assert!(drives.can_add);
    assert_eq!(drives.note, "Changes apply the next time the VM starts.");
}

/// Its disk is raw, and it has all of the page. One whose disk is no file is told what that can't do.
#[test]
fn a_native_machine_s_storage_is_whole() {
    use guesthouse_app_core::native_limits::{NO_GROWING, NO_SNAPSHOTS};
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    let raw = scratch.write("native/disk.raw", vec![0; 1 << 20]).display().to_string();
    for (disk, whole) in [(raw.as_str(), true), ("/dev/null", false)] {
        let machine = &mut app.entry_mut("w11").unwrap().machine;
        machine.disk = disk.to_owned();
        machine.vmm_backend = guesthouse_app_core::vmm_backend::VmmBackend::Native;
        keep_up(&mut app);
        run_jobs(&mut app);
        let model = crate::view_model::build(&app);
        let shown = area(&model, 0);
        let disk = shown.disk.as_ref().unwrap();
        assert_eq!((disk.can_grow, disk.why_not.as_deref()), (whole, (!whole).then_some(NO_GROWING)));
        let snapshots = shown.snapshots.as_ref().unwrap();
        assert!(snapshots.note.starts_with("Copies of the disk"));
        assert_eq!((snapshots.can_take, snapshots.can_manage), (whole, whole));
        assert_eq!(snapshots.why_not.as_deref(), (!whole).then_some(NO_SNAPSHOTS));
        assert_eq!(snapshots.auto.as_ref().unwrap().can_change, whole);
        let extra = shown.extra_disks.as_ref().unwrap();
        assert!(extra.can_add && extra.why_not.is_none() && extra.note.contains("raw disks"));
    }
}

#[test]
fn ubuntu_has_no_disc_drives_extra_disks_or_snapshots_as_in_the_gtk_app() {
    let scratch = Scratch::new();
    let app = app_with(&scratch, machines(&scratch));
    let model = crate::view_model::build(&app);
    let ubuntu = area(&model, 1);
    assert!(ubuntu.disk.is_some() && ubuntu.copies.is_some());
    assert!(ubuntu.disc.is_none() && ubuntu.drives.is_none());
    assert!(ubuntu.extra_disks.is_none() && ubuntu.snapshots.is_none());
}

#[test]
fn a_snapshot_is_named_then_taken_and_deleting_one_asks_first() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, storage(StorageAction::TakeSnapshot));
    // No name, no snapshot.
    act(&mut app, storage(StorageAction::Confirm));
    assert!(app.jobs.whats().is_empty());
    typed(&mut app, StorageField::SnapshotName, "Clean");
    let model = act(&mut app, storage(StorageAction::Confirm));
    assert_eq!(area(&model, 0).asking, None);
    assert!(app.jobs.whats().contains(&"take_snapshot w11".to_owned()));
    app.jobs.take();

    let snapshot =
        Snapshot { tag: "gh-1".into(), name: "Clean".into(), taken: 1_765_000_000, automatic: false };
    let read = Read { snapshots: vec![(snapshot, "2025-12-06 06:46".into())], ..Read::default() };
    app.areas.storage.reads.insert("w11".into(), read);
    let model = crate::view_model::build(&app);
    let rows = area(&model, 0).snapshots.as_ref().unwrap().snapshots.clone().unwrap();
    assert_eq!(rows[0].name, "Clean");
    let model = act(&mut app, storage(StorageAction::AskDeleteSnapshot("gh-1".into())));
    let Some(StorageAsk::DeleteSnapshot { title, body, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert_eq!(title, "Delete Clean?");
    assert!(body.contains("no longer go back"));
    // Cancel leaves it.
    act(&mut app, storage(StorageAction::Cancel));
    assert!(app.jobs.whats().is_empty());
    let model = act(&mut app, storage(StorageAction::AskGoBack("gh-1".into())));
    let Some(StorageAsk::GoBack { body, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert!(body.contains("since 2025-12-06 06:46 is lost"));
    act(&mut app, storage(StorageAction::Confirm));
    assert_eq!(app.jobs.whats(), ["go_back w11"]);
}

/// Overview names the first one as the latest. Each row's buttons go by its tag, whatever its place.
#[test]
fn the_newest_snapshot_is_first_and_each_is_acted_on_by_its_tag() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let took = |tag: &str, name: &str, taken: i64| {
        let snapshot = Snapshot { tag: tag.into(), name: name.into(), taken, automatic: false };
        (snapshot, format!("day {taken}"))
    };
    // As a read has them, the last two in the same second.
    let snapshots = vec![took("gh-1", "Clean", 1), took("gh-2", "Drivers", 2), took("gh-3", "Games", 2)];
    app.areas.storage.reads.insert("w11".into(), Read { snapshots, ..Read::default() });
    let model = crate::view_model::build(&app);
    let rows = area(&model, 0).snapshots.as_ref().unwrap().snapshots.clone().unwrap();
    let listed: Vec<(&str, &str)> =
        rows.iter().map(|row| (row.name.as_str(), row.subtitle.as_str())).collect();
    assert_eq!(listed, [("Games", "day 2"), ("Drivers", "day 2"), ("Clean", "day 1")]);

    let model = act(&mut app, storage(StorageAction::AskGoBack(rows[2].tag.clone())));
    let Some(StorageAsk::GoBack { tag, title, body }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert_eq!((tag.as_str(), title.as_str()), ("gh-1", "Go Back to Clean?"));
    assert!(body.contains("since day 1 is lost"), "{body}");
    let model = act(&mut app, storage(StorageAction::AskDeleteSnapshot(rows[0].tag.clone())));
    let Some(StorageAsk::DeleteSnapshot { tag, title, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert_eq!((tag.as_str(), title.as_str()), ("gh-3", "Delete Games?"));
}

#[test]
fn an_extra_disk_is_made_attached_and_removed_with_its_file() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.tab = TabId::Storage;
    let model = act(&mut app, storage(StorageAction::AddDisk));
    let Some(StorageAsk::AddDisk { size, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert_eq!(size, "50");
    act(&mut app, storage(StorageAction::ChooseDiskFolder));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    assert!(matches!(request.kind, PathKind::Open { folders: true, .. }));
    let folder = scratch.path("extra");
    std::fs::create_dir_all(&folder).unwrap();
    act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![folder.clone()] });
    typed(&mut app, StorageField::DiskSize, "1");
    act(&mut app, storage(StorageAction::CreateDisk));
    assert_eq!(app.jobs.whats(), ["add disk w11"]);
    run_jobs(&mut app);
    assert_eq!(app.toast, None);
    let disks = load(&app.context, "w11").unwrap().extra_disks;
    assert_eq!(disks.len(), 1);
    assert!(disks[0].path.starts_with(folder.to_str().unwrap()));
    let path = disks[0].path.clone();
    assert!(std::path::Path::new(&path).exists());
    // The window shows it once the file is saved, and its size once it's read.
    keep_up(&mut app);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    let row = &area(&model, 0).extra_disks.as_ref().unwrap().disks[0];
    assert!(row.title.ends_with("(1 GiB)"), "{}", row.title);

    act(&mut app, storage(StorageAction::AskRemoveDisk(path.clone())));
    act(&mut app, storage(StorageAction::RemoveDisk { delete: true }));
    run_jobs(&mut app);
    assert!(app.entry("w11").unwrap().machine.extra_disks.is_empty());
    assert!(!std::path::Path::new(&path).exists());
}

#[test]
fn only_an_iso_goes_in_the_drive() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, storage(StorageAction::ChooseIso));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    let model =
        act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![scratch.path("notes.txt")] });
    let toast = model.toast.expect("said");
    assert!(toast.is_error && toast.message.contains("is not an ISO"), "{}", toast.message);
    assert!(app.jobs.whats().is_empty());

    let iso = scratch.path("win.iso");
    std::fs::write(&iso, b"not really").unwrap();
    act(&mut app, storage(StorageAction::ChooseIso));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![iso.clone()] });
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert_eq!(area(&model, 0).disc.as_ref().unwrap().subtitle, iso.to_str().unwrap());
    act(&mut app, storage(StorageAction::Eject));
    run_jobs(&mut app);
    assert!(load(&app.context, "w11").unwrap().iso.is_empty());
}

#[test]
fn a_duplicate_says_its_cost_first_and_throwaway_comes_with_its_delete() {
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    let model = act(&mut app, storage(StorageAction::Duplicate));
    let Some(StorageAsk::Duplicate { cost, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert_eq!(cost, None);
    // Delete It Once It Has Stopped only with Throwaway.
    act(&mut app, storage(StorageAction::ToggleCopyDelete));
    act(&mut app, storage(StorageAction::ToggleCopyThrowaway));
    let model = act(&mut app, storage(StorageAction::ToggleCopyDelete));
    let Some(StorageAsk::Duplicate { throwaway, delete, .. }) = area(&model, 0).asking.clone() else {
        panic!("the question")
    };
    assert!(throwaway && delete);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    match area(&model, 0).asking.clone() {
        Some(StorageAsk::Duplicate { cost: Some(cost), name, .. }) => {
            assert!(cost.contains("GiB"), "{cost}");
            assert!(!name.is_empty());
            act(&mut app, storage(StorageAction::Confirm));
            assert!(app.jobs.whats().contains(&"duplicate w11".to_owned()));
        }
        // Where the scratch store can't hold a copy, why is said and the question goes.
        None => assert!(model.toast.as_ref().unwrap().is_error),
        other => panic!("{other:?}"),
    }
}

/// The question is in Copies, the page's last card, and Overview's menu asks it too. What is typed or
/// chosen before the cost is known stays, and so does the page, which can be scrolled elsewhere by then.
#[test]
fn a_duplicate_s_cost_changes_nothing_else_of_its_question() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectTab(TabId::Storage));
    for (nth, name) in [(1, None), (2, Some("Spare"))] {
        assert_eq!(act(&mut app, storage(StorageAction::Duplicate)).page_to_end, nth);
        if let Some(name) = name {
            typed(&mut app, StorageField::CopyName, name);
            act(&mut app, storage(StorageAction::ToggleCopyThrowaway));
        }
        let planned = Ok("It takes no room.".to_owned());
        app.update(Message::Storage(StorageMsg::Planned("w11".into(), planned)));
        let model = crate::view_model::build(&app);
        assert_eq!(model.page_to_end, nth);
        let asked = StorageAsk::Duplicate {
            name: name.unwrap_or("Windows 11 Copy").into(),
            cost: Some("It takes no room.".into()),
            throwaway: name.is_some(),
            throwaway_locked: false,
            delete: false,
        };
        assert_eq!(area(&model, 0).asking, Some(asked));
    }
    act(&mut app, storage(StorageAction::Confirm));
    assert!(app.jobs.whats().contains(&"duplicate w11".to_owned()), "{:?}", app.jobs.whats());
}

#[test]
fn export_asks_where_and_import_takes_only_an_export() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, storage(StorageAction::Export));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    let PathKind::Save { name, .. } = request.kind else { panic!("a save chooser") };
    assert_eq!(name.as_deref(), Some("w11.guesthouse"));
    act(&mut app, UiAction::PathsChosen { id: request.id, paths: Vec::new() });
    assert!(app.jobs.whats().is_empty(), "cancelled");

    act(&mut app, storage(StorageAction::Import));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    let model = act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![scratch.path("w.iso")] });
    assert!(model.toast.as_ref().unwrap().message.contains("is not a machine exported by Guesthouse"));
    // A file that only looks like one: the import says why it couldn't, and nothing is added.
    let fake = scratch.path("w.guesthouse");
    std::fs::write(&fake, b"nope").unwrap();
    act(&mut app, storage(StorageAction::Import));
    let request = crate::view_model::build(&app).path_request.expect("a chooser");
    let model = act(&mut app, UiAction::PathsChosen { id: request.id, paths: vec![fake] });
    assert!(model.toast.as_ref().unwrap().message.starts_with("Importing the machine"));
    assert_eq!(app.jobs.whats(), ["import"]);
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert!(model.toast.as_ref().unwrap().is_error);
    assert_eq!(model.machines.len(), 2);
}

#[test]
fn add_drive_lists_this_pc_s_drives_and_the_auto_snapshot_switch_saves() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, storage(StorageAction::AddDrive));
    assert_eq!(area(&model, 0).asking, Some(StorageAsk::AddDrive { offered: None }));
    // Reads the PC's own list of disks; changes nothing.
    run_jobs(&mut app);
    let model = crate::view_model::build(&app);
    assert!(matches!(area(&model, 0).asking, Some(StorageAsk::AddDrive { offered: Some(_) })));
    act(&mut app, storage(StorageAction::Cancel));

    let was = app.entry("w11").unwrap().machine.auto_snapshot_on();
    act(&mut app, storage(StorageAction::ToggleAutoSnapshot));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().auto_snapshot, Some(!was));
}

#[test]
fn how_many_start_snapshots_to_keep_is_chosen_and_saved() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = crate::view_model::build(&app);
    let each = area(&model, 0).snapshots.as_ref().unwrap().each_start.clone().unwrap();
    assert_eq!((each.kept, each.subtitle.as_str()), (0, "Off"));
    act(&mut app, storage(StorageAction::KeepStartSnapshots(5)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().start_snapshots, 5);
    let model = crate::view_model::build(&app);
    let each = area(&model, 0).snapshots.as_ref().unwrap().each_start.clone().unwrap();
    assert_eq!((each.kept, each.subtitle.as_str()), (5, "Keeps the last 5"));
    // More than the most a machine keeps is brought down to it.
    act(&mut app, storage(StorageAction::KeepStartSnapshots(900)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().start_snapshots, 30);
}

#[test]
fn an_info_button_opens_its_words_and_a_second_press_closes_them() {
    let scratch = Scratch::new();
    let mut app = with_disk(&scratch);
    let model = act(&mut app, storage(StorageAction::Explain("st-drives-info".into())));
    assert_eq!(area(&model, 0).explained.as_deref(), Some("st-drives-info"));
    let model = act(&mut app, storage(StorageAction::Explain("st-auto".into())));
    assert_eq!(area(&model, 0).explained.as_deref(), Some("st-auto"));
    let model = act(&mut app, storage(StorageAction::Explain("st-auto".into())));
    assert_eq!(area(&model, 0).explained, None);
}

#[test]
fn the_choosers_have_the_gtk_apps_titles_and_kinds_of_file() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.tab = TabId::Storage;
    let chooser = |app: &mut App, action| {
        act(app, storage(action));
        let request = crate::view_model::build(app).path_request.expect("a chooser");
        let filter = request.filters.first().map(|filter| (filter.name.clone(), filter.suffixes.clone()));
        (request.title, filter)
    };
    let (title, filter) = chooser(&mut app, StorageAction::ChooseIso);
    assert_eq!(title.as_deref(), Some("Choose an ISO"));
    assert_eq!(filter, Some(("Disc images".to_owned(), vec!["iso".to_owned()])));
    let (title, filter) = chooser(&mut app, StorageAction::AttachDisk);
    assert_eq!(title.as_deref(), Some("Attach Virtual Disk"));
    assert_eq!(filter.map(|(name, _)| name).as_deref(), Some("qcow2 disks"));
    let (title, filter) = chooser(&mut app, StorageAction::ChooseDiskFolder);
    assert_eq!((title.as_deref(), filter), (Some("Choose Folder for Virtual Disk"), None));
}

#[test]
fn the_report_token_and_share_choosers_have_the_gtk_apps_words() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let words = |app: &mut App, action| {
        act(app, action);
        let request = crate::view_model::build(app).path_request.expect("a chooser");
        (request.title, request.filters.first().map(|filter| filter.name.clone()))
    };
    use guesthouse_ui::areas::network::NetworkAction;
    let token = words(&mut app, UiAction::Network(NetworkAction::ChooseToken));
    assert_eq!(token, (Some("Choose the Guest Token File".to_owned()), Some("Token files".to_owned())));
    let folder = words(&mut app, UiAction::Network(NetworkAction::ChooseFolder));
    assert_eq!(folder, (Some("Choose a Folder to Share".to_owned()), None));
}

#[test]
fn partitions_of_a_drive_are_added_one_at_a_time_shown_under_it_and_taken_out_alone() {
    use guesthouse_app_core::host_drives::{HostDrive, HostPartition};
    use guesthouse_app_core::machine::Drive;
    const DRIVE: &str = "nvme-Some_SSD_1";
    const ESP: &str = "5f0c3a52-61d4-4b8e-9a0c-1d2e3f405162";
    const WINDOWS: &str = "a3c1e7d0-2b44-4f6e-8d1a-9c0b7e6f5a41";
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.tab = TabId::Storage;
    let pick =
        |partition: &str| StorageAction::PickPartition { drive: DRIVE.into(), partition: partition.into() };
    act(&mut app, storage(pick(ESP)));
    run_jobs(&mut app);
    act(&mut app, storage(pick(WINDOWS)));
    run_jobs(&mut app);
    let both = Drive::partitions(DRIVE, vec![ESP.into(), WINDOWS.into()]);
    assert_eq!(load(&app.context, "w11").unwrap().drives, [both], "one drive, one disk in the guest");

    // As a read of this PC would find it: the drive, its partitions, and that this user can't open them.
    let partition = |uuid: &str, number, name: &str| HostPartition {
        uuid: uuid.into(),
        kernel_name: format!("nvme0n1p{number}"),
        number,
        bytes: 104_857_600,
        name: name.into(),
        filesystem: String::new(),
        label: String::new(),
        gpt: true,
        in_use: None,
    };
    let host = HostDrive {
        id: DRIVE.into(),
        kernel_name: "nvme0n1".into(),
        bytes: 2_000_000_000_000,
        model: "Some SSD".into(),
        removable: false,
        in_use: Some("/ is mounted from nvme0n1p5".into()),
        serial: "S1".into(),
        partitions: vec![partition(ESP, 1, "EFI"), partition(WINDOWS, 3, "Windows")],
    };
    let read = Read { listed: vec![host], closed: [DRIVE.to_owned()].into(), ..Read::default() };
    app.areas.storage.reads.insert("w11".into(), read);
    let model = crate::view_model::build(&app);
    let row = &area(&model, 0).drives.as_ref().unwrap().drives[0];
    let titles: Vec<&str> = row.partitions.iter().map(|part| part.title.as_str()).collect();
    assert_eq!(titles, ["Partition 1, 105 MB, EFI", "Partition 3, 105 MB, Windows"]);
    assert!(row.needs_access);

    // Give Access gives the chosen partitions, not the drive this PC runs from.
    let model = act(&mut app, storage(StorageAction::GiveAccess(DRIVE.into())));
    let Some(StorageAsk::DriveAccess { body, command }) = area(&model, 0).asking.clone() else {
        panic!("no access question")
    };
    assert!(body.contains("the chosen partitions of"), "{body}");
    assert!(command.contains(&format!("70-guesthouse-partition-{ESP}.rules")), "{command}");
    assert!(command.contains(&format!("ID_PART_ENTRY_UUID=={WINDOWS}")) || command.contains(WINDOWS));
    assert!(!command.contains("DEVTYPE}==\"disk\""), "{command}");
    act(&mut app, storage(StorageAction::Cancel));

    let remove =
        |partition: &str| StorageAction::RemovePartition { drive: DRIVE.into(), partition: partition.into() };
    act(&mut app, storage(remove(ESP)));
    run_jobs(&mut app);
    assert_eq!(load(&app.context, "w11").unwrap().drives, [Drive::partitions(DRIVE, vec![WINDOWS.into()])]);
    act(&mut app, storage(remove(WINDOWS)));
    run_jobs(&mut app);
    assert!(load(&app.context, "w11").unwrap().drives.is_empty(), "never the whole drive");
}
