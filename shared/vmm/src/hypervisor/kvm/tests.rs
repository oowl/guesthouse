// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests (running without `/dev/kvm`) and live `/dev/kvm` integration tests for the
//! Linux KVM hypervisor backend.

use super::clock::ClockOffsetTracker;
use super::ioevent::{
    IoeventEntry, IoeventTracker, KVM_IOEVENTFD_FLAG_DATAMATCH, KVM_IOEVENTFD_FLAG_DEASSIGN,
    KVM_IOEVENTFD_FLAG_PIO, KVM_IOEVENTFD_IOCTL, build_kvm_ioeventfd,
};
use super::irq::{KVM_IRQFD_IOCTL, build_kvm_irqfd, build_kvm_msi};
use super::memory::{
    AS_NORMAL, AS_SMM, KvmStage2Mapper, SlotTable, SmramRelease, build_user_memory_region,
    build_user_memory_region2, compute_normal_low_ram_spans,
};
use super::vm::KvmCaps;
use crate::arch::x86_64::{SmmMemoryController, SmmMemoryLayout};
use crate::error::VmmError;
#[cfg(target_arch = "x86_64")]
use crate::hypervisor::VmClock;
use crate::hypervisor::{IoeventAddr, IoeventDataMatch, MsiMessage};
use crate::mem::GuestMemory;
use crate::os::host_page_size;
#[cfg(target_arch = "x86_64")]
use crate::psci::ExitReason;
use kvm_bindings::{
    KVM_IRQFD_FLAG_DEASSIGN, KVM_IRQFD_FLAG_RESAMPLE, KVM_MEM_GUEST_MEMFD, KVM_MEM_READONLY,
    KVM_MSI_VALID_DEVID,
};
#[cfg(target_arch = "x86_64")]
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Ioctl encoding, SlotTable, IRQ/MSI, ioeventfd, and ClockOffsetTracker tests
// ---------------------------------------------------------------------------

#[test]
fn kvm_ioctl_request_numbers_match_linux_uapi() {
    // `_IOW(0xAE, 0x76, struct kvm_irqfd)` (32 bytes) == 0x4020_AE76
    const EXPECTED_IRQFD: libc::Ioctl = 0x4020_AE76;
    // `_IOW(0xAE, 0x79, struct kvm_ioeventfd)` (64 bytes) == 0x4040_AE79
    const EXPECTED_IOEVENTFD: libc::Ioctl = 0x4040_AE79;
    assert_eq!(KVM_IRQFD_IOCTL, EXPECTED_IRQFD);
    assert_eq!(KVM_IOEVENTFD_IOCTL, EXPECTED_IOEVENTFD);
}

#[test]
fn slot_table_allocates_rejects_overlaps_recycles_and_handles_exhaustion() {
    let page = host_page_size();
    let page_u64 = page as u64;
    let mut table = SlotTable::new(3);

    let s0 = table.allocate(0x1000_0000, 0, 4 * page, 0, None).unwrap();
    assert_eq!(s0.slot_id, 0);
    assert!(!s0.is_readonly());

    // Exact, partial left, partial right, and interior overlaps must fail with `VmmError::Exists`.
    assert_eq!(table.allocate(0x2000_0000, 0, 4 * page, 0, None), Err(VmmError::Exists));
    assert_eq!(table.allocate(0x2000_0000, page_u64, page, 0, None), Err(VmmError::Exists));
    assert_eq!(table.allocate(0x2000_0000, 3 * page_u64, 2 * page, 0, None), Err(VmmError::Exists));

    // Adjacent non-overlapping read-only ROM slot succeeds.
    let s1 = table.allocate(0x3000_0000, 4 * page_u64, 2 * page, KVM_MEM_READONLY, None).unwrap();
    assert_eq!(s1.slot_id, 1);
    assert!(s1.is_readonly());

    let s2 = table.allocate(0x4000_0000, 0x1_0000_0000, 2 * page, 0, None).unwrap();
    assert_eq!(s2.slot_id, 2);

    // Table is now full (max_slots = 3).
    assert_eq!(table.allocate(0x5000_0000, 0x2_0000_0000, page, 0, None), Err(VmmError::NoResources));

    // Releasing slot 1 recycles slot_id = 1 cleanly.
    let released = table.release(4 * page_u64, 2 * page).unwrap();
    assert_eq!(released.slot_id, 1);
    assert_eq!(table.entries().len(), 2);

    let s1_reused = table.allocate(0x6000_0000, 0x2_0000_0000, page, 0, None).unwrap();
    assert_eq!(s1_reused.slot_id, 1);

    // Releasing slot 0 and slot 2 recycles smallest ID (0) first.
    table.release(0, 4 * page).unwrap();
    table.release(0x1_0000_0000, 2 * page).unwrap();
    let reused_zero = table.allocate(0x7000_0000, 0x3_0000_0000, page, 0, None).unwrap();
    assert_eq!(reused_zero.slot_id, 0);
}

#[test]
fn slot_table_enforces_runtime_page_alignment_and_split_guest_memory_spans() {
    // Verify validation across 4 KiB, 16 KiB, and 64 KiB runtime page sizes.
    for page_size in [4096usize, 16384, 65536] {
        let mut t = SlotTable::with_page_size(8, page_size);
        let p64 = page_size as u64;

        // Null pointer and zero size rejected.
        assert!(matches!(t.allocate(0, 0, page_size, 0, None), Err(VmmError::BadArgument(_))));
        assert!(matches!(t.allocate(page_size, 0, 0, 0, None), Err(VmmError::BadArgument(_))));
        // Misaligned host_ptr, gpa, size, and guest_memfd offset rejected.
        assert!(matches!(t.allocate(page_size + 512, 0, page_size, 0, None), Err(VmmError::BadArgument(_))));
        assert!(matches!(t.allocate(page_size, 512, page_size, 0, None), Err(VmmError::BadArgument(_))));
        assert!(matches!(t.allocate(page_size, 0, page_size + 512, 0, None), Err(VmmError::BadArgument(_))));
        assert!(matches!(
            t.allocate(page_size, 0, page_size, KVM_MEM_GUEST_MEMFD, Some((5, 512))),
            Err(VmmError::BadArgument(_))
        ));
        assert!(matches!(
            t.allocate(page_size, 0, page_size, KVM_MEM_GUEST_MEMFD, Some((-1, 0))),
            Err(VmmError::BadArgument(_))
        ));
        // GPA overflow rejected.
        assert!(matches!(
            t.allocate(page_size, u64::MAX - p64 + 1, page_size * 2, 0, None),
            Err(VmmError::BadArgument(_))
        ));
        // Exact page alignment succeeds.
        let ok = t.allocate(page_size * 4, p64 * 2, page_size * 2, 0, None).unwrap();
        assert_eq!(ok.gpa, p64 * 2);
    }

    // Verify split x86_64 GuestMemory low + high spans allocate into two clean slots.
    let p = host_page_size();
    let mem = GuestMemory::new_split(0, 4 * p, 0x1_0000_0000, 7 * p).unwrap();
    let mut table = SlotTable::new(16);
    for span in mem.ram_spans() {
        table.allocate(span.host_ptr as usize, span.gpa, span.size, 0, None).unwrap();
    }
    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[0].gpa, 0);
    assert_eq!(table.entries()[0].size, (4 * p) as u64);
    assert_eq!(table.entries()[1].gpa, 0x1_0000_0000);
    assert_eq!(table.entries()[1].size, (3 * p) as u64);

    // Check region & region2 struct builders (both creation and deletion).
    let entry_gmem =
        table.allocate(0x8000_0000, 0x2_0000_0000, 2 * p, KVM_MEM_READONLY, Some((42, p as u64))).unwrap();
    let reg1 = build_user_memory_region(entry_gmem, false);
    assert_eq!(reg1.slot, entry_gmem.slot_id);
    assert_eq!(reg1.flags, KVM_MEM_READONLY);
    assert_eq!(reg1.guest_phys_addr, 0x2_0000_0000);
    assert_eq!(reg1.memory_size, (2 * p) as u64);
    assert_eq!(reg1.userspace_addr, 0x8000_0000);

    let reg2 = build_user_memory_region2(entry_gmem, false);
    assert_eq!(reg2.slot, entry_gmem.slot_id);
    assert_eq!(reg2.flags, KVM_MEM_READONLY | KVM_MEM_GUEST_MEMFD);
    assert_eq!(reg2.guest_memfd, 42);
    assert_eq!(reg2.guest_memfd_offset, p as u64);

    let del1 = build_user_memory_region(entry_gmem, true);
    assert_eq!(del1.slot, entry_gmem.slot_id);
    assert_eq!(del1.memory_size, 0);
    assert_eq!(del1.flags, 0);
    assert_eq!(del1.userspace_addr, 0);

    let del2 = build_user_memory_region2(entry_gmem, true);
    assert_eq!(del2.slot, entry_gmem.slot_id);
    assert_eq!(del2.memory_size, 0);
    assert_eq!(del2.flags, 0);
    assert_eq!(del2.guest_memfd, 0);
    assert_eq!(del2.guest_memfd_offset, 0);
}

#[test]
fn ram_slots_retain_one_owner_per_span_until_successful_deletion() {
    let page = host_page_size();
    let high_base = 0x1_0000_0000;
    let mem = Arc::new(GuestMemory::new_split(0, page, high_base, 2 * page).unwrap());
    let weak = Arc::downgrade(&mem);
    let mut table = SlotTable::new(2);
    table.map_guest_memory_with(&mem, false, |_| Ok(()), |_| unreachable!()).unwrap();
    drop(mem);
    assert_eq!(weak.strong_count(), 2);
    table.unmap_with(0, page, |_| Ok(())).unwrap();
    assert_eq!(weak.strong_count(), 1);
    assert_eq!(table.unmap_with(high_base, page, |_| Err(VmmError::Busy)), Err(VmmError::Busy));
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.find(high_base, page).unwrap().slot_id, 1);
    assert!(weak.upgrade().is_some());
    table.unmap_with(high_base, page, |_| Ok(())).unwrap();
    assert!(weak.upgrade().is_none());
    assert!(table.entries().is_empty());
}

#[test]
fn rejected_memory_region2_retries_and_tracks_the_legacy_mapping() {
    use crate::hypervisor::Stage2Mapper;

    let page = host_page_size();
    let mem = Arc::new(GuestMemory::new_shm(0, page).unwrap());
    let binding = Some((mem.as_raw_fd(), 0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&calls);
    let mapper = KvmStage2Mapper::with_region_ioctl(2, true, move |entry, delete| {
        log.lock().unwrap().push((entry.guest_memfd, entry.flags, delete));
        if entry.guest_memfd.is_some() {
            return Err(kvm_ioctls::Error::new(libc::EOPNOTSUPP));
        }
        Ok(())
    });
    // SAFETY: The owner retains this whole page and its fd through deletion. The
    // simulated ioctl rejects the fd binding and accepts the writable host mapping.
    unsafe { mapper.map_with_memfd(mem.host_ptr(), 0, page, true, binding, mem.clone()) }.unwrap();
    assert_eq!(mapper.active_slots()[0].guest_memfd, None);
    mapper.unmap(0, page).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [(binding, KVM_MEM_GUEST_MEMFD, false), (None, 0, false), (None, 0, true)]
    );
}

#[test]
fn failed_ram_rollback_preserves_only_the_still_registered_slot() {
    let page = host_page_size();
    let mem = Arc::new(GuestMemory::new_split(0, page, 0x1_0000_0000, 2 * page).unwrap());
    let weak = Arc::downgrade(&mem);
    let mut table = SlotTable::new(2);
    let err = table.map_guest_memory_with(
        &mem,
        false,
        |entry| if entry.gpa == 0 { Ok(()) } else { Err(VmmError::NoResources) },
        |_| Err(VmmError::Busy),
    );
    assert_eq!(err, Err(VmmError::NoResources));
    drop(mem);
    assert_eq!(weak.strong_count(), 1);
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.find(0, page).unwrap().slot_id, 0);
    assert_eq!(table.allocate(page, 0, page, 0, None), Err(VmmError::Exists));
    table.unmap_with(0, page, |_| Ok(())).unwrap();
    assert!(weak.upgrade().is_none());
}

#[test]
fn kvm_msi_and_irqfd_struct_encoding() {
    let msg = MsiMessage::new(0x0018, 0x0000_0001_fee0_1000, 0x4021);
    let with_devid = build_kvm_msi(msg, true);
    assert_eq!(with_devid.address_lo, 0xfee0_1000);
    assert_eq!(with_devid.address_hi, 0x0000_0001);
    assert_eq!(with_devid.data, 0x4021);
    assert_eq!(with_devid.flags, KVM_MSI_VALID_DEVID);
    assert_eq!(with_devid.devid, 0x0018);

    // Without host KVM_CAP_MSI_DEVID, flags and devid stay zero.
    let without_cap = build_kvm_msi(msg, false);
    assert_eq!(without_cap.flags, 0);
    assert_eq!(without_cap.devid, 0);

    // Zero devid never sets KVM_MSI_VALID_DEVID even when supported.
    let zero_devid = build_kvm_msi(MsiMessage::new(0, 0xfee0_0000, 0x22), true);
    assert_eq!(zero_devid.flags, 0);
    assert_eq!(zero_devid.devid, 0);

    // irqfd assign, deassign, resample, and negative-fd rejection.
    let assign = build_kvm_irqfd(9, 12, false, None).unwrap();
    assert_eq!((assign.fd, assign.gsi, assign.flags, assign.resamplefd), (9, 12, 0, 0));

    let deassign = build_kvm_irqfd(9, 12, true, None).unwrap();
    assert_eq!(deassign.flags, KVM_IRQFD_FLAG_DEASSIGN);

    let resample = build_kvm_irqfd(9, 12, false, Some(10)).unwrap();
    assert_eq!(resample.flags, KVM_IRQFD_FLAG_RESAMPLE);
    assert_eq!(resample.resamplefd, 10);

    assert!(matches!(build_kvm_irqfd(-1, 5, false, None), Err(VmmError::BadArgument(_))));
    assert!(matches!(build_kvm_irqfd(9, 5, false, Some(-2)), Err(VmmError::BadArgument(_))));
}

#[test]
fn kvm_ioeventfd_struct_encoding_and_collision_tracking() {
    // MMIO wildcard (Any).
    let mmio_any =
        build_kvm_ioeventfd(7, IoeventAddr::Mmio(0xfe00_1000), IoeventDataMatch::Any, false).unwrap();
    assert_eq!(mmio_any.fd, 7);
    assert_eq!(mmio_any.addr, 0xfe00_1000);
    assert_eq!(mmio_any.len, 0);
    assert_eq!(mmio_any.datamatch, 0);
    assert_eq!(mmio_any.flags, 0);

    // MMIO 32-bit datamatch + deassign.
    let mmio_u32 =
        build_kvm_ioeventfd(8, IoeventAddr::Mmio(0xfe00_2000), IoeventDataMatch::U32(0xdead_beef), true)
            .unwrap();
    assert_eq!(mmio_u32.len, 4);
    assert_eq!(mmio_u32.datamatch, 0xdead_beef);
    assert_eq!(mmio_u32.flags, KVM_IOEVENTFD_FLAG_DATAMATCH | KVM_IOEVENTFD_FLAG_DEASSIGN);

    // MMIO 64-bit datamatch.
    let mmio_u64 = build_kvm_ioeventfd(
        9,
        IoeventAddr::Mmio(0xfe00_3000),
        IoeventDataMatch::U64(0x0102_0304_0506_0708),
        false,
    )
    .unwrap();
    assert_eq!(mmio_u64.len, 8);
    assert_eq!(mmio_u64.datamatch, 0x0102_0304_0506_0708);
    assert_eq!(mmio_u64.flags, KVM_IOEVENTFD_FLAG_DATAMATCH);

    // PIO wildcard and 32-bit datamatch; PIO 64-bit datamatch and negative fd rejected.
    let pio_any = build_kvm_ioeventfd(11, IoeventAddr::Pio(0x03f8), IoeventDataMatch::Any, false).unwrap();
    assert_eq!(pio_any.addr, 0x03f8);
    assert_eq!(pio_any.len, 0);
    assert_eq!(pio_any.flags, KVM_IOEVENTFD_FLAG_PIO);

    let pio_u32 =
        build_kvm_ioeventfd(12, IoeventAddr::Pio(0x0064), IoeventDataMatch::U32(0xfe), false).unwrap();
    assert_eq!(pio_u32.len, 4);
    assert_eq!(pio_u32.datamatch, 0xfe);
    assert_eq!(pio_u32.flags, KVM_IOEVENTFD_FLAG_PIO | KVM_IOEVENTFD_FLAG_DATAMATCH);

    assert!(matches!(
        build_kvm_ioeventfd(12, IoeventAddr::Pio(0x0064), IoeventDataMatch::U64(1), false),
        Err(VmmError::BadArgument(_))
    ));
    assert!(matches!(
        build_kvm_ioeventfd(-1, IoeventAddr::Mmio(0x1000), IoeventDataMatch::Any, false),
        Err(VmmError::BadArgument(_))
    ));

    // Collision tracking: distinct datamatch values on one doorbell address coexist cleanly,
    // while duplicates and wildcard collisions return `VmmError::Exists`.
    let mut tracker = IoeventTracker::new();
    let q0 = IoeventEntry { fd: 10, addr: IoeventAddr::Mmio(0x1000), datamatch: IoeventDataMatch::U32(0) };
    let q1 = IoeventEntry { fd: 11, addr: IoeventAddr::Mmio(0x1000), datamatch: IoeventDataMatch::U32(1) };
    let q0_dup =
        IoeventEntry { fd: 12, addr: IoeventAddr::Mmio(0x1000), datamatch: IoeventDataMatch::U32(0) };
    let q_any = IoeventEntry { fd: 13, addr: IoeventAddr::Mmio(0x1000), datamatch: IoeventDataMatch::Any };
    let pio_same_num =
        IoeventEntry { fd: 14, addr: IoeventAddr::Pio(0x1000), datamatch: IoeventDataMatch::Any };

    tracker.insert(q0).unwrap();
    tracker.insert(q1).unwrap();
    tracker.insert(pio_same_num).unwrap();
    assert_eq!(tracker.insert(q0), Err(VmmError::Exists));
    assert_eq!(tracker.insert(q0_dup), Err(VmmError::Exists));
    assert_eq!(tracker.insert(q_any), Err(VmmError::Exists));

    tracker.remove(q0).unwrap();
    assert!(matches!(tracker.remove(q0), Err(VmmError::BadArgument(_))));
    tracker.insert(q0_dup).unwrap();
    assert_eq!(tracker.entries().len(), 3);
}

#[test]
fn clock_offset_tracker_tracks_multi_cycle_pauses_without_drift() {
    // Boot at host = 1_000_000 ns (guest = 0 -> offset = 1_000_000).
    let tracker = ClockOffsetTracker::new(1_000_000);
    assert_eq!(tracker.clock_offset(), 1_000_000);
    assert_eq!(tracker.total_paused_ns(), 0);
    assert!(!tracker.is_paused());

    // Guest runs for 500_000 ns -> host = 1_500_000, guest = 500_000.
    tracker.record_pause(500_000, 1_500_000);
    assert!(tracker.is_paused());
    assert_eq!(tracker.last_paused_guest_ns(), 500_000);

    // Paused for 2_000_000 ns -> resume at host = 3_500_000 with guest restored to 500_000.
    let delta1 = tracker.record_resume(500_000, 3_500_000);
    assert_eq!(delta1, 2_000_000);
    assert!(!tracker.is_paused());
    assert_eq!(tracker.clock_offset(), 3_000_000);
    assert_eq!(tracker.total_paused_ns(), 2_000_000);

    // Second cycle: guest runs another 250_000 ns (host = 3_750_000, guest = 750_000),
    // paused for 1_000_000 ns (resume at host = 4_750_000).
    tracker.record_pause(750_000, 3_750_000);
    let delta2 = tracker.record_resume(750_000, 4_750_000);
    assert_eq!(delta2, 1_000_000);
    assert_eq!(tracker.clock_offset(), 4_000_000);
    assert_eq!(tracker.total_paused_ns(), 3_000_000);
}

// ---------------------------------------------------------------------------
// x86_64 vCPU affinity, StartGate, pause/cont barrier, and exit propagation
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[test]
fn pit_routes_to_the_pic_and_the_madt_irq0_override() {
    use crate::arch::x86_64::{X86AcpiConfig, build_x86_acpi_tables};
    use kvm_bindings::{KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER};

    let acpi = build_x86_acpi_tables(&X86AcpiConfig {
        num_cpus: 1,
        low_ram_size: 128 << 20,
        high_ram_size: 0,
        tpm_enabled: false,
        smm_enabled: false,
        pci_mmio64_base: 256 << 30,
        pci_mmio64_size: 512 << 30,
        vmbus: None,
    });
    let madt = acpi.tables.windows(4).position(|w| w == b"APIC").unwrap();
    let iso = madt + 44 + 8 + 12; // Header, one LAPIC, IOAPIC.
    assert_eq!(&acpi.tables[iso..iso + 4], &[2, 10, 0, 0]);
    let pit_pin = u32::from_le_bytes(acpi.tables[iso + 4..iso + 8].try_into().unwrap());
    assert_eq!(pit_pin, 2);

    let routes = super::irq::build_x86_irq_routing(&[]).unwrap();
    let mut pit = Vec::new();
    for route in routes.as_slice() {
        assert_eq!(route.type_, KVM_IRQ_ROUTING_IRQCHIP);
        assert_ne!(route.gsi, 2);
        // SAFETY: Checked the routing type above.
        let pin = unsafe { route.u.irqchip };
        if route.gsi == 0 {
            pit.push((pin.irqchip, pin.pin));
        } else if pin.irqchip == KVM_IRQCHIP_IOAPIC {
            assert_ne!(pin.pin, pit_pin);
        }
    }
    assert_eq!(pit, [(KVM_IRQCHIP_IOAPIC, pit_pin), (KVM_IRQCHIP_PIC_MASTER, 0)]);
}

mod smm;
#[cfg(target_arch = "x86_64")]
mod x86_vcpu_unit_tests;
// ---------------------------------------------------------------------------
// Live `/dev/kvm` integration tests (skipped cleanly when `/dev/kvm` is absent)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
mod hyperv_tests;
#[cfg(target_arch = "x86_64")]
mod live_kvm_tests;
