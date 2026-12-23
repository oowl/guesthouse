//! Client for `guesthouse-vmm`'s `<run>/vmm.sock` line-delimited JSON-RPC control protocol. What every
//! host asks of a running VM goes through it as [`crate::vm_control::VmmControl`], and the rest as
//! QEMU's commands put into the VMM's own words, for [`crate::monitor::Monitor`].
//!
//! Wire protocol (authoritative server: `shared/vmm/src/control.rs` & `shared/vmm/src/control/ops.rs`):
//! - Request: one compact JSON object terminated by `\n`, e.g. `{"op":"status"}\n`.
//! - Response: one JSON object terminated by `\n`, `{"ok":true,...}` or `{"ok":false,"error":"..."}`.
//! - A reply has a time by which all of it must be there, however slowly it comes, and is at most
//!   64 KiB long ([`guesthouse_basics::capped_line::read_capped_line`]).
//! - Nothing is asked before the peer is known: it runs as this user, at a socket in the slot's own run
//!   folder, and is the process that answered this client before.

use crate::monitor::write_with_file;
use crate::own_socket::{self, Full};
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_basics::json_text;
use rustix::process::{Uid, geteuid};
use serde_json::{Value, json};
use std::fmt;
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

mod qmp;
#[cfg(test)]
pub(crate) mod stand_in;
#[cfg(test)]
mod tests;

pub(crate) use qmp::{
    InputSessions, ask_qmp, ask_qmp_handing, ask_qmp_with_listener, existing_sibling_vmm_socket,
    is_vmm_socket, read_native_forwards,
};

/// Native `guesthouse-vmm` JSON-RPC control socket filename inside a slot's run folder.
pub const VMM_CONTROL_SOCKET: &str = "vmm.sock";
/// Maximum accepted length of a single JSON-RPC reply line from `vmm.sock` (64 KiB).
pub const MAX_LINE_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// `stop` flushes block devices and synchronizes a vCPU barrier; allow longer than quick queries.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Snapshot of VM state returned by `{"op": "status"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmmStatus {
    pub running: bool,
    pub paused: bool,
    pub online_vcpus: u32,
    pub total_vcpus: u32,
    pub exit_reason: Option<String>,
}

impl VmmStatus {
    /// Maps native `guesthouse-vmm` status booleans to QMP `query-status` status strings.
    pub fn qmp_status(&self) -> &'static str {
        if self.paused {
            "paused"
        } else if self.running {
            "running"
        } else {
            "shutdown"
        }
    }
}

/// Low-level RPC outcome distinguishing transport/protocol errors from explicit server refusals.
#[derive(Debug)]
pub(crate) enum RpcError {
    Io(io::Error),
    Protocol(String),
    Refused(String),
}

impl RpcError {
    /// Whether the VMM closed the connection instead of answering.
    pub(crate) fn hung_up(&self) -> bool {
        let Self::Io(error) = self else { return false };
        matches!(error.kind(), ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe | ErrorKind::ConnectionReset)
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Protocol(msg) | Self::Refused(msg) => f.write_str(msg),
        }
    }
}

impl From<io::Error> for RpcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RpcError> for io::Error {
    fn from(err: RpcError) -> Self {
        match err {
            RpcError::Io(io_err) => io_err,
            RpcError::Protocol(msg) => io::Error::new(ErrorKind::InvalidData, msg),
            RpcError::Refused(msg) => io::Error::other(msg),
        }
    }
}

/// Synchronous client for `guesthouse-vmm`'s `<run>/vmm.sock` JSON-RPC control server.
///
/// It speaks to one VM, the first that answers it. A slot is any machine's, so once that VM has ended,
/// what was meant for it is not said to the next one there.
#[derive(Debug, Clone)]
pub struct VmmControlClient {
    socket: PathBuf,
    timeout: Duration,
    /// Whom the VMM must run as.
    uid: Uid,
    /// The process that answered first.
    peer: OnceLock<u32>,
}

impl VmmControlClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self::with_timeout(socket, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(socket: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self { socket: socket.into(), timeout, uid: geteuid(), peer: OnceLock::new() }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// How long an answer to a quick question may take.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Queries VM run/pause state (`{"op": "status"}`).
    pub fn status(&self) -> io::Result<VmmStatus> {
        let reply = self.exchange_ok(&json!({"op": "status"}), self.timeout)?;
        parse_status(&reply).map_err(io::Error::from)
    }

    /// Injects a batch of structured input events (`{"op": "send_input", "events": [...]}`).
    pub fn send_input(&self, events: &[Value]) -> io::Result<()> {
        self.exchange_ok(&json!({"op": "send_input", "events": events}), self.timeout)
            .map(|_| ())
            .map_err(io::Error::from)
    }

    /// Each vCPU's thread, in the guest's order, by the number `guesthouse-vmm` knows it by
    /// (`{"op": "vcpus"}`).
    pub fn vcpu_threads(&self) -> io::Result<Vec<u32>> {
        let reply = self.exchange_ok(&json!({"op": "vcpus"}), self.timeout)?;
        parse_vcpu_threads(&reply).map_err(io::Error::from)
    }

    /// Lists attached host USB device IDs (`{"op": "usb_list"}`).
    pub fn usb_list(&self) -> io::Result<Vec<String>> {
        let reply = self.exchange_ok(&json!({"op": "usb_list"}), self.timeout)?;
        Ok(reply["devices"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default())
    }

    /// Attaches a host USB device (`{"op": "usb_attach", ...}`).
    pub fn usb_attach(&self, device_id: &str, vendor_id: u16, product_id: u16) -> io::Result<()> {
        let req = json!({
            "op": "usb_attach",
            "device_id": device_id,
            "vendor_id": vendor_id,
            "product_id": product_id,
        });
        let timeout = self.timeout.max(STOP_TIMEOUT);
        self.exchange_ok(&req, timeout).map(|_| ()).map_err(io::Error::from)
    }

    /// Detaches a host USB device (`{"op": "usb_detach", "device_id": ...}`).
    pub fn usb_detach(&self, device_id: &str) -> io::Result<()> {
        let timeout = self.timeout.max(STOP_TIMEOUT);
        self.exchange_ok(&json!({"op": "usb_detach", "device_id": device_id}), timeout)
            .map(|_| ())
            .map_err(io::Error::from)
    }

    /// Opens a persistent authenticated session to `vmm.sock` so sequential `send_input` RPCs keep
    /// held keys and pointer buttons down until explicitly released.
    pub fn open_session(&self) -> io::Result<VmmControlSession> {
        self.session(self.timeout)
    }

    /// A session whose answers may take this long.
    pub(crate) fn session(&self, timeout: Duration) -> io::Result<VmmControlSession> {
        let session = VmmControlSession::connect(&self.socket, timeout, self.uid)?;
        let peer = *self.peer.get_or_init(|| session.peer_pid());
        if peer != session.peer_pid() {
            return Err(io::Error::new(
                ErrorKind::NotConnected,
                "the VM that was asked has ended, and another one runs in its slot",
            ));
        }
        Ok(session)
    }

    fn exchange_raw(&self, request: &Value, read_timeout: Duration) -> Result<(u32, Value), RpcError> {
        let mut session = self.session(read_timeout)?;
        Ok((session.peer_pid(), session.exchange(request)?))
    }

    pub(crate) fn exchange_ok(&self, request: &Value, read_timeout: Duration) -> Result<Value, RpcError> {
        let (_, reply) = self.exchange_raw(request, read_timeout)?;
        parse_ok(reply)
    }
}

#[cfg(test)]
impl VmmControlClient {
    /// As if this process had answered it before.
    pub(crate) fn answered_before_by(self, pid: u32) -> Self {
        Self { peer: OnceLock::from(pid), ..self }
    }

    /// As if the VMM had to run as this user.
    pub(crate) fn of_user(self, uid: Uid) -> Self {
        Self { uid, ..self }
    }
}

/// Persistent authenticated Unix-socket session to `<run>/vmm.sock`.
///
/// Keeping one `UnixStream` open across sequential `send_input` RPCs preserves held keys and
/// pointer buttons on `guesthouse-vmm`'s control server instead of triggering disconnect release
/// between events.
pub struct VmmControlSession {
    reader: BufReader<Timed>,
    writer: UnixStream,
    timeout: Duration,
    peer_pid: u32,
}

/// A stream read until a given time. A socket's own timeout starts again with each byte, and so would
/// wait for ever for a peer that sends one now and then.
struct Timed {
    stream: UnixStream,
    end: Instant,
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let late = || io::Error::new(ErrorKind::TimedOut, "the answer took too long");
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buffer).map_err(|error| match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => late(),
            _ => error,
        })
    }
}

impl VmmControlSession {
    /// Connects to `socket`, verifies that its `SO_PEERCRED` UID is `uid`, and opens a persistent
    /// JSON-RPC stream.
    fn connect(socket: &Path, timeout: Duration, uid: Uid) -> io::Result<Self> {
        let (stream, peer_pid) = own_socket::connect_as(socket, Full::Refuse, uid)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT.min(timeout).max(Duration::from_millis(100))))?;
        let writer = stream.try_clone()?;
        let reader = BufReader::new(Timed { stream, end: Instant::now() });
        Ok(Self { reader, writer, timeout, peer_pid })
    }

    /// Peer PID verified via `SO_PEERCRED` on connection establishment.
    pub fn peer_pid(&self) -> u32 {
        self.peer_pid
    }

    /// The answer, a refusal too, as it came ([`parse_ok`]).
    pub(crate) fn exchange(&mut self, request: &Value) -> Result<Value, RpcError> {
        self.writer.write_all(request_line(request).as_bytes())?;
        self.answer()
    }

    /// The same, with an open file for the VMM.
    pub(crate) fn exchange_handing(
        &mut self,
        request: &Value,
        file: BorrowedFd<'_>,
    ) -> Result<Value, RpcError> {
        write_with_file(&self.writer, request_line(request).as_bytes(), file)?;
        self.answer()
    }

    fn answer(&mut self) -> Result<Value, RpcError> {
        self.reader.get_mut().end = Instant::now() + self.timeout;
        read_json_reply(&mut self.reader)
    }

    /// Sends one JSON-RPC request over the persistent connection and reads its bounded reply.
    pub fn request(&mut self, request: &Value) -> io::Result<Value> {
        self.exchange(request).and_then(parse_ok).map_err(io::Error::from)
    }

    /// Queries VM state on the persistent connection (`{"op": "status"}`).
    pub fn status(&mut self) -> io::Result<VmmStatus> {
        let reply = self.request(&json!({"op": "status"}))?;
        parse_status(&reply).map_err(io::Error::from)
    }

    /// Injects a single QKeyCode press/release on the persistent connection.
    pub fn send_key(&mut self, qcode: &str) -> io::Result<()> {
        self.request(&json!({"op": "send_key", "qcode": qcode})).map(|_| ())
    }

    /// Injects a batch of structured input events on the persistent connection without releasing
    /// previously held keys or buttons.
    pub fn send_input(&mut self, events: &[Value]) -> io::Result<()> {
        self.request(&json!({"op": "send_input", "events": events})).map(|_| ())
    }
}

fn request_line(request: &Value) -> String {
    format!("{}\n", json_text::compact(request))
}

fn read_json_reply(reader: &mut BufReader<Timed>) -> Result<Value, RpcError> {
    let line = match read_capped_line(reader, MAX_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => {
            return Err(RpcError::Io(io::Error::new(
                ErrorKind::UnexpectedEof,
                "guesthouse-vmm closed the control socket",
            )));
        }
        Err(err) if err.kind() == ErrorKind::InvalidData => {
            return Err(RpcError::Protocol(format!("vmm.sock reply exceeded {MAX_LINE_BYTES} bytes")));
        }
        Err(err) => return Err(RpcError::Io(err)),
    };
    serde_json::from_str(&line).map_err(|err| RpcError::Protocol(format!("invalid vmm.sock JSON: {err}")))
}

pub(crate) fn parse_ok(reply: Value) -> Result<Value, RpcError> {
    if reply["ok"].as_bool() == Some(true) {
        return Ok(reply);
    }
    let reason = reply["error"].as_str().unwrap_or("guesthouse-vmm refused the request").to_owned();
    Err(RpcError::Refused(reason))
}

pub(crate) fn parse_status(reply: &Value) -> Result<VmmStatus, RpcError> {
    let running = reply["running"]
        .as_bool()
        .ok_or_else(|| RpcError::Protocol("vmm.sock status reply missing 'running' boolean".to_owned()))?;
    let paused = reply["paused"].as_bool().unwrap_or(!running);
    let online_vcpus = reply["online_vcpus"].as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
    let total_vcpus = reply["total_vcpus"]
        .as_u64()
        .or_else(|| reply["cpus"].as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(online_vcpus);
    let exit_reason = reply["exit_reason"].as_str().map(str::to_owned);
    Ok(VmmStatus { running, paused, online_vcpus, total_vcpus, exit_reason })
}

fn parse_vcpu_threads(reply: &Value) -> Result<Vec<u32>, RpcError> {
    let vcpus = reply["vcpus"].as_array().filter(|vcpus| !vcpus.is_empty());
    let threads = vcpus.and_then(|vcpus| {
        vcpus
            .iter()
            .enumerate()
            .map(|(at, vcpu)| {
                let thread = u32::try_from(vcpu["thread_id"].as_u64()?).ok().filter(|thread| *thread > 0)?;
                (vcpu["index"].as_u64() == Some(at as u64)).then_some(thread)
            })
            .collect()
    });
    threads.ok_or_else(|| RpcError::Protocol("vmm.sock vcpus reply does not name each vCPU's thread".into()))
}
