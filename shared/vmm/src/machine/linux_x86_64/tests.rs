// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use kvm_ioctls::VcpuFd;

use crate::arch::x86_64::layout::{X86_IOAPIC_BASE, X86_LAPIC_BASE};
use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
use crate::machine::{CliParseOutcome, DiskCowMode, DiskSpec};
use crate::mem::FakeStage2Mapper;
use crate::pci::ecam::PciEcamDevice;
use crate::traits::FakeIoeventRegistry;

#[derive(Default)]
struct RecordingIrqChip {
    lines: Mutex<Vec<(u32, bool)>>,
}

impl RecordingIrqChip {
    fn take_lines(&self) -> Vec<(u32, bool)> {
        std::mem::take(&mut *self.lines.lock().unwrap())
    }
}

impl IrqChip for RecordingIrqChip {
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.lines.lock().unwrap().push((irq, level));
        Ok(())
    }

    fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
        Ok(())
    }
}

/// A machine on a bridge has a second hub, which offers a network card and nothing else, with an
/// address and a helper of its own. Every other device stays where it is without one.
#[test]
fn the_private_link_is_a_hub_of_its_own_with_only_a_network_card() {
    use guesthouse_kosm_bus_proto::{
        KOSM_BUS_BAR4_NET_OFFSET, KOSM_BUS_F_SVC_AUDIO, KOSM_BUS_F_SVC_FS, KOSM_BUS_F_SVC_INPUT,
        KOSM_BUS_F_SVC_NET, KOSM_BUS_F_SVC_STREAM, KOSM_BUS_MAGIC, KOSM_BUS_REG_FEATURES_LO,
        KOSM_BUS_REG_MAGIC,
    };
    use kosm_bus_host::{NetHelperConfig, NetHelperServer};

    const LINK_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x67, 0x68, 0x01];
    let dir = tempfile::tempdir().unwrap();
    let helper = |name: &str| {
        let socket_path = dir.path().join(name);
        NetHelperServer::start(NetHelperConfig {
            socket_path: socket_path.clone(),
            net: NetConfig::default(),
            bridge_interface: None,
        })
        .map(|server| (server, socket_path))
        .unwrap()
    };
    let (_bridge, bridge_sock) = helper("bridge.sock");
    let (_link, link_sock) = helper("link.sock");
    let without = MachineConfig {
        run_dir: dir.path().to_path_buf(),
        memory_mb: 64,
        code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
        kosm_bus: Some("net".to_string()),
        net_helper_sock: Some(bridge_sock.clone()),
        ..MachineConfig::default()
    };
    let cfg = MachineConfig {
        link_net_helper_sock: Some(link_sock.clone()),
        link_net_mac: Some(LINK_MAC),
        ..without.clone()
    };
    cfg.validate().unwrap();

    let mem = Arc::new(
        GuestMemory::new_split(X86_LOW_RAM_BASE, X86_LOW_RAM_MAX as usize, X86_HIGH_RAM_BASE, 16 << 20)
            .unwrap(),
    );
    let platform = assemble_q35_platform(
        &cfg,
        mem,
        Arc::new(RecordingIrqChip::default()),
        Arc::new(FakeStage2Mapper::new()),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        true,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    let bdf = platform.slot_plan.link_net_bdf.unwrap();
    assert_eq!(bdf, PciBdf::new(0, 0x1e, 0));
    assert_eq!(platform.pci_bus.config_read(bdf, 0, 4), 0x10f2_1af4);
    let link = platform.link_bus.as_ref().unwrap();
    assert_eq!(link.host().mmio_read(u64::from(KOSM_BUS_REG_MAGIC), 4), u64::from(KOSM_BUS_MAGIC));
    let features = link.host().mmio_read(u64::from(KOSM_BUS_REG_FEATURES_LO), 4);
    assert_ne!(features & KOSM_BUS_F_SVC_NET, 0);
    let others = KOSM_BUS_F_SVC_INPUT | KOSM_BUS_F_SVC_FS | KOSM_BUS_F_SVC_STREAM | KOSM_BUS_F_SVC_AUDIO;
    assert_eq!(features & others, 0, "nothing the first hub has comes twice");
    assert!(link.host().slices().iter().any(|slice| slice.bar4_offset == KOSM_BUS_BAR4_NET_OFFSET));
    assert!(platform.kosm_bus.is_some());

    let alone = PciSlotPlan::from_config_with_reserved(&without, Q35_RESERVED_PCI_SLOTS).unwrap();
    assert_eq!(PciSlotPlan { link_net_bdf: None, ..platform.slot_plan.clone() }, alone);

    // Half of a link, or one that would share the first card's helper or address, is refused.
    for bad in [
        MachineConfig { link_net_mac: None, ..cfg.clone() },
        MachineConfig { link_net_helper_sock: None, ..cfg.clone() },
        MachineConfig { link_net_helper_sock: Some(bridge_sock), ..cfg.clone() },
        MachineConfig { link_net_mac: Some(cfg.mac), ..cfg.clone() },
    ] {
        assert!(bad.validate().is_err());
    }
    let words = format!(
        "--run-dir {} --code /fw/OVMF_CODE.fd --link-net-helper-sock {} --link-net-mac 52:54:00:67:68:01",
        dir.path().display(),
        link_sock.display()
    );
    let CliParseOutcome::Run(parsed) = MachineConfig::parse_args(words.split_whitespace()).unwrap() else {
        panic!("not a run");
    };
    assert_eq!((parsed.link_net_helper_sock, parsed.link_net_mac), (Some(link_sock), Some(LINK_MAC)));
}

#[test]
fn invalid_kvm_fd_never_closes_the_callers_file() {
    let caller = fs::File::open("/dev/null").unwrap();
    let fd = caller.as_raw_fd();
    let err = adopt_kvm_fd(fd).unwrap_err();
    assert!(err.contains("KVM_GET_API_VERSION"), "{err}");
    caller.metadata().expect("caller still owns /dev/null");

    let cfg =
        MachineConfig { kvm_fd: Some(fd), code_path: PathBuf::from("unused.fd"), ..MachineConfig::default() };
    let err = Machine::run(cfg).unwrap_err();
    assert!(err.contains("KVM_GET_API_VERSION"), "{err}");
    caller.try_clone().expect("Machine::run must leave the caller's fd open");
}

#[test]
fn pid_file_rejects_fifo_and_truncates_only_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vmm.pid");
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: cpath is a NUL-terminated path in the test directory.
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    assert!(write_pid_file(&path).is_err());
    // With a reader attached even a nonblocking open succeeds. Reject the open FIFO too.
    let _reader = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path).unwrap();
    assert!(write_pid_file(&path).unwrap_err().contains("regular file"));
    fs::remove_file(&path).unwrap();
    fs::write(&path, "1234567890123456789\n").unwrap();
    write_pid_file(&path).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), format!("{}\n", std::process::id()));
}

#[test]
fn namespaces_require_an_enabled_and_eligible_jail() {
    let mut cfg = MachineConfig::default();
    let local = HelperIsolation::default();
    let isolated = HelperIsolation { has_net_helper: true, has_audio_helper: true, has_fs_supervisor: true };
    assert_eq!(namespaces_disabled_reason(&cfg, local, true), None);
    assert_eq!(namespaces_disabled_reason(&cfg, isolated, false), Some("sandbox disabled"));
    for bus in ["input+net", "audio", "fs"] {
        cfg.kosm_bus = Some(bus.into());
        assert_eq!(namespaces_disabled_reason(&cfg, local, true), Some("strict sandbox deferred"));
        assert_eq!(namespaces_disabled_reason(&cfg, isolated, true), None);
    }
    cfg.no_namespaces = true;
    assert_eq!(namespaces_disabled_reason(&cfg, isolated, true), Some("--no-namespaces"));
}

#[test]
fn shared_intx_tracks_each_function_across_virtio_and_native_pci() {
    let irq = Arc::new(RecordingIrqChip::default());
    let bus = Arc::new(Q35PciIrqs::new(irq.clone()));
    let nvme = bus.for_device(PciBdf::new(0, 2, 0));
    let virtio = bus.for_device(PciBdf::new(0, 6, 0));
    let other = bus.for_device(PciBdf::new(0, 3, 0));
    let gsi = GSI_PCIE_INTA + 2;
    nvme.set_irq_line(gsi, true).unwrap();
    nvme.set_irq_line(gsi, true).unwrap();
    virtio.set_spi(INTID_PCIE_INTA + 2, true).unwrap();
    assert_eq!(irq.take_lines(), [(gsi, true)]);
    nvme.set_irq_line(gsi, false).unwrap();
    nvme.set_irq_line(gsi, false).unwrap();
    assert!(irq.take_lines().is_empty());
    other.pulse_irq_line(GSI_PCIE_INTD).unwrap();
    assert_eq!(irq.take_lines(), [(GSI_PCIE_INTD, true), (GSI_PCIE_INTD, false)]);
    virtio.set_spi(INTID_PCIE_INTA + 2, false).unwrap();
    assert_eq!(irq.take_lines(), [(gsi, false)]);
}

#[test]
fn q35_kvm_tss_and_identity_map_windows_never_overlap_lapic_or_16mib_ovmf() {
    let windows = [
        (X86_LOW_RAM_BASE, X86_LOW_RAM_MAX),
        (X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE),
        (X86_PCIE_ECAM_BASE, X86_PCIE_ECAM_SIZE),
        (X86_IOAPIC_BASE, 0x1000),
        (X86_ACPI_GED_BASE, X86_ACPI_GED_SIZE),
        (X86_TPM_CRB_BASE, X86_TPM_CRB_SIZE),
        (X86_TPM_PPI_BASE, X86_TPM_PPI_SIZE),
        (X86_LAPIC_BASE, 0x1000),
        (X86_KVM_IDENTITY_MAP_ADDR, 0x1000),
        (X86_KVM_TSS_ADDR, 0x3000),
        (X86_HIGH_RAM_BASE - MAX_OVMF_FLASH_BYTES, MAX_OVMF_FLASH_BYTES),
        (X86_HIGH_RAM_BASE, 0x4000_0000),
    ];
    for pair in windows.windows(2) {
        assert!(
            pair[0].0 + pair[0].1 <= pair[1].0,
            "overlap between [0x{:x}, 0x{:x}) and 0x{:x}",
            pair[0].0,
            pair[0].0 + pair[0].1,
            pair[1].0
        );
    }
}

#[test]
fn a_handed_drive_is_written_itself_on_a_throwaway_machine_whose_flushes_are_off() {
    use crate::machine::{HandedDrive, HandedDriveKind};
    use guesthouse_nbd_server::{BlockDevice, BlockError, serve};
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    /// What was asked of the drive.
    #[derive(Default)]
    struct Asked(Mutex<Vec<String>>);
    impl BlockDevice for Asked {
        fn block_size(&self) -> u32 {
            4096
        }
        fn blocks(&self) -> u64 {
            16
        }
        fn read(&self, _lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            buffer.fill(0);
            Ok(())
        }
        fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
            self.0.lock().unwrap().push(format!("write {lba} {}", buffer.len()));
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockError> {
            self.0.lock().unwrap().push("flush".into());
            Ok(())
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (ours, theirs) = UnixStream::pair().unwrap();
    let asked = Arc::new(Asked::default());
    let serving = Arc::clone(&asked);
    let server = std::thread::spawn(move || serve(theirs.try_clone().unwrap(), theirs, serving.as_ref()));
    let image = dir.path().join("root.raw");
    fs::write(&image, vec![0u8; 64 * 1024]).unwrap();
    let handed = HandedDrive { fd: ours.into_raw_fd(), kind: HandedDriveKind::Nbd };
    let drive = DiskSpec {
        handed: Some(handed),
        controller: Some(DiskController::Virtio),
        serial: Some("gh-drive".into()),
        ..DiskSpec::from_path(PathBuf::new())
    };
    let cfg = MachineConfig {
        run_dir: dir.path().to_path_buf(),
        memory_mb: 64,
        code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
        disks: vec![DiskSpec::from_path(image), drive],
        disk_controller: DiskController::Nvme,
        disk_cow: DiskCowMode::Overlay,
        disk_flush: crate::storage::BlockFlushMode::None,
        no_net: true,
        ..MachineConfig::default()
    };
    cfg.validate().unwrap();
    let mem = GuestMemory::new_split(
        X86_LOW_RAM_BASE,
        X86_LOW_RAM_MAX as usize,
        X86_HIGH_RAM_BASE,
        16 * 1024 * 1024,
    );
    let platform = assemble_q35_platform(
        &cfg,
        Arc::new(mem.unwrap()),
        Arc::new(RecordingIrqChip::default()),
        Arc::new(FakeStage2Mapper::new()),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        true,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();
    let backend = platform.blk_devices[0].backend();
    assert_eq!((backend.serial(), backend.logical_block_size()), ("gh-drive", 4096));
    assert!(backend.writeback());
    let sectors = [1u8; 8192];
    // SAFETY: the span is live and readable.
    unsafe { backend.writev(4096, &[(sectors.as_ptr(), sectors.len())]) }.unwrap();
    backend.flush().unwrap();
    assert_eq!(*asked.0.lock().unwrap(), ["write 1 8192", "flush"]);
    drop(platform);
    assert!(server.join().unwrap().is_ok(), "the server ends once the VMM lets go");
}

#[test]
fn q35_platform_assembly_wires_pcie_nvme_fw_cfg_com1_reset_and_poweroff_without_kvm() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let disk_path = dir.path().join("root.raw");
    fs::write(&disk_path, vec![0u8; 64 * 1024]).unwrap();
    let console_log = dir.path().join("console.log");

    let cfg = MachineConfig {
        run_dir: dir.path().to_path_buf(),
        cpus: 2,
        memory_mb: 64,
        code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
        disks: vec![DiskSpec::from_path(disk_path)],
        disk_controller: DiskController::Nvme,
        disk_cow: DiskCowMode::Overlay,
        no_net: true,
        tpm_builtin: true,
        console_log: Some(console_log.clone()),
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
    let irq = Arc::new(RecordingIrqChip::default());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let ioevent = Arc::new(FakeIoeventRegistry::new());
    let poweroff_hits = Arc::new(AtomicUsize::new(0));
    let reset_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = Arc::clone(&poweroff_hits);
    let r_hits = Arc::clone(&reset_hits);

    let platform = assemble_q35_platform(
        &cfg,
        Arc::clone(&mem),
        Arc::clone(&irq) as Arc<dyn IrqChip>,
        stage2,
        ioevent,
        Arc::new(|| 0),
        Arc::new(move || {
            p_hits.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(move || {
            r_hits.fetch_add(1, Ordering::SeqCst);
        }),
        None,
        None,
        true,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    // 1. Q35 MCH (8086:29c0 at 00:00.0), ICH9 LPC (8086:2918 at 00:1f.0), NVMe (1b36:0010 at 00:02.0)
    //    readable over BOTH ECAM MMIO and legacy 0xCF8/0xCFC PIO.
    let read_ecam = |bdf: PciBdf, reg: u16| {
        platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, reg), 4).unwrap()
    };
    assert_eq!(read_ecam(PciBdf::new(0, 0, 0), 0x00), 0x29c0_8086);
    assert_eq!(read_ecam(PciBdf::new(0, 31, 0), 0x00), 0x2918_8086);
    let nvme_bdf = platform.slot_plan.primary_disk_bdf.unwrap();
    assert_eq!(nvme_bdf, PciBdf::new(0, 2, 0));
    assert_eq!(read_ecam(nvme_bdf, 0x00), 0x0010_1b36);

    // Legacy PCI config read of 00:1f.0 VID:DID via 0xCF8/0xCFC.
    let lpc_cfg_addr = (1u32 << 31) | (31u32 << 11);
    platform.pio.write(PORT_PCI_CFG_BASE, 4, lpc_cfg_addr);
    assert_eq!(platform.pio.read(PORT_PCI_CFG_BASE + 4, 4), 0x2918_8086);

    // 2. fw_cfg signature "QEMU" via x86 PIO ports 0x510/0x511.
    platform.pio.write(PORT_FW_CFG_BASE, 2, 0x0000);
    let sig: [u8; 4] = std::array::from_fn(|_| platform.pio.read(PORT_FW_CFG_BASE + 1, 1) as u8);
    assert_eq!(&sig, b"QEMU");

    // 3. COM1 serial output writes to console.log and loopback reads back.
    platform.pio.write(PORT_COM1_BASE, 1, u32::from(b'H'));
    platform.pio.write(PORT_COM1_BASE, 1, u32::from(b'i'));
    platform.pio.write(PORT_COM1_BASE, 1, u32::from(b'\n'));
    platform.com1.flush();
    assert_eq!(fs::read_to_string(&console_log).unwrap(), "Hi\n");

    platform.pio.write(PORT_COM1_BASE + 4, 1, 0x10); // MCR loopback
    platform.pio.write(PORT_COM1_BASE, 1, u32::from(b'Z'));
    assert_eq!(platform.pio.read(PORT_COM1_BASE, 1), u32::from(b'Z'));

    // 4. Reset control port 0xCF9 triggers reset callback; ICH9 PM1 S5 triggers poweroff callback.
    platform.pio.write(PORT_PCI_CFG_BASE + 1, 1, 0x06);
    assert_eq!(reset_hits.load(Ordering::SeqCst), 1);

    assert_eq!(platform.pio.read(0x64, 1) & 2, 0); // 8042 input buffer is ready.
    platform.pio.write(0x64, 1, 0xff);
    platform.pio.write(0x64, 2, 0xfe);
    platform.pio.write(0x60, 1, 0xfe);
    assert_eq!(reset_hits.load(Ordering::SeqCst), 1);
    platform.pio.write(0x64, 1, 0xfe);
    assert_eq!(reset_hits.load(Ordering::SeqCst), 2);

    platform.pio.write(PORT_PM_BASE + 4, 2, (5 << 10) | (1 << 13)); // S5 | SLP_EN
    assert_eq!(poweroff_hits.load(Ordering::SeqCst), 1);
    platform.pio.write(PORT_PM_BASE + 4, 2, 1 << 13); // OVMF shutdown
    assert_eq!(poweroff_hits.load(Ordering::SeqCst), 2);

    // 5. TPM CRB is mounted at X86_TPM_CRB_BASE (`0xFED4_0000`) and reports data buffer
    //    physical address `0xFED4_0080` in both CMD_PA and RSP_PA registers.
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x30, 4).unwrap() & 0x0f, 0x01);
    let expected_data_pa = X86_TPM_CRB_BASE + 0x80;
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x5C, 4), Some(expected_data_pa));
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x60, 4), Some(0));
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x68, 4), Some(expected_data_pa));
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x6C, 4), Some(0));
    assert_eq!(platform.mmio.read(X86_TPM_CRB_BASE + 0x68, 8), Some(expected_data_pa));
    // The physical presence page behind it is memory.
    assert!(platform.mmio.write(X86_TPM_PPI_BASE + 0x109, 4, 5));
    assert_eq!(platform.mmio.read(X86_TPM_PPI_BASE + 0x109, 4), Some(5));

    // 5b. `--kvm-fd` adoption strictly rejects stdio and negative descriptors (`<= 2`).
    for bad_fd in [-1, 0, 1, 2, 999_999] {
        assert!(adopt_kvm_fd(bad_fd).is_err(), "adopt_kvm_fd({bad_fd}) must fail");
    }

    // 6. OVMF can use the top quarter of a 40-bit GPA space.
    assert_eq!(platform.mmio64_window, (256u64 << 30, 768u64 << 30));

    // Clean shutdown of NVMe and TPM.
    if let Some(ref nvme) = platform.nvme_primary {
        nvme.shutdown();
    }
    if let Some(ref tpm) = platform.tpm_crb {
        tpm.shutdown();
    }
}

#[test]
fn pre_jail_bind_splits_and_ovmf_flash_loader_work_cleanly() {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    use crate::pio::PioDevice;
    use crate::traits::{AccelStats, BlockStats, VmStatus};

    let dir = tempfile::tempdir_in("/tmp").unwrap();

    // 1. OVMF flash loader: code-only and code+vars placement directly below 4 GiB.
    let code_path = dir.path().join("OVMF_CODE.fd");
    let vars_path = dir.path().join("OVMF_VARS.fd");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&vars_path, vec![0xffu8; 32 * 1024]).unwrap();

    let ro_flash = load_ovmf_flash(&code_path, Path::new(""), false).unwrap();
    assert_eq!(ro_flash.code_base, X86_HIGH_RAM_BASE - 64 * 1024);
    assert!(ro_flash.vars.is_none());

    let rw_flash = load_ovmf_flash(&code_path, &vars_path, true).unwrap();
    assert_eq!(rw_flash.code_base, X86_HIGH_RAM_BASE - 64 * 1024);
    let (vars_base, vars_size, nvram) = rw_flash.vars.expect("vars loaded");
    assert_eq!((vars_base, vars_size), (X86_HIGH_RAM_BASE - 96 * 1024, 32 * 1024));
    assert!(nvram.smm_only_writes());
    nvram.flush().unwrap();

    let code_link = dir.path().join("OVMF_CODE.link.fd");
    let vars_link = dir.path().join("OVMF_VARS.link.fd");
    std::os::unix::fs::symlink(&code_path, &code_link).unwrap();
    std::os::unix::fs::symlink(&vars_path, &vars_link).unwrap();
    let code_link_err = load_ovmf_flash(&code_link, Path::new(""), false).err().unwrap();
    assert!(code_link_err.contains("symlink"), "unexpected --code symlink error: {code_link_err}");
    let vars_link_err = load_ovmf_flash(&code_path, &vars_link, true).err().unwrap();
    assert!(vars_link_err.contains("symlink"), "unexpected --vars symlink error: {vars_link_err}");

    // 2. BoundControlServer unlinks socket when dropped without start(), and serves RPCs after start().
    let unused_sock = dir.path().join("unused.sock");
    let bound_unused = ControlServer::bind(unused_sock.clone()).unwrap();
    assert!(unused_sock.exists());
    drop(bound_unused);
    assert!(!unused_sock.exists(), "dropping BoundControlServer before start() must clean up socket");

    struct MiniTarget;
    impl VmControlTarget for MiniTarget {
        fn status(&self) -> VmStatus {
            VmStatus { running: true, paused: false, online_vcpus: 1, total_vcpus: 1, exit_reason: None }
        }
        fn stop(&self) -> Result<(), String> {
            Ok(())
        }
        fn cont(&self) -> Result<(), String> {
            Ok(())
        }
        fn powerdown(&self) -> Result<(), String> {
            Ok(())
        }
        fn reset(&self) -> Result<(), String> {
            Ok(())
        }
        fn quit(&self) {}
        fn send_key(&self, _qcode: &str) -> Result<(), String> {
            Ok(())
        }
        fn block_stats(&self) -> BlockStats {
            BlockStats::default()
        }
        fn audio_mixer(&self, _desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
            Ok((204, false))
        }
        fn accel_stats(&self) -> AccelStats {
            AccelStats::default()
        }
    }

    let ctrl_sock = dir.path().join("vmm.sock");
    let bound_ctrl = ControlServer::bind(ctrl_sock.clone()).unwrap();
    let mut srv = bound_ctrl.start(Arc::new(MiniTarget)).unwrap();
    let mut client = UnixStream::connect(&ctrl_sock).unwrap();
    client.write_all(b"{\"op\":\"status\"}\n").unwrap();
    let reader = BufReader::new(&client).take(crate::control::MAX_REQUEST_BYTES as u64);
    let reply = serde_json::Deserializer::from_reader(reader)
        .into_iter::<serde_json::Value>()
        .next()
        .expect("one status response")
        .unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["running"], true);
    drop(client);
    srv.shutdown();

    // 3. Com1Serial::new_unstarted + bind_socket -> start_rx_timer + start().
    let irq = Arc::new(RecordingIrqChip::default());
    let com1 = Arc::new(Com1Serial::new_unstarted(irq, None).unwrap());
    let serial_sock = dir.path().join("serial.sock");
    let bound_serial = com1.bind_socket(&serial_sock).unwrap();
    assert!(serial_sock.exists());
    com1.start_rx_timer().unwrap();
    let mut serial_guard = bound_serial.start().unwrap();
    let mut s_client = UnixStream::connect(&serial_sock).unwrap();
    s_client.write_all(b"Q").unwrap();
    for _ in 0..50 {
        if com1.rx_pending() >= 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(com1.pio_read(0, 1), u32::from(b'Q'));
    drop(s_client);
    serial_guard.shutdown();
    assert!(!serial_sock.exists());
}

#[test]
fn live_kvm_end_to_end_q35_platform_boots_minimal_guest_when_kvm_available() {
    if !Path::new("/dev/kvm").exists() {
        return;
    }
    let Ok(vm) = KvmVm::new(KvmVmConfig {
        create_irqchip: true,
        create_pit2: true,
        tss_addr: Some(X86_KVM_TSS_ADDR),
        identity_map_addr: Some(X86_KVM_IDENTITY_MAP_ADDR),
        ..Default::default()
    }) else {
        return;
    };

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let console_log = dir.path().join("guest.log");
    let mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            4 * 1024 * 1024,
        )
        .unwrap(),
    );
    let stage2 = Arc::new(vm.stage2_mapper());
    stage2.map_guest_memory(&mem).unwrap();

    let cfg = MachineConfig {
        run_dir: dir.path().to_path_buf(),
        cpus: 1,
        memory_mb: 4,
        code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
        no_net: true,
        balloon: false,
        console_log: Some(console_log.clone()),
        ..MachineConfig::default()
    };

    let coord_slot: Arc<OnceLock<Weak<KvmVmCoordinator>>> = Arc::new(OnceLock::new());
    let c_pow = Arc::clone(&coord_slot);
    let c_rst = Arc::clone(&coord_slot);
    let platform = assemble_q35_platform(
        &cfg,
        Arc::clone(&mem),
        Arc::new(vm.irq_chip()),
        Arc::clone(&stage2) as Arc<dyn Stage2Mapper>,
        Arc::new(vm.ioevent_registry()),
        Arc::new(|| 0),
        Arc::new(move || {
            if let Some(c) = c_pow.get().and_then(Weak::upgrade) {
                c.request_shutdown(ExitReason::PowerOff);
            }
        }),
        Arc::new(move || {
            if let Some(c) = c_rst.get().and_then(Weak::upgrade) {
                c.request_shutdown(ExitReason::Reset);
            }
        }),
        None,
        None,
        false,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    // 16-bit guest at 0x1000: prints "OK\n" to COM1 (0x3F8) then writes S5|SLP_EN to ICH9 PM1 (0x604).
    let guest_code: &[u8] = &[
        0xba, 0xf8, 0x03, // mov dx, 0x03f8
        0xb0, b'O', 0xee, // out dx, 'O'
        0xb0, b'K', 0xee, // out dx, 'K'
        0xb0, b'\n', 0xee, // out dx, '\n'
        0xba, 0x04, 0x06, // mov dx, 0x0604 (ICH9 PM1a_CNT)
        0xb8, 0x00, 0x34, // mov ax, (5 << 10) | (1 << 13) = 0x3400
        0xef, // out dx, ax
        0xf4, // hlt
    ];
    mem.write_bytes(0x1000, guest_code).unwrap();

    let vcpu_init = Arc::new(|_idx: u32, vcpu: &mut VcpuFd| -> Result<(), VmmError> {
        let mut sregs =
            vcpu.get_sregs().map_err(|e| VmmError::from(std::io::Error::from_raw_os_error(e.errno())))?;
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        vcpu.set_sregs(&sregs).map_err(|e| VmmError::from(std::io::Error::from_raw_os_error(e.errno())))?;
        let mut regs =
            vcpu.get_regs().map_err(|e| VmmError::from(std::io::Error::from_raw_os_error(e.errno())))?;
        regs.rip = 0x1000;
        regs.rflags = 2;
        vcpu.set_regs(&regs).map_err(|e| VmmError::from(std::io::Error::from_raw_os_error(e.errno())))?;
        Ok(())
    });

    let (mgr, guard) = KvmVcpuManager::spawn_held(
        Arc::clone(vm.vm_fd()),
        KvmVcpuConfig::default(),
        Arc::clone(&platform.pio),
        Arc::clone(&platform.mmio),
        Arc::new(vm.vm_clock()),
        vcpu_init,
    )
    .unwrap();
    let _ = coord_slot.set(Arc::downgrade(mgr.coordinator()));
    guard.release();

    assert_eq!(mgr.wait(), ExitReason::PowerOff);
    platform.com1.flush();
    assert_eq!(fs::read_to_string(&console_log).unwrap(), "OK\n");

    drop(platform);
    stage2.unmap_guest_memory(&mem).unwrap();
}

#[test]
fn late_smi_injector_handles_unbound_slot_cleanly() {
    let late = LateSmiInjector(Arc::new(OnceLock::new()));
    assert!(late.inject_smi(SmiTarget::CurrentVcpu).is_ok());
    assert!(late.inject_smi(SmiTarget::Broadcast).is_ok());
}

#[test]
fn inherited_fd_adoption_duplicates_cloexec_and_vmbus_window_avoids_mmio64_overlap() {
    // 1. adopt_inherited_fd rejects stdio/negative/invalid FDs and duplicates valid ones with FD_CLOEXEC.
    for bad_fd in [-1, 0, 1, 2, 999_999] {
        assert!(adopt_inherited_fd("--ram-fd", bad_fd).is_err());
        assert!(adopt_inherited_fd("--gpupv-iomem-fd", bad_fd).is_err());
    }
    let caller = fs::File::open("/dev/null").unwrap();
    let dup = adopt_inherited_fd("--ram-fd", caller.as_raw_fd()).unwrap();
    assert_ne!(dup.as_raw_fd(), caller.as_raw_fd());
    assert!(dup.as_raw_fd() >= 3);
    // SAFETY: read-only F_GETFD query on owned duplicate.
    let flags = unsafe { libc::fcntl(dup.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags & libc::FD_CLOEXEC, 0, "adopted FD must have FD_CLOEXEC");
    drop(dup);
    caller.metadata().expect("caller FD must stay open after dropping duplicate");

    // 2. Duplicate inherited FDs are rejected before opening KVM or touching the caller's FDs.
    let dup_err = Machine::run(MachineConfig {
        kvm_fd: Some(caller.as_raw_fd()),
        ram_fd: Some(caller.as_raw_fd()),
        code_path: PathBuf::from("unused.fd"),
        ..MachineConfig::default()
    })
    .unwrap_err();
    assert!(dup_err.contains("same file descriptor"), "unexpected err: {dup_err}");

    // 3. Default VMBus MMIO window stays at 1 TiB for normal PCI MMIO64 [256 GiB, 768 GiB),
    //    and shifts up to 1 GiB alignment when PCI MMIO64 extends past 1 TiB.
    const GIB: u64 = 1 << 30;
    let default_cfg = MachineConfig::default();
    assert_eq!(
        resolve_vmbus_mmio_window(&default_cfg, 8 * GIB, 256 * GIB, 512 * GIB),
        Ok((GPUPV_VMBUS_WINDOW_BASE, 64 * GIB))
    );
    // Synthetic PCI MMIO64 ending at 1024 GiB + 1 MiB -> shifts default base to 1025 GiB.
    assert_eq!(
        resolve_vmbus_mmio_window(&default_cfg, 512 * GIB, 512 * GIB + (1 << 20), 512 * GIB,),
        Ok((1025 * GIB, 64 * GIB))
    );
    // Synthetic super-huge RAM pushing PCI MMIO64 completely past 1 TiB -> shifts default base above PCI MMIO64 end.
    assert_eq!(
        resolve_vmbus_mmio_window(&default_cfg, 1100 * GIB, 1100 * GIB, 512 * GIB),
        Ok((1612 * GIB, 64 * GIB))
    );

    // 4. Explicit user-provided VMBus MMIO window overlapping PCI MMIO64 or RAM fails clearly.
    let explicit_overlap_pci = MachineConfig {
        vmbus_mmio_base: 512 * GIB,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    let err_pci =
        resolve_vmbus_mmio_window(&explicit_overlap_pci, 8 * GIB, 256 * GIB, 512 * GIB).unwrap_err();
    assert!(err_pci.contains("overlaps Q35 PCI MMIO64"), "unexpected err: {err_pci}");

    let explicit_default_val_overlap = MachineConfig {
        vmbus_mmio_base: GPUPV_VMBUS_WINDOW_BASE,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    assert!(
        resolve_vmbus_mmio_window(&explicit_default_val_overlap, 512 * GIB, 600 * GIB, 512 * GIB)
            .unwrap_err()
            .contains("overlaps Q35 PCI MMIO64")
    );

    let explicit_overlap_ram = MachineConfig {
        vmbus_mmio_base: 0x10_0000,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    let err_ram =
        resolve_vmbus_mmio_window(&explicit_overlap_ram, 8 * GIB, 256 * GIB, 512 * GIB).unwrap_err();
    assert!(err_ram.contains("overlaps Q35 RAM/chipset"), "unexpected err: {err_ram}");
}

#[test]
fn ovmf_override_must_fit_after_natural_alignment() {
    let fw = FwCfg::new(1, Arc::new(GuestMemory::new_shm(0, 1 << 20).unwrap()));
    // A 129 GiB window would start at 384 GiB and exceed the 39-bit limit.
    let install = |mb: u32| install_ovmf_mmio64(&fw, 352 << 30, 160 << 30, Some(mb.to_string().into_bytes()));
    assert!(install(129 * 1024).is_err());
    install(128 * 1024).unwrap();
    install(0).unwrap();
}

#[test]
fn ovmf_gpa_limit_observes_guest_width_and_page_size_support() {
    let mut cpuid = [
        CpuidEntry { function: 0x8000_0001, edx: 1 << 26, ..Default::default() },
        CpuidEntry { function: 0x8000_0008, eax: 52, ..Default::default() },
    ];
    assert_eq!(ovmf_gpa_limit(&cpuid), 1 << 48);
    cpuid[1].eax |= 46 << 16;
    assert_eq!(ovmf_gpa_limit(&cpuid), 1 << 46);
    cpuid[0].edx = 0;
    assert_eq!(ovmf_gpa_limit(&cpuid), 1 << 40);
    cpuid[1].eax = 39;
    assert_eq!(ovmf_gpa_limit(&cpuid), 1 << 39);
    assert_eq!(ovmf_gpa_limit(&[]), 1 << 36);
}

#[test]
fn high_mmio_layout_supports_48bit_and_39bit_hosts_with_zero_overlap() {
    const GIB: u64 = 1 << 30;

    // 1. 48-bit wide-address default layout (1 TiB VMBus base) stays completely unchanged.
    let cfg_48 = MachineConfig { hyperv: crate::machine::HypervMode::On, ..MachineConfig::default() };
    let layout_48 = resolve_q35_high_mmio_layout(&cfg_48, 8 * GIB).unwrap();
    assert_eq!(layout_48.pci_mmio64_base, 256 * GIB);
    assert_eq!(layout_48.pci_mmio64_size, 512 * GIB);
    assert_eq!(layout_48.vmbus, Some((1024 * GIB, 64 * GIB)));
    assert_eq!(layout_48.gpupv_arena, Some((1088 * GIB)..(1152 * GIB)));

    // 2. 39-bit Intel desktop CPU (`--vmbus-mmio-base 0x40_0000_0000` = 256 GiB):
    //    VMBus [256 GiB, 320 GiB), arena [320 GiB, 352 GiB), PCI MMIO64 [352 GiB, 512 GiB).
    let cfg_39 = MachineConfig {
        hyperv: crate::machine::HypervMode::On,
        vmbus_mmio_base: 0x40_0000_0000,
        vmbus_mmio_size: 64 * GIB,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    let layout_39 = resolve_q35_high_mmio_layout(&cfg_39, 32 * GIB).unwrap();
    assert_eq!(layout_39.vmbus, Some((256 * GIB, 64 * GIB)));
    assert_eq!(layout_39.gpupv_arena, Some((320 * GIB)..(352 * GIB)));
    assert_eq!(layout_39.pci_mmio64_base, 352 * GIB);
    assert_eq!(layout_39.pci_mmio64_size, 160 * GIB);
    assert_eq!(layout_39.pci_mmio64_base + layout_39.pci_mmio64_size, 1u64 << 39);

    // 3. 40-bit CPU (`--vmbus-mmio-base 0x80_0000_0000` = 512 GiB):
    //    VMBus [512 GiB, 576 GiB), arena [576 GiB, 640 GiB), PCI MMIO64 [640 GiB, 1024 GiB).
    let cfg_40 = MachineConfig {
        hyperv: crate::machine::HypervMode::On,
        vmbus_mmio_base: 0x80_0000_0000,
        vmbus_mmio_size: 64 * GIB,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    let layout_40 = resolve_q35_high_mmio_layout(&cfg_40, 32 * GIB).unwrap();
    assert_eq!(layout_40.vmbus, Some((512 * GIB, 64 * GIB)));
    assert_eq!(layout_40.gpupv_arena, Some((576 * GIB)..(640 * GIB)));
    assert_eq!(layout_40.pci_mmio64_base, 640 * GIB);
    assert_eq!(layout_40.pci_mmio64_size, 384 * GIB);
    assert_eq!(layout_40.pci_mmio64_base + layout_40.pci_mmio64_size, 1u64 << 40);

    // 4. Reject oversized 39-bit window leaving no room for arena/PCI MMIO64 within 512 GiB.
    let cfg_39_too_big = MachineConfig {
        hyperv: crate::machine::HypervMode::On,
        vmbus_mmio_base: 256 * GIB,
        vmbus_mmio_size: 240 * GIB,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    assert!(resolve_q35_high_mmio_layout(&cfg_39_too_big, 8 * GIB).is_err());

    // 5. Reject 48-bit overflow above 1 << 48.
    let cfg_overflow = MachineConfig {
        hyperv: crate::machine::HypervMode::On,
        vmbus_mmio_base: (1u64 << 48) - 64 * GIB,
        vmbus_mmio_size: 64 * GIB,
        vmbus_mmio_base_explicit: true,
        ..MachineConfig::default()
    };
    assert!(resolve_q35_high_mmio_layout(&cfg_overflow, 8 * GIB).is_err());
}

#[test]
fn close_adopted_raw_fds_closes_raw_source_while_preserving_cloexec_duplicates() {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    // The other ends tell. The numbers themselves may belong to another test's files once they are closed.
    let (mut peer_a, given_a) = UnixStream::pair().unwrap();
    let (mut peer_b, given_b) = UnixStream::pair().unwrap();
    let (raw_a, raw_b) = (given_a.into_raw_fd(), given_b.into_raw_fd());
    let adopted_a = adopt_inherited_fd("--ram-fd", raw_a).unwrap();
    let adopted_b = adopt_inherited_fd("--gpupv-iomem-fd", raw_b).unwrap();

    close_adopted_raw_fds([None, Some(raw_a), Some(raw_b)]);

    for (peer, owned) in [(&mut peer_a, adopted_a), (&mut peer_b, adopted_b)] {
        // SAFETY: probing F_GETFD on a live owned duplicate.
        let flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0);
        fs::File::from(owned).write_all(b"x").unwrap();
        // That closed the duplicate, so the end comes only if the raw one is closed too.
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        peer.read_to_end(&mut got).expect("nothing else holds the descriptor open");
        assert_eq!(got, b"x");
    }
}
