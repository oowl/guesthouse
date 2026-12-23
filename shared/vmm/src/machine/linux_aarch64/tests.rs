// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::devices::fw_cfg::FW_CFG_FILE_DIR;
use crate::devices::ramfb::{DRM_FORMAT_XRGB8888, RAMFB_FW_CFG_FILE, RamFbConfig};
use crate::hypervisor::kvm::KvmCaps;
use crate::machine::{DiskCowMode, DiskSpec};
use crate::storage::held_disk::HeldDisk;
use crate::traits::VmClock;
use crate::{FakeIrqSink, FakeStage2Mapper, IrqEvent, NoopIoeventRegistry};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn firmware_config(dir: &Path) -> MachineConfig {
    MachineConfig {
        code_path: dir.join("code.fd"),
        vars_path: dir.join("vars.fd"),
        run_dir: dir.to_owned(),
        cpus: 2,
        memory_mb: 64,
        no_net: true,
        acpi: true,
        ..Default::default()
    }
}

fn image() -> Vec<u8> {
    let mut bytes = vec![0; 4096];
    bytes[..4].copy_from_slice(&0xd503201fu32.to_le_bytes());
    bytes[8..16].copy_from_slice(&0x80000u64.to_le_bytes());
    bytes[16..24].copy_from_slice(&(8u64 << 20).to_le_bytes());
    bytes[56..60].copy_from_slice(b"ARM\x64");
    bytes
}

fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|part| part == needle)
}

fn dtb_property<'a>(dtb: &'a [u8], path: &str, property: &str) -> &'a [u8] {
    let cell = |i: usize| u32::from_be_bytes(dtb[i..i + 4].try_into().unwrap()) as usize;
    let name = |i: usize| std::ffi::CStr::from_bytes_until_nul(&dtb[i..]).unwrap().to_str().unwrap();
    let mut pos = cell(8);
    let strings = cell(12);
    let mut nodes = Vec::new();
    loop {
        let tag = cell(pos);
        pos += 4;
        match tag {
            1 => {
                let node = name(pos);
                nodes.push(node);
                pos += (node.len() + 1).next_multiple_of(4);
            }
            2 => {
                nodes.pop().unwrap();
            }
            3 => {
                let len = cell(pos);
                let key = name(strings + cell(pos + 4));
                pos += 8;
                if key == property && nodes.join("/") == path {
                    return &dtb[pos..pos + len];
                }
                pos += len.next_multiple_of(4);
            }
            9 => panic!("missing DT property {path}/{property}"),
            _ => panic!("unexpected FDT token {tag}"),
        }
    }
}

fn fw_file(fw: &FwCfg, name: &str) -> (u16, Vec<u8>) {
    fw.select_selector(FW_CFG_FILE_DIR);
    let count = u32::from_be(fw.read_data_bytes(4) as u32);
    for _ in 0..count {
        let mut entry = [0; 64];
        for chunk in entry.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&fw.read_data_bytes(8).to_le_bytes());
        }
        if entry[8..].split(|&b| b == 0).next() != Some(name.as_bytes()) {
            continue;
        }
        let len = u32::from_be_bytes(entry[..4].try_into().unwrap()) as usize;
        let selector = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        fw.select_selector(selector);
        let mut bytes = vec![0; len];
        for chunk in bytes.chunks_mut(8) {
            let part = fw.read_data_bytes(chunk.len()).to_le_bytes();
            chunk.copy_from_slice(&part[..chunk.len()]);
        }
        return (selector, bytes);
    }
    panic!("missing fw_cfg file {name}");
}

#[derive(Default)]
struct Display(AtomicUsize);

impl RamFbFrameSink for Display {
    fn publish_frame(&self, width: u32, height: u32, stride: u32, fourcc: u32, pixels: &[u8]) {
        assert_eq!((width, height, stride, fourcc), (64, 32, 256, DRM_FORMAT_XRGB8888));
        assert_eq!(pixels.len(), 8192);
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn configure_ramfb(platform: &Arm64KvmAssembledTopology) {
    let (selector, _) = fw_file(&platform.fw_cfg, RAMFB_FW_CFG_FILE);
    let cfg = RamFbConfig {
        addr: RAM_BASE + 0x40_0000,
        fourcc: DRM_FORMAT_XRGB8888,
        flags: 0,
        width: 64,
        height: 32,
        stride: 256,
    };
    let ram = &platform.mem;
    let data = RAM_BASE + 0x20_0000;
    let desc = data + 0x1000;
    ram.write_bytes(data, &cfg.encode()).unwrap();
    ram.write_bytes(desc, &((u32::from(selector) << 16) | 0x18).to_be_bytes()).unwrap();
    ram.write_bytes(desc + 4, &(cfg.encode().len() as u32).to_be_bytes()).unwrap();
    ram.write_bytes(desc + 8, &data.to_be_bytes()).unwrap();
    assert!(platform.mmio.write(FW_CFG_BASE + 0x10, 8, desc.to_be()));
    assert_eq!(ram.read_u32_le(desc), Some(0));
    let fb = platform.ramfb.as_ref().unwrap();
    assert_eq!(fb.current_config(), Some(cfg));
    assert!(fb.capture_once());
    assert!(!fb.capture_once());
}

fn enable_bar0(platform: &Arm64KvmAssembledTopology, bdf: PciBdf) -> u64 {
    let command = PCIE_ECAM_BASE + (u64::from(bdf.requester_id()) << 12) + 4;
    assert!(platform.mmio.write(command, 2, u64::from(crate::pci::PCI_COMMAND_MEMORY)));
    platform.pci_bus.mapped_bar_ipa(bdf, 0).unwrap()
}

fn deps(stage2: Arc<FakeStage2Mapper>, irq: Arc<FakeIrqSink>) -> Arm64KvmPlatformDeps {
    Arm64KvmPlatformDeps {
        mem: Arc::new(GuestMemory::new(64 << 20).unwrap()),
        irq,
        stage2,
        ioevent: Arc::new(NoopIoeventRegistry),
        clock_offset: Arc::new(|| 0),
        ramfb_sink: None,
    }
}

#[test]
fn planner_rejects_explicit_hyperv() {
    let mut cfg = firmware_config(Path::new("/test"));
    cfg.hyperv = HypervMode::On;
    let err = plan_arm64_kvm_platform(&cfg, 48, 4096).unwrap_err();
    assert!(err.contains("--hyperv on") && err.contains("ARM64"), "{err}");
    for mode in [HypervMode::Auto, HypervMode::Off] {
        cfg.hyperv = mode;
        let plan = plan_arm64_kvm_platform(&cfg, 48, 4096).unwrap();
        assert_eq!(plan.acpi.unwrap().hyperv, None);
    }
}

#[test]
fn dt_cpu_names_and_reg_match_clustered_kvm_affinities() {
    let cfg = MachineConfig { cpus: 20, ..firmware_config(Path::new("/test")) };
    let plan = plan_arm64_kvm_platform(&cfg, 40, 4096).unwrap();
    let boot = Arm64BootInfo { entry_pc: PFLASH0_BASE, dtb_gpa: DTB_GPA, initrd: None };
    let dtb = build_arm64_kvm_dtb(&plan, boot, false).unwrap();
    assert_eq!(dtb_property(&dtb, "/cpus", "#address-cells"), &1u32.to_be_bytes());
    for mpidr in (0u32..16).chain(0x100..0x104) {
        let path = format!("/cpus/cpu@{mpidr:x}");
        assert_eq!(dtb_property(&dtb, &path, "reg"), &mpidr.to_be_bytes());
    }
    assert!(!contains(&dtb, b"cpu@10\0"));
}

#[test]
fn dt_ranges_and_acpi_match_the_wide_kvm_pci_aperture() {
    let cfg = MachineConfig { kosm_bus: Some("input".into()), ..firmware_config(Path::new("/test")) };
    let boot = Arm64BootInfo { entry_pc: PFLASH0_BASE, dtb_gpa: DTB_GPA, initrd: None };
    for (host, bits) in [(44, 44), (48, 48), (52, 48)] {
        let plan = plan_arm64_kvm_platform(&cfg, host, 4096).unwrap();
        assert_eq!(plan.vm_type, Some(bits));
        let dtb = build_arm64_kvm_dtb(&plan, boot, false).unwrap();
        let ranges = dtb_property(&dtb, &format!("/pcie@{PCIE_ECAM_BASE:x}"), "ranges");
        let base = PCIE_MMIO64_BASE;
        let size = (1u64 << bits) - base;
        assert_eq!(ranges.len(), 56);
        assert_eq!(&ranges[28..32], &0x0300_0000u32.to_be_bytes());
        assert_eq!(&ranges[32..40], &base.to_be_bytes());
        assert_eq!(&ranges[40..48], &base.to_be_bytes());
        assert_eq!(&ranges[48..56], &size.to_be_bytes());
        acpi::assert_its_pci_window(plan.acpi.as_ref().unwrap(), base, size, bits as u8);
    }
}

#[test]
fn planner_rejects_bad_boot_pairs_topology_and_memory() {
    let valid = firmware_config(Path::new("/test"));
    let plan = plan_arm64_kvm_platform(&valid, 0, 65536).unwrap();
    assert_eq!(plan.vm_type, None);
    assert_eq!(plan.ipa.ipa_bits, 40);
    assert_eq!(plan.acpi.unwrap().gic_msi, AcpiGicMsiMode::Its { its_id: 0, base_addr: GIC_ITS_BASE });
    for cfg in [
        MachineConfig { vars_path: PathBuf::new(), ..valid.clone() },
        MachineConfig { code_path: PathBuf::new(), ..valid.clone() },
        MachineConfig { cpus: 0, ..valid.clone() },
        MachineConfig { cpus: 65, ..valid.clone() },
        MachineConfig { memory_mb: 63, ..valid.clone() },
        MachineConfig { memory_mb: u64::MAX, ..valid.clone() },
        MachineConfig { memory_mb: (MAX_RAM_SIZE >> 20) + 1, ..valid.clone() },
        MachineConfig { ipa_bits: Some(40), ..valid.clone() },
        MachineConfig::default(),
    ] {
        assert!(plan_arm64_kvm_platform(&cfg, 48, 4096).is_err());
    }
    assert!(plan_arm64_kvm_platform(&valid, 36, 4096).is_err());
    assert!(plan_arm64_kvm_platform(&valid, 48, 8192).is_err());
}

#[test]
fn firmware_platform_exposes_its_tables_mmio_pci_storage_and_ramfb_dma() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let first = dir.join("nvme.raw");
    let second = dir.join("virtio.raw");
    for disk in [&first, &second] {
        fs::File::create(disk).unwrap().set_len(4 << 20).unwrap();
    }
    let cfg = MachineConfig {
        xhci: Some(true),
        tpm_builtin: true,
        disk_cow: DiskCowMode::Overlay,
        disks: vec![
            DiskSpec { controller: Some(DiskController::Nvme), ..DiskSpec::from_path(first) },
            DiskSpec::from_path(second),
        ],
        ..firmware_config(dir)
    };
    fs::write(&cfg.code_path, b"CODE").unwrap();
    fs::File::create(&cfg.vars_path).unwrap().set_len(PFLASH1_SIZE).unwrap();
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let irq = Arc::new(FakeIrqSink::new());
    let display = Arc::new(Display::default());
    let plan = plan_arm64_kvm_platform(&cfg, 44, 16384).unwrap();
    let mut platform = assemble_arm64_kvm_platform(
        &cfg,
        plan,
        Arm64KvmPlatformDeps { ramfb_sink: Some(display.clone()), ..deps(stage2.clone(), irq.clone()) },
    )
    .unwrap();
    assert_eq!(platform.boot.entry_pc, PFLASH0_BASE);
    assert_eq!(platform.boot.dtb_gpa, DTB_GPA);
    assert_eq!(stage2.mappings().len(), 1);
    let (_, base, len, writable) = stage2.mappings()[0];
    assert_eq!((base, len, writable), (PFLASH0_BASE, PFLASH0_SIZE as usize, false));
    let mmio = &platform.mmio;
    assert_eq!(mmio.read(PFLASH0_BASE, 4), Some(u32::from_le_bytes(*b"CODE").into()));
    assert!(mmio.read(PFLASH1_BASE, 4).is_some());
    assert_eq!(mmio.read(PL011_BASE + 0xfe0, 4), Some(0x11));
    assert_eq!(mmio.read(PL031_BASE + 0xfe0, 4), Some(0x31));
    assert_eq!(mmio.read(GED_BASE + 0xfe0, 4), Some(0x61));
    assert_eq!(mmio.read(TPM_CRB_BASE + 0x5c, 4), Some(TPM_CRB_DATA_BUFFER_IPA));
    assert_eq!(mmio.read(FW_CFG_BASE, 4), Some(u32::from_le_bytes(*b"QEMU").into()));
    assert_eq!(mmio.read(GIC_ITS_BASE, 4), None);
    assert_eq!(mmio.read(PCIE_ECAM_BASE, 4), Some(0x0008_1b36));
    let pci_id = |bdf: PciBdf| mmio.read(PCIE_ECAM_BASE + (u64::from(bdf.requester_id()) << 12), 4).unwrap();
    assert_eq!(platform.nvme.len(), 1);
    assert_eq!(platform.blk_devices.len(), 1);
    assert_eq!(pci_id(platform.plan.disk_bdfs[0]), 0x0010_1b36);
    assert_eq!(pci_id(platform.plan.disk_bdfs[1]), 0x1042_1af4);
    assert_eq!(pci_id(platform.plan.slots.rng_bdf), 0x1044_1af4);
    assert_eq!(pci_id(platform.plan.slots.balloon_bdf.unwrap()), 0x1045_1af4);
    assert_ne!(pci_id(platform.plan.slots.xhci_bdf.unwrap()), u64::from(u32::MAX));
    let nvme = enable_bar0(&platform, platform.plan.disk_bdfs[0]);
    assert_eq!(mmio.read(nvme + 8, 4), Some(0x0001_0400));
    assert!(mmio.read(PCIE_MMIO32_BASE, 4).is_some());
    assert!(mmio.read(PCIE_MMIO64_BASE, 4).is_some());
    let (_, tables) = fw_file(&platform.fw_cfg, "etc/acpi/tables");
    for signature in [b"APIC", b"IORT", b"TPM2", b"MCFG"] {
        assert!(contains(&tables, signature));
    }
    let mut its = [0; 20];
    its[0] = 0x0f;
    its[1] = 20;
    its[8..16].copy_from_slice(&GIC_ITS_BASE.to_le_bytes());
    assert!(contains(&tables, &its));
    assert!(!fw_file(&platform.fw_cfg, "etc/smbios/smbios-tables").1.is_empty());
    assert!(contains(&platform.dtb, b"arm,gic-v3-its\0"));
    assert!(!contains(&platform.dtb, b"arm,gic-v2m-frame"));
    assert!(contains(&platform.dtb, b"msi-map\0"));
    assert!(contains(&platform.dtb, b"tcg,tpm-crb\0"));
    configure_ramfb(&platform);
    assert_eq!(display.0.load(Ordering::Relaxed), 1);
    platform.acpi_ged.as_ref().unwrap().trigger_powerdown();
    assert_eq!(mmio.read(ACPI_GED_BASE, 4), Some(1));
    assert!(irq.take_events().contains(&IrqEvent::Spi { intid: INTID_ACPI_GED, level: true }));
    platform.flush().unwrap();
    let disk = Arc::new(HeldDisk::default());
    platform.blk_devices.push(Arc::new(VirtioBlkDevice::new(disk.clone(), 1)));
    let saves = platform.last_saves().unwrap();
    assert_eq!(saves.left(), ["NVMe disk 0", "virtio disk 0", "virtio disk 1", "OVMF NVRAM", "TPM"]);
    saves.vcpus_have_ended();
    saves.wait();
    assert!(saves.left().is_empty());
    drop(platform);
    assert!(stage2.mappings().is_empty());
    assert_eq!(disk.flushes.lock().unwrap().len(), 1, "nobody limits a second time");
}

#[test]
fn direct_image_reserves_bss_loads_initrd_and_installs_its_and_kosm() {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    crate::machine::validate_or_create_run_dir(&run).unwrap();
    let kernel = dir.path().join("Image");
    let initrd = dir.path().join("initrd");
    fs::write(&kernel, image()).unwrap();
    fs::write(&initrd, b"INITRD").unwrap();
    let cfg = MachineConfig {
        cpus: 2,
        memory_mb: 64,
        kernel: Some(kernel),
        initrd: Some(initrd),
        append: Some("console=ttyAMA0".into()),
        run_dir: run,
        kosm_bus: Some("input".into()),
        no_net: true,
        ..Default::default()
    };
    let plan = plan_arm64_kvm_platform(&cfg, 48, 4096).unwrap();
    assert_eq!(plan.vm_type, Some(48));
    assert!(plan.acpi.is_none());
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let platform =
        assemble_arm64_kvm_platform(&cfg, plan, deps(mapper.clone(), Arc::new(FakeIrqSink::new()))).unwrap();
    assert!(mapper.mappings().is_empty());
    assert!(platform.pflash0.is_none() && platform.pflash1.is_none());
    assert!(platform.kosm_bus.is_some());
    let kosm = platform.plan.kosm_bdf.unwrap();
    assert_eq!(kosm, PciBdf::new(0, cfg.pvg_slot, 1));
    assert_eq!(platform.pci_bus.config_read(kosm, 0, 4), 0x10f2_1af4);
    assert_eq!(platform.pci_bus.config_read(PciBdf::new(0, cfg.pvg_slot, 0), 0x0e, 1), 0x80);
    let bar0 = enable_bar0(&platform, kosm);
    let magic = bar0 + u64::from(guesthouse_kosm_bus_proto::KOSM_BUS_REG_MAGIC);
    assert_eq!(platform.mmio.read(magic, 4), Some(u64::from(guesthouse_kosm_bus_proto::KOSM_BUS_MAGIC)));
    let bar4 = platform.pci_bus.mapped_bar_ipa(kosm, 4).unwrap();
    assert!(bar4 >= PCIE_MMIO64_BASE);
    let mappings = mapper.mappings();
    assert!(!mappings.is_empty());
    assert!(mappings.iter().all(|&(_, ipa, _, _)| ipa >= bar4));
    platform.pci_bus.config_write(kosm, 4, 2, 0);
    assert!(mapper.mappings().is_empty());
    assert_eq!(platform.mmio.read(PFLASH0_BASE, 4), None);
    let boot = platform.boot;
    assert_eq!(boot.entry_pc, RAM_BASE + 0x80000);
    assert!(boot.dtb_gpa >= boot.entry_pc + (8 << 20));
    assert_eq!(platform.mem.read_u32_le(boot.entry_pc), Some(0xd503201f));
    assert_eq!(platform.mem.read_u32_le(boot.dtb_gpa), Some(0xd00dfeedu32.to_be()));
    assert!(contains(&platform.dtb, b"console=ttyAMA0\0"));
    assert!(contains(&platform.dtb, b"linux,initrd-start\0"));
    let (start, end) = boot.initrd.unwrap();
    assert_eq!(end - start, 6);
    assert!(start >= boot.dtb_gpa + DTB_MAX_SIZE as u64);
    assert!(contains(&platform.dtb, &start.to_be_bytes()));
    let mut data = [0; 6];
    platform.mem.read_bytes(start, &mut data).unwrap();
    assert_eq!(&data, b"INITRD");
    let plans =
        platform.vcpu_plans(&KvmCaps { arm_psci_0_2: true, ..Default::default() }, false, false).unwrap();
    assert_eq!(plans[0].boot_x0, boot.dtb_gpa);
    assert_eq!(plans[0].entry_pc, boot.entry_pc);
    assert_eq!(plans[1].features, 5);
}

#[test]
fn bad_or_oversized_images_cannot_overwrite_ram_or_dtb() {
    let ram = GuestMemory::new(16 << 20).unwrap();
    assert!(load_arm64_linux_image(&ram, b"short", None).is_err());
    assert!(load_arm64_linux_image(&ram, &[0; 64], None).is_err());
    let oversized = vec![0; 8 << 20];
    assert!(load_arm64_linux_image(&ram, &image(), Some(&oversized)).is_err());
    for (off, value) in [(8, u64::MAX - 3), (16, u64::MAX), (24, 1)] {
        let mut kernel = image();
        kernel[off..off + 8].copy_from_slice(&value.to_le_bytes());
        assert!(load_arm64_linux_image(&ram, &kernel, None).is_err());
    }
    assert_eq!(ram.read_u32_le(RAM_BASE + 0x80000), Some(0));
}

#[test]
fn shared_intx_remains_high_and_msi_uses_pci_requester() {
    #[derive(Default)]
    struct Sink(FakeIrqSink, Mutex<Option<MsiMessage>>);
    impl IrqChip for Sink {
        fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
            self.0.set_irq_line(irq, level)
        }
        fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
            *self.1.lock().unwrap() = Some(msg);
            Ok(())
        }
    }
    let sink = Arc::new(Sink::default());
    let bus = Arc::new(PciIrqs { sink: sink.clone(), lines: Default::default() });
    let a = bus.for_device(PciBdf::new(0, 4, 0));
    let bdf = PciBdf::new(0, 8, 1);
    let b = bus.for_device(bdf);
    for (source, level) in [(&a, true), (&b, true), (&a, false), (&b, false)] {
        source.set_irq_line(INTID_PCIE_INTA, level).unwrap();
    }
    assert_eq!(
        sink.0.take_events(),
        [true, false].map(|level| IrqEvent::Spi { intid: INTID_PCIE_INTA, level })
    );
    let msg = MsiMessage::new(0, GIC_ITS_BASE + 0x10040, 7);
    b.send_msi_message(msg).unwrap();
    assert_eq!(*sink.1.lock().unwrap(), Some(MsiMessage { devid: bdf.requester_id(), ..msg }));
}

struct Clock;
impl VmClock for Clock {
    fn pause_clock(&self) -> Result<u64, VmmError> {
        Ok(27)
    }
    fn resume_clock(&self, at: u64) -> Result<(), VmmError> {
        assert_eq!(at, 27);
        Ok(())
    }
    fn clock_offset(&self) -> u64 {
        0
    }
}

#[test]
fn serial_and_control_pause_power_and_resume_the_assembled_machine() {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    crate::machine::validate_or_create_run_dir(&run).unwrap();
    let kernel = dir.path().join("Image");
    fs::write(&kernel, image()).unwrap();
    let path = run.join("serial.sock");
    let cfg = MachineConfig {
        cpus: 1,
        memory_mb: 64,
        kernel: Some(kernel),
        run_dir: run,
        acpi: true,
        serial_sock: Some(path.clone()),
        ..Default::default()
    };
    let plan = plan_arm64_kvm_platform(&cfg, 40, 4096).unwrap();
    let platform = Arc::new(
        assemble_arm64_kvm_platform(
            &cfg,
            plan,
            deps(Arc::new(FakeStage2Mapper::new()), Arc::new(FakeIrqSink::new())),
        )
        .unwrap(),
    );
    let bound = platform.bind_streams(&cfg).unwrap().pop().unwrap();
    assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
    let worker = bound.start().unwrap();
    let mut client = UnixStream::connect(&path).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    client.write_all(b"X").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while platform.pl011.rx_pending() == 0 {
        assert!(Instant::now() < deadline, "no serial RX");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(platform.mmio.read(PL011_BASE, 4), Some(u64::from(b'X')));
    assert!(platform.mmio.write(PL011_BASE, 4, u64::from(b'Y')));
    let mut byte = [0];
    client.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"Y");
    drop(worker);
    assert!(!path.exists());

    let coord = Arc::new(Arm64KvmCoordinator::new(1, Arc::new(Clock)));
    let target = Arm64LinuxControlTarget::new(
        &cfg,
        coord.clone(),
        platform.clone(),
        None,
        SandboxReport { state: "applied", reasons: vec![] },
    );
    let exit = coord.with_test_workers(|| {
        target.stop().unwrap();
        assert!(target.status().paused);
        target.powerdown().unwrap();
        assert_eq!(platform.mmio.read(ACPI_GED_BASE, 4), Some(1));
        target.cont().unwrap();
        assert!(target.status().running);
        assert_eq!(target.sandbox_status().0, "applied");
        target.quit();
        assert_eq!(target.status().exit_reason.as_deref(), Some("quit"));
    });
    assert_eq!(exit, ExitReason::Quit);
}
