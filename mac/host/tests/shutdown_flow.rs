// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shutting a machine down by its guest's helper or else by the power button, from the agent and from
//! `guesthouse-vm stop`, with `fake_vmm` standing in for the VMM and its guest.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config, Subscription};
use guesthouse_core::guest_channel::BEHIND_LOCK_SCREEN;
use guesthouse_core::protocol::Response;
use guesthouse_core::vmm::{NativeControl, VmmControl};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(15);

/// One machine `vm` in a folder of its own, its agent and what that tells.
struct World {
    agent: Agent,
    events: Receiver<String>,
    _keep: Subscription,
    dir: tempfile::TempDir,
}

impl World {
    /// The machine runs, with a guest that does as `quirk` says (`fake_vmm`).
    fn running(quirk: &str) -> World {
        // Short, for the sockets in it.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let folder = dir.path().join("Machines/vm");
        fs::create_dir_all(&folder).unwrap();
        for file in ["code.fd", "vars.fd", &format!("{quirk}.img")] {
            fs::write(folder.join(file), b"").unwrap();
        }
        let json = format!(
            r#"{{"name": "vm", "kind": "windows", "cores": 2, "memory_mb": 512,
                "disk": "{quirk}.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"}}"#
        );
        fs::write(folder.join("machine.json"), json).unwrap();
        let agent = Agent::new(Config {
            machines: dir.path().join("Machines"),
            qemu: None,
            native_vmm: Some(support::vmm_binary(dir.path())),
            rmhost: None,
            pvg_host: Some(support::graphics_process(dir.path())),
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_millis(2500),
            // What is told between the presses is looked at in between, also on a busy machine.
            second_press_after: Duration::from_millis(if quirk.contains("lockscreen") { 2500 } else { 1000 }),
            start_timeout: Duration::from_secs(10),
        });
        let (sender, events) = mpsc::channel();
        let keep = agent.subscribe(sender);
        let world = World { agent, events, _keep: keep, dir };
        assert!(world.ask("start").ok);
        world.goes_to("running");
        world
    }

    fn ask(&self, op: &str) -> Response {
        let line = format!(r#"{{"v":1,"id":1,"op":"{op}","machine":"vm"}}"#);
        serde_json::from_str(&self.agent.handle(&line)).unwrap()
    }

    /// The states the machine goes through until it is in `state`.
    fn goes_to(&self, state: &str) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Ok(line) = self.events.recv_timeout(left) else { break };
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            if event["event"] != "state" {
                continue;
            }
            seen.push(event["state"].as_str().unwrap().to_owned());
            if seen.last().is_some_and(|last| last == state) {
                return seen;
            }
        }
        panic!("never {state}; saw {seen:?}");
    }

    /// Why the machine is in its state, when the agent has something to say.
    fn reason(&self) -> Option<String> {
        self.agent.list().into_iter().find(|state| state.machine == "vm").unwrap().reason
    }

    fn run_folder(&self) -> PathBuf {
        self.dir.path().join("Run/vm")
    }

    /// The machine's control socket, for what its guest does by itself.
    fn vmm(&self) -> NativeControl {
        NativeControl::new(self.run_folder().join("vmm.sock"))
    }

    /// How many lines the stand-in wrote to `file`: a press of the power button, or a request.
    fn count(&self, file: &str) -> usize {
        fs::read_to_string(self.run_folder().join(file)).map_or(0, |text| text.lines().count())
    }

    fn presses(&self) -> usize {
        self.count("fake-vmm.presses")
    }

    /// `guesthouse-vm stop vm`, where no agent answers: what it says, and whether it worked.
    fn stop_from_the_command_line(&self) -> Result<String, String> {
        let mut said = Vec::new();
        let words = ["stop".to_owned(), "vm".to_owned()];
        guesthouse_core::cli::run(&self.dir.path().join("Machines"), &words, &mut said)
            .map(|()| String::from_utf8(said).unwrap())
            .map_err(|problem| format!("{problem:?}"))
    }
}

/// Plasma takes the power button as a question, and passes over the second press.
#[test]
fn a_guest_whose_desktop_asks_first_is_powered_off_by_its_helper() {
    let world = World::running("askshelper");
    assert!(world.ask("shutdown").ok);
    assert_eq!(world.goes_to("off"), ["stopping", "off"]);
    assert_eq!((world.count("fake-vmm.asked"), world.presses()), (1, 0));
}

#[test]
fn a_restart_by_the_helper_starts_the_machine_again() {
    let world = World::running("askshelper");
    assert!(world.ask("restart").ok);
    assert_eq!(world.goes_to("running"), ["stopping", "off", "starting", "running"]);
    assert_eq!(world.presses(), 0);
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}

/// `guesthouse-vm stop` where no agent answers: it asks and presses as the agent does.
#[test]
fn stop_without_an_agent_asks_the_helper_or_else_presses_twice() {
    for (quirk, pressed) in [("askshelper", 0), ("wakesfirst", 2)] {
        let world = World::running(quirk);
        assert!(world.stop_from_the_command_line().unwrap().ends_with("stopped.\n"));
        world.goes_to("off");
        assert_eq!(world.presses(), pressed, "{quirk}");
    }
}

/// Nobody chose Shut Down then, so the desktop may ask about unsaved work.
#[test]
fn closing_a_window_or_the_app_presses_the_button_and_leaves_the_helper_alone() {
    let world = World::running("askshelper");
    let close = r#"{"v":1,"id":1,"op":"close","machine":"vm","shutdown_by_default":true}"#;
    assert!(world.agent.handle(close).contains(r#""ok":true"#));
    assert_eq!(world.goes_to("stopping_stalled"), ["stopping", "stopping_stalled"]);
    assert_eq!((world.count("fake-vmm.asked"), world.presses()), (0, 2));
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}

#[test]
fn a_guest_that_did_not_go_can_be_asked_again() {
    let world = World::running("stubborn");
    assert!(world.ask("shutdown").ok);
    assert!(!world.ask("shutdown").ok, "one request at a time");
    assert_eq!(world.goes_to("stopping_stalled"), ["stopping", "stopping_stalled"]);
    // What kept it may be gone by now, so the button is pressed again.
    let before = world.presses();
    assert!(world.ask("shutdown").ok);
    assert_eq!(world.goes_to("stopping_stalled"), ["stopping", "stopping_stalled"]);
    assert!(world.presses() > before);
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}

/// Windows passes over the power button then. The reason is told while it is pressed once more.
#[test]
fn a_windows_locked_with_someone_signed_in_is_pressed_twice_then_runs_on_and_says_why() {
    let world = World::running("lockscreen");
    assert_eq!(world.reason(), None);
    for (nth, ask) in ["shutdown", "restart"].into_iter().enumerate() {
        assert!(world.ask(ask).ok);
        assert_eq!(world.goes_to("stopping"), ["stopping"]);
        assert_eq!(world.reason(), None);
        // The same state again, now with the reason, before the second press.
        assert_eq!(world.goes_to("stopping"), ["stopping"]);
        assert_eq!(world.reason().as_deref(), Some(BEHIND_LOCK_SCREEN));
        assert_eq!(world.presses(), 2 * nth + 1, "{ask}");
        assert_eq!(world.goes_to("running"), ["running"]);
        assert_eq!(world.reason().as_deref(), Some(BEHIND_LOCK_SCREEN));
        assert_eq!(world.presses(), 2 * nth + 2, "{ask}");
    }
    // It runs as before: its own restart brings it back, with nothing left to say.
    world.vmm().reset().unwrap();
    assert_eq!(world.goes_to("running"), ["starting", "running"]);
    assert_eq!(world.reason(), None);
    assert!(world.ask("force_off").ok);
    assert_eq!(world.goes_to("off"), ["stopping", "off"]);
}

/// The first press may only have woken the display.
#[test]
fn a_locked_windows_that_goes_at_the_second_press_is_started_again_for_a_restart() {
    let world = World::running("lockscreen-wakesfirst");
    assert!(world.ask("restart").ok);
    assert_eq!(world.goes_to("running"), ["stopping", "stopping", "off", "starting", "running"]);
    assert_eq!((world.reason(), world.presses()), (None, 2));
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}

#[test]
fn a_restart_windows_passed_over_does_not_follow_its_own_shutdown_later() {
    let world = World::running("lockscreen");
    assert!(world.ask("restart").ok);
    world.goes_to("running");
    // The person signs in and shuts it down there: the VMM leaves as it does at that.
    world.vmm().quit().unwrap();
    assert_eq!(world.goes_to("off"), ["off"]);
    assert!(world.events.recv_timeout(Duration::from_secs(1)).is_err(), "it stays off");
    assert_eq!(world.count("fake-vmm.presses"), 2);
}

#[test]
fn stop_without_an_agent_tells_of_a_locked_windows_at_once_and_gives_up_after_the_second_press() {
    let world = World::running("lockscreen");
    let began = Instant::now();
    let said = world.stop_from_the_command_line().unwrap_err();
    assert!(said.contains(BEHIND_LOCK_SCREEN), "{said}");
    assert!(began.elapsed() < Duration::from_secs(20), "not the whole minute");
    assert_eq!(world.presses(), 2);
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}

/// A shutdown lets a paused machine go on first, and the clock of its guest stood until then.
#[test]
fn a_paused_windows_that_runs_on_has_its_clock_looked_at() {
    let world = World::running("lockscreen");
    let deadline = Instant::now() + WAIT;
    let clock_checks = || {
        let said = fs::read_to_string(world.run_folder().join("fake-vmm.hellos")).unwrap_or_default();
        said.lines().filter(|line| *line == "clock").count()
    };
    assert!(world.ask("pause").ok);
    world.goes_to("paused");
    let before = clock_checks();
    assert!(world.ask("shutdown").ok);
    world.goes_to("running");
    while clock_checks() == before {
        assert!(Instant::now() < deadline, "its clock stays behind");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(world.ask("force_off").ok);
    world.goes_to("off");
}
