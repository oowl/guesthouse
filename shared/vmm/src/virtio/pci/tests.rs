// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for the VirtIO PCI transport.

use super::*;
use crate::gic::{FakeIrqSink, IrqEvent};
use crate::layout::{GICM_DOORBELL_IPA, MSI_INTID_BASE, RAM_BASE, host_page_size};
use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBus};
use crate::pci::ecam::PciEcamDevice;
use crate::virtio::VIRTIO_COMMON_FEATURES;

struct EchoVirtioBackend {
    shm: Option<VirtioShmRegion>,
    interrupt: Mutex<Option<Arc<VirtioInterrupt>>>,
    resets: AtomicU16,
    in_transition: std::sync::atomic::AtomicUsize,
    max_concurrent: std::sync::atomic::AtomicUsize,
    active: AtomicBool,
    double_activates: std::sync::atomic::AtomicUsize,
    fail_next: AtomicBool,
    failed: AtomicBool,
}

impl EchoVirtioBackend {
    fn new() -> Self {
        Self {
            shm: None,
            interrupt: Mutex::new(None),
            resets: AtomicU16::new(0),
            in_transition: std::sync::atomic::AtomicUsize::new(0),
            max_concurrent: std::sync::atomic::AtomicUsize::new(0),
            active: AtomicBool::new(false),
            double_activates: std::sync::atomic::AtomicUsize::new(0),
            fail_next: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        }
    }
}

impl VirtioDevice for EchoVirtioBackend {
    fn shm_region(&self) -> Option<VirtioShmRegion> {
        self.shm.clone()
    }
    fn device_id(&self) -> u16 {
        4
    }
    fn pci_class(&self) -> u32 {
        0x00_ff_00
    }
    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES
    }
    fn num_queues(&self) -> u16 {
        1
    }
    fn queue_max_size(&self, _q: u16) -> u16 {
        16
    }
    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
    fn activate(&self, ctx: VirtioActivateContext) {
        let cur = self.in_transition.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent.fetch_max(cur, Ordering::AcqRel);
        std::thread::yield_now();
        if self.fail_next.swap(false, Ordering::AcqRel) {
            self.failed.store(true, Ordering::Release);
        } else {
            if self.active.swap(true, Ordering::AcqRel) {
                self.double_activates.fetch_add(1, Ordering::Relaxed);
            }
            *self.interrupt.lock().unwrap() = Some(ctx.interrupt);
        }
        self.in_transition.fetch_sub(1, Ordering::AcqRel);
    }
    fn notify_queue(&self, q: u16) {
        if let Some(ref irq) = *self.interrupt.lock().unwrap() {
            irq.notify_queue(q);
        }
    }
    fn reset(&self) {
        let cur = self.in_transition.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_concurrent.fetch_max(cur, Ordering::AcqRel);
        std::thread::yield_now();
        *self.interrupt.lock().unwrap() = None;
        self.active.store(false, Ordering::Release);
        self.failed.store(false, Ordering::Release);
        self.resets.fetch_add(1, Ordering::Relaxed);
        self.in_transition.fetch_sub(1, Ordering::AcqRel);
    }
    fn needs_reset(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

#[test]
fn shared_memory_cap64_chains_to_eight_gib_bar_and_tracks_relocation() {
    // VirtIO-GPU uses HOST_VISIBLE (1). Preserve other backend IDs too.
    for id in [1, 7] {
        check_shared_memory_cap64(id);
    }
}

fn check_shared_memory_cap64(id: u8) {
    let mem = Arc::new(GuestMemory::new(host_page_size()).unwrap());
    let backing = Arc::new(GuestMemory::new(8 << 30).unwrap());
    let stage2 = Arc::new(crate::mem::FakeStage2Mapper::with_ipa_limit(1 << 48));
    let ptr = backing.host_ptr();
    let mut backend = EchoVirtioBackend::new();
    // SAFETY: GuestMemory owns this entire aligned, shared mapping and
    // supports concurrent guest accesses for the lifetime of the last owner.
    let region = unsafe { VirtioShmRegion::new(id, ptr, backing.size(), backing) };
    backend.shm = Some(region.with_slot(Arc::new(VirtioShmSlot::new(stage2.clone()))));
    let dev =
        VirtioPciDevice::new(PciBdf::new(0, 2, 0), Arc::new(backend), mem, Arc::new(FakeIrqSink::new()));
    let mut cap = dev.config_read(0x34, 1) as u16;
    for expected in [0x40, 0x50, 0x60, 0x74, 0x84] {
        assert_eq!(cap, expected);
        cap = dev.config_read(cap + 1, 1) as u16;
    }
    assert_eq!(cap, 0x94);
    let bytes: Vec<_> = (0..24).map(|i| dev.config_read(cap + i, 1) as u8).collect();
    assert_eq!(&bytes[..8], &[9, 0, 24, 8, 2, id, 0, 0]);
    assert_eq!(&bytes[8..20], &[0; 12]);
    assert_eq!(&bytes[20..24], &2u32.to_le_bytes());
    assert_eq!(
        dev.bar_defs()[1],
        BarDef { index: 2, size: 8 << 30, kind: BarKind::Mem64 { prefetchable: true } }
    );
    let (old, new) = (16 << 30, 32 << 30);
    dev.on_bar_mapped(2, old);
    assert_eq!(stage2.mappings(), [(ptr as usize, old, 8 << 30, true)]);
    dev.on_bar_mapped(2, new);
    dev.on_bar_unmapped(2, old);
    assert_eq!(stage2.mappings(), [(ptr as usize, new, 8 << 30, true)]);
    dev.on_bar_unmapped(2, new);
    assert!(stage2.mappings().is_empty());
    dev.on_bar_mapped(2, old);
    drop(dev);
    assert!(stage2.mappings().is_empty());
}

#[test]
fn virtio_pci_switches_between_legacy_intx_and_msix_and_resets_on_status_zero() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let backend = Arc::new(EchoVirtioBackend::new());
    let bdf = PciBdf::new(0, 2, 0); // swizzled INTA# -> INTID_PCIE_INTA + 2 = 38
    let dev = Arc::new(VirtioPciDevice::new(bdf, backend.clone(), mem, irq.clone()));

    let bus = Arc::new(PciBus::new());
    bus.add_device(dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let mmio64 = bus.mmio64_device();

    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar0_rel = bus.mapped_bar_ipa(bdf, 0).unwrap() - crate::layout::PCIE_MMIO32_BASE;
    let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

    // Walk PCI capability chain starting at 0x34: 0x40(MSIX) -> 0x50 -> 0x60 -> 0x74 -> 0x84 -> 0.
    let cap0 = ecam.read(PciEcamDevice::encode_offset(bdf, 0x34), 1) as u16;
    assert_eq!(cap0, CAP_MSIX_OFF);
    let cap1 = ecam.read(PciEcamDevice::encode_offset(bdf, cap0 + 1), 1) as u16;
    assert_eq!(cap1, CAP_COMMON_OFF);
    let cap2 = ecam.read(PciEcamDevice::encode_offset(bdf, cap1 + 1), 1) as u16;
    assert_eq!(cap2, CAP_NOTIFY_OFF);
    let cap3 = ecam.read(PciEcamDevice::encode_offset(bdf, cap2 + 1), 1) as u16;
    assert_eq!(cap3, CAP_ISR_OFF);
    let cap4 = ecam.read(PciEcamDevice::encode_offset(bdf, cap3 + 1), 1) as u16;
    assert_eq!(cap4, CAP_DEVICE_OFF);
    assert_eq!(ecam.read(PciEcamDevice::encode_offset(bdf, cap4 + 1), 1), 0);

    // Activate device in EDK2 legacy INTx mode (MSI-X disabled).
    mmio64.write(bar4_rel + 0x08, 4, 1);
    mmio64.write(bar4_rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
    mmio64.write(bar4_rel + 0x14, 1, 0x0f);

    mmio64.write(bar4_rel + BAR4_NOTIFY_OFF, 2, 0);
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: 38, level: true }]);
    // Reading ISR_CFG returns 1 and deasserts INTx SPI 38.
    assert_eq!(mmio64.read(bar4_rel + BAR4_ISR_OFF, 1), 1);
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: 38, level: false }]);

    // Now program MSI-X vector 1 and enable MSI-X (Linux path).
    mmio32.write(bar0_rel + 16, 8, GICM_DOORBELL_IPA);
    mmio32.write(bar0_rel + 24, 4, u64::from(MSI_INTID_BASE + 5));
    mmio32.write(bar0_rel + 28, 4, 0); // unmask vector 1
    ecam.write(PciEcamDevice::encode_offset(bdf, CAP_MSIX_OFF + 2), 2, 1 << 15);
    mmio64.write(bar4_rel + 0x16, 2, 0); // queue_select = 0
    mmio64.write(bar4_rel + 0x1a, 2, 1); // queue_msix_vector = 1
    assert_eq!(mmio64.read(bar4_rel + 0x1a, 2), 1);

    mmio64.write(bar4_rel + BAR4_NOTIFY_OFF, 2, 0);
    assert_eq!(
        irq.take_events(),
        vec![IrqEvent::Msi { address: GICM_DOORBELL_IPA, intid: MSI_INTID_BASE + 5 }]
    );

    // STATUS = 0 resets backend and queue vector assignments cleanly.
    mmio64.write(bar4_rel + 0x14, 1, 0);
    assert_eq!(backend.resets.load(Ordering::Relaxed), 1);
    assert_eq!(mmio64.read(bar4_rel + 0x1a, 2), u64::from(VIRTIO_MSI_NO_VECTOR));
}

#[test]
fn enabling_msix_deasserts_pending_legacy_intx_line() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let backend = Arc::new(EchoVirtioBackend::new());
    let bdf = PciBdf::new(0, 1, 0); // swizzled INTA# -> INTID_PCIE_INTA + 1 = 37
    let dev = Arc::new(VirtioPciDevice::new(bdf, backend, mem, irq.clone()));

    let bus = Arc::new(PciBus::new());
    bus.add_device(dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio64 = bus.mmio64_device();

    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

    mmio64.write(bar4_rel + 0x08, 4, 1);
    mmio64.write(bar4_rel + 0x0c, 4, 1);
    mmio64.write(bar4_rel + 0x14, 1, 0x0f);

    // Raise a legacy INTx without clearing ISR_CFG.
    mmio64.write(bar4_rel + BAR4_NOTIFY_OFF, 2, 0);
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: 37, level: true }]);

    // Enabling MSI-X in PCI config space must lower the pending legacy SPI 37 line.
    ecam.write(PciEcamDevice::encode_offset(bdf, CAP_MSIX_OFF + 2), 2, 1 << 15);
    assert_eq!(irq.take_events(), vec![IrqEvent::Spi { intid: 37, level: false }]);
}

#[test]
fn status_zero_waits_for_backend_and_interrupt_reset() {
    use std::time::{Duration, Instant};
    let mem = Arc::new(GuestMemory::new(host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let backend = Arc::new(EchoVirtioBackend::new());
    let dev = VirtioPciDevice::new(PciBdf::new(0, 1, 0), backend.clone(), mem, irq.clone());
    for pci_reset in [false, true] {
        dev.bar_write(4, 0x1c, 2, 1);
        dev.bar_write(4, 0x14, 1, 7);
        dev.bar_write(4, BAR4_NOTIFY_OFF, 2, 0);
        assert_eq!(irq.take_events(), [IrqEvent::Spi { intid: INTID_PCIE_INTA + 1, level: true }]);
        std::thread::scope(|s| {
            // Hold the backend just before it releases the active interrupt.
            let guard = backend.interrupt.lock().unwrap();
            s.spawn(|| if pci_reset { dev.reset() } else { dev.bar_write(4, 0x14, 1, 0) });
            let start = Instant::now();
            while backend.in_transition.load(Ordering::Acquire) == 0 {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            assert_eq!(dev.bar_read(4, 0x14, 1), 7);
            assert_eq!(dev.bar_read(4, 0x14, 4) & 0xff, 7);
            assert_eq!(dev.bar_read(4, 0x1c, 2), 1);
            drop(guard);
        });
        assert_eq!(dev.bar_read(4, 0x14, 1), 0);
        assert_eq!(dev.bar_read(4, 0x1c, 2), 0);
        assert_eq!(dev.bar_read(4, BAR4_ISR_OFF, 1), 0);
        assert_eq!(irq.take_events(), [IrqEvent::Spi { intid: INTID_PCIE_INTA + 1, level: false }]);
    }
}

#[test]
fn virtio_pci_serializes_concurrent_activate_reset_and_sets_needs_reset_on_failure() {
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap());
    let irq = Arc::new(FakeIrqSink::new());
    let backend = Arc::new(EchoVirtioBackend::new());
    backend.fail_next.store(true, Ordering::Release);
    let bdf = PciBdf::new(0, 3, 0);
    let dev = Arc::new(VirtioPciDevice::new(bdf, backend.clone(), mem, irq.clone()));

    let bus = Arc::new(PciBus::new());
    bus.add_device(dev).unwrap();
    let ecam = bus.ecam_device();
    let mmio64 = bus.mmio64_device();
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    let rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - crate::layout::PCIE_MMIO64_BASE;

    // 1. Activation failure sets DEVICE_NEEDS_RESET, raises config IRQ, and blocks re-activate until reset.
    mmio64.write(rel + 0x08, 4, 1);
    mmio64.write(rel + 0x0c, 4, 1);
    mmio64.write(rel + 0x14, 1, 0x0f);
    assert_ne!(mmio64.read(rel + 0x14, 1) as u8 & VIRTIO_STATUS_DEVICE_NEEDS_RESET, 0);
    assert!(!irq.take_events().is_empty());
    assert!(!backend.active.load(Ordering::Acquire));
    mmio64.write(rel + 0x14, 1, 0x0f);
    assert!(!backend.active.load(Ordering::Acquire));

    // Reset clears DEVICE_NEEDS_RESET.
    mmio64.write(rel + 0x14, 1, 0);
    assert_eq!(mmio64.read(rel + 0x14, 1), 0);

    // 2. Hammer concurrent activate / guest reset / bus reset / queue config across 4 threads.
    let threads: Vec<_> = (0..4)
        .map(|tid| {
            let mmio = Arc::clone(&mmio64);
            let b = Arc::clone(&bus);
            std::thread::spawn(move || {
                for i in 0..400u32 {
                    match (tid + i as usize) % 4 {
                        0 => {
                            mmio.write(rel + 0x08, 4, 1);
                            mmio.write(rel + 0x0c, 4, 1);
                            mmio.write(rel + 0x14, 1, 0x0f);
                        }
                        1 => mmio.write(rel + 0x14, 1, 0),
                        2 => {
                            mmio.write(rel + 0x16, 2, 0);
                            mmio.write(rel + 0x18, 2, 16);
                            mmio.write(rel + 0x1c, 2, 1);
                        }
                        _ => b.reset_all(),
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    bus.reset_all();
    assert_eq!(backend.max_concurrent.load(Ordering::Acquire), 1);
    assert_eq!(backend.double_activates.load(Ordering::Acquire), 0);
    assert!(!backend.active.load(Ordering::Acquire));
    assert_eq!(mmio64.read(rel + 0x14, 1), 0);
}
