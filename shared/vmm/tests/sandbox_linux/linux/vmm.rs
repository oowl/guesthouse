// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The VMM itself.

use super::*;

pub(super) fn run_positive_preopened_io_uring_probe(backend: &IoUringBlockBackend) {
    let pattern = vec![0xCD_u8; 8192];
    // SAFETY: `pattern` remains live and readable for the synchronous `writev`.
    unsafe { backend.writev(4096, &[(pattern.as_ptr(), pattern.len())]) }
        .expect("pre-opened restricted IoUringBlockBackend writev inside strict jail");

    let mut readback = vec![0u8; pattern.len()];
    // SAFETY: `readback` remains live and writable for the synchronous `readv`.
    unsafe { backend.readv(4096, &mut [(readback.as_mut_ptr(), readback.len())]) }
        .expect("pre-opened restricted IoUringBlockBackend readv inside strict jail");
    assert_eq!(readback, pattern, "io_uring readv must match writev payload inside strict jail");

    backend.flush().expect("pre-opened restricted IoUringBlockBackend flush inside strict jail");
    backend
        .discard(4096, 4096)
        .expect("pre-opened restricted IoUringBlockBackend discard inside strict jail");

    let mut after_discard = vec![0xFFu8; 8192];
    // SAFETY: `after_discard` remains live and writable for the synchronous `readv`.
    unsafe { backend.readv(4096, &mut [(after_discard.as_mut_ptr(), after_discard.len())]) }
        .expect("readv after discard inside strict jail");
    assert!(after_discard[..4096].iter().all(|&b| b == 0), "discarded 4K block must read back zero");
    assert!(after_discard[4096..].iter().all(|&b| b == 0xCD), "adjacent 4K block must remain intact");
}

pub(super) fn run_positive_ramfb_frame_socket_probe(sink: &Arc<FrameSocketRamFbSink>, viewer: &FrameSocket) {
    // Send Hello AFTER entering `vmm_strict`, then publish a `RamFb` frame and a dynamically
    // resized second frame to prove `accept4` + `SO_PEERCRED` + `memfd_create` + `ftruncate` +
    // `F_ADD_SEALS` + `mmap` + `sendmsg(SCM_RIGHTS)` all work end-to-end under `vmm_strict`.
    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    viewer.send(&Message::Hello(hello), &[]).expect("viewer send Hello inside strict jail");

    let mem = Arc::new(GuestMemory::new_shm(0, 2 * 1024 * 1024).expect("GuestMemory::new_shm inside jail"));
    let fw = FwCfg::new(1, Arc::clone(&mem));
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), Arc::clone(sink) as Arc<dyn RamFbFrameSink>);

    // Find `etc/ramfb` selector via fw_cfg DMA.
    let desc_gpa = 0x1000u64;
    let dir_gpa = 0x2000u64;
    let dma_exec = |ctrl: u32, len: u32, addr: u64| {
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&ctrl.to_be_bytes());
        req[4..8].copy_from_slice(&len.to_be_bytes());
        req[8..16].copy_from_slice(&addr.to_be_bytes());
        mem.write_bytes(desc_gpa, &req).unwrap();
        fw.write(0x10, 8, desc_gpa.swap_bytes());
        let mut status = [0u8; 4];
        mem.read_bytes(desc_gpa, &mut status).unwrap();
        assert_eq!(u32::from_be_bytes(status), 0);
    };
    let sel_dir = (0x0019u32 << 16) | 0x08 | 0x02;
    dma_exec(sel_dir, 4, dir_gpa);
    let mut count_be = [0u8; 4];
    mem.read_bytes(dir_gpa, &mut count_be).unwrap();
    let count = u32::from_be_bytes(count_be) as usize;
    let dir_len = 4 + count * 64;
    dma_exec(sel_dir, dir_len as u32, dir_gpa);
    let mut raw_dir = vec![0u8; dir_len];
    mem.read_bytes(dir_gpa, &mut raw_dir).unwrap();
    let mut ramfb_sel = None;
    for i in 0..count {
        let entry = &raw_dir[4 + i * 64..4 + (i + 1) * 64];
        let sel = u16::from_be_bytes(entry[4..6].try_into().unwrap());
        let nul = entry[8..].iter().position(|&b| b == 0).unwrap();
        if &entry[8..8 + nul] == RAMFB_FW_CFG_FILE.as_bytes() {
            ramfb_sel = Some(sel);
            break;
        }
    }
    let ramfb_sel = ramfb_sel.expect("etc/ramfb registered in fw_cfg");

    let publish_and_verify = |width: u32, height: u32, fill: u8| {
        let stride = width * 4;
        let fb_gpa = 0x10_0000u64;
        let pixels = vec![fill; (stride * height) as usize];
        mem.write_bytes(fb_gpa, &pixels).unwrap();

        let cfg = RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width, height, stride };
        let cfg_gpa = 0x4000u64;
        mem.write_bytes(cfg_gpa, &cfg.encode()).unwrap();
        let ctrl = (u32::from(ramfb_sel) << 16) | 0x08 | 0x10;
        dma_exec(ctrl, RAMFB_CFG_SIZE as u32, cfg_gpa);

        sink.service();
        assert!(ramfb.capture_once(), "ramfb.capture_once must publish frame inside strict jail");

        let ring_pkt = viewer.receive().expect("recv Ring").expect("Ring packet");
        let Message::Ring(ring) = ring_pkt.message else {
            panic!("expected Ring, got {:?}", ring_pkt.message);
        };
        assert_eq!(ring.slots, 3);
        assert_eq!(ring_pkt.fds.len(), 3);
        let slot_files: Vec<File> = ring_pkt.fds.into_iter().map(File::from).collect();

        let frame_pkt = viewer.receive().expect("recv Frame").expect("Frame packet");
        let Message::Frame(frame) = frame_pkt.message else {
            panic!("expected Frame, got {:?}", frame_pkt.message);
        };
        assert_eq!(
            (frame.descriptor.width, frame.descriptor.height, frame.descriptor.stride),
            (width, height, stride)
        );
        let mut got = vec![0u8; pixels.len()];
        slot_files[frame.slot as usize].read_exact_at(&mut got, frame.descriptor.offset).unwrap();
        assert_eq!(got, pixels);
    };

    // Initial 32x16 frame + dynamic resize to 128x64 (forces second `memfd_create` + `mmap`).
    publish_and_verify(32, 16, 0x42);
    publish_and_verify(128, 64, 0x99);
}

pub(super) fn run_kosm_bus_deferred_enter_strict_child(real_dir: &Path) {
    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        return;
    }

    assert!(
        guesthouse_jail::only_thread().expect("only_thread before KosmBusPci"),
        "child must start single-threaded"
    );

    let run_dir = real_dir.join("run");
    fs::create_dir_all(&run_dir).expect("create run_dir");
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).expect("chmod run_dir");

    let net_sock = real_dir.join("helpers").join("net-sup.sock");
    let audio_sock = real_dir.join("helpers").join("audio-sup.sock");

    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::new());
    let bdf = PciBdf::new(0, 0x10, 1);

    let kosm_bus = Arc::new(
        KosmBusPci::create_deferred_with_helpers(
            KosmBusPciConfig {
                bdf,
                run_dir,
                service_mask: KOSM_BUS_HOST_SVC_INPUT
                    | KOSM_BUS_HOST_SVC_STREAM
                    | KOSM_BUS_HOST_SVC_NET
                    | KOSM_BUS_HOST_SVC_AUDIO,
                fs: None,
                net: Some(NetConfig { num_queues: 1, ..NetConfig::default() }),
                audio: Some(AudioConfig {
                    sample_rate: 48_000,
                    channels: 2,
                    initial_volume: 204,
                    initial_muted: false,
                    enable_capture: false,
                }),
                clock_offset: Some(Arc::new(|| 0x1234)),
            },
            Some(&net_sock),
            Some(&audio_sock),
            irq.clone(),
            stage2.clone(),
        )
        .expect("KosmBusPci::create_deferred_with_helpers"),
    );

    // Zero background threads may exist after deferred KosmBusPci creation.
    assert!(
        guesthouse_jail::only_thread().expect("only_thread after deferred KosmBusPci"),
        "KosmBusPci::create_deferred_with_helpers must spawn zero threads"
    );

    // Map BAR 0/BAR 4 and arm admin MSI-X vector 0 so `vm_state_change(true)` delivers a
    // verifiable MSI-X event inside `vmm_strict`.
    let bus = Arc::new(PciBus::new());
    bus.add_device(kosm_bus.clone()).expect("add KosmBusPci to PciBus");
    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    // 6 slices: input, vdec, stream, net, audio, admin.
    assert_eq!(stage2.mappings().len(), 6);

    let bar0_ipa = bus.mapped_bar_ipa(bdf, 0).expect("BAR 0 mapped");
    let rel = bar0_ipa - guesthouse_vmm::layout::PCIE_MMIO32_BASE;
    let tbl = rel + u64::from(KOSM_BUS_MSIX_TABLE_OFFSET);
    let msi_addr = 0xfee0_0000_u64;
    let msi_data = guesthouse_vmm::layout::MSI_INTID_BASE;
    mmio32.write(tbl, 8, msi_addr);
    mmio32.write(tbl + 8, 4, u64::from(msi_data));
    mmio32.write(tbl + 12, 4, 0); // unmask vector 0
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x40 + 2), 2, 1 << 15); // enable MSI-X

    // Enter strict Linux confinement (zero-grant Landlock + `vmm_strict` seccomp-BPF).
    let status = enter_strict(&[]).expect("enter_strict after deferred KosmBusPci");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();
    assert_eperm(&File::open("/etc/passwd").unwrap_err(), "kosm_bus_deferred open(/etc/passwd)");

    // Start all deferred Kosm-Bus workers inside `vmm_strict` (and verify idempotency).
    kosm_bus.start_workers().expect("KosmBusPci::start_workers inside vmm_strict");
    kosm_bus.start_workers().expect("second KosmBusPci::start_workers call must be idempotent");

    // Verify Audio mixer RPCs and VM pause/resume work cleanly inside `vmm_strict`.
    assert_eq!(kosm_bus.audio_mixer(None), Some((204, false)));
    assert_eq!(kosm_bus.audio_mixer(Some((128, true))), Some((128, true)));
    assert_eq!(kosm_bus.audio_mixer(None), Some((128, true)));
    assert_eq!(kosm_bus.audio_mixer(Some((255, false))), Some((255, false)));
    assert_eq!(kosm_bus.audio_mixer(None), Some((255, false)));

    let _ = irq.take_events();
    kosm_bus.vm_state_change(false);
    kosm_bus.vm_state_change(true);
    assert!(
        irq.take_events().contains(&IrqEvent::Msi { address: msi_addr, intid: msi_data }),
        "vm_state_change(true) must raise admin MSI-X vector 0 inside vmm_strict"
    );

    // Clean teardown inside `vmm_strict`.
    bus.reset_all();
    assert!(stage2.mappings().is_empty());
    drop(ecam);
    drop(mmio32);
    drop(bus);
    drop(kosm_bus);
}

pub(super) fn vmm_strict_permits_gpupv_map_fixed_and_scm_rights_while_denying_gpu_devices() {
    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        return;
    }

    assert!(
        guesthouse_jail::only_thread().expect("only_thread before GPU-PV setup"),
        "child must start single-threaded"
    );

    let page = host_page_size();
    let window_size = 4 * page;
    let dmabuf_size = 2 * page;

    // Pre-connect Unix stream pair and allocate two sealed memfds (window + mock DMA-BUF)
    // strictly BEFORE entering `enter_strict`.
    let (tx_sock, rx_sock) = UnixStream::pair().expect("UnixStream::pair before jail");
    let window_fd = create_guest_ram_fd(window_size).expect("create sealed window memfd");
    let dmabuf_fd = create_guest_ram_fd(dmabuf_size).expect("create sealed mock dmabuf memfd");

    // Map the window memfd and stamp distinct per-page bytes: [0x11, 0x22, 0x33, 0x44].
    // SAFETY: `window_fd` is a sealed memfd of `window_size` bytes; unmapped cleanly below.
    let window_base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            window_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            window_fd.as_raw_fd(),
            0,
        )
    };
    assert_ne!(window_base, libc::MAP_FAILED, "initial window mmap failed: {}", io::Error::last_os_error());
    let window_ptr = window_base.cast::<u8>();
    // SAFETY: `window_ptr` spans 4 valid mapped pages.
    unsafe {
        std::ptr::write_bytes(window_ptr, 0x11, page);
        std::ptr::write_bytes(window_ptr.add(page), 0x22, page);
        std::ptr::write_bytes(window_ptr.add(2 * page), 0x33, page);
        std::ptr::write_bytes(window_ptr.add(3 * page), 0x44, page);
    }

    // Stamp the mock DMA-BUF memfd with [0xA5, 0x5A].
    let dmabuf_p0 = vec![0xA5u8; page];
    let dmabuf_p1 = vec![0x5Au8; page];
    // SAFETY: `dmabuf_fd` is open for read/write and sized to `2 * page`.
    assert_eq!(
        unsafe { libc::pwrite(dmabuf_fd.as_raw_fd(), dmabuf_p0.as_ptr().cast(), page, 0) } as usize,
        page
    );
    // SAFETY: `dmabuf_fd` is open for read/write and sized to `2 * page`.
    assert_eq!(
        unsafe { libc::pwrite(dmabuf_fd.as_raw_fd(), dmabuf_p1.as_ptr().cast(), page, page as libc::off_t) }
            as usize,
        page
    );

    assert!(
        guesthouse_jail::only_thread().expect("only_thread immediately before enter_strict"),
        "must remain single-threaded before enter_strict"
    );
    let status = enter_strict(&[]).expect("enter_strict applied for GPU-PV probe");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // === POSITIVE PROBE 1: `sendmsg` + `recvmsg(MSG_CMSG_CLOEXEC)` SCM_RIGHTS over pre-connected socket ===
    #[repr(C, align(8))]
    struct CmsgBuf([u8; 64]);

    let tag = [0x47u8];
    let mut send_iov = libc::iovec { iov_base: (&raw const tag).cast_mut().cast(), iov_len: tag.len() };
    let mut send_cmsg_buf = CmsgBuf([0u8; 64]);
    // SAFETY: `CMSG_SPACE` is pure size arithmetic; buffer is 8-byte aligned and large enough.
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    assert!(space <= send_cmsg_buf.0.len());
    // SAFETY: zeroed `msghdr` populated with valid iovec and aligned control buffer.
    let mut send_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    send_hdr.msg_iov = &raw mut send_iov;
    send_hdr.msg_iovlen = 1;
    send_hdr.msg_control = send_cmsg_buf.0.as_mut_ptr().cast();
    send_hdr.msg_controllen = space as _;
    // SAFETY: `send_hdr.msg_control` is valid for `space` bytes; populate one `SCM_RIGHTS` FD.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const send_hdr);
        assert!(!cmsg.is_null());
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        let raw_fd: libc::c_int = dmabuf_fd.as_raw_fd();
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>(), raw_fd);
        let sent = libc::sendmsg(tx_sock.as_raw_fd(), &raw const send_hdr, 0);
        assert_eq!(
            sent,
            1,
            "sendmsg(SCM_RIGHTS) inside vmm_strict must succeed: {}",
            io::Error::last_os_error()
        );
    }

    let mut recv_tag = [0u8; 1];
    let mut recv_iov = libc::iovec { iov_base: recv_tag.as_mut_ptr().cast(), iov_len: recv_tag.len() };
    let mut recv_cmsg_buf = CmsgBuf([0u8; 64]);
    // SAFETY: zeroed `msghdr` populated with valid writable buffers.
    let mut recv_hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    recv_hdr.msg_iov = &raw mut recv_iov;
    recv_hdr.msg_iovlen = 1;
    recv_hdr.msg_control = recv_cmsg_buf.0.as_mut_ptr().cast();
    recv_hdr.msg_controllen = recv_cmsg_buf.0.len() as _;
    // SAFETY: `rx_sock` is connected and `recv_hdr` buffers are live.
    let recvd = unsafe { libc::recvmsg(rx_sock.as_raw_fd(), &raw mut recv_hdr, libc::MSG_CMSG_CLOEXEC) };
    assert_eq!(
        recvd,
        1,
        "recvmsg(MSG_CMSG_CLOEXEC) inside vmm_strict must succeed: {}",
        io::Error::last_os_error()
    );
    assert_eq!(recv_tag, tag);
    assert_eq!(recv_hdr.msg_flags & libc::MSG_CTRUNC, 0, "control message must not be truncated");
    // SAFETY: `recv_hdr` was populated by `recvmsg` above.
    let received_fd = unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const recv_hdr);
        assert!(!cmsg.is_null(), "expected SCM_RIGHTS cmsg");
        assert_eq!((*cmsg).cmsg_level, libc::SOL_SOCKET);
        assert_eq!((*cmsg).cmsg_type, libc::SCM_RIGHTS);
        let raw = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>());
        assert!(raw >= 3, "received SCM_RIGHTS fd {raw} must be >= 3");
        OwnedFd::from_raw_fd(raw)
    };
    // SAFETY: read-only F_GETFD on owned `received_fd`.
    let fd_flags = unsafe { libc::fcntl(received_fd.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "MSG_CMSG_CLOEXEC must set FD_CLOEXEC");

    // === POSITIVE PROBE 2: `MAP_SHARED | MAP_FIXED` DMA-BUF overlay + window restore ===
    // SAFETY: `overlay_ptr` is page-aligned inside `[window_ptr, window_ptr + window_size)`.
    let overlay_ptr = unsafe { window_ptr.add(page) };
    // SAFETY: `received_fd` is a valid sealed memfd of `dmabuf_size` bytes.
    let mapped = unsafe {
        libc::mmap(
            overlay_ptr.cast(),
            dmabuf_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED,
            received_fd.as_raw_fd(),
            0,
        )
    };
    assert_eq!(
        mapped,
        overlay_ptr.cast(),
        "MAP_SHARED | MAP_FIXED overlay inside vmm_strict must succeed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: all 4 pages of `window_ptr` remain mapped (pages 0,3 window; pages 1,2 mock DMA-BUF).
    unsafe {
        assert!(std::slice::from_raw_parts(window_ptr, page).iter().all(|&b| b == 0x11));
        assert!(std::slice::from_raw_parts(window_ptr.add(page), page).iter().all(|&b| b == 0xA5));
        assert!(std::slice::from_raw_parts(window_ptr.add(2 * page), page).iter().all(|&b| b == 0x5A));
        assert!(std::slice::from_raw_parts(window_ptr.add(3 * page), page).iter().all(|&b| b == 0x44));
        // Prove live MAP_SHARED visibility by writing through the overlay and reading from `dmabuf_fd`.
        std::ptr::write_volatile(window_ptr.add(page), 0x77);
    }
    let mut check_byte = [0u8; 1];
    // SAFETY: `dmabuf_fd` is readable at offset 0.
    assert_eq!(unsafe { libc::pread(dmabuf_fd.as_raw_fd(), check_byte.as_mut_ptr().cast(), 1, 0) }, 1);
    assert_eq!(check_byte[0], 0x77, "MAP_SHARED overlay writes must propagate to underlying FD");

    // Restore the original window memfd over pages 1..3 via `MAP_FIXED`.
    // SAFETY: `window_fd` has `window_size` bytes; offset `page` + `dmabuf_size` fits cleanly.
    let restored = unsafe {
        libc::mmap(
            overlay_ptr.cast(),
            dmabuf_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED,
            window_fd.as_raw_fd(),
            page as libc::off_t,
        )
    };
    assert_eq!(
        restored,
        overlay_ptr.cast(),
        "MAP_SHARED | MAP_FIXED window restore inside vmm_strict must succeed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: all 4 pages are backed by `window_fd` again with their original contents intact.
    unsafe {
        assert!(std::slice::from_raw_parts(window_ptr, page).iter().all(|&b| b == 0x11));
        assert!(std::slice::from_raw_parts(window_ptr.add(page), page).iter().all(|&b| b == 0x22));
        assert!(std::slice::from_raw_parts(window_ptr.add(2 * page), page).iter().all(|&b| b == 0x33));
        assert!(std::slice::from_raw_parts(window_ptr.add(3 * page), page).iter().all(|&b| b == 0x44));
    }

    // === NEGATIVE PROBE 1: W^X `MAP_SHARED | MAP_FIXED` with `PROT_EXEC` MUST return EPERM ===
    // SAFETY: seccomp rejects `PROT_EXEC` before kernel touches the existing VMA.
    let exec_map = unsafe {
        libc::mmap(
            overlay_ptr.cast(),
            page,
            libc::PROT_READ | libc::PROT_EXEC,
            libc::MAP_SHARED | libc::MAP_FIXED,
            received_fd.as_raw_fd(),
            0,
        )
    };
    assert_eq!(exec_map, libc::MAP_FAILED, "MAP_FIXED with PROT_EXEC must be rejected");
    assert_eperm(&io::Error::last_os_error(), "mmap(PROT_READ|PROT_EXEC, MAP_SHARED|MAP_FIXED)");
    // Existing mapping must remain untouched after seccomp EPERM.
    // SAFETY: `overlay_ptr` is still mapped to page 1 of `window_fd`.
    assert!(unsafe { std::slice::from_raw_parts(overlay_ptr, page).iter().all(|&b| b == 0x22) });

    // === NEGATIVE PROBE 2: GPU devices, /etc/passwd, new sockets, and GPU ioctls ALL denied ===
    for path in [c"/dev/nvidia0", c"/dev/nvidiactl", c"/dev/dri/renderD128", c"/etc/passwd"] {
        // SAFETY: NUL-terminated static CStr; seccomp intercepts `openat` before VFS.
        let fd = unsafe { libc::openat(libc::AT_FDCWD, path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert_eq!(fd, -1, "openat({path:?}) must be denied inside vmm_strict");
        let err = io::Error::last_os_error();
        assert_denied(&err, &format!("openat({path:?})"));
        assert_eperm(&err, &format!("openat({path:?})"));
    }

    for (label, domain) in [("AF_UNIX", libc::AF_UNIX), ("AF_INET", libc::AF_INET)] {
        // SAFETY: scalar socket args; seccomp rejects with EPERM.
        let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
        assert_eq!(fd, -1, "socket({label}, SOCK_STREAM, 0) must be denied");
        assert_eperm(&io::Error::last_os_error(), &format!("socket({label}, SOCK_STREAM, 0)"));
    }

    let mut scratch = [0u8; 64];
    for (name, cmd) in [("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION), ("NVIDIA_RM_IOCTL", NVIDIA_RM_IOCTL)] {
        // SAFETY: `received_fd` is valid and `scratch` is writable; seccomp blocks with EPERM.
        let rc = unsafe { libc::ioctl(received_fd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "ioctl({name}) must be denied");
        assert_eperm(&io::Error::last_os_error(), &format!("ioctl({name})"));
    }

    // Contrast check: KVM Hyper-V ioctls (`KVM_HYPERV_EVENTFD`, `KVM_SET_GSI_ROUTING`,
    // `KVM_IRQFD`) pass seccomp and reach the kernel (returning ENOTTY, not EPERM, on a memfd).
    for (name, cmd) in [
        ("KVM_HYPERV_EVENTFD", KVM_HYPERV_EVENTFD),
        ("KVM_SET_GSI_ROUTING", KVM_SET_GSI_ROUTING),
        ("KVM_IRQFD", KVM_IRQFD),
    ] {
        // SAFETY: `received_fd` is a memfd and `scratch` is valid; kernel returns ENOTTY.
        let rc = unsafe { libc::ioctl(received_fd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTTY),
            "{name} ({cmd:#x}) must pass vmm_strict seccomp and receive ENOTTY from kernel"
        );
    }

    // FD-only `fstatfs` succeeds inside `vmm_strict` (required for `DMA_BUF_MAGIC` checks),
    // while path-taking `statfs("/")` is rejected with EPERM.
    // SAFETY: `sfs` is a plain C struct populated by `fstatfs`/`statfs`.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::fstatfs(received_fd.as_raw_fd(), &raw mut sfs) },
        0,
        "fstatfs on received FD must succeed inside vmm_strict: {}",
        io::Error::last_os_error()
    );
    assert_eq!(
        unsafe { libc::statfs(c"/".as_ptr(), &raw mut sfs) },
        -1,
        "path-taking statfs(\"/\") must be denied inside vmm_strict"
    );
    assert_eperm(&io::Error::last_os_error(), "statfs(\"/\")");

    // SAFETY: `window_base` was returned by `mmap` with length `window_size`.
    assert_eq!(unsafe { libc::munmap(window_base, window_size) }, 0);
}

pub(super) fn vmm_strict_vmbus_deferred_start_workers() {
    struct MockVmClock;
    impl VmClock for MockVmClock {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            Ok(0)
        }
        fn resume_clock(&self, _paused_at: u64) -> Result<(), VmmError> {
            Ok(())
        }
        fn clock_offset(&self) -> u64 {
            0
        }
    }

    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        return;
    }

    assert!(
        guesthouse_jail::only_thread().expect("only_thread before VmbusBridge"),
        "child must start single-threaded"
    );

    let page = host_page_size();
    let mem = Arc::new(GuestMemory::new_shm(0, 4 * page).expect("GuestMemory::new_shm"));
    let vmbus = VmbusBridge::new(
        Arc::clone(&mem),
        Arc::new(NoopSynicBackend),
        VMBUS_DEFAULT_IRQ,
        GPUPV_VMBUS_WINDOW_BASE,
        GPUPV_VMBUS_WINDOW_SIZE,
    )
    .expect("VmbusBridge::new");
    let timesync = HvTimeSync::new(Arc::new(MockVmClock), Arc::new(|| false));
    vmbus.register_device(Arc::clone(&timesync) as Arc<dyn VmbusDevice>).expect("register hv-timesync");

    let window_fd = create_guest_ram_fd(4 * page).expect("create window memfd");
    let arena_start = GPUPV_VMBUS_WINDOW_BASE + (4 * page) as u64;
    let window = GpupvIomemWindow::with_arena_bounds(
        window_fd,
        GPUPV_VMBUS_WINDOW_BASE,
        4 * page,
        arena_start..(arena_start + (4 * page) as u64),
        Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48)) as Arc<dyn Stage2Mapper>,
    )
    .expect("GpupvIomemWindow::with_arena_bounds");

    let (global_vmm, _global_host) = UnixStream::pair().expect("global socket pair");
    let (vgpu_vmm, _vgpu_host) = UnixStream::pair().expect("vgpu socket pair");
    let gpupv_global = GpupvChannelDevice::from_stream_deferred(
        global_vmm,
        GpupvChannelConfig::global(PathBuf::from("/unused/global.sock")),
        Some(Arc::clone(&window)),
    )
    .expect("gpupv-global deferred");
    let gpupv_vgpu = GpupvChannelDevice::from_stream_deferred(
        vgpu_vmm,
        GpupvChannelConfig::vgpu(PathBuf::from("/unused/vgpu.sock")),
        Some(Arc::clone(&window)),
    )
    .expect("gpupv-vgpu deferred");
    vmbus.register_device(Arc::clone(&gpupv_global) as Arc<dyn VmbusDevice>).expect("register gpupv-global");
    vmbus.register_device(Arc::clone(&gpupv_vgpu) as Arc<dyn VmbusDevice>).expect("register gpupv-vgpu");

    // Zero threads may exist after creating VMBus, HvTimeSync, GpupvIomemWindow, and GPU-PV channels!
    assert!(
        guesthouse_jail::only_thread().expect("only_thread after VMBus + HvTimeSync + GPU-PV setup"),
        "VmbusBridge::new + HvTimeSync::new + GpupvChannelDevice deferred setup must spawn 0 threads"
    );

    let status = enter_strict(&[]).expect("enter_strict after deferred VMBus setup");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // Confinement is live: GPU devices and filesystem paths are denied with EPERM.
    assert_eperm(&File::open("/etc/passwd").unwrap_err(), "vmbus_deferred open(/etc/passwd)");
    assert_eperm(&File::open("/dev/nvidia0").unwrap_err(), "vmbus_deferred open(/dev/nvidia0)");

    // Dynamic eventfd2 (used when VMBus opens channels post-jail) works inside `vmm_strict`.
    // SAFETY: scalar flags for `eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)`.
    let raw_efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(raw_efd >= 0, "eventfd2 inside vmm_strict must succeed: {}", io::Error::last_os_error());
    // SAFETY: `raw_efd` was just created by `eventfd`.
    drop(unsafe { OwnedFd::from_raw_fd(raw_efd) });

    // Start all deferred VMBus / HvTimeSync / GPU-PV workers inside live `vmm_strict`.
    vmbus.start_workers().expect("VmbusBridge::start_workers inside vmm_strict");
    timesync.start_worker().expect("HvTimeSync::start_worker inside vmm_strict");
    gpupv_global.start_worker().expect("gpupv-global start_worker inside vmm_strict");
    gpupv_vgpu.start_worker().expect("gpupv-vgpu start_worker inside vmm_strict");

    // Clean teardown inside live `vmm_strict` (VMBus first so GPU-PV channels can flush CLOSE).
    vmbus.shutdown();
    timesync.shutdown();
    gpupv_global.shutdown();
    gpupv_vgpu.shutdown();
    window.unmap_all();
}

pub(super) fn vmm_strict_gpu_worker_deferred_start_workers() {
    let support = guesthouse_jail::Support::probe();
    if support.landlock_abi < 4 || !support.seccomp {
        return;
    }

    assert!(
        guesthouse_jail::only_thread().expect("only_thread before GPU proxy setup"),
        "child must start single-threaded"
    );

    let page = host_page_size();
    let mem = Arc::new(GuestMemory::new_shm(0, 4 * page).expect("GuestMemory::new_shm"));
    let irq = Arc::new(FakeIrqSink::new());
    let stage2 = Arc::new(FakeStage2Mapper::with_ipa_limit(1u64 << 48));
    let probe_memfd = create_guest_ram_fd(page).expect("create probe memfd");

    let (nvfwd_vmm, mut nvfwd_host) = UnixStream::pair().expect("nvfwd socket pair");
    let (virgl_vmm, mut virgl_host) = UnixStream::pair().expect("virgl socket pair");

    // Pre-queue READY and RESET_DONE frames on the peer ends so the child process remains
    // strictly single-threaded (`only_thread() == Ok(true)`) before `enter_strict`.
    {
        use guesthouse_gpu_worker_proto::WorkerFrameHeader;
        use guesthouse_gpu_worker_proto::nvfwd::{
            NVFWD_DEFAULT_WIN_SIZE, NVFWD_FEATURE_WAKE, NvfwdReady, PROXY_OP_READY, PROXY_OP_RESET_DONE,
        };
        use guesthouse_gpu_worker_proto::virgl::{
            VIRGL_OP_READY, VIRGL_OP_RESET_DONE, VIRTIO_GPU_DEFAULT_HEIGHT, VIRTIO_GPU_DEFAULT_WIDTH,
            VIRTIO_GPU_F_EDID, VIRTIO_GPU_F_RESOURCE_BLOB, VirglReady,
        };

        let nvfwd_ready =
            NvfwdReady { features: NVFWD_FEATURE_WAKE, win_size: NVFWD_DEFAULT_WIN_SIZE }.encode();
        nvfwd_host
            .write_all(&WorkerFrameHeader::new(PROXY_OP_READY, 0, nvfwd_ready.len() as u32).to_bytes())
            .unwrap();
        nvfwd_host.write_all(&nvfwd_ready).unwrap();
        nvfwd_host.write_all(&WorkerFrameHeader::new(PROXY_OP_RESET_DONE, 0, 0).to_bytes()).unwrap();

        let virgl_ready = VirglReady {
            features: VIRTIO_GPU_F_EDID | VIRTIO_GPU_F_RESOURCE_BLOB,
            num_scanouts: 1,
            num_capsets: 0,
            width: VIRTIO_GPU_DEFAULT_WIDTH,
            height: VIRTIO_GPU_DEFAULT_HEIGHT,
        }
        .encode();
        virgl_host
            .write_all(&WorkerFrameHeader::new(VIRGL_OP_READY, 0, virgl_ready.len() as u32).to_bytes())
            .unwrap();
        virgl_host.write_all(&virgl_ready).unwrap();
        virgl_host.write_all(&WorkerFrameHeader::new(VIRGL_OP_RESET_DONE, 0, 0).to_bytes()).unwrap();
    }

    let nvfwd_bdf = PciBdf::new(0, 6, 0);
    let gpu_bdf = PciBdf::new(0, 7, 0);

    let nvfwd = NvfwdProxyPci::from_stream_deferred(
        nvfwd_vmm,
        NvfwdProxyConfig::new(nvfwd_bdf, PathBuf::from("/unused/nvfwd.sock")),
        Arc::clone(&mem),
        irq.clone(),
        stage2.clone(),
    )
    .expect("NvfwdProxyPci::from_stream_deferred");

    let gpu = VirtioGpuDevice::from_stream_deferred(
        virgl_vmm,
        VirtioGpuConfig::new(PathBuf::from("/unused/virgl.sock")),
        Arc::clone(&mem),
        stage2.clone(),
    )
    .expect("VirtioGpuDevice::from_stream_deferred");

    let bus = Arc::new(PciBus::new_with_windows(0x8000_0000, 0x4000_0000, 256u64 << 30, 512u64 << 30));
    bus.add_device(nvfwd.clone()).expect("attach NvfwdProxyPci to PciBus");
    bus.add_device(Arc::new(VirtioPciDevice::new(gpu_bdf, gpu.clone(), Arc::clone(&mem), irq.clone())))
        .expect("attach VirtioGpuDevice to PciBus");

    // Zero background threads may exist after deferred GPU proxy setup!
    assert!(
        guesthouse_jail::only_thread().expect("only_thread after deferred GPU proxy setup"),
        "NvfwdProxyPci::from_stream_deferred + VirtioGpuDevice::from_stream_deferred must spawn 0 threads"
    );

    let status = enter_strict(&[]).expect("enter_strict after deferred GPU proxy setup");
    assert_eq!(status, SandboxStatus::Applied { unlink_rules: 0 });
    assert_confined_thread_flags();
    assert_vmm_non_dumpable();

    // Start deferred GPU proxy workers cleanly inside live `vmm_strict`.
    nvfwd.start_worker().expect("NvfwdProxyPci::start_worker inside vmm_strict");
    gpu.start_worker().expect("VirtioGpuDevice::start_worker inside vmm_strict");

    // Verify both devices remain visible on ECAM inside `vmm_strict`.
    let ecam = bus.ecam_device();
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(nvfwd_bdf, 0x00), 4), 0x11EA_1234);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(gpu_bdf, 0x00), 4), 0x1050_1af4);

    // GPU device opens and GPU ioctls MUST still fail with EPERM inside `guesthouse-vmm`!
    for gpu_path in ["/dev/nvidia0", "/dev/dri/renderD128"] {
        let err =
            File::open(gpu_path).expect_err(&format!("vmm_strict must continue denying open({gpu_path})"));
        assert_eperm(&err, &format!("vmm_strict open({gpu_path})"));
    }
    let mut scratch = [0u8; 64];
    for (name, cmd) in [
        ("DRM_IOCTL_VERSION", DRM_IOCTL_VERSION),
        ("NVIDIA_RM_IOCTL", NVIDIA_RM_IOCTL),
        ("UVM_INITIALIZE", UVM_INITIALIZE_IOCTL),
    ] {
        // SAFETY: `probe_memfd` is open; seccomp blocks GPU ioctls with EPERM.
        let rc = unsafe { libc::ioctl(probe_memfd.as_raw_fd(), cmd as libc::Ioctl, scratch.as_mut_ptr()) };
        assert_eq!(rc, -1, "vmm_strict must continue denying {name}");
        assert_eperm(&io::Error::last_os_error(), &format!("vmm_strict ioctl({name})"));
    }
    assert_wx_denied_and_rw_allowed("vmm_strict_gpu_worker_deferred");

    // Clean teardown inside `vmm_strict`.
    bus.reset_all();
    nvfwd.shutdown();
    gpu.shutdown();
}
