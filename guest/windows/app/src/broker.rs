//! The session broker: the part of the service that passes what SYSTEM asks for on to the helper in a
//! user's session. The agent's scripts ask on the control pipe, one request a connection; each helper
//! stays connected on the session pipe and is sent commands.
//!
//! Here is what needs no Windows: the words on both pipes, which session a request means, and the
//! program a helper is started from. With it are [`lines`], [`link`] (one connected helper), [`hub`]
//! (all of them, and who waits for one), [`turns`] (the console's work), [`limits`] and [`log`]. The
//! pipes, the registry and the sessions themselves are in [`windows`].
//!
//! Anyone signed in can write to the session pipe, and what runs here is SYSTEM. So nothing a helper
//! says is taken for more than an answer, everything read has a most and a time, and no line, key,
//! output or pipe's name goes into a log.

use guesthouse_basics::text::{base64_decode, base64_encode};

mod hub;
mod limits;
mod lines;
mod link;
mod log;
mod turns;
#[cfg(windows)]
pub mod windows;

#[cfg(test)]
mod tests;

#[cfg_attr(not(windows), allow(unused_imports))]
pub use log::append_log;

pub const SYSTEM_SID: &str = "S-1-5-18";
/// How long a helper the service started has to connect.
pub const LAUNCH_MS: i32 = 15000;
/// How long a request waits for the console's work in its session.
pub const READY_MS: i32 = 45000;
/// The most of a helper's output, in Base64.
pub const MOST_ANSWER: usize = 4 << 20;
/// How long a viewer's helper has to start.
const START_MS: i32 = 25000;
const LONGEST_NAME: usize = 64;

/// A session with someone signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: i32,
    pub state: String,
    pub user: String,
}

/// A line of the control pipe. `command` is what goes on to the helper, but for its number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub verb: String,
    pub target: String,
    pub command: String,
    /// How long the work itself may take, in milliseconds.
    pub wait: i32,
    /// How long the caller waits in all, in milliseconds; 0 where the request has no such word.
    pub within: i32,
}

/// The request a line is, or nothing for any other. The words go on to a helper as they came, so each
/// is checked here.
pub fn parse_request(line: &str) -> Option<Request> {
    let words = words(line);
    let request = |verb: &str, target: &str, command: String, wait, within| {
        Some(Request { verb: verb.to_owned(), target: target.to_owned(), command, wait, within })
    };
    match words[..] {
        [verb @ ("sessions" | "quit")] => request(verb, "", String::new(), 0, 0),
        ["stop", name, ms] if is_name(name) => request("stop", "", line.to_owned(), number(ms)?, 0),
        ["run", target, ms, arguments, input, within] if is_text(arguments) && is_text(input) => {
            let command = format!("run {ms} {arguments} {input}");
            request("run", target, command, number(ms)?, above_zero(within)?)
        }
        ["start", target, name, arguments, input, within]
            if is_name(name) && is_text(arguments) && is_text(input) =>
        {
            let command = format!("start {name} {arguments} {input}");
            request("start", target, command, START_MS, above_zero(within)?)
        }
        _ => None,
    }
}

/// The words between single blanks, and no more of them than any line has, with what is left as one
/// more: a line of millions of blanks makes no list of millions of words.
fn words(line: &str) -> Vec<&str> {
    line.splitn(8, ' ').collect()
}

/// Digits alone: a sign or a blank would go on to the helper too.
fn number(word: &str) -> Option<i32> {
    word.bytes().all(|byte| byte.is_ascii_digit()).then(|| word.parse().ok())?
}

fn above_zero(word: &str) -> Option<i32> {
    number(word).filter(|&number| number > 0)
}

fn is_name(word: &str) -> bool {
    (1..=LONGEST_NAME).contains(&word.len())
        && word.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Text on its way to a helper, where `-` stands for none.
fn is_text(word: &str) -> bool {
    word == "-" || (!word.is_empty() && is_base64(word))
}

fn is_base64(word: &str) -> bool {
    let data = word.trim_end_matches('=');
    word.len().is_multiple_of(4)
        && word.len() - data.len() <= 2
        && data.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

/// Text as a word: Base64 of its UTF-8, which is no word at all for empty text.
pub fn encode(text: &str) -> String {
    base64_encode(text.as_bytes())
}

/// The text a word holds, or nothing when it isn't Base64, as `-` isn't.
pub fn decode(text: &str) -> Option<String> {
    let bytes = if is_base64(text) { base64_decode(text)? } else { return None };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The word that has a helper run a script's file in PowerShell.
pub fn file_arguments(file: &str) -> String {
    encode(&format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{file}\""))
}

/// The session a request means, or -1 for none: a session by its number, or for `console` the one at
/// Windows' console, else the lowest somebody is at, else the lowest. One with nobody signed in is
/// none.
pub fn target(which: &str, entries: &[SessionEntry], console: i32) -> i32 {
    let signed_in = || entries.iter().filter(|entry| !entry.user.is_empty());
    let has = |id: i32| signed_in().any(|entry| entry.id == id);
    let found = if which == "console" {
        let active = signed_in().filter(|entry| entry.state == "active").map(|entry| entry.id).min();
        let lowest = || signed_in().map(|entry| entry.id).min();
        if has(console) { Some(console) } else { active.or_else(lowest) }
    } else {
        number(which).filter(|&id| has(id))
    };
    found.unwrap_or(-1)
}

/// What Windows calls a session's state, by its number (WTS_CONNECTSTATE_CLASS).
fn state_name(state: i32) -> String {
    const NAMES: [&str; 10] = [
        "active",
        "connected",
        "connect-query",
        "shadow",
        "disconnected",
        "idle",
        "listen",
        "reset",
        "down",
        "init",
    ];
    usize::try_from(state)
        .ok()
        .and_then(|at| NAMES.get(at))
        .map_or_else(|| state.to_string(), |&name| name.to_owned())
}

/// The answer to `sessions`: a line for each session with someone signed in.
fn sessions_answer(entries: &[SessionEntry], console: i32, with_helper: &[u32]) -> String {
    let mut answer = "sessions".to_owned();
    for SessionEntry { id, state, user } in entries.iter().filter(|entry| !entry.user.is_empty()) {
        let at_console = if *id == console { "console" } else { "-" };
        let helper =
            if with_helper.iter().any(|&with| i64::from(with) == i64::from(*id)) { "helper" } else { "-" };
        answer.push_str(&format!("\n{id}\t{state}\t{user}\t{at_console}\t{helper}"));
    }
    answer
}

/// A command as it goes to a helper, with its number after the first word.
fn numbered(command: &str, number: u64) -> String {
    match command.split_once(' ') {
        Some((verb, rest)) => format!("{verb} {number} {rest}"),
        None => format!("{command} {number}"),
    }
}

/// What a helper gave back for a command. `output` stays in Base64, and is empty for none.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Done {
    number: u64,
    code: i32,
    output: String,
}

/// A helper's answer, or nothing for any other line. Output that isn't Base64 counts as none.
fn parse_done(line: &str) -> Option<Done> {
    let ["done", number, code, output] = words(line)[..] else { return None };
    let output = if is_base64(output) { output.to_owned() } else { String::new() };
    Some(Done { number: number.parse().ok()?, code: code.parse().ok()?, output })
}

/// Whether this is a helper's first line, and if so whether it is the first since its process started.
fn parse_hello(line: &str) -> Option<bool> {
    match line {
        "hello first" => Some(true),
        "hello again" => Some(false),
        _ => None,
    }
}

/// The answer to a `run` or a `start`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    Ran { session: u32, account: String, code: i32, output: String },
    Nobody,
    Unreached(String),
    Late,
    Lost,
}

impl Answer {
    /// The words in_session.rs and the session.ps1 of older versions look for. With no output the line
    /// ends in a blank: the older ones can't read a `-` there.
    fn line(&self) -> String {
        match self {
            Self::Ran { session, account, code, output } => {
                format!("ok {session} {} {code} {output}", encode(account))
            }
            Self::Nobody => "none".to_owned(),
            Self::Unreached(why) => format!("unreached {}", encode(why)),
            Self::Late => "late".to_owned(),
            Self::Lost => "lost".to_owned(),
        }
    }
}

/// The helper's program and the command line to start it with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HelperCommand {
    program: String,
    line: String,
}

/// The helper the Run value names, which SYSTEM is about to start in a user's session: only a file
/// directly in the service's own folder, whatever some other software has put in the value. Whether
/// the file is there is for the caller to see.
fn helper_command(value: &str, folder: &str) -> Result<HelperCommand, &'static str> {
    const FORM: &str = "the Run value GuesthouseSession is not in the form Guesthouse writes";
    let (path, words) = value.strip_prefix('"').and_then(|rest| rest.split_once('"')).ok_or(FORM)?;
    if path.is_empty() || !matches!(words, "" | " session") {
        return Err(FORM);
    }
    let program = path.replace('/', "\\");
    let folder = folder.replace('/', "\\");
    let folder = folder.trim_end_matches('\\');
    let (its_folder, name) = program.rsplit_once('\\').ok_or(FORM)?;
    // A colon in the name would be a stream of a file, and not the file.
    if folder.is_empty() || !is_same_path(its_folder, folder) || name.is_empty() || name.contains(':') {
        return Err("the Run value GuesthouseSession names a program outside Guesthouse's folder");
    }
    Ok(HelperCommand { line: format!("\"{program}\"{words}"), program })
}

/// Letters in any case, as Windows takes a path.
fn is_same_path(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// A pipe's name from random bytes. The session.ps1 of older versions takes no other form.
fn pipe_name(random: [u8; 16]) -> String {
    random.iter().fold("Guesthouse-".to_owned(), |name, byte| format!("{name}{byte:02x}"))
}
