//! What the New Machine area shows (New Machine and the first run), from what the app knows. Its actions are
//! `actions/new_machine.rs`; the window's side is `shared/ui/src/areas/new_machine.rs`. The words are the
//! GTK app's (`linux/app-gtk/src/new_machine/`, `wizard/`, `driver_row.rs`).

use crate::actions::new_machine::plan::DISK_NOTE;
use crate::actions::new_machine::setup::{READING, Setup, Step, needs_no_setup, verdict_line};
use crate::actions::new_machine::{Dialog, Pick, account_problems, ready};
use crate::app::App;
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::library::MAX_DISK_GIB;
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::scan_exclusions::WHAT_IT_MEANS;
use guesthouse_app_core::setup::amd_driver::AMD_RELEASE;
use guesthouse_app_core::setup::checks::{Check, CheckState, gpu_verdict};
use guesthouse_app_core::setup::driver::WINDOWS_DRIVER;
use guesthouse_app_core::setup::intel_driver::INTEL_WINDOWS_DRIVER;
use guesthouse_ui::areas::new_machine::{
    AccessVm, AccountVm, CheckMark, CheckRowVm, DetailsVm, DriverRowVm, DriverStepVm, KindVm, NewBackendVm,
    NewMachineArea, NewMachineDialogVm, NumberVm, RecipeViewerVm, RecipesVm, Secret, SetupVm, SourceRowVm,
};
use std::sync::atomic::Ordering;

const WINDOWS_ACCOUNT_NOTE: &str = "Windows signs in by itself. The password is for permission prompts, Remote \
                                    Desktop and SSH. Leave it empty for a random one, kept in the machine's folder.";
const LINUX_ACCOUNT_NOTE: &str = "For a console login if the desktop won't start. Leave the password empty for a \
                                  random one, kept in the machine's folder.";
const ACCESS_NOTE: &str = "Only a port forward from this PC reaches them, whatever the network. The machine's \
                           settings can change them later.";
const REMOTE_DESKTOP_NOTE: &str = "Windows' own, on guest port 3389. Sign in with the account above.";
const SSH_NOTE: &str = "OpenSSH Server on guest port 22, for the account above. Your public keys from ~/.ssh go in \
                        too.";
const LEAN_NOTE: &str = "Leaves out apps Windows adds for every account, and keeps some programs from running in the \
                         background. Show lists all of it, and what it leaves alone.";
const RECIPE_NOTE: &str = "A recipe sets a few of the machine's settings and gives it software once it is installed. \
                           Nothing runs in the machine until it is.";
const NO_RECIPE: &str = "Nothing extra";
const CARD_NOTE: &str = "Windows is installed for this card's maker. It can move to another card of the same maker \
                         later, but not to another maker's.";
const QEMU_NOTE: &str = "QEMU has everything Guesthouse offers. The native backend is Guesthouse's own VMM, which is \
                         new and has run on few PCs.";
const NATIVE_NOTE: &str = "Guesthouse's own VMM runs the machine. It is new and has run on few PCs.";
const NATIVE_WINDOWS_NOTE: &str = "Windows installs on QEMU and moves by itself at the end, which writes its disk \
                                   again and takes a few minutes more. The disk from QEMU stays, so the machine can \
                                   go back.";
const PERCENT: f32 = 100.0;

pub fn fill(app: &App, area: &mut NewMachineArea) {
    let state = &app.areas.new_machine;
    area.viewer = state.viewer.as_ref().map(|viewer| RecipeViewerVm {
        title: viewer.title.clone(),
        text: viewer.text.clone(),
        yes: viewer.yes.then(|| "Create".to_owned()),
    });
    area.setup = state.setup.as_ref().map(setup);
    area.dialog = state.dialog.as_ref().map(|dialog| NewMachineDialogVm {
        kinds: dialog.pick.is_none().then(kinds),
        details: dialog.pick.map(|pick| details(dialog, pick)),
        note: (app.vm_running && dialog.pick.is_some()).then(|| {
            let no_slot = dialog.facts.as_ref().map_or("", |facts| facts.no_slot.as_str());
            format!("{no_slot} Shut one down first.").trim().to_owned()
        }),
        can_create: ready(app, dialog),
        creating: dialog.creating,
    });
}

fn kinds() -> Vec<KindVm> {
    Pick::ALL
        .iter()
        .map(|pick| KindVm {
            title: pick.title().to_owned(),
            note: pick.note().to_owned(),
            preview: pick.preview(),
        })
        .collect()
}

fn details(dialog: &Dialog, pick: Pick) -> DetailsVm {
    let plan = dialog.plan.as_ref();
    let kind = dialog.kind();
    let windows = kind == Some(Kind::Windows);
    let busy = dialog.reading || dialog.creating || dialog.downloading.is_some();
    let step = dialog.downloading.as_ref().and_then(|step| step.lock().ok().map(|said| said.clone()));
    let disc = matches!(pick, Pick::Windows | Pick::Ubuntu | Pick::Other).then(|| SourceRowVm {
        subtitle: step.clone().filter(|said| !said.is_empty()).unwrap_or_else(|| dialog.disc_line.clone()),
        can_download: pick == Pick::Ubuntu,
        can_choose: !busy,
    });
    let image = (pick == Pick::Android).then(|| SourceRowVm {
        subtitle: step.filter(|said| !said.is_empty()).unwrap_or_else(|| dialog.image_line.clone()),
        can_download: true,
        can_choose: !busy,
    });
    let cores_least = plan.map_or(1, |plan| plan.cores_least);
    let most = dialog.facts.as_ref().map_or(1, |facts| facts.most_cores);
    let ram = plan.map(|plan| &plan.ram);
    let disk_least = plan.map_or(1, |plan| plan.disk_least);
    let (user_problem, password_problem) = account_problems(dialog);
    let cards = dialog.facts.as_ref().filter(|facts| windows && facts.cards.len() > 1).map(|facts| {
        let labels = facts.cards.iter().map(|card| card.label.clone()).collect();
        (labels, dialog.card, CARD_NOTE.to_owned())
    });
    DetailsVm {
        windows_iso: None,
        verdict_title: dialog.verdict.0.clone(),
        verdict_text: dialog.verdict.1.clone(),
        system: None,
        desktop: None,
        disc,
        image,
        play: (pick == Pick::Android).then_some(dialog.play),
        play_note: guesthouse_app_core::android_setup::PLAY_NOTE.to_owned(),
        play_open: dialog.play_open,
        ready: plan.is_some() && !busy,
        name: dialog.name.clone(),
        cores: NumberVm {
            value: dialog.cores,
            can_less: dialog.cores > cores_least,
            can_more: dialog.cores < most,
            subtitle: String::new(),
        },
        ram: NumberVm {
            value: dialog.ram,
            can_less: ram.is_some_and(|ram| ram.fits && u64::from(dialog.ram) > ram.lower),
            can_more: ram.is_some_and(|ram| ram.fits && u64::from(dialog.ram) < ram.upper),
            subtitle: ram.map(|ram| ram.subtitle.clone()).unwrap_or_default(),
        },
        disk: NumberVm {
            value: dialog.disk,
            can_less: dialog.disk > disk_least,
            can_more: dialog.disk < MAX_DISK_GIB,
            subtitle: plan.map_or(DISK_NOTE, |plan| plan.disk_note).to_owned(),
        },
        place: place_line(dialog),
        can_keep_place: !dialog.place.is_empty(),
        show_all_settings: true,
        cards,
        driver: driver_row(dialog),
        backend: dialog.has_backends().then(|| backend(dialog, windows)),
        account: kind.filter(|kind| *kind != Kind::Plain).map(|kind| AccountVm {
            note: if kind == Kind::Windows { WINDOWS_ACCOUNT_NOTE } else { LINUX_ACCOUNT_NOTE }.to_owned(),
            user: dialog.user.clone(),
            password: Secret(dialog.password.clone()),
            revealed: dialog.show_password,
            user_problem,
            password_problem,
        }),
        access: windows.then(|| {
            let problem = dialog.facts.as_ref().and_then(|facts| facts.ssh_problem);
            AccessVm {
                note: ACCESS_NOTE.to_owned(),
                remote_desktop: dialog.remote_desktop,
                remote_desktop_note: REMOTE_DESKTOP_NOTE.to_owned(),
                ssh: dialog.ssh,
                ssh_note: problem.unwrap_or(SSH_NOTE).to_owned(),
                can_ssh: problem.is_none(),
            }
        }),
        lean: windows.then(|| (dialog.lean, LEAN_NOTE.to_owned())),
        skip_scanning: dialog
            .chosen_recipe()
            .filter(|entry| windows && !entry.recipe.scan_exclusions.is_empty())
            .map(|_| (dialog.skip_scanning, WHAT_IT_MEANS.to_owned())),
        recipes: plan.filter(|plan| !plan.recipes.is_empty()).map(|plan| {
            let mut labels = vec![NO_RECIPE.to_owned()];
            labels.extend(plan.recipes.iter().map(|entry| entry.recipe.name.clone()));
            let subtitle = match (dialog.recipe, plan.unread) {
                (0, 0) => String::new(),
                (0, 1) => "One file in your recipes folder could not be read.".to_owned(),
                (0, more) => format!("{more} files in your recipes folder could not be read."),
                _ => dialog.recipe_line.clone(),
            };
            RecipesVm {
                note: RECIPE_NOTE.to_owned(),
                labels,
                chosen: dialog.recipe,
                subtitle,
                can_show: dialog.recipe > 0,
            }
        }),
    }
}

/// What runs the machine, with what the native backend lacks, or why it can't run this one.
fn backend(dialog: &Dialog, windows: bool) -> NewBackendVm {
    let problem = dialog.native_problem();
    let native = dialog.on_native();
    let note = match problem {
        Some(problem) => format!("{problem} This one runs on QEMU."),
        None if native && windows => format!("{NATIVE_NOTE} {NATIVE_WINDOWS_NOTE}"),
        None => if native { NATIVE_NOTE } else { QEMU_NOTE }.to_owned(),
    };
    NewBackendVm { native, can_choose: problem.is_none(), note }
}

fn place_line(dialog: &Dialog) -> String {
    if let Some(line) = &dialog.place_line {
        return line.clone();
    }
    if !dialog.place.is_empty() {
        return dialog.place.clone();
    }
    dialog.facts.as_ref().map(|facts| facts.place.clone()).unwrap_or_else(|| "With the machine".to_owned())
}

/// The row that asks for AMD's or Intel's installer, while that maker's driver is missing.
fn driver_row(dialog: &Dialog) -> Option<DriverRowVm> {
    let (maker, _) = dialog.plan.as_ref()?.described.driver_for?;
    let progress = dialog.unpacking.as_ref().map(|(_, progress)| progress.load(Ordering::Relaxed));
    let (ask, more) = match maker {
        GpuMaker::Amd => (
            format!("The installer for Adrenalin {AMD_RELEASE}"),
            format!(
                "Choose AMD's installer for Adrenalin {AMD_RELEASE}. It doesn't run here: the display driver is taken \
                 out of it, and the row goes once it's done."
            ),
        ),
        GpuMaker::Intel => (
            "The installer gfx_win_101.9175.exe".to_owned(),
            format!(
                "Choose Intel's installer for graphics driver {INTEL_WINDOWS_DRIVER}, gfx_win_101.9175.exe. It doesn't \
                 run here: the drivers for the card are taken out of it, and the row goes once it's done."
            ),
        ),
        GpuMaker::Nvidia => return None,
    };
    let subtitle = match progress {
        Some(READING) => "Reading the installer".to_owned(),
        Some(_) => "Copying the driver's files".to_owned(),
        None => dialog.driver_said.clone().unwrap_or(ask),
    };
    Some(DriverRowVm {
        title: format!("{}'s Driver", maker.name()),
        subtitle,
        more,
        progress: progress.filter(|percent| *percent != READING).map(|percent| percent as f32 / PERCENT),
        can_choose: progress.is_none(),
    })
}

fn mark(state: CheckState) -> CheckMark {
    match state {
        CheckState::Ok => CheckMark::Ok,
        CheckState::Warning => CheckMark::Warning,
        CheckState::Failed => CheckMark::Failed,
    }
}

/// A title as GNOME writes one, from the sentence-case titles the checks have.
fn header_case(title: &str) -> String {
    const SMALL_WORDS: [&str; 12] =
        ["a", "an", "and", "as", "at", "for", "in", "of", "on", "or", "the", "to"];
    let words = title.split(' ').enumerate().map(|(at, word)| {
        if at > 0 && SMALL_WORDS.contains(&word) {
            return word.to_owned();
        }
        let mut letters = word.chars();
        letters.next().map_or_else(String::new, |first| first.to_uppercase().chain(letters).collect())
    });
    words.collect::<Vec<_>>().join(" ")
}

fn check_row(title: &str, state: CheckState, text: &str, fix: &str) -> CheckRowVm {
    let said = if text.is_empty() { fix } else { text };
    CheckRowVm {
        title: header_case(title),
        said: said.to_owned(),
        fix: (!text.is_empty() && !fix.is_empty()).then(|| fix.to_owned()),
        mark: mark(state),
    }
}

fn setup(setup: &Setup) -> SetupVm {
    match setup.step {
        Step::Check => {
            let Some(checks) = &setup.checks else {
                return SetupVm::Check {
                    rows: Vec::new(),
                    line: "Looking at this PC…".to_owned(),
                    more: None,
                    more_open: false,
                    can_next: false,
                };
            };
            let rows = checks.iter().map(|c: &Check| check_row(&c.title, c.state, &c.text, &c.fix)).collect();
            let (line, more) = verdict_line(checks);
            SetupVm::Check {
                rows,
                line: line.to_owned(),
                more: more.map(str::to_owned),
                more_open: setup.more_open,
                can_next: gpu_verdict(checks).nvidia || needs_no_setup(checks),
            }
        }
        Step::Driver => {
            let progress =
                setup.copying.as_ref().map(|(_, progress)| match progress.load(Ordering::Relaxed) {
                    READING => ("Reading the Installer".to_owned(), 0.0),
                    percent => ("Copying the Driver's Files".to_owned(), percent as f32 / PERCENT),
                });
            SetupVm::Driver(DriverStepVm {
                line: format!(
                    "Download NVIDIA's Windows driver {WINDOWS_DRIVER}, then choose its installer."
                ),
                more: format!(
                    "The guest runs NVIDIA's own driver for Windows, version {WINDOWS_DRIVER}. Download that version \
                     from NVIDIA, then choose its installer. It does not run here: Guesthouse only copies its driver \
                     files to {}.",
                    setup.setup_folder.display()
                ),
                more_open: setup.more_open,
                file: setup.file.clone().unwrap_or_else(|| "The .exe file from NVIDIA".to_owned()),
                can_choose: setup.copying.is_none(),
                progress,
                verdict: setup
                    .verdict
                    .as_ref()
                    .map(|(state, title, text)| check_row(title, *state, text, "")),
                can_next: setup.ready && setup.copying.is_none(),
            })
        }
        Step::Done => SetupVm::Done,
    }
}
