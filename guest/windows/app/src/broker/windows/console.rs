//! The console's work: `console.ps1`, run by the helper of the session at Windows' console each time a
//! session comes there. Windows' word of that comes in the service's control handler, and a helper's
//! hello on the thread that reads its answers, and neither may wait for the script, so two threads of
//! this module do the rest: one asks Windows who came, the other runs the script, for one session at a
//! time.

use super::super::hub::Found;
use super::super::link::Asked;
use super::super::turns::Turn;
use super::super::{append_log, decode, file_arguments};
use super::running::Running;
use super::who::{Token, is_console};
use guesthouse_basics::text::shown_short;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const SCRIPT: &str = "console.ps1";
const SCRIPT_MS: u64 = 120_000;
/// How much longer than its own time the script's answer is waited for.
const SPARE: Duration = Duration::from_secs(5);
/// The most of what the script said that is logged. What a session's program says is no more to be
/// trusted here than anywhere else.
const MOST_SAID: usize = 4000;

pub enum Move {
    Came(u32),
    Went(u32),
    Stop,
}

/// Where the two threads are told what there is to do. Telling them never waits.
pub struct Console {
    moves: Sender<Move>,
    turns: Sender<Option<Turn>>,
}

/// What the threads wait on.
pub struct Work {
    moves: Receiver<Move>,
    turns: Receiver<Option<Turn>>,
}

impl Console {
    pub fn new() -> (Self, Work) {
        let (moves, moves_come) = channel();
        let (turns, turns_come) = channel();
        (Self { moves, turns }, Work { moves: moves_come, turns: turns_come })
    }

    pub fn came(&self, session: u32) {
        let _ = self.moves.send(Move::Came(session));
    }

    pub fn went(&self, session: u32) {
        let _ = self.moves.send(Move::Went(session));
    }

    /// Runs a turn once the ones before it are over. Its session is busy from when it was given.
    pub fn give(&self, turn: Option<Turn>) {
        if turn.is_some() {
            let _ = self.turns.send(turn);
        }
    }

    pub fn stop(&self) {
        let _ = self.moves.send(Move::Stop);
        let _ = self.turns.send(None);
    }
}

impl Work {
    /// Starts both threads, which end at [`Console::stop`].
    pub fn start(self, running: &std::sync::Arc<Running>) -> std::io::Result<()> {
        let Self { moves, turns } = self;
        let its = std::sync::Arc::clone(running);
        std::thread::Builder::new().spawn(move || follow(&its, &moves))?;
        let its = std::sync::Arc::clone(running);
        std::thread::Builder::new().spawn(move || run_turns(&its, &turns))?;
        Ok(())
    }
}

fn follow(running: &Running, moves: &Receiver<Move>) {
    while let Ok(told) = moves.recv() {
        match told {
            Move::Came(session) => {
                // Nobody may be signed in there yet.
                let logon = Token::of_session(session).ok().and_then(|user| user.logon());
                running.console.give(running.hub.arrived(session, logon));
            }
            Move::Went(session) => running.hub.left(session),
            Move::Stop => return,
        }
    }
}

fn run_turns(running: &Running, turns: &Receiver<Option<Turn>>) {
    while let Ok(Some(turn)) = turns.recv() {
        // However it ends, the session has to be free again.
        let is_lost = catch_unwind(AssertUnwindSafe(|| run_turn(running, &turn))).unwrap_or(false);
        running.console.give(running.hub.ended(&turn, is_lost, is_console(turn.session)));
    }
}

/// Runs the script for a turn. Gives whether the turn was lost with its helper.
fn run_turn(running: &Running, turn: &Turn) -> bool {
    let script = running.program.join(SCRIPT);
    if !script.is_file() {
        return false;
    }
    let helper = match running.hub.find(turn) {
        Found::Helper(helper) => helper,
        Found::Nobody => return true,
        Found::NotDue => return false,
    };
    let time = Duration::from_millis(SCRIPT_MS) + SPARE;
    let command = format!("run {SCRIPT_MS} {} -", file_arguments(&script.display().to_string()));
    let asked = helper.ask(&command, time, Instant::now() + time);
    let (said, is_lost) = match asked {
        Asked::Done { code, output } => {
            let said = one_line(&decode(&output).unwrap_or_default());
            (if code == 0 { said } else { format!("{said} (exit code {code})") }, false)
        }
        Asked::Late | Asked::NoAnswer => ("no answer in time".to_owned(), false),
        Asked::NotThere | Asked::Lost => ("its helper went before it answered".to_owned(), true),
    };
    let line = format!("{} session {}, {}: {said}", crate::stamp::now(), turn.session, turn.why);
    append_log(&running.data.join("cap").join("console.log"), &line);
    is_lost
}

/// What a script wrote as a part of one line of the log, so it can't pass for lines of its own.
fn one_line(said: &str) -> String {
    let lines: Vec<&str> = said.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    shown_short(&lines.join("; "), MOST_SAID)
}
