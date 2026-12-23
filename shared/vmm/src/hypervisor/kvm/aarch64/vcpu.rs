// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 vCPU lifecycle. Only the register and KVM_RUN adapters need an ARM64 host.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::error::VmmError;
use crate::hypervisor::VmClock;
use crate::isv0::VcpuRegAccess;
use crate::psci::ExitReason;
use crate::storage::last_saves::LastSaves;
use crate::traits::{AccelStats, VcpuAccelStats, VmStatus};
use crate::vcpu::{DEFAULT_STOP_TIMEOUT, VcpuTelemetry};

/// SMCCC parameters and return values reside in the guest GPRs. The kernel
/// has already advanced PC when forwarding an HVC or SMC to userspace.
pub trait Arm64HypercallHandler: Send + Sync {
    fn handle(
        &self,
        vcpu_index: u32,
        function: u32,
        smc: bool,
        regs: &mut dyn VcpuRegAccess,
    ) -> Result<(), VmmError>;
}

/// Expand the same per-vCPU host CPU list accepted by the Linux x86 machine.
pub fn arm64_cpu_affinity(spec: &str) -> Result<Vec<Option<usize>>, VmmError> {
    let mut result = Vec::new();
    for token in spec.split(',').map(str::trim) {
        if token == "-" || token.eq_ignore_ascii_case("auto") || token.eq_ignore_ascii_case("none") {
            result.push(None);
            continue;
        }
        let parse = |s: &str| {
            s.trim()
                .parse::<usize>()
                .ok()
                .filter(|&cpu| cpu < libc::CPU_SETSIZE as usize)
                .ok_or_else(|| VmmError::bad_argument(format!("invalid host CPU '{s}'")))
        };
        if let Some((lo, hi)) = token.split_once('-') {
            let (lo, hi) = (parse(lo)?, parse(hi)?);
            if lo > hi {
                return Err(VmmError::bad_argument("inverted host CPU range"));
            }
            result.extend((lo..=hi).map(Some));
        } else {
            result.push(Some(parse(token)?));
        }
    }
    Ok(result)
}

const REKICK: Duration = Duration::from_millis(10);

#[derive(Default)]
struct Worker {
    tid: Option<libc::pthread_t>,
    /// The kernel's number for the thread, which is what the app moves it by. Of no meaning without `tid`.
    kernel_tid: u32,
    parked: bool,
}

struct RunState {
    workers: Vec<Worker>,
    snapshot: Option<u64>,
    exit: Option<ExitReason>,
}

impl RunState {
    fn kick(&self) {
        for worker in &self.workers {
            if let Some(tid) = worker.tid
                && !worker.parked
            {
                // SAFETY: the coordinator mutex protects registration through thread exit.
                unsafe {
                    libc::pthread_kill(tid, libc::SIGUSR1);
                }
            }
        }
    }
}

extern "C" fn interrupt_run(_: libc::c_int) {}

fn install_kick() -> Result<(), VmmError> {
    // SAFETY: a no-op handler without SA_RESTART lets SIGUSR1 interrupt KVM_RUN.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = interrupt_run as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn prepare_thread(cpu: Option<usize>) -> Result<(), VmmError> {
    // SAFETY: the initialized signal mask and optional CPU set apply only to this calling thread.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR1);
        let rc = libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc).into());
        }
        if let Some(cpu) = cpu {
            if cpu >= libc::CPU_SETSIZE as usize {
                return Err(VmmError::bad_argument("host CPU out of range"));
            }
            let mut mask: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut mask);
            libc::CPU_SET(cpu, &mut mask);
            if libc::sched_setaffinity(0, std::mem::size_of_val(&mask), &mask) != 0 {
                return Err(io::Error::last_os_error().into());
            }
        }
    }
    Ok(())
}

/// The atomic flag is the entire fast-path cost of pause and shutdown. A worker
/// drops its vCPU lock before acknowledging a pause, permitting ONE_REG access.
pub struct Arm64KvmCoordinator {
    interrupted: AtomicBool,
    transition: Mutex<()>,
    state: Mutex<RunState>,
    changed: Condvar,
    clock: Arc<dyn VmClock>,
    telemetry: Vec<VcpuTelemetry>,
    last_saves: OnceLock<Arc<LastSaves>>,
}

impl Arm64KvmCoordinator {
    pub fn new(count: u32, clock: Arc<dyn VmClock>) -> Self {
        Self {
            interrupted: AtomicBool::new(false),
            transition: Mutex::new(()),
            state: Mutex::new(RunState {
                workers: (0..count).map(|_| Worker::default()).collect(),
                snapshot: None,
                exit: None,
            }),
            changed: Condvar::new(),
            clock,
            telemetry: (0..count).map(|_| VcpuTelemetry::default()).collect(),
            last_saves: OnceLock::new(),
        }
    }

    pub fn clock(&self) -> &Arc<dyn VmClock> {
        &self.clock
    }

    pub fn status(&self) -> VmStatus {
        let state = self.state.lock().unwrap();
        let paused = state.snapshot.is_some();
        VmStatus {
            running: state.exit.is_none() && !paused,
            paused,
            online_vcpus: state.workers.iter().filter(|w| w.tid.is_some()).count() as u32,
            total_vcpus: state.workers.len() as u32,
            exit_reason: state.exit.as_ref().map(ExitReason::as_label),
        }
    }

    /// Each vCPU's thread by its number in this process's PID namespace, or `None` while any has none.
    pub fn vcpu_thread_ids(&self) -> Option<Vec<u32>> {
        let state = self.state.lock().unwrap();
        state.workers.iter().map(|worker| worker.tid.map(|_| worker.kernel_tid)).collect()
    }

    pub fn accel_stats(&self) -> AccelStats {
        let state = self.state.lock().unwrap();
        let vcpus = state
            .workers
            .iter()
            .enumerate()
            .map(|(i, w)| VcpuAccelStats {
                vcpu_index: i as u32,
                online: w.tid.is_some(),
                exits: self.telemetry[i].load_exit_counts(),
                ..Default::default()
            })
            .collect();
        AccelStats {
            vcpus,
            online_vcpus: state.workers.iter().filter(|w| w.tid.is_some()).count() as u32,
            total_vcpus: state.workers.len() as u32,
            ..Default::default()
        }
    }

    /// From the end on, whoever asks for it, `saves` has its time limit. One of the vCPUs may be waiting for a
    /// disk that never answers, and nobody would end the machine otherwise.
    #[cfg(any(test, target_arch = "aarch64"))]
    pub(crate) fn limit_the_end(&self, saves: Arc<LastSaves>) {
        let _ = self.last_saves.set(saves);
    }

    pub fn request_shutdown(&self, reason: ExitReason) {
        if let Some(saves) = self.last_saves.get() {
            saves.end_is_asked();
        }
        let mut state = self.state.lock().unwrap();
        state.exit.get_or_insert(reason);
        self.interrupted.store(true, Ordering::Release);
        self.changed.notify_all();
        state.kick();
    }

    pub fn stop(&self) -> Result<(), VmmError> {
        let _transition = self.transition.lock().unwrap();
        let deadline = Instant::now() + DEFAULT_STOP_TIMEOUT;
        let mut state = self.state.lock().unwrap();
        if state.exit.is_some() {
            return Err(VmmError::Busy);
        }
        if state.snapshot.is_some() {
            return Ok(());
        }
        self.interrupted.store(true, Ordering::Release);
        // Repeat the signal to cover a kick delivered between checking the flag and KVM_RUN.
        while state.workers.iter().any(|w| !w.parked) && state.exit.is_none() && Instant::now() < deadline {
            state.kick();
            state = self.changed.wait_timeout(state, REKICK).unwrap().0;
        }
        if state.exit.is_some() {
            return Err(VmmError::Busy);
        }
        let result = if state.workers.iter().all(|w| w.parked) {
            self.clock.pause_clock()
        } else {
            Err(VmmError::Busy)
        };
        match result {
            Ok(ticks) => {
                state.snapshot = Some(ticks);
                Ok(())
            }
            Err(err) => {
                self.interrupted.store(false, Ordering::Release);
                self.changed.notify_all();
                Err(err)
            }
        }
    }

    pub fn cont(&self) -> Result<(), VmmError> {
        let _transition = self.transition.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if state.exit.is_some() {
            return Err(VmmError::Busy);
        }
        if let Some(ticks) = state.snapshot {
            // Keep every worker parked if even one restore fails. A retry is safe.
            self.clock.resume_clock(ticks)?;
            state.snapshot = None;
            self.interrupted.store(false, Ordering::Release);
            self.changed.notify_all();
        }
        Ok(())
    }

    fn wait_for_run(&self, index: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.interrupted.load(Ordering::Acquire) {
            state.workers[index].parked = true;
            self.changed.notify_all();
            while self.interrupted.load(Ordering::Acquire) && state.exit.is_none() {
                state = self.changed.wait(state).unwrap();
            }
            state.workers[index].parked = false;
        }
        state.exit.is_none()
    }

    /// A failed assertion must also wake parked workers before the scope joins.
    #[cfg(test)]
    pub(crate) fn with_test_workers(&self, actions: impl FnOnce()) -> ExitReason {
        std::thread::scope(|scope| {
            let runner = scope.spawn(|| {
                self.run_workers(&[], |_, interrupted, _| {
                    while !interrupted.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    Ok(None)
                })
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(actions));
            self.request_shutdown(ExitReason::Quit);
            let reason = runner.join().unwrap().unwrap();
            if let Err(payload) = result {
                std::panic::resume_unwind(payload);
            }
            reason
        })
    }

    /// Each invocation of the callback owns the vCPU until a kick or terminal exit.
    /// Scoped threads guarantee that the VM and its mappings outlive all KVM_RUNs.
    pub fn run_workers<F>(&self, affinity: &[Option<usize>], run: F) -> Result<ExitReason, VmmError>
    where
        F: Fn(usize, &AtomicBool, &VcpuTelemetry) -> Result<Option<ExitReason>, VmmError> + Sync,
    {
        if self.telemetry.is_empty() {
            return Err(VmmError::bad_argument("no ARM64 vCPUs"));
        }
        install_kick()?;
        std::thread::scope(|scope| {
            let run = &run;
            for (index, stats) in self.telemetry.iter().enumerate() {
                let cpu = affinity.get(index).copied().flatten();
                let spawn = std::thread::Builder::new().name(format!("kvm-arm-{index}")).spawn_scoped(
                    scope,
                    move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            prepare_thread(cpu)?;
                            {
                                let mut state = self.state.lock().unwrap();
                                // SAFETY: registered only while this thread is alive.
                                state.workers[index].tid = Some(unsafe { libc::pthread_self() });
                                // SAFETY: gettid takes nothing and always succeeds.
                                state.workers[index].kernel_tid = unsafe { libc::gettid() }.unsigned_abs();
                                self.changed.notify_all();
                            }
                            while self.wait_for_run(index) {
                                if let Some(reason) = run(index, &self.interrupted, stats)? {
                                    return Ok::<_, VmmError>(Some(reason));
                                }
                            }
                            Ok(None)
                        }));
                        match result {
                            Ok(Ok(Some(reason))) => self.request_shutdown(reason),
                            Ok(Ok(None)) => {}
                            Ok(Err(err)) => {
                                self.request_shutdown(ExitReason::Fatal(format!("vCPU {index}: {err}")))
                            }
                            Err(_) => {
                                self.request_shutdown(ExitReason::Fatal(format!("vCPU {index} panicked")))
                            }
                        }
                        self.state.lock().unwrap().workers[index].tid = None;
                        self.changed.notify_all();
                    },
                );
                if let Err(err) = spawn {
                    self.request_shutdown(ExitReason::Fatal(format!("spawn ARM64 vCPU: {err}")));
                    break;
                }
            }
            let mut state = self.state.lock().unwrap();
            while state.exit.is_none() {
                state = self.changed.wait(state).unwrap();
            }
            while state.workers.iter().any(|w| w.tid.is_some()) {
                state.kick();
                state = self.changed.wait_timeout(state, REKICK).unwrap().0;
            }
            Ok(state.exit.clone().unwrap())
        })
    }
}

#[cfg(target_arch = "aarch64")]
pub use live::*;

#[cfg(target_arch = "aarch64")]
mod live {
    use super::super::{
        Arm64RegAccess, Arm64RegId as R, Arm64VcpuInitPlan, Arm64VirtualCounter, Arm64VtimerTracker,
        KvmVgicV3Its, PMU_V3, SVE, emulate_kvm_arm_nisv,
    };
    use super::*;
    use crate::arch::aarch64::kvm_layout::Arm64VgicLayout;
    use crate::hypervisor::kvm::{KvmVm, kvm_err};
    use crate::isv0::Stage1MmuState;
    use crate::layout::INTID_PMU;
    use crate::mem::GuestPhysReader;
    use crate::mmio::MmioRouter;
    use kvm_bindings::{
        KVM_ARM_VCPU_PMU_V3_CTRL, KVM_ARM_VCPU_PMU_V3_INIT, KVM_ARM_VCPU_PMU_V3_IRQ, KVM_ARM_VCPU_SVE,
        KVM_CAP_ARM_NISV_TO_USER, KVM_EXIT_ARM_NISV, KVM_HYPERCALL_EXIT_SMC, KVM_SYSTEM_EVENT_RESET,
        KVM_SYSTEM_EVENT_SHUTDOWN, kvm_device_attr, kvm_enable_cap, kvm_vcpu_init,
    };
    use kvm_ioctls::{VcpuExit, VcpuFd, VmFd};

    pub struct KvmArm64RegAccess<'a>(pub &'a VcpuFd);
    impl KvmArm64RegAccess<'_> {
        fn read(&self, id: u64) -> Result<u64, VmmError> {
            let mut data = [0; 8];
            self.0.get_one_reg(id, &mut data).map_err(kvm_err)?;
            Ok(u64::from_ne_bytes(data))
        }
        fn write(&self, id: u64, val: u64) -> Result<(), VmmError> {
            self.0.set_one_reg(id, &val.to_ne_bytes()).map(|_| ()).map_err(kvm_err)
        }
        fn sp(&self) -> Result<u64, VmmError> {
            Ok(if self.read(R::PSTATE)? & 1 == 0 { R::SP_EL0 } else { R::SP_EL1 })
        }
    }

    impl Arm64RegAccess for KvmArm64RegAccess<'_> {
        fn read_pc(&self) -> Result<u64, VmmError> {
            self.read(R::PC)
        }
        fn write_pc(&mut self, pc: u64) -> Result<(), VmmError> {
            self.write(R::PC, pc)
        }
    }

    impl VcpuRegAccess for KvmArm64RegAccess<'_> {
        fn read_gpr(&self, i: u8) -> Result<u64, VmmError> {
            if i == 31 {
                return Ok(0);
            }
            self.read(R::gpr(i).ok_or(VmmError::IllegalGuestState)?)
        }
        fn write_gpr(&mut self, i: u8, val: u64) -> Result<(), VmmError> {
            if i == 31 {
                return Ok(());
            }
            self.write(R::gpr(i).ok_or(VmmError::IllegalGuestState)?, val)
        }
        fn read_base(&self, i: u8) -> Result<u64, VmmError> {
            if i == 31 { self.read(self.sp()?) } else { self.read_gpr(i) }
        }
        fn write_base(&mut self, i: u8, val: u64) -> Result<(), VmmError> {
            if i == 31 { self.write(self.sp()?, val) } else { self.write_gpr(i, val) }
        }
        fn read_simd(&self, i: u8) -> Result<[u8; 16], VmmError> {
            let mut data = [0; 16];
            let id = R::simd(i).ok_or(VmmError::IllegalGuestState)?;
            if let Err(e) = self.0.get_one_reg(id, &mut data) {
                if e.errno() != libc::ENOENT && e.errno() != libc::EINVAL {
                    return Err(kvm_err(e));
                }
                // SVE-enabled guests expose Z registers instead of the FPSIMD bank.
                let mut z = [0; 256];
                self.0.get_one_reg(R::sve_zreg(i), &mut z).map_err(kvm_err)?;
                data.copy_from_slice(&z[..16]);
            }
            Ok(data)
        }
        fn write_simd(&mut self, i: u8, val: [u8; 16]) -> Result<(), VmmError> {
            let id = R::simd(i).ok_or(VmmError::IllegalGuestState)?;
            if let Err(e) = self.0.set_one_reg(id, &val) {
                if e.errno() != libc::ENOENT && e.errno() != libc::EINVAL {
                    return Err(kvm_err(e));
                }
                let mut z = [0; 256];
                z[..16].copy_from_slice(&val);
                self.0.set_one_reg(R::sve_zreg(i), &z).map_err(kvm_err)?;
            }
            Ok(())
        }
    }

    pub fn init_arm64_vcpu(vm: &VmFd, vcpu: &VcpuFd, plan: Arm64VcpuInitPlan) -> Result<(), VmmError> {
        let mut target = kvm_vcpu_init::default();
        vm.get_preferred_target(&mut target).map_err(kvm_err)?;
        target.features[0] |= plan.features;
        vcpu.vcpu_init(&target).map_err(kvm_err)?;
        if plan.features & SVE != 0 {
            vcpu.vcpu_finalize(&(KVM_ARM_VCPU_SVE as i32)).map_err(kvm_err)?;
        }
        // Keep KVM_ARM_VCPU_INIT's clustered MPIDR_EL1, mirrored in the DT and MADT.
        if plan.index == 0 {
            let regs = KvmArm64RegAccess(vcpu);
            regs.write(R::PSTATE, 0x3c5)?; // EL1h with DAIF masked
            regs.write(R::PC, plan.entry_pc)?;
            regs.write(R::X0, plan.boot_x0)?;
            for i in 1..=3 {
                regs.write(R::gpr(i).unwrap(), 0)?;
            }
        }
        Ok(())
    }

    fn init_pmu(vcpu: &VcpuFd) -> Result<(), VmmError> {
        let irq = INTID_PMU;
        for (attr, addr) in
            [(KVM_ARM_VCPU_PMU_V3_IRQ, std::ptr::from_ref(&irq) as u64), (KVM_ARM_VCPU_PMU_V3_INIT, 0)]
        {
            vcpu.set_device_attr(&kvm_device_attr {
                group: KVM_ARM_VCPU_PMU_V3_CTRL,
                attr: u64::from(attr),
                addr,
                flags: 0,
            })
            .map_err(kvm_err)?;
        }
        Ok(())
    }

    pub fn handle_arm_nisv_exit(
        vcpu: &mut VcpuFd,
        phys: &dyn GuestPhysReader,
        mmio: &MmioRouter,
    ) -> Result<(), VmmError> {
        let run = vcpu.get_kvm_run();
        if run.exit_reason != KVM_EXIT_ARM_NISV {
            return Err(VmmError::IllegalGuestState);
        }
        // SAFETY: KVM_EXIT_ARM_NISV selects the arm_nisv member of the run union.
        let fault = unsafe { run.__bindgen_anon_1.arm_nisv };
        let mut regs = KvmArm64RegAccess(vcpu);
        let mmu = Stage1MmuState {
            sctlr_el1: regs.read(R::SCTLR_EL1)?,
            tcr_el1: regs.read(R::TCR_EL1)?,
            ttbr0_el1: regs.read(R::TTBR0_EL1)?,
            ttbr1_el1: regs.read(R::TTBR1_EL1)?,
        };
        emulate_kvm_arm_nisv(fault.esr_iss, fault.fault_ipa, &mmu, phys, mmio, &mut regs)
    }

    struct VcpuBank(Vec<Mutex<VcpuFd>>);
    impl Arm64VirtualCounter for VcpuBank {
        fn read_ticks(&self) -> Result<u64, VmmError> {
            let vcpu = self.0[0].try_lock().map_err(|_| VmmError::Busy)?;
            KvmArm64RegAccess(&vcpu).read(R::KVM_REG_ARM_TIMER_CNT)
        }
        fn restore_ticks(&self, ticks: u64) -> Result<(), VmmError> {
            for cpu in &self.0 {
                let vcpu = cpu.try_lock().map_err(|_| VmmError::Busy)?;
                KvmArm64RegAccess(&vcpu).write(R::KVM_REG_ARM_TIMER_CNT, ticks)?;
            }
            Ok(())
        }
    }

    pub struct Arm64KvmVcpuManager {
        bank: Arc<VcpuBank>,
        coordinator: Arc<Arm64KvmCoordinator>,
        _devices: KvmVgicV3Its,
        pub hypercall: Option<Arc<dyn Arm64HypercallHandler>>,
    }

    impl Arm64KvmVcpuManager {
        pub fn new(
            vm: &KvmVm,
            layout: Arm64VgicLayout,
            plans: &[Arm64VcpuInitPlan],
        ) -> Result<Self, VmmError> {
            let fd = vm.vm_fd();
            let count = plans.len() as u32;
            layout.validate(count)?;
            if !vm.caps().device_ctrl {
                return Err(VmmError::unsupported("KVM device control is required for GICv3"));
            }
            if vm.kvm().check_extension_raw(KVM_CAP_ARM_NISV_TO_USER.into()) > 0 {
                fd.enable_cap(&kvm_enable_cap { cap: KVM_CAP_ARM_NISV_TO_USER, ..Default::default() })
                    .map_err(kvm_err)?;
            }
            let mut cpus = Vec::with_capacity(plans.len());
            for (index, &plan) in plans.iter().enumerate() {
                if plan.index as usize != index {
                    return Err(VmmError::bad_argument("non-contiguous vCPU indices"));
                }
                let cpu = fd.create_vcpu(u64::from(plan.index)).map_err(kvm_err)?;
                init_arm64_vcpu(fd, &cpu, plan)?;
                cpus.push(cpu);
            }
            let devices = KvmVgicV3Its::create(fd, layout, count)?;
            // This VM capability depends on the instantiated interrupt controller.
            // KvmVm's startup snapshot predates creation of the ITS.
            if !fd.check_extension(kvm_ioctls::Cap::MsiDevid) {
                return Err(VmmError::unsupported("KVM ITS requires MSI DeviceID support"));
            }
            for (cpu, plan) in cpus.iter().zip(plans) {
                if plan.features & PMU_V3 != 0 {
                    init_pmu(cpu)?;
                }
            }
            let frequency = KvmArm64RegAccess(&cpus[0]).read(R::CNTFRQ_EL0).unwrap_or_else(|_| {
                // CNTFRQ_EL0 is invariant and absent from some kernels' one-reg lists.
                let hz: u64;
                // SAFETY: CNTFRQ_EL0 is a read-only, EL0-accessible architectural register.
                unsafe {
                    core::arch::asm!("mrs {}, cntfrq_el0",out(reg) hz,options(nomem,nostack,preserves_flags));
                }
                hz
            });
            let bank = Arc::new(VcpuBank(cpus.into_iter().map(Mutex::new).collect()));
            let clock = Arc::new(Arm64VtimerTracker::new(frequency, bank.clone())?);
            Ok(Self {
                bank,
                coordinator: Arc::new(Arm64KvmCoordinator::new(count, clock)),
                _devices: devices,
                hypercall: None,
            })
        }

        pub fn coordinator(&self) -> &Arc<Arm64KvmCoordinator> {
            &self.coordinator
        }

        pub fn run(
            &self,
            phys: &dyn GuestPhysReader,
            mmio: &MmioRouter,
            affinity: &[Option<usize>],
        ) -> Result<ExitReason, VmmError> {
            self.coordinator.run_workers(affinity, |index, interrupted, stats| {
                let mut cpu = self.bank.0[index].lock().unwrap();
                while !interrupted.load(Ordering::Acquire) {
                    match cpu.run() {
                        Ok(VcpuExit::MmioRead(addr, data)) => {
                            stats.mmio_isv1.fetch_add(1, Ordering::Relaxed);
                            let val = mmio.read(addr, data.len()).unwrap_or(0);
                            data.copy_from_slice(&val.to_le_bytes()[..data.len()]);
                        }
                        Ok(VcpuExit::MmioWrite(addr, data)) => {
                            stats.mmio_isv1.fetch_add(1, Ordering::Relaxed);
                            let mut bytes = [0; 8];
                            bytes[..data.len()].copy_from_slice(data);
                            mmio.write(addr, data.len(), u64::from_le_bytes(bytes));
                        }
                        // kvm-ioctls 0.25 does not expose a typed ArmNisv variant.
                        Ok(VcpuExit::Unsupported(KVM_EXIT_ARM_NISV)) => {
                            stats.mmio_isv0.fetch_add(1, Ordering::Relaxed);
                            handle_arm_nisv_exit(&mut cpu, phys, mmio)?;
                        }
                        Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_SHUTDOWN, _)) | Ok(VcpuExit::Shutdown) => {
                            return Ok(Some(ExitReason::PowerOff));
                        }
                        Ok(VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_RESET, _)) => {
                            return Ok(Some(ExitReason::Reset));
                        }
                        Ok(VcpuExit::Hypercall(call)) => {
                            let nr = call.nr as u32;
                            // kvm-ioctls names the low 32 bits of hypercall.flags 'longmode'.
                            let smc = call.longmode & KVM_HYPERCALL_EXIT_SMC != 0;
                            let counter = if smc { &stats.smc } else { &stats.hvc };
                            counter.fetch_add(1, Ordering::Relaxed);
                            let mut regs = KvmArm64RegAccess(&cpu);
                            if let Some(handler) = &self.hypercall {
                                handler.handle(index as u32, nr, smc, &mut regs)?;
                            } else {
                                regs.write_gpr(0, u64::MAX)?;
                            }
                        }
                        Ok(VcpuExit::Intr) => {}
                        Err(e) if matches!(e.errno(), libc::EINTR | libc::EAGAIN) => {}
                        Err(e) => return Err(kvm_err(e)),
                        Ok(other) => {
                            return Err(VmmError::hypervisor(format!("unexpected ARM64 KVM exit {other:?}")));
                        }
                    }
                }
                Ok(None)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    #[derive(Default)]
    struct Clock(AtomicU64, AtomicBool);
    impl VmClock for Clock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            Ok(self.0.fetch_add(1, Ordering::SeqCst))
        }
        fn resume_clock(&self, ticks: u64) -> Result<(), VmmError> {
            assert_eq!(self.0.load(Ordering::SeqCst), ticks + 1);
            if self.1.swap(false, Ordering::SeqCst) { Err(VmmError::Busy) } else { Ok(()) }
        }
        fn clock_offset(&self) -> u64 {
            0
        }
    }

    #[test]
    fn host_worker_barrier_keeps_cpus_parked_on_restore_error() {
        let clock = Arc::new(Clock::default());
        let coord = Arm64KvmCoordinator::new(2, clock.clone());
        let exit = coord.with_test_workers(|| {
            coord.stop().unwrap();
            coord.stop().unwrap();
            assert!(coord.status().paused);
            assert_eq!(coord.status().online_vcpus, 2);
            clock.1.store(true, Ordering::SeqCst);
            assert!(coord.cont().is_err());
            assert!(coord.status().paused);
            coord.cont().unwrap();
            assert!(!coord.status().paused);
            coord.stop().unwrap();
            assert_eq!(clock.0.load(Ordering::SeqCst), 2);
            coord.request_shutdown(ExitReason::Reset);
            coord.request_shutdown(ExitReason::Quit);
        });
        assert_eq!(exit, ExitReason::Reset);
        assert_eq!(coord.status().online_vcpus, 0);
    }

    #[test]
    fn a_guest_that_powers_off_starts_the_time_limit_for_the_last_saves() {
        let coord = Arm64KvmCoordinator::new(1, Arc::new(Clock::default()));
        let saves = LastSaves::nothing();
        coord.limit_the_end(Arc::clone(&saves));
        assert!(!saves.is_asked());
        coord.request_shutdown(ExitReason::PowerOff);
        assert!(saves.is_asked());
    }

    #[test]
    fn affinity_accepts_linux_cpu_lists() {
        assert_eq!(arm64_cpu_affinity("0,-,2-3,auto").unwrap(), vec![Some(0), None, Some(2), Some(3), None]);
        for invalid in ["3-2", "", ",2", "1,,3", "10000000"] {
            assert!(arm64_cpu_affinity(invalid).is_err());
        }
    }
}
