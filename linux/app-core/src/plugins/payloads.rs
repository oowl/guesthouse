//! A plugin's Windows payload on this host: which payloads a machine's plugins want in its guest, the
//! words Guesthouse's own install script there is given (`guest/windows/plugin-payload.ps1`), and what
//! comes of its answer. At each start, once the desktop is up and before the plugins' program starts,
//! the script is asked twice: first which payloads the guest lacks as they are, then, once their files
//! are in, a piece at a time as any big file goes to the guest, to install them and take out every one
//! the machine's plugins don't want any more. A payload is only ever data to the script, which checks
//! each file's SHA-256 itself. A plugin that waits for the user to say yes again, as one whose files
//! changed, keeps the payload the guest has until they do. A plugin turned off or taken off while the
//! machine runs comes out of the guest at once ([`take_out_now`]); one the guest didn't take out, at
//! the next start, for which `plugins.json` keeps its id.
//!
//! Each start gives every payload the guest has a new key. The guest keeps it where only SYSTEM,
//! administrators and the plugin's service may read it, and this host in the slot's plugins folder,
//! which only this user may open, for the plugin's program to be given in its hello. It goes with that
//! folder when the machine stops.

use super::FOLDER;
use super::machine::agreed_as_is;
use super::shelf::listing;
use crate::actions::guest_upload::put_big_file_with;
use crate::agent::guest_script;
use crate::context::{Context, make_private_folder};
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::Machine;
use crate::processes::running_machine;
use crate::random::random_hex;
use crate::slots;
use crate::text::base64_encode;
use guesthouse_basics::text::shown_short;
use guesthouse_daemon::slot::Slot;
use guesthouse_plugins_core::{
    Account, Agreed, Capability, GUEST_FOLDER, MachinePlugins, Windows, payload_file,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const SCRIPT: &str = "plugin-payload.ps1";
/// The longest one installer may run, as the script has it.
pub const INSTALLER_SECONDS: u64 = 300;
/// What the script takes for itself: the folders' rules, and taking plugins out.
const SCRIPT_SECONDS: u64 = 120;
/// What installing one payload takes besides its installers: its service stopped and Windows letting
/// go of it, its programs ended, its files copied, its service started, and its session program
/// started by Guesthouse's helper in the session at the console, which may first have to start there.
const INSTALL_SECONDS: u64 = 120;
const KEY_EXTENSION: &str = "key";
/// The most of a line the guest says that goes into what the user is told.
const SAID_LONGEST: usize = 200;
const NO_ANSWER: &str =
    "Windows did not answer about the plugins' programs, so it is asked again at the next start.";

/// A payload the machine's plugins want in its guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPayload {
    pub id: String,
    pub name: String,
    pub folder: PathBuf,
    pub windows: Windows,
    /// The user agreed to the plugin as it is now, so its payload may be installed. One that waits for
    /// them to say yes again keeps the payload the guest has, and its files, until they do.
    pub agreed: bool,
}

/// Each plugin the machine has on and was granted `guest-install` for, with a Windows payload.
pub fn planned_payloads(context: &Context, machine: &Machine) -> Vec<PlannedPayload> {
    if machine.kind != crate::machine::Kind::Windows {
        return Vec::new();
    }
    let record = MachinePlugins::read(&machine.folder(context));
    let listing = listing(context);
    let agreed: BTreeSet<String> = agreed_as_is(context, machine)
        .into_iter()
        .filter(|run| run.granted.contains(&Capability::GuestInstall))
        .map(|run| run.entry.manifest.id)
        .collect();
    let install = Capability::GuestInstall.word();
    let granted = |kept: &Agreed| kept.enabled && kept.granted.iter().any(|word| word == install);
    let planned = |(id, _): (&String, &Agreed)| {
        let entry = listing.find(id)?;
        Some(PlannedPayload {
            id: id.clone(),
            name: entry.manifest.name.clone(),
            folder: entry.folder.clone(),
            windows: entry.manifest.guest.windows.clone()?,
            agreed: agreed.contains(id),
        })
    };
    record.plugins.iter().filter(|(_, kept)| granted(kept)).filter_map(planned).collect()
}

/// Contact the guest only for current or previous Windows provisioning grants.
pub fn touches_guest(record: &MachinePlugins) -> bool {
    !record.remove_from_guest.is_empty() || record.plugins.values().any(Agreed::had_payload)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Step {
    Ready,
    Apply,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Asked<'a> {
    step: Step,
    payloads: Vec<Given<'a>>,
    sent: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Given<'a> {
    id: &'a str,
    name: &'a str,
    digest: String,
    account: Account,
    service: Option<&'a str>,
    session: Option<&'a str>,
    run_once: Vec<GivenOnce<'a>>,
    files: Vec<GivenFile<'a>>,
    key: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GivenOnce<'a> {
    program: &'a str,
    args: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GivenFile<'a> {
    path: &'a str,
    sha256: &'a str,
}

fn given<'a>(payload: &'a PlannedPayload, key: Option<&'a String>) -> Given<'a> {
    let windows = &payload.windows;
    Given {
        id: &payload.id,
        name: &payload.name,
        digest: windows.digest(),
        account: windows.account(),
        service: windows.service.as_deref(),
        session: windows.session.as_deref(),
        run_once: windows
            .run_once
            .iter()
            .map(|once| GivenOnce { program: &once.program, args: &once.args })
            .collect(),
        files: windows.sha256.iter().map(|(path, sha256)| GivenFile { path, sha256 }).collect(),
        key: key.map(String::as_str),
    }
}

/// The script, with what it is given as data above it.
fn payload_script(
    context: &Context,
    step: Step,
    payloads: &[PlannedPayload],
    sent: &[String],
    keys: &BTreeMap<String, String>,
) -> Result<String> {
    let payloads = payloads.iter().map(|payload| given(payload, keys.get(&payload.id))).collect();
    let asked =
        serde_json::to_string(&Asked { step, payloads, sent }).map_err(|error| Failure(error.to_string()))?;
    Ok(format!("$payloads = '{}'\n{}", base64_encode(asked.as_bytes()), guest_script(context, SCRIPT)?))
}

/// One line of what the script says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    Send(String),
    Ready,
    /// Installed, kept as it was, or kept older as its files didn't come: the guest has a payload.
    Has(String),
    Removed(String),
    Restart {
        id: String,
        program: String,
    },
    /// Installed, with a service that didn't start, which Windows tries again by itself.
    Stopped {
        id: String,
        why: String,
    },
    Failed {
        id: String,
        why: String,
    },
    Applied,
}

fn read_answer(said: &str) -> Vec<Said> {
    let line = |line: &str| {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("FAILED ") {
            let (id, why) = rest.split_once(": ").unwrap_or((rest, ""));
            return Some(Said::Failed { id: id.to_owned(), why: why.to_owned() });
        }
        if let Some(rest) = line.strip_prefix("STOPPED ") {
            let (id, why) = rest.split_once(": ").unwrap_or((rest, ""));
            return Some(Said::Stopped { id: id.to_owned(), why: why.to_owned() });
        }
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        Some(match (word, rest) {
            ("ready", "") => Said::Ready,
            ("applied", "") => Said::Applied,
            ("send", id) => Said::Send(id.to_owned()),
            ("installed" | "kept" | "behind", id) => Said::Has(id.to_owned()),
            ("removed", id) => Said::Removed(id.to_owned()),
            ("restart", rest) => {
                let (id, program) = rest.split_once(' ')?;
                Said::Restart { id: id.to_owned(), program: program.to_owned() }
            }
            _ => return None,
        })
    };
    said.lines().filter_map(line).collect()
}

/// Where a file of a payload goes in the guest before the script takes it: its plugin's folder of
/// files on their way in, which the ready step made, and which only SYSTEM and administrators may write.
fn guest_incoming(id: &str, file: &str) -> String {
    format!(r"C:\ProgramData\{GUEST_FOLDER}\{id}\incoming\{}", file.replace('/', "\\"))
}

/// Where the plugin's key for this start is, in a slot's notes folder.
pub fn key_file(notes: &Path, id: &str) -> PathBuf {
    notes.join(FOLDER).join(format!("{id}.{KEY_EXTENSION}"))
}

/// The plugin's key for this start, which its hello carries, if the guest has its payload.
pub fn read_key(notes: &Path, id: &str) -> Option<String> {
    let key = fs::read_to_string(key_file(notes, id)).ok()?;
    let key = key.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

fn write_key(notes: &Path, id: &str, key: &str) -> std::io::Result<()> {
    make_private_folder(&notes.join(FOLDER))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(key_file(notes, id))?;
    file.write_all(key.as_bytes())
}

fn clear_keys(notes: &Path) {
    let Ok(found) = fs::read_dir(notes.join(FOLDER)) else { return };
    for entry in found.flatten() {
        if entry.path().extension().is_some_and(|extension| extension == KEY_EXTENSION) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn log(context: &Context, machine: &Machine, text: &str) {
    let _ = write_log(context, &format!("plugins: {}: payloads: {text}", machine.id));
}

/// What the guest said, each line of it in the log too.
fn logged(context: &Context, machine: &Machine, said: String) -> String {
    for line in said.lines().map(str::trim).filter(|line| !line.is_empty()) {
        log(context, machine, &shown_short(line, SAID_LONGEST * 2));
    }
    said
}

/// Puts the payloads in the machine's guest as its plugins want them, through `ask`, which runs a
/// script in the guest and gives what it said, with a new key for each. Says what the user is told.
pub fn keep_payloads(
    context: &Context,
    machine: &Machine,
    notes: &Path,
    ask: &dyn Fn(&str, u64) -> String,
) -> Vec<String> {
    if machine.kind != crate::machine::Kind::Windows
        || !machine.has_gpu()
        || !touches_guest(&MachinePlugins::read(&machine.folder(context)))
    {
        return Vec::new();
    }
    clear_keys(notes);
    let payloads = planned_payloads(context, machine);
    let said = match payload_script(context, Step::Ready, &payloads, &[], &BTreeMap::new()) {
        Ok(script) => read_answer(&logged(context, machine, ask(&script, SCRIPT_SECONDS))),
        Err(failure) => {
            log(context, machine, &failure.0);
            return Vec::new();
        }
    };
    if !said.contains(&Said::Ready) {
        return failures(&payloads, &said).unwrap_or_else(|| vec![NO_ANSWER.to_owned()]);
    }
    let mut told = failures(&payloads, &said).unwrap_or_default();
    let mut sent = Vec::new();
    for payload in payloads.iter().filter(|payload| said.contains(&Said::Send(payload.id.clone()))) {
        if !payload.agreed {
            log(
                context,
                machine,
                &format!("{} waits for a yes, so Windows keeps the one it has", payload.id),
            );
        } else if send_files(context, machine, payload, ask) {
            sent.push(payload.id.clone());
        } else {
            told.push(format!(
                "{}'s program did not reach Windows, so the next start sends it again.",
                payload.name
            ));
        }
    }
    let keys: BTreeMap<String, String> =
        payloads.iter().map(|payload| (payload.id.clone(), random_hex::<32>())).collect();
    told.extend(apply(context, machine, notes, &payloads, &sent, &keys, ask));
    told
}

fn send_files(
    context: &Context,
    machine: &Machine,
    payload: &PlannedPayload,
    ask: &dyn Fn(&str, u64) -> String,
) -> bool {
    for file in payload.windows.sha256.keys() {
        let local = payload_file(&payload.folder, file);
        match put_big_file_with(ask, &local, &guest_incoming(&payload.id, file)) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(failure) => {
                log(context, machine, &format!("{} {file}: {}", payload.id, failure.0));
                return false;
            }
        }
    }
    true
}

/// The apply step, and what comes of its answer: the keys of the payloads the guest has, kept for
/// their hellos, the machine's ids still to take out dropped once the guest took out all it had to,
/// and a sentence for each thing the user is told. It waits for each payload it installs, and for
/// each of that payload's installers.
fn apply(
    context: &Context,
    machine: &Machine,
    notes: &Path,
    payloads: &[PlannedPayload],
    sent: &[String],
    keys: &BTreeMap<String, String>,
    ask: &dyn Fn(&str, u64) -> String,
) -> Vec<String> {
    let installing: u64 = payloads
        .iter()
        .filter(|payload| sent.contains(&payload.id))
        .map(|payload| INSTALL_SECONDS + INSTALLER_SECONDS * payload.windows.run_once.len() as u64)
        .sum();
    let said = match payload_script(context, Step::Apply, payloads, sent, keys) {
        Ok(script) => read_answer(&logged(context, machine, ask(&script, SCRIPT_SECONDS + installing))),
        Err(failure) => {
            log(context, machine, &failure.0);
            return Vec::new();
        }
    };
    if !said.contains(&Said::Applied) {
        return failures(payloads, &said).unwrap_or_else(|| vec![NO_ANSWER.to_owned()]);
    }
    clear_keys(notes);
    for line in &said {
        if let Said::Has(id) = line
            && let Some(key) = keys.get(id)
            && let Err(error) = write_key(notes, id, key)
        {
            log(context, machine, &format!("{id}'s key: {error}"));
        }
    }
    let planned = |id: &str| payloads.iter().any(|payload| payload.id == id);
    let all_out = !said.iter().any(|line| matches!(line, Said::Failed { id, .. } if !planned(id)));
    let folder = machine.folder(context);
    let mut record = MachinePlugins::read(&folder);
    if all_out && !record.remove_from_guest.is_empty() {
        record.remove_from_guest.clear();
        if let Err(failure) = record.write(&folder) {
            log(context, machine, &failure.0);
        }
    }
    let mut told = failures(payloads, &said).unwrap_or_default();
    for line in &said {
        match line {
            Said::Restart { id, program } => told.push(format!(
                "{} of {} asks for Windows to restart, which is left to you.",
                shown_short(program, SAID_LONGEST),
                name_of(payloads, id)
            )),
            Said::Stopped { id, why } => told.push(format!(
                "{}'s service in Windows did not start ({}). Windows tries it again by itself.",
                name_of(payloads, id),
                shown_short(why, SAID_LONGEST)
            )),
            _ => {}
        }
    }
    told
}

fn name_of(payloads: &[PlannedPayload], id: &str) -> String {
    payloads
        .iter()
        .find(|payload| payload.id == id)
        .map_or_else(|| shown_short(id, SAID_LONGEST), |payload| payload.name.clone())
}

/// A sentence for each failure the guest said, or None when it said none.
fn failures(payloads: &[PlannedPayload], said: &[Said]) -> Option<Vec<String>> {
    let told: Vec<String> = said
        .iter()
        .filter_map(|line| {
            let Said::Failed { id, why } = line else { return None };
            let why = shown_short(why, SAID_LONGEST);
            Some(if payloads.iter().any(|payload| payload.id == *id) {
                format!(
                    "{}'s program could not be installed in Windows ({why}), so the next start tries again.",
                    name_of(payloads, id)
                )
            } else if id == "plugin payloads" {
                format!("The plugins' programs in Windows could not be seen to ({why}). The log says more.")
            } else {
                format!(
                    "{} could not be taken out of Windows ({why}), so the next start tries again.",
                    shown_short(id, SAID_LONGEST)
                )
            })
        })
        .collect();
    (!told.is_empty()).then_some(told)
}

/// Takes out of the guest of the running machine each payload its plugins no longer want, as when one
/// was turned off or taken off: the ones they still want stay as they are, with their keys. What comes
/// of it goes to the log, and a guest that doesn't answer has them taken out at the next start.
pub fn take_out_now(context: &Context, machine: &Machine, id: &str) {
    // A Windows on a drive of this PC was never given one.
    if machine.starts_from_drive() {
        return;
    }
    let has_payload = listing(context).find(id).is_some_and(|entry| entry.manifest.guest.windows.is_some());
    if !has_payload || machine.kind != crate::machine::Kind::Windows || !machine.has_gpu() {
        return;
    }
    if let Some((number, _)) = running_machine(context, machine) {
        take_out(context, machine, slots::number(number));
    }
}

fn take_out(context: &Context, machine: &Machine, slot: Slot) {
    let notes = context.notes_folder(Some(slot));
    let payloads = planned_payloads(context, machine);
    let keys: BTreeMap<String, String> = payloads
        .iter()
        .filter_map(|payload| read_key(&notes, &payload.id).map(|key| (payload.id.clone(), key)))
        .collect();
    let ask = |script: &str, seconds: u64| context.ask_guest(machine, script, seconds, Some(slot));
    for told in apply(context, machine, &notes, &payloads, &[], &keys, &ask) {
        log(context, machine, &told);
    }
}

#[cfg(test)]
#[path = "payloads_tests.rs"]
mod tests;
