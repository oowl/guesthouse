// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a client holds down in the guest, and how the guest learns that nobody holds it any more.
//!
//! The guest's queue may be full just when a client goes. A key that is then not let go stays down for good,
//! so what is owed is tried again until the guest takes it, by the loop that serves the clients and between
//! all else it does.
//!
//! A machine has more than one socket for input, each with a thread of its own. What is owed is the machine's
//! and not the socket's, or a key let go late for one client would be let go under the finger of another.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use super::input::{MAX_INPUT_EVENTS_PER_RPC, is_stateful_button};
use crate::traits::{VmControlTarget, VmmInputEvent};

/// A guest that is only slow has room again soon. One that is paused may not have for hours.
const FIRST_PAUSE: Duration = Duration::from_millis(5);
const LONGEST_PAUSE: Duration = Duration::from_millis(250);
/// How long new input waits behind what is owed. A key that may come out wrong is better than none ever again.
const LONGEST_BLOCK: Duration = Duration::from_secs(1);

/// Linux evdev keycodes and canonical Kosm-Input button codes that are down.
#[derive(Clone, Default)]
pub(super) struct Held {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u32>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    fn press(&mut self, events: &[VmmInputEvent]) {
        for &event in events {
            match event {
                VmmInputEvent::Key { code, down: true } => {
                    self.keys.insert(code);
                }
                VmmInputEvent::Button { code, down: true } if is_stateful_button(code) => {
                    self.buttons.insert(code);
                }
                _ => {}
            }
        }
    }

    /// Follows events the guest has taken.
    pub(super) fn update(&mut self, events: &[VmmInputEvent]) {
        for event in events {
            match event {
                VmmInputEvent::Key { code, down: false } => {
                    self.keys.remove(code);
                }
                VmmInputEvent::Button { code, down: false } => {
                    self.buttons.remove(code);
                }
                _ => self.press(std::slice::from_ref(event)),
            }
        }
    }

    /// Takes out what these events let go, for a guest that didn't take them.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn take_released(&mut self, events: &[VmmInputEvent]) -> Self {
        let mut after = self.clone();
        after.update(events);
        let released = Self { keys: &self.keys - &after.keys, buttons: &self.buttons - &after.buttons };
        self.keys.retain(|code| after.keys.contains(code));
        self.buttons.retain(|code| after.buttons.contains(code));
        released
    }

    pub(super) fn releases(&self) -> Vec<VmmInputEvent> {
        let keys = self.keys.iter().map(|&code| VmmInputEvent::Key { code, down: false });
        keys.chain(self.buttons.iter().map(|&code| VmmInputEvent::Button { code, down: false })).collect()
    }
}

#[derive(Default)]
struct Owed {
    held: Held,
    /// Since when anything is.
    since: Option<Instant>,
    next_try: Option<Instant>,
    pause: Duration,
}

impl Owed {
    /// Nothing overtakes what is owed. The guest would take a key that is pressed again for one that never was
    /// let go, and a small batch may well find room where the many keys of a gone client don't.
    fn send(&mut self, vm: &dyn VmControlTarget, events: &[VmmInputEvent]) -> Result<(), String> {
        self.pay(vm);
        if self.since.is_some_and(|since| since.elapsed() < LONGEST_BLOCK) {
            return Err("the guest has yet to take keys that were let go".to_string());
        }
        vm.send_input(events)?;
        // What came through says more of these keys than what is owed, which must not let go what is held now.
        for event in events {
            match event {
                VmmInputEvent::Key { code, .. } => {
                    self.held.keys.remove(code);
                }
                VmmInputEvent::Button { code, .. } => {
                    self.held.buttons.remove(code);
                }
                _ => {}
            }
        }
        self.note_paid();
        Ok(())
    }

    fn note_paid(&mut self) {
        if self.held.is_empty() {
            self.since = None;
        }
    }

    fn let_go(&mut self, vm: &dyn VmControlTarget, held: Held) {
        if held.is_empty() {
            return;
        }
        self.held.keys.extend(held.keys);
        self.held.buttons.extend(held.buttons);
        self.since.get_or_insert_with(Instant::now);
        self.pay(vm);
        if !self.held.is_empty() {
            self.pause = FIRST_PAUSE;
            self.next_try = Some(Instant::now() + FIRST_PAUSE);
        }
    }

    fn pay(&mut self, vm: &dyn VmControlTarget) {
        for batch in self.held.releases().chunks(MAX_INPUT_EVENTS_PER_RPC - 1) {
            let batch = [batch, &[VmmInputEvent::Sync]].concat();
            if vm.send_input(&batch).is_err() {
                return;
            }
            self.held.update(&batch);
        }
        self.note_paid();
    }
}

/// The one order in which the input of all sockets reaches a VM's guest. Each VM with more than one socket has
/// one of these ([`VmControlTarget::input_order`]).
#[derive(Default)]
pub struct InputOrder(Mutex<Owed>);

/// The VM, for the one thread that takes a socket's input to it.
pub(super) struct InputTarget<'a> {
    pub(super) vm: &'a dyn VmControlTarget,
    order: Arc<InputOrder>,
}

impl<'a> InputTarget<'a> {
    pub(super) fn new(vm: &'a dyn VmControlTarget) -> Self {
        Self { vm, order: vm.input_order().unwrap_or_default() }
    }

    fn owed(&self) -> MutexGuard<'_, Owed> {
        self.order.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn send(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        self.owed().send(self.vm, events)
    }

    /// Tries it `tries` times more, `wait` apart, and then owes the guest what they would have let go.
    /// Nobody else's input gets in between, which could be the same key.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn send_or_owe(
        &self,
        events: &[VmmInputEvent],
        released: Held,
        tries: u32,
        wait: Duration,
    ) -> Result<(), String> {
        let mut owed = self.owed();
        let mut tried = owed.send(self.vm, events);
        for _ in 0..tries {
            if tried.is_ok() {
                break;
            }
            thread::sleep(wait);
            tried = owed.send(self.vm, events);
        }
        if tried.is_err() {
            owed.let_go(self.vm, released);
        }
        tried
    }

    /// Lets go what nobody holds any more, now or as soon as the guest takes it.
    pub(super) fn let_go(&self, held: Held) {
        self.owed().let_go(self.vm, held);
    }

    /// How long the thread may wait for its clients until it has to [`Self::settle`].
    pub(super) fn next_try(&self) -> Option<Duration> {
        let next = self.owed().next_try?;
        // A wait of no time at all would only spin until the moment comes.
        Some(next.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)))
    }

    /// Tries again to let go what is owed, once it is time for that.
    pub(super) fn settle(&self) {
        let mut owed = self.owed();
        if owed.next_try.is_none_or(|next| next > Instant::now()) {
            return;
        }
        owed.pay(self.vm);
        owed.pause = (owed.pause * 2).min(LONGEST_PAUSE);
        owed.next_try = (!owed.held.is_empty()).then(|| Instant::now() + owed.pause);
    }
}

#[cfg(test)]
mod tests {
    use super::VmmInputEvent::{Button, Key, Rel};
    use super::*;

    #[test]
    fn a_refused_batch_owes_only_what_it_would_have_let_go() {
        let mut held = Held::default();
        let key = |code, down| Key { code, down };
        held.update(&[key(30, true), key(42, true), key(48, true), Button { code: 0, down: true }]);
        held.update(&[key(48, false), Button { code: 3, down: true }]);
        // A tap that never reached the guest, and a key that is pressed again.
        let refused = [
            key(31, true),
            key(31, false),
            key(42, false),
            key(42, true),
            key(30, false),
            Rel { axis: 0, value: 1 },
        ];
        assert_eq!(held.take_released(&refused).releases(), [key(30, false)]);
        assert_eq!(held.releases(), [key(42, false), Button { code: 0, down: false }]);
    }
}
