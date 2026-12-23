//! A connected helper: the commands on their way to it, and the answers that come back in any order.

use super::{Done, numbered, parse_done};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How a line went out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Whole,
    /// Nothing of it: the time to begin had passed.
    Late,
    /// Nothing of it: the connection had ended.
    Gone,
    /// Perhaps some of it. The connection is closed.
    Cut,
}

/// The connection itself.
pub trait Wire: Send + Sync {
    /// Sends a line whole, one at a time, if that can begin by then.
    fn send(&self, line: &str, begin_by: Instant) -> Sent;
    /// Ends every read and write under way, and all later ones.
    fn close(&self);
}

/// What became of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    Done {
        code: i32,
        output: String,
    },
    /// It never went out, for want of time.
    Late,
    /// It never went out, as the helper had gone.
    NotThere,
    /// It went out, and its time ran out.
    NoAnswer,
    /// It went out, and then the helper went.
    Lost,
}

pub struct Link<W> {
    pub session: u32,
    /// `DOMAIN\user`, looked up before anything runs, so an answer never waits for it.
    pub account: String,
    pub logon: Option<u64>,
    pub wire: W,
    asks: Mutex<Asks>,
}

#[derive(Default)]
struct Asks {
    last: u64,
    waiting: HashMap<u64, Sender<Done>>,
    has_ended: bool,
}

impl<W: Wire> Link<W> {
    pub fn new(session: u32, account: String, logon: Option<u64>, wire: W) -> Self {
        Self { session, account, logon, wire, asks: Mutex::default() }
    }

    /// Sends a command and waits for its answer: for `patience` from when it went out, and never past
    /// `until`.
    pub fn ask(&self, command: &str, patience: Duration, until: Instant) -> Asked {
        let Some((number, answer)) = self.open() else { return Asked::NotThere };
        let sent = self.wire.send(&numbered(command, number), until);
        let asked = match sent {
            Sent::Whole => {
                let wait = patience.min(until.saturating_duration_since(Instant::now()));
                match answer.recv_timeout(wait) {
                    Ok(Done { code, output, .. }) => Asked::Done { code, output },
                    Err(RecvTimeoutError::Timeout) => Asked::NoAnswer,
                    Err(RecvTimeoutError::Disconnected) => Asked::Lost,
                }
            }
            Sent::Late => Asked::Late,
            Sent::Gone => Asked::NotThere,
            Sent::Cut => Asked::Lost,
        };
        // An answer that still comes finds nobody, and is passed over.
        self.asks().waiting.remove(&number);
        asked
    }

    /// Takes a line of the helper's. Anything but the answer to something asked is passed over.
    pub fn take_line(&self, line: &str) {
        let Some(done) = parse_done(line) else { return };
        let waiting = self.asks().waiting.remove(&done.number);
        if let Some(waiting) = waiting {
            let _ = waiting.send(done);
        }
    }

    /// Closes the connection and fails all that wait on it.
    pub fn end(&self) {
        let mut asks = self.asks();
        asks.has_ended = true;
        asks.waiting.clear();
        drop(asks);
        self.wire.close();
    }

    fn open(&self) -> Option<(u64, Receiver<Done>)> {
        let mut asks = self.asks();
        if asks.has_ended {
            return None;
        }
        asks.last += 1;
        let number = asks.last;
        let (send, receive) = channel();
        asks.waiting.insert(number, send);
        Some((number, receive))
    }

    fn asks(&self) -> MutexGuard<'_, Asks> {
        self.asks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
