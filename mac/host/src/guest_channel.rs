// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host-to-guest virtio-serial communication channel (`run_dir/agent.sock`).
//!
//! No TCP or UDP ports are opened for guest management: QEMU exposes the virtio-serial port as an
//! owner-only Unix domain socket inside the machine's run folder. Each request is one JSON object
//! line and returns one JSON object line. A helper can advertise a multi-request file transfer.

pub mod health;
pub mod scripts;

use crate::{driver_version, store};
use guesthouse_basics::capped_line::read_capped_line;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LINE_CAP: usize = 512 * 1024;
const TOTAL_LOG_CAP: usize = 256 * 1024;
pub const PORT_NAME: &str = "com.ruxn.guesthouse.agent";
pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Linux helper 6 adds memory-pressure cache trimming (`trim_caches`) and binary streaming file
/// drops (`drop_bin: 1`) on top of helper 5's `power`. 7 finds its port on Kosm-Bus by itself and
/// refuses `power` while a program holds shutdowns back. A driver package brings only a newer one.
pub const HELPER_VERSION: u64 = 7;
/// Windows helper 4 reports tools health, renews per-port access and checks the Lean directory.
pub const WINDOWS_HELPER_VERSION: u64 = 4;
/// The first Linux helper that takes `power`.
pub const LINUX_POWER_HELPER: u64 = 5;
/// The first Windows helper that will take `power`.
pub const WINDOWS_POWER_HELPER: u64 = 5;
/// The first Linux helper that takes `trim_caches`.
pub const LINUX_TRIM_CACHES_HELPER: u64 = 6;
// Until a Windows helper takes `power`, one that said so would be asked and never do it.
const _: () = assert!(WINDOWS_POWER_HELPER > WINDOWS_HELPER_VERSION);
const _: () = assert!(LINUX_POWER_HELPER <= HELPER_VERSION && LINUX_TRIM_CACHES_HELPER <= HELPER_VERSION);
/// One deadline covers detection, scheduling and confirmation after resume.
pub(crate) const WINDOWS_UPDATE_TIMEOUT: Duration = Duration::from_secs(60);
/// One initial probe, then at most one per second before the deadline.
pub(crate) const MAX_RESTART_PROBES: usize = WINDOWS_UPDATE_TIMEOUT.as_secs() as usize;
// Two earlier clock retries and one apply_lean reply can also be queued.
const MAX_LATE_REPLIES: usize = MAX_RESTART_PROBES + 3;
/// The first helper version that sets the clock.
pub const CLOCK_HELPER: u64 = 2;
/// The version the machine's helper last said, beside `driver-version.txt`.
const HELPER_FILE: &str = "helper-version.txt";

/// Reply to an `op: "hello"` guest-agent query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloReply {
    pub guest: String,
    pub driver_version: Option<String>,
    /// The helper's own version; helpers before version 2 said 1.
    pub helper_version: Option<u64>,
}

/// The helper version the machine last reported.
pub fn reported_helper(machine_folder: &Path) -> Option<u64> {
    std::fs::read_to_string(machine_folder.join(HELPER_FILE)).ok()?.trim().parse().ok()
}

/// Keeps the helper version the machine reported, when it changed.
pub fn record_helper(machine_folder: &Path, version: u64) {
    if reported_helper(machine_folder) != Some(version) {
        let _ = std::fs::write(machine_folder.join(HELPER_FILE), format!("{version}\n"));
    }
}

/// Path to machine `id`'s guest agent Unix socket in its run folder.
pub fn socket_path(machines: &Path, id: &str) -> PathBuf {
    store::run_folder(machines, id).join("agent.sock")
}

/// Sends one JSON-RPC request line to `socket` and waits up to `timeout` for a valid `"ok": true`
/// JSON response line.
pub fn call(socket: &Path, request: &Value, timeout: Duration) -> Result<Value, String> {
    exchange(&mut connect(socket, timeout)?, request)
}

/// Keep the port for a short conversation when a second request depends on the first.
pub(crate) fn connect(socket: &Path, timeout: Duration) -> Result<BufReader<UnixStream>, String> {
    if !socket.exists() {
        return Err("The guest channel is not ready (machine may be stopped or pre-Phase 4).".into());
    }
    let stream = UnixStream::connect(socket).map_err(|e| format!("Could not reach the guest agent: {e}"))?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));
    Ok(BufReader::new(stream))
}

pub(crate) fn exchange(reader: &mut BufReader<UnixStream>, request: &Value) -> Result<Value, String> {
    let reply = ask(reader, request, false).map_err(|e| e.to_string())?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason =
            reply.get("error").and_then(Value::as_str).unwrap_or("The guest agent refused the request.");
        return Err(reason.to_owned());
    }
    Ok(reply)
}

pub(crate) fn clock_hello(reader: &mut BufReader<UnixStream>, confirming: bool) -> std::io::Result<Value> {
    ask(reader, &json!({"op":"hello","clock":true}), confirming)
}

/// Socket timeouts apply to one read. Keep the same deadline across every
/// refill and every delayed reply, preserving already buffered messages.
struct Reply<'a> {
    port: &'a mut BufReader<UnixStream>,
    deadline: Instant,
    original: Option<Duration>,
}

impl Reply<'_> {
    fn limit(&self) -> io::Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Guest agent response timed out."));
        }
        if self.port.buffer().is_empty() {
            // On macOS, setsockopt(SO_RCVTIMEO) returns EINVAL once the peer has closed the Unix
            // socket even while its reply is still buffered to read (and the read will not block).
            let limit = left.max(Duration::from_micros(1));
            if let Err(err) = self.port.get_ref().set_read_timeout(Some(limit))
                && err.kind() != io::ErrorKind::InvalidInput
            {
                return Err(err);
            }
        }
        Ok(())
    }
}

impl Read for Reply<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.limit()?;
        self.port.read(buf)
    }
}

impl BufRead for Reply<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.limit()?;
        self.port.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.port.consume(n);
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        let _ = self.port.get_ref().set_read_timeout(self.original);
    }
}

/// The serial port outlives each socket connection. Discard delayed snapshot replies
/// without issuing another request or granting each stale line a fresh timeout.
fn ask(reader: &mut BufReader<UnixStream>, request: &Value, confirming: bool) -> std::io::Result<Value> {
    use std::io::Error;
    let stream = reader.get_mut();
    let payload = format!("{}\n", serde_json::to_string(request)?);
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| Error::other(format!("Could not send request to guest agent: {e}")))?;
    let _ = stream.flush();
    let timeout = stream.read_timeout()?;
    let mut reply_reader =
        Reply { deadline: Instant::now() + timeout.unwrap_or(RPC_TIMEOUT), original: timeout, port: reader };
    let mut late_replies = 0;
    loop {
        let line = read_capped_line(&mut reply_reader, LINE_CAP)
            .map_err(|e| Error::new(e.kind(), format!("Guest agent response failed: {e}")))?
            .ok_or_else(|| Error::other("Guest agent closed the connection without answering."))?;
        let reply: Value =
            serde_json::from_str(&line).map_err(|_| Error::other("Guest agent sent a malformed reply."))?;
        // A helper predating tagged sync replies may leave a bare success before hello.
        // Real hello replies, even version 1, identify the guest.
        let bare = request["op"] == "hello" && reply == json!({"ok": true});
        // A probe that timed out during the Windows task restart can arrive
        // before the acknowledgement. Keep the same request and deadline.
        let late_clock = request["op"] == "confirm_helper"
            && reply["ok"] == true
            && reply["confirmed"].is_null()
            && reply["guest"] == "windows"
            && reply["version"] == WINDOWS_HELPER_VERSION
            && reply["clock_ms"].as_u64().is_some();
        // The retiring process can still answer apply_lean or an earlier hello.
        // Dropping the reader here would also discard the new clock behind it.
        // A normal clock probe must still see version 1 to offer the upgrade.
        let retiring = confirming
            && reply["ok"] == true
            && (reply.get("output").is_some() || (reply["guest"] == "windows" && reply["version"] == 1));
        if late_clock || retiring {
            late_replies += 1;
            if late_replies > MAX_LATE_REPLIES {
                return Err(Error::other("Too many late Windows helper replies."));
            }
        }
        if !bare
            && !late_clock
            && !retiring
            && (reply.get("sync_id").is_none() || reply["sync_id"] == request["sync_id"])
        {
            return Ok(reply);
        }
    }
}

/// Queries the guest agent `"hello"` endpoint with `timeout` and returns its OS and reported
/// graphics driver version (if provided by the guest).
pub fn hello_with_timeout(socket: &Path, timeout: Duration) -> Result<HelloReply, String> {
    let reply = call(socket, &json!({ "op": "hello" }), timeout)?;
    let guest =
        reply.get("guest").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("guest").to_owned();
    let driver_version = reply
        .get("driver_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let helper_version = reply.get("version").and_then(Value::as_u64);
    Ok(HelloReply { guest, driver_version, helper_version })
}

/// Queries the guest agent `"hello"` endpoint using `RPC_TIMEOUT`.
pub fn hello(socket: &Path) -> Result<HelloReply, String> {
    hello_with_timeout(socket, RPC_TIMEOUT)
}

/// Checks whether the guest agent is running inside the guest (`windows` or `linux`).
pub fn ping(socket: &Path) -> Result<String, String> {
    Ok(hello(socket)?.guest)
}

/// Queries `hello` over `socket` with `timeout` and updates `machine_folder/driver-version.txt`
/// when the guest reports a valid driver version that differs from the stored one.
pub fn sync_driver_version_with_timeout(
    socket: &Path,
    machine_folder: &Path,
    timeout: Duration,
) -> Result<HelloReply, String> {
    let reply = hello_with_timeout(socket, timeout)?;
    if let Some(raw) = reply.driver_version.as_deref()
        && let Some(normalized) = driver_version::normalize_reported(raw)
        && driver_version::reported_version(machine_folder).as_deref() != Some(normalized.as_str())
    {
        let _ = driver_version::record_reported(machine_folder, &normalized);
    }
    if let Some(version) = reply.helper_version {
        record_helper(machine_folder, version);
    }
    Ok(reply)
}

/// Pings `id`'s guest agent and synchronizes its stored `driver-version.txt` if reported.
pub fn ping_and_sync(machines: &Path, id: &str) -> Result<HelloReply, String> {
    let machine = store::find(machines, id)?;
    let socket = socket_path(machines, id);
    sync_driver_version_with_timeout(&socket, Path::new(&machine.folder), RPC_TIMEOUT)
}

mod power;
pub use power::{
    BEHIND_LOCK_SCREEN, GuestPower, PowerAsk, ask_power, is_behind_lock_screen, powers_off, takes_power,
};

/// Severity level for a host-to-guest cache-trim request (`trim_caches`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrimLevel {
    Warn,
    Critical,
}

impl TrimLevel {
    pub fn word(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "warn" | "warning" => Some(Self::Warn),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// Reclaim counters returned by a Linux guest helper after `trim_caches`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrimReport {
    pub level: TrimLevel,
    pub freed_kib: u64,
    pub mem_available_kib: u64,
    pub cached_kib: u64,
    #[serde(default)]
    pub throttled: bool,
    #[serde(default)]
    pub compacted: bool,
}

/// How the guest's helper handled a `trim_caches` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimAsk {
    /// The helper accepted the request (either trimmed or honored guest-side cooldown).
    Done(TrimReport),
    /// The helper predates `LINUX_TRIM_CACHES_HELPER`, is not Linux, or answered `unknown`.
    Unsupported { version: Option<u64> },
    /// The helper returned an operational error.
    Refused(String),
    /// No port, busy port, malformed reply, or timeout before `wait`.
    Absent,
}

/// Whether a helper of this guest kind and version takes `trim_caches`.
pub fn takes_trim_caches(guest: &str, version: u64) -> bool {
    match guest {
        "linux" => version >= LINUX_TRIM_CACHES_HELPER,
        "windows" => false,
        _ => true,
    }
}

/// Asks machine `id`'s guest helper to drop clean caches (without synchronous compaction) within
/// one overall deadline `wait`. Older helpers that predate `trim_caches` or reply `unknown` yield
/// `TrimAsk::Unsupported` cleanly without failing.
pub fn ask_trim_caches(machines: &Path, id: &str, level: TrimLevel, force: bool, wait: Duration) -> TrimAsk {
    ask_trim_caches_with_compact(machines, id, level, force, false, wait)
}

/// Same as `ask_trim_caches`, optionally requesting synchronous compaction (`compact: true`) on
/// `TrimLevel::Critical`.
pub fn ask_trim_caches_with_compact(
    machines: &Path,
    id: &str,
    level: TrimLevel,
    force: bool,
    compact: bool,
    wait: Duration,
) -> TrimAsk {
    ask_trim_caches_socket_with_compact(&socket_path(machines, id), level, force, compact, wait)
}

/// Same as `ask_trim_caches`, targeting an explicit `agent.sock` path.
pub fn ask_trim_caches_socket(socket: &Path, level: TrimLevel, force: bool, wait: Duration) -> TrimAsk {
    ask_trim_caches_socket_with_compact(socket, level, force, false, wait)
}

/// Same as `ask_trim_caches_with_compact`, targeting an explicit `agent.sock` path.
pub fn ask_trim_caches_socket_with_compact(
    socket: &Path,
    level: TrimLevel,
    force: bool,
    compact: bool,
    wait: Duration,
) -> TrimAsk {
    let deadline = Instant::now() + wait;
    let Ok(stream) = UnixStream::connect(socket) else {
        return TrimAsk::Absent;
    };
    let mut port = Bounded { stream, deadline, got: Vec::new() };
    let Some((guest, version)) = port.hello() else {
        return TrimAsk::Absent;
    };
    if !takes_trim_caches(&guest, version) {
        return TrimAsk::Unsupported { version: Some(version) };
    }
    let mut request = json!({ "op": "trim_caches", "level": level.word() });
    if force {
        request["force"] = json!(true);
    }
    if compact && level == TrimLevel::Critical {
        request["compact"] = json!(true);
    }
    if !port.send(&request) {
        return TrimAsk::Absent;
    }
    let Some(reply) = port.line() else {
        return TrimAsk::Absent;
    };
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => TrimAsk::Done(TrimReport {
            level: reply.get("level").and_then(Value::as_str).and_then(TrimLevel::parse).unwrap_or(level),
            freed_kib: reply.get("freed_kib").and_then(Value::as_u64).unwrap_or(0),
            mem_available_kib: reply.get("mem_available_kib").and_then(Value::as_u64).unwrap_or(0),
            cached_kib: reply.get("cached_kib").and_then(Value::as_u64).unwrap_or(0),
            throttled: reply.get("throttled").and_then(Value::as_bool).unwrap_or(false),
            compacted: reply.get("compacted").and_then(Value::as_bool).unwrap_or(false),
        }),
        Some(false) => {
            let reason = reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("The guest's helper refused the request.");
            if reason.to_ascii_lowercase().contains("unknown") {
                TrimAsk::Unsupported { version: Some(version) }
            } else {
                TrimAsk::Refused(reason.to_owned())
            }
        }
        None => TrimAsk::Absent,
    }
}

/// The guest's port with one deadline for everything said on it. Each read and write gets only
/// the time left, so a guest that answers a byte at a time cannot stretch it.
struct Bounded {
    stream: UnixStream,
    deadline: Instant,
    got: Vec<u8>,
}

/// Whether one of the first lines the guest writes to `stream` is as `is` says, all within `wait`.
pub(crate) fn any_line(stream: UnixStream, wait: Duration, is: impl Fn(&Value) -> bool) -> bool {
    let mut port = Bounded { stream, deadline: Instant::now() + wait, got: Vec::new() };
    (0..Bounded::MAX_STALE_LINES).any(|_| port.line().is_some_and(|line| is(&line)))
}

impl Bounded {
    const CAP: usize = 64 * 1024;
    const MAX_STALE_LINES: usize = 16;

    fn left(&self) -> Option<Duration> {
        self.deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
    }

    fn send(&mut self, request: &Value) -> bool {
        let Some(left) = self.left() else { return false };
        let _ = self.stream.set_write_timeout(Some(left));
        self.stream.write_all(format!("{request}\n").as_bytes()).is_ok()
    }

    /// Sends `hello` and skips stale replies left behind by earlier timed-out requests.
    /// Returns `(guest, version)` (defaulting version to 1 for helpers before version 2).
    fn hello(&mut self) -> Option<(String, u64)> {
        if !self.send(&json!({ "op": "hello" })) {
            return None;
        }
        for _ in 0..Self::MAX_STALE_LINES {
            let line = self.line()?;
            if line.get("guest").is_none() {
                continue;
            }
            if line.get("ok").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            let version = line.get("version").and_then(Value::as_u64).unwrap_or(1);
            let guest = line.get("guest").and_then(Value::as_str).unwrap_or("").to_owned();
            return Some((guest, version));
        }
        None
    }

    /// The next JSON line; `None` when no whole line came in time, the port closed, or the line
    /// was not JSON.
    fn line(&mut self) -> Option<Value> {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = self.got.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.got.drain(..=end).collect();
                return serde_json::from_slice(&line).ok();
            }
            if self.got.len() > Self::CAP {
                return None;
            }
            // macOS refuses a new timeout once the guest has closed its end; the read then
            // returns at once anyway.
            let _ = self.stream.set_read_timeout(Some(self.left()?));
            let n = self.stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            self.got.extend_from_slice(&chunk[..n]);
        }
    }
}

/// What a problem report asks a Windows guest: `guest/windows/report.ps1`, the script every host
/// has its guest run, whose answer `guesthouse_report_core::guest_answer` takes apart.
pub const REPORT_SCRIPT: &str = include_str!("../../../guest/windows/report.ps1");
/// Long enough for the event log on a slow guest, short enough not to hold up a report for long.
pub const REPORT_TIMEOUT: Duration = Duration::from_secs(30);

/// Has the guest run the report script and returns what it said. An agent installed before it knew
/// the request answers that it doesn't, which `collect_logs` is then for.
pub fn run_report(socket: &Path) -> Result<String, String> {
    let reply = call(socket, &json!({ "op": "report", "script": REPORT_SCRIPT }), REPORT_TIMEOUT)?;
    reply
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "The guest agent's report had no text.".to_owned())
}

/// Fetches recent guest-side logs for bug reports, keeping filenames safe and total bytes bounded.
pub fn collect_logs(socket: &Path) -> Result<Vec<(String, String)>, String> {
    let reply = call(socket, &json!({ "op": "logs" }), RPC_TIMEOUT)?;
    let entries = reply
        .get("logs")
        .and_then(Value::as_array)
        .ok_or_else(|| "Guest agent returned no logs list.".to_owned())?;
    let mut out = Vec::new();
    let mut remaining = TOTAL_LOG_CAP;
    for entry in entries {
        let Some(raw_name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(text) = entry.get("text").and_then(Value::as_str) else {
            continue;
        };
        let safe_name = sanitize_log_name(raw_name);
        if safe_name.is_empty() || remaining == 0 {
            continue;
        }
        let clipped = if text.len() > remaining {
            let mut idx = text.len() - remaining;
            while !text.is_char_boundary(idx) && idx < text.len() {
                idx += 1;
            }
            text[idx..].to_owned()
        } else {
            text.to_owned()
        };
        remaining = remaining.saturating_sub(clipped.len());
        out.push((safe_name, clipped));
    }
    Ok(out)
}

fn sanitize_log_name(raw: &str) -> String {
    let file = Path::new(raw).file_name().and_then(|n| n.to_str()).unwrap_or("");
    file.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("gh-gchan-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    #[test]
    fn one_deadline_covers_a_reply_written_one_byte_at_a_time() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let limit = Duration::from_millis(120);
        host.set_read_timeout(Some(limit)).unwrap();
        let mut reader = BufReader::new(host);
        let writer = thread::spawn(move || {
            for byte in b"{\"ok\":true}\n" {
                if guest.write_all(&[*byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
        });
        let error = ask(&mut reader, &json!({"op":"idle"}), false).unwrap_err();
        assert!(
            matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock),
            "{error}"
        );
        assert_eq!(reader.get_ref().read_timeout().unwrap(), Some(limit));
        drop(reader);
        writer.join().unwrap();
    }

    #[test]
    fn more_replies_than_the_restart_can_queue_abort_the_probe() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut reader = BufReader::new(host);
        let old = json!({"ok":true,"guest":"windows","version":1});
        // Drain concurrently so this exercises the protocol cap even on small sockets.
        let writer = thread::spawn(move || {
            for _ in 0..=MAX_LATE_REPLIES {
                writeln!(guest, "{old}").unwrap();
            }
            guest
        });
        let error = clock_hello(&mut reader, true).unwrap_err();
        writer.join().unwrap();
        assert_eq!(error.to_string(), "Too many late Windows helper replies.");
    }

    #[test]
    fn late_flush_replies_do_not_shift_the_clock_or_the_next_request() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut reader = BufReader::new(host);
        for stale in [json!({"ok": true}), json!({"ok": false, "sync_id": 7, "error": "late"})] {
            writeln!(guest, "{stale}").unwrap();
            writeln!(guest, "{}", json!({"ok": true, "guest": "windows", "clock_ms": 42})).unwrap();
            let hello = clock_hello(&mut reader, false).unwrap();
            assert_eq!(hello["clock_ms"], 42);
        }
        writeln!(guest, "{}", json!({"ok": true, "sync_id": 8})).unwrap();
        writeln!(guest, "{}", json!({"ok": true, "sync_id": 9})).unwrap();
        assert_eq!(exchange(&mut reader, &json!({"op":"sync","sync_id":9})).unwrap()["sync_id"], 9);
        writeln!(guest, "{}", json!({"ok": true, "sync_id": 10})).unwrap();
        writeln!(guest, "{}", json!({"ok": true, "idle": 17})).unwrap();
        assert_eq!(exchange(&mut reader, &json!({"op":"idle"})).unwrap()["idle"], 17);
    }

    #[test]
    fn ping_collect_logs_and_errors_over_unix_socket() {
        let dir = scratch();
        let sock = dir.0.join("agent.sock");
        assert!(ping(&sock).is_err());

        let listener = UnixListener::bind(&sock).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten().take(3) {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["op"].as_str() {
                    Some("hello") => json!({ "ok": true, "guest": "windows" }),
                    Some("logs") => json!({
                        "ok": true,
                        "logs": [
                            { "name": "../../etc/passwd", "text": "guest line 1\n" },
                            { "name": "guesthouse-driver.log", "text": "driver ok\n" }
                        ]
                    }),
                    _ => json!({ "ok": false, "error": "unsupported op" }),
                };
                let mut writer = stream;
                writeln!(writer, "{reply}").unwrap();
            }
        });

        assert_eq!(ping(&sock).unwrap(), "windows");
        let logs = collect_logs(&sock).unwrap();
        assert_eq!(logs[0].0, "passwd");
        assert_eq!(logs[1].0, "guesthouse-driver.log");
        assert!(call(&sock, &json!({ "op": "bad" }), RPC_TIMEOUT).unwrap_err().contains("unsupported"));

        let machine_dir = dir.0.join("machine");
        std::fs::create_dir_all(&machine_dir).unwrap();
        let sync_sock = dir.0.join("sync.sock");
        let sync_listener = UnixListener::bind(&sync_sock).unwrap();
        thread::spawn(move || {
            if let Some(stream) = sync_listener.incoming().flatten().next() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut writer = stream;
                writeln!(
                    writer,
                    r#"{{"ok":true,"guest":"windows","version":1,"driver_version":"0.3.222.0"}}"#
                )
                .unwrap();
            }
        });
        let reply = sync_driver_version_with_timeout(&sync_sock, &machine_dir, RPC_TIMEOUT).unwrap();
        assert_eq!(reply.driver_version.as_deref(), Some("0.3.222.0"));
        assert_eq!(driver_version::reported_version(&machine_dir).as_deref(), Some("0.3.222"));
        assert_eq!(reply.helper_version, Some(1));
        assert_eq!(reported_helper(&machine_dir), Some(1));
    }

    /// A guest on `Run/test/agent.sock` that takes one connection and, for each request it
    /// hears, waits and then writes the given bytes (several lines, a part of one, or nothing at
    /// `None`, where it holds the connection until the Mac lets go). Gives back what it heard.
    fn scripted_guest(
        replies: Vec<(Duration, Option<&'static str>)>,
    ) -> (Scratch, PathBuf, thread::JoinHandle<Vec<Value>>) {
        let dir = scratch();
        let machines = dir.0.join("Machines");
        let socket = socket_path(&machines, "test");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let guest = thread::spawn(move || {
            let (port, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&port).lines();
            let mut heard = Vec::new();
            for (after, reply) in replies {
                let Some(Ok(line)) = lines.next() else { break };
                heard.push(serde_json::from_str::<Value>(&line).unwrap());
                thread::sleep(after);
                let Some(reply) = reply else {
                    let _ = lines.next();
                    break;
                };
                for byte in reply.as_bytes() {
                    if (&port).write_all(&[*byte]).is_err() {
                        return heard;
                    }
                    if reply.starts_with("TRICKLE") {
                        thread::sleep(Duration::from_millis(40));
                    }
                }
            }
            heard
        });
        (dir, machines, guest)
    }

    const LINUX_6: &str = "{\"ok\":true,\"guest\":\"linux\",\"version\":6,\"drop_stream\":1}\n";
    const QUICKLY: Duration = Duration::ZERO;
    const WAIT: Duration = Duration::from_millis(600);

    #[test]
    fn a_helper_that_takes_power_answers_taken_and_refusals_or_old_helpers_are_reported() {
        for (what, word) in [(GuestPower::Off, "off"), (GuestPower::Reboot, "reboot")] {
            let (_dir, machines, guest) =
                scripted_guest(vec![(QUICKLY, Some(LINUX_6)), (QUICKLY, Some("{\"ok\":true}\n"))]);
            assert_eq!(ask_power(&machines, "test", what, WAIT), PowerAsk::Taken);
            assert_eq!(
                guest.join().unwrap(),
                [json!({ "op": "hello" }), json!({ "op": "power", "what": word })]
            );
        }
        let (_dir, machines, guest) = scripted_guest(vec![
            (QUICKLY, Some(LINUX_6)),
            (QUICKLY, Some("{\"ok\":false,\"error\":\"systemctl is missing.\"}\n")),
        ]);
        assert_eq!(
            ask_power(&machines, "test", GuestPower::Off, WAIT),
            PowerAsk::Refused("systemctl is missing.".into())
        );
        assert_eq!(guest.join().unwrap().len(), 2);

        for (hello, version) in [
            ("{\"ok\":true,\"guest\":\"linux\",\"version\":4,\"drop_stream\":1}\n", 4),
            ("{\"ok\":true,\"guest\":\"windows\",\"version\":4}\n", 4),
            ("{\"ok\":true,\"guest\":\"linux\"}\n", 1),
        ] {
            let (_dir, machines, guest) = scripted_guest(vec![(QUICKLY, Some(hello)), (QUICKLY, None)]);
            assert_eq!(ask_power(&machines, "test", GuestPower::Off, WAIT), PowerAsk::TooOld { version });
            assert_eq!(guest.join().unwrap(), [json!({ "op": "hello" })]);
        }
    }

    #[test]
    fn ask_trim_caches_handles_warn_critical_force_and_bounded_timeouts() {
        let warn_reply = "{\"ok\":true,\"level\":\"warn\",\"throttled\":false,\"compacted\":false,\"freed_kib\":1048576,\"mem_available_kib\":4194304,\"cached_kib\":524288}\n";
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some(LINUX_6)), (QUICKLY, Some(warn_reply))]);
        assert_eq!(
            ask_trim_caches(&machines, "test", TrimLevel::Warn, false, WAIT),
            TrimAsk::Done(TrimReport {
                level: TrimLevel::Warn,
                freed_kib: 1_048_576,
                mem_available_kib: 4_194_304,
                cached_kib: 524_288,
                throttled: false,
                compacted: false,
            })
        );
        assert_eq!(
            guest.join().unwrap(),
            [json!({ "op": "hello" }), json!({ "op": "trim_caches", "level": "warn" })]
        );

        let crit_reply = "{\"ok\":true,\"level\":\"critical\",\"throttled\":false,\"compacted\":false,\"freed_kib\":2097152,\"mem_available_kib\":5242880,\"cached_kib\":131072}\n";
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some(LINUX_6)), (QUICKLY, Some(crit_reply))]);
        assert_eq!(
            ask_trim_caches(&machines, "test", TrimLevel::Critical, true, WAIT),
            TrimAsk::Done(TrimReport {
                level: TrimLevel::Critical,
                freed_kib: 2_097_152,
                mem_available_kib: 5_242_880,
                cached_kib: 131_072,
                throttled: false,
                compacted: false,
            })
        );
        assert_eq!(
            guest.join().unwrap(),
            [json!({ "op": "hello" }), json!({ "op": "trim_caches", "level": "critical", "force": true })]
        );

        let crit_compact_reply = "{\"ok\":true,\"level\":\"critical\",\"throttled\":false,\"compacted\":true,\"freed_kib\":2097152,\"mem_available_kib\":5242880,\"cached_kib\":131072}\n";
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some(LINUX_6)), (QUICKLY, Some(crit_compact_reply))]);
        assert_eq!(
            ask_trim_caches_with_compact(&machines, "test", TrimLevel::Critical, true, true, WAIT),
            TrimAsk::Done(TrimReport {
                level: TrimLevel::Critical,
                freed_kib: 2_097_152,
                mem_available_kib: 5_242_880,
                cached_kib: 131_072,
                throttled: false,
                compacted: true,
            })
        );
        assert_eq!(
            guest.join().unwrap(),
            [
                json!({ "op": "hello" }),
                json!({ "op": "trim_caches", "level": "critical", "force": true, "compact": true }),
            ]
        );

        // Warn never sends compact: true even if requested.
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some(LINUX_6)), (QUICKLY, Some(warn_reply))]);
        assert!(matches!(
            ask_trim_caches_with_compact(&machines, "test", TrimLevel::Warn, false, true, WAIT),
            TrimAsk::Done(TrimReport { compacted: false, .. })
        ));
        assert_eq!(
            guest.join().unwrap(),
            [json!({ "op": "hello" }), json!({ "op": "trim_caches", "level": "warn" })]
        );

        // Stale line before hello is skipped cleanly.
        let stale = "{\"ok\":true}\n{\"ok\":true,\"guest\":\"linux\",\"version\":6,\"drop_stream\":1}\n";
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some(stale)), (QUICKLY, Some(warn_reply))]);
        assert!(matches!(ask_trim_caches(&machines, "test", TrimLevel::Warn, false, WAIT), TrimAsk::Done(_)));
        guest.join().unwrap();

        // Trickle reply cannot stretch the overall deadline.
        let (_dir, machines, guest) =
            scripted_guest(vec![(QUICKLY, Some("TRICKLE ... a line that never finishes\n"))]);
        let started = Instant::now();
        assert_eq!(ask_trim_caches(&machines, "test", TrimLevel::Warn, false, WAIT), TrimAsk::Absent);
        let took = started.elapsed();
        assert!(took >= WAIT && took < WAIT + Duration::from_millis(150), "{took:?}");
        guest.join().unwrap();

        // Missing socket returns Absent promptly.
        let empty = scratch();
        let started = Instant::now();
        assert_eq!(
            ask_trim_caches(&empty.0.join("Machines"), "missing", TrimLevel::Warn, false, WAIT),
            TrimAsk::Absent
        );
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn ask_trim_caches_is_backwards_compatible_with_old_and_unknown_helpers() {
        // Older v4/v5 Linux and Windows helpers stop after hello without sending trim_caches.
        for (hello, version) in [
            ("{\"ok\":true,\"guest\":\"linux\",\"version\":4,\"drop_stream\":1}\n", 4),
            ("{\"ok\":true,\"guest\":\"linux\",\"version\":5,\"drop_stream\":1}\n", 5),
            ("{\"ok\":true,\"guest\":\"windows\",\"version\":4}\n", 4),
            ("{\"ok\":true,\"guest\":\"linux\"}\n", 1),
        ] {
            let (_dir, machines, guest) = scripted_guest(vec![(QUICKLY, Some(hello)), (QUICKLY, None)]);
            assert_eq!(
                ask_trim_caches(&machines, "test", TrimLevel::Warn, false, WAIT),
                TrimAsk::Unsupported { version: Some(version) }
            );
            assert_eq!(guest.join().unwrap(), [json!({ "op": "hello" })]);
        }

        // A helper that passes hello yet answers "Unknown operation: trim_caches" yields Unsupported.
        let (_dir, machines, guest) = scripted_guest(vec![
            (QUICKLY, Some(LINUX_6)),
            (QUICKLY, Some("{\"ok\":false,\"error\":\"Unknown operation: trim_caches\"}\n")),
        ]);
        assert_eq!(
            ask_trim_caches(&machines, "test", TrimLevel::Critical, false, WAIT),
            TrimAsk::Unsupported { version: Some(6) }
        );
        assert_eq!(guest.join().unwrap().len(), 2);

        // Non-unknown error is reported as Refused.
        let (_dir, machines, guest) = scripted_guest(vec![
            (QUICKLY, Some(LINUX_6)),
            (QUICKLY, Some("{\"ok\":false,\"error\":\"Permission denied\"}\n")),
        ]);
        assert_eq!(
            ask_trim_caches(&machines, "test", TrimLevel::Warn, false, WAIT),
            TrimAsk::Refused("Permission denied".into())
        );
        guest.join().unwrap();
    }

    #[test]
    fn linux_helper_script_contains_power_and_trim_caches_at_current_version() {
        use scripts::LINUX_AGENT_SCRIPT;
        assert!(takes_power("linux", LINUX_POWER_HELPER) && !takes_power("linux", LINUX_POWER_HELPER - 1));
        assert!(
            takes_trim_caches("linux", LINUX_TRIM_CACHES_HELPER)
                && !takes_trim_caches("linux", LINUX_TRIM_CACHES_HELPER - 1)
        );
        assert!(!takes_trim_caches("windows", 99));
        assert!(LINUX_AGENT_SCRIPT.contains(&format!("HELPER_VERSION = {HELPER_VERSION}")));
        assert!(LINUX_AGENT_SCRIPT.contains("if op == \"power\":"));
        assert!(LINUX_AGENT_SCRIPT.contains("if op == \"trim_caches\":"));
        assert!(LINUX_AGENT_SCRIPT.contains("/proc/sys/vm/drop_caches"));
        assert!(LINUX_AGENT_SCRIPT.contains("/proc/sys/vm/compact_memory"));
    }
}
