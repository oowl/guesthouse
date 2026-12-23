// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Where a machine stands, and the moves between states. It is a pure function of the state and
//! an event, so every rule is tested without a process: the agent turns what happens (a request,
//! QEMU answering, QEMU exiting) into events and applies them one at a time.

use guesthouse_state_core::common::State;
use std::fmt;
use std::path::{Path, PathBuf};

/// When a machine failed: before it was up, or in the middle of a run without being asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Start,
    Run,
}

/// Where a machine stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Stopped,
    /// QEMU is started but has not opened its control socket yet.
    Starting,
    Running,
    /// A live QEMU whose monitor has not confirmed the run state yet.
    Unresponsive,
    /// QEMU holds the guest (QMP `stop`): its processors stand, its memory and devices stay, its
    /// disk writes are flushed. Only this host has it; see `PAUSED`.
    Paused,
    /// The guest was asked to power off, or QEMU is being forced off. `stalled` is set when it
    /// has not gone in time; only then does the card offer Force Off.
    ShuttingDown {
        stalled: bool,
    },
    /// It could not start or it stopped unexpectedly, with a one-line reason, which of the two
    /// it was, and the log that tells more when there is one.
    Failed {
        reason: String,
        stage: Stage,
        log: Option<PathBuf>,
    },
}

/// The wire name of a paused machine, and the word it is shown with. The shared states
/// (`guesthouse_state_core`) have the same name and word since the Linux host learned to pause, and
/// this host keeps its own as it always has. The Mac app reads a state as a string, and one that does
/// not know this name shows the machine as Off.
pub const PAUSED: (&str, &str) = ("paused", "Paused");

impl Status {
    /// The shared state this is, if it is one. The wire name and the word shown come from the
    /// shared crate, so every host says them alike; the reason of a failure stays here, beside
    /// the state. A paused machine is this host's own (`PAUSED`).
    pub fn shared(&self) -> Option<State> {
        Some(match self {
            Status::Stopped => State::Off,
            Status::Starting => State::Starting,
            Status::Running => State::Running,
            Status::Paused | Status::Unresponsive => return None,
            Status::ShuttingDown { stalled: false } => State::Stopping,
            Status::ShuttingDown { stalled: true } => State::StoppingStalled,
            Status::Failed { .. } => State::Failed,
        })
    }

    /// The name a state goes by in messages: the shared wire name (`off`, `stopping_stalled`...),
    /// or `paused`.
    pub fn name(&self) -> String {
        match self.shared().map(serde_json::to_value) {
            Some(Ok(serde_json::Value::String(name))) => name,
            Some(_) => String::new(),
            None if *self == Status::Unresponsive => "unresponsive".into(),
            None => PAUSED.0.into(),
        }
    }

    /// The word a state is shown with (Off, Still stopping, Paused...).
    pub fn title(&self) -> &'static str {
        if *self == Status::Unresponsive {
            "Not responding"
        } else {
            self.shared().map_or(PAUSED.1, State::name)
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Status::Failed { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// Whether a failure came at the start or in the middle of a run.
    pub fn stage(&self) -> Option<Stage> {
        match self {
            Status::Failed { stage, .. } => Some(*stage),
            _ => None,
        }
    }

    /// The log of a failure.
    pub fn log(&self) -> Option<&Path> {
        match self {
            Status::Failed { log, .. } => log.as_deref(),
            _ => None,
        }
    }

    pub fn stalled(&self) -> bool {
        matches!(self, Status::ShuttingDown { stalled: true })
    }

    /// Whether a QEMU process is, or may be, there.
    pub fn is_alive(&self) -> bool {
        matches!(
            self,
            Status::Starting
                | Status::Running
                | Status::Paused
                | Status::Unresponsive
                | Status::ShuttingDown { .. }
        )
    }
}

/// Something that happened to a machine. The first five come from the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Start,
    ShutDown,
    ForceOff,
    /// Hold a running machine (QMP `stop`). A paused one stays paused.
    Pause,
    /// Let a paused machine go on (QMP `cont`). A running one stays running.
    Continue,
    /// The start that follows a guest's own restart (`Ending::restarts`).
    StartAgain,
    /// QEMU could not be started at all.
    StartRefused {
        reason: String,
    },
    /// QEMU opened its control socket.
    Ready,
    /// QEMU did not open its control socket in time.
    StartTimedOut,
    /// The guest has not gone in time after being asked, or after a force off.
    ShutdownStalled,
    /// The guest was asked to power off and is known to pass over it, so it runs on.
    ShutdownPassedOver,
    /// The QEMU process is gone (or the graphics process, which takes the machine with it).
    Exited(Ending),
}

/// What is known of how QEMU ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ending {
    /// It ended the way a guest that powers itself off ends it: exit status 0 with no word of a
    /// signal, or, for a QEMU the agent found running, removal of its pid file without a
    /// signal or fatal error. A running machine that ends clean is stopped, not failed.
    pub clean: bool,
    /// The guest restarts (Restart in the guest, or Force Restart): the VMM left so that another
    /// can take its place.
    pub restarts: bool,
    /// How it ended, in words ("QEMU crashed (signal 11, SIGSEGV)"); empty when nothing is known.
    pub how: String,
    /// The first line it printed, which says why a start failed.
    pub first_line: Option<String>,
    /// The last line it printed, its last words in the middle of a run.
    pub last_line: Option<String>,
    /// Where its output is.
    pub log: Option<PathBuf>,
}

impl Ending {
    /// An end that says nothing, with this `how`.
    pub fn new(clean: bool, how: impl Into<String>) -> Ending {
        Ending { clean, how: how.into(), ..Ending::default() }
    }

    fn backend_name(&self) -> &'static str {
        crate::vmm::VmmKind::GuesthouseVmm.display_name()
    }

    /// Why a start failed: the first line the VMM printed, else how it ended.
    fn start_reason(&self) -> String {
        self.first_line
            .clone()
            .or_else(|| (!self.how.is_empty()).then(|| self.how.clone()))
            .unwrap_or_else(|| format!("{} exited before it was ready", self.backend_name()))
    }

    /// Why a running machine is gone: how it ended, and the last line it printed.
    fn run_reason(&self) -> String {
        let fallback;
        let how = if self.how.is_empty() {
            fallback = format!("{} ended without being asked", self.backend_name());
            fallback.as_str()
        } else {
            self.how.as_str()
        };
        match self.last_line.as_deref() {
            Some(line) if !how.contains(line) => format!("{how}. Its log ends: {line}"),
            _ => how.to_string(),
        }
    }
}

/// A request that does not fit where the machine stands, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The state after `event`. What the user asks for that does not fit is refused; what the
/// machinery reports late (QEMU answering after a force off, say) changes nothing.
pub fn next(status: &Status, event: &Event) -> Result<Status, Refused> {
    use Status::*;
    let unchanged = || Ok(status.clone());
    match event {
        Event::Start => match status {
            Stopped | Failed { .. } => Ok(Starting),
            _ => Err(refuse(format!("the machine is {}", words(status)))),
        },
        Event::ShutDown => match status {
            // Continued first, so the guest can hear the power button (`agent::pause`).
            // A shutdown that stalled may be asked for again: what kept the guest may be gone.
            Running | Paused | ShuttingDown { stalled: true } => Ok(ShuttingDown { stalled: false }),
            Unresponsive => Err(refuse("the machine is not responding".into())),
            Starting => Err(refuse("the machine is still starting; use Force Off".into())),
            ShuttingDown { .. } => Err(refuse("the machine is already shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::ForceOff => match status {
            // QMP `quit` ends a held QEMU as well; it is not continued first.
            Starting | Running | Paused | Unresponsive | ShuttingDown { .. } => {
                Ok(ShuttingDown { stalled: false })
            }
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::Pause => match status {
            Running | Paused => Ok(Paused),
            Unresponsive => Err(refuse("the machine is not responding".into())),
            Starting => Err(refuse("the machine is still starting".into())),
            ShuttingDown { .. } => Err(refuse("the machine is shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::Continue => match status {
            Paused | Running => Ok(Running),
            Unresponsive => Err(refuse("the machine is not responding".into())),
            Starting => Err(refuse("the machine is still starting".into())),
            ShuttingDown { .. } => Err(refuse("the machine is shutting down".into())),
            Stopped | Failed { .. } => Err(refuse("the machine is not running".into())),
        },
        Event::StartAgain => match status {
            Starting => Ok(Starting),
            _ => Err(refuse(format!("the machine is {}", words(status)))),
        },
        Event::StartRefused { reason } => match status {
            Starting => Ok(Failed { reason: reason.clone(), stage: Stage::Start, log: None }),
            // Forced off before there was a QEMU, and now there will be none.
            ShuttingDown { .. } => Ok(Stopped),
            _ => unchanged(),
        },
        Event::Ready => match status {
            Starting => Ok(Running),
            _ => unchanged(),
        },
        Event::StartTimedOut => match status {
            Starting => Ok(Failed {
                reason: "QEMU did not open its control socket in time".into(),
                stage: Stage::Start,
                log: None,
            }),
            _ => unchanged(),
        },
        Event::ShutdownStalled => match status {
            ShuttingDown { .. } => Ok(ShuttingDown { stalled: true }),
            _ => unchanged(),
        },
        Event::ShutdownPassedOver => match status {
            ShuttingDown { .. } => Ok(Running),
            _ => unchanged(),
        },
        Event::Exited(ending) => match status {
            // Never off in between: the window stays open, and an install goes on.
            Starting | Running | Paused | Unresponsive if ending.restarts => Ok(Starting),
            Starting => {
                Ok(Failed { reason: ending.start_reason(), stage: Stage::Start, log: ending.log.clone() })
            }
            Running | Paused | Unresponsive if ending.clean => Ok(Stopped),
            Running | Paused | Unresponsive => {
                Ok(Failed { reason: ending.run_reason(), stage: Stage::Run, log: ending.log.clone() })
            }
            // Whatever the status, it went because it was asked to.
            ShuttingDown { .. } => Ok(Stopped),
            Stopped | Failed { .. } => unchanged(),
        },
    }
}

/// Whether a reset fits where the machine stands: only a running machine is reset.
pub fn can_reset(status: &Status) -> Result<(), Refused> {
    match status {
        Status::Running => Ok(()),
        Status::Unresponsive => Err(refuse("the machine is not responding".into())),
        Status::Paused => Err(refuse("Continue the machine before a force restart.".into())),
        Status::Starting => Err(refuse("the machine is still starting; use Force Off".into())),
        Status::ShuttingDown { .. } => Err(refuse("the machine is shutting down".into())),
        Status::Stopped | Status::Failed { .. } => Err(refuse("the machine is not running".into())),
    }
}

fn refuse(message: String) -> Refused {
    Refused(message)
}

fn words(status: &Status) -> &'static str {
    match status {
        Status::Stopped => "stopped",
        Status::Starting => "already starting",
        Status::Running => "already running",
        Status::Unresponsive => "not responding",
        Status::Paused => "paused; continue it, shut it down or force it off",
        Status::ShuttingDown { .. } => "shutting down",
        Status::Failed { .. } => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::*;

    fn exited(clean: bool, how: &str) -> Event {
        Event::Exited(Ending::new(clean, how))
    }

    fn failed(reason: &str) -> Status {
        Failed { reason: reason.into(), stage: Stage::Start, log: None }
    }

    fn failed_running(reason: &str) -> Status {
        Failed { reason: reason.into(), stage: Stage::Run, log: None }
    }

    #[test]
    fn a_normal_life() {
        let mut status = Stopped;
        for (event, expected) in [
            (Event::Start, Starting),
            (Event::Ready, Running),
            (Event::ShutDown, ShuttingDown { stalled: false }),
            (exited(true, ""), Stopped),
        ] {
            status = next(&status, &event).unwrap();
            assert_eq!(status, expected);
        }
    }

    #[test]
    fn start_is_for_stopped_and_failed_machines_only() {
        assert_eq!(next(&Stopped, &Event::Start), Ok(Starting));
        assert_eq!(next(&failed("x"), &Event::Start), Ok(Starting));
        for status in [Starting, Running, ShuttingDown { stalled: false }] {
            assert!(next(&status, &Event::Start).is_err());
        }
    }

    #[test]
    fn shut_down_needs_a_running_machine() {
        assert_eq!(next(&Running, &Event::ShutDown), Ok(ShuttingDown { stalled: false }));
        for status in [Stopped, Starting, failed("x"), ShuttingDown { stalled: false }] {
            assert!(next(&status, &Event::ShutDown).is_err(), "{status:?}");
        }
    }

    #[test]
    fn a_stalled_shutdown_is_asked_for_again() {
        let stalled = ShuttingDown { stalled: true };
        assert_eq!(next(&stalled, &Event::ShutDown), Ok(ShuttingDown { stalled: false }));
    }

    #[test]
    fn force_off_works_on_anything_alive() {
        for status in [Starting, Running, ShuttingDown { stalled: true }] {
            assert_eq!(next(&status, &Event::ForceOff), Ok(ShuttingDown { stalled: false }));
        }
        assert!(next(&Stopped, &Event::ForceOff).is_err());
        assert!(next(&failed("x"), &Event::ForceOff).is_err());
    }

    #[test]
    fn only_a_running_machine_is_reset() {
        assert_eq!(can_reset(&Running), Ok(()));
        for status in [Starting, ShuttingDown { stalled: false }, Stopped, failed("x")] {
            assert!(can_reset(&status).is_err(), "{status:?}");
        }
    }

    #[test]
    fn a_guest_that_restarts_is_starting_again_and_never_off() {
        let restarts = Event::Exited(Ending { restarts: true, ..Ending::new(true, "") });
        for status in [Starting, Running, Paused, Unresponsive] {
            assert_eq!(next(&status, &restarts), Ok(Starting), "{status:?}");
        }
        assert_eq!(next(&Starting, &Event::StartAgain), Ok(Starting));
        // One the user asked to go is off, and nothing starts it again behind their back.
        assert_eq!(next(&ShuttingDown { stalled: false }, &restarts), Ok(Stopped));
        for status in [Stopped, Running, ShuttingDown { stalled: false }, failed("x")] {
            assert!(next(&status, &Event::StartAgain).is_err(), "{status:?}");
        }
    }

    #[test]
    fn a_stall_is_only_marked_while_shutting_down() {
        assert_eq!(
            next(&ShuttingDown { stalled: false }, &Event::ShutdownStalled),
            Ok(ShuttingDown { stalled: true })
        );
        assert_eq!(next(&Running, &Event::ShutdownStalled), Ok(Running));
        assert_eq!(next(&Stopped, &Event::ShutdownStalled), Ok(Stopped));
    }

    #[test]
    fn a_shutdown_the_guest_passes_over_leaves_it_running() {
        let passed_over = Event::ShutdownPassedOver;
        assert_eq!(next(&ShuttingDown { stalled: false }, &passed_over), Ok(Running));
        assert_eq!(next(&Stopped, &passed_over), Ok(Stopped));
        // So its own restart later is a restart, not the end of that shutdown.
        let restarts = Event::Exited(Ending { restarts: true, ..Ending::new(true, "") });
        assert_eq!(next(&Running, &restarts), Ok(Starting));
    }

    #[test]
    fn a_failed_start_keeps_its_reason() {
        let refused = Event::StartRefused { reason: "no QEMU".into() };
        assert_eq!(next(&Starting, &refused), Ok(failed("no QEMU")));
        assert_eq!(next(&Starting, &exited(false, "cannot open disk")), Ok(failed("cannot open disk")));
        // Even a clean exit before the machine was up is a failure.
        assert_eq!(
            next(&Starting, &exited(true, "")),
            Ok(failed("guesthouse-vmm exited before it was ready"))
        );
        assert!(matches!(next(&Starting, &Event::StartTimedOut), Ok(Failed { .. })));
    }

    #[test]
    fn exiting_by_itself_is_told_from_a_crash() {
        assert_eq!(next(&Running, &exited(true, "")), Ok(Stopped));
        assert_eq!(
            next(&Running, &exited(false, "QEMU exited with status 3")),
            Ok(failed_running("QEMU exited with status 3"))
        );
    }

    #[test]
    fn a_failure_says_whether_it_came_at_the_start_or_in_the_middle_of_a_run() {
        let log = PathBuf::from("/run/win/qemu.log");
        let ending = Ending {
            clean: false,
            restarts: false,
            how: "QEMU was ended by signal 9 (SIGKILL)".into(),
            first_line: Some("qemu: warning: an early word".into()),
            last_line: Some("qemu: hvf: something late".into()),
            log: Some(log.clone()),
        };
        let at_start = next(&Starting, &Event::Exited(ending.clone())).unwrap();
        assert_eq!(at_start.stage(), Some(Stage::Start));
        assert_eq!(at_start.reason(), Some("qemu: warning: an early word"));
        let mid_run = next(&Running, &Event::Exited(ending)).unwrap();
        assert_eq!(mid_run.stage(), Some(Stage::Run));
        assert_eq!(
            mid_run.reason(),
            Some("QEMU was ended by signal 9 (SIGKILL). Its log ends: qemu: hvf: something late")
        );
        assert_eq!(mid_run.log(), Some(log.as_path()));
        // Nothing known is said as such, never as a clean stop.
        assert_eq!(
            next(&Running, &exited(false, "")),
            Ok(failed_running("guesthouse-vmm ended without being asked"))
        );
        assert_eq!(Running.stage(), None);
    }

    #[test]
    fn leaving_while_shutting_down_is_a_stop_even_after_a_signal() {
        assert_eq!(next(&ShuttingDown { stalled: true }, &exited(false, "signal 15")), Ok(Stopped));
    }

    #[test]
    fn late_news_changes_nothing() {
        assert_eq!(next(&Stopped, &Event::Ready), Ok(Stopped));
        assert_eq!(next(&Running, &Event::Ready), Ok(Running));
        assert_eq!(next(&Running, &Event::StartTimedOut), Ok(Running));
        assert_eq!(next(&Stopped, &exited(true, "")), Ok(Stopped));
        assert_eq!(next(&failed("x"), &exited(true, "")), Ok(failed("x")));
        let late = Event::StartRefused { reason: "r".into() };
        assert_eq!(next(&Running, &late), Ok(Running));
        // Forced off while it started: there is no QEMU whose end would be told.
        assert_eq!(next(&ShuttingDown { stalled: true }, &late), Ok(Stopped));
    }

    #[test]
    fn pause_holds_a_running_machine_and_continue_lets_it_go_on() {
        assert_eq!(next(&Running, &Event::Pause), Ok(Paused));
        assert_eq!(next(&Paused, &Event::Continue), Ok(Running));
    }

    #[test]
    fn a_paused_machine_has_the_name_and_word_every_host_shares() {
        let wire = serde_json::to_value(State::Paused).unwrap();
        assert_eq!((wire.as_str().unwrap(), State::Paused.name()), PAUSED);
        assert_eq!((Paused.name(), Paused.title()), (PAUSED.0.to_owned(), PAUSED.1));
    }

    #[test]
    fn a_second_pause_and_a_continue_of_a_running_machine_change_nothing() {
        assert_eq!(next(&Paused, &Event::Pause), Ok(Paused));
        assert_eq!(next(&Running, &Event::Continue), Ok(Running));
    }

    #[test]
    fn pause_and_continue_need_a_machine_that_is_up() {
        for event in [Event::Pause, Event::Continue] {
            for status in [Stopped, Starting, failed("x"), ShuttingDown { stalled: false }] {
                assert!(next(&status, &event).is_err(), "{event:?} {status:?}");
            }
        }
        assert_eq!(next(&Starting, &Event::Pause).unwrap_err().0, "the machine is still starting");
        assert_eq!(next(&Stopped, &Event::Continue).unwrap_err().0, "the machine is not running");
    }

    #[test]
    fn a_paused_machine_shuts_down_and_is_forced_off_but_is_not_started() {
        assert_eq!(next(&Paused, &Event::ShutDown), Ok(ShuttingDown { stalled: false }));
        assert_eq!(next(&Paused, &Event::ForceOff), Ok(ShuttingDown { stalled: false }));
        let refused = next(&Paused, &Event::Start).unwrap_err();
        assert!(refused.0.starts_with("the machine is paused; continue it"), "{refused}");
    }

    #[test]
    fn qemu_ending_while_paused_ends_the_machine_as_if_it_ran() {
        assert_eq!(next(&Paused, &exited(true, "")), Ok(Stopped));
        assert_eq!(next(&Paused, &exited(false, "signal 9")), Ok(failed_running("signal 9")));
        // What the machinery reports late leaves a paused machine paused.
        for late in [Event::Ready, Event::StartTimedOut, Event::ShutdownStalled] {
            assert_eq!(next(&Paused, &late), Ok(Paused));
        }
    }

    #[test]
    fn a_paused_machine_is_alive_and_has_its_own_name() {
        assert!(Paused.is_alive());
        assert_eq!(Paused.name(), "paused");
        assert_eq!(Paused.title(), "Paused");
        assert_eq!(Paused.shared(), None);
        assert_eq!(Running.shared(), Some(State::Running));
        // The Mac host keeps Paused outside Status::shared() even though shared State now carries
        // the same wire name ("paused") for the Linux host.
        assert_eq!(serde_json::from_str::<State>(r#""paused""#).unwrap(), State::Paused);
    }

    #[test]
    fn names_and_reasons_for_messages() {
        assert_eq!(ShuttingDown { stalled: true }.name(), "stopping_stalled");
        assert_eq!(ShuttingDown { stalled: false }.name(), "stopping");
        assert_eq!(Stopped.name(), "off");
        assert_eq!(Stopped.title(), "Off");
        assert!(ShuttingDown { stalled: true }.stalled());
        assert!(!Running.stalled());
        assert_eq!(failed("why").reason(), Some("why"));
        assert_eq!(Running.reason(), None);
        assert!(Starting.is_alive() && !Stopped.is_alive() && !failed("x").is_alive());
    }

    #[test]
    fn native_vmm_log_fallback_messages_identify_guesthouse_vmm() {
        let log = Some(PathBuf::from("/run/fed/vmm.log"));
        let start_fail =
            next(&Starting, &Event::Exited(Ending { clean: true, log: log.clone(), ..Ending::default() }))
                .unwrap();
        assert_eq!(start_fail.reason(), Some("guesthouse-vmm exited before it was ready"));

        let run_fail =
            next(&Running, &Event::Exited(Ending { clean: false, log, ..Ending::default() })).unwrap();
        assert_eq!(run_fail.reason(), Some("guesthouse-vmm ended without being asked"));
    }
}
