//! A running VM asked over `guesthouse-vmm`'s own control socket, by the trait every host asks its own
//! through ([`VmmControl`]).
//!
//! As with QEMU's monitor, a refusal and no answer at all are told apart: a refusal has the VMM's
//! reason, and everything else is [`ErrorKind::NotConnected`], whatever kept the answer away.

use crate::vmm_control::{RpcError, STOP_TIMEOUT, VmmControlClient, parse_ok, parse_status};
use guesthouse_vm_control_core::{DISC_LOCKED, Output, Stop, VmmControl};
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::Duration;

/// The first VM that answers on the socket, and no other: what was meant for one VM never reaches the
/// next one in its slot.
pub(super) struct NativeControl {
    client: VmmControlClient,
}

impl NativeControl {
    pub(super) fn new(socket: impl Into<PathBuf>) -> Self {
        Self { client: VmmControlClient::new(socket) }
    }

    /// QEMU's word for where the guest stands.
    pub(super) fn state(&self) -> Option<String> {
        self.client.status().ok().map(|status| status.qmp_status().to_owned())
    }

    fn ask(&self, request: &Value) -> io::Result<Value> {
        self.ask_within(request, self.client.timeout())
    }

    fn ask_within(&self, request: &Value, timeout: Duration) -> io::Result<Value> {
        self.client.exchange_ok(request, timeout).map_err(said)
    }

    /// `Err` if the VMM was never asked, and otherwise its answer, a refusal too, as it came.
    fn put(&self, request: &Value, timeout: Duration) -> io::Result<Result<Value, RpcError>> {
        let mut session = self.client.session(timeout).map_err(|error| said(error.into()))?;
        Ok(session.exchange(request))
    }

    /// Whether nobody takes questions there any more. One that hung up may still be there.
    fn is_gone(&self) -> bool {
        self.client.open_session().is_err_and(|error| has_ended(&error))
    }

    /// The VMM may be kept from opening files itself, so it is handed the disc and not its name.
    fn insert(&self, disc: &File, force: bool) -> Result<Value, RpcError> {
        let request = json!({"op": "disc_change", "use_fd": true, "force": force});
        let mut session = self.client.session(STOP_TIMEOUT)?;
        parse_ok(session.exchange_handing(&request, disc.as_fd())?)
    }
}

fn said(why: RpcError) -> io::Error {
    match why {
        RpcError::Refused(reason) => io::Error::other(reason),
        lost => io::Error::new(ErrorKind::NotConnected, format!("guesthouse-vmm did not answer: {lost}")),
    }
}

/// Whether this says the VM has ended, and not only that it was too busy to answer.
fn has_ended(why: &io::Error) -> bool {
    matches!(why.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::NotConnected)
}

fn disc_refusal(why: io::Error) -> String {
    let why = why.to_string();
    if why.contains("tray is locked") { DISC_LOCKED.to_owned() } else { why }
}

/// Without waiting for a writer, should the name lead to a pipe.
fn open_disc(path: &str) -> io::Result<File> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let disc = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path)?;
    if !disc.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "it is not a file"));
    }
    Ok(disc)
}

impl VmmControl for NativeControl {
    fn is_running(&self) -> io::Result<Option<bool>> {
        let reply = self.ask(&json!({"op": "status"}))?;
        Ok(parse_status(&reply).ok().map(|status| status.running && !status.paused))
    }

    /// The VMM answers once every processor stands, so its yes needs no second look. It refuses a stop
    /// whose disks would not flush, and holds the guest all the same, as QEMU does, which the refusal
    /// says. One from before it did, and no answer, have it asked where the guest stands. If it doesn't
    /// say that either, the guest may well be held. A VM on its way out doesn't run, and isn't held.
    fn stop(&self) -> io::Result<Stop> {
        let answer = self.put(&json!({"op": "stop"}), STOP_TIMEOUT)?;
        let held = answer.as_ref().ok().and_then(|reply| reply["paused"].as_bool());
        let Err(why) = answer.and_then(parse_ok) else { return Ok(Stop::Held) };
        if held == Some(true) {
            return Ok(Stop::Held);
        }
        match self.client.status() {
            Ok(status) if status.paused => Ok(Stop::Held),
            Ok(_) => Err(said(why)),
            Err(silent) if held == Some(false) || has_ended(&silent) || self.is_gone() => Err(said(why)),
            Err(_) => Ok(Stop::Unconfirmed(said(why))),
        }
    }

    fn cont(&self) -> io::Result<()> {
        self.ask(&json!({"op": "cont"})).map(drop)
    }

    fn powerdown(&self) -> io::Result<()> {
        self.ask(&json!({"op": "powerdown"})).map(drop)
    }

    fn reset(&self) -> io::Result<()> {
        self.ask(&json!({"op": "reset"})).map(drop)
    }

    /// One that hangs up without a word has done as asked if it is gone. It also hangs up on whoever
    /// comes when it has as many callers as it takes, and then it runs on.
    fn quit(&self) -> io::Result<()> {
        let answer = self.put(&json!({"op": "quit"}), self.client.timeout())?;
        let Err(why) = answer.and_then(parse_ok) else { return Ok(()) };
        if why.hung_up() && self.is_gone() { Ok(()) } else { Err(said(why)) }
    }

    fn send_key(&self, qcode: &str) -> io::Result<()> {
        self.ask(&json!({"op": "send_key", "qcode": qcode})).map(drop)
    }

    fn bytes_written(&self) -> io::Result<Option<u64>> {
        Ok(self.ask(&json!({"op": "blockstats"}))?["hd_wr_bytes"].as_u64())
    }

    fn disc_bytes_read(&self) -> io::Result<Option<u64>> {
        Ok(self.ask(&json!({"op": "blockstats"}))?["cd_rd_bytes"].as_u64())
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<Output, String> {
        let request = match desired {
            Some((level, muted)) => json!({"op": "audio_mixer", "level": level, "muted": muted}),
            None => json!({"op": "audio_mixer"}),
        };
        let reply = self.ask(&request).map_err(|error| error.to_string())?;
        let level = reply["level"].as_u64().and_then(|level| u8::try_from(level).ok());
        match (level, reply["muted"].as_bool()) {
            (Some(level), Some(muted)) => Ok(Output::Mixer { level, muted }),
            _ => Err("The VM did not say how loud it is.".to_owned()),
        }
    }

    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        let answer = match path {
            Some(path) => {
                let disc = open_disc(path).map_err(|error| format!("{path} can't be put in: {error}."))?;
                self.insert(&disc, force).map_err(said)
            }
            None => {
                self.ask_within(&json!({"op": "disc_change", "path": null, "force": force}), STOP_TIMEOUT)
            }
        };
        answer.map(drop).map_err(disc_refusal)
    }

    fn ask_guest_to_eject(&self) -> Result<(), String> {
        self.ask_within(&json!({"op": "disc_eject"}), STOP_TIMEOUT).map(drop).map_err(disc_refusal)
    }
}

#[cfg(test)]
mod tests;
