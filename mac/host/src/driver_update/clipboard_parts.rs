// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The clipboard's two parts in an installed Windows machine: virtio-win's serial driver, which the
//! clipboard's port needs, and the helper that talks over it. A new install puts both in at its
//! first logon; a machine installed before that has the port (`launch::has_clipboard_port`) and
//! neither. They go in the way a driver update does, as two more entries on the stick's list
//! (`carrier`), each with its own script (`scripts`) and its own result line:
//!
//! ```text
//! guesthouse: virtio-serial ok 0.1.302          in the store, and the port's device runs it
//! guesthouse: virtio-serial later 0.1.302       in the store; the device takes it at the next start
//! guesthouse: virtio-serial failed 0xnostore
//! guesthouse: clipboard-helper ok ready-v8      in Program Files, named in the Run key, port open
//! guesthouse: clipboard-helper ok sign-in-v8    the same, but whoever is signed in must sign in again
//! guesthouse: clipboard-helper failed exit-1
//! guesthouse: clipboard-helper failed 0xportclosed-v8  in, but the port is shut to a person's rights
//! guesthouse: clipboard-helper failed 0xoldpolicy-v8  in, but an old port policy may still be there
//! ```
//!
//! **When they go.** A machine that has not reported a part as in gets it carried along with any
//! driver request (after the driver's entry, so they never hold it up), and can ask for both alone
//! (`Action::Clipboard`). What the guest says is kept per part (`Record`), so a part reported in is
//! not sent again. A part whose files cannot be had is left out, never the driver: the serial
//! driver's three files are fetched and checked against their pins exactly as the install does
//! (`virtio_win`), and the helper's two are in the app.

mod scripts;

pub use scripts::{helper_script, serial_script};

use super::carrier::{CLIPBOARD_HELPER, Entry, VIRTIO_SERIAL};
use super::offer::{self, Action, Facts, Offer};
use super::report::{is_code, our_lines};
use super::request::{Pending, Stage};
use super::windows_task::ONE_TIME_COMMAND;
use crate::install::fetch::Transport;
use crate::install::plan::Guest;
use crate::install::virtio_win::VirtioDriver;
use crate::install::windows::{clipboard_helper_files, osmose_helper};
use crate::store::MACHINE_FILE;
use guesthouse_update_check::is_version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// The words after an entry's result line.
const OK: &str = "ok";
const LATER: &str = "later";
const READY: &str = "ready";
const SIGN_IN: &str = "sign-in";
/// The code of a helper that is in, with its port shut to a person's rights as it went in. The
/// guest's agent opens the port again at every start, so this need not hold after one.
const PORT_CLOSED: &str = "0xportclosed";
/// The code of a helper that is in, when Windows did not let its installer look at or undo the port
/// policy older installs set for the whole class. Not a closed port.
const OLD_POLICY: &str = "0xoldpolicy";

/// The helper's versions, which come in pairs: without the optional Osmose executable (development
/// builds), and with it, which also confirms its sign-in task and managed copy. `helper_script`
/// says them. Raise both when the helper changes and machines that have it must get the new one.
///
/// v7/v8 bypass .NET FileStream's ERROR_BROKEN_PIPE swallowing via raw overlapped Win32 I/O.
const HELPER_WITHOUT_OSMOSE: u8 = 7;
const HELPER_WITH_OSMOSE: u8 = 8;

/// What the guest last said of each part, in the machine's folder.
const RECORD_FILE: &str = "clipboard-parts.json";

/// One of the clipboard's parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Part {
    VirtioSerial,
    ClipboardHelper,
}

impl Part {
    /// Both, in the order they go on the list.
    pub const ALL: [Part; 2] = [Part::VirtioSerial, Part::ClipboardHelper];

    pub fn entry(self) -> Entry {
        match self {
            Part::VirtioSerial => VIRTIO_SERIAL,
            Part::ClipboardHelper => CLIPBOARD_HELPER,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Part::VirtioSerial => "Serial port driver",
            Part::ClipboardHelper => "Clipboard helper",
        }
    }

    /// The entry's script, as it goes on the stick.
    pub fn script(self) -> String {
        match self {
            Part::VirtioSerial => serial_script(),
            Part::ClipboardHelper => helper_script(),
        }
    }
}

/// What one part's entry said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// The serial driver of this virtio-win version is in, and the port's device runs it.
    SerialIn {
        version: String,
    },
    /// The serial driver is in the store, and the device takes it at the next start.
    SerialLater {
        version: String,
    },
    /// The legacy port policy was removed. Windows must recreate its devices.
    RestartPorts,
    /// The helper is in; `sign_in` when whoever is signed in must sign in again for it to start.
    HelperIn {
        sign_in: bool,
        version: u8,
    },
    /// The helper is in, but its port was shut to a person's rights as it went in. Entries from
    /// before this did not say which version they put in.
    PortClosed {
        version: Option<u8>,
    },
    /// The helper is in, but the old class-wide port policy could not be looked at or undone.
    OldPolicy {
        version: u8,
    },
    Failed {
        code: String,
    },
}

impl Said {
    /// Whether the start-time task counts it as done, and so whether a request can end on it.
    pub fn is_final(&self) -> bool {
        !matches!(self, Said::SerialLater { .. } | Said::RestartPorts)
    }
}

/// The last thing each part's entry said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Heard {
    pub serial: Option<Said>,
    pub helper: Option<Said>,
}

impl Heard {
    pub fn of(&self, part: Part) -> Option<&Said> {
        match part {
            Part::VirtioSerial => self.serial.as_ref(),
            Part::ClipboardHelper => self.helper.as_ref(),
        }
    }
}

/// Reads a helper version as the entries write it. The first entries wrote none, which is version 1.
fn helper_version(text: &str) -> Option<u8> {
    (2..=HELPER_WITH_OSMOSE).find(|version| version.to_string() == text)
}

/// Reads the word after the helper's `ok`: `ready-v8`, `sign-in-v8`, or either without a version.
fn helper_in(word: &str) -> Option<Said> {
    let (sign_in, rest) = match word.strip_prefix(SIGN_IN) {
        Some(rest) => (true, rest),
        None => (false, word.strip_prefix(READY)?),
    };
    let version = if rest.is_empty() { 1 } else { helper_version(rest.strip_prefix("-v")?)? };
    Some(Said::HelperIn { sign_in, version })
}

/// The version in `0xportclosed-v8` or `0xoldpolicy-v8`, `code` being the part before it.
fn version_after(code: &str, said: &str) -> Option<u8> {
    helper_version(said.strip_prefix(code)?.strip_prefix("-v")?)
}

/// Reads what the parts' entries said. Only whole lines of the shapes above are taken; the last
/// one of each part counts.
pub fn parse(text: &str) -> Heard {
    let mut heard = Heard::default();
    let serial = format!("{} ", VIRTIO_SERIAL.result_line());
    let helper = format!("{} ", CLIPBOARD_HELPER.result_line());
    for line in our_lines(text) {
        if let Some(rest) = line.strip_prefix(&serial) {
            let said = match rest.split(' ').collect::<Vec<_>>().as_slice() {
                [OK, version] if is_version(version) => Said::SerialIn { version: (*version).into() },
                [LATER, version] if is_version(version) => Said::SerialLater { version: (*version).into() },
                ["failed", code] if is_code(code) => Said::Failed { code: (*code).into() },
                _ => continue,
            };
            heard.serial = Some(said);
        } else if let Some(rest) = line.strip_prefix(&helper) {
            let said = match rest.split(' ').collect::<Vec<_>>().as_slice() {
                ["restart", "ports"] => Said::RestartPorts,
                [OK, word] => match helper_in(word) {
                    Some(said) => said,
                    None => continue,
                },
                ["failed", PORT_CLOSED] => Said::PortClosed { version: None },
                ["failed", code] if is_code(code) => {
                    if let Some(version) = version_after(PORT_CLOSED, code) {
                        Said::PortClosed { version: Some(version) }
                    } else if let Some(version) = version_after(OLD_POLICY, code) {
                        Said::OldPolicy { version }
                    } else {
                        Said::Failed { code: (*code).into() }
                    }
                }
                _ => continue,
            };
            heard.helper = Some(said);
        }
    }
    heard
}

/// What the guest has said of the parts, kept as the driver's version is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The virtio-win version whose serial driver the guest said is in and running.
    pub serial: Option<String>,
    /// The guest said the helper is in.
    pub helper: bool,
    /// The version the guest said is in; 0 while it has not said one. Only what the guest says is
    /// kept here, never what this app would put in: `wanted` compares the two.
    #[serde(default)]
    pub helper_version: u8,
    /// Each part's last failure, until it goes in.
    pub serial_failed: Option<String>,
    pub helper_failed: Option<String>,
    /// The serial driver is in the store and the device takes it at the next start.
    pub serial_next_start: bool,
    /// The helper went in while someone was signed in, during the start that is still running.
    pub sign_in: bool,
}

impl Record {
    pub fn has(&self, part: Part) -> bool {
        match part {
            Part::VirtioSerial => self.serial.is_some(),
            Part::ClipboardHelper => self.helper,
        }
    }
}

pub fn record(machine: &Path) -> Record {
    fs::read_to_string(machine.join(RECORD_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save(machine: &Path, record: &Record) {
    if let Ok(text) = serde_json::to_string_pretty(record) {
        let _ = fs::write(machine.join(RECORD_FILE), text);
    }
}

/// Keeps what the parts' entries said. Reading the same report again changes nothing.
pub fn keep_heard(machine: &Path, heard: &Heard) {
    if heard == &Heard::default() {
        return;
    }
    let before = record(machine);
    let mut now = before.clone();
    match &heard.serial {
        Some(Said::SerialIn { version }) => {
            now.serial = Some(version.clone());
            now.serial_failed = None;
            now.serial_next_start = false;
        }
        Some(Said::SerialLater { .. }) => now.serial_next_start = true,
        Some(Said::Failed { code }) => now.serial_failed = Some(code.clone()),
        _ => {}
    }
    match &heard.helper {
        Some(Said::HelperIn { sign_in, version }) => {
            now.helper_version = *version;
            now.helper = true;
            now.helper_failed = None;
            now.sign_in = *sign_in;
        }
        Some(Said::PortClosed { version }) => {
            // It has replaced the one before, so that one's version does not hold any more.
            now.helper_version = version.unwrap_or(0);
            now.helper_failed = Some(PORT_CLOSED.into());
        }
        Some(Said::OldPolicy { version }) => {
            now.helper_version = *version;
            now.helper = true;
            now.helper_failed = Some(OLD_POLICY.into());
        }
        Some(Said::Failed { code }) => now.helper_failed = Some(code.clone()),
        _ => {}
    }
    if now != before {
        save(machine, &now);
    }
}

/// Forgets that someone must sign in again: once the machine has been off (or, at an install,
/// restarted by its first logon) everyone signs in afresh and the helper starts.
pub fn forget_sign_in(machine: &Path) {
    let mut now = record(machine);
    if now.sign_in {
        now.sign_in = false;
        save(machine, &now);
    }
}

/// Whether the machine has the clipboard's port: its file names the kind the app gives one.
fn has_port(machine: &Path) -> bool {
    let kind = fs::read_to_string(machine.join(MACHINE_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|file| file["kind"].as_str().map(str::to_owned));
    kind.is_some_and(|kind| crate::launch::has_clipboard_port(&kind))
}

/// Whether the helper is in, though its port was shut then.
pub fn is_in_with_port_closed(heard: &Heard) -> bool {
    matches!(&heard.helper, Some(Said::PortClosed { .. }))
}

/// Keeps that a helper whose port was shut has been heard over it since. Its version stays what the
/// guest said of it: an answer on the port does not tell an old helper from a new one, and one
/// taken for new here would never be replaced.
pub fn keep_port_open(machine: &Path) {
    let mut now = record(machine);
    if now.helper_failed.as_deref() == Some(PORT_CLOSED) {
        now.helper_failed = None;
        now.helper = true;
        save(machine, &now);
    }
}

/// The version of the helper this app puts in.
fn newest_helper() -> u8 {
    if osmose_helper().is_some() { HELPER_WITH_OSMOSE } else { HELPER_WITHOUT_OSMOSE }
}

/// The parts a Windows machine with the port has not reported as in, in the order they go.
pub fn wanted(machine: &Path, guest: Option<Guest>) -> Vec<Part> {
    if guest != Some(Guest::Windows) || !has_port(machine) {
        return Vec::new();
    }
    let record = record(machine);
    let required = newest_helper();
    let old_agent = crate::guest_channel::reported_helper(machine)
        .is_some_and(|version| version < crate::guest_channel::WINDOWS_HELPER_VERSION);
    Part::ALL
        .into_iter()
        .filter(|part| {
            !record.has(*part)
                || (*part == Part::ClipboardHelper
                    && (record.helper_version < required || old_agent || record.helper_failed.is_some()))
        })
        .collect()
}

/// Why Install Clipboard Support is off, in the words the app shows under it.
pub const GOING_IN: &str = "The clipboard's parts go in with what is waiting for the machine's next start.";
pub const RUNNING: &str = "Shut the machine down first: the clipboard's parts go in at its next start.";

/// The Clipboard section's button, when the machine wants a part. `carried` says the request
/// waiting on the stick, if any, carries the parts.
pub fn offer(facts: &Facts, wanted: &[Part], carried: bool) -> Option<Offer> {
    if wanted.is_empty() || facts.guest != Some(Guest::Windows) {
        return None;
    }
    let off_because = if !facts.install_finished {
        Some(offer::INSTALL_NOT_FINISHED)
    } else if facts.pending && carried {
        Some(GOING_IN)
    } else if facts.pending {
        Some(offer::WAITING)
    } else if facts.running {
        Some(RUNNING)
    } else {
        None
    };
    Some(Offer { action: Action::Clipboard, off_because })
}

/// The parts whose files are in hand, ready to go on a stick.
#[derive(Debug, Default)]
pub struct Ready {
    pub parts: Vec<Part>,
    /// The serial driver's files, each checked against its pin.
    serial_files: Vec<PathBuf>,
    /// Why a wanted part was left out.
    pub left_out: Option<String>,
}

/// Gets the files of each part in `wanted`: the serial driver's fetched and checked against their
/// pins (`serial` is `virtio_win::SERIAL`, a stand-in in the tests). A part that cannot be had is
/// left out and said why; the others go on.
pub fn gather(
    wanted: &[Part],
    serial: &VirtioDriver,
    transport: &mut dyn Transport,
    downloads: &Path,
) -> Ready {
    let mut ready = Ready::default();
    for &part in wanted {
        if part == Part::VirtioSerial {
            // Checked again as they are kept, so a file changed since the fetch is not sent.
            let files = serial.fetch(transport, downloads).map_err(|e| e.message).and_then(|_| {
                serial.kept_files(downloads).ok_or_else(|| "its files do not match their pins".to_owned())
            });
            match files {
                Ok(files) => ready.serial_files = files,
                Err(why) => {
                    ready.left_out = Some(format!("The serial port driver could not be downloaded: {why}"));
                    continue;
                }
            }
        }
        ready.parts.push(part);
    }
    ready
}

/// Writes the parts' scripts and the helper's files into `staging` and gives every file the parts
/// need on the stick, the serial driver's kept files among them.
pub fn stick_files(ready: &Ready, staging: &Path) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(staging).map_err(|e| format!("Cannot make {}: {e}", staging.display()))?;
    let mut written: Vec<(&str, String)> = Vec::new();
    let mut files = Vec::new();
    for &part in &ready.parts {
        written.push((part.entry().file, part.script()));
        match part {
            Part::VirtioSerial => files.extend(ready.serial_files.iter().cloned()),
            Part::ClipboardHelper => {
                use crate::guest_channel::scripts::{
                    WIN_AGENT_FILE, WIN_AGENT_SCRIPT, WIN_INSTALL_FILE, WIN_INSTALL_SCRIPT,
                };
                written.push((WIN_AGENT_FILE, WIN_AGENT_SCRIPT.to_owned()));
                written.push((WIN_INSTALL_FILE, WIN_INSTALL_SCRIPT.to_owned()));
                files.extend(osmose_helper());
                written.extend(clipboard_helper_files().map(|(name, text)| (name, text.to_owned())))
            }
        }
    }
    for (name, text) in written {
        let path = staging.join(name);
        fs::write(&path, text).map_err(|e| format!("Cannot write {name}: {e}"))?;
        files.push(path);
    }
    Ok(files)
}

/// Whether a request for the parts alone has its last word from each part it carried.
pub fn all_final(pending: &Pending, heard: &Heard) -> bool {
    pending.parts.iter().all(|part| heard.of(*part).is_some_and(Said::is_final))
}

/// What the Clipboard section shows, as JSON, or null for a machine with nothing to show: each
/// part and whether it is in, the button and why it is off, a request on its way, sentences, and
/// the one-time command a machine installed before the start-time task needs.
pub fn status(
    machine: &Path,
    facts: &Facts,
    stage: Option<(&Stage, &Pending)>,
    needs_command: bool,
) -> Value {
    if facts.guest != Some(Guest::Windows) || !has_port(machine) {
        return Value::Null;
    }
    if !facts.running {
        forget_sign_in(machine);
    }
    let record = record(machine);
    let wanted = wanted(machine, facts.guest);
    let carried = stage.is_some_and(|(_, pending)| pending.parts.iter().any(|part| wanted.contains(part)));
    let alone = stage.filter(|(_, pending)| pending.action == Action::Clipboard);
    let waiting_alone = alone.is_some_and(|(stage, _)| *stage == Stage::Waiting);
    let mut said: Vec<String> = Vec::new();
    if waiting_alone && needs_command {
        said.push(words::RUN_COMMAND_NOW.into());
    } else if waiting_alone {
        said.push(words::waiting(facts.running));
    } else if carried && alone.is_none() {
        said.push(words::WITH_DRIVER.into());
    }
    if record.serial_next_start && record.serial.is_none() {
        said.push(words::SERIAL_NEXT_START.into());
    }
    if let (Some(code), None) = (&record.serial_failed, &record.serial) {
        said.push(words::failed(Part::VirtioSerial, code));
    }
    if let (Some(code), true) = (&record.helper_failed, wanted.contains(&Part::ClipboardHelper)) {
        said.push(words::failed(Part::ClipboardHelper, code));
    }
    if record.sign_in && facts.running {
        said.push(words::SIGN_IN_AGAIN.into());
    }
    if said.is_empty() && !wanted.is_empty() {
        said.push(if record.helper && wanted.contains(&Part::ClipboardHelper) {
            "Install Clipboard Support to update the Windows session helpers, including Osmose when bundled."
                .into()
        } else {
            words::MISSING.into()
        });
    }
    let parts: Vec<Value> = Part::ALL
        .into_iter()
        .map(|part| json!({"part": part.entry().name, "title": part.title(), "installed": record.has(part)}))
        .collect();
    let offer = offer(facts, &wanted, carried).map(|o| {
        json!({"action": o.action.name(), "title": o.action.title(), "enabled": o.off_because.is_none(),
               "reason": o.off_because})
    });
    json!({
        "parts": parts,
        "offer": offer,
        "pending": carried,
        "take_back": alone.is_some(),
        "message": (!said.is_empty()).then(|| said.join(" ")),
        "command": (waiting_alone && needs_command).then_some(ONE_TIME_COMMAND),
    })
}

/// The Clipboard section's sentences, here so the tests hold them.
pub mod words {
    use super::Part;

    pub const MISSING: &str = "This machine does not have the clipboard's serial port driver and helper yet. \
        Install Clipboard Support puts them in at its next start; any driver update takes them along too.";
    pub const WITH_DRIVER: &str = "The clipboard's parts go in with the driver at the machine's next start.";
    pub const RUN_COMMAND_NOW: &str = "This machine was installed before updates were possible. Start it, \
        open PowerShell in Windows with Run as Administrator, and run this once. It puts the clipboard's \
        parts in now; later updates go in by themselves at a start.";
    pub const SERIAL_NEXT_START: &str =
        "The serial port driver is in and takes over at the machine's next start.";
    pub const SIGN_IN_AGAIN: &str = "The clipboard helper went in while you were signed in to Windows: sign out and in again to start it.";

    pub fn waiting(running: bool) -> String {
        // A request is only made while the machine is off, so a running one started with the stick.
        if running {
            "The clipboard's parts are going in during this start.".into()
        } else {
            "The clipboard's parts go in at the machine's next start.".into()
        }
    }

    pub const PORT_CLOSED: &str = "The clipboard helper is in, but Windows keeps its port closed to the person signed in, so nothing is copied to or from the Mac. Restart Windows. If that does not help, update the Windows tools.";

    pub const OLD_POLICY: &str = "The clipboard helper is in, but Windows did not let its installer check for an old setting that opened too many of the machine's ports. Update the Windows tools to try again.";

    pub fn failed(part: Part, code: &str) -> String {
        if part == Part::ClipboardHelper && code == super::PORT_CLOSED {
            return PORT_CLOSED.into();
        }
        if part == Part::ClipboardHelper && code == super::OLD_POLICY {
            return OLD_POLICY.into();
        }
        format!("The {} did not go in ({code}).", part.title().to_lowercase())
    }
}

#[cfg(test)]
mod tests;
