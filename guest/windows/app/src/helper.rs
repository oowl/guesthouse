//! The helper in a user's session. The agent and its service run as SYSTEM where there is no desktop,
//! so what belongs on the user's is run here, as that user: PowerShell with a script, or a part of this
//! program. The helper connects to the service's pipe, says hello, and does what the service sends, a
//! line for each command:
//!
//! ```text
//! run ID MS ARGUMENTS INPUT       runs it to its end, for up to MS
//! start ID NAME ARGUMENTS INPUT   starts one that goes on, in place of the one of that name
//! stop ID NAME MS                 ends the one of that name, after MS to end by itself
//! quit ID                         ends the helper and all it started
//! ```
//!
//! Each is answered `done ID CODE OUTPUT`. What can hold a space goes in Base64, and `-` is no text.
//! The commands carry keys and scripts, so none of it is written down anywhere.
//!
//! Here is what needs no Windows: the lines, and the text a program wrote as the host reads it.

use crate::broker::{MOST_ANSWER, decode, encode};
use std::time::Duration;

#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

/// The longest command. The service's longest is a script of somewhat over 4 MiB.
const LONGEST_COMMAND: usize = 8 << 20;
/// The most of what a program wrote that goes back, in UTF-16 units, which is how the service counts.
const MOST_UNITS: usize = 1 << 20;
/// The same in UTF-8, for letters of three bytes: in Base64, with the words before it, it has to stay
/// inside the longest answer the service takes.
const MOST_BYTES: usize = (MOST_ANSWER - 128) / 4 * 3;

const NOT_UNDERSTOOD: &str = "not understood";
const NOT_BASE64: &str = "the arguments or the input are not Base64";

/// The path of the pipe by this name on this machine. A name with a slash could lead elsewhere.
pub fn pipe_path(name: &str) -> Option<String> {
    (!name.is_empty() && !name.contains(['\\', '/'])).then(|| format!(r"\\.\pipe\{name}"))
}

/// The first line on a connection. The service does the console's work for a sign-in, which is this
/// process's first connection, and not when it finds the helper again after its own restart.
fn hello(been_connected: bool) -> &'static str {
    if been_connected { "hello again" } else { "hello first" }
}

/// How long to wait after so many tries for the service since the last connection. Windows may still be
/// starting at first. It is never longer than 5 s, as an updated service gives a helper 15 s to come.
fn wait_after(tries: u32) -> Duration {
    Duration::from_secs(if tries < 15 { 2 } else { 5 })
}

/// What one of the service's lines asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run {
        most: Duration,
        program: Program,
    },
    Start {
        name: String,
        program: Program,
    },
    Stop {
        name: String,
        grace: Duration,
    },
    Quit,
    /// None of these, and what to say of it.
    Wrong(&'static str),
}

/// What to run: PowerShell's arguments, and what it gets to read.
#[derive(PartialEq, Eq)]
struct Program {
    arguments: String,
    input: String,
}

/// Without what is in it, which may be a key.
impl std::fmt::Debug for Program {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Program")
    }
}

/// A line's command and its ID, as the service wrote it. Nothing for a line with no ID to answer to.
fn command(line: &str) -> Option<(&str, Command)> {
    let words: Vec<&str> = line.split(' ').collect();
    let id = *words.get(1).filter(|id| !id.is_empty())?;
    let wrong = Command::Wrong(NOT_UNDERSTOOD);
    if !id.parse::<u64>().is_ok_and(|number| number > 0) {
        return Some((id, wrong));
    }
    let command = match words[..] {
        ["run", _, most, arguments, input] => match (milliseconds(most), program(arguments, input)) {
            (Some(most), Some(program)) => Command::Run { most, program },
            (Some(_), None) => Command::Wrong(NOT_BASE64),
            (None, _) => wrong,
        },
        ["start", _, name, arguments, input] if !name.is_empty() => match program(arguments, input) {
            Some(program) => Command::Start { name: name.to_owned(), program },
            None => Command::Wrong(NOT_BASE64),
        },
        ["stop", _, name, grace] if !name.is_empty() => match milliseconds(grace) {
            Some(grace) => Command::Stop { name: name.to_owned(), grace },
            None => wrong,
        },
        ["quit", ..] => Command::Quit,
        _ => wrong,
    };
    Some((id, command))
}

/// A number of milliseconds. One below zero is none at all.
fn milliseconds(word: &str) -> Option<Duration> {
    let number: i32 = word.parse().ok()?;
    Some(Duration::from_millis(number.max(0) as u64))
}

fn program(arguments: &str, input: &str) -> Option<Program> {
    let text = |word: &str| if word == "-" { Some(String::new()) } else { decode(word) };
    Some(Program { arguments: text(arguments)?, input: text(input)? })
}

/// The answer to a command. No output is an empty word and not `-`, which session.ps1 up to 0.22.0
/// can't read here.
fn done(id: &str, code: i32, output: &str) -> String {
    format!("done {id} {code} {}", encode(output))
}

/// Cuts what comes from the pipe into lines.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    looked: usize,
}

impl Lines {
    fn add(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// The next whole line without its end, or nothing until more has come. An error for one longer
    /// than `most` bytes, after which no line can be told from the next.
    fn next(&mut self, most: usize) -> Result<Option<String>, ()> {
        let Some(at) = self.pending[self.looked..].iter().position(|&byte| byte == b'\n') else {
            self.looked = self.pending.len();
            return if self.looked > most { Err(()) } else { Ok(None) };
        };
        let end = self.looked + at;
        self.looked = 0;
        if end > most {
            return Err(());
        }
        let line: Vec<u8> = self.pending.drain(..=end).collect();
        let line = line[..end].strip_suffix(b"\r").unwrap_or(&line[..end]);
        Ok(Some(String::from_utf8_lossy(line).into_owned()))
    }
}

/// What a program wrote, as the host's scripts read it: its output and then its errors, each line with
/// `\r\n` after it, and no more than the service takes.
fn told(output: &str, errors: &str) -> String {
    let mut told = String::new();
    let (mut units, mut bytes) = (0, 0);
    let errors = plain_errors(errors);
    for line in lines_of(output).chain(lines_of(&errors)) {
        for letter in line.chars().chain(['\r', '\n']) {
            units += letter.len_utf16();
            bytes += letter.len_utf8();
            if units > MOST_UNITS || bytes > MOST_BYTES {
                return told;
            }
            told.push(letter);
        }
    }
    told
}

/// The text's lines, which end at `\r\n`, `\n` or `\r`. What has no end after it is a line too.
fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some(end) = rest.find(['\r', '\n']) else { return Some(std::mem::take(&mut rest)) };
        let line = &rest[..end];
        let after = if rest[end..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[end + after..];
        Some(line)
    })
}

/// PowerShell writes what goes to a redirected error output as XML, its progress records and all. This
/// takes the errors' own text out of it, and leaves what isn't such XML as it is.
fn plain_errors(errors: &str) -> String {
    const PIECE: &str = r#"<S S="Error">"#;
    if !errors.starts_with("#< CLIXML") {
        return errors.to_owned();
    }
    // Up to the piece's end tag, or to where the output was cut off: XML has no other `<` in text.
    let pieces = errors.split(PIECE).skip(1).map(|piece| piece.split('<').next().unwrap_or(""));
    // One letter's two halves may be in two pieces, so they are joined before that is undone.
    without_codes(&pieces.map(without_entities).collect::<String>())
}

/// XML's own five escapes undone, each once.
fn without_entities(text: &str) -> String {
    const ENTITIES: [(&str, char); 5] =
        [("&lt;", '<'), ("&gt;", '>'), ("&quot;", '"'), ("&apos;", '\''), ("&amp;", '&')];
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        let (length, letter) = ENTITIES
            .iter()
            .find(|(entity, _)| rest.starts_with(entity))
            .map_or((1, '&'), |&(entity, letter)| (entity.len(), letter));
        plain.push(letter);
        rest = &rest[length..];
    }
    plain + rest
}

/// PowerShell's `_xHHHH_` undone, each once: a UTF-16 unit in hex, so a letter can take two of them.
fn without_codes(text: &str) -> String {
    let code = |rest: &str| {
        let digits = rest.strip_prefix("_x")?.get(..5)?.strip_suffix('_')?;
        let is_hex = digits.bytes().all(|byte| byte.is_ascii_hexdigit());
        is_hex.then(|| u16::from_str_radix(digits, 16).ok()).flatten()
    };
    let mut units: Vec<u16> = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(letter) = rest.chars().next() {
        if let Some(unit) = code(rest) {
            units.push(unit);
            rest = &rest["_xHHHH_".len()..];
        } else {
            units.extend_from_slice(letter.encode_utf16(&mut [0; 2]));
            rest = &rest[letter.len_utf8()..];
        }
    }
    String::from_utf16_lossy(&units)
}

/// Windows' words for what went wrong, without the number Rust puts after them, as the user may be
/// shown them.
fn reason(error: &std::io::Error) -> String {
    let said = error.to_string();
    let number = error.raw_os_error().map(|code| format!(" (os error {code})"));
    match number.and_then(|number| said.strip_suffix(&number)) {
        Some(sentence) => sentence.trim_end().to_owned(),
        None => said,
    }
}
