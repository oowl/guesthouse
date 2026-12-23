//! The guest's tools brought to this app's version, with a guest that answers from a list.

use super::*;
use crate::actions::guest_upload::stand_in::FilesGuest;
use crate::actions::tests::{machine, plain_task_context};
use crate::agent::stand_in::ScriptedAgent;
use crate::testing::Scratch;
use crate::text::base64_decode;
use crate::vm_host::stand_in::RecordingHost;
use std::sync::Arc;

const APP_BYTES: &[u8] = b"the window app";
const DONE: &str = "2026-05-01T10:00:09 handed over\r\n";

/// How one try went: what it returned and noted on the task, what the guest was asked, how long it took
/// and what the log has.
struct Tried {
    current: bool,
    behind: bool,
    newer: Option<String>,
    asked: Vec<String>,
    took: Duration,
    log: String,
}

impl Tried {
    fn sends(&self) -> usize {
        self.asked.iter().filter(|script| script.starts_with("$files = @{\n")).count()
    }

    fn says(&self, line: &str) -> bool {
        self.log.contains(&format!("x: guest tools: {line}"))
    }

    /// The guest has the tools, and nothing is left to say of them.
    #[track_caller]
    fn is_good(&self) {
        assert!(self.current && !self.behind && self.newer.is_none(), "{}", self.log);
    }

    #[track_caller]
    fn is_behind(&self) {
        assert!(!self.current && self.behind && self.newer.is_none(), "{}", self.log);
    }
}

/// The files each start must have.
fn put_tools(scratch: &Scratch) {
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), format!("this app's {name}"));
    }
    scratch.write("program/guest/guest-tools.ps1", "put them in place");
}

fn keep(context: &Context) -> Tried {
    let vm = machine(context);
    crate::agent::make_token(context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(context, &host, "start", vm);
    let began = task.now();
    let current = keep_guest_tools(&mut task);
    Tried {
        current,
        behind: task.tools_behind,
        newer: task.tools_newer.clone(),
        asked: Vec::new(),
        took: task.now() - began,
        log: fs::read_to_string(context.paths.log_file()).unwrap_or_default(),
    }
}

/// One try with what `scratch` has of this PC's files, and a guest that gives these answers in turn.
fn keep_with(scratch: &Scratch, answers: &[&str]) -> Tried {
    let mut context = plain_task_context(scratch);
    let agent = Arc::new(ScriptedAgent::answering(answers));
    context.agent = agent.clone();
    let tried = keep(&context);
    let asked = agent.requests.lock().unwrap().iter().map(|(_, _, script)| script.clone()).collect();
    Tried { asked, ..tried }
}

fn answered(answers: &[&str]) -> Tried {
    let scratch = Scratch::new();
    put_tools(&scratch);
    keep_with(&scratch, answers)
}

/// One try with a guest that takes big files, and says `answer` to all else.
fn keep_with_files(scratch: &Scratch, guest: FilesGuest, answer: &str) -> (Tried, Arc<FilesGuest>) {
    let mut context = plain_task_context(scratch);
    *guest.other_answer.lock().unwrap() = answer.to_owned();
    let guest = Arc::new(guest);
    context.agent = guest.clone();
    let tried = keep(&context);
    let asked = guest.requests.lock().unwrap().clone();
    (Tried { asked, ..tried }, guest)
}

#[test]
fn a_guest_that_says_it_has_them_is_done_with_one_request() {
    for answer in [
        "tools current (agent 7)\r\n",
        "tools installed (agent 7)",
        "tools current; refreshed setmode.ps1; took away\r\nthe task gpupv-setmode (agent 7)\r\n",
    ] {
        let tried = answered(&[answer]);
        tried.is_good();
        assert_eq!((tried.asked.len(), tried.took), (1, Duration::ZERO), "{answer}");
        assert!(tried.says(&one_line(answer)), "{}", tried.log);
    }
}

#[test]
fn a_failure_and_no_answer_leave_the_guest_behind() {
    for (answer, logged) in [
        ("FAILED: no room; moved 2 from C:\\gpupv (agent 7)\r\n", "FAILED: no room; moved 2 from"),
        ("ERROR: tools current", "ERROR: tools current"),
        ("", "the agent did not answer"),
    ] {
        let tried = answered(&[answer]);
        tried.is_behind();
        assert_eq!(tried.asked.len(), 1);
        assert!(tried.says(logged), "{}", tried.log);
    }
}

#[test]
fn a_long_answer_is_cut_in_the_log() {
    let tried = answered(&[&format!("FAILED: {}", "é".repeat(1000))]);
    assert_eq!(tried.log.matches('é').count(), MOST_LOGGED_CHARS - "FAILED: ".len());
}

#[test]
fn later_tools_are_left_alone_and_their_version_is_noted() {
    let tried = answered(&["tools newer 9.9.9 (agent 5)\r\n"]);
    assert!(!tried.current && !tried.behind);
    assert_eq!(tried.newer.as_deref(), Some("9.9.9"));
    assert_eq!(tried.asked.len(), 1);
    assert!(tried.says(&format!("the guest has 9.9.9's, later than {VERSION}'s")), "{}", tried.log);
}

#[test]
fn a_new_agent_is_waited_for() {
    let tried = answered(&["agent updated; a note (agent 7)", "7\r\n", "", "9\r\n"]);
    tried.is_good();
    assert_eq!(tried.asked[1..], ["$PID", "$PID", "$PID"]);
    assert_eq!(tried.took, Duration::from_secs(2));
    // With no number there is nothing to tell the two agents apart by.
    let tried = answered(&["agent updated"]);
    tried.is_good();
    assert_eq!(tried.asked.len(), 1);
}

#[test]
fn an_agent_that_never_ends_leaves_the_guest_behind_after_the_limit() {
    let mut answers = vec!["agent updated (agent 7)"];
    answers.extend(["7"; 400]);
    let tried = answered(&answers);
    tried.is_behind();
    assert_eq!(tried.took, NEW_AGENT_LIMIT);
    assert!(tried.says("no new agent answered within 150 s"), "{}", tried.log);
}

#[test]
fn everything_is_sent_again_after_a_hand_over() {
    for first in ["handing over; a note (agent 7)", "handover running (agent 7)"] {
        let tried = answered(&[first, "handover running\r\n", "", DONE, "tools current (agent 9)"]);
        tried.is_good();
        assert_eq!(tried.sends(), 2);
        assert_eq!(tried.asked[0], tried.asked[4]);
        assert!(tried.asked[1].contains("'guesthouse-handover'"), "{}", tried.asked[1]);
        assert!(tried.asked[1].contains(r"'C:\ProgramData\Guesthouse\handover.log'"), "{}", tried.asked[1]);
        assert!(tried.says("the hand-over ended: 2026-05-01T10:00:09 handed over"), "{}", tried.log);
    }
}

#[test]
fn the_answer_after_a_hand_over_is_judged_as_the_first() {
    answered(&["handing over (agent 7)", DONE, "agent updated (agent 8)", "9"]).is_good();
    answered(&["handing over (agent 7)", DONE, "FAILED: no room (agent 8)"]).is_behind();
}

#[test]
fn a_hand_over_that_fails_leaves_the_guest_behind() {
    for (last, logged) in [
        ("2026-05-01T10:00:09 FAILED: no agent; the task runs the agent", "FAILED: no agent; the task runs"),
        ("2026-05-01T10:00:00 handing over", "the hand-over ended without a word"),
    ] {
        let tried =
            answered(&["handing over (agent 7)", "handover running", last, "tools current (agent 7)"]);
        tried.is_behind();
        assert_eq!(tried.sends(), 1);
        assert!(tried.log.contains(logged), "{}", tried.log);
    }
}

#[test]
fn a_hand_over_that_never_ends_is_given_up_after_the_limit() {
    let mut answers = vec!["handing over (agent 7)"];
    answers.extend(["handover running"; 400]);
    let tried = answered(&answers);
    tried.is_behind();
    assert_eq!((tried.sends(), tried.took), (1, HANDOVER_LIMIT));
    assert!(HANDOVER_LIMIT >= Duration::from_secs(243));
    assert!(tried.says("the hand-over did not end within 243 s"), "{}", tried.log);
}

#[test]
fn a_guest_that_keeps_handing_over_is_left_at_that() {
    let tried = answered(&["handing over (agent 7)", DONE].repeat(10));
    tried.is_behind();
    assert_eq!(tried.sends(), 1 + MOST_HANDOVERS);
    assert_eq!(tried.asked.len(), 1 + 2 * MOST_HANDOVERS, "the last one isn't waited for");
}

#[test]
fn a_pc_without_the_tools_asks_the_guest_nothing() {
    for missing in FILES.iter().chain(&["guest-tools.ps1"]) {
        let scratch = Scratch::new();
        put_tools(&scratch);
        scratch.write("program/guest/guesthouse-guest-app.exe", APP_BYTES);
        fs::remove_file(scratch.path(&format!("program/guest/{missing}"))).unwrap();
        let tried = keep_with(&scratch, &["tools current (agent 7)"]);
        assert!(!tried.current && !tried.behind && tried.newer.is_none());
        assert_eq!(tried.asked, Vec::<String>::new());
        assert!(tried.says(&format!("nothing was sent: {missing}: ")), "{}", tried.log);
    }
}

/// The bytes a request has for `name`.
fn sent_bytes(request: &str, name: &str) -> Vec<u8> {
    let row = format!("\n'{name}' = [Convert]::FromBase64String('");
    let rest = request.split_once(&row).unwrap_or_else(|| panic!("no {name}")).1;
    base64_decode(rest.split_once("')\n").unwrap().0).unwrap()
}

#[test]
fn a_request_has_the_files_the_version_and_the_script_in_that_order() {
    let scratch = Scratch::new();
    put_tools(&scratch);
    let version = format!("$version = '{VERSION}'\nput them in place");
    let request = keep_with(&scratch, &["tools current (agent 7)"]).asked.remove(0);
    for name in FILES {
        assert_eq!(sent_bytes(&request, name), format!("this app's {name}").as_bytes());
    }
    assert!(request.ends_with(&format!("\n}}\n$refresh = @{{\n}}\n{version}")), "{request}");
    assert!(!request.contains(WINDOW_APP));
    // The two scripts for a guest that has a copy, where this PC has them.
    scratch.write("program/guest/setmode.ps1", "set the mode");
    let driver = plain_task_context(&scratch).paths.display_driver();
    fs::create_dir_all(&driver).unwrap();
    fs::write(driver.join(TAKE_OVER), "take over").unwrap();
    let request = keep_with(&scratch, &["tools current (agent 7)"]).asked.remove(0);
    let refresh = request.split_once("$refresh = @{").unwrap().1;
    assert_eq!(sent_bytes(refresh, "setmode.ps1"), b"set the mode");
    assert_eq!(sent_bytes(refresh, r"idd\take-over-display.ps1"), b"take over");
    assert!(refresh.ends_with(&version));
}

fn with_window_app() -> Scratch {
    let scratch = Scratch::new();
    put_tools(&scratch);
    scratch.write("program/guest/guesthouse-guest-app.exe", APP_BYTES);
    scratch
}

#[test]
fn a_guest_with_this_window_app_is_not_sent_it() {
    let scratch = with_window_app();
    let hash = hash_of(&scratch.path("program/guest/guesthouse-guest-app.exe")).unwrap();
    for has in [format!("{hash}\r\n"), hash.to_lowercase()] {
        let tried = keep_with(&scratch, &[&has, "tools current (agent 7)"]);
        tried.is_good();
        assert_eq!(tried.asked.len(), 2);
        assert!(tried.asked[0].contains(r"'C:\Program Files\Guesthouse\guesthouse-guest-app.exe'"));
        assert!(!tried.asked[1].contains(WINDOW_APP));
    }
}

#[test]
fn a_guest_with_another_window_app_gets_this_one_first() {
    let scratch = with_window_app();
    let (tried, guest) = keep_with_files(&scratch, FilesGuest::default(), "tools current (agent 7)");
    tried.is_good();
    let place = r"C:\ProgramData\Guesthouse\guesthouse-guest-app.exe.sent";
    assert_eq!(guest.files.lock().unwrap()[place], APP_BYTES);
    let request = tried.asked.last().unwrap();
    let read = request.find(&format!("$files['{WINDOW_APP}'] = [IO.File]::ReadAllBytes('{place}')")).unwrap();
    let removed = request.find(&format!("Remove-Item -LiteralPath '{place}' -Force")).unwrap();
    assert!(read < removed && removed < request.find("$refresh = @{").unwrap(), "{request}");
}

#[test]
fn a_window_app_that_does_not_get_there_is_left_out_and_the_rest_is_sent() {
    let scratch = with_window_app();
    let full = FilesGuest { pieces_allowed: Some(0).into(), ..FilesGuest::default() };
    let (tried, _) = keep_with_files(&scratch, full, "tools current (agent 7)");
    tried.is_good();
    assert_eq!(tried.sends(), 1);
    assert!(!tried.asked.last().unwrap().contains(WINDOW_APP));
    assert!(
        tried.says("guesthouse-guest-app.exe was left out: it did not get to the guest"),
        "{}",
        tried.log
    );
}

#[test]
fn the_note_on_later_tools_names_both_versions() {
    let note = newer_tools_note("9.9.9");
    assert!(note.contains("Guesthouse Tools 9.9.9") && note.contains(VERSION), "{note}");
    assert!(note.ends_with('.') && NOT_UPDATED.ends_with('.'));
}
