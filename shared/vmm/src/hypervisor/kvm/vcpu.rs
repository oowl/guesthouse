// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-vCPU pinning, serialized startup gate, synchronous `stop`/`cont` pause barrier, and
//! flat x86_64 `KVM_RUN` execution loop with optional Hyper-V exit handling.

use super::kvm_err;
use super::reset::ResetCause;
use super::vm::enable_halt_poll_cap;
use crate::arch::x86_64::{SmiInjector, SmiTarget, current_vcpu_index, with_vcpu_smm_context};
use crate::devices::vmbus::{
    HV_STATUS_INVALID_HYPERCALL_CODE, HypercallInfo, SynicMsrUpdate, VmbusExitHandler,
};
use crate::error::VmmError;
use crate::hypervisor::VmClock;
use crate::mmio::MmioRouter;
use crate::os::{apply_vcpu_thread_qos, current_thread_cpu_ns};
use crate::pio::PioRouter;
use crate::psci::ExitReason;
use crate::storage::last_saves::LastSaves;
use crate::traits::{AccelStats, VcpuAccelStats, VcpuExitCounts, VmStatus};
use crate::vcpu::{DEFAULT_STOP_TIMEOUT, VcpuTelemetry};
use kvm_bindings::{
    KVM_CAP_HALT_POLL, KVM_EXIT_HYPERV_HCALL, KVM_EXIT_HYPERV_SYNIC, KVM_SYSTEM_EVENT_CRASH,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_SYSTEM_EVENT_SUSPEND, KVM_SYSTEM_EVENT_WAKEUP,
    KVM_VCPUEVENT_VALID_SMM, kvm_hyperv_exit, kvm_run, kvm_sregs, kvm_vcpu_events,
};
use kvm_ioctls::{VcpuExit, VcpuFd, VmFd};
use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod coordinator;
mod run;

#[cfg(test)]
pub(crate) use run::classify_system_event;
#[cfg(test)]
pub(super) use run::{
    LoopEnd, VcpuStep, events_in_smm, hypercall_longmode, run_vcpu_loop, triple_fault_detail,
};
use run::{VcpuThreadGuard, vcpu_thread_main};

mod ending;
mod reset;

const STOP_REKICK_INTERVAL: Duration = Duration::from_millis(5);
const DEFAULT_STATS_SAMPLE_TIMEOUT: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Host CPU affinity parsing & per-thread `sched_setaffinity`
// ---------------------------------------------------------------------------

/// Parsed per-vCPU host CPU affinity specification (e.g. `"0,2,4-7"`, `"0,-,2"`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuAffinity(Vec<Option<usize>>);

impl CpuAffinity {
    /// Parse a comma-separated list of host CPU indices, inclusive ranges (`a-b`), or unpinned
    /// placeholders (`-`, `none`, `auto`).
    pub fn parse(spec: &str) -> Result<Self, VmmError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Ok(Self(Vec::new()));
        }
        let max_cpu = libc::CPU_SETSIZE as usize;
        let mut out = Vec::new();
        for raw_tok in trimmed.split(',') {
            let tok = raw_tok.trim();
            if tok.is_empty() {
                return Err(VmmError::bad_argument(format!(
                    "empty entry in CPU affinity specification '{spec}'"
                )));
            }
            if tok == "-" || tok.eq_ignore_ascii_case("none") || tok.eq_ignore_ascii_case("auto") {
                out.push(None);
                continue;
            }
            if let Some((lo_s, hi_s)) = tok.split_once('-') {
                if hi_s.contains('-') {
                    return Err(VmmError::bad_argument(format!("invalid CPU affinity range '{tok}'")));
                }
                let lo: usize = lo_s.trim().parse().map_err(|_| {
                    VmmError::bad_argument(format!("invalid CPU index '{lo_s}' in range '{tok}'"))
                })?;
                let hi: usize = hi_s.trim().parse().map_err(|_| {
                    VmmError::bad_argument(format!("invalid CPU index '{hi_s}' in range '{tok}'"))
                })?;
                if lo > hi {
                    return Err(VmmError::bad_argument(format!(
                        "inverted CPU affinity range '{tok}' ({lo} > {hi})"
                    )));
                }
                if hi >= max_cpu {
                    return Err(VmmError::bad_argument(format!(
                        "CPU index {hi} exceeds CPU_SETSIZE ({max_cpu})"
                    )));
                }
                for cpu in lo..=hi {
                    out.push(Some(cpu));
                }
            } else {
                let cpu: usize =
                    tok.parse().map_err(|_| VmmError::bad_argument(format!("invalid CPU index '{tok}'")))?;
                if cpu >= max_cpu {
                    return Err(VmmError::bad_argument(format!(
                        "CPU index {cpu} exceeds CPU_SETSIZE ({max_cpu})"
                    )));
                }
                out.push(Some(cpu));
            }
        }
        Ok(Self(out))
    }

    /// Raw parsed per-slot affinity list.
    #[inline]
    pub fn as_slice(&self) -> &[Option<usize>] {
        &self.0
    }

    /// Consume into the underlying `Vec<Option<usize>>`.
    #[inline]
    pub fn into_vec(self) -> Vec<Option<usize>> {
        self.0
    }

    /// Produce an affinity vector of length `num_vcpus` (padding extra vCPUs with `None`).
    pub fn for_vcpus(&self, num_vcpus: usize) -> Vec<Option<usize>> {
        (0..num_vcpus).map(|i| self.0.get(i).copied().flatten()).collect()
    }
}

/// Pin the calling OS thread to a single host logical CPU via `sched_setaffinity(0, ...)`.
pub fn pin_current_thread(cpu: usize) -> Result<(), VmmError> {
    let max_cpu = libc::CPU_SETSIZE as usize;
    if cpu >= max_cpu {
        return Err(VmmError::bad_argument(format!("host CPU {cpu} out of range (CPU_SETSIZE={max_cpu})")));
    }
    // SAFETY: `cpu_set_t` is a POD bitmask initialized via `CPU_ZERO` / `CPU_SET` with bounds
    // checked against `CPU_SETSIZE`, and `sched_setaffinity(0, ...)` targets the calling thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(VmmError::from(io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Query the host logical CPUs currently allowed for the calling OS thread.
pub fn current_thread_affinity() -> Result<Vec<usize>, VmmError> {
    // SAFETY: `cpu_set_t` is zero-initialized and populated by `sched_getaffinity(0, ...)`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Err(VmmError::from(io::Error::last_os_error()));
        }
        let mut cpus = Vec::new();
        for cpu in 0..(libc::CPU_SETSIZE as usize) {
            if libc::CPU_ISSET(cpu, &set) {
                cpus.push(cpu);
            }
        }
        Ok(cpus)
    }
}

// ---------------------------------------------------------------------------
// Configuration & per-vCPU initialization callback
// ---------------------------------------------------------------------------

/// Configuration for [`KvmVcpuManager`].
#[derive(Clone)]
pub struct KvmVcpuConfig {
    /// Number of vCPUs to spawn (`>= 1`).
    pub num_vcpus: u32,
    /// Optional per-vCPU host CPU core pinning (`cpu_affinity.get(vcpu_idx)`).
    pub cpu_affinity: Vec<Option<usize>>,
    /// Optional per-VM KVM halt-poll cap in nanoseconds (`KVM_CAP_HALT_POLL`).
    pub halt_poll_ns: Option<u32>,
    /// Enable x86_64 SMM exit tracking (`KVM_GET_VCPU_EVENTS` on SMM-gated ranges and `KVM_SMI`).
    pub smm_enabled: bool,
    /// Optional `[base, base + size)` flash window requiring an SMM query for reads and writes.
    pub smm_flash_range: Option<(u64, u64)>,
    /// Optional Hyper-V SynIC/hypercall exit handler (`KVM_EXIT_HYPERV`).
    pub hyperv_handler: Option<Arc<dyn VmbusExitHandler>>,
}

impl std::fmt::Debug for KvmVcpuConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvmVcpuConfig")
            .field("num_vcpus", &self.num_vcpus)
            .field("cpu_affinity", &self.cpu_affinity)
            .field("halt_poll_ns", &self.halt_poll_ns)
            .field("smm_enabled", &self.smm_enabled)
            .field("smm_flash_range", &self.smm_flash_range)
            .field("hyperv_handler", &self.hyperv_handler.is_some())
            .finish()
    }
}

impl Default for KvmVcpuConfig {
    fn default() -> Self {
        Self {
            num_vcpus: 1,
            cpu_affinity: Vec::new(),
            halt_poll_ns: None,
            smm_enabled: false,
            smm_flash_range: None,
            hyperv_handler: None,
        }
    }
}

impl KvmVcpuConfig {
    /// Validate configuration parameters before spawning any threads.
    pub fn validate(&self) -> Result<(), VmmError> {
        if self.num_vcpus == 0 {
            return Err(VmmError::bad_argument("cannot spawn 0 vCPUs"));
        }
        let max_cpu = libc::CPU_SETSIZE as usize;
        for (idx, cpu_opt) in self.cpu_affinity.iter().enumerate() {
            if let Some(cpu) = *cpu_opt
                && cpu >= max_cpu
            {
                return Err(VmmError::bad_argument(format!(
                    "vCPU {idx} host CPU affinity {cpu} exceeds CPU_SETSIZE ({max_cpu})"
                )));
            }
        }
        Ok(())
    }
}

/// Architecture initialization hook run once on each owning vCPU thread immediately after
/// `VmFd::create_vcpu(vcpu_idx)` and before entering the flat `KVM_RUN` loop.
///
/// `arch/x86_64` implements this (or passes a closure) to configure CPUID (`KVM_SET_CPUID2`),
/// MSRs, FPU/XSAVE, `regs`/`sregs`, LAPIC, and `KVM_SET_MP_STATE` on the owning thread.
pub trait KvmVcpuInit: Send + Sync {
    fn init_vcpu(&self, vcpu_idx: u32, vcpu: &mut VcpuFd) -> Result<(), VmmError>;

    /// Return an initialized vCPU to the state [`Self::init_vcpu`] left it in, on its owning
    /// thread, outside `KVM_RUN` and with no exit left to complete.
    fn reset_vcpu(&self, _vcpu_idx: u32, _vcpu: &mut VcpuFd) -> Result<(), VmmError> {
        Err(VmmError::unsupported("vCPU reset"))
    }
}

impl<F> KvmVcpuInit for F
where
    F: Fn(u32, &mut VcpuFd) -> Result<(), VmmError> + Send + Sync,
{
    fn init_vcpu(&self, vcpu_idx: u32, vcpu: &mut VcpuFd) -> Result<(), VmmError> {
        (self)(vcpu_idx, vcpu)
    }
}

// ---------------------------------------------------------------------------
// Serialized startup gate & RAII release guard
// ---------------------------------------------------------------------------

struct StartGateState {
    next_init_idx: u32,
    ready_count: u32,
    failed: Option<VmmError>,
    go: bool,
}

/// Serializes KVM vCPU creation in strictly ascending `0..num_vcpus` order and holds all
/// initialized vCPU threads parked until [`KvmVcpuStartGuard::release`] is called.
pub struct KvmStartGate {
    state: Mutex<StartGateState>,
    cvar: Condvar,
}

impl KvmStartGate {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(StartGateState { next_init_idx: 0, ready_count: 0, failed: None, go: false }),
            cvar: Condvar::new(),
        }
    }

    /// Wait until all lower-indexed vCPUs have finished init. Returns `false` if an earlier
    /// vCPU already failed.
    pub fn wait_turn(&self, vcpu_idx: u32) -> bool {
        let mut st = self.state.lock().unwrap();
        while st.next_init_idx != vcpu_idx && st.failed.is_none() {
            st = self.cvar.wait(st).unwrap();
        }
        st.failed.is_none()
    }

    /// Mark this vCPU initialized, unblock the next vCPU's turn, and wait for [`Self::release`].
    /// Returns `false` if startup was aborted or another vCPU failed.
    pub fn finish_ok_and_wait_go(&self) -> bool {
        let mut st = self.state.lock().unwrap();
        st.ready_count += 1;
        st.next_init_idx += 1;
        self.cvar.notify_all();
        while !st.go {
            st = self.cvar.wait(st).unwrap();
        }
        st.failed.is_none()
    }

    /// Record an init failure and wake all waiting vCPUs and the spawning thread.
    pub fn finish_err(&self, err: VmmError) {
        self.abort(err);
    }

    /// Abort startup so all parked vCPU threads exit immediately.
    pub fn abort(&self, err: VmmError) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.failed.is_none() {
            st.failed = Some(err);
        }
        st.go = true;
        self.cvar.notify_all();
    }

    /// Block until all `num_vcpus` are initialized (keeping them parked) or any vCPU fails.
    pub fn wait_all_ready(&self, num_vcpus: u32) -> Result<(), VmmError> {
        let mut st = self.state.lock().unwrap();
        while st.ready_count < num_vcpus && st.failed.is_none() {
            st = self.cvar.wait(st).unwrap();
        }
        st.failed.clone().map_or(Ok(()), Err)
    }

    /// Release all parked vCPU threads so guest execution begins.
    pub fn release(&self) {
        let mut st = self.state.lock().unwrap();
        st.go = true;
        self.cvar.notify_all();
    }
}

impl Default for KvmStartGate {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard holding initialized KVM vCPU threads parked before entering `KVM_RUN`, allowing the
/// host to finish control-socket setup and enter `guesthouse-jail` before releasing execution.
pub struct KvmVcpuStartGuard {
    gate: Arc<KvmStartGate>,
    released: bool,
}

impl KvmVcpuStartGuard {
    /// Wrap a [`KvmStartGate`] in a release guard.
    pub fn new(gate: Arc<KvmStartGate>) -> Self {
        Self { gate, released: false }
    }

    /// Release all initialized vCPU threads to start executing guest instructions.
    pub fn release(mut self) {
        self.released = true;
        self.gate.release();
    }
}

impl Drop for KvmVcpuStartGuard {
    fn drop(&mut self) {
        if !self.released {
            self.gate.abort(VmmError::hypervisor("KVM vCPU startup aborted before release"));
        }
    }
}

// ---------------------------------------------------------------------------
// `SIGUSR1` no-op handler (without `SA_RESTART`) for kicking threads out of `KVM_RUN`
// ---------------------------------------------------------------------------

extern "C" fn kvm_vcpu_kick_signal_handler(_sig: libc::c_int) {
    // Intentional no-op: installed without `SA_RESTART` so `pthread_kill(tid, SIGUSR1)`
    // interrupts `ioctl(KVM_RUN)` cleanly with `EINTR`.
}

/// Install the process-wide no-op `SIGUSR1` handler without `SA_RESTART` (idempotent).
pub(crate) fn install_vcpu_kick_signal_handler() -> Result<(), VmmError> {
    static INSTALL: OnceLock<Result<(), i32>> = OnceLock::new();
    let res = *INSTALL.get_or_init(|| {
        // SAFETY: `sigaction` with a pure no-op async-signal-safe function pointer and `sa_flags = 0`
        // (explicitly omitting `SA_RESTART`) is safe and standard for interrupting `KVM_RUN`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = kvm_vcpu_kick_signal_handler as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            if libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL));
            }
        }
        Ok(())
    });
    res.map_err(|errno| VmmError::from(io::Error::from_raw_os_error(errno)))
}

fn unblock_sigusr1_on_current_thread() {
    // SAFETY: `sigset_t` is initialized via `sigemptyset` / `sigaddset` before `pthread_sigmask`.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        let _ = libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

// ---------------------------------------------------------------------------
// Pause/resume barrier, exit-reason latch, and live telemetry coordinator
// ---------------------------------------------------------------------------

struct KvmPauseState {
    paused: bool,
    peer_quiesced: bool,
    quiesce_caller: Option<u32>,
    paused_clock_ns: Option<u64>,
    parked: Vec<bool>,
    exited: Vec<bool>,
    /// Latched reset. Holds every vCPU, independently of `paused`, until it is carried out.
    reset: Option<ResetCause>,
    /// vCPUs that have yet to reload their power-on state for the current reset.
    reload: Vec<bool>,
    reload_error: Option<VmmError>,
}

impl KvmPauseState {
    #[inline]
    fn should_park(&self, vcpu_idx: u32) -> bool {
        self.paused || self.reset.is_some() || (self.peer_quiesced && self.quiesce_caller != Some(vcpu_idx))
    }

    /// Whether any barrier is up, for the lock-free hint checked on every loop iteration.
    #[inline]
    fn any_barrier(&self) -> bool {
        self.paused || self.peer_quiesced || self.reset.is_some()
    }

    #[inline]
    fn all_peers_parked(&self, num_vcpus: u32, exclude: Option<u32>) -> bool {
        (0..num_vcpus as usize).all(|i| exclude == Some(i as u32) || self.parked[i] || self.exited[i])
    }
}

// KvmRunWrapper only exposes references covering the entire kvm_run, which may be
// in use by KVM_RUN or exit dispatch on the owning vCPU. Keep our own raw mapping.
struct SmmRun {
    ptr: *mut kvm_run,
    size: usize,
}

// SAFETY: The mapping has no thread affinity. The threads mutex protects its lifetime
// and the only byte accessed through this pointer is always written atomically.
unsafe impl Send for SmmRun {}

impl SmmRun {
    fn map(fd: &impl AsRawFd, size: usize) -> Result<Self, VmmError> {
        if size < size_of::<kvm_run>() {
            return Err(VmmError::bad_argument("KVM run mapping too small"));
        }
        // SAFETY: Map the vCPU's run area at offset zero into a fresh OS-selected range.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }
        let run = Self { ptr: ptr.cast(), size };
        if ptr.is_null() {
            return Err(VmmError::hypervisor("KVM run mapping at null address"));
        }
        Ok(run)
    }

    fn set_immediate_exit(&self, value: u8) {
        // SAFETY: The threads mutex keeps this writable mapping alive. addr_of_mut!
        // projects just the aligned u8 without forming a reference to kvm_run. All
        // userspace writers for this vCPU use this atomic byte, disjoint from every
        // other run field. Publish the kick before sending SIGUSR1.
        unsafe {
            let byte = core::ptr::addr_of_mut!((*self.ptr).immediate_exit);
            AtomicU8::from_ptr(byte).store(value, Ordering::Release);
        }
    }
}

impl Drop for SmmRun {
    fn drop(&mut self) {
        // SAFETY: This is the independent mapping owned by this registration.
        unsafe { libc::munmap(self.ptr.cast(), self.size) };
    }
}

struct VcpuThread {
    tid: libc::pthread_t,
    /// The kernel's number for it, which is what the app moves it by.
    kernel_tid: u32,
    smm_run: Option<SmmRun>,
}

impl VcpuThread {
    fn kick(&self) {
        // SAFETY: The threads lock prevents VcpuThreadGuard from unregistering and exiting
        // until pthread_kill returns. SIGUSR1 has a no-op handler without SA_RESTART.
        unsafe {
            let _ = libc::pthread_kill(self.tid, libc::SIGUSR1);
        }
    }
}

struct SampleWaiterGuard<'a>(&'a AtomicU32);

impl Drop for SampleWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Cross-vCPU synchronization coordinator managing `stop()`/`cont()` barriers, `VmClock`
/// freeze/resume, `SIGUSR1` thread kicking, `ExitReason` propagation, and telemetry sampling.
///
/// Decoupled from `VcpuFd` so the full state machine can be unit-tested without `/dev/kvm`.
pub struct KvmVmCoordinator {
    num_vcpus: u32,
    clock: Arc<dyn VmClock>,
    start_gate: Arc<KvmStartGate>,
    pause_requested: AtomicBool,
    shutting_down: AtomicBool,
    sample_gen: AtomicU64,
    sample_waiters: AtomicU32,
    exit_reason: Mutex<Option<ExitReason>>,
    last_saves: OnceLock<Arc<LastSaves>>,
    pause: Mutex<KvmPauseState>,
    parked_cvar: Condvar,
    resume_cvar: Condvar,
    sample_cvar: Condvar,
    threads: Mutex<Vec<Option<VcpuThread>>>,
    smm_enabled: bool,
    smm_flash_range: Option<(u64, u64)>,
    hyperv_handler: Option<Arc<dyn VmbusExitHandler>>,
    smi_pending: Vec<AtomicBool>,
    telemetry: Vec<VcpuTelemetry>,
    sampled_gen: Vec<AtomicU64>,
}

// ---------------------------------------------------------------------------
// Live x86_64 KVM vCPU Manager & Flat `KVM_RUN` Loop
// ---------------------------------------------------------------------------

impl SmiInjector for KvmVmCoordinator {
    fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError> {
        let current = current_vcpu_index();
        let targets = match target {
            SmiTarget::CurrentVcpu => {
                let idx = current.unwrap_or(0);
                if idx >= self.num_vcpus {
                    return Err(VmmError::bad_argument(format!("invalid SMI target vCPU {idx}")));
                }
                idx..idx + 1
            }
            SmiTarget::Broadcast => 0..self.num_vcpus,
        };
        for idx in targets.clone() {
            self.smi_pending[idx as usize].store(true, Ordering::Release);
        }
        for idx in targets {
            if Some(idx) != current {
                self.kick_vcpu(idx);
            }
        }
        // Wake userspace HLT waiters. Release threads before taking pause because
        // join_handles holds pause while looking up registered threads.
        let _guard = self.pause.lock().unwrap_or_else(|e| e.into_inner());
        self.resume_cvar.notify_all();
        Ok(())
    }
}

/// Manages all x86_64 Linux KVM vCPU OS threads (`vcpu-0`, `vcpu-1`, ...).
pub struct KvmVcpuManager {
    coord: Arc<KvmVmCoordinator>,
    handles: Mutex<Vec<(u32, JoinHandle<()>)>>,
}

impl KvmVcpuManager {
    /// Spawn `cfg.num_vcpus` KVM vCPU threads, wait for serialized creation and `vcpu_init`,
    /// and immediately release all vCPUs into guest execution.
    pub fn spawn(
        vm_fd: Arc<VmFd>,
        cfg: KvmVcpuConfig,
        pio: Arc<PioRouter>,
        mmio: Arc<MmioRouter>,
        clock: Arc<dyn VmClock>,
        vcpu_init: Arc<dyn KvmVcpuInit>,
    ) -> Result<Self, VmmError> {
        let (mgr, guard) = Self::spawn_held(vm_fd, cfg, pio, mmio, clock, vcpu_init)?;
        guard.release();
        Ok(mgr)
    }

    /// Spawn `cfg.num_vcpus` KVM vCPU threads, wait for all vCPUs to complete `create_vcpu`,
    /// CPU affinity pinning, and `vcpu_init`, and keep them parked behind [`KvmVcpuStartGuard`]
    /// until [`KvmVcpuStartGuard::release`] is called.
    pub fn spawn_held(
        vm_fd: Arc<VmFd>,
        cfg: KvmVcpuConfig,
        pio: Arc<PioRouter>,
        mmio: Arc<MmioRouter>,
        clock: Arc<dyn VmClock>,
        vcpu_init: Arc<dyn KvmVcpuInit>,
    ) -> Result<(Self, KvmVcpuStartGuard), VmmError> {
        cfg.validate()?;
        install_vcpu_kick_signal_handler()?;

        if let Some(halt_poll_ns) = cfg.halt_poll_ns {
            let advertised = vm_fd.check_extension_raw(KVM_CAP_HALT_POLL as libc::c_ulong) > 0;
            enable_halt_poll_cap(&vm_fd, halt_poll_ns, advertised)?;
        }

        // Establish both drop guards before the first spawn. Any early return or unwind
        // aborts the gate and joins the workers that have already started.
        let mut manager = Self {
            coord: Arc::new(KvmVmCoordinator::from_config(&cfg, clock)),
            handles: Mutex::new(Vec::with_capacity(cfg.num_vcpus as usize)),
        };
        let start_guard = KvmVcpuStartGuard::new(Arc::clone(&manager.coord.start_gate));

        for vcpu_idx in 0..cfg.num_vcpus {
            let vm_t = Arc::clone(&vm_fd);
            let affinity_cpu = cfg.cpu_affinity.get(vcpu_idx as usize).copied().flatten();
            let pio_t = Arc::clone(&pio);
            let mmio_t = Arc::clone(&mmio);
            let init_t = Arc::clone(&vcpu_init);
            let coord_t = Arc::clone(&manager.coord);

            let handle = thread::Builder::new().name(format!("vcpu-{vcpu_idx}")).spawn(move || {
                coord_t.with_vcpu_thread(vcpu_idx, |gate| {
                    vcpu_thread_main(vcpu_idx, vm_t, affinity_cpu, pio_t, mmio_t, init_t, &coord_t, gate);
                });
            })?;
            manager.handles.get_mut().unwrap().push((vcpu_idx, handle));
        }

        manager.coord.start_gate.wait_all_ready(cfg.num_vcpus)?;
        Ok((manager, start_guard))
    }

    /// Synchronously pause all vCPUs via `SIGUSR1` + pause barrier and freeze guest clock.
    pub fn stop(&self) -> Result<(), VmmError> {
        self.coord.stop()
    }

    /// Synchronously pause all vCPUs within `timeout` and freeze guest clock.
    pub fn stop_with_timeout(&self, timeout: Duration) -> Result<(), VmmError> {
        self.coord.stop_with_timeout(timeout)
    }

    /// Restore guest clock and resume all paused vCPUs.
    pub fn cont(&self) -> Result<(), VmmError> {
        self.coord.cont()
    }

    /// Request a VM-wide exit (`PowerOff`, `Reset`, `Quit`, or `Fatal`).
    pub fn request_shutdown(&self, reason: ExitReason) {
        self.coord.request_shutdown(reason);
    }

    /// Join all vCPU threads and return the latched [`ExitReason`].
    pub fn wait(&self) -> ExitReason {
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        self.coord.join_handles(std::mem::take(&mut *handles))
    }

    /// Block until the guest or the host requests a reset. `None` means the VM is ending.
    pub fn wait_for_reset(&self) -> Option<ResetCause> {
        self.coord.wait_for_reset()
    }

    /// Snapshot of VM status.
    pub fn status(&self) -> VmStatus {
        self.coord.status()
    }

    /// Snapshot of KVM acceleration and VM-exit statistics.
    pub fn accel_stats(&self) -> AccelStats {
        self.coord.accel_stats()
    }

    /// Underlying synchronization coordinator.
    #[inline]
    pub fn coordinator(&self) -> &Arc<KvmVmCoordinator> {
        &self.coord
    }
}

impl Drop for KvmVcpuManager {
    fn drop(&mut self) {
        let handles = std::mem::take(self.handles.get_mut().unwrap_or_else(|e| e.into_inner()));
        if !handles.is_empty() {
            self.coord.request_shutdown(ExitReason::Quit);
            self.coord.join_handles(handles);
        }
    }
}
