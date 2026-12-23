// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod coordinator;
mod smm;

use super::*;
use crate::arch::x86_64::{SmiInjector, SmiTarget, current_vcpu_in_smm, current_vcpu_index};
use crate::hypervisor::kvm::vcpu::{
    CpuAffinity, KvmStartGate, KvmVcpuConfig, KvmVcpuStartGuard, KvmVmCoordinator, classify_system_event,
    current_thread_affinity, pin_current_thread, triple_fault_detail,
};
use kvm_bindings::{
    KVM_SYSTEM_EVENT_CRASH, KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_SYSTEM_EVENT_SUSPEND,
    KVM_SYSTEM_EVENT_WAKEUP,
};

struct MockClock {
    events: Mutex<Vec<String>>,
    next_guest_ns: AtomicUsize,
    fail_pause: AtomicBool,
    fail_resume: AtomicBool,
}

impl MockClock {
    fn new(initial_guest_ns: usize) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            next_guest_ns: AtomicUsize::new(initial_guest_ns),
            fail_pause: AtomicBool::new(false),
            fail_resume: AtomicBool::new(false),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl VmClock for MockClock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        if self.fail_pause.load(Ordering::Acquire) {
            return Err(VmmError::unsupported("mock clock pause failure"));
        }
        let ts = self.next_guest_ns.fetch_add(100, Ordering::Relaxed) as u64;
        self.events.lock().unwrap().push(format!("pause:{ts}"));
        Ok(ts)
    }

    fn resume_clock(&self, paused_at: u64) -> Result<(), VmmError> {
        if self.fail_resume.load(Ordering::Acquire) {
            return Err(VmmError::unsupported("mock clock resume failure"));
        }
        self.events.lock().unwrap().push(format!("resume:{paused_at}"));
        Ok(())
    }

    fn clock_offset(&self) -> u64 {
        0
    }
}

#[test]
fn hyperv_exits_forward_synic_and_write_back_the_full_hypercall_result() {
    use crate::devices::vmbus::{
        HV_STATUS_INVALID_HYPERCALL_CODE, HV_X64_MSR_SIMP, HypercallInfo, SynicMsrUpdate, VmbusExitHandler,
    };
    use crate::hypervisor::kvm::vcpu::hypercall_longmode;
    use kvm_bindings::{KVM_EXIT_HYPERV_HCALL, KVM_EXIT_HYPERV_SYNIC, kvm_hyperv_exit, kvm_sregs};

    #[derive(Default)]
    struct Handler {
        update: Mutex<Option<SynicMsrUpdate>>,
        call: Mutex<Option<HypercallInfo>>,
    }

    impl VmbusExitHandler for Handler {
        fn on_synic_msr(&self, update: SynicMsrUpdate) {
            *self.update.lock().unwrap() = Some(update);
        }

        fn on_hypercall(&self, call: HypercallInfo) -> u64 {
            *self.call.lock().unwrap() = Some(call);
            0xabcd_0000_0000_0012
        }
    }

    let handler = Arc::new(Handler::default());
    let coord = KvmVmCoordinator::from_config(
        &KvmVcpuConfig { num_vcpus: 2, hyperv_handler: Some(handler.clone()), ..Default::default() },
        Arc::new(MockClock::new(0)),
    );
    let mut exit = kvm_hyperv_exit { type_: KVM_EXIT_HYPERV_SYNIC, ..Default::default() };
    exit.u.synic.msr = HV_X64_MSR_SIMP;
    exit.u.synic.control = 1;
    exit.u.synic.evt_page = 0x1_0000_1001;
    exit.u.synic.msg_page = 0x2_0000_2001;
    coord.dispatch_hyperv_exit(1, &mut exit, false).unwrap();
    assert_eq!(
        *handler.update.lock().unwrap(),
        Some(SynicMsrUpdate {
            vcpu_idx: 1,
            msr: HV_X64_MSR_SIMP,
            control: 1,
            evt_page: 0x1_0000_1001,
            msg_page: 0x2_0000_2001,
        })
    );
    assert!(handler.call.lock().unwrap().is_none());

    let mut sregs = kvm_sregs::default();
    sregs.cs.l = 1;
    assert!(!hypercall_longmode(&sregs));
    sregs.efer = 1 << 10;
    exit.type_ = KVM_EXIT_HYPERV_HCALL;
    let input = 0x1_005d;
    let params = [0x1234_5678_89ab_cdef, 0x1_0020_0000];
    exit.u.hcall.input = input;
    exit.u.hcall.params = params;
    for longmode in [true, false] {
        sregs.cs.l = u8::from(longmode);
        exit.u.hcall.result = 0;
        coord.dispatch_hyperv_exit(0, &mut exit, hypercall_longmode(&sregs)).unwrap();
        assert_eq!(
            handler.call.lock().unwrap().take(),
            Some(HypercallInfo { vcpu_idx: 0, input, params, longmode, signal_event_inlined: true })
        );
        // SAFETY: The test initialized the HCALL member above.
        let hcall = unsafe { exit.u.hcall };
        assert_eq!(hcall.result, 0xabcd_0000_0000_0012);
        assert_eq!((hcall.input, hcall.params), (input, params));
    }
    let disabled = KvmVmCoordinator::new(1, Arc::new(MockClock::new(0)));
    disabled.dispatch_hyperv_exit(0, &mut exit, false).unwrap();
    // SAFETY: The HCALL member is still active.
    assert_eq!(unsafe { exit.u.hcall.result }, u64::from(HV_STATUS_INVALID_HYPERCALL_CODE));
    exit.type_ = u32::MAX;
    assert!(matches!(coord.dispatch_hyperv_exit(0, &mut exit, false), Err(VmmError::Unsupported(_))));
}

#[test]
fn cpu_affinity_parsing_and_config_validation() {
    assert_eq!(CpuAffinity::parse("").unwrap().as_slice(), &[]);
    assert_eq!(
        CpuAffinity::parse("0, 2, 4-6, -, auto, none").unwrap().as_slice(),
        &[Some(0), Some(2), Some(4), Some(5), Some(6), None, None, None]
    );
    let aff = CpuAffinity::parse("1-2").unwrap();
    assert_eq!(aff.for_vcpus(4), vec![Some(1), Some(2), None, None]);
    assert_eq!(aff.for_vcpus(1), vec![Some(1)]);

    // Invalid specifications rejected cleanly.
    assert!(matches!(CpuAffinity::parse("5-2"), Err(VmmError::BadArgument(_))));
    assert!(matches!(CpuAffinity::parse("0,,2"), Err(VmmError::BadArgument(_))));
    assert!(matches!(CpuAffinity::parse("1-2-3"), Err(VmmError::BadArgument(_))));
    assert!(matches!(CpuAffinity::parse("cpu0"), Err(VmmError::BadArgument(_))));
    assert!(matches!(CpuAffinity::parse(&format!("{}", libc::CPU_SETSIZE)), Err(VmmError::BadArgument(_))));

    let bad_zero = KvmVcpuConfig { num_vcpus: 0, ..Default::default() };
    assert!(matches!(bad_zero.validate(), Err(VmmError::BadArgument(_))));

    let bad_cpu = KvmVcpuConfig {
        num_vcpus: 2,
        cpu_affinity: vec![Some(0), Some(libc::CPU_SETSIZE as usize)],
        ..Default::default()
    };
    assert!(matches!(bad_cpu.validate(), Err(VmmError::BadArgument(_))));

    let good = KvmVcpuConfig {
        num_vcpus: 2,
        cpu_affinity: vec![Some(0), None],
        halt_poll_ns: Some(0),
        ..Default::default()
    };
    good.validate().unwrap();
}

#[test]
fn pin_current_thread_pins_worker_to_allowed_host_cpu() {
    let allowed = current_thread_affinity().expect("sched_getaffinity");
    assert!(!allowed.is_empty());
    let target_cpu = allowed[0];

    let observed = thread::spawn(move || {
        pin_current_thread(target_cpu).expect("pin_current_thread");
        current_thread_affinity().expect("sched_getaffinity after pin")
    })
    .join()
    .unwrap();
    assert_eq!(observed, vec![target_cpu]);
}

#[test]
fn triple_fault_detail_survives_registers_that_cannot_be_read() {
    let sregs = kvm_bindings::kvm_sregs { cr0: 1, cr3: 0x9000, cr4: 0x20, efer: 0x500, ..Default::default() };
    for rip in [Some(0xfff0), None] {
        for control in [Some(&sregs), None] {
            let msg = triple_fault_detail(3, rip, control);
            assert!(msg.contains("vCPU 3 triple fault (KVM_EXIT_SHUTDOWN)"));
            assert!(msg.contains(if rip.is_some() { "RIP=0xfff0" } else { "RIP=unavailable" }));
            if control.is_some() {
                assert!(msg.contains("CR0=0x1 CR3=0x9000 CR4=0x20 EFER=0x500"));
            } else {
                assert!(msg.contains("CR0/CR3/CR4/EFER unavailable"));
            }
        }
    }
}

#[test]
fn system_event_classification() {
    assert_eq!(classify_system_event(0, KVM_SYSTEM_EVENT_SHUTDOWN), Some(ExitReason::PowerOff));
    assert_eq!(classify_system_event(0, KVM_SYSTEM_EVENT_RESET), Some(ExitReason::Reset));
    assert!(matches!(classify_system_event(1, KVM_SYSTEM_EVENT_CRASH), Some(ExitReason::Fatal(_))));
    assert_eq!(classify_system_event(0, KVM_SYSTEM_EVENT_WAKEUP), None);
    assert_eq!(classify_system_event(0, KVM_SYSTEM_EVENT_SUSPEND), None);
    assert!(matches!(classify_system_event(0, 999), Some(ExitReason::Fatal(_))));
}

#[test]
fn start_gate_serializes_order_holds_until_release_and_aborts_on_drop() {
    let gate = Arc::new(KvmStartGate::new());
    let init_order = Arc::new(Mutex::new(Vec::new()));
    let released_count = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for idx in (0..4u32).rev() {
        let g = Arc::clone(&gate);
        let order = Arc::clone(&init_order);
        let released = Arc::clone(&released_count);
        handles.push(thread::spawn(move || {
            assert!(g.wait_turn(idx));
            order.lock().unwrap().push(idx);
            if g.finish_ok_and_wait_go() {
                released.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }

    gate.wait_all_ready(4).unwrap();
    assert_eq!(*init_order.lock().unwrap(), vec![0, 1, 2, 3]);
    assert_eq!(released_count.load(Ordering::SeqCst), 0);

    let guard = KvmVcpuStartGuard::new(Arc::clone(&gate));
    guard.release();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(released_count.load(Ordering::SeqCst), 4);

    // Dropping KvmVcpuStartGuard without `.release()` aborts parked threads cleanly.
    let gate2 = Arc::new(KvmStartGate::new());
    let g2 = Arc::clone(&gate2);
    let ran = Arc::new(AtomicBool::new(false));
    let ran_t = Arc::clone(&ran);
    let h2 = thread::spawn(move || {
        assert!(g2.wait_turn(0));
        if g2.finish_ok_and_wait_go() {
            ran_t.store(true, Ordering::SeqCst);
        }
    });
    gate2.wait_all_ready(1).unwrap();
    let guard2 = KvmVcpuStartGuard::new(Arc::clone(&gate2));
    drop(guard2);
    h2.join().unwrap();
    assert!(!ran.load(Ordering::SeqCst));

    // Init failure on vCPU 1 propagates immediately and unblocks vCPU 0 and vCPU 2.
    let gate3 = Arc::new(KvmStartGate::new());
    let mut h3 = Vec::new();
    for idx in 0..3u32 {
        let g = Arc::clone(&gate3);
        h3.push(thread::spawn(move || {
            if !g.wait_turn(idx) {
                return;
            }
            if idx == 1 {
                g.finish_err(VmmError::NoResources);
            } else {
                let ok = g.finish_ok_and_wait_go();
                assert!(!ok);
            }
        }));
    }
    assert_eq!(gate3.wait_all_ready(3), Err(VmmError::NoResources));
    for h in h3 {
        h.join().unwrap();
    }
}

#[test]
fn init_panic_aborts_the_start_gate_and_unregisters_the_worker() {
    crate::hypervisor::kvm::vcpu::install_vcpu_kick_signal_handler().unwrap();
    let coord = Arc::new(KvmVmCoordinator::new(2, Arc::new(MockClock::new(0))));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let waiting = Arc::clone(&coord);
    let waiter = thread::spawn(move || {
        waiting.with_vcpu_thread(1, |gate| {
            ready_tx.send(()).unwrap();
            result_tx.send(gate.wait_all_ready(2)).unwrap();
            assert!(!gate.wait_turn(1));
        });
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let worker = Arc::clone(&coord);
    let failing = thread::spawn(move || {
        worker.with_vcpu_thread(0, |gate| {
            assert!(gate.wait_turn(0));
            panic!("simulated init failure");
        });
    });
    let result = result_rx.recv_timeout(Duration::from_secs(2)).expect("startup waiter must wake");
    assert!(matches!(result, Err(VmmError::Hypervisor(msg)) if msg.contains("panicked")));
    assert!(failing.join().is_err());
    waiter.join().unwrap();
    assert!(matches!(coord.exit_reason(), Some(ExitReason::Fatal(_))));
    assert_eq!(coord.status().online_vcpus, 0);
}

#[test]
fn vcpu_thread_ids_are_the_kernel_s_numbers_once_every_vcpu_has_a_thread() {
    let coord = Arc::new(KvmVmCoordinator::new(2, Arc::new(MockClock::new(0))));
    assert_eq!(coord.vcpu_thread_ids(), None);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let mut workers = Vec::new();
    for idx in [1u32, 0] {
        let (coord, ready_tx) = (Arc::clone(&coord), ready_tx.clone());
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            coord.with_vcpu_thread(idx, |_| {
                // The folder's name is the number the rest of the PC knows the thread by.
                let name = std::fs::read_link("/proc/thread-self").unwrap();
                let tid: u32 = name.file_name().unwrap().to_str().unwrap().parse().unwrap();
                ready_tx.send((idx, tid)).unwrap();
                let _ = go_rx.recv();
            });
        });
        let (_, tid) = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        workers.push((tid, go_tx, handle));
    }
    assert_eq!(coord.vcpu_thread_ids(), Some(vec![workers[1].0, workers[0].0]));
    let (_, go_tx, handle) = workers.pop().unwrap();
    drop(go_tx);
    handle.join().unwrap();
    assert_eq!(coord.vcpu_thread_ids(), None, "a vCPU that ended has no thread");
    let (_, go_tx, handle) = workers.pop().unwrap();
    drop(go_tx);
    handle.join().unwrap();
}

#[test]
fn shutdown_rekicks_when_the_first_signal_arrives_before_the_blocking_run() {
    crate::hypervisor::kvm::vcpu::install_vcpu_kick_signal_handler().unwrap();
    let coord = Arc::new(KvmVmCoordinator::new(1, Arc::new(MockClock::new(0))));
    let worker = Arc::clone(&coord);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        worker.with_vcpu_thread(0, |_| {
            worker.enter_running(0);
            assert!(!worker.is_shutting_down());
            // SIGUSR1 to the calling thread is handled before pthread_kill returns.
            // This simulates losing the first kick just before entering KVM_RUN.
            worker.request_shutdown(ExitReason::Quit);
            ready_tx.send(()).unwrap();
            // SAFETY: poll with zero fds blocks only for a signal or the test deadline.
            let rc = unsafe { libc::poll(std::ptr::null_mut(), 0, 2000) };
            let error = std::io::Error::last_os_error();
            assert_eq!(rc, -1, "timed out waiting for another shutdown kick");
            assert_eq!(error.raw_os_error(), Some(libc::EINTR));
        });
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let start = std::time::Instant::now();
    assert_eq!(coord.join_handles(vec![(0, handle)]), ExitReason::Quit);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(coord.status().online_vcpus, 0);
}
