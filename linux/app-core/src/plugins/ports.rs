//! A plugin's guest ports on this host. Each is made when the machine starts, so every QEMU the start
//! runs has it and nothing has to add it to a running QEMU, and a port added while the machine runs
//! comes with its next start.
//!
//! - A TCP port is a forward on QEMU's own network from a loopback port QEMU picks, as the agent's
//!   and the helpers' are, so two machines never ask for the same port of this PC. The plugin is told
//!   which port QEMU picked, as QEMU's monitor says, and connects to it itself. Windows' firewall lets
//!   it in from this PC's end of that network and from nothing else (`actions::plugin_firewall`).
//! - A serial port is a port of a virtio-serial device of the plugins' own, beside the agent's, which
//!   QEMU listens for on a socket in the run folder. Guesthouse connects to the socket, checks that
//!   the machine's own QEMU listens on it, and hands the plugin the connection. QEMU takes one
//!   connection to a port at a time: one handed out while another is open is taken once that closes.
//!
//! `guesthouse-vmm` does the same for both, with its net helper's forwards and its own virtio-serial.
//!
//! A start keeps the ports it gave QEMU in the slot's notes, and only those are handed out while the
//! machine runs: a TCP forward is known by its guest port alone, so a plugin turned on while the
//! machine runs that declares another's guest port would otherwise be handed the other's.
//!
//! The plugin never gets the monitor or the run folder, only the port.

use super::machine::{Runnable, runnable};
use crate::context::Context;
use crate::guest_end::GuestEnd;
use crate::machine::Machine;
use crate::monitor::Command;
use crate::own_socket::{self, Full};
use guesthouse_plugins_core::{Capability, GuestPort, PortKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::path::Path;

/// The most serial ports a machine gives its plugins: what one virtio-serial device holds, less the
/// first, which is a console's.
pub const SERIAL_PORTS_MOST: usize = 30;
/// Hex digits of a serial port's hash in its socket's name, which keep the socket's path short.
const HASH_DIGITS: usize = 12;
pub(super) const NEXT_START: &str =
    "The machine was started before the port was added, so it has it from its next start.";
/// In the slot's notes folder: the ports the machine's QEMU was started with.
const STARTED_FILE: &str = "plugin-ports.json";
const NO_ANSWER: &str = "QEMU did not answer about the port. Ask again in a moment.";

/// One guest port a start gives a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPort {
    pub plugin: String,
    pub port: GuestPort,
}

impl PlannedPort {
    /// QEMU's name for a serial port's socket, the same for the plugin's port at every start.
    pub fn chardev(&self) -> String {
        let hash = Sha256::digest(self.port.serial_name(&self.plugin).as_bytes());
        let hex: String = hash.iter().take(HASH_DIGITS / 2).map(|byte| format!("{byte:02x}")).collect();
        format!("plugin-{hex}")
    }

    /// The serial port's socket, in the run folder.
    pub fn socket_file(&self) -> String {
        format!("{}.sock", self.chardev())
    }
}

/// Whether the machine's system can have serial ports for plugins: macOS has no driver for them, and
/// Android's are its own.
pub fn has_serial_ports(machine: &Machine) -> bool {
    !machine.macos() && !machine.android()
}

/// The ports a start gives the plugins the machine runs now.
pub fn planned_ports(context: &Context, machine: &Machine) -> Vec<PlannedPort> {
    plan(&runnable(context, machine))
}

/// Keeps the ports a QEMU about to start in the slot whose notes are in `notes` is given, as
/// [`started_ports`] reads them while it runs.
pub fn keep_started_ports(notes: &Path, ports: &[PlannedPort]) -> crate::failure::Result<()> {
    crate::settings::write_json(&notes.join(STARTED_FILE), &ports.to_vec())
}

/// The ports the machine's QEMU in the slot was started with, or none when its start didn't say.
pub(super) fn started_ports(notes: &Path) -> Vec<PlannedPort> {
    let text = std::fs::read_to_string(notes.join(STARTED_FILE)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// Each port of each plugin granted `guest-port`, in the order of their ids. A TCP port in the guest
/// that a plugin before it has is left out, as are serial ports past the most.
pub(super) fn plan<'a>(runs: impl IntoIterator<Item = &'a Runnable>) -> Vec<PlannedPort> {
    let mut by_id: Vec<&Runnable> = runs.into_iter().collect();
    by_id.sort_by(|one, other| one.entry.manifest.id.cmp(&other.entry.manifest.id));
    let mut planned = Vec::new();
    let mut tcp_taken = BTreeSet::new();
    let mut serial = 0;
    for run in by_id.into_iter().filter(|run| run.granted.contains(&Capability::GuestPort)) {
        let id = &run.entry.manifest.id;
        for port in &run.entry.manifest.guest_ports {
            let fits = match (port.kind, port.guest) {
                (PortKind::Tcp, Some(number)) => tcp_taken.insert(number),
                (PortKind::Tcp, None) => false,
                (PortKind::Serial, _) => {
                    serial += 1;
                    serial <= SERIAL_PORTS_MOST
                }
            };
            if fits {
                planned.push(PlannedPort { plugin: id.clone(), port: port.clone() });
            }
        }
    }
    planned
}

/// A rule Windows' firewall keeps for a plugin's TCP port, which lets this PC's end of QEMU's network
/// reach it and nothing else. Its name is the plugin's id and the port's, after Guesthouse's own words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FirewallRule {
    pub name: String,
    pub port: u16,
}

/// The rules for the TCP ports a start gives the machine's plugins, each that the plugin's Windows
/// payload names in its `firewall`.
pub fn firewall_rules(context: &Context, machine: &Machine) -> Vec<FirewallRule> {
    let runs = runnable(context, machine);
    let rule = |planned: &PlannedPort| {
        let guest = planned.port.guest?;
        let run = runs.iter().find(|run| run.entry.manifest.id == planned.plugin)?;
        let windows = run.entry.manifest.guest.windows.as_ref()?;
        let named = windows.firewall.contains(&planned.port.name);
        named.then(|| FirewallRule { name: format!("{}.{}", planned.plugin, planned.port.name), port: guest })
    };
    plan(&runs).iter().filter_map(rule).collect()
}

/// Why a plugin's port isn't among those `plan` gives, in words for the plugin.
pub(super) fn left_out(planned: &[PlannedPort], plugin: &str, port: &GuestPort) -> String {
    let holder =
        planned.iter().find(|other| other.port.kind == PortKind::Tcp && other.port.guest == port.guest);
    match (port.guest, holder) {
        (Some(number), Some(holder)) => {
            format!("TCP port {number} in the guest is the plugin {}'s on this machine.", holder.plugin)
        }
        _ => format!(
            "The machine's plugins have {SERIAL_PORTS_MOST} serial ports, the most it has, so {plugin}'s {} is \
             left out.",
            port.name
        ),
    }
}

/// The port on this PC's loopback that QEMU forwards to the guest's TCP port.
pub(super) fn loopback_port(context: &Context, machine: &Machine, guest: u16) -> Result<u16, String> {
    match GuestEnd::new(context, machine, None, guest).forwarded_from() {
        Ok(Some(port)) => Ok(port),
        Ok(None) => Err(NEXT_START.to_owned()),
        Err(_) => Err(NO_ANSWER.to_owned()),
    }
}

/// A connection to the serial port's socket, once the machine's own QEMU is known to listen on it.
pub(super) fn open_serial(
    context: &Context,
    machine: &Machine,
    planned: &PlannedPort,
) -> Result<OwnedFd, String> {
    if !has_serial_ports(machine) {
        return Err("A macOS or Android machine has no serial ports for plugins.".to_owned());
    }
    let end = GuestEnd::new(context, machine, None, 0);
    let (qemu, answer) = end.ask_qemu(&Command::bare("query-chardev")).map_err(|_| NO_ANSWER.to_owned())?;
    let label = planned.chardev();
    let devices = answer["return"].as_array().map(Vec::as_slice).unwrap_or_default();
    if !devices.iter().any(|device| device["label"] == label.as_str()) {
        return Err(NEXT_START.to_owned());
    }
    let socket = end.run_folder().join(planned.socket_file());
    let (stream, listener) = own_socket::connect(&socket, Full::Wait)
        .map_err(|error| format!("The port's socket refused: {error}."))?;
    if listener != qemu {
        return Err("The port's socket is not the machine's QEMU's.".to_owned());
    }
    Ok(OwnedFd::from(stream))
}

#[cfg(test)]
#[path = "ports_tests.rs"]
mod tests;
