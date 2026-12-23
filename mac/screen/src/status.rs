// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Presentation pacing, machine/share status models, wording lookups, and status strings.

#[cfg(test)]
use serde::Deserialize;
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::OnceLock;

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub struct PresenterPace {
    pub interval: f64,
    pub last: f64,
    pub owed: bool,
}

#[cfg(test)]
impl PresenterPace {
    pub const SLACK: f64 = 0.01;

    pub fn new(interval: f64) -> Self {
        Self { interval, last: f64::NEG_INFINITY, owed: false }
    }

    fn is_up(self, now: f64) -> bool {
        now - self.last >= self.interval - Self::SLACK
    }

    pub fn offered(&mut self, now: f64) -> bool {
        if !self.is_up(now) {
            self.owed = true;
            return false;
        }
        self.last = now;
        self.owed = false;
        true
    }

    pub fn due(&mut self, now: f64) -> bool {
        if !self.owed || !self.is_up(now) {
            return false;
        }
        self.last = now;
        self.owed = false;
        true
    }

    pub fn given(&mut self, now: f64) {
        self.last = now;
        self.owed = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MachineStatus {
    pub state: String,
    pub reason: Option<String>,
    /// With `failed`: `start` or `run` (the agent's `FAILURE_START`, `FAILURE_RUN`); none from an
    /// older agent.
    pub failure: Option<String>,
    /// With `failed`: the log that tells more.
    pub log: Option<String>,
}

impl MachineStatus {
    pub fn off() -> Self {
        Self { state: "off".into(), ..Self::default() }
    }

    /// The state in an agent's line (a state event, or a machine of a listing).
    pub fn from_line(line: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| line.get(key).and_then(serde_json::Value::as_str).map(str::to_string);
        Some(Self {
            state: if line["monitor_unresponsive"] == true { "unresponsive".into() } else { text("state")? },
            reason: text("reason"),
            failure: text("failure"),
            log: text("log"),
        })
    }

    pub fn is_alive(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting"
                | "installing"
                | "running"
                | "paused"
                | "unresponsive"
                | "stopping"
                | "stopping_stalled"
        )
    }

    /// Whether the window closes on this state, the machine having been alive before (`was_alive`).
    /// A machine that was shut down takes its window with it; one that failed keeps it open, saying
    /// why, with Start at hand, so the screen never vanishes without a word.
    pub fn closes_window(&self, was_alive: bool) -> bool {
        was_alive && !self.is_alive() && self.state != "failed"
    }

    /// Why the machine may not shut down though it is asked to, or runs on, once as that comes up.
    pub fn held_up(&self, before: &MachineStatus) -> Option<&str> {
        let asked = matches!(self.state.as_str(), "stopping" | "running");
        self.reason.as_deref().filter(|_| asked && before.reason.is_none())
    }

    pub fn title(&self) -> &'static str {
        match self.state.as_str() {
            "starting" => "Starting",
            "running" => "Running",
            "paused" => "Paused",
            "unresponsive" => "Not responding",
            "stopping" => "Stopping",
            "stopping_stalled" => "Still stopping",
            "failed" => "Failed",
            _ => "Off",
        }
    }

    pub fn sentence(&self, name: &str) -> String {
        match self.state.as_str() {
            "starting" => format!("{name} is starting. This takes a few seconds."),
            "unresponsive" => format!("{name} is not responding. Guesthouse will keep checking."),
            "paused" => format!("{name} is paused. Continue to resume the machine."),
            "running" => format!("{name} is running."),
            "stopping_stalled" => format!(
                "{name} is taking a long time to shut down. You can shut it down from inside the system, for example from the Start menu, or Force Off ends it at once and anything not saved in it is lost."
            ),
            "stopping" => format!("{name} is shutting down. Windows is closing its programs."),
            "failed" => {
                let reason = self.reason.as_deref().filter(|r| !r.is_empty());
                let mut text = match (self.failure.as_deref(), reason) {
                    (Some("run"), Some(reason)) => format!("{name} stopped unexpectedly: {reason}"),
                    (Some("run"), None) => format!("{name} stopped unexpectedly."),
                    (Some("start"), Some(reason)) => format!("{name} could not start: {reason}"),
                    (Some("start"), None) => format!("{name} could not start."),
                    (_, Some(reason)) => format!("{name} stopped because something went wrong: {reason}"),
                    (_, None) => format!("{name} stopped because something went wrong."),
                };
                if let Some(log) = self.log.as_deref() {
                    text = format!("{}. The log is {log}.", text.trim_end_matches('.'));
                }
                text
            }
            _ => format!("{name} is turned off."),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmptyAction {
    Continue,
    Start,
    ReportProblem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyScreen {
    pub message: String,
    pub action: Option<EmptyAction>,
}

pub const PICTURE_DELAY_SECS: u64 = 5;

pub fn empty_screen(
    name: &str,
    status: &MachineStatus,
    refused_reason: Option<&str>,
    seconds_without_picture: u64,
) -> EmptyScreen {
    if status.state == "paused" {
        return EmptyScreen { message: status.sentence(name), action: Some(EmptyAction::Continue) };
    }
    if let Some(reason) = refused_reason {
        return EmptyScreen { message: reason.to_string(), action: None };
    }
    match status.state.as_str() {
        "off" | "failed" => EmptyScreen { message: status.sentence(name), action: Some(EmptyAction::Start) },
        "starting" | "unresponsive" | "stopping" | "stopping_stalled" => {
            EmptyScreen { message: status.sentence(name), action: None }
        }
        "running" if seconds_without_picture >= PICTURE_DELAY_SECS => EmptyScreen {
            message: format!("The picture from {name} is not coming."),
            action: Some(EmptyAction::ReportProblem),
        },
        _ => EmptyScreen { message: "No picture yet".into(), action: None },
    }
}

pub fn subtitle(state: &str, size: Option<(i32, i32)>, size_not_taken: bool) -> String {
    let mut text = state.to_string();
    if let Some((w, h)) = size {
        text.push_str(&format!(" · {w} × {h}"));
    }
    if size_not_taken {
        text.push_str(" · Screen size not taken");
    }
    text
}

pub fn system_name(kind: &str) -> &str {
    if kind == "windows" { "Windows" } else { kind }
}

pub fn drop_summary(sent: &[String], bytes: u64) -> String {
    let size = format_bytes(bytes);
    if sent.len() == 1 {
        format!("Sent {} ({size}) to the guest Desktop.", sent[0])
    } else {
        format!("Sent {} files ({size}) to the guest Desktop.", sent.len())
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1000;
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", (bytes as f64 / KB as f64).round() as u64)
    } else {
        format!("{bytes} bytes")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShareStatus {
    pub state: String,
    pub viewer: Option<String>,
}

#[cfg(test)]
#[derive(Deserialize)]
struct WordingEntry {
    en: String,
}

#[cfg(test)]
#[derive(Deserialize)]
struct WordingFile {
    keys: HashMap<String, WordingEntry>,
}

#[cfg(test)]
static WORDING: OnceLock<HashMap<String, String>> = OnceLock::new();

#[cfg(test)]
pub fn load_wording_from(path: Option<&Path>) -> &'static HashMap<String, String> {
    WORDING.get_or_init(|| {
        let mut candidates = Vec::new();
        if let Some(p) = path {
            candidates.push(p.to_path_buf());
        }
        candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shared/remote-view/wording.json"));
        candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../build/wording.json"));
        for candidate in candidates {
            if let Ok(bytes) = std::fs::read(&candidate)
                && let Ok(file) = serde_json::from_slice::<WordingFile>(&bytes)
            {
                return file.keys.into_iter().map(|(k, v)| (k, v.en)).collect();
            }
        }
        HashMap::new()
    })
}

#[cfg(test)]
pub fn fill_wording(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('}') {
            let name = &after[..close];
            if let Some((_, val)) = values.iter().find(|(k, _)| *k == name) {
                out.push_str(val);
                rest = &after[close + 1..];
                continue;
            }
        }
        out.push('{');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
pub fn wording_text(key: &str, values: &[(&str, &str)], bundle_path: Option<&Path>) -> String {
    let table = load_wording_from(bundle_path);
    table.get(key).map_or_else(|| key.to_string(), |s| fill_wording(s, values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_that_stopped_unexpectedly_says_so_with_its_log_and_older_lines_read() {
        let line = serde_json::json!({"event": "state", "machine": "w", "state": "failed",
            "reason": "guesthouse-vmm was ended by signal 9 (SIGKILL)", "failure": "run", "log": "/Run/w/vmm.log"});
        let status = MachineStatus::from_line(&line).unwrap();
        assert_eq!(
            status.sentence("Windows"),
            "Windows stopped unexpectedly: guesthouse-vmm was ended by signal 9 (SIGKILL). The log is /Run/w/vmm.log."
        );
        let start = MachineStatus { failure: Some("start".into()), log: None, ..status.clone() };
        assert_eq!(
            start.sentence("Windows"),
            "Windows could not start: guesthouse-vmm was ended by signal 9 (SIGKILL)"
        );
        let empty = empty_screen("Windows", &status, None, 0);
        assert_eq!(empty.action, Some(EmptyAction::Start));
        assert!(empty.message.starts_with("Windows stopped unexpectedly"));
        // An older agent's line.
        let old = serde_json::json!({"machine": "w", "state": "failed", "reason": "bad disk"});
        let old = MachineStatus::from_line(&old).unwrap();
        assert_eq!((old.failure.as_deref(), old.log.as_deref()), (None, None));
        assert_eq!(old.sentence("Windows"), "Windows stopped because something went wrong: bad disk");
        assert_eq!(MachineStatus::from_line(&serde_json::json!({"machine": "w"})), None);
    }

    #[test]
    fn a_failed_machine_keeps_its_window_and_a_stopped_one_closes_it() {
        let failed =
            MachineStatus { state: "failed".into(), failure: Some("run".into()), ..Default::default() };
        assert!(!failed.closes_window(true));
        assert!(MachineStatus::off().closes_window(true));
        assert!(!MachineStatus::off().closes_window(false));
        let running = MachineStatus { state: "running".into(), ..Default::default() };
        assert!(!running.closes_window(true));
    }

    #[test]
    fn presenter_pace_handles_first_owed_and_zero_interval() {
        let mut pace = PresenterPace::new(0.2);
        assert!(pace.offered(1000.0));
        assert!(!pace.owed);

        assert!(!pace.offered(1000.05));
        assert!(pace.owed);
        assert!(!pace.due(1000.1));
        assert!(pace.due(1000.2));
        assert!(!pace.due(1000.5));
        assert!(!pace.owed);

        let mut fast = PresenterPace::new(0.0);
        assert!(fast.offered(100.0));
        assert!(fast.offered(100.0));
        assert!(!fast.owed);
    }

    #[test]
    fn presenter_pace_slack_and_external_given() {
        let mut pace = PresenterPace::new(0.2);
        assert!(pace.offered(100.0));
        assert!(pace.offered(100.1995));

        let mut p2 = PresenterPace::new(0.2);
        assert!(p2.offered(100.0));
        assert!(!p2.offered(100.05));
        assert!(p2.owed);
        p2.given(100.06);
        assert!(!p2.owed);
        assert!(!p2.due(101.0));
    }

    #[test]
    fn drop_summary_and_wording_work() {
        let one = drop_summary(&["notes.txt".into()], 2048);
        assert!(one.contains("notes.txt") && one.contains("guest Desktop"));
        let many = drop_summary(&["a.txt".into(), "b.txt".into()], 1_048_576);
        assert!(many.contains("2 files"));

        let table = load_wording_from(None);
        assert!(table.len() >= 20);
        assert_eq!(fill_wording("{name} wants to pair", &[("name", "{name}")]), "{name} wants to pair");
        assert_eq!(fill_wording("Remove {name}?", &[("name", "Pat's iPad")]), "Remove Pat's iPad?");
        assert_eq!(wording_text("remote_view.no_such_sentence", &[], None), "remote_view.no_such_sentence");
    }

    #[test]
    fn an_unconfirmed_machine_keeps_the_viewer_without_offering_start() {
        let line = serde_json::json!({"state":"stopping_stalled","monitor_unresponsive":true});
        let status = MachineStatus::from_line(&line).unwrap();
        assert_eq!(status.title(), "Not responding");
        assert!(!status.closes_window(true));
        assert_eq!(empty_screen("Work", &status, None, 10).action, None);
    }

    #[test]
    fn a_machine_that_runs_on_after_a_shutdown_says_why_once() {
        let line = |state: &str, reason: Option<&str>| {
            MachineStatus::from_line(&serde_json::json!({"state": state, "reason": reason})).unwrap()
        };
        let why = Some("Someone is signed in.");
        assert_eq!(line("stopping", why).held_up(&line("stopping", None)), why);
        assert_eq!(line("running", why).held_up(&line("stopping", why)), None);
        assert_eq!(line("running", why).held_up(&line("stopping", None)), why);
        assert_eq!(line("running", None).held_up(&line("starting", None)), None);
        assert_eq!(line("failed", Some("bad disk")).held_up(&line("running", None)), None);
    }

    #[test]
    fn paused_keeps_the_picture_and_offers_continue_even_after_the_picture_timeout() {
        let line = serde_json::json!({"event":"state","machine":"m","state":"paused","reason":null});
        let status = MachineStatus::from_line(&line).unwrap();
        assert!(!status.closes_window(true));
        assert_eq!(status.title(), "Paused");
        let overlay = empty_screen("Work", &status, None, 60);
        assert!(overlay.message.contains("Work is paused"));
        assert_eq!(overlay.action, Some(EmptyAction::Continue));
    }
}
