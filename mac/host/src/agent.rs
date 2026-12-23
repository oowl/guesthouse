// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The agent's machines: starts QEMU for a machine, watches it, asks it to stop, and finds it
//! again if the agent itself restarts. What it says goes out as lines of `protocol`; how those
//! lines travel (a Unix socket, XPC) is up to `server` and the Swift shell around it.
//!
//! Each machine has a slot with its status. Everything that happens to it, whether the user
//! asked or a watcher noticed, becomes a `state::Event` applied under one lock, so the status
//! and the notices sent for it never disagree. Watchers carry the run they belong to and do
//! nothing once a newer run has started.

use crate::launch;
use crate::process::{self, Pid};
use crate::protocol::{GraphicsNews, MachineState, StateChange};
use crate::snapshots::{self, Denied};
use crate::state::{self, Event, Refused, Status};
use crate::store;
use crate::tools::Programs;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

mod adopt;
mod alpine;
mod clear_up;
mod clock;
mod diagnostics;
mod disc;
pub(crate) mod ending;
mod guard;
mod handle;
mod helper;
mod install;
mod kali;
mod kosm_helpers;
mod memory_pressure;
mod pairing;
mod pause;
mod power;
mod share;
mod shared_folder;
mod shutdown;
mod snapshot;
mod spawn;
mod start_over;
mod tpm;
mod vdec;
mod webdav;

/// The pid file in a machine's run folder, which also tells snapshots the machine runs.
pub const PID_FILE: &str = "machine.pid";
/// Native `guesthouse-vmm` log file.
#[cfg(test)]
const LOG_FILE: &str = crate::vmm::NATIVE_LOG_FILE;
const POLL: Duration = Duration::from_millis(200);
/// How long a guest has to react to the power button press before it is pressed once more. The
/// first press may only have woken a guest whose display was off (measured on Windows 11 ARM:
/// Windows woke the display and carried on, and the next press shut it down in about 4 s). A
/// press during a shutdown already under way is ignored by Windows, so the second one does no harm.
pub(crate) const SECOND_PRESS_AFTER: Duration = Duration::from_secs(5);
/// How long after the power button Windows is asked whether it passes over it.
pub(crate) const LOOK_AFTER: Duration = Duration::from_millis(700);
/// How long after `quit` QEMU has to go before it is sent SIGTERM, and then how long after.
const QUIT_WAIT: Duration = Duration::from_secs(3);
const TERM_WAIT: Duration = Duration::from_secs(5);
/// A reason is one line; longer ones are cut.
const REASON_LIMIT: usize = 200;

/// What the app's start asks for beyond the programs, each left out for the machine's own.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct StartAsk<'a> {
    /// 2 for Sharp, 1 for Standard (`launch::SCALES`).
    pub scale: Option<u32>,
    /// The Mac screen's highest refresh rate.
    pub refresh_hz: Option<u16>,
    /// The `guesthouse-share` binary for Windows shared folders.
    pub share_program: Option<&'a str>,
    /// The guest restarted by itself: the start goes on with the run that was.
    pub again: bool,
    /// It follows a restart, of the guest's or the user's. The machine is said to be starting already.
    pub restart: bool,
    /// Since when it waits for others who are at the machine: one limit for all of its waits.
    pub began: Option<Instant>,
}

/// What a restart starts the machine with once its VMM has gone: a `Start`'s inputs, kept for
/// that start.
#[derive(Debug, Default, Clone)]
struct StartAgain {
    qemu: Option<String>,
    rmhost: Option<String>,
    pvg_host: Option<String>,
    scale: Option<u32>,
    refresh_hz: Option<u16>,
    share_program: Option<String>,
}

/// What installing a guest needs that a request does not name.
#[derive(Debug, Clone, Default)]
pub struct InstallConfig {
    /// Install with a stand-in network and guest, to try the screens and the command line
    /// (`GUESTHOUSE_INSTALL_FAKE`).
    pub fake: bool,
    /// The folder the driver's build gathers its files in (`GUESTHOUSE_DRIVER_DIR`).
    pub driver_dir: Option<PathBuf>,
    /// A folder holding QEMU's firmware (`edk2-aarch64-code.fd` and the vars file) and the option
    /// ROM, tried after the folders beside QEMU (`GUESTHOUSE_FIRMWARE_DIR`).
    pub firmware_dir: Option<PathBuf>,
}

/// What the agent is told when it starts, from the environment.
#[derive(Debug, Clone)]
pub struct Config {
    pub machines: PathBuf,
    /// Legacy QEMU binary path when a request names none (`GUESTHOUSE_QEMU`).
    pub qemu: Option<PathBuf>,
    /// Native `guesthouse-vmm` binary path when explicitly configured (`GUESTHOUSE_VMM_BIN`).
    pub native_vmm: Option<PathBuf>,
    /// The rmhost program when no request has named one (`GUESTHOUSE_RMHOST`).
    pub rmhost: Option<PathBuf>,
    /// The graphics process when a request names none (`GUESTHOUSE_PVG_HOST`).
    pub pvg_host: Option<PathBuf>,
    /// The WebDAV shared-folder helper when a request names none (`GUESTHOUSE_SHARE`).
    pub share: Option<PathBuf>,
    /// The VideoToolbox decode helper for Windows machines (`GUESTHOUSE_VDEC`).
    pub vdec: Option<PathBuf>,
    /// What installing a guest needs beyond the above.
    pub install: InstallConfig,
    /// The agent's code carries a Developer ID signature: it runs the programs of its own bundle
    /// only, and answers on the team-checked XPC route only.
    pub signed: bool,
    /// How long a guest has to power off before Force Off is offered.
    pub shutdown_timeout: Duration,
    /// How long after the power button press a guest that is still running gets the one more.
    pub second_press_after: Duration,
    /// How long QEMU has to open its control socket.
    pub start_timeout: Duration,
}

impl Config {
    /// The machines folder is the app's; the timeouts can be shortened for tests with
    /// `GUESTHOUSE_SHUTDOWN_TIMEOUT_MS` and `GUESTHOUSE_START_TIMEOUT_MS`.
    ///
    /// `signed` says this agent's code carries a Developer ID signature (the one fact
    /// that decides it): it then runs the programs of its own bundle only, and no environment
    /// variable or request names one (`tools::Programs`).
    pub fn from_env(signed: bool) -> Option<Config> {
        let millis = |name: &str, default: u64| {
            let value = crate::environment::text(name).and_then(|text| text.parse().ok());
            Duration::from_millis(value.unwrap_or(default))
        };
        let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
        let programs = Programs::choose(signed, exe.as_deref(), crate::environment::development);
        Some(Config {
            machines: store::default_folder()?,
            qemu: programs.qemu,
            native_vmm: programs.native_vmm,
            rmhost: programs.rmhost,
            install: InstallConfig {
                fake: programs.fake_install,
                driver_dir: programs.driver_dir,
                firmware_dir: programs.firmware_dir,
            },
            pvg_host: programs.pvg_host,
            share: programs.share,
            vdec: programs.vdec,
            signed,
            shutdown_timeout: millis("GUESTHOUSE_SHUTDOWN_TIMEOUT_MS", 60_000),
            second_press_after: SECOND_PRESS_AFTER,
            start_timeout: millis("GUESTHOUSE_START_TIMEOUT_MS", 30_000),
        })
    }
}

#[derive(Default)]
struct Slot {
    status: Option<Status>,
    /// Counts starts: a watcher of an older run does nothing.
    run: u64,
    /// The run with a clock check in flight, if any.
    clock_check: Option<u64>,
    /// The run in which a guest helper too old for the clock was dealt with (`clock`).
    old_helper: Option<u64>,
    /// Counts what the user asked since: a shutdown timer does nothing once a force off began.
    ticket: u64,
    /// Continue was requested, by itself or by a shutdown, but QEMU has not yet acknowledged it.
    resume_pending: bool,
    /// Serialize pause, continue and snapshots per QEMU. One silent machine must not
    /// take the other machines' entire sleep budget.
    run_state: Arc<Mutex<()>>,
    pid: Option<Pid>,
    /// The machine's graphics process.
    host: Option<Pid>,
    /// The VideoToolbox decode helper of a Windows machine.
    vdec: helper::Tracked,
    /// When a graphics process was started in the place of one that ended (`guard`).
    host_restarts: Vec<Instant>,
    /// What happened to the graphics process in this run, for the app to say.
    graphics: GraphicsNews,
    snapshotting: bool,
    /// Serializes disc changes for this run and remembers a refused eject.
    disc: Arc<Mutex<bool>>,
    /// The machine's screen sharing, when there is any.
    share: share::ShareSlot,
    /// The machine's install, when it has one.
    install: install::InstallSlot,
    /// A restart the user asked for: the machine is started again with this once it stopped.
    again: Option<StartAgain>,
    /// Why the guest may not shut down, or runs on, though it was asked to. Until it is asked for
    /// something else.
    held_up: Option<&'static str>,
    /// What this run was started with, for the start after a restart of the guest's own.
    started: StartAgain,
    /// When the guest restarted, for the limit.
    guest_restarts: Vec<Instant>,
}

impl Slot {
    fn status(&self) -> Status {
        self.status.clone().unwrap_or(Status::Stopped)
    }

    /// The slot as the app is told it, with `status` as its state.
    fn told(&self, id: &str, status: &Status) -> MachineState {
        let mut state = MachineState::new(id, status);
        state.snapshotting = self.snapshotting;
        if matches!(status, Status::Running | Status::ShuttingDown { .. }) {
            state.reason = self.held_up.map(str::to_owned);
        }
        state.graphics = self.graphics.is_news().then(|| self.graphics.clone());
        state
    }
}

struct Shared {
    config: Config,
    wake: clock::Wake,
    slots: Mutex<BTreeMap<String, Slot>>,
    sleep: Mutex<Option<power::Sleep>>,
    pressure: Mutex<memory_pressure::Controller>,
    debug_power: bool,
    debug_pressure: bool,
    /// This agent goes as soon as one machine runs (`guesthouse-vm start`): it leaves the others alone.
    for_one_start: bool,
    /// Each machine's pairing, the shared host-timed one (`pairing.rs`).
    pairing: guesthouse_remote_view_core::session::Sessions,
    subscribers: Mutex<Vec<(u64, Sender<String>)>>,
    next_subscriber: Mutex<u64>,
    /// Which build this agent is, told by the program that made it (`set_build`).
    build: std::sync::OnceLock<crate::agent_build::Identity>,
}

/// The agent. Cloning gives another handle on the same machines.
#[derive(Clone)]
pub struct Agent {
    shared: Arc<Shared>,
}

/// Who is told of state changes, until it is dropped.
pub struct Subscription {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.shared.subscribers).retain(|(id, _)| *id != self.id);
    }
}

impl Agent {
    /// An agent for `config`, which first finds the machines still running from before.
    pub fn new(config: Config) -> Agent {
        Self::with_debug_options(
            config,
            crate::environment::text("GUESTHOUSE_DEBUG_POWER").as_deref(),
            crate::environment::text("GUESTHOUSE_DEBUG_PRESSURE").as_deref(),
        )
    }

    #[cfg(test)]
    fn with_power_option(config: Config, debug: Option<&str>) -> Agent {
        Self::with_debug_options(config, debug, None)
    }

    /// The agent of a `guesthouse-vm start`, which is gone once that machine runs. The app's agent may
    /// run beside it, so a machine it only found is not its to start again.
    pub fn for_one_start(config: Config) -> Agent {
        Self::with(config, None, None, true)
    }

    fn with_debug_options(config: Config, debug_power: Option<&str>, debug_pressure: Option<&str>) -> Agent {
        Self::with(config, debug_power, debug_pressure, false)
    }

    fn with(
        config: Config,
        debug_power: Option<&str>,
        debug_pressure: Option<&str>,
        for_one_start: bool,
    ) -> Agent {
        let agent = Agent {
            shared: Arc::new(Shared {
                debug_power: !config.signed && debug_power == Some("1"),
                debug_pressure: !config.signed && debug_pressure == Some("1"),
                for_one_start,
                config,
                wake: clock::Wake::new(),
                slots: Mutex::new(BTreeMap::new()),
                sleep: Mutex::new(None),
                pressure: Mutex::new(memory_pressure::Controller::new()),
                pairing: guesthouse_remote_view_core::session::Sessions::default(),
                subscribers: Mutex::new(Vec::new()),
                next_subscriber: Mutex::new(0),
                build: std::sync::OnceLock::new(),
            }),
        };
        agent.adopt_running();
        agent.resume_installs();
        agent
    }

    /// Tells the agent which build it is, from the bundle's version and build number: the
    /// identity (`agent_build`) of this program as it is now. Said once, when it starts.
    pub fn set_build(&self, version: &str, build: &str) {
        let identity = std::env::current_exe()
            .ok()
            .and_then(|program| crate::agent_build::identity_of(&program, version, build));
        if let Some(identity) = identity {
            let _ = self.shared.build.set(identity);
        }
    }

    /// Every machine in the machines folder, and any running one whose folder is gone.
    pub fn list(&self) -> Vec<MachineState> {
        let mut ids: Vec<String> = store::list(&self.shared.config.machines)
            .map(|listing| listing.machines.into_iter().map(|machine| machine.id).collect())
            .unwrap_or_default();
        let slots = lock(&self.shared.slots);
        for (id, slot) in slots.iter() {
            if slot.status().is_alive() && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.sort();
        ids.iter()
            .map(|id| match slots.get(id) {
                Some(slot) => slot.told(id, &slot.status()),
                None => MachineState::new(id, &Status::Stopped),
            })
            .collect()
    }

    /// Sends every state change, as a line, to `sender` until the subscription is dropped.
    pub fn subscribe(&self, sender: Sender<String>) -> Subscription {
        let mut next = lock(&self.shared.next_subscriber);
        *next += 1;
        let id = *next;
        lock(&self.shared.subscribers).push((id, sender));
        Subscription { shared: self.shared.clone(), id }
    }

    /// The agent's code is Developer ID-signed (see `Config::signed`).
    pub fn is_signed(&self) -> bool {
        self.shared.config.signed
    }

    /// Nothing is running, no install is under way and nobody is listening: the agent may go. An
    /// install's download and disk come before its machine runs, and its machine is off between
    /// two of its steps; the agent stays for them.
    pub fn is_idle(&self) -> bool {
        lock(&self.shared.subscribers).is_empty()
            && !lock(&self.shared.slots)
                .values()
                .any(|slot| slot.status().is_alive() || slot.install.is_running())
    }

    fn start(
        &self,
        id: &str,
        qemu: Option<&str>,
        rmhost: Option<&str>,
        pvg_host: Option<&str>,
        ask: StartAsk,
    ) -> Result<(), Denied> {
        let ask = StartAsk { began: Some(Instant::now()), ..ask };
        let StartAsk { scale, refresh_hz, share_program, again, .. } = ask;
        let machine = store::find(&self.shared.config.machines, id)?;
        snapshots::finish_going_back(&machine, &|waited| self.waits(id, &ask, waited))?;
        // A driver update restarts its guest halfway: the snapshot from before it stays.
        if !(again && machine.launch.as_ref().is_some_and(|launch| launch.stick.is_some())) {
            crate::auto_snapshot::before_start(
                &self.shared.config.machines,
                &machine,
                crate::auto_snapshot::unix_now(),
            );
        }
        let mut launch = machine
            .launch
            .clone()
            .ok_or("this machine has no firmware files in machine.json, so it cannot be started")?;
        if let Some(scale) = scale {
            if !launch::SCALES.contains(&scale) {
                return Err(format!("{scale} is not a scale a guest takes (1 or 2).").into());
            }
            launch.scale = scale;
        }
        if let Some(hz) = refresh_hz {
            if !(1..=crate::screen_size::MAX_REFRESH_HZ).contains(&hz) {
                return Err(format!(
                    "{hz} Hz is not a refresh rate a guest takes (1 to {}).",
                    crate::screen_size::MAX_REFRESH_HZ
                )
                .into());
            }
            launch.modes = launch::modes_at_refresh(&launch.modes, hz);
        }
        if launch.kind == launch::LINUX {
            launch.keyboard = crate::keyboard_layout::mac_layout().map(|xkb| xkb.text());
            // The disc stays in until the user ejects it. Windows' waits for a key instead.
            launch.disk_first = again;
        }
        let event = if ask.restart { Event::StartAgain } else { Event::Start };
        let run = self.begin(id, event).map_err(|refused| refused.0)?;
        self.remember_rmhost(id, rmhost);
        if let Some(slot) = lock(&self.shared.slots).get_mut(id).filter(|slot| slot.run == run) {
            slot.started = StartAgain {
                qemu: qemu.map(String::from),
                rmhost: rmhost.map(String::from),
                pvg_host: pvg_host.map(String::from),
                scale,
                refresh_hz,
                share_program: share_program.map(String::from),
            };
            if !again {
                slot.guest_restarts.clear();
            }
        }
        if let Err(denied) = self.spawn(run, &machine, &mut launch, qemu, pvg_host, ask) {
            let event = Event::StartRefused { reason: denied.why.clone() };
            self.apply(id, Some(run), event);
            return Err(denied);
        }
        crate::auto_snapshot::remember_started(&machine);
        Ok(())
    }

    /// Whether a start goes on waiting for a lock after `waited`. One after a restart is in no hurry,
    /// and is given up at once when the machine is forced off.
    fn waits(&self, id: &str, ask: &StartAsk, waited: Duration) -> bool {
        let waited = ask.began.map_or(waited, |began| began.elapsed());
        if !ask.restart {
            return snapshots::asked_for(waited);
        }
        let status = lock(&self.shared.slots).get(id).map(Slot::status);
        snapshots::restarting(waited, status == Some(Status::Starting))
    }

    fn start_qemu(&self, requested: Option<&str>) -> Option<PathBuf> {
        requested
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.shared.config.qemu.clone())
    }

    /// The shutdown did not work in time. Does nothing if the user has asked something since.
    fn stall(&self, id: &str, ticket: u64) {
        let current = lock(&self.shared.slots).get(id).map(|slot| slot.ticket);
        if current == Some(ticket) {
            self.apply(id, None, Event::ShutdownStalled);
        }
    }

    /// Tells `why` the guest may not go at the shutdown of `ticket`, which goes on, or that nothing is
    /// known to hold it up any more.
    fn hold_up(&self, id: &str, ticket: u64, why: Option<&'static str>) {
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.ticket == ticket) else { return };
        if matches!(slot.status(), Status::ShuttingDown { .. }) && slot.held_up != why {
            slot.held_up = why;
            self.storage_changed(id, slot);
        }
    }

    /// The guest passes over the shutdown of `ticket`: it runs on, and `why` is told with that. A
    /// restart that was to follow is off, or the guest's own shutdown later would set it going.
    fn pass_over(&self, id: &str, ticket: u64, why: &'static str) {
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.ticket == ticket) else { return };
        if matches!(slot.status(), Status::ShuttingDown { .. })
            && let Ok(new) = state::next(&slot.status(), &Event::ShutdownPassedOver)
        {
            eprintln!("guesthouse-agent: {id}: {why}");
            slot.again = None;
            slot.held_up = Some(why);
            self.set(id, slot, new);
        }
    }

    fn control_socket(&self, id: &str) -> PathBuf {
        crate::vmm::control_socket_for_run_dir(&store::run_folder(&self.shared.config.machines, id))
    }

    /// A start: applies it and opens a new run.
    fn begin(&self, id: &str, event: Event) -> Result<u64, Refused> {
        let mut slots = lock(&self.shared.slots);
        let slot = slots.entry(id.to_string()).or_default();
        let new = state::next(&slot.status(), &event)?;
        slot.run += 1;
        slot.resume_pending = false;
        slot.ticket += 1;
        slot.pid = None;
        slot.graphics = GraphicsNews::default();
        slot.snapshotting = false;
        slot.again = None;
        slot.disc = Arc::default();
        self.set(id, slot, new);
        Ok(slot.run)
    }

    /// A shutdown or force off the user asked for: applies it and returns its ticket. `again` is
    /// what to start the machine with once it stopped (a restart); any other ask lets go of one
    /// asked for before.
    fn ask(&self, id: &str, event: Event, again: Option<StartAgain>) -> Result<(u64, bool), String> {
        let mut slots = lock(&self.shared.slots);
        let slot = slots.entry(id.to_string()).or_default();
        let before = slot.status();
        let new = state::next(&before, &event).map_err(|refused| refused.0)?;
        slot.ticket += 1;
        slot.again = again;
        // Kept until the guest goes on: if this request cannot get it to, the next one has to.
        slot.resume_pending |= before == Status::Paused;
        self.set(id, slot, new);
        Ok((slot.ticket, slot.resume_pending))
    }

    /// Applies something that happened, for the run it belongs to (or any run with `None`). A
    /// machine that stopped with a restart asked for is started again, and so is one whose guest
    /// restarts.
    fn apply(&self, id: &str, run: Option<u64>, mut event: Event) -> Status {
        let (new, run, again) = {
            let mut slots = lock(&self.shared.slots);
            let slot = slots.entry(id.to_string()).or_default();
            if run.is_some_and(|run| run != slot.run) {
                return slot.status();
            }
            if let Event::Exited(ending) = &mut event {
                shutdown::limit_restarts(ending, &mut slot.guest_restarts, Instant::now());
            }
            // Only what the user asks can be refused; the rest changes nothing when it does not fit.
            let new = state::next(&slot.status(), &event).unwrap_or_else(|_| slot.status());
            self.set(id, slot, new.clone());
            let ended = matches!(event, Event::Exited(_));
            let asked = if ended { slot.again.take() } else { None };
            let again = match new {
                Status::Stopped => asked.map(|again| (again, false)),
                Status::Starting if ended => Some((slot.started.clone(), true)),
                _ => None,
            };
            (new, slot.run, again)
        };
        if let Some((again, guest)) = again {
            self.start_again(id, run, again, guest);
        }
        new
    }

    /// Stores a new status and tells everyone if it is a change.
    fn set(&self, id: &str, slot: &mut Slot, new: Status) {
        if slot.status() == new {
            return;
        }
        eprintln!(
            "guesthouse-agent: {id}: {}{}",
            new.name(),
            new.reason().map(|r| format!(": {r}")).unwrap_or_default()
        );
        if new == Status::Stopped {
            slot.graphics = GraphicsNews::default();
        }
        if new != Status::Running && !new.stalled() {
            slot.held_up = None;
        }
        let line = StateChange::line(slot.told(id, &new));
        slot.status = Some(new);
        lock(&self.shared.subscribers).retain(|(_, sender)| sender.send(line.clone()).is_ok());
    }

    /// Storage changes, and what holds a shutdown up, leave the power state alone. Tell other windows to refresh their cards.
    fn storage_changed(&self, id: &str, slot: &Slot) {
        let line = StateChange::line(slot.told(id, &slot.status()));
        lock(&self.shared.subscribers).retain(|(_, sender)| sender.send(line.clone()).is_ok());
    }

    /// Notes what happened to the graphics process of `run`, and tells everyone the machine's
    /// state again when `tell`: news that changes no status is news all the same.
    fn note_graphics(&self, id: &str, run: u64, tell: bool, change: impl FnOnce(&mut GraphicsNews)) {
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == run) else {
            return;
        };
        // A graphics watcher can finish after the shutdown or QEMU's own exit.
        if !slot.status().is_alive() || matches!(slot.status, Some(Status::ShuttingDown { .. })) {
            return;
        }
        change(&mut slot.graphics);
        if tell {
            let line = StateChange::line(slot.told(id, &slot.status()));
            lock(&self.shared.subscribers).retain(|(_, sender)| sender.send(line.clone()).is_ok());
        }
    }
}

/// The machine id a run folder belongs to: the folder's name.
fn id_of(run_dir: &Path) -> String {
    run_dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A lock that a panicking thread did not poison for good: the data is plain state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod native_vmm_tests;
