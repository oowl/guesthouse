// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Manages the per-VM `guesthouse-vdec` VideoToolbox decode helper for Windows and Linux guests,
//! a helper record (`helper`). It connects to QEMU's socket by itself and tries again while it
//! waits, and forwards zero-copy decoded `IOSurface`s to `guesthouse-pvg-host` over the VM-scoped
//! Mach service `guesthouse.<id>.vdec`. When it ends while its machine runs another takes its
//! place, at most `RESTARTS_MOST` in `RESTART_WINDOW`. Past that video decode is off until the
//! machine starts again; the machine runs on either way.

use super::helper::{Ends, Failed, Grace, Helper, Tracked};
use super::{Agent, PID_FILE, Slot};
use crate::launch::{self, Launch};
use crate::process;
use crate::tools::{self, Places, Tool};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(super) const VDEC_PID_FILE: &str = "vdec.pid";
pub(super) const VDEC_LOG_FILE: &str = "vdec.out";
pub(super) const VDEC_SOCKET_FILE: &str = "vdec.sock";
/// A decoder that keeps ending is not started for ever: as many as the graphics process gets.
const RESTARTS_MOST: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

pub(super) fn should_spawn(kind: &str) -> bool {
    kind == launch::WINDOWS || kind == launch::LINUX
}

pub(super) fn vdec_service_name(id: &str) -> String {
    format!("guesthouse.{id}.vdec")
}

fn resolve_vdec(configured: Option<&Path>, signed: bool) -> Option<PathBuf> {
    if let Some(path) = configured.filter(|path| path.is_file()) {
        return Some(path.to_path_buf());
    }
    tools::locate(Tool::Vdec, &Places::on_this_mac(Tool::Vdec, None, None, signed))
        .ok()
        .map(|found| found.path)
}

fn tracked(slot: &mut Slot) -> &mut Tracked {
    &mut slot.vdec
}

impl Agent {
    /// The decoder of machine `id` with run folder `run_dir`.
    fn decoder(&self, id: &str, run_dir: &Path) -> Helper {
        let (configured, signed) = (self.shared.config.vdec.clone(), self.shared.config.signed);
        let mut args = vec![
            "--socket".into(),
            run_dir.join(VDEC_SOCKET_FILE).into(),
            "--vdec-service".into(),
            vdec_service_name(id).into(),
        ];
        // It ends with the machine by itself, as there may be no agent left to stop it.
        if let Some(vmm) = process::read_file(&run_dir.join(PID_FILE)) {
            args.push(format!("--vmm-pid={}", vmm.pid).into());
        }
        Helper {
            name: "guesthouse-vdec",
            machine: id.to_owned(),
            run_dir: run_dir.to_path_buf(),
            program: Arc::new(move || resolve_vdec(configured.as_deref(), signed)),
            args,
            log: VDEC_LOG_FILE,
            pid_file: VDEC_PID_FILE,
            // QEMU listens; the decoder connects.
            socket: None,
            leaves: vec![run_dir.join(VDEC_SOCKET_FILE)],
            in_run_dir: true,
            own_group: true,
            // It ends at SIGTERM wherever it waits; one that does not (stopped, or held in the
            // system's decoder) is not left behind for the next start of the machine.
            grace: Grace { leave: Duration::ZERO, kill_after: Some(Duration::from_secs(2)) },
            ends: Ends::Replaced { most: RESTARTS_MOST, window: RESTART_WINDOW },
            slot: Some(tracked),
        }
    }

    /// Starts `guesthouse-vdec` for Windows and Linux machines when the helper binary is available.
    pub(super) fn start_vdec(&self, id: &str, launch: &Launch) {
        if !should_spawn(&launch.kind) {
            return;
        }
        match self.start_helper(&self.decoder(id, &launch.run_dir)) {
            Ok(_) | Err(Failed::Ended(..) | Failed::NoSocket) => {}
            Err(Failed::NotFound) => {
                eprintln!("guesthouse-agent: {id}: guesthouse-vdec not found; skipping video decode helper");
            }
            Err(Failed::Log(path, error)) => {
                eprintln!("guesthouse-agent: {id}: cannot write {}: {error}", path.display());
            }
            Err(Failed::Spawn(path, error)) => {
                eprintln!("guesthouse-agent: {id}: cannot start {}: {error}", path.display());
            }
        }
    }

    /// Stops any `guesthouse-vdec` helper tracked for `id` or recorded in `run_dir`.
    pub(super) fn stop_vdec(&self, id: &str, run_dir: &Path) {
        self.stop_helper(&self.decoder(id, run_dir));
    }

    /// Ends the `guesthouse-vdec` helper tracked for `id`, and leaves the run folder as it is.
    pub(super) fn end_vdec(&self, id: &str, run_dir: &Path) {
        self.end_held(&self.decoder(id, run_dir));
    }

    /// Re-attaches to a `guesthouse-vdec` helper of a running machine after an agent restart,
    /// and watches it as one the agent started.
    pub(super) fn adopt_vdec(&self, id: &str, run_dir: &Path) {
        self.adopt_helper(&self.decoder(id, run_dir));
    }

    /// Cleans up a `guesthouse-vdec` process left behind without its QEMU.
    pub(super) fn end_leftover_vdec(&self, id: &str, run_dir: &Path) {
        self.end_leftover_helper(&self.decoder(id, run_dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn vdec_spawns_for_windows_and_linux_guests() {
        assert!(should_spawn(launch::WINDOWS));
        assert!(should_spawn(launch::LINUX));
        assert!(!should_spawn(""));
        assert!(!should_spawn("other"));
        assert_eq!(vdec_service_name("fedora"), "guesthouse.fedora.vdec");
    }

    #[test]
    fn resolve_vdec_uses_configured_file_when_present() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("gh-vdec-test-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("guesthouse-vdec");
        fs::write(&bin, b"").unwrap();
        assert_eq!(resolve_vdec(Some(&bin), false), Some(bin.clone()));
        assert_eq!(resolve_vdec(Some(&bin), true), Some(bin));
        let _ = fs::remove_dir_all(&dir);
    }
}
