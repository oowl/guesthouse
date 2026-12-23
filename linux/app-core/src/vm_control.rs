//! A running VM asked by the trait every host asks its own through ([`VmmControl`]): over
//! `guesthouse-vmm`'s control socket ([`native`]), or through QEMU's monitor. [`vm_in_slot`] is where
//! it is decided which, for each slot and each time, as the next machine there may run on the other.
//!
//! QEMU's has no `quit`: a QEMU that has to go is sent a signal ([`crate::vm_host`]), which works when
//! its monitor doesn't.

mod native;

use crate::context::Context;
use crate::monitor::{Command as Qmp, MAIN_SOCKET, WATCH_SOCKET};
use crate::own_socket::{is_there, listens};
use crate::tasks::is_paused;
use crate::vmm_control::VMM_CONTROL_SOCKET;
use guesthouse_daemon::slot::Slot;
use guesthouse_vm_control_core::unsupported;
pub use guesthouse_vm_control_core::{Stop, VmmControl};
use native::NativeControl;
use serde_json::{Value, json};
use std::io;

/// The VM in one slot, or in this process's own, whatever runs it. With no VM there, nothing answers.
pub fn vm_in_slot<'a>(context: &'a Context, slot: Option<Slot>) -> Box<dyn VmmControl + 'a> {
    match native_vm(context, slot) {
        Some(vm) => Box::new(vm),
        None => Box::new(QmpControl { context, slot }),
    }
}

/// The VM in this slot, if `guesthouse-vmm` runs it. Each start takes the other's socket away, and so
/// one socket's file alone says who runs there, without a word to QEMU's monitor, which takes one caller
/// at a time. A file that stayed behind has nobody listening on it, so with both there that decides.
/// QEMU's comes first then, as it does in [`crate::monitor::QmpMonitor`].
fn native_vm(context: &Context, slot: Option<Slot>) -> Option<NativeControl> {
    let run_folder = context.run_folder(slot);
    let (own, monitor) = (run_folder.join(VMM_CONTROL_SOCKET), run_folder.join(MAIN_SOCKET));
    if !is_there(&own) || (is_there(&monitor) && (listens(&monitor) || !listens(&own))) {
        return None;
    }
    Some(NativeControl::new(own))
}

impl Context {
    /// QEMU's word for whether the guest runs, whatever runs it, or `None` if nothing answers.
    pub fn run_state(&self, slot: Option<Slot>) -> Option<String> {
        match native_vm(self, slot) {
            Some(vm) => vm.state(),
            None => QmpControl { context: self, slot }.state(),
        }
    }
}

/// A VM that QEMU runs.
struct QmpControl<'a> {
    context: &'a Context,
    slot: Option<Slot>,
}

impl QmpControl<'_> {
    fn ask(&self, command: &Qmp) -> io::Result<Value> {
        accepted(self.context.ask_monitor(self.slot, command))
    }

    fn state(&self) -> Option<String> {
        let answer = self.context.ask_monitor(self.slot, &Qmp::bare("query-status"))?;
        Some(answer["return"]["status"].as_str()?.to_owned())
    }
}

/// QEMU's answer. A refusal and no answer at all are told apart, as a busy monitor refuses nothing.
fn accepted(answer: Option<Value>) -> io::Result<Value> {
    let answer = answer.ok_or_else(silent)?;
    match answer.get("error") {
        Some(error) => Err(io::Error::other(error["desc"].as_str().unwrap_or("QEMU refused.").to_owned())),
        None => Ok(answer),
    }
}

/// The monitor is busy, or there is no VM.
fn silent() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "QEMU's monitor did not answer.")
}

impl VmmControl for QmpControl<'_> {
    fn is_running(&self) -> io::Result<Option<bool>> {
        let answer = self.ask(&Qmp::bare("query-status"))?;
        Ok(answer["return"]["status"].as_str().map(|state| state == "running"))
    }

    /// Asks QEMU where the guest stands after. A monitor that took the command and is then too busy to
    /// say is taken at its word, as a stop that went through and is then rolled back would leave a
    /// held guest with nothing offering Continue.
    fn stop(&self) -> io::Result<Stop> {
        let asked = self.ask(&Qmp::bare("stop"));
        match self.state() {
            Some(state) if is_paused(&state) => Ok(Stop::Held),
            None => asked.map(|_| Stop::Unconfirmed(silent())),
            Some(state) => {
                Err(asked.err().unwrap_or_else(|| io::Error::other(format!("QEMU says {state}."))))
            }
        }
    }

    fn cont(&self) -> io::Result<()> {
        self.ask(&Qmp::bare("cont")).map(drop)
    }

    fn powerdown(&self) -> io::Result<()> {
        self.ask(&Qmp::bare("system_powerdown")).map(drop)
    }

    fn reset(&self) -> io::Result<()> {
        self.ask(&Qmp::bare("system_reset")).map(drop)
    }

    /// On the watch monitor, which leaves the main one free.
    fn send_key(&self, qcode: &str) -> io::Result<()> {
        let key = Qmp::new("send-key", json!({"keys": [{"type": "qcode", "data": qcode}]}));
        let socket = self.context.run_folder(self.slot).join(WATCH_SOCKET);
        accepted(self.context.monitor.ask(&socket, &key)).map(drop)
    }

    /// Only takes the disc out: a running VM is given no other here.
    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        if path.is_some() {
            return Err(unsupported("put a disc in a running VM").to_string());
        }
        let eject = Qmp::new("eject", json!({"device": "cd0", "force": force}));
        self.ask(&eject).map(drop).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;
