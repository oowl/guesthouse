//! The New Machine area's actions (New Machine and the first run): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/new_machine.rs`; the window's
//! side is `shared/ui/src/areas/new_machine.rs`. `linux/app/README.md` says how to add to it.
//!
//! New Machine follows the GTK dialog (`linux/app-gtk/src/new_machine/`): a kind first, then the details,
//! where a disc is read, and each answer from the PC comes from a job (`new_machine/plan.rs`). Making
//! the machine is `new_machine/create.rs`; first-run setup is `new_machine/setup.rs`.

mod create;
mod dialog;
pub mod plan;
pub mod setup;

use crate::app::{App, Entry as LibraryEntry};
use guesthouse_app_core::lean::what_it_does;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::recipe::{Fitted, Usual};
use guesthouse_app_core::scan_exclusions;
use guesthouse_ui::areas::new_machine::{NewMachineAction, NewMachineField};
use guesthouse_ui::areas::storage::StorageAction;
use guesthouse_ui::{FileFilter, PathKind, TabId};
use plan::{Described, Facts, Plan, Source};
use std::path::{Path, PathBuf};

pub use create::{account_problems, ready};
pub use dialog::{ANDROID_ROW_NOTE, Dialog, Pick, UBUNTU_DOWNLOAD};

const LEAN_TITLE: &str = "Lean Windows";
const SKIP_SCANNING_TITLE: &str = "Leave Folders Out of Virus Scanning";

/// What the area keeps between messages, in `App::areas.new_machine`.
#[derive(Default)]
pub struct NewMachineState {
    pub dialog: Option<Dialog>,
    pub setup: Option<setup::Setup>,
    pub viewer: Option<Viewer>,
    /// Machines All Settings made that have not started yet: until their first start they take drives,
    /// as GTK's draft settings did. Only for this run of the app.
    pub unstarted: std::collections::HashSet<String>,
}

impl NewMachineState {
    /// Whether any of its sheets is open: New Machine, first-run setup or the recipe viewer.
    pub fn is_open(&self) -> bool {
        self.dialog.is_some() || self.setup.is_some() || self.viewer.is_some()
    }
}

impl std::fmt::Debug for NewMachineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewMachineState").finish_non_exhaustive()
    }
}

/// A recipe's text, or Lean Windows'; `yes` when it asks before a recipe of the user's own runs.
pub struct Viewer {
    pub title: String,
    pub text: String,
    pub yes: bool,
}

/// Its jobs' answers, as `Message::NewMachine`.
pub enum NewMachineMsg {
    Facts(Box<Facts>),
    Planned(u64, Result<Box<Plan>, String>),
    Described(u64, Described),
    Fitted(u64, Box<(Fitted, String)>),
    Placed(String, String),
    Made(Result<(Box<Machine>, Option<&'static str>), String>),
    Fetched(bool, Result<PathBuf, String>),
    Unpacked(Result<(), String>),
    Setup(setup::SetupMsg),
}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {
    Disc,
    Image,
    Place,
    Driver,
    Installer,
}

/// The chooser for `what`, with the GTK app's title and kind of file.
fn choose(app: &mut App, folders: bool, what: PathFor) {
    let kind = PathKind::Open { folders, multiple: false, accept: Some("Choose".to_owned()) };
    let installers = || Some(FileFilter::new("Windows installers", "exe"));
    let (title, filter) = match what {
        PathFor::Disc => ("Choose an ISO".to_owned(), Some(FileFilter::new("Disc images", "iso"))),
        PathFor::Image => ("Choose an Android image".to_owned(), None),
        PathFor::Place => ("Choose a Folder for the Disk".to_owned(), None),
        PathFor::Driver => (format!("Choose {}'s Driver Installer", driver_maker(app)), installers()),
        PathFor::Installer => ("Choose NVIDIA's Driver Installer".to_owned(), installers()),
    };
    app.choose_paths_as(kind, &title, filter, crate::actions::PathFor::NewMachine(what));
}

/// The maker whose driver the machine asks for, by its name.
fn driver_maker(app: &App) -> &'static str {
    let dialog = app.areas.new_machine.dialog.as_ref();
    let maker = dialog.and_then(|dialog| dialog.plan.as_ref()?.described.driver_for).map(|(maker, _)| maker);
    maker.map_or("the Card", |maker| maker.name())
}

/// New Machine, from the window's button, the menu or the palette. One that is open stays as it is, and
/// under a question it would come unseen.
pub fn open(app: &mut App) {
    app.more_menu_open = false;
    if app.areas.new_machine.dialog.is_some() || app.question.is_some() {
        return;
    }
    app.areas.new_machine.dialog = Some(Dialog::new());
    app.jobs.spawn("new machine facts", |context| {
        crate::app::Message::NewMachine(NewMachineMsg::Facts(Box::new(plan::facts(context))))
    });
}

/// Escape or a click beside it closes what is on top.
pub fn close(app: &mut App) {
    let area = &mut app.areas.new_machine;
    if area.viewer.take().is_some() {
        return;
    }
    if area.setup.is_some() {
        setup::close(app);
        return;
    }
    if area.dialog.as_ref().is_some_and(|dialog| !dialog.creating) {
        cancel(app);
    }
}

fn cancel(app: &mut App) {
    if let Some(dialog) = app.areas.new_machine.dialog.take()
        && let Some((extraction, _)) = dialog.unpacking
    {
        extraction.cancel();
    }
}

pub fn act(app: &mut App, action: NewMachineAction) {
    use NewMachineAction as A;
    match action {
        A::RunSetup => return setup::run_again(app),
        A::CheckAgain => return setup::check(app),
        A::ExplainSetup => {
            if let Some(setup) = app.areas.new_machine.setup.as_mut() {
                setup.more_open = !setup.more_open;
            }
            return;
        }
        A::SetupNext => return setup::next(app),
        A::ChooseInstaller => return choose(app, false, PathFor::Installer),
        A::StopCopying => return setup::stop(app),
        A::CloseSetup => return setup::close(app),
        A::SetupNewMachine => {
            setup::close(app);
            return open(app);
        }
        A::ViewerClose => {
            app.areas.new_machine.viewer = None;
            return;
        }
        A::ViewerYes => {
            app.areas.new_machine.viewer = None;
            return create::make(app);
        }
        A::Cancel => return cancel(app),
        A::Create => return create::create(app, false),
        A::AllSettings => return create::create(app, true),
        A::OnMonitor { uuid, bounds } => {
            if let Some(dialog) = app.areas.new_machine.dialog.as_mut() {
                dialog.monitor = Some((uuid, bounds));
            }
            return;
        }
        A::ChooseDisc => return choose(app, false, PathFor::Disc),
        A::ChooseImage => return choose(app, true, PathFor::Image),
        A::ChoosePlace => return choose(app, true, PathFor::Place),
        A::ChooseDriver => return choose(app, false, PathFor::Driver),
        A::DownloadDisc => return create::download(app, false),
        A::DownloadImage => return create::download(app, true),
        A::Pick(n) => return pick(app, n),
        A::ShowLean => {
            let text = what_it_does();
            app.areas.new_machine.viewer = Some(Viewer { title: LEAN_TITLE.to_owned(), text, yes: false });
            return;
        }
        _ => {}
    }
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    match action {
        A::Back => {
            if !dialog.creating {
                *dialog = Dialog { facts: dialog.facts.take(), asked: dialog.asked + 1, ..Dialog::new() };
            }
        }
        A::TogglePlay => dialog.play = !dialog.play,
        A::Cores(by) => {
            let (least, most) = (dialog.plan.as_ref().map_or(1, |plan| plan.cores_least), most_cores(dialog));
            dialog.cores = step(dialog.cores, by, least, most);
        }
        A::Ram(by) => {
            if let Some(plan) = &dialog.plan {
                dialog.ram = step(dialog.ram, by, plan.ram.lower as u32, plan.ram.upper as u32);
            }
        }
        A::Disk(by) => {
            let least = dialog.plan.as_ref().map_or(1, |plan| plan.disk_least);
            dialog.disk = step(dialog.disk, by, least, guesthouse_app_core::library::MAX_DISK_GIB);
        }
        A::KeepPlace => {
            dialog.place.clear();
            dialog.place_line = None;
        }
        A::ChooseCard(n) => {
            dialog.card = n;
            card_changed(app);
        }
        A::ChooseNative(native) => dialog.native = native,
        A::ToggleRemoteDesktop => dialog.remote_desktop = !dialog.remote_desktop,
        A::ToggleSsh => dialog.ssh = !dialog.ssh,
        A::TogglePassword => dialog.show_password = !dialog.show_password,
        A::ExplainPlay => dialog.play_open = !dialog.play_open,
        A::ToggleLean => {
            dialog.lean = !dialog.lean;
            dialog.lean_from_recipe = false;
        }
        A::ToggleSkipScanning => dialog.skip_scanning = !dialog.skip_scanning,
        A::ShowSkipScanning => {
            if let Some(entry) = dialog.chosen_recipe() {
                let text = scan_exclusions::what_it_does(&entry.recipe.scan_exclusions);
                let title = SKIP_SCANNING_TITLE.to_owned();
                app.areas.new_machine.viewer = Some(Viewer { title, text, yes: false });
            }
        }
        A::ChooseRecipe(n) => recipe_changed(app, n),
        A::ShowRecipe => {
            if let Some(entry) = dialog.chosen_recipe() {
                let file = entry.file.display().to_string();
                let text = guesthouse_app_core::recipe::what_it_will_run(&entry.recipe, entry.source, &file);
                let title = entry.recipe.name.clone();
                app.areas.new_machine.viewer = Some(Viewer { title, text, yes: false });
            }
        }
        _ => {}
    }
}

fn most_cores(dialog: &Dialog) -> u32 {
    dialog.facts.as_ref().map_or(1, |facts| facts.most_cores)
}

fn step(value: u32, by: i32, least: u32, most: u32) -> u32 {
    (i64::from(value) + i64::from(by)).clamp(i64::from(least), i64::from(most.max(least))) as u32
}

/// The first step's choice: the details for that kind, and for Ubuntu or Android, the disc or image
/// fetched before, if there is one.
fn pick(app: &mut App, n: usize) {
    let Some(&kind) = Pick::ALL.get(n) else { return };
    if kind == Pick::Import {
        cancel(app);
        return crate::actions::storage::act(app, StorageAction::Import);
    }
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    dialog.pick = Some(kind);
    dialog.verdict = (kind.title().to_owned(), kind.disc_note().to_owned());
    let here = dialog.facts.as_ref().map(|facts| (facts.ubuntu_here.clone(), facts.android_here.clone()));
    let (ubuntu_here, android_here) = here.unwrap_or_default();
    match kind {
        Pick::Macos => take(app, Source::Macos),
        Pick::Android => {
            dialog.verdict.1 = ANDROID_ROW_NOTE.to_owned();
            if let Some(image) = android_here {
                take(app, Source::Android(image.to_string_lossy().into_owned()));
            }
        }
        Pick::Ubuntu => match ubuntu_here {
            Some(disc) => take(app, Source::Disc(disc.to_string_lossy().into_owned())),
            None => dialog.disc_line = UBUNTU_DOWNLOAD.to_owned(),
        },
        Pick::Windows | Pick::Other | Pick::Import => {}
    }
}

/// A disc, macOS or an Android image taken: read on a job, the details greyed until it answers.
fn take(app: &mut App, source: Source) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    dialog.asked += 1;
    dialog.reading = true;
    dialog.plan = None;
    dialog.recipe = 0;
    dialog.recipe_line.clear();
    dialog.recipe_sized = false;
    match &source {
        Source::Disc(path) => {
            dialog.disc_line = path.clone();
            dialog.verdict = ("Reading the ISO".to_owned(), String::new());
        }
        Source::Android(image) => {
            let shown = Path::new(image)
                .file_name()
                .map_or(image.clone(), |name| name.to_string_lossy().into_owned());
            dialog.image_line = shown;
        }
        Source::Macos => {}
    }
    dialog.source = Some(source.clone());
    let (asked, card) = (dialog.asked, dialog.card().cloned());
    app.jobs.spawn("plan new machine", move |context| {
        let planned = plan::plan(context, &source, card.as_ref()).map(Box::new);
        crate::app::Message::NewMachine(NewMachineMsg::Planned(asked, planned))
    });
}

/// Another card can need another maker's driver, which may not be here.
fn card_changed(app: &mut App) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    let Some(plan) = &dialog.plan else { return };
    let (iso, card, asked) = (plan.iso.clone(), dialog.card().cloned(), dialog.asked);
    app.jobs.spawn("describe new machine", move |context| {
        let reason = guesthouse_app_core::gpu_support::plain_reason(context, iso.kind);
        let described = plan::describe(context, &iso, reason, card.as_ref());
        crate::app::Message::NewMachine(NewMachineMsg::Described(asked, described))
    });
}

/// The recipe's own sizes go in the rows, as far as this PC allows, and the rows are the user's to
/// change after. Taking it off puts the disc's own sizes back.
fn recipe_changed(app: &mut App, n: usize) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    dialog.recipe = n;
    if std::mem::take(&mut dialog.lean_from_recipe) {
        dialog.lean = false;
    }
    // Never carried from one recipe to the next: each time, the user turns it on for these folders.
    dialog.skip_scanning = false;
    let Some(entry) = dialog.chosen_recipe().cloned() else {
        dialog.recipe_line.clear();
        if std::mem::take(&mut dialog.recipe_sized) {
            dialog.plan_sizes();
        }
        return;
    };
    if entry.recipe.lean && !dialog.lean {
        dialog.lean = true;
        dialog.lean_from_recipe = true;
    }
    let Some(kind) = dialog.kind() else { return };
    let usual = Usual { cores: dialog.cores, ram_gib: dialog.ram, disk_gib: dialog.disk };
    let (card, asked) = (dialog.card().cloned(), dialog.asked);
    app.jobs.spawn("fit recipe", move |context| {
        let fitted = plan::fit_recipe(context, kind, &entry, usual, card.as_ref());
        crate::app::Message::NewMachine(NewMachineMsg::Fitted(asked, Box::new(fitted)))
    });
}

pub fn typed(app: &mut App, field: NewMachineField, value: String) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    match field {
        NewMachineField::Name => dialog.name = value,
        NewMachineField::User => dialog.user = value,
        NewMachineField::Password => dialog.password = value,
    }
}

/// The chooser can't filter by type, so a file of the wrong kind is said plainly here.
pub fn chosen(app: &mut App, what: PathFor, paths: Vec<PathBuf>) {
    let Some(path) = paths.into_iter().next() else { return };
    let shown = path.display().to_string();
    match what {
        PathFor::Disc => {
            if !crate::actions::storage::has_extension(&path, "iso") {
                return app
                    .problem(format!("{shown} is not an ISO. Choose a disc image whose name ends in .iso."));
            }
            take(app, Source::Disc(shown));
        }
        PathFor::Image => take(app, Source::Android(shown)),
        PathFor::Place => {
            if let Some(dialog) = app.areas.new_machine.dialog.as_mut() {
                dialog.place = shown.clone();
                app.jobs.spawn("disk place", move |_| {
                    let line = plan::place_text(Path::new(&shown), true);
                    crate::app::Message::NewMachine(NewMachineMsg::Placed(shown, line))
                });
            }
        }
        PathFor::Driver | PathFor::Installer => {
            if !crate::actions::storage::has_extension(&path, "exe") {
                return app.problem(format!("{shown} is not a Windows installer. Choose the .exe file."));
            }
            if what == PathFor::Driver {
                create::unpack(app, shown);
            } else {
                setup::copy(app, shown);
            }
        }
    }
}

pub fn took(app: &mut App, msg: NewMachineMsg) {
    if let NewMachineMsg::Setup(msg) = msg {
        return setup::took(app, msg);
    }
    if let NewMachineMsg::Made(made) = msg {
        return made_it(app, made);
    }
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    match msg {
        NewMachineMsg::Facts(facts) => {
            dialog.card = facts.default_card;
            if facts.ssh_problem.is_some() {
                dialog.ssh = false;
            }
            dialog.facts = Some(*facts);
            // A kind chosen before they came, as the first run's buttons do, takes the disc that is here.
            let waits = dialog.source.is_none() && dialog.downloading.is_none();
            let chosen = dialog.pick.filter(|_| waits);
            if let Some(n) = Pick::ALL.iter().position(|kind| Some(*kind) == chosen) {
                pick(app, n);
            }
        }
        NewMachineMsg::Planned(asked, planned) if asked == dialog.asked => {
            dialog.reading = false;
            match planned {
                Ok(plan) => {
                    dialog.verdict = (plan.described.title.clone(), plan.described.text.clone());
                    // A name the user typed stays; one this dialog offered goes with its disc.
                    if dialog.name.is_empty() || dialog.name == dialog.suggested {
                        dialog.name = plan.suggested.clone();
                    }
                    dialog.suggested = plan.suggested.clone();
                    let kind = plan.iso.kind;
                    dialog.plan = Some(*plan);
                    dialog.plan_sizes();
                    create::default_account(dialog, kind);
                }
                Err(problem) => dialog.verdict = (problem, String::new()),
            }
        }
        NewMachineMsg::Described(asked, described) if asked == dialog.asked => {
            if let Some(plan) = dialog.plan.as_mut() {
                dialog.verdict = (described.title.clone(), described.text.clone());
                plan.described = described;
            }
        }
        NewMachineMsg::Fitted(asked, fitted) if asked == dialog.asked => {
            let (fitted, line) = *fitted;
            (dialog.cores, dialog.ram, dialog.disk) = (fitted.cores, fitted.ram_gib, fitted.disk_gib);
            dialog.recipe_sized = true;
            dialog.recipe_line = line;
        }
        NewMachineMsg::Placed(folder, line) if folder == dialog.place => dialog.place_line = Some(line),
        NewMachineMsg::Fetched(android, fetched) => {
            dialog.downloading = None;
            match (fetched, android) {
                (Ok(file), true) => take(app, Source::Android(file.to_string_lossy().into_owned())),
                (Ok(file), false) => take(app, Source::Disc(file.to_string_lossy().into_owned())),
                (Err(problem), _) => app.problem(problem),
            }
        }
        NewMachineMsg::Unpacked(unpacked) => {
            dialog.unpacking = None;
            match unpacked {
                Ok(()) => card_changed(app),
                Err(problem) => dialog.driver_said = Some(problem),
            }
        }
        _ => {}
    }
}

/// Made: added to the library and shown, its install or first start begun, and the dialog closed.
fn made_it(app: &mut App, made: Result<(Box<Machine>, Option<&'static str>), String>) {
    match made {
        Ok((machine, action)) => {
            let then_settings =
                app.areas.new_machine.dialog.take().is_some_and(|dialog| dialog.then_settings);
            let id = machine.id.clone();
            if app.entry(&id).is_none() {
                app.machines.push(LibraryEntry::new(*machine));
            }
            app.selected = Some(id.clone());
            // New Machine opens over All Machines and Settings too: the page is the new machine's.
            app.show_machine();
            match action {
                // From All Settings: the machine's own settings, from their first tab.
                None if then_settings => {
                    app.tab = TabId::Overview;
                    app.areas.new_machine.unstarted.insert(id);
                }
                None => {}
                Some(action) => app.launch_on(&id, action),
            }
        }
        Err(problem) => {
            if let Some(dialog) = app.areas.new_machine.dialog.as_mut() {
                dialog.creating = false;
            }
            app.problem(problem);
        }
    }
}
