//! What the Devices area shows for one machine (USB, hardware, apps (app windows), recipe, jail, lean, Defender, macOS, Android, account, start at login, plugins, remove), from what the app knows of it. Its actions
//! are `actions/devices.rs`; the window's side is `shared/ui/src/areas/devices.rs`.
//!
//! In the GTK app's words; the tabs its cards are on are `shared/ui/src/areas/placement.rs`'s. What
//! only files say comes from the area's facts (`actions/devices/facts.rs`); a row that needs them
//! waits for them.

mod apps;
mod plugins;

use crate::actions::devices::Asked;
use crate::actions::devices::facts::DevicesFacts;
use crate::app::{App, Entry};
use guesthouse_app_core::lean::what_it_does;
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::profile;
use guesthouse_app_core::tasks::{State, Status};
use guesthouse_ui::MachineIcon;
use guesthouse_ui::areas::devices::{
    ButtonVm, CardVm, ChoiceVm, DevicesAction, DevicesArea, DevicesChoice, DevicesRow, DevicesStepper,
    DevicesSwitch, IconPickerVm, NoteVm, QuestionVm, StepperVm, SwitchVm,
};
use std::path::Path;

const VM_MUST_BE_OFF: &str = "The VM must be off to change these.";
const SOUND_NOTE: &str = "Off, the guest's sound card plays nothing, and QEMU gets no way to your audio server or \
                          any other socket of your desktop's.";
const MICROPHONE_NOTE: &str = "Off by default. Gives Windows a microphone mapped to this PC's default \
                               audio input. Requires Sound to be on.";
const VRAM_NOTE: &str = "The most video memory one program in Windows can have. A program that goes past it loses \
                         its GPU device, and others carry on. 0 is no cap.";
const PIN_NOTE: &str = "Keeps the VM on the CPU's best cores for a game: the ones beside its 3D V-Cache, its performance cores, \
     or the cores that share one cache. The other cores are left to this PC. Where every core is alike, \
     this PC keeps the first two and the VM has the rest.";
const PROFILE_NOTE: &str = "Sets the cores, the RAM and Core Pinning below in one go, sized for this PC. \
     Light is for a VM that runs beside your work, Gaming gives it the CPU's best cores and half the memory. \
     Change any of the three by hand and the VM has a profile of its own.";
const START_NOTE: &str =
    "Starts this machine when Guesthouse starts at login. That is turned on in Settings.";
const WINDOWS_ACCOUNT: &str =
    "Windows signs in by itself. The password is for permission prompts, Remote Desktop and SSH.";
const LINUX_ACCOUNT: &str =
    "For a console login if the desktop won't start. The app gets in with its own key.";
const LEAN_SHORT: &str = "Made without Windows' extra apps";
const LEAN_NOTE: &str =
    "Made without the apps Windows adds for every account. Run Again takes out any that came back.";
const JAIL_NOTE: &str = "Only on a PC whose kernel has no Landlock, where QEMU and the daemon then run as you with \
                         nothing around them. Without it, a machine doesn't start there. A guest that broke out \
                         would have your account. The machine's row says so while it runs.";
/// What a disabled Run Again said in the GTK app's tooltip, said over the rows here: each row's own
/// when it is the only one, else one for all.
const NOT_RUNNING: &str = "The machine has to be running for these: they run in the guest.";
const RECIPE_NOT_RUNNING: &str = "The machine has to be running: the steps run in the guest.";
const LEAN_NOT_RUNNING: &str = "The machine has to be running: this runs in the guest.";
const SCAN_NOT_RUNNING: &str = "The machine has to be running: Defender's setting is in the guest.";

pub fn fill(app: &App, entry: &Entry, area: &mut DevicesArea) {
    let (machine, status) = (&entry.machine, &entry.status);
    let state = &app.areas.devices;
    let facts = state.facts.as_ref().filter(|facts| facts.machine == machine.id);
    let asked = state.question.as_ref().filter(|(on, _)| *on == machine.id).map(|(_, asked)| asked);
    area.explained = state.explained.clone();
    area.processor = Some(processor(machine, status, facts));
    area.video_memory = video_memory(machine, status, facts);
    area.sound = sound(machine, status);
    if crate::actions::devices::printers::offered(entry) {
        let panel = state.printers.panel.as_ref().filter(|p| p.machine == machine.id);
        let mut row = note(
            "local-printers",
            "Shared printers",
            panel.map_or("Add or remove a Windows copy. Linux keeps the printer.", |p| p.message.as_str()),
            "Add a CUPS queue already shared over IPPS. Remove only Windows copies added here, even if the printer is offline.",
        );
        row.buttons.push(button(
            if panel.is_some() { "Close" } else { "Manage" },
            DevicesAction::Printers,
            !status.busy && !panel.is_some_and(|p| p.busy),
        ));
        let mut rows = vec![DevicesRow::Note(row)];
        if let Some(panel) = panel {
            for (i, item) in panel.installed.iter().enumerate() {
                let name = item.uri.rsplit('/').next().unwrap_or(&item.uri);
                let mut row = note(&format!("windows-printer-{i}"), name, &item.uri, "");
                row.buttons.push(button(
                    "Remove from Windows",
                    DevicesAction::RemovePrinter {
                        generation: panel.generation,
                        receipt: item.receipt.clone(),
                    },
                    !status.busy && !panel.busy,
                ));
                rows.push(DevicesRow::Note(row));
            }
            for (i, uri) in panel.queues.iter().enumerate() {
                if panel.installed.iter().any(|p| p.uri == *uri) {
                    continue;
                }
                let mut row =
                    note(&format!("local-printer-{i}"), uri.rsplit('/').next().unwrap_or(uri), uri, "");
                row.buttons.push(button(
                    "Add to Windows",
                    DevicesAction::AddPrinter { generation: panel.generation, uri: uri.clone() },
                    !status.busy && !panel.busy,
                ));
                rows.push(DevicesRow::Note(row));
            }
            if let Some(Asked::RemovePrinter(generation, receipt)) = asked
                && panel.generation == *generation
                && !panel.busy
                && !status.busy
                && let Some(item) = panel.installed.iter().find(|p| p.receipt == *receipt)
            {
                let name = item.uri.rsplit('/').next().unwrap_or(&item.uri);
                rows.push(DevicesRow::Question(QuestionVm {
                    id: "remove-printer".into(),
                    title: format!("Remove {name} from Windows?"),
                    body: format!(
                        "This removes the queue for {} from {}. Linux and other machines keep their access.",
                        item.uri, machine.name
                    ),
                    block: None,
                    confirm: Some(("Remove".into(), true)),
                }));
            }
        }
        area.printers = Some(CardVm { title: "Printers".into(), note: String::new(), rows });
    }
    area.startup = Some(startup(machine, facts));
    area.icon = Some(icon_picker(machine));
    area.guest = guest(app, machine, status, facts);
    area.machine = facts.map(|facts| remove(machine, status, facts, asked, state.removing.is_some()));
    area.apps = (machine.kind == Kind::Windows).then(|| apps::apps(machine, &state.apps));
    area.usb = Some(usb(machine, status, &state.usb, asked));
    area.plugins = plugins::card(machine, &state.plugins, asked);
    area.security = Some(CardVm {
        title: "Security".to_owned(),
        note: String::new(),
        rows: vec![switch(
            DevicesSwitch::NoJail,
            "Start Without a Jail",
            "Only on a PC with no Landlock",
            JAIL_NOTE,
            machine.start_without_jail,
            true,
        )],
    });
}

/// Whether the VM is off, with nothing going on.
fn is_off(status: &Status) -> bool {
    status.state == State::Off && !status.busy
}

fn switch(
    key: DevicesSwitch,
    title: &str,
    subtitle: &str,
    info: &str,
    on: bool,
    can_edit: bool,
) -> DevicesRow {
    DevicesRow::Switch(SwitchVm {
        key,
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        info: info.to_owned(),
        on,
        can_edit,
    })
}

fn note(id: &str, title: &str, subtitle: &str, info: &str) -> NoteVm<DevicesAction> {
    NoteVm {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        info: info.to_owned(),
        block: None,
        buttons: Vec::new(),
    }
}

fn button(label: &str, action: DevicesAction, enabled: bool) -> ButtonVm<DevicesAction> {
    ButtonVm { label: label.to_owned(), action, enabled, destructive: false }
}

fn stepper(
    key: DevicesStepper,
    title: &str,
    value: String,
    range: Option<(u32, u32, u32)>,
    off: bool,
) -> StepperVm {
    let (now, least, most) = range.unwrap_or((0, 0, 0));
    StepperVm {
        key,
        title: title.to_owned(),
        subtitle: String::new(),
        info: String::new(),
        value,
        can_less: off && range.is_some() && now > least,
        can_more: off && range.is_some() && now < most,
    }
}

/// Processor and Memory: cores, RAM, then V-Cache pinning.
fn processor(machine: &Machine, status: &Status, facts: Option<&DevicesFacts>) -> CardVm<DevicesRow> {
    let off = is_off(status);
    let manual = off && !machine.entire_cpu();
    let mut cores = stepper(
        DevicesStepper::Cores,
        "Cores",
        machine.cores.to_string(),
        facts.map(|facts| (machine.cores, facts.least_cores, facts.most_cores)),
        manual,
    );
    cores.subtitle = facts.map(|facts| format!("This PC has {}", facts.host_cores)).unwrap_or_default();
    if machine.entire_cpu() {
        cores.subtitle = "Saved count · Restored when full CPU use is off".to_owned();
    }
    let mut ram = stepper(
        DevicesStepper::Ram,
        "RAM",
        if machine.uses_startup_ram() { "Auto".to_owned() } else { machine.ram_label() },
        facts.map(|facts| (machine.ram_gib, facts.least_ram, facts.most_ram)),
        off && !machine.uses_startup_ram(),
    );
    if machine.uses_startup_ram() {
        ram.subtitle = if off {
            format!("Manual setting saved at {} GiB", machine.ram_gib)
        } else {
            facts.and_then(|facts| facts.ram_this_run.clone()).unwrap_or_default()
        };
    } else if let Some(said) = facts.map(|facts| facts.ram_said.as_str()) {
        // The first sentence is the figure, and the reasons behind it go behind the info button.
        match said.split_once(". ") {
            Some((figure, reasons)) => (ram.subtitle, ram.info) = (figure.to_owned(), reasons.to_owned()),
            None => ram.subtitle = said.trim_end_matches('.').to_owned(),
        }
    }
    let vcache = facts.map(|facts| facts.vcache.clone()).unwrap_or_default();
    let said = if machine.entire_cpu() {
        "Saved setting · Pinning is suspended".to_owned()
    } else {
        vcache_said(&vcache, facts.and_then(|facts| facts.one_l3_mib))
    };
    let pin = switch(
        DevicesSwitch::VcachePin,
        "Core Pinning",
        &said,
        PIN_NOTE,
        machine.vcache_pin,
        manual && !vcache.is_empty(),
    );
    let mut rows = vec![DevicesRow::Stepper(cores), DevicesRow::Stepper(ram)];
    if machine.offers_startup_ram() {
        let (subtitle, help) = if machine.offers_live_ram() {
            (
                "Adjusts to demand. Restarting Windows stops this VM.",
                "Start with half on PCs up to 32 GiB, or 16 GiB on larger PCs. Use less if needed. \
                 Windows can borrow more when Linux has room \
                 and drop below its starting size when idle or when Linux needs space. Start the VM \
                 again after a Windows restart. Expansion disables \
                 hibernation for this run. Turn this off to restore the saved amount.",
            )
        } else {
            (
                "Leave room for Linux and other VMs.",
                "Start with half on PCs up to 32 GiB, or 16 GiB on larger PCs. Use less if needed. \
                 The amount stays fixed until shutdown. Turn this off to use the saved manual amount. \
                 Choosing a performance profile sets a new fixed amount.",
            )
        };
        rows.push(switch(
            DevicesSwitch::AutomaticRam,
            "Set RAM automatically",
            subtitle,
            help,
            machine.automatic_ram,
            off,
        ));
    }
    rows.push(pin);
    if !machine.android() {
        let full = machine.entire_cpu();
        let host = facts.map(|f| &f.cpu_placement);
        let label = if full {
            host.filter(|f| f.threads > 0)
                .map(|f| {
                    let shared = format!("{} cores · {} threads · Shared with Linux", f.cores, f.threads);
                    match &f.cap {
                        Some(cap) => format!("{shared} · {cap}"),
                        None => shared,
                    }
                })
                .unwrap_or_else(|| "Shared with Linux · Count threads at startup".to_owned())
        } else {
            "Shared with Linux. The VM has no exclusive cores.".to_owned()
        };
        rows.push(switch(
            DevicesSwitch::EntireCpu,
            "Use the entire CPU",
            &label,
            concat!(
                "Guesthouse counts available threads at startup. Linux can use the same cores. ",
                "Heavy VM workloads can slow the host. Turn off to restore the saved count and pinning."
            ),
            full,
            off,
        ));
        if full {
            let automatic = machine.cpu_placement.automatic;
            let subtitle = if !off {
                host.and_then(|f| f.effective.clone())
                    .unwrap_or_else(|| "Placement unverified · Check the machine log".to_owned())
            } else if automatic && host.is_some_and(|f| f.cache == 0) {
                "No larger cache group detected. Uses standard placement.".to_owned()
            } else if automatic {
                "Prefer 3D V-Cache when the workload fits".to_owned()
            } else {
                "Linux can use every available thread".to_owned()
            };
            rows.push(DevicesRow::Choice(ChoiceVm {
                key: DevicesChoice::CpuPlacement,
                title: "CPU mode".to_owned(),
                subtitle,
                info: concat!(
                    "Automatic prefers 3D V-Cache under light load. ",
                    "High demand or missing samples restore all available threads."
                )
                .to_owned(),
                labels: vec!["Standard".to_owned(), "Automatic".to_owned()],
                chosen: usize::from(automatic),
                can_edit: off || (status.state == State::Running && !status.busy),
            }));
        }
    }
    if let Some(facts) = facts {
        rows.insert(0, DevicesRow::Choice(profiles(machine, &facts.pc, manual)));
    }
    if let Some(facts) = facts {
        use guesthouse_app_core::cpu_scheduling::Scheduling;
        let read = &facts.cpu_scheduling;
        let mode = machine.cpu_scheduling;
        let subtitle = if mode.is_default() {
            "Keep the current Linux scheduling policy"
        } else if off {
            "Applies to virtual CPU threads at the next start"
        } else {
            read.effective.as_deref().unwrap_or("Policy unverified · Check the machine log")
        };
        let mut labels = vec!["Default".to_owned(), "Background".to_owned()];
        if mode == Scheduling::Automatic || read.pressure {
            labels.push("Automatic".to_owned())
        }
        rows.push(DevicesRow::Choice(ChoiceVm {
            key: DevicesChoice::HostScheduling,
            title: "Host Scheduling".to_owned(),
            subtitle: subtitle.to_owned(),
            info: concat!(
                "Background requests SCHED_BATCH for this VM's standard vCPU threads. ",
                "Automatic uses Linux CPU pressure. Default releases the request. ",
                "CPU placement stays the same."
            )
            .to_owned(),
            labels,
            chosen: Scheduling::ALL.iter().position(|m| *m == mode).unwrap_or_default(),
            can_edit: off || (status.state == State::Running && !status.busy),
        }));
    }
    CardVm {
        title: "Processor and Memory".to_owned(),
        note: if off {
            String::new()
        } else {
            "Power off to change the CPU size, RAM or pinning.".to_owned()
        },
        rows,
    }
}

/// The performance profiles: the one whose sizes the machine has is chosen, and none when its cores,
/// memory or pinning were set by hand to something else.
fn profiles(machine: &Machine, pc: &profile::Pc, off: bool) -> ChoiceVm<DevicesChoice> {
    let has = profile::matching(machine, pc);
    let each = |which: profile::Profile| format!("{}: {}", which.name(), profile::sizes(which, pc).said());
    ChoiceVm {
        key: DevicesChoice::Profile,
        title: if machine.entire_cpu() { "Saved Performance Profile" } else { "Performance Profile" }
            .to_owned(),
        subtitle: match has {
            Some(which) => profile::sizes(which, pc).said(),
            None if machine.uses_startup_ram() => "Automatic RAM".to_owned(),
            None => format!("Custom: {}", profile::of(machine).said()),
        },
        info: format!("{PROFILE_NOTE} On this PC: {}.", profile::ALL.map(each).join(". ")),
        labels: profile::ALL.map(|which| which.name().to_owned()).to_vec(),
        chosen: has
            .and_then(|which| profile::ALL.iter().position(|each| *each == which))
            .unwrap_or(usize::MAX),
        can_edit: off,
    }
}

/// The smallest L3 a core has only with V-Cache on it: 96 MiB on every X3D die so far, 32 at most
/// on any other desktop Ryzen's.
const VCACHE_L3_MIB: u64 = 64;

/// What the pinning row says of this CPU: where it pins, or why there is nowhere to. A one-die X3D
/// part has V-Cache on every core, so the guest is on it unpinned, and saying it has none misleads.
fn vcache_said(vcache: &str, one_l3_mib: Option<u64>) -> String {
    match one_l3_mib {
        _ if !vcache.is_empty() => vcache.to_owned(),
        Some(mib) if mib >= VCACHE_L3_MIB => {
            format!("Every core has the same {mib} MiB of L3: nothing to pin to")
        }
        _ => "This CPU has too few cores to keep some for this PC: nothing to pin to".to_owned(),
    }
}

/// Windows' video memory cap, beside the graphics card: only Windows' GPU-PV has one.
fn video_memory(
    machine: &Machine,
    status: &Status,
    facts: Option<&DevicesFacts>,
) -> Option<CardVm<DevicesRow>> {
    if machine.kind != Kind::Windows {
        return None;
    }
    let off = is_off(status);
    let mut vram = stepper(
        DevicesStepper::Vram,
        "Video Memory Cap",
        machine.vram_gib.to_string(),
        facts.map(|facts| (machine.vram_gib, 0, facts.most_vram)),
        off,
    );
    vram.subtitle = "In GiB, 0 for none".to_owned();
    vram.info = VRAM_NOTE.to_owned();
    Some(CardVm {
        title: "Video Memory".to_owned(),
        note: if off { String::new() } else { VM_MUST_BE_OFF.to_owned() },
        rows: vec![DevicesRow::Stepper(vram)],
    })
}

/// Sound: only a GPU machine has ever had it, and macOS and Android guests count as one.
fn sound(machine: &Machine, status: &Status) -> Option<CardVm<DevicesRow>> {
    if !(machine.kind == Kind::Windows || machine.macos() || machine.android()) {
        return None;
    }
    let off = is_off(status);
    let mut rows =
        vec![switch(DevicesSwitch::Sound, "Sound", "Through PipeWire", SOUND_NOTE, machine.sound, off)];
    if machine.kind == Kind::Windows {
        rows.push(switch(
            DevicesSwitch::Microphone,
            "Microphone",
            "Through PipeWire",
            MICROPHONE_NOTE,
            machine.sound && machine.microphone,
            off && machine.sound,
        ));
    }
    Some(CardVm {
        title: "Sound".to_owned(),
        note: if off { String::new() } else { VM_MUST_BE_OFF.to_owned() },
        rows,
    })
}

/// Start With This PC, which can change while the machine runs.
/// The Icon card: the machine's icon now, and its kind's own to go back to.
fn icon_picker(machine: &Machine) -> IconPickerVm {
    let kind = if machine.kind == Kind::Windows { "Windows" } else { machine.kind_name() };
    IconPickerVm {
        current: super::library::icon(machine),
        default: MachineIcon::default_for(super::library::guest_kind(machine)),
        reset_label: format!("Reset to the {kind} Icon"),
    }
}

fn startup(machine: &Machine, facts: Option<&DevicesFacts>) -> CardVm<DevicesRow> {
    use guesthouse_app_core::pause::OnClose;
    let pause = facts.map(|f| f.pause).unwrap_or_default();
    let refusal = facts.and_then(|f| f.pause_refusal.as_deref());
    let sleep_sub = refusal.unwrap_or("Pause when this PC sleeps and continue on wake");
    let chosen = OnClose::ALL.iter().position(|&a| a == pause.on_close).unwrap_or(0);
    CardVm {
        title: "Starting".to_owned(),
        note: String::new(),
        rows: vec![
            switch(
                DevicesSwitch::StartWithPc,
                "Start With This PC",
                "When Guesthouse starts at login",
                START_NOTE,
                machine.start_with_pc,
                true,
            ),
            switch(
                DevicesSwitch::PauseOnSleep,
                "Pause When This PC Sleeps",
                sleep_sub,
                "Holds a systemd-logind delay lock so this machine pauses before suspend and continues on wake.",
                pause.pause_on_sleep,
                refusal.is_none(),
            ),
            DevicesRow::Choice(ChoiceVm {
                key: DevicesChoice::OnClose,
                title: "When Closing".to_owned(),
                subtitle: "What happens when the screen closes or Guesthouse quits".to_owned(),
                info: "Applies when closing this machine's screen window or quitting Guesthouse.".to_owned(),
                labels: OnClose::ALL.iter().map(|a| a.label().to_owned()).collect(),
                chosen,
                can_edit: true,
            }),
        ],
    }
}

/// The Guest card: the account the install made, the recipe, lean Windows, virus scanning.
fn guest(
    app: &App,
    machine: &Machine,
    status: &Status,
    facts: Option<&DevicesFacts>,
) -> Option<CardVm<DevicesRow>> {
    let running = status.state == State::Running && !status.busy;
    let mut rows = Vec::new();
    let account_note = match machine.kind {
        Kind::Windows => Some(WINDOWS_ACCOUNT),
        Kind::Linux => Some(LINUX_ACCOUNT),
        Kind::Plain => None,
    };
    if let Some(info) = account_note {
        let file = machine.password_file(&app.context).display().to_string();
        let said = format!("{}, with its password in {file}", machine.account());
        let mut row = note("account", "Account", &said, info);
        // The GTK app let the path be selected in the row; here it's copied.
        row.buttons.push(button("Copy Path", DevicesAction::Copy(file), true));
        rows.push(DevicesRow::Note(row));
    }
    let mut needs_running: Vec<&str> = Vec::new();
    if let Some(recipe) = facts.and_then(|facts| facts.recipe.as_ref()) {
        let mut row = note("recipe", &recipe.name, &recipe.said, "");
        row.block = Some(recipe.runs.clone());
        row.buttons.push(button("Show", DevicesAction::Explain("recipe".to_owned()), true));
        row.buttons.push(button("Run Again", DevicesAction::RunRecipeAgain, running));
        rows.push(DevicesRow::Note(row));
        needs_running.push(RECIPE_NOT_RUNNING);
    }
    if let Some(done) = facts.and_then(|facts| facts.lean.as_ref()) {
        let mut row = note("lean", "Lean Windows", done.as_deref().unwrap_or(LEAN_SHORT), LEAN_NOTE);
        row.block = Some(what_it_does());
        row.buttons.push(button("Show", DevicesAction::Explain("lean".to_owned()), true));
        row.buttons.push(button("Run Again", DevicesAction::RunLeanAgain, running));
        rows.push(DevicesRow::Note(row));
        needs_running.push(LEAN_NOT_RUNNING);
    }
    if let Some(said) = facts.and_then(|facts| facts.scanning.as_ref()) {
        let mut row = note("scanning", "Virus Scanning", said, "");
        row.buttons.push(button("Scan Them Again", DevicesAction::ScanAgain, running));
        rows.push(DevicesRow::Note(row));
        needs_running.push(SCAN_NOT_RUNNING);
    }
    let note = match needs_running[..] {
        _ if running => String::new(),
        [] => String::new(),
        [only] => only.to_owned(),
        _ => NOT_RUNNING.to_owned(),
    };
    (!rows.is_empty()).then(|| CardVm { title: "Guest".to_owned(), note, rows })
}

/// The Machine card: delete it, or forget an entry whose disk lives elsewhere, asked first.
fn remove(
    machine: &Machine,
    status: &Status,
    facts: &DevicesFacts,
    asked: Option<&Asked>,
    removing: bool,
) -> CardVm<DevicesRow> {
    let off = is_off(status);
    let owned = facts.owns_files;
    let folder = Path::new(&machine.disk).parent().unwrap_or(Path::new("/")).display().to_string();
    let (title, said, label) = if owned {
        ("Delete Machine", "Its disk too".to_owned(), "Delete")
    } else {
        ("Remove From Library", format!("Its disk stays in {folder}"), "Remove")
    };
    let mut row = note("remove", title, &said, "");
    row.buttons.push(ButtonVm {
        label: label.to_owned(),
        action: DevicesAction::Remove,
        enabled: off && !removing && asked.is_none(),
        destructive: true,
    });
    let mut rows = vec![DevicesRow::Note(row)];
    if let Some(Asked::Remove { owned }) = asked {
        let (title, mut body, label) = if *owned {
            (
                format!("Delete {}?", machine.name),
                format!(
                    "This deletes its disk and everything on it, in {}. It cannot be undone.",
                    facts.folders
                ),
                "Delete",
            )
        } else {
            (
                format!("Remove {} From the Library?", machine.name),
                format!("Only the entry goes. The disk stays at {} and is not touched.", machine.disk),
                "Remove",
            )
        };
        if !facts.will_stay.is_empty() {
            body = format!("{body} {}.", facts.will_stay);
        }
        rows.push(DevicesRow::Question(QuestionVm {
            id: "remove-question".to_owned(),
            title,
            body,
            block: None,
            confirm: Some((label.to_owned(), true)),
        }));
    }
    let note = if off { String::new() } else { "Shut the VM down first.".to_owned() };
    CardVm { title: "Machine".to_owned(), note, rows }
}

/// The Devices tab's USB Devices card: what is plugged in, each with Attach or Detach while it runs.
fn usb(
    machine: &Machine,
    status: &Status,
    state: &crate::actions::devices::usb::UsbState,
    asked: Option<&Asked>,
) -> CardVm<DevicesRow> {
    let running = status.state == State::Running;
    let facts = state.facts.as_ref().filter(|facts| facts.machine == machine.id);
    let mut rows: Vec<DevicesRow> = Vec::new();
    let driver = crate::actions::devices::usb::driver::for_editor(machine, status, state);
    for device in facts.map(|facts| facts.devices.as_slice()).unwrap_or_default() {
        let mut notes = vec![format!("{}:{}", device.vendor, device.product)];
        notes.extend(device.functions.iter().map(|f| f.label().to_owned()));
        // The functions say more than the sound role does, so it is left out beside them.
        let functions = !device.functions.is_empty();
        let roles: Vec<&str> =
            device.roles.iter().map(String::as_str).filter(|role| !(functions && *role == "sound")).collect();
        if !roles.is_empty() {
            notes.push(format!("This PC is using it: {}", roles.join(", ")));
        }
        let id = device.qemu_id();
        let inside = facts.is_some_and(|facts| facts.attached.contains(&id));
        let streaming = state.in_use(&id);
        if streaming {
            notes.push("Streaming".to_owned());
        }
        let shared = facts.is_some_and(|facts| facts.shared(&id));
        if shared {
            notes.push("Sharing info".to_string());
        }
        if device.instance.is_some() && state.new_device == device.instance {
            notes.push("Just connected".into());
        }
        let separator = if device.functions.is_empty() { ". " } else { " · " };
        let alias =
            facts.and_then(|f| f.labels.get(&id)).map(|a| a.text.as_str()).filter(|name| !name.is_empty());
        if alias.is_some() {
            notes.push(device.name.clone());
        }
        let editor =
            state.editing.as_ref().filter(|edit| edit.machine == machine.id && &edit.device == device);
        let hint = driver.as_ref().filter(|hint| &hint.device == device);
        let mut help = Vec::new();
        if let Some(hint) = hint {
            notes.push(format!("{} · Attach to use a Windows driver", hint.model));
            if let Some(text) = &hint.setup_instructions {
                notes.push("Setup instructions".into());
                help.push(format!("Setup instructions from {}: {text}", hint.provider));
            }
            if let Some(program) = &hint.driver_installer {
                notes.push("Driver installer included".into());
                help.push(format!(
                    "{} lists {program} in its Windows installation. Review it in Plugins. \
                     It runs during approved setup, even without the device. \
                     Attach does not run it. Check Device Manager for driver status.",
                    hint.provider
                ));
            }
        }
        let mut row = note(
            &format!("usb-{id}"),
            alias.unwrap_or(&device.name),
            &notes.join(separator),
            &help.join("\n"),
        );
        if !inside && device.instance.is_some() {
            let label = if editor.is_some() { "Close" } else { "Read only" };
            row.buttons.push(button(label, DevicesAction::UsbInfo(id.clone()), !state.saving));
        }
        row.buttons.push(if inside {
            button("Detach", DevicesAction::DetachUsb(id), running)
        } else if let Some(hint) = hint {
            button("Attach", DevicesAction::UseWindowsDriver(hint.key()), true)
        } else {
            button(
                "Attach",
                DevicesAction::AttachUsb(id),
                running && editor.is_none() && !shared && !streaming && facts.is_some_and(|f| f.can_attach()),
            )
        });
        rows.push(DevicesRow::Note(row));
        if let Some(edit) = editor
            && let Some(instance) = device.instance
        {
            use guesthouse_app_core::usb::alias::checked_alias;
            use guesthouse_ui::areas::devices::{DevicesField, FieldVm};
            let field = DevicesField::UsbAlias(instance);
            let value = checked_alias(&edit.text);
            let changed = value.as_deref().is_ok_and(|name| name != alias.unwrap_or_default());
            let button_label = if edit.text.trim().is_empty() && alias.is_some() { "Reset" } else { "Save" };
            let scope = if edit.persistent { "Local to this VM" } else { "This connection only" };
            let classes =
                device.interface_classes.iter().map(|n| format!("{n:02x}")).collect::<Vec<_>>().join(", ");
            let classes = if classes.is_empty() { "Unknown" } else { classes.as_str() };
            rows.push(DevicesRow::Field(FieldVm {
                field,
                title: "Alias".into(),
                subtitle: scope.into(),
                info: format!(
                    "USB interface classes {classes}. Clear the alias to restore the device name. \
                     Editing the alias keeps the device on this PC and sends nothing to the VM."
                ),
                value: edit.text.clone(),
                placeholder: "Device name".into(),
                button: button(button_label, DevicesAction::Take(field), changed && !state.saving),
                error: value.err().map(|err| err.0),
            }));
            if facts.is_some_and(|facts| facts.available(device)) {
                use crate::actions::devices::usb::MAX_GROUP;
                for function in device.functions.iter().copied().map(Some).chain([None]) {
                    let label = function.map_or("Device info", |f| f.label());
                    let selected = state.group.iter().find(|m| m.function == function);
                    let here = selected.is_some_and(|m| m.device == *device);
                    let mut choice = note(
                        &format!("usb-role-{instance}-{label}"),
                        label,
                        if here {
                            "In this group"
                        } else if selected.is_some() {
                            "Already chosen on another device"
                        } else {
                            "Local group"
                        },
                        "Group functions from one or more devices. This only selects their details on this PC.",
                    );
                    choice.buttons.push(button(
                        if here { "Remove" } else { "Add" },
                        DevicesAction::UsbGroupMember { id: device.qemu_id(), instance, role: label.into() },
                        here || (selected.is_none() && state.group.len() < MAX_GROUP),
                    ));
                    rows.push(DevicesRow::Note(choice));
                }
            }
        }
    }
    if let Some(facts) = facts.filter(|_| !state.group.is_empty()) {
        let mut group = note(
            "usb-group",
            "Local USB group",
            &facts.summary(&state.group),
            "Selecting a group keeps it local. Stream to VM sends the chosen camera, microphone or gamepad input directly to the VM. Extra gamepad controls use a separate HID report.",
        );
        use guesthouse_app_core::usb::UsbFunction;
        if running && state.stream.is_none() && !status.busy {
            let models = facts.models.filter(|m| Some(m.process) == status.qemu);
            if models.is_some()
                && status.slot.is_some()
                && let Some(plan) = crate::actions::devices::usb::stream::plan(facts, &state.group)
            {
                group.buttons.push(button("Stream to VM", DevicesAction::StreamUsb(plan), true));
            } else if state.group.iter().all(|m| {
                matches!(
                    m.function,
                    Some(UsbFunction::Camera | UsbFunction::Microphone | UsbFunction::Gamepad)
                )
            }) {
                group.info = if models.is_none() || !facts.checked || status.slot.is_none() {
                    "Could not check USB streaming support. Choose Look Again to retry."
                } else {
                    "This VM cannot stream all selected inputs. Your selection stays local."
                }
                .into();
            }
        }
        group.buttons.push(button("Clear", DevicesAction::ClearUsbGroup, true));
        rows.push(DevicesRow::Note(group));
    }
    if let (Some(facts), Some(active)) = (facts, &state.stream) {
        let mut row = note(
            "usb-stream",
            "USB stream",
            &facts.summary(&active.group),
            "Linux keeps the hardware. The VM can use these inputs until you stop, disconnect a device or close this window.",
        );
        row.buttons.push(button("Stop stream", DevicesAction::StopUsbStream, true));
        rows.push(DevicesRow::Note(row));
    }
    if let Some(facts) = facts.filter(|f| running && f.running) {
        for (i, (name, choice, stop)) in facts.choices(&state.group).into_iter().enumerate() {
            let detail = if stop {
                "Sharing USB details. Stop before attaching."
            } else {
                "Share model IDs, classes and roles with this plugin."
            };
            let mut row = note(
                &format!("usb-provider-{i}"),
                &name,
                detail,
                "Includes a stable key for this VM, plugin and profile. No names, serial numbers, audio or video. Stopping cannot erase information already sent.",
            );
            row.buttons.push(button(
                if stop { "Stop sharing" } else { "Share info" },
                DevicesAction::UsbProvider(choice),
                true,
            ));
            rows.push(DevicesRow::Note(row));
        }
    }
    if facts.is_some() && rows.is_empty() {
        rows.push(DevicesRow::Note(note("usb-none", "Nothing is plugged in", "", "")));
    }
    let question = match asked {
        Some(Asked::RootStep { body, commands }) => Some(QuestionVm {
            id: "usb-root".to_owned(),
            title: "One Step Needs Root".to_owned(),
            body: body.clone(),
            block: Some(commands.clone()),
            confirm: None,
        }),
        Some(Asked::WindowsDriver(hint)) if driver.as_ref() == Some(hint.as_ref()) => {
            let dev = &hint.device;
            let use_now = if dev.roles.is_empty() {
                String::new()
            } else {
                format!(" This PC uses it for {}. Unmount any volumes first.", dev.roles.join(", "))
            };
            Some(QuestionVm {
                id: "usb-windows-driver".into(),
                title: format!("Attach {} to Windows?", dev.name),
                body: format!(
                    "{} suggests {} for {}:{}. Windows gets the entire USB device until you detach it. Linux loses access during that time.{} Windows chooses the driver.",
                    hint.provider, hint.model, dev.vendor, dev.product, use_now
                ),
                block: None,
                confirm: Some(("Attach".into(), false)),
            })
        }
        Some(Asked::AttachInUse(device)) => Some(QuestionVm {
            id: "usb-in-use".to_owned(),
            title: format!("Attach {}?", device.name),
            body: format!(
                "This PC is using it: {}. It stops working here until it is detached or the VM stops. If it \
                 is a disk, unmount it first.",
                device.roles.join(", ")
            ),
            block: None,
            confirm: Some(("Attach".to_owned(), false)),
        }),
        _ => None,
    };
    rows.extend(question.map(DevicesRow::Question));
    let note = if running {
        "Attach moves a device to the VM. Streaming keeps it on this PC."
    } else {
        "The VM must be running to attach one"
    };
    CardVm { title: "USB Devices".to_owned(), note: note.to_owned(), rows }
}

#[cfg(test)]
mod tests {
    use super::vcache_said;

    #[test]
    fn the_pinning_row_says_why_there_is_nowhere_to_pin() {
        assert_eq!(
            vcache_said("On the performance cores, CPUs 0-15", None),
            "On the performance cores, CPUs 0-15"
        );
        assert_eq!(vcache_said("", Some(96)), "Every core has the same 96 MiB of L3: nothing to pin to");
        assert_eq!(
            vcache_said("", Some(32)),
            "This CPU has too few cores to keep some for this PC: nothing to pin to"
        );
        assert_eq!(
            vcache_said("", None),
            "This CPU has too few cores to keep some for this PC: nothing to pin to"
        );
    }
}
