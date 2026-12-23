// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Cross-vCPU pause/resume barrier, unified `vtimer_offset`, and lock-free telemetry sampling.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{host_counter_ticks, mach_ticks_to_ns};
use crate::error::VmmError;
use crate::hypervisor::VmClock;
use crate::psci::PsciCoordinator;
use crate::traits::{AccelStats, VcpuAccelStats, VcpuExitCounts, VmStatus};

/// Default bounded deadline for [`VmSyncState::stop`] before returning an error if a vCPU is
/// wedged inside a slow/blocking handler.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_REKICK_INTERVAL: Duration = Duration::from_millis(50);

struct PauseState {
    paused: bool,
    paused_at_ticks: u64,
    parked: Vec<bool>,
    exited: Vec<bool>,
}

/// Per-vCPU lock-free telemetry atomics updated on the owning vCPU thread.
pub struct VcpuTelemetry {
    pub exec_time_ticks: AtomicU64,
    pub wfi_time_ticks: AtomicU64,
    pub thread_cpu_ns: AtomicU64,
    pub tso_enabled: AtomicBool,
    pub cntv_ctl_el0: AtomicU32,
    pub cntp_ctl_el0: AtomicU32,
    pub mmio_isv1: AtomicU64,
    pub mmio_isv0: AtomicU64,
    pub sysreg: AtomicU64,
    pub sysreg_unknown: AtomicU64,
    pub wfi: AtomicU64,
    pub wfe: AtomicU64,
    pub hvc: AtomicU64,
    pub smc: AtomicU64,
    pub vtimer: AtomicU64,
    pub canceled: AtomicU64,
    pub last_unknown_sysreg: AtomicU32,
    sampled_gen: AtomicU64,
}

impl Default for VcpuTelemetry {
    fn default() -> Self {
        Self {
            exec_time_ticks: AtomicU64::new(0),
            wfi_time_ticks: AtomicU64::new(0),
            thread_cpu_ns: AtomicU64::new(0),
            tso_enabled: AtomicBool::new(false),
            cntv_ctl_el0: AtomicU32::new(0),
            cntp_ctl_el0: AtomicU32::new(0),
            mmio_isv1: AtomicU64::new(0),
            mmio_isv0: AtomicU64::new(0),
            sysreg: AtomicU64::new(0),
            sysreg_unknown: AtomicU64::new(0),
            wfi: AtomicU64::new(0),
            wfe: AtomicU64::new(0),
            hvc: AtomicU64::new(0),
            smc: AtomicU64::new(0),
            vtimer: AtomicU64::new(0),
            canceled: AtomicU64::new(0),
            last_unknown_sysreg: AtomicU32::new(0),
            sampled_gen: AtomicU64::new(0),
        }
    }
}

impl VcpuTelemetry {
    /// Store a snapshot of thread-local exit counters with relaxed ordering.
    pub fn store_exit_counts(&self, exits: &VcpuExitCounts) {
        self.mmio_isv1.store(exits.mmio_isv1, Ordering::Relaxed);
        self.mmio_isv0.store(exits.mmio_isv0, Ordering::Relaxed);
        self.sysreg.store(exits.sysreg, Ordering::Relaxed);
        self.sysreg_unknown.store(exits.sysreg_unknown, Ordering::Relaxed);
        self.wfi.store(exits.wfi, Ordering::Relaxed);
        self.wfe.store(exits.wfe, Ordering::Relaxed);
        self.hvc.store(exits.hvc, Ordering::Relaxed);
        self.smc.store(exits.smc, Ordering::Relaxed);
        self.vtimer.store(exits.vtimer, Ordering::Relaxed);
        self.canceled.store(exits.canceled, Ordering::Relaxed);
        self.last_unknown_sysreg.store(exits.last_unknown_sysreg, Ordering::Relaxed);
    }

    /// Read the most recently flushed exit counters.
    pub fn load_exit_counts(&self) -> VcpuExitCounts {
        VcpuExitCounts {
            mmio_isv1: self.mmio_isv1.load(Ordering::Relaxed),
            mmio_isv0: self.mmio_isv0.load(Ordering::Relaxed),
            sysreg: self.sysreg.load(Ordering::Relaxed),
            sysreg_unknown: self.sysreg_unknown.load(Ordering::Relaxed),
            wfi: self.wfi.load(Ordering::Relaxed),
            wfe: self.wfe.load(Ordering::Relaxed),
            hvc: self.hvc.load(Ordering::Relaxed),
            smc: self.smc.load(Ordering::Relaxed),
            vtimer: self.vtimer.load(Ordering::Relaxed),
            canceled: self.canceled.load(Ordering::Relaxed),
            last_unknown_sysreg: self.last_unknown_sysreg.load(Ordering::Relaxed),
        }
    }
}

struct SampleWaiterGuard<'a>(&'a AtomicU32);

impl Drop for SampleWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Coordinates synchronous `stop()`/`cont()` barriers, unified `vtimer_offset` across all
/// vCPUs, active `hv_vcpu_t` handle tracking for `hv_vcpus_exit`, and on-demand telemetry sampling.
pub struct VmSyncState {
    pub(crate) num_vcpus: u32,
    vtimer_offset: AtomicU64,
    pause_requested: AtomicBool,
    sample_gen: AtomicU64,
    sample_waiters: AtomicU32,
    pause: Mutex<PauseState>,
    parked_cvar: Condvar,
    resume_cvar: Condvar,
    sample_cvar: Condvar,
    vcpu_ids: Mutex<Vec<Option<u64>>>,
    telemetry: Vec<VcpuTelemetry>,
}

impl VmSyncState {
    pub fn new(num_vcpus: u32, initial_vtimer_offset: u64) -> Self {
        let n = num_vcpus as usize;
        let mut telemetry = Vec::with_capacity(n);
        for _ in 0..n {
            telemetry.push(VcpuTelemetry::default());
        }
        Self {
            num_vcpus,
            vtimer_offset: AtomicU64::new(initial_vtimer_offset),
            pause_requested: AtomicBool::new(false),
            sample_gen: AtomicU64::new(0),
            sample_waiters: AtomicU32::new(0),
            pause: Mutex::new(PauseState {
                paused: false,
                paused_at_ticks: 0,
                parked: vec![false; n],
                exited: vec![false; n],
            }),
            parked_cvar: Condvar::new(),
            resume_cvar: Condvar::new(),
            sample_cvar: Condvar::new(),
            vcpu_ids: Mutex::new(vec![None; n]),
            telemetry,
        }
    }

    /// Current shared `vtimer_offset` (`CNTVCT_EL0 = mach_absolute_time() - vtimer_offset`).
    #[inline]
    pub fn vtimer_offset(&self) -> u64 {
        self.vtimer_offset.load(Ordering::Acquire)
    }

    /// Whether a host `stop()` pause is currently active.
    #[inline]
    pub fn is_paused(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    /// Register a newly created `hv_vcpu_t` handle for `vcpu_idx`.
    pub fn register_vcpu_id(&self, vcpu_idx: u32, hv_id: u64) {
        if let Some(slot) = self.vcpu_ids.lock().unwrap().get_mut(vcpu_idx as usize) {
            *slot = Some(hv_id);
        }
    }

    /// Clear `hv_vcpu_t` handle on thread exit.
    pub fn unregister_vcpu_id(&self, vcpu_idx: u32) {
        if let Some(slot) = self.vcpu_ids.lock().unwrap().get_mut(vcpu_idx as usize) {
            *slot = None;
        }
    }

    /// Collect all currently live `hv_vcpu_t` handles.
    pub fn active_vcpu_ids(&self) -> Vec<u64> {
        self.vcpu_ids.lock().unwrap().iter().filter_map(|&id| id).collect()
    }

    /// Force immediate exit of all running vCPUs via the active hypervisor backend.
    pub fn kick_all_vcpus(&self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let ids = self.active_vcpu_ids();
            crate::hypervisor::hvf::exit_vcpus(&ids);
        }
    }

    /// Mark `vcpu_idx` as parked (not executing guest instructions), e.g. while `Off`.
    pub fn set_parked(&self, vcpu_idx: u32, parked: bool) {
        let mut st = self.pause.lock().unwrap();
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = parked;
            if parked {
                self.parked_cvar.notify_all();
                self.sample_cvar.notify_all();
            }
        }
    }

    /// Mark `vcpu_idx` as exited so `stop()` and telemetry sampling never wait for terminated threads.
    pub fn mark_exited(&self, vcpu_idx: u32) {
        let mut st = self.pause.lock().unwrap();
        if let Some(slot) = st.exited.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
    }

    /// If a pause is requested, park `vcpu_idx` until resumed or VM shutdown.
    /// Returns `true` if the vCPU actually waited on a pause (caller should refresh `vtimer_offset`).
    pub fn wait_if_paused(&self, vcpu_idx: u32, psci: &PsciCoordinator) -> bool {
        if !self.pause_requested.load(Ordering::Acquire) {
            return false;
        }
        let mut st = self.pause.lock().unwrap();
        if !st.paused {
            return false;
        }
        psci.mark_paused(vcpu_idx);
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
        while st.paused && !psci.is_shutting_down() {
            st = self.resume_cvar.wait(st).unwrap();
        }
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = false;
        }
        psci.mark_resumed(vcpu_idx);
        true
    }

    /// Synchronously pause all vCPUs and anchor the paused timestamp, failing cleanly if any
    /// vCPU does not park within [`DEFAULT_STOP_TIMEOUT`].
    pub fn stop(&self, psci: &PsciCoordinator) -> Result<(), String> {
        self.stop_with_timeout(psci, DEFAULT_STOP_TIMEOUT)
    }

    /// Synchronously pause all vCPUs within `timeout`, periodically re-kicking running vCPUs.
    ///
    /// If any vCPU fails to park before `timeout` elapses, rolls back the pause request,
    /// resumes any already-parked vCPUs, and returns `Err(...)` instead of wedging callers.
    pub fn stop_with_timeout(&self, psci: &PsciCoordinator, timeout: Duration) -> Result<(), String> {
        {
            let mut st = self.pause.lock().unwrap();
            if st.paused {
                let all_parked = (0..self.num_vcpus as usize).all(|i| st.parked[i] || st.exited[i]);
                if all_parked {
                    return Ok(());
                }
            } else {
                st.paused = true;
                st.paused_at_ticks = host_counter_ticks();
                self.pause_requested.store(true, Ordering::Release);
            }
        }

        let deadline = Instant::now() + timeout;
        loop {
            self.kick_all_vcpus();

            let mut st = self.pause.lock().unwrap();
            let all_parked = (0..self.num_vcpus as usize).all(|i| st.parked[i] || st.exited[i]);
            if all_parked {
                return Ok(());
            }
            if !st.paused || psci.is_shutting_down() {
                return Err("VM is shutting down or pause was canceled".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                let stuck: Vec<usize> =
                    (0..self.num_vcpus as usize).filter(|&i| !st.parked[i] && !st.exited[i]).collect();
                st.paused = false;
                self.pause_requested.store(false, Ordering::Release);
                self.resume_cvar.notify_all();
                return Err(format!(
                    "timed out after {}ms waiting for vCPUs {:?} to park",
                    timeout.as_millis(),
                    stuck
                ));
            }
            let wait_for = deadline.saturating_duration_since(now).min(STOP_REKICK_INTERVAL);
            let (next_st, _) = self.parked_cvar.wait_timeout(st, wait_for).unwrap();
            st = next_st;
            let all_parked = (0..self.num_vcpus as usize).all(|i| st.parked[i] || st.exited[i]);
            if all_parked {
                return Ok(());
            }
            if !st.paused || psci.is_shutting_down() {
                return Err("VM is shutting down or pause was canceled".to_string());
            }
        }
    }

    /// Resume all paused vCPUs, adjusting `vtimer_offset` so guest monotonic time did not jump.
    pub fn cont(&self) -> Result<(), String> {
        let mut st = self.pause.lock().unwrap();
        if !st.paused {
            return Ok(());
        }
        let _ = self.resume_clock(st.paused_at_ticks);
        st.paused = false;
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cvar.notify_all();
        Ok(())
    }

    /// Wake any paused vCPUs or telemetry samplers when shutdown is requested.
    pub fn wake_for_shutdown(&self) {
        let mut st = self.pause.lock().unwrap();
        st.paused = false;
        self.pause_requested.store(false, Ordering::Release);
        self.resume_cvar.notify_all();
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
    }

    /// Current live telemetry sampling generation (checked with a single load in the vCPU loop).
    #[inline]
    pub fn telemetry_sample_gen(&self) -> u64 {
        self.sample_gen.load(Ordering::Acquire)
    }

    /// Record that `vcpu_idx` has flushed its live telemetry for generation `sample_gen`, waking
    /// any waiting `sample_accel_stats()` caller.
    #[inline]
    pub fn publish_telemetry_sample(&self, vcpu_idx: u32, sample_gen: u64) {
        if let Some(tel) = self.telemetry.get(vcpu_idx as usize) {
            tel.sampled_gen.store(sample_gen, Ordering::Release);
            if self.sample_waiters.load(Ordering::Acquire) > 0 {
                let _g = self.pause.lock().unwrap();
                self.sample_cvar.notify_all();
            }
        }
    }

    /// Access per-vCPU atomic telemetry slot.
    pub fn telemetry(&self, vcpu_idx: u32) -> Option<&VcpuTelemetry> {
        self.telemetry.get(vcpu_idx as usize)
    }

    /// Lock-free check whether TSO is active on online vCPUs without kicking any vCPU.
    pub fn tso_enabled(&self, psci: &PsciCoordinator) -> bool {
        let mut any_tso = false;
        let mut all_online_tso = true;
        for i in 0..self.num_vcpus {
            let online = psci.state(i).is_online();
            let tso = self.telemetry[i as usize].tso_enabled.load(Ordering::Relaxed);
            if tso {
                any_tso = true;
            }
            if online && !tso {
                all_online_tso = false;
            }
        }
        any_tso && all_online_tso
    }

    /// Request a live on-demand telemetry refresh from all currently active (unparked) vCPUs,
    /// kicking them out of guest execution so `exec_time_ns`, `wfi_time_ns`, `thread_cpu_ns`,
    /// and exit counters reflect the current instant even when vCPUs stay in native WFI.
    pub fn sample_accel_stats(&self, psci: &PsciCoordinator, timeout: Duration) -> AccelStats {
        self.sample_accel_stats_with_kick(psci, timeout, |_ids| {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            crate::hypervisor::hvf::exit_vcpus(_ids);
        })
    }

    /// Testable core of [`Self::sample_accel_stats`] with an injectable kick callback.
    pub fn sample_accel_stats_with_kick<F>(
        &self,
        psci: &PsciCoordinator,
        timeout: Duration,
        kick: F,
    ) -> AccelStats
    where
        F: FnOnce(&[u64]),
    {
        self.sample_waiters.fetch_add(1, Ordering::Relaxed);
        let _waiter_guard = SampleWaiterGuard(&self.sample_waiters);
        // `AcqRel` orders `sample_waiters += 1` before any vCPU can observe `target_gen`.
        let target_gen = self.sample_gen.fetch_add(1, Ordering::AcqRel) + 1;

        let ids_snapshot = self.vcpu_ids.lock().unwrap().clone();
        let mut active_indices = Vec::with_capacity(self.num_vcpus as usize);
        let mut kick_ids = Vec::with_capacity(self.num_vcpus as usize);
        {
            let st = self.pause.lock().unwrap();
            for (i, id_opt) in ids_snapshot.iter().enumerate() {
                if let Some(hv_id) = *id_opt
                    && !st.parked[i]
                    && !st.exited[i]
                {
                    active_indices.push(i);
                    kick_ids.push(hv_id);
                }
            }
        }

        if !kick_ids.is_empty() {
            kick(&kick_ids);
            let deadline = Instant::now() + timeout;
            let mut st = self.pause.lock().unwrap();
            while !psci.is_shutting_down() {
                let all_done = active_indices.iter().all(|&i| {
                    st.parked[i]
                        || st.exited[i]
                        || self.telemetry[i].sampled_gen.load(Ordering::Acquire) >= target_gen
                });
                if all_done {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next_st, wait_res) =
                    self.sample_cvar.wait_timeout(st, deadline.saturating_duration_since(now)).unwrap();
                st = next_st;
                if wait_res.timed_out() {
                    break;
                }
            }
        }

        self.accel_stats(psci)
    }

    /// Build an aggregate [`AccelStats`] snapshot combining HVF telemetry and PSCI state.
    pub fn accel_stats(&self, psci: &PsciCoordinator) -> AccelStats {
        let mut vcpus = Vec::with_capacity(self.num_vcpus as usize);
        let mut total_wfi_ns = 0u64;
        let mut total_suspends = 0u64;
        let mut any_tso = false;
        let mut all_online_tso = true;
        let mut online_vcpus = 0u32;

        for i in 0..self.num_vcpus {
            let st = psci.state(i);
            let online = st.is_online();
            if online {
                online_vcpus += 1;
            }
            let tel = &self.telemetry[i as usize];
            let exec_ns = mach_ticks_to_ns(tel.exec_time_ticks.load(Ordering::Relaxed));
            let wfi_ns = mach_ticks_to_ns(tel.wfi_time_ticks.load(Ordering::Relaxed));
            let thread_cpu_ns = tel.thread_cpu_ns.load(Ordering::Relaxed);
            let suspends = psci.psci_suspend_count(i);
            let tso = tel.tso_enabled.load(Ordering::Relaxed);
            let cntv_ctl_el0 = tel.cntv_ctl_el0.load(Ordering::Relaxed);
            let cntp_ctl_el0 = tel.cntp_ctl_el0.load(Ordering::Relaxed);
            let exits = tel.load_exit_counts();
            if tso {
                any_tso = true;
            }
            if online && !tso {
                all_online_tso = false;
            }
            total_wfi_ns = total_wfi_ns.saturating_add(wfi_ns);
            total_suspends = total_suspends.saturating_add(suspends);
            vcpus.push(VcpuAccelStats {
                vcpu_index: i,
                online,
                exec_time_ns: exec_ns,
                wfi_time_ns: wfi_ns,
                thread_cpu_ns,
                psci_suspend_count: suspends,
                tso_enabled: tso,
                cntv_ctl_el0,
                cntp_ctl_el0,
                exits,
            });
        }

        AccelStats {
            tso_enabled: any_tso && all_online_tso,
            online_vcpus,
            total_vcpus: self.num_vcpus,
            wfi_time_ns: total_wfi_ns,
            psci_suspend_count: total_suspends,
            vcpus,
        }
    }

    /// Build a [`VmStatus`] snapshot.
    pub fn vm_status(&self, psci: &PsciCoordinator) -> VmStatus {
        let paused = self.is_paused();
        let exit_reason = psci.exit_reason();
        let running = !paused && exit_reason.is_none();
        VmStatus {
            running,
            paused,
            online_vcpus: psci.online_count(),
            total_vcpus: self.num_vcpus,
            exit_reason: exit_reason.map(|r| r.as_label()),
        }
    }
}

impl VmClock for VmSyncState {
    #[inline]
    fn pause_clock(&self) -> Result<u64, VmmError> {
        Ok(host_counter_ticks())
    }

    #[inline]
    fn resume_clock(&self, paused_at: u64) -> Result<(), VmmError> {
        let delta = host_counter_ticks().saturating_sub(paused_at);
        self.vtimer_offset.fetch_add(delta, Ordering::AcqRel);
        Ok(())
    }

    #[inline]
    fn clock_offset(&self) -> u64 {
        self.vtimer_offset()
    }
}
