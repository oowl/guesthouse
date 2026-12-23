// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The Windows shared folder has one server for the lifetime of this QEMU.
//! Each guest connection reaches the socket by name, so replacing a server
//! needs neither a QEMU restart nor a new drive mapping.

use super::{PID_FILE, lock};
use crate::launch::{self, Launch, ShareWay, WEBDAV_SOCKET};
use crate::process::{self, Pid};
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PID: &str = "share.pid";
const LOG: &str = "share.out";
const READY: Duration = Duration::from_secs(5);

/// Held across QEMU spawn and by its watcher. Dropping this guard also
/// cancels a concurrent restart, before the next run can reuse the socket.
pub(super) struct Server {
    dir: PathBuf,
    current: Arc<Mutex<Option<Pid>>>,
}

fn clean(dir: &Path) {
    let _ = fs::remove_file(dir.join(PID));
    let _ = fs::remove_file(dir.join(WEBDAV_SOCKET));
}

/// The server recorded in `dir`.
pub(super) fn named(dir: &Path) -> Option<Pid> {
    process::read_file(&dir.join(PID))
}

/// The server survives an agent restart in its own process group. Its PID
/// and start time let the next agent stop it when the adopted QEMU exits.
/// With no agent left it ends with the VMM by itself.
pub(super) fn stop_leftover(dir: &Path) {
    if let Some(pid) = named(dir) {
        process::terminate(&pid);
        clean(dir);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(pid) = lock(&self.current).take() {
            process::terminate(&pid);
            // The next run may have a server of its own here by now.
            if named(&self.dir) == Some(pid) {
                clean(&self.dir);
            }
        }
    }
}

fn ready(child: &mut Child, dir: &Path) -> io::Result<Pid> {
    let pid = process::identify(child.id() as i32)
        .ok_or_else(|| io::Error::other("share server ended at startup"))?;
    process::write_file(&dir.join(PID), &pid)?;
    let deadline = Instant::now() + READY;
    let socket = dir.join(WEBDAV_SOCKET);
    while !fs::symlink_metadata(&socket).is_ok_and(|s| s.file_type().is_socket()) {
        if child.try_wait()?.is_some() {
            return Err(io::Error::other("share server exited before opening its socket"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("timed out waiting for the share socket"));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(pid)
}

fn spawn(command: &mut Command, dir: &Path) -> io::Result<(Child, Pid)> {
    clean(dir);
    let mut child = command.spawn()?;
    match ready(&mut child, dir) {
        Ok(pid) => Ok((child, pid)),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            clean(dir);
            Err(error)
        }
    }
}

pub(super) fn start(launch: &Launch) -> Result<Option<Server>, String> {
    let Some(share) = &launch.shared_folder else { return Ok(None) };
    let ShareWay::WebDav { program, key, socket: true, folders, .. } = &share.way else { return Ok(None) };
    let dir = launch.run_dir.clone();
    let log = crate::agent_log::output(&dir.join(LOG), false)
        .map_err(|error| format!("cannot write {LOG}: {error}"))?;
    let mut command = crate::environment::Child::Tool.command(program);
    command
        .args(["--socket", WEBDAV_SOCKET, "--vmm-pid-file", PID_FILE])
        .envs(launch::share_env(share, key, &dir))
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0);
    if !folders.is_empty() {
        // An older helper must fail closed instead of exporting the first folder writable.
        command
            .env_remove("SHARE")
            .env("SHARE_MAC_FOLDERS", serde_json::to_string(folders).map_err(|e| e.to_string())?);
    } else {
        command.env_remove("SHARE_MAC_FOLDERS");
    }
    let (mut child, pid) = spawn(&mut command, &dir).map_err(|e| {
        if !folders.is_empty() {
            return format!("Cannot open Mac Folders: {e}. Check Guesthouse in System Settings → Privacy & Security → Files and Folders, or deselect the folder. See {LOG}.");
        }
        format!("Cannot start the shared folder server: {e}. See {LOG}.")
    })?;
    let current = Arc::new(Mutex::new(Some(pid)));
    let server = Server { dir: dir.clone(), current: Arc::clone(&current) };
    thread::spawn(move || {
        let mut restarts = Vec::new();
        while let Ok(status) = child.wait() {
            let mut active = lock(&current);
            if active.take().is_none() {
                return;
            }
            clean(&dir);
            let now = Instant::now();
            restarts.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
            if restarts.len() == 3 {
                eprintln!("guesthouse-agent: share server exited repeatedly ({status}), giving up");
                return;
            }
            restarts.push(now);
            match spawn(&mut command, &dir) {
                Ok((next, pid)) => {
                    child = next;
                    *active = Some(pid);
                }
                Err(error) => {
                    eprintln!("guesthouse-agent: cannot restart share server: {error}");
                    return;
                }
            }
        }
    });
    Ok(Some(server))
}
