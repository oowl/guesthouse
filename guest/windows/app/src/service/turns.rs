//! Which program is started as the agent next, and when. The agent is Guesthouse's program. That file
//! can be damaged or taken by a virus scanner, and the host mends a guest through its agent, so after a
//! few failures the service's own copy of the program does the agent's work until the file is another.
//!
//! There is no Windows in this, only what the service saw.

use std::time::{Duration, SystemTime};

/// How often the service looks at all it keeps going.
pub const LOOK: Duration = Duration::from_secs(3);
/// A run longer than this was a good one, however it ended.
pub const STEADY: Duration = Duration::from_secs(60);
/// The longest wait before a start.
pub const LONGEST: Duration = Duration::from_secs(60);
/// How many failures in a row make the program give way.
const TRIES: u32 = 3;

/// What tells one version of a file from the next, as the agent itself looks for it: when it was
/// changed, and its length.
pub type Stamp = (SystemTime, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runs {
    /// `guesthouse-guest.exe`.
    Program,
    /// The file the service itself runs from.
    OwnCopy,
}

#[derive(Debug, Default)]
pub struct Turns {
    /// The program's file as it was at the last pick, or `None` for no file.
    file: Option<Stamp>,
    /// How often that file has failed in a row.
    failed: u32,
    /// How many ends in a row the next wait is counted from, whichever of the two it was.
    in_a_row: u32,
}

impl Turns {
    /// Which to start, given the program's file as it is now.
    pub fn pick(&mut self, file: Option<Stamp>) -> Runs {
        if file != self.file {
            self.file = file;
            self.failed = 0;
        }
        if file.is_none() || self.failed >= TRIES { Runs::OwnCopy } else { Runs::Program }
    }

    /// The agent ended by itself after running this long. Gives the wait before the next start. The
    /// file is the program's as it is now: the agent ends with 0 for a file that changed, so 0 with the
    /// file as it was is some other program's, and a failure like the rest.
    pub fn ended(&mut self, runs: Runs, code: i32, ran: Duration, file: Option<Stamp>) -> Duration {
        if code == 0 && (file != self.file || ran > STEADY) {
            self.in_a_row = 0;
            self.forget(runs);
            return Duration::ZERO;
        }
        if ran > STEADY {
            self.in_a_row = 0;
            self.forget(runs);
        } else if runs == Runs::Program {
            self.failed += 1;
        }
        self.in_a_row = self.in_a_row.saturating_add(1);
        Duration::from_secs(1 << self.in_a_row.min(6)).min(LONGEST)
    }

    /// Windows didn't start it. The program is tried again at the next look, so its turns are soon
    /// over. When the own copy can't be started either, the program gets one more try after the wait,
    /// as what kept it from starting may be over, and the own copy is next again if it isn't.
    pub fn refused(&mut self, runs: Runs) -> Duration {
        match runs {
            Runs::Program => {
                self.failed += 1;
                LOOK
            }
            Runs::OwnCopy => {
                self.failed = self.failed.min(TRIES - 1);
                LONGEST
            }
        }
    }

    /// A good run clears the program's failures only when it was the program's.
    fn forget(&mut self, runs: Runs) {
        if runs == Runs::Program {
            self.failed = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Duration = Duration::from_secs(1);
    const LONG: Duration = Duration::from_secs(61);

    fn file(version: u64) -> Option<Stamp> {
        Some((SystemTime::UNIX_EPOCH + Duration::from_secs(version), 1000))
    }

    /// Picks and has what was picked end with 1, after this long.
    fn fail(turns: &mut Turns, file: Option<Stamp>, ran: Duration) -> (Runs, u64) {
        let runs = turns.pick(file);
        (runs, turns.ended(runs, 1, ran, file).as_secs())
    }

    #[test]
    fn each_failure_in_a_row_doubles_the_wait() {
        let mut turns = Turns::default();
        let waits: Vec<u64> = (0..7).map(|_| fail(&mut turns, file(1), QUICK).1).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60]);
        for _ in 0..100 {
            assert_eq!(fail(&mut turns, file(1), QUICK).1, 60);
        }
    }

    #[test]
    fn a_new_program_starts_at_once_and_with_a_clean_slate() {
        let mut turns = Turns::default();
        fail(&mut turns, file(1), QUICK);
        fail(&mut turns, file(1), QUICK);
        assert_eq!(turns.pick(file(1)), Runs::Program);
        assert_eq!(turns.ended(Runs::Program, 0, QUICK, file(2)), Duration::ZERO);
        assert_eq!(fail(&mut turns, file(2), QUICK), (Runs::Program, 2));
        assert_eq!(fail(&mut turns, file(2), QUICK), (Runs::Program, 4));
    }

    #[test]
    fn an_end_after_a_long_run_counts_as_the_first() {
        let mut turns = Turns::default();
        fail(&mut turns, file(1), QUICK);
        fail(&mut turns, file(1), QUICK);
        assert_eq!(fail(&mut turns, file(1), LONG), (Runs::Program, 2));
        assert_eq!(fail(&mut turns, file(1), QUICK), (Runs::Program, 4));
        assert_eq!(turns.pick(file(1)), Runs::Program, "one failure since the long run");
    }

    #[test]
    fn three_quick_failures_give_way_to_the_own_copy() {
        let mut turns = Turns::default();
        for _ in 0..3 {
            assert_eq!(fail(&mut turns, file(1), QUICK).0, Runs::Program);
        }
        assert_eq!(turns.pick(file(1)), Runs::OwnCopy);
    }

    #[test]
    fn a_refused_start_is_a_failure_and_is_tried_again_at_the_next_look() {
        let mut turns = Turns::default();
        for _ in 0..3 {
            assert_eq!(turns.pick(file(1)), Runs::Program);
            assert_eq!(turns.refused(Runs::Program), LOOK);
        }
        assert_eq!(turns.pick(file(1)), Runs::OwnCopy);
        assert_eq!(turns.refused(Runs::OwnCopy), LONGEST);
    }

    /// Neither may be given up for good while there is no agent.
    #[test]
    fn when_neither_starts_they_take_turns() {
        let mut turns = Turns::default();
        for _ in 0..3 {
            turns.pick(file(1));
            turns.refused(Runs::Program);
        }
        for _ in 0..3 {
            assert_eq!(turns.pick(file(1)), Runs::OwnCopy);
            turns.refused(Runs::OwnCopy);
            assert_eq!(turns.pick(file(1)), Runs::Program);
            turns.refused(Runs::Program);
        }
        assert_eq!(turns.pick(None), Runs::OwnCopy);
        turns.refused(Runs::OwnCopy);
        assert_eq!(turns.pick(None), Runs::OwnCopy, "there is no program to try");
    }

    #[test]
    fn the_own_copy_runs_until_the_file_is_another() {
        let mut turns = Turns::default();
        for _ in 0..3 {
            fail(&mut turns, file(1), QUICK);
        }
        assert_eq!(fail(&mut turns, file(1), QUICK).0, Runs::OwnCopy);
        assert_eq!(fail(&mut turns, file(1), LONG).0, Runs::OwnCopy);
        assert_eq!(turns.pick(file(1)), Runs::OwnCopy, "its long run says nothing for the program");
        assert_eq!(turns.ended(Runs::OwnCopy, 0, QUICK, file(2)), Duration::ZERO);
        assert_eq!(turns.pick(file(2)), Runs::Program);
    }

    #[test]
    fn with_no_file_the_own_copy_runs_at_once_until_it_is_back() {
        let mut turns = Turns::default();
        assert_eq!(turns.pick(None), Runs::OwnCopy);
        assert_eq!(turns.ended(Runs::OwnCopy, 0, QUICK, file(1)), Duration::ZERO);
        assert_eq!(turns.pick(file(1)), Runs::Program);
        // Taken away and put back as it was.
        assert_eq!(turns.ended(Runs::Program, 0, QUICK, None), Duration::ZERO);
        assert_eq!(turns.pick(None), Runs::OwnCopy);
        assert_eq!(turns.pick(file(1)), Runs::Program);
    }

    /// Some other program under the agent's name, that ends with 0 at once each time.
    #[test]
    fn an_end_with_0_and_no_new_file_is_a_failure() {
        let mut turns = Turns::default();
        for _ in 0..3 {
            assert_eq!(turns.pick(file(1)), Runs::Program);
            assert!(turns.ended(Runs::Program, 0, QUICK, file(1)) > Duration::ZERO);
        }
        assert_eq!(turns.pick(file(1)), Runs::OwnCopy);
    }
}
