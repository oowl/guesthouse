//! The New Machine area's preview stages: each a name for `GUESTHOUSE_APP_PREVIEW` and what it does to
//! the app with the made-up machines (`preview/mod.rs`). The preview runs no job, so what New Machine
//! and setup would read off the PC is made up here too.

use super::Stage;
use crate::actions::new_machine::plan::{DISK_NOTE, Described, Facts, Plan, Source};
use crate::actions::new_machine::setup::{Setup, Step};
use crate::actions::new_machine::{Dialog, Pick, Viewer, open};
use crate::app::App;
use guesthouse_app_core::card_choice::CardChoice;
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::host::RamField;
use guesthouse_app_core::iso::Iso;
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::recipe::{Entry, Recipe, Source as RecipeSource, what_it_will_run};
use guesthouse_app_core::setup::checks::{Check, CheckState, Part};
use guesthouse_app_core::setup::driver::Extraction;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

const GAMES: &str = include_str!("../../../../recipes/windows-games.toml");
const ISO: &str = "/home/me/Downloads/Win11_25H2_English_x64.iso";
const ANDROID_DISK_NOTE: &str =
    "For Android's apps and their data. Its file starts small and grows as they fill it.";

pub const STAGES: &[Stage] = &[
    ("new-machine", |app| {
        open(app);
        dialog(app).facts = Some(facts());
    }),
    ("new-machine-windows", |app| {
        open(app);
        windows(dialog(app));
    }),
    ("new-machine-password", |app| {
        open(app);
        let dialog = dialog(app);
        windows(dialog);
        dialog.password = "correct horse".into();
    }),
    ("new-machine-recipe", |app| {
        open(app);
        let dialog = dialog(app);
        windows(dialog);
        dialog.recipe = 1;
        dialog.lean = true;
        dialog.lean_from_recipe = true;
        dialog.recipe_line =
            "Steam and the card's video memory raised, for games. One of Guesthouse's own.".into();
    }),
    ("new-machine-native", |app| {
        open(app);
        let dialog = dialog(app);
        windows(dialog);
        dialog.native = true;
    }),
    ("new-machine-android", |app| {
        open(app);
        android(dialog(app));
    }),
    ("new-machine-viewer", |app| {
        open(app);
        windows(dialog(app));
        let recipe = Recipe::parse(GAMES).expect("the games recipe");
        let text = what_it_will_run(&recipe, RecipeSource::Yours, "~/.config/guesthouse/recipes/games.toml");
        app.areas.new_machine.viewer = Some(Viewer { title: recipe.name, text, yes: true });
    }),
    ("setup-check", |app| app.areas.new_machine.setup = Some(setup(Step::Check))),
    ("setup-driver", |app| {
        let mut setup = setup(Step::Driver);
        setup.file =
            Some("/home/me/Downloads/617.42-desktop-win10-win11-64bit-international-dch-whql.exe".into());
        let copying = (Arc::new(Extraction::new("made-up.exe")), Arc::new(AtomicU32::new(62)));
        setup.copying = Some(copying);
        app.areas.new_machine.setup = Some(setup);
    }),
    ("setup-done", |app| app.areas.new_machine.setup = Some(setup(Step::Done))),
];

fn dialog(app: &mut App) -> &mut Dialog {
    app.areas.new_machine.dialog.as_mut().expect("New Machine is open")
}

fn facts() -> Facts {
    let card = |maker, label: &str, pci: &str| CardChoice {
        maker,
        pci: pci.into(),
        address: pci.into(),
        label: label.into(),
        device: 0,
    };
    Facts {
        most_cores: 16,
        cards: vec![
            card(GpuMaker::Nvidia, "NVIDIA GeForce RTX 5090", ""),
            card(GpuMaker::Amd, "AMD Radeon 610M", "0000:7c:00.0"),
        ],
        default_card: 0,
        native: true,
        no_native_ubuntu: None,
        ssh_problem: None,
        no_slot: "2 VMs are running, which is as many as Guesthouse runs at once.".into(),
        place: "With the machine, 1418 GiB free".into(),
        ubuntu_here: None,
        android_here: None,
    }
}

/// A Windows 11 disc read, on a PC with two cards, and a recipe of the app's own to choose.
fn windows(dialog: &mut Dialog) {
    dialog.facts = Some(facts());
    dialog.pick = Some(Pick::Windows);
    dialog.source = Some(Source::Disc(ISO.into()));
    dialog.disc_line = ISO.into();
    let iso = Iso {
        kind: Kind::Windows,
        title: "Windows 11 Pro".into(),
        edition: "Pro".into(),
        windows_disc: true,
        ui_language: None,
    };
    let text = "Installs by itself and starts with GPU-PV. Guesthouse adds its own display driver to Windows, signed \
                with a certificate made on this machine."
        .to_owned();
    dialog.verdict = (iso.title.clone(), text.clone());
    let recipe = Recipe::parse(GAMES).expect("the games recipe");
    let file = PathBuf::from("/usr/share/guesthouse/recipes/windows-games.toml");
    let entry = Entry { key: "app/windows-games".into(), source: RecipeSource::App, file, recipe };
    let described = Described { title: iso.title.clone(), text, ..Described::default() };
    let ram = RamField::new(73, 4, 16, "Up to 73 GiB".into());
    let recipes = vec![entry];
    let plan = Plan {
        iso,
        described,
        cores: 8,
        cores_least: 2,
        ram,
        disk: 128,
        disk_least: 64,
        disk_note: DISK_NOTE,
        recipes,
        unread: 0,
        suggested: "Windows 11".into(),
    };
    dialog.plan = Some(plan);
    (dialog.name, dialog.cores, dialog.ram, dialog.disk) = ("Windows 11".into(), 8, 16, 128);
    dialog.user = guesthouse_app_core::account::default_user(Kind::Windows).into();
}

fn android(dialog: &mut Dialog) {
    dialog.facts = Some(facts());
    dialog.pick = Some(Pick::Android);
    dialog.source = Some(Source::Android("/home/me/guesthouse-android".into()));
    dialog.image_line = "guesthouse-android".to_owned();
    let text = "Starts at Android's setup, drawing on the NVIDIA card through the virtio GPU.".to_owned();
    dialog.verdict = ("Android".to_owned(), text.clone());
    let iso = Iso {
        kind: Kind::Plain,
        title: "Android".into(),
        edition: String::new(),
        windows_disc: false,
        ui_language: None,
    };
    let described = Described { title: "Android".into(), text, ..Described::default() };
    let plan = Plan {
        iso,
        described,
        cores: 4,
        cores_least: 1,
        ram: RamField::new(48, 1, 8, "Up to 48 GiB.".into()),
        disk: 32,
        disk_least: 8,
        disk_note: ANDROID_DISK_NOTE,
        recipes: Vec::new(),
        unread: 0,
        suggested: "Android".into(),
    };
    dialog.plan = Some(plan);
    (dialog.name, dialog.cores, dialog.ram, dialog.disk) = ("Android".into(), 4, 8, 32);
}

fn setup(step: Step) -> Setup {
    let check = |title: &str, state, text: &str, fix: &str, part| Check {
        title: title.into(),
        state,
        text: text.into(),
        fix: fix.into(),
        part,
    };
    let checks = vec![
        check("Kernel", CheckState::Ok, "Linux 7.3.7, with dxgkrnl", "", Part::Pc),
        check("Your groups", CheckState::Ok, "kvm and render", "", Part::Pc),
        check("Host NVIDIA driver", CheckState::Ok, "595.45.04", "", Part::Nvidia),
        check(
            "Memory for frames",
            CheckState::Warning,
            "udmabuf allows 64 MiB, which holds one 4K frame",
            "Raise it with: echo 'options udmabuf size_limit_mb=1024' | sudo tee /etc/modprobe.d/udmabuf.conf",
            Part::Pc,
        ),
    ];
    Setup {
        step,
        checks: Some(checks),
        file: None,
        copying: None,
        verdict: None,
        ready: false,
        more_open: false,
        setup_folder: PathBuf::from("/home/me/.local/share/guesthouse/setup"),
    }
}
