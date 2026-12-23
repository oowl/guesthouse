// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The x86 machine with a graphics worker.

use super::*;

#[test]
fn q35_linux_nvfwd_proxy_and_fw_cfg_topology() {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    use crate::arch::x86_64::layout::{
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE,
    };
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let code_path = dir.path().join("OVMF_CODE.fd");
    let disk_path = dir.path().join("linux.raw");
    let iso_path = dir.path().join("setup.iso");
    let reason_path = dir.path().join("gpu-off-reason");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&disk_path, vec![0u8; 64 * 1024]).unwrap();
    fs::write(&iso_path, vec![0u8; 4096]).unwrap();
    fs::write(&reason_path, b"driver-fallback\n").unwrap();

    let nvfwd_sock = dir.path().join("nvfwd.sock");
    let nvfwd_listener = UnixListener::bind(&nvfwd_sock).unwrap();
    let nvfwd_mock = std::thread::spawn(move || {
        use guesthouse_gpu_worker_proto::WorkerFrameHeader;
        use guesthouse_gpu_worker_proto::nvfwd::{
            NVFWD_DEFAULT_WIN_SIZE, NVFWD_FEATURE_WAKE, NvfwdReady, PROXY_OP_HELLO, PROXY_OP_READY,
            PROXY_OP_RESET, PROXY_OP_RESET_DONE, PROXY_OP_SHUTDOWN,
        };
        use std::io::{Read, Write};

        let (mut peer, _) = nvfwd_listener.accept().unwrap();
        let mut hdr_buf = [0u8; WorkerFrameHeader::SIZE];
        let mut recv_frame = |s: &mut std::os::unix::net::UnixStream| -> Option<(u16, Vec<u8>)> {
            if s.read_exact(&mut hdr_buf).is_err() {
                return None;
            }
            let hdr = WorkerFrameHeader::from_bytes(&hdr_buf).ok()?;
            let mut body = vec![0u8; hdr.payload_len as usize];
            if !body.is_empty() && s.read_exact(&mut body).is_err() {
                return None;
            }
            Some((hdr.opcode, body))
        };
        let send_frame = |s: &mut std::os::unix::net::UnixStream, opcode: u16, body: &[u8]| {
            let hdr = WorkerFrameHeader::new(opcode, 0, body.len() as u32).to_bytes();
            let _ = s.write_all(&hdr);
            let _ = s.write_all(body);
        };
        let (op, _) = recv_frame(&mut peer).expect("nvfwd HELLO");
        assert_eq!(op, PROXY_OP_HELLO);
        let ready = NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: NVFWD_DEFAULT_WIN_SIZE }.encode();
        send_frame(&mut peer, PROXY_OP_READY, &ready);
        while let Some((op, _)) = recv_frame(&mut peer) {
            match op {
                PROXY_OP_RESET => send_frame(&mut peer, PROXY_OP_RESET_DONE, &[]),
                PROXY_OP_SHUTDOWN => break,
                _ => {}
            }
        }
    });

    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--cpus",
        "4",
        "--memory-mb",
        "64",
        "--code",
        code_path.to_str().unwrap(),
        "--disk",
        disk_path.to_str().unwrap(),
        "--cdrom",
        iso_path.to_str().unwrap(),
        "--no-net",
        "1",
        "--kosm-bus",
        "input+stream",
        "--nvfwd-sock",
        nvfwd_sock.to_str().unwrap(),
        "--nvfwd-win-gb",
        "64",
        "--fw-cfg-string",
        "opt/guesthouse/tag=nvfwd-test",
        "--fw-cfg-file",
        &format!("opt/nvfwd/gpu-off-reason={}", reason_path.display()),
    ])
    .unwrap() else {
        panic!("expected Run");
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
        None,
        false,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    // 1. Verify PCI slot plan has zero conflicts and `nvfwd` (`1234:11EA`) is visible on ECAM.
    let nvfwd_bdf = platform.slot_plan.nvfwd_bdf.expect("nvfwd_bdf allocated");
    assert_eq!(platform.slot_plan.virtio_gpu_bdf, None);
    let disk_bdf = platform.slot_plan.primary_disk_bdf.expect("primary disk BDF");
    let xhci_bdf = platform.slot_plan.xhci_bdf.expect("xHCI BDF");
    let kosm_slot = platform.slot_plan.pvg_slot;

    let mut slots = HashSet::new();
    for (label, slot) in [
        ("Q35 MCH", 0u8),
        ("disk", disk_bdf.dev),
        ("RNG", platform.slot_plan.rng_bdf.dev),
        ("Kosm-Bus", kosm_slot),
        ("nvfwd", nvfwd_bdf.dev),
        ("xHCI", xhci_bdf.dev),
        ("ICH9 LPC", 31u8),
    ] {
        assert!(slots.insert(slot), "PCI slot conflict for {label} at slot 0x{slot:02x}");
    }
    if let Some(balloon_bdf) = platform.slot_plan.balloon_bdf {
        assert!(slots.insert(balloon_bdf.dev), "PCI slot conflict for balloon");
    }

    let read_ecam = |bdf: PciBdf, reg: u16| {
        platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, reg), 4)
    };
    assert_eq!(read_ecam(nvfwd_bdf, 0x00), Some(0x11EA_1234), "nvfwd must expose PCI ID 1234:11EA");
    assert_eq!(read_ecam(nvfwd_bdf, 0x08).unwrap() >> 8, 0xFF_00_00);
    assert!(platform.mmio64_window.1 >= (128u64 << 30), "PCI MMIO64 must be >= 128 GiB for nvfwd");
    assert!(platform.nvfwd.is_some());
    assert!(platform.virtio_gpu.is_none());

    // Changing removable CD-ROM/xHCI never shifts `nvfwd_bdf`.
    let mut no_cdrom_cfg = (*cfg).clone();
    no_cdrom_cfg.cdrom = None;
    let no_cdrom_plan = PciSlotPlan::from_config_with_reserved(&no_cdrom_cfg, 1u32 << 31).unwrap();
    assert_eq!(no_cdrom_plan.nvfwd_bdf, Some(nvfwd_bdf));

    // 2. Verify `--fw-cfg-string` and `--fw-cfg-file` entries are present with exact payloads.
    platform.fw_cfg.select_selector(0x0019);
    let count = u32::from_be(platform.fw_cfg.read_data_bytes(4) as u32);
    let mut entries: Vec<(String, u16, u32)> = Vec::new();
    for _ in 0..count {
        let mut raw = [0u8; 64];
        for chunk in raw.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&platform.fw_cfg.read_data_bytes(8).to_le_bytes());
        }
        let size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let sel = u16::from_be_bytes([raw[4], raw[5]]);
        let end = raw[8..].iter().position(|&b| b == 0).unwrap_or(56);
        let name = String::from_utf8_lossy(&raw[8..8 + end]).to_string();
        entries.push((name, sel, size));
    }
    let read_fw_cfg = |target: &str| -> Vec<u8> {
        let &(_, sel, size) = entries
            .iter()
            .find(|(name, _, _)| name == target)
            .unwrap_or_else(|| panic!("missing fw_cfg entry '{target}' in {entries:?}"));
        platform.fw_cfg.select_selector(sel);
        (0..size).map(|_| platform.fw_cfg.read_data_bytes(1) as u8).collect()
    };
    assert_eq!(read_fw_cfg("opt/guesthouse/tag"), b"nvfwd-test");
    assert_eq!(read_fw_cfg("opt/nvfwd/gpu-off-reason"), b"driver-fallback\n");

    // 3. Deferred worker start and clean shutdown succeed.
    platform.start_gpu_workers().unwrap();
    platform.shutdown_gpu_devices();
    nvfwd_mock.join().unwrap();

    // 4. Verify `--fw-cfg-file` rejects symlinks (`O_NOFOLLOW`) and files > 1 MiB.
    let link_path = dir.path().join("reason-link");
    std::os::unix::fs::symlink(&reason_path, &link_path).unwrap();
    let mut symlink_cfg = MachineConfig { nvfwd_sock: None, disks: Vec::new(), ..(*cfg).clone() };
    symlink_cfg.fw_cfg_files = vec![("opt/nvfwd/gpu-off-reason".to_string(), link_path)];
    let err_symlink = assemble_q35_platform(
        &symlink_cfg,
        Arc::clone(&mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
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
        Q35HypervPlatformDeps::for_test(None),
    )
    .err()
    .expect("symlink --fw-cfg-file must be rejected by O_NOFOLLOW");
    assert!(err_symlink.contains("--fw-cfg-file"), "unexpected error: {err_symlink}");

    let big_path = dir.path().join("too-big");
    fs::write(&big_path, vec![b'A'; 1024 * 1024 + 1]).unwrap();
    let mut big_cfg = MachineConfig { nvfwd_sock: None, disks: Vec::new(), ..(*cfg).clone() };
    big_cfg.fw_cfg_files = vec![("opt/nvfwd/gpu-off-reason".to_string(), big_path)];
    let err_big = assemble_q35_platform(
        &big_cfg,
        Arc::clone(&mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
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
        Q35HypervPlatformDeps::for_test(None),
    )
    .err()
    .expect("> 1 MiB --fw-cfg-file must be rejected");
    assert!(err_big.contains("exceeds cap"), "unexpected error: {err_big}");
}

#[test]
fn q35_linux_virgl_virtio_gpu_and_fw_cfg_topology() {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    use crate::arch::x86_64::layout::{
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE,
    };
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let code_path = dir.path().join("OVMF_CODE.fd");
    let disk_path = dir.path().join("linux.raw");
    let iso_path = dir.path().join("setup.iso");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&disk_path, vec![0u8; 64 * 1024]).unwrap();
    fs::write(&iso_path, vec![0u8; 4096]).unwrap();

    let virgl_sock = dir.path().join("virgl.sock");
    let virgl_listener = UnixListener::bind(&virgl_sock).unwrap();
    let virgl_mock = std::thread::spawn(move || {
        use guesthouse_gpu_worker_proto::WorkerFrameHeader;
        use guesthouse_gpu_worker_proto::virgl::{
            VIRGL_OP_HELLO, VIRGL_OP_READY, VIRGL_OP_RESET, VIRGL_OP_RESET_DONE, VIRGL_OP_SHUTDOWN,
            VIRTIO_GPU_F_CONTEXT_INIT, VIRTIO_GPU_F_EDID, VIRTIO_GPU_F_RESOURCE_BLOB, VIRTIO_GPU_F_VIRGL,
            VirglReady,
        };
        use std::io::{Read, Write};

        let (mut peer, _) = virgl_listener.accept().unwrap();
        let mut hdr_buf = [0u8; WorkerFrameHeader::SIZE];
        let mut recv_frame = |s: &mut std::os::unix::net::UnixStream| -> Option<(u16, Vec<u8>)> {
            if s.read_exact(&mut hdr_buf).is_err() {
                return None;
            }
            let hdr = WorkerFrameHeader::from_bytes(&hdr_buf).ok()?;
            let mut body = vec![0u8; hdr.payload_len as usize];
            if !body.is_empty() && s.read_exact(&mut body).is_err() {
                return None;
            }
            Some((hdr.opcode, body))
        };
        let send_frame = |s: &mut std::os::unix::net::UnixStream, opcode: u16, body: &[u8]| {
            let hdr = WorkerFrameHeader::new(opcode, 0, body.len() as u32).to_bytes();
            let _ = s.write_all(&hdr);
            let _ = s.write_all(body);
        };
        let (op, _) = recv_frame(&mut peer).expect("virgl HELLO");
        assert_eq!(op, VIRGL_OP_HELLO);
        let ready = VirglReady {
            features: VIRTIO_GPU_F_VIRGL
                | VIRTIO_GPU_F_EDID
                | VIRTIO_GPU_F_RESOURCE_BLOB
                | VIRTIO_GPU_F_CONTEXT_INIT,
            num_scanouts: 1,
            num_capsets: 1,
            width: 2560,
            height: 1440,
        }
        .encode();
        send_frame(&mut peer, VIRGL_OP_READY, &ready);
        while let Some((op, _)) = recv_frame(&mut peer) {
            match op {
                VIRGL_OP_RESET => send_frame(&mut peer, VIRGL_OP_RESET_DONE, &[]),
                VIRGL_OP_SHUTDOWN => break,
                _ => {}
            }
        }
    });

    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--cpus",
        "4",
        "--memory-mb",
        "64",
        "--code",
        code_path.to_str().unwrap(),
        "--disk",
        disk_path.to_str().unwrap(),
        "--cdrom",
        iso_path.to_str().unwrap(),
        "--no-net",
        "1",
        "--kosm-bus",
        "input+stream",
        "--virgl-sock",
        virgl_sock.to_str().unwrap(),
        "--virgl-hostmem-mb",
        "8192",
        "--virgl-width",
        "2560",
        "--virgl-height",
        "1440",
        "--fw-cfg-string",
        "opt/guesthouse/amd-mode=native",
        "--fw-cfg-string",
        "opt/guesthouse/gpu-maker=intel",
    ])
    .unwrap() else {
        panic!("expected Run");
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
        None,
        false,
        false,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();

    // 1. Verify PCI slot plan has zero conflicts and VirtIO-GPU (`1af4:1050`) is visible on ECAM.
    let gpu_bdf = platform.slot_plan.virtio_gpu_bdf.expect("virtio_gpu_bdf allocated");
    assert_eq!(platform.slot_plan.nvfwd_bdf, None);
    let disk_bdf = platform.slot_plan.primary_disk_bdf.expect("primary disk BDF");
    let xhci_bdf = platform.slot_plan.xhci_bdf.expect("xHCI BDF");
    let kosm_slot = platform.slot_plan.pvg_slot;

    let mut slots = HashSet::new();
    for (label, slot) in [
        ("Q35 MCH", 0u8),
        ("disk", disk_bdf.dev),
        ("RNG", platform.slot_plan.rng_bdf.dev),
        ("Kosm-Bus", kosm_slot),
        ("virtio-gpu", gpu_bdf.dev),
        ("xHCI", xhci_bdf.dev),
        ("ICH9 LPC", 31u8),
    ] {
        assert!(slots.insert(slot), "PCI slot conflict for {label} at slot 0x{slot:02x}");
    }
    if let Some(balloon_bdf) = platform.slot_plan.balloon_bdf {
        assert!(slots.insert(balloon_bdf.dev), "PCI slot conflict for balloon");
    }

    let read_ecam = |bdf: PciBdf, reg: u16| {
        platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, reg), 4)
    };
    assert_eq!(read_ecam(gpu_bdf, 0x00), Some(0x1050_1af4), "virtio-gpu must expose PCI ID 1af4:1050");
    assert_eq!(read_ecam(gpu_bdf, 0x08).unwrap() >> 8, 0x03_80_00);
    assert!(platform.virtio_gpu.is_some());
    assert!(platform.nvfwd.is_none());

    // Changing removable CD-ROM/xHCI never shifts `virtio_gpu_bdf`.
    let mut ahci_cfg = (*cfg).clone();
    ahci_cfg.xhci = Some(false);
    let ahci_plan = PciSlotPlan::from_config_with_reserved(&ahci_cfg, 1u32 << 31).unwrap();
    assert_eq!(ahci_plan.virtio_gpu_bdf, Some(gpu_bdf));

    // 2. Verify `--fw-cfg-string` entries (`opt/guesthouse/amd-mode` & `opt/guesthouse/gpu-maker`).
    platform.fw_cfg.select_selector(0x0019);
    let count = u32::from_be(platform.fw_cfg.read_data_bytes(4) as u32);
    let mut entries: Vec<(String, u16, u32)> = Vec::new();
    for _ in 0..count {
        let mut raw = [0u8; 64];
        for chunk in raw.as_chunks_mut::<8>().0 {
            chunk.copy_from_slice(&platform.fw_cfg.read_data_bytes(8).to_le_bytes());
        }
        let size = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let sel = u16::from_be_bytes([raw[4], raw[5]]);
        let end = raw[8..].iter().position(|&b| b == 0).unwrap_or(56);
        let name = String::from_utf8_lossy(&raw[8..8 + end]).to_string();
        entries.push((name, sel, size));
    }
    let read_fw_cfg = |target: &str| -> Vec<u8> {
        let &(_, sel, size) = entries
            .iter()
            .find(|(name, _, _)| name == target)
            .unwrap_or_else(|| panic!("missing fw_cfg entry '{target}' in {entries:?}"));
        platform.fw_cfg.select_selector(sel);
        (0..size).map(|_| platform.fw_cfg.read_data_bytes(1) as u8).collect()
    };
    assert_eq!(read_fw_cfg("opt/guesthouse/amd-mode"), b"native");
    assert_eq!(read_fw_cfg("opt/guesthouse/gpu-maker"), b"intel");

    // 3. Deferred worker start and clean shutdown succeed.
    platform.start_gpu_workers().unwrap();
    platform.shutdown_gpu_devices();
    virgl_mock.join().unwrap();
}

#[test]
fn virgl_dim_edid_bounds_and_smm_gpu_worker_mutual_exclusion_validation() {
    let base = ["--code", "/fw/OVMF_CODE.fd", "--vars", "/vm/OVMF_VARS.fd"];

    // 1. EDID 1.4 12-bit active timing ceiling: 4095 accepted, 4096 rejected.
    let CliParseOutcome::Run(max_ok) = MachineConfig::parse_args([
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--virgl-width",
        "4095",
        "--virgl-height",
        "4095",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!((max_ok.virgl_width, max_ok.virgl_height), (4095, 4095));

    let CliParseOutcome::Run(min_ok) = MachineConfig::parse_args([
        "--code",
        "/fw/OVMF_CODE.fd",
        "--vars",
        "/vm/OVMF_VARS.fd",
        "--virgl-width",
        "64",
        "--virgl-height",
        "64",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!((min_ok.virgl_width, min_ok.virgl_height), (64, 64));

    for (flag, bad) in [
        ("--virgl-width", "63"),
        ("--virgl-height", "63"),
        ("--virgl-width", "4096"),
        ("--virgl-height", "4096"),
    ] {
        let mut args = base.to_vec();
        args.extend([flag, bad]);
        let err = MachineConfig::parse_args(args).expect_err(&format!("{flag} {bad} must fail validation"));
        assert!(err.contains(flag) && err.contains("64..=4095"), "unexpected error for {flag} {bad}: {err}");
    }

    // 2. `--smm on` + `--nvfwd-sock` and `--smm on` + `--virgl-sock` are rejected in BOTH
    //    `validate()` and `resolve_smm_enabled()`.
    for (flag, sock) in [("--nvfwd-sock", "/run/gh/nvfwd.sock"), ("--virgl-sock", "/run/gh/virgl.sock")] {
        let mut args = base.to_vec();
        args.extend(["--smm", "on", flag, sock]);
        let err = MachineConfig::parse_args(args).expect_err(&format!("--smm on + {flag} must be rejected"));
        assert!(
            err.contains("--smm on") && err.contains("SMRAM"),
            "unexpected error for --smm on + {flag}: {err}"
        );

        let mut cfg = MachineConfig {
            code_path: PathBuf::from("/fw/OVMF_CODE.fd"),
            vars_path: PathBuf::from("/vm/OVMF_VARS.fd"),
            smm: SmmMode::On,
            ..MachineConfig::default()
        };
        if flag == "--nvfwd-sock" {
            cfg.nvfwd_sock = Some(PathBuf::from(sock));
        } else {
            cfg.virgl_sock = Some(PathBuf::from(sock));
        }
        assert!(cfg.validate().is_err(), "validate() must reject --smm on + {flag}");
        let res_err = resolve_smm_enabled(&cfg, true)
            .expect_err(&format!("resolve_smm_enabled must reject --smm on + {flag}"));
        assert!(res_err.contains("--smm on") && res_err.contains("SMRAM"), "{res_err}");

        // Under `--smm auto` with `--vars` and host SMM support, SMM resolves disabled (`false`).
        cfg.smm = SmmMode::Auto;
        assert!(cfg.validate().is_ok());
        assert_eq!(resolve_smm_enabled(&cfg, true), Ok(false));
    }

    // 3. Windows + `--smm on` + `--vars` + `--gpupv-global-sock` + `--gpupv-vgpu-sock` still succeeds.
    let CliParseOutcome::Run(win_gpupv) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--code",
        "/fw/OVMF_CODE.secboot.fd",
        "--vars",
        "/vm/OVMF_VARS.secboot.fd",
        "--smm",
        "on",
        "--tpm-builtin",
        "1",
        "--gpupv-global-sock",
        "/run/gh/global.sock",
        "--gpupv-vgpu-sock",
        "/run/gh/vgpu.sock",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(win_gpupv.smm, SmmMode::On);
    assert!(win_gpupv.gpupv_enabled());
    assert_eq!(resolve_smm_enabled(&win_gpupv, true), Ok(true));
}

#[test]
fn q35_smm_auto_disabled_for_gpu_workers_and_preserved_for_windows_gpupv() {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    use crate::arch::x86_64::layout::{X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX};
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::devices::gpupv::GPUPV_VMBUS_WINDOW_SIZE;
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::os::create_guest_ram_fd;
    use crate::traits::{FakeIoeventRegistry, IrqChip};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let code_path = dir.path().join("OVMF_CODE.fd");
    let vars_path = dir.path().join("OVMF_VARS.fd");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&vars_path, vec![0xffu8; 32 * 1024]).unwrap();

    // 1. `--smm auto` + `--vars` + `--nvfwd-sock` resolves SMM disabled (`platform.smm.is_none()`),
    //    and direct `assemble_q35_platform(..., smm_enabled: true, ...)` fails closed.
    let nvfwd_sock = dir.path().join("nvfwd.sock");
    let nvfwd_listener = UnixListener::bind(&nvfwd_sock).unwrap();
    let nvfwd_mock = std::thread::spawn(move || {
        use guesthouse_gpu_worker_proto::WorkerFrameHeader;
        use guesthouse_gpu_worker_proto::nvfwd::{
            NVFWD_DEFAULT_WIN_SIZE, NVFWD_FEATURE_WAKE, NvfwdReady, PROXY_OP_HELLO, PROXY_OP_READY,
            PROXY_OP_SHUTDOWN,
        };
        let (mut peer, _) = nvfwd_listener.accept().unwrap();
        let mut hdr_buf = [0u8; WorkerFrameHeader::SIZE];
        peer.read_exact(&mut hdr_buf).unwrap();
        let hdr = WorkerFrameHeader::from_bytes(&hdr_buf).unwrap();
        assert_eq!(hdr.opcode, PROXY_OP_HELLO);
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            peer.read_exact(&mut body).unwrap();
        }
        let ready = NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: NVFWD_DEFAULT_WIN_SIZE }.encode();
        let _ = peer.write_all(&WorkerFrameHeader::new(PROXY_OP_READY, 0, ready.len() as u32).to_bytes());
        let _ = peer.write_all(&ready);
        while peer.read_exact(&mut hdr_buf).is_ok() {
            let h = WorkerFrameHeader::from_bytes(&hdr_buf).unwrap();
            let mut b = vec![0u8; h.payload_len as usize];
            if !b.is_empty() && peer.read_exact(&mut b).is_err() {
                break;
            }
            if h.opcode == PROXY_OP_SHUTDOWN {
                break;
            }
        }
    });

    let CliParseOutcome::Run(nv_cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--code",
        code_path.to_str().unwrap(),
        "--vars",
        vars_path.to_str().unwrap(),
        "--smm",
        "auto",
        "--no-net",
        "1",
        "--nvfwd-sock",
        nvfwd_sock.to_str().unwrap(),
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    let nv_smm = resolve_smm_enabled(&nv_cfg, true).unwrap();
    assert!(!nv_smm, "--smm auto + --vars + --nvfwd-sock must resolve SMM disabled");

    let nv_mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let nv_err = assemble_q35_platform(
        &nv_cfg,
        Arc::clone(&nv_mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        false,
        true,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .err()
    .expect("assemble_q35_platform must reject smm_enabled=true with --nvfwd-sock");
    assert!(nv_err.contains("SMRAM"), "unexpected error: {nv_err}");

    let nv_platform = assemble_q35_platform(
        &nv_cfg,
        Arc::clone(&nv_mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        false,
        nv_smm,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();
    assert!(nv_platform.smm.is_none());
    assert!(nv_mem.is_shared_with_external_worker());
    nv_platform.shutdown_gpu_devices();
    drop(nv_platform);
    nvfwd_mock.join().unwrap();

    // 2. `--smm auto` + `--vars` + `--virgl-sock` resolves SMM disabled (`platform.smm.is_none()`),
    //    and direct `assemble_q35_platform(..., smm_enabled: true, ...)` fails closed.
    let virgl_sock = dir.path().join("virgl.sock");
    let virgl_listener = UnixListener::bind(&virgl_sock).unwrap();
    let virgl_mock = std::thread::spawn(move || {
        use guesthouse_gpu_worker_proto::WorkerFrameHeader;
        use guesthouse_gpu_worker_proto::virgl::{
            VIRGL_OP_HELLO, VIRGL_OP_READY, VIRGL_OP_SHUTDOWN, VIRTIO_GPU_F_EDID, VirglReady,
        };
        let (mut peer, _) = virgl_listener.accept().unwrap();
        let mut hdr_buf = [0u8; WorkerFrameHeader::SIZE];
        peer.read_exact(&mut hdr_buf).unwrap();
        let hdr = WorkerFrameHeader::from_bytes(&hdr_buf).unwrap();
        assert_eq!(hdr.opcode, VIRGL_OP_HELLO);
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            peer.read_exact(&mut body).unwrap();
        }
        let ready = VirglReady {
            features: VIRTIO_GPU_F_EDID,
            num_scanouts: 1,
            num_capsets: 0,
            width: 1920,
            height: 1080,
        }
        .encode();
        let _ = peer.write_all(&WorkerFrameHeader::new(VIRGL_OP_READY, 0, ready.len() as u32).to_bytes());
        let _ = peer.write_all(&ready);
        while peer.read_exact(&mut hdr_buf).is_ok() {
            let h = WorkerFrameHeader::from_bytes(&hdr_buf).unwrap();
            let mut b = vec![0u8; h.payload_len as usize];
            if !b.is_empty() && peer.read_exact(&mut b).is_err() {
                break;
            }
            if h.opcode == VIRGL_OP_SHUTDOWN {
                break;
            }
        }
    });

    let CliParseOutcome::Run(vg_cfg) = MachineConfig::parse_args([
        "--guest",
        "linux",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--code",
        code_path.to_str().unwrap(),
        "--vars",
        vars_path.to_str().unwrap(),
        "--smm",
        "auto",
        "--no-net",
        "1",
        "--virgl-sock",
        virgl_sock.to_str().unwrap(),
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    let vg_smm = resolve_smm_enabled(&vg_cfg, true).unwrap();
    assert!(!vg_smm, "--smm auto + --vars + --virgl-sock must resolve SMM disabled");

    let vg_mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let vg_err = assemble_q35_platform(
        &vg_cfg,
        Arc::clone(&vg_mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        false,
        true,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .err()
    .expect("assemble_q35_platform must reject smm_enabled=true with --virgl-sock");
    assert!(vg_err.contains("SMRAM"), "unexpected error: {vg_err}");

    let vg_platform = assemble_q35_platform(
        &vg_cfg,
        Arc::clone(&vg_mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        false,
        vg_smm,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(None),
    )
    .unwrap();
    assert!(vg_platform.smm.is_none());
    assert!(vg_mem.is_shared_with_external_worker());
    vg_platform.shutdown_gpu_devices();
    drop(vg_platform);
    virgl_mock.join().unwrap();

    // 3. Windows + `--smm on` + `--vars` + `--tpm-builtin 1` + `--gpupv-global-sock` +
    //    `--gpupv-vgpu-sock` continues to succeed with SMM enabled (`platform.smm.is_some()`).
    let global_sock = dir.path().join("global.sock");
    let vgpu_sock = dir.path().join("vgpu.sock");
    let _global_listener = UnixListener::bind(&global_sock).unwrap();
    let _vgpu_listener = UnixListener::bind(&vgpu_sock).unwrap();

    let CliParseOutcome::Run(win_cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--code",
        code_path.to_str().unwrap(),
        "--vars",
        vars_path.to_str().unwrap(),
        "--smm",
        "on",
        "--tpm-builtin",
        "1",
        "--no-net",
        "1",
        "--gpupv-global-sock",
        global_sock.to_str().unwrap(),
        "--gpupv-vgpu-sock",
        vgpu_sock.to_str().unwrap(),
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    let win_smm = resolve_smm_enabled(&win_cfg, true).unwrap();
    assert!(win_smm, "Windows + --smm on + GPU-PV must keep SMM enabled");

    let win_mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let window_fd = create_guest_ram_fd(GPUPV_VMBUS_WINDOW_SIZE as usize).unwrap();
    let win_platform = assemble_q35_platform(
        &win_cfg,
        Arc::clone(&win_mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)),
        Arc::new(FakeIoeventRegistry::new()),
        Arc::new(|| 0),
        Arc::new(|| {}),
        Arc::new(|| {}),
        None,
        None,
        false,
        win_smm,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(Some(window_fd)),
    )
    .unwrap();
    assert!(win_platform.smm.is_some());
    assert!(win_platform.vmbus.is_some());
    assert!(win_platform.gpupv_render.is_some());
    assert!(!win_mem.is_shared_with_external_worker());
    win_platform.shutdown_hyperv_devices();
    if let Some(ref tpm) = win_platform.tpm_crb {
        tpm.shutdown();
    }
}
