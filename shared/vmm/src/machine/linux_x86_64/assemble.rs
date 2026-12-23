// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine, put together from its devices.

use super::*;

pub(crate) fn build_x86_acpi_config(
    cfg: &MachineConfig,
    mem: &GuestMemory,
    smm_enabled: bool,
) -> Result<X86AcpiConfig, String> {
    let low_ram = mem.low_size() as u64;
    let high_ram = mem.high_size() as u64;
    let high_ram_end = X86_HIGH_RAM_BASE.saturating_add(high_ram);
    let layout = resolve_q35_high_mmio_layout(cfg, high_ram_end)?;
    let vmbus = layout.vmbus.map(|(mmio_base, mmio_size)| X86VmbusAcpiConfig {
        irq: VMBUS_DEFAULT_IRQ,
        mmio_base,
        mmio_size,
    });
    Ok(X86AcpiConfig {
        num_cpus: cfg.cpus,
        low_ram_size: low_ram,
        high_ram_size: high_ram,
        tpm_enabled: cfg.tpm_enabled(),
        smm_enabled,
        pci_mmio64_base: layout.pci_mmio64_base,
        pci_mmio64_size: layout.pci_mmio64_size,
        vmbus,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_q35_platform(
    cfg: &MachineConfig,
    mem: Arc<GuestMemory>,
    irq: Arc<dyn IrqChip>,
    stage2: Arc<dyn Stage2Mapper>,
    ioevent: Arc<dyn IoeventRegistry>,
    clock_offset: Arc<dyn Fn() -> u64 + Send + Sync>,
    on_poweroff: Arc<dyn Fn() + Send + Sync>,
    on_reset: Arc<dyn Fn() + Send + Sync>,
    ramfb_sink: Option<Arc<dyn RamFbFrameSink>>,
    ovmf_vars: Option<(u64, u64, Arc<X86PFlash>)>,
    with_userspace_pit: bool,
    smm_enabled: bool,
    smm_mem_ctrl: Arc<dyn SmmMemoryController>,
    smi_injector: Arc<dyn SmiInjector>,
    hyperv_deps: Q35HypervPlatformDeps,
) -> Result<AssembledQ35Platform, String> {
    if cfg.ipa_bits.is_some() {
        return Err(crate::machine::IPA_BITS_ON_KVM.to_string());
    }
    if cfg.kosm_bus.is_some() && cfg.pvg_slot == 31 {
        return Err("--pvg-slot 31 (0x1f) is reserved for Q35 ICH9 LPC bridge".to_string());
    }
    if smm_enabled && (cfg.nvfwd_sock.is_some() || cfg.virgl_sock.is_some()) {
        return Err(
            "SMM cannot be enabled with out-of-process GPU workers (--nvfwd-sock / --virgl-sock) because they map the shared guest RAM memfd directly without dynamic SMRAM revocation"
                .to_string(),
        );
    }

    let slot_plan = PciSlotPlan::from_config_with_reserved(cfg, Q35_RESERVED_PCI_SLOTS)?;
    let low_ram = mem.low_size() as u64;
    let high_ram = mem.high_size() as u64;
    let high_ram_end = X86_HIGH_RAM_BASE.saturating_add(high_ram);
    let mut high_mmio = resolve_q35_high_mmio_layout(cfg, high_ram_end)?;
    if cfg.kernel.is_none() {
        high_mmio.fit_ovmf_mmio64(high_ram_end, hyperv_deps.ovmf_gpa_limit)?;
    }
    let acpi_cfg = X86AcpiConfig {
        num_cpus: cfg.cpus,
        low_ram_size: low_ram,
        high_ram_size: high_ram,
        tpm_enabled: cfg.tpm_enabled(),
        smm_enabled,
        pci_mmio64_base: high_mmio.pci_mmio64_base,
        pci_mmio64_size: high_mmio.pci_mmio64_size,
        vmbus: high_mmio.vmbus.map(|(mmio_base, mmio_size)| X86VmbusAcpiConfig {
            irq: VMBUS_DEFAULT_IRQ,
            mmio_base,
            mmio_size,
        }),
    };
    let (mmio64_base, mmio64_size) = (acpi_cfg.pci_mmio64_base, acpi_cfg.pci_mmio64_size);
    if cfg.nvfwd_sock.is_some() {
        let required_mmio64 = (128u64 << 30).max(cfg.nvfwd_win_bytes());
        if mmio64_size < required_mmio64 {
            return Err(format!(
                "Q35 PCI MMIO64 window ({} GiB) is too small for --nvfwd-sock (need at least {} GiB)",
                mmio64_size >> 30,
                required_mmio64 >> 30
            ));
        }
    }
    if cfg.virgl_sock.is_some() && mmio64_size < cfg.virgl_hostmem_bytes() {
        return Err(format!(
            "Q35 PCI MMIO64 window ({} MiB) is too small for --virgl-hostmem-mb {}",
            mmio64_size >> 20,
            cfg.virgl_hostmem_mb
        ));
    }
    let gpupv_arena_bounds = high_mmio.gpupv_arena.clone();
    let smm = smm_enabled.then(|| Arc::new(SmmCoordinator::new(smm_mem_ctrl, smi_injector, low_ram)));

    // 1. PCIe Root Complex with Q35 MMIO32 / MMIO64 apertures.
    let pci_bus = Arc::new(PciBus::new_with_windows(
        X86_PCIE_MMIO32_BASE,
        X86_PCIE_MMIO32_SIZE,
        mmio64_base,
        mmio64_size,
    ));
    // 00:00.0 Q35 MCH host bridge & 00:1f.0 ICH9 LPC bridge.
    if let Some(ref smm) = smm {
        pci_bus.add_device(Arc::new(Q35HostBridge::new_with_smm(Arc::clone(smm))))?;
        pci_bus.add_device(Arc::new(Ich9LpcBridge::new_with_smm(Arc::clone(smm))))?;
    } else {
        pci_bus.add_device(Arc::new(Q35HostBridge::new()))?;
        pci_bus.add_device(Arc::new(Ich9LpcBridge::new()))?;
    }

    let pci_irqs = Arc::new(Q35PciIrqs::new(Arc::clone(&irq)));

    // 2. Storage controllers (NVMe 1.4 or VirtIO-Blk backed by io_uring / CoW / raw).
    let mut nvme_primary: Option<Arc<NvmePci>> = None;
    let mut nvme_extras: Vec<Arc<NvmePci>> = Vec::new();
    let mut blk_devices: Vec<Arc<VirtioBlkDevice>> = Vec::new();
    let mut sata_disks: Vec<Arc<AhciPci>> = Vec::new();
    for (idx, disk) in cfg.disks.iter().enumerate() {
        let controller = disk.effective_controller(cfg.disk_controller);
        let (bdf, serial) = if idx == 0 {
            (
                slot_plan.primary_disk_bdf.expect("primary_disk_bdf present"),
                disk.serial.clone().unwrap_or_else(|| cfg.disk_serial.clone()),
            )
        } else {
            (slot_plan.extra_disk_bdfs[idx - 1], disk.serial.clone().unwrap_or_else(|| format!("extra{idx}")))
        };
        let backend = open_machine_disk(cfg, disk, serial.clone())?;
        match controller {
            DiskController::Nvme => {
                let intx_intid = GSI_PCIE_INTA + (u32::from(bdf.dev) % 4);
                let nvme = Arc::new(NvmePci::new(
                    NvmePciConfig { bdf, serial, max_io_queues: cfg.disk_queues, intx_intid },
                    backend,
                    Arc::clone(&mem),
                    pci_irqs.for_device(bdf),
                ));
                pci_bus.add_device(nvme.clone())?;
                if idx == 0 {
                    nvme_primary = Some(nvme);
                } else {
                    nvme_extras.push(nvme);
                }
            }
            DiskController::Virtio => {
                let blk = Arc::new(VirtioBlkDevice::new(backend, cfg.disk_queues));
                pci_bus.add_device(Arc::new(VirtioPciDevice::new(
                    bdf,
                    blk.clone(),
                    Arc::clone(&mem),
                    pci_irqs.for_device(bdf),
                )))?;
                blk_devices.push(blk);
            }
            DiskController::Sata => {
                let intx_intid = GSI_PCIE_INTA + (u32::from(bdf.dev) % 4);
                let disk =
                    AhciPci::with_disk(bdf, intx_intid, backend, Arc::clone(&mem), pci_irqs.for_device(bdf));
                let disk = Arc::new(disk.map_err(|e| format!("create SATA disk {idx}: {e}"))?);
                pci_bus.add_device(disk.clone())?;
                sata_disks.push(disk);
            }
        }
    }

    // 3. Optional built-in ram-swap (pv-hswap).
    if let Some(swap_bdf) = slot_plan.ram_swap_bdf {
        let swap_bytes =
            cfg.ram_swap_mb.checked_mul(1024 * 1024).ok_or_else(|| "--ram-swap-mb overflow".to_string())?;
        let swap_backend = Arc::new(
            RamSwapBackend::new(swap_bytes)
                .map_err(|e| format!("create ram-swap ({} MiB): {e}", cfg.ram_swap_mb))?,
        );
        let swap_queues = (cfg.cpus.clamp(1, 4)) as u16;
        let swap_blk = Arc::new(VirtioBlkDevice::new(swap_backend, swap_queues));
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            swap_bdf,
            swap_blk,
            Arc::clone(&mem),
            pci_irqs.for_device(swap_bdf),
        )))?;
    }

    // 4. VirtIO RNG & optional VirtIO Balloon.
    let rng_dev = Arc::new(VirtioRngDevice::new());
    pci_bus.add_device(Arc::new(VirtioPciDevice::new(
        slot_plan.rng_bdf,
        rng_dev,
        Arc::clone(&mem),
        pci_irqs.for_device(slot_plan.rng_bdf),
    )))?;

    if let Some(balloon_bdf) = slot_plan.balloon_bdf {
        let balloon_dev = Arc::new(VirtioBalloonDevice::new());
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            balloon_bdf,
            balloon_dev,
            Arc::clone(&mem),
            pci_irqs.for_device(balloon_bdf),
        )))?;
    }

    // 5. Optional xHCI 1.1 or AHCI 1.3.1 removable CD-ROM controller.
    let xhci = if let Some(xhci_bdf) = slot_plan.xhci_bdf {
        let intx_intid = GSI_PCIE_INTA + (u32::from(xhci_bdf.dev) % 4);
        let ctrl = Arc::new(
            XhciPci::new(
                XhciConfig {
                    bdf: xhci_bdf,
                    intx_intid,
                    cdrom: cfg.cdrom.clone(),
                    answer_disc: cfg.answer_disc.clone(),
                    usb_stick: cfg.usb_stick.clone(),
                    relative_mouse: true,
                },
                Arc::clone(&mem),
                pci_irqs.for_device(xhci_bdf),
            )
            .map_err(|e| format!("create xHCI controller: {e}"))?,
        );
        pci_bus.add_device(ctrl.clone())?;
        Some(ctrl)
    } else {
        None
    };

    let ahci = if let Some(ahci_bdf) = slot_plan.ahci_bdf {
        let mut ports = vec![cfg.cdrom.clone()];
        if cfg.answer_disc.is_some() {
            ports.push(cfg.answer_disc.clone());
        }
        let intx_intid = GSI_PCIE_INTA + (u32::from(ahci_bdf.dev) % 4);
        let ctrl = Arc::new(
            AhciPci::new(
                AhciConfig { bdf: ahci_bdf, intx_intid, ports },
                Arc::clone(&mem),
                pci_irqs.for_device(ahci_bdf),
            )
            .map_err(|e| format!("create AHCI CD-ROM controller: {e}"))?,
        );
        pci_bus.add_device(ctrl.clone())?;
        Some(ctrl)
    } else {
        None
    };

    let sound = match (slot_plan.sound_bdf, &cfg.sound_sock) {
        (Some(bdf), Some(path)) => {
            let link = SoundLink::connect(path).map_err(|e| format!("connect --sound-sock: {e}"))?;
            let intx_intid = GSI_PCIE_INTA + (u32::from(bdf.dev) % 4);
            let card = HdaConfig { bdf, intx_intid, has_microphone: cfg.sound_microphone };
            let card = HdaPci::new(&card, Arc::clone(&mem), pci_irqs.for_device(bdf), Arc::new(link));
            // Its thread waits for the jail: see `start_gpu_workers`.
            let card = Arc::new(card);
            pci_bus.add_device(card.clone())?;
            Some(card)
        }
        _ => None,
    };

    // 6. Optional Kosm-Bus PCIe hub (`00:<pvg_slot>.1`) with KVM `ioeventfd` doorbell binding.
    let kosm_svc_mask = match cfg.kosm_bus.as_deref() {
        Some(spec) => parse_kosm_bus_services(spec)?,
        None => 0,
    };
    let kosm_bus = if cfg.kosm_bus.is_some() {
        pci_bus.add_device(Arc::new(PciDummyFunc0::new(0, slot_plan.pvg_slot)))?;
        let fs_cfg = if (kosm_svc_mask & KOSM_BUS_HOST_SVC_FS) != 0 {
            let share_path = match (&cfg.fs_path, &cfg.fs_supervisor_sock) {
                (Some(p), _) => p.clone(),
                (None, Some(_)) => PathBuf::new(),
                (None, None) => {
                    return Err(
                        "--kosm-bus includes 'fs' which requires --fs-path <path> or --fs-supervisor-sock <path>"
                            .to_string(),
                    );
                }
            };
            Some(FsConfig {
                share_path,
                fsd_bin: cfg.fs_bin.clone(),
                tag: cfg.fs_tag.clone(),
                cache_ms: cfg.fs_cache_ms,
                writable: cfg.fs_writable,
                project: cfg.fs_project,
                noflush: cfg.fs_noflush,
                quarantine: cfg.fs_quarantine,
                fs_supervisor_socket: cfg.fs_supervisor_sock.clone(),
            })
        } else {
            None
        };
        let net_cfg = if (kosm_svc_mask & KOSM_BUS_HOST_SVC_NET) != 0 {
            Some(NetConfig {
                mac: cfg.mac,
                num_queues: cfg.net_queues.clamp(1, 4),
                mtu: u32::from(cfg.mtu),
                host_loopback: cfg.net_host_loopback,
                host_fwds: cfg.hostfwds.clone(),
                guest_fwds: cfg.net_guestfwds.clone(),
            })
        } else {
            None
        };
        let audio_cfg = if (kosm_svc_mask & KOSM_BUS_HOST_SVC_AUDIO) != 0 {
            Some(AudioConfig {
                sample_rate: cfg.audio_rate,
                channels: cfg.audio_channels,
                initial_volume: cfg.audio_volume,
                initial_muted: cfg.audio_muted,
                enable_capture: cfg.audio_capture,
            })
        } else {
            None
        };
        let kb = Arc::new(
            KosmBusPci::create_deferred_with_helpers(
                KosmBusPciConfig {
                    bdf: PciBdf::new(0, slot_plan.pvg_slot, 1),
                    run_dir: cfg.run_dir.clone(),
                    service_mask: kosm_svc_mask,
                    fs: fs_cfg,
                    net: net_cfg,
                    audio: audio_cfg,
                    clock_offset: Some(Arc::clone(&clock_offset)),
                },
                cfg.net_helper_sock.as_deref(),
                cfg.audio_helper_sock.as_deref(),
                Arc::clone(&irq),
                Arc::clone(&stage2),
            )
            .map_err(|e| format!("create kosm-bus-pci: {e}"))?
            .with_ioevent(Arc::clone(&ioevent)),
        );
        pci_bus.add_device(kb.clone())?;
        Some(kb)
    } else {
        None
    };

    // 6a. Network cards beside that hub.
    let net_cards = net_cards::add_virtio(cfg, &slot_plan, &pci_bus, &mem, |bdf| pci_irqs.for_device(bdf))?;
    let link_irq = |_| Arc::clone(&irq);
    let link_bus =
        net_cards::add_kosm_link(cfg, &slot_plan, &pci_bus, clock_offset, link_irq, &stage2, &ioevent)?;

    // 6b. Optional Hyper-V VMBus bridge, `HvTimeSync`, GPU-PV IOMEM window, GPU-PV VMBus channels,
    //     and `gpupv-render` synthetic PCIe device — ALL deferred with zero worker threads pre-jail!
    let mut vmbus: Option<Arc<VmbusBridge>> = None;
    let mut timesync: Option<Arc<HvTimeSync>> = None;
    let mut gpupv_window: Option<Arc<GpupvIomemWindow>> = None;
    let mut gpupv_global: Option<Arc<GpupvChannelDevice>> = None;
    let mut gpupv_vgpu: Option<Arc<GpupvChannelDevice>> = None;
    let mut gpupv_render: Option<Arc<GpupvRenderPci>> = None;

    if let Some(ref vmbus_acpi) = acpi_cfg.vmbus {
        let synic: Arc<dyn SynicBackend> = hyperv_deps.synic.unwrap_or_else(|| Arc::new(NoopSynicBackend));
        let bridge = VmbusBridge::new(
            Arc::clone(&mem),
            synic,
            vmbus_acpi.irq,
            vmbus_acpi.mmio_base,
            vmbus_acpi.mmio_size,
        )
        .map_err(|e| format!("create VmbusBridge: {e}"))?;

        let ts = HvTimeSync::new(Arc::clone(&hyperv_deps.vm_clock), Arc::clone(&hyperv_deps.is_paused));
        bridge
            .register_device(Arc::clone(&ts) as Arc<dyn VmbusDevice>)
            .map_err(|e| format!("register hv-timesync on VMBus: {e}"))?;

        if let (Some(global_sock), Some(vgpu_sock)) =
            (cfg.gpupv_global_sock.as_ref(), cfg.gpupv_vgpu_sock.as_ref())
        {
            let window = match hyperv_deps.gpupv_iomem_fd {
                Some(window_fd) => {
                    let window_size = usize::try_from(vmbus_acpi.mmio_size)
                        .map_err(|_| "VMBus MMIO window size overflows usize".to_string())?;
                    let arena_bounds = gpupv_arena_bounds
                        .clone()
                        .ok_or_else(|| "GPU-PV arena bounds unavailable".to_string())?;
                    Some(
                        GpupvIomemWindow::with_arena_bounds(
                            window_fd,
                            vmbus_acpi.mmio_base,
                            window_size,
                            arena_bounds,
                            Arc::clone(&stage2),
                        )
                        .map_err(|e| format!("init GPU-PV IOMEM window: {e}"))?,
                    )
                }
                None => None,
            };

            let vgpu_guid = match cfg.gpupv_vgpu_guid.as_deref() {
                Some(raw) => {
                    VmbusGuid::parse(raw).map_err(|e| format!("invalid --gpupv-vgpu-guid '{raw}': {e}"))?
                }
                None => GPUPV_VGPU_INSTANCE_GUID,
            };

            let global_cfg = GpupvChannelConfig::global(global_sock.clone());
            let mut vgpu_cfg = GpupvChannelConfig::vgpu(vgpu_sock.clone());
            vgpu_cfg.instance_guid = vgpu_guid;

            let global_dev = GpupvChannelDevice::connect_deferred(global_cfg, window.clone())
                .map_err(|e| format!("connect --gpupv-global-sock {}: {e}", global_sock.display()))?;
            let vgpu_dev = GpupvChannelDevice::connect_deferred(vgpu_cfg, window.clone())
                .map_err(|e| format!("connect --gpupv-vgpu-sock {}: {e}", vgpu_sock.display()))?;

            bridge
                .register_device(Arc::clone(&global_dev) as Arc<dyn VmbusDevice>)
                .map_err(|e| format!("register gpupv-global on VMBus: {e}"))?;
            bridge
                .register_device(Arc::clone(&vgpu_dev) as Arc<dyn VmbusDevice>)
                .map_err(|e| format!("register gpupv-vgpu on VMBus: {e}"))?;

            let render_bdf =
                slot_plan.gpupv_render_bdf.expect("gpupv_render_bdf allocated when GPU-PV is enabled");
            let render_dev = Arc::new(GpupvRenderPci::new(GpupvRenderConfig {
                bdf: render_bdf,
                vendor_id: cfg.gpupv_render_vendor.unwrap_or(GPUPV_RENDER_DEFAULT_VENDOR_ID),
                device_id: cfg.gpupv_render_device.unwrap_or(GPUPV_RENDER_DEFAULT_DEVICE_ID),
                luid: cfg.gpupv_render_luid.unwrap_or(GPUPV_RENDER_DEFAULT_LUID),
                version: cfg.gpupv_render_version.unwrap_or(GPUPV_RENDER_DEFAULT_VERSION),
                hostcaps: cfg.gpupv_render_hostcaps.unwrap_or(GPUPV_RENDER_DEFAULT_HOSTCAPS),
                instance_guid: vgpu_guid,
            }));
            pci_bus.add_device(render_dev.clone())?;

            gpupv_window = window;
            gpupv_global = Some(global_dev);
            gpupv_vgpu = Some(vgpu_dev);
            gpupv_render = Some(render_dev);
        }

        vmbus = Some(bridge);
        timesync = Some(ts);
    }

    // 6c. Optional Linux out-of-process GPU proxies (`nvfwd` for NVIDIA, `virtio-gpu` for
    //     AMD/Intel) — connected deferred with zero worker threads pre-jail!
    if cfg.nvfwd_sock.is_some() || cfg.virgl_sock.is_some() {
        mem.mark_shared_with_external_worker()
            .map_err(|e| format!("share guest RAM memfd with out-of-process GPU worker: {e}"))?;
    }
    let nvfwd = if let Some(ref sock) = cfg.nvfwd_sock {
        let bdf = slot_plan.nvfwd_bdf.expect("nvfwd_bdf allocated when --nvfwd-sock is set");
        let mut nvfwd_cfg = NvfwdProxyConfig::new(bdf, sock.clone());
        nvfwd_cfg.win_size = cfg.nvfwd_win_bytes();
        let dev = NvfwdProxyPci::connect_deferred(
            nvfwd_cfg,
            Arc::clone(&mem),
            Arc::clone(&irq),
            Arc::clone(&stage2),
        )
        .map_err(|e| format!("connect --nvfwd-sock {}: {e}", sock.display()))?;
        pci_bus.add_device(dev.clone())?;
        Some(dev)
    } else {
        None
    };

    let virtio_gpu = if let Some(ref sock) = cfg.virgl_sock {
        let bdf = slot_plan.virtio_gpu_bdf.expect("virtio_gpu_bdf allocated when --virgl-sock is set");
        let mut gpu_cfg = VirtioGpuConfig::new(sock.clone());
        gpu_cfg.hostmem_size = cfg.virgl_hostmem_bytes();
        gpu_cfg.width = cfg.virgl_width;
        gpu_cfg.height = cfg.virgl_height;
        let dev = VirtioGpuDevice::connect_deferred(gpu_cfg, Arc::clone(&mem), Arc::clone(&stage2))
            .map_err(|e| format!("connect --virgl-sock {}: {e}", sock.display()))?;
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(
            bdf,
            dev.clone(),
            Arc::clone(&mem),
            pci_irqs.for_device(bdf),
        )))?;
        Some(dev)
    } else {
        None
    };

    let virtio_serial = serial::attach(&cfg.virtio_serial, slot_plan.virtio_serial_bdf, |bdf, dev| {
        pci_bus.add_device(Arc::new(VirtioPciDevice::new(bdf, dev, mem.clone(), pci_irqs.for_device(bdf))))
    })?;

    // 7. Firmware configuration (`fw_cfg`), `etc/e820`, x86_64 ACPI, SMBIOS 3.0, `ramfb`, `bootorder`.
    let fw_cfg = Arc::new(FwCfg::new(cfg.cpus, Arc::clone(&mem)));
    let ramfb = ramfb_sink.map(|sink| RamFb::install(&fw_cfg, Arc::clone(&mem), sink));
    fw_cfg.add_file("etc/e820", build_fw_cfg_e820(low_ram, high_ram));
    if cfg.tpm_enabled() {
        fw_cfg.add_file(TPM_PPI_CONFIG_FILE, tpm_ppi_config());
    }

    let acpi_blobs = build_x86_acpi_tables(&acpi_cfg);
    acpi_fw::install_fw_cfg(&fw_cfg, &acpi_blobs);
    if let Some(ref smm) = smm {
        smm.install_fw_cfg(&fw_cfg);
    }

    if cfg.smbios {
        let smbios_cfg = SmbiosConfig {
            num_cpus: cfg.cpus,
            memory_mb: cfg.memory_mb,
            product: "Guesthouse x86_64".to_string(),
            oem_strings: cfg.smbios_oem.clone(),
            ..SmbiosConfig::default()
        };
        let smbios_blobs = smbios::build_smbios3(&smbios_cfg);
        smbios::install_fw_cfg(&fw_cfg, &smbios_blobs);
    }

    if let Some(order) = cfg.boot_order {
        let cd_ofw = if cfg.cdrom.is_some() {
            slot_plan
                .xhci_bdf
                .map(|bdf| ofw_pci_usb_storage_path(bdf, 5))
                .or_else(|| slot_plan.ahci_bdf.map(|bdf| ofw_pci_sata_path(bdf, 0)))
        } else {
            None
        };
        let hd_ofw = slot_plan.primary_disk_bdf.map(|bdf| {
            let ctrl = cfg
                .disks
                .first()
                .map_or(cfg.disk_controller, |d| d.effective_controller(cfg.disk_controller));
            match ctrl {
                DiskController::Nvme => ofw_pci_nvme_path(bdf, 1),
                DiskController::Virtio => ofw_pci_virtio_blk_path(bdf),
                DiskController::Sata => ofw_pci_sata_path(bdf, 0),
            }
        });
        let mut entries = Vec::with_capacity(2);
        match order {
            BootOrder::CdHd => {
                if let Some(cd) = cd_ofw {
                    entries.push(cd);
                }
                if let Some(hd) = hd_ofw {
                    entries.push(hd);
                }
            }
            BootOrder::HdCd => {
                if let Some(hd) = hd_ofw {
                    entries.push(hd);
                }
                if let Some(cd) = cd_ofw {
                    entries.push(cd);
                }
            }
        }
        fw_cfg.set_bootorder(&entries);
    }

    // Keep the normal last-writer-wins precedence across --fw-cfg* options.
    let mut mmio64_hint = None;
    let mut add_file = |name: &str, data: Vec<u8>| {
        if cfg.kernel.is_none() && name == OVMF_MMIO64_MB {
            mmio64_hint = Some(data);
        } else {
            fw_cfg.add_file(name, data);
        }
    };
    for (name, data) in &cfg.fw_cfg {
        add_file(name, data.clone());
    }
    for (name, value) in &cfg.fw_cfg_strings {
        add_file(name, value.as_bytes().to_vec());
    }
    for (name, path) in &cfg.fw_cfg_files {
        add_file(name, read_fw_cfg_file(path, name)?);
    }
    if cfg.kernel.is_none() {
        install_ovmf_mmio64(&fw_cfg, mmio64_base, mmio64_size, mmio64_hint)?;
    }

    // 8. Platform MMIO devices: ACPI GED (`ACPI0013`) and optional TPM 2.0 CRB (`MSFT0101`).
    let acpi_ged = Arc::new(x86_acpi_ged(Arc::clone(&irq)));
    let tpm_crb = if let Some(ref sock) = cfg.tpm_socket {
        let backend: Arc<dyn TpmBackend> = Arc::new(
            SwtpmBackend::connect(sock)
                .map_err(|e| format!("connect --tpm-socket {}: {e}", sock.display()))?,
        );
        Some(Arc::new(TpmCrb::new_at(backend, X86_TPM_CRB_BASE)))
    } else if cfg.tpm_builtin {
        let backend: Arc<dyn TpmBackend> =
            Arc::new(BuiltinTpm2Backend::try_new().map_err(|e| format!("init builtin TPM2: {e}"))?);
        Some(Arc::new(TpmCrb::new_at(backend, X86_TPM_CRB_BASE)))
    } else {
        None
    };

    // 9. Build lock-free MMIO router.
    let mut mmio_b = MmioRouter::builder();
    mmio_b
        .register(X86_PCIE_ECAM_BASE, X86_PCIE_ECAM_SIZE, pci_bus.ecam_device())
        .register(X86_PCIE_MMIO32_BASE, X86_PCIE_MMIO32_SIZE, pci_bus.mmio32_device())
        .register(X86_ACPI_GED_BASE, X86_ACPI_GED_SIZE, acpi_ged.clone())
        .register(mmio64_base, mmio64_size, pci_bus.mmio64_device());
    let tpm_ppi = tpm_crb.is_some().then(|| Arc::new(TpmPpi::new()));
    if let Some(ref ppi) = tpm_ppi {
        mmio_b.register(X86_TPM_PPI_BASE, X86_TPM_PPI_SIZE, ppi.clone());
    }
    if let Some(ref tpm) = tpm_crb {
        mmio_b.register(X86_TPM_CRB_BASE, X86_TPM_CRB_SIZE, tpm.clone());
    }
    if let Some((vars_base, vars_size, vars_dev)) = ovmf_vars {
        mmio_b.register(vars_base, vars_size, vars_dev);
    }
    let mmio = Arc::new(mmio_b.build().map_err(|e| format!("MmioRouter: {e}"))?);

    // 10. Build lock-free x86 PIO router (COM1 created unstarted so zero threads exist before jail).
    let console_path = cfg.resolved_console_log();
    let com1 = Arc::new(
        Com1Serial::new_unstarted(Arc::clone(&irq), console_path.as_deref())
            .map_err(|e| format!("open console log: {e}"))?,
    );
    // The RTC keeps UTC for Windows as well, like QEMU's `-rtc base=utc` in the launcher. The answer
    // file for Linux hosts (`guest/windows/autounattend.xml`) sets `RealTimeIsUniversal`, so local
    // time, which Windows expects by default, would put these guests off by the time zone.
    let cmos = Arc::new(CmosRtc::new(low_ram, high_ram, cfg.cpus));
    let pit_speaker = Arc::new(PitSpeakerPort::new());
    let ich9_pm = Arc::new(
        Ich9PmDevice::new_with_smm(Arc::clone(&irq), on_poweroff, smm.clone())
            .with_clock(Arc::clone(&hyperv_deps.vm_clock)),
    );
    let pci_cfg_pio = Arc::new(PciLegacyConfigPio::new(Arc::clone(&pci_bus), Arc::clone(&on_reset)));
    let fw_cfg_pio = Arc::new(FwCfgPio::new(Arc::clone(&fw_cfg)));

    let mut pio_b = PioRouter::builder();
    if with_userspace_pit {
        pio_b.register(PORT_PIT_BASE, 4, Arc::new(pit_speaker.pit_device()));
    }
    if let Some(ref smm) = smm {
        pio_b.register(PORT_APM_CTRL, 2, Arc::new(ApmSmiPort::new(Arc::clone(smm))));
    }
    if std::env::var_os("GUESTHOUSE_VMM_OVMF_DEBUG").is_some_and(|v| v == "1") {
        pio_b.register(0x0402, 1, Arc::new(OvmfDebugCon::new()));
    }
    pio_b
        .register(PORT_SPEAKER, 1, pit_speaker)
        .register(PORT_I8042_COMMAND, 1, Arc::new(I8042Reset(on_reset)))
        .register(PORT_CMOS_BASE, 2, cmos)
        .register(PORT_COM1_BASE, 8, com1.clone())
        .register(PORT_FW_CFG_BASE, 12, fw_cfg_pio)
        .register(PORT_PM_BASE, 64, ich9_pm.clone())
        .register(PORT_PCI_CFG_BASE, 8, pci_cfg_pio);
    let pio = Arc::new(pio_b.build().map_err(|e| format!("PioRouter: {e}"))?);

    Ok(AssembledQ35Platform {
        pci_bus,
        mmio,
        pio,
        fw_cfg,
        ramfb,
        com1,
        acpi_ged,
        ich9_pm,
        smm,
        tpm_crb,
        tpm_ppi,
        nvme_primary,
        nvme_extras,
        blk_devices,
        sata_disks,
        xhci,
        sound,
        ahci,
        kosm_bus,
        net_cards,
        link_bus,
        vmbus,
        timesync,
        gpupv_window,
        gpupv_global,
        gpupv_vgpu,
        gpupv_render,
        nvfwd,
        virtio_gpu,
        virtio_serial,
        acpi_cfg,
        mmio64_window: (mmio64_base, mmio64_size),
        gpupv_arena_bounds,
        slot_plan,
    })
}
