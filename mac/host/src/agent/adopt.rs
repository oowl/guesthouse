// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Adopting and watching machines whose QEMU process outlived a previous agent.

use super::{Agent, PID_FILE, ending, id_of, kosm_helpers, lock, pause, webdav};
use crate::process::{self, Pid};
use crate::snapshots;
use crate::state::Status;
use std::fs;
use std::path::Path;
use std::thread;

impl Agent {
    /// Finds machines whose VMM process (`QEMU` or `guesthouse-vmm`) outlived the last agent:
    /// `machine.pid` and start time agree, or a standalone `vmm.pid` + responsive `vmm.sock` is live.
    pub(super) fn adopt_running(&self) {
        let Some(run_root) = self.shared.config.machines.parent().map(|dir| dir.join("Run")) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&run_root) else {
            return;
        };
        for entry in entries.flatten() {
            let run_dir = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id = id_of(&run_dir);
            let Some(pid) = crate::vmm::live_pid(&run_dir) else {
                // Without the lock it is being started or cleared up, and none of it is left over.
                if let Some(_held) = snapshots::lock_ended(&self.shared.config.machines, &id) {
                    let _ = fs::remove_file(run_dir.join(PID_FILE));
                    // A graphics process left without its VMM is of no use to anyone.
                    self.end_leftover_host(&id, &run_dir);
                    self.end_leftover_vdec(&id, &run_dir);
                    self.stop_tpm(&run_dir);
                    kosm_helpers::stop_leftovers(&run_dir);
                    webdav::stop_leftover(&run_dir);
                }
                continue;
            };
            eprintln!("guesthouse-agent: {id}: found running again, pid {}", pid.pid);
            let found = ending::Found::now(&run_dir);
            // Read now: once the VMM is gone, these files may name the next run's.
            let mut helpers = kosm_helpers::named(&run_dir);
            helpers.extend(webdav::named(&run_dir));
            let status = pause::found(&id, &crate::vmm::control_socket_for_run_dir(&run_dir));
            let (run, ticket) = {
                let mut slots = lock(&self.shared.slots);
                let slot = slots.entry(id.clone()).or_default();
                slot.run += 1;
                slot.status = Some(status.clone().unwrap_or(Status::Unresponsive));
                slot.pid = Some(pid.clone());
                // An agent that is not signed may know a graphics process from requests only, and
                // none names one when the guest restarts: it goes on with the one the machine has.
                let host = super::guard::started_program(&run_dir);
                slot.started.pvg_host = crate::tools::requested(self.shared.config.signed, host);
                (slot.run, slot.ticket)
            };
            if status.is_none() {
                self.recheck_adopted(&id, run, ticket);
            }
            self.adopt_host(&id, run, &run_dir);
            self.adopt_vdec(&id, &run_dir);
            self.adopt_share(&id, &run_dir);
            // A machine found running with sharing allowed and no rmhost is shared now.
            if self.share_state(&id).is_none() && self.shared.config.rmhost.is_some() {
                let agent = self.clone();
                let id = id.clone();
                thread::spawn(move || agent.share_when_ready(&id));
            }
            let agent = self.clone();
            thread::spawn(move || agent.watch_found(&id, run, &pid, &run_dir, &found, &helpers));
        }
    }

    /// Watches a QEMU that is not our child, by looking for it. The exit status of a process
    /// that is not our child is not ours to know; how it ended is judged from what it left
    /// (`ending::Found`), and said as not known when nothing tells.
    fn watch_found(
        &self,
        id: &str,
        run: u64,
        pid: &Pid,
        run_dir: &Path,
        found: &ending::Found,
        helpers: &[Pid],
    ) {
        process::wait_for_exit(pid);
        let mut ending = found.ending(run_dir);
        let end_helpers = || {
            for helper in helpers {
                process::terminate(helper);
            }
        };
        if ending.restarts && self.shared.for_one_start {
            // The app's agent starts it again, with a throwaway's disk as it is.
            self.clear_up(id, run, run_dir, true, end_helpers);
            ending.restarts = false;
            self.apply(id, Some(run), crate::state::Event::Exited(ending));
            return;
        }
        self.run_ended(id, run, run_dir, ending, end_helpers);
    }
}
