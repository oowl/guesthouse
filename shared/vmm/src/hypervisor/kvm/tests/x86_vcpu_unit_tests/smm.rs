// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! System management interrupts, and the memory only they may see.

use super::*;

fn smm_coordinator(num_vcpus: u32) -> Arc<KvmVmCoordinator> {
    Arc::new(KvmVmCoordinator::from_config(
        &KvmVcpuConfig {
            num_vcpus,
            smm_enabled: true,
            smm_flash_range: Some((0xff00_0000, 0x10000)),
            ..Default::default()
        },
        Arc::new(MockClock::new(0)),
    ))
}

#[test]
fn smm_requires_a_valid_active_vcpu_event() {
    use crate::hypervisor::kvm::vcpu::events_in_smm;
    use kvm_bindings::{KVM_VCPUEVENT_VALID_SMM, kvm_vcpu_events};

    let mut events = kvm_vcpu_events::default();
    events.smi.smm = 1;
    assert!(!events_in_smm(&events));
    events.flags = KVM_VCPUEVENT_VALID_SMM;
    assert!(events_in_smm(&events));
    events.smi.smm = 0;
    assert!(!events_in_smm(&events));
}

#[test]
fn smi_targets_the_trapping_vcpu_and_flash_context_is_scoped() {
    let coord = smm_coordinator(3);
    assert!(!coord.in_flash(0xfeff_ffff));
    assert!(coord.in_flash(0xff00_0000));
    assert!(coord.in_flash(0xff00_ffff));
    assert!(!coord.in_flash(0xff01_0000));
    coord.with_exit_context(2, false, || {
        assert_eq!(current_vcpu_index(), Some(2));
        assert!(!current_vcpu_in_smm());
        coord.inject_smi(SmiTarget::CurrentVcpu).unwrap();
        coord.inject_smi(SmiTarget::CurrentVcpu).unwrap();
        coord.with_exit_context(2, true, || assert!(current_vcpu_in_smm()));
        assert!(!current_vcpu_in_smm());
    });
    assert_eq!(current_vcpu_index(), None);
    assert!(!coord.take_smi_pending(0));
    assert!(!coord.take_smi_pending(1));
    assert!(coord.take_smi_pending(2));
    assert!(!coord.take_smi_pending(2), "repeated SMIs coalesce");
    coord.with_exit_context(3, false, || {
        assert!(matches!(coord.inject_smi(SmiTarget::CurrentVcpu), Err(VmmError::BadArgument(_))));
    });

    let disabled = KvmVmCoordinator::from_config(
        &KvmVcpuConfig { smm_flash_range: Some((0xff00_0000, 0x10000)), ..Default::default() },
        Arc::new(MockClock::new(0)),
    );
    assert!(!disabled.in_flash(0xff00_0000));
    disabled.with_exit_context(0, true, || assert_eq!(current_vcpu_index(), None));
}

#[test]
fn broadcast_and_external_smis_kick_only_remote_targets() {
    use crate::hypervisor::kvm::vcpu::install_vcpu_kick_signal_handler;
    use std::sync::mpsc;

    install_vcpu_kick_signal_handler().unwrap();
    for broadcast in [true, false] {
        let coord = smm_coordinator(3);
        let (ready_tx, ready_rx) = mpsc::channel();
        let mut workers = Vec::new();
        for idx in 0..3 {
            let worker = Arc::clone(&coord);
            let ready = ready_tx.clone();
            let (check_tx, check_rx) = mpsc::channel();
            let handle = thread::spawn(move || {
                worker.with_vcpu_thread(idx, |_| {
                    // Stand in for the KVM run page with two shared mappings of a memfd.
                    let page = host_page_size();
                    let mem = GuestMemory::new_shm(0, page).unwrap();
                    worker.register_smm_run(idx, &mem.fd(), page).unwrap();
                    let flag = || {
                        let mut byte = [0];
                        mem.read_bytes(
                            std::mem::offset_of!(kvm_bindings::kvm_run, immediate_exit) as u64,
                            &mut byte,
                        )
                        .unwrap();
                        byte[0]
                    };
                    // Block SIGUSR1 on this worker so the kick can be observed deterministically.
                    // SAFETY: the set is initialized before use and belongs to this stack.
                    unsafe {
                        let mut set: libc::sigset_t = std::mem::zeroed();
                        libc::sigemptyset(&mut set);
                        libc::sigaddset(&mut set, libc::SIGUSR1);
                        assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()), 0);
                    }
                    ready.send(()).unwrap();
                    check_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    // SAFETY: sigpending fills the local set before sigismember reads it.
                    let signaled = unsafe {
                        let mut set: libc::sigset_t = std::mem::zeroed();
                        assert_eq!(libc::sigpending(&mut set), 0);
                        libc::sigismember(&set, libc::SIGUSR1) == 1
                    };
                    let kicked = if broadcast { idx != 1 } else { idx == 0 };
                    assert_eq!(signaled, kicked);
                    assert_eq!(flag(), u8::from(kicked));
                    assert_eq!(worker.take_smi_pending(idx), broadcast || idx == 0);
                    assert_eq!(flag(), 0);
                    assert!(!worker.take_smi_pending(idx));
                });
            });
            workers.push((check_tx, handle));
        }
        for _ in 0..3 {
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        if broadcast {
            coord.with_exit_context(1, false, || coord.inject_smi(SmiTarget::Broadcast).unwrap());
        } else {
            coord.inject_smi(SmiTarget::CurrentVcpu).unwrap(); // External caller targets vCPU 0.
        }
        for (check, handle) in workers {
            check.send(()).unwrap();
            handle.join().unwrap();
        }
    }
}

#[test]
fn halted_smi_waits_for_resume_and_shutdown_can_cancel_it() {
    use crate::hypervisor::kvm::vcpu::{VcpuStep, run_vcpu_loop};
    use std::sync::mpsc;

    for shutdown in [true, false] {
        let coord = smm_coordinator(1);
        coord.enter_running(0);
        let worker = Arc::clone(&coord);
        let (run_tx, run_rx) = mpsc::channel();
        let (halt_tx, halt_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut runs = 0;
            run_vcpu_loop(0, &worker, |pausing, inject_smi, _| {
                runs += 1;
                assert!(!pausing, "HLT has no I/O to complete during pause");
                if runs == 1 {
                    assert!(!inject_smi);
                    run_tx.send(()).unwrap();
                    halt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    VcpuStep::Halted
                } else {
                    assert!(inject_smi);
                    VcpuStep::Exit(ExitReason::PowerOff)
                }
            });
            done_tx.send(runs).unwrap();
            worker.mark_exited(0);
        });
        run_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut first_kick = Some(halt_tx);
        coord
            .stop_with_kick(Duration::from_secs(2), || {
                if let Some(tx) = first_kick.take() {
                    coord.inject_smi(SmiTarget::Broadcast).unwrap();
                    tx.send(()).unwrap();
                }
            })
            .unwrap();
        assert!(done_rx.try_recv().is_err());
        if shutdown {
            coord.request_shutdown(ExitReason::Quit);
        } else {
            coord.cont().unwrap();
        }
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), if shutdown { 1 } else { 2 });
        handle.join().unwrap();
    }
}

#[test]
fn q35_quiesce_allows_peer_config_exits_during_tseg_resize_and_reset() {
    use crate::arch::x86_64::{Q35HostBridge, SmmCoordinator};
    use crate::pci::PciDevice;
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_secs(2);
    for reset in [false, true] {
        let coord = smm_coordinator(2);
        let mem = Arc::new(GuestMemory::new_shm(0, 16 << 20).unwrap());
        let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(())));
        mapper.map_guest_memory_with_smm(&mem, true).unwrap();
        let smm = Arc::new(SmmCoordinator::new(mapper.clone(), coord.clone(), 16 << 20));
        let mch = Arc::new(Q35HostBridge::new_with_smm(smm.clone()));
        mch.config_write(0x9d, 1, 0x48);
        let before = smm.current_layout();
        assert_eq!(before.tseg_size, 1 << 20);

        let (kick_tx, kick_rx) = mpsc::channel();
        let pause = coord.clone();
        let resume = coord.clone();
        mapper.set_quiesce_hooks(
            Arc::new(move || {
                pause.pause_peers_with_kick(TIMEOUT, current_vcpu_index(), |caller| {
                    assert_eq!(caller, Some(0));
                    kick_tx.send(()).unwrap();
                })
            }),
            Arc::new(move || resume.resume_peers()),
        );
        coord.enter_running(0);
        coord.enter_running(1);
        let peer = coord.clone();
        let bridge = mch.clone();
        let coordinator = smm.clone();
        let handle = thread::spawn(move || {
            kick_rx.recv_timeout(TIMEOUT).expect("resize must kick the peer");
            peer.with_exit_context(1, false, || {
                // Finish an outstanding PCI exit before parking. Reads see
                // the committed state, and competing updates fail promptly.
                assert_eq!(bridge.config_read(0xac, 4), before.tseg_base);
                assert_eq!(coordinator.current_layout(), before);
                bridge.config_write(0x60, 1, 0);
                assert_eq!(bridge.config_read(0x60, 1), 0);
                bridge.config_write(0x9e, 1, 0x05);
                assert_eq!(bridge.config_read(0x9e, 1), 0x78); // E_SMERR, old size
                assert_eq!(coordinator.apply_layout(before), Err(VmmError::Busy));
                assert_eq!(coordinator.reset(), Err(VmmError::Busy));
            });
            assert!(peer.wait_if_paused(1), "peer missed the quiesce barrier");
        });
        coord.with_exit_context(0, false, || {
            if reset {
                mch.reset();
            } else {
                mch.config_write(0x9e, 1, 0x02);
            }
        });
        handle.join().unwrap();
        assert!(!coord.is_paused());
        if reset {
            assert_eq!(mch.config_read(0x9d, 2), 0x3802);
            assert_eq!(smm.current_layout().tseg_size, 0);
        } else {
            assert_eq!(mch.config_read(0x60, 1), 0);
            assert_eq!(mch.config_read(0x9e, 1), 0x7a); // Preserve the peer's error.
            assert_eq!(smm.current_layout().tseg_size, 2 << 20);
        }
        assert_eq!(mch.config_read(0xac, 4), smm.current_layout().tseg_base);
    }
}

#[test]
fn locked_smram_blocks_fw_cfg_dma_and_ramfb_capture_to_aseg_and_tseg() {
    use crate::arch::x86_64::{Q35HostBridge, SmiInjector, SmiTarget, SmmCoordinator};
    use crate::devices::fw_cfg::FwCfg;
    use crate::devices::ramfb::{DRM_FORMAT_XRGB8888, RAMFB_CFG_SIZE, RamFb, RamFbConfig, RamFbFrameSink};
    use crate::pci::bus::PciDevice;

    struct NoopSmi;
    impl SmiInjector for NoopSmi {
        fn inject_smi(&self, _target: SmiTarget) -> Result<(), VmmError> {
            Ok(())
        }
    }
    struct PanicSink;
    impl RamFbFrameSink for PanicSink {
        fn publish_frame(&self, _w: u32, _h: u32, _stride: u32, _fourcc: u32, _pixels: &[u8]) {
            panic!("RamFb must not read or publish locked SMRAM");
        }
    }

    const LOW: usize = 8 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    // Seed recognizable bytes in ASEG (0xA0000) and TSEG (7 MiB..8 MiB) while open.
    mem.write_bytes(0xa0000, &[0xAA; 64]).unwrap();
    mem.write_bytes(7 << 20, &[0xBB; 64]).unwrap();

    let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(16, false, |_, _| Ok(())));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();

    let smm = Arc::new(SmmCoordinator::new(
        Arc::clone(&mapper) as Arc<dyn SmmMemoryController>,
        Arc::new(NoopSmi),
        LOW as u64,
    ));
    let q35 = Q35HostBridge::new_with_smm(Arc::clone(&smm));

    // Pre-configure RamFb pointing at ASEG BEFORE SMRAM is locked (TOCTOU check).
    let fw_cfg = FwCfg::new(1, Arc::clone(&mem));
    let ramfb = RamFb::install(&fw_cfg, Arc::clone(&mem), Arc::new(PanicSink));
    // Discover `etc/ramfb` selector from fw_cfg file directory (0x0019), just like OVMF.
    fw_cfg.select_selector(0x0019);
    let file_count = u32::from_be_bytes([
        fw_cfg.read_data_bytes(1) as u8,
        fw_cfg.read_data_bytes(1) as u8,
        fw_cfg.read_data_bytes(1) as u8,
        fw_cfg.read_data_bytes(1) as u8,
    ]);
    let mut ramfb_sel = None;
    for _ in 0..file_count {
        let mut entry = [0u8; 64];
        for b in &mut entry {
            *b = fw_cfg.read_data_bytes(1) as u8;
        }
        let sel = u16::from_be_bytes([entry[4], entry[5]]);
        let name_end = entry[8..].iter().position(|&b| b == 0).unwrap_or(56);
        if &entry[8..8 + name_end] == b"etc/ramfb" {
            ramfb_sel = Some(sel);
        }
    }
    let ramfb_sel = ramfb_sel.expect("etc/ramfb must be listed in fw_cfg file directory");
    let write_ramfb_dma = |fb_gpa: u64| {
        let cfg = RamFbConfig {
            addr: fb_gpa,
            fourcc: DRM_FORMAT_XRGB8888,
            flags: 0,
            width: 4,
            height: 4,
            stride: 16,
        };
        let payload_gpa = 0x21000u64;
        let desc_gpa = 0x20000u64;
        mem.write_bytes(payload_gpa, &cfg.encode()).unwrap();
        let ctl = (u32::from(ramfb_sel) << 16) | 0x08 | 0x10; // SELECT | WRITE
        let mut desc = [0u8; 16];
        desc[0..4].copy_from_slice(&ctl.to_be_bytes());
        desc[4..8].copy_from_slice(&(RAMFB_CFG_SIZE as u32).to_be_bytes());
        desc[8..16].copy_from_slice(&payload_gpa.to_be_bytes());
        mem.write_bytes(desc_gpa, &desc).unwrap();
        fw_cfg.write_dma_addr(desc_gpa);
    };
    write_ramfb_dma(0xa0000);
    assert_eq!(ramfb.current_config().map(|c| c.addr), Some(0xa0000));

    // Program ESMRAMC (T_EN=1, 1 MiB TSEG = 7 MiB..8 MiB) first, then lock SMRAM (G_SMRAME | D_LCK).
    q35.config_write(0x9e, 1, 0x01); // ESMRAMC: T_EN=1, TSEG_SZ=00 (1 MiB)
    q35.config_write(0x9d, 1, 0x18); // SMRAM: G_SMRAME (0x08) | D_LCK (0x10), D_OPEN=0
    // Post-lock attempts to reopen SMRAM or disable TSEG must be ignored by Q35 MCH.
    q35.config_write(0x9d, 1, 0x48);
    q35.config_write(0x9e, 1, 0x00);

    // 1. Direct GuestMemory DMA reads/writes into ASEG and TSEG must fail.
    let mut probe = [0u8; 16];
    assert!(mem.read_bytes(0xa0000, &mut probe).is_none());
    assert!(mem.read_bytes(7 << 20, &mut probe).is_none());
    assert!(mem.write_bytes(0xa0000, &[0; 16]).is_none());
    assert!(mem.write_bytes(7 << 20, &[0; 16]).is_none());

    // 2. Previously armed RamFb pointing at now-locked ASEG must refuse capture.
    assert!(!ramfb.capture_once(), "pre-armed RamFb must refuse capture once ASEG locks");

    // 3. Newly configuring RamFb via fw_cfg DMA to point at locked TSEG must be rejected.
    write_ramfb_dma(7 << 20);
    assert_ne!(
        ramfb.current_config().map(|c| c.addr),
        Some(7 << 20),
        "RamFb must reject locked TSEG configuration"
    );
    assert!(!ramfb.capture_once());

    // 4. fw_cfg DMA read targeting ASEG or TSEG must fail with FW_CFG_DMA_CTL_ERROR.
    for target_gpa in [0xa0000u64, 7u64 << 20] {
        let desc_gpa = 0x20000u64;
        let mut desc = [0u8; 16];
        // SELECT(0x08) | READ(0x02), selector = 0x0000 (signature "QEMU")
        desc[0..4].copy_from_slice(&0x0000_000au32.to_be_bytes());
        desc[4..8].copy_from_slice(&4u32.to_be_bytes());
        desc[8..16].copy_from_slice(&target_gpa.to_be_bytes());
        mem.write_bytes(desc_gpa, &desc).unwrap();
        fw_cfg.write_dma_addr(desc_gpa);
        let mut ctl = [0u8; 4];
        mem.read_bytes(desc_gpa, &mut ctl).unwrap();
        assert_eq!(u32::from_be_bytes(ctl), 0x01, "fw_cfg DMA into locked SMRAM 0x{target_gpa:x} must error");
    }

    // Shared backing bytes were scrubbed on close so external `--ram-fd` holders cannot read SMRAM.
    mem.set_smm_dma_exclusions(false, None);
    let mut scrubbed_aseg = [0xffu8; 64];
    let mut scrubbed_tseg = [0xffu8; 64];
    mem.read_bytes(0xa0000, &mut scrubbed_aseg).unwrap();
    mem.read_bytes(7 << 20, &mut scrubbed_tseg).unwrap();
    assert_eq!(scrubbed_aseg, [0u8; 64]);
    assert_eq!(scrubbed_tseg, [0u8; 64]);

    // Reopening SMRAM restores the original bytes intact from VMM-private SMRAM backing.
    mapper.apply_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    let mut after_aseg = [0u8; 64];
    let mut after_tseg = [0u8; 64];
    mem.read_bytes(0xa0000, &mut after_aseg).unwrap();
    mem.read_bytes(7 << 20, &mut after_tseg).unwrap();
    assert_eq!(after_aseg, [0xAA; 64]);
    assert_eq!(after_tseg, [0xBB; 64]);
}

#[test]
fn dma_drain_completes_under_continuous_unrelated_post_publication_io() {
    use crate::arch::x86_64::{Q35HostBridge, SmiInjector, SmiTarget, SmmCoordinator};
    use crate::pci::bus::PciDevice;

    struct NoopSmi;
    impl SmiInjector for NoopSmi {
        fn inject_smi(&self, _target: SmiTarget) -> Result<(), VmmError> {
            Ok(())
        }
    }

    const LOW: usize = 8 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(16, false, |_, _| Ok(())));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let smm = Arc::new(SmmCoordinator::new(
        Arc::clone(&mapper) as Arc<dyn SmmMemoryController>,
        Arc::new(NoopSmi),
        LOW as u64,
    ));
    let q35 = Arc::new(Q35HostBridge::new_with_smm(smm));

    // Hold one pre-publication DMA transfer open before ASEG closes.
    let pre_guard = mem.begin_dma();
    let q35_bg = Arc::clone(&q35);
    let close_done = Arc::new(AtomicBool::new(false));
    let close_done_bg = Arc::clone(&close_done);
    let closer = thread::spawn(move || {
        // Enable G_SMRAME with D_OPEN=0 to close ASEG.
        q35_bg.config_write(0x9d, 1, 0x08);
        close_done_bg.store(true, Ordering::Release);
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !mem.dma_drain_pending() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for DMA drain");
        thread::sleep(Duration::from_millis(1));
    }

    // Start a continuous overlapping stream of unrelated post-publication DMA guards
    // (never dropping to zero globally while cycling 64 transfers) and release `pre_guard`.
    let keep_io = Arc::new(AtomicBool::new(true));
    let keep_io_bg = Arc::clone(&keep_io);
    let mem_io = Arc::clone(&mem);
    let completed_unrelated = Arc::new(AtomicUsize::new(0));
    let completed_unrelated_bg = Arc::clone(&completed_unrelated);
    let io_worker = thread::spawn(move || {
        let mut held = Some(mem_io.begin_dma());
        while keep_io_bg.load(Ordering::Acquire) {
            // Acquire next guard BEFORE dropping previous so global active count is always >= 1.
            let next = mem_io.begin_dma();
            assert!(mem_io.checked_offset(0x20000, 64).is_some());
            assert!(mem_io.checked_offset(0xa0000, 64).is_none());
            drop(held.replace(next));
            completed_unrelated_bg.fetch_add(1, Ordering::Relaxed);
            thread::yield_now();
        }
        drop(held);
    });

    // Wait until overlapping post-publication I/O is actively running, then retire `pre_guard`.
    while completed_unrelated.load(Ordering::Relaxed) < 50 {
        assert!(std::time::Instant::now() < deadline, "unrelated I/O did not advance");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!close_done.load(Ordering::Acquire), "SMRAM closure must still wait for pre_guard");
    drop(pre_guard);

    // ASEG closure must finish promptly even while unrelated I/O stays continuously active.
    let close_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !close_done.load(Ordering::Acquire) {
        if std::time::Instant::now() >= close_deadline {
            keep_io.store(false, Ordering::Release);
            let _ = io_worker.join();
            panic!("ASEG closure starved under continuous unrelated DMA");
        }
        thread::sleep(Duration::from_millis(1));
    }
    closer.join().expect("ASEG closure thread succeeded");

    keep_io.store(false, Ordering::Release);
    io_worker.join().unwrap();
}
