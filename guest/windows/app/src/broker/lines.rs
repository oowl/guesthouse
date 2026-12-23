//! Lines out of what comes on a pipe, however it is cut into reads. No more than the longest line is
//! ever held, and a deadline is for the whole line, so a client can't keep a thread by sending a byte
//! now and then.

use std::io::{ErrorKind, Result};
use std::time::Instant;

/// Where the bytes come from.
pub trait Source {
    /// Reads what is there, waiting for some until the deadline. An error is the connection's end, or
    /// `TimedOut`; no bytes are only that.
    fn read(&self, buffer: &mut [u8], until: Option<Instant>) -> Result<usize>;
}

/// Why there is no line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoLine {
    /// The other end went, or the connection was closed here.
    Gone,
    Late,
    TooLong,
}

const READ_BYTES: usize = 64 * 1024;

pub struct Lines {
    held: Vec<u8>,
    /// Where the next line starts in `held`, and how far a line's end was looked for.
    start: usize,
    looked: usize,
    most: usize,
}

impl Lines {
    /// Takes lines of up to `most` bytes, their end not counted.
    pub fn new(most: usize) -> Self {
        Self { held: Vec::new(), start: 0, looked: 0, most }
    }

    pub fn allow(&mut self, most: usize) {
        self.most = most;
    }

    /// The next line without its end. Bytes that aren't UTF-8 become U+FFFD.
    pub fn next(
        &mut self,
        source: &impl Source,
        until: Option<Instant>,
    ) -> std::result::Result<String, NoLine> {
        loop {
            if let Some(at) = self.held[self.looked..].iter().position(|&byte| byte == b'\n') {
                let line = &self.held[self.start..self.looked + at];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.len() > self.most {
                    return Err(NoLine::TooLong);
                }
                let line = String::from_utf8_lossy(line).into_owned();
                self.start = self.looked + at + 1;
                self.looked = self.start;
                return Ok(line);
            }
            // What was taken goes only here, once a read, and not once a line.
            self.held.drain(..self.start);
            self.start = 0;
            self.looked = self.held.len();
            // One more than the most may still be the `\r` of a line that fits.
            let room = (self.most + 2).saturating_sub(self.held.len());
            if room == 0 || (room == 1 && self.held.last() != Some(&b'\r')) {
                return Err(NoLine::TooLong);
            }
            if until.is_some_and(|until| Instant::now() >= until) {
                return Err(NoLine::Late);
            }
            let had = self.held.len();
            self.held.resize(had + room.min(READ_BYTES), 0);
            let read = source.read(&mut self.held[had..], until);
            self.held.truncate(had + read.as_ref().map_or(0, |&count| count));
            match read {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::TimedOut => return Err(NoLine::Late),
                Err(_) => return Err(NoLine::Gone),
            }
        }
    }
}
