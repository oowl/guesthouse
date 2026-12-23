//! What New Machine reads off the PC, each on a job: the facts it starts from, what a disc or system
//! makes and the sizes it starts at, what a card needs, a recipe's sizes and where the disk goes. The
//! words are the GTK dialog's (`linux/app-gtk/src/new_machine/`).

use guesthouse_app_core::actions::android_card_of;
use guesthouse_app_core::android_setup::{ANDROID_SIZES, ANDROID_TITLE, MIN_ANDROID_DATA_GIB};
use guesthouse_app_core::card_choice::{CardChoice, default_choice, windows_card_choices};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::defaults::{NO_GPU, sizes_for_disc, suggested_name};
use guesthouse_app_core::display::DriverPackage;
use guesthouse_app_core::downloads::{android_image_here, ubuntu_disc_here};
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::gpu_support::{kind_offered, plain_reason, read_disc, ubuntu_note};
use guesthouse_app_core::host::{RamField, free_gib, physical_cores};
use guesthouse_app_core::iso::Iso;
use guesthouse_app_core::library::{MIN_PLAIN_DISK_GIB, MIN_WINDOWS_DISK_GIB};
use guesthouse_app_core::machine::{Kind, MIN_CORES, MIN_RAM_GIB, Machine};
use guesthouse_app_core::macos_setup::{MACOS_SIZES, MACOS_TITLE, MIN_MACOS_DISK_GIB, how_it_installs};
use guesthouse_app_core::native_limits::new_ubuntu_problem;
use guesthouse_app_core::recipe::{Entry, Fitted, Usual, fit, list_for, origin_text};
use guesthouse_app_core::remote_access::ssh_problem;
use guesthouse_app_core::settings::max_vram_gib_for;
use guesthouse_app_core::setup::amd::NO_AMD_SETUP;
use guesthouse_app_core::setup::checks::machine_gpu_warning;
use guesthouse_app_core::setup::guest_driver::guest_driver;
use guesthouse_app_core::setup::intel::NO_INTEL_SETUP;
use guesthouse_app_core::tasks::no_slot_text;
use guesthouse_app_core::vmm_backend::find_native_vmm_binaries;
use std::path::{Path, PathBuf};

pub const DISK_NOTE: &str = "The most it can hold. Its file starts small and grows as the guest fills it.";
const ANDROID_DISK_NOTE: &str =
    "For Android's apps and their data. Its file starts small and grows as they fill it.";
const DISPLAY_DRIVER_NOTE: &str =
    "Guesthouse adds its own display driver to Windows, signed with a certificate made on this machine.";
const AMD_NOT_FINISHED: &str = "starts on the AMD card. GPU-PV on AMD is not finished, so Windows may have no GPU \
                                there yet";
const INTEL_NOT_FINISHED: &str = "starts on the Intel card. Intel support is experimental: the card draws Windows' \
                                  desktop on an Arc B580, and other cards are untried";
const WITH_THE_MACHINE: &str = "With the machine";
pub const MACOS_NAME: &str = "macOS";
pub const ANDROID_NAME: &str = "Android";

/// What the dialog starts from, read once when it opens.
#[derive(Debug, Clone)]
pub struct Facts {
    pub most_cores: u32,
    pub cards: Vec<CardChoice>,
    pub default_card: usize,
    /// Whether this build has the native backend.
    pub native: bool,
    /// Why Ubuntu can't be made for it here, if it can't.
    pub no_native_ubuntu: Option<String>,
    pub ssh_problem: Option<&'static str>,
    pub no_slot: String,
    pub place: String,
    pub ubuntu_here: Option<PathBuf>,
    pub android_here: Option<PathBuf>,
}

pub fn facts(context: &Context) -> Facts {
    let cards = windows_card_choices(context);
    Facts {
        most_cores: physical_cores(&context.cpus).max(1),
        default_card: default_choice(context, &cards),
        cards,
        native: find_native_vmm_binaries(&context.paths).is_some(),
        no_native_ubuntu: new_ubuntu_problem(context),
        ssh_problem: ssh_problem(context),
        no_slot: no_slot_text(context),
        place: place_text(&context.paths.machines, false),
        ubuntu_here: ubuntu_disc_here(&context.paths),
        android_here: android_image_here(&context.paths),
    }
}

/// What the machine is made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Disc(String),
    Macos,
    Android(String),
}

/// What the heading says, and whether a card's driver is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Described {
    pub title: String,
    pub text: String,
    pub no_driver: bool,
    /// The maker whose installer the driver row asks for, and the card's device.
    pub driver_for: Option<(GpuMaker, u32)>,
}

/// What a disc or system makes, read on a job.
#[derive(Debug, Clone)]
pub struct Plan {
    pub iso: Iso,
    pub described: Described,
    pub cores: u32,
    pub cores_least: u32,
    pub ram: RamField,
    pub disk: u32,
    pub disk_least: u32,
    pub disk_note: &'static str,
    pub recipes: Vec<Entry>,
    pub unread: usize,
    pub suggested: String,
}

/// A Windows machine on the card chosen, to ask what it would need.
pub fn card_machine(card: Option<&CardChoice>) -> Machine {
    let mut machine = Machine::new("", "", "", "");
    if let Some(choice) = card {
        machine.use_windows_card(choice.maker, &choice.pci);
    }
    machine
}

pub fn plan(context: &Context, source: &Source, card: Option<&CardChoice>) -> Result<Plan, String> {
    match source {
        Source::Disc(path) => {
            let iso = read_disc(context, path).map_err(|failure| failure.0)?;
            let reason = plain_reason(context, iso.kind);
            let iso = Iso { kind: kind_offered(context, iso.kind), ..iso };
            let windows = iso.kind == Kind::Windows;
            let sizes = sizes_for_disc(&iso);
            let ram = if windows {
                RamField::for_gpu(context, context.slot, MIN_RAM_GIB.into(), sizes.ram)
            } else {
                RamField::for_plain(context, 1, sizes.ram)
            };
            let listing = list_for(context, iso.kind);
            Ok(Plan {
                described: describe(context, &iso, reason, card),
                cores: sizes.cores.min(physical_cores(&context.cpus)),
                cores_least: if windows { MIN_CORES } else { 1 },
                ram,
                disk: sizes.disk,
                disk_least: if windows { MIN_WINDOWS_DISK_GIB } else { MIN_PLAIN_DISK_GIB },
                disk_note: DISK_NOTE,
                unread: listing.problems.len(),
                recipes: listing.entries,
                suggested: suggested_name(iso.kind, path),
                iso,
            })
        }
        Source::Macos => {
            let text = how_it_installs(context);
            Ok(plain_plan(context, MACOS_TITLE, MACOS_NAME, text, MACOS_SIZES, MIN_MACOS_DISK_GIB, DISK_NOTE))
        }
        Source::Android(_) => {
            let probe = Machine::new("", "", "", "");
            let text = match android_card_of(context, &probe) {
                Ok(card) => format!(
                    "Starts at Android's setup, drawing on the {} card through the virtio GPU.",
                    card.maker.name()
                ),
                Err(failure) => failure.0,
            };
            let least = MIN_ANDROID_DATA_GIB;
            Ok(plain_plan(
                context,
                ANDROID_TITLE,
                ANDROID_NAME,
                text,
                ANDROID_SIZES,
                least,
                ANDROID_DISK_NOTE,
            ))
        }
    }
}

fn plain_plan(
    context: &Context,
    title: &str,
    name: &str,
    text: String,
    sizes: guesthouse_app_core::defaults::Sizes,
    disk_least: u32,
    disk_note: &'static str,
) -> Plan {
    let listing = list_for(context, Kind::Plain);
    Plan {
        iso: Iso {
            kind: Kind::Plain,
            title: title.to_owned(),
            edition: String::new(),
            windows_disc: false,
            ui_language: None,
        },
        described: Described { title: title.to_owned(), text, ..Described::default() },
        cores: sizes.cores.min(physical_cores(&context.cpus)),
        cores_least: 1,
        ram: RamField::for_plain(context, 1, sizes.ram),
        disk: sizes.disk,
        disk_least,
        disk_note,
        unread: listing.problems.len(),
        recipes: listing.entries,
        suggested: name.to_owned(),
    }
}

/// `reason` says why this disc is only a plain VM here, if it is.
pub fn describe(context: &Context, iso: &Iso, reason: &str, card: Option<&CardChoice>) -> Described {
    let windows = iso.kind == Kind::Windows;
    if iso.kind == Kind::Linux {
        return Described {
            title: iso.title.clone(),
            text: ubuntu_note(context).to_owned(),
            ..Described::default()
        };
    }
    let machine = card_machine(card);
    let missing = if windows { guest_driver(context, &machine).err() } else { None };
    let driver_for = match missing {
        Some(missing) if missing == NO_AMD_SETUP => Some((GpuMaker::Amd, card.map_or(0, |c| c.device))),
        Some(missing) if missing == NO_INTEL_SETUP => Some((GpuMaker::Intel, card.map_or(0, |c| c.device))),
        _ => None,
    };
    let (title, text) = if let Some(missing) = missing {
        (iso.title.clone(), missing.to_owned())
    } else if windows {
        let maker = card.map_or(GpuMaker::Nvidia, |choice| choice.maker);
        let warning =
            machine_gpu_warning(context, &machine).map_or_else(String::new, |text| format!(" {text}"));
        let display = DriverPackage::find(context).map_or("", |_| DISPLAY_DRIVER_NOTE);
        let gpu = match maker {
            GpuMaker::Nvidia => "starts with GPU-PV",
            GpuMaker::Amd => AMD_NOT_FINISHED,
            GpuMaker::Intel => INTEL_NOT_FINISHED,
        };
        (iso.title.clone(), format!("Installs by itself and {gpu}. {display}{warning}").trim().to_owned())
    } else {
        let text = format!("You install it by hand. {NO_GPU} {reason}").trim().to_owned();
        (format!("{}: a plain VM", iso.title), text)
    };
    Described { title, text, no_driver: missing.is_some(), driver_for }
}

/// A recipe's sizes, as far as this PC allows, and the row's line under it.
pub fn fit_recipe(
    context: &Context,
    kind: Kind,
    entry: &Entry,
    usual: Usual,
    card: Option<&CardChoice>,
) -> (Fitted, String) {
    let vram = max_vram_gib_for(context, &card_machine(card));
    let fitted = fit(context, kind, &entry.recipe.settings, usual, vram);
    let origin = origin_text(entry.source, &entry.file.display().to_string());
    let line =
        [entry.recipe.description.as_str(), &origin, &fitted.notes.join(" ")].join(" ").trim().to_owned();
    (fitted, line)
}

/// The folder and the room its drive has left, which is what the disk grows into.
pub fn place_text(folder: &Path, chosen: bool) -> String {
    let place = if chosen { folder.display().to_string() } else { WITH_THE_MACHINE.to_owned() };
    // A store with no machine yet has no folder for them either, and its drive is the same.
    let there = folder.ancestors().find(|place| place.exists()).unwrap_or(folder);
    match free_gib(there) {
        Ok(room) => format!("{place}, {room:.0} GiB free"),
        Err(_) => place,
    }
}
