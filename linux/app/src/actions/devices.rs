//! The Devices area's actions (USB, hardware, apps (app windows), recipe, jail, lean, Defender, macOS, Android, account, start at login, plugins, remove): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/devices.rs`; the window's
//! side is `shared/ui/src/areas/devices.rs`. `linux/app/README.md` says how to add to it.
//!
//! The GTK app's `settings/hardware.rs`, `starting.rs`, `account.rs`, `recipe.rs`, `lean.rs`,
//! `scan_exclusions.rs`, `jail.rs` and `remove.rs`, without GTK. Its questions are asked in the card
//! they are about, as the GTK app asked them over its settings.

pub mod apps;
pub mod facts;
pub mod plugins;
pub mod printers;
pub mod usb;

use crate::app::{App, Message};
use facts::DevicesFacts;
use guesthouse_app_core::actions::{LEAN_TASK, RECIPE_TASK, SCAN_ALL_TASK};
use guesthouse_app_core::library::{delete, left_behind, remove_entry};
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::profile;
use guesthouse_app_core::tasks::State;
use guesthouse_ui::TabId;
use guesthouse_ui::areas::devices::{
    DevicesAction, DevicesChoice, DevicesField, DevicesStepper, DevicesSwitch,
};
use guesthouse_ui::areas::placement::{CardId, shows_any, tab_of};
use std::path::PathBuf;

/// How many ticks the facts are kept before they are read again while a tab of the area shows.
const READ_AGAIN_TICKS: u32 = 3;

/// What the area keeps between messages, in `App::areas.devices`.
#[derive(Debug, Default)]
pub struct DevicesState {
    /// What was last read for the machine shown.
    pub facts: Option<DevicesFacts>,
    reading: bool,
    asked_for: Option<(String, TabId)>,
    ticks: u32,
    /// The row whose longer explanation is open.
    pub explained: Option<String>,
    /// The question open, and the machine it is about.
    pub question: Option<(String, Asked)>,
    /// A delete or removal is under way for this machine.
    pub removing: Option<String>,
    /// The ··· menu's Delete for this machine, asked in the Machine card once its facts are read.
    remove_asked: Option<String>,
    pub printers: printers::Printers,
    pub usb: usb::UsbState,
    pub apps: apps::AppsState,
    pub plugins: plugins::PluginsState,
}

/// A question the area asks in a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// Delete the machine with its disk (`owned`), or forget its entry.
    Remove { owned: bool },
    /// A device this user can't open: the commands that give it, run as root.
    RootStep { body: String, commands: String },
    /// Attach a device to Windows for the driver a plugin's profile suggests: the suggestion, which
    /// the yes is for while it still holds.
    WindowsDriver(Box<usb::driver::Suggestion>),
    /// Attach a device this PC is using.
    AttachInUse(guesthouse_app_core::usb::UsbDevice),
    /// Turn on a plugin the machine hasn't agreed to as it is: what it may do, in sentences, and the
    /// SHA-256 of the folder they were made from, which the yes is for.
    InstallZip {
        license: Option<std::sync::Arc<str>>,
        name: String,
        sentences: Vec<String>,
        permissions: Vec<guesthouse_ui::areas::dialogs::PluginDetailsVm>,
        trust: bool,
        sha256: String,
    },
    /// Confirm removing just this Windows copy from this list.
    RemovePrinter(u64, String),
    PluginConsent {
        id: String,
        name: String,
        sentences: Vec<String>,
        permissions: Vec<guesthouse_ui::areas::dialogs::PluginDetailsVm>,
        trust: bool,
        sha256: String,
    },
    /// Take one of the user's plugins off every machine and delete it.
    RemovePlugin { id: String, name: String },
}

/// Its jobs' answers, as `Message::Devices`.
pub enum DevicesMsg {
    Facts(Box<DevicesFacts>),
    /// A machine was deleted or removed, and which of its files are still there, or why it wasn't.
    Removed(String, Result<Option<String>, String>),
    Printers(u64, Result<printers::Reply, String>),
    Usb(Box<usb::UsbFacts>),
    /// A USB device was attached or detached, or why it wasn't.
    UsbChanged(Result<(), String>),
    UsbAlias(Box<usb::SavedAlias>),
    Apps(Box<apps::AppsRead>),
    AppsSwitched(Result<(), String>),
    LauncherChanged(Result<(), String>),
    /// An Open of the program with this app id finished, or why it didn't.
    AppOpened(String, Result<(), String>),
    /// A line went to the log; nothing to do.
    Logged,
    Plugins(Box<plugins::PluginFacts>),
    /// A plugin was added, turned on or off, or removed: what to say, or why it wasn't.
    PluginChanged(Result<String, String>),
    PluginZip(String, Result<Box<guesthouse_plugins_core::archive::Package>, String>),
}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {
    /// A plugin's folder, to add.
    AddPlugin,
    AddPluginZip(String),
}

/// The cards whose rows need the facts: they are read while a tab with one of them shows.
const NEED_FACTS: [CardId; 4] = [CardId::Processor, CardId::VideoMemory, CardId::Guest, CardId::Machine];

/// Each second: the facts of the machine shown are read when a tab that needs them shows and they
/// are old, or the machine or tab is another.
pub fn tick(app: &mut App) {
    printers::tick(app);
    usb::tick(app);
    apps::tick(app);
    plugins::tick(app);
    let Some(machine) = app.current().map(|entry| entry.machine.clone()) else { return };
    if !shows_any(app.tab, &NEED_FACTS) || !app.window.open {
        app.areas.devices.asked_for = None;
        return;
    }
    let shown = (machine.id.clone(), app.tab);
    let state = &mut app.areas.devices;
    state.ticks += 1;
    let moved = state.asked_for.as_ref() != Some(&shown);
    if state.reading || !(moved || state.ticks >= READ_AGAIN_TICKS) {
        return;
    }
    state.asked_for = Some(shown);
    state.ticks = 0;
    state.reading = true;
    app.jobs.spawn(format!("devices facts {}", machine.id), move |context| {
        Message::Devices(DevicesMsg::Facts(Box::new(facts::read(context, &machine))))
    });
}

/// The ··· menu's Delete: the Machine card's tab shows, and the card asks, as its Remove does, scrolled
/// into view; at once if the machine's facts are read, else when they come.
pub fn ask_remove(app: &mut App) {
    app.more_menu_open = false;
    let Some(id) = app.current().map(|entry| entry.machine.id.clone()) else { return };
    app.show_machine();
    app.tab = tab_of(CardId::Machine).unwrap_or(TabId::Advanced);
    app.areas.devices.remove_asked = Some(id);
    remove_if_asked(app);
}

fn remove_if_asked(app: &mut App) {
    let state = &app.areas.devices;
    let Some(id) = state.remove_asked.clone() else { return };
    let current = app.current().map(|entry| entry.machine.id.clone());
    if current.as_ref() != Some(&id) {
        app.areas.devices.remove_asked = None;
        return;
    }
    if !state.facts.as_ref().is_some_and(|facts| facts.machine == id) {
        return;
    }
    app.areas.devices.remove_asked = None;
    act(app, DevicesAction::Remove);
    if app.areas.devices.question.as_ref().is_some_and(|(about, _)| *about == id) {
        app.page_to_end += 1;
    }
}

pub fn act(app: &mut App, action: DevicesAction) {
    let Some(entry) = app.current() else { return };
    let (machine, status) = (entry.machine.clone(), entry.status.clone());
    let id = machine.id.clone();
    let running = status.state == State::Running && !status.busy;
    let off = status.state == State::Off && !status.busy;
    match action {
        // A plugin's settings change at any time, one change at a time, each read back before the next.
        DevicesAction::Toggle(DevicesSwitch::PluginSetting(_))
        | DevicesAction::Choose(DevicesChoice::PluginSetting(_), _)
        | DevicesAction::Take(DevicesField::PluginSetting(_))
            if app.areas.devices.plugins.changing => {}
        DevicesAction::Choose(DevicesChoice::PluginSetting(n), chosen) => {
            plugins::choose_setting(app, &machine, n, chosen)
        }
        DevicesAction::Take(DevicesField::PluginSetting(n)) => plugins::take_setting(app, &machine, n),
        // What QEMU is started with changes only while the VM is off, as the GTK rows were greyed.
        DevicesAction::Toggle(
            DevicesSwitch::Sound
            | DevicesSwitch::Microphone
            | DevicesSwitch::VcachePin
            | DevicesSwitch::AutomaticRam
            | DevicesSwitch::EntireCpu,
        )
        | DevicesAction::Step(..)
        | DevicesAction::Choose(DevicesChoice::Profile, _)
            if !off => {}
        DevicesAction::Choose(DevicesChoice::CpuPlacement, index)
            if (off || running) && machine.entire_cpu() && index < 2 =>
        {
            let automatic = index == 1;
            if automatic != machine.cpu_placement.automatic {
                save(app, &id, "CPU mode", move |m| m.cpu_placement.automatic = automatic);
            }
        }
        DevicesAction::Choose(DevicesChoice::Profile, _)
        | DevicesAction::Step(DevicesStepper::Cores, _)
        | DevicesAction::Toggle(DevicesSwitch::VcachePin)
            if machine.entire_cpu() => {}
        DevicesAction::Toggle(DevicesSwitch::Microphone) if !machine.sound => {}
        DevicesAction::Toggle(switch) => toggle(app, &machine, switch),
        DevicesAction::IconGlyph(glyph) => {
            let word = glyph.id().to_owned();
            save(app, &id, "icon", move |machine| machine.icon = Some(word));
        }
        DevicesAction::IconTint(tint) => {
            let word = tint.id().to_owned();
            save(app, &id, "icon colour", move |machine| machine.icon_color = Some(word));
        }
        DevicesAction::ResetIcon => save(app, &id, "icon", |machine| {
            machine.icon = None;
            machine.icon_color = None;
        }),
        DevicesAction::Step(stepper, by) => step(app, &machine, stepper, by),
        DevicesAction::Choose(DevicesChoice::HostScheduling, n) if off || running => {
            use guesthouse_app_core::cpu_scheduling::Scheduling;
            if let Some(&mode) = Scheduling::ALL.get(n)
                && mode != machine.cpu_scheduling
            {
                save(app, &id, "host scheduling", move |machine| machine.cpu_scheduling = mode);
            }
        }
        DevicesAction::Choose(DevicesChoice::OnClose, n) => choose_on_close(app, &machine, n),
        DevicesAction::Choose(DevicesChoice::Profile, n) => choose_profile(app, &machine, n),
        DevicesAction::Explain(row) => {
            let state = &mut app.areas.devices;
            state.explained = if state.explained.as_deref() == Some(&row) { None } else { Some(row) };
        }
        DevicesAction::ToggleReviewTrust => {
            let state = &mut app.areas.devices;
            if !state.plugins.changing
                && let Some((vm, Asked::PluginConsent { trust, .. } | Asked::InstallZip { trust, .. })) =
                    &mut state.question
                && vm == &machine.id
            {
                *trust = !*trust;
            }
        }
        DevicesAction::SetPluginTrust { id, trust }
            if !app.areas.devices.plugins.changing && app.areas.devices.question.is_none() =>
        {
            plugins::set_trust(app, &machine, &id, trust)
        }
        DevicesAction::Answer(yes) => answered(app, yes),
        // The steps run in the guest, so only in a machine that runs.
        DevicesAction::RunRecipeAgain if running => app.launch_task(&machine, RECIPE_TASK, None),
        DevicesAction::RunLeanAgain if running => app.launch_task(&machine, LEAN_TASK, None),
        DevicesAction::ScanAgain if running => app.launch_task(&machine, SCAN_ALL_TASK, None),
        DevicesAction::Remove => {
            let Some(facts) = app.areas.devices.facts.as_ref().filter(|facts| facts.machine == id) else {
                return;
            };
            let owned = facts.owns_files;
            if off {
                app.areas.devices.question = Some((id, Asked::Remove { owned }));
            }
        }
        DevicesAction::UseWindowsDriver(key) if running => usb::driver::ask(app, &key),
        DevicesAction::LookAtUsb => usb::read(app),
        DevicesAction::UsbInfo(id) => usb::edit(app, &machine, &id),
        DevicesAction::UsbGroupMember { id, instance, role } => {
            usb::choose(app, &machine, &id, instance, &role)
        }
        DevicesAction::StreamUsb(choice) if running => usb::stream::start(app, &machine, &choice),
        DevicesAction::StopUsbStream => app.areas.devices.usb.stream = None,
        DevicesAction::ClearUsbGroup => app.areas.devices.usb.group.clear(),
        DevicesAction::UsbProvider(choice) if running => usb::share(app, &machine, &choice),
        DevicesAction::Take(DevicesField::UsbAlias(instance)) => usb::save(app, &machine, instance),
        DevicesAction::LookAtApps => apps::try_again(app),
        DevicesAction::ShowAllApps => app.areas.devices.apps.show_all = true,
        DevicesAction::OpenApp(app_id) => apps::open(app, &machine, &app_id),
        DevicesAction::Launcher(app_id, add) => apps::launcher(app, &machine, &app_id, add),
        DevicesAction::AttachUsb(device) if running => usb::attach(app, &machine, &device),
        DevicesAction::DetachUsb(device) if running => usb::detach(app, &machine, &device),
        // One change at a time, each read back before the next.
        DevicesAction::AddPlugin
        | DevicesAction::AddPluginZip
        | DevicesAction::PluginOn(_)
        | DevicesAction::PluginOff(_)
        | DevicesAction::RemovePlugin(_)
            if app.areas.devices.plugins.changing => {}
        DevicesAction::AddPluginZip => plugins::choose_zip(app, &machine),
        DevicesAction::RemovePrinter { generation, receipt } if running => {
            if app.areas.devices.printers.panel.as_ref().is_some_and(|p| {
                !p.busy
                    && p.generation == generation
                    && p.machine == id
                    && Some(p.process) == status.qemu
                    && p.installed.iter().any(|i| i.receipt == receipt)
            }) {
                app.areas.devices.question = Some((id, Asked::RemovePrinter(generation, receipt)));
                app.page_to_end += 1;
            }
        }
        DevicesAction::Printers if running => printers::open(app),
        DevicesAction::AddPrinter { generation, uri } if running => printers::add(app, generation, uri),
        DevicesAction::AddPlugin => plugins::choose_folder(app),
        DevicesAction::TogglePluginSettings(plugin) => {
            let expanded = &mut app.areas.devices.plugins.expanded;
            let key = (machine.id.clone(), plugin);
            if !expanded.remove(&key) {
                expanded.insert(key);
            }
        }
        DevicesAction::PluginOn(plugin) => plugins::turn_on(app, &machine, &plugin),
        DevicesAction::PluginOff(plugin) => plugins::switch(app, &machine, &plugin, false, None),
        DevicesAction::PluginLicense(plugin) => plugins::show_license(app, &machine, Some(&plugin)),
        DevicesAction::PluginPermission(index) => plugins::show_permission(app, &machine, index),
        DevicesAction::PluginZipLicense => plugins::show_license(app, &machine, None),
        DevicesAction::PluginLog(plugin) => plugins::open_log(app, &machine, &plugin),
        DevicesAction::RemovePlugin(plugin) => plugins::ask_remove(app, &machine, &plugin),
        _ => {}
    }
}

/// A change that is only saved.
fn save(app: &mut App, id: &str, what: &str, change: impl FnOnce(&mut Machine) + Send + 'static) {
    app.change_machine(id, what, change);
}

fn toggle(app: &mut App, machine: &Machine, switch: DevicesSwitch) {
    let id = &machine.id;
    match switch {
        DevicesSwitch::Sound => {
            let on = !machine.sound;
            save(app, id, "sound", move |machine| machine.sound = on);
        }
        DevicesSwitch::Microphone => {
            let on = !machine.microphone;
            save(app, id, "microphone", move |machine| machine.microphone = on);
        }
        DevicesSwitch::StartWithPc => {
            let on = !machine.start_with_pc;
            save(app, id, "start with this pc", move |machine| machine.start_with_pc = on);
        }
        DevicesSwitch::PauseOnSleep => {
            let current = app
                .areas
                .devices
                .facts
                .as_ref()
                .filter(|f| f.machine == machine.id)
                .map(|f| f.pause)
                .unwrap_or_else(|| guesthouse_app_core::pause::read_settings(&app.context, machine));
            let mut next = current;
            next.pause_on_sleep = !current.pause_on_sleep;
            save_pause_settings(app, machine, next);
        }
        DevicesSwitch::AutomaticRam => {
            if machine.offers_startup_ram() {
                let on = !machine.automatic_ram;
                save(app, id, "automatic RAM sizing", move |machine| machine.automatic_ram = on);
            }
        }
        DevicesSwitch::EntireCpu => {
            if !machine.android() {
                let enable = !machine.entire_cpu();
                save(app, id, "use the entire CPU", move |m| {
                    m.cpu_placement.entire_cpu = enable;
                });
            }
        }
        DevicesSwitch::VcachePin => {
            let on = !machine.vcache_pin;
            save(app, id, "v-cache pinning", move |machine| machine.vcache_pin = on);
        }
        DevicesSwitch::NoJail => {
            let on = !machine.start_without_jail;
            save(app, id, "start without a jail", move |machine| machine.start_without_jail = on);
        }
        DevicesSwitch::AppWindows => apps::switch(app, machine),
        DevicesSwitch::PluginSetting(n) => plugins::toggle_setting(app, machine, n),
        DevicesSwitch::Tpm
        | DevicesSwitch::SecureBoot
        | DevicesSwitch::Tso
        | DevicesSwitch::MemoryGiveBack => {}
    }
}

/// One more or one less, within what this PC allows, as the GTK app's spin rows.
/// Writes a profile's cores, memory and pinning, as they come out on this PC.
fn choose_profile(app: &mut App, machine: &Machine, n: usize) {
    let Some(facts) = app.areas.devices.facts.as_ref().filter(|facts| facts.machine == machine.id) else {
        return;
    };
    let Some(which) = profile::ALL.get(n) else { return };
    let sizes = profile::sizes(*which, &facts.pc);
    if machine.uses_startup_ram() || sizes != profile::of(machine) {
        save(app, &machine.id, "performance profile", move |machine| profile::apply(machine, sizes));
    }
}

fn step(app: &mut App, machine: &Machine, stepper: DevicesStepper, by: i32) {
    let Some(facts) = app.areas.devices.facts.as_ref().filter(|facts| facts.machine == machine.id) else {
        return;
    };
    let within =
        |value: u32, least: u32, most: u32| value.saturating_add_signed(by).clamp(least, most.max(least));
    let id = &machine.id;
    match stepper {
        DevicesStepper::Cores => {
            let cores = within(machine.cores, facts.least_cores, facts.most_cores);
            if cores != machine.cores {
                save(app, id, "cores", move |machine| machine.cores = cores);
            }
        }
        DevicesStepper::Ram => {
            if machine.uses_startup_ram() {
                return;
            }
            let ram = within(machine.ram_gib, facts.least_ram, facts.most_ram);
            if ram != machine.ram_gib {
                save(app, id, "ram", move |machine| machine.ram_gib = ram);
            }
        }
        DevicesStepper::Vram => {
            let vram = within(machine.vram_gib, 0, facts.most_vram);
            if vram != machine.vram_gib {
                save(app, id, "video memory cap", move |machine| machine.vram_gib = vram);
            }
        }
    }
}

fn answered(app: &mut App, yes: bool) {
    let Some((id, asked)) = app.areas.devices.question.take() else { return };
    if !yes {
        app.areas.devices.plugins.package = None;
        return;
    }
    let Some(machine) = app.entry(&id).map(|entry| entry.machine.clone()) else { return };
    match asked {
        Asked::RemovePrinter(generation, receipt) => printers::remove(app, generation, &receipt),
        Asked::Remove { owned } => {
            app.areas.devices.removing = Some(id.clone());
            let what = if owned { "delete" } else { "remove" };
            app.jobs.spawn(format!("{what} {id}"), move |context| {
                let done = if owned { delete(context, &machine) } else { remove_entry(context, &machine) };
                let done = done.map(|()| left_behind(context, &machine)).map_err(|failure| failure.0);
                Message::Devices(DevicesMsg::Removed(machine.id.clone(), done))
            });
        }
        Asked::RootStep { .. } => {}
        Asked::WindowsDriver(hint) => usb::driver::confirm(app, &machine, *hint),
        Asked::AttachInUse(device) => usb::change(app, &machine, device, true),
        Asked::InstallZip { sha256, trust, .. } => plugins::install_zip(app, &machine, &sha256, trust),
        Asked::PluginConsent { id, sha256, trust, .. } => {
            plugins::switch_inner(app, &machine, &id, true, Some(sha256), trust)
        }
        Asked::RemovePlugin { id, .. } => plugins::remove(app, id),
    }
}

pub fn typed(app: &mut App, field: DevicesField, value: String) {
    match field {
        // The Mac app's Name row; this app shows none.
        DevicesField::Name => {}
        DevicesField::UsbAlias(instance) => usb::typed(app, instance, value),
        DevicesField::PluginSetting(n) => plugins::typed(app, n, value),
    }
}

pub fn chosen(app: &mut App, what: PathFor, paths: Vec<PathBuf>) {
    match what {
        PathFor::AddPluginZip(id) => {
            if let Some(file) = paths.into_iter().next() {
                plugins::open_zip(app, id, file);
            }
        }
        PathFor::AddPlugin => {
            if let Some(folder) = paths.into_iter().next() {
                plugins::add(app, folder);
            }
        }
    }
}

pub fn took(app: &mut App, msg: DevicesMsg) {
    match msg {
        DevicesMsg::Facts(facts) => {
            let state = &mut app.areas.devices;
            state.reading = false;
            state.facts = Some(*facts);
            remove_if_asked(app);
        }
        DevicesMsg::Removed(id, done) => {
            app.areas.devices.removing = None;
            match done {
                Ok(left) => {
                    app.removed(&id);
                    app.left_behind(left);
                }
                Err(problem) => app.problem(problem),
            }
        }
        DevicesMsg::Printers(generation, result) => printers::received(app, generation, result),
        DevicesMsg::Usb(facts) => usb::took(app, *facts),
        DevicesMsg::Apps(read) => apps::took(app, *read),
        DevicesMsg::AppsSwitched(done) => apps::switched(app, done),
        DevicesMsg::LauncherChanged(done) => apps::launcher_changed(app, done),
        DevicesMsg::AppOpened(app_id, done) => apps::opened(app, &app_id, done),
        DevicesMsg::Logged => {}
        DevicesMsg::Plugins(facts) => plugins::took(app, *facts),
        DevicesMsg::PluginZip(id, result) => plugins::review_zip(app, id, result),
        DevicesMsg::PluginChanged(done) => plugins::changed(app, done),
        DevicesMsg::UsbAlias(done) => usb::saved(app, *done),
        DevicesMsg::UsbChanged(done) => {
            if let Err(problem) = done {
                app.problem(problem);
            }
            usb::read(app);
        }
    }
}

fn choose_on_close(app: &mut App, machine: &Machine, index: usize) {
    let Some(&action) = guesthouse_app_core::pause::OnClose::ALL.get(index) else { return };
    let mut next = app
        .areas
        .devices
        .facts
        .as_ref()
        .filter(|f| f.machine == machine.id)
        .map(|f| f.pause)
        .unwrap_or_else(|| guesthouse_app_core::pause::read_settings(&app.context, machine));
    next.on_close = action;
    save_pause_settings(app, machine, next);
}

fn save_pause_settings(app: &mut App, machine: &Machine, next: guesthouse_app_core::pause::PauseSettings) {
    if let Some(facts) = app.areas.devices.facts.as_mut().filter(|f| f.machine == machine.id) {
        facts.pause = next;
    }
    let machine = machine.clone();
    app.jobs.spawn(format!("pause settings {}", machine.id), move |context| {
        let saved =
            guesthouse_app_core::pause::write_settings(context, &machine, &next).map_err(|failure| failure.0);
        Message::Done(saved)
    });
}
