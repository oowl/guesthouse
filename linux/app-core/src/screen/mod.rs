//! A machine's screen, which is a program of its own, `guesthouse-screen`: one process per machine,
//! started by the app and by nothing else that has to know its toolkit. Everything the app asks of a
//! screen and learns about it is here, with no toolkit in it, so any front end can use it:
//!
//! - [`start`] starts the screen, or brings forward the one that is open: a second start of the same
//!   machine's screen hands over to the first, which comes to the front. [`start_showing`] does the same
//!   and has the screen fill a monitor ([`Showing`]), whether it opens or was open.
//! - [`is_open`] and [`ask_to_close`] go by the screen's mark ([`open_mark`]), a lock the screen holds
//!   for as long as it runs, with its process id in it.
//! - [`thumbnail_file`] is where the screen and the app windows leave a picture of the guest's screen, every 30 s
//!   while it changes, for the library to show.
//! - [`probe_hdr`] asks a screen process whether this desktop shows HDR, and
//!   [`monitors::probe_monitors`] what its monitors are and how fast each refreshes.
//! - [`keys`] are the screen's keys, for a front end to name in its settings.
//!
//! The screen asks the app for what is the app's in the other direction, by starting the app with
//! one of [`app_request`]'s arguments.

pub mod app_request;
pub mod keys;
pub mod monitors;
pub mod open_mark;

pub use open_mark::{ask_to_close, close_screen_for_app_windows, is_open};

use crate::context::Context;
use crate::display::ScreenHdr;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The screen's program, beside the app's.
pub const PROGRAM: &str = "guesthouse-screen";
/// Every screen's application id, whatever its machine: the desktop knows each screen's window by it,
/// finds its name and icon by the launcher entry of that name, and keeps one answer for all of them,
/// as GNOME's to a screen that asks to keep the desktop's shortcuts. A rule can keep glass and effects
/// off a guest's screen, and give it a border of its own, by it.
pub const WINDOW_APP_ID: &str = "io.github.xnixy.Guesthouse.Screen";
/// Where a screen's process answers on the session's bus as the application it is: `WINDOW_APP_ID`
/// as a path.
pub const OBJECT_PATH: &str = "/io/github/xnixy/Guesthouse/Screen";
/// The app windows' arguments (`--app-windows NAME`, `--app NAME PROGRAM`), which the screen's program
/// takes and the app's hands over to it.
pub const FORWARDED: [&str; 2] = ["--app-windows", "--app"];
/// The argument that asks a screen process for its answer about HDR, which it prints and ends.
pub const PROBE_HDR: &str = "--probe-hdr";
/// The variables a desktop hands a program it starts, so the program's window may take the focus.
const ACTIVATION_VARIABLES: [&str; 2] = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"];
/// The screen's arguments after the machine's id that have it fill a monitor: the one it opens on, or
/// the one `--output` names by its connector, such as `DP-1`.
pub const FULLSCREEN: &str = "--fullscreen";
pub const OUTPUT: &str = "--output";
/// The key of the answer in the probe's line.
const HDR_KEY: &str = "screen_hdr";
/// A probe that hasn't answered by then is taken as one that can't tell: it needs only the
/// compositor's first replies.
const PROBE_WAIT: Duration = Duration::from_secs(5);
const PROBE_LOOK: Duration = Duration::from_millis(20);
/// More than any answer is long.
const PROBE_MOST_BYTES: u64 = 4096;
/// An element of an application id may not start with a digit, and a machine's id may.
const MACHINE_ELEMENT_PREFIX: &str = "m_";

/// The name a machine's screen holds on the session's bus while it runs, one of a kind: a second start
/// of the same machine's screen finds it there and hands over. The application id is the same for every
/// screen, so the desktop sees one application; this name is what tells the machines apart. A
/// machine's id is lower-case letters, digits and dashes. D-Bus advises against a dash in a name, so
/// it becomes an underscore, which no id has.
pub fn bus_name(machine_id: &str) -> String {
    let element: String = machine_id.chars().map(|letter| if letter == '-' { '_' } else { letter }).collect();
    format!("{WINDOW_APP_ID}.{MACHINE_ELEMENT_PREFIX}{element}")
}

/// The screen's program, beside this one's.
pub fn program(context: &Context) -> PathBuf {
    context.paths.binary(PROGRAM)
}

/// How a screen is to show the machine, beyond coming to the front: filling a monitor, and which.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Showing {
    pub fullscreen: bool,
    /// The monitor to fill, by its connector's name as the desktop gives it. A screen on a desktop
    /// with no monitor of that name, or on X11, fills the monitor it is on.
    pub output: Option<String>,
}

impl Showing {
    /// The screen's arguments after the machine's id.
    pub fn arguments(&self) -> Vec<String> {
        let mut words = Vec::new();
        if self.fullscreen {
            words.push(FULLSCREEN.to_owned());
        }
        if let Some(output) = &self.output {
            words.extend([OUTPUT.to_owned(), output.clone()]);
        }
        words
    }

    /// From the screen's arguments after the machine's id. A monitor is only named to be filled.
    pub fn from_arguments(words: &[String]) -> std::result::Result<Self, String> {
        let mut showing = Self::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                FULLSCREEN => showing.fullscreen = true,
                OUTPUT => match words.next().filter(|name| !name.is_empty() && !name.starts_with("--")) {
                    Some(name) => showing.output = Some(name.clone()),
                    None => return Err(format!("{OUTPUT} takes a monitor's name, such as DP-1.")),
                },
                other => return Err(format!("The screen doesn't know {other}.")),
            }
        }
        if showing.output.is_some() && !showing.fullscreen {
            return Err(format!("{OUTPUT} names the monitor {FULLSCREEN} fills, so it comes with it."));
        }
        Ok(showing)
    }
}

/// Starts the screen of the machine with this id in a process of its own, or brings the open one
/// forward. `activation_token` is the desktop's token for the window to take the focus with, if the
/// caller has one (on Wayland, from its own window). Nothing waits for the screen: it says what goes
/// wrong in its own window, and in the log.
pub fn start(context: &Context, machine_id: &str, activation_token: Option<&str>) -> Result<()> {
    start_showing(context, machine_id, activation_token, &Showing::default())
}

/// The same, with the screen showing the machine as `showing` says, whether it opens now or was open.
pub fn start_showing(
    context: &Context,
    machine_id: &str,
    activation_token: Option<&str>,
    showing: &Showing,
) -> Result<()> {
    let mut command = Command::new(program(context));
    command.arg(machine_id).args(showing.arguments()).stdin(Stdio::null()).stdout(Stdio::null());
    command.process_group(0);
    for name in ACTIVATION_VARIABLES {
        match activation_token {
            Some(token) => command.env(name, token),
            None => command.env_remove(name),
        };
    }
    let mut child =
        command.spawn().map_err(|error| Failure(format!("The screen could not be started: {error}.")))?;
    thread::spawn(move || child.wait());
    Ok(())
}

/// Where the screen leaves its picture of the machine's screen. The screen writes a new file and
/// renames it over the old one, so a reader never finds half a picture.
pub fn thumbnail_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.thumbnail(context)
}

/// The probe's line for this answer.
pub fn hdr_line(answer: ScreenHdr) -> String {
    guesthouse_basics::json_text::compact(&json!({ HDR_KEY: answer.word() }))
}

/// The answer in a probe's line. `None` for a line that isn't one.
pub fn read_hdr_line(line: &str) -> Option<ScreenHdr> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    ScreenHdr::from_word(value.get(HDR_KEY)?.as_str()?)
}

/// Asks a screen process whether this desktop's screen shows HDR, and waits for it, for a few seconds
/// at most. It needs the desktop, so a caller with none, or a screen that can't say, gets `CantTell`.
pub fn probe_hdr(context: &Context) -> ScreenHdr {
    probe_hdr_with(&program(context), PROBE_WAIT).unwrap_or(ScreenHdr::CantTell)
}

fn probe_hdr_with(program: &std::path::Path, wait: Duration) -> Option<ScreenHdr> {
    read_hdr_line(&probe(program, PROBE_HDR, wait)?)
}

/// What a screen process started with the probe `argument` prints, if it ends within `wait`.
fn probe(program: &std::path::Path, argument: &str, wait: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let until = Instant::now() + wait;
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(PROBE_LOOK);
    }
    let mut text = String::new();
    child.stdout.take()?.take(PROBE_MOST_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests;
