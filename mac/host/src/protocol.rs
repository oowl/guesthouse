// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The words the app and the agent speak: one JSON object per line, in both directions, the
//! same over the Unix socket and over XPC (which carries each line as a string). Version 1.

use crate::state::Status;
use serde::{Deserialize, Serialize};

/// The protocol's version. A request that names another is refused.
pub const VERSION: u32 = 1;

/// One UTF-8 request, excluding the socket's newline. XPC carries the same JSON.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;
pub const REQUEST_TOO_LONG: &str = "The agent request exceeds 1 MiB. Shorten it and try again.";

/// A guest account's password on its way to the answer files. Its debug form hides it, so a log
/// line that prints a request never shows it.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// What the app asks. `id` comes back in the answer, so answers and events can share a line.
#[derive(Deserialize, Serialize, Debug, PartialEq, Eq)]
pub struct Request {
    pub v: u32,
    #[serde(default)]
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Every machine the agent knows and where it stands.
    List,
    /// Starts a machine. `qemu` is retained for agent v1 JSON compatibility and ignored.
    Start {
        machine: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qemu: Option<String>,
        /// The rmhost program, for sharing the screen if the machine allows it once it runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rmhost: Option<String>,
        /// The graphics process.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pvg_host: Option<String>,
        /// The scale a Linux guest is started with: 2 for Sharp, 1 for Standard. Left out, 2.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<u32>,
        /// The host screen's maximum refresh rate in Hz (1..=240). Left out, machine's default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_hz: Option<u16>,
        /// The guesthouse-share helper binary, for Windows shared folders.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share_program: Option<String>,
    },
    /// Apply this machine's saved close action. A viewer has no global shutdown preference.
    Close {
        machine: String,
        #[serde(default)]
        shutdown_by_default: bool,
    },
    /// Asks the guest to power off.
    Shutdown { machine: String },
    /// Check a running guest's clock once after an external QMP continue.
    SyncClock { machine: String },
    /// Holds a running machine (QMP `stop`); its state becomes `paused`. A paused one is left so.
    Pause { machine: String },
    /// Lets a paused machine go on (QMP `cont`) and sets its guest's clock; its state becomes
    /// `running`. A running one is left so.
    Continue { machine: String },
    /// Simulates a power event on an unsigned agent started with `GUESTHOUSE_DEBUG_POWER=1`.
    DebugPower { event: String },
    /// Simulates a macOS memory-pressure notification (`warn` or `critical`) on an unsigned agent
    /// started with `GUESTHOUSE_DEBUG_PRESSURE=1`.
    DebugPressure { level: String },
    /// Asks a running Linux machine's guest agent to trim clean caches (`warn` or `critical`) and
    /// returns the guest's reclaim counters in `Response::trim`. Synchronous memory compaction runs
    /// only when `compact` is explicitly true on `critical`.
    TrimCaches {
        machine: String,
        level: String,
        #[serde(default)]
        force: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compact: bool,
    },
    /// Quits QEMU, and ends it if it stays.
    ForceOff { machine: String },
    /// Asks the guest to power off, as `Shutdown`, and starts the machine again once it has. The
    /// rest is what a `Start` carries, for that start. Newer than version 1's first agents, which
    /// answer it as a request they do not know.
    Restart {
        machine: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qemu: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rmhost: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pvg_host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scale: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_hz: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share_program: Option<String>,
    },
    /// Resets a running machine at once, as a reset button does: the guest is not asked. The
    /// machine is starting, then running again, never off. As new as `Restart`.
    Reset { machine: String },
    /// Takes a snapshot called `name` of a machine in any state but starting, shutting down or
    /// being installed (`agent::snapshot`): a running one is held for a moment while its disks are
    /// cloned, a paused one stays paused. Answers when it is done, with `snapshot`.
    Snapshot { machine: String, name: String },
    /// Changes a running machine's ISO. No path ejects. Only a second eject can override a lock.
    Disc {
        machine: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default)]
        force: bool,
    },
    /// Installs a guest in a new machine called `name`: `guest` is `windows` or `ubuntu`. For
    /// Windows `file` is the installer the person chose.
    Install {
        name: String,
        guest: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qemu: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pvg_host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver_dir: Option<String>,
        /// Sizes the person changed with Customise; left out, the guest's own defaults.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cores: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory_mb: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_gb: Option<u64>,
        /// Ubuntu's desktop: `gnome`, `plasma` or `weston`; left out, weston.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop: Option<String>,
        /// Keep the licence and account prompts in Windows Setup. No credentials are sent.
        #[serde(default)]
        windows_express: bool,
        /// Keep signing in after unattended Windows setup (automation only).
        #[serde(default)]
        keep_windows_auto_logon: bool,
        /// Exact Windows image approved in the sheet, also for retries. Absent for older clients.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        windows_sha256: Option<String>,
        /// Custom guest account name; left out, derived from the Mac user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        /// Non-secret keychain item identifier scoped to this installation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keychain_id: Option<[u8; 16]>,
        /// The password of the guest's account, made by the app and kept in the Mac's Keychain.
        /// The agent holds it in memory and writes it to the answer files only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
        /// Enable Remote Desktop (Windows) during setup.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_desktop: Option<bool>,
        /// Enable OpenSSH Server during setup.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh: Option<bool>,
        /// Optional custom folder where the machine's main disk image should live.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_folder: Option<String>,
        /// Whether to build a Lean Windows install (debloat apps/policies during setup).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lean: Option<bool>,
    },
    /// What the person chose at a failure: `try_again`, `choose_installer` (with `path`) or
    /// `open_without_driver`.
    InstallChoose {
        machine: String,
        choice: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        /// The password again, for an agent that has been restarted since the install began.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
    },
    /// Where an install stands (the answer has it in `installs`).
    InstallStatus { machine: String },
    /// Stops an install; what was done is kept.
    InstallCancel { machine: String },
    /// Reinstalls an existing stopped machine in place, erasing its disk and snapshots.
    StartOver {
        machine: String,
        #[serde(default)]
        keep_windows_auto_logon: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guest: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qemu: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pvg_host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        driver_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cores: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory_mb: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_gb: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_desktop: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lean: Option<bool>,
    },
    /// Closes an open pairing at once (rmhost's `pair close`); a device waiting is declined.
    PairClose { machine: String },
    /// Trusts the device waiting to be let in (rmhost's `pair accept`).
    PairAccept { machine: String },
    /// Turns the device waiting away (rmhost's `pair decline`).
    PairDecline { machine: String },
    /// Allows or forbids something for a trusted device: `what` is `input` (control; off is
    /// view-only), `clipboard`, `files`, `sound`, `mic` or `camera`.
    DeviceAllow { machine: String, fingerprint: String, what: String, on: bool },
    /// Stops trusting a device; it is disconnected and refused from now on.
    DeviceRevoke { machine: String, fingerprint: String },
    /// Disconnects the viewer now; it stays trusted.
    DeviceDrop { machine: String },
    /// Starts or stops sharing a running machine's screen with other devices.
    Share {
        machine: String,
        on: bool,
        /// Open pairing: let the next unknown device in, for a short time. The share is
        /// started first if it is not there; one that is there is not restarted.
        #[serde(default)]
        pairing: bool,
        /// How long pairing stays open, in seconds; the default is `remote::PAIRING_SECONDS`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pairing_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rmhost: Option<String>,
    },
}

// The state of a machine's screen sharing is the shared crate's, the same on every host: the
// same field names on the wire, the same states, the same reasons a pairing closed.
pub use guesthouse_remote_view_core::share::{
    CloseReason, DeviceInfo, Pending, Permissions, ShareInfo, ShareState,
};

/// The event line for a share's state: the state as JSON, with the protocol version and
/// `"event": "share"`.
pub fn share_event_line(info: &ShareInfo) -> String {
    let mut value = serde_json::to_value(info).expect("an event always serialises");
    value["v"] = VERSION.into();
    value["event"] = "share".into();
    value.to_string()
}

/// The event line for an install's state, as for a share.
pub fn install_event_line(info: &crate::install::state::InstallInfo) -> String {
    let mut value = serde_json::to_value(info).expect("an event always serialises");
    value["v"] = VERSION.into();
    value["event"] = "install".into();
    value.to_string()
}

/// `failure` of a machine that could not start.
pub const FAILURE_START: &str = "start";
/// `failure` of a machine that had been running and ended without being asked.
pub const FAILURE_RUN: &str = "run";

/// A machine's state, as in a listing and in a state change. What came after `reason` is left
/// out when there is nothing to say, and is absent from older agents' lines.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineState {
    /// The machine's folder name.
    pub machine: String,
    pub state: String,
    /// Why it failed. With `stopping`, why it may not go, and with `running`, why it runs on though it
    /// was asked to shut down.
    pub reason: Option<String>,
    /// With `failed`: `FAILURE_START` or `FAILURE_RUN`. A string, so a word a newer agent adds
    /// does not stop an older app from reading the line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// With `failed`: the file that tells more, QEMU's log or the graphics process's output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// What happened to the graphics process in this run, when anything did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphics: Option<GraphicsNews>,
    /// A live snapshot is in progress. The machine retains its running or paused state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshotting: bool,
    /// v1 apps treat unfamiliar states as Off. Give them the live state with
    /// only Force Off available, and distinguish it here for newer clients.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub monitor_unresponsive: bool,
}

/// The graphics process of a run: started again in the place of one that ended, or lost.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphicsNews {
    /// How many times another graphics process took the place of one that ended.
    #[serde(default)]
    pub restarts: u32,
    /// It ended and none could take its place, so the machine was stopped.
    #[serde(default)]
    pub lost: bool,
    /// The last line the one that ended printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
}

impl GraphicsNews {
    /// Whether there is anything to tell.
    pub fn is_news(&self) -> bool {
        self.restarts > 0 || self.lost
    }
}

impl MachineState {
    pub fn display_state(&self) -> &str {
        if self.monitor_unresponsive { "unresponsive" } else { &self.state }
    }

    pub fn new(machine: &str, status: &Status) -> MachineState {
        MachineState {
            machine: machine.to_string(),
            monitor_unresponsive: *status == Status::Unresponsive,
            state: if *status == Status::Unresponsive {
                Status::ShuttingDown { stalled: true }.name()
            } else {
                status.name()
            },
            reason: status.reason().map(String::from),
            failure: status.stage().map(|stage| {
                match stage {
                    crate::state::Stage::Start => FAILURE_START,
                    crate::state::Stage::Run => FAILURE_RUN,
                }
                .to_string()
            }),
            log: status.log().map(|path| path.display().to_string()),
            graphics: None,
            snapshotting: false,
        }
    }
}

/// The agent's answer to one request.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Response {
    pub v: u32,
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For `list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machines: Option<Vec<MachineState>>,
    /// For `list`: every machine whose screen is being shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares: Option<Vec<ShareInfo>>,
    /// For `list` and `install_status`: the installs, running or kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installs: Option<Vec<crate::install::state::InstallInfo>>,
    /// For `install`: the new machine's folder name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// For `list`: which build this agent is (`agent_build::Identity`), left out by an agent
    /// that was not told its build, and by every older one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<crate::agent_build::Identity>,
    /// For `snapshot`: the snapshot taken, and how when the machine ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<crate::snapshots::Taken>,
    /// For `trim_caches`: guest reclaim telemetry returned by the helper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim: Option<crate::guest_channel::TrimReport>,
}

impl Response {
    pub fn ok(id: u64) -> Response {
        Response {
            v: VERSION,
            id,
            ok: true,
            error: None,
            machines: None,
            shares: None,
            installs: None,
            machine: None,
            agent: None,
            snapshot: None,
            trim: None,
        }
    }

    pub fn error(id: u64, message: impl Into<String>) -> Response {
        Response {
            v: VERSION,
            id,
            ok: false,
            error: Some(message.into()),
            machines: None,
            shares: None,
            installs: None,
            machine: None,
            agent: None,
            snapshot: None,
            trim: None,
        }
    }

    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("a response always serialises")
    }
}

/// Sent to everyone connected whenever a machine's state changes.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct StateChange {
    pub v: u32,
    /// Always "state"; tells an event from an answer, which has `ok` instead.
    pub event: String,
    #[serde(flatten)]
    pub state: MachineState,
}

impl StateChange {
    pub fn line(state: MachineState) -> String {
        let change = StateChange { v: VERSION, event: "state".into(), state };
        serde_json::to_string(&change).expect("an event always serialises")
    }
}

/// Reads one request line. On failure the error carries the id when one could be read, so the
/// answer can still say which request it is for.
pub fn parse_request(line: &str) -> Result<Request, (u64, String)> {
    if line.len() > MAX_REQUEST_BYTES {
        return Err((0, REQUEST_TOO_LONG.into()));
    }
    let request: Request = serde_json::from_str(line).map_err(|error| {
        // Only a failed decode needs a second pass to recover the request number.
        let id = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| value.get("id").and_then(|id| id.as_u64()))
            .unwrap_or(0);
        (id, format!("not a request: {error}"))
    })?;
    if request.v != VERSION {
        return Err((
            request.id,
            format!("protocol version {} is not understood, this is {VERSION}", request.v),
        ));
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_transports_have_the_same_request_budget_in_bytes() {
        let mut line = String::from(r#"{"v":1,"id":2,"op":"list","future":"ü"}"#);
        line.push_str(&" ".repeat(MAX_REQUEST_BYTES - line.len()));
        assert_eq!(parse_request(&line).unwrap().id, 2);
        line.push(' ');
        assert_eq!(parse_request(&line).unwrap_err(), (0, REQUEST_TOO_LONG.into()));
    }

    #[test]
    fn reads_each_request() {
        let list = parse_request(r#"{"v":1,"id":4,"op":"list"}"#).unwrap();
        assert_eq!(list, Request { v: 1, id: 4, op: Op::List });
        let start = parse_request(r#"{"v":1,"id":5,"op":"start","machine":"win","qemu":"/q"}"#);
        assert_eq!(
            start.unwrap().op,
            Op::Start {
                machine: "win".into(),
                qemu: Some("/q".into()),
                rmhost: None,
                pvg_host: None,
                scale: None,
                refresh_hz: None,
                share_program: None,
            }
        );
        let start = parse_request(r#"{"v":1,"op":"start","machine":"win"}"#).unwrap();
        assert_eq!(
            start.op,
            Op::Start {
                machine: "win".into(),
                qemu: None,
                rmhost: None,
                pvg_host: None,
                scale: None,
                refresh_hz: None,
                share_program: None,
            }
        );
        assert_eq!(
            parse_request(r#"{"v":1,"id":1,"op":"shutdown","machine":"w"}"#).unwrap().op,
            Op::Shutdown { machine: "w".into() }
        );
        assert_eq!(
            parse_request(r#"{"v":1,"id":1,"op":"force_off","machine":"w"}"#).unwrap().op,
            Op::ForceOff { machine: "w".into() }
        );
    }

    #[test]
    fn a_start_may_carry_the_scale_and_refresh_rate() {
        let start =
            parse_request(r#"{"v":1,"op":"start","machine":"deb","scale":1,"refresh_hz":240}"#).unwrap();
        assert!(matches!(start.op, Op::Start { scale: Some(1), refresh_hz: Some(240), .. }));
        let request = Request {
            v: VERSION,
            id: 8,
            op: Op::Start {
                machine: "deb".into(),
                qemu: None,
                rmhost: None,
                pvg_host: None,
                scale: Some(2),
                refresh_hz: Some(240),
                share_program: None,
            },
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(text, r#"{"v":1,"id":8,"op":"start","machine":"deb","scale":2,"refresh_hz":240}"#);
        assert_eq!(parse_request(&text).unwrap(), request);
        // An older app's choice of a Linux guest's way to the GPU is no longer read.
        let start = parse_request(r#"{"v":1,"op":"start","machine":"fed","guest_graphics":"pvg"}"#).unwrap();
        assert!(matches!(start.op, Op::Start { ref machine, .. } if machine == "fed"));
    }

    #[test]
    fn refuses_other_versions_and_nonsense_but_keeps_the_id() {
        let (id, why) = parse_request(r#"{"v":2,"id":9,"op":"list"}"#).unwrap_err();
        assert_eq!(id, 9);
        assert!(why.contains("version 2"));
        let (id, _) = parse_request(r#"{"v":1,"id":3,"op":"explode"}"#).unwrap_err();
        assert_eq!(id, 3);
        let (id, _) = parse_request("not json").unwrap_err();
        assert_eq!(id, 0);
        assert!(parse_request(r#"{"v":1,"id":3,"op":"start"}"#).is_err());
    }

    #[test]
    fn a_request_round_trips() {
        let request = Request {
            v: VERSION,
            id: 7,
            op: Op::Start {
                machine: "w".into(),
                qemu: None,
                rmhost: None,
                pvg_host: None,
                scale: None,
                refresh_hz: None,
                share_program: None,
            },
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(text, r#"{"v":1,"id":7,"op":"start","machine":"w"}"#);
        assert_eq!(parse_request(&text).unwrap(), request);
    }

    #[test]
    fn answers_and_events_look_as_documented() {
        assert_eq!(Response::ok(2).to_line(), r#"{"v":1,"id":2,"ok":true}"#);
        assert_eq!(
            Response::error(2, "no such machine").to_line(),
            r#"{"v":1,"id":2,"ok":false,"error":"no such machine"}"#
        );
        let failed =
            Status::Failed { reason: "bad disk".into(), stage: crate::state::Stage::Start, log: None };
        let state = MachineState::new("win", &failed);
        assert_eq!(
            StateChange::line(state),
            r#"{"v":1,"event":"state","machine":"win","state":"failed","reason":"bad disk","failure":"start"}"#
        );
        let state = MachineState::new("win", &Status::ShuttingDown { stalled: true });
        let line = StateChange::line(state);
        assert!(line.contains(r#""state":"stopping_stalled","reason":null"#));
    }

    #[test]
    fn pause_and_continue_go_by_their_names() {
        assert_eq!(
            parse_request(r#"{"v":1,"id":1,"op":"pause","machine":"w"}"#).unwrap().op,
            Op::Pause { machine: "w".into() }
        );
        let request = Request { v: VERSION, id: 2, op: Op::Continue { machine: "w".into() } };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(text, r#"{"v":1,"id":2,"op":"continue","machine":"w"}"#);
        assert_eq!(parse_request(&text).unwrap(), request);
        let paused = StateChange::line(MachineState::new("w", &Status::Paused));
        assert_eq!(paused, r#"{"v":1,"event":"state","machine":"w","state":"paused","reason":null}"#);
    }

    #[test]
    fn a_share_request_and_its_events_read_and_write() {
        let request = parse_request(
            r#"{"v":1,"id":2,"op":"share","machine":"w","on":true,"pairing":true,"pairing_seconds":30,"rmhost":"/r"}"#,
        )
        .unwrap();
        assert_eq!(
            request.op,
            Op::Share {
                machine: "w".into(),
                on: true,
                pairing: true,
                pairing_seconds: Some(30),
                rmhost: Some("/r".into())
            }
        );
        // Pairing is off unless asked for.
        let plain = parse_request(r#"{"v":1,"op":"share","machine":"w","on":false}"#).unwrap();
        assert_eq!(
            plain.op,
            Op::Share { machine: "w".into(), on: false, pairing: false, pairing_seconds: None, rmhost: None }
        );
        for (op, want) in [("pair_close", "close"), ("pair_accept", "accept"), ("pair_decline", "decline")] {
            let line = format!(r#"{{"v":1,"id":3,"op":"{op}","machine":"w"}}"#);
            let got = parse_request(&line).unwrap().op;
            let name = format!("{got:?}").to_lowercase();
            assert!(name.contains(want), "{name}");
        }
        let line = share_event_line(&ShareInfo::off("w"));
        assert!(line.contains(r#""event":"share""#) && line.contains(r#""state":"off""#));
    }

    #[test]
    fn restart_and_reset_are_new_words_and_the_older_power_words_read_as_before() {
        let restart = parse_request(r#"{"v":1,"id":4,"op":"restart","machine":"w","scale":2}"#).unwrap();
        assert!(
            matches!(&restart.op, Op::Restart { machine, scale: Some(2), qemu: None, .. } if machine == "w")
        );
        let reset = Request { v: VERSION, id: 5, op: Op::Reset { machine: "w".into() } };
        let line = serde_json::to_string(&reset).unwrap();
        assert_eq!(line, r#"{"v":1,"id":5,"op":"reset","machine":"w"}"#);
        assert_eq!(parse_request(&line).unwrap(), reset);
        // A restart with nothing but the machine says nothing more on the wire.
        let bare = Op::Restart {
            machine: "w".into(),
            qemu: None,
            rmhost: None,
            pvg_host: None,
            scale: None,
            refresh_hz: None,
            share_program: None,
        };
        let line = serde_json::to_string(&Request { v: VERSION, id: 6, op: bare }).unwrap();
        assert_eq!(line, r#"{"v":1,"id":6,"op":"restart","machine":"w"}"#);
        // The lines older apps send are read as they were.
        for (line, op) in [
            (r#"{"v":1,"id":1,"op":"shutdown","machine":"w"}"#, Op::Shutdown { machine: "w".into() }),
            (r#"{"v":1,"id":1,"op":"force_off","machine":"w"}"#, Op::ForceOff { machine: "w".into() }),
        ] {
            assert_eq!(parse_request(line).unwrap().op, op);
        }
        // An agent that does not know a word answers with an error for that request, not silence.
        let (id, why) = parse_request(r#"{"v":1,"id":7,"op":"hibernate","machine":"w"}"#).unwrap_err();
        assert_eq!(id, 7);
        assert!(why.contains("unknown variant"), "{why}");
    }

    #[test]
    fn a_crash_in_the_middle_of_a_run_is_told_and_older_lines_still_read() {
        let crashed = Status::Failed {
            reason: "QEMU crashed (signal 11, SIGSEGV)".into(),
            stage: crate::state::Stage::Run,
            log: Some("/Run/win/qemu.log".into()),
        };
        let mut state = MachineState::new("win", &crashed);
        state.graphics = Some(GraphicsNews { restarts: 1, lost: false, said: Some("gone".into()) });
        let line = StateChange::line(state.clone());
        assert!(line.contains(r#""failure":"run","log":"/Run/win/qemu.log""#), "{line}");
        assert!(line.contains(r#""graphics":{"restarts":1,"lost":false,"said":"gone"}"#), "{line}");
        let back: MachineState = serde_json::from_str(&line).unwrap();
        assert_eq!(back, state);
        // A line of an older agent: none of the new fields.
        let old = r#"{"v":1,"event":"state","machine":"win","state":"failed","reason":"bad disk"}"#;
        let read: MachineState = serde_json::from_str(old).unwrap();
        assert_eq!((read.failure, read.log, read.graphics), (None, None, None));
        let listing = r#"{"v":1,"id":1,"ok":true,"machines":[{"machine":"a","state":"off","reason":null}]}"#;
        let read: Response = serde_json::from_str(listing).unwrap();
        assert_eq!(read.machines.unwrap()[0].failure, None);
        // A word a newer agent may add, and a graphics part with fields left out, still read.
        let newer =
            r#"{"machine":"a","state":"failed","reason":"r","failure":"later","graphics":{},"more":1}"#;
        let read: MachineState = serde_json::from_str(newer).unwrap();
        assert_eq!(read.failure.as_deref(), Some("later"));
        assert_eq!(read.graphics, Some(GraphicsNews::default()));
        // Nothing new is written when there is nothing to say.
        let plain = StateChange::line(MachineState::new("a", &Status::Running));
        assert!(!plain.contains("failure") && !plain.contains("graphics") && !plain.contains("log"));
    }

    #[test]
    fn a_listing_carries_every_machine() {
        let mut response = Response::ok(1);
        response.machines = Some(vec![MachineState::new("a", &Status::Running)]);
        let back: Response = serde_json::from_str(&response.to_line()).unwrap();
        assert_eq!(back.machines.unwrap()[0].state, "running");
    }

    #[test]
    fn disc_is_additive_on_version_one() {
        let request = parse_request(r#"{"v":1,"id":5,"op":"disc","machine":"vm"}"#).unwrap();
        assert_eq!(request.op, Op::Disc { machine: "vm".into(), path: None, force: false });
        assert_eq!(parse_request(r#"{"v":1,"op":"list"}"#).unwrap().op, Op::List);
        let response: Response =
            serde_json::from_str(r#"{"v":1,"id":5,"ok":false,"error":"unknown variant"}"#).unwrap();
        assert_eq!(response, Response::error(5, "unknown variant"));
    }

    #[test]
    fn trim_caches_and_debug_pressure_round_trip() {
        let req =
            parse_request(r#"{"v":1,"id":10,"op":"trim_caches","machine":"fed","level":"warn"}"#).unwrap();
        assert_eq!(
            req.op,
            Op::TrimCaches { machine: "fed".into(), level: "warn".into(), force: false, compact: false }
        );
        let forced = parse_request(
            r#"{"v":1,"id":11,"op":"trim_caches","machine":"fed","level":"critical","force":true}"#,
        )
        .unwrap();
        assert_eq!(
            forced.op,
            Op::TrimCaches { machine: "fed".into(), level: "critical".into(), force: true, compact: false }
        );
        let compacted = parse_request(
            r#"{"v":1,"id":13,"op":"trim_caches","machine":"fed","level":"critical","force":true,"compact":true}"#,
        )
        .unwrap();
        assert_eq!(
            compacted.op,
            Op::TrimCaches { machine: "fed".into(), level: "critical".into(), force: true, compact: true }
        );
        let dbg = parse_request(r#"{"v":1,"id":12,"op":"debug_pressure","level":"critical"}"#).unwrap();
        assert_eq!(dbg.op, Op::DebugPressure { level: "critical".into() });
        let mut resp = Response::ok(10);
        resp.trim = Some(crate::guest_channel::TrimReport {
            level: crate::guest_channel::TrimLevel::Warn,
            freed_kib: 512_000,
            mem_available_kib: 4_000_000,
            cached_kib: 256_000,
            throttled: false,
            compacted: false,
        });
        let back: Response = serde_json::from_str(&resp.to_line()).unwrap();
        assert_eq!(back, resp);
    }
}
