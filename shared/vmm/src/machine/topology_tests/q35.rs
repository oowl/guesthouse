// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The x86 machine: its firmware, memory and devices.

use super::*;

#[test]
fn q35_linux_x86_64_topology_wires_ovmf_flash_ramfb_e820_acpi_smbios_and_slot_plan() {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::arch::x86_64::layout::{
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE,
    };
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::devices::ramfb::{DRM_FORMAT_XRGB8888, RAMFB_FW_CFG_FILE, RamFbConfig, RamFbFrameSink};
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform, load_ovmf_flash};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip, MmioDevice};

    struct FrameCounter(AtomicUsize);
    impl RamFbFrameSink for FrameCounter {
        fn publish_frame(&self, width: u32, height: u32, _stride: u32, _fourcc: u32, pixels: &[u8]) {
            assert_eq!((width, height), (4, 2));
            assert_eq!(pixels.len(), 32);
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();

    // Verify load_ovmf_flash validates 4 KiB alignment and rejects empty/misaligned images.
    let empty_code = dir.path().join("empty.fd");
    let bad_code = dir.path().join("misaligned.fd");
    let good_code = dir.path().join("OVMF_CODE.fd");
    fs::write(&empty_code, []).unwrap();
    fs::write(&bad_code, [0x90u8; 100]).unwrap();
    fs::write(&good_code, [0x90u8; 64 * 1024]).unwrap();
    assert!(load_ovmf_flash(&empty_code, Path::new(""), false).is_err());
    assert!(load_ovmf_flash(&bad_code, Path::new(""), false).is_err());
    let flash = load_ovmf_flash(&good_code, Path::new(""), false).unwrap();
    assert_eq!(flash.code_flash.size(), 64 * 1024);

    let disk_img = dir.path().join("disk0.raw");
    fs::write(&disk_img, vec![0u8; 64 * 1024]).unwrap();
    let cfg = MachineConfig {
        run_dir: dir.path().to_path_buf(),
        cpus: 4,
        memory_mb: 64,
        code_path: good_code,
        disks: vec![DiskSpec::from_path(disk_img)],
        disk_controller: DiskController::Virtio,
        disk_cow: DiskCowMode::Auto,
        smbios: true,
        smbios_oem: vec!["ds=nocloud".to_string()],
        no_net: true,
        ..MachineConfig::default()
    };

    let mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let irq = Arc::new(FakeIrqSink::new());
    let sink = Arc::new(FrameCounter(AtomicUsize::new(0)));

    let platform = assemble_q35_platform(
        &cfg,
        Arc::clone(&mem),
        Arc::clone(&irq) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::new()),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        Some(Arc::clone(&sink) as Arc<dyn RamFbFrameSink>),
        None,
        false,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    // Slot 0x1f is reserved for ICH9 LPC (`8086:2918`) and never collides with any device.
    assert_eq!(
        platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(PciBdf::new(0, 31, 0), 0), 4),
        Some(0x2918_8086)
    );
    assert_ne!(platform.slot_plan.rng_bdf.dev, 31);
    assert_ne!(platform.slot_plan.primary_disk_bdf.unwrap().dev, 31);
    assert_eq!(
        platform.mmio.read(
            X86_PCIE_ECAM_BASE
                + PciEcamDevice::encode_offset(platform.slot_plan.primary_disk_bdf.unwrap(), 0),
            4
        ),
        Some(0x1042_1af4) // virtio-blk-pci
    );

    // Inspect fw_cfg file directory: must contain etc/e820, etc/ramfb, ACPI tables/rsdp/loader, and SMBIOS.
    platform.fw_cfg.select_selector(0x0019);
    let count = u32::from_be(platform.fw_cfg.read_data_bytes(4) as u32);
    let mut names = Vec::new();
    let mut ramfb_sel = None;
    for _ in 0..count {
        let mut entry = [0u8; 64];
        for chunk in entry.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&platform.fw_cfg.read_data_bytes(8).to_le_bytes());
        }
        let sel = u16::from_be_bytes([entry[4], entry[5]]);
        let end = entry[8..].iter().position(|&b| b == 0).unwrap_or(56);
        let name = String::from_utf8_lossy(&entry[8..8 + end]).to_string();
        if name == RAMFB_FW_CFG_FILE {
            ramfb_sel = Some(sel);
        }
        names.push(name);
    }
    for required in [
        "etc/e820",
        "etc/ramfb",
        "etc/acpi/tables",
        "etc/acpi/rsdp",
        "etc/table-loader",
        "etc/smbios/smbios-anchor",
        "etc/smbios/smbios-tables",
    ] {
        assert!(names.iter().any(|n| n == required), "missing fw_cfg file '{required}' in {names:?}");
    }

    // Configure ramfb via fw_cfg DMA write and verify capture_once publishes to the sink.
    let fb_gpa = 0x4_0000u64;
    mem.write_bytes(fb_gpa, &[0x5au8; 32]).unwrap();
    let wire =
        RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width: 4, height: 2, stride: 16 }
            .encode();
    let data_gpa = 0x2000u64;
    let desc_gpa = 0x3000u64;
    mem.write_bytes(data_gpa, &wire).unwrap();
    let ctrl = (u32::from(ramfb_sel.unwrap()) << 16) | 0x08 | 0x10;
    let mut desc = [0u8; 16];
    desc[0..4].copy_from_slice(&ctrl.to_be_bytes());
    desc[4..8].copy_from_slice(&(wire.len() as u32).to_be_bytes());
    desc[8..16].copy_from_slice(&data_gpa.to_be_bytes());
    mem.write_bytes(desc_gpa, &desc).unwrap();
    platform.fw_cfg.write(0x10, 8, desc_gpa.to_be());

    let ramfb = platform.ramfb.as_ref().expect("ramfb installed");
    assert!(ramfb.capture_once());
    assert_eq!(sink.0.load(Ordering::SeqCst), 1);
}

#[test]
fn q35_ovmf_mmio64_hints_and_relocated_virtio_bar_stay_in_the_router() {
    use std::sync::Arc;

    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::devices::fw_cfg::{FW_CFG_FILE_DIR, FwCfg};
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::PCI_COMMAND_MEMORY;
    use crate::traits::FakeIoeventRegistry;

    fn read_file(fw: &FwCfg, name: &str) -> Vec<u8> {
        fw.select_selector(FW_CFG_FILE_DIR);
        let count = u32::from_be(fw.read_data_bytes(4) as u32);
        for _ in 0..count {
            let entry: [u8; 64] = std::array::from_fn(|_| fw.read_data_bytes(1) as u8);
            if entry[8..].split(|&b| b == 0).next() == Some(name.as_bytes()) {
                let len = u32::from_be_bytes(entry[..4].try_into().unwrap());
                fw.select_selector(u16::from_be_bytes([entry[4], entry[5]]));
                return (0..len).map(|_| fw.read_data_bytes(1) as u8).collect();
            }
        }
        panic!("missing fw_cfg file {name}");
    }

    const GIB: u64 = 1 << 30;
    const HINT: &str = "opt/ovmf/X-PciMmio64Mb";
    for (bits, vmbus_gib, override_mb, expected_gib) in [
        (36, None, None, 32u64),
        (39, None, None, 256),
        (40, None, None, 256),
        (40, Some(1024u64), None, 256),
        (39, Some(256), None, 128),
        (40, Some(512), None, 256),
        (39, Some(256), Some("32768"), 32),
        (46, Some(1024), None, 256),
        (48, None, None, 256),
    ] {
        let mut cfg = MachineConfig::default();
        if let Some(base) = vmbus_gib {
            cfg.hyperv = HypervMode::On;
            cfg.vmbus_mmio_base = base * GIB;
            cfg.vmbus_mmio_base_explicit = true;
        }
        if let Some(mb) = override_mb {
            cfg.fw_cfg_strings.push((HINT.into(), mb.into()));
        }
        let limit = 1u64 << bits;
        let platform = assemble_q35_platform(
            &cfg,
            Arc::new(GuestMemory::new_shm(0, 16 << 20).unwrap()),
            Arc::new(FakeIrqSink::new()),
            Arc::new(FakeStage2Mapper::new()),
            Arc::new(FakeIoeventRegistry::new()),
            Arc::new(|| 0),
            Arc::new(|| {}),
            Arc::new(|| {}),
            None,
            None,
            false,
            false,
            Arc::new(NoopSmmMemoryController),
            Arc::new(NoopSmiInjector),
            Q35HypervPlatformDeps { ovmf_gpa_limit: limit, ..Q35HypervPlatformDeps::for_test(None) },
        )
        .unwrap();
        let fw = &platform.fw_cfg;
        let floor = u64::from_le_bytes(read_file(fw, "etc/reserved-memory-end").try_into().unwrap());
        let size = String::from_utf8(read_file(fw, HINT)).unwrap().parse::<u64>().unwrap() << 20;
        assert_eq!(size, expected_gib * GIB);
        let base = floor.next_multiple_of(size);
        let (start, len) = platform.mmio64_window;
        assert_eq!(platform.pci_bus.mmio64_window(), (start, len));
        assert_eq!((platform.acpi_cfg.pci_mmio64_base, platform.acpi_cfg.pci_mmio64_size), (start, len));
        assert!(start <= base && base + size <= start + len);
        if let Some(ref window) = platform.acpi_cfg.vmbus {
            let arena = platform.gpupv_arena_bounds.as_ref().unwrap();
            assert!(start + len <= window.mmio_base || start >= arena.end);
        }

        // Program the RNG's 64 KiB BAR4 through PCI configuration space and
        // read NUM_QUEUES through the same MMIO router used by KVM exits.
        let bus = &platform.pci_bus;
        let rng = platform.slot_plan.rng_bdf;
        let check_bar = |addr: u64| {
            bus.config_write(rng, 4, 2, 0);
            bus.config_write(rng, 0x20, 4, addr & 0xffff_ffff);
            bus.config_write(rng, 0x24, 4, addr >> 32);
            bus.config_write(rng, 4, 2, u64::from(PCI_COMMAND_MEMORY));
            assert_eq!(bus.mapped_bar_ipa(rng, 4), Some(addr));
            assert_eq!(platform.mmio.read(addr + 0x12, 2), Some(1));
        };
        check_bar(base + size - 0x1_0000);
        check_bar(limit - limit / 4);
        check_bar(limit - 0x1_0000);
        platform.shutdown_hyperv_devices();
    }
}

#[test]
fn q35_windows11_x64_topology_wires_smm_pflash_xhci_nvme_tpm_and_kosm_bus() {
    use std::fs;
    use std::sync::{Arc, Mutex};

    use crate::arch::x86_64::layout::{
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE, X86_TPM_CRB_BASE,
    };
    use crate::arch::x86_64::{NoopSmmMemoryController, PORT_APM_CTRL, PORT_APM_STS, SmiInjector, SmiTarget};
    use crate::error::VmmError;
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform, load_ovmf_flash};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip};

    #[derive(Default)]
    struct RecordingSmiInjector(Mutex<Vec<SmiTarget>>);
    impl SmiInjector for RecordingSmiInjector {
        fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError> {
            self.0.lock().unwrap().push(target);
            Ok(())
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let (code_path, vars_path, disk_path) = (
        dir.path().join("OVMF_CODE.secboot.fd"),
        dir.path().join("OVMF_VARS.secboot.fd"),
        dir.path().join("win11.raw"),
    );
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&vars_path, vec![0xaau8; 32 * 1024]).unwrap();
    fs::write(&disk_path, vec![0u8; 64 * 1024]).unwrap();

    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--cpus",
        "4",
        "--memory-mb",
        "64",
        "--code",
        code_path.to_str().unwrap(),
        "--vars",
        vars_path.to_str().unwrap(),
        "--disk",
        disk_path.to_str().unwrap(),
        "--tpm-builtin",
        "1",
        "--no-net",
        "1",
        "--kosm-bus",
        "input+stream",
    ])
    .unwrap() else {
        panic!("expected Run");
    };

    let smm_enabled = resolve_smm_enabled(&cfg, true).unwrap();
    assert!(smm_enabled);
    let flash = load_ovmf_flash(&cfg.code_path, &cfg.vars_path, smm_enabled).unwrap();
    let (vars_base, vars_size, vars_flash) = flash.vars.expect("OVMF vars loaded");
    assert_eq!(vars_base + vars_size, flash.code_base);
    assert!(vars_flash.smm_only_writes());

    let mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let smi_inj = Arc::new(RecordingSmiInjector::default());
    let platform = assemble_q35_platform(
        &cfg,
        Arc::clone(&mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        Some((vars_base, vars_size, Arc::clone(&vars_flash))),
        false,
        smm_enabled,
        Arc::new(NoopSmmMemoryController),
        Arc::clone(&smi_inj) as Arc<dyn SmiInjector>,
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();
    assert!(platform.smm.is_some());

    // Q35 Windows 11 PCIe layout: 00:00.0 MCH, 00:02.0 NVMe, 00:06.1 Kosm-Bus, xHCI 1.1, 00:1f.0 LPC.
    let ecam_id =
        |bdf: PciBdf| platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, 0), 4);
    assert_eq!(ecam_id(PciBdf::new(0, 0, 0)), Some(0x29c0_8086));
    assert_eq!(ecam_id(PciBdf::new(0, 2, 0)), Some(0x0010_1b36));
    assert_eq!(ecam_id(PciBdf::new(0, 6, 1)), Some(0x10f2_1af4));
    assert_eq!(ecam_id(PciBdf::new(0, 31, 0)), Some(0x2918_8086));
    let xhci_bdf = platform.slot_plan.xhci_bdf.expect("Windows defaults xHCI 1.1 on");
    assert_ne!(xhci_bdf.dev, 6);
    assert_ne!(xhci_bdf.dev, 31);
    assert_eq!(ecam_id(xhci_bdf), Some(0x000d_1b36));

    // APM SMI PIO ports 0xB2..=0xB3 trigger SW-SMI only after ICH9 SMI_EN enables GBL_SMI_EN | APMC_EN.
    platform.pio.write(PORT_APM_STS, 1, 0x01);
    assert_eq!(platform.pio.read(PORT_APM_STS, 1), 0x01);
    platform.pio.write(PORT_APM_CTRL, 1, 0x55);
    assert!(smi_inj.0.lock().unwrap().is_empty(), "0xB2 must not fire SMI while GBL_SMI_EN/APMC_EN are off");
    // Enable GBL_SMI_EN (bit 0) | APMC_EN (bit 5) at ICH9 PM SMI_EN (0x630).
    platform.pio.write(crate::arch::x86_64::PORT_PM_BASE + 0x30, 4, 0x21);
    platform.pio.write(PORT_APM_CTRL, 1, 0xf1);
    assert_eq!(platform.pio.read(PORT_APM_CTRL, 1), 0xf1);
    assert_eq!(*smi_inj.0.lock().unwrap(), vec![SmiTarget::CurrentVcpu]);
    assert_ne!(platform.pio.read(crate::arch::x86_64::PORT_PM_BASE + 0x34, 4) & 0x20, 0);

    // fw_cfg exposes OVMF SMI feature negotiation files alongside ACPI and SMBIOS.
    platform.fw_cfg.select_selector(0x0019);
    let count = u32::from_be(platform.fw_cfg.read_data_bytes(4) as u32);
    let mut names = Vec::new();
    for _ in 0..count {
        let mut entry = [0u8; 64];
        for chunk in entry.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&platform.fw_cfg.read_data_bytes(8).to_le_bytes());
        }
        let end = entry[8..].iter().position(|&b| b == 0).unwrap_or(56);
        names.push(String::from_utf8_lossy(&entry[8..8 + end]).to_string());
    }
    for required in [
        "etc/smi/supported-features",
        "etc/smi/requested-features",
        "etc/smi/features-ok",
        "etc/acpi/tables",
        "etc/acpi/rsdp",
        "etc/table-loader",
    ] {
        assert!(names.iter().any(|n| n == required), "missing fw_cfg '{required}' in {names:?}");
    }

    // TPM CRB and SMM-gated X86PFlash NVRAM mounted at [vars_base..code_base).
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x30, 4).unwrap() & 0x0f, 0x01);
    assert_eq!(platform.mmio.read(vars_base, 1), Some(0xaa));
    assert_eq!(vars_flash.rejected_non_smm_writes(), 0);
    assert!(platform.mmio.write(vars_base, 1, 0x40));
    assert_eq!(vars_flash.rejected_non_smm_writes(), 1);

    if let Some(ref nvme) = platform.nvme_primary {
        nvme.shutdown();
    }
    if let Some(ref tpm) = platform.tpm_crb {
        tpm.shutdown();
    }
}
