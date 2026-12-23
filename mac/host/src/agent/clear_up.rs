// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Clearing up after a run whose VMM is gone.
//!
//! The next run uses the same run folder and may be another process's to start (`guesthouse-vm`
//! beside the app's agent). So this holds the machine's folder lock, which a start waits for. If a
//! start was faster the folder is that run's already: then only the processes this run is known to
//! have are ended, and no file is touched.

use super::{Agent, PID_FILE, kosm_helpers, lock, webdav};
use crate::state::{Ending, Event, Stage, Status};
use crate::{guest_files, input_ring, launch, snapshots, store, throwaway};
use std::fs;
use std::path::Path;

impl Agent {
    /// Clears up after `run` and says how it ended. What a throwaway machine wrote goes with the
    /// run, but a guest that restarts still needs it.
    pub(super) fn run_ended(
        &self,
        id: &str,
        run: u64,
        run_dir: &Path,
        ending: Ending,
        end_own: impl FnOnce(),
    ) {
        let going = lock(&self.shared.slots)
            .get(id)
            .is_some_and(|slot| matches!(slot.status(), Status::ShuttingDown { .. }));
        let goes_on = ending.restarts && !going;
        self.clear_up(id, run, run_dir, goes_on, end_own);
        let status = self.apply(id, Some(run), Event::Exited(ending));
        if goes_on && matches!(status, Status::Stopped | Status::Failed { .. }) {
            self.clear_throwaway(id);
        }
    }

    /// Clears what a throwaway machine kept for a start after a restart that did not come.
    pub(super) fn clear_throwaway(&self, id: &str) {
        let machines = &self.shared.config.machines;
        if let Some(_held) = snapshots::wait_ended(machines, id) {
            let run_dir = store::run_folder(machines, id);
            throwaway::cleanup_after_stop(machines, id, &run_dir, self.may_go_unstarted(id));
        }
    }

    /// Whether a machine with the mark to delete itself goes though it did not come up. Not one whose
    /// Throwaway is off: an older version left the mark there, and it may hold work.
    fn may_go_unstarted(&self, id: &str) -> bool {
        !store::find(&self.shared.config.machines, id).is_ok_and(|machine| !machine.throwaway)
    }

    /// Whether the VMM of `run` ended before the machine was up. Also said of a run whose slot a newer
    /// start has by now, as it cannot be told any more.
    fn never_up(&self, id: &str, run: u64) -> bool {
        lock(&self.shared.slots).get(id).is_some_and(|slot| {
            slot.run != run
                || matches!(slot.status(), Status::Starting | Status::Failed { stage: Stage::Start, .. })
        })
    }

    /// Ends what `run` of machine `id` still has and clears its run folder, but for a throwaway's
    /// copies when it `goes_on`. `end_own` ends the processes no slot keeps. The lock is let go on
    /// return, so the machine can start again.
    pub(super) fn clear_up(&self, id: &str, run: u64, run_dir: &Path, goes_on: bool, end_own: impl FnOnce()) {
        let machines = &self.shared.config.machines;
        // With the lock first: a helper takes its socket along as it ends, and it must not be the one
        // of a start that comes in between.
        let held = snapshots::wait_ended(machines, id);
        end_own();
        let Some(_held) = held else {
            self.end_tracked(id, run, run_dir);
            return;
        };
        for file in [
            PID_FILE,
            launch::INPUT_RING_FILE,
            launch::INPUT_WAKE_FILE,
            input_ring::KOSM_BUS_INPUT_SHM_FILE,
            input_ring::KOSM_BUS_INPUT_WAKE_FILE,
            guest_files::KOSM_STREAM_SHM_FILE,
            guest_files::KOSM_STREAM_WAKE_FILE,
            guest_files::KOSM_DROP_SPACE_WAKE_FILE,
        ] {
            let _ = fs::remove_file(run_dir.join(file));
        }
        self.share_stop(id);
        self.stop_vdec(id, run_dir);
        kosm_helpers::stop_leftovers(run_dir);
        webdav::stop_leftover(run_dir);
        self.stop_host(id);
        self.stop_tpm(run_dir);
        if !goes_on {
            let goes = !self.never_up(id, run) || self.may_go_unstarted(id);
            throwaway::cleanup_after_stop(machines, id, run_dir, goes);
        }
    }

    /// Ends the processes the slot has of `run`, unless a newer run has the slot.
    fn end_tracked(&self, id: &str, run: u64, run_dir: &Path) {
        if lock(&self.shared.slots).get(id).is_some_and(|slot| slot.run == run) {
            self.share_stop(id);
            self.end_vdec(id, run_dir);
            self.stop_host(id);
        }
    }
}
