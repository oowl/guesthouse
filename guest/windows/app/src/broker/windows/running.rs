//! The broker while its pipes are there: a thread listens on each, and each connection has a thread
//! of its own. All of it ends with [`Running::stop`].

use super::super::hub::Hub;
use super::super::limits::{Allowance, Place, Places};
use super::super::lines::{Lines, NoLine};
use super::super::link::Link;
use super::super::{LAUNCH_MS, READY_MS, parse_hello};
use super::console::Console;
use super::pipe::{CONTROL_RULES, Pipe, SESSION_RULES};
use super::rendezvous::Names;
use super::requests::{self, MOST_DONE};
use super::sys::Event;
use super::who::{Token, account_name, is_console};
use super::{Log, lock};
use std::collections::HashMap;
use std::io::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a client has for its whole first line.
pub const FIRST_LINE: Duration = Duration::from_secs(10);
const MOST_HELLO: usize = 256;
/// Connections that haven't shown yet whose they are, which anyone signed in can make: in all, and
/// from one session.
const MOST_NEW: usize = 32;
const MOST_NEW_EACH: usize = 2;
const MOST_REQUESTS: usize = 16;
/// How long to wait before trying again when Windows gives no pipe.
const AGAIN: Duration = Duration::from_secs(2);

pub struct Running {
    pub names: Names,
    /// Guesthouse's own folder, and the one its logs are in.
    pub program: PathBuf,
    pub data: PathBuf,
    pub log: Log,
    pub hub: Hub<Pipe>,
    pub console: Console,
    stop: Event,
    is_broken: AtomicBool,
    /// How much each session's programs may still have logged.
    allowed: Mutex<HashMap<u32, Allowance>>,
}

/// Serves one client; the second is for the session it comes from.
type Serve = fn(&Arc<Running>, Pipe, u32, Place);

struct Listener {
    name: String,
    rules: &'static str,
    places: Arc<Places>,
    serve: Serve,
}

impl Running {
    /// Makes both pipes and listens on them. Their names are for the caller to tell. A name that
    /// anyone has already fails this.
    pub fn start(names: Names, program: PathBuf, data: PathBuf, log: Log) -> Result<Arc<Self>> {
        let sessions = Pipe::create(&names.session, SESSION_RULES, true)?;
        let requests = Pipe::create(&names.control, CONTROL_RULES, true)?;
        let (console, work) = Console::new();
        let wait = |ms: i32| Duration::from_millis(u64::from(ms.unsigned_abs()));
        let running = Arc::new(Self {
            names,
            program,
            data,
            log,
            hub: Hub::new(wait(LAUNCH_MS), wait(READY_MS)),
            console,
            stop: Event::new()?,
            is_broken: AtomicBool::new(false),
            allowed: Mutex::default(),
        });
        let for_sessions = Listener {
            name: running.names.session.clone(),
            rules: SESSION_RULES,
            places: Places::new(MOST_NEW, MOST_NEW_EACH),
            serve: serve_helper,
        };
        let for_requests = Listener {
            name: running.names.control.clone(),
            rules: CONTROL_RULES,
            places: Places::new(MOST_REQUESTS, MOST_REQUESTS),
            serve: |running, pipe, _, place| requests::serve(running, &pipe, place),
        };
        let started = work
            .start(&running)
            .and_then(|()| running.listen(for_sessions, sessions))
            .and_then(|()| running.listen(for_requests, requests));
        if started.is_err() {
            running.stop();
        }
        started.map(|()| running)
    }

    /// Ends the listeners, every connection and every wait. The threads go by themselves.
    pub fn stop(&self) {
        self.stop.set();
        self.hub.shut();
        self.console.stop();
    }

    /// Whether a listener ended by itself, which only a fault in here can do.
    pub fn is_broken(&self) -> bool {
        self.is_broken.load(Ordering::SeqCst)
    }

    /// Logs a line about a session, unless its programs have caused too many.
    pub fn say(&self, session: u32, what: &str) {
        let now = Instant::now();
        let left_out = lock(&self.allowed).entry(session).or_insert_with(|| Allowance::new(now)).take(now);
        match left_out {
            None => {}
            Some(0) => (self.log)(&format!("session {session}: {what}")),
            Some(count) => {
                (self.log)(&format!("session {session}: {what} ({count} lines before this left out)"))
            }
        }
    }

    fn listen(self: &Arc<Self>, listener: Listener, first: Pipe) -> Result<()> {
        let running = Arc::clone(self);
        std::thread::Builder::new().spawn(move || {
            let _watch = Watch(&running);
            listener.listen(&running, first);
        })?;
        Ok(())
    }
}

/// Says that a listener is gone, also when it panicked.
struct Watch<'a>(&'a Running);

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        if !self.0.stop.is_set() {
            self.0.is_broken.store(true, Ordering::SeqCst);
        }
    }
}

impl Listener {
    /// Until the stop. The next instance is made before the client on this one is served, so the name
    /// is never free, and a client always finds a pipe.
    fn listen(&self, running: &Arc<Running>, mut waiting: Pipe) {
        let mut has_trouble = false;
        loop {
            let has_client = match waiting.wait_for_client(&running.stop) {
                Ok(true) => true,
                Ok(false) => return,
                Err(error) => {
                    self.trouble(running, &mut has_trouble, &error);
                    if running.stop.is_set_by(Instant::now() + AGAIN) {
                        return;
                    }
                    false
                }
            };
            let next = loop {
                match Pipe::create(&self.name, self.rules, false) {
                    Ok(next) => break next,
                    Err(error) => self.trouble(running, &mut has_trouble, &error),
                }
                if running.stop.is_set_by(Instant::now() + AGAIN) {
                    return;
                }
            };
            let client = std::mem::replace(&mut waiting, next);
            if has_client {
                has_trouble = false;
                self.serve(running, client);
            }
        }
    }

    fn trouble(&self, running: &Running, has_trouble: &mut bool, error: &std::io::Error) {
        if !std::mem::replace(has_trouble, true) {
            (running.log)(&format!("the session broker can't listen for a moment: {error}"));
        }
    }

    /// Gives a client a thread. One past the most is closed at once.
    fn serve(&self, running: &Arc<Running>, client: Pipe) {
        // One that has gone again already has no session.
        let Ok(session) = client.client_session() else { return };
        let Some(place) = self.places.take(session) else {
            return running.say(session, "a connection was turned away: too many at once");
        };
        let serve = self.serve;
        let its = Arc::clone(running);
        let thread = std::thread::Builder::new().spawn(move || serve(&its, client, session, place));
        if let Err(error) = thread {
            running.say(session, &format!("a connection was turned away: no thread for it: {error}"));
        }
    }
}

/// Has a client show that it is its session's helper, and then reads its answers until it goes.
fn serve_helper(running: &Arc<Running>, pipe: Pipe, session: u32, place: Place) {
    let mut lines = Lines::new(MOST_HELLO);
    let (is_first, account, logon) = match admit(&pipe, &mut lines, session) {
        Ok(admitted) => admitted,
        Err(why) => return running.say(session, &format!("a connection was turned away: {why}")),
    };
    lines.allow(MOST_DONE);
    let link = Arc::new(Link::new(session, account_name(&account), logon, pipe));
    // Whatever ends this thread, the session has no helper after it.
    let gone = Gone { running, link: &link };
    let (is_taken, turn) = running.hub.take(&link, is_first, is_console(session));
    running.console.give(turn);
    drop(place);
    if !is_taken {
        return;
    }
    running
        .say(session, if is_first { "its helper connected, first" } else { "its helper connected, again" });
    let why = loop {
        match lines.next(&link.wire, None) {
            Ok(line) => link.take_line(&line),
            Err(why) => break why,
        }
    };
    let was_its = running.hub.gone(gone.link);
    if was_its {
        let too_long = if why == NoLine::TooLong { ": it sent too long a line" } else { "" };
        running.say(session, &format!("its helper is gone{too_long}"));
    }
}

struct Gone<'a> {
    running: &'a Running,
    link: &'a Arc<Link<Pipe>>,
}

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        self.running.hub.gone(self.link);
    }
}

/// Whether a client is the helper of the session Windows has it in: a program of the user who is
/// signed in there. What it says of itself decides only whether it is its first hello. Gives that, the
/// account and the sign-in.
fn admit(
    pipe: &Pipe,
    lines: &mut Lines,
    session: u32,
) -> std::result::Result<(bool, String, Option<u64>), String> {
    let line = lines.next(pipe, Some(Instant::now() + FIRST_LINE)).map_err(|why| match why {
        NoLine::Gone => "it went before it said hello",
        NoLine::Late => "it said nothing in time",
        NoLine::TooLong => "its first line is too long",
    })?;
    let is_first = parse_hello(&line).ok_or("its first line is no hello")?;
    let its = Token::of_client(pipe)
        .and_then(|client| client.account())
        .map_err(|error| format!("Windows didn't say whose it is: {error}"))?;
    let user =
        Token::of_session(session).map_err(|error| format!("nobody is signed in to its session: {error}"))?;
    let account = user.account().map_err(|error| format!("Windows didn't say who is signed in: {error}"))?;
    if its != account {
        return Err("it isn't run by the session's user".to_owned());
    }
    Ok((is_first, account, user.logon()))
}
