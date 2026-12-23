//! Pause and continue of a running machine, with the Mac host's names and rules
//! (`mac/host/src/agent/pause.rs`). Pause is QMP `stop`: the guest's processors stand, QEMU flushes
//! the disks, and its memory, QEMU and the daemon stay as they are. A guest the daemon serves then has
//! its daemon parked, so none of its deadlines runs out on the host's clock ([`parks_daemon`],
//! [`crate::parking`]). Continue unparks it, sends `cont`, and then the guest's clock is set, as its
//! wall clock is behind by the length of the hold. The task's side is in `actions::pause`; here is
//! what every program asks of it.
//!
//! - What QEMU, the note and the daemon say are brought back in line by the app's look
//!   ([`reconcile`]).
//! - A machine is paused on purpose when its slot's notes hold [`NOTE_FILE`] naming it. The note is
//!   written before `stop` and taken away when QEMU refuses, so a QEMU held without one was left
//!   paused by something else, and the app resumes it as it always has ([`left_paused`]).
//! - The note is the app's own, in the notes folder beside the run folder, as the run folder is the
//!   jailed programs' to write in. A start takes it away.
//! - Pause has been tried on a machine with no GPU, a macOS guest, and a GPU machine on an AMD or
//!   NVIDIA card, with QEMU and with the native backend. A machine on any other maker's card is refused ([`refusal`]); [`TESTED_ON`] is the
//!   one place a maker is added.
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::machine::Machine;
use crate::tasks::{State, is_paused};
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::path::PathBuf;

/// The note that a machine was paused on purpose, in its slot's notes folder. It holds the
/// machine's id, as a slot is any machine's.
pub const NOTE_FILE: &str = "guesthouse-paused";
/// What anything that needs the guest says of a paused machine, rather than waiting on it.
pub const PAUSED: &str = "The machine is paused. Continue it first.";
/// The makers whose cards a GPU machine has been paused and continued on. One is added here once
/// that has been seen working on a real PC.
pub const TESTED_ON: [GpuMaker; 2] = [GpuMaker::Amd, GpuMaker::Nvidia];

/// Refuses what needs the guest of a machine in this state, if it is paused, rather than wait on it.
pub fn refuse(state: State) -> crate::Result<()> {
    if state == State::Paused { Err(crate::Failure::new(PAUSED)) } else { Ok(()) }
}

fn note_file(context: &Context, slot: Option<Slot>) -> PathBuf {
    context.notes_folder(slot).join(NOTE_FILE)
}

/// Whether this machine was paused on purpose in this slot, or in this process's own.
pub fn on_purpose(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    fs::read_to_string(note_file(context, slot)).is_ok_and(|noted| noted.trim() == machine.id)
}

/// Notes that the machine in this process's slot is being paused on purpose.
pub fn write_note(context: &Context, machine: &Machine) -> std::io::Result<()> {
    crate::context::make_private_folder(&context.notes_folder(None))?;
    fs::write(note_file(context, None), &machine.id)
}

/// Takes the note away from this process's slot, if there is one.
pub fn remove_note(context: &Context) -> std::io::Result<()> {
    remove_note_in(context, None)
}

/// Takes the note away from this slot, if there is one.
pub fn remove_note_in(context: &Context, slot: Option<Slot>) -> std::io::Result<()> {
    match fs::remove_file(note_file(context, slot)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Whether a daemon serves this machine's guest, and is parked while it is paused. Only a Windows
/// guest's GPU is the daemon's (`Boot::Gpu`): a machine with no GPU, a macOS or Android guest, and a
/// Linux guest on the forwarded GPU or a card of its own have none.
pub fn parks_daemon(machine: &Machine) -> bool {
    machine.has_gpu()
}

/// Whether QEMU in this slot holds the machine without its being paused on purpose: as a stop it
/// asked for itself, or something else did. Only such a machine is resumed by the app.
pub fn left_paused(context: &Context, machine: &Machine, slot: Option<Slot>) -> bool {
    context.run_state(slot).is_some_and(|state| is_paused(&state)) && !on_purpose(context, machine, slot)
}

/// The maker of the card this machine's GPU runs on, if it has one. `Err` for one whose card can't
/// be found now.
fn card_maker(context: &Context, machine: &Machine) -> Option<Result<GpuMaker, ()>> {
    if machine.macos() {
        // Tried, whatever card it draws on.
        return None;
    }
    if machine.android() {
        return Some(
            crate::actions::android_card_of(context, machine).map(|card| card.maker).map_err(|_| ()),
        );
    }
    if machine.has_gpu() {
        return machine.windows_maker().map(Ok);
    }
    if machine.wants_forwarded_gpu() || machine.own_linux_gpu() {
        return Some(Ok(match machine.amd_card() {
            Some(pci) => crate::linux::amd::linux_maker(context, pci),
            // Without a card of its own it gets NVIDIA's forwarded GPU.
            None => GpuMaker::Nvidia,
        }));
    }
    None
}

/// Why this machine can't be paused, if it can't: it is being installed, or its card's maker is not
/// one pause has been tried on.
pub fn refusal(context: &Context, machine: &Machine) -> Option<String> {
    if machine.installing {
        return Some("The machine is being installed, so it can't be paused.".to_owned());
    }
    match card_maker(context, machine)? {
        Ok(maker) if TESTED_ON.contains(&maker) => None,
        Ok(maker) => Some(format!("Pause has not been tested on {} cards yet.", maker.name())),
        Err(()) => Some("Pause has not been tested on this machine's card yet.".to_owned()),
    }
}

mod reconcile;
pub mod settings;
pub use reconcile::{Reconciled, reconcile};
pub use settings::{
    DEFAULT_IDLE_MINUTES, IdleAction, MAX_IDLE_MINUTES, MIN_IDLE_MINUTES, OnClose, PauseSettings,
    apply_on_close, continue_after_sleep, pause_for_sleep, read_settings, write_settings,
};

#[cfg(test)]
mod tests;
