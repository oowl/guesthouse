//! The New Machine and first run area: New Machine's kinds, recipes, macOS and Android, and first-run setup with its checks and the NVIDIA driver.
//!
//! GTK source to match: `linux/app-gtk/src/` new_machine/, wizard/, recipe_dialog.rs, driver_row.rs, disk_place_row.rs. The view is `new_machine_view.rs`; `shared/ui/README.md` says how to add to
//! both.

use crate::model::{AppModel, UiAction};

/// What the area shows for the whole app, in `AppModel::areas.new_machine`. Each section is an `Option`: a host that
/// leaves it `None` (the Windows app leaves all of them) shows nothing of it. One shows at a time: a recipe's text
/// over the rest, then setup, then New Machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewMachineArea {
    pub dialog: Option<NewMachineDialogVm>,
    pub setup: Option<SetupVm>,
    pub viewer: Option<RecipeViewerVm>,
}

impl NewMachineArea {
    /// Whether any of its sheets is over the page.
    pub fn is_open(&self) -> bool {
        self.dialog.is_some() || self.setup.is_some() || self.viewer.is_some()
    }
}

/// New Machine: its first step, the kinds, or its second, the details of one.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMachineDialogVm {
    pub kinds: Option<Vec<KindVm>>,
    pub details: Option<DetailsVm>,
    /// Why Create waits, under the buttons: a machine is running, say.
    pub note: Option<String>,
    pub can_create: bool,
    pub creating: bool,
}

/// One choice of the first step.
#[derive(Clone, Debug, PartialEq)]
pub struct KindVm {
    pub title: String,
    pub note: String,
    pub preview: bool,
}

/// A number the details set with a stepper.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NumberVm {
    pub value: u32,
    pub can_less: bool,
    pub can_more: bool,
    pub subtitle: String,
}

/// The disc's row, or Android's image's.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceRowVm {
    pub subtitle: String,
    pub can_download: bool,
    pub can_choose: bool,
}

/// The row that takes AMD's or Intel's Windows driver out of the maker's installer.
#[derive(Clone, Debug, PartialEq)]
pub struct DriverRowVm {
    pub title: String,
    pub subtitle: String,
    pub more: String,
    /// The share copied so far, while it copies.
    pub progress: Option<f32>,
    pub can_choose: bool,
}

/// A password: its `Debug` says only how long it is, so no print of the model shows it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret({} characters)", self.0.chars().count())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccountVm {
    pub note: String,
    pub user: String,
    pub password: Secret,
    /// The password shown as typed, by the field's Show.
    pub revealed: bool,
    pub user_problem: Option<String>,
    pub password_problem: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessVm {
    pub note: String,
    pub remote_desktop: bool,
    pub remote_desktop_note: String,
    pub ssh: bool,
    pub ssh_note: String,
    pub can_ssh: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecipesVm {
    pub note: String,
    pub labels: Vec<String>,
    pub chosen: usize,
    pub subtitle: String,
    pub can_show: bool,
}

/// A choice among a few, drawn as chips: their labels, the one chosen, and a line about it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceVm {
    pub labels: Vec<String>,
    pub chosen: usize,
    pub subtitle: String,
}

/// What runs the new machine, on a host with a choice: QEMU, or the native backend, which is an experiment.
#[derive(Clone, Debug, PartialEq)]
pub struct NewBackendVm {
    pub native: bool,
    /// Off where the native backend can't run this machine, which the note then explains.
    pub can_choose: bool,
    pub note: String,
}

/// Windows Arm64 on a Mac. The host owns the transfer and the decision about unrecognized media.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowsIsoVm {
    pub paste: bool,
    pub confirm: bool,
    pub progress: Option<f32>,
}

/// The second step: what the disc or system makes, and the machine's details.
#[derive(Clone, Debug, PartialEq)]
pub struct DetailsVm {
    pub verdict_title: String,
    pub verdict_text: String,
    /// Which system to install, for a kind that installs one of several (Install Linux).
    pub system: Option<ChoiceVm>,
    /// The desktop the installed system starts to.
    pub desktop: Option<ChoiceVm>,
    pub disc: Option<SourceRowVm>,
    pub windows_iso: Option<WindowsIsoVm>,
    pub image: Option<SourceRowVm>,
    /// Play services, for Android: on or off, and its longer words behind the row's info button, open
    /// with `play_open`.
    pub play: Option<bool>,
    pub play_note: String,
    pub play_open: bool,
    /// Greyed until a disc is read.
    pub ready: bool,
    pub name: String,
    pub cores: NumberVm,
    pub ram: NumberVm,
    pub disk: NumberVm,
    pub place: String,
    pub can_keep_place: bool,
    pub show_all_settings: bool,
    /// Which card a Windows machine runs on, when there is more than one, with the row's note.
    pub cards: Option<(Vec<String>, usize, String)>,
    pub driver: Option<DriverRowVm>,
    pub backend: Option<NewBackendVm>,
    pub account: Option<AccountVm>,
    pub access: Option<AccessVm>,
    /// A switch's state and its line.
    pub lean: Option<(bool, String)>,
    pub skip_scanning: Option<(bool, String)>,
    pub recipes: Option<RecipesVm>,
}

/// How a check went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckMark {
    Ok,
    Warning,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckRowVm {
    pub title: String,
    pub said: String,
    /// What to do about it, when it says more than the row.
    pub fix: Option<String>,
    pub mark: CheckMark,
}

/// First-run setup, a step at a time.
#[derive(Clone, Debug, PartialEq)]
pub enum SetupVm {
    /// `more` is behind an info button after `line`, open with `more_open`, as GTK's group header has it.
    Check {
        rows: Vec<CheckRowVm>,
        line: String,
        more: Option<String>,
        more_open: bool,
        can_next: bool,
    },
    Driver(DriverStepVm),
    Done,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DriverStepVm {
    pub line: String,
    pub more: String,
    pub more_open: bool,
    pub file: String,
    pub can_choose: bool,
    /// What it is doing and how far, while it reads or copies.
    pub progress: Option<(String, f32)>,
    pub verdict: Option<CheckRowVm>,
    pub can_next: bool,
}

/// A recipe's text in full, or Lean Windows', and for a recipe of the user's own, the question.
#[derive(Clone, Debug, PartialEq)]
pub struct RecipeViewerVm {
    pub title: String,
    pub text: String,
    /// The yes button's label, when it asks.
    pub yes: Option<String>,
}

/// What the area's controls ask of the host, as `UiAction::NewMachine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewMachineAction {
    Pick(usize),
    /// One of `DetailsVm::system`'s choices.
    ChooseSystem(usize),
    /// One of `DetailsVm::desktop`'s choices.
    ChooseDesktop(usize),
    Back,
    Cancel,
    ChooseDisc,
    DownloadDisc,
    PasteWindowsLink(Secret),
    TrustWindowsIso,
    ChooseImage,
    DownloadImage,
    TogglePlay,
    Cores(i32),
    Ram(i32),
    Disk(i32),
    ChoosePlace,
    KeepPlace,
    ChooseCard(usize),
    /// Has the native backend run the new machine, or QEMU.
    ChooseNative(bool),
    ChooseDriver,
    ToggleRemoteDesktop,
    ToggleSsh,
    TogglePassword,
    ToggleLean,
    ShowLean,
    ToggleSkipScanning,
    ShowSkipScanning,
    ChooseRecipe(usize),
    ShowRecipe,
    Create,
    /// Opens the Play services row's longer words, or closes them.
    ExplainPlay,
    /// Opens a setup page's longer words, or closes them.
    ExplainSetup,
    /// "All Settings": makes the machine without starting it, and shows its settings.
    AllSettings,
    /// The monitor the window is on, sent just before Create or All Settings, for the machine's
    /// refresh rate: GPUI's name for it, a UUID, and where it is, in logical pixels.
    OnMonitor {
        uuid: String,
        bounds: [i32; 4],
    },
    ViewerYes,
    ViewerClose,
    /// "Run Setup Again", from the main menu.
    RunSetup,
    CheckAgain,
    SetupNext,
    ChooseInstaller,
    StopCopying,
    SetupNewMachine,
    CloseSetup,
}

/// The area's text fields, as `TextFieldId::NewMachine`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NewMachineField {
    Name,
    User,
    Password,
}

fn details(model: &AppModel) -> Option<&DetailsVm> {
    model.areas.new_machine.dialog.as_ref()?.details.as_ref()
}

/// The value a field shows.
pub(crate) fn read_field(model: &AppModel, field: NewMachineField) -> String {
    let Some(details) = details(model) else { return String::new() };
    let account = details.account.as_ref();
    match field {
        NewMachineField::Name => details.name.clone(),
        NewMachineField::User => account.map(|a| a.user.clone()).unwrap_or_default(),
        NewMachineField::Password => account.map(|a| a.password.0.clone()).unwrap_or_default(),
    }
}

/// Keeps what was typed in a field until the host's next model says it too.
pub(crate) fn write_field(model: &mut AppModel, field: NewMachineField, value: String) {
    let dialog = model.areas.new_machine.dialog.as_mut();
    let Some(details) = dialog.and_then(|dialog| dialog.details.as_mut()) else { return };
    match (field, details.account.as_mut()) {
        (NewMachineField::Name, _) => details.name = value,
        (NewMachineField::User, Some(account)) => account.user = value,
        (NewMachineField::Password, Some(account)) => account.password = Secret(value),
        _ => {}
    }
}

pub(crate) fn is_secret(field: NewMachineField) -> bool {
    field == NewMachineField::Password
}

/// The password shows dots until its Show is pressed.
pub(crate) fn is_masked(model: &AppModel, field: NewMachineField) -> bool {
    is_secret(field)
        && !details(model).and_then(|d| d.account.as_ref()).is_some_and(|account| account.revealed)
}

/// What Enter in a field asks for, if anything.
pub(crate) fn submit(_field: NewMachineField) -> Option<UiAction> {
    Some(UiAction::NewMachine(NewMachineAction::Create))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_never_in_a_debug_print() {
        let secret = Secret("hunter2".into());
        assert_eq!(format!("{secret:?}"), "Secret(7 characters)");
        assert!(crate::areas::is_secret(crate::text_input::TextFieldId::NewMachine(
            NewMachineField::Password
        )));
        assert!(!crate::areas::is_secret(crate::text_input::TextFieldId::NewMachine(NewMachineField::User)));
    }
}
