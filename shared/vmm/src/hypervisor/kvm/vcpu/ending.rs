// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The end of the machine as [`KvmVmCoordinator`] sees it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::KvmVmCoordinator;
use crate::error::VmmError;
use crate::psci::ExitReason;
use crate::storage::last_saves::LastSaves;

impl KvmVmCoordinator {
    /// From the end on, whoever asks for it, `saves` has its time limit. One of the vCPUs may be waiting for a
    /// disk that never answers, and nobody would end the machine otherwise.
    pub(crate) fn limit_the_end(&self, saves: Arc<LastSaves>) {
        let _ = self.last_saves.set(saves);
    }

    /// Record the first shutdown [`ExitReason`], wake all parked/halted vCPUs, and kick active
    /// threads out of `KVM_RUN`.
    pub fn request_shutdown(&self, reason: ExitReason) {
        if let Some(saves) = self.last_saves.get() {
            saves.end_is_asked();
        }
        {
            let mut guard = self.exit_reason.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(reason);
            }
        }
        self.shutting_down.store(true, Ordering::Release);
        // A manager can be torn down while the caller still owns its unreleased start guard.
        self.start_gate.abort(VmmError::hypervisor("KVM vCPU shutdown during startup"));
        {
            let mut st = self.pause.lock().unwrap_or_else(|e| e.into_inner());
            st.paused = false;
            st.peer_quiesced = false;
            st.quiesce_caller = None;
            st.reset = None;
            self.pause_requested.store(false, Ordering::Release);
            self.resume_cvar.notify_all();
            self.parked_cvar.notify_all();
            self.sample_cvar.notify_all();
        }
        self.kick_all_vcpus();
    }

    /// Latched VM exit reason, if shutdown has been triggered.
    pub fn exit_reason(&self) -> Option<ExitReason> {
        self.exit_reason.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypervisor::VmClock;

    struct Clock;

    impl VmClock for Clock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            Ok(0)
        }
        fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
            Ok(())
        }
        fn clock_offset(&self) -> u64 {
            0
        }
    }

    #[test]
    fn a_guest_that_powers_off_starts_the_time_limit_for_the_last_saves() {
        let coord = KvmVmCoordinator::new(1, Arc::new(Clock));
        let saves = LastSaves::nothing();
        coord.limit_the_end(Arc::clone(&saves));
        assert!(!saves.is_asked());
        coord.request_shutdown(ExitReason::PowerOff);
        assert!(saves.is_asked());
    }
}
