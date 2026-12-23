// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One vCPU's thread, and what it does with each exit.

use super::*;

/// Only the owning thread can publish its pthread_t. The guard stays on its stack until
/// the thread exits, including when the architecture initialization callback unwinds.
pub(super) struct VcpuThreadGuard<'a> {
    vcpu_idx: u32,
    coord: &'a KvmVmCoordinator,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl<'a> VcpuThreadGuard<'a> {
    pub(super) fn new(coord: &'a KvmVmCoordinator, vcpu_idx: u32) -> Self {
        let mut threads = coord.threads.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut threads[vcpu_idx as usize];
        assert!(slot.is_none(), "vCPU {vcpu_idx} already registered");
        // SAFETY: pthread_self returns the calling thread's identifier.
        let tid = unsafe { libc::pthread_self() };
        // SAFETY: gettid takes nothing and always succeeds.
        let kernel_tid = unsafe { libc::gettid() }.unsigned_abs();
        *slot = Some(VcpuThread { tid, kernel_tid, smm_run: None });
        Self { vcpu_idx, coord, _not_send: std::marker::PhantomData }
    }
}

impl Drop for VcpuThreadGuard<'_> {
    fn drop(&mut self) {
        // Serialize removal with pthread_kill before this thread's identifier can expire.
        self.coord.threads.lock().unwrap_or_else(|e| e.into_inner())[self.vcpu_idx as usize] = None;
        if thread::panicking() {
            let msg = format!("KVM vCPU {} thread panicked", self.vcpu_idx);
            self.coord.start_gate.abort(VmmError::hypervisor(msg.clone()));
            self.coord.request_shutdown(ExitReason::Fatal(msg));
        }
        self.coord.mark_exited(self.vcpu_idx);
    }
}

/// KVM_EXIT_SHUTDOWN on x86 is a triple fault. The chipset answers the shutdown cycle with a
/// reset, and guests use that on purpose as the last way to reboot. Describe the register
/// groups independently, so a failed ioctl cannot hide where it happened.
pub(in super::super) fn triple_fault_detail(
    vcpu_idx: u32,
    rip: Option<u64>,
    sregs: Option<&kvm_sregs>,
) -> String {
    let rip = rip.map_or_else(|| "unavailable".to_owned(), |rip| format!("{rip:#x}"));
    let control = match sregs {
        Some(s) => format!("CR0={:#x} CR3={:#x} CR4={:#x} EFER={:#x}", s.cr0, s.cr3, s.cr4, s.efer),
        None => "CR0/CR3/CR4/EFER unavailable".to_owned(),
    };
    format!("vCPU {vcpu_idx} triple fault (KVM_EXIT_SHUTDOWN) RIP={rip} {control}")
}

/// Classify a `KVM_EXIT_SYSTEM_EVENT` type into an optional terminal [`ExitReason`].
pub(crate) fn classify_system_event(vcpu_idx: u32, ev_type: u32) -> Option<ExitReason> {
    match ev_type {
        KVM_SYSTEM_EVENT_SHUTDOWN => Some(ExitReason::PowerOff),
        KVM_SYSTEM_EVENT_RESET => Some(ExitReason::Reset),
        KVM_SYSTEM_EVENT_CRASH => {
            Some(ExitReason::Fatal(format!("vCPU {vcpu_idx} guest system crash event")))
        }
        KVM_SYSTEM_EVENT_WAKEUP | KVM_SYSTEM_EVENT_SUSPEND => None,
        other => Some(ExitReason::Fatal(format!("vCPU {vcpu_idx} unknown KVM system event {other}"))),
    }
}

#[inline]
fn dispatch_mmio_read(mmio: &MmioRouter, addr: u64, data: &mut [u8]) {
    let size = data.len();
    let val = mmio.read(addr, size).unwrap_or(u64::MAX);
    let bytes = val.to_le_bytes();
    let n = size.min(8);
    data[..n].copy_from_slice(&bytes[..n]);
    if size > n {
        data[n..].fill(0xff);
    }
}

#[inline]
fn decode_mmio_write(data: &[u8]) -> u64 {
    let mut raw = [0u8; 8];
    let n = data.len().min(8);
    raw[..n].copy_from_slice(&data[..n]);
    u64::from_le_bytes(raw)
}

#[inline]
fn vcpu_in_smm(vcpu: &VcpuFd) -> bool {
    // Fail closed on an unavailable SMM state. Only flash MMIO needs the extra ioctl.
    vcpu.get_vcpu_events().is_ok_and(|events| events_in_smm(&events))
}

#[inline]
pub(in super::super) fn events_in_smm(events: &kvm_vcpu_events) -> bool {
    events.flags & KVM_VCPUEVENT_VALID_SMM != 0 && events.smi.smm != 0
}

#[inline]
fn dispatch_pio_from_kvm_run(vcpu: &mut VcpuFd, run_size: usize, pio: &PioRouter, is_out: bool) {
    let run = vcpu.get_kvm_run();
    // SAFETY: `vcpu.run()` just returned `VcpuExit::IoIn` or `VcpuExit::IoOut`, so the `io`
    // union field of `kvm_run` is active.
    let io = unsafe { run.__bindgen_anon_1.io };
    let port = io.port;
    let elem_size = usize::from(io.size);
    let count = io.count as usize;
    let Some(total_len) = elem_size.checked_mul(count) else {
        return;
    };
    let Ok(offset) = usize::try_from(io.data_offset) else {
        return;
    };
    if elem_size == 0 || offset.checked_add(total_len).is_none_or(|end| end > run_size) {
        return;
    }
    // SAFETY: `offset + total_len <= run_size` inside the `run_size`-byte `kvm_run` mmap, and we
    // hold exclusive `&mut VcpuFd`.
    let slice = unsafe {
        let base = std::ptr::from_mut(run).cast::<u8>().add(offset);
        std::slice::from_raw_parts_mut(base, total_len)
    };
    if is_out {
        for chunk in slice.chunks_exact(elem_size) {
            pio.dispatch_out(port, chunk);
        }
    } else {
        for chunk in slice.chunks_exact_mut(elem_size) {
            pio.dispatch_in(port, chunk);
        }
    }
}

#[inline]
fn read_internal_error_suberror(vcpu: &mut VcpuFd) -> u32 {
    let run = vcpu.get_kvm_run();
    // SAFETY: `vcpu.run()` just returned `VcpuExit::InternalError`, so `internal` union is active.
    unsafe { run.__bindgen_anon_1.internal.suberror }
}

pub(in super::super) fn hypercall_longmode(sregs: &kvm_sregs) -> bool {
    const EFER_LMA: u64 = 1 << 10;
    sregs.efer & EFER_LMA != 0 && sregs.cs.l != 0
}

fn dispatch_hyperv_from_kvm_run(
    vcpu_idx: u32,
    vcpu: &mut VcpuFd,
    coord: &KvmVmCoordinator,
) -> Result<(), VmmError> {
    // SAFETY: VcpuExit::Hyperv selects the hyperv member of the run union.
    let kind = unsafe { vcpu.get_kvm_run().__bindgen_anon_1.hyperv.type_ };
    // The Hyper-V hcall ABI carries no mode field. Match KVM's 64-bit
    // hypercall test, including compatibility-mode callers, only on HCALL.
    let longmode = kind == KVM_EXIT_HYPERV_HCALL
        && coord.hyperv_handler.is_some()
        && hypercall_longmode(&vcpu.get_sregs().map_err(kvm_err)?);
    // SAFETY: GET_SREGS left the active KVM_EXIT_HYPERV payload intact.
    let exit = unsafe { &mut vcpu.get_kvm_run().__bindgen_anon_1.hyperv };
    coord.dispatch_hyperv_exit(vcpu_idx, exit, longmode)
}

#[inline]
fn flush_vcpu_telemetry(vcpu_idx: u32, exits: &VcpuExitCounts, coord: &KvmVmCoordinator, sample_gen: u64) {
    if let Some(tel) = coord.telemetry(vcpu_idx) {
        tel.store_exit_counts(exits);
        tel.thread_cpu_ns.store(current_thread_cpu_ns(), Ordering::Relaxed);
    }
    coord.publish_telemetry_sample(vcpu_idx, sample_gen);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn vcpu_thread_main(
    vcpu_idx: u32,
    vm_fd: Arc<VmFd>,
    affinity_cpu: Option<usize>,
    pio: Arc<PioRouter>,
    mmio: Arc<MmioRouter>,
    vcpu_init: Arc<dyn KvmVcpuInit>,
    coord: &KvmVmCoordinator,
    gate: &KvmStartGate,
) {
    let _ = apply_vcpu_thread_qos();

    if !gate.wait_turn(vcpu_idx) {
        return;
    }

    let mut vcpu = match (|| -> Result<VcpuFd, VmmError> {
        if let Some(cpu) = affinity_cpu {
            pin_current_thread(cpu)?;
        }
        let mut vcpu = vm_fd.create_vcpu(u64::from(vcpu_idx)).map_err(kvm_err)?;
        vcpu_init.init_vcpu(vcpu_idx, &mut vcpu)?;
        if coord.smm_enabled {
            coord.register_smm_run(vcpu_idx, &vcpu, vm_fd.run_size())?;
        }
        Ok(vcpu)
    })() {
        Ok(vcpu) => {
            if let Some(tel) = coord.telemetry(vcpu_idx) {
                tel.tso_enabled.store(true, Ordering::Relaxed);
            }
            if !gate.finish_ok_and_wait_go() {
                return;
            }
            vcpu
        }
        Err(err) => {
            gate.finish_err(err);
            return;
        }
    };

    coord.enter_running(vcpu_idx);
    let run_size = vm_fd.run_size();
    while run_vcpu_loop(vcpu_idx, coord, |pausing, inject_smi, exits| {
        if inject_smi && let Err(err) = vcpu.smi() {
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} KVM_SMI failed: {}",
                kvm_err(err)
            )));
        }
        // A single instruction may yield several I/O exits (including writes). During a
        // pause, complete them through the normal dispatch path with immediate_exit set.
        if pausing {
            coord.set_pause_exit(vcpu_idx, &mut vcpu, 1);
        }
        let step = run_and_dispatch(vcpu_idx, &mut vcpu, run_size, &pio, &mmio, coord, exits);
        if pausing {
            coord.set_pause_exit(vcpu_idx, &mut vcpu, 0);
        }
        step
    }) == LoopEnd::Reload
    {
        // Drop an SMI latched for the old guest along with its immediate_exit kick.
        coord.take_smi_pending(vcpu_idx);
        coord.finish_reload(vcpu_idx, vcpu_init.reset_vcpu(vcpu_idx, &mut vcpu));
    }
}

pub(in super::super) enum VcpuStep {
    Handled,
    Interrupted,
    Halted,
    Reset(ResetCause),
    Exit(ExitReason),
}

#[inline]
fn run_and_dispatch(
    vcpu_idx: u32,
    vcpu: &mut VcpuFd,
    run_size: usize,
    pio: &PioRouter,
    mmio: &MmioRouter,
    coord: &KvmVmCoordinator,
    exits: &mut VcpuExitCounts,
) -> VcpuStep {
    match vcpu.run() {
        Ok(VcpuExit::IoIn(port, data)) => {
            exits.mmio_isv0 += 1;
            if data.len() == 1 {
                coord.with_exit_context(vcpu_idx, false, || pio.dispatch_in(port, data));
            } else {
                coord.with_exit_context(vcpu_idx, false, || {
                    dispatch_pio_from_kvm_run(vcpu, run_size, pio, false)
                });
            }
        }
        Ok(VcpuExit::IoOut(port, data)) => {
            exits.mmio_isv0 += 1;
            if data.len() == 1 {
                coord.with_exit_context(vcpu_idx, false, || pio.dispatch_out(port, data));
            } else {
                coord.with_exit_context(vcpu_idx, false, || {
                    dispatch_pio_from_kvm_run(vcpu, run_size, pio, true)
                });
            }
        }
        Ok(VcpuExit::MmioRead(addr, data)) => {
            exits.mmio_isv1 += 1;
            if coord.in_flash(addr) {
                let len = data.len();
                let in_smm = vcpu_in_smm(vcpu);
                // SAFETY: GET_VCPU_EVENTS leaves the active KVM_EXIT_MMIO union intact.
                // Reborrow the read buffer after releasing run()'s borrow for the ioctl.
                let data = unsafe { &mut vcpu.get_kvm_run().__bindgen_anon_1.mmio.data[..len] };
                with_vcpu_smm_context(vcpu_idx, in_smm, || dispatch_mmio_read(mmio, addr, data));
            } else {
                dispatch_mmio_read(mmio, addr, data);
            }
        }
        Ok(VcpuExit::MmioWrite(addr, data)) => {
            exits.mmio_isv1 += 1;
            let size = data.len();
            let value = decode_mmio_write(data);
            let in_smm = coord.in_flash(addr) && vcpu_in_smm(vcpu);
            coord.with_exit_context(vcpu_idx, in_smm, || {
                let _ = mmio.write(addr, size, value);
            });
        }
        Ok(VcpuExit::Hyperv) => {
            if let Err(err) = dispatch_hyperv_from_kvm_run(vcpu_idx, vcpu, coord) {
                return VcpuStep::Exit(ExitReason::Fatal(format!("vCPU {vcpu_idx} Hyper-V exit: {err}")));
            }
        }
        Ok(VcpuExit::Hlt) => return VcpuStep::Halted,
        Ok(VcpuExit::Shutdown) => {
            let rip = vcpu.get_regs().ok().map(|regs| regs.rip);
            let sregs = vcpu.get_sregs().ok();
            let detail = triple_fault_detail(vcpu_idx, rip, sregs.as_ref());
            return VcpuStep::Reset(ResetCause::TripleFault(detail));
        }
        Ok(VcpuExit::SystemEvent(ev_type, _)) => match classify_system_event(vcpu_idx, ev_type) {
            Some(ExitReason::Reset) => return VcpuStep::Reset(ResetCause::GuestHypervisor),
            Some(reason) => return VcpuStep::Exit(reason),
            None => {}
        },
        Ok(VcpuExit::Intr) => return VcpuStep::Interrupted,
        Ok(VcpuExit::FailEntry(hw_reason, cpu)) => {
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} KVM_EXIT_FAIL_ENTRY: reason=0x{hw_reason:x}, cpu={cpu}"
            )));
        }
        Ok(VcpuExit::InternalError) => {
            let suberror = read_internal_error_suberror(vcpu);
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} KVM_EXIT_INTERNAL_ERROR: suberror={suberror}"
            )));
        }
        Ok(VcpuExit::MemoryFault { flags, gpa, size }) => {
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} KVM_EXIT_MEMORY_FAULT: gpa=0x{gpa:x}, size=0x{size:x}, flags=0x{flags:x}"
            )));
        }
        Ok(VcpuExit::IoapicEoi(_) | VcpuExit::IrqWindowOpen | VcpuExit::SetTpr | VcpuExit::TprAccess) => {}
        Ok(other) => {
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} unhandled KVM exit: {other:?}"
            )));
        }
        Err(err) if matches!(err.errno(), libc::EINTR | libc::EAGAIN) => return VcpuStep::Interrupted,
        Err(err) => {
            return VcpuStep::Exit(ExitReason::Fatal(format!(
                "vCPU {vcpu_idx} KVM_RUN failed: {}",
                kvm_err(err)
            )));
        }
    }
    VcpuStep::Handled
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum LoopEnd {
    /// The VM is shutting down.
    Exit,
    /// The vCPU is parked for a reset. Reload its state, then enter the loop again.
    Reload,
}

// Keep the production KVM_RUN path statically dispatched while allowing tests to supply
// split exits and interruption boundaries without a KVM device.
#[inline]
pub(in super::super) fn run_vcpu_loop(
    vcpu_idx: u32,
    coord: &KvmVmCoordinator,
    mut run: impl FnMut(bool, bool, &mut VcpuExitCounts) -> VcpuStep,
) -> LoopEnd {
    let mut exits = VcpuExitCounts::default();
    let mut last_sampled_gen = 0u64;
    let mut at_interrupt_boundary = true; // No guest instruction has started yet.
    let mut exits_since_flush: u32 = 0;

    // Flat x86_64 `KVM_RUN` hot loop (zero dynamic dispatch on VM-exit handling).
    loop {
        if coord.is_shutting_down() {
            break;
        }

        let pausing = coord.is_paused();
        if pausing && at_interrupt_boundary {
            let req_gen = coord.telemetry_sample_gen();
            flush_vcpu_telemetry(vcpu_idx, &exits, coord, req_gen);
            last_sampled_gen = req_gen;
            coord.wait_if_paused(vcpu_idx);
            if coord.reload_due(vcpu_idx) {
                return LoopEnd::Reload;
            }
            continue;
        }
        let req_gen = coord.telemetry_sample_gen();
        if req_gen != last_sampled_gen {
            flush_vcpu_telemetry(vcpu_idx, &exits, coord, req_gen);
            last_sampled_gen = req_gen;
        }

        // A handled exit may be an intermediate piece of an instruction. Only a
        // confirmed interruption permits acknowledging the pause on the next iteration.
        at_interrupt_boundary = false;
        let inject_smi = coord.smm_enabled && coord.take_smi_pending(vcpu_idx);
        match run(pausing, inject_smi, &mut exits) {
            VcpuStep::Handled => {}
            VcpuStep::Interrupted => {
                at_interrupt_boundary = true;
                exits.canceled += 1;
            }
            VcpuStep::Halted => {
                exits.wfi += 1;
                // HLT is complete. A concurrent pause must leave the SMI pending until
                // resume so the halted thread can wake and inject it on the next run.
                at_interrupt_boundary = true;
                flush_vcpu_telemetry(vcpu_idx, &exits, coord, coord.telemetry_sample_gen());
                if !coord.wait_on_hlt(vcpu_idx) {
                    break;
                }
            }
            // Not a boundary: KVM_RUN has to be entered once more to finish the instruction
            // that asked for the reset. The barrier makes that entry return at once.
            VcpuStep::Reset(cause) => coord.request_reset(cause),
            VcpuStep::Exit(reason) => {
                coord.request_shutdown(reason);
                break;
            }
        }

        exits_since_flush = exits_since_flush.wrapping_add(1);
        if exits_since_flush & 0xfff == 0 {
            flush_vcpu_telemetry(vcpu_idx, &exits, coord, last_sampled_gen);
        }
    }

    flush_vcpu_telemetry(vcpu_idx, &exits, coord, coord.telemetry_sample_gen());
    LoopEnd::Exit
}
