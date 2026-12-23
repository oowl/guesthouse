//! `guesthouse-guest in-session VERB ...`: how the agent's scripts, through session.ps1, get at the
//! users' sessions. It asks the service one thing on its control pipe and says as text what came of it.
//!
//! What it writes is read by session.ps1, by hosts and by people, so the texts here stay as they are.
//! With words or input it doesn't take it writes nothing and ends with 64, which session.ps1 takes for a
//! program older than itself.
//!
//! This is what decides. What it needs of Windows is behind [`World`], a clock among it.

use crate::agent::encoded_command;
use crate::broker::{LAUNCH_MS, READY_MS, SessionEntry, decode, encode, file_arguments, target};
use std::time::Duration;

#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

/// The longest time a caller may give for a script, or for a helper to end by itself.
const LONGEST_SECONDS: i32 = 24 * 60 * 60;
/// What the service may need before a request reaches the session, with some to spare: a helper's start
/// and the console's own work there.
const BEFORE_IT_RUNS_MS: i32 = LAUNCH_MS + READY_MS + 5000;
/// How much longer than the service this waits, so that the service is the one to say what went wrong.
const SERVICE_FIRST: Duration = Duration::from_secs(2);
const SHORT_ASK: Duration = Duration::from_secs(15);
/// What a stop may take beyond the time the helper has to end by itself.
const STOP_TIME: Duration = Duration::from_secs(30);
/// What a start keeps of its time for the service's last words, and to end a helper that is too late.
const KEPT_BACK: Duration = Duration::from_secs(4);
/// The least that is worth beginning anything with.
const LEAST: Duration = Duration::from_secs(1);
const BETWEEN_LOOKS: Duration = Duration::from_millis(100);

/// What this needs of the guest around it.
pub trait World {
    /// The service's whole answer to a line, without its line end. `None` when none came in time, or
    /// there is no service, which is known at once.
    fn ask(&mut self, line: &str, within: Duration) -> Option<String>;
    fn new_key(&mut self) -> Option<String>;
    /// Keeps the key of a helper's start for the agent's scripts, or says why it can't.
    fn keep_key(&mut self, name: &str, key: &str) -> Result<(), String>;
    fn forget_key(&mut self, name: &str);
    /// The script a helper goes by, in Guesthouse's folder.
    fn script(&self, name: &str) -> String;
    /// Whether this very process listens on the port.
    fn listens(&mut self, process: u32, port: u16) -> bool;
    fn runs(&mut self, process: u32) -> bool;
    /// How long this program has run.
    fn spent(&self) -> Duration;
    fn pause(&mut self, time: Duration);
}

/// What the words ask for.
#[derive(Debug, PartialEq, Eq)]
pub enum Verb {
    Script { seconds: i32 },
    Command { seconds: i32 },
    User,
    Start { name: String, port: u16, time: Duration, tell: bool },
    Stop { name: String, grace: i32, time: Duration },
    Quit,
}

impl Verb {
    /// `None` for words that make no sense, each too many or too few among them.
    pub fn parse(words: &[String]) -> Option<Self> {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        Some(match words[..] {
            ["script", seconds] => Self::Script { seconds: number(seconds)?.min(LONGEST_SECONDS) },
            ["command", seconds] => Self::Command { seconds: number(seconds)?.min(LONGEST_SECONDS) },
            ["user"] => Self::User,
            ["start", name, port, time] => Self::start(name, port, time, false)?,
            ["start", name, port, time, "tell"] => Self::start(name, port, time, true)?,
            ["stop", name, grace, time] => Self::Stop {
                name: helper_name(name)?,
                grace: number(grace)?.min(LONGEST_SECONDS * 1000),
                time: milliseconds(number(time)?),
            },
            ["quit"] => Self::Quit,
            _ => return None,
        })
    }

    fn start(name: &str, port: &str, time: &str, tell: bool) -> Option<Self> {
        let port = u16::try_from(number(port)?).ok()?;
        Some(Self::Start { name: helper_name(name)?, port, time: milliseconds(number(time)?), tell })
    }

    /// Whether it needs a text on the input. The others don't look at it.
    pub fn takes_input(&self) -> bool {
        matches!(self, Self::Script { .. } | Self::Command { .. })
    }

    /// Does it; what to write. `None` for an input it doesn't take, with nothing asked.
    pub fn perform(&self, input: &str, world: &mut impl World) -> Option<String> {
        Some(match self {
            Self::Script { seconds } => {
                let file = input.trim_matches(|letter: char| letter.is_whitespace() || letter == MARK);
                if file.is_empty() || file.contains('"') {
                    return None;
                }
                run(world, &file_arguments(file), *seconds)
            }
            Self::Command { seconds } => {
                let code = encoded_command(input.trim_matches(MARK));
                let words = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand";
                run(world, &encode(&format!("{words} {code}")), *seconds)
            }
            Self::User => user(world).unwrap_or_default(),
            Self::Start { name, port, time, tell } => start(world, name, *port, *time, *tell),
            Self::Stop { name, grace, time } => {
                stop(world, name, *grace, (*time).min(milliseconds(*grace) + STOP_TIME));
                String::new()
            }
            Self::Quit => world.ask("quit", SHORT_ASK).unwrap_or_default(),
        })
    }
}

/// Windows PowerShell may put one before what it writes, or after.
const MARK: char = '\u{feff}';

/// A whole number that isn't negative, in digits alone.
fn number(word: &str) -> Option<i32> {
    word.bytes().all(|byte| byte.is_ascii_digit()).then(|| word.parse().ok())?
}

fn milliseconds(count: i32) -> Duration {
    Duration::from_millis(count.unsigned_abs().into())
}

/// A helper's name, which becomes a word of a line and a part of a file's name.
fn helper_name(word: &str) -> Option<String> {
    let is_plain = word.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    (is_plain && (1..=64).contains(&word.len())).then(|| word.to_owned())
}

/// What the service said of a `run` or a `start`.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Done {
        session: u32,
        account: String,
        code: i32,
        output: String,
    },
    /// Nobody is signed in there.
    Nobody,
    Not {
        why: String,
        may_have_run: bool,
    },
}

impl Answer {
    fn read(answer: Option<&str>) -> Self {
        let not = |why: &str, may_have_run| Self::Not { why: why.to_owned(), may_have_run };
        let Some(answer) = answer.filter(|answer| !answer.is_empty()) else {
            return not("the service didn't answer", true);
        };
        let words: Vec<&str> = answer.split(' ').collect();
        match words[..] {
            ["ok", session, account, code, output] => Self::done(session, account, code, output),
            ["none"] => Some(Self::Nobody),
            ["late"] => Some(not("its time ran out before it reached the session", false)),
            ["unreached", ref why @ ..] => {
                let why = why.first().and_then(|why| text(why)).filter(|why| !why.is_empty());
                let why = why.map(|why| format!(": {why}")).unwrap_or_default();
                Some(not(&format!("the session's helper wasn't there{why}"), false))
            }
            ["refused"] => Some(not("the service refused it", false)),
            ["lost"] => Some(not("the session's helper didn't answer", true)),
            _ => None,
        }
        .unwrap_or_else(|| not("the service said something else", true))
    }

    fn done(session: &str, account: &str, code: &str, output: &str) -> Option<Self> {
        Some(Self::Done {
            session: session.parse().ok()?,
            account: text(account)?,
            code: code.parse().ok()?,
            output: text(output)?,
        })
    }
}

/// A word of an answer that is a text in Base64. Services say empty text as `-` or as no letter at all.
fn text(word: &str) -> Option<String> {
    if word == "-" { Some(String::new()) } else { decode(word) }
}

/// Runs PowerShell with these arguments as the user at the console.
fn run(world: &mut impl World, arguments: &str, seconds: i32) -> String {
    let limit = seconds * 1000;
    let within = limit + BEFORE_IT_RUNS_MS;
    let answer = world
        .ask(&format!("run console {limit} {arguments} - {within}"), milliseconds(within) + SERVICE_FIRST);
    match Answer::read(answer.as_deref()) {
        Answer::Done { session, account, code, output } => {
            format!("ran {session} {code}\n{account}\n{output}")
        }
        Answer::Nobody => format!("nobody\n{NOBODY}"),
        Answer::Not { why, .. } => format!("not\n{why}"),
    }
}

const NOBODY: &str = "nobody is logged in";

/// The account that a `run` for the console would be run as.
fn user(world: &mut impl World) -> Option<String> {
    let answer = world.ask("sessions", SHORT_ASK)?;
    let mut lines = answer.lines();
    if lines.next() != Some("sessions") {
        return None;
    }
    let mut console = -1;
    let mut entries = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        let [id, state, user, at_console, _] = fields[..] else { continue };
        let Ok(id) = id.parse() else { continue };
        if at_console == "console" {
            console = id;
        }
        entries.push(SessionEntry { id, state: state.to_owned(), user: user.to_owned() });
    }
    let id = target("console", &entries, console);
    entries.into_iter().find(|entry| entry.id == id).map(|entry| entry.user)
}

/// Has the console's session start one of the viewer's helpers with a new key, and says `started` once
/// that very process listens on its port. Another program may have the port, and is not to be taken for
/// the helper. A helper that can't be used is stopped: none may go on with a key nobody has.
fn start(world: &mut impl World, name: &str, port: u16, time: Duration, tell: bool) -> String {
    let within = time.saturating_sub(world.spent()).saturating_sub(KEPT_BACK);
    if within < LEAST {
        return "not started: no time left".to_owned();
    }
    let Some(key) = world.new_key() else { return "not started: Windows gave no random key".to_owned() };
    let arguments = file_arguments(&world.script(name));
    let line = format!("start console {name} {arguments} {} {}", encode(&key), within.as_millis());
    let answer = world.ask(&line, within + SERVICE_FIRST);
    let process = match Answer::read(answer.as_deref()) {
        Answer::Done { code, output, .. } => match u32::try_from(code) {
            Ok(process) if process > 0 => process,
            _ => return format!("not started: {output}"),
        },
        Answer::Nobody => return NOBODY.to_owned(),
        Answer::Not { why, may_have_run } => {
            if may_have_run {
                stop_late(world, name, time);
            }
            return format!("not started: {why}");
        }
    };
    while !world.listens(process, port) {
        if !world.runs(process) || time.saturating_sub(world.spent()) <= KEPT_BACK {
            stop_late(world, name, time);
            return "not listening".to_owned();
        }
        world.pause(BETWEEN_LOOKS);
    }
    if let Err(why) = world.keep_key(name, &key) {
        stop_late(world, name, time);
        return format!("not started: its key was not kept: {why}");
    }
    if tell { format!("started {key}") } else { "started".to_owned() }
}

/// Stops a helper whose start came to nothing, in what is left of the start's time.
fn stop_late(world: &mut impl World, name: &str, time: Duration) {
    let left = time.saturating_sub(world.spent()).max(LEAST);
    stop(world, name, 0, left);
}

/// The key goes first, whether there is a service or not, so that nobody asks a helper that is going, or
/// what takes its port after it.
fn stop(world: &mut impl World, name: &str, grace: i32, within: Duration) {
    world.forget_key(name);
    world.ask(&format!("stop {name} {grace}"), within);
}
