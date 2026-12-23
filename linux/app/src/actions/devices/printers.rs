//! Manage Windows copies of existing local CUPS shares through the selected Windows VM's agent.
//! The host never creates a share, starts a listener or forwards its CUPS socket.
use super::{App, DevicesMsg, Message};
use guesthouse_app_core::machine::Kind;
use guesthouse_app_core::network::Mode;
use guesthouse_app_core::printers::{CHANGE_SECONDS, Installed, LIST_SECONDS, find, installed, script};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::random::random_hex;
use guesthouse_app_core::tasks::{State, slot_of, status};

const CHECK_WINDOWS: &str = "Windows did not confirm. Check Printers & scanners before retrying.";

#[derive(Debug, Default)]
pub struct Printers {
    pub panel: Option<Panel>,
    next: u64,
}

#[derive(Debug)]
pub struct Panel {
    pub machine: String,
    pub(super) process: Seen,
    pub generation: u64,
    pub queues: Vec<String>,
    pub installed: Vec<Installed>,
    pub busy: bool,
    pub message: String,
}

#[derive(Debug)]
pub enum Reply {
    List { local: Result<Vec<String>, String>, installed: Vec<Installed> },
    Added(Installed),
    Removed(String),
}

/// A running Windows VM with a network: the guest reaches CUPS over it, so none without. Not one that
/// starts from a drive of this PC, whose Windows would keep the printer when it starts the PC.
pub fn offered(entry: &crate::app::Entry) -> bool {
    entry.machine.kind == Kind::Windows
        && !entry.machine.starts_from_drive()
        && entry.status.state == State::Running
        && entry.machine.network_mode != Mode::None
}

pub fn tick(app: &mut App) {
    if let Some(p) = &app.areas.devices.printers.panel
        && (!app.window.open
            || !app.current().is_some_and(|e| {
                e.machine.id == p.machine
                    && e.status.qemu == Some(p.process)
                    && e.status.state == State::Running
            }))
    {
        app.areas.devices.printers.panel = None;
    }
}

pub fn open(app: &mut App) {
    let Some(entry) = app.current().filter(|e| offered(e) && !e.status.busy) else {
        return;
    };
    let Some(process) = entry.status.qemu else { return };
    let machine = entry.machine.clone();
    let state = &mut app.areas.devices.printers;
    if state.panel.take().is_some() {
        return;
    }
    state.next = state.next.wrapping_add(1);
    let generation = state.next;
    state.panel = Some(Panel {
        machine: machine.id.clone(),
        process,
        generation,
        queues: vec![],
        installed: vec![],
        busy: true,
        message: "Looking for shared printers…".into(),
    });
    app.jobs.spawn("list shared printers", move |context| {
        let local = find();
        let run = status(context, &machine);
        let result = if run.qemu != Some(process) || run.state != State::Running || run.busy {
            Err("The VM changed. Open the list again.".into())
        } else {
            let command = script(None).expect("fixed list command");
            let answer = context.ask_guest(&machine, &command, LIST_SECONDS, slot_of(context, &machine));
            installed(&answer).map(|installed| Reply::List { local, installed }).ok_or_else(|| {
                "Could not check Windows printers. Check the guest agent and print service.".into()
            })
        };
        Message::Devices(DevicesMsg::Printers(generation, result))
    });
}

pub fn add(app: &mut App, generation: u64, uri: String) {
    change(app, generation, Installed { uri, receipt: random_hex::<16>() }, true);
}

pub fn remove(app: &mut App, generation: u64, receipt: &str) {
    let Some(panel) = &app.areas.devices.printers.panel else { return };
    let Some(item) = panel.installed.iter().find(|p| p.receipt == receipt) else { return };
    change(app, generation, item.clone(), false);
}

fn change(app: &mut App, generation: u64, item: Installed, add: bool) {
    let Some(entry) = app.current().filter(|e| offered(e) && !e.status.busy) else {
        return;
    };
    let machine = entry.machine.clone();
    let qemu = entry.status.qemu;
    let Some(panel) = app.areas.devices.printers.panel.as_mut().filter(|p| {
        p.machine == machine.id
            && p.generation == generation
            && Some(p.process) == qemu
            && !p.busy
            && if add {
                p.queues.contains(&item.uri) && !p.installed.iter().any(|q| q.uri == item.uri)
            } else {
                p.installed.contains(&item)
            }
    }) else {
        return;
    };
    let Some(command) = script(Some((&item, add))) else { return };
    panel.busy = true;
    panel.message = if add { "Adding printer to Windows…" } else { "Removing printer from Windows…" }.into();
    let job = if add { "add shared printer" } else { "remove shared printer" };
    app.jobs.spawn(job, move |context| {
        let result = (|| {
            if add && !find()?.contains(&item.uri) {
                return Err("The printer changed. Open the list again.".into());
            }
            let run = status(context, &machine);
            if run.qemu != qemu || run.state != State::Running || run.busy {
                return Err("The VM changed. Open the list again.".into());
            }
            let result = context.ask_guest(&machine, &command, CHANGE_SECONDS, slot_of(context, &machine));
            match result.trim() {
                "added" if add => Ok(Reply::Added(item)),
                "removed" if !add => Ok(Reply::Removed(item.receipt)),
                "changed" => Err("The Windows queue changed. Close and reopen the list.".into()),
                "busy" => Err("Finish pending jobs and stop sharing the printer from Windows before removing it.".into()),
                "unsupported" => {
                    Err("This Windows installation does not support adding IPP printers.".into())
                }
                "failed" if add => Err("Check Printers & scanners before retrying. Verify the server, certificate and permissions.".into()),
                _ => Err(CHECK_WINDOWS.into()),
            }
        })();
        Message::Devices(DevicesMsg::Printers(generation, result))
    });
}

pub fn received(app: &mut App, generation: u64, result: Result<Reply, String>) {
    tick(app);
    let Some(panel) = app.areas.devices.printers.panel.as_mut().filter(|p| p.generation == generation) else {
        return;
    };
    panel.busy = false;
    panel.message = match result {
        Ok(Reply::List { local, installed }) => {
            panel.installed = installed;
            match local {
                Err(message) => message,
                Ok(local) if local.is_empty() && panel.installed.is_empty() => {
                    "No secure CUPS shares found on this PC.".into()
                }
                Ok(local) => {
                    panel.queues = local;
                    "Linux keeps the printer. Manage the Windows copy here.".into()
                }
            }
        }
        Ok(Reply::Added(item)) => {
            panel.installed.push(item);
            "Printer added to Windows. Linux can still print.".into()
        }
        Ok(Reply::Removed(id)) => {
            panel.installed.retain(|p| p.receipt != id);
            "Removed from Windows. The Linux queue is unchanged.".into()
        }
        Err(message) => message,
    };
}
