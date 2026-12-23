//! Which session gets the console's work, and when. `console.ps1` sets up the display for whoever is
//! at Windows' console: a session gets one turn each time it comes there, as a second one makes the
//! screen flicker and none leaves the user on the wrong display.
//!
//! Two things tell of the same arrival, in either order: Windows, and the hello of the session's
//! helper, which has to be there to do the work. This only decides; [`super::hub`] asks it with its
//! own lock held, so a session counts as busy from the moment it is given its turn.

/// One run of the console's work, which counts as under way until [`Turns::ended`] has its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub number: u64,
    pub session: u32,
    /// For the log.
    pub why: &'static str,
}

const SIGNED_IN: &str = "signed in";
const CAME: &str = "came to the console";
const NEXT_HELPER: &str = "the helper before it went";

enum Stands {
    /// For a helper to do the work, and why there is work.
    Waiting(&'static str),
    /// The turn's number.
    Given(u64),
    /// It was there before this service was, so an earlier one saw to it.
    Settled,
}

/// A session's stay at the console. The logon tells two users of the same session number apart; it is
/// unknown while nobody is signed in.
struct Stay {
    session: u32,
    logon: Option<u64>,
    stands: Stands,
}

#[derive(Default)]
pub struct Turns {
    last: u64,
    now: Option<Stay>,
    under_way: Vec<(u64, u32)>,
}

impl Turns {
    /// A helper said hello.
    pub fn hello(&mut self, session: u32, logon: Option<u64>, first: bool, at_console: bool) -> Option<Turn> {
        if !at_console {
            return None;
        }
        if let Some(stay) = self.stay_of(session, logon) {
            let Stands::Waiting(why) = stay.stands else { return None };
            return Some(self.give(session, logon, why));
        }
        if first {
            return Some(self.give(session, logon, SIGNED_IN));
        }
        self.now = Some(Stay { session, logon, stands: Stands::Settled });
        None
    }

    /// Windows says that a session came to the console.
    pub fn arrived(&mut self, session: u32, logon: Option<u64>, has_helper: bool) -> Option<Turn> {
        let why = match self.stay_of(session, logon).map(|stay| &stay.stands) {
            Some(Stands::Waiting(why)) => why,
            Some(_) => return None,
            None => CAME,
        };
        if has_helper {
            return Some(self.give(session, logon, why));
        }
        self.now = Some(Stay { session, logon, stands: Stands::Waiting(why) });
        None
    }

    /// Windows says that a session left the console. What it says of one that another has followed
    /// already comes late, and changes nothing.
    pub fn left(&mut self, session: u32) {
        self.now.take_if(|stay| stay.session == session);
    }

    /// Whether a turn is still for the stay it was given for. One that waited behind another
    /// session's work may not be.
    pub fn is_due(&self, turn: &Turn) -> bool {
        matches!(self.now, Some(Stay { stands: Stands::Given(number), .. }) if number == turn.number)
    }

    /// A turn is over. One whose helper went before it answered goes to the session's next helper,
    /// unless the session left the console or was given a newer turn since.
    pub fn ended(&mut self, turn: &Turn, is_lost: bool, has_helper: bool, at_console: bool) -> Option<Turn> {
        self.under_way.retain(|&(number, _)| number != turn.number);
        if !is_lost || !self.is_due(turn) {
            return None;
        }
        let stay = self.now.as_mut()?;
        stay.stands = Stands::Waiting(NEXT_HELPER);
        let logon = stay.logon;
        (has_helper && at_console).then(|| self.give(turn.session, logon, NEXT_HELPER))
    }

    pub fn is_busy(&self, session: u32) -> bool {
        self.under_way.iter().any(|&(_, its)| its == session)
    }

    /// The stay that is on, if it is this session's, with this user.
    fn stay_of(&self, session: u32, logon: Option<u64>) -> Option<&Stay> {
        let is_same = |stay: &&Stay| {
            stay.session == session && (stay.logon == logon || stay.logon.is_none() || logon.is_none())
        };
        self.now.as_ref().filter(is_same)
    }

    fn give(&mut self, session: u32, logon: Option<u64>, why: &'static str) -> Turn {
        self.last += 1;
        self.now = Some(Stay { session, logon, stands: Stands::Given(self.last) });
        self.under_way.push((self.last, session));
        Turn { number: self.last, session, why }
    }
}
