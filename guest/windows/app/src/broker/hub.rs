//! The connected helpers, one a session, and whoever waits for one: a request whose session has none
//! yet, or whose session is still at the console's work.

use super::link::{Link, Wire};
use super::turns::{Turn, Turns};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub struct Hub<W> {
    state: Mutex<State<W>>,
    /// Told of every change a request may be waiting for.
    changed: Condvar,
    launch_wait: Duration,
    console_wait: Duration,
}

struct State<W> {
    is_shut: bool,
    helpers: HashMap<u32, Arc<Link<W>>>,
    launches: HashMap<u32, Arc<Launch>>,
    turns: Turns,
}

/// A helper that was started and has to connect. All who want that session's helper wait on the same.
struct Launch {
    until: Instant,
    failed: OnceLock<String>,
}

/// Why a request has no helper to go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoHelper {
    Late,
    Because(String),
}

/// What a turn finds in its session.
pub enum Found<W> {
    Helper(Arc<Link<W>>),
    Nobody,
    /// The session left the console, or got a newer turn.
    NotDue,
}

impl<W: Wire> Hub<W> {
    pub fn new(launch_wait: Duration, console_wait: Duration) -> Self {
        let state = State {
            is_shut: false,
            helpers: HashMap::new(),
            launches: HashMap::new(),
            turns: Turns::default(),
        };
        Self { state: Mutex::new(state), changed: Condvar::new(), launch_wait, console_wait }
    }

    fn state(&self) -> MutexGuard<'_, State<W>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a helper that is who it should be, in place of the one its session had. Gives the turn at
    /// the console it brings, and is false once this is shut.
    pub fn take(&self, link: &Arc<Link<W>>, is_first: bool, at_console: bool) -> (bool, Option<Turn>) {
        let mut state = self.state();
        if state.is_shut {
            return (false, None);
        }
        let before = state.helpers.insert(link.session, Arc::clone(link));
        state.launches.remove(&link.session);
        let turn = state.turns.hello(link.session, link.logon, is_first, at_console);
        drop(state);
        self.changed.notify_all();
        if let Some(before) = before {
            before.end();
        }
        (true, turn)
    }

    /// A helper's connection ended. False when it wasn't its session's helper any more.
    pub fn gone(&self, link: &Arc<Link<W>>) -> bool {
        let mut state = self.state();
        let is_its = state.helpers.get(&link.session).is_some_and(|its| Arc::ptr_eq(its, link));
        if is_its {
            state.helpers.remove(&link.session);
        }
        drop(state);
        self.changed.notify_all();
        link.end();
        is_its
    }

    /// The session's helper, once its session is done with the console's work or has had its time for
    /// it. With no helper there, `start` is to start one, but not while one is on its way already.
    /// `start` runs with no lock held.
    pub fn reach(
        &self,
        session: u32,
        until: Instant,
        start: impl FnOnce() -> Result<(), String>,
    ) -> Result<Arc<Link<W>>, NoHelper> {
        let because = |why: &str| Err(NoHelper::Because(why.to_owned()));
        let mut start = Some(start);
        let mut launch: Option<Arc<Launch>> = None;
        let mut console_until = None;
        let mut state = self.state();
        loop {
            let now = Instant::now();
            if state.is_shut {
                return because("the service is stopping");
            }
            if now >= until {
                return Err(NoHelper::Late);
            }
            let wake = if let Some(helper) = state.helpers.get(&session) {
                let console_until = *console_until.get_or_insert(now + self.console_wait);
                if !state.turns.is_busy(session) || now >= console_until {
                    return Ok(Arc::clone(helper));
                }
                console_until
            } else if let Some(launch) = &launch {
                if let Some(why) = launch.failed.get() {
                    return because(why);
                }
                if now >= launch.until {
                    state.forget(session, launch);
                    return because("its helper was started and didn't connect");
                }
                if !state.launches.get(&session).is_some_and(|its| Arc::ptr_eq(its, launch)) {
                    return because("its helper connected and went away again");
                }
                launch.until
            } else if let Some(others) = state.launches.get(&session).filter(|its| now < its.until) {
                launch = Some(Arc::clone(others));
                continue;
            } else {
                let Some(start) = start.take() else { return because("its helper went away") };
                let new = Arc::new(Launch { until: now + self.launch_wait, failed: OnceLock::new() });
                state.launches.insert(session, Arc::clone(&new));
                drop(state);
                let started = start();
                state = self.state();
                if let Err(why) = started {
                    let _ = new.failed.set(why);
                    state.forget(session, &new);
                    self.changed.notify_all();
                }
                launch = Some(new);
                continue;
            };
            let wait = wake.min(until).saturating_duration_since(now);
            state = self.changed.wait_timeout(state, wait).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Every connected helper.
    pub fn all(&self) -> Vec<Arc<Link<W>>> {
        self.state().helpers.values().cloned().collect()
    }

    /// The sessions that have a helper.
    pub fn sessions(&self) -> Vec<u32> {
        self.state().helpers.keys().copied().collect()
    }

    pub fn arrived(&self, session: u32, logon: Option<u64>) -> Option<Turn> {
        let mut state = self.state();
        let has_helper = state.helpers.contains_key(&session);
        state.turns.arrived(session, logon, has_helper)
    }

    pub fn left(&self, session: u32) {
        self.state().turns.left(session);
    }

    /// Whom a turn that is about to run goes to.
    pub fn find(&self, turn: &Turn) -> Found<W> {
        let state = self.state();
        if state.is_shut || !state.turns.is_due(turn) {
            return Found::NotDue;
        }
        state.helpers.get(&turn.session).map_or(Found::Nobody, |helper| Found::Helper(Arc::clone(helper)))
    }

    /// A turn is over, and its session is free again unless it gets another turn, which this gives.
    pub fn ended(&self, turn: &Turn, is_lost: bool, at_console: bool) -> Option<Turn> {
        let mut state = self.state();
        let has_helper = !state.is_shut && state.helpers.contains_key(&turn.session);
        let next = state.turns.ended(turn, is_lost, has_helper, at_console);
        drop(state);
        self.changed.notify_all();
        next
    }

    /// Ends every connection and every wait, and takes no more helpers.
    pub fn shut(&self) {
        let mut state = self.state();
        state.is_shut = true;
        state.launches.clear();
        let helpers = std::mem::take(&mut state.helpers);
        drop(state);
        self.changed.notify_all();
        for helper in helpers.values() {
            helper.end();
        }
    }
}

impl<W> State<W> {
    fn forget(&mut self, session: u32, launch: &Arc<Launch>) {
        if self.launches.get(&session).is_some_and(|its| Arc::ptr_eq(its, launch)) {
            self.launches.remove(&session);
        }
    }
}
