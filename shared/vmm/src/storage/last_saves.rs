// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The end of a machine whose disk is slow, or never answers again.
//!
//! What the guest wrote last is safe only once each disk has been waited for and flushed. The storage behind
//! one may be gone, though, and a thread the kernel holds for it can't be called back. So everything that is
//! to be saved gets a thread of its own, all of it together one time limit, and the process ends after that and
//! says what it could not save. A dead disk then costs the others nothing. One that answers with an error is
//! the same to whoever starts the machine again, and ends the process in the same way.
//!
//! The clock starts when the end is asked for, and not when the vCPUs have ended. A guest resets a controller
//! that no longer answers, and then a vCPU waits for the dead disk too. That holds for whoever ends the machine,
//! the guest itself and a restart that failed among them, so what ends the vCPUs starts the clock.

use std::io;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// The app kills a machine 20 s after it has asked for its end.
const LIMIT: Duration = Duration::from_secs(15);
/// What the vCPUs get of that to end by themselves. The disks nobody waits for are saved then anyhow.
const VCPUS: Duration = Duration::from_secs(3);
/// The exit status of a machine that could not save everything: `EX_IOERR` of `sysexits.h`.
pub const EXIT_NOT_SAVED: i32 = 74;

/// What is saved, for the log, and how. It may wait for good, and says whether it is saved.
pub(crate) type Save = (String, Box<dyn FnOnce() -> bool + Send>);

struct State {
    waiting: Vec<Save>,
    /// What has not been saved, begun or not, or in vain.
    open: Vec<String>,
    /// How many have not ended.
    left: usize,
    asked: Option<Instant>,
    vcpus_ended: bool,
}

pub(crate) struct LastSaves {
    state: Mutex<State>,
    changed: Condvar,
    vcpus: Duration,
    limit: Duration,
    #[cfg(test)]
    no_more_threads: AtomicBool,
}

impl LastSaves {
    /// The thread that watches the clock is there from now on. When the end comes, the host may have none left.
    pub(crate) fn new(saves: Vec<Save>) -> io::Result<Arc<Self>> {
        let saves = Self::within(saves, VCPUS, LIMIT);
        saves.start_watch()?;
        Ok(saves)
    }

    /// Without a clock, until [`Self::start_watch`].
    pub(crate) fn within(saves: Vec<Save>, vcpus: Duration, limit: Duration) -> Arc<Self> {
        let open = saves.iter().map(|(name, _)| name.clone()).collect();
        let state = State { left: saves.len(), waiting: saves, open, asked: None, vcpus_ended: false };
        Arc::new(Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
            vcpus,
            limit,
            #[cfg(test)]
            no_more_threads: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn nothing() -> Arc<Self> {
        Self::within(Vec::new(), LIMIT, LIMIT)
    }

    #[cfg(test)]
    pub(crate) fn left(&self) -> Vec<String> {
        self.state().open.clone()
    }

    #[cfg(test)]
    pub(crate) fn is_asked(&self) -> bool {
        self.state().asked.is_some()
    }

    fn spawn(&self, name: &str, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
        #[cfg(test)]
        if self.no_more_threads.load(Ordering::SeqCst) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        thread::Builder::new().name(name.into()).spawn(work).map(drop)
    }

    fn start_watch(self: &Arc<Self>) -> io::Result<()> {
        let saves = Arc::clone(self);
        self.spawn("last-saves", move || {
            let asked = saves.changed.wait_while(saves.state(), |st| st.asked.is_none());
            drop(asked.unwrap_or_else(|e| e.into_inner()));
            if let Err(why) = saves.watch() {
                give_up(&why);
            }
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whoever ends the machine calls this first. From then on the process ends within the limit.
    pub(crate) fn end_is_asked(&self) {
        self.state().asked.get_or_insert_with(Instant::now);
        self.changed.notify_all();
    }

    /// Nothing comes from the guest any more, and saving begins. What finds no thread is saved before this
    /// returns.
    pub(crate) fn vcpus_have_ended(self: &Arc<Self>) {
        self.end_is_asked();
        self.state().vcpus_ended = true;
        self.changed.notify_all();
        self.begin();
        self.save_here();
    }

    /// Returns once everything is saved. If that takes too long or something can't be, the process ends first.
    pub(crate) fn wait(&self) {
        loop {
            let left = |st: &mut State| st.left != 0 && st.waiting.is_empty();
            let st = self.changed.wait_while(self.state(), left).unwrap_or_else(|e| e.into_inner());
            if st.left == 0 {
                return if !st.open.is_empty() {
                    give_up(&st.gave_up_on(&st.open.join(", ")));
                };
            }
            drop(st);
            self.save_here();
        }
    }

    /// Saves what found no thread. Only for the thread that ends the machine, never for the watch, which must
    /// not wait for a disk.
    fn save_here(&self) {
        loop {
            let Some(save) = self.state().waiting.pop() else { return };
            self.save(save);
        }
    }

    fn save(&self, (name, save): Save) {
        let saved = save();
        let mut st = self.state();
        st.left -= 1;
        if saved {
            st.open.retain(|open| *open != name);
        }
        self.changed.notify_all();
    }

    fn begin(self: &Arc<Self>) {
        let waiting = std::mem::take(&mut self.state().waiting);
        let mut no_thread = Vec::new();
        for save in waiting {
            let shared = Arc::new(Mutex::new(Some(save)));
            let take = |save: &Mutex<Option<Save>>| save.lock().unwrap_or_else(|e| e.into_inner()).take();
            let (saves, theirs) = (Arc::clone(self), Arc::clone(&shared));
            let begun = self.spawn("last-save", move || {
                if let Some(save) = take(&theirs) {
                    saves.save(save);
                }
            });
            if let Err(e) = begun {
                eprintln!("guesthouse-vmm: no thread for a last flush: {e}");
                no_thread.extend(take(&shared));
            }
        }
        // All at once: the watch and the thread that ends the machine may both be here, and the order stays.
        if !no_thread.is_empty() {
            self.state().waiting.append(&mut no_thread);
            self.changed.notify_all();
        }
    }

    /// An error says what the machine must not wait for any longer.
    fn watch(self: &Arc<Self>) -> Result<(), String> {
        let end = Instant::now() + self.limit;
        let st = self.changed.wait_timeout_while(self.state(), self.vcpus, |st| !st.vcpus_ended);
        drop(st.unwrap_or_else(|e| e.into_inner()));
        self.begin();
        let time = end.saturating_duration_since(Instant::now());
        let (st, _) = self
            .changed
            .wait_timeout_while(self.state(), time, |st| !st.vcpus_ended || st.left != 0)
            .unwrap_or_else(|e| e.into_inner());
        if st.vcpus_ended && st.left == 0 {
            // Whoever ends the machine hears in `wait` what could not be saved.
            return Ok(());
        }
        let open = st.open.join(", ");
        Err(st.gave_up_on(if open.is_empty() { "the guest's processors and devices" } else { &open }))
    }
}

impl State {
    fn gave_up_on(&self, what: &str) -> String {
        format!(
            "gave up on {what} {} s after the end was asked for. What the guest wrote there last may be missing",
            self.asked.map_or(0, |asked| asked.elapsed().as_secs())
        )
    }
}

fn give_up(why: &str) -> ! {
    eprintln!("guesthouse-vmm: {why}");
    std::process::exit(EXIT_NOT_SAVED)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    const SOON: Duration = Duration::from_millis(500);
    const LONG: Duration = Duration::from_secs(30);

    /// For a disk with a request under way that ends with `answer`.
    pub(crate) fn a_dead_disk_is_given_up_and_a_slow_one_is_saved(
        save: impl FnOnce() -> bool + Send + 'static,
        answer: impl FnOnce(),
    ) {
        let other_saved = Arc::new(AtomicBool::new(false));
        let other = Arc::clone(&other_saved);
        let other: Save = ("other".into(), Box::new(move || !other.swap(true, Ordering::SeqCst)));
        let saves = LastSaves::within(vec![("dead".into(), Box::new(save)), other], LONG, SOON);
        saves.state().vcpus_ended = true;
        let asked = Instant::now();
        let why = saves.watch().unwrap_err();
        // Answered before any check that may fail, or the test would wait for the disk for good.
        let took = asked.elapsed();
        answer();
        assert!(why.contains("gave up on dead ") && took < LONG, "{why} after {took:?}");
        assert!(other_saved.load(Ordering::SeqCst), "one disk's storage is gone, and not the other's");
        let slow = Arc::clone(&saves);
        let saved = thread::spawn(move || slow.wait());
        let end = Instant::now() + LONG;
        while !saved.is_finished() {
            assert!(Instant::now() < end, "it has answered, and is not saved");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(saves.watch(), Ok(()));
    }

    #[test]
    fn what_no_vcpu_hangs_at_is_saved_although_the_vcpus_do_not_end() {
        let saved = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&saved);
        let save: Save = ("disk".into(), Box::new(move || !done.swap(true, Ordering::SeqCst)));
        let why = LastSaves::within(vec![save], Duration::ZERO, SOON).watch().unwrap_err();
        assert!(why.contains("processors"), "{why}");
        assert!(saved.load(Ordering::SeqCst));
    }

    #[test]
    fn what_finds_no_thread_is_saved_by_the_one_that_ends_the_machine() {
        // Also if the watch was the first to try.
        for watch_first in [false, true] {
            let saved = Arc::new(Mutex::new(Vec::new()));
            let save = |name: &'static str| -> Save {
                let saved = Arc::clone(&saved);
                let save = move || {
                    saved.lock().unwrap().push(name);
                    true
                };
                (name.into(), Box::new(save))
            };
            let saves = LastSaves::within(vec![save("one"), save("two")], LONG, LONG);
            saves.no_more_threads.store(true, Ordering::SeqCst);
            if watch_first {
                saves.begin();
                assert!(saved.lock().unwrap().is_empty());
            }
            let ending = Arc::clone(&saves);
            let ends = thread::spawn(move || {
                ending.vcpus_have_ended();
                ending.wait();
            });
            let end = Instant::now() + LONG / 6;
            while !ends.is_finished() {
                assert!(Instant::now() < end, "the machine doesn't end with its disks in order");
                thread::sleep(Duration::from_millis(1));
            }
            saved.lock().unwrap().sort_unstable();
            assert_eq!(*saved.lock().unwrap(), ["one", "two"]);
        }
    }

    /// Which of the disks below the child has, beside one in order.
    const CHILD: &str = "GUESTHOUSE_VMM_TEST_BAD_DISK";

    #[test]
    fn child_with_a_bad_disk() {
        let Some(kind) = std::env::var_os(CHILD) else { return };
        let dead = kind == "dead";
        let bad = move || {
            thread::sleep(if dead { LONG } else { Duration::ZERO });
            false
        };
        let limit = if dead { SOON } else { LONG };
        // The last is the first that is saved without a thread.
        let good: Save = ("NVMe disk 0".into(), Box::new(|| true));
        let saves =
            LastSaves::within(vec![("NVMe disk 1".into(), Box::new(bad)), good], Duration::ZERO, limit);
        saves.start_watch().unwrap();
        // From here on the host has no thread for this process.
        saves.no_more_threads.store(true, Ordering::SeqCst);
        saves.vcpus_have_ended();
        saves.wait();
    }

    #[test]
    fn a_machine_whose_disk_does_not_take_all_ends_with_a_status_of_its_own_and_says_which() {
        for kind in ["dead", "failing"] {
            let started = Instant::now();
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "storage::last_saves::tests::child_with_a_bad_disk", "--nocapture"])
                .env(CHILD, kind)
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(EXIT_NOT_SAVED), "{kind}");
            assert!(started.elapsed() < LONG, "{kind}");
            let said = String::from_utf8_lossy(&child.stderr);
            assert!(said.contains("gave up on NVMe disk 1 "), "{kind}: {said}");
        }
    }
}
