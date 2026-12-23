//! The Advanced page's Backend card: a machine switched to the native backend and back, as the window asks
//! for it. The tasks are only seen asked for here; `app-core`'s own tests run them.

use super::{act, app_with, machines, run_jobs};
use crate::actions::storage::keep_up;
use crate::app::App;
use guesthouse_app_core::actions::Task;
use guesthouse_app_core::backend_switch::{SWITCH_TASK, switch};
use guesthouse_app_core::machine::load;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_app_core::testing::{Scratch, with_native_backend};
use guesthouse_app_core::vm_host::LocalHost;
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::areas::placement::{CardId, has, tab_of};
use guesthouse_ui::areas::storage::{BackendVm, StorageAction, StorageAsk};
use guesthouse_ui::{AppModel, UiAction};
use std::process::Command;

/// The app on the page the card is on, with w11's disk made and its storage read.
fn on_the_card(scratch: &Scratch, has_native: bool) -> App {
    let mut all = machines(scratch);
    all[0].nvme = true;
    all[0].virtio_net = true;
    let disk = all[0].disk.clone();
    std::fs::create_dir_all(std::path::Path::new(&disk).parent().unwrap()).unwrap();
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &disk, "1G"]).status().unwrap();
    assert!(made.success());
    std::fs::write(&all[0].vars, "firmware").unwrap();
    let mut app = app_with(scratch, all);
    if has_native {
        with_native_backend(scratch, &app.context.clone());
    }
    app.tab = tab_of(CardId::Backend).unwrap();
    read(&mut app);
    app
}

fn read(app: &mut App) {
    keep_up(app);
    run_jobs(app);
}

fn card(app: &App) -> BackendVm {
    crate::view_model::build(app).machines[0].areas.storage.backend.clone().unwrap()
}

fn asking(model: &AppModel) -> Option<StorageAsk> {
    model.machines[0].areas.storage.asking.clone()
}

fn storage(app: &mut App, action: StorageAction) -> AppModel {
    act(app, UiAction::Storage(action))
}

#[test]
fn a_build_without_the_native_backend_shows_no_card() {
    let scratch = Scratch::new();
    let app = on_the_card(&scratch, false);
    assert!(!has(&crate::view_model::build(&app).machines[0], CardId::Backend));
}

#[test]
fn the_switch_says_what_it_takes_and_starts_only_with_a_yes() {
    let scratch = Scratch::new();
    let mut app = on_the_card(&scratch, true);
    let now = card(&app);
    assert_eq!((now.native, now.can_change, now.subtitle.as_str()), (false, true, "Runs on QEMU"));
    let model = storage(&mut app, StorageAction::AskSwitchBackend);
    assert_eq!(asking(&model), Some(StorageAsk::SwitchBackend { native: true, cost: None }));
    // Nothing starts before it is known what it takes.
    storage(&mut app, StorageAction::Confirm);
    assert_eq!(app.jobs.whats(), ["plan switch w11"]);
    run_jobs(&mut app);
    let Some(StorageAsk::SwitchBackend { cost: Some(cost), .. }) = asking(&crate::view_model::build(&app))
    else {
        panic!("no cost")
    };
    assert!(cost.contains("written again") && cost.contains("can go back"), "{cost}");
    let model = storage(&mut app, StorageAction::Confirm);
    assert_eq!(asking(&model), None);
    assert!(app.jobs.whats().contains(&"switch_backend w11".to_owned()), "{:?}", app.jobs.whats());
}

#[test]
fn a_running_machine_can_not_be_switched() {
    let scratch = Scratch::new();
    let mut app = on_the_card(&scratch, true);
    app.entry_mut("w11").unwrap().status =
        Status { state: State::Running, slot: Some(1), ..Status::default() };
    let now = card(&app);
    assert_eq!((now.can_change, now.why_not.as_deref()), (false, Some("Shut the VM down first.")));
}

#[test]
fn a_windows_on_virtio_is_sent_to_nvme_from_the_card() {
    let scratch = Scratch::new();
    let mut app = on_the_card(&scratch, true);
    let mut machine = load(&app.context, "w11").unwrap();
    machine.virtio_disk = true;
    machine.save_disk_place(&app.context).unwrap();
    app.entry_mut("w11").unwrap().machine = machine;
    read(&mut app);
    let now = card(&app);
    assert!(!now.can_change && now.can_leave_virtio, "{now:?}");
    storage(&mut app, StorageAction::AskSwitchBackend);
    assert!(app.jobs.whats().is_empty(), "the switch is greyed");
    storage(&mut app, StorageAction::LeaveVirtio);
    run_jobs(&mut app);
    run_jobs(&mut app);
    let now = card(&app);
    assert!(!now.can_leave_virtio && now.why_not.as_ref().unwrap().starts_with("The next start"), "{now:?}");
}

#[test]
fn what_a_switch_kept_can_be_gone_back_to_and_forgotten() {
    let scratch = Scratch::new();
    let mut app = on_the_card(&scratch, true);
    let before = load(&app.context, "w11").unwrap();
    let context = app.context.clone();
    // A switch starts no VM, so it asks nothing of this.
    let host = LocalHost::new(&context);
    switch(&mut Task::new(&context, &host, SWITCH_TASK, before.clone()), VmmBackend::Native).unwrap();
    app.entry_mut("w11").unwrap().machine = load(&context, "w11").unwrap();
    read(&mut app);
    let now = card(&app);
    assert_eq!((now.native, now.subtitle.as_str()), (true, "Runs on the native backend"));
    let kept = now.kept.unwrap();
    assert!(!now.can_change && kept.can_change);
    assert!(kept.subtitle.starts_with("It ran on QEMU before.") && kept.subtitle.contains(&before.disk));

    let Some(StorageAsk::PutOldDiskBack { disk, body }) =
        asking(&storage(&mut app, StorageAction::AskPutOldDiskBack))
    else {
        panic!("not asked")
    };
    assert_eq!(disk, before.disk);
    assert!(body.contains("What was done on it since is not in there."), "{body}");
    storage(&mut app, StorageAction::Confirm);
    assert!(app.jobs.whats().contains(&"put_old_disk_back w11".to_owned()));
    app.jobs.take();

    let Some(StorageAsk::ForgetOldDisk { asked, body }) =
        asking(&storage(&mut app, StorageAction::AskForgetOldDisk))
    else {
        panic!("not asked")
    };
    assert_eq!(asked, [load(&context, "w11").unwrap().disk, before.disk]);
    assert!(body.contains("None of them is deleted"), "{body}");
    storage(&mut app, StorageAction::Confirm);
    assert!(app.jobs.whats().contains(&"forget_old_disk w11".to_owned()));
}
