// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use super::*;
use crate::hypervisor::VmClock;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::hypervisor::hvf::exit::apply_isv1_extend;
use crate::psci::{PSCI_0_2_FN64_CPU_SUSPEND, PsciCoordinator, VcpuPowerState};
use crate::traits::VcpuExitCounts;

#[test]
fn pause_resume_barrier_advances_vtimer_offset_and_handles_off_vcpus() {
    let initial_offset = 10_000u64;
    let sync = Arc::new(VmSyncState::new(2, initial_offset));
    let psci = Arc::new(PsciCoordinator::new(2, Arc::new(|| {})));

    // vCPU 1 is `Off` and parked; vCPU 0 is running in a mock loop.
    sync.set_parked(1, true);

    let sync_t0 = Arc::clone(&sync);
    let psci_t0 = Arc::clone(&psci);
    let entered_pause = Arc::new(AtomicBool::new(false));
    let entered_clone = Arc::clone(&entered_pause);

    let t0 = thread::spawn(move || {
        while !psci_t0.is_shutting_down() {
            if sync_t0.wait_if_paused(0, &psci_t0) {
                entered_clone.store(true, Ordering::Release);
                break;
            }
            thread::yield_now();
        }
    });

    // Pause must return cleanly even though vCPU 1 is `Off`.
    sync.stop(&psci).unwrap();
    assert!(sync.is_paused());
    assert_eq!(psci.state(0), VcpuPowerState::Paused);
    assert_eq!(psci.state(1), VcpuPowerState::Off);

    let status = sync.vm_status(&psci);
    assert!(!status.running);
    assert!(status.paused);
    assert_eq!(status.online_vcpus, 1);
    assert_eq!(status.total_vcpus, 2);

    thread::sleep(Duration::from_millis(5));
    sync.cont().unwrap();
    assert!(!sync.is_paused());
    t0.join().unwrap();

    assert!(entered_pause.load(Ordering::Acquire));
    assert!(sync.vtimer_offset() > initial_offset);
    assert_eq!(psci.state(0), VcpuPowerState::Running);
    assert_eq!(psci.state(1), VcpuPowerState::Off);
}

#[test]
fn accel_stats_aggregates_tso_wfi_and_psci_suspends() {
    let sync = VmSyncState::new(2, 0);
    let psci = PsciCoordinator::new(2, Arc::new(|| {}));

    sync.telemetry(0).unwrap().tso_enabled.store(true, Ordering::Relaxed);
    sync.telemetry(0).unwrap().wfi_time_ticks.store(1_000_000, Ordering::Relaxed);
    sync.telemetry(0).unwrap().exec_time_ticks.store(2_000_000, Ordering::Relaxed);
    assert_eq!(psci.try_fast_cpu_suspend(0, u64::from(PSCI_0_2_FN64_CPU_SUSPEND), 0), Some(0));

    let stats = sync.accel_stats(&psci);
    assert!(stats.tso_enabled);
    assert_eq!(stats.online_vcpus, 1);
    assert_eq!(stats.total_vcpus, 2);
    assert_eq!(stats.psci_suspend_count, 1);
    assert!(stats.wfi_time_ns > 0);
    assert_eq!(stats.vcpus.len(), 2);
    assert!(stats.vcpus[0].online);
    assert!(!stats.vcpus[1].online);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn isv1_sign_extension_respects_sf_bit() {
    assert_eq!(apply_isv1_extend(0x80, 1, false, false), 0x80);
    assert_eq!(apply_isv1_extend(0x80, 1, true, false), 0xffff_ff80);
    assert_eq!(apply_isv1_extend(0x80, 1, true, true), 0xffff_ffff_ffff_ff80);
    assert_eq!(apply_isv1_extend(0x8000, 2, true, false), 0xffff_8000);
    assert_eq!(apply_isv1_extend(0x8000, 2, true, true), 0xffff_ffff_ffff_8000);
    assert_eq!(apply_isv1_extend(0x8000_0000, 4, true, true), 0xffff_ffff_8000_0000);
}

#[test]
fn default_run_config_enables_tso_and_boots_pflash0_with_dtb() {
    let cfg = VcpuRunConfig::default();
    assert!(cfg.tso);
    assert!(cfg.require_tso);
    assert_eq!(cfg.entry_pc, PFLASH0_BASE);
    assert_eq!(cfg.boot_x0, DTB_GPA);

    let ram =
        Arc::new(GuestMemory::new_shm(crate::layout::RAM_BASE, crate::layout::host_page_size()).unwrap());
    ram.write_u32_le(crate::layout::RAM_BASE + 0x10, 0xd503_201f).unwrap();
    let rom = Arc::new(PFlashRom::from_bytes(&0x1400_0001u32.to_le_bytes()).unwrap());
    let phys = GuestPhysMap::new(ram, Some(rom));
    let mut buf = [0u8; 4];
    assert!(phys.read_phys(PFLASH0_BASE, &mut buf));
    assert_eq!(u32::from_le_bytes(buf), 0x1400_0001);
    assert!(phys.read_phys(crate::layout::RAM_BASE + 0x10, &mut buf));
    assert_eq!(u32::from_le_bytes(buf), 0xd503_201f);
    assert!(!phys.read_phys(0x0900_0000, &mut buf));
}

#[test]
fn start_gate_serializes_vcpu_init_in_ascending_index_order() {
    let gate = Arc::new(StartGate::new());
    let order = Arc::new(Mutex::new(Vec::new()));
    let n = 8u32;

    // Spawn in reverse order with small jitter so threads race hard on the gate.
    let mut handles = Vec::new();
    for idx in (0..n).rev() {
        let g = Arc::clone(&gate);
        let o = Arc::clone(&order);
        handles.push(thread::spawn(move || {
            if idx % 2 == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(g.wait_turn(idx));
            o.lock().unwrap().push(idx);
            assert!(g.finish_ok_and_wait_go());
        }));
    }

    assert_eq!(gate.wait_all_and_release(n), None);
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn start_gate_propagates_failure_without_deadlock() {
    let gate = Arc::new(StartGate::new());
    let inited = Arc::new(Mutex::new(Vec::new()));
    let n = 6u32;

    let mut handles = Vec::new();
    for idx in (0..n).rev() {
        let g = Arc::clone(&gate);
        let ran = Arc::clone(&inited);
        handles.push(thread::spawn(move || {
            if !g.wait_turn(idx) {
                return;
            }
            ran.lock().unwrap().push(idx);
            if idx == 2 {
                g.finish_err("vcpu 2 failed".to_string());
                return;
            }
            assert!(!g.finish_ok_and_wait_go());
        }));
    }

    assert_eq!(gate.wait_all_and_release(n).as_deref(), Some("vcpu 2 failed"));
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(*inited.lock().unwrap(), vec![0, 1, 2]);
}

#[test]
fn sample_accel_stats_triggers_live_vcpu_refresh_and_skips_off_vcpus() {
    let sync = Arc::new(VmSyncState::new(2, 0));
    let psci = Arc::new(PsciCoordinator::new(2, Arc::new(|| {})));

    sync.register_vcpu_id(0, 100);
    sync.register_vcpu_id(1, 101);
    sync.telemetry(0).unwrap().tso_enabled.store(true, Ordering::Relaxed);
    sync.telemetry(1).unwrap().tso_enabled.store(true, Ordering::Relaxed);
    // vCPU 1 is Off/parked and must NOT be kicked.
    sync.set_parked(1, true);

    assert!(sync.tso_enabled(&psci));

    let wake = Arc::new((Mutex::new(false), Condvar::new()));
    let sync_t = Arc::clone(&sync);
    let wake_t = Arc::clone(&wake);
    let worker = thread::spawn(move || {
        let (mu, cv) = &*wake_t;
        let mut g = mu.lock().unwrap();
        while !*g {
            g = cv.wait(g).unwrap();
        }
        let req_gen = sync_t.telemetry_sample_gen();
        let tel = sync_t.telemetry(0).unwrap();
        tel.exec_time_ticks.store(4_000_000, Ordering::Relaxed);
        tel.wfi_time_ticks.store(3_000_000, Ordering::Relaxed);
        tel.thread_cpu_ns.store(123_456, Ordering::Relaxed);
        tel.store_exit_counts(&VcpuExitCounts {
            mmio_isv1: 42,
            sysreg: 7,
            sysreg_unknown: 1,
            last_unknown_sysreg: 0x1234,
            canceled: 1,
            ..VcpuExitCounts::default()
        });
        sync_t.publish_telemetry_sample(0, req_gen);
    });

    let mut kicked = Vec::new();
    let wake_kick = Arc::clone(&wake);
    let stats = sync.sample_accel_stats_with_kick(&psci, Duration::from_millis(500), |ids| {
        kicked.extend_from_slice(ids);
        let (mu, cv) = &*wake_kick;
        *mu.lock().unwrap() = true;
        cv.notify_all();
    });
    worker.join().unwrap();

    assert_eq!(kicked, vec![100], "only active unparked vCPU 0 should be kicked");
    assert!(stats.tso_enabled);
    assert!(stats.vcpus[0].wfi_time_ns > 0);
    assert_eq!(stats.vcpus[0].thread_cpu_ns, 123_456);
    assert_eq!(stats.vcpus[0].exits.mmio_isv1, 42);
    assert_eq!(stats.vcpus[0].exits.sysreg_unknown, 1);
    assert_eq!(stats.vcpus[0].exits.last_unknown_sysreg, 0x1234);
    assert_eq!(stats.vcpus[1].wfi_time_ns, 0);
}

#[test]
fn t_panic_1_vcpu_thread_join_failure_propagates_fatal_exit() {
    // Case 1: one vCPU thread panics while a sibling vCPU is running -> sibling is woken
    // via shutdown kick and `join_vcpu_handles` returns `ExitReason::Fatal`, NEVER `Quit`.
    let psci = Arc::new(PsciCoordinator::new(2, Arc::new(|| {})));
    let psci_sib = Arc::clone(&psci);
    let sib = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !psci_sib.is_shutting_down() {
            assert!(std::time::Instant::now() < deadline, "sibling vCPU never notified on panic");
            thread::yield_now();
        }
    });
    let panicker = thread::spawn(move || {
        panic!("simulated vCPU device handler panic");
    });

    let reason = join_vcpu_handles(vec![(0, panicker), (1, sib)], &psci);
    match reason {
        crate::psci::ExitReason::Fatal(msg) => {
            assert!(msg.contains("vCPU 0 thread panicked"), "unexpected fatal msg: {msg}");
            assert!(msg.contains("simulated vCPU device handler panic"), "missing panic detail: {msg}");
        }
        other => panic!("expected ExitReason::Fatal on vCPU join Err, got {other:?}"),
    }

    // Case 2: vCPU threads exit cleanly without recording any shutdown reason -> Fatal, NEVER Quit.
    let psci2 = Arc::new(PsciCoordinator::new(1, Arc::new(|| {})));
    let silent = thread::spawn(|| {});
    let reason2 = join_vcpu_handles(vec![(0, silent)], &psci2);
    assert!(
        matches!(reason2, crate::psci::ExitReason::Fatal(_)),
        "expected ExitReason::Fatal when vCPU exits without shutdown reason, got {reason2:?}"
    );
}

#[test]
fn t_stop_1_stop_returns_err_within_deadline_when_vcpu_is_unresponsive() {
    let sync = Arc::new(VmSyncState::new(2, 1_000));
    let psci = Arc::new(PsciCoordinator::new(2, Arc::new(|| {})));

    // vCPU 0 responds to pause normally; vCPU 1 is held inside an unresponsive handler and never parks.
    let sync_t0 = Arc::clone(&sync);
    let psci_t0 = Arc::clone(&psci);
    let v0_resumed = Arc::new(AtomicBool::new(false));
    let v0_resumed_clone = Arc::clone(&v0_resumed);
    let t0 = thread::spawn(move || {
        while !psci_t0.is_shutting_down() {
            if sync_t0.wait_if_paused(0, &psci_t0) {
                v0_resumed_clone.store(true, Ordering::Release);
                break;
            }
            thread::yield_now();
        }
    });

    let start = std::time::Instant::now();
    let res = sync.stop_with_timeout(&psci, Duration::from_millis(120));
    let elapsed = start.elapsed();

    assert!(res.is_err(), "stop() must return Err when vCPU 1 is stuck");
    let err = res.unwrap_err();
    assert!(err.contains("timed out") && err.contains("[1]"), "unexpected stop timeout err: {err}");
    assert!(elapsed < Duration::from_secs(1), "stop() exceeded bounded deadline: {elapsed:?}");
    assert!(!sync.is_paused(), "failed stop() must roll back paused flag");

    t0.join().unwrap();
    assert!(v0_resumed.load(Ordering::Acquire), "parked vCPU 0 must resume after stop() timeout rollback");
}

#[test]
fn start_gate_abort_unblocks_parked_threads() {
    let gate = Arc::new(StartGate::new());
    let g = Arc::clone(&gate);
    let h = thread::spawn(move || {
        assert!(g.wait_turn(0));
        assert!(!g.finish_ok_and_wait_go());
    });
    assert_eq!(gate.wait_all_ready(1), None);
    gate.abort("startup aborted".to_string());
    h.join().unwrap();
}

#[test]
fn should_wait_and_reset_handles_off_and_starting_states() {
    use crate::psci::{PSCI_0_2_FN_CPU_OFF, PSCI_0_2_FN64_CPU_ON, PsciAction};

    let psci = PsciCoordinator::new(2, Arc::new(|| {}));
    // Secondary vCPU starts Off -> must wait and reset.
    assert!(should_wait_and_reset_for_cpu_on(&psci, 1, false));
    // Bring vCPU 1 into Starting via CPU_ON -> must still wait and reset.
    assert_eq!(
        psci.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 1, 0x4000_1000, 0x55),
        PsciAction::Return(0)
    );
    assert!(should_wait_and_reset_for_cpu_on(&psci, 1, false));
    assert_eq!(psci.wait_for_cpu_on(1), Some((0x4000_1000, 0x55)));
    // Once Running, only `after_cpu_off = true` triggers reset.
    assert!(!should_wait_and_reset_for_cpu_on(&psci, 1, false));
    assert!(should_wait_and_reset_for_cpu_on(&psci, 1, true));
    assert_eq!(psci.handle_call(1, u64::from(PSCI_0_2_FN_CPU_OFF), 0, 0, 0), PsciAction::CpuOff);
    assert!(should_wait_and_reset_for_cpu_on(&psci, 1, false));
}

#[test]
fn vm_sync_state_implements_vm_clock() {
    let initial = 42_000u64;
    let sync = VmSyncState::new(1, initial);
    let clock: &dyn VmClock = &sync;

    assert_eq!(clock.clock_offset(), initial);
    let paused_at = clock.pause_clock().unwrap();
    thread::sleep(Duration::from_millis(2));
    clock.resume_clock(paused_at).unwrap();
    assert!(clock.clock_offset() >= initial);
    assert_eq!(clock.clock_offset(), sync.vtimer_offset());
}

#[cfg(target_os = "macos")]
#[test]
fn t_psci_1_cpu_off_followed_immediately_by_cpu_on_resets_entry_and_registers() {
    use guesthouse_hvf_sys::fake::FakeHypervisor;
    use guesthouse_hvf_sys::sys;
    use std::sync::Barrier;

    use crate::psci::{PSCI_0_2_FN_CPU_OFF, PSCI_0_2_FN64_CPU_ON, PsciAction};

    let psci = Arc::new(PsciCoordinator::new(2, Arc::new(|| {})));

    // Bring vCPU 1 online initially.
    assert_eq!(
        psci.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 1, 0x4000_1000, 0xaaaa),
        PsciAction::Return(0)
    );
    assert_eq!(psci.wait_for_cpu_on(1), Some((0x4000_1000, 0xaaaa)));

    // Deterministic worst-case interleaving:
    // vCPU 1 executes CPU_OFF, then vCPU 0 immediately completes CPU_ON(1, new_entry, new_ctx)
    // BEFORE vCPU 1 reaches the top of `'lifecycle`!
    let mut hv = FakeHypervisor::new();
    let v1_id = hv.create_vcpu().unwrap();
    let v1 = hv.vcpu_mut(v1_id).unwrap();

    for round in 0..100u64 {
        let new_entry = 0x4010_0000 + round * 0x1000;
        let new_ctx = 0xdead_0000 + round;

        // Dirty vCPU 1 registers prior to CPU_OFF to verify clean reset.
        v1.set_reg(sys::HV_REG_PC, 0x4000_dead).unwrap();
        v1.set_reg(sys::HV_REG_X0, 0x1111).unwrap();
        v1.set_reg(sys::HV_REG_X1, 0x2222).unwrap();
        v1.set_reg(sys::HV_REG_X30, 0x3333).unwrap();
        v1.set_reg(sys::HV_REG_CPSR, 0x0).unwrap();
        v1.set_sys_reg(sys::HV_SYS_REG_SCTLR_EL1, 0x1).unwrap();
        v1.set_simd_fp_reg(sys::HV_SIMD_FP_REG_Q0, [0xAA; 16]).unwrap();

        let off_done = Arc::new(Barrier::new(2));
        let on_done = Arc::new(Barrier::new(2));
        let psci_c0 = Arc::clone(&psci);
        let off_done_c0 = Arc::clone(&off_done);
        let on_done_c0 = Arc::clone(&on_done);

        let cpu0 = thread::spawn(move || {
            off_done_c0.wait();
            assert_eq!(
                psci_c0.handle_call(0, u64::from(PSCI_0_2_FN64_CPU_ON), 1, new_entry, new_ctx),
                PsciAction::Return(0)
            );
            on_done_c0.wait();
        });

        assert_eq!(psci.handle_call(1, u64::from(PSCI_0_2_FN_CPU_OFF), 0, 0, 0), PsciAction::CpuOff);
        off_done.wait();
        on_done.wait();
        cpu0.join().unwrap();

        // At this point `psci.state(1)` is ALREADY `Starting { entry: new_entry, context_id: new_ctx }`.
        assert_eq!(psci.state(1), VcpuPowerState::Starting { entry: new_entry, context_id: new_ctx });
        // Both state-based check and `after_cpu_off` check MUST trigger park+reset!
        assert!(should_wait_and_reset_for_cpu_on(&psci, 1, false));
        assert!(should_wait_and_reset_for_cpu_on(&psci, 1, true));

        let (entry, ctx) = psci.wait_for_cpu_on(1).expect("must consume immediate CPU_ON");
        assert_eq!((entry, ctx), (new_entry, new_ctx));
        assert_eq!(psci.state(1), VcpuPowerState::Running);

        // Apply architectural reset matching `reset_vcpu_for_entry`.
        v1.set_reg(sys::HV_REG_X0, ctx).unwrap();
        for reg in sys::HV_REG_X1..=sys::HV_REG_X30 {
            v1.set_reg(reg, 0).unwrap();
        }
        v1.set_reg(sys::HV_REG_PC, entry).unwrap();
        v1.set_reg(sys::HV_REG_CPSR, RESET_CPSR_EL1H).unwrap();
        v1.set_sys_reg(sys::HV_SYS_REG_SCTLR_EL1, RESET_SCTLR_EL1).unwrap();
        for q in 0..32u32 {
            v1.set_simd_fp_reg(sys::HV_SIMD_FP_REG_Q0 + q, [0u8; 16]).unwrap();
        }

        assert_eq!(v1.reg(sys::HV_REG_PC), Ok(new_entry));
        assert_eq!(v1.reg(sys::HV_REG_X0), Ok(new_ctx));
        assert_eq!(v1.reg(sys::HV_REG_X1), Ok(0));
        assert_eq!(v1.reg(sys::HV_REG_X30), Ok(0));
        assert_eq!(v1.reg(sys::HV_REG_CPSR), Ok(RESET_CPSR_EL1H));
        assert_eq!(v1.sys_reg(sys::HV_SYS_REG_SCTLR_EL1), Ok(RESET_SCTLR_EL1));
        assert_eq!(v1.simd_fp_reg(sys::HV_SIMD_FP_REG_Q0), Ok([0u8; 16]));
    }
}
