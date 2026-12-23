//! Pause and continue against a pretend QEMU that remembers each command, and whether the note was
//! there when it came.

use super::super::tests::{machine, plain_task_context};
use super::super::{CONTINUE_TASK, PAUSE_TASK};
use super::*;
use crate::agent::stand_in::ScriptedAgent;
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::guest_shell::stand_in::ScriptedShell;
use crate::machine::Machine;
use crate::monitor::{Command, Monitor};
use crate::parking::Parking;
use crate::parking::stand_in::{RecordingDaemon, fake_daemon};
use crate::processes::stand_in::fake_process;
use crate::tasks::{State, status};
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use guesthouse_daemon::park;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Write};
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

/// For a QEMU that holds the guest at a stop and whose answer never comes.
const LOSE_STOP_ANSWER: &str = "lose the stop's answer";

/// A QEMU that holds and lets go as asked, and refuses the command named in `refuse`.
struct Qemu {
    note: PathBuf,
    state: Mutex<&'static str>,
    refuse: &'static str,
    heard: Mutex<Vec<(String, bool)>>,
}

impl Qemu {
    fn new(context: &Context, state: &'static str, refuse: &'static str) -> Arc<Self> {
        let note = context.notes_folder(None).join(crate::pause::NOTE_FILE);
        Arc::new(Self { note, state: Mutex::new(state), refuse, heard: Mutex::default() })
    }

    fn heard(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.heard.lock().unwrap())
    }

    fn names(&self) -> Vec<String> {
        self.heard().into_iter().map(|(name, _)| name).collect()
    }
}

impl Monitor for Qemu {
    fn ask(&self, _socket: &Path, command: &Command) -> Option<Value> {
        self.heard.lock().unwrap().push((command.name.clone(), self.note.exists()));
        let mut state = self.state.lock().unwrap();
        Some(match command.name.as_str() {
            "stop" if self.refuse == LOSE_STOP_ANSWER => {
                *state = "paused";
                return None;
            }
            name if name == self.refuse => json!({"error": {"class": "GenericError", "desc": "no"}}),
            "stop" => {
                *state = "paused";
                json!({"return": {}})
            }
            "cont" => {
                *state = "running";
                json!({"return": {}})
            }
            "query-status" => json!({"return": {"status": *state, "running": *state == "running"}}),
            _ => json!({"return": {}}),
        })
    }

    fn ask_handing(&self, _socket: &Path, _file: BorrowedFd<'_>, _commands: &[Command]) -> Vec<Value> {
        Vec::new()
    }
}

/// Its daemon too, which is heard in the same list, by the op's word, and fails the one in `refuse`.
impl Parking for Qemu {
    fn ask(&self, run_folder: &Path, op: Op) -> io::Result<park::State> {
        let word = match op {
            Op::Park => "park",
            Op::Unpark => "unpark",
            Op::Status => "status",
        };
        self.heard.lock().unwrap().push((word.to_owned(), self.note.exists()));
        if self.refuse == word {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        RecordingDaemon::default().ask(run_folder, op)
    }
}

/// A context with pause on, its machine's QEMU running in the first slot, and that QEMU's monitor.
fn running(
    scratch: &Scratch,
    vm: impl Fn(&Context) -> Machine,
    state: &'static str,
    refuse: &'static str,
) -> (Context, Machine, Arc<Qemu>) {
    let mut context = plain_task_context(scratch);
    let vm = vm(&context);
    context.make_run_folder(None).unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let disk = format!("file={},format=qcow2", vm.disk);
    fake_process(&context, 40, &[&qemu, "-qmp", &socket, &disk], &[], "");
    fake_daemon(&context, crate::slots::first());
    let monitor = Qemu::new(&context, state, refuse);
    context.monitor = monitor.clone();
    context.parking = monitor.clone();
    (context, vm, monitor)
}

/// Whether the daemon in the first slot has left its note that it is parked.
fn parked(context: &Context) -> bool {
    context.daemon_parked(None)
}

fn plain(context: &Context) -> Machine {
    Machine { kind: Kind::Plain, ..machine(context) }
}

fn windows_on(maker: GpuMaker) -> impl Fn(&Context) -> Machine {
    move |context| Machine { kind: Kind::Windows, gpu_maker: Some(maker), ..machine(context) }
}

fn paused_on_purpose(context: &Context, vm: &Machine) -> bool {
    crate::pause::on_purpose(context, vm, None)
}

#[test]
fn pause_writes_its_note_before_stop_and_the_machine_is_paused() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, PAUSE_TASK, vm.clone());
    pause(&mut task).unwrap();
    assert_eq!(qemu.heard(), [("stop".to_owned(), true), ("query-status".to_owned(), true)]);
    assert!(paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Paused);
    // A second pause changes nothing and sends nothing.
    pause(&mut task).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_stop_qemu_refuses_leaves_no_note_and_the_machine_running() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "stop");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, PAUSE_TASK, vm.clone());
    assert_eq!(pause(&mut task).unwrap_err().0, STOP_REFUSED);
    assert_eq!(qemu.heard()[0], ("stop".to_owned(), true), "the note was there for the stop");
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Running);
}

#[test]
fn a_stop_whose_answer_is_lost_is_checked_before_the_note_goes() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", LOSE_STOP_ANSWER);
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    assert_eq!(qemu.names(), ["stop", "query-status"]);
    assert!(paused_on_purpose(&context, &vm));
}

#[test]
fn continue_sends_cont_takes_the_note_away_and_asks_no_guest_of_a_plain_machine() {
    let scratch = Scratch::new();
    let (mut context, vm, qemu) = running(&scratch, plain, "running", "");
    let agent = Arc::new(ScriptedAgent::answering(&[]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    qemu.heard();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    go_on(&mut task).unwrap();
    assert_eq!(qemu.heard(), [("cont".to_owned(), true), ("query-status".to_owned(), true)]);
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Running);
    assert!(agent.requests.lock().unwrap().is_empty());
    assert_eq!(task.error, "");
    // A continue of a running machine changes nothing.
    go_on(&mut task).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_cont_qemu_refuses_leaves_the_machine_paused() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "cont");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    assert_eq!(go_on(&mut task).unwrap_err().0, CONT_REFUSED);
    assert_eq!(qemu.names(), ["cont", "query-status"]);
    assert_eq!(status(&context, &vm).state, State::Paused);
}

#[test]
fn a_windows_guest_has_its_clock_set_and_one_that_is_not_is_a_line_on_its_row() {
    for (answer, error) in [("clock set\r\n", ""), ("", CLOCK_NOT_SET)] {
        let scratch = Scratch::new();
        let (mut context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "paused", "");
        let agent = Arc::new(ScriptedAgent::answering(&[answer]));
        context.agent = agent.clone();
        crate::agent::make_token(&context, &vm).unwrap();
        crate::pause::write_note(&context, &vm).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
        go_on(&mut task).unwrap();
        assert_eq!(qemu.names(), ["unpark", "cont", "query-status"]);
        assert_eq!(task.error, error);
        let requests = agent.requests.lock().unwrap();
        assert!(requests[0].2.contains("Set-Date -Adjust"), "{:?}", requests[0].2);
        assert!(!paused_on_purpose(&context, &vm));
    }
}

/// An Ubuntu machine whose install gave it a key.
fn ubuntu(context: &Context) -> Machine {
    let vm = Machine { kind: Kind::Linux, ..machine(context) };
    let key = vm.ssh_files(context).0;
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(key, "key").unwrap();
    vm
}

#[test]
fn an_ubuntu_guest_has_its_clock_set_and_one_that_is_not_is_a_line_on_its_row() {
    let set = ShellAnswer::Ran { status: 0, output: "clock set\n".into() };
    let failed = ShellAnswer::Ran { status: 1, output: "date: cannot set date".into() };
    let away = ShellAnswer::Unreachable("Connection refused".into());
    for (answer, error) in [(set, ""), (failed, CLOCK_NOT_SET), (away, CLOCK_NOT_SET)] {
        let scratch = Scratch::new();
        let (mut context, vm, qemu) = running(&scratch, ubuntu, "paused", "");
        let shell = Arc::new(ScriptedShell::answering(vec![answer]));
        context.shell = shell.clone();
        crate::pause::write_note(&context, &vm).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
        go_on(&mut task).unwrap();
        assert_eq!(qemu.names(), ["cont", "query-status"]);
        assert_eq!(task.error, error);
        let asked = shell.asked();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].command, clock_command());
        let said: u128 = String::from_utf8(asked[0].input.clone()).unwrap().trim().parse().unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
        assert!(now - said < 60_000, "{said} is not the host's time, {now}");
        assert!(!paused_on_purpose(&context, &vm));
    }
}

#[test]
fn an_ubuntu_clock_is_moved_only_when_it_is_far_off() {
    // The guest's own clock stands at 1000.250 s, and `date -s` is written down.
    let scratch = Scratch::new();
    let set = scratch.path("set");
    let text = format!(
        "#!/bin/sh\ncase \"$1\" in +%s%3N) echo 1000250;; *) echo \"$*\" > {};; esac\n",
        set.display()
    );
    let date = scratch.program("date", &text);
    let path = format!("{}:/usr/bin:/bin", date.parent().unwrap().display());
    for (host, moved) in [
        ("1001000", None),
        ("2800007", Some("-u -s @2800.007")),
        ("900000", Some("-u -s @900.000")),
        ("", None),
    ] {
        let _ = fs::remove_file(&set);
        let mut child = std::process::Command::new("sh")
            .args(["-c", &clock_command()])
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(format!("{host}\n").as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(fs::read_to_string(&set).ok().as_deref().map(str::trim), moved, "{host}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).contains(CLOCK_SET), !host.is_empty(), "{host}");
    }
}

#[test]
fn shut_down_of_a_paused_machine_continues_it_first() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "stop", vm.clone());
    super::super::stop(&mut task).unwrap();
    assert_eq!(qemu.names(), ["cont", "query-status"]);
    assert_eq!(host.said()[0], format!("stop {}", super::super::STOP_WAIT_SECONDS));
    assert!(!paused_on_purpose(&context, &vm));
}

#[test]
fn a_paused_machine_that_will_not_go_on_is_not_asked_to_shut_down() {
    let scratch = Scratch::new();
    let (context, vm, _qemu) = running(&scratch, plain, "paused", "cont");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "stop", vm);
    assert_eq!(super::super::stop(&mut task).unwrap_err().0, NOT_SHUT_DOWN);
    assert!(host.said().is_empty());
}

#[test]
fn a_shutdown_of_a_running_machine_sends_qemu_nothing_more() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "");
    let host = RecordingHost::default();
    super::super::stop(&mut Task::new(&context, &host, "stop", vm)).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_gpu_machine_on_a_card_pause_was_not_tried_on_is_refused_in_a_sentence() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Intel), "running", "");
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, "Pause has not been tested on Intel cards yet.");
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_gpu_machine_on_a_card_pause_was_tried_on_is_held_and_its_daemon_parked() {
    for maker in [GpuMaker::Amd, GpuMaker::Nvidia] {
        let scratch = Scratch::new();
        let (context, vm, qemu) = running(&scratch, windows_on(maker), "running", "");
        let host = RecordingHost::default();
        pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap();
        assert_eq!(qemu.names(), ["stop", "query-status", "park"], "{}", maker.name());
    }
}

#[test]
fn a_machine_being_installed_is_not_paused() {
    let scratch = Scratch::new();
    let installing = |context: &Context| Machine { installing: true, ..plain(context) };
    let (context, vm, qemu) = running(&scratch, installing, "running", "");
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, "The machine is being installed, so it can't be paused.");
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_machine_that_is_not_running_is_not_paused() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let qemu = Qemu::new(&context, "running", "");
    context.monitor = qemu.clone();
    let host = RecordingHost::default();
    let vm = plain(&context);
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, NOT_RUNNING);
    assert!(qemu.heard().is_empty());
}

#[test]
fn what_needs_the_guest_is_refused_while_it_is_paused_and_shutdown_is_not() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    for action in ["apply_display", "resume", "force_restart", "take_snapshot", "dxdiag", "recipe"] {
        let mut task = Task::new(&context, &host, action, vm.clone());
        let refused = super::super::run_action(&mut task, &[]).unwrap_err();
        assert_eq!(refused.0, crate::pause::PAUSED, "{action}");
    }
    assert!(qemu.heard().is_empty() && host.said().is_empty());
    let mut task = Task::new(&context, &host, "stop", vm);
    super::super::run_action(&mut task, &[]).unwrap();
    assert_eq!(qemu.names(), ["cont", "query-status"]);
}

#[test]
fn a_machine_whose_power_was_cut_while_paused_starts_again() {
    let scratch = Scratch::new();
    let (context, vm) = super::super::tests::start_ready_machine(&scratch);
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm.clone());
    // No guest answers here, so the start ends later on. It has to get as far as the VM.
    let _ = super::super::run_action(&mut task, &[]);
    assert_eq!(host.said().first().map(String::as_str), Some("start gpu"));
    assert!(!paused_on_purpose(&context, &vm));
}

/// A Windows guest on an AMD card, which the daemon serves, held with its note and its daemon parked,
/// and an agent that sets its clock.
fn paused_gpu_guest(scratch: &Scratch, refuse: &'static str) -> (Context, Machine, Arc<Qemu>) {
    let (mut context, vm, qemu) = running(scratch, windows_on(GpuMaker::Amd), "paused", refuse);
    context.agent = Arc::new(ScriptedAgent::answering(&["clock set\r\n"]));
    crate::agent::make_token(&context, &vm).unwrap();
    crate::pause::write_note(&context, &vm).unwrap();
    context.ask_daemon(None, Op::Park).unwrap();
    qemu.heard();
    (context, vm, qemu)
}

#[test]
fn a_gpu_guest_is_noted_then_stopped_then_its_daemon_parked() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "running", "");
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    let heard = qemu.heard();
    let expected =
        [("stop", true), ("query-status", true), ("park", true)].map(|(name, note)| (name.to_owned(), note));
    assert_eq!(heard, expected);
    assert!(parked(&context));
    assert_eq!(status(&context, &vm).state, State::Paused);
}

#[test]
fn a_gpu_guest_has_its_daemon_unparked_before_cont() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = paused_gpu_guest(&scratch, "");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    go_on(&mut task).unwrap();
    assert_eq!(qemu.names(), ["unpark", "cont", "query-status"]);
    assert!(!parked(&context) && !paused_on_purpose(&context, &vm));
    assert_eq!((status(&context, &vm).state, task.error.as_str()), (State::Running, ""));
}

#[test]
fn a_daemon_that_will_not_park_leaves_the_guest_running_with_no_note() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "running", "park");
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap_err();
    assert_eq!(refused.0, PARK_FAILED);
    // Unparked, in case it parks late, and only then let go.
    assert_eq!(qemu.names(), ["stop", "query-status", "park", "unpark", "cont"]);
    assert!(!paused_on_purpose(&context, &vm) && !parked(&context));
    assert_eq!(status(&context, &vm).state, State::Running);
}

#[test]
fn a_daemon_with_no_socket_fails_the_pause_and_the_guest_runs_on() {
    let scratch = Scratch::new();
    let (mut context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "running", "");
    context.parking = Arc::new(crate::parking::ControlSocket);
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap_err();
    assert_eq!(refused.0, OLDER_DAEMON);
    assert_eq!(qemu.names(), ["stop", "query-status", "cont"]);
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Running);
}

#[test]
fn a_daemon_that_will_not_unpark_still_lets_the_guest_go_on_and_says_so() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = paused_gpu_guest(&scratch, "unpark");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    go_on(&mut task).unwrap();
    assert_eq!(qemu.names(), ["unpark", "cont", "query-status"]);
    assert_eq!(status(&context, &vm).state, State::Running);
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(task.error, UNPARK_FAILED, "a line on its row");
}

#[test]
fn a_gpu_guest_qemu_keeps_held_has_its_daemon_parked_again() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = paused_gpu_guest(&scratch, "cont");
    let host = RecordingHost::default();
    let refused = go_on(&mut Task::new(&context, &host, CONTINUE_TASK, vm.clone())).unwrap_err();
    assert_eq!(refused.0, CONT_REFUSED);
    assert_eq!(qemu.names(), ["unpark", "cont", "query-status", "park"]);
    assert!(parked(&context) && paused_on_purpose(&context, &vm));
}

#[test]
fn a_gpu_guest_shut_down_while_paused_has_its_daemon_unparked_first() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = paused_gpu_guest(&scratch, "");
    let host = RecordingHost::default();
    super::super::stop(&mut Task::new(&context, &host, "stop", vm)).unwrap();
    assert_eq!(qemu.names(), ["unpark", "cont", "query-status"]);
    assert!(!parked(&context));
}

#[test]
fn a_machine_no_daemon_serves_has_none_parked_or_unparked() {
    let scratch = Scratch::new();
    let (mut context, vm, qemu) = running(&scratch, plain, "running", "");
    context.agent = Arc::new(ScriptedAgent::answering(&[]));
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    go_on(&mut Task::new(&context, &host, CONTINUE_TASK, vm)).unwrap();
    assert_eq!(qemu.names(), ["stop", "query-status", "cont", "query-status"]);
}

#[test]
fn a_native_vm_is_held_and_let_go_over_its_own_socket() {
    use crate::vmm_control::{VMM_CONTROL_SOCKET, stand_in::MockVmmServer};
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "");
    let vmm = MockVmmServer::start(context.run_folder(None).join(VMM_CONTROL_SOCKET));
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    assert!(paused_on_purpose(&context, &vm));
    assert_eq!(context.run_state(None).as_deref(), Some("paused"));
    go_on(&mut Task::new(&context, &host, CONTINUE_TASK, vm.clone())).unwrap();
    assert!(!paused_on_purpose(&context, &vm));
    let ops: Vec<Value> = vmm.recorded().into_iter().map(|asked| asked["op"].clone()).collect();
    assert_eq!(ops, ["stop", "status", "cont", "status"]);

    vmm.fail_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap_err();
    assert_eq!(refused.0, STOP_REFUSED);
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(qemu.names(), [""; 0]);
}
