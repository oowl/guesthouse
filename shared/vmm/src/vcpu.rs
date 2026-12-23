// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Platform-neutral vCPU configuration, guest physical memory view, startup gate,
//! pause/resume synchronization, and telemetry.
//!
//! Live hypervisor vCPU run loops reside in [`crate::hypervisor::hvf`] on macOS Apple Silicon
//! (re-exported here as [`VcpuManager`] and [`VcpuStartGuard`]).

mod sync;
#[cfg(test)]
mod tests;

use std::sync::Arc;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use std::sync::{Condvar, Mutex};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use crate::hypervisor::hvf::{VcpuManager, VcpuStartGuard};
pub use sync::{DEFAULT_STOP_TIMEOUT, VcpuTelemetry, VmSyncState};

use crate::firmware::PFlashRom;
use crate::layout::{DTB_GPA, PFLASH0_BASE};
use crate::mem::{GuestMemory, GuestPhysReader};
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use crate::psci::{ExitReason, PsciCoordinator, VcpuPowerState};

/// Default reset `CPSR` / `PSTATE`: EL1h (`0b0101`) with D, A, I, F interrupts masked (`0x3c5`).
pub const RESET_CPSR_EL1H: u64 = 0x3c5;
/// Apple Silicon / QEMU boot `SCTLR_EL1` (MMU off, caches off, RES1 bits + `SPAN=1`).
pub const RESET_SCTLR_EL1: u64 = 0x3090_0180;

/// Configuration parameters for launching the vCPU thread pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VcpuRunConfig {
    /// Number of vCPUs (`1..=64`).
    pub num_vcpus: u32,
    /// Boot entry PC for vCPU 0 (default [`PFLASH0_BASE`] = `0x0000_0000` for EDK2).
    pub entry_pc: u64,
    /// Initial `X0` value for vCPU 0 (default [`DTB_GPA`] = `0x4000_0000`).
    pub boot_x0: u64,
    /// Request Apple Silicon `ACTLR_EL1.EnTSO` memory ordering on every vCPU (default `true`).
    pub tso: bool,
    /// Fail VM startup if `tso == true` and the host refuses `ACTLR_EL1.EnTSO` (default `true`).
    pub require_tso: bool,
    /// `ID_AA64MMFR0_EL1.PARange` upper clamp (`1` = 36-bit IPA, `2` = 40-bit IPA).
    pub parange_encoding: u64,
}

impl Default for VcpuRunConfig {
    fn default() -> Self {
        Self {
            num_vcpus: 4,
            entry_pc: PFLASH0_BASE,
            boot_x0: DTB_GPA,
            tso: true,
            require_tso: true,
            parange_encoding: crate::layout::IpaLayout::IPA40.parange_encoding,
        }
    }
}

/// Composite guest physical reader combining main RAM and optional read-only `pflash0` ROM
/// for Stage-1 page-table walks and `ISV=0` instruction fetches.
pub struct GuestPhysMap {
    ram: Arc<GuestMemory>,
    pflash0: Option<Arc<PFlashRom>>,
}

impl GuestPhysMap {
    pub fn new(ram: Arc<GuestMemory>, pflash0: Option<Arc<PFlashRom>>) -> Self {
        Self { ram, pflash0 }
    }
}

impl GuestPhysReader for GuestPhysMap {
    fn read_phys(&self, ipa: u64, buf: &mut [u8]) -> bool {
        if self.ram.read_phys(ipa, buf) {
            return true;
        }
        if let Some(ref rom) = self.pflash0 {
            return rom.read_phys(ipa, buf);
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Host monotonic counter & vCPU thread scheduling (delegated to `crate::os`)
// ---------------------------------------------------------------------------

/// Current host monotonic counter ticks (`mach_absolute_time()` on macOS, `CLOCK_MONOTONIC` ns on Linux).
#[inline]
pub fn host_counter_ticks() -> u64 {
    crate::os::host_counter_ticks()
}

/// Convert host counter ticks into nanoseconds without `u64` overflow.
#[inline]
pub fn mach_ticks_to_ns(ticks: u64) -> u64 {
    crate::os::counter_ticks_to_ns(ticks)
}

/// Per-thread CPU time consumed by the calling OS thread in nanoseconds (`CLOCK_THREAD_CPUTIME_ID`).
#[inline]
pub fn current_thread_cpu_ns() -> u64 {
    crate::os::current_thread_cpu_ns()
}

/// Apply low-latency host scheduling hints to the calling vCPU thread.
#[inline]
pub fn apply_vcpu_thread_qos() -> bool {
    crate::os::apply_vcpu_thread_qos()
}

/// Serializes vCPU creation in strictly ascending `vcpu_idx` order (`0..num_vcpus`)
/// so the interrupt controller assigns sequential redistributor slots matching `MADT GICC`,
/// and holds all vCPUs until every vCPU has finished creation before entering guest execution.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) struct StartGate {
    state: Mutex<StartGateState>,
    cvar: Condvar,
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
struct StartGateState {
    next_init_idx: u32,
    ready_count: u32,
    failed: Option<String>,
    go: bool,
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
impl StartGate {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(StartGateState { next_init_idx: 0, ready_count: 0, failed: None, go: false }),
            cvar: Condvar::new(),
        }
    }

    /// Wait until all lower-indexed vCPUs have finished init. Returns `false` if an earlier
    /// vCPU already failed so this thread can abort immediately.
    pub(crate) fn wait_turn(&self, vcpu_idx: u32) -> bool {
        let mut st = self.state.lock().unwrap();
        while st.next_init_idx != vcpu_idx && st.failed.is_none() {
            st = self.cvar.wait(st).unwrap();
        }
        st.failed.is_none()
    }

    /// Signal that this vCPU finished init successfully, release the next vCPU's turn, and
    /// wait for the main thread's release signal. Returns `false` if any vCPU failed.
    pub(crate) fn finish_ok_and_wait_go(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        st.ready_count += 1;
        st.next_init_idx += 1;
        self.cvar.notify_all();
        while !st.go {
            st = self.cvar.wait(st).unwrap();
        }
        st.failed.is_none()
    }

    /// Record an initialization error and wake all waiting vCPUs and the spawning thread.
    pub(crate) fn finish_err(&self, err: String) {
        let mut st = self.state.lock().unwrap();
        if st.failed.is_none() {
            st.failed = Some(err);
        }
        st.next_init_idx += 1;
        self.cvar.notify_all();
    }

    /// Abort startup (e.g. if spawning a later vCPU thread failed) so all already-spawned
    /// threads exit immediately instead of waiting forever on the gate.
    pub(crate) fn abort(&self, err: String) {
        let mut st = self.state.lock().unwrap();
        if st.failed.is_none() {
            st.failed = Some(err);
        }
        st.go = true;
        self.cvar.notify_all();
    }

    /// Wait until all `num_vcpus` are ready or any vCPU fails, leaving threads parked at the
    /// gate on success until [`Self::release`] is called. On failure, wakes all threads immediately.
    pub(crate) fn wait_all_ready(&self, num_vcpus: u32) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        while st.ready_count < num_vcpus && st.failed.is_none() {
            st = self.cvar.wait(st).unwrap();
        }
        if st.failed.is_some() {
            st.go = true;
            self.cvar.notify_all();
        }
        st.failed.clone()
    }

    /// Release all parked vCPU threads so guest execution begins.
    pub(crate) fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.go = true;
        self.cvar.notify_all();
    }

    /// Wait until all `num_vcpus` are ready or any vCPU fails, then release all threads.
    #[cfg(test)]
    fn wait_all_and_release(&self, num_vcpus: u32) -> Option<String> {
        let err = self.wait_all_ready(num_vcpus);
        if err.is_none() {
            self.release();
        }
        err
    }
}

/// Returns `true` when the vCPU thread must park / consume a pending `PSCI CPU_ON`
/// transition and run `reset_vcpu_for_entry` before entering the active execution loop.
///
/// Checking both `after_cpu_off` and `VcpuPowerState::Starting` closes the SMP race where
/// another vCPU calls `CPU_ON` immediately after `CPU_OFF` before the target returns to the
/// outer lifecycle loop.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
#[inline]
pub(crate) fn should_wait_and_reset_for_cpu_on(
    psci: &PsciCoordinator,
    vcpu_idx: u32,
    after_cpu_off: bool,
) -> bool {
    after_cpu_off || matches!(psci.state(vcpu_idx), VcpuPowerState::Off | VcpuPowerState::Starting { .. })
}

/// Join all vCPU thread handles, propagating any thread panic or unexpected exit without an
/// explicit shutdown reason as [`ExitReason::Fatal`] (never silently returning `Quit`).
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn join_vcpu_handles(
    handles: Vec<(u32, std::thread::JoinHandle<()>)>,
    psci: &PsciCoordinator,
) -> ExitReason {
    let mut fatal_err: Option<String> = None;
    for (vcpu_idx, h) in handles {
        if let Err(payload) = h.join() {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("thread panicked");
            let msg = format!("vCPU {vcpu_idx} thread panicked: {detail}");
            psci.request_shutdown(ExitReason::Fatal(msg.clone()));
            if fatal_err.is_none() {
                fatal_err = Some(msg);
            }
        }
    }
    if let Some(msg) = fatal_err {
        return ExitReason::Fatal(msg);
    }
    psci.exit_reason().unwrap_or_else(|| {
        ExitReason::Fatal("vCPU threads exited unexpectedly without shutdown reason".into())
    })
}
