// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE};
use crate::mem::FakeStage2Mapper;
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};
use crate::pci::ecam::PciEcamDevice;
use guesthouse_kosm_bus_proto::{KOSM_BUS_MAGIC, KOSM_BUS_REG_MAGIC};

#[test]
fn kosm_bus_pci_maps_bar4_slices_in_stage2_and_raises_msix_on_resume() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let mask = parse_kosm_bus_services("input+stream").unwrap();
    let kb = Arc::new(
        KosmBusPci::create(
            bdf,
            dir.path().to_path_buf(),
            mask,
            irq.clone(),
            stage2.clone(),
            Arc::new(|| 0x1234),
        )
        .unwrap(),
    );

    let bus = Arc::new(PciBus::new());
    bus.add_device(kb.clone()).unwrap();
    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();

    // Enable MEMORY decoding -> BAR 0 MMIO active and BAR 4 slices mapped in Stage-2.
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    // 4 slices: input, vdec, stream, admin.
    assert_eq!(stage2.mappings().len(), 4);

    // Read KOSM_BUS_REG_MAGIC via BAR 0 MMIO.
    let bar0_ipa = bus.mapped_bar_ipa(bdf, 0).unwrap();
    let rel = bar0_ipa - crate::layout::PCIE_MMIO32_BASE;
    assert_eq!(mmio32.read(rel + u64::from(KOSM_BUS_REG_MAGIC), 4), u64::from(KOSM_BUS_MAGIC));

    // Configure MSI-X vector 0 (admin) and enable MSI-X.
    let tbl = rel + u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);
    mmio32.write(tbl, 8, GICM_DOORBELL_IPA);
    mmio32.write(tbl + 8, 4, u64::from(MSI_INTID_BASE));
    mmio32.write(tbl + 12, 4, 0); // unmask vector 0
    ecam.write(PciEcamDevice::encode_offset(bdf, MSIX_CAP_OFFSET + 2), 2, 1 << 15);

    kb.vm_state_change(false);
    kb.vm_state_change(true);
    assert_eq!(irq.take_events(), vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]);
    // Audio is not enabled in input+stream, so audio_mixer returns None.
    assert_eq!(kb.audio_mixer(None), None);

    bus.reset_all();
    assert!(stage2.mappings().is_empty());
}

#[test]
fn parse_service_mask_supports_all_services_and_delimiters() {
    let all = parse_service_mask("input+stream,fs:net|audio memctrl").unwrap();
    assert_eq!(
        all,
        KOSM_BUS_HOST_SVC_INPUT
            | KOSM_BUS_HOST_SVC_STREAM
            | KOSM_BUS_HOST_SVC_FS
            | KOSM_BUS_HOST_SVC_NET
            | KOSM_BUS_HOST_SVC_AUDIO
            | KOSM_BUS_HOST_SVC_MEMCTRL
    );
    assert_eq!(
        parse_kosm_bus_services("fs+net+audio").unwrap(),
        KOSM_BUS_HOST_SVC_FS | KOSM_BUS_HOST_SVC_NET | KOSM_BUS_HOST_SVC_AUDIO
    );
    assert_eq!(parse_service_mask("").unwrap(), 0);
    assert!(parse_service_mask("input+bogus").is_err());
}

#[test]
fn kosm_bus_pci_all_services_stage2_slices_and_audio_mixer_roundtrip() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let share_dir = tempfile::tempdir_in("/tmp").unwrap();
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let mask = parse_service_mask("input+stream+fs+net+audio").unwrap();
    let kb = Arc::new(
        KosmBusPci::create_with_config(
            KosmBusPciConfig {
                bdf,
                run_dir: dir.path().to_path_buf(),
                service_mask: mask,
                fs: Some(FsConfig {
                    share_path: share_dir.path().to_path_buf(),
                    fsd_bin: None,
                    tag: "guesthouse-fs".to_string(),
                    cache_ms: 5000,
                    writable: true,
                    project: false,
                    noflush: false,
                    quarantine: false,
                    fs_supervisor_socket: None,
                }),
                net: Some(NetConfig {
                    mac: [0x52, 0x54, 0x00, 0xab, 0xcd, 0xef],
                    num_queues: 2,
                    mtu: 32_768,
                    host_loopback: false,
                    host_fwds: Vec::new(),
                    guest_fwds: Vec::new(),
                }),
                audio: Some(AudioConfig {
                    sample_rate: 48_000,
                    channels: 2,
                    initial_volume: 204,
                    initial_muted: false,
                    enable_capture: false,
                }),
                clock_offset: Some(Arc::new(|| 0x5678)),
            },
            irq.clone(),
            stage2.clone(),
        )
        .unwrap(),
    );

    // Audio mixer roundtrip covers full 0..=255 volume range and mute flag.
    assert_eq!(kb.audio_mixer(None), Some((204, false)));
    assert_eq!(kb.audio_mixer(Some((128, true))), Some((128, true)));
    assert_eq!(kb.audio_mixer(None), Some((128, true)));
    assert_eq!(kb.audio_mixer(Some((255, false))), Some((255, false)));
    assert_eq!(kb.audio_mixer(None), Some((255, false)));

    let bus = Arc::new(PciBus::new());
    bus.add_device(kb.clone()).unwrap();
    let ecam = bus.ecam_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    // 7 BAR 4 slices: input, fs, vdec, stream, net, audio, admin.
    assert_eq!(stage2.mappings().len(), 7);

    bus.reset_all();
    assert!(stage2.mappings().is_empty());
}

#[test]
fn t_admin_ro_maps_admin_slice_readonly_and_service_slices_writable() {
    use guesthouse_kosm_bus_proto::{KOSM_BUS_BAR4_ADMIN_OFFSET, KOSM_BUS_BAR4_ADMIN_SIZE};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let mask = parse_kosm_bus_services("input+stream").unwrap();
    let kb = Arc::new(
        KosmBusPci::create(bdf, dir.path().to_path_buf(), mask, irq, stage2.clone(), Arc::new(|| 0x1234))
            .unwrap(),
    );

    let bus = Arc::new(PciBus::new());
    bus.add_device(kb).unwrap();
    let ecam = bus.ecam_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    let bar4_ipa = bus.mapped_bar_ipa(bdf, KOSM_BUS_BAR_SHM).expect("BAR 4 mapped");
    let admin_ipa = bar4_ipa + KOSM_BUS_BAR4_ADMIN_OFFSET;
    let mappings = stage2.mappings();
    assert_eq!(mappings.len(), 4);

    let mut saw_admin = false;
    let mut writable_count = 0usize;
    for &(_, ipa, size, writable) in &mappings {
        if ipa == admin_ipa {
            assert_eq!(size, KOSM_BUS_BAR4_ADMIN_SIZE as usize);
            assert!(!writable, "admin slice must be mapped read-only in Stage-2");
            saw_admin = true;
        } else {
            assert!(writable, "service slice at 0x{ipa:x} must remain writable");
            writable_count += 1;
        }
    }
    assert!(saw_admin, "admin slice must be present in Stage-2 mappings");
    assert_eq!(writable_count, 3);

    bus.reset_all();
    assert!(stage2.mappings().is_empty());
}

#[test]
fn t_bar_race_concurrent_command_and_bar4_toggles_keep_stage2_consistent() {
    use crate::layout::PCIE_MMIO64_BASE;
    use guesthouse_kosm_bus_proto::KOSM_BUS_BAR4_ADMIN_OFFSET;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let mask = parse_kosm_bus_services("input+stream").unwrap();
    let kb = Arc::new(
        KosmBusPci::create(bdf, dir.path().to_path_buf(), mask, irq, stage2.clone(), Arc::new(|| 0)).unwrap(),
    );
    let expected_slices: Vec<(u64, usize, bool)> =
        kb.slices.iter().map(|s| (s.bar4_offset, s.size, s.writable)).collect();
    assert_eq!(expected_slices.len(), 4);

    let bus = Arc::new(PciBus::new());
    bus.add_device(kb).unwrap();
    let ecam = bus.ecam_device();

    let bar4_a = PCIE_MMIO64_BASE + 0x0400_0000;
    let bar4_b = PCIE_MMIO64_BASE + 0x0800_0000;
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
    let bar4_lo_off = PciEcamDevice::encode_offset(bdf, 0x20);
    let bar4_hi_off = PciEcamDevice::encode_offset(bdf, 0x24);
    ecam.write(bar4_lo_off, 4, bar4_a & 0xffff_ffff);
    ecam.write(bar4_hi_off, 4, bar4_a >> 32);

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let ecam1 = Arc::clone(&ecam);
    let b1 = Arc::clone(&barrier);
    let t_cmd = std::thread::spawn(move || {
        b1.wait();
        for i in 0..100_000u32 {
            let cmd = if i % 2 == 0 { u64::from(PCI_COMMAND_MEMORY) } else { 0 };
            ecam1.write(cmd_off, 2, cmd);
        }
    });

    let ecam2 = Arc::clone(&ecam);
    let b2 = Arc::clone(&barrier);
    let t_bar = std::thread::spawn(move || {
        b2.wait();
        for i in 0..100_000u32 {
            let target = if i % 2 == 0 { bar4_a } else { bar4_b };
            ecam2.write(bar4_lo_off, 4, target & 0xffff_ffff);
        }
    });

    t_cmd.join().unwrap();
    t_bar.join().unwrap();

    let mapped_ipa = bus.mapped_bar_ipa(bdf, KOSM_BUS_BAR_SHM);
    let mut actual: Vec<(u64, usize, bool)> =
        stage2.mappings().into_iter().map(|(_, ipa, size, w)| (ipa, size, w)).collect();
    actual.sort_by_key(|&(ipa, _, _)| ipa);

    match mapped_ipa {
        Some(base) => {
            let mut expected: Vec<(u64, usize, bool)> =
                expected_slices.iter().map(|&(off, size, w)| (base + off, size, w)).collect();
            expected.sort_by_key(|&(ipa, _, _)| ipa);
            assert_eq!(actual, expected);
            assert!(actual.iter().any(|&(ipa, _, w)| ipa == base + KOSM_BUS_BAR4_ADMIN_OFFSET && !w));
        }
        None => {
            assert!(actual.is_empty(), "Stage-2 must be empty when BAR 4 is unmapped: {actual:?}");
        }
    }
    assert_eq!(bus.live_snapshot_count(), 1);

    bus.reset_all();
    assert!(stage2.mappings().is_empty());
}

#[test]
fn t_bar_race_partial_map_failure_rolls_back_all_prior_slices() {
    use crate::error::VmmError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailingStage2Mapper {
        inner: FakeStage2Mapper,
        fail_on_call: AtomicUsize,
        map_calls: AtomicUsize,
    }

    impl FailingStage2Mapper {
        fn new(fail_on_call: usize) -> Self {
            Self {
                inner: FakeStage2Mapper::new(),
                fail_on_call: AtomicUsize::new(fail_on_call),
                map_calls: AtomicUsize::new(0),
            }
        }

        fn reset_fail(&self, next_fail: usize) {
            self.map_calls.store(0, Ordering::SeqCst);
            self.fail_on_call.store(next_fail, Ordering::SeqCst);
        }
    }

    impl Stage2Mapper for FailingStage2Mapper {
        fn map(&self, host_ptr: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
            let call = self.map_calls.fetch_add(1, Ordering::SeqCst);
            if call == self.fail_on_call.load(Ordering::SeqCst) {
                return Err(VmmError::NoResources);
            }
            self.inner.map(host_ptr, ipa, size, writable)
        }

        fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
            self.inner.unmap(ipa, size)
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FailingStage2Mapper::new(0));
    let bdf = PciBdf::new(0, 0x10, 1);

    let mask = parse_kosm_bus_services("input+stream").unwrap();
    let kb = Arc::new(
        KosmBusPci::create(bdf, dir.path().to_path_buf(), mask, irq, stage2.clone(), Arc::new(|| 0)).unwrap(),
    );
    let num_slices = kb.slices.len();
    assert_eq!(num_slices, 4);

    let bus = Arc::new(PciBus::new());
    bus.add_device(kb).unwrap();
    let ecam = bus.ecam_device();
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);

    // Fail mapping on slice k = 0, 1, 2, 3 -> slices 0..k must all be rolled back cleanly.
    for k in 0..num_slices {
        stage2.reset_fail(k);
        ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
        assert!(
            stage2.inner.mappings().is_empty(),
            "failed map of slice {k} leaked partial Stage-2 mappings: {:?}",
            stage2.inner.mappings()
        );
        // Disable cleanly (must not fail or touch unmapped ranges).
        ecam.write(cmd_off, 2, 0);
        assert!(stage2.inner.mappings().is_empty());
    }

    // Clearing failure allows all 4 slices to map cleanly.
    stage2.reset_fail(usize::MAX);
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(stage2.inner.mappings().len(), num_slices);

    bus.reset_all();
    assert!(stage2.inner.mappings().is_empty());
}
