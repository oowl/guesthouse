//! Files between this PC and a Windows guest: what is dropped on the viewer, and what is dragged out
//! of it.
//!
//! A helper in the guest user's session does the guest's half, as only a program there can start a
//! drag or see one. It listens on a port of its own that QEMU forwards from loopback. Each request is a
//! connection of its own, on which the two ends first show each other the key the helper's start gave.
//! Files go straight from where they are to where they are wanted, so there is no folder both sides
//! share, and no limit on a file's size.

mod fetching;
mod names;
mod sending;
#[cfg(test)]
mod tests;

pub use fetching::{Entry, fetch};
pub use sending::{DroppedFile, dropped_files, send};

use crate::guest_end::GuestEnd;
use crate::helper_key::{self, HelperKey};
use crate::text::{base64_decode, base64_encode};
use guesthouse_basics::capped_line::read_capped_line;
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What the files helper of Guesthouse's program in the guest calls itself
/// (`guest/windows/app/src/viewer/windows/files.rs`). They change together.
const VERSION: &str = "files 1";
const CONNECT: Duration = Duration::from_secs(3);
/// How long the guest may take over a part of a file.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long the helper may take over a request with no file in it. A helper that isn't there
/// says nothing at all, as Windows' firewall drops what comes for a port nothing listens on, and
/// the guest's pointer may be waiting for the answer.
const SOON: Duration = Duration::from_secs(2);
/// On top of the time a wait or a catch was given, for the answer's way back.
const AFTER_A_WAIT: Duration = Duration::from_secs(1);

/// The longest line the helper may answer with. A name and its size are far shorter.
const LONGEST_LINE: usize = 64 * 1024;
/// A file is copied in pieces of this many bytes, so a stop is seen between them.
const COPY_PIECE: usize = 256 * 1024;
/// The slowest a file may come at, over the whole copy, before it is given up on.
const SLOWEST_BYTES_PER_SECOND: u64 = 64 * 1024;
/// The most files one drag may list.
const MOST_ENTRIES: usize = 10_000;

/// How far the drag of dropped files has got in the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragState {
    Idle,
    /// The helper's window is under the pointer, waiting for the press.
    Shown,
    Dragging,
    /// What was under the pointer took the files.
    Taken,
    /// Nothing took them, so the helper put them on the Desktop.
    OnDesktop,
    Cancelled,
}

impl DragState {
    fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "idle" => Self::Idle,
            "shown" => Self::Shown,
            "dragging" => Self::Dragging,
            "taken" => Self::Taken,
            "desktop" => Self::OnDesktop,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub fn has_started(self) -> bool {
        self != Self::Shown
    }

    pub fn has_ended(self) -> bool {
        !matches!(self, Self::Shown | Self::Dragging)
    }
}

/// What a wait is for.
#[derive(Clone, Copy)]
pub enum Until {
    Started,
    Ended,
}

/// The way to one guest's helper.
#[derive(Clone)]
pub struct Helper {
    end: GuestEnd,
    /// Where the key of its last start is kept, which a later start changes.
    kept_key: HelperKey,
}

fn refused(answer: &str) -> io::Error {
    io::Error::other(format!("the guest's helper answered {answer:?}"))
}

impl Helper {
    pub fn new(end: GuestEnd, kept_key: HelperKey) -> Self {
        Self { end, kept_key }
    }

    /// A connection to the helper with nothing asked yet. The caller knows by then that it is the
    /// helper, and the helper that it is the app.
    fn meet(&self) -> io::Result<TcpStream> {
        let Some(key) = self.kept_key.read() else {
            return Err(io::Error::new(ErrorKind::NotFound, "no start of the files helper gave a key"));
        };
        let mut met = self.end.connect(CONNECT)?;
        met.set_write_timeout(Some(PATIENCE))?;
        met.set_read_timeout(Some(SOON))?;
        helper_key::prove(&mut met, &key, None).map(|()| met)
    }

    /// Sends one request. What comes back is read by the caller, each part of it within `patience`.
    fn ask(&self, request: &str, patience: Duration) -> io::Result<TcpStream> {
        let mut asked = self.meet()?;
        asked.set_read_timeout(Some(patience))?;
        asked.write_all(format!("{request}\n").as_bytes())?;
        Ok(asked)
    }

    fn answer(stream: impl Read) -> io::Result<String> {
        let line = read_capped_line(&mut BufReader::new(stream), LONGEST_LINE)?;
        // Both a rejected key and an inactive listener close silently.
        let line = line.filter(|line| !line.is_empty()).ok_or(ErrorKind::ConnectionRefused)?;
        Ok(line.trim_end().to_owned())
    }

    fn expect(&self, request: &str, wanted: &str) -> io::Result<()> {
        let answer = Self::answer(self.ask(request, SOON)?)?;
        if answer == wanted { Ok(()) } else { Err(refused(&answer)) }
    }

    /// Whether the helper is there, and is this app's: one left by another version is not.
    pub fn answers(&self) -> bool {
        self.expect("hello", VERSION).is_ok()
    }

    /// Puts a file into a drop. `name` is its place there, with `/` between folders.
    pub fn put(&self, drop: &str, name: &str, file: &mut impl Read, length: u64) -> io::Result<()> {
        let request = format!("put {drop} {} {length}", base64_encode(name.as_bytes()));
        let mut stream = self.ask(&request, PATIENCE)?;
        let sent = io::copy(&mut file.take(length), &mut stream)?;
        if sent != length {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "the file got shorter while it was read"));
        }
        let answer = Self::answer(stream)?;
        if answer == "ok" { Ok(()) } else { Err(refused(&answer)) }
    }

    pub fn folder(&self, drop: &str, name: &str) -> io::Result<()> {
        self.expect(&format!("folder {drop} {}", base64_encode(name.as_bytes())), "ok")
    }

    /// Shows the helper's window under the guest's pointer, for the press that starts the drag.
    /// False where a press couldn't reach it, like the lock screen: nothing is shown then.
    pub fn drag(&self, drop: &str) -> io::Result<bool> {
        match Self::answer(self.ask(&format!("drag {drop}"), SOON)?)?.as_str() {
            "shown" => Ok(true),
            "covered" => Ok(false),
            answer => Err(refused(answer)),
        }
    }

    /// How the drag stands once it has got as far as `until`, or when the time is up.
    pub fn wait(&self, until: Until, time: Duration) -> io::Result<DragState> {
        let what = match until {
            Until::Started => "started",
            Until::Ended => "ended",
        };
        let stream = self.ask(&format!("wait {what} {}", time.as_millis()), time + AFTER_A_WAIT)?;
        let answer = Self::answer(stream)?;
        DragState::from_word(&answer).ok_or_else(|| refused(&answer))
    }

    /// Moves a drop that had no drag to the guest's Desktop.
    pub fn keep(&self, drop: &str) -> io::Result<()> {
        self.expect(&format!("keep {drop}"), "desktop")
    }

    /// Forgets a drop. A drag of it that has started ends when the guest's pointer next moves.
    pub fn cancel(&self, drop: &str) -> io::Result<()> {
        self.expect(&format!("cancel {drop}"), "ok")
    }

    /// What a drag in the guest carries, if there is one under its pointer and it has files. The
    /// helper looks for as long as `time`.
    pub fn catch(&self, time: Duration) -> io::Result<Option<Vec<Entry>>> {
        let stream = self.ask(&format!("catch {}", time.as_millis()), time + AFTER_A_WAIT)?;
        let mut reader = BufReader::new(stream);
        match read_capped_line(&mut reader, LONGEST_LINE)?.as_deref() {
            Some("files") => {}
            Some("none") => return Ok(None),
            answer => return Err(refused(answer.unwrap_or_default())),
        }
        let mut entries = Vec::new();
        while let Some(line) = read_capped_line(&mut reader, LONGEST_LINE)? {
            if entries.len() == MOST_ENTRIES {
                return Err(ErrorKind::InvalidData.into());
            }
            entries.push(Entry::from_line(&line).ok_or(ErrorKind::InvalidData)?);
        }
        Ok(Some(entries))
    }

    /// Copies one file of the last drag caught into `to`, and says how long it was. The file is no
    /// longer than `listed`, the size the catch gave it, and the copy is made in pieces, between
    /// which `stop` is looked at and the time the whole may take, which grows with the size, is.
    /// `Interrupted` when `stop` is set.
    pub fn get(&self, name: &str, listed: u64, to: &mut impl Write, stop: &AtomicBool) -> io::Result<u64> {
        let stream = self.ask(&format!("get {}", base64_encode(name.as_bytes())), PATIENCE)?;
        let mut reader = BufReader::new(stream);
        let line = read_capped_line(&mut reader, LONGEST_LINE)?.unwrap_or_default();
        let length = line.trim_end().strip_prefix("ok ").and_then(|length| length.parse::<u64>().ok());
        let length = length.ok_or_else(|| refused(line.trim_end()))?;
        if length > listed {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "The guest sent a longer file than it listed.",
            ));
        }
        let end = Instant::now() + PATIENCE + Duration::from_secs(length / SLOWEST_BYTES_PER_SECOND);
        let mut piece = vec![0; COPY_PIECE];
        let mut done = 0;
        while done < length {
            if stop.load(Ordering::Relaxed) {
                return Err(ErrorKind::Interrupted.into());
            }
            if Instant::now() > end {
                return Err(ErrorKind::TimedOut.into());
            }
            let wanted = (length - done).min(COPY_PIECE as u64) as usize;
            let read = reader.read(&mut piece[..wanted])?;
            if read == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            to.write_all(&piece[..read])?;
            done += read as u64;
        }
        Ok(length)
    }
}

fn unpacked(name: &str) -> Option<String> {
    String::from_utf8(base64_decode(name)?).ok()
}
