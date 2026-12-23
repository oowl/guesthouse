//! Detached per-machine idle watcher (`guesthouse-task idle-watch MACHINE`).
//!
//! Off by default (`IdleAction::Off`). When enabled for a machine, it outlives the app without
//! writing a `guesthouse-task.json` record (so the machine does not appear busy), checks idleness
//! once a minute, requires two consecutive quiet readings, and either pauses the machine or asks
//! the guest for a non-forced shut down. It exits once QEMU ends or the setting is turned off.

use super::{Limits, Verdict, judge, take};
use crate::actions::PAUSE_TASK;
use crate::context::{Context, SLOT_VARIABLE, make_private_folder};
use crate::daemon::detached;
use crate::failure::Result;
use crate::log::{open_for_appending, write_log};
use crate::machine::{Kind, Machine, load};
use crate::pause::{IdleAction, on_purpose, read_settings, refusal};
use crate::processes::running_machine;
use crate::tasks::{State, TASK_PROGRAM, launch, status};
use crate::vm_control::vm_in_slot;
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Subcommand of `guesthouse-task` that runs this watcher without creating a task record.
pub const WATCH_SUBCOMMAND: &str = "idle-watch";
const PID_FILE: &str = "idle-watch.pid";
const WATCH_INTERVAL: Duration = Duration::from_secs(60);
const SLEEP_SLICE: Duration = Duration::from_secs(5);
const QUIET_TICKS_REQUIRED: u32 = 2;
const GENTLE_SHUTDOWN_SECONDS: u64 = 15;

fn pid_file(context: &Context, slot: Option<Slot>) -> PathBuf {
    context.notes_folder(slot).join(PID_FILE)
}

/// Whether an `idle-watch` process for `machine` is already alive in `slot`.
pub fn watcher_alive(context: &Context, machine: &Machine, slot: Slot) -> bool {
    let Ok(text) = fs::read_to_string(pid_file(context, Some(slot))) else { return false };
    let Ok(pid) = text.trim().parse::<u32>() else { return false };
    let Ok(raw) = fs::read(context.processes.join(pid.to_string()).join("cmdline")) else { return false };
    let words: Vec<String> = raw
        .split(|&byte| byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    let is_task = words.first().is_some_and(|arg| arg.ends_with(TASK_PROGRAM));
    is_task && words.get(1).map(String::as_str) == Some(WATCH_SUBCOMMAND) && words.get(2) == Some(&machine.id)
}

/// Starts the detached idle watcher for `machine` in `slot` if its idle action is enabled and no
/// watcher is already running. Does nothing when idle watching is off (the default).
pub fn ensure_watcher(context: &Context, machine: &Machine, slot: Slot) {
    if read_settings(context, machine).idle_action == IdleAction::Off {
        return;
    }
    if watcher_alive(context, machine, slot) {
        return;
    }
    let Ok(log) = open_for_appending(context) else { return };
    let Ok(err_log) = log.try_clone() else { return };
    let _ = detached(Command::new(context.paths.binary(TASK_PROGRAM)).arg(WATCH_SUBCOMMAND).arg(&machine.id))
        .env(SLOT_VARIABLE, slot.number().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err_log))
        .spawn();
}

/// Pure consecutive-idle counter so a brief lull never triggers an action.
#[derive(Debug, Default)]
struct WatchTracker {
    quiet_ticks: u32,
    /// When the machine was last seen held. Somebody who lets it go on wants it, and the guest still
    /// counts its last input from before, as its own time stood still.
    held_at: Option<Duration>,
}

impl WatchTracker {
    fn reset(&mut self) {
        self.quiet_ticks = 0;
    }

    fn held(&mut self, now: Duration) {
        self.quiet_ticks = 0;
        self.held_at = Some(now);
    }

    /// Whether the machine went on less than `limit` ago.
    fn just_went_on(&self, now: Duration, limit: Duration) -> bool {
        self.held_at.is_some_and(|held| now.saturating_sub(held) < limit)
    }

    fn step(&mut self, verdict: &Verdict, action: IdleAction) -> Option<IdleAction> {
        if action == IdleAction::Off {
            self.quiet_ticks = 0;
            return None;
        }
        match verdict {
            Verdict::Idle => {
                self.quiet_ticks += 1;
                if self.quiet_ticks >= QUIET_TICKS_REQUIRED {
                    self.quiet_ticks = 0;
                    Some(action)
                } else {
                    None
                }
            }
            Verdict::Busy(_) | Verdict::CannotTell(_) => {
                self.quiet_ticks = 0;
                None
            }
        }
    }
}

/// Main loop of `guesthouse-task idle-watch MACHINE`, running in `context.slot`.
pub fn run_watcher(context: &Context, machine_id: &str) -> Result<()> {
    let Ok(initial) = load(context, machine_id) else { return Ok(()) };
    if read_settings(context, &initial).idle_action == IdleAction::Off {
        return Ok(());
    }
    let _ = make_private_folder(&context.notes_folder(None));
    let my_pid = std::process::id();
    let _ = fs::write(
        pid_file(context, None),
        format!(
            "{my_pid}
"
        ),
    );

    let mut tracker = WatchTracker::default();
    let slices = (WATCH_INTERVAL.as_secs() / SLEEP_SLICE.as_secs()).max(1);
    'watch: loop {
        for _ in 0..slices {
            context.clock.sleep(SLEEP_SLICE);
            let Ok(machine) = load(context, machine_id) else { break 'watch };
            if read_settings(context, &machine).idle_action == IdleAction::Off {
                break 'watch;
            }
            if running_machine(context, &machine).is_none_or(|(s, _)| s != context.slot.number()) {
                break 'watch;
            }
            if on_purpose(context, &machine, None) {
                tracker.held(context.clock.now());
            }
        }
        let Ok(machine) = load(context, machine_id) else { break };
        let settings = read_settings(context, &machine);
        if settings.idle_action == IdleAction::Off {
            break;
        }
        let Some((slot, qemu)) = running_machine(context, &machine) else {
            break;
        };
        if slot != context.slot.number() {
            break;
        }
        let found = status(context, &machine);
        let limit = Duration::from_secs(60 * u64::from(settings.idle_minutes));
        if found.state != State::Running
            || found.busy
            || machine.installing
            || tracker.just_went_on(context.clock.now(), limit)
        {
            tracker.reset();
            continue;
        }
        let reading = take(context, &machine, slot, qemu.seen.pid);
        let limits = Limits::new(u64::from(settings.idle_minutes));
        let verdict = judge(&reading, &limits);
        if let Some(action) = tracker.step(&verdict, settings.idle_action) {
            act_on_idle(context, &machine, action);
        }
    }

    if fs::read_to_string(pid_file(context, None)).ok().and_then(|s| s.trim().parse::<u32>().ok())
        == Some(my_pid)
    {
        let _ = fs::remove_file(pid_file(context, None));
    }
    Ok(())
}

fn act_on_idle(context: &Context, machine: &Machine, action: IdleAction) {
    match action {
        IdleAction::Off => {}
        IdleAction::Pause => {
            if let Some(why) = refusal(context, machine) {
                let _ = write_log(context, &format!("{}: idle pause skipped: {why}", machine.name));
                return;
            }
            match launch(context, PAUSE_TASK, machine, &[], Some(context.slot)) {
                Ok(_) => {
                    let _ = write_log(context, &format!("{}: paused because it was idle", machine.name));
                }
                Err(error) => {
                    let _ = write_log(context, &format!("{}: idle pause failed: {error}", machine.name));
                }
            }
        }
        IdleAction::Shutdown => {
            gentle_shutdown(context, machine);
        }
    }
}

/// Non-forced shut down when idle: never cuts power and never passes `-Force`, so programs with
/// unsaved work can hold the shutdown.
fn gentle_shutdown(context: &Context, machine: &Machine) {
    let _ = write_log(context, &format!("{}: asking to shut down because it was idle", machine.name));
    if machine.kind == Kind::Windows {
        let _ = context.ask_guest(machine, "Stop-Computer", GENTLE_SHUTDOWN_SECONDS, None);
    } else {
        let _ = vm_in_slot(context, None).powerdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::make_token;
    use crate::agent::stand_in::ScriptedAgent;
    use crate::idle::Busy;
    use crate::monitor::stand_in::RecordingMonitor;
    use crate::pause::{PauseSettings, write_settings};
    use crate::processes::stand_in::fake_process;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::sync::Arc;

    #[test]
    fn tracker_requires_two_consecutive_idle_readings_and_resets_on_busy_or_open() {
        let mut tracker = WatchTracker::default();
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Busy(vec![Busy::RemoteSessions(1)]), IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::CannotTell(vec!["no answer".into()]), IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), Some(IdleAction::Pause));
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None, "resets after firing");
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Off), None);
    }

    #[test]
    fn a_machine_that_went_on_has_its_whole_idle_time_before_it_is_held_again() {
        let minutes = |count: u64| Duration::from_secs(60 * count);
        let mut tracker = WatchTracker::default();
        assert!(!tracker.just_went_on(minutes(90), minutes(30)), "it was never held");
        assert_eq!(tracker.step(&Verdict::Idle, IdleAction::Pause), None);
        tracker.held(minutes(100));
        assert!(tracker.just_went_on(minutes(101), minutes(30)));
        assert!(!tracker.just_went_on(minutes(130), minutes(30)));
        assert_eq!(
            tracker.step(&Verdict::Idle, IdleAction::Pause),
            None,
            "being held starts the count again"
        );
    }

    #[test]
    fn watcher_alive_checks_pid_and_cmdline_identity() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") };
        let slot = slots::first();
        assert!(!watcher_alive(&context, &machine, slot));

        make_private_folder(&context.notes_folder(Some(slot))).unwrap();
        fs::write(
            pid_file(&context, Some(slot)),
            "77
",
        )
        .unwrap();
        fake_process(&context, 77, &["/bin/other"], &[], "");
        assert!(!watcher_alive(&context, &machine, slot), "unrelated pid must not match");

        fake_process(&context, 77, &["/p/guesthouse-task", WATCH_SUBCOMMAND, "lab"], &[], "");
        assert!(watcher_alive(&context, &machine, slot));
    }

    #[test]
    fn gentle_shutdown_never_forces_windows_and_uses_acpi_for_other_guests() {
        let scratch = Scratch::new();
        let mut context = scratch_context(&scratch);
        let agent = Arc::new(ScriptedAgent::answering(&[""]));
        let monitor = Arc::new(RecordingMonitor::default());
        context.agent = agent.clone();
        context.monitor = monitor.clone();

        let win = Machine { kind: Kind::Windows, ..Machine::new("w11", "W11", "/d", "/v") };
        win.save(&context).unwrap();
        make_token(&context, &win).unwrap();
        gentle_shutdown(&context, &win);
        let asked = agent.requests.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].2, "Stop-Computer");
        assert!(!asked[0].2.contains("Force"));

        let plain = Machine { kind: Kind::Plain, ..Machine::new("p", "P", "/d", "/v") };
        gentle_shutdown(&context, &plain);
        assert_eq!(monitor.asked().into_iter().map(|c| c.name).collect::<Vec<_>>(), ["system_powerdown"]);
    }

    #[test]
    fn ensure_watcher_does_nothing_when_off_by_default() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") };
        machine.save(&context).unwrap();
        let marker = scratch.path("spawned");
        scratch.program("program/guesthouse-task", &format!("#!/bin/sh\ntouch '{}'\n", marker.display()));
        ensure_watcher(&context, &machine, slots::first());
        assert!(!marker.exists(), "off by default must not spawn");

        write_settings(
            &context,
            &machine,
            &PauseSettings { idle_action: IdleAction::Pause, ..PauseSettings::default() },
        )
        .unwrap();
        // When a watcher is already alive, ensure_watcher does not spawn a duplicate.
        make_private_folder(&context.notes_folder(Some(slots::first()))).unwrap();
        fs::write(
            pid_file(&context, Some(slots::first())),
            "77
",
        )
        .unwrap();
        fake_process(&context, 77, &["/p/guesthouse-task", WATCH_SUBCOMMAND, "lab"], &[], "");
        ensure_watcher(&context, &machine, slots::first());
        assert!(!marker.exists(), "must not duplicate a live watcher");
    }
}
