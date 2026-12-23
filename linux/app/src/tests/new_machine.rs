//! The New Machine area's model tests: feed its `UiAction`s to `super::app_with`, look at
//! `view_model::build`. `display.rs` is the pattern. Discs are tiny ISOs `genisoimage` makes in the
//! scratch store; a machine is made there, and its start is only seen asked for, never run. Setup's
//! checks read this PC (the scratch context's stand-ins) and change nothing.

use super::{act, app_with, machines};
use crate::actions::new_machine::NewMachineMsg;
use crate::actions::new_machine::setup::{SetupMsg, Step};
use crate::app::{App, Message};
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::testing::{Scratch, with_native_backend};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_ui::areas::new_machine::{NewMachineAction, NewMachineDialogVm, NewMachineField, SetupVm};
use guesthouse_ui::{AppModel, TabId, TextFieldId, UiAction};
use std::path::PathBuf;
use std::process::Command;

fn nm(action: NewMachineAction) -> UiAction {
    UiAction::NewMachine(action)
}

fn dialog(model: &AppModel) -> &NewMachineDialogVm {
    model.areas.new_machine.dialog.as_ref().expect("New Machine is open")
}

/// Runs the held jobs named `what`, and keeps the rest held.
fn run(app: &mut App, what: &str) {
    let (ours, rest): (Vec<_>, Vec<_>) = app.jobs.take().into_iter().partition(|job| job.what == what);
    assert!(!ours.is_empty(), "no job {what}");
    if let crate::app::Jobs::Held(held) = &mut app.jobs {
        held.extend(rest);
    }
    for job in ours {
        let answer = (job.run)(&app.context.clone());
        app.update(answer);
    }
}

/// Answers the chooser the area opened with `path`.
fn choose(app: &mut App, path: PathBuf) -> AppModel {
    let id = app.areas.path.as_ref().expect("a chooser").0.id;
    act(app, UiAction::PathsChosen { id, paths: vec![path] })
}

/// A disc with one file on it, which is no system Guesthouse knows.
fn tiny_iso(scratch: &Scratch) -> Option<PathBuf> {
    let folder = scratch.path("disc");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("README"), "hello").unwrap();
    let iso = scratch.path("tiny.iso");
    let made = Command::new("genisoimage").args(["-quiet", "-o"]).arg(&iso).arg(&folder).status().ok()?;
    made.success().then_some(iso)
}

#[test]
fn new_machine_starts_with_the_kinds_and_reads_the_pc_on_a_job() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::OpenNewMachine);
    assert_eq!(app.jobs.whats(), ["new machine facts"]);
    let kinds = dialog(&model).kinds.as_ref().unwrap();
    let titles: Vec<_> = kinds.iter().map(|kind| kind.title.as_str()).collect();
    assert_eq!(titles, ["Windows", "Ubuntu", "Android", "macOS", "Another System", "Import"]);
    assert!(kinds[2].preview && kinds[3].preview && !kinds[0].preview);
    run(&mut app, "new machine facts");

    let model = act(&mut app, nm(NewMachineAction::Pick(0)));
    let details = dialog(&model).details.as_ref().unwrap();
    assert_eq!(details.verdict_title, "Windows");
    assert!(details.verdict_text.starts_with("Choose a Windows 10 or 11 disc."));
    assert_eq!(details.disc.as_ref().unwrap().subtitle, "None chosen yet.");
    assert!(!details.ready && !dialog(&model).can_create);
    assert!(details.account.is_none() && details.access.is_none());

    // Back to the kinds, and Escape closes it.
    let model = act(&mut app, nm(NewMachineAction::Back));
    assert!(dialog(&model).kinds.is_some());
    let model = act(&mut app, UiAction::CloseModal);
    assert!(model.areas.new_machine.dialog.is_none());
}

/// The first run's buttons ask for New Machine and a kind in one go, before the PC has answered.
#[test]
fn a_kind_chosen_before_the_pc_answers_takes_the_disc_that_is_here() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let folder = app.context.paths.parts.join("ubuntu");
    std::fs::create_dir_all(&folder).unwrap();
    let iso = folder.join("ubuntu.iso");
    std::fs::write(&iso, "disc").unwrap();
    std::fs::write(iso.with_extension("sha256"), "checked").unwrap();

    act(&mut app, UiAction::OpenNewMachine);
    act(&mut app, nm(NewMachineAction::Pick(1)));
    assert_eq!(app.jobs.whats(), ["new machine facts"]);
    run(&mut app, "new machine facts");
    assert_eq!(app.jobs.whats(), ["plan new machine"]);
    let model = crate::view_model::build(&app);
    let disc = dialog(&model).details.as_ref().unwrap().disc.as_ref().unwrap();
    assert_eq!(disc.subtitle, iso.to_str().unwrap());
}

#[test]
fn a_disc_is_checked_read_and_made_into_a_machine_whose_start_is_asked_for() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    // Asked for over Settings, which waits under the sheet.
    act(&mut app, UiAction::OpenSettings);
    act(&mut app, UiAction::OpenNewMachine);
    run(&mut app, "new machine facts");
    act(&mut app, nm(NewMachineAction::Pick(4)));
    act(&mut app, nm(NewMachineAction::ChooseDisc));
    let model = choose(&mut app, scratch.write("notes.txt", "words"));
    let toast = model.toast.expect("said");
    assert!(toast.is_error && toast.message.contains("is not an ISO"), "{}", toast.message);
    assert!(app.jobs.whats().is_empty());
    app.toast = None;

    let Some(iso) = tiny_iso(&scratch) else {
        eprintln!("no genisoimage here, so no disc is read");
        return;
    };
    act(&mut app, nm(NewMachineAction::ChooseDisc));
    let model = choose(&mut app, iso.clone());
    assert_eq!(app.jobs.whats(), ["plan new machine"]);
    let details = dialog(&model).details.as_ref().unwrap();
    assert_eq!(details.verdict_title, "Reading the ISO");
    assert_eq!(details.disc.as_ref().unwrap().subtitle, iso.to_str().unwrap());
    run(&mut app, "plan new machine");

    let model = crate::view_model::build(&app);
    let details = dialog(&model).details.as_ref().unwrap();
    assert_eq!(details.verdict_title, "Not Windows: a plain VM");
    assert!(details.verdict_text.starts_with("You install it by hand."), "{}", details.verdict_text);
    assert!(details.ready && details.account.is_none() && details.lean.is_none());
    assert_eq!(details.name, "tiny");
    assert!(dialog(&model).can_create, "{model:?}");

    // A name typed stays, and the sizes move within what the disc allows.
    let name = TextFieldId::NewMachine(NewMachineField::Name);
    act(&mut app, UiAction::TextChanged { field: name, value: "Lab".into() });
    let disk = details.disk.value;
    let model = act(&mut app, nm(NewMachineAction::Disk(16)));
    assert_eq!(dialog(&model).details.as_ref().unwrap().disk.value, disk + 16);

    // A running machine holds Create back, and says why.
    app.vm_running = true;
    let model = crate::view_model::build(&app);
    assert!(!dialog(&model).can_create);
    assert!(dialog(&model).note.as_ref().unwrap().ends_with("Shut one down first."));
    app.vm_running = false;

    act(&mut app, nm(NewMachineAction::Create));
    assert_eq!(app.jobs.whats(), ["create Lab"]);
    // It can't be closed while it makes the machine, and closing what is under it isn't meant.
    assert!(act(&mut app, UiAction::CloseModal).settings.open);
    assert!(dialog(&crate::view_model::build(&app)).creating);
    run(&mut app, "create Lab");
    assert_eq!(app.toast, None);
    let model = crate::view_model::build(&app);
    assert!(model.areas.new_machine.dialog.is_none());
    assert!(!model.settings.open, "the new machine's page shows");
    let made = app.machines.last().unwrap().machine.clone();
    assert_eq!(made.name, "Lab");
    assert_eq!(model.selected_machine.as_deref(), Some(made.id.as_str()));
    // A plain VM boots its disc, as the GTK app starts it; the start is asked for, and not run here.
    assert!(app.jobs.whats().contains(&format!("start {}", made.id)), "{:?}", app.jobs.whats());
}

#[test]
fn what_runs_the_machine_is_chosen_where_the_native_backend_is_there() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let Some(iso) = tiny_iso(&scratch) else {
        eprintln!("no genisoimage here, so no disc is read");
        return;
    };
    let backend_of_disc = |app: &mut App| {
        act(app, UiAction::OpenNewMachine);
        run(app, "new machine facts");
        act(app, nm(NewMachineAction::Pick(4)));
        act(app, nm(NewMachineAction::ChooseDisc));
        let model = choose(app, iso.clone());
        assert!(dialog(&model).details.as_ref().unwrap().backend.is_none(), "not before the disc is read");
        run(app, "plan new machine");
        dialog(&crate::view_model::build(app)).details.as_ref().unwrap().backend.clone()
    };
    assert_eq!(backend_of_disc(&mut app), None, "a build without it says nothing of it");
    act(&mut app, UiAction::CloseModal);

    with_native_backend(&scratch, &app.context);
    scratch.write("firmware/code.fd", "firmware");
    let backend = backend_of_disc(&mut app).unwrap();
    assert!(
        !backend.native && backend.can_choose && backend.note.contains("QEMU has everything"),
        "{backend:?}"
    );
    let backend =
        |app: &App| dialog(&crate::view_model::build(app)).details.as_ref().unwrap().backend.clone().unwrap();
    act(&mut app, nm(NewMachineAction::ChooseNative(true)));
    assert!(backend(&app).native && !backend(&app).note.contains("Windows"), "{:?}", backend(&app));

    // Windows is told how it gets there, and Ubuntu why it can't.
    let kind = |app: &mut App, kind| {
        app.areas.new_machine.dialog.as_mut().unwrap().plan.as_mut().unwrap().iso.kind = kind;
    };
    kind(&mut app, Kind::Windows);
    assert!(backend(&app).native && backend(&app).note.contains("Windows installs on QEMU"));
    kind(&mut app, Kind::Linux);
    let refused = backend(&app);
    assert!(
        !refused.native
            && !refused.can_choose
            && refused.note.contains("doesn't run Ubuntu")
            && refused.note.contains("This one runs on QEMU."),
        "{refused:?}"
    );

    kind(&mut app, Kind::Plain);
    act(&mut app, nm(NewMachineAction::Create));
    run(&mut app, "create tiny");
    assert_eq!(app.toast, None);
    assert_eq!(app.machines.last().unwrap().machine.vmm_backend, VmmBackend::Native);
}

#[test]
fn macos_and_android_need_no_disc() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenNewMachine);
    run(&mut app, "new machine facts");
    let model = act(&mut app, nm(NewMachineAction::Pick(3)));
    assert!(dialog(&model).details.as_ref().unwrap().disc.is_none());
    run(&mut app, "plan new machine");
    app.areas.new_machine.dialog.as_mut().unwrap().facts.as_mut().unwrap().native = true;
    let model = crate::view_model::build(&app);
    let details = dialog(&model).details.as_ref().unwrap();
    assert!(details.name == "macOS" && details.backend.is_none(), "only QEMU runs it");
    assert_eq!(details.disk.value, 128);
    assert!(details.account.is_none() && details.image.is_none());

    act(&mut app, nm(NewMachineAction::Back));
    let model = act(&mut app, nm(NewMachineAction::Pick(2)));
    let details = dialog(&model).details.as_ref().unwrap();
    assert!(details.image.as_ref().unwrap().subtitle.starts_with("Download Guesthouse's Android"));
    assert_eq!(details.play, Some(false));
    assert!(!details.ready);
    act(&mut app, nm(NewMachineAction::ChooseImage));
    let image = scratch.path("android-image");
    std::fs::create_dir_all(&image).unwrap();
    choose(&mut app, image);
    run(&mut app, "plan new machine");
    let model = act(&mut app, nm(NewMachineAction::TogglePlay));
    let details = dialog(&model).details.as_ref().unwrap();
    assert_eq!(details.image.as_ref().unwrap().subtitle, "android-image");
    assert_eq!((details.name.as_str(), details.play), ("Android", Some(true)));
    assert!(details.disk.subtitle.starts_with("For Android's apps"));
}

#[test]
fn import_from_new_machine_opens_the_import_chooser() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenNewMachine);
    let model = act(&mut app, nm(NewMachineAction::Pick(5)));
    assert!(model.areas.new_machine.dialog.is_none());
    assert!(app.areas.path.is_some());
}

#[test]
fn setup_checks_the_pc_and_a_wrong_installer_is_said_plainly() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, nm(NewMachineAction::RunSetup));
    assert_eq!(app.jobs.whats(), ["ready for setup"]);
    // As if this build could run GPU machines, which a scratch store can't say.
    app.update(Message::NewMachine(NewMachineMsg::Setup(SetupMsg::Offer { asked: true, open: true })));
    let model = crate::view_model::build(&app);
    let Some(SetupVm::Check { line, rows, can_next, .. }) = &model.areas.new_machine.setup else { panic!() };
    assert_eq!(line, "Looking at this PC…");
    assert!(rows.is_empty() && !can_next);
    run(&mut app, "check this pc");
    let model = crate::view_model::build(&app);
    let Some(SetupVm::Check { rows, .. }) = &model.areas.new_machine.setup else { panic!() };
    assert!(!rows.is_empty());

    // The driver step, whatever this PC's checks said.
    app.areas.new_machine.setup.as_mut().unwrap().step = Step::Driver;
    act(&mut app, nm(NewMachineAction::ChooseInstaller));
    let model = choose(&mut app, scratch.write("driver.zip", "zip"));
    assert!(model.toast.unwrap().message.contains("is not a Windows installer"));
    act(&mut app, nm(NewMachineAction::ChooseInstaller));
    let model = choose(&mut app, scratch.write("driver.exe", "not an installer"));
    let Some(SetupVm::Driver(step)) = &model.areas.new_machine.setup else { panic!() };
    assert_eq!(step.progress.as_ref().unwrap().0, "Reading the Installer");
    assert!(!step.can_choose && !step.can_next);
    run(&mut app, "copy the driver");
    let model = crate::view_model::build(&app);
    let Some(SetupVm::Driver(step)) = &model.areas.new_machine.setup else { panic!() };
    assert_eq!(step.verdict.as_ref().unwrap().title, "Driver Files Not Copied");
    assert!(step.can_choose && step.progress.is_none());

    let model = act(&mut app, UiAction::CloseModal);
    assert!(model.areas.new_machine.setup.is_none());
}

#[test]
fn a_recipe_s_text_is_shown_over_the_dialog_and_closes_first() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenNewMachine);
    let model = act(&mut app, nm(NewMachineAction::ShowLean));
    let viewer = model.areas.new_machine.viewer.as_ref().unwrap();
    assert_eq!(viewer.title, "Lean Windows");
    assert!(!viewer.text.is_empty() && viewer.yes.is_none());
    let model = act(&mut app, UiAction::CloseModal);
    assert!(model.areas.new_machine.viewer.is_none() && model.areas.new_machine.dialog.is_some());
}

#[test]
fn the_menu_has_import_and_run_setup_again_as_gtk_s_has() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::ToggleMoreMenu);
    assert!(model.more_menu_open);
    let model = act(&mut app, UiAction::Storage(guesthouse_ui::areas::storage::StorageAction::Import));
    assert!(!model.more_menu_open && app.areas.path.is_some());
    act(&mut app, UiAction::ToggleMoreMenu);
    let model = act(&mut app, nm(NewMachineAction::RunSetup));
    assert!(!model.more_menu_open);
    assert!(app.jobs.whats().contains(&"ready for setup".to_owned()));
}

#[test]
fn all_settings_makes_the_machine_without_starting_it_and_shows_its_settings() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenNewMachine);
    run(&mut app, "new machine facts");
    act(&mut app, nm(NewMachineAction::Pick(4)));
    let Some(iso) = tiny_iso(&scratch) else {
        eprintln!("no genisoimage here, so no disc is read");
        return;
    };
    act(&mut app, nm(NewMachineAction::ChooseDisc));
    choose(&mut app, iso);
    run(&mut app, "plan new machine");
    act(&mut app, UiAction::SelectTab(TabId::Storage));
    act(&mut app, nm(NewMachineAction::AllSettings));
    assert_eq!(app.jobs.whats(), ["create tiny"]);
    run(&mut app, "create tiny");
    let model = crate::view_model::build(&app);
    assert!(model.areas.new_machine.dialog.is_none());
    let made = app.machines.last().unwrap().machine.clone();
    assert_eq!(model.selected_machine.as_deref(), Some(made.id.as_str()));
    assert_eq!(app.tab, TabId::Overview);
    // Nothing was started: no start, no install.
    assert!(app.jobs.whats().iter().all(|what| !what.contains(made.id.as_str())), "{:?}", app.jobs.whats());
    assert!(app.areas.new_machine.unstarted.contains(&made.id));
}
