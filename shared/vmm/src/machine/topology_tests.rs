// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod gpu_workers;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod hyperv;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod q35;

use super::*;

#[cfg(target_os = "macos")]
#[test]
fn profil_b_multifunc_topology_and_pause_resume_clock_resync() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use guesthouse_kosm_bus_proto::KOSM_BUS_MSIX_TABLE_OFFSET;
    use kosm_bus_host::{AudioConfig, NetConfig};

    use crate::gic::{FakeIrqSink, IrqEvent};
    use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE, PCIE_MMIO32_BASE, RAM_BASE, host_page_size};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus, PciHostBridge};
    use crate::pci::ecam::PciEcamDevice;
    use crate::pci::kosm_bus::{KosmBusPci, KosmBusPciConfig, parse_service_mask};
    use crate::pci::pvg_fwd::{
        PVG_FWD_CLOCK, PVG_FWD_DOORBELL, PVG_FWD_HELLO, PVG_FWD_KOSM_ONLY_BIT, PVG_FWD_KOSM_PAGE,
        PVG_FWD_KOSM_READY_BIT, PVG_FWD_KOSM_SETUP, PVG_FWD_MESSAGE_BYTES, PVG_FWD_RANGE, PVG_FWD_READY,
        PVG_FWD_SETUP_KOSM, PvgFwdConfig, PvgFwdMessage, PvgFwdPci,
    };
    use crate::psci::PsciCoordinator;
    use crate::vcpu::{VmSyncState, host_counter_ticks};
    use crate::virtio::{VirtioBalloonDevice, VirtioPciDevice};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());

    let initial_offset = host_counter_ticks();
    let sync = Arc::new(VmSyncState::new(1, initial_offset));
    let psci = PsciCoordinator::new(1, Arc::new(|| {}));
    sync.set_parked(0, true);

    let (clk_tx, clk_rx) = std::sync::mpsc::channel();
    let (vmm_stream, mut helper_stream) = UnixStream::pair().unwrap();
    let helper = thread::spawn(move || {
        let read_msg = |s: &mut UnixStream| -> Option<PvgFwdMessage> {
            let mut buf = [0u8; PVG_FWD_MESSAGE_BYTES];
            s.read_exact(&mut buf).ok()?;
            Some(PvgFwdMessage::from_wire(&buf))
        };
        assert_eq!(read_msg(&mut helper_stream).unwrap().kind, PVG_FWD_HELLO);
        assert_eq!(read_msg(&mut helper_stream).unwrap().kind, PVG_FWD_RANGE);
        let ready = PvgFwdMessage {
            kind: PVG_FWD_READY,
            arg: 0,
            a: 1920 | (1080u64 << 32),
            b: 0,
            c: PVG_FWD_KOSM_READY_BIT | PVG_FWD_KOSM_ONLY_BIT,
        };
        helper_stream.write_all(&ready.to_wire()).unwrap();

        assert_eq!(read_msg(&mut helper_stream).unwrap().kind, PVG_FWD_DOORBELL);
        let init_clk = read_msg(&mut helper_stream).unwrap();
        assert_eq!(init_clk.kind, PVG_FWD_CLOCK);
        assert_eq!(init_clk.a, initial_offset);

        // Setup sequence sends CLOCK + SETUP_KOSM.
        let setup_clk = read_msg(&mut helper_stream).unwrap();
        assert_eq!(setup_clk.kind, PVG_FWD_CLOCK);
        assert_eq!(read_msg(&mut helper_stream).unwrap().kind, PVG_FWD_SETUP_KOSM);

        // Pause/resume must send a fresh CLOCK with strictly greater vtimer_offset.
        let resume_clk = read_msg(&mut helper_stream).unwrap();
        assert_eq!(resume_clk.kind, PVG_FWD_CLOCK);
        let _ = clk_tx.send(resume_clk.a);

        // Keep socket open and answer PVG_FWD_RESET until VMM drops pvg-fwd cleanly.
        while let Some(msg) = read_msg(&mut helper_stream) {
            if msg.kind == crate::pci::pvg_fwd::PVG_FWD_RESET {
                let reply = PvgFwdMessage { kind: crate::pci::pvg_fwd::PVG_FWD_REPLY, ..Default::default() };
                let _ = helper_stream.write_all(&reply.to_wire());
            }
        }
    });

    let sync_pvg = Arc::clone(&sync);
    let pvg = Arc::new(
        PvgFwdPci::from_stream(
            vmm_stream,
            PvgFwdConfig::kosm_only(dir.path().join("host.sock")),
            Arc::clone(&mem),
            Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
            Arc::clone(&stage2) as Arc<dyn crate::traits::Stage2Mapper>,
            Arc::new(move || sync_pvg.vtimer_offset()),
        )
        .unwrap(),
    );

    let sync_kb = Arc::clone(&sync);
    let kb = Arc::new(
        KosmBusPci::create_with_config(
            KosmBusPciConfig {
                bdf: PciBdf::new(0, 0x10, 1),
                run_dir: dir.path().to_path_buf(),
                service_mask: parse_service_mask("input+stream+net+audio").unwrap(),
                fs: None,
                net: Some(NetConfig::default()),
                audio: Some(AudioConfig {
                    sample_rate: 48_000,
                    channels: 2,
                    initial_volume: 204,
                    initial_muted: false,
                    enable_capture: false,
                }),
                clock_offset: Some(Arc::new(move || sync_kb.vtimer_offset())),
            },
            Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
            Arc::clone(&stage2) as Arc<dyn crate::traits::Stage2Mapper>,
        )
        .unwrap(),
    );

    let balloon = Arc::new(VirtioBalloonDevice::new());

    let bus = Arc::new(PciBus::new());
    bus.add_device(Arc::new(PciHostBridge::new())).unwrap();
    bus.add_device(Arc::new(VirtioPciDevice::new(
        PciBdf::new(0, 5, 0),
        balloon,
        Arc::clone(&mem),
        Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
    )))
    .unwrap();
    bus.add_device(pvg.clone()).unwrap();
    bus.add_device(kb.clone()).unwrap();

    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();

    // 00:01.0 omitted when Kosm-Net is active.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 1, 0), 0x00), 4), 0xffff_ffff);
    // 00:05.0 virtio-balloon-pci (1af4:1045).
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 5, 0), 0x00), 4), 0x1045_1af4);
    // 00:10.0 pvg-fwd (1af4:10f1) has multi-function bit (0x80) set due to 00:10.1.
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 0), 0x00), 4), 0x10f1_1af4);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 0), 0x0e), 1), 0x80);
    // 00:10.1 kosm-bus-pci (1af4:10f2).
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 1), 0x00), 4), 0x10f2_1af4);

    // Enable MEMORY decoding on both 00:10.0 and 00:10.1.
    ecam.write(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 0), 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    ecam.write(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 1), 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    // Trigger PVG_FWD_KOSM_SETUP on BAR 4 Page 1 so `vm_state_change(true)` resends CLOCK.
    let pvg_bar4_rel = bus.mapped_bar_ipa(PciBdf::new(0, 0x10, 0), 4).unwrap() - PCIE_MMIO32_BASE;
    mmio32.write(pvg_bar4_rel + PVG_FWD_KOSM_PAGE + PVG_FWD_KOSM_SETUP, 8, 1);

    // Arm Kosm-Bus Admin MSI-X vector 0.
    let kb_bar0_rel = bus.mapped_bar_ipa(PciBdf::new(0, 0x10, 1), 0).unwrap() - PCIE_MMIO32_BASE;
    let tbl = kb_bar0_rel + u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);
    mmio32.write(tbl, 8, GICM_DOORBELL_IPA);
    mmio32.write(tbl + 8, 4, u64::from(MSI_INTID_BASE));
    mmio32.write(tbl + 12, 4, 0);
    ecam.write(PciEcamDevice::encode_offset(PciBdf::new(0, 0x10, 1), 0x42), 2, 1 << 15);

    // Pause -> sleep -> resume -> notify pvg-fwd & kosm-bus in strict post-cont order.
    sync.stop(&psci).unwrap();
    kb.vm_state_change(false);
    pvg.vm_state_change(false);
    thread::sleep(Duration::from_millis(5));
    sync.cont().unwrap();
    let resumed_offset = sync.vtimer_offset();
    assert!(resumed_offset > initial_offset);
    pvg.vm_state_change(true);
    kb.vm_state_change(true);

    let helper_clock = clk_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(helper_clock, resumed_offset);
    assert_eq!(irq.take_events(), vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE }]);

    bus.reset_all();
    drop(ecam);
    drop(mmio32);
    drop(pvg);
    drop(kb);
    drop(bus);
    helper.join().unwrap();
}

#[test]
fn wave5_windows11_mmio_and_pci_topology_wires_acpi_smbios_tpm_nvme_and_slot06() {
    use std::sync::Arc;

    use crate::acpi::{self, AcpiConfig};
    use crate::devices::{ACPI_GED_EVT_PWRBTN, AcpiGed, BuiltinTpm2Backend, FwCfg, TpmCrb};
    use crate::gic::{FakeIrqSink, IrqEvent};
    use crate::layout::{
        ACPI_GED_BASE, ACPI_GED_SIZE, FW_CFG_BASE, FW_CFG_SIZE, INTID_ACPI_GED, INTID_PCIE_INTA,
        PCIE_ECAM_BASE, PCIE_ECAM_SIZE, PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, PCIE_MMIO64_BASE,
        PCIE_MMIO64_SIZE, RAM_BASE, TPM_CRB_BASE, TPM_CRB_SIZE, host_page_size,
    };
    use crate::mem::GuestMemory;
    use crate::mmio::MmioRouter;
    use crate::pci::ecam::PciEcamDevice;
    use crate::pci::{NvmePci, NvmePciConfig, PciBus, PciDummyFunc0, PciHostBridge};
    use crate::smbios::{self, SmbiosConfig};
    use crate::virtio::RamSwapBackend;

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());

    // 1. Install ACPI + SMBIOS into fw_cfg.
    let fw_cfg = Arc::new(FwCfg::new(4, Arc::clone(&mem)));
    let acpi_blobs = acpi::build_acpi_tables(&AcpiConfig {
        num_cpus: 4,
        ram_size: 8 * 1024 * 1024 * 1024,
        tpm_enabled: true,
        ipa_layout: crate::layout::IpaLayout::IPA40,
        ..AcpiConfig::default()
    });
    acpi::install_fw_cfg(&fw_cfg, &acpi_blobs);
    let smbios_blobs =
        smbios::build_smbios3(&SmbiosConfig { num_cpus: 4, memory_mb: 8192, ..SmbiosConfig::default() });
    smbios::install_fw_cfg(&fw_cfg, &smbios_blobs);

    // 2. Wire ACPI GED (`ACPI0013`) and TPM 2.0 CRB (`MSFT0101`).
    let acpi_ged = Arc::new(AcpiGed::new(Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>));
    let tpm_crb = Arc::new(TpmCrb::new(Arc::new(BuiltinTpm2Backend::new())));

    // 3. Wire PCIe bus: host bridge 00:00.0, NVMe 00:02.0 (swizzled INTx 38),
    //    Profil B multi-function stub at 00:06.0.
    let pci_bus = Arc::new(PciBus::new());
    pci_bus.add_device(Arc::new(PciHostBridge::new())).unwrap();
    let disk_backend = Arc::new(RamSwapBackend::new(1024 * 1024).unwrap());
    let nvme_bdf = PciBdf::new(0, 2, 0);
    let nvme_intx = INTID_PCIE_INTA + (u32::from(nvme_bdf.dev) % 4);
    assert_eq!(nvme_intx, 38);
    let nvme = Arc::new(NvmePci::new(
        NvmePciConfig { bdf: nvme_bdf, serial: "win0".to_string(), max_io_queues: 4, intx_intid: nvme_intx },
        disk_backend,
        Arc::clone(&mem),
        Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
    ));
    pci_bus.add_device(nvme.clone()).unwrap();
    pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, 0x06))).unwrap();

    // 4. Register all Wave 5 MMIO regions on MmioRouter with zero overlap.
    let mut rb = MmioRouter::builder();
    rb.register(FW_CFG_BASE, FW_CFG_SIZE, fw_cfg)
        .register(ACPI_GED_BASE, ACPI_GED_SIZE, acpi_ged.clone())
        .register(TPM_CRB_BASE, TPM_CRB_SIZE, tpm_crb.clone())
        .register(PCIE_ECAM_BASE, PCIE_ECAM_SIZE, pci_bus.ecam_device())
        .register(PCIE_MMIO32_BASE, PCIE_MMIO32_SIZE, pci_bus.mmio32_device())
        .register(PCIE_MMIO64_BASE, PCIE_MMIO64_SIZE, pci_bus.mmio64_device());
    let mmio = rb.build().unwrap();

    // Verify ACPI GED graceful powerdown asserts SPI 40 and clears on MMIO read.
    acpi_ged.trigger_powerdown();
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: true }]);
    assert_eq!(mmio.read(ACPI_GED_BASE, 4), Some(u64::from(ACPI_GED_EVT_PWRBTN)));
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: INTID_ACPI_GED, level: false }]);

    // Verify TPM 2.0 CRB INTF_ID register is live at TPM_CRB_BASE + 0x30.
    assert_eq!(mmio.read(TPM_CRB_BASE + 0x30, 4).unwrap() & 0x0F, 0x01);

    // Verify NVMe PCIe VID:DID (`1b36:0010`) and class (`01:08:02`) at 00:02.0.
    let nvme_vid_did = mmio.read(PCIE_ECAM_BASE + PciEcamDevice::encode_offset(nvme_bdf, 0x00), 4).unwrap();
    assert_eq!(nvme_vid_did, 0x0010_1b36);
    let nvme_class = mmio.read(PCIE_ECAM_BASE + PciEcamDevice::encode_offset(nvme_bdf, 0x08), 4).unwrap();
    assert_eq!(nvme_class >> 8, 0x01_08_02);

    // Verify NVMe sync/stats/shutdown and TPM shutdown cleanly succeed.
    assert_eq!(nvme.rd_bytes(), 0);
    assert_eq!(nvme.wr_bytes(), 0);
    nvme.sync(crate::storage::held_disk::SOON).unwrap();
    nvme.shutdown();
    tpm_crb.shutdown();
}

#[test]
fn disk_spec_cli_parsing_and_mixed_ro_nvme_virtio_pci_topology() {
    use std::fs;
    use std::sync::Arc;

    use crate::gic::FakeIrqSink;
    use crate::layout::{INTID_PCIE_INTA, RAM_BASE, host_page_size};
    use crate::mem::GuestMemory;
    use crate::pci::ecam::PciEcamDevice;
    use crate::pci::{NvmePci, NvmePciConfig, PciBus, PciDummyFunc0, PciHostBridge};
    use crate::virtio::{
        BlockBackend, BlockFlushMode, FileBlockBackend, VirtioBlkDevice, VirtioDevice, VirtioPciDevice,
    };

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root_img = dir.path().join("root.img");
    let ro_virtio_img = dir.path().join("ro-virtio.img");
    let ro_nvme_img = dir.path().join("ro-nvme.img");
    let rw_nvme_img = dir.path().join("rw-nvme.img");
    for p in [&root_img, &ro_virtio_img, &ro_nvme_img, &rw_nvme_img] {
        fs::write(p, vec![0u8; 64 * 1024]).unwrap();
    }

    let spec_ro_virtio = serde_json::json!({
        "path": ro_virtio_img.display().to_string(),
        "read_only": true
    })
    .to_string();
    let spec_ro_nvme = serde_json::json!({
        "path": ro_nvme_img.display().to_string(),
        "read_only": true,
        "controller": "nvme",
        "serial": "archive0"
    })
    .to_string();
    let spec_rw_nvme = serde_json::json!({
        "path": rw_nvme_img.display().to_string(),
        "controller": "nvme"
    })
    .to_string();

    // Parse mixed `--disk` (primary) + repeatable `--disk-spec` on a Windows-style slot-0x06 layout.
    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--disk",
        &root_img.display().to_string(),
        "--disk-spec",
        &spec_ro_virtio,
        "--disk-spec",
        &spec_ro_nvme,
        "--disk-spec",
        &spec_rw_nvme,
    ])
    .unwrap() else {
        panic!("expected Run");
    };

    assert_eq!(cfg.disks.len(), 4);
    // Primary `--disk` inherits `--guest windows` NVMe default, RW, default serial.
    assert!(!cfg.disks[0].read_only);
    assert_eq!(cfg.disks[0].controller, None);
    assert_eq!(cfg.disks[0].effective_controller(cfg.disk_controller), DiskController::Nvme);
    // `--disk-spec` without `controller` defaults to `virtio-blk` even under `--guest windows`.
    assert!(cfg.disks[1].read_only);
    assert_eq!(cfg.disks[1].controller, Some(DiskController::Virtio));
    assert_eq!(cfg.disks[1].effective_controller(cfg.disk_controller), DiskController::Virtio);
    // `--disk-spec` with `controller: "nvme"`, `read_only: true`, explicit `serial`.
    assert!(cfg.disks[2].read_only);
    assert_eq!(cfg.disks[2].controller, Some(DiskController::Nvme));
    assert_eq!(cfg.disks[2].serial.as_deref(), Some("archive0"));
    // `--disk-spec` with `controller: "nvme"`, default `read_only: false`.
    assert!(!cfg.disks[3].read_only);
    assert_eq!(cfg.disks[3].controller, Some(DiskController::Nvme));
    assert_eq!(cfg.disks[3].serial, None);

    // Verify deterministic non-overlapping bus-0 slots (pvg_slot = 0x06 skipped).
    let plan = PciSlotPlan::from_config(&cfg).unwrap();
    assert_eq!(plan.primary_disk_bdf, Some(PciBdf::new(0, 2, 0)));
    assert_eq!(plan.extra_disk_bdfs, vec![PciBdf::new(0, 7, 0), PciBdf::new(0, 8, 0), PciBdf::new(0, 9, 0)]);

    // Wire all 4 disks onto a real PciBus alongside slot 0x06 Profil B stub and verify PCI IDs + RO bits.
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 16 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let bus = Arc::new(PciBus::new());
    bus.add_device(Arc::new(PciHostBridge::new())).unwrap();
    bus.add_device(Arc::new(PciDummyFunc0::new(0, cfg.pvg_slot))).unwrap();

    let mut nvmes = Vec::new();
    let mut blks = Vec::new();
    for (idx, disk) in cfg.disks.iter().enumerate() {
        let bdf = if idx == 0 { plan.primary_disk_bdf.unwrap() } else { plan.extra_disk_bdfs[idx - 1] };
        let serial = disk
            .serial
            .clone()
            .unwrap_or_else(|| if idx == 0 { cfg.disk_serial.clone() } else { format!("extra{idx}") });
        let backend = Arc::new(
            FileBlockBackend::open(&disk.path, serial.clone(), BlockFlushMode::None, false, disk.read_only)
                .unwrap(),
        );
        assert_eq!(backend.read_only(), disk.read_only);
        assert_eq!(backend.serial(), serial);
        match disk.effective_controller(cfg.disk_controller) {
            DiskController::Nvme => {
                let intx_intid = INTID_PCIE_INTA + (u32::from(bdf.dev) % 4);
                let nvme = Arc::new(NvmePci::new(
                    NvmePciConfig { bdf, serial, max_io_queues: 2, intx_intid },
                    backend,
                    Arc::clone(&mem),
                    Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
                ));
                bus.add_device(nvme.clone()).unwrap();
                nvmes.push((bdf, nvme));
            }
            DiskController::Virtio => {
                let blk = Arc::new(VirtioBlkDevice::new(backend, 2));
                bus.add_device(Arc::new(VirtioPciDevice::new(
                    bdf,
                    blk.clone(),
                    Arc::clone(&mem),
                    Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
                )))
                .unwrap();
                blks.push((bdf, blk));
            }
            DiskController::Sata => unreachable!("none of these machines has one"),
        }
    }

    let ecam = bus.ecam_device();
    // 00:02.0 primary NVMe (1b36:0010), 00:07.0 extra RO virtio-blk (1af4:1042),
    // 00:08.0 secondary RO NVMe (1b36:0010), 00:09.0 secondary RW NVMe (1b36:0010).
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 2, 0), 0x00), 4), 0x0010_1b36);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 7, 0), 0x00), 4), 0x1042_1af4);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 8, 0), 0x00), 4), 0x0010_1b36);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(PciBdf::new(0, 9, 0), 0x00), 4), 0x0010_1b36);

    // Extra RO virtio-blk must advertise VIRTIO_BLK_F_RO (bit 5).
    const VIRTIO_BLK_F_RO: u64 = 1 << 5;
    assert_eq!(blks.len(), 1);
    assert_ne!(blks[0].1.device_features() & VIRTIO_BLK_F_RO, 0, "RO --disk-spec must set VIRTIO_BLK_F_RO");

    for (_, nvme) in nvmes {
        nvme.shutdown();
    }

    // Invalid `--disk-spec` JSON cases must be rejected cleanly.
    let base = ["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"];
    for bad in [
        "not-json",
        "{}",
        r#"{"path":""}"#,
        r#"{"path":"/tmp/x.img","controller":"scsi"}"#,
        r#"{"path":"/tmp/x.img","serial":"   "}"#,
    ] {
        let mut args = base.to_vec();
        args.extend(["--disk-spec", bad]);
        assert!(MachineConfig::parse_args(args).is_err(), "--disk-spec {bad} must fail");
    }
}

#[test]
fn wave3b_cli_flags_ahci_slot_plan_bootorder_and_supervisor_validation() {
    use std::sync::Arc;

    use crate::gic::FakeIrqSink;
    use crate::layout::{INTID_PCIE_INTA, RAM_BASE, host_page_size};
    use crate::mem::GuestMemory;
    use crate::pci::ecam::PciEcamDevice;
    use crate::pci::{PciBus, PciHostBridge};

    let dir = tempfile::tempdir().unwrap();
    let iso0 = dir.path().join("installer.iso");
    let iso1 = dir.path().join("answers.iso");
    std::fs::write(&iso0, vec![0x11u8; 4096]).unwrap();
    std::fs::write(&iso1, vec![0x22u8; 4096]).unwrap();

    // 1. Windows installer with primary disk, stick extra disk, --cdrom, --answer-disc, --boot-order cd,hd
    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--disk",
        "/vm/disk.img",
        "--disk-spec",
        r#"{"path":"/vm/stick.img","read_only":false,"controller":"nvme","serial":"stick"}"#,
        "--cdrom",
        iso0.to_str().unwrap(),
        "--answer-disc",
        iso1.to_str().unwrap(),
        "--boot-order",
        "cd,hd",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cfg.cdrom.as_deref(), Some(iso0.as_path()));
    assert_eq!(cfg.answer_disc.as_deref(), Some(iso1.as_path()));
    assert_eq!(cfg.boot_order, Some(BootOrder::CdHd));

    // xHCI (or AHCI with --xhci 0) must sit AFTER permanent devices + extra disks and never collide with Windows pvg_slot=0x06.
    let default_plan = PciSlotPlan::from_config(&cfg).unwrap();
    assert_eq!(default_plan.pvg_slot, 6);
    assert_eq!(default_plan.primary_disk_bdf, Some(PciBdf::new(0, 2, 0)));
    assert_eq!(default_plan.extra_disk_bdfs, vec![PciBdf::new(0, 7, 0)]);
    assert_eq!(default_plan.xhci_bdf, Some(PciBdf::new(0, 8, 0)));
    assert_eq!(default_plan.ahci_bdf, None);

    let mut ahci_cfg = cfg.clone();
    ahci_cfg.xhci = Some(false);
    let plan = PciSlotPlan::from_config(&ahci_cfg).unwrap();
    assert_eq!(plan.pvg_slot, 6);
    assert_eq!(plan.primary_disk_bdf, Some(PciBdf::new(0, 2, 0)));
    assert_eq!(plan.extra_disk_bdfs, vec![PciBdf::new(0, 7, 0)]);
    assert_eq!(plan.ahci_bdf, Some(PciBdf::new(0, 8, 0)));

    // Attach AhciPci on the planned slot and verify PCI ECAM vendor/device ID (8086:2922) + OFW paths.
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 4 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let ahci_bdf = plan.ahci_bdf.unwrap();
    let ahci = Arc::new(
        crate::pci::AhciPci::new(
            crate::pci::AhciConfig {
                bdf: ahci_bdf,
                intx_intid: INTID_PCIE_INTA + (u32::from(ahci_bdf.dev) % 4),
                ports: vec![cfg.cdrom.clone(), cfg.answer_disc.clone()],
            },
            Arc::clone(&mem),
            Arc::clone(&irq) as Arc<dyn crate::traits::IrqSink>,
        )
        .unwrap(),
    );
    let bus = Arc::new(PciBus::new());
    bus.add_device(Arc::new(PciHostBridge::new())).unwrap();
    bus.add_device(ahci).unwrap();
    let ecam = bus.ecam_device();
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(ahci_bdf, 0x00), 4), 0x2922_8086);
    assert_eq!(
        crate::devices::fw_cfg::ofw_pci_sata_path(ahci_bdf, 0),
        "/pci@i0cf8/pci8086,2922@8/drive@0/disk@0"
    );
    assert_eq!(
        crate::devices::fw_cfg::ofw_pci_nvme_path(plan.primary_disk_bdf.unwrap(), 1),
        "/pci@i0cf8/nvme@2/namespace@1"
    );

    // 2. Direct Linux boot + interactive serial socket (omits default console.log) + supervisor-backed Kosm-FS.
    let CliParseOutcome::Run(linux_cfg) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/run-w3b",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--kernel",
        "/iso/vmlinuz",
        "--initrd",
        "/iso/initrd",
        "--append",
        "autoinstall console=ttyAMA0",
        "--serial-sock",
        "/tmp/run-w3b/serial.sock",
        "--no-net",
        "1",
        "--kosm-bus",
        "input+fs",
        "--fs-supervisor-sock",
        "/tmp/run-w3b/fsd-sup.sock",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(linux_cfg.resolved_console_log(), None);
    assert_eq!(linux_cfg.serial_sock.as_deref(), Some(Path::new("/tmp/run-w3b/serial.sock")));
    assert_eq!(linux_cfg.fs_supervisor_sock.as_deref(), Some(Path::new("/tmp/run-w3b/fsd-sup.sock")));
    assert_eq!(
        crate::sandbox::check_strict_eligibility(&linux_cfg, linux_cfg.fs_supervisor_sock.is_some()),
        Ok(())
    );

    // 3. Full online Fedora desktop with all three out-of-process helper sockets parses cleanly
    //    and satisfies strict `(deny default)` Seatbelt eligibility.
    let CliParseOutcome::Run(full_online) = MachineConfig::parse_args([
        "--run-dir",
        "/tmp/run-w3c",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--kosm-bus",
        "input+stream+fs+net+audio",
        "--fs-supervisor-sock",
        "/tmp/run-w3c/fsd-sup.sock",
        "--audio-helper-sock",
        "/tmp/run-w3c/audio-sup.sock",
        "--net-helper-sock",
        "/tmp/run-w3c/net-sup.sock",
        "--audio-capture",
        "1",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(full_online.audio_helper_sock.as_deref(), Some(Path::new("/tmp/run-w3c/audio-sup.sock")));
    assert_eq!(full_online.net_helper_sock.as_deref(), Some(Path::new("/tmp/run-w3c/net-sup.sock")));
    assert!(full_online.audio_capture);
    let helpers = crate::sandbox::HelperIsolation {
        has_fs_supervisor: full_online.fs_supervisor_sock.is_some(),
        has_audio_helper: full_online.audio_helper_sock.is_some(),
        has_net_helper: full_online.net_helper_sock.is_some(),
    };
    assert_eq!(crate::sandbox::check_strict_eligibility_with_helpers(&full_online, helpers), Ok(()));

    // 4. Validation rejects orphaned --initrd / --append and bad --boot-order.
    let base = ["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"];
    for extra in
        [vec!["--initrd", "/iso/initrd"], vec!["--append", "console=ttyAMA0"], vec!["--boot-order", "net,hd"]]
    {
        let mut args: Vec<&str> = base.to_vec();
        args.extend(extra);
        assert!(MachineConfig::parse_args(args).is_err());
    }
}

#[test]
fn require_sandbox_cli_flag_virtio_net_helper_eligibility_and_deferred_refusal() {
    // Default is require_sandbox = false; `--require-sandbox 1` parses cleanly; invalid fails.
    let CliParseOutcome::Run(default_cfg) =
        MachineConfig::parse_args(["--code", "/fw/code.fd", "--vars", "/vm/vars.fd"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert!(!default_cfg.require_sandbox);

    assert!(
        MachineConfig::parse_args([
            "--code",
            "/fw/code.fd",
            "--vars",
            "/vm/vars.fd",
            "--require-sandbox",
            "2"
        ])
        .is_err()
    );

    // Windows-style `virtio-net-pci` with `--net-helper-sock` and `--require-sandbox 1` is eligible.
    let CliParseOutcome::Run(win_virtio_net) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        "/tmp/run-w3d",
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--kosm-bus",
        "input+stream",
        "--net-helper-sock",
        "/tmp/run-w3d/net-sup.sock",
        "--require-sandbox",
        "1",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(win_virtio_net.require_sandbox);
    assert!(!win_virtio_net.no_net && !win_virtio_net.kosm_net_active());
    let helpers_ok = crate::sandbox::HelperIsolation {
        has_fs_supervisor: false,
        has_audio_helper: false,
        has_net_helper: win_virtio_net.net_helper_sock.is_some(),
    };
    assert_eq!(crate::sandbox::check_strict_eligibility_with_helpers(&win_virtio_net, helpers_ok), Ok(()));

    // Without `--net-helper-sock`, `--require-sandbox 1` MUST refuse startup with explicit reasons.
    let mut deferred_cfg = (*win_virtio_net).clone();
    deferred_cfg.net_helper_sock = None;
    #[cfg(target_os = "linux")]
    {
        // Linux `guesthouse-vmm` has no in-process `virtio-net` NAT, so `win_virtio_net` without
        // `kosm-bus net` is eligible; enable `net` in `kosm_bus` to exercise deferred refusal.
        assert_eq!(
            crate::sandbox::check_strict_eligibility_with_helpers(
                &deferred_cfg,
                crate::sandbox::HelperIsolation::default(),
            ),
            Ok(())
        );
        deferred_cfg.kosm_bus = Some("input+stream+net".to_string());
    }
    let err = crate::sandbox::enter_strict_if_eligible_with_helpers(
        &deferred_cfg,
        crate::sandbox::HelperIsolation::default(),
        &[],
    )
    .expect_err("deferred config with --require-sandbox 1 must fail");
    assert!(err.contains("in-process network NAT"), "unexpected error: {err}");

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        let run_err = Machine::run(deferred_cfg).expect_err("Machine::run must fail closed");
        assert!(run_err.contains("in-process network NAT"), "unexpected Machine::run error: {run_err}");
    }
}

#[test]
fn usb_helper_sock_requires_active_xhci() {
    // `--usb-helper-sock` activates xHCI by default and passes validation.
    let CliParseOutcome::Run(default_cfg) = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--usb-helper-sock",
        "/tmp/run/usb-sup.sock",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(default_cfg.xhci_active());
    assert!(PciSlotPlan::from_config(&default_cfg).unwrap().xhci_bdf.is_some());

    // Explicit `--xhci 1` + `--usb-helper-sock` also passes validation.
    let CliParseOutcome::Run(explicit_on) = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--xhci",
        "1",
        "--usb-helper-sock",
        "/tmp/run/usb-sup.sock",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert!(explicit_on.xhci_active());

    // `--xhci 0` + `--usb-helper-sock` MUST be rejected with a clear error message.
    let cli_err = MachineConfig::parse_args([
        "--code",
        "/fw/code.fd",
        "--vars",
        "/vm/vars.fd",
        "--xhci",
        "0",
        "--usb-helper-sock",
        "/tmp/run/usb-sup.sock",
    ])
    .expect_err("--xhci 0 + --usb-helper-sock must fail validation");
    assert!(
        cli_err.contains("--usb-helper-sock") && cli_err.contains("--xhci 0"),
        "unexpected error for --xhci 0 + --usb-helper-sock: {cli_err}"
    );

    let mut cfg = MachineConfig {
        code_path: PathBuf::from("/fw/code.fd"),
        vars_path: PathBuf::from("/vm/vars.fd"),
        xhci: Some(false),
        usb_helper_sock: Some(PathBuf::from("/tmp/run/usb-sup.sock")),
        ..MachineConfig::default()
    };
    let val_err = cfg.validate().expect_err("validate() must reject --xhci 0 with usb_helper_sock");
    assert!(val_err.contains("--usb-helper-sock") && val_err.contains("--xhci 0"), "{val_err}");
    cfg.xhci = None;
    assert!(cfg.validate().is_ok());
}
