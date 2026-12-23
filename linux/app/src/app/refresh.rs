//! The look at what is running, each second, on a job's thread: each machine's status, what tasks or
//! `guesthouse-vm` saved, the pictures the screens left, and every third second the checks for a VM
//! left paused, rebooted, or leaving things behind. The GTK app's `window/refresh.rs`, without GTK.
//! What the controller does with it is `library.rs`.

use guesthouse_app_core::actions::rebooted;
use guesthouse_app_core::actions::running_tools::owed;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::host::ram_now;
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::{Machine, load_all};
use guesthouse_app_core::machine_use::{self, Counters};
use guesthouse_app_core::pause::{left_paused, reconcile};
use guesthouse_app_core::process_stat::Seen;
use guesthouse_app_core::processes::all_leftovers;
use guesthouse_app_core::screen::thumbnail_file;
use guesthouse_app_core::slots;
use guesthouse_app_core::tasks::{State, Status, free_slot, status_looking};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime};

/// Seconds between looks at QEMU's run state and at what a VM left behind.
pub const CHECK_TICKS: u32 = 3;

/// What the controller keeps between looks.
#[derive(Default)]
pub struct Watch {
    pub reading: bool,
    pub ticks: u32,
    pub paused_before: BTreeSet<String>,
    /// The machines that were up at the last look, their slots and their QEMUs.
    pub running_before: BTreeMap<String, (u8, Seen)>,
    pub leftovers_before: BTreeMap<u8, u64>,
    /// Whether the machines have been looked at once. What a machine said before the app started is
    /// old news: it shows, and nothing announces it again.
    pub looked: bool,
    /// The count of the app's own machine saves when the look began.
    pub writes_at_look: u64,
    /// The running machines whose tools were to be brought to this build's (`running_tools.rs`).
    pub tools_tried: BTreeMap<String, super::running_tools::Tried>,
}

/// What was asked of the look.
pub struct Asked {
    pub machines: Vec<Machine>,
    pub running_before: BTreeMap<String, (u8, Seen)>,
    pub checked: bool,
    /// When each machine's picture was written, as last seen; a newer one is read.
    pub pictures_before: BTreeMap<String, SystemTime>,
    pub writes_at_look: u64,
    /// Throwaway copies that have run are deleted, as they were made to be.
    pub tidy: bool,
}

pub struct Report {
    pub statuses: BTreeMap<String, Status>,
    pub paused: Vec<Machine>,
    pub left: BTreeMap<u8, u64>,
    pub rebooted: Vec<Machine>,
    pub checked: bool,
    pub saved: Vec<Machine>,
    pub vm_running: bool,
    /// Throwaway copies that had run and stopped, and were deleted as they were made to be.
    pub deleted: Vec<guesthouse_app_core::throwaway::Finished>,
    /// Each picture written since the last look: when, and its PNG.
    pub pictures: BTreeMap<String, (SystemTime, Vec<u8>)>,
    /// This PC's memory, all of it and what is available, in bytes.
    pub ram: Option<(u64, u64)>,
    /// What the kernel had counted for each machine's QEMU, a paused one's too, and when it was read.
    pub counters: BTreeMap<String, (Instant, Counters)>,
    /// What this PC has got since each running Windows machine's start, that its next start brings it.
    pub waiting: BTreeMap<String, String>,
    /// The running Windows machines with no task whose tools may be older than this build's.
    pub tools_owed: BTreeSet<String>,
    /// Recent QEMU and Guesthouse daemon log lines for each machine (#997).
    pub logs: BTreeMap<String, Vec<String>>,
    pub writes_at_look: u64,
}

/// Puts right what QEMU, the paused-on-purpose note and the daemon say of each machine that is up with
/// no task working on it ([`reconcile`]). What was done, or a daemon that did not answer, is logged
/// once, and again only once something else is to be said.
fn reconcile_all(context: &Context, machines: &[Machine], statuses: &BTreeMap<String, Status>) {
    static SAID: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    for machine in machines {
        let found = &statuses[&machine.id];
        let up = matches!(found.state, State::Running | State::Paused) && !found.busy;
        let Some(number) = found.slot.filter(|_| up) else { continue };
        if found.state == State::Running {
            guesthouse_app_core::idle::ensure_watcher(context, machine, slots::number(number));
        }
        let line = match reconcile(context, machine, slots::number(number)) {
            Ok(done) => done.line().to_owned(),
            Err(error) => format!("its GPU daemon did not answer: {error}"),
        };
        if line.is_empty() {
            said.remove(&machine.id);
        } else if said.get(&machine.id) != Some(&line) {
            let _ = write_log(context, &format!("{}: {line}", machine.name));
            said.insert(machine.id.clone(), line);
        }
    }
}

pub fn look(context: &Context, asked: Asked) -> Report {
    let Asked { machines, running_before, checked, pictures_before, writes_at_look, tidy } = asked;
    // A look-only run keeps nothing an AMD guest said for its next start.
    let status =
        |machine: &Machine| status_looking(context, machine, running_before.get(&machine.id).copied(), tidy);
    let statuses: BTreeMap<String, Status> =
        machines.iter().map(|machine| (machine.id.clone(), status(machine))).collect();
    if checked {
        reconcile_all(context, &machines, &statuses);
    }
    let slot_of = |machine: &Machine| statuses[&machine.id].slot.map(slots::number);
    let is_idle_gpu = |machine: &&Machine| {
        let found = &statuses[&machine.id];
        found.state == State::Running && !found.busy && machine.has_gpu()
    };
    let running: Vec<&Machine> = machines.iter().filter(is_idle_gpu).collect();
    // Held by QEMU without being paused on purpose: one paused on purpose is left alone.
    let paused = |machine: &&&Machine| checked && left_paused(context, machine, slot_of(machine));
    let restarted = |machine: &&&Machine| checked && rebooted(context, slot_of(machine));
    let idle = !statuses.values().any(|found| found.busy);
    let new_picture = |machine: &Machine| {
        let file = thumbnail_file(context, machine);
        let written = fs::metadata(&file).and_then(|found| found.modified()).ok()?;
        if pictures_before.get(&machine.id) == Some(&written) {
            return None;
        }
        Some((machine.id.clone(), (written, fs::read(&file).ok()?)))
    };
    let counted = |(id, found): (&String, &Status)| {
        Some((id.clone(), (Instant::now(), machine_use::read(context, found.qemu?.pid)?)))
    };
    let waiting = |machine: &Machine| {
        let running = statuses[&machine.id].state == State::Running;
        let said = guesthouse_app_core::started_on::waiting(context, machine).filter(|_| running)?;
        Some((machine.id.clone(), said))
    };
    let logs: BTreeMap<String, Vec<String>> = machines
        .iter()
        .map(|machine| {
            let found = &statuses[&machine.id];
            (machine.id.clone(), super::logs::tail_for_machine(context, machine, found))
        })
        .collect();
    Report {
        ram: ram_now(context),
        counters: statuses.iter().filter_map(counted).collect(),
        waiting: machines.iter().filter_map(waiting).collect(),
        tools_owed: running
            .iter()
            .filter(|machine| owed(context, machine))
            .map(|machine| machine.id.clone())
            .collect(),
        logs,
        pictures: machines.iter().filter_map(new_picture).collect(),
        paused: running.iter().filter(paused).map(|machine| (**machine).clone()).collect(),
        rebooted: running.iter().filter(restarted).map(|machine| (**machine).clone()).collect(),
        left: if checked && idle && !machines.is_empty() { all_leftovers(context) } else { BTreeMap::new() },
        deleted: if tidy { guesthouse_app_core::throwaway::delete_finished(context) } else { Vec::new() },
        saved: load_all(context).0,
        vm_running: free_slot(context).is_none(),
        checked,
        statuses,
        writes_at_look,
    }
}
