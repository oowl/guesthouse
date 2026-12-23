// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Power management, the bridges and system management interrupts.

use super::*;

#[test]
fn ged_power_button_uses_the_dsdt_gsi() {
    let irq = Arc::new(Lines::default());
    let ged = x86_acpi_ged(irq.clone());
    ged.trigger_powerdown();
    assert_eq!(irq.take(), [(10, true)]);
    assert_eq!(ged.read(0, 4), 1);
    assert_eq!(ged.read(0, 4), 0);
    assert_eq!(irq.take(), [(10, false)]);
}

#[test]
fn pm_status_enable_and_write_one_to_clear_drive_sci() {
    let irq = Arc::new(Lines::default());
    let (count, off) = counter();
    let pm = Ich9PmDevice::new(irq.clone(), off);
    pm.power_button();
    assert_eq!(pm.pio_read(0, 2), 0x100);
    assert!(irq.take().is_empty());
    pm.pio_write(3, 1, 1);
    pm.power_button();
    assert_eq!(pm.pio_read(0, 4), 0x0100_0100);
    pm.pio_write(0, 2, 0x80);
    assert_eq!(irq.take(), [(9, true)]);
    pm.pio_write(1, 1, 1);
    assert_eq!(pm.pio_read(0, 4), 0x0100_0000);
    assert_eq!(irq.take(), [(9, false)]);
    pm.pio_write(4, 2, 0x3000); // S4
    pm.pio_write(4, 2, 5 << 10);
    assert_eq!(count.load(Ordering::Relaxed), 0);
    pm.pio_write(5, 1, 0x34); // S5 with SLP_EN
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(pm.pio_read(4, 2), 0x1401);
}

#[test]
fn pm_accepts_ovmf_and_acpi_shutdown_only_with_sleep_enable() {
    let (count, off) = counter();
    let pm = Ich9PmDevice::new(Arc::new(Lines::default()), off);
    for typ in 0..8 {
        let before = count.load(Ordering::Relaxed);
        pm.pio_write(4, 2, typ << 10);
        assert_eq!(count.load(Ordering::Relaxed), before);
        pm.pio_write(4, 2, (typ << 10) | (1 << 13));
        assert_eq!(count.load(Ordering::Relaxed), before + u32::from(matches!(typ, 0 | 5)));
    }
}

#[test]
fn pm_timer_advances_at_3579545_hz_and_wraps() {
    assert_eq!(Ich9PmDevice::timer_at_ns(1_000_000_000), 3_579_545);
    assert_eq!(Ich9PmDevice::timer_at_ns(5_000_000_000), 3_579_545 * 5 - (1 << 24));
    let pm = Ich9PmDevice::new(Arc::new(Lines::default()), Arc::new(|| {}));
    let first = pm.pio_read(8, 4);
    assert!(first < (1 << 24));
    wait_for(|| pm.pio_read(8, 4) != first);
    assert_eq!(pm.pio_read(11, 1), 0);
}

#[test]
fn pm_timer_follows_the_guest_clock_and_stops_with_it() {
    struct GuestNs(AtomicU64);
    impl crate::hypervisor::VmClock for GuestNs {
        fn pause_clock(&self) -> Result<u64, VmmError> {
            unreachable!()
        }
        fn resume_clock(&self, _: u64) -> Result<(), VmmError> {
            unreachable!()
        }
        fn clock_offset(&self) -> u64 {
            unreachable!()
        }
        fn guest_time_ns(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    let clock = Arc::new(GuestNs(AtomicU64::new(1_000_000_000)));
    let pm = Ich9PmDevice::new(Arc::new(Lines::default()), Arc::new(|| {})).with_clock(clock.clone());
    assert_eq!(pm.pio_read(8, 4), 3_579_545);
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert_eq!(pm.pio_read(8, 4), 3_579_545, "host time must not leak into the timer");
    clock.0.store(5_000_000_000, Ordering::Relaxed);
    assert_eq!(pm.pio_read(8, 4), 3_579_545 * 5 - (1 << 24));
}

#[test]
fn q35_bridges_expose_fixed_decoders_and_reset_configuration() {
    let host = Q35HostBridge::new();
    let lpc = Ich9LpcBridge::new();
    assert_eq!(host.bdf(), PciBdf::new(0, 0, 0));
    assert_eq!(lpc.bdf(), PciBdf::new(0, 31, 0));
    assert_eq!(host.config_read(0, 4), 0x29c0_8086);
    assert_eq!(host.config_read(8, 4) >> 8, 0x06_0000);
    assert_eq!(host.config_read(0x60, 8), X86_PCIE_ECAM_BASE | 1);
    assert_eq!(host.config_read(0x9d, 1), 2);
    assert_eq!(host.config_read(0xac, 4), 0);
    assert_eq!(lpc.config_read(0, 4), 0x2918_8086);
    assert_eq!(lpc.config_read(8, 4) >> 8, 0x06_0100);
    assert_eq!(lpc.config_read(0x40, 4), 0x601);
    assert_eq!(lpc.config_read(0x44, 1), 0x80);
    assert_eq!(lpc.config_read(0xf0, 4), 0xfed1_c001);
    host.config_write(0, 4, 0);
    assert_eq!(host.config_read(0, 4), 0x29c0_8086);
    host.config_write(0x60, 4, 0);
    assert_eq!(host.config_read(0x60, 4), X86_PCIE_ECAM_BASE);
    host.reset();
    assert_eq!(host.config_read(0x60, 4), X86_PCIE_ECAM_BASE | 1);
}

#[derive(Default)]
struct Layouts(Mutex<Vec<SmmMemoryLayout>>);

impl SmmMemoryController for Layouts {
    fn apply_smm_memory_map(&self, layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        self.0.lock().unwrap().push(*layout);
        Ok(())
    }
}

#[test]
fn q35_extended_tseg_open_close_lock_and_reset() {
    const LOW: u64 = 512 << 20;
    let maps = Arc::new(Layouts::default());
    let smm = Arc::new(SmmCoordinator::new(maps.clone(), Arc::new(NoopSmiInjector), LOW));
    let mch = Q35HostBridge::new_with_smm(smm.clone());
    let reset = smm.current_layout();
    assert_eq!(reset.tseg_base, LOW);
    assert!(reset.aseg_visible_normal && reset.tseg_visible_normal);
    assert_eq!(mch.config_read(0x50, 2), 0);
    assert_eq!(mch.config_read(0x60, 8), X86_PCIE_ECAM_BASE | 1);
    assert_eq!(mch.config_read(0xa0, 2), 8);
    assert_eq!(mch.config_read(0xb0, 2), 0x2000);
    assert_eq!(mch.config_read(0x9d, 2), 0x3802); // OVMF probes all three cache bits.
    mch.config_write(0x50, 2, 0xffff);
    assert_eq!(mch.config_read(0x50, 2), 16);
    mch.config_write(0x9e, 1, 0x07);
    assert_eq!(smm.current_layout(), reset);
    assert!(maps.0.lock().unwrap().is_empty());
    mch.config_write(0x9d, 1, 0x48);
    assert_eq!(smm.current_layout().tseg_size, 16 << 20);
    mch.config_write(0x50, 2, 8);
    let aseg_open = SmmMemoryLayout {
        smram_enabled: true,
        smram_locked: false,
        aseg_visible_normal: true,
        tseg_base: LOW - (8 << 20),
        tseg_size: 8 << 20,
        tseg_visible_normal: false, // D_OPEN only exposes ASEG while T_EN is set.
    };
    assert_eq!(smm.current_layout(), aseg_open);
    assert_eq!(mch.config_read(0xac, 4), aseg_open.tseg_base);
    mch.config_write(0x9d, 1, 0x68); // D_CLS takes precedence over D_OPEN.
    assert_eq!(mch.config_read(0x9d, 1), 0x2a);
    let closed = SmmMemoryLayout { aseg_visible_normal: false, ..aseg_open };
    assert_eq!(smm.current_layout(), closed);
    mch.config_write(0x9d, 1, 0x48);
    assert_eq!(smm.current_layout(), aseg_open);
    mch.config_write(0x9d, 1, 0x58);
    let locked = SmmMemoryLayout { smram_locked: true, ..closed };
    assert_eq!(smm.current_layout(), locked);
    assert_eq!(mch.config_read(0x9d, 2), 0x3f1a);
    let calls = maps.0.lock().unwrap().len();
    for (reg, size, val) in
        [(0x9d, 1, 0x48), (0x9c, 4, 0), (0x9e, 1, 0xff), (0x50, 2, 0xffff), (0x50, 2, 1), (0xac, 4, 0)]
    {
        mch.config_write(reg, size, val);
    }
    assert_eq!(mch.config_read(0x9d, 2), 0x3f1a);
    assert_eq!(mch.config_read(0x50, 2), 8);
    assert_eq!(mch.config_read(0xac, 4), locked.tseg_base);
    assert_eq!(smm.current_layout(), locked);
    assert_eq!(maps.0.lock().unwrap().len(), calls);
    assert_eq!(maps.0.lock().unwrap().last(), Some(&locked));
    mch.reset();
    assert_eq!(maps.0.lock().unwrap().last(), Some(&reset));
    assert_eq!(mch.config_read(0x50, 2), 0);
    assert_eq!(mch.config_read(0x9d, 2), 0x3802);
    mch.config_write(0x50, 2, 2);
    assert_eq!(mch.config_read(0x50, 2), 2);
}

#[test]
fn q35_ovmf_tseg_sizes_and_t_en_open_sequence() {
    let smm =
        Arc::new(SmmCoordinator::new(Arc::new(NoopSmmMemoryController), Arc::new(NoopSmiInjector), 32 << 20));
    let mch = Q35HostBridge::new_with_smm(smm.clone());
    mch.config_write(0x9d, 1, 0x08);
    for (field, mib) in [(0, 1), (2, 2), (4, 8), (6, 0)] {
        mch.config_write(0x9e, 1, field | 1);
        let layout = smm.current_layout();
        assert_eq!(layout.tseg_size, mib << 20);
        assert!(!layout.tseg_visible_normal);
        assert_eq!(mch.config_read(0xac, 4), (32 - mib) << 20);
    }
    mch.config_write(0x50, 2, 0xffff);
    assert_eq!(mch.config_read(0x50, 2), 8);
    for invalid in [0, 9, 0xfffe] {
        mch.config_write(0x50, 2, invalid);
        assert_eq!(mch.config_read(0x50, 2), 8);
    }
    // SmramInternal opens by clearing T_EN and closes before locking.
    mch.config_write(0x9e, 1, 0x86);
    assert_eq!(mch.config_read(0x9e, 1), 0xbe);
    let opened = smm.current_layout();
    assert!(!opened.aseg_visible_normal && opened.tseg_visible_normal);
    assert_eq!(opened.tseg_size, 8 << 20);
    assert_eq!(opened.tseg_base, 24 << 20);
    assert_eq!(mch.config_read(0xac, 4), opened.tseg_base);
    mch.config_write(0x9d, 1, 0x48); // D_OPEN exposes ASEG, T_EN is still clear.
    assert!(smm.current_layout().aseg_visible_normal && smm.current_layout().tseg_visible_normal);
    mch.config_write(0x9e, 1, 0x07);
    assert!(smm.current_layout().aseg_visible_normal && !smm.current_layout().tseg_visible_normal);
    mch.config_write(0x9d, 1, 0x18);
    assert_eq!(smm.current_layout().tseg_size, 8 << 20);
    assert!(!smm.current_layout().tseg_visible_normal);
}

#[test]
fn q35_failed_mapping_does_not_publish_a_lock_and_reports_w1c_error() {
    struct Reject;
    impl SmmMemoryController for Reject {
        fn apply_smm_memory_map(&self, _: &SmmMemoryLayout) -> Result<(), VmmError> {
            Err(VmmError::NoResources)
        }
    }
    let smm = Arc::new(SmmCoordinator::new(Arc::new(Reject), Arc::new(NoopSmiInjector), 128 << 20));
    let mch = Q35HostBridge::new_with_smm(smm.clone());
    let fw = SmiFwCfg::new(&smm);
    fw.request(SMI_FEATURE_BROADCAST);
    let original = smm.current_layout();
    mch.config_write(0x9d, 1, 0x18);
    assert_eq!(smm.current_layout(), original);
    assert_eq!(mch.config_read(0x9d, 2), 0x7802);
    mch.config_write(0x9e, 1, 0);
    assert_eq!(mch.config_read(0x9e, 1), 0x78);
    mch.config_write(0x9e, 1, 0x40);
    assert_eq!(mch.config_read(0x9e, 1), 0x38);
    assert_eq!(fw.features_ok(), 1);
    assert!(smm.smi_broadcast_enabled());

    // A failed reset must likewise leave an accepted negotiation intact.
    assert!(smm.reset().is_err());
    fw.request(0);
    assert_eq!(fw.features_ok(), 1);
    assert!(smm.smi_broadcast_enabled());
}

#[test]
fn legacy_config_cfc_lanes_and_cf9_reset_are_independent() {
    let bus = Arc::new(PciBus::new());
    bus.add_device(Arc::new(Q35HostBridge::new())).unwrap();
    bus.add_device(Arc::new(Ich9LpcBridge::new())).unwrap();
    let (count, reset) = counter();
    let mut builder = PioRouter::builder();
    builder.register(PORT_PCI_CFG_BASE, 8, Arc::new(PciLegacyConfigPio::new(bus.clone(), reset)));
    let io = builder.build().unwrap();
    assert_eq!(io.read(0xcfc, 4), u32::MAX);
    io.write(0xcf8, 4, 0x8000_0000);
    assert_eq!(io.read(0xcfc, 4), 0x29c0_8086);
    io.write(0xcf8, 4, 0x8000_f800);
    assert_eq!(io.read(0xcfe, 2), 0x2918);
    assert_eq!(io.read(0xcfd, 1), 0x80);
    io.write(0xcf8, 4, 0x8000_f844);
    io.write(0xcfc, 1, 1);
    assert_eq!(bus.config_read(PciBdf::new(0, 31, 0), 0x44, 1), 1);
    io.write(0xcf9, 1, 2);
    assert_eq!(io.read(0xcf9, 1), 2);
    assert_eq!(count.load(Ordering::Relaxed), 0);
    io.write(0xcf9, 1, 6);
    io.write(0xcf9, 1, 14);
    assert_eq!(count.load(Ordering::Relaxed), 2);
    assert_eq!(io.read(0xcf8, 4), 0x8000_f844);
    assert_eq!(io.read(0xcfc, 1), 1);
    io.write(0xcf8, 4, 0x8000_0600); // Full latch write, not a reset
    assert_eq!(io.read(0xcfc, 2), 0xffff);
    assert_eq!(count.load(Ordering::Relaxed), 2);
}

#[test]
fn fw_cfg_pio_little_endian_selector_and_big_endian_dma_above_four_gib() {
    let ram = Arc::new(GuestMemory::new_split(0, 0x1_0000, X86_HIGH_RAM_BASE, 0x2_0000).unwrap());
    let fw = Arc::new(FwCfg::new(5, ram.clone()));
    let mut builder = PioRouter::builder();
    builder.register(PORT_FW_CFG_BASE, 12, Arc::new(FwCfgPio::new(fw)));
    let io = builder.build().unwrap();
    io.write(0x510, 2, 0);
    let id = [0; 4].map(|_| io.read(0x511, 1) as u8);
    assert_eq!(&id, b"QEMU");
    io.write(0x510, 2, 5);
    assert_eq!([io.read(0x511, 1), io.read(0x511, 1)], [5, 0]);
    assert_eq!(&io.read(0x514, 4).to_le_bytes(), b"QEMU");
    assert_eq!(&io.read(0x518, 4).to_le_bytes(), b" CFG");

    let req = X86_HIGH_RAM_BASE + 0x1200;
    ram.write_bytes(req, &10u32.to_be_bytes()).unwrap(); // Select signature + read
    ram.write_bytes(req + 4, &4u32.to_be_bytes()).unwrap();
    ram.write_bytes(req + 8, &0x3000u64.to_be_bytes()).unwrap();
    io.write(0x514, 4, 1u32.swap_bytes());
    assert_ne!(ram.read_u32_le(req), Some(0));
    io.write(0x518, 4, 0x1200u32.swap_bytes());
    assert_eq!(ram.read_u32_le(req), Some(0));
    assert_eq!(ram.read_u32_le(0x3000), Some(u32::from_le_bytes(*b"QEMU")));
}

#[derive(Default)]
struct Smis(Mutex<Vec<(SmiTarget, Option<u32>)>>);

impl SmiInjector for Smis {
    fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError> {
        self.0.lock().unwrap().push((target, current_vcpu_index()));
        Ok(())
    }
}

#[test]
fn ich9_smi_lock_status_lanes_and_acpi_mode() {
    let irq = Arc::new(Lines::default());
    let smis = Arc::new(Smis::default());
    let smm = Arc::new(SmmCoordinator::new(Arc::new(NoopSmmMemoryController), smis.clone(), 512 << 20));
    let lpc = Ich9LpcBridge::new_with_smm(smm.clone());
    let (shutdowns, off) = counter();
    let pm = Arc::new(Ich9PmDevice::new_with_smm(irq.clone(), off, Some(smm.clone())));
    let mut builder = PioRouter::builder();
    builder.register(PORT_PM_BASE, 0x40, pm.clone());
    builder.register(PORT_APM_CTRL, 2, Arc::new(ApmSmiPort::new(smm.clone())));
    let io = builder.build().unwrap();
    assert_eq!(io.read(0x604, 2), 0);
    io.write(0x602, 2, 0x100);
    pm.power_button();
    assert!(irq.take().is_empty());
    io.write(0xb2, 1, 0xf1);
    assert_eq!(io.read(0x604, 2), 1);
    assert_eq!(irq.take(), [(9, true)]);
    io.write(0xb2, 1, 0xf0);
    assert_eq!(io.read(0x604, 2), 0);
    assert_eq!(irq.take(), [(9, false)]);
    io.write(0x630, 1, 0x20);
    io.write(0xb2, 1, 0x42);
    io.write(0x630, 1, 1);
    io.write(0xb2, 1, 0xf1);
    assert_eq!(io.read(0x604, 2), 0);
    assert_eq!(io.read(0x634, 4), 0);
    assert!(smis.0.lock().unwrap().is_empty());

    io.write(0x630, 4, u32::MAX);
    assert_eq!(io.read(0x630, 4), 0x2021); // EOS self-clears
    assert_eq!(io.read(0x631, 1), 0x20);
    lpc.config_write(0xa0, 2, 0x10);
    lpc.config_write(0xa0, 4, 0);
    assert_eq!(lpc.config_read(0xa0, 2), 0x10);
    io.write(0x630, 4, 0x2020); // OVMF probes the lock by trying to clear GBL_SMI_EN.
    assert_eq!(io.read(0x630, 4), 0x2021);
    io.write(0x631, 1, 0);
    assert_eq!(io.read(0x630, 4), 0x21);
    assert!(smm.is_apmc_smi_enabled());
    io.write(0xb3, 1, 0x77);
    assert!(smis.0.lock().unwrap().is_empty());
    with_vcpu_smm_context(3, false, || io.write(0xb2, 1, 0xf1));
    assert_eq!(io.read(0xb2, 1), 0xf1);
    assert_eq!(io.read(0xb3, 1), 0x77);
    assert_eq!(*smis.0.lock().unwrap(), [(SmiTarget::CurrentVcpu, Some(3))]);
    assert_eq!(io.read(0x634, 4), 0x20);
    io.write(0x635, 1, 0xff);
    io.write(0x634, 2, 0xffdf);
    assert_eq!(io.read(0x634, 1), 0x20);
    assert_eq!(io.read(0x604, 2), 0);
    with_vcpu_smm_context(3, true, || {
        io.write(0x604, 1, 1);
        io.write(0x634, 1, 0x20);
    });
    assert_eq!(io.read(0x634, 4), 0);
    assert_eq!(io.read(0x604, 2), 1);
    io.write(0x605, 1, 0x34);
    assert_eq!(shutdowns.load(Ordering::Relaxed), 1);
    io.write(0x630, 4, 0);
    assert_eq!(io.read(0x630, 4), 1);
    assert!(!smm.is_apmc_smi_enabled());
    lpc.reset();
    assert_eq!(lpc.config_read(0xa0, 2), 0);
    assert_eq!(io.read(0xb2, 2), 0);
    assert_eq!(io.read(0x604, 2), 0);
    io.write(0x630, 4, 0x21);
    assert_eq!(io.read(0x630, 4), 0x21);
    io.write(0x630, 4, 0);
    assert_eq!(io.read(0x630, 4), 0);

    lpc.config_write(0xa0, 1, 0x10); // Lock GBL_SMI_EN while clear.
    io.write(0x630, 1, 0x21);
    assert_eq!(io.read(0x630, 4), 0x20);
    io.write(0x630, 4, 0x2001);
    assert_eq!(io.read(0x630, 4), 0x2000);
    assert!(!smm.is_apmc_smi_enabled());
}

struct SmiFwCfg {
    mem: Arc<GuestMemory>,
    port: FwCfgPio,
    requested: u16,
    ok: u16,
}

impl SmiFwCfg {
    pub(super) fn new(smm: &SmmCoordinator) -> Self {
        let mem = Arc::new(GuestMemory::new_shm(0, 0x10000).unwrap());
        let fw = FwCfg::new(4, mem.clone());
        smm.install_fw_cfg(&fw); // Before moving the device into its PIO wrapper.
        let port = FwCfgPio::new(Arc::new(fw));
        let select = |key: u16| port.pio_write(0, 2, u32::from(key));
        let read = || port.pio_read(1, 1) as u8;
        select(crate::devices::fw_cfg::FW_CFG_FILE_DIR);
        let count = u32::from_be_bytes([0; 4].map(|_| read()));
        let mut files = BTreeMap::new();
        for _ in 0..count {
            let entry = [0; 64].map(|_| read());
            let name = std::ffi::CStr::from_bytes_until_nul(&entry[8..]).unwrap().to_str().unwrap();
            let len = u32::from_be_bytes(entry[..4].try_into().unwrap());
            let key = u16::from_be_bytes(entry[4..6].try_into().unwrap());
            files.insert(name.to_owned(), (key, len));
        }
        let (supported, 8) = files["etc/smi/supported-features"] else { panic!("bad supported file size") };
        let (requested, 8) = files["etc/smi/requested-features"] else { panic!("bad request file size") };
        let (ok, 1) = files["etc/smi/features-ok"] else { panic!("bad ack file size") };
        select(supported);
        assert_eq!(u64::from_le_bytes([0; 8].map(|_| read())), SMI_FEATURE_BROADCAST);
        Self { mem, port, requested, ok }
    }

    fn dma(&self, key: u16, op: u32, length: u32) {
        let control = (u32::from(key) << 16) | 0x08 | op;
        self.mem.write_bytes(0x1000, &control.to_be_bytes()).unwrap();
        self.mem.write_bytes(0x1004, &length.to_be_bytes()).unwrap();
        self.mem.write_bytes(0x1008, &0x2000u64.to_be_bytes()).unwrap();
        self.port.pio_write(4, 4, 0);
        self.port.pio_write(8, 4, 0x1000u32.swap_bytes());
        assert_eq!(self.mem.read_u32_le(0x1000), Some(0));
    }

    fn request(&self, value: u64) {
        self.mem.write_bytes(0x2000, &value.to_le_bytes()).unwrap();
        self.dma(self.requested, 0x10, 8);
    }

    fn requested_features(&self) -> u64 {
        self.port.pio_write(0, 2, u32::from(self.requested));
        u64::from_le_bytes([0; 8].map(|_| self.port.pio_read(1, 1) as u8))
    }

    fn features_ok(&self) -> u8 {
        self.port.pio_write(0, 2, u32::from(self.ok));
        self.port.pio_read(1, 1) as u8
    }

    fn dma_features_ok(&self) -> u8 {
        self.dma(self.ok, 0x02, 1);
        let mut ack = [0];
        self.mem.read_bytes(0x2000, &mut ack).unwrap();
        ack[0]
    }
}

#[test]
fn ovmf_fw_cfg_smi_retries_invalid_requests_and_latches_broadcast_on_ack() {
    let smis = Arc::new(Smis::default());
    let smm = Arc::new(SmmCoordinator::new(Arc::new(NoopSmmMemoryController), smis.clone(), 512 << 20));
    let pm = Ich9PmDevice::new_with_smm(Arc::new(Lines::default()), Arc::new(|| {}), Some(smm.clone()));
    let apm = ApmSmiPort::new(smm.clone());
    let fw = SmiFwCfg::new(&smm);
    pm.pio_write(0x30, 4, 0x21);
    fw.request((1 << 63) | SMI_FEATURE_BROADCAST);
    assert_eq!(fw.features_ok(), 0);
    fw.request(SMI_FEATURE_BROADCAST);
    assert_eq!(fw.requested_features(), SMI_FEATURE_BROADCAST);
    assert!(!smm.smi_broadcast_enabled());
    with_vcpu_smm_context(2, false, || apm.pio_write(0, 1, 0x44));
    assert_eq!(fw.features_ok(), 1);
    with_vcpu_smm_context(2, false, || apm.pio_write(0, 1, 0x55));

    for value in [1 << 63, 0] {
        fw.request(value);
        assert_eq!(fw.features_ok(), 1);
        assert!(smm.smi_broadcast_enabled());
    }
    with_vcpu_smm_context(1, false, || apm.pio_write(0, 1, 0x66));
    assert_eq!(
        *smis.0.lock().unwrap(),
        [(SmiTarget::CurrentVcpu, Some(2)), (SmiTarget::Broadcast, Some(2)), (SmiTarget::Broadcast, Some(1))]
    );

    let initial = smm.current_layout();
    smm.apply_layout(SmmMemoryLayout { smram_locked: true, ..initial }).unwrap();
    smm.lock_smi_en();
    fw.request(1 << 63);
    assert_eq!(fw.features_ok(), 1);
    assert!(smm.smi_broadcast_enabled());

    smm.reset().unwrap();
    assert_eq!(smm.current_layout(), initial);
    assert!(!smm.smi_broadcast_enabled());
    assert_eq!(fw.requested_features(), 0);
    assert!(!smm.is_apmc_smi_enabled());
    fw.request(1 << 63);
    assert_eq!(fw.features_ok(), 0);
    pm.pio_write(0x30, 4, 0x21);
    assert!(smm.is_apmc_smi_enabled());

    // The empty feature set is valid and must also lock negotiation.
    fw.request(0);
    assert_eq!(fw.dma_features_ok(), 1);
    fw.request(SMI_FEATURE_BROADCAST);
    assert_eq!(fw.features_ok(), 1);
    assert!(!smm.smi_broadcast_enabled());
}

#[test]
fn ovmf_smm_control_locks_smi_before_negotiating_broadcast() {
    for lock_smram in [true, false] {
        let smm = Arc::new(SmmCoordinator::new(
            Arc::new(NoopSmmMemoryController),
            Arc::new(NoopSmiInjector),
            512 << 20,
        ));
        let mch = Q35HostBridge::new_with_smm(smm.clone());
        let lpc = Ich9LpcBridge::new_with_smm(smm.clone());
        if lock_smram {
            mch.config_write(0x9d, 1, 0x18); // G_SMRAME | D_LCK
            assert!(smm.current_layout().smram_locked);
        }
        // SmmControl2Dxe enables APMC and global SMIs, locks and probes
        // GBL_SMI_EN, then calls NegotiateSmiFeatures.
        let pm = Ich9PmDevice::new_with_smm(Arc::new(Lines::default()), Arc::new(|| {}), Some(smm.clone()));
        pm.pio_write(0x30, 4, 0x21);
        lpc.config_write(0xa0, 2, 0x10);
        assert_eq!(lpc.config_read(0xa0, 2), 0x10);
        pm.pio_write(0x30, 4, 0x20);
        assert!(smm.is_apmc_smi_enabled());
        let fw = SmiFwCfg::new(&smm);
        fw.request(SMI_FEATURE_BROADCAST);
        assert!(!smm.smi_broadcast_enabled());
        assert_eq!(fw.features_ok(), 1);
        assert!(smm.smi_broadcast_enabled());
        for value in [0, u64::MAX] {
            fw.request(value);
            assert_eq!(fw.requested_features(), SMI_FEATURE_BROADCAST);
            assert_eq!(fw.dma_features_ok(), 1);
            assert!(smm.smi_broadcast_enabled());
        }

        lpc.reset();
        assert!(!smm.smi_broadcast_enabled());
        assert_eq!(fw.requested_features(), 0);
        fw.request(u64::MAX);
        assert_eq!(fw.features_ok(), 0);
        fw.request(0);
        assert_eq!(fw.features_ok(), 1);
        assert!(!smm.smi_broadcast_enabled());
    }
}
