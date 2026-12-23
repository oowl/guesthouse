//! Guesthouse's own tools in a Windows guest, kept at this app's version. The app sends them with
//! `guest-tools.ps1`, which puts them in place and says how it went, and then waits for the agent that is
//! to answer from now on, as all that a start does next goes through it. A guest that can't take them
//! keeps the ones it has, and the start goes on and says so.

use super::Task;
use super::desktop::{in_data, in_program};
use super::guest_upload::{put_big_file, quoted};
use crate::agent::guest_script;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::text::base64_encode;
use crate::updates::VERSION;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

/// Guesthouse's program in the guest: the agent, the service that runs it and the session's helper.
pub(super) const PROGRAM: &str = "guesthouse-guest.exe";
/// What each start sends. `guest/windows-tools` has the same list in `setup.ps1` and `payload.sh`.
pub(super) const FILES: [&str; 6] =
    [PROGRAM, "session.ps1", "helper-link.ps1", "console.ps1", "handover.ps1", "uninstall.ps1"];
/// Guesthouse Tools' setup, which goes on the install disc.
pub(super) const TOOLS_SETUP: &str = "guesthouse-tools-setup.exe";
/// What a start says when `Task::tools_behind` is set.
pub(super) const NOT_UPDATED: &str = "Guesthouse's tools in Windows could not be brought up to date. Until \
     they are, sharing the clipboard and files, app windows, fitting the window's size and setting up the \
     display may not work. The log says why, and the next start tries again.";

const SCRIPT: &str = "guest-tools.ps1";
/// The guest's window and tray icon. It's big, so it's sent only to a guest that has another one.
const WINDOW_APP: &str = "guesthouse-guest-app.exe";
/// What the window app is called in the guest's data folder until the script puts it in place.
const WINDOW_APP_SENT: &str = "guesthouse-guest-app.exe.sent";
const SET_MODE: &str = "setmode.ps1";
const TAKE_OVER: &str = "take-over-display.ps1";
/// The take-over script's place in the guest's program folder.
const TAKE_OVER_IN_GUEST: &str = r"idd\take-over-display.ps1";

const SEND_SECONDS: u64 = 120;
const QUESTION_SECONDS: u64 = 5;
const BETWEEN_QUESTIONS: Duration = Duration::from_secs(1);
/// The service can wait a minute before it starts its agent again, and Windows may be busy.
const NEW_AGENT_LIMIT: Duration = Duration::from_secs(150);
/// As long as all of `handover.ps1` can take: 3 s before it begins, two waits of 90 s for an agent, and a
/// minute for the services' stops and starts.
const HANDOVER_LIMIT: Duration = Duration::from_secs(3 + 2 * 90 + 60);
/// After this many hand-overs the tools are sent once more, and one after that is not followed.
const MOST_HANDOVERS: usize = 2;
/// The agent keeps one PowerShell, so another process means another agent.
const AGENT_SCRIPT: &str = "$PID";
/// What [`handover_script`] says while the hand-over's task is there.
const HANDOVER_RUNS: &str = "handover running";
const MOST_LOGGED_CHARS: usize = 400;

/// What a start says to a guest with tools of the later version `has`.
pub fn newer_tools_note(has: &str) -> String {
    format!(
        "Windows has Guesthouse Tools {has}, which are later than this Guesthouse, {VERSION}, so they were left \
         as they are. Update Guesthouse on this computer to {has} or later."
    )
}

/// How it went for the guest.
enum Outcome {
    /// It has this app's tools, and an agent that answers.
    Current,
    /// It has tools of this later version, and keeps them.
    Newer(String),
    /// It keeps the tools it had, though it was to get these.
    Behind,
    /// This PC has no tools to send, so the guest was asked nothing.
    NothingToSend,
}

/// Brings the guest's tools to this app's version, and says whether it has them now and an agent that
/// answers. How it went is noted on the task and in the log.
pub(super) fn keep_guest_tools(task: &mut Task) -> bool {
    let outcome = bring_tools(task);
    task.tools_behind = matches!(outcome, Outcome::Behind);
    task.tools_newer = match &outcome {
        Outcome::Newer(has) => Some(has.clone()),
        _ => None,
    };
    matches!(outcome, Outcome::Current)
}

fn bring_tools(task: &Task) -> Outcome {
    let mut handovers = 0;
    loop {
        // Read before the guest is asked anything, and again after a hand-over, as the app may have
        // been updated meanwhile.
        let tools = match Tools::read(task.context) {
            Ok(tools) => tools,
            Err(why) => {
                log(task, &format!("nothing was sent: {why}"));
                return if handovers == 0 { Outcome::NothingToSend } else { Outcome::Behind };
            }
        };
        match send(task, &tools) {
            Answer::Good => return Outcome::Current,
            Answer::NewAgent(old) => {
                let came = old.is_none_or(|old| new_agent_answers(task, old));
                return if came { Outcome::Current } else { Outcome::Behind };
            }
            Answer::Newer(has) => {
                log(
                    task,
                    &format!("the guest has {has}'s, later than {VERSION}'s, so they stay as they are"),
                );
                return Outcome::Newer(has);
            }
            Answer::Failed => return Outcome::Behind,
            Answer::HandingOver if handovers == MOST_HANDOVERS => {
                log(task, &format!("still handing over after {handovers} hand-overs, so it is left at that"));
                return Outcome::Behind;
            }
            // What waited for the new service is done when the tools are sent again.
            Answer::HandingOver if handed_over(task) => handovers += 1,
            Answer::HandingOver => return Outcome::Behind,
        }
    }
}

fn log(task: &Task, text: &str) {
    let line: String = one_line(text).chars().take(MOST_LOGGED_CHARS).collect();
    // The start goes on without its line in the log.
    let _ = write_log(task.context, &format!("{}: guest tools: {line}", task.machine.id));
}

/// The text with single spaces for all white space, as the agent wraps a long line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What `guest-tools.ps1` said.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Good,
    /// The agent, in the process of this number if it gave one, ends itself for a new one.
    NewAgent(Option<u32>),
    /// A task in Windows hands the agent over to the service, or to a new program.
    HandingOver,
    Newer(String),
    Failed,
}

impl Answer {
    /// Reads an answer that is on one line. Notes may come after its first words, and the number of the
    /// agent's process is at its end.
    fn read(line: &str) -> Self {
        let (before, agent) = match line.rsplit_once("(agent ") {
            Some((before, end)) => {
                (before, end.split(')').next().and_then(|number| number.trim().parse().ok()))
            }
            None => (line, None),
        };
        if let Some(has) = before.strip_prefix("tools newer ") {
            return Self::Newer(has.trim().to_owned());
        }
        let begins = |words: &[&str]| words.iter().any(|word| line.starts_with(word));
        if begins(&["tools installed", "tools current"]) {
            Self::Good
        } else if begins(&["agent updated"]) {
            Self::NewAgent(agent)
        } else if begins(&["handing over", "handover running"]) {
            Self::HandingOver
        } else {
            Self::Failed
        }
    }
}

/// This app's tools, as read from this PC.
struct Tools {
    files: Vec<(&'static str, Vec<u8>)>,
    /// Scripts the guest takes only where it has a copy, by their place in its program folder.
    refresh: Vec<(&'static str, Vec<u8>)>,
    script: String,
}

impl Tools {
    fn read(context: &Context) -> Result<Self> {
        let folder = context.paths.guest_files();
        let mut files = Vec::new();
        for name in FILES {
            files.push((
                name,
                fs::read(folder.join(name)).map_err(|error| Failure(format!("{name}: {error}")))?,
            ));
        }
        let script = guest_script(context, SCRIPT).map_err(|error| Failure(format!("{SCRIPT}: {error}")))?;
        let from_program = [
            (SET_MODE, folder.join(SET_MODE)),
            (TAKE_OVER_IN_GUEST, context.paths.display_driver().join(TAKE_OVER)),
        ];
        let refresh = from_program.into_iter().filter_map(|(name, path)| Some((name, fs::read(path).ok()?)));
        Ok(Self { files, refresh: refresh.collect(), script })
    }

    /// The whole request. `window_app` is where the guest has the window app it was sent, if it was.
    fn request(&self, window_app: Option<&str>) -> String {
        let mut text = format!("$files = {}", table(&self.files));
        if let Some(sent) = window_app {
            // Not in the table, so a file that something in Windows took away costs only the window app.
            text += &format!(
                "try {{ $files[{}] = [IO.File]::ReadAllBytes({sent}) }} catch {{ }}\n\
                 Remove-Item -LiteralPath {sent} -Force -ErrorAction SilentlyContinue\n",
                quoted(WINDOW_APP),
                sent = quoted(sent)
            );
        }
        text += &format!("$refresh = {}$version = {}\n", table(&self.refresh), quoted(VERSION));
        text + &self.script
    }
}

/// A PowerShell hash table of names and bytes, and a line end.
fn table(files: &[(&str, Vec<u8>)]) -> String {
    let rows = files.iter().map(|(name, bytes)| {
        format!("{} = [Convert]::FromBase64String('{}')\n", quoted(name), base64_encode(bytes))
    });
    format!("@{{\n{}}}\n", rows.collect::<String>())
}

fn send(task: &Task, tools: &Tools) -> Answer {
    let window_app = send_window_app(task);
    let request = super::on_drive::told(&task.machine, tools.request(window_app.as_deref()));
    let said = one_line(&task.ask_guest(&request, SEND_SECONDS));
    log(task, if said.is_empty() { "the agent did not answer" } else { &said });
    Answer::read(&said)
}

/// Copies the window app to a guest that has another or none, and says where it is there now. None if
/// this PC has none, the guest has this one, or it didn't get there, and then the guest keeps what it has.
fn send_window_app(task: &Task) -> Option<String> {
    let local = task.context.paths.guest_files().join(WINDOW_APP);
    let hash = match hash_of(&local) {
        Ok(hash) => hash,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => {
            log(task, &format!("{WINDOW_APP} was left out: {error}"));
            return None;
        }
    };
    let ask = format!(
        "(Get-FileHash -LiteralPath {} -Algorithm SHA256 -ErrorAction SilentlyContinue).Hash",
        quoted(&in_program(WINDOW_APP))
    );
    if task.ask_guest(&ask, QUESTION_SECONDS).trim().eq_ignore_ascii_case(&hash) {
        return None;
    }
    let sent = in_data(WINDOW_APP_SENT);
    let why = match put_big_file(task, &local, &sent) {
        Ok(true) => return Some(sent),
        Ok(false) => "it did not get to the guest whole".to_owned(),
        Err(failure) => failure.0,
    };
    log(task, &format!("{WINDOW_APP} was left out: {why}"));
    None
}

fn hash_of(file: &Path) -> std::io::Result<String> {
    Ok(Sha256::digest(fs::read(file)?).iter().map(|byte| format!("{byte:02X}")).collect())
}

/// Asks the guest `script` once a second until `settled` makes something of the answer, or `limit` is up.
fn ask_until<T>(
    task: &Task,
    script: &str,
    limit: Duration,
    settled: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let end = task.now() + limit;
    loop {
        let found = settled(&one_line(&task.ask_guest(script, QUESTION_SECONDS)));
        if found.is_some() || task.now() >= end {
            return found;
        }
        task.sleep(BETWEEN_QUESTIONS);
    }
}

/// Waits until an agent other than the one in the process `old` answers.
fn new_agent_answers(task: &Task, old: u32) -> bool {
    let is_new = |said: &str| said.parse::<u32>().ok().filter(|now| *now != old);
    let came = ask_until(task, AGENT_SCRIPT, NEW_AGENT_LIMIT, is_new).is_some();
    if !came {
        log(task, &format!("no new agent answered within {} s", NEW_AGENT_LIMIT.as_secs()));
    }
    came
}

/// Says [`HANDOVER_RUNS`] while the hand-over's task is there, which takes itself away at its end, and
/// after that the last line of its log.
fn handover_script() -> String {
    format!(
        "if (Get-ScheduledTask -TaskName 'guesthouse-handover' -ErrorAction SilentlyContinue) {{ '{HANDOVER_RUNS}' }} \
         else {{ Get-Content -LiteralPath {} -Tail 1 -ErrorAction SilentlyContinue }}",
        quoted(&in_data("handover.log"))
    )
}

/// Waits for the hand-over's end, and says whether the new agent has it.
fn handed_over(task: &Task) -> bool {
    // No answer is an agent on its way out or in.
    let ended = |said: &str| (!said.is_empty() && said != HANDOVER_RUNS).then(|| said.to_owned());
    let Some(last) = ask_until(task, &handover_script(), HANDOVER_LIMIT, ended) else {
        log(task, &format!("the hand-over did not end within {} s", HANDOVER_LIMIT.as_secs()));
        return false;
    };
    // The line from before the task began is last if the task wrote none of its own.
    if last.ends_with(" handing over") {
        log(task, &format!("the hand-over ended without a word: {last}"));
        return false;
    }
    log(task, &format!("the hand-over ended: {last}"));
    last.ends_with(" handed over")
}

#[cfg(test)]
#[path = "guest_tools_tests.rs"]
mod tests;
