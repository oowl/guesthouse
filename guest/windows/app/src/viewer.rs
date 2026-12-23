//! The viewer's helpers: the clipboard, the window's size, files and app windows, each a program the
//! session's helper starts in the user's session, and what they share. They listen on TCP, where any
//! program in the guest could call, or listen before them. So each end shows the other that it has the
//! key of this start, and neither says the key:
//!
//! ```text
//! helper   H                its nonce
//! caller   C PROOF          its own, and the proof of `caller H C`
//! helper   PROOF            the proof of `helper C H`
//! caller   its request
//! ```
//!
//! A proof is HMAC-SHA256 under the key's text. With both nonces in it a proof seen once is worth
//! nothing later, and the first word keeps one end's proof from being sent back as the other's. A
//! caller that gets it wrong is let go without a word.

use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

/// The scripts this program does the work of, by their names without `.ps1`.
pub const BUILTIN: [&str; 5] = ["clipboard", "window-size", "files", "app-windows", "idle-input"];
/// The folder those scripts were in.
const FOLDER: &str = "Guesthouse";
/// The longest line a caller may show its proof in.
const LONGEST_PROOF: usize = 256;
/// The shortest key: 16 bytes in hex.
const SHORTEST_KEY: usize = 32;
const NONCE_LENGTH: usize = 32;
/// SHA-256 works on blocks of this many bytes, and HMAC pads its key to one.
const BLOCK: usize = 64;

/// The built-in helper that PowerShell's arguments ask for, if the script they run is one's.
pub fn builtin(arguments: &str) -> Option<&'static str> {
    const FILE: &str = "-File ";
    let after = arguments[arguments.find(FILE)? + FILE.len()..].trim_start();
    let file = match after.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"')?.0,
        None => after.split(' ').next()?,
    };
    let mut parts = file.rsplit(['\\', '/']);
    let (script, folder) = (parts.next()?, parts.next()?);
    if !folder.eq_ignore_ascii_case(FOLDER) {
        return None;
    }
    let (name, ending) = script.rsplit_once('.')?;
    if !ending.eq_ignore_ascii_case("ps1") {
        return None;
    }
    BUILTIN.into_iter().find(|builtin| builtin.eq_ignore_ascii_case(name))
}

/// The bytes in lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What shows that its sender has the key: HMAC-SHA256 of the text, in lowercase hex.
pub fn proof(key: &str, text: &str) -> String {
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let short = Sha256::digest(key.as_bytes());
        block[..short.len()].copy_from_slice(&short);
    } else {
        block[..key.len()].copy_from_slice(key.as_bytes());
    }
    let inner = Sha256::new().chain_update(block.map(|byte| byte ^ 0x36)).chain_update(text).finalize();
    let outer = Sha256::new().chain_update(block.map(|byte| byte ^ 0x5c)).chain_update(inner).finalize();
    hex(&outer)
}

/// Whether `given` is the text's proof. It takes as long for one that is nearly right as for one that
/// is all wrong, so the time says nothing about where they differ.
pub fn proof_holds(key: &str, text: &str, given: &str) -> bool {
    let right = proof(key, text);
    if right.len() != given.len() {
        return false;
    }
    let differ = right.bytes().zip(given.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b));
    std::hint::black_box(differ) == 0
}

/// The key in what a helper was given on its input: the first line, if it is long enough for one.
pub fn key_from(input: &str) -> Option<String> {
    let key = input.lines().next()?.trim();
    (key.len() >= SHORTEST_KEY).then(|| key.to_owned())
}

/// The helper's answer to a caller's line, and the words the caller put after its proof. Nothing when
/// the line isn't from one with the key. `mine` is the nonce this helper sent on this connection.
pub fn answer_to_caller(key: &str, mine: &str, line: &str) -> Option<(String, Vec<String>)> {
    let mut words = line.trim_end_matches('\r').split(' ');
    let (theirs, given) = (words.next()?, words.next()?);
    let is_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    if theirs.len() != NONCE_LENGTH || !theirs.bytes().all(is_hex) {
        return None;
    }
    if !proof_holds(key, &format!("caller {mine} {theirs}"), given) {
        return None;
    }
    Some((proof(key, &format!("helper {theirs} {mine}")), words.map(str::to_owned).collect()))
}

/// A caller's connection. All of it has to be over by one time, as a helper serves one caller after
/// another and a slow one would hold up the rest.
pub struct Link {
    stream: TcpStream,
    until: Instant,
    /// What came after the last line that was read.
    pending: Vec<u8>,
}

impl Link {
    pub fn new(stream: TcpStream, within: Duration) -> Self {
        Link { stream, until: Instant::now() + within, pending: Vec::new() }
    }

    /// The time left, or nothing once it is up.
    fn left(&self) -> Option<Duration> {
        self.until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
    }

    /// One line of at most `most` bytes, without its end. Nothing when it is longer, isn't whole in
    /// time, or the caller went.
    pub fn read_line(&mut self, most: usize) -> Option<String> {
        let mut looked = 0;
        loop {
            if let Some(at) = self.pending[looked..].iter().position(|&byte| byte == b'\n') {
                let end = looked + at;
                if end > most {
                    return None;
                }
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let line = line[..end].strip_suffix(b"\r").unwrap_or(&line[..end]);
                return Some(String::from_utf8_lossy(line).into_owned());
            }
            looked = self.pending.len();
            if looked > most {
                return None;
            }
            self.stream.set_read_timeout(Some(self.left()?)).ok()?;
            let mut buffer = [0u8; 16 * 1024];
            match self.stream.read(&mut buffer) {
                Ok(0) => return None,
                Ok(count) => self.pending.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    /// Sends the text as it is; whether all of it went in time.
    pub fn send(&mut self, text: &str) -> bool {
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            let Some(left) = self.left() else { return false };
            if self.stream.set_write_timeout(Some(left)).is_err() {
                return false;
            }
            match self.stream.write(rest) {
                Ok(0) => return false,
                Ok(count) => rest = &rest[count..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        true
    }

    /// Whether the caller has shown that it has the key, and been shown the same. `nonce` is new for
    /// each connection.
    pub fn confirm_caller(&mut self, key: &str, nonce: &str) -> bool {
        if !self.send(&format!("{nonce}\n")) {
            return false;
        }
        let Some(line) = self.read_line(LONGEST_PROOF) else { return false };
        match answer_to_caller(key, nonce, &line) {
            Some((answer, more)) if more.is_empty() => self.send(&format!("{answer}\n")),
            _ => false,
        }
    }
}
