// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pause and continue of a running machine. Pause is QMP `stop`: the guest's processors stand
//! (no CPU on the Mac), QEMU drains and flushes the disks, the memory and the graphics process
//! stay as they are. Continue is `cont`, and then the guest's clock is set (`clock`): its
//! counter went on where it stood, so its wall clock is behind by the length of the hold.
//!
//! The moves are in `state`; the rules here:
//! - A second pause, and a continue of a running machine, change nothing and send nothing.
//! - A machine being installed is not paused: the install's steps watch for `running`.
//! - Shut Down of a paused machine continues it first, so the guest hears the power button.
//!   Force Off quits it as it stands; `quit` ends a held QEMU as well.
//! - QEMU ending while the machine is paused ends it as if it ran (`state::next`).
//! - A QEMU found again after the agent restarted is asked `query-status`, so a held one is
//!   listed paused, not running.
//!
//! The state changes at once, as for a shutdown, and a thread then tells QEMU, so a request
//! never waits on it. A refusal rolls the state back unless another request has superseded it.
//! A lost stop reply is checked against QEMU before rolling back.
//! The threads take turns per machine (`Slot::run_state`) and send only for the latest
//! ask, so `stop` and `cont` reach QEMU in the order they were asked. QMP takes one client per
//! socket, so each is one short conversation (`control`), as every other use of it.

use super::shutdown::By;
use super::{Agent, POLL, Status, lock};
use crate::control;
use crate::state::{self, Event};
use crate::{process, vmm};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How often `stop` or `cont` is tried, and the wait between: as for the power button.
const TRIES: u32 = 3;
const AGAIN_AFTER: Duration = Duration::from_millis(500);

impl Agent {
    pub(super) fn run_state(&self, id: &str) -> Arc<Mutex<()>> {
        lock(&self.shared.slots).entry(id.to_owned()).or_default().run_state.clone()
    }

    /// Holds a running machine.
    pub(super) fn pause(&self, id: &str) -> Result<(), String> {
        if let Some(ticket) = self.change(id, Event::Pause, None)? {
            let agent = self.clone();
            let id = id.to_string();
            thread::spawn(move || agent.tell(&id, ticket, "stop"));
        }
        Ok(())
    }

    /// Lets a paused machine go on, and sets its guest's clock.
    pub(super) fn resume(&self, id: &str, expected: Option<u64>) -> Result<(), String> {
        if let Some(ticket) = self.change(id, Event::Continue, expected)? {
            let agent = self.clone();
            let id = id.to_string();
            thread::spawn(move || agent.tell(&id, ticket, "cont"));
        }
        Ok(())
    }

    /// Apply an automatic pause or shutdown only to the same running guest.
    /// Unlike a sleep hold, closing has no paired wake. Continue stays available
    /// across app and agent restarts. A concurrent quit and viewer close act once.
    /// A machine that is to be shut down does not come back after this by a restart
    /// under way either, of its guest or the user's.
    pub(super) fn close_machine(&self, id: &str, shutdown_by_default: bool) -> Result<(), String> {
        use crate::store::{self, OnClose};
        if !lock(&self.shared.slots).contains_key(id) {
            return Ok(());
        }
        let event = match store::find(&self.shared.config.machines, id)?.on_close {
            OnClose::Default if shutdown_by_default => Event::ShutDown,
            OnClose::Default | OnClose::Keep => return Ok(()),
            OnClose::Pause => Event::Pause,
            OnClose::Shutdown => Event::ShutDown,
        };
        let shutdown = event == Event::ShutDown;
        loop {
            let expected = {
                let mut slots = lock(&self.shared.slots);
                let Some(slot) = slots.get_mut(id).filter(|slot| !slot.install.is_running()) else {
                    return Ok(());
                };
                match slot.status() {
                    Status::Running if !slot.resume_pending => slot.ticket,
                    Status::Starting if shutdown && slot.pid.as_ref().is_some_and(process::is_running) => {
                        drop(slots);
                        self.close_once_up(id, shutdown_by_default);
                        return Ok(());
                    }
                    Status::Starting if shutdown => break,
                    Status::ShuttingDown { .. } if shutdown => {
                        slot.again = None;
                        return Ok(());
                    }
                    _ => return Ok(()),
                }
            };
            if let Some(ticket) = self.change(id, event.clone(), Some(expected))? {
                if shutdown {
                    self.begin_power_off(id, ticket, false, By::Button);
                } else {
                    let (agent, id) = (self.clone(), id.to_owned());
                    thread::spawn(move || agent.tell(&id, ticket, "stop"));
                }
                return Ok(());
            }
            // Something came in between, as a restart of the guest: look again.
        }
        // There is no VMM yet that could be asked. Refused only if the start has failed since.
        let _ = self.force_off(id);
        Ok(())
    }

    /// Closes a machine whose VMM runs but does not answer yet, as soon as it does: its guest may be
    /// up already, and is asked like any other. Nothing if the start fails.
    fn close_once_up(&self, id: &str, shutdown_by_default: bool) {
        let (agent, id) = (self.clone(), id.to_owned());
        thread::spawn(move || {
            while lock(&agent.shared.slots).get(&id).is_some_and(|slot| slot.status() == Status::Starting) {
                thread::sleep(POLL);
            }
            if let Err(why) = agent.close_machine(&id, shutdown_by_default) {
                eprintln!("guesthouse-agent: {id}: close: {why}");
            }
        });
    }

    /// Applies a pause, continue or automatic shutdown and returns its ticket.
    /// A sleep or wake can only act if no newer request has taken its place.
    pub(super) fn change(
        &self,
        id: &str,
        event: Event,
        expected: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let mut slots = lock(&self.shared.slots);
        let slot = slots.entry(id.to_string()).or_default();
        if expected.is_some_and(|ticket| slot.ticket != ticket) {
            return Ok(None);
        }
        if expected.is_some()
            && event != Event::Continue
            && (slot.install.is_running() || slot.status() != Status::Running)
        {
            return Ok(None);
        }
        if event == Event::Pause && slot.install.is_running() {
            return Err("the machine is being installed; it cannot be paused".into());
        }
        let before = slot.status();
        let new = state::next(&before, &event).map_err(|refused| refused.0)?;
        if new == before {
            return Ok(None);
        }
        slot.ticket += 1;
        slot.resume_pending = event == Event::Continue;
        self.set(id, slot, new);
        Ok(Some(slot.ticket))
    }

    /// Keep the requested state until QEMU confirms it or refuses it. An unanswered
    /// stop may have succeeded, so keep Continue available when even query-status failed.
    fn tell(&self, id: &str, ticket: u64, command: &str) {
        let run_state = self.run_state(id);
        let _turn = lock(&run_state);
        if !self.is_latest(id, ticket) {
            return;
        }
        let result = if command == "stop" {
            // Tried again only while it is the same run: the next one was not asked to stand still.
            let ctrl = vmm::control_for_socket(&self.control_socket(id));
            match retry(|| ctrl.stop(), || self.may_repeat(id, ticket)) {
                Ok(control::Stop::Held) => Ok(()),
                Ok(control::Stop::Unconfirmed(error)) => {
                    eprintln!("guesthouse-agent: {id}: stop unconfirmed: {error}");
                    return;
                }
                Err(error) => Err(error),
            }
        } else {
            self.continue_guest(id)
        };
        self.finish_change(id, ticket, command, result);
    }

    pub(super) fn finish_change(&self, id: &str, ticket: u64, command: &str, result: io::Result<()>) {
        let mut slots = lock(&self.shared.slots);
        let Some(slot) = slots.get_mut(id).filter(|slot| slot.ticket == ticket) else { return };
        slot.resume_pending = false;
        if let Err(error) = result {
            eprintln!("guesthouse-agent: {id}: {command}: {error}");
            let back = if command == "cont" { Event::Pause } else { Event::Continue };
            if let Ok(new) = state::next(&slot.status(), &back) {
                self.set(id, slot, new);
            }
        } else if command == "cont" {
            drop(slots);
            self.sync_clock(Some(id));
        }
    }

    /// Wait for any in-flight stop. A superseded Continue may never have reached QEMU.
    pub(super) fn prepare_shutdown(&self, id: &str, ticket: u64, needs_cont: bool) -> bool {
        let run_state = self.run_state(id);
        let _turn = lock(&run_state);
        if !self.is_latest(id, ticket) {
            return false;
        }
        if needs_cont {
            if let Err(error) = self.continue_guest(id) {
                eprintln!("guesthouse-agent: {id}: cont before shutting down: {error}");
                self.stall(id, ticket);
                return false;
            }
            if let Some(slot) = lock(&self.shared.slots).get_mut(id).filter(|slot| slot.ticket == ticket) {
                slot.resume_pending = false;
            }
        }
        self.is_latest(id, ticket)
    }

    fn is_latest(&self, id: &str, ticket: u64) -> bool {
        lock(&self.shared.slots).get(id).is_some_and(|slot| slot.ticket == ticket && slot.status().is_alive())
    }

    /// Whether what was asked under `ticket` can be sent again: the VMM it was meant for is there. Another
    /// client may have started the next one on the same socket while this agent clears up.
    pub(super) fn may_repeat(&self, id: &str, ticket: u64) -> bool {
        let pid = lock(&self.shared.slots).get(id).and_then(|slot| slot.pid.clone());
        self.is_latest(id, ticket) && pid.is_none_or(|pid| process::is_running(&pid))
    }

    pub(super) fn stop_guest(&self, id: &str) -> io::Result<control::Stop> {
        let ctrl = vmm::control_for_socket(&self.control_socket(id));
        retry(|| ctrl.stop(), || true)
    }

    pub(super) fn continue_guest(&self, id: &str) -> io::Result<()> {
        let ctrl = vmm::control_for_socket(&self.control_socket(id));
        retry(|| ctrl.cont(), || true)
    }
}

fn retry<T>(mut send: impl FnMut() -> io::Result<T>, still: impl Fn() -> bool) -> io::Result<T> {
    let mut result = send();
    for _ in 1..TRIES {
        if result.is_ok() {
            break;
        }
        thread::sleep(AGAIN_AFTER);
        if !still() {
            break;
        }
        result = send();
    }
    result
}

/// A busy monitor may not answer yet. Never change the guest state here.
pub(super) fn found(id: &str, socket: &Path) -> Option<Status> {
    let status = query_status(socket);
    if status.is_none() {
        eprintln!("guesthouse-agent: {id}: no monitor status yet, will keep checking");
    }
    status
}

fn query_status(socket: &Path) -> Option<Status> {
    let running = vmm::control_for_socket(socket).is_running().ok()??;
    Some(if running { Status::Running } else { Status::Paused })
}

impl Agent {
    /// Retry quickly during startup, then only every ten seconds. One worker
    /// per unconfirmed run, with no locks held between attempts.
    pub(super) fn recheck_adopted(&self, id: &str, run: u64, ticket: u64) {
        let (agent, id) = (self.clone(), id.to_owned());
        thread::spawn(move || {
            let run_state = agent.run_state(&id);
            let mut quick = TRIES - 1;
            loop {
                thread::sleep(if quick > 0 {
                    quick -= 1;
                    AGAIN_AFTER
                } else {
                    Duration::from_secs(10)
                });
                // A snapshot can temporarily stop QEMU. Wait until it has let go.
                let _turn = lock(&run_state);
                if !agent.is_latest(&id, ticket) {
                    return;
                }
                if let Some(status) = query_status(&agent.control_socket(&id)) {
                    agent.confirm_adopted(&id, run, ticket, status);
                    return;
                }
            }
        });
    }

    fn confirm_adopted(&self, id: &str, run: u64, ticket: u64, status: Status) {
        let mut slots = lock(&self.shared.slots);
        if let Some(slot) = slots.get_mut(id)
            && slot.run == run
            && slot.ticket == ticket
            && slot.status() == Status::Unresponsive
        {
            self.set(id, slot, status);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::agent::Config;
    use crate::process;
    use serde_json::Value;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(5);
    /// Long enough for a thread that should send nothing to have sent it.
    const QUIET: Duration = Duration::from_millis(400);

    /// A native `vmm.sock` server for machine `id` that answers every 1-line JSON RPC request.
    fn fake_qmp(machines: &Path, id: &str, status: &'static str, refuse: &'static str) -> Receiver<String> {
        let run = crate::store::run_folder(machines, id);
        std::fs::create_dir_all(&run).unwrap();
        let listener = UnixListener::bind(run.join(crate::vmm::NATIVE_CONTROL_SOCKET)).unwrap();
        let (said, heard) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut writer = stream.try_clone().unwrap();
                let mut lines = BufReader::new(stream).lines();
                let Some(Ok(line)) = lines.next() else { continue };
                let request: Value = serde_json::from_str(&line).unwrap();
                let command = request["op"].as_str().unwrap_or_default().to_string();
                if command == "stop" && refuse == "lose-stop-reply" {
                    let _ = said.send(command);
                    continue;
                }
                if command == "stop" && refuse == "slow-stop" {
                    thread::sleep(crate::link::HANDSHAKE_TIMEOUT + Duration::from_millis(200));
                }
                let reply = match command.as_str() {
                    "status" => {
                        let mut val: Value = serde_json::from_str(status).unwrap();
                        val["ok"] = Value::Bool(true);
                        val.to_string()
                    }
                    name if name == refuse => r#"{"ok": false, "error": "no"}"#.into(),
                    _ => r#"{"ok": true}"#.into(),
                };
                let _ = writeln!(writer, "{reply}");
                let _ = said.send(command);
            }
        });
        heard
    }

    pub(in crate::agent) fn config(machines: PathBuf) -> Config {
        Config {
            machines,
            qemu: None,
            native_vmm: None,
            rmhost: None,
            pvg_host: None,
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: WAIT,
            second_press_after: WAIT,
            start_timeout: WAIT,
        }
    }

    /// An agent over an empty support folder, with machine `id` in `status` and its fake QMP.
    fn agent_with(status: Status, refuse: &'static str) -> (tempfile::TempDir, Agent, Receiver<String>) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let heard = fake_qmp(&machines, "m", r#"{"running": true, "status": "running"}"#, refuse);
        let agent = Agent::new(config(machines));
        lock(&agent.shared.slots).entry("m".into()).or_default().status = Some(status);
        (dir, agent, heard)
    }

    fn ask(agent: &Agent, op: &str) -> Value {
        serde_json::from_str(&agent.handle(&format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"m"}}"#)))
            .unwrap()
    }

    /// Machine `m`'s state by name, as a listing says it.
    fn state(agent: &Agent) -> String {
        lock(&agent.shared.slots).get("m").map(|slot| slot.status().name()).unwrap_or_default()
    }

    fn wait_for_state(agent: &Agent, want: &str) {
        let deadline = Instant::now() + WAIT;
        while state(agent) != want && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(state(agent), want);
    }

    #[test]
    fn pause_sends_stop_and_continue_sends_cont_and_the_listing_follows() {
        let (_dir, agent, heard) = agent_with(Status::Running, "");
        assert_eq!(ask(&agent, "pause")["ok"], true);
        let listed = agent.list().into_iter().find(|machine| machine.machine == "m").unwrap();
        assert_eq!(listed.state, "paused");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        // A held QEMU is there: the agent stays for it.
        assert!(!agent.is_idle());
        assert_eq!(ask(&agent, "continue")["ok"], true);
        assert_eq!(state(&agent), "running");
        // The clock check after it finds no guest channel here, which is quietly fine.
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
    }

    #[test]
    fn a_second_pause_and_a_continue_of_a_running_machine_send_nothing() {
        let (_dir, agent, heard) = agent_with(Status::Running, "");
        assert_eq!(ask(&agent, "continue")["ok"], true);
        assert!(heard.recv_timeout(QUIET).is_err());
        assert_eq!(ask(&agent, "pause")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        assert_eq!(ask(&agent, "pause")["ok"], true);
        assert!(heard.recv_timeout(QUIET).is_err());
        assert_eq!(state(&agent), "paused");
    }

    #[test]
    fn what_is_not_up_is_neither_paused_nor_continued() {
        for (status, why) in [
            (Status::Stopped, "the machine is not running"),
            (
                Status::Failed { reason: "x".into(), stage: state::Stage::Start, log: None },
                "the machine is not running",
            ),
            (Status::Starting, "the machine is still starting"),
            (Status::ShuttingDown { stalled: false }, "the machine is shutting down"),
        ] {
            let (_dir, agent, heard) = agent_with(status, "");
            for op in ["pause", "continue"] {
                let answer = ask(&agent, op);
                assert_eq!(answer["ok"], false, "{op}");
                assert_eq!(answer["error"], why, "{op}");
            }
            assert!(heard.recv_timeout(QUIET).is_err());
        }
        // Nor one the agent has never heard of.
        let (_dir, agent, _heard) = agent_with(Status::Running, "");
        let answer = agent.handle(r#"{"v":1,"id":1,"op":"pause","machine":"other"}"#);
        assert!(answer.contains("the machine is not running"), "{answer}");
    }

    #[test]
    fn when_qemu_will_not_stop_the_machine_is_running_again() {
        let (_dir, agent, heard) = agent_with(Status::Running, "stop");
        assert_eq!(ask(&agent, "pause")["ok"], true);
        for _ in 0..TRIES {
            assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        }
        wait_for_state(&agent, "running");
    }

    #[test]
    fn a_pause_is_not_tried_again_on_the_next_run() {
        let (_dir, agent, heard) = agent_with(Status::Running, "stop");
        assert_eq!(ask(&agent, "pause")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        // The guest restarted and the machine was started again meanwhile.
        lock(&agent.shared.slots).get_mut("m").unwrap().ticket += 1;
        assert!(heard.recv_timeout(AGAIN_AFTER * 3).is_err());
    }

    #[test]
    fn a_shutdown_is_not_tried_again_on_the_next_run() {
        let (_dir, agent, heard) = agent_with(Status::Running, "powerdown");
        assert_eq!(ask(&agent, "shutdown")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "powerdown");
        // It went after all, and the user's restart has started it again meanwhile.
        lock(&agent.shared.slots).get_mut("m").unwrap().ticket += 1;
        assert!(heard.recv_timeout(AGAIN_AFTER * 3).is_err());
    }

    #[test]
    fn when_qemu_will_not_go_on_the_machine_stays_paused() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "cont");
        assert_eq!(ask(&agent, "continue")["ok"], true);
        for _ in 0..TRIES {
            assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        }
        wait_for_state(&agent, "paused");
    }

    #[test]
    fn shutting_down_a_paused_machine_continues_it_first() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "");
        assert_eq!(ask(&agent, "shutdown")["ok"], true);
        assert_eq!(state(&agent), "stopping");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "powerdown");
    }

    #[test]
    fn a_held_guest_that_would_not_go_on_is_continued_by_the_next_shutdown() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "cont");
        for _ in 0..2 {
            assert_eq!(ask(&agent, "shutdown")["ok"], true);
            for _ in 0..TRIES {
                assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
            }
            wait_for_state(&agent, "stopping_stalled");
        }
    }

    #[test]
    fn shutdown_takes_over_a_continue_that_has_not_reached_qemu() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "");
        let run_state = agent.run_state("m");
        let turn = lock(&run_state);
        assert_eq!(ask(&agent, "continue")["ok"], true);
        assert_eq!(state(&agent), "running");
        assert_eq!(ask(&agent, "shutdown")["ok"], true);
        drop(turn);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "powerdown");
    }

    #[test]
    fn restart_continues_before_powerdown_and_refuses_pause_without_losing_the_restart() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "");
        assert_eq!(ask(&agent, "reset")["error"], "Continue the machine before a force restart.");
        assert_eq!(ask(&agent, "restart")["ok"], true);
        assert_eq!(ask(&agent, "pause")["error"], "the machine is shutting down");
        assert!(lock(&agent.shared.slots)["m"].again.is_some());
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "powerdown");
    }

    #[test]
    fn a_slow_disk_drain_is_allowed_to_finish_on_the_first_connection() {
        let (_dir, agent, heard) = agent_with(Status::Running, "slow-stop");
        assert!(matches!(agent.stop_guest("m"), Ok(control::Stop::Held)));
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        assert!(heard.try_recv().is_err());
    }

    #[test]
    fn a_lost_stop_reply_is_checked_before_rolling_back() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let held = r#"{"running":false,"status":"paused"}"#;
        let heard = fake_qmp(&machines, "m", held, "lose-stop-reply");
        let agent = Agent::new(config(machines));
        lock(&agent.shared.slots).entry("m".into()).or_default().status = Some(Status::Running);
        let ticket = agent.change("m", Event::Pause, None).unwrap().unwrap();
        agent.tell("m", ticket, "stop");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "status");
        assert_eq!(state(&agent), "paused");
    }

    #[test]
    fn a_continue_checks_the_clock_after_releasing_the_guest() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "");
        let socket = crate::guest_channel::socket_path(&agent.shared.config.machines, "m");
        let listener = UnixListener::bind(socket).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (port, _) = listener.accept().unwrap();
            let hello = BufReader::new(port).lines().next().unwrap().unwrap();
            tx.send(serde_json::from_str::<Value>(&hello).unwrap()).unwrap();
        });
        agent.sync_clock(None);
        assert!(rx.recv_timeout(QUIET).is_err());
        assert_eq!(ask(&agent, "continue")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), serde_json::json!({"op":"hello","clock":true}));
    }

    #[test]
    fn force_off_quits_a_paused_machine_as_it_stands() {
        let (_dir, agent, heard) = agent_with(Status::Paused, "");
        assert_eq!(ask(&agent, "force_off")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "quit");
    }

    #[test]
    fn a_pause_overtaken_by_a_continue_leaves_the_machine_running() {
        let (_dir, agent, heard) = agent_with(Status::Running, "");
        // Both asked before either thread can have spoken: the latest ask wins.
        let run_state = agent.run_state("m");
        let turn = lock(&run_state);
        assert_eq!(ask(&agent, "pause")["ok"], true);
        assert_eq!(ask(&agent, "continue")["ok"], true);
        drop(turn);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert!(heard.recv_timeout(QUIET).is_err());
        assert_eq!(state(&agent), "running");
    }

    #[test]
    fn qemu_ending_while_paused_ends_the_machine() {
        let (_dir, agent, _heard) = agent_with(Status::Paused, "");
        agent.apply("m", None, Event::Exited(state::Ending::new(true, "")));
        assert_eq!(state(&agent), "off");
        let (_dir, agent, _heard) = agent_with(Status::Paused, "");
        agent.apply("m", None, Event::Exited(state::Ending::new(false, "The graphics process ended")));
        assert_eq!(state(&agent), "failed");
    }

    #[test]
    fn a_late_status_cannot_override_a_new_request_an_exit_or_a_new_run() {
        let (_dir, agent, _heard) = agent_with(Status::Unresponsive, "");
        agent.confirm_adopted("m", 0, 1, Status::Paused);
        agent.confirm_adopted("m", 1, 0, Status::Paused);
        assert_eq!(state(&agent), "unresponsive");
        agent.apply("m", None, Event::Exited(state::Ending::new(true, "")));
        agent.confirm_adopted("m", 0, 0, Status::Paused);
        assert_eq!(state(&agent), "off");
    }

    #[test]
    fn a_late_monitor_restores_continue_after_adoption_without_a_second_start() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let run = crate::store::run_folder(&machines, "m");
        std::fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(super::super::PID_FILE), &me).unwrap();
        let agent = Agent::new(config(machines.clone()));
        assert_eq!(state(&agent), "unresponsive");
        assert!(!agent.is_idle());
        for op in ["pause", "continue", "shutdown", "reset", "restart"] {
            assert_eq!(ask(&agent, op)["ok"], false, "{op}");
        }
        let (sender, events) = mpsc::channel();
        let _subscription = agent.subscribe(sender);
        let heard = fake_qmp(&machines, "m", r#"{"running": false, "status": "paused"}"#, "");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "status");
        assert!(events.recv_timeout(WAIT).unwrap().contains("paused"));
        assert_eq!(state(&agent), "paused");
        assert_eq!(ask(&agent, "continue")["ok"], true);
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
    }

    #[test]
    fn a_held_qemu_found_again_is_listed_paused() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let held = r#"{"running": false, "status": "paused"}"#;
        let heard = fake_qmp(&machines, "held", held, "");
        let _also = fake_qmp(&machines, "going", r#"{"running": true, "status": "running"}"#, "");
        // A silent QMP keeps the machine busy, with Force Off available to old clients.
        std::fs::create_dir_all(crate::store::run_folder(&machines, "deaf")).unwrap();
        // This test's own process stands in for each QEMU: alive, with its start time.
        let me = process::identify(std::process::id() as i32).unwrap();
        for id in ["held", "going", "deaf"] {
            let run = crate::store::run_folder(&machines, id);
            process::write_file(&run.join(super::super::PID_FILE), &me).unwrap();
        }
        let agent = Agent::new(config(machines));
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "status");
        let listed: Vec<(String, String)> = agent
            .list()
            .into_iter()
            .map(|machine| {
                assert_eq!(machine.monitor_unresponsive, machine.machine == "deaf");
                (machine.machine, machine.state)
            })
            .collect();
        let want = [("deaf", "stopping_stalled"), ("going", "running"), ("held", "paused")];
        assert_eq!(listed, want.map(|(id, state)| (id.to_string(), state.to_string())));
        // And it goes on as any paused machine.
        let answer = agent.handle(r#"{"v":1,"id":1,"op":"continue","machine":"held"}"#);
        assert!(answer.contains(r#""ok":true"#), "{answer}");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
    }

    #[test]
    fn native_vmm_sock_and_vmm_pid_support_adoption_pause_continue_and_shutdown() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let run = crate::store::run_folder(&machines, "native-vm");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join(crate::vmm::BACKEND_MARKER_FILE), "guesthouse-vmm\n").unwrap();
        std::fs::write(run.join(crate::vmm::NATIVE_PID_FILE), format!("{}\n", std::process::id())).unwrap();

        let listener = UnixListener::bind(run.join(crate::vmm::NATIVE_CONTROL_SOCKET)).unwrap();
        let (said, heard) = mpsc::channel();
        thread::spawn(move || {
            let mut running = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let op = req["op"].as_str().unwrap_or_default().to_owned();
                let reply = match op.as_str() {
                    "status" => serde_json::json!({"ok": true, "running": running}),
                    "stop" => {
                        running = false;
                        serde_json::json!({"ok": true})
                    }
                    "cont" => {
                        running = true;
                        serde_json::json!({"ok": true})
                    }
                    "powerdown" | "quit" => serde_json::json!({"ok": true}),
                    _ => serde_json::json!({"ok": false, "error": "unknown"}),
                };
                let _ = writeln!(stream, "{reply}");
                let _ = said.send(op);
            }
        });

        let agent = Agent::new(config(machines));
        let listed = agent.list().into_iter().find(|m| m.machine == "native-vm").unwrap();
        assert_eq!(listed.state, "running");
        while heard.recv_timeout(Duration::from_millis(50)).is_ok() {}

        let pause_reply = agent.handle(r#"{"v":1,"id":1,"op":"pause","machine":"native-vm"}"#);
        assert!(pause_reply.contains(r#""ok":true"#), "{pause_reply}");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "stop");
        assert_eq!(agent.list().into_iter().find(|m| m.machine == "native-vm").unwrap().state, "paused");

        let cont_reply = agent.handle(r#"{"v":1,"id":2,"op":"continue","machine":"native-vm"}"#);
        assert!(cont_reply.contains(r#""ok":true"#), "{cont_reply}");
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "cont");
        assert_eq!(agent.list().into_iter().find(|m| m.machine == "native-vm").unwrap().state, "running");

        let shut_reply = agent.handle(r#"{"v":1,"id":3,"op":"shutdown","machine":"native-vm"}"#);
        assert!(shut_reply.contains(r#""ok":true"#), "{shut_reply}");
        // A continue whose answer the agent has not read yet is sent once more first.
        let next = std::iter::from_fn(|| heard.recv_timeout(WAIT).ok()).find(|op| op != "cont");
        assert_eq!(next.as_deref(), Some("powerdown"));
    }
}
