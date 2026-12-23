// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What is done with all vCPUs together: pausing, stopping, counting.

use super::*;

impl KvmVmCoordinator {
    pub fn new(num_vcpus: u32, clock: Arc<dyn VmClock>) -> Self {
        Self::from_config(&KvmVcpuConfig { num_vcpus, ..Default::default() }, clock)
    }

    pub(in super::super) fn from_config(cfg: &KvmVcpuConfig, clock: Arc<dyn VmClock>) -> Self {
        let num_vcpus = cfg.num_vcpus;
        let n = num_vcpus as usize;
        let telemetry = (0..n).map(|_| VcpuTelemetry::default()).collect();
        let sampled_gen = (0..n).map(|_| AtomicU64::new(0)).collect();
        Self {
            num_vcpus,
            clock,
            start_gate: Arc::new(KvmStartGate::new()),
            pause_requested: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            sample_gen: AtomicU64::new(0),
            sample_waiters: AtomicU32::new(0),
            exit_reason: Mutex::new(None),
            last_saves: OnceLock::new(),
            pause: Mutex::new(KvmPauseState {
                paused: false,
                peer_quiesced: false,
                quiesce_caller: None,
                paused_clock_ns: None,
                parked: vec![true; n],
                exited: vec![false; n],
                reset: None,
                reload: vec![false; n],
                reload_error: None,
            }),
            parked_cvar: Condvar::new(),
            resume_cvar: Condvar::new(),
            sample_cvar: Condvar::new(),
            threads: Mutex::new((0..n).map(|_| None).collect()),
            smm_enabled: cfg.smm_enabled,
            smm_flash_range: cfg.smm_flash_range,
            hyperv_handler: cfg.hyperv_handler.clone(),
            smi_pending: (0..n).map(|_| AtomicBool::new(false)).collect(),
            telemetry,
            sampled_gen,
        }
    }

    #[inline]
    pub const fn num_vcpus(&self) -> u32 {
        self.num_vcpus
    }

    #[inline]
    pub fn is_paused(&self) -> bool {
        self.pause_requested.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    #[inline]
    pub(in super::super) fn in_flash(&self, addr: u64) -> bool {
        self.smm_enabled
            && self.smm_flash_range.is_some_and(|(base, len)| addr >= base && addr < base.saturating_add(len))
    }

    #[inline]
    pub(in super::super) fn with_exit_context(&self, idx: u32, in_smm: bool, dispatch: impl FnOnce()) {
        if self.smm_enabled {
            with_vcpu_smm_context(idx, in_smm, dispatch);
        } else {
            dispatch();
        }
    }

    pub(in super::super) fn dispatch_hyperv_exit(
        &self,
        vcpu_idx: u32,
        exit: &mut kvm_hyperv_exit,
        longmode: bool,
    ) -> Result<(), VmmError> {
        match exit.type_ {
            KVM_EXIT_HYPERV_SYNIC => {
                if let Some(handler) = &self.hyperv_handler {
                    // SAFETY: KVM_EXIT_HYPERV_SYNIC selects the synic member.
                    let synic = unsafe { exit.u.synic };
                    let update = SynicMsrUpdate {
                        vcpu_idx,
                        msr: synic.msr,
                        control: synic.control,
                        evt_page: synic.evt_page,
                        msg_page: synic.msg_page,
                    };
                    self.with_exit_context(vcpu_idx, false, || handler.on_synic_msr(update));
                }
            }
            KVM_EXIT_HYPERV_HCALL => {
                // SAFETY: KVM_EXIT_HYPERV_HCALL selects hcall. KVM consumes
                // result from this same run mapping on the next KVM_RUN.
                let hcall = unsafe { &mut exit.u.hcall };
                if let Some(handler) = &self.hyperv_handler {
                    let info = HypercallInfo {
                        vcpu_idx,
                        input: hcall.input,
                        params: hcall.params,
                        longmode,
                        signal_event_inlined: true,
                    };
                    self.with_exit_context(vcpu_idx, false, || hcall.result = handler.on_hypercall(info));
                } else {
                    hcall.result = u64::from(HV_STATUS_INVALID_HYPERCALL_CODE);
                }
            }
            kind => return Err(VmmError::unsupported(format!("KVM_EXIT_HYPERV subtype {kind}"))),
        }
        Ok(())
    }

    /// Run the owning thread's initialization and execution under the same registration.
    pub(in super::super) fn with_vcpu_thread<T>(
        &self,
        vcpu_idx: u32,
        run: impl FnOnce(&KvmStartGate) -> T,
    ) -> T {
        let _guard = VcpuThreadGuard::new(self, vcpu_idx);
        unblock_sigusr1_on_current_thread();
        run(&self.start_gate)
    }

    /// Deliver `SIGUSR1` to every live vCPU thread while holding `threads` so no thread can exit
    /// concurrently with `pthread_kill`.
    pub fn kick_all_vcpus(&self) {
        self.kick_other_vcpus(None);
    }

    /// Deliver `SIGUSR1` to every live vCPU thread except `exclude`.
    pub fn kick_other_vcpus(&self, exclude: Option<u32>) {
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, thread) in threads.iter().enumerate() {
            if exclude == Some(idx as u32) {
                continue;
            }
            if let Some(thread) = thread {
                thread.kick();
            }
        }
    }

    pub(in super::super) fn register_smm_run(
        &self,
        vcpu_idx: u32,
        fd: &impl AsRawFd,
        size: usize,
    ) -> Result<(), VmmError> {
        let run = SmmRun::map(fd, size)?;
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        threads[vcpu_idx as usize].as_mut().expect("registered vCPU").smm_run = Some(run);
        Ok(())
    }

    pub(super) fn kick_vcpu(&self, vcpu_idx: u32) {
        let i = vcpu_idx as usize;
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(thread) = &threads[i]
            && self.smi_pending[i].load(Ordering::Acquire)
        {
            // SIGUSR1 interrupts an active ioctl. immediate_exit covers a signal delivered
            // between the pending check and KVM_RUN. Don't re-arm a consumed request.
            if let Some(run) = &thread.smm_run {
                run.set_immediate_exit(1);
            }
            thread.kick();
        }
    }

    /// Consume a coalesced request on the owning vCPU thread before its next KVM_RUN.
    #[inline]
    pub(in super::super) fn take_smi_pending(&self, vcpu_idx: u32) -> bool {
        let i = vcpu_idx as usize;
        let pending = &self.smi_pending[i];
        if !pending.load(Ordering::Acquire) {
            return false;
        }
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = threads[i].as_ref().and_then(|thread| thread.smm_run.as_ref()) {
            run.set_immediate_exit(0);
        }
        pending.swap(false, Ordering::AcqRel)
    }

    pub(super) fn set_pause_exit(&self, vcpu_idx: u32, vcpu: &mut VcpuFd, value: u8) {
        // Serialize writes to this byte with remote SMI kicks. A pending SMI is checked
        // again before every run, including after leaving the pause barrier.
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = threads[vcpu_idx as usize].as_ref().and_then(|thread| thread.smm_run.as_ref()) {
            run.set_immediate_exit(value);
        } else {
            // Without SMM only the owning vCPU can write immediate_exit.
            vcpu.set_kvm_immediate_exit(value);
        }
    }

    /// Transition `vcpu_idx` from initial startup-parked state into active guest execution,
    /// honoring any `stop()` or peer-quiesce barrier that arrived before `guard.release()`.
    pub fn enter_running(&self, vcpu_idx: u32) {
        let mut st = self.pause.lock().unwrap();
        // A reset needs this thread's cooperation. The run loop parks it again.
        while st.should_park(vcpu_idx) && st.reset.is_none() && !self.is_shutting_down() {
            st = self.resume_cvar.wait(st).unwrap();
        }
        if !self.is_shutting_down()
            && let Some(slot) = st.parked.get_mut(vcpu_idx as usize)
        {
            *slot = false;
        }
    }

    /// Mark `vcpu_idx` as exited so `stop()` and telemetry sampling never block on finished threads.
    pub fn mark_exited(&self, vcpu_idx: u32) {
        let mut st = self.pause.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = st.exited.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
    }

    /// Park `vcpu_idx` if a host `stop()` pause or peer-quiesce barrier is active, returning
    /// `true` if the vCPU parked.
    pub fn wait_if_paused(&self, vcpu_idx: u32) -> bool {
        if !self.pause_requested.load(Ordering::Acquire) {
            return false;
        }
        let mut st = self.pause.lock().unwrap();
        if !st.should_park(vcpu_idx) {
            return false;
        }
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
        let i = vcpu_idx as usize;
        while st.should_park(vcpu_idx) && !st.reload[i] && !self.is_shutting_down() {
            st = self.resume_cvar.wait(st).unwrap();
        }
        // Reloading runs no guest code, so a concurrent stop() may still count on this vCPU.
        st.parked[i] = st.reload[i];
        true
    }

    /// Park a halted vCPU (used only when `VcpuExit::Hlt` exits to userspace without in-kernel
    /// IRQCHIP) until an SMI or shutdown, remaining compatible with synchronous `stop()` barriers.
    /// Returns `false` when the VM is shutting down.
    pub fn wait_on_hlt(&self, vcpu_idx: u32) -> bool {
        let mut st = self.pause.lock().unwrap();
        if let Some(slot) = st.parked.get_mut(vcpu_idx as usize) {
            *slot = true;
        }
        self.parked_cvar.notify_all();
        self.sample_cvar.notify_all();
        while !self.is_shutting_down() {
            if st.reset.is_some() {
                // Stay parked. The run loop goes straight back to the barrier.
                return true;
            }
            if self.smm_enabled
                && !st.should_park(vcpu_idx)
                && self.smi_pending[vcpu_idx as usize].load(Ordering::Acquire)
            {
                st.parked[vcpu_idx as usize] = false;
                return true;
            }
            st = self.resume_cvar.wait(st).unwrap();
        }
        false
    }

    /// Synchronously park all peer vCPUs (excluding the calling vCPU, if any) while a live
    /// memory-slot boundary transition (such as a Q35 TSEG resize) runs.
    ///
    /// Leaves peers running if this method returns an error, and composes without deadlock with
    /// concurrent host `stop()`/`cont()` barriers.
    pub fn pause_peers(&self) -> Result<(), VmmError> {
        self.pause_peers_with_kick(DEFAULT_STOP_TIMEOUT, current_vcpu_index(), |exclude| {
            self.kick_other_vcpus(exclude);
        })
    }

    /// Testable core of [`Self::pause_peers`] with an injectable timeout, caller index, and kick.
    pub fn pause_peers_with_kick<F>(
        &self,
        timeout: Duration,
        caller: Option<u32>,
        mut kick: F,
    ) -> Result<(), VmmError>
    where
        F: FnMut(Option<u32>),
    {
        if self.is_shutting_down() {
            return Err(VmmError::Busy);
        }

        {
            let mut st = self.pause.lock().unwrap();
            if st.peer_quiesced {
                return Err(VmmError::Busy);
            }
            st.peer_quiesced = true;
            st.quiesce_caller = caller;
            self.pause_requested.store(true, Ordering::Release);
            if st.all_peers_parked(self.num_vcpus, caller) {
                return Ok(());
            }
        }

        let deadline = Instant::now() + timeout;
        loop {
            kick(caller);

            let mut st = self.pause.lock().unwrap();
            if !st.peer_quiesced || self.is_shutting_down() {
                st.peer_quiesced = false;
                st.quiesce_caller = None;
                self.pause_requested.store(st.any_barrier(), Ordering::Release);
                self.resume_cvar.notify_all();
                return Err(VmmError::Busy);
            }
            if st.all_peers_parked(self.num_vcpus, caller) {
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                let stuck: Vec<usize> = (0..self.num_vcpus as usize)
                    .filter(|&i| caller != Some(i as u32) && !st.parked[i] && !st.exited[i])
                    .collect();
                st.peer_quiesced = false;
                st.quiesce_caller = None;
                self.pause_requested.store(st.any_barrier(), Ordering::Release);
                self.resume_cvar.notify_all();
                return Err(VmmError::hypervisor(format!(
                    "timed out after {}ms waiting for peer KVM vCPUs {:?} to quiesce",
                    timeout.as_millis(),
                    stuck
                )));
            }

            let wait_for = deadline.saturating_duration_since(now).min(STOP_REKICK_INTERVAL);
            let (mut next_st, _) = self.parked_cvar.wait_timeout(st, wait_for).unwrap();
            if !next_st.peer_quiesced || self.is_shutting_down() {
                next_st.peer_quiesced = false;
                next_st.quiesce_caller = None;
                self.pause_requested.store(next_st.any_barrier(), Ordering::Release);
                self.resume_cvar.notify_all();
                return Err(VmmError::Busy);
            }
            if next_st.all_peers_parked(self.num_vcpus, caller) {
                return Ok(());
            }
        }
    }

    /// Release the peer-quiesce barrier acquired by [`Self::pause_peers`], preserving any active
    /// host `stop()` pause.
    pub fn resume_peers(&self) -> Result<(), VmmError> {
        let mut st = self.pause.lock().unwrap();
        if !st.peer_quiesced {
            return Ok(());
        }
        st.peer_quiesced = false;
        st.quiesce_caller = None;
        self.pause_requested.store(st.any_barrier(), Ordering::Release);
        self.resume_cvar.notify_all();
        Ok(())
    }

    /// Synchronously pause all vCPUs within [`DEFAULT_STOP_TIMEOUT`] and freeze [`VmClock`].
    pub fn stop(&self) -> Result<(), VmmError> {
        self.stop_with_timeout(DEFAULT_STOP_TIMEOUT)
    }

    /// Synchronously pause all vCPUs within `timeout` and freeze [`VmClock`].
    pub fn stop_with_timeout(&self, timeout: Duration) -> Result<(), VmmError> {
        self.stop_with_kick(timeout, || self.kick_all_vcpus())
    }

    /// Testable core of [`Self::stop_with_timeout`] with an injectable kick callback.
    pub fn stop_with_kick<F>(&self, timeout: Duration, mut kick: F) -> Result<(), VmmError>
    where
        F: FnMut(),
    {
        if self.is_shutting_down() {
            return Err(VmmError::Busy);
        }

        {
            let mut st = self.pause.lock().unwrap();
            if st.paused {
                let all_parked = (0..self.num_vcpus as usize).all(|i| st.parked[i] || st.exited[i]);
                if all_parked && st.paused_clock_ns.is_some() {
                    return Ok(());
                }
            } else {
                st.paused = true;
                self.pause_requested.store(true, Ordering::Release);
            }
        }

        let deadline = Instant::now() + timeout;
        loop {
            kick();

            let mut st = self.pause.lock().unwrap();
            if !st.paused || self.is_shutting_down() {
                return Err(VmmError::Busy);
            }
            let all_parked = (0..self.num_vcpus as usize).all(|i| st.parked[i] || st.exited[i]);
            if all_parked {
                if st.paused_clock_ns.is_none() {
                    match self.clock.pause_clock() {
                        Ok(paused_ns) => st.paused_clock_ns = Some(paused_ns),
                        Err(err) => {
                            st.paused = false;
                            self.pause_requested.store(st.any_barrier(), Ordering::Release);
                            self.resume_cvar.notify_all();
                            return Err(err);
                        }
                    }
                }
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                let stuck: Vec<usize> =
                    (0..self.num_vcpus as usize).filter(|&i| !st.parked[i] && !st.exited[i]).collect();
                st.paused = false;
                st.paused_clock_ns = None;
                self.pause_requested.store(st.any_barrier(), Ordering::Release);
                self.resume_cvar.notify_all();
                return Err(VmmError::hypervisor(format!(
                    "timed out after {}ms waiting for KVM vCPUs {:?} to park",
                    timeout.as_millis(),
                    stuck
                )));
            }

            let wait_for = deadline.saturating_duration_since(now).min(STOP_REKICK_INTERVAL);
            let (mut next_st, _) = self.parked_cvar.wait_timeout(st, wait_for).unwrap();
            if !next_st.paused || self.is_shutting_down() {
                return Err(VmmError::Busy);
            }
            let all_parked = (0..self.num_vcpus as usize).all(|i| next_st.parked[i] || next_st.exited[i]);
            if all_parked {
                if next_st.paused_clock_ns.is_none() {
                    match self.clock.pause_clock() {
                        Ok(paused_ns) => next_st.paused_clock_ns = Some(paused_ns),
                        Err(err) => {
                            next_st.paused = false;
                            self.pause_requested.store(next_st.any_barrier(), Ordering::Release);
                            self.resume_cvar.notify_all();
                            return Err(err);
                        }
                    }
                }
                return Ok(());
            }
        }
    }

    /// Restore [`VmClock`] from the paused timestamp and resume all parked vCPUs.
    pub fn cont(&self) -> Result<(), VmmError> {
        let mut st = self.pause.lock().unwrap();
        if !st.paused {
            return Ok(());
        }
        if let Some(paused_at) = st.paused_clock_ns {
            self.clock.resume_clock(paused_at)?;
            st.paused_clock_ns = None;
        }
        st.paused = false;
        self.pause_requested.store(st.any_barrier(), Ordering::Release);
        self.resume_cvar.notify_all();
        Ok(())
    }

    /// Join all vCPU thread handles, propagating any panic or unexpected exit as [`ExitReason::Fatal`].
    pub fn join_handles(&self, handles: Vec<(u32, JoinHandle<()>)>) -> ExitReason {
        // Never block in join while a live vCPU can still need another kick. The first
        // SIGUSR1 can be delivered after its shutdown check but before the KVM_RUN ioctl.
        // Sleep without polling during normal execution. Both shutdown and guard drop wake us.
        let mut st = self.pause.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let live = {
                let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
                handles.iter().any(|(idx, _)| threads.get(*idx as usize).is_some_and(Option::is_some))
            };
            if !live {
                break;
            }
            if self.is_shutting_down() {
                self.kick_all_vcpus();
                (st, _) = self
                    .parked_cvar
                    .wait_timeout(st, STOP_REKICK_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
            } else {
                st = self.parked_cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        drop(st);

        let mut fatal_err: Option<String> = None;
        for (vcpu_idx, h) in handles {
            if let Err(payload) = h.join() {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("thread panicked");
                let msg = format!("KVM vCPU {vcpu_idx} thread panicked: {detail}");
                self.request_shutdown(ExitReason::Fatal(msg.clone()));
                if fatal_err.is_none() {
                    fatal_err = Some(msg);
                }
            }
        }
        if let Some(msg) = fatal_err {
            return ExitReason::Fatal(msg);
        }
        self.exit_reason().unwrap_or_else(|| {
            ExitReason::Fatal("KVM vCPU threads exited unexpectedly without shutdown reason".into())
        })
    }

    /// Current live telemetry sampling generation.
    #[inline]
    pub fn telemetry_sample_gen(&self) -> u64 {
        self.sample_gen.load(Ordering::Acquire)
    }

    /// Per-vCPU atomic telemetry slot.
    #[inline]
    pub fn telemetry(&self, vcpu_idx: u32) -> Option<&VcpuTelemetry> {
        self.telemetry.get(vcpu_idx as usize)
    }

    /// Publish flushed telemetry for `vcpu_idx` and wake any waiting `accel_stats()` caller.
    pub fn publish_telemetry_sample(&self, vcpu_idx: u32, sample_gen: u64) {
        if let Some(slot) = self.sampled_gen.get(vcpu_idx as usize) {
            slot.store(sample_gen, Ordering::Release);
            if self.sample_waiters.load(Ordering::Acquire) > 0 {
                let _g = self.pause.lock().unwrap();
                self.sample_cvar.notify_all();
            }
        }
    }

    /// Snapshot of overall VM execution status.
    pub fn status(&self) -> VmStatus {
        let st = self.pause.lock().unwrap();
        let paused = st.paused;
        let online_vcpus = st.exited.iter().filter(|&&exited| !exited).count() as u32;
        drop(st);
        let exit_reason = self.exit_reason();
        let running = !paused && exit_reason.is_none();
        VmStatus {
            running,
            paused,
            online_vcpus,
            total_vcpus: self.num_vcpus,
            exit_reason: exit_reason.map(|r| r.as_label()),
        }
    }

    /// Each vCPU's thread by its number in this process's PID namespace, or `None` while any has none.
    pub fn vcpu_thread_ids(&self) -> Option<Vec<u32>> {
        let threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        threads.iter().map(|thread| Some(thread.as_ref()?.kernel_tid)).collect()
    }

    /// Snapshot of KVM acceleration statistics (optionally kicking active vCPUs to refresh
    /// per-thread CPU time and exit counters).
    pub fn accel_stats(&self) -> AccelStats {
        self.sample_accel_stats_with_kick(DEFAULT_STATS_SAMPLE_TIMEOUT, || self.kick_all_vcpus())
    }

    /// Testable core of [`Self::accel_stats`] with an injectable kick callback.
    pub fn sample_accel_stats_with_kick<F>(&self, timeout: Duration, kick: F) -> AccelStats
    where
        F: FnOnce(),
    {
        self.sample_waiters.fetch_add(1, Ordering::Relaxed);
        let _waiter_guard = SampleWaiterGuard(&self.sample_waiters);
        let target_gen = self.sample_gen.fetch_add(1, Ordering::AcqRel) + 1;

        let has_active = {
            let st = self.pause.lock().unwrap();
            (0..self.num_vcpus as usize).any(|i| !st.parked[i] && !st.exited[i])
        };

        if has_active && !self.is_shutting_down() {
            kick();
            let deadline = Instant::now() + timeout;
            let mut st = self.pause.lock().unwrap();
            while !self.is_shutting_down() {
                let all_done = (0..self.num_vcpus as usize).all(|i| {
                    st.parked[i] || st.exited[i] || self.sampled_gen[i].load(Ordering::Acquire) >= target_gen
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

        let st = self.pause.lock().unwrap();
        let mut vcpus = Vec::with_capacity(self.num_vcpus as usize);
        let mut online_vcpus = 0u32;
        for i in 0..self.num_vcpus {
            let online = !st.exited[i as usize];
            if online {
                online_vcpus += 1;
            }
            let tel = &self.telemetry[i as usize];
            let thread_cpu_ns = tel.thread_cpu_ns.load(Ordering::Relaxed);
            vcpus.push(VcpuAccelStats {
                vcpu_index: i,
                online,
                exec_time_ns: thread_cpu_ns,
                wfi_time_ns: 0,
                thread_cpu_ns,
                psci_suspend_count: 0,
                tso_enabled: true,
                cntv_ctl_el0: 0,
                cntp_ctl_el0: 0,
                exits: tel.load_exit_counts(),
            });
        }

        AccelStats {
            tso_enabled: true,
            online_vcpus,
            total_vcpus: self.num_vcpus,
            wfi_time_ns: 0,
            psci_suspend_count: 0,
            vcpus,
        }
    }
}
