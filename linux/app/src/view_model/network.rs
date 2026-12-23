//! What the Network area shows for one machine (network, forwards, Remote Desktop and SSH, Remote View pairing, MCP, token, sharing), from what the app knows of it. Its actions
//! are `actions/network.rs`; the window's side is `shared/ui/src/areas/network.rs`.
//!
//! As GTK: an Ubuntu machine's network is fixed, so it has no Network, Port Forwards, Sharing or
//! Advanced network groups; Remote Access, Remote View and the token are Windows machines'. What the
//! host says (`actions/network/facts.rs`) comes a moment after the page first shows.

mod remote;

use crate::actions::network::{NetworkState, facts};
use crate::app::{App, Entry};
use guesthouse_app_core::card_share::words::{card_note, machine_line, whole_line};
use guesthouse_app_core::machine::{Kind, Machine};
use guesthouse_app_core::network::{self, DEFAULT_MAC, Mode, Protocol};
use guesthouse_app_core::network_settings::forward_problem_below;
use guesthouse_app_core::remote_access::Service;
use guesthouse_app_core::tasks::State;
use guesthouse_ui::areas::network::{
    AddForwardVm, BridgeHelpVm, BridgeVm, CardShareVm, ChoiceVm, EntryVm, ForwardsVm, McpVm,
    NetworkAdvancedVm, NetworkArea, NetworkField, NetworkVm, PasstVm, RemoteAccessVm, ServiceVm, SharingVm,
    TokenVm,
};

const VM_MUST_BE_OFF: &str = "The VM must be off to change these.";
const ANY_INTERFACE: &str = "Any";
const FORWARD_HELP: &str = "A program on this PC connects to the host port, and reaches the guest port.";
const NOT_CHOSEN: &str = "Windows keeps what it has";

pub fn fill(app: &App, entry: &Entry, area: &mut NetworkArea) {
    let machine = &entry.machine;
    let state = &app.areas.network;
    let facts = state.facts.get(&machine.id).filter(|facts| facts.fits(machine));
    // Changes wait for the VM to be off, with nothing going on.
    let off = entry.status.state == State::Off && !entry.status.busy;
    let windows = machine.kind == Kind::Windows;
    let fixed = machine.kind == Kind::Linux;
    area.token = facts.filter(|facts| facts.token_missing).map(|_| TokenVm {});
    if !fixed {
        area.network = Some(network_vm(state, entry, facts, off));
        area.forwards = Some(forwards_vm(state, machine, off));
        area.advanced = Some(advanced_vm(state, machine, facts, off));
    }
    area.sharing = Some(sharing_vm(machine, facts, entry.status.state == State::Off, off));
    // On a drive, neither is put in the PC's own Windows.
    if windows && !machine.starts_from_drive() {
        area.remote_access = facts.map(remote_access_vm);
        area.remote_view = remote::fill(state, entry, facts);
    }
    area.mcp = Some(McpVm { allowed: machine.allow_mcp });
    area.card_share = (!state.cards.is_empty()).then(|| {
        state
            .cards
            .iter()
            .map(|card| CardShareVm {
                name: card.name.clone(),
                note: card_note(card).map(str::to_owned),
                rows: std::iter::once(("Whole card".to_owned(), whole_line(&card.whole)))
                    .chain(card.machines.iter().map(|machine| (machine.name.clone(), machine_line(machine))))
                    .collect(),
            })
            .collect()
    });
}

fn typed(state: &NetworkState, machine: &Machine, field: NetworkField) -> Option<String> {
    state.typed.get(&(machine.id.clone(), field)).cloned()
}

fn entry_vm(state: &NetworkState, machine: &Machine, field: NetworkField, saved: &str) -> EntryVm {
    EntryVm {
        value: typed(state, machine, field).unwrap_or_else(|| saved.to_owned()),
        saved: saved.to_owned(),
    }
}

fn network_vm(state: &NetworkState, entry: &Entry, facts: Option<&facts::Facts>, off: bool) -> NetworkVm {
    let machine = &entry.machine;
    // Until the host has said, passt is taken to be there, as it is wherever Guesthouse is set up.
    let installed = facts.is_none_or(|facts| facts.passt);
    let long = network::describe(machine.network_mode, machine.passt, installed, &machine.only_through);
    let short =
        long.split_once(". ").map_or(long.as_str(), |(first, _)| first).trim_end_matches('.').to_owned();
    let note = (!off).then(|| {
        let running = network::in_use_text(facts.and_then(|facts| facts.in_use));
        format!("{VM_MUST_BE_OFF} {running}").trim().to_owned()
    });
    let nat = machine.network_mode == Mode::Nat;
    let held = !machine.only_through.is_empty();
    let through = nat.then(|| {
        let names = facts::through_names(facts, &machine.only_through);
        let chosen = names.iter().position(|name| *name == machine.only_through).map_or(0, |at| at + 1);
        ChoiceVm { names: std::iter::once(ANY_INTERFACE.to_owned()).chain(names).collect(), chosen }
    });
    let bridge = (machine.network_mode == Mode::Bridged).then(|| {
        let problems = facts.map(|facts| facts.bridge_problems.clone()).unwrap_or_default();
        let status =
            if problems.is_empty() { format!("{} is ready.", machine.bridge) } else { problems.join(" ") };
        BridgeVm {
            name: entry_vm(state, machine, NetworkField::Bridge, &machine.bridge),
            status,
            help: facts.filter(|_| !problems.is_empty()).map(|facts| BridgeHelpVm {
                open: state.bridge_help_open,
                body: facts.bridge_advice.clone(),
                commands: facts.bridge_commands.clone(),
            }),
        }
    });
    NetworkVm {
        large_mtu: None,
        modes: Mode::ALL.iter().map(|mode| mode.name().to_owned()).collect(),
        mode: Mode::ALL.iter().position(|mode| *mode == machine.network_mode).unwrap_or(0),
        mode_short: short,
        // What follows the first sentence, which the row's line already says.
        mode_long: long.split_once(". ").map(|(_, rest)| rest.trim().to_owned()).unwrap_or_default(),
        note: note.filter(|text| !text.is_empty()),
        can_edit: off,
        through,
        dns: (nat && held).then(|| entry_vm(state, machine, NetworkField::Dns, &machine.dns)),
        bridge,
    }
}

fn forwards_vm(state: &NetworkState, machine: &Machine, off: bool) -> ForwardsVm {
    let rows = machine
        .forwards
        .iter()
        .map(|item| (item.text(), format!("127.0.0.1:{} reaches guest port {}", item.host, item.guest)))
        .collect();
    let adding = state.adding.as_ref().filter(|(id, _)| *id == machine.id).map(|(_, protocol)| {
        let host = typed(state, machine, NetworkField::ForwardHost).unwrap_or_default();
        let guest = typed(state, machine, NetworkField::ForwardGuest).unwrap_or_default();
        let beside = state.facts.get(&machine.id).and_then(|facts| facts.beside.as_ref());
        let (message, can_add) = forward_check(machine, *protocol, &host, &guest, beside);
        AddForwardVm {
            protocols: Protocol::ALL.iter().map(|protocol| protocol.name().to_owned()).collect(),
            protocol: Protocol::ALL.iter().position(|found| found == protocol).unwrap_or(0),
            host,
            guest,
            message,
            can_add,
        }
    });
    ForwardsVm { rows, can_edit: off, adding }
}

/// What the Add row says of what is typed, as GTK's dialog says it as it's typed, and whether Add
/// works: a port below the lowest a user may take, one a VM reserves, or one another running
/// machine forwards, once those are read (`beside`, on a job); Add checks again.
fn forward_check(
    machine: &Machine,
    protocol: Protocol,
    host: &str,
    guest: &str,
    beside: Option<&(Vec<Machine>, u16)>,
) -> (String, bool) {
    let filled = !host.trim().is_empty() && !guest.trim().is_empty();
    let (Some(host_port), Some(guest_port)) = (network::read_port(host), network::read_port(guest)) else {
        let problem = format!("Ports must be whole numbers from 1 to {}.", network::MOST_PORT);
        return (if filled { problem } else { FORWARD_HELP.to_owned() }, false);
    };
    let item = network::Forward::new(protocol, host_port, guest_port);
    if machine.forwards.iter().any(|old| (old.protocol, old.host) == (item.protocol, item.host)) {
        return (format!("{} on the host is already forwarded.", item.port_text()), false);
    }
    if let Some(problem) =
        beside.and_then(|(others, lowest)| forward_problem_below(machine, &item, others, *lowest))
    {
        return (problem, false);
    }
    (FORWARD_HELP.to_owned(), true)
}

fn remote_access_vm(facts: &facts::Facts) -> RemoteAccessVm {
    let no_openssh = facts.ssh_problem.as_deref();
    let rows = Service::ALL
        .iter()
        .map(|service| {
            let chosen = facts.access.get(*service);
            let note = match (service, no_openssh, chosen) {
                (Service::Ssh, Some(problem), choice) if choice != Some(true) => problem.to_owned(),
                (_, _, None) => NOT_CHOSEN.to_owned(),
                _ => format!("On guest port {}", service.port()),
            };
            ServiceVm {
                name: service.name().to_owned(),
                note,
                on: chosen == Some(true),
                // A machine with SSH can always lose it, and one without can't get it from this build.
                can_toggle: *service != Service::Ssh || no_openssh.is_none() || chosen == Some(true),
            }
        })
        .collect();
    RemoteAccessVm { rows }
}

/// Where the guest finds the shared folder, as GTK's `settings/sharing.rs` says it.
fn place(machine: &Machine, address: Option<&str>) -> String {
    if machine.kind == Kind::Windows {
        return "as a drive, from its next start, for files up to 4 GiB".to_owned();
    }
    let Some(address) = address else {
        return "at an address of its own, shown here once the machine is made".to_owned();
    };
    if machine.macos() {
        format!("in Finder, with Go, Connect to Server and {address}")
    } else {
        format!("at {address}, through a WebDAV client")
    }
}

fn sharing_vm(machine: &Machine, facts: Option<&facts::Facts>, stopped: bool, off: bool) -> SharingVm {
    let windows = machine.kind == Kind::Windows;
    let has_clipboard = !machine.android() && !machine.macos();
    let has_folder_ui = machine.kind != Kind::Linux;
    let share = &machine.share;
    let shown = if share.is_empty() { "None" } else { share.as_str() };
    SharingVm {
        clipboard: has_clipboard.then_some(machine.clipboard),
        drag_files: windows.then_some(!machine.file_drop_off),
        folder: if !has_folder_ui {
            String::new()
        } else if stopped {
            shown.to_owned()
        } else {
            format!("{shown}. The VM must be off to change this.")
        },
        folder_place: place(machine, facts.and_then(|facts| facts.share_address.as_deref())),
        has_folder: has_folder_ui && !share.is_empty(),
        read_only: machine.share_read_only,
        can_edit: off,
        virtiofs: None,
    }
}

fn advanced_vm(
    state: &NetworkState,
    machine: &Machine,
    facts: Option<&facts::Facts>,
    off: bool,
) -> NetworkAdvancedVm {
    let installed = facts.is_none_or(|facts| facts.passt);
    let held = !machine.only_through.is_empty();
    let passt = (machine.network_mode == Mode::Nat).then(|| PasstVm {
        on: machine.passt || held,
        // Held to an interface, a machine always has passt, which nothing else can bind to one.
        can_toggle: off && installed && !held,
        subtitle: if held {
            "Always on while traffic goes only through one interface"
        } else if installed {
            "Needs no root"
        } else {
            "passt is not installed"
        }
        .to_owned(),
    });
    let saved = if machine.mac.is_empty() { DEFAULT_MAC } else { machine.mac.as_str() };
    NetworkAdvancedVm {
        note: (!off).then(|| VM_MUST_BE_OFF.to_owned()),
        passt,
        mac: entry_vm(state, machine, NetworkField::Mac, saved),
        can_edit: off,
    }
}
