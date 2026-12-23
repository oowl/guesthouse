// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::error::VmmError;
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::traits::{FakeIoeventEntry, FakeIoeventRegistry};

struct MockDoorbellPciDev {
    bdf: PciBdf,
    bars: [BarDef; 1],
    doorbells: Vec<DoorbellInfo>,
    binding: Bar0IoeventBinding,
}

impl PciDevice for MockDoorbellPciDev {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }
    fn config_read(&self, _offset: u16, _size: usize) -> u64 {
        0
    }
    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }
    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }
    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
    fn on_bar_mapped(&self, bar: u8, ipa: u64) {
        if bar == KOSM_BUS_BAR_MMIO {
            self.binding.bind_doorbells(ipa, &self.doorbells);
        }
    }
    fn on_bar_unmapped(&self, bar: u8, _old_ipa: u64) {
        if bar == KOSM_BUS_BAR_MMIO {
            self.binding.unbind_all();
        }
    }
    fn reset(&self) {}
}

#[test]
fn bar0_ioevent_registers_relocates_unmaps_and_cleans_up_on_drop() {
    let reg = Arc::new(FakeIoeventRegistry::new());
    let bdf = PciBdf::new(0, 0x10, 1);
    let doorbells = vec![
        DoorbellInfo { fd: 11, service_id: 3, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE },
        DoorbellInfo { fd: -1, service_id: 3, queue_id: 1, bar0_offset: KOSM_BUS_DOORBELL_BASE + 0x40 },
        DoorbellInfo { fd: 12, service_id: 5, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE + 0x2000 },
    ];

    let dev = Arc::new(MockDoorbellPciDev {
        bdf,
        bars: [BarDef {
            index: KOSM_BUS_BAR_MMIO,
            size: u64::from(KOSM_BUS_BAR0_SIZE),
            kind: BarKind::Mem64 { prefetchable: false },
        }],
        doorbells,
        binding: Bar0IoeventBinding::new(Some(Arc::clone(&reg) as Arc<dyn IoeventRegistry>)),
    });

    let bus = Arc::new(PciBus::new());
    bus.add_device(dev.clone()).unwrap();
    let ecam = bus.ecam_device();

    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
    let bar0_lo = PciEcamDevice::encode_offset(bdf, 0x10);
    let bar0_hi = PciEcamDevice::encode_offset(bdf, 0x14);

    let base_a = crate::layout::PCIE_MMIO32_BASE + 0x0010_0000;
    let base_b = crate::layout::PCIE_MMIO32_BASE + 0x0020_0000;

    // 1. Enable BAR 0 at `base_a` -> registers both valid doorbells (skips negative fd).
    ecam.write(bar0_lo, 4, base_a & 0xffff_ffff);
    ecam.write(bar0_hi, 4, base_a >> 32);
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

    assert_eq!(dev.binding.mapped_ipa(), Some(base_a));
    assert_eq!(
        reg.entries(),
        vec![
            FakeIoeventEntry {
                fd: 11,
                addr: IoeventAddr::Mmio(base_a + u64::from(KOSM_BUS_DOORBELL_BASE)),
                datamatch: IoeventDataMatch::Any,
            },
            FakeIoeventEntry {
                fd: 12,
                addr: IoeventAddr::Mmio(base_a + u64::from(KOSM_BUS_DOORBELL_BASE + 0x2000)),
                datamatch: IoeventDataMatch::Any,
            },
        ]
    );

    // 2. Live BAR 0 relocation `base_a` -> `base_b`: old doorbells unregistered, new registered.
    ecam.write(bar0_lo, 4, base_b & 0xffff_ffff);
    assert_eq!(dev.binding.mapped_ipa(), Some(base_b));
    assert_eq!(
        reg.entries(),
        vec![
            FakeIoeventEntry {
                fd: 11,
                addr: IoeventAddr::Mmio(base_b + u64::from(KOSM_BUS_DOORBELL_BASE)),
                datamatch: IoeventDataMatch::Any,
            },
            FakeIoeventEntry {
                fd: 12,
                addr: IoeventAddr::Mmio(base_b + u64::from(KOSM_BUS_DOORBELL_BASE + 0x2000)),
                datamatch: IoeventDataMatch::Any,
            },
        ]
    );

    // 3. Disable PCI_COMMAND_MEMORY -> unregisters all doorbells.
    ecam.write(cmd_off, 2, 0);
    assert_eq!(dev.binding.mapped_ipa(), None);
    assert!(reg.entries().is_empty());

    // 4. Re-enable and drop without `reset_all()` -> `Drop` cleans up active doorbells.
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(reg.entries().len(), 2);
    drop(ecam);
    drop(bus);
    drop(dev);
    assert!(reg.entries().is_empty(), "Drop must unregister all active ioeventfd doorbells");
}

#[test]
fn bar4_relocation_retries_only_slices_that_failed_to_unmap() {
    use crate::gic::FakeIrqSink;
    use crate::mem::FakeStage2Mapper;

    #[derive(Default)]
    struct Mapper {
        inner: FakeStage2Mapper,
        attempts: AtomicUsize,
    }

    impl Stage2Mapper for Mapper {
        fn map(&self, host: *mut u8, ipa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
            self.inner.map(host, ipa, size, writable)
        }

        fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(VmmError::Busy);
            }
            self.inner.unmap(ipa, size)
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mapper = Arc::new(Mapper::default());
    let dev = KosmBusPci::create_deferred_with_helpers(
        KosmBusPciConfig {
            bdf: PciBdf::new(0, 0x10, 1),
            run_dir: dir.path().to_path_buf(),
            service_mask: KOSM_BUS_HOST_SVC_INPUT,
            fs: None,
            net: None,
            audio: None,
            clock_offset: None,
        },
        None,
        None,
        Arc::new(FakeIrqSink::new()),
        mapper.clone(),
    )
    .unwrap();
    let old = 0x10_0000_0000;
    let new = 0x20_0000_0000;
    dev.on_bar_mapped(KOSM_BUS_BAR_SHM, old);
    let count = dev.slices.len();
    assert!(count >= 2);
    assert_eq!(mapper.inner.mappings().len(), count);
    dev.on_bar_mapped(KOSM_BUS_BAR_SHM, new);
    assert_eq!(mapper.inner.mappings().len(), 1);
    assert_eq!(mapper.inner.mappings()[0].1, old + dev.slices[0].bar4_offset);
    dev.on_bar_mapped(KOSM_BUS_BAR_SHM, new);
    assert_eq!(mapper.attempts.load(Ordering::SeqCst), count + 1);
    assert_eq!(mapper.inner.mappings().len(), count);
    drop(dev);
    assert!(mapper.inner.mappings().is_empty());
}

#[test]
fn failed_ioevent_removals_survive_relocation_and_retry_on_drop() {
    struct Registry {
        active: FakeIoeventRegistry,
        attempts: AtomicUsize,
    }

    impl IoeventRegistry for Registry {
        fn register_ioevent(
            &self,
            fd: RawFd,
            addr: IoeventAddr,
            datamatch: IoeventDataMatch,
        ) -> Result<(), VmmError> {
            self.active.register_ioevent(fd, addr, datamatch)
        }

        fn unregister_ioevent(
            &self,
            fd: RawFd,
            addr: IoeventAddr,
            datamatch: IoeventDataMatch,
        ) -> Result<(), VmmError> {
            if fd == 11 && self.attempts.fetch_add(1, Ordering::SeqCst) < 3 {
                return Err(VmmError::Busy);
            }
            self.active.unregister_ioevent(fd, addr, datamatch)
        }
    }

    let reg = Arc::new(Registry { active: FakeIoeventRegistry::new(), attempts: AtomicUsize::new(0) });
    let mut binding = Bar0IoeventBinding::new(Some(reg.clone()));
    let doorbells = [
        DoorbellInfo { fd: 11, service_id: 3, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE },
        DoorbellInfo { fd: 12, service_id: 3, queue_id: 1, bar0_offset: KOSM_BUS_DOORBELL_BASE + 0x40 },
    ];
    let base = 0xc000_0000;
    binding.bind_doorbells(base, &doorbells);
    assert!(!binding.unbind_all());
    assert_eq!(reg.active.entries().len(), 1);
    let old_ipa = base + u64::from(KOSM_BUS_DOORBELL_BASE);
    assert_eq!(binding.state.lock().unwrap().registered, [(old_ipa, 11)]);

    binding.bind_doorbells(0xd000_0000, &doorbells);
    assert_eq!(binding.mapped_ipa(), None);
    assert_eq!(reg.active.entries().len(), 1);
    assert_eq!(reg.active.entries()[0].addr, IoeventAddr::Mmio(old_ipa));
    binding.set_registry(Arc::new(FakeIoeventRegistry::new()));
    drop(binding);
    assert_eq!(reg.attempts.load(Ordering::SeqCst), 4);
    assert!(reg.active.entries().is_empty());
}

#[test]
fn bar0_ioevent_partial_failure_rolls_back_cleanly() {
    struct FailingIoeventRegistry {
        inner: FakeIoeventRegistry,
        fail_on_call: AtomicUsize,
        calls: AtomicUsize,
    }

    impl IoeventRegistry for FailingIoeventRegistry {
        fn register_ioevent(
            &self,
            fd: RawFd,
            addr: IoeventAddr,
            datamatch: IoeventDataMatch,
        ) -> Result<(), VmmError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == self.fail_on_call.load(Ordering::SeqCst) {
                return Err(VmmError::NoResources);
            }
            self.inner.register_ioevent(fd, addr, datamatch)
        }

        fn unregister_ioevent(
            &self,
            fd: RawFd,
            addr: IoeventAddr,
            datamatch: IoeventDataMatch,
        ) -> Result<(), VmmError> {
            self.inner.unregister_ioevent(fd, addr, datamatch)
        }
    }

    let reg = Arc::new(FailingIoeventRegistry {
        inner: FakeIoeventRegistry::new(),
        fail_on_call: AtomicUsize::new(1),
        calls: AtomicUsize::new(0),
    });
    let binding = Bar0IoeventBinding::new(Some(Arc::clone(&reg) as Arc<dyn IoeventRegistry>));
    let doorbells = vec![
        DoorbellInfo { fd: 21, service_id: 3, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE },
        DoorbellInfo { fd: 22, service_id: 5, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE + 0x2000 },
        DoorbellInfo { fd: 23, service_id: 6, queue_id: 0, bar0_offset: KOSM_BUS_DOORBELL_BASE + 0x3000 },
    ];

    // Fail on doorbell #1 -> doorbell #0 must be rolled back with zero leaks.
    binding.bind_doorbells(0xc000_0000, &doorbells);
    assert_eq!(binding.mapped_ipa(), None);
    assert!(reg.inner.entries().is_empty(), "partial ioeventfd registration leaked entries");

    // Clearing failure allows all 3 doorbells to register cleanly.
    reg.calls.store(0, Ordering::SeqCst);
    reg.fail_on_call.store(usize::MAX, Ordering::SeqCst);
    binding.bind_doorbells(0xc000_0000, &doorbells);
    assert_eq!(binding.mapped_ipa(), Some(0xc000_0000));
    assert_eq!(reg.inner.entries().len(), 3);

    drop(binding);
    assert!(reg.inner.entries().is_empty());
}
