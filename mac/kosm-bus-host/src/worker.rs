// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A service's event loop owns its prepared descriptors even before it has a thread.

use crate::shm::PipePair;
use std::io;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub(crate) struct ServiceWorker {
    name: &'static str,
    stop: Arc<PipePair>,
    state: Mutex<State>,
}

enum State {
    Prepared(Box<dyn FnOnce() + Send>),
    Started(JoinHandle<()>),
    Failed,
}

impl ServiceWorker {
    pub(crate) fn new(name: &'static str, stop: Arc<PipePair>, run: impl FnOnce() + Send + 'static) -> Self {
        Self { name, stop, state: Mutex::new(State::Prepared(Box::new(run))) }
    }

    pub(crate) fn start(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // spawn consumes the closure even on failure. Never report success on a later retry.
        *state = match std::mem::replace(&mut *state, State::Failed) {
            State::Prepared(run) => {
                State::Started(thread::Builder::new().name(self.name.to_owned()).spawn(run)?)
            }
            started @ State::Started(_) => started,
            State::Failed => return Err(io::Error::other(format!("{} failed to start", self.name))),
        };
        Ok(())
    }

    pub(crate) fn started(&self) -> bool {
        matches!(*self.state.lock().unwrap_or_else(|e| e.into_inner()), State::Started(_))
    }
}

impl Drop for ServiceWorker {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let State::Started(handle) = std::mem::replace(state, State::Failed) {
            self.stop.kick();
            let _ = handle.join();
        }
    }
}
