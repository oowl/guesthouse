//! The agent: how the host does anything at all in a Windows guest. The service keeps it running as
//! SYSTEM, the host sends it PowerShell text over TCP, and it runs that and sends back what it wrote.
//!
//! A connection has one request: `TOKEN BASE64` and a line end, the script in Base64 of its UTF-8. The
//! answer is the output as plain UTF-8, and the close ends it. A refusal is a close with nothing said.
//!
//! - [`door`] has the connections: who is answered, and how long and how much anyone may send;
//! - [`shell`] has the one PowerShell that runs the scripts, one after the other;
//! - [`windows`] puts them together in a guest.
//!
//! What is sent here can hold keys and passwords, so no message and no log has the token, a script or
//! an output.

use guesthouse_basics::text::base64_encode;
use std::fs;
use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

mod door;
mod shell;
#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

/// How often the agent looks whether its program is another.
const LOOK: Duration = Duration::from_secs(1);

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// End once the program's file is another, for the service to start that one.
    restart_on_change: bool,
    /// Serve on a machine that isn't one of Guesthouse's VMs too, for the tests.
    any_machine: bool,
    token_file: PathBuf,
    port: u16,
    listen_address: IpAddr,
    /// The one address that is answered: the host's, on QEMU's private network.
    host_address: IpAddr,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            restart_on_change: false,
            any_machine: false,
            token_file: r"C:\ProgramData\Guesthouse\token.txt".into(),
            port: 8765,
            listen_address: Ipv4Addr::UNSPECIFIED.into(),
            host_address: Ipv4Addr::new(10, 0, 2, 2).into(),
        }
    }
}

impl Options {
    /// Reads the words after `agent`.
    pub fn parse(words: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            let mut value = || words.next().ok_or(format!("{word} needs a value"));
            match word.as_str() {
                "--restart-on-change" => options.restart_on_change = true,
                "--any-machine" => options.any_machine = true,
                "--token-file" => options.token_file = value()?.into(),
                "--port" => {
                    options.port = value()?.parse().map_err(|_| format!("{word} needs a port's number"))?;
                }
                "--listen-address" => options.listen_address = address(word, value()?)?,
                "--host-address" => options.host_address = address(word, value()?)?,
                _ => return Err(format!("the agent has no option {word}")),
            }
        }
        Ok(options)
    }
}

fn address(word: &str, value: &str) -> Result<IpAddr, String> {
    value.parse().map_err(|_| format!("{word} needs an IP address"))
}

/// The token a request has to have. The host changes it by a script that writes the file, and asks with
/// the new one right after, so the file is read again for each request.
struct Token {
    file: PathBuf,
    /// The last one read. It stays in force while the file has none, so that a write cut short locks
    /// nobody out.
    last: Mutex<String>,
}

impl Token {
    /// `None` when the file has no token now: an agent that could answer nobody is not to start.
    fn read(file: &Path) -> Option<Self> {
        Some(Self { file: file.to_owned(), last: Mutex::new(token_in(file)?) })
    }

    /// The one in force now, which is never empty.
    fn now(&self) -> String {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = token_in(&self.file) {
            *last = token;
        }
        last.clone()
    }
}

/// The text of a token's file without a UTF-8 mark or blanks around it, unless nothing is left.
fn token_in(file: &Path) -> Option<String> {
    let text = String::from_utf8(fs::read(file).ok()?).ok()?;
    let token = text.trim_matches(|letter: char| letter.is_whitespace() || letter == '\u{feff}');
    (!token.is_empty()).then(|| token.to_owned())
}

/// Whether two texts are the same, in a time that tells nothing of where they differ.
fn is_same(given: &[u8], wanted: &[u8]) -> bool {
    let differ = given.iter().zip(wanted).fold(0, |differ, (a, b)| black_box(differ | (a ^ b)));
    given.len() == wanted.len() && differ == 0
}

/// Text as PowerShell's `-EncodedCommand` takes it: Base64 of its UTF-16, the low byte first.
pub fn encoded_command(text: &str) -> String {
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64_encode(&bytes)
}

/// When a file was changed and its length, or `None` for no file.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(file: &Path) -> Stamp {
    let about = fs::metadata(file).ok()?;
    Some((about.modified().ok()?, about.len()))
}

/// The files that make the agent give way once one of them is another: the one it runs from, and
/// Guesthouse's program in the same folder. They are two when the service has its own copy do the
/// agent's work, as the program is missing or broken.
struct Watched {
    files: [(PathBuf, Stamp); 2],
    next_look: Instant,
    is_other: bool,
}

impl Watched {
    /// As they are now.
    fn new(own: &Path) -> Self {
        let files = [own.to_owned(), own.with_file_name(crate::PROGRAM)];
        Self {
            files: files.map(|file| (file.clone(), stamp(&file))),
            next_look: Instant::now(),
            is_other: false,
        }
    }

    /// Whether one is another than at the start, or gone, or there now. Looks once in a [`LOOK`].
    fn has_changed(&mut self) -> bool {
        if Instant::now() >= self.next_look {
            self.next_look = Instant::now() + LOOK;
            self.is_other = self.files.iter().any(|(file, before)| stamp(file) != *before);
        }
        self.is_other
    }
}

/// Whether a device's instance ID is that of a virtio-serial controller, in either of the forms QEMU
/// gives it: 1003 is the transitional device and 1043 the modern one.
pub fn is_serial_controller(id: &str) -> bool {
    [r"PCI\VEN_1AF4&DEV_1003&", r"PCI\VEN_1AF4&DEV_1043&"]
        .iter()
        .any(|form| id.get(..form.len()).is_some_and(|start| start.eq_ignore_ascii_case(form)))
}
