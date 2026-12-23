//! The broker's Windows side. [`Broker`] is what the service holds; while its pipes are there, a
//! [`running::Running`] does the work, and takes everything it knows with it when they go.

use rendezvous::Names;
use running::Running;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod console;
mod launch;
mod pipe;
pub(crate) mod rendezvous;
mod requests;
mod running;
mod sys;
mod who;

/// Where the broker's log lines go.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Broker {
    program: PathBuf,
    data: PathBuf,
    log: Log,
    /// Held for a whole start or stop. `running` is held only to look at or to change, as Windows'
    /// word of the console must not wait.
    changing: Mutex<()>,
    running: Mutex<Option<Arc<Running>>>,
    /// Why the pipes couldn't be made the last time, which is logged once.
    trouble: Mutex<String>,
}

impl Broker {
    /// For the service in the folder `program`, which keeps its logs in `data`. Nothing is touched
    /// yet, as this may not be the VM.
    pub fn new(program: PathBuf, data: PathBuf, log: Log) -> Broker {
        Broker {
            program,
            data,
            log,
            changing: Mutex::new(()),
            running: Mutex::new(None),
            trouble: Mutex::new(String::new()),
        }
    }

    /// Makes the pipes, unless they are there. One that failed is tried again at the next call.
    pub fn start(&self) {
        let _one = lock(&self.changing);
        match self.now() {
            Some(running) if !running.is_broken() => return,
            Some(_) => {
                (self.log)("the session broker stopped listening and starts again");
                self.end();
            }
            None => {}
        }
        let mut trouble = lock(&self.trouble);
        match self.make() {
            Ok(()) => {
                trouble.clear();
                (self.log)("the session broker listens for the sessions' helpers");
            }
            Err(why) => {
                self.end();
                if *trouble != why {
                    (self.log)(&format!("the session broker didn't start: {why}"));
                    *trouble = why;
                }
            }
        }
    }

    fn make(&self) -> Result<(), String> {
        let names = Names::new().map_err(|error| error.to_string())?;
        let running = Running::start(names, self.program.clone(), self.data.clone(), Arc::clone(&self.log))
            .map_err(|error| format!("its pipes: {error}"))?;
        *lock(&self.running) = Some(Arc::clone(&running));
        // Told only now that both pipes are there and listened on.
        running.names.tell().map_err(|error| format!("the registry: {error}"))
    }

    /// Takes the pipes away. The helpers stay, with what they run, and look for the next ones.
    pub fn stop(&self) {
        let _one = lock(&self.changing);
        self.end();
    }

    fn end(&self) {
        let running = lock(&self.running).take();
        if let Some(running) = running {
            running.names.withdraw();
            running.stop();
        }
    }

    /// Windows says that a session came to the console.
    pub fn console_connected(&self, session: u32) {
        if let Some(running) = self.now() {
            running.console.came(session);
        }
    }

    /// Windows says that a session left the console.
    pub fn console_disconnected(&self, session: u32) {
        if let Some(running) = self.now() {
            running.console.went(session);
        }
    }

    fn now(&self) -> Option<Arc<Running>> {
        lock(&self.running).clone()
    }
}

/// A lock whose holder panicked still guards what it did: each of these is changed in one step.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
