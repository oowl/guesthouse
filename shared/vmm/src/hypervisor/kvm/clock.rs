// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM guest clock freeze/resume implementing [`VmClock`]: kvmclock (`KVM_GET_CLOCK` /
//! `KVM_SET_CLOCK`) plus the TSC of every registered vCPU on x86_64 (see `tsc.rs`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_arch = "x86_64")]
use kvm_ioctls::VcpuFd;
use kvm_ioctls::VmFd;

#[cfg(target_arch = "x86_64")]
use super::tsc::{GuestTsc, VcpuTscFd};
use crate::error::VmmError;
use crate::hypervisor::VmClock;
use crate::os::host_counter_ticks;

#[derive(Copy, Clone, Debug, Default)]
struct PauseSnapshot {
    paused: bool,
    paused_guest_ns: u64,
    paused_host_ns: u64,
    total_paused_ns: u64,
}

/// Pure, `/dev/kvm`-independent tracker maintaining host-vs-guest monotonic clock offset across
/// live `stop` / `cont` pause/resume cycles.
///
/// The lock-free `offset_ns` atomic represents `host_monotonic_ns - guest_clock_ns`:
/// - At VM start (`host_boot_ns`), guest clock starts at `0`, so `offset_ns = host_boot_ns`.
/// - On `record_pause(guest_ns, host_now_ns)`, stores the frozen guest timestamp and host anchor.
/// - On `record_resume(resumed_guest_ns, host_now_ns)`, updates `offset_ns` to
///   `host_now_ns.saturating_sub(resumed_guest_ns)`, which grows by the length of the pause.
///
/// This only does the bookkeeping. [`KvmVmClock`] is what keeps the guest's own clocks from jumping.
#[derive(Debug)]
pub struct ClockOffsetTracker {
    offset_ns: AtomicU64,
    state: Mutex<PauseSnapshot>,
}

impl ClockOffsetTracker {
    /// Initialize tracker anchored at host monotonic timestamp `initial_host_ns` (guest clock = 0).
    pub fn new(initial_host_ns: u64) -> Self {
        Self { offset_ns: AtomicU64::new(initial_host_ns), state: Mutex::new(PauseSnapshot::default()) }
    }

    /// Record a pause transition capturing guest clock `guest_ns` at host time `host_now_ns`.
    pub fn record_pause(&self, guest_ns: u64, host_now_ns: u64) {
        let mut st = self.state.lock().unwrap();
        st.paused = true;
        st.paused_guest_ns = guest_ns;
        st.paused_host_ns = host_now_ns;
    }

    /// Record a resume transition restoring guest clock `resumed_guest_ns` at host time `host_now_ns`.
    ///
    /// Returns the elapsed host pause duration in nanoseconds (`0` if not previously paused).
    pub fn record_resume(&self, resumed_guest_ns: u64, host_now_ns: u64) -> u64 {
        let mut st = self.state.lock().unwrap();
        let pause_delta = if st.paused {
            let delta = host_now_ns.saturating_sub(st.paused_host_ns);
            st.total_paused_ns = st.total_paused_ns.saturating_add(delta);
            st.paused = false;
            delta
        } else {
            0
        };
        let new_offset = host_now_ns.saturating_sub(resumed_guest_ns);
        self.offset_ns.store(new_offset, Ordering::Release);
        pause_delta
    }

    /// Lock-free current host-vs-guest monotonic clock offset in nanoseconds.
    #[inline]
    pub fn clock_offset(&self) -> u64 {
        self.offset_ns.load(Ordering::Acquire)
    }

    /// Cumulative host wall-time spent paused across all completed `stop`/`cont` cycles.
    pub fn total_paused_ns(&self) -> u64 {
        self.state.lock().unwrap().total_paused_ns
    }

    /// Last captured guest clock timestamp in nanoseconds (from the most recent `pause_clock`).
    pub fn last_paused_guest_ns(&self) -> u64 {
        self.state.lock().unwrap().paused_guest_ns
    }

    /// Whether the clock is currently in the paused state.
    pub fn is_paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }

    /// Current guest virtual timestamp in nanoseconds at host monotonic time `host_now_ns`
    /// (frozen at `paused_guest_ns` while paused).
    pub fn guest_time_ns(&self, host_now_ns: u64) -> u64 {
        let st = self.state.lock().unwrap();
        if st.paused { st.paused_guest_ns } else { host_now_ns.saturating_sub(self.clock_offset()) }
    }
}

/// Linux KVM [`VmClock`] freezing and restoring the guest's `kvmclock` and TSC (on `x86_64`) and
/// tracking the host-vs-guest monotonic offset.
///
/// Guest time resumes without a forward jump on hosts from Linux 5.16 on that keep time by their
/// TSC, provided every vCPU was passed to [`Self::register_vcpu`]. Elsewhere only `kvmclock` stands
/// still, a guest that reads the TSC sees the pause as a jump, and that is reported once.
pub struct KvmVmClock {
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    vm_fd: Arc<VmFd>,
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    adjust_clock: bool,
    #[cfg(target_arch = "x86_64")]
    tsc: Mutex<GuestTsc>,
    tracker: ClockOffsetTracker,
}

impl KvmVmClock {
    /// Construct a [`KvmVmClock`] bound to `vm_fd`.
    pub fn new(vm_fd: Arc<VmFd>, adjust_clock: bool) -> Self {
        Self {
            vm_fd,
            adjust_clock,
            #[cfg(target_arch = "x86_64")]
            tsc: Mutex::default(),
            tracker: ClockOffsetTracker::new(host_counter_ticks()),
        }
    }

    /// Freeze this vCPU's TSC along with `kvmclock`. Call once per vCPU before it first runs.
    #[cfg(target_arch = "x86_64")]
    pub fn register_vcpu(&self, vcpu: &VcpuFd) -> Result<(), VmmError> {
        let tsc = VcpuTscFd::new(vcpu)?;
        self.tsc.lock().unwrap().register(tsc, vcpu.get_tsc_khz().ok());
        Ok(())
    }

    /// Access the underlying [`ClockOffsetTracker`].
    #[inline]
    pub fn tracker(&self) -> &ClockOffsetTracker {
        &self.tracker
    }
}

impl VmClock for KvmVmClock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        #[cfg(target_arch = "x86_64")]
        {
            if !self.adjust_clock {
                return Err(VmmError::unsupported("KVM_CAP_ADJUST_CLOCK is not supported by host kernel"));
            }
            let guest_ns = self.tsc.lock().unwrap().pause(self.vm_fd.as_ref())?;
            self.tracker.record_pause(guest_ns, host_counter_ticks());
            Ok(guest_ns)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let now = host_counter_ticks();
            let guest_ns = now.saturating_sub(self.tracker.clock_offset());
            self.tracker.record_pause(guest_ns, now);
            Ok(guest_ns)
        }
    }

    fn resume_clock(&self, paused_at: u64) -> Result<(), VmmError> {
        #[cfg(target_arch = "x86_64")]
        {
            if !self.adjust_clock {
                return Err(VmmError::unsupported("KVM_CAP_ADJUST_CLOCK is not supported by host kernel"));
            }
            let host_ns = self.tsc.lock().unwrap().resume(self.vm_fd.as_ref(), paused_at)?;
            self.tracker.record_resume(paused_at, host_ns);
            Ok(())
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.tracker.record_resume(paused_at, host_counter_ticks());
            Ok(())
        }
    }

    #[inline]
    fn clock_offset(&self) -> u64 {
        self.tracker.clock_offset()
    }

    fn guest_time_ns(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        if self.adjust_clock
            && !self.tracker.is_paused()
            && let Ok(data) = self.vm_fd.get_clock()
        {
            return data.clock;
        }
        self.tracker.guest_time_ns(host_counter_ticks())
    }
}
