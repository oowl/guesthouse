// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Lifecycle, snapshot, cloning, guest-channel, and USB operations for `guesthouse-vm`.

use crate::agent::{Agent, Config, InstallConfig, LOOK_AFTER, SECOND_PRESS_AFTER, ending::Found};
use crate::cli::Problem;
use crate::cli::args::UsbAction;
use crate::protocol::{MachineState, Response};
use crate::server::Connection;
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, Machine};
use crate::{
    auto_snapshot, carry, duplicate, guest_channel, idle, lean, process, scan_exclusions, snapshots,
    throwaway, usb, vmm,
};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT_POLL: Duration = Duration::from_millis(200);
const START_WAIT: Duration = Duration::from_secs(40);
const STOP_WAIT: Duration = Duration::from_secs(60);
/// The agent says itself when a guest has not gone in time. This is longer than it takes for that.
const AGENT_STOP_WAIT: Duration = Duration::from_secs(75);
const RUNS_ON: &str = "The machine still runs.";
/// How long a machine whose control socket is closed may take to be gone.
const GOING_WAIT: Duration = Duration::from_secs(3);
/// How long another process may be at clearing up after the run `stop` ended.
const CLEAR_UP_WAIT: Duration = Duration::from_secs(10);
/// A VMM that cannot run its machine can end a moment after it has its helpers. A start that nobody
/// waits for looks for this long.
const EARLY_END: Duration = Duration::from_millis(500);
/// How long an agent has to start a machine again whose guest restarted instead of shutting down.
const START_AGAIN_WAIT: Duration = Duration::from_secs(20);

fn fail(msg: impl Into<String>) -> Problem {
    Problem::Failed(msg.into())
}

fn agent_socket(machines: &Path) -> Option<PathBuf> {
    store::support_folder().map(|s| s.join("agent.sock")).filter(|p| {
        let _ = machines;
        p.exists()
    })
}

/// The program `name` beside this one. This one may be started through a link to it: what lies beside
/// the link is not meant.
fn sibling_tool(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().and_then(fs::canonicalize).ok()?;
    let sibling = exe.parent()?.join(name);
    sibling.is_file().then_some(sibling)
}

fn cli_agent_config(machines: &Path) -> Config {
    if let Some(mut cfg) = Config::from_env(false) {
        cfg.machines = machines.to_path_buf();
        if cfg.qemu.is_none() {
            cfg.qemu = sibling_tool("qemu-system-aarch64");
        }
        if cfg.native_vmm.is_none() {
            cfg.native_vmm = sibling_tool(crate::vmm::NATIVE_VMM_BINARY);
        }
        if cfg.pvg_host.is_none() {
            cfg.pvg_host = sibling_tool("guesthouse-pvg-host");
        }
        if cfg.share.is_none() {
            cfg.share = sibling_tool(guesthouse_share_core::SHARE_PROGRAM);
        }
        if cfg.vdec.is_none() {
            cfg.vdec = sibling_tool(crate::tools::Tool::Vdec.file_name());
        }
        if cfg.rmhost.is_none() {
            cfg.rmhost = sibling_tool("rmhost");
        }
        return cfg;
    }
    Config {
        machines: machines.to_path_buf(),
        qemu: sibling_tool("qemu-system-aarch64"),
        native_vmm: sibling_tool(crate::vmm::NATIVE_VMM_BINARY),
        rmhost: sibling_tool("rmhost"),
        pvg_host: sibling_tool("guesthouse-pvg-host"),
        share: sibling_tool(guesthouse_share_core::SHARE_PROGRAM),
        vdec: sibling_tool(crate::tools::Tool::Vdec.file_name()),
        install: InstallConfig::default(),
        signed: false,
        shutdown_timeout: Duration::from_secs(60),
        second_press_after: SECOND_PRESS_AFTER,
        start_timeout: Duration::from_secs(30),
    }
}

fn send_via_connection(conn: &Connection, req: &Value, id: u64) -> Result<(), Problem> {
    conn.send(&req.to_string()).map_err(|e| fail(format!("Failed sending to agent: {e}")))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let line = conn.receive(WAIT_POLL).map_err(|e| fail(format!("Agent connection closed: {e}")))?;
        let Some(line) = line else { continue };
        if let Ok(resp) = serde_json::from_str::<Response>(&line)
            && resp.id == id
        {
            return if resp.ok {
                Ok(())
            } else {
                Err(fail(resp.error.unwrap_or_else(|| "Agent refused request.".to_owned())))
            };
        }
    }
    Err(fail("Timed out waiting for agent response."))
}

fn wait_for_connection_state(
    conn: &Connection,
    machine_id: &str,
    targets: &[&str],
    limit: Duration,
    out: &mut dyn Write,
) -> Result<String, Problem> {
    let mut held_up = false;
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let Some(line) =
            conn.receive(WAIT_POLL).map_err(|e| fail(format!("Lost connection to agent: {e}")))?
        else {
            continue;
        };
        if let Ok(val) = serde_json::from_str::<Value>(&line)
            && val["event"] == "state"
            && val["machine"] == machine_id
        {
            let state = val["state"].as_str().unwrap_or("");
            if state == "failed" {
                let reason = val["reason"].as_str().unwrap_or("unknown reason");
                return Err(fail(format!("Machine failed: {reason}")));
            }
            if targets.contains(&state) {
                return Ok(state.to_owned());
            }
            // Asked to stop. It may not go, which is told at once, and then it runs on: no use in waiting.
            if let Some(reason) = val["reason"].as_str() {
                if !std::mem::replace(&mut held_up, true) {
                    writeln!(out, "{reason}")?;
                }
                if state == "running" {
                    return Err(fail(RUNS_ON));
                }
            }
        }
    }
    Err(fail("Timed out waiting for machine state transition."))
}

/// Starts `machine` via the running agent socket or an in-process detached launcher.
pub fn start(machines: &Path, machine: &Machine, wait: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let id = &machine.id;
    let is_default_store = store::default_folder().as_deref() == Some(machines);
    let req = json!({
        "v": 1,
        "id": 1,
        "op": "start",
        "machine": id,
        "qemu": sibling_tool("qemu-system-aarch64").and_then(|p| p.to_str().map(str::to_owned)),
        "pvg_host": sibling_tool("guesthouse-pvg-host").and_then(|p| p.to_str().map(str::to_owned)),
        "share_program": sibling_tool(guesthouse_share_core::SHARE_PROGRAM).and_then(|p| p.to_str().map(str::to_owned)),
    });

    if is_default_store
        && let Some(sock) = agent_socket(machines)
        && let Ok(conn) = Connection::open(&sock)
    {
        send_via_connection(&conn, &req, 1)?;
        if wait {
            wait_for_connection_state(&conn, id, &["running"], START_WAIT, out)?;
            writeln!(out, "{} is running.", machine.name)?;
        } else {
            writeln!(out, "Starting {}.", machine.name)?;
        }
        return Ok(());
    }

    let agent = Agent::for_one_start(cli_agent_config(machines));
    let (tx, rx) = mpsc::channel();
    let _sub = agent.subscribe(tx);
    let reply_line = agent.handle(&req.to_string());
    let resp: Response =
        serde_json::from_str(&reply_line).map_err(|e| fail(format!("Invalid agent reply: {e}")))?;
    if !resp.ok {
        return Err(fail(resp.error.unwrap_or_else(|| "Start failed.".to_owned())));
    }
    let deadline = Instant::now() + START_WAIT;
    let run_dir = store::run_folder(machines, id);
    let mut up_since = None;
    while Instant::now() < deadline {
        if !wait
            && has_its_helpers(&run_dir)
            && up_since.get_or_insert_with(Instant::now).elapsed() >= EARLY_END
        {
            writeln!(out, "Starting {} in background.", machine.name)?;
            return Ok(());
        }
        if let Ok(line) = rx.recv_timeout(WAIT_POLL)
            && let Ok(val) = serde_json::from_str::<Value>(&line)
            && val["event"] == "state"
            && val["machine"] == id.as_str()
        {
            let state = val["state"].as_str().unwrap_or("");
            if state == "failed" {
                let reason = val["reason"].as_str().unwrap_or("unknown reason");
                return Err(fail(format!("Could not start {}: {reason}", machine.name)));
            }
            if state == "running" {
                writeln!(out, "{} is running.", machine.name)?;
                return Ok(());
            }
        }
    }
    Err(fail(format!("Timed out waiting for {} to start.", machine.name)))
}

/// Whether the VMM in `run_dir` can do without the process that started it. A helper it has not
/// connected to yet ends with that process. It writes its own pid file once it has them all.
fn has_its_helpers(run_dir: &Path) -> bool {
    let own = fs::read_to_string(run_dir.join(vmm::NATIVE_PID_FILE)).unwrap_or_default();
    process::read_file(&run_dir.join(crate::agent::PID_FILE))
        .is_some_and(|pid| own.trim() == pid.pid.to_string() && process::is_running(&pid))
}

/// Gracefully shuts down (`shutdown`) or cuts power (`force_off`) on `machine`.
pub fn stop(machines: &Path, machine: &Machine, force: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let id = &machine.id;
    let is_default_store = store::default_folder().as_deref() == Some(machines);
    if is_default_store
        && let Some(sock) = agent_socket(machines)
        && let Ok(conn) = Connection::open(&sock)
    {
        let op = if force { "force_off" } else { "shutdown" };
        let req = json!({ "v": 1, "id": 1, "op": op, "machine": id });
        send_via_connection(&conn, &req, 1)?;
        if wait_for_connection_state(&conn, id, &["off", "stopping_stalled"], AGENT_STOP_WAIT, out)? != "off"
        {
            return Err(fail(still_runs(machine)));
        }
        writeln!(out, "{} stopped.", machine.name)?;
        return Ok(());
    }

    let run_dir = store::run_folder(machines, id);
    let pid_file = run_dir.join(crate::agent::PID_FILE);
    let Some(pid) = vmm::live_pid(&run_dir) else {
        return Err(fail(format!("{} is not running.", machine.name)));
    };
    let ctrl = vmm::control_for_run_dir(&run_dir);
    let found = Found::now(&run_dir);
    let still = || process::is_running(&pid);
    // For one more try, as the agent makes it: by the helper again if it was only busy, or else a
    // second press, for a guest that only woke at the first.
    let mut try_again = None;
    // When that try has had its time, for a Windows that may pass over both.
    let mut look_again = None;
    if force {
        let _ = ctrl.quit();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && process::is_running(&pid) {
            std::thread::sleep(WAIT_POLL);
        }
        if process::is_running(&pid) {
            process::terminate(&pid);
        }
    } else {
        let asked = guest_channel::powers_off(machines, id, still);
        // A helper that took the request but could not say so leaves nobody to press the button on.
        if !asked
            && still()
            && let Err(e) = ctrl.powerdown()
            && !gone_within(&pid, GOING_WAIT)
        {
            return Err(fail(format!("Cannot ask {} to shut down: {e}", machine.name)));
        }
        let again_at = Instant::now() + SECOND_PRESS_AFTER;
        try_again = Some((again_at, asked));
        if !asked && machine.kind == crate::launch::WINDOWS {
            look_again = Some(again_at + SECOND_PRESS_AFTER);
            if !gone_within(&pid, LOOK_AFTER) && guest_channel::is_behind_lock_screen(machines, id, still) {
                writeln!(out, "{}", guest_channel::BEHIND_LOCK_SCREEN)?;
            }
        }
    }
    let deadline = Instant::now() + STOP_WAIT;
    while Instant::now() < deadline {
        if !process::is_running(&pid) {
            let again = found.ending(&run_dir).restarts && runs_again(&run_dir, START_AGAIN_WAIT);
            if again || !finish_stopped_cleanup(machines, id, &run_dir, &pid_file, CLEAR_UP_WAIT) {
                return Err(fail(format!("{} stopped, but was started again.", machine.name)));
            }
            writeln!(out, "{} stopped.", machine.name)?;
            return Ok(());
        }
        if let Some((_, asked)) = try_again.take_if(|(at, _)| Instant::now() >= *at)
            && (asked || !guest_channel::powers_off(machines, id, still))
            && still()
        {
            let _ = ctrl.powerdown();
        }
        if look_again.take_if(|at| Instant::now() >= *at).is_some()
            && guest_channel::is_behind_lock_screen(machines, id, still)
        {
            return Err(fail(format!("{RUNS_ON} {}", guest_channel::BEHIND_LOCK_SCREEN)));
        }
        std::thread::sleep(WAIT_POLL);
    }
    Err(fail(still_runs(machine)))
}

fn still_runs(machine: &Machine) -> String {
    format!(
        "Timed out waiting for {} to stop. It still runs: the guest may be finishing work or waiting for an answer on its screen. `guesthouse-vm stop {}` asks it again, `guesthouse-vm off {}` turns it off, and what is not saved in it is lost.",
        machine.name, machine.id, machine.id
    )
}

fn gone_within(pid: &process::Pid, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while process::is_running(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(WAIT_POLL);
    }
    true
}

/// Whether an agent starts the machine again within `limit`.
fn runs_again(run_dir: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if vmm::live_pid(run_dir).is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Clears up after a run that ended, or waits up to `limit` for the agent that is at it. False when
/// the machine runs again: then nothing here is the ended run's.
fn finish_stopped_cleanup(
    machines: &Path,
    id: &str,
    run_dir: &Path,
    pid_file: &Path,
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    let _held = loop {
        if let Some(held) = snapshots::lock_ended(machines, id) {
            break held;
        }
        if vmm::live_pid(run_dir).is_some() {
            return false;
        }
        // The agent deletes a throwaway copy as it clears up.
        if !machines.join(id).exists() || Instant::now() >= deadline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = fs::remove_file(pid_file);
    let host_pid_file = run_dir.join("host.pid");
    if process::read_file(&host_pid_file).is_none_or(|p| !process::is_running(&p)) {
        let _ = fs::remove_file(&host_pid_file);
    }
    throwaway::cleanup_after_stop(machines, id, run_dir, true);
    true
}

/// Deletes a stopped machine folder (requires `--yes`).
pub fn remove(machines: &Path, machine: &Machine, yes: bool, out: &mut dyn Write) -> Result<(), Problem> {
    refuse_unless_stopped(machines, machine).map_err(fail)?;
    if !yes {
        return Err(Problem::Usage(format!(
            "Pass --yes to remove `{}` (id: {}) permanently.",
            machine.name, machine.id
        )));
    }
    let folder = Path::new(&machine.folder);
    fs::remove_dir_all(folder).map_err(|e| fail(format!("Cannot remove {}: {e}", folder.display())))?;
    let run = store::run_folder(machines, &machine.id);
    if run.exists() {
        let _ = fs::remove_dir_all(&run);
    }
    writeln!(out, "Removed {}.", machine.name)?;
    Ok(())
}

pub fn list_snapshots(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let list = snapshots::list(machines, &machine.id).map_err(fail)?;
    if list.is_empty() {
        writeln!(out, "{} has no snapshots.", machine.name)?;
        return Ok(());
    }
    for snap in list {
        let size = snap
            .own_bytes
            .map(|b| format!("{:.1} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0)))
            .unwrap_or_else(|| "unknown size".to_owned());
        let how = match snap.running {
            Some(running) if running.flushed => ", taken while running",
            Some(_) => ", taken while running, not flushed by the guest",
            None => "",
        };
        writeln!(out, "{:<6} {}  (taken {}, {size}{how})", snap.id, snap.name, snap.taken)?;
        for left in &snap.left_out {
            writeln!(out, "       not kept: {} ({})", left.path, left_out_words(left.why))?;
        }
    }
    Ok(())
}

fn left_out_words(why: snapshots::LeftOutWhy) -> &'static str {
    match why {
        snapshots::LeftOutWhy::OtherVolume => "on another volume",
        snapshots::LeftOutWhy::Shared => "another machine has it too",
    }
}

pub fn take_snapshot(
    machines: &Path,
    machine: &Machine,
    name: &str,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let id = snapshots::take(machines, &machine.id, name, auto_snapshot::unix_now()).map_err(fail)?;
    writeln!(out, "Saved snapshot `{name}` (id: {id}) for {}.", machine.name)?;
    Ok(())
}

pub fn go_back(
    machines: &Path,
    machine: &Machine,
    snapshot: Option<&str>,
    yes: bool,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    if !yes {
        return Err(Problem::Usage("Pass --yes to confirm restoring this snapshot.".into()));
    }
    let all = snapshots::list(machines, &machine.id).map_err(fail)?;
    let target = match snapshot {
        Some(key) => resolve_snapshot(&all, key)?,
        None => auto_snapshot::latest(machines, &machine.id)
            .map_err(fail)?
            .ok_or_else(|| fail("No automatic snapshot found for this machine."))?,
    };
    snapshots::go_back(machines, &machine.id, target.id).map_err(fail)?;
    writeln!(out, "Restored {} to snapshot `{}` (id: {}).", machine.name, target.name, target.id)?;
    Ok(())
}

pub fn delete_snapshot(
    machines: &Path,
    machine: &Machine,
    key: &str,
    yes: bool,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    if !yes {
        return Err(Problem::Usage("Pass --yes to confirm deleting this snapshot.".into()));
    }
    let all = snapshots::list(machines, &machine.id).map_err(fail)?;
    let target = resolve_snapshot(&all, key)?;
    snapshots::delete(machines, &machine.id, target.id).map_err(fail)?;
    writeln!(out, "Deleted snapshot `{}` (id: {}) from {}.", target.name, target.id, machine.name)?;
    Ok(())
}

fn resolve_snapshot(all: &[snapshots::Shown], key: &str) -> Result<snapshots::Shown, Problem> {
    if let Ok(num) = key.parse::<u64>()
        && let Some(found) = all.iter().find(|s| s.id == num)
    {
        return Ok(found.clone());
    }
    all.iter()
        .find(|s| s.name.eq_ignore_ascii_case(key))
        .cloned()
        .ok_or_else(|| fail(format!("No snapshot matching `{key}`.")))
}

pub fn duplicate_machine(
    machines: &Path,
    machine: &Machine,
    name: Option<&str>,
    throwaway_copy: bool,
    delete_when_stopped: bool,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let default_name = format!("{} Copy", machine.name);
    let copy_name = name.unwrap_or(&default_name);
    let new_id = duplicate::duplicate(machines, &machine.id, copy_name, throwaway_copy).map_err(fail)?;
    if delete_when_stopped {
        let marker = machines.join(&new_id).join(throwaway::DELETE_WHEN_STOPPED);
        fs::write(&marker, b"").map_err(|e| fail(format!("Cannot mark delete-when-stopped: {e}")))?;
    }
    writeln!(out, "Created copy `{copy_name}` (id: {new_id}).")?;
    Ok(())
}

pub fn export_machine(
    machines: &Path,
    machine: &Machine,
    file: &str,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    carry::export(machines, &machine.id, Path::new(file)).map_err(fail)?;
    writeln!(out, "Exported {} to {file}.", machine.name)?;
    Ok(())
}

pub fn import_machine(
    machines: &Path,
    file: &str,
    name: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let fw_dir = crate::environment::development("GUESTHOUSE_FIRMWARE_DIR").map(PathBuf::from);
    let id = carry::import(machines, Path::new(file), name, fw_dir.as_deref()).map_err(fail)?;
    writeln!(out, "Imported machine (id: {id}).")?;
    Ok(())
}

pub fn idle_check(
    machines: &Path,
    machine: &Machine,
    minutes: Option<u64>,
    out: &mut dyn Write,
) -> Result<(), Problem> {
    let _ = minutes;
    let summary = idle::check_idle(machines, &machine.id, idle::DEFAULT_SAMPLE_WINDOW).map_err(fail)?;
    writeln!(out, "{}: {}", summary.state, summary.headline)?;
    for line in summary.lines {
        writeln!(out, "  {line}")?;
    }
    writeln!(out, "{}", summary.limits)?;
    Ok(())
}

pub fn lean_apply(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let status = lean::apply_now(machines, &machine.id).map_err(fail)?;
    writeln!(
        out,
        "Lean Windows {}: {}",
        if status.lean { "enabled" } else { "off" },
        status.outcome_text.as_deref().unwrap_or(&status.what_it_does)
    )?;
    Ok(())
}

pub fn scan_all(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let msg = scan_exclusions::set(machines, &machine.id, Vec::new()).map_err(fail)?;
    writeln!(out, "{msg}")?;
    Ok(())
}

pub fn usb_cmd(machines: &Path, action: &UsbAction, out: &mut dyn Write) -> Result<(), Problem> {
    match action {
        UsbAction::List { machine: None } => {
            let devs = usb::list_host_devices().map_err(fail)?;
            print_usb(&devs, out)?;
        }
        UsbAction::List { machine: Some(name) } => {
            let m = crate::cli::find_machine(machines, name)?;
            let devs = usb::list_for_machine(machines, &m.id).map_err(fail)?;
            print_usb(&devs, out)?;
        }
        UsbAction::Attach { machine, device_id } => {
            let m = crate::cli::find_machine(machines, machine)?;
            let devs = usb::list_for_machine(machines, &m.id).map_err(fail)?;
            let dev = devs
                .into_iter()
                .find(|d| d.id == *device_id)
                .ok_or_else(|| fail(format!("No host USB device with id `{device_id}`.")))?;
            usb::attach(machines, &m.id, dev.vendor_id, dev.product_id, &dev.id).map_err(fail)?;
            writeln!(out, "Attached {} ({}) to {}.", dev.name, dev.id, m.name)?;
        }
        UsbAction::Detach { machine, device_id } => {
            let m = crate::cli::find_machine(machines, machine)?;
            usb::detach(machines, &m.id, device_id).map_err(fail)?;
            writeln!(out, "Detached USB device {device_id} from {}.", m.name)?;
        }
    }
    Ok(())
}

fn print_usb(devs: &[usb::UsbDevice], out: &mut dyn Write) -> Result<(), Problem> {
    if devs.is_empty() {
        writeln!(out, "No host USB devices found.")?;
        return Ok(());
    }
    for d in devs {
        let attached = if d.attached { " [attached]" } else { "" };
        writeln!(out, "{:<26} {:04x}:{:04x}  {}{attached}", d.id, d.vendor_id, d.product_id, d.name)?;
    }
    Ok(())
}

pub(crate) fn status_state_label(machines: &Path, machine: &Machine) -> MachineState {
    let run_dir = store::run_folder(machines, &machine.id);
    let running = vmm::live_pid(&run_dir).is_some();
    let state = if running {
        match vmm::control_for_run_dir(&run_dir).is_running().ok().flatten() {
            Some(true) => "running",
            Some(false) => "paused",
            None => "unresponsive",
        }
    } else {
        "off"
    };
    MachineState { machine: machine.id.clone(), state: state.to_owned(), ..MachineState::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_stopped_cleanup_removes_pids_and_delete_when_stopped_throwaway_machine() {
        let root = std::env::temp_dir().join(format!("gh-ops-stop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        let machine_dir = machines.join("throwaway-vm");
        let run_dir = store::run_folder(&machines, "throwaway-vm");
        fs::create_dir_all(&machine_dir).unwrap();
        fs::create_dir_all(run_dir.join(throwaway::RUN_COPY_DIR)).unwrap();
        fs::write(machine_dir.join(throwaway::DELETE_WHEN_STOPPED), "").unwrap();
        let pid_file = run_dir.join(crate::agent::PID_FILE);
        let host_pid_file = run_dir.join("host.pid");
        fs::write(&pid_file, "999999\n").unwrap();
        fs::write(&host_pid_file, "999999\n").unwrap();

        let finish = |limit| finish_stopped_cleanup(&machines, "throwaway-vm", &run_dir, &pid_file, limit);

        // An agent clears up already: nothing here is ours then.
        let busy = fs::File::open(&machine_dir).unwrap();
        busy.try_lock().unwrap();
        assert!(finish(Duration::from_millis(100)));
        assert!(machine_dir.exists() && pid_file.exists() && host_pid_file.exists());

        // The machine runs again.
        let own = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&pid_file, &own).unwrap();
        assert!(!finish(Duration::from_secs(30)));
        assert!(machine_dir.exists() && pid_file.exists());
        fs::write(&pid_file, "999999\n").unwrap();

        // The agent is done while this waits for it.
        let done = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(busy);
        });
        assert!(finish(Duration::from_secs(30)));
        done.join().unwrap();

        assert!(!machine_dir.exists(), "delete-when-stopped folder should be removed");
        assert!(!run_dir.exists(), "run folder for deleted throwaway copy should be removed");
        let _ = fs::remove_dir_all(&root);
    }
}
