// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Native `guesthouse-vmm` backend and newline-delimited JSON RPC control client.
//!
//! Wire protocol on `<run_dir>/vmm.sock`:
//! - Each request is one JSON object terminated by `\n`:
//!   `{"op": "status" | "stop" | "cont" | "powerdown" | "reset" | "quit" | "send_key"
//!           | "blockstats" | "audio_mixer" | "disc_change" | "disc_eject", ...}`
//! - Each response is one JSON object terminated by `\n`:
//!   `{"ok": true, ...}` or `{"ok": false, "error": "..."}`.

mod args;
#[cfg(test)]
mod tests;

pub use args::{
    LINUX_PVG_SLOT, NativeHelperSockets, NativeLaunch, VMM_ACPI_ENV, VMM_TPM_BUILTIN_ENV, WINDOWS_PVG_SLOT,
    command_args, command_args_with_helpers, kosm_bus_for, tpm_builtin_from_env,
};
#[cfg(test)]
pub(crate) use args::{
    NativeArgsEnv, command_args_with_env, command_args_with_host_ram, kosm_bus_for_with_override,
};

use super::{FoundProcess, VmmBackend, VmmControl, VmmKind};
use crate::control::{DISC_LOCKED, Stop};
use crate::link::{HANDSHAKE_TIMEOUT, WRITE_TIMEOUT, connect_long};
use crate::playback::Output;
use crate::state::Ending;
use guesthouse_basics::capped_line::read_capped_line;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

/// Stop drains outstanding disk I/O; allow longer than a normal RPC round trip.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum length of a single JSON reply line from `vmm.sock`.
const MAX_REPLY_BYTES: usize = 1 << 20;

/// Runtime control backed by the native `guesthouse-vmm` Unix socket (`<run_dir>/vmm.sock`).
#[derive(Debug, Clone)]
pub struct NativeControl {
    socket: PathBuf,
}

impl NativeControl {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The guest's RAM that is in the Mac's memory. An older VMM answers without it. The wait is
    /// short, so one that doesn't answer can't hold up the other figures.
    pub(crate) fn guest_ram_resident_bytes(&self) -> Option<u64> {
        let request = json!({"op": "status", "memory": true});
        let reply = self.exchange(&request, Duration::from_millis(200)).and_then(parse_ok).ok()?;
        reply["guest_ram_resident_bytes"].as_u64()
    }

    /// Sends one JSON RPC request and reads the single-line JSON reply with `read_timeout`.
    fn exchange(&self, request: &Value, read_timeout: Duration) -> io::Result<Value> {
        let mut stream = self.connect(read_timeout)?;
        let line = format!("{request}\n");
        stream.write_all(line.as_bytes())?;
        read_reply(&stream)
    }

    /// Sends one JSON RPC request accompanied by an ancillary `SCM_RIGHTS` file descriptor and
    /// reads the single-line JSON reply with `read_timeout`.
    fn exchange_with_fd(&self, request: &Value, fd: RawFd, read_timeout: Duration) -> io::Result<Value> {
        let stream = self.connect(read_timeout)?;
        let line = format!("{request}\n");
        send_with_fd(&stream, line.as_bytes(), fd)?;
        read_reply(&stream)
    }

    fn connect(&self, read_timeout: Duration) -> io::Result<UnixStream> {
        let stream = connect_long(&self.socket)?;
        stream.set_read_timeout(Some(read_timeout))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        Ok(stream)
    }

    /// Single-shot stop without follow-up `status` query, used on tight power-management budgets.
    pub(crate) fn stop_once(&self) -> io::Result<Stop> {
        let mut stream = self.connect(HANDSHAKE_TIMEOUT)?;
        let request = json!({"op": "stop"});
        stream.write_all(format!("{request}\n").as_bytes())?;
        match read_reply(&stream) {
            Ok(reply) => parse_ok(reply).map(|_| Stop::Held),
            Err(error) => Ok(Stop::Unconfirmed(error)),
        }
    }

    /// Queries attached host USB device IDs from `guesthouse-vmm` (`usb_list` RPC).
    pub(crate) fn usb_list(&self) -> io::Result<Vec<String>> {
        let reply = parse_ok(self.exchange(&json!({"op": "usb_list"}), HANDSHAKE_TIMEOUT)?)?;
        Ok(reply["devices"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default())
    }

    /// Attaches a host USB device to `guesthouse-vmm` (`usb_attach` RPC).
    pub(crate) fn usb_attach(&self, device_id: &str, vendor_id: u16, product_id: u16) -> io::Result<()> {
        let req = json!({
            "op": "usb_attach",
            "device_id": device_id,
            "vendor_id": vendor_id,
            "product_id": product_id,
        });
        let reply = self.exchange(&req, STOP_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    /// Detaches a host USB device from `guesthouse-vmm` (`usb_detach` RPC).
    pub(crate) fn usb_detach(&self, device_id: &str) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "usb_detach", "device_id": device_id}), STOP_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }
}

fn open_disc_readonly(path: &str) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("Cannot change the disc: cannot open {path}: {error}"))?;
    let meta =
        file.metadata().map_err(|error| format!("Cannot change the disc: cannot inspect {path}: {error}"))?;
    if !meta.is_file() {
        return Err(format!("Cannot change the disc: {path} is not a regular file."));
    }
    Ok(file)
}

fn send_with_fd(stream: &UnixStream, payload: &[u8], fd: RawFd) -> io::Result<()> {
    if payload.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty SCM_RIGHTS payload"));
    }
    // SAFETY: `CMSG_SPACE` is a pure size calculation on a constant.
    let room = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    let mut control = [0u64; 8];
    debug_assert!(room <= std::mem::size_of_val(&control));

    let mut iov = libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() };
    // SAFETY: zero-initialized `msghdr` populated with valid iov and control buffer below.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &raw mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = room as _;

    // SAFETY: `control` is 8-byte aligned with room >= CMSG_SPACE(sizeof(c_int)).
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const header);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), fd);
    }

    let sent = loop {
        // SAFETY: `header` references live `payload` and `control` buffers for the duration of the call.
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const header, 0) };
        if n >= 0 {
            break n as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if sent == 0 {
        return Err(io::Error::new(io::ErrorKind::WriteZero, "sendmsg wrote 0 bytes"));
    }
    if sent < payload.len() {
        (&*stream).write_all(&payload[sent..])?;
    }
    Ok(())
}

fn read_reply(stream: &UnixStream) -> io::Result<Value> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let line = read_capped_line(&mut reader, MAX_REPLY_BYTES)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::ConnectionRefused, "guesthouse-vmm closed the socket")
    })?;
    serde_json::from_str(&line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("invalid vmm reply: {error}")))
}

fn parse_ok(reply: Value) -> io::Result<Value> {
    if reply["ok"].as_bool() == Some(true) {
        return Ok(reply);
    }
    let reason = reply["error"].as_str().unwrap_or("guesthouse-vmm refused the request");
    Err(io::Error::other(reason))
}

fn map_disc_reply(reply: Value) -> Result<(), String> {
    if reply["ok"].as_bool() == Some(true) {
        return Ok(());
    }
    if reply["locked"].as_bool() == Some(true) {
        return Err(DISC_LOCKED.into());
    }
    let why = reply["error"].as_str().unwrap_or("unknown error");
    if why == DISC_LOCKED || why.contains("is locked") {
        Err(DISC_LOCKED.into())
    } else if why.starts_with("Cannot change the disc:") {
        Err(why.into())
    } else {
        Err(format!("Cannot change the disc: {why}"))
    }
}

impl VmmControl for NativeControl {
    fn ping(&self) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "status"}), HANDSHAKE_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    fn is_running(&self) -> io::Result<Option<bool>> {
        let reply = parse_ok(self.exchange(&json!({"op": "status"}), HANDSHAKE_TIMEOUT)?)?;
        Ok(reply["running"].as_bool())
    }

    fn stop(&self) -> io::Result<Stop> {
        let mut stream = self.connect(STOP_TIMEOUT)?;
        let request = json!({"op": "stop"});
        stream.write_all(format!("{request}\n").as_bytes())?;
        match read_reply(&stream) {
            Ok(reply) => parse_ok(reply).map(|_| Stop::Held),
            Err(error) => match self.is_running().ok().flatten() {
                Some(false) => Ok(Stop::Held),
                Some(true) => Err(error),
                None => Ok(Stop::Unconfirmed(error)),
            },
        }
    }

    fn cont(&self) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "cont"}), HANDSHAKE_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    fn powerdown(&self) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "powerdown"}), HANDSHAKE_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    fn reset(&self) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "reset"}), HANDSHAKE_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    fn quit(&self) -> io::Result<()> {
        let mut stream = self.connect(HANDSHAKE_TIMEOUT)?;
        let request = json!({"op": "quit"});
        stream.write_all(format!("{request}\n").as_bytes())?;
        // `quit` may close the control socket before sending a reply, which counts as success.
        match read_reply(&stream) {
            Ok(reply) => parse_ok(reply).map(|_| ()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn send_key(&self, qcode: &str) -> io::Result<()> {
        let reply = self.exchange(&json!({"op": "send_key", "qcode": qcode}), HANDSHAKE_TIMEOUT)?;
        parse_ok(reply).map(|_| ())
    }

    fn bytes_written(&self) -> io::Result<Option<u64>> {
        let reply = parse_ok(self.exchange(&json!({"op": "blockstats"}), HANDSHAKE_TIMEOUT)?)?;
        Ok(reply["hd_wr_bytes"].as_u64().or_else(|| reply["hd"]["wr_bytes"].as_u64()))
    }

    fn disc_bytes_read(&self) -> io::Result<Option<u64>> {
        let reply = parse_ok(self.exchange(&json!({"op": "blockstats"}), HANDSHAKE_TIMEOUT)?)?;
        Ok(reply["cd_rd_bytes"].as_u64().or_else(|| reply["cd"]["rd_bytes"].as_u64()))
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<Output, String> {
        let req = match desired {
            Some((level, muted)) => json!({"op": "audio_mixer", "level": level, "muted": muted}),
            None => json!({"op": "audio_mixer"}),
        };
        let reply = self
            .exchange(&req, HANDSHAKE_TIMEOUT)
            .map_err(|_| "The VM sound output is unavailable.".to_string())?;
        let reply = parse_ok(reply).map_err(|e| e.to_string())?;
        let level = reply["level"]
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or("The VM reported an invalid volume.")?;
        let muted = reply["muted"].as_bool().ok_or("The VM reported an invalid mute state.")?;
        Ok(Output::Mixer { level, muted })
    }

    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        let reply = if let Some(iso_path) = path {
            let file = open_disc_readonly(iso_path)?;
            let req = json!({"op": "disc_change", "use_fd": true, "force": force});
            self.exchange_with_fd(&req, file.as_raw_fd(), HANDSHAKE_TIMEOUT)
                .map_err(|error| format!("The disc drive is not ready: {error}"))?
        } else {
            let req = json!({"op": "disc_change", "path": Value::Null, "force": force});
            self.exchange(&req, HANDSHAKE_TIMEOUT)
                .map_err(|error| format!("The disc drive is not ready: {error}"))?
        };
        map_disc_reply(reply)
    }

    fn ask_guest_to_eject(&self) -> Result<(), String> {
        let reply = self
            .exchange(&json!({"op": "disc_eject"}), HANDSHAKE_TIMEOUT)
            .map_err(|error| format!("The disc drive is not ready: {error}"))?;
        map_disc_reply(reply)
    }
}

/// Native `guesthouse-vmm` hypervisor backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeBackend;

impl NativeBackend {
    /// Returns whether an executable native `guesthouse-vmm` binary is present at `binary`.
    pub fn is_available(binary: Option<&Path>) -> bool {
        binary.is_some_and(super::is_executable_file)
    }
}

impl VmmBackend for NativeBackend {
    fn kind(&self) -> VmmKind {
        VmmKind::GuesthouseVmm
    }

    fn control(&self, run_dir: &Path) -> Box<dyn VmmControl> {
        Box::new(NativeControl::new(self.control_socket_path(run_dir)))
    }

    fn control_for_socket(&self, socket: PathBuf) -> Box<dyn VmmControl> {
        Box::new(NativeControl::new(socket))
    }

    fn diagnose_child_exit(&self, run_dir: &Path, status: io::Result<ExitStatus>) -> Ending {
        crate::agent::ending::diagnose_child_exit(VmmKind::GuesthouseVmm, run_dir, status)
    }

    fn snapshot_found(&self, run_dir: &Path) -> FoundProcess {
        crate::agent::ending::snapshot_found(VmmKind::GuesthouseVmm, run_dir)
    }

    fn diagnose_found_exit(&self, found: &FoundProcess, run_dir: &Path) -> Ending {
        crate::agent::ending::diagnose_found_exit(found, run_dir)
    }
}
