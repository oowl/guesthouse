//! What keeps one session's programs from using up the service: places for connections, and lines in
//! the log.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Places for connections being served: so many in all, and so many for each session.
pub struct Places {
    most: usize,
    most_each: usize,
    taken: Mutex<Vec<u32>>,
}

/// A place taken, which is free again once this goes, however the thread that has it ends.
pub struct Place {
    places: Arc<Places>,
    session: u32,
}

impl Places {
    pub fn new(most: usize, most_each: usize) -> Arc<Self> {
        Arc::new(Self { most, most_each, taken: Mutex::new(Vec::new()) })
    }

    pub fn take(self: &Arc<Self>, session: u32) -> Option<Place> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let its = taken.iter().filter(|&&other| other == session).count();
        if taken.len() >= self.most || its >= self.most_each {
            return None;
        }
        taken.push(session);
        Some(Place { places: Arc::clone(self), session })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.places.taken.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = taken.iter().position(|&session| session == self.session) {
            taken.swap_remove(at);
        }
    }
}

/// How many log lines a session's programs may cause: some at once, and then one every few seconds.
/// Without this a program that connects over and over would push everything else out of the log.
pub struct Allowance {
    left: u32,
    since: Instant,
    left_out: u32,
}

impl Allowance {
    const MOST: u32 = 20;
    const ONE_MORE: Duration = Duration::from_secs(5);

    pub fn new(now: Instant) -> Self {
        Self { left: Self::MOST, since: now, left_out: 0 }
    }

    /// Whether a line may be written now, and if so how many were left out before it.
    pub fn take(&mut self, now: Instant) -> Option<u32> {
        let more = now.saturating_duration_since(self.since).as_secs() / Self::ONE_MORE.as_secs();
        let more = u32::try_from(more).unwrap_or(u32::MAX);
        if self.left.saturating_add(more) >= Self::MOST {
            (self.left, self.since) = (Self::MOST, now);
        } else {
            self.left += more;
            self.since += Self::ONE_MORE * more;
        }
        if self.left == 0 {
            self.left_out = self.left_out.saturating_add(1);
            return None;
        }
        self.left -= 1;
        Some(std::mem::take(&mut self.left_out))
    }
}
