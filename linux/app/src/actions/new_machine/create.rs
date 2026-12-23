//! New Machine's last step: the machine made on a job, from a disc, as macOS or as Android, then added
//! to the library and, as the GTK app does, its install or first start begun. Also the downloads of
//! Ubuntu's disc and Guesthouse's Android image, and AMD's or Intel's driver taken out of an installer.

use super::{Dialog, NewMachineMsg, plan::Source};
use crate::app::{App, Message};
use guesthouse_app_core::account::{default_user, name_problem, password_problem};
use guesthouse_app_core::android_setup::{NewAndroid, create_android};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::defaults::account_name;
use guesthouse_app_core::downloads::{fetch_android_image, fetch_checked, ubuntu_disc};
use guesthouse_app_core::gpu_maker::GpuMaker;
use guesthouse_app_core::library::{Extras, NewMachine, create_with};
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::macos_setup::{NewMac, create_macos};
use guesthouse_app_core::recipe::{Chosen, Entry, SettingsAsked, Source as RecipeSource, Usual, fit};
use guesthouse_app_core::remote_access::Access;
use guesthouse_app_core::screen::monitors::Monitor;
use guesthouse_app_core::settings::max_vram_gib_for;
use guesthouse_app_core::setup::amd_driver::{read_amd_installer, unpack_amd};
use guesthouse_app_core::setup::driver::Extraction;
use guesthouse_app_core::setup::intel_driver::{read_intel_installer, unpack_intel};
use guesthouse_app_core::vmm_backend::VmmBackend;
use guesthouse_app_core::{Failure, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// What's wrong with the account's name and password, if anything.
pub fn account_problems(dialog: &Dialog) -> (Option<String>, Option<String>) {
    match dialog.kind() {
        Some(kind) if kind != Kind::Plain => {
            (name_problem(kind, dialog.user.trim()), password_problem(&dialog.password))
        }
        _ => (None, None),
    }
}

/// The account name starts as the one the guest scripts have always used; one the user typed stays.
pub fn default_account(dialog: &mut Dialog, kind: Kind) {
    let was_default =
        [default_user(Kind::Windows), default_user(Kind::Linux)].contains(&dialog.user.as_str());
    if kind != Kind::Plain && (dialog.user.is_empty() || was_default) {
        dialog.user = default_user(kind).to_owned();
    }
}

pub fn ready(app: &App, dialog: &Dialog) -> bool {
    let (name, password) = account_problems(dialog);
    let plan = dialog.plan.as_ref();
    dialog.plan.is_some()
        && !dialog.reading
        && !dialog.creating
        && !dialog.name.trim().is_empty()
        && name.is_none()
        && password.is_none()
        && !app.vm_running
        && !plan.is_some_and(|plan| plan.described.no_driver || !plan.ram.fits)
}

/// Create: a recipe of the user's own that runs steps is shown first, and asked about.
/// Create, or with `then_settings` All Settings: the same machine, made but not started.
pub fn create(app: &mut App, then_settings: bool) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    dialog.then_settings = then_settings;
    let Some(dialog) = app.areas.new_machine.dialog.as_ref() else { return };
    if !ready(app, dialog) {
        return;
    }
    if let Some(entry) = dialog.chosen_recipe()
        && entry.source == RecipeSource::Yours
        && !entry.recipe.steps.is_empty()
    {
        let text = guesthouse_app_core::recipe::what_it_will_run(
            &entry.recipe,
            entry.source,
            &entry.file.display().to_string(),
        );
        let title = entry.recipe.name.clone();
        app.areas.new_machine.viewer = Some(super::Viewer { title, text, yes: true });
        return;
    }
    make(app);
}

/// The job that makes it, and what to launch then: the install, the first start, or nothing.
type Making = Box<dyn FnOnce(&Context) -> Result<(Machine, Option<&'static str>)> + Send>;

/// Makes the machine, with the recipe if one was chosen.
pub fn make(app: &mut App) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    let Some(plan) = dialog.plan.clone() else { return };
    dialog.creating = true;
    let card = dialog.card().cloned();
    let (name, cores, ram_gib, disk_gib) =
        (dialog.name.trim().to_owned(), dialog.cores, dialog.ram, dialog.disk);
    let what = format!("create {name}");
    let start = !dialog.then_settings;
    let run: Making = match dialog.source.clone() {
        Some(Source::Macos) => {
            let new = NewMac { name, cores, ram_gib, disk_gib };
            Box::new(move |context| Ok((create_macos(context, &new)?, Some("install"))))
        }
        Some(Source::Android(image)) => {
            let new = NewAndroid {
                name,
                cores,
                ram_gib,
                data_gib: disk_gib,
                play: dialog.play,
                image: image.into(),
            };
            Box::new(move |context| Ok((create_android(context, &new)?, None)))
        }
        Some(Source::Disc(path)) => {
            let kind = plan.iso.kind;
            let windows = kind == Kind::Windows;
            let new = NewMachine {
                name,
                iso: path,
                kind,
                windows_disc: plan.iso.windows_disc,
                cores,
                ram_gib,
                disk_gib,
                refresh_hz: None,
                user: account_name(kind, dialog.user.trim()),
                password: dialog.password.clone(),
                amd_gpu: windows.then(|| card.as_ref().map(|choice| choice.pci.clone()).unwrap_or_default()),
                disk_place: dialog.place.clone(),
                gpu_maker: card.as_ref().map(|choice| choice.maker),
                access: Access { remote_desktop: Some(dialog.remote_desktop), ssh: Some(dialog.ssh) },
            };
            let entry = dialog.chosen_recipe().cloned();
            let monitor = dialog.monitor.clone();
            let lean = windows && dialog.lean;
            let backend = dialog.on_native().then_some(VmmBackend::Native);
            let skipped = match &entry {
                Some(entry) if windows && dialog.skip_scanning => entry.recipe.scan_exclusions.clone(),
                _ => Vec::new(),
            };
            Box::new(move |context| {
                let new = NewMachine { refresh_hz: monitor_hz(context, monitor.as_ref()), ..new };
                let extras = extras(context, kind, &new, entry, card.as_ref());
                let extras = Extras { lean, scan_exclusions: skipped, backend, ..extras };
                let made = create_with(context, &new, &extras)?;
                let action = if made.installing { "install" } else { "start" };
                Ok((made, Some(action)))
            })
        }
        None => return,
    };
    app.jobs.spawn(what, move |context| {
        let made = run(context)
            .map(|(machine, action)| (Box::new(machine), action.filter(|_| start)))
            .map_err(|failure| failure.0);
        Message::NewMachine(NewMachineMsg::Made(made))
    });
}

/// The refresh rate of the monitor the window was on, in whole hertz, as GTK gave it. GPUI names
/// that monitor but gives no rate, so a screen process reads the desktop's monitors with GDK, and the
/// one is found by its connector, or on X11, where GPUI's names are blank, by where it is. `None`,
/// and the machine's usual rate, when it can't be told.
fn monitor_hz(context: &Context, monitor: Option<&(String, [i32; 4])>) -> Option<u32> {
    let (name, bounds) = monitor?;
    window_hz(&guesthouse_app_core::screen::monitors::probe_monitors(context), name, bounds)
}

fn window_hz(monitors: &[Monitor], name: &str, bounds: &[i32; 4]) -> Option<u32> {
    let named = |m: &&Monitor| {
        !m.connector.is_empty()
            && uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, m.connector.as_bytes()).to_string() == name
    };
    let placed = |m: &&Monitor| [m.x, m.y, m.width, m.height] == *bounds;
    monitors.iter().find(named).or_else(|| monitors.iter().find(placed))?.hz()
}

/// The video memory cap is the one setting here that has no row, so it comes from the recipe, held to
/// what the card allows.
fn extras(
    context: &Context,
    kind: Kind,
    new: &NewMachine,
    entry: Option<Entry>,
    card: Option<&guesthouse_app_core::card_choice::CardChoice>,
) -> Extras {
    entry.map_or_else(Extras::default, |entry| {
        let asked = SettingsAsked { vram_gib: entry.recipe.settings.vram_gib, ..SettingsAsked::default() };
        let usual = Usual { cores: new.cores, ram_gib: new.ram_gib, disk_gib: new.disk_gib };
        let limit = max_vram_gib_for(context, &super::plan::card_machine(card));
        let vram = fit(context, kind, &asked, usual, limit).vram_gib;
        let file = entry.file.display().to_string();
        Extras {
            vram_gib: vram,
            recipe: Some(Chosen { source: entry.source, file, recipe: entry.recipe }),
            ..Extras::default()
        }
    })
}

/// Fetches Ubuntu's server disc, checked against the checksum Ubuntu publishes, or Guesthouse's Android
/// image, checked against the SHA-256 the app knows. One fetched before is used as it is.
pub fn download(app: &mut App, android: bool) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    if dialog.downloading.is_some() {
        return;
    }
    let step = Arc::new(Mutex::new(String::new()));
    dialog.downloading = Some(step.clone());
    let what = if android { "download android" } else { "download ubuntu" };
    app.jobs.spawn(what, move |context| {
        let said = |text: &str| {
            if let Ok(mut shown) = step.lock() {
                *shown = text.to_owned();
            }
        };
        let fetched = if android {
            fetch_android_image(&context.paths, &said)
        } else {
            ubuntu_disc(&context.paths).and_then(|disc| {
                let what = format!("Downloading {}", disc.name);
                fetch_checked(&disc.url, &disc.sha256, &disc.file, &what, &said)?;
                Ok(disc.file)
            })
        };
        Message::NewMachine(NewMachineMsg::Fetched(android, fetched.map_err(|failure| failure.0)))
    });
}

/// The row's installer chosen: it doesn't run here, the card's driver is taken out of it.
pub fn unpack(app: &mut App, path: String) {
    let Some(dialog) = app.areas.new_machine.dialog.as_mut() else { return };
    let Some((maker, device)) = dialog.plan.as_ref().and_then(|plan| plan.described.driver_for) else {
        return;
    };
    if dialog.unpacking.is_some() {
        return;
    }
    let extraction = Arc::new(Extraction::new(&path));
    let progress = Arc::new(AtomicU32::new(super::setup::READING));
    dialog.unpacking = Some((extraction.clone(), progress.clone()));
    dialog.driver_said = None;
    app.jobs.spawn("unpack the driver", move |context| {
        let progress = |percent| progress.store(percent, Ordering::Relaxed);
        let stopped = || Failure::new("Stopped.");
        let unpacked: Result<PathBuf> = match maker {
            GpuMaker::Intel => read_intel_installer(&path, device).and_then(|package| {
                if extraction.cancelled() {
                    return Err(stopped());
                }
                unpack_intel(&extraction, context, &package, &progress)
            }),
            GpuMaker::Amd => read_amd_installer(&path, device).and_then(|package| {
                if extraction.cancelled() {
                    return Err(stopped());
                }
                unpack_amd(&extraction, context, &package, &progress)
            }),
            // Its driver comes from the setup page, and this row is never shown for it.
            GpuMaker::Nvidia => Err(Failure::new("NVIDIA's driver is set up from the setup page.")),
        };
        Message::NewMachine(NewMachineMsg::Unpacked(unpacked.map(|_| ()).map_err(|failure| failure.0)))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_s_monitor_is_found_by_gpui_s_name_for_it_or_by_where_it_is() {
        let monitor = |connector: &str, x, millihertz| Monitor {
            connector: connector.into(),
            x,
            y: 0,
            width: 1500,
            height: 1700,
            millihertz,
        };
        let monitors = [monitor("DP-1", 0, 59_951), monitor("Meta-0", 1500, 143_981)];
        // GPUI's name on Wayland: a v5 UUID of the connector's, here Meta-0's.
        assert_eq!(window_hz(&monitors, "2b249baa-f138-5183-8ce5-d5e5e3408933", &[0, 0, 0, 0]), Some(144));
        // X11's is blank in GPUI: the place says which.
        let nil = uuid::Uuid::nil().to_string();
        assert_eq!(window_hz(&monitors, &nil, &[0, 0, 1500, 1700]), Some(60));
        assert_eq!(window_hz(&monitors, &nil, &[9, 9, 9, 9]), None);
    }
}
