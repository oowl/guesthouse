// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Waiting for a host's disk that may never answer again.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use super::BlockBackend;

/// How long a pause waits for the disks. One of the host's that spins up takes some seconds, and the app gives
/// a pause of the whole machine 30. A Mac's app copies them after a pause and hears of no error, so there it
/// takes as long as it takes.
pub(crate) const PAUSE_PATIENCE: Duration =
    if cfg!(target_os = "macos") { Duration::MAX } else { Duration::from_secs(20) };

/// Waits until `quiet` holds. Looks again and again, so that no request has to tell anybody that it has ended.
pub(crate) fn settle(patience: Duration, quiet: impl Fn() -> bool) -> io::Result<()> {
    let asked = Instant::now();
    while !quiet() {
        if asked.elapsed() >= patience {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "a request of the disk has not ended"));
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// The flush at the end of the machine. Whether the disk took everything.
pub(crate) fn last_flush(disk: &dyn BlockBackend) -> bool {
    let flushed = disk.flush();
    if let Err(e) = &flushed {
        eprintln!("guesthouse-vmm: the last flush of the disk {} failed: {e}", disk.serial());
    }
    flushed.is_ok()
}

/// How long a reset of a device waits for its disk. The machine's own reset goes on to the other devices then,
/// and asks each at the end whether it is done.
pub(crate) const RESET_PATIENCE: Duration = Duration::from_secs(1);

/// Work of a device that waits for its disk, on a thread of its own, so that nobody else has to wait for good.
#[derive(Default)]
pub(crate) struct Aside(Arc<Unfinished>);

#[derive(Default)]
struct Unfinished {
    count: Mutex<usize>,
    less: Condvar,
}

impl Aside {
    /// Returns once `work` is done, or after `patience`.
    pub(crate) fn run(&self, name: &str, patience: Duration, work: impl FnOnce() + Send + 'static) {
        *self.count() += 1;
        let unfinished = Arc::clone(&self.0);
        let whole = move || {
            work();
            // Not reached by work that panics. Nobody knows what that has left behind.
            *unfinished.count.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
            unfinished.less.notify_all();
        };
        let shared = Arc::new(Mutex::new(Some(whole)));
        let theirs = Arc::clone(&shared);
        let begun = thread::Builder::new().name(name.into()).spawn(move || run_once(&theirs));
        if let Err(e) = begun {
            eprintln!("guesthouse-vmm: no thread to wait for a disk: {e}");
            run_once(&shared);
        }
        self.wait(patience);
    }

    /// Whether everything is done, after `patience` at the latest.
    pub(crate) fn wait(&self, patience: Duration) -> bool {
        let left = self.0.less.wait_timeout_while(self.count(), patience, |count| *count != 0);
        *left.unwrap_or_else(|e| e.into_inner()).0 == 0
    }

    fn count(&self) -> MutexGuard<'_, usize> {
        self.0.count.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn run_once(work: &Mutex<Option<impl FnOnce()>>) {
    let work = work.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(work) = work {
        work();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::storage::held_disk::SOON;

    #[test]
    fn work_that_does_not_end_is_waited_for_only_so_long_and_can_be_asked_for_later() {
        let work = Aside::default();
        assert!(work.wait(Duration::ZERO));
        let (answer, asked) = mpsc::channel::<()>();
        let slow = move || {
            let _ = asked.recv();
        };
        work.run("slow", Duration::ZERO, slow);
        work.run("quick", Duration::ZERO, || {});
        assert!(!work.wait(Duration::from_millis(20)));
        drop(answer);
        assert!(work.wait(SOON));
    }

    #[test]
    fn work_that_panics_has_not_ended() {
        let work = Aside::default();
        work.run("broken", Duration::from_millis(50), || panic!("on purpose"));
        assert!(!work.wait(Duration::ZERO));
    }
}
