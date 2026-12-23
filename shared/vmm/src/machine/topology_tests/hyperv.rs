// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The x86 machine with Hyper-V's bus and GPU-PV.

use super::*;

#[test]
fn q35_windows11_hyperv_vmbus_and_gpupv_render_topology() {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    use crate::arch::x86_64::layout::{
        X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX, X86_PCIE_ECAM_BASE,
    };
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController, X86VmbusAcpiConfig};
    use crate::devices::gpupv::{GPUPV_VMBUS_WINDOW_BASE, GPUPV_VMBUS_WINDOW_SIZE};
    use crate::devices::vmbus::VMBUS_DEFAULT_IRQ;
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::os::create_guest_ram_fd;
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventRegistry, IrqChip};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let code_path = dir.path().join("OVMF_CODE.secboot.fd");
    let vars_path = dir.path().join("OVMF_VARS.secboot.fd");
    let disk_path = dir.path().join("win11.raw");
    let iso_path = dir.path().join("win11.iso");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&vars_path, vec![0xffu8; 32 * 1024]).unwrap();
    fs::write(&disk_path, vec![0u8; 64 * 1024]).unwrap();
    fs::write(&iso_path, vec![0u8; 4096]).unwrap();

    // Bind mock daemon Unix sockets so `GpupvChannelDevice::connect_deferred` connects cleanly.
    let global_sock = dir.path().join("global.sock");
    let vgpu_sock = dir.path().join("vgpu.sock");
    let _global_listener = UnixListener::bind(&global_sock).unwrap();
    let _vgpu_listener = UnixListener::bind(&vgpu_sock).unwrap();

    let vgpu_guid = "11223344-5566-7788-99aa-bbccddeeff00";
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
        "--cdrom",
        iso_path.to_str().unwrap(),
        "--tpm-builtin",
        "1",
        "--no-net",
        "1",
        "--kosm-bus",
        "input+stream",
        "--gpupv-global-sock",
        global_sock.to_str().unwrap(),
        "--gpupv-vgpu-sock",
        vgpu_sock.to_str().unwrap(),
        "--gpupv-render-vendor",
        "0x10de",
        "--gpupv-render-device",
        "0x2684",
        "--gpupv-render-luid",
        "0x0000000300004321",
        "--gpupv-render-version",
        "43",
        "--gpupv-render-hostcaps",
        "3",
        "--gpupv-vgpu-guid",
        vgpu_guid,
    ])
    .unwrap() else {
        panic!("expected Run");
    };

    assert!(cfg.hyperv_enabled());
    assert!(cfg.gpupv_enabled());

    let mem = Arc::new(
        GuestMemory::new_split(
            X86_LOW_RAM_BASE,
            X86_LOW_RAM_MAX as usize,
            X86_HIGH_RAM_BASE,
            16 * 1024 * 1024,
        )
        .unwrap(),
    );
    let window_fd = create_guest_ram_fd(GPUPV_VMBUS_WINDOW_SIZE as usize).unwrap();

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
        true,
        Arc::new(NoopSmmMemoryController),
        Arc::new(NoopSmiInjector),
        Q35HypervPlatformDeps::for_test(Some(window_fd)),
    )
    .unwrap();

    // 1. VMBus ACPI descriptor populated with non-overlapping window above PCI MMIO64.
    let vmbus_acpi = platform.acpi_cfg.vmbus.as_ref().expect("X86AcpiConfig.vmbus must be set");
    assert_eq!(
        *vmbus_acpi,
        X86VmbusAcpiConfig {
            irq: VMBUS_DEFAULT_IRQ,
            mmio_base: GPUPV_VMBUS_WINDOW_BASE,
            mmio_size: GPUPV_VMBUS_WINDOW_SIZE,
        }
    );
    let (mmio64_base, mmio64_size) = platform.mmio64_window;
    assert!(
        mmio64_base + mmio64_size <= vmbus_acpi.mmio_base,
        "VMBus MMIO window [0x{:x}, +0x{:x}) must not overlap PCI MMIO64 [0x{:x}, +0x{:x})",
        vmbus_acpi.mmio_base,
        vmbus_acpi.mmio_size,
        mmio64_base,
        mmio64_size
    );
    assert!(platform.vmbus.is_some());
    assert!(platform.timesync.is_some());
    assert!(platform.gpupv_window.is_some());
    assert!(platform.gpupv_global.is_some());
    assert!(platform.gpupv_vgpu.is_some());
    assert!(platform.gpupv_render.is_some());

    // 2. Verify zero PCI slot conflicts across Q35 MCH, NVMe, RNG, Balloon, Kosm-Bus, gpupv-render,
    //    xHCI, and ICH9 LPC (00:1f.0).
    let nvme_bdf = platform.slot_plan.primary_disk_bdf.expect("NVMe BDF");
    let render_bdf = platform.slot_plan.gpupv_render_bdf.expect("gpupv-render BDF");
    let xhci_bdf = platform.slot_plan.xhci_bdf.expect("xHCI BDF");
    let kosm_slot = platform.slot_plan.pvg_slot;

    let mut slots = HashSet::new();
    for (label, slot) in [
        ("Q35 MCH", 0u8),
        ("NVMe", nvme_bdf.dev),
        ("RNG", platform.slot_plan.rng_bdf.dev),
        ("Kosm-Bus", kosm_slot),
        ("gpupv-render", render_bdf.dev),
        ("xHCI", xhci_bdf.dev),
        ("ICH9 LPC", 31u8),
    ] {
        assert!(slots.insert(slot), "PCI slot conflict for {label} at slot 0x{slot:02x}");
    }
    if let Some(balloon_bdf) = platform.slot_plan.balloon_bdf {
        assert!(slots.insert(balloon_bdf.dev), "PCI slot conflict for balloon");
    }

    // 3. Verify ECAM visibility for every key device including configured `gpupv-render` VID/DID & Display 3D class.
    let read_ecam = |bdf: PciBdf, reg: u16| {
        platform.mmio.read(X86_PCIE_ECAM_BASE + PciEcamDevice::encode_offset(bdf, reg), 4)
    };
    assert_eq!(read_ecam(PciBdf::new(0, 0, 0), 0x00), Some(0x29c0_8086)); // Q35 MCH
    assert_eq!(read_ecam(nvme_bdf, 0x00), Some(0x0010_1b36)); // NVMe
    assert_eq!(read_ecam(PciBdf::new(0, kosm_slot, 1), 0x00), Some(0x10f2_1af4)); // Kosm-Bus
    assert_eq!(read_ecam(xhci_bdf, 0x00), Some(0x000d_1b36)); // xHCI
    assert_eq!(read_ecam(PciBdf::new(0, 31, 0), 0x00), Some(0x2918_8086)); // ICH9 LPC
    assert_eq!(read_ecam(render_bdf, 0x00), Some(0x2684_10de)); // gpupv-render configured VID:DID
    assert_eq!(read_ecam(render_bdf, 0x08).unwrap() >> 16, 0x0302); // Display controller / 3D controller

    // 4. Also verify AHCI mode (`--xhci 0`) has no BDF conflict with `gpupv-render` and preserves
    //    `gpupv-render`'s exact PCI slot!
    let mut ahci_cfg = (*cfg).clone();
    ahci_cfg.xhci = Some(false);
    let ahci_plan = PciSlotPlan::from_config_with_reserved(&ahci_cfg, 1u32 << 31).unwrap();
    assert_eq!(ahci_plan.gpupv_render_bdf, Some(render_bdf));
    let ahci_bdf = ahci_plan.ahci_bdf.expect("AHCI BDF with --xhci 0 and --cdrom");
    assert_ne!(ahci_bdf.dev, render_bdf.dev);
    assert_ne!(ahci_bdf.dev, kosm_slot);
    assert_ne!(ahci_bdf.dev, 31);

    // 5. Verify post-jail start_hyperv_workers + deterministic shutdown succeed cleanly.
    platform.start_hyperv_workers().unwrap();
    platform.shutdown_hyperv_devices();
    if let Some(ref nvme) = platform.nvme_primary {
        nvme.shutdown();
    }
    if let Some(ref tpm) = platform.tpm_crb {
        tpm.shutdown();
    }
}

#[test]
fn q35_gpupv_vgpu_handles_window_map_and_restore_and_39bit_layout_has_zero_overlap() {
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use guesthouse_transport::{FrameFlags, FrameHeader, FrameKind};

    use crate::arch::x86_64::layout::{X86_HIGH_RAM_BASE, X86_LOW_RAM_BASE, X86_LOW_RAM_MAX};
    use crate::arch::x86_64::{NoopSmiInjector, NoopSmmMemoryController};
    use crate::devices::gpupv::{GPUPV_FRAME_HEADER_SIZE, GPUPV_VMBUS_WINDOW_SIZE};
    use crate::devices::vmbus::{InMemoryVmbusChannel, VmbusDevice};
    use crate::gic::FakeIrqSink;
    use crate::machine::linux_x86_64::{Q35HypervPlatformDeps, assemble_q35_platform};
    use crate::mem::{FakeStage2Mapper, GuestMemory};
    use crate::os::{create_guest_ram_fd, host_page_size};
    use crate::traits::{FakeIoeventRegistry, IrqChip, Stage2Mapper};

    const GIB: u64 = 1 << 30;
    const GPUPV_EVT_WINDOW_MAP: u16 = 0xf011;
    const GPUPV_EVT_WINDOW_RESTORE: u16 = 0xf012;
    const GPUPV_EVT_WINDOW_RESTORED: u16 = 0xf013;
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn encode_frame(kind: FrameKind, flags: u16, transaction: u64, payload: &[u8]) -> Vec<u8> {
        let header =
            FrameHeader { payload_len: payload.len() as u32, kind, flags: FrameFlags(flags), transaction };
        [&header.encode()[..], payload].concat()
    }

    fn read_frame(mut socket: &UnixStream) -> (FrameHeader, Vec<u8>) {
        let mut hdr = [0u8; GPUPV_FRAME_HEADER_SIZE];
        socket.read_exact(&mut hdr).unwrap();
        let header = FrameHeader::parse(&hdr);
        let mut payload = vec![0u8; header.payload_len as usize];
        socket.read_exact(&mut payload).unwrap();
        (header, payload)
    }

    fn send_with_fd(socket: &UnixStream, bytes: &[u8], fd: RawFd) {
        let len = size_of::<RawFd>() as u32;
        let mut control = [0u64; 8];
        let mut iov = libc::iovec { iov_base: bytes.as_ptr().cast_mut().cast(), iov_len: bytes.len() };
        // SAFETY: `control` is aligned and sized for one `SCM_RIGHTS` descriptor and `bytes` is live.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            let size = libc::CMSG_SPACE(len) as usize;
            assert!(size <= size_of_val(&control));
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = size;
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(len) as usize;
            std::ptr::copy_nonoverlapping(&raw const fd, libc::CMSG_DATA(cmsg).cast(), 1);
            assert_eq!(
                libc::sendmsg(socket.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL),
                bytes.len() as isize
            );
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    validate_or_create_run_dir(&run_dir).unwrap();
    let code_path = dir.path().join("OVMF_CODE.fd");
    let vars_path = dir.path().join("OVMF_VARS.fd");
    fs::write(&code_path, vec![0x90u8; 64 * 1024]).unwrap();
    fs::write(&vars_path, vec![0xffu8; 32 * 1024]).unwrap();

    let global_sock = dir.path().join("global.sock");
    let vgpu_sock = dir.path().join("vgpu.sock");
    let global_listener = UnixListener::bind(&global_sock).unwrap();
    let vgpu_listener = UnixListener::bind(&vgpu_sock).unwrap();

    // 39-bit Intel desktop CPU layout: `--vmbus-mmio-base 0x4000000000` (256 GiB).
    let CliParseOutcome::Run(cfg) = MachineConfig::parse_args([
        "--guest",
        "windows",
        "--run-dir",
        run_dir.to_str().unwrap(),
        "--cpus",
        "2",
        "--memory-mb",
        "64",
        "--code",
        code_path.to_str().unwrap(),
        "--vars",
        vars_path.to_str().unwrap(),
        "--no-net",
        "1",
        "--gpupv-global-sock",
        global_sock.to_str().unwrap(),
        "--gpupv-vgpu-sock",
        vgpu_sock.to_str().unwrap(),
        "--vmbus-mmio-base",
        "0x4000000000",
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
    let stage2 = Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 39));
    let window_fd = create_guest_ram_fd(GPUPV_VMBUS_WINDOW_SIZE as usize).unwrap();

    let platform = assemble_q35_platform(
        &cfg,
        Arc::clone(&mem),
        Arc::new(FakeIrqSink::new()) as Arc<dyn IrqChip>,
        Arc::clone(&stage2) as Arc<dyn Stage2Mapper>,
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
        Q35HypervPlatformDeps { ovmf_gpa_limit: 1 << 39, ..Q35HypervPlatformDeps::for_test(Some(window_fd)) },
    )
    .unwrap();

    // 1. Verify 39-bit layout has zero overlap between RAM, VMBus, arena, and PCI MMIO64, and all <= 512 GiB.
    let ram_end = X86_HIGH_RAM_BASE + mem.high_size() as u64;
    let vmbus_acpi = platform.acpi_cfg.vmbus.as_ref().expect("vmbus ACPI config present");
    let arena = platform.gpupv_arena_bounds.clone().expect("GPU-PV arena bounds present");
    let (pci_base, pci_size) = platform.mmio64_window;
    let pci_end = pci_base + pci_size;
    assert_eq!((vmbus_acpi.mmio_base, vmbus_acpi.mmio_size), (256 * GIB, 64 * GIB));
    assert_eq!(arena, (320 * GIB)..(352 * GIB));
    assert_eq!((pci_base, pci_size), (352 * GIB, 160 * GIB));

    let intervals = [
        ("RAM/chipset", 0u64, ram_end),
        ("VMBus", vmbus_acpi.mmio_base, vmbus_acpi.mmio_base + vmbus_acpi.mmio_size),
        ("GPU-PV arena", arena.start, arena.end),
        ("PCI MMIO64", pci_base, pci_end),
    ];
    for (label, start, end) in intervals {
        assert!(start < end, "{label} must be non-empty");
        assert!(end <= (1u64 << 39), "{label} [0x{start:x}, 0x{end:x}) exceeds 39-bit GPA limit");
    }
    for (i, &(la, sa, ea)) in intervals.iter().enumerate() {
        for &(lb, sb, eb) in &intervals[i + 1..] {
            assert!(ea <= sb || eb <= sa, "{la} [0x{sa:x}, 0x{ea:x}) overlaps {lb} [0x{sb:x}, 0x{eb:x})");
        }
    }

    // 2. Accept daemon peer sockets and start Hyper-V / GPU-PV relay workers.
    let (_global_peer, _) = global_listener.accept().unwrap();
    let (mut vgpu_peer, _) = vgpu_listener.accept().unwrap();
    vgpu_peer.set_read_timeout(Some(TIMEOUT)).unwrap();
    vgpu_peer.set_write_timeout(Some(TIMEOUT)).unwrap();

    platform.start_hyperv_workers().unwrap();

    // 3. Open `platform.gpupv_vgpu` and verify what is advertised to the daemon.
    let vgpu = platform.gpupv_vgpu.as_ref().expect("gpupv_vgpu installed");
    let guest = InMemoryVmbusChannel::new(1, 4096);
    vgpu.on_open(guest.handle(), &[0; 120]).unwrap();
    let (open_hdr, open_payload) = read_frame(&vgpu_peer);
    assert_eq!(open_hdr.kind, FrameKind::ChannelOpened);
    assert_eq!(open_hdr.flags, FrameFlags(0x300), "OPEN_WINDOW_MAPS and FLAG_ANSWER_RESETS");
    assert!(open_payload.is_empty());

    // 4. Guest submits a NEED_COMP request (tx=1), daemon responds with `GPUPV_EVT_WINDOW_MAP`
    //    (real sealed memfd via SCM_RIGHTS) followed by the matching Completion(tx=1).
    let guest_handle = guest.handle();
    guest.push_from_guest(crate::devices::vmbus::VmbusPacket {
        kind: crate::devices::vmbus::VmbusPacketKind::Inband,
        flags: 0x0001, // NEED_COMP
        transaction_id: 1,
        ranges: Vec::new(),
        payload: b"lock".to_vec(),
    });
    vgpu.on_notify(&guest_handle);
    let (req_hdr, req_payload) = read_frame(&vgpu_peer);
    assert_eq!(req_hdr.kind, FrameKind::Inband);
    assert_eq!(req_hdr.transaction, 1);
    assert_eq!(req_payload, b"lock");

    let page = host_page_size() as u64;
    let target_gpa = vmbus_acpi.mmio_base + page;
    let dmabuf_file = File::from(create_guest_ram_fd(page as usize).unwrap());
    dmabuf_file.write_all_at(&[0x7d], 0).unwrap();
    let map_payload = [target_gpa.to_le_bytes(), page.to_le_bytes()].concat();
    let map_frame = encode_frame(FrameKind::Other(GPUPV_EVT_WINDOW_MAP), 0, 0, &map_payload);
    send_with_fd(&vgpu_peer, &map_frame, dmabuf_file.as_raw_fd());
    drop(dmabuf_file);
    vgpu_peer.write_all(&encode_frame(FrameKind::Completion, 0, 1, b"mapped")).unwrap();

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(pkt) = guest.pop_to_guest() {
            assert_eq!(pkt.payload, b"mapped");
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for gpupv-vgpu completion");
        std::thread::sleep(Duration::from_millis(1));
    }

    let read_mapped_byte = |gpa: u64| -> u8 {
        let (ptr, base, _, _) = stage2
            .mappings()
            .into_iter()
            .find(|&(_, base, size, _)| (base..base + size as u64).contains(&gpa))
            .expect("GPU-PV window mapping present");
        // SAFETY: the window mapping is live and synchronized with the relay worker.
        unsafe { ((ptr + (gpa - base) as usize) as *const u8).read_volatile() }
    };
    assert_eq!(read_mapped_byte(target_gpa), 0x7d, "GPUPV_EVT_WINDOW_MAP must overlay window page");

    // 5. Send `GPUPV_EVT_WINDOW_RESTORE` on `gpupv-vgpu` and verify `GPUPV_EVT_WINDOW_RESTORED` reply.
    let restore_frame = encode_frame(FrameKind::Other(GPUPV_EVT_WINDOW_RESTORE), 0, 0, &map_payload);
    vgpu_peer.write_all(&restore_frame).unwrap();
    let (restored_hdr, restored_payload) = read_frame(&vgpu_peer);
    assert_eq!(restored_hdr.kind, FrameKind::Other(GPUPV_EVT_WINDOW_RESTORED));
    assert_eq!(restored_hdr.flags, FrameFlags(0));
    assert_eq!(restored_payload, target_gpa.to_le_bytes());
    assert_eq!(read_mapped_byte(target_gpa), 0x00, "GPUPV_EVT_WINDOW_RESTORE must restore original page");

    // 6. Clean teardown unmaps GPU-PV Stage-2 IOMEM slots.
    platform.shutdown_hyperv_devices();
    assert!(stage2.mappings().is_empty(), "shutdown_hyperv_devices must unmap all GPU-PV slots");
}
