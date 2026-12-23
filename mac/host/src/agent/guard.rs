// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The graphics process: the graphics device runs in `guesthouse-pvg-host`, a process of its own,
//! and QEMU forwards to it. The agent starts it first, waits for its socket, then starts QEMU;
//! the two live and die together.
//!
//! - pvg-host leaves by itself when QEMU goes. The agent gives it `HOST_EXIT_WAIT` and then
//!   ends it, so a graphics process is never left behind a machine that is off.
//! - If pvg-host dies first and left a keeper (pvg-host's `keep` holds QEMU's connection in a
//!   child of its own, at `host.keep`), another
//!   pvg-host is started with `--resume` in its place and the machine runs on: QEMU notices
//!   nothing, and the guest's kernel driver takes the new process up. At most `RESTARTS_MOST`
//!   times in `RESTART_WINDOW`.
//! - Otherwise, if pvg-host dies first, the machine is failed with its last output line and QEMU
//!   is stopped, since a guest with no graphics device is of no use to anyone.
//! - It is tracked by pid and start time in `host.pid` in the run folder, like QEMU and rmhost,
//!   and found again by a new agent. Its output is `host.out`, as run.sh keeps it.

use super::{Agent, diagnostics, lock};
use crate::launch::{self, Launch};
use crate::process::{self, Pid};
use crate::state::{Ending, Event, Status};
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

const HOST_PID_FILE: &str = "host.pid";
const HOST_LOG: &str = "host.out";
/// What the graphics process was started with, a line each, the program first: for the start of
/// another in its place, also by an agent that found the machine running.
const HOST_ARGS_FILE: &str = "host.args";
/// pvg-host's keeper has its socket beside the one QEMU connects to (pvg-host's `keep::EXTENSION`).
const KEEPER_EXTENSION: &str = "keep";
/// A graphics process that keeps ending is not started for ever.
const RESTARTS_MOST: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// How long the graphics process has to open its socket (run.sh waits five seconds).
const SOCKET_WAIT: Duration = Duration::from_secs(5);
/// How long it has to go after QEMU, and then how long after being asked to.
const HOST_EXIT_WAIT: Duration = Duration::from_secs(3);
const HOST_TERM_WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);

impl Agent {
    /// Locates and checks the graphics process (`guesthouse-pvg-host`).
    pub(super) fn find_graphics_host(&self, pvg_host: Option<&str>) -> Result<PathBuf, String> {
        let host = match pvg_host.filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => self
                .shared
                .config
                .pvg_host
                .clone()
                .ok_or("There is no graphics process (guesthouse-pvg-host) to start the machine with.")?,
        };
        if !host.is_file() {
            return Err(format!("The graphics process is not at {}", host.display()));
        }
        Ok(host)
    }

    /// Verifies Kosmodrom support for native `guesthouse-vmm` and locates `kosmfb.rom` beside
    /// any of `search_bins` or `firmware_dir`.
    pub(super) fn settle_kosm_for(
        &self,
        launch: &mut Launch,
        vmm_knows_kosm_only: bool,
        search_bins: &[&Path],
        host: &Path,
    ) -> Result<(), String> {
        if let Some(why) = launch::kosm_cannot_start(vmm_knows_kosm_only, host) {
            return Err(format!("Kosmodrom's graphics device cannot start: {why}."));
        }
        if launch.kosm_rom.is_none() {
            let mut dirs = Vec::new();
            for bin in search_bins {
                dirs.extend(crate::install::steps::firmware_dirs_of(bin));
            }
            dirs.extend(self.shared.config.install.firmware_dir.clone());
            launch.kosm_rom =
                dirs.iter().map(|dir| dir.join(launch::KOSM_ROM_FILE)).find(|rom| rom.is_file());
        }
        Ok(())
    }

    /// Starts the graphics process and waits for its socket. If it ends first, the start
    /// fails with the last line it printed.
    pub(super) fn start_host(&self, id: &str, run: u64, launch: &Launch, host: &Path) -> Result<(), String> {
        let run_dir = &launch.run_dir;
        for stale in [
            &launch.host_socket,
            &launch.host_control,
            &run_dir.join(HOST_PID_FILE),
            &run_dir.join(HOST_LOG),
            &run_dir.join(HOST_ARGS_FILE),
        ] {
            let _ = fs::remove_file(stale);
        }
        let log = crate::agent_log::output(&run_dir.join(HOST_LOG), false)
            .map_err(|e| format!("cannot write {HOST_LOG}: {e}"))?;
        let mut child = crate::environment::Child::Graphics
            .command(host)
            .args(launch::host_args(launch))
            .current_dir(run_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            // Its own process group, so a signal meant for the agent does not reach it.
            .process_group(0)
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", host.display()))?;
        let pid = process::identify(child.id() as i32)
            .unwrap_or(Pid { pid: child.id() as i32, started: "0.000000".into() });
        let _ = process::write_file(&run_dir.join(HOST_PID_FILE), &pid);
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid);
        }
        let deadline = Instant::now() + SOCKET_WAIT;
        loop {
            if is_socket(&launch.host_socket) {
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
                self.forget_host(id);
                let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
                return Err(format!("The graphics process stopped before it was ready: {line}"));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
                self.forget_host(id);
                return Err("The graphics process did not open its socket in time.".into());
            }
            thread::sleep(POLL);
        }
        let mut started = vec![host.display().to_string()];
        started.extend(launch::host_args(launch));
        let _ = fs::write(run_dir.join(HOST_ARGS_FILE), started.join("\n"));
        // From here its end is news: watched for as long as the machine runs.
        let agent = self.clone();
        let (watch_id, watch_dir) = (id.to_string(), run_dir.clone());
        thread::spawn(move || {
            let _ = child.wait();
            agent.host_ended(&watch_id, run, &watch_dir);
        });
        Ok(())
    }

    fn forget_host(&self, id: &str) {
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = None;
        }
    }

    /// The graphics process ended. If QEMU is still there it ended first, which fails the
    /// machine, with the process's last words, and stops QEMU. If QEMU is gone it was only
    /// following it.
    fn host_ended(&self, id: &str, run: u64, run_dir: &Path) {
        let (qemu, host) = {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == run) else {
                return;
            };
            // None: QEMU is not started yet, and the start in progress is the one to say so.
            (slot.pid.clone(), slot.host.take())
        };
        if let Some(host) = host {
            process::remove_file_of(&run_dir.join(HOST_PID_FILE), &host);
        }
        let Some(qemu) = qemu.filter(process::is_running) else {
            return;
        };
        if self.restart_host(id, run, run_dir) {
            return;
        }
        let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
        eprintln!("guesthouse-agent: {id}: the graphics process ended first: {line}");
        // Told with the failure that follows.
        self.note_graphics(id, run, false, |news| {
            news.lost = true;
            news.said = Some(line.clone());
        });
        let mut ending = Ending::new(false, format!("The graphics process ended: {line}"));
        ending.log = Some(run_dir.join(HOST_LOG));
        let status = self.apply(id, Some(run), Event::Exited(ending));
        if matches!(status, Status::Failed { .. }) {
            process::terminate(&qemu);
        }
    }

    /// Starts a graphics process in the place of one that ended while its machine runs, if that
    /// one left a keeper with QEMU's connection. `false` if there is none to start, or too many
    /// have ended: the machine then fails as it always did.
    fn restart_host(&self, id: &str, run: u64, run_dir: &Path) -> bool {
        let Ok(started) = fs::read_to_string(run_dir.join(HOST_ARGS_FILE)) else {
            return false;
        };
        let mut words = started.lines().map(str::to_owned);
        // A signed agent runs its bundle's own, whatever a file names.
        let named = words.next().map(PathBuf::from);
        let own = if self.shared.config.signed { self.shared.config.pvg_host.clone() } else { named };
        let Some(host) = own else { return false };
        let args: Vec<String> = words.collect();
        let socket = args.iter().position(|arg| arg == "--socket").and_then(|at| args.get(at + 1));
        let Some(keeper) = socket.map(|socket| Path::new(socket).with_extension(KEEPER_EXTENSION)) else {
            return false;
        };
        if !is_socket(&keeper) {
            return false;
        }
        {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == run) else {
                return false;
            };
            let now = Instant::now();
            slot.host_restarts.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
            if slot.host_restarts.len() >= RESTARTS_MOST {
                eprintln!(
                    "guesthouse-agent: {id}: the graphics process ended {} times in {} s: not started again",
                    RESTARTS_MOST + 1,
                    RESTART_WINDOW.as_secs()
                );
                return false;
            }
            slot.host_restarts.push(now);
        }
        let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
        let spawned = crate::agent_log::output(&run_dir.join(HOST_LOG), true).and_then(|log| {
            crate::environment::Child::Graphics
                .command(&host)
                .args(&args)
                .arg("--resume")
                .arg(&keeper)
                .current_dir(run_dir)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .process_group(0)
                .spawn()
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                eprintln!("guesthouse-agent: {id}: cannot start the graphics process again: {error}");
                return false;
            }
        };
        let pid = process::identify(child.id() as i32)
            .unwrap_or(Pid { pid: child.id() as i32, started: "0.000000".into() });
        let _ = process::write_file(&run_dir.join(HOST_PID_FILE), &pid);
        eprintln!(
            "guesthouse-agent: {id}: the graphics process ended while the machine runs ({line}): another takes its place, pid {}",
            pid.pid
        );
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid);
        }
        self.note_graphics(id, run, true, |news| {
            news.restarts += 1;
            news.said = Some(line);
        });
        let agent = self.clone();
        let (watch_id, watch_dir) = (id.to_string(), run_dir.to_path_buf());
        thread::spawn(move || {
            let _ = child.wait();
            agent.host_ended(&watch_id, run, &watch_dir);
        });
        true
    }

    /// Ends the graphics process of a machine that has stopped: it leaves by itself when QEMU
    /// does, so it is given a moment, then asked, then killed.
    pub(super) fn stop_host(&self, id: &str) {
        let pid = lock(&self.shared.slots).get_mut(id).and_then(|slot| slot.host.take());
        let Some(pid) = pid else { return };
        end(&pid);
        process::remove_file_of(&self.run_dir_of(id).join(HOST_PID_FILE), &pid);
    }

    fn run_dir_of(&self, id: &str) -> PathBuf {
        crate::store::run_folder(&self.shared.config.machines, id)
    }

    /// A graphics process whose QEMU is gone, found at start-up.
    pub(super) fn end_leftover_host(&self, id: &str, run_dir: &Path) {
        let file = run_dir.join(HOST_PID_FILE);
        if let Some(pid) = process::read_file(&file)
            && process::is_running(&pid)
        {
            eprintln!("guesthouse-agent: {id}: ending a graphics process left without its QEMU");
            end(&pid);
        }
        let _ = fs::remove_file(file);
    }

    /// Finds the graphics process of a machine found running again, and watches it.
    pub(super) fn adopt_host(&self, id: &str, run: u64, run_dir: &Path) {
        let Some(pid) = process::read_file(&run_dir.join(HOST_PID_FILE)) else {
            return;
        };
        if !process::is_running(&pid) {
            let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
            return;
        }
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid.clone());
        }
        eprintln!("guesthouse-agent: {id}: found the graphics process again, pid {}", pid.pid);
        let agent = self.clone();
        let (id, dir) = (id.to_string(), run_dir.to_path_buf());
        thread::spawn(move || {
            process::wait_for_exit(&pid);
            agent.host_ended(&id, run, &dir);
        });
    }
}

/// The program of the graphics process started in `run_dir`, if it is still there.
pub(super) fn started_program(run_dir: &Path) -> Option<String> {
    let started = fs::read_to_string(run_dir.join(HOST_ARGS_FILE)).ok()?;
    started.lines().next().filter(|program| Path::new(program).is_file()).map(str::to_owned)
}

/// Gives a process that should be leaving a moment, then asks, then kills.
fn end(pid: &Pid) {
    wait_gone(pid, HOST_EXIT_WAIT);
    if process::is_running(pid) {
        process::terminate(pid);
        wait_gone(pid, HOST_TERM_WAIT);
    }
    if process::is_running(pid) {
        // SAFETY: kill has no memory effects; the pid was checked just above.
        unsafe { libc::kill(pid.pid, libc::SIGKILL) };
    }
}

fn wait_gone(pid: &Pid, limit: Duration) {
    let deadline = Instant::now() + limit;
    while process::is_running(pid) && Instant::now() < deadline {
        thread::sleep(POLL);
    }
}

fn is_socket(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

/// The last line of a file that is not blank, cut to a reasonable length.
fn last_line(path: &Path) -> Option<String> {
    diagnostics::last(path, 0, None, "")
}
