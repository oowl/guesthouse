// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pausing, stopping and counting all vCPUs together.

use super::*;

#[test]
fn pause_dispatches_split_io_until_interrupted_and_propagates_completion_errors() {
    use crate::hypervisor::kvm::vcpu::{VcpuStep, run_vcpu_loop};

    for fail_completion in [false, true] {
        let clock = Arc::new(MockClock::new(500));
        let coord = Arc::new(KvmVmCoordinator::new(1, clock.clone()));
        let worker = Arc::clone(&coord);
        let (running_tx, running_rx) = std::sync::mpsc::channel();
        let (kick_tx, kick_rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            worker.enter_running(0);
            let mut runs = 0;
            run_vcpu_loop(0, &worker, |immediate_exit, inject_smi, exits| {
                assert!(!inject_smi);
                runs += 1;
                match runs {
                    1 => {
                        assert!(!immediate_exit);
                        running_tx.send(()).unwrap();
                        kick_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                        exits.mmio_isv1 += 1;
                        VcpuStep::Handled
                    }
                    2 => {
                        assert!(immediate_exit);
                        exits.mmio_isv1 += 1;
                        VcpuStep::Handled
                    }
                    3 => {
                        assert!(immediate_exit);
                        if fail_completion {
                            VcpuStep::Exit(ExitReason::Fatal("completion error".into()))
                        } else {
                            VcpuStep::Interrupted
                        }
                    }
                    _ => {
                        assert!(!immediate_exit, "unexpected run while paused");
                        VcpuStep::Exit(ExitReason::PowerOff)
                    }
                }
            });
            worker.mark_exited(0);
        });

        running_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut first_kick = Some(kick_tx);
        let pause = coord.stop_with_kick(Duration::from_secs(2), || {
            if let Some(tx) = first_kick.take() {
                tx.send(()).unwrap();
            }
        });
        if fail_completion {
            assert_eq!(pause, Err(VmmError::Busy));
            assert!(clock.events().is_empty());
            assert_eq!(coord.exit_reason(), Some(ExitReason::Fatal("completion error".into())));
        } else {
            pause.unwrap();
            let stats = coord.accel_stats();
            assert_eq!(stats.vcpus[0].exits.mmio_isv1, 2);
            assert_eq!(stats.vcpus[0].exits.canceled, 1);
            assert_eq!(clock.events(), ["pause:500"]);
            coord.cont().unwrap();
        }
        handle.join().unwrap();
    }
}

#[test]
fn coordinator_stop_cont_barrier_invokes_clock_and_propagates_exit_reasons() {
    let clock = Arc::new(MockClock::new(5_000));
    let coord = Arc::new(KvmVmCoordinator::new(2, clock.clone()));
    let kick_count = Arc::new(AtomicUsize::new(0));

    // Simulate 2 active vCPU threads checking pause/shutdown flags.
    let mut handles = Vec::new();
    for idx in 0..2u32 {
        let c = Arc::clone(&coord);
        handles.push((
            idx,
            thread::spawn(move || {
                c.enter_running(idx);
                while !c.is_shutting_down() {
                    if c.is_paused() {
                        c.wait_if_paused(idx);
                        continue;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                c.mark_exited(idx);
            }),
        ));
    }

    // Wait briefly until both threads enter running state.
    thread::sleep(Duration::from_millis(10));
    let st_running = coord.status();
    assert!(st_running.running);
    assert!(!st_running.paused);
    assert_eq!(st_running.online_vcpus, 2);

    // Synchronous stop() kicks vCPUs, waits for both to park, and calls pause_clock() once.
    let kicks = Arc::clone(&kick_count);
    coord
        .stop_with_kick(Duration::from_secs(1), || {
            kicks.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
    assert!(kick_count.load(Ordering::Relaxed) >= 1);
    assert!(coord.status().paused);
    assert!(!coord.status().running);
    assert_eq!(clock.events(), vec!["pause:5000"]);

    // Second stop() while already paused is idempotent (does not call pause_clock again).
    coord.stop_with_kick(Duration::from_secs(1), || {}).unwrap();
    assert_eq!(clock.events(), vec!["pause:5000"]);

    // cont() restores clock from 5000 and wakes both vCPUs.
    coord.cont().unwrap();
    assert_eq!(clock.events(), vec!["pause:5000", "resume:5000"]);
    assert!(coord.status().running);
    assert!(!coord.status().paused);

    // Second cont() while running is a no-op.
    coord.cont().unwrap();
    assert_eq!(clock.events(), vec!["pause:5000", "resume:5000"]);

    // First shutdown reason wins; subsequent overwrites are ignored.
    coord.request_shutdown(ExitReason::Reset);
    coord.request_shutdown(ExitReason::PowerOff);
    assert_eq!(coord.join_handles(handles), ExitReason::Reset);
    assert_eq!(coord.status().exit_reason.as_deref(), Some("reset"));
    assert_eq!(coord.status().online_vcpus, 0);
}

#[test]
fn coordinator_stop_timeout_rolls_back_and_panic_becomes_fatal() {
    let clock = Arc::new(MockClock::new(100));
    let coord = Arc::new(KvmVmCoordinator::new(1, clock.clone()));
    coord.enter_running(0);

    // vCPU 0 never parks -> stop_with_kick times out and rolls back pause state.
    let err = coord.stop_with_kick(Duration::from_millis(25), || {}).unwrap_err();
    assert!(matches!(err, VmmError::Hypervisor(_)));
    assert!(!coord.is_paused());
    assert!(clock.events().is_empty());

    // If clock.pause_clock() fails, stop() rolls back pause state and returns the clock error.
    let clock2 = Arc::new(MockClock::new(200));
    clock2.fail_pause.store(true, Ordering::Release);
    let coord2 = Arc::new(KvmVmCoordinator::new(1, clock2));
    // vCPU 0 stays parked initially.
    assert!(matches!(
        coord2.stop_with_kick(Duration::from_millis(100), || {}),
        Err(VmmError::Unsupported(_))
    ));
    assert!(!coord2.is_paused());

    // Panicking vCPU thread propagates as ExitReason::Fatal.
    let coord3 = Arc::new(KvmVmCoordinator::new(1, Arc::new(MockClock::new(0))));
    let h = thread::spawn(|| panic!("boom"));
    let reason = coord3.join_handles(vec![(0, h)]);
    assert!(matches!(reason, ExitReason::Fatal(ref msg) if msg.contains("boom")));
}

#[test]
fn sigusr1_kick_handler_omits_sa_restart_and_interrupts_blocking_syscall() {
    use std::os::fd::{FromRawFd, OwnedFd};

    crate::hypervisor::kvm::vcpu::install_vcpu_kick_signal_handler()
        .expect("install_vcpu_kick_signal_handler");

    // Verify SIGUSR1 handler is installed with SA_RESTART explicitly cleared.
    // SAFETY: querying current SIGUSR1 disposition into zeroed sigaction struct.
    let flags = unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        assert_eq!(libc::sigaction(libc::SIGUSR1, std::ptr::null(), &mut old), 0);
        old.sa_flags
    };
    assert_eq!(flags & libc::SA_RESTART, 0, "SIGUSR1 handler must omit SA_RESTART");

    // Create a blocking pipe to simulate a vCPU blocked inside `ioctl(KVM_RUN)`.
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element output array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: both descriptors were created by `pipe2`.
    let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let _wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    let coord = Arc::new(KvmVmCoordinator::new(1, Arc::new(MockClock::new(0))));
    let ready = Arc::new((Mutex::new(false), Condvar::new()));
    let coord_t = Arc::clone(&coord);
    let ready_t = Arc::clone(&ready);

    let handle = thread::spawn(move || {
        coord_t.with_vcpu_thread(0, |_| {
            coord_t.enter_running(0);
            {
                let mut g = ready_t.0.lock().unwrap();
                *g = true;
                ready_t.1.notify_all();
            }
            let mut buf = [0u8; 1];
            // SAFETY: `rd` is an open blocking pipe read descriptor.
            let rc = unsafe { libc::read(std::os::fd::AsRawFd::as_raw_fd(&rd), buf.as_mut_ptr().cast(), 1) };
            let errno = if rc < 0 { std::io::Error::last_os_error().raw_os_error() } else { None };
            (rc, errno)
        })
    });

    // Wait until worker is about to block in `read()`, then kick repeatedly until EINTR.
    {
        let mut g = ready.0.lock().unwrap();
        while !*g {
            g = ready.1.wait(g).unwrap();
        }
    }
    for _ in 0..50 {
        if handle.is_finished() {
            break;
        }
        coord.kick_all_vcpus();
        thread::sleep(Duration::from_millis(2));
    }

    let (rc, errno) = handle.join().unwrap();
    assert_eq!(rc, -1, "blocking syscall should be interrupted by SIGUSR1");
    assert_eq!(errno, Some(libc::EINTR), "SIGUSR1 without SA_RESTART must yield EINTR");
}

#[test]
fn coordinator_accel_stats_sampling_collects_flushed_exit_counts() {
    use crate::traits::VcpuExitCounts;

    let coord = Arc::new(KvmVmCoordinator::new(1, Arc::new(MockClock::new(0))));
    coord.enter_running(0);

    let coord_t = Arc::clone(&coord);
    let stats = coord.sample_accel_stats_with_kick(Duration::from_millis(500), move || {
        let gen_id = coord_t.telemetry_sample_gen();
        let exits = VcpuExitCounts { mmio_isv1: 11, mmio_isv0: 7, canceled: 2, ..Default::default() };
        if let Some(tel) = coord_t.telemetry(0) {
            tel.store_exit_counts(&exits);
            tel.thread_cpu_ns.store(42_000, Ordering::Relaxed);
        }
        coord_t.publish_telemetry_sample(0, gen_id);
    });

    assert!(stats.tso_enabled);
    assert_eq!(stats.online_vcpus, 1);
    assert_eq!(stats.total_vcpus, 1);
    assert_eq!(stats.vcpus.len(), 1);
    assert_eq!(stats.vcpus[0].thread_cpu_ns, 42_000);
    assert_eq!(stats.vcpus[0].exits.mmio_isv1, 11);
    assert_eq!(stats.vcpus[0].exits.mmio_isv0, 7);
    assert_eq!(stats.vcpus[0].exits.canceled, 2);
}

#[test]
fn coordinator_peer_quiesce_excludes_caller_and_interoperates_with_stop_cont() {
    let clock = Arc::new(MockClock::new(7_000));
    let coord = Arc::new(KvmVmCoordinator::new(2, clock.clone()));
    let peer_parked = Arc::new(AtomicBool::new(false));
    let peer_running = Arc::new((Mutex::new(false), Condvar::new()));
    let caller_paused_after_quiesce = Arc::new(AtomicBool::new(false));

    let c1 = Arc::clone(&coord);
    let p1 = Arc::clone(&peer_parked);
    let p1_run = Arc::clone(&peer_running);
    let h1 = thread::spawn(move || {
        c1.enter_running(1);
        *p1_run.0.lock().unwrap() = true;
        p1_run.1.notify_all();
        while !c1.is_shutting_down() {
            if c1.is_paused() {
                p1.store(true, Ordering::Release);
                c1.wait_if_paused(1);
                p1.store(false, Ordering::Release);
                continue;
            }
            thread::sleep(Duration::from_millis(1));
        }
        c1.mark_exited(1);
    });

    let c0 = Arc::clone(&coord);
    let p0_done = Arc::clone(&caller_paused_after_quiesce);
    let p0_wait_peer = Arc::clone(&peer_running);
    let quiesce_held = Arc::new((Mutex::new(false), Condvar::new()));
    let release_quiesce = Arc::new((Mutex::new(false), Condvar::new()));
    let q_held = Arc::clone(&quiesce_held);
    let q_rel = Arc::clone(&release_quiesce);
    let h0 = thread::spawn(move || {
        c0.enter_running(0);
        {
            let mut ready = p0_wait_peer.0.lock().unwrap();
            while !*ready {
                ready = p0_wait_peer.1.wait(ready).unwrap();
            }
        }
        crate::arch::x86_64::with_vcpu_smm_context(0, false, || {
            c0.pause_peers().expect("vCPU 0 quiesces peer vCPU 1");
            assert!(!c0.status().paused, "peer quiesce must not look like host stop()");
            assert!(c0.status().running);
            // Signal main thread that peer quiesce is active so it can start concurrent stop().
            *q_held.0.lock().unwrap() = true;
            q_held.1.notify_all();
            let mut rel = q_rel.0.lock().unwrap();
            while !*rel {
                rel = q_rel.1.wait(rel).unwrap();
            }
            c0.resume_peers().expect("resume peers");
        });
        while !c0.is_shutting_down() {
            if c0.is_paused() {
                p0_done.store(true, Ordering::Release);
                c0.wait_if_paused(0);
                continue;
            }
            thread::sleep(Duration::from_millis(1));
        }
        c0.mark_exited(0);
    });

    {
        let mut held = quiesce_held.0.lock().unwrap();
        while !*held {
            held = quiesce_held.1.wait(held).unwrap();
        }
    }
    assert!(peer_parked.load(Ordering::Acquire), "vCPU 1 must be parked during peer quiesce");

    // Launch concurrent host stop() while vCPU 0 still holds peer quiesce.
    let c_stop = Arc::clone(&coord);
    let stop_handle = thread::spawn(move || c_stop.stop_with_kick(Duration::from_secs(2), || {}));
    thread::sleep(Duration::from_millis(10));
    // Release vCPU 0's peer quiesce: vCPU 1 must stay parked for stop(), and vCPU 0 must now park.
    *release_quiesce.0.lock().unwrap() = true;
    release_quiesce.1.notify_all();

    stop_handle.join().unwrap().expect("concurrent stop() completes cleanly");
    assert!(caller_paused_after_quiesce.load(Ordering::Acquire));
    assert!(peer_parked.load(Ordering::Acquire));
    assert!(coord.status().paused);
    assert_eq!(clock.events(), vec!["pause:7000"]);

    coord.cont().expect("cont after combined quiesce + stop");
    assert_eq!(clock.events(), vec!["pause:7000", "resume:7000"]);

    coord.request_shutdown(ExitReason::PowerOff);
    assert_eq!(coord.join_handles(vec![(0, h0), (1, h1)]), ExitReason::PowerOff);
}

#[test]
fn coordinator_peer_quiesce_timeout_and_fatal_shutdown_cleanly_release_peers() {
    let coord = Arc::new(KvmVmCoordinator::new(2, Arc::new(MockClock::new(0))));
    coord.enter_running(0);
    coord.enter_running(1);

    // Peer 1 never parks -> pause_peers times out and restores pause_requested=false.
    let err = coord
        .pause_peers_with_kick(Duration::from_millis(25), Some(0), |exclude| {
            assert_eq!(exclude, Some(0));
        })
        .unwrap_err();
    assert!(matches!(err, VmmError::Hypervisor(_)));
    assert!(!coord.is_paused());

    // Now simulate a fatal rollback while peer 1 is quiesced: request_shutdown(Fatal) must
    // wake peer 1 so it exits cleanly instead of hanging in wait_if_paused.
    let coord2 = Arc::new(KvmVmCoordinator::new(2, Arc::new(MockClock::new(0))));
    let c1 = Arc::clone(&coord2);
    let h1 = thread::spawn(move || {
        c1.enter_running(1);
        while !c1.is_shutting_down() {
            if c1.is_paused() {
                c1.wait_if_paused(1);
                continue;
            }
            thread::sleep(Duration::from_millis(1));
        }
        c1.mark_exited(1);
    });
    thread::sleep(Duration::from_millis(10));
    coord2.pause_peers_with_kick(Duration::from_secs(1), Some(0), |_| {}).expect("quiesce peer 1");
    coord2.request_shutdown(ExitReason::Fatal("rollback failed".into()));
    let reason = coord2.join_handles(vec![(1, h1)]);
    assert_eq!(reason, ExitReason::Fatal("rollback failed".into()));
}
