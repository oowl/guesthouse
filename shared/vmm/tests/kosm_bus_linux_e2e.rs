// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Real-kernel Linux end-to-end test for `KosmBusPci::create_with_helpers(...).with_ioevent(...)`
//! paired with live `NetHelperServer` + `AudioHelperServer`, x86_64 PCIe MMIO32/MMIO64 windows,
//! BAR 4 Stage-2 slices (Admin read-only, services read-write), and real Linux `eventfd`
//! `IoeventRegistry` doorbell registration / relocation / unmap / Drop cleanup.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use guesthouse_kosm_bus_proto::{
    KOSM_BUS_BAR_MMIO, KOSM_BUS_BAR_SHM, KOSM_BUS_BAR4_ADMIN_OFFSET, KOSM_BUS_BAR4_ADMIN_SIZE,
    KOSM_BUS_MAGIC, KOSM_BUS_MSIX_TABLE_OFFSET, KOSM_BUS_REG_MAGIC, KOSM_BUS_SVC_AUDIO, KOSM_BUS_SVC_NET,
    KOSM_BUS_SVC_STREAM,
};
use guesthouse_vmm::arch::x86_64::layout::{
    X86_HIGH_RAM_BASE, X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE, x86_pcie_mmio64_window,
};
use guesthouse_vmm::layout::MSI_INTID_BASE;
use guesthouse_vmm::pci::bus::PCI_COMMAND_MEMORY;
use guesthouse_vmm::pci::ecam::PciEcamDevice;
use guesthouse_vmm::{
    FakeIoeventEntry, FakeIoeventRegistry, FakeIrqSink, FakeStage2Mapper, IoeventAddr, IoeventDataMatch,
    IrqEvent, KosmBusPci, KosmBusPciConfig, PciBdf, PciBus,
};
use kosm_bus_host::{
    AudioConfig, AudioHelperConfig, AudioHelperServer, KOSM_BUS_HOST_SVC_AUDIO, KOSM_BUS_HOST_SVC_INPUT,
    KOSM_BUS_HOST_SVC_NET, KOSM_BUS_HOST_SVC_STREAM, NetConfig, NetHelperConfig, NetHelperServer,
};

const MSIX_CAP_OFFSET: u16 = 0x40;
const X86_MSI_ADDR: u64 = 0xfee0_0000;
const X86_MSI_VECTOR: u32 = MSI_INTID_BASE;

fn assert_valid_linux_eventfd(fd: i32) {
    assert!(fd >= 0, "expected non-negative eventfd, got {fd}");
    let target = fs::read_link(format!("/proc/self/fd/{fd}"))
        .unwrap_or_else(|e| panic!("read_link(/proc/self/fd/{fd}) failed: {e}"));
    assert_eq!(target, Path::new("anon_inode:[eventfd]"), "fd {fd} is not a Linux eventfd (got {target:?})");
    // SAFETY: `F_GETFD` and `F_GETFL` take no extra arguments.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0, "eventfd {fd} missing FD_CLOEXEC");
    assert!(fl_flags >= 0 && (fl_flags & libc::O_NONBLOCK) != 0, "eventfd {fd} missing O_NONBLOCK");
}

#[test]
fn kosm_bus_pci_linux_helpers_bar4_slices_and_eventfd_ioevents_e2e() {
    let dir = tempfile::tempdir_in("/tmp").expect("create temp run_dir");
    let net_sock = dir.path().join("net-sup.sock");
    let audio_sock = dir.path().join("audio-sup.sock");

    let net_cfg = NetConfig {
        mac: [0x52, 0x54, 0x00, 0xab, 0xcd, 0xef],
        num_queues: 2,
        mtu: 1500,
        host_loopback: false,
        host_fwds: Vec::new(),
        guest_fwds: Vec::new(),
    };
    let audio_cfg = AudioConfig {
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 204,
        initial_muted: false,
        enable_capture: false,
    };

    let net_helper = NetHelperServer::start(NetHelperConfig {
        socket_path: net_sock,
        net: net_cfg.clone(),
        bridge_interface: None,
    })
    .expect("start NetHelperServer");

    let audio_helper = AudioHelperServer::start(AudioHelperConfig {
        socket_path: audio_sock,
        mic_socket_path: None,
        sample_rate: audio_cfg.sample_rate,
        channels: audio_cfg.channels,
        initial_volume: audio_cfg.initial_volume,
        initial_muted: audio_cfg.initial_muted,
        enable_capture: audio_cfg.enable_capture,
    })
    .expect("start AudioHelperServer");

    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let ioevent = Arc::new(FakeIoeventRegistry::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let service_mask =
        KOSM_BUS_HOST_SVC_INPUT | KOSM_BUS_HOST_SVC_STREAM | KOSM_BUS_HOST_SVC_NET | KOSM_BUS_HOST_SVC_AUDIO;

    let kb = Arc::new(
        KosmBusPci::create_with_helpers(
            KosmBusPciConfig {
                bdf,
                run_dir: dir.path().to_path_buf(),
                service_mask,
                fs: None,
                net: Some(net_cfg),
                audio: Some(audio_cfg),
                clock_offset: Some(Arc::new(|| 0x1234_5678)),
            },
            Some(net_helper.socket_path()),
            Some(audio_helper.socket_path()),
            Arc::clone(&irq) as Arc<dyn guesthouse_vmm::IrqSink>,
            Arc::clone(&stage2) as Arc<dyn guesthouse_vmm::Stage2Mapper>,
        )
        .expect("create KosmBusPci with live Linux net + audio helpers")
        .with_ioevent(Arc::clone(&ioevent) as Arc<dyn guesthouse_vmm::IoeventRegistry>),
    );

    assert!(audio_helper.is_vmm_connected(), "audio helper must report connected VMM");

    let (mmio64_base, mmio64_size) = x86_pcie_mmio64_window(X86_HIGH_RAM_BASE);
    let bus = Arc::new(PciBus::new_with_windows(
        X86_PCIE_MMIO32_BASE,
        X86_PCIE_MMIO32_SIZE,
        mmio64_base,
        mmio64_size,
    ));
    bus.add_device(Arc::clone(&kb) as Arc<dyn guesthouse_vmm::PciDevice>)
        .expect("attach KosmBusPci to x86_64 PciBus");

    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);

    // Before PCI_COMMAND_MEMORY is enabled, no BAR 4 slices or BAR 0 ioevents are active.
    assert!(stage2.mappings().is_empty());
    assert!(ioevent.entries().is_empty());

    // Enable memory decoding -> maps BAR 0 (registering eventfd doorbells) and BAR 4 (Stage-2 SHM slices).
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

    let bar0_ipa = bus.mapped_bar_ipa(bdf, KOSM_BUS_BAR_MMIO).expect("BAR 0 mapped");
    let bar4_ipa = bus.mapped_bar_ipa(bdf, KOSM_BUS_BAR_SHM).expect("BAR 4 mapped");
    assert!(
        (X86_PCIE_MMIO32_BASE..X86_PCIE_MMIO32_BASE + X86_PCIE_MMIO32_SIZE).contains(&bar0_ipa),
        "BAR 0 0x{bar0_ipa:x} outside x86_64 MMIO32 window"
    );
    assert!(
        (mmio64_base..mmio64_base + mmio64_size).contains(&bar4_ipa),
        "BAR 4 0x{bar4_ipa:x} outside x86_64 MMIO64 window"
    );

    // Verify BAR 0 MMIO magic register read through x86_64 MMIO32 aperture.
    let bar0_rel = bar0_ipa - X86_PCIE_MMIO32_BASE;
    assert_eq!(
        mmio32.read(bar0_rel + u64::from(KOSM_BUS_REG_MAGIC), 4),
        u64::from(KOSM_BUS_MAGIC),
        "BAR 0 KOSM_BUS_REG_MAGIC mismatch"
    );

    // Verify BAR 4 Stage-2 slices: 6 slices (input, vdec, stream, net, audio, admin).
    // Admin slice MUST be read-only; all 5 service slices MUST be read-write.
    let mappings = stage2.mappings();
    assert_eq!(mappings.len(), 6, "expected 6 BAR 4 slices (input, vdec, stream, net, audio, admin)");
    let admin_ipa = bar4_ipa + KOSM_BUS_BAR4_ADMIN_OFFSET;
    let mut saw_admin_ro = false;
    let mut rw_service_slices = 0usize;
    for &(_, ipa, size, writable) in &mappings {
        if ipa == admin_ipa {
            assert_eq!(size, KOSM_BUS_BAR4_ADMIN_SIZE as usize);
            assert!(!writable, "Admin slice must be mapped read-only in Stage-2");
            saw_admin_ro = true;
        } else {
            assert!(writable, "Service slice at 0x{ipa:x} must be writable in Stage-2");
            rw_service_slices += 1;
        }
    }
    assert!(saw_admin_ro, "Admin slice missing from Stage-2 mappings");
    assert_eq!(rw_service_slices, 5);

    // Verify BAR 0 `on_bar_mapped` registered REAL Linux `eventfd` doorbells into `IoeventRegistry`.
    let host_doorbells = kb.host().doorbells();
    assert!(!host_doorbells.is_empty(), "expected non-zero Linux doorbells from host");
    assert!(host_doorbells.iter().any(|db| db.service_id == KOSM_BUS_SVC_STREAM));
    assert!(host_doorbells.iter().any(|db| db.service_id == KOSM_BUS_SVC_NET));
    assert!(host_doorbells.iter().any(|db| db.service_id == KOSM_BUS_SVC_AUDIO));

    let expected_entries: Vec<FakeIoeventEntry> = host_doorbells
        .iter()
        .map(|db| {
            assert_valid_linux_eventfd(db.fd);
            FakeIoeventEntry {
                fd: db.fd,
                addr: IoeventAddr::Mmio(bar0_ipa + u64::from(db.bar0_offset)),
                datamatch: IoeventDataMatch::Any,
            }
        })
        .collect();
    assert_eq!(ioevent.entries(), expected_entries, "registered ioeventfds must match host.doorbells()");

    // Verify live BAR 0 relocation unregisters old doorbells and re-registers at the new IPA.
    let relocated_bar0 = X86_PCIE_MMIO32_BASE + 0x0040_0000;
    let bar0_lo_off = PciEcamDevice::encode_offset(bdf, 0x10);
    let bar0_hi_off = PciEcamDevice::encode_offset(bdf, 0x14);
    ecam.write(bar0_lo_off, 4, relocated_bar0 & 0xffff_ffff);
    ecam.write(bar0_hi_off, 4, relocated_bar0 >> 32);
    assert_eq!(bus.mapped_bar_ipa(bdf, KOSM_BUS_BAR_MMIO), Some(relocated_bar0));
    let relocated_expected: Vec<FakeIoeventEntry> = host_doorbells
        .iter()
        .map(|db| FakeIoeventEntry {
            fd: db.fd,
            addr: IoeventAddr::Mmio(relocated_bar0 + u64::from(db.bar0_offset)),
            datamatch: IoeventDataMatch::Any,
        })
        .collect();
    assert_eq!(ioevent.entries(), relocated_expected, "BAR 0 relocation must update ioeventfd addresses");

    // Verify audio_mixer read/write through the out-of-process AudioHelperServer.
    assert_eq!(kb.audio_mixer(None), Some((204, false)));
    assert_eq!(kb.audio_mixer(Some((128, true))), Some((128, true)));
    assert_eq!(kb.audio_mixer(None), Some((128, true)));
    assert_eq!(kb.audio_mixer(Some((255, false))), Some((255, false)));
    assert_eq!(kb.audio_mixer(None), Some((255, false)));

    // Configure MSI-X vector 0 (admin) and verify `vm_state_change(false/true)` raises Admin MSI-X cleanly.
    let rel_after = relocated_bar0 - X86_PCIE_MMIO32_BASE;
    let tbl = rel_after + u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);
    mmio32.write(tbl, 8, X86_MSI_ADDR);
    mmio32.write(tbl + 8, 4, u64::from(X86_MSI_VECTOR));
    mmio32.write(tbl + 12, 4, 0); // unmask vector 0
    ecam.write(PciEcamDevice::encode_offset(bdf, MSIX_CAP_OFFSET + 2), 2, 1 << 15);

    kb.vm_state_change(false);
    kb.vm_state_change(true);
    assert_eq!(irq.take_events(), vec![IrqEvent::Msi { address: X86_MSI_ADDR, intid: X86_MSI_VECTOR }]);

    // Disable PCI_COMMAND_MEMORY -> unmaps BAR 4 slices and unregisters all BAR 0 ioeventfds.
    ecam.write(cmd_off, 2, 0);
    assert!(stage2.mappings().is_empty(), "disabling PCI_COMMAND_MEMORY must unmap BAR 4 slices");
    assert!(ioevent.entries().is_empty(), "disabling PCI_COMMAND_MEMORY must unregister BAR 0 ioeventfds");

    // Re-enable and drop everything WITHOUT calling `reset_all()` -> `Drop` must unregister cleanly.
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(stage2.mappings().len(), 6);
    assert_eq!(ioevent.entries().len(), host_doorbells.len());

    drop(ecam);
    drop(mmio32);
    drop(bus);
    drop(kb);
    assert!(ioevent.entries().is_empty(), "KosmBusPci::drop must unregister all BAR 0 ioeventfds");
    assert!(stage2.mappings().is_empty(), "KosmBusPci::drop must unmap all BAR 4 slices");

    drop(audio_helper);
    drop(net_helper);
}
