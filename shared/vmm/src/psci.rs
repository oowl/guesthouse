// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM PSCI 1.1 and SMCCC 1.1 HVC/SMC handler with per-vCPU lifecycle state machine.
//!
//! Key properties:
//! - `CPU_SUSPEND` fast path is ALWAYS active (even when `ACTLR_EL1.EnTSO` is enabled),
//!   avoiding vCPU teardown or full-register round trips while accurately counting suspends.
//! - `CPU_OFF` / `CPU_ON` keep each vCPU's `hv_vcpu_t` handle alive on its owning OS thread
//!   (respecting Apple HVF's fixed GICv3 vCPU topology contract) and park/wake via
//!   `Mutex + Condvar`, reporting exact `AFFINITY_INFO` state for Linux CPU hotplug.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

// ---------------------------------------------------------------------------
// SMCCC 1.1 & PSCI 0.2 / 1.0 / 1.1 Function Identifiers (DEN0022D / DEN0028E)
// ---------------------------------------------------------------------------

pub const SMCCC_VERSION: u32 = 0x8000_0000;
pub const SMCCC_ARCH_FEATURES: u32 = 0x8000_0001;

pub const PSCI_0_2_FN_PSCI_VERSION: u32 = 0x8400_0000;
pub const PSCI_0_2_FN_CPU_SUSPEND: u32 = 0x8400_0001;
pub const PSCI_0_2_FN64_CPU_SUSPEND: u32 = 0xC400_0001;
pub const PSCI_0_2_FN_CPU_OFF: u32 = 0x8400_0002;
pub const PSCI_0_2_FN_CPU_ON: u32 = 0x8400_0003;
pub const PSCI_0_2_FN64_CPU_ON: u32 = 0xC400_0003;
pub const PSCI_0_2_FN_AFFINITY_INFO: u32 = 0x8400_0004;
pub const PSCI_0_2_FN64_AFFINITY_INFO: u32 = 0xC400_0004;
pub const PSCI_0_2_FN_MIGRATE: u32 = 0x8400_0005;
pub const PSCI_0_2_FN64_MIGRATE: u32 = 0xC400_0005;
pub const PSCI_0_2_FN_MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
pub const PSCI_0_2_FN_SYSTEM_OFF: u32 = 0x8400_0008;
pub const PSCI_0_2_FN_SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_1_0_FN_PSCI_FEATURES: u32 = 0x8400_000A;
pub const PSCI_1_1_FN_SYSTEM_RESET2: u32 = 0x8400_0012;
pub const PSCI_1_1_FN64_SYSTEM_RESET2: u32 = 0xC400_0012;

/// Reported PSCI version: 1.1 (`(1 << 16) | 1`).
pub const PSCI_VERSION_1_1: i32 = 0x0001_0001;
/// Reported SMCCC version: 1.1 (`(1 << 16) | 1`).
pub const SMCCC_VERSION_1_1: i32 = 0x0001_0001;
/// `MIGRATE_INFO_TYPE`: Trusted OS is not present / migration not required.
pub const PSCI_TOS_NOT_PRESENT_MP: i32 = 2;

pub const PSCI_RET_SUCCESS: i32 = 0;
pub const PSCI_RET_NOT_SUPPORTED: i32 = -1;
pub const PSCI_RET_INVALID_PARAMS: i32 = -2;
pub const PSCI_RET_DENIED: i32 = -3;
pub const PSCI_RET_ALREADY_ON: i32 = -4;
pub const PSCI_RET_ON_PENDING: i32 = -5;
pub const PSCI_RET_INTERNAL_FAILURE: i32 = -6;

pub const PSCI_AFFINITY_ON: i32 = 0;
pub const PSCI_AFFINITY_OFF: i32 = 1;

/// Mask extracting `Aff3[39:32] | Aff2[23:16] | Aff1[15:8] | Aff0[7:0]` from `MPIDR_EL1`.
pub const MPIDR_AFFINITY_MASK: u64 = 0x0000_00FF_00FF_FFFF;

/// Convert a signed 32-bit PSCI status code to an ARM64 `X0` return value (sign-extended).
#[inline]
pub const fn psci_status_u64(code: i32) -> u64 {
    (code as i64) as u64
}

/// Top-level VM exit cause triggered by PSCI or host control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    PowerOff,
    Reset,
    Quit,
    Fatal(String),
}

impl ExitReason {
    pub fn as_label(&self) -> String {
        match self {
            Self::PowerOff => "poweroff".to_string(),
            Self::Reset => "reset".to_string(),
            Self::Quit => "quit".to_string(),
            Self::Fatal(msg) => format!("fatal: {msg}"),
        }
    }

    /// The line a VM on Linux ends with, in the words of `log_exit` in `machine/linux_x86_64/reset.rs`.
    /// `linux/app-core/src/stopped.rs` reads it: without the one for a power off the app takes a guest
    /// that shut itself down for a VM that failed.
    pub fn last_line(&self) -> String {
        let why = match self {
            Self::PowerOff => "guest power off",
            Self::Reset => "guest reset, to be started again",
            Self::Quit => "quit requested",
            Self::Fatal(msg) => msg,
        };
        format!("guesthouse-vmm: VM stopped ({why})")
    }
}

/// Lifecycle state of an individual vCPU tracked by [`PsciCoordinator`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum VcpuPowerState {
    /// Powered off via boot default (secondary vCPUs) or `PSCI CPU_OFF`.
    Off,
    /// Woken by `PSCI CPU_ON` with target PC and `X0` context ID; vCPU thread is resetting state.
    Starting { entry: u64, context_id: u64 },
    /// Actively executing guest instructions (or halted in native WFI).
    Running,
    /// Online in the guest, temporarily suspended by host `stop()` control command.
    Paused,
}

impl VcpuPowerState {
    /// Whether the guest considers this vCPU online (`AFFINITY_INFO == 0`).
    pub const fn is_online(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Action returned by [`PsciCoordinator::handle_call`] to the calling vCPU thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PsciAction {
    /// Write `val` into `X0` and resume guest execution.
    Return(u64),
    /// Calling vCPU transitioned to `Off`; park on [`PsciCoordinator::wait_for_cpu_on`].
    CpuOff,
    /// VM-wide shutdown/reset requested; exit the vCPU execution loop cleanly.
    Shutdown(ExitReason),
}

struct VcpuSlot {
    state: Mutex<VcpuPowerState>,
    cvar: Condvar,
    suspend_count: AtomicU64,
}

/// Shared PSCI 1.1 coordinator managing vCPU power state transitions and VM-wide shutdowns.
pub struct PsciCoordinator {
    slots: Vec<VcpuSlot>,
    cpu_off_lock: Mutex<()>,
    shutdown: Mutex<Option<ExitReason>>,
    shutting_down: AtomicBool,
    kick_all: Arc<dyn Fn() + Send + Sync>,
}

impl PsciCoordinator {
    /// Create a coordinator for `num_vcpus` (`vcpu 0` starts `Running`; `1..num_vcpus` start `Off`).
    ///
    /// `kick_all` is invoked on VM-wide shutdown/reset to force running vCPUs out of `hv_vcpu_run`.
    pub fn new(num_vcpus: u32, kick_all: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mut slots = Vec::with_capacity(num_vcpus as usize);
        for i in 0..num_vcpus {
            let initial = if i == 0 { VcpuPowerState::Running } else { VcpuPowerState::Off };
            slots.push(VcpuSlot {
                state: Mutex::new(initial),
                cvar: Condvar::new(),
                suspend_count: AtomicU64::new(0),
            });
        }
        Self {
            slots,
            cpu_off_lock: Mutex::new(()),
            shutdown: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            kick_all,
        }
    }

    /// Number of configured vCPUs.
    pub fn num_vcpus(&self) -> u32 {
        self.slots.len() as u32
    }

    /// Fast path for `PSCI CPU_SUSPEND` (32-bit and 64-bit).
    ///
    /// Always enabled even when `ACTLR_EL1.EnTSO` is active: reads only `fn_id` (`X0`) and
    /// `power_state` (`X1`), validates affinity/reserved bits, records telemetry, and returns
    /// the `X0` status without tearing down the vCPU or reloading sysregs.
    #[inline]
    pub fn try_fast_cpu_suspend(&self, caller_vcpu: u32, fn_id: u64, power_state: u64) -> Option<u64> {
        let fid = fn_id as u32;
        if fid != PSCI_0_2_FN_CPU_SUSPEND && fid != PSCI_0_2_FN64_CPU_SUSPEND {
            return None;
        }
        // Original format: bits [31:17] (power level > 0 / reserved / extended-format bit 30)
        // are unsupported; standby and demoted powerdown return SUCCESS immediately.
        if (power_state & 0xfffe_0000) != 0 {
            return Some(psci_status_u64(PSCI_RET_INVALID_PARAMS));
        }
        if let Some(slot) = self.slots.get(caller_vcpu as usize) {
            slot.suspend_count.fetch_add(1, Ordering::Relaxed);
        }
        Some(psci_status_u64(PSCI_RET_SUCCESS))
    }

    /// Dispatch a PSCI 1.1 / SMCCC 1.1 call (`X0..=X3`) invoked by `caller_vcpu`.
    pub fn handle_call(&self, caller_vcpu: u32, x0: u64, x1: u64, x2: u64, x3: u64) -> PsciAction {
        if let Some(status) = self.try_fast_cpu_suspend(caller_vcpu, x0, x1) {
            return PsciAction::Return(status);
        }

        let fn_id = x0 as u32;
        match fn_id {
            SMCCC_VERSION => PsciAction::Return(psci_status_u64(SMCCC_VERSION_1_1)),
            SMCCC_ARCH_FEATURES => PsciAction::Return(psci_status_u64(PSCI_RET_NOT_SUPPORTED)),
            PSCI_0_2_FN_PSCI_VERSION => PsciAction::Return(psci_status_u64(PSCI_VERSION_1_1)),
            PSCI_0_2_FN_MIGRATE_INFO_TYPE => PsciAction::Return(psci_status_u64(PSCI_TOS_NOT_PRESENT_MP)),
            PSCI_0_2_FN_MIGRATE | PSCI_0_2_FN64_MIGRATE => {
                PsciAction::Return(psci_status_u64(PSCI_RET_NOT_SUPPORTED))
            }
            PSCI_1_0_FN_PSCI_FEATURES => {
                let query_id = x1 as u32;
                let ret = match query_id {
                    SMCCC_VERSION
                    | PSCI_0_2_FN_PSCI_VERSION
                    | PSCI_1_0_FN_PSCI_FEATURES
                    | PSCI_0_2_FN_CPU_SUSPEND
                    | PSCI_0_2_FN64_CPU_SUSPEND
                    | PSCI_0_2_FN_CPU_OFF
                    | PSCI_0_2_FN_CPU_ON
                    | PSCI_0_2_FN64_CPU_ON
                    | PSCI_0_2_FN_AFFINITY_INFO
                    | PSCI_0_2_FN64_AFFINITY_INFO
                    | PSCI_0_2_FN_MIGRATE_INFO_TYPE
                    | PSCI_0_2_FN_SYSTEM_OFF
                    | PSCI_0_2_FN_SYSTEM_RESET
                    | PSCI_1_1_FN_SYSTEM_RESET2
                    | PSCI_1_1_FN64_SYSTEM_RESET2 => PSCI_RET_SUCCESS,
                    _ => PSCI_RET_NOT_SUPPORTED,
                };
                PsciAction::Return(psci_status_u64(ret))
            }
            PSCI_0_2_FN_CPU_OFF => {
                let _off_guard = self.cpu_off_lock.lock().unwrap();
                if self.online_count() <= 1 {
                    return PsciAction::Return(psci_status_u64(PSCI_RET_DENIED));
                }
                if let Some(slot) = self.slots.get(caller_vcpu as usize) {
                    let mut st = slot.state.lock().unwrap();
                    *st = VcpuPowerState::Off;
                    slot.cvar.notify_all();
                }
                PsciAction::CpuOff
            }
            PSCI_0_2_FN_CPU_ON | PSCI_0_2_FN64_CPU_ON => {
                let target_mpidr = x1 & MPIDR_AFFINITY_MASK;
                let entry = x2;
                let context_id = x3;
                let Ok(idx) = usize::try_from(target_mpidr) else {
                    return PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS));
                };
                let Some(slot) = self.slots.get(idx) else {
                    return PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS));
                };
                let mut st = slot.state.lock().unwrap();
                match *st {
                    VcpuPowerState::Off => {
                        *st = VcpuPowerState::Starting { entry, context_id };
                        slot.cvar.notify_all();
                        PsciAction::Return(psci_status_u64(PSCI_RET_SUCCESS))
                    }
                    VcpuPowerState::Starting { .. } => {
                        PsciAction::Return(psci_status_u64(PSCI_RET_ON_PENDING))
                    }
                    VcpuPowerState::Running | VcpuPowerState::Paused => {
                        PsciAction::Return(psci_status_u64(PSCI_RET_ALREADY_ON))
                    }
                }
            }
            PSCI_0_2_FN_AFFINITY_INFO | PSCI_0_2_FN64_AFFINITY_INFO => {
                let target_mpidr = x1 & MPIDR_AFFINITY_MASK;
                let lowest_level = x2 as u32;
                if lowest_level != 0 {
                    // Clusters/sockets above affinity level 0 are always on.
                    return PsciAction::Return(psci_status_u64(PSCI_AFFINITY_ON));
                }
                let Ok(idx) = usize::try_from(target_mpidr) else {
                    return PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS));
                };
                let Some(slot) = self.slots.get(idx) else {
                    return PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS));
                };
                let st = *slot.state.lock().unwrap();
                let info = if st.is_online() { PSCI_AFFINITY_ON } else { PSCI_AFFINITY_OFF };
                PsciAction::Return(psci_status_u64(info))
            }
            PSCI_0_2_FN_SYSTEM_OFF => {
                self.request_shutdown(ExitReason::PowerOff);
                PsciAction::Shutdown(ExitReason::PowerOff)
            }
            PSCI_0_2_FN_SYSTEM_RESET => {
                self.request_shutdown(ExitReason::Reset);
                PsciAction::Shutdown(ExitReason::Reset)
            }
            PSCI_1_1_FN_SYSTEM_RESET2 | PSCI_1_1_FN64_SYSTEM_RESET2 => {
                let reset_type = x1 as u32;
                // Only architectural SYSTEM_WARM_RESET (0x0000_0000) is supported.
                if reset_type == 0 {
                    self.request_shutdown(ExitReason::Reset);
                    PsciAction::Shutdown(ExitReason::Reset)
                } else {
                    PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS))
                }
            }
            // Per SMCCC 1.3 section 5.2, unknown function IDs return NOT_SUPPORTED (-1).
            _ => PsciAction::Return(psci_status_u64(PSCI_RET_NOT_SUPPORTED)),
        }
    }

    /// Block a secondary (or `CPU_OFF`'d) vCPU thread until another vCPU invokes `PSCI CPU_ON`
    /// targeting it, or until VM shutdown is requested.
    ///
    /// Returns `Some((entry_point, context_id))` after transitioning the slot to `Running`,
    /// or `None` if the VM is shutting down.
    pub fn wait_for_cpu_on(&self, vcpu_idx: u32) -> Option<(u64, u64)> {
        let slot = self.slots.get(vcpu_idx as usize)?;
        let mut st = slot.state.lock().unwrap();
        loop {
            if self.shutting_down.load(Ordering::Acquire) {
                return None;
            }
            match *st {
                VcpuPowerState::Starting { entry, context_id } => {
                    *st = VcpuPowerState::Running;
                    return Some((entry, context_id));
                }
                VcpuPowerState::Off => {
                    st = slot.cvar.wait(st).unwrap();
                }
                VcpuPowerState::Running | VcpuPowerState::Paused => {
                    // Spurious wait call on an already-online vCPU.
                    return None;
                }
            }
        }
    }

    /// Trigger a VM-wide exit, wake all sleeping `Off` vCPUs, and kick all running vCPUs.
    pub fn request_shutdown(&self, reason: ExitReason) {
        {
            let mut guard = self.shutdown.lock().unwrap();
            if guard.is_none() {
                *guard = Some(reason);
            }
        }
        self.shutting_down.store(true, Ordering::Release);
        for slot in &self.slots {
            let _guard = slot.state.lock().unwrap();
            slot.cvar.notify_all();
        }
        (self.kick_all)();
    }

    /// Whether a VM-wide shutdown/reset/quit has been requested.
    #[inline]
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Recorded VM exit reason, if any.
    pub fn exit_reason(&self) -> Option<ExitReason> {
        self.shutdown.lock().unwrap().clone()
    }

    /// Current power state of `vcpu_idx`.
    pub fn state(&self, vcpu_idx: u32) -> VcpuPowerState {
        self.slots.get(vcpu_idx as usize).map_or(VcpuPowerState::Off, |s| *s.state.lock().unwrap())
    }

    /// Transition an online vCPU from `Running` to `Paused` during host `stop()`.
    pub fn mark_paused(&self, vcpu_idx: u32) {
        if let Some(slot) = self.slots.get(vcpu_idx as usize) {
            let mut st = slot.state.lock().unwrap();
            if *st == VcpuPowerState::Running {
                *st = VcpuPowerState::Paused;
            }
        }
    }

    /// Transition a host-paused vCPU back from `Paused` to `Running` during host `cont()`.
    pub fn mark_resumed(&self, vcpu_idx: u32) {
        if let Some(slot) = self.slots.get(vcpu_idx as usize) {
            let mut st = slot.state.lock().unwrap();
            if *st == VcpuPowerState::Paused {
                *st = VcpuPowerState::Running;
            }
        }
    }

    /// Number of vCPUs currently online (`Running`, `Starting`, or `Paused`).
    pub fn online_count(&self) -> u32 {
        self.slots.iter().filter(|s| s.state.lock().unwrap().is_online()).count() as u32
    }

    /// Per-vCPU `PSCI CPU_SUSPEND` fast-path invocation counter.
    pub fn psci_suspend_count(&self, vcpu_idx: u32) -> u64 {
        self.slots.get(vcpu_idx as usize).map_or(0, |s| s.suspend_count.load(Ordering::Relaxed))
    }

    /// Sum of `PSCI CPU_SUSPEND` invocations across all vCPUs.
    pub fn total_psci_suspend_count(&self) -> u64 {
        self.slots.iter().map(|s| s.suspend_count.load(Ordering::Relaxed)).sum()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use super::*;

    fn make_psci(n: u32) -> (Arc<PsciCoordinator>, Arc<AtomicUsize>) {
        let kicks = Arc::new(AtomicUsize::new(0));
        let kicks_cb = Arc::clone(&kicks);
        let psci = Arc::new(PsciCoordinator::new(
            n,
            Arc::new(move || {
                kicks_cb.fetch_add(1, Ordering::Relaxed);
            }),
        ));
        (psci, kicks)
    }

    #[test]
    fn psci_version_features_and_smccc_calls() {
        let (psci, _) = make_psci(4);

        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN_PSCI_VERSION), 0, 0, 0),
            PsciAction::Return(0x0001_0001)
        );
        assert_eq!(psci.handle_call(0, u64::from(SMCCC_VERSION), 0, 0, 0), PsciAction::Return(0x0001_0001));
        assert_eq!(
            psci.handle_call(0, u64::from(SMCCC_ARCH_FEATURES), 0, 0, 0),
            PsciAction::Return(psci_status_u64(PSCI_RET_NOT_SUPPORTED))
        );
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN_MIGRATE_INFO_TYPE), 0, 0, 0),
            PsciAction::Return(2)
        );

        for fid in [
            PSCI_0_2_FN_CPU_SUSPEND,
            PSCI_0_2_FN64_CPU_SUSPEND,
            PSCI_0_2_FN_CPU_OFF,
            PSCI_0_2_FN_CPU_ON,
            PSCI_0_2_FN64_CPU_ON,
            PSCI_0_2_FN_AFFINITY_INFO,
            PSCI_0_2_FN_SYSTEM_OFF,
            PSCI_0_2_FN_SYSTEM_RESET,
            PSCI_1_1_FN_SYSTEM_RESET2,
            SMCCC_VERSION,
        ] {
            assert_eq!(
                psci.handle_call(0, u64::from(PSCI_1_0_FN_PSCI_FEATURES), u64::from(fid), 0, 0),
                PsciAction::Return(0),
                "expected feature 0x{fid:x} supported"
            );
        }

        // Unknown feature & unknown HVC return NOT_SUPPORTED (-1).
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_1_0_FN_PSCI_FEATURES), 0x8400_9999, 0, 0),
            PsciAction::Return(u64::MAX)
        );
        assert_eq!(psci.handle_call(0, 0x8600_1234, 0, 0, 0), PsciAction::Return(u64::MAX));
    }

    #[test]
    fn cpu_suspend_fast_path_counts_and_validates_power_state() {
        let (psci, _) = make_psci(2);

        // Standby state (0) and demoted shallow powerdown (1 << 16) succeed immediately.
        assert_eq!(psci.try_fast_cpu_suspend(0, u64::from(PSCI_0_2_FN64_CPU_SUSPEND), 0), Some(0));
        assert_eq!(psci.try_fast_cpu_suspend(0, u64::from(PSCI_0_2_FN_CPU_SUSPEND), 1 << 16), Some(0));
        assert_eq!(psci.psci_suspend_count(0), 2);
        assert_eq!(psci.total_psci_suspend_count(), 2);

        // Invalid high bits rejected without incrementing counter.
        assert_eq!(
            psci.try_fast_cpu_suspend(0, u64::from(PSCI_0_2_FN64_CPU_SUSPEND), 1 << 30),
            Some(psci_status_u64(PSCI_RET_INVALID_PARAMS))
        );
        assert_eq!(psci.psci_suspend_count(0), 2);
    }

    #[test]
    fn cpu_off_cpu_on_and_affinity_info_hotplug_roundtrip() {
        let (psci, _) = make_psci(2);

        assert_eq!(psci.online_count(), 1);
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN64_AFFINITY_INFO), 0, 0, 0),
            PsciAction::Return(0) // ON
        );
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN64_AFFINITY_INFO), 1, 0, 0),
            PsciAction::Return(1) // OFF
        );

        // Secondary vCPU thread sleeps in wait_for_cpu_on(), wakes on CPU_ON, then calls CPU_OFF, but not
        // before the second CPU_ON below, which would start it again.
        let (go_off, may_go_off) = std::sync::mpsc::channel();
        let psci_worker = Arc::clone(&psci);
        let worker = thread::spawn(move || {
            let boot1 = psci_worker.wait_for_cpu_on(1).expect("first CPU_ON");
            assert_eq!(boot1, (0x4008_0000, 0x1234));
            assert_eq!(psci_worker.state(1), VcpuPowerState::Running);

            // Offline itself (Linux `echo 0 > cpu1/online`).
            may_go_off.recv().unwrap();
            assert_eq!(
                psci_worker.handle_call(1, u64::from(PSCI_0_2_FN_CPU_OFF), 0, 0, 0),
                PsciAction::CpuOff
            );

            // Wait for re-online (Linux `echo 1 > cpu1/online`).
            let boot2 = psci_worker.wait_for_cpu_on(1).expect("second CPU_ON");
            assert_eq!(boot2, (0x4008_1000, 0x5678));
            assert_eq!(psci_worker.state(1), VcpuPowerState::Running);
        });

        // Boot vCPU 1 (with RES1 bit 31 set in MPIDR to verify affinity masking).
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 0x8000_0001, 0x4008_0000, 0x1234),
            PsciAction::Return(0)
        );
        // Duplicate CPU_ON while already starting/running fails cleanly.
        let dup = psci.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 1, 0x4008_0000, 0);
        assert!(matches!(
            dup,
            PsciAction::Return(x) if x == psci_status_u64(PSCI_RET_ON_PENDING) || x == psci_status_u64(PSCI_RET_ALREADY_ON)
        ));
        go_off.send(()).unwrap();

        // Spin briefly until worker transitions vCPU 1 back to Off.
        while psci.state(1) != VcpuPowerState::Off {
            thread::yield_now();
        }
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN64_AFFINITY_INFO), 1, 0, 0),
            PsciAction::Return(1)
        );

        // Re-online vCPU 1.
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 1, 0x4008_1000, 0x5678),
            PsciAction::Return(0)
        );
        worker.join().unwrap();
        assert_eq!(psci.online_count(), 2);
    }

    #[test]
    fn system_off_and_system_reset_wake_sleepers_and_kick_running_vcpus() {
        let (psci, kicks) = make_psci(2);
        let psci_worker = Arc::clone(&psci);
        let sleeper = thread::spawn(move || psci_worker.wait_for_cpu_on(1));

        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN_SYSTEM_OFF), 0, 0, 0),
            PsciAction::Shutdown(ExitReason::PowerOff)
        );
        assert_eq!(sleeper.join().unwrap(), None);
        assert_eq!(psci.exit_reason(), Some(ExitReason::PowerOff));
        assert_eq!(kicks.load(Ordering::Relaxed), 1);

        // SYSTEM_RESET and SYSTEM_RESET2.
        let (psci2, kicks2) = make_psci(1);
        assert_eq!(
            psci2.handle_call(0, u64::from(PSCI_1_1_FN64_SYSTEM_RESET2), 0x8000_0001, 0, 0),
            PsciAction::Return(psci_status_u64(PSCI_RET_INVALID_PARAMS))
        );
        assert_eq!(
            psci2.handle_call(0, u64::from(PSCI_1_1_FN64_SYSTEM_RESET2), 0, 0, 0),
            PsciAction::Shutdown(ExitReason::Reset)
        );
        assert_eq!(psci2.exit_reason(), Some(ExitReason::Reset));
        assert_eq!(kicks2.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_last_line_is_the_one_the_app_looks_for() {
        assert_eq!(ExitReason::PowerOff.last_line(), "guesthouse-vmm: VM stopped (guest power off)");
        assert_eq!(ExitReason::Quit.last_line(), "guesthouse-vmm: VM stopped (quit requested)");
        assert_eq!(ExitReason::Fatal("x".into()).last_line(), "guesthouse-vmm: VM stopped (x)");
    }

    #[test]
    fn cpu_off_denies_offlining_last_online_vcpu() {
        let (psci, _) = make_psci(2);
        // Only vCPU 0 is online initially -> CPU_OFF on vCPU 0 must return DENIED.
        assert_eq!(
            psci.handle_call(0, u64::from(PSCI_0_2_FN_CPU_OFF), 0, 0, 0),
            PsciAction::Return(psci_status_u64(PSCI_RET_DENIED))
        );
        assert_eq!(psci.state(0), VcpuPowerState::Running);
        assert_eq!(psci.online_count(), 1);
    }
}
