// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What system management mode sees of the memory, and what a change of it does.

use super::*;

#[test]
fn full_smm_needs_x86_smm_and_two_address_spaces() {
    for (x86_smm, multi_address_space, expected) in
        [(false, 2, false), (true, 0, false), (true, 1, false), (true, 2, true), (true, 3, true)]
    {
        let caps = KvmCaps { x86_smm, multi_address_space, ..Default::default() };
        assert_eq!(caps.supports_full_smm(), expected);
    }
}

#[test]
fn normal_low_ram_spans_follow_aseg_and_tseg_visibility() {
    const MIB: u64 = 1 << 20;
    const LOW: u64 = 64 * MIB;
    let spans = |layout: &SmmMemoryLayout| compute_normal_low_ram_spans(0, LOW, layout);
    let mut layout = SmmMemoryLayout::default();
    assert_eq!(spans(&layout), [(0, LOW)]);
    layout.smram_enabled = true;
    assert_eq!(spans(&layout), [(0, 0xa0000), (0xc0000, LOW - 0xc0000)]);
    for size in [MIB, 2 * MIB, 8 * MIB, 16 * MIB] {
        layout.tseg_size = size;
        layout.tseg_base = LOW - size;
        layout.smram_enabled = false;
        assert_eq!(spans(&layout), [(0, LOW)]);
        layout.smram_enabled = true;
        layout.aseg_visible_normal = false;
        assert_eq!(spans(&layout), [(0, 0xa0000), (0xc0000, LOW - size - 0xc0000)]);
        layout.aseg_visible_normal = true; // D_OPEN reopens ASEG independently.
        assert_eq!(spans(&layout), [(0, LOW - size)]);
    }
    layout.tseg_visible_normal = true;
    assert_eq!(spans(&layout), [(0, LOW)]);

    // Clip ASEG at a nonzero RAM base and merge overlapping hidden windows.
    layout.aseg_visible_normal = false;
    assert_eq!(compute_normal_low_ram_spans(0xb0000, 0x30000, &layout), [(0xc0000, 0x20000)]);
    layout.tseg_visible_normal = false;
    layout.tseg_base = 0x90000;
    layout.tseg_size = 0x20000;
    assert_eq!(spans(&layout), [(0, 0x90000), (0xc0000, LOW - 0xc0000)]);
}

#[test]
fn invalid_tseg_never_changes_ram_slots() {
    let p = host_page_size() as u64;
    let mem = Arc::new(GuestMemory::new_shm(0, 4 << 20).unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let mapper = KvmStage2Mapper::with_region_ioctl(8, false, move |_, _| {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let original = mapper.active_slots();
    for (tseg_base, tseg_size) in [
        (0xc0001, p),
        (0xc0000, p + 1),
        (0, p),
        (0xa0000, p),
        (0xc0000, mem.end_ipa()),
        (mem.end_ipa(), p),
        (u64::MAX - p + 1, p),
    ] {
        let layout = SmmMemoryLayout { smram_enabled: true, tseg_base, tseg_size, ..Default::default() };
        assert!(matches!(mapper.apply_smm_memory_map(&layout), Err(VmmError::BadArgument(_))));
        assert_eq!(mapper.active_slots(), original);
        assert_eq!(calls.load(Ordering::Relaxed), original.len());
        assert_eq!(mem.checked_offset(0, mem.size()), Some(0));
    }
}

#[test]
fn slot_ids_overlap_checks_and_capacity_are_per_address_space() {
    let p = host_page_size();
    let mut table = SlotTable::new(2);
    for as_id in [AS_NORMAL, AS_SMM] {
        let first = table.allocate_in(as_id, p, 0, p, 0, None).unwrap();
        assert_eq!(first.slot_id, 0);
        assert_eq!(table.allocate_in(as_id, 2 * p, 0, p, 0, None), Err(VmmError::Exists));
        let next = table.allocate_in(as_id, 2 * p, p as u64, p, 0, None).unwrap();
        assert_eq!(next.slot_id, 1);
        assert_eq!(table.allocate_in(as_id, 3 * p, (2 * p) as u64, p, 0, None), Err(VmmError::NoResources));
        for delete in [false, true] {
            let expected = 1 | (u32::from(as_id) << 16);
            assert_eq!(build_user_memory_region(next, delete).slot, expected);
            assert_eq!(build_user_memory_region2(next, delete).slot, expected);
        }
    }
    assert_eq!(table.remove_slot_id(0x10000).unwrap().as_id, AS_SMM);
    assert_eq!(table.find(0, p).unwrap().as_id, AS_NORMAL);
    assert_eq!(table.allocate_in(AS_SMM, p, 0, p, 0, None).unwrap().slot_id, 0);
    assert_eq!(SlotTable::new(u32::MAX).max_slots(), 1 << 16);
}

#[test]
fn smm_visibility_toggles_only_the_window_slot_and_orders_dma_checks() {
    const LOW: usize = 4 << 20;
    const TSEG: u64 = 3 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&calls);
    let ram = Arc::clone(&mem);
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
        let aseg_blocked = ram.resolve_slices(0xa0000, 1).is_none();
        let tseg_blocked = ram.read_u32_le(TSEG).is_none();
        if entry.as_id == AS_NORMAL {
            log.lock().unwrap().push((entry, delete, aseg_blocked, tseg_blocked));
        }
        Ok(())
    });
    let take_calls = || std::mem::take(&mut *calls.lock().unwrap());
    let close_aseg = SmmMemoryLayout { smram_enabled: true, ..Default::default() };
    mapper.map_guest_memory(&mem).unwrap();
    mapper.apply_smm_memory_map(&close_aseg).unwrap();
    assert_eq!(mapper.active_slots().len(), 1);
    assert_eq!(mem.checked_offset(0, LOW), Some(0));
    mapper.unmap_guest_memory(&mem).unwrap();

    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let initial = mapper.active_slots();
    assert_eq!(
        initial.iter().map(|s| (s.as_id, s.gpa, s.end())).collect::<Vec<_>>(),
        [
            (AS_NORMAL, 0, 0xa0000),
            (AS_NORMAL, 0xa0000, 0xc0000),
            (AS_NORMAL, 0xc0000, LOW as u64),
            (AS_SMM, 0, LOW as u64),
        ]
    );
    take_calls();
    let aseg = initial[1];
    mapper.apply_smm_memory_map(&close_aseg).unwrap();
    assert_eq!(take_calls(), [(aseg, true, true, false)]);
    assert_eq!(mem.write_u32_le(0x9ffff, 1), None);
    mapper.apply_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    assert_eq!(take_calls(), [(aseg, false, true, false)]);
    assert_eq!(mem.write_u32_le(0x9ffff, 1), Some(()));

    // Enabling TSEG while open splits the tail once. Only the two SMRAM slots
    // may change on subsequent writes of the visibility bits.
    let open = SmmMemoryLayout {
        smram_enabled: true,
        aseg_visible_normal: true,
        tseg_base: TSEG,
        tseg_size: LOW as u64 - TSEG,
        tseg_visible_normal: true,
        ..Default::default()
    };
    mapper.apply_smm_memory_map(&open).unwrap();
    let split = take_calls();
    assert_eq!(split.len(), 3);
    assert_eq!(split[0], (initial[2], true, false, false));
    let middle = split[1].0;
    let tseg = split[2].0;
    assert_eq!((middle.gpa, middle.end()), (0xc0000, TSEG));
    assert_eq!((tseg.gpa, tseg.end()), (TSEG, LOW as u64));
    let pauses = Arc::new(AtomicUsize::new(0));
    let pause_counter = Arc::clone(&pauses);
    let resume_counter = Arc::clone(&pauses);
    mapper.set_quiesce_hooks(
        Arc::new(move || {
            assert_eq!(pause_counter.fetch_add(1, Ordering::AcqRel) % 2, 0);
            Ok(())
        }),
        Arc::new(move || {
            assert_eq!(resume_counter.fetch_add(1, Ordering::AcqRel) % 2, 1);
            Ok(())
        }),
    );
    let close_tseg = SmmMemoryLayout { tseg_visible_normal: false, ..open };
    mapper.apply_smm_memory_map(&close_tseg).unwrap();
    assert_eq!(take_calls(), [(tseg, true, false, true)]);
    assert_eq!(mem.discard_range(TSEG - 1, 2), None);
    assert_eq!(mem.read_u32_le(TSEG - 4), Some(0));
    mapper.apply_smm_memory_map(&open).unwrap();
    assert_eq!(take_calls(), [(tseg, false, false, true)]);
    assert_eq!(mem.read_u32_le(TSEG), Some(0));

    mapper.apply_smm_memory_map(&close_tseg).unwrap();
    take_calls();
    mapper.apply_smm_memory_map(&SmmMemoryLayout { aseg_visible_normal: false, ..open }).unwrap();
    let switched = take_calls();
    assert_eq!(switched.len(), 2);
    assert_eq!(switched[0], (aseg, true, true, true));
    assert_eq!(switched[1].0.gpa, TSEG);
    assert_eq!((switched[1].1, switched[1].2, switched[1].3), (false, true, true));
    assert_eq!(mem.read_u32_le(0xa0000), None);
    assert_eq!(mem.read_u32_le(TSEG), Some(0));
    let slots = mapper.active_slots();
    for untouched in [initial[0], middle] {
        assert!(slots.contains(&untouched));
    }
}

#[test]
fn smram_closure_drains_inflight_dma_before_changing_slots() {
    use std::sync::mpsc;
    use std::time::Instant;

    const TIMEOUT: Duration = Duration::from_secs(2);
    let mem = Arc::new(GuestMemory::new_shm(0, 4 << 20).unwrap());
    let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(())));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let open = SmmMemoryLayout {
        smram_enabled: true,
        aseg_visible_normal: true,
        tseg_base: 3 << 20,
        tseg_size: 1 << 20,
        tseg_visible_normal: true,
        ..Default::default()
    };
    mapper.apply_smm_memory_map(&open).unwrap();
    let aseg = SmmMemoryLayout { aseg_visible_normal: false, ..open };
    let tseg = SmmMemoryLayout { tseg_visible_normal: false, ..open };
    let larger = SmmMemoryLayout { tseg_base: 2 << 20, tseg_size: 2 << 20, ..tseg };

    for (layout, gpa) in [(aseg, 0xa0000), (tseg, tseg.tseg_base), (larger, larger.tseg_base)] {
        let slots = mapper.active_slots();
        let dma = mem.begin_dma();
        let queued = mem.begin_owned_dma();
        assert!(mem.resolve_slices(gpa, 512).is_some());
        let (tx, rx) = mpsc::channel();
        let worker = mapper.clone();
        let close = thread::spawn(move || tx.send(worker.apply_smm_memory_map(&layout)).unwrap());

        // Synchronize on the actual drain, never a sleep or a presumed I/O duration.
        let deadline = Instant::now() + TIMEOUT;
        while !mem.dma_drain_pending() {
            assert!(!close.is_finished() && Instant::now() < deadline, "missing DMA drain at {gpa:#x}");
            thread::yield_now();
        }
        assert!(mem.resolve_slices(gpa, 512).is_none());
        assert!(mem.resolve_slices(gpa - 1, 2).is_none());
        assert!(mem.resolve_slices(0, 512).is_some());
        assert_eq!(mapper.active_slots(), slots);
        drop(dma);
        assert!(mem.dma_drain_pending());
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(queued);
        rx.recv_timeout(TIMEOUT).expect("last guard must wake the mapper").unwrap();
        close.join().unwrap();
        assert!(!mem.dma_drain_pending());
        assert!(mem.resolve_slices(gpa, 512).is_none());
        assert!(!mapper.active_slots().iter().any(|s| s.as_id == AS_NORMAL && s.gpa <= gpa && gpa < s.end()));
    }
}

#[test]
fn q35_quiesces_only_for_tseg_boundary_changes() {
    use crate::arch::x86_64::{NoopSmiInjector, Q35HostBridge, SmmCoordinator};
    use crate::pci::PciDevice;

    const LOW: usize = 32 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
        if entry.as_id == AS_NORMAL {
            log.lock().unwrap().push((entry.gpa, entry.size, delete));
        }
        Ok(())
    }));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let pause = count.clone();
    let resume = count.clone();
    mapper.set_quiesce_hooks(
        Arc::new(move || {
            assert_eq!(pause.fetch_add(1, Ordering::AcqRel) % 2, 0);
            Ok(())
        }),
        Arc::new(move || {
            assert_eq!(resume.fetch_add(1, Ordering::AcqRel) % 2, 1);
            Ok(())
        }),
    );
    let smm = Arc::new(SmmCoordinator::new(mapper, Arc::new(NoopSmiInjector), LOW as u64));
    let mch = Q35HostBridge::new_with_smm(smm.clone());
    mch.config_write(0x9d, 1, 0x48); // G_SMRAME | D_OPEN, T_EN still clear.
    assert_eq!(count.load(Ordering::Acquire), 2);
    let take_calls = || std::mem::take(&mut *calls.lock().unwrap());
    take_calls();
    for enabled in [true, false] {
        mch.config_write(0x9e, 1, u64::from(enabled));
        assert_eq!(take_calls(), [(31 << 20, 1 << 20, enabled)]);
        assert_eq!(mch.config_read(0xac, 4), 31 << 20);
        assert_eq!(smm.current_layout().tseg_visible_normal, !enabled);
        assert_eq!(mem.resolve_slices(31 << 20, 1).is_none(), enabled);
    }
    mch.config_write(0x9d, 1, 0x08);
    mch.config_write(0x9d, 1, 0x48);
    assert_eq!(take_calls(), [(0xa0000, 0x20000, true), (0xa0000, 0x20000, false)]);
    assert_eq!(count.load(Ordering::Acquire), 10);

    mch.config_write(0x9e, 1, 0x02); // 2 MiB while open
    assert_eq!(count.load(Ordering::Acquire), 12);
    mch.config_write(0x50, 2, 4); // EXT_TSEG_MBYTES isn't selected yet.
    assert_eq!(count.load(Ordering::Acquire), 12);
    mch.config_write(0x9e, 1, 0x06);
    assert_eq!(mch.config_read(0xac, 4), 28 << 20);
    assert_eq!(count.load(Ordering::Acquire), 14);
    mch.config_write(0x50, 2, 3);
    assert_eq!(mch.config_read(0xac, 4), 29 << 20);
    assert_eq!(count.load(Ordering::Acquire), 16);
}

#[test]
fn smm_reconfiguration_preserves_smm_high_ram_rom_and_bars() {
    const LOW: usize = 32 << 20;
    const HIGH: u64 = 1 << 32;
    const ROM: u64 = 0xff00_0000;
    let p = host_page_size();
    let mem = Arc::new(GuestMemory::new_split(0, LOW, HIGH, LOW + p).unwrap());
    let mut table = SlotTable::new(8);
    table.map_guest_memory_with(&mem, true, |_| Ok(()), |_| unreachable!()).unwrap();
    let smm_low = table.find_in(AS_SMM, 0, LOW).unwrap();
    assert_eq!(smm_low.host_ptr, table.find(0, 0xa0000).unwrap().host_ptr);
    for as_id in [AS_NORMAL, AS_SMM] {
        assert_eq!(table.find_in(as_id, HIGH, p).unwrap().host_ptr, mem.host_ptr() as usize + LOW);
    }

    let rom = Arc::new(GuestMemory::new_shm(ROM, p).unwrap());
    let weak_rom = Arc::downgrade(&rom);
    table.map_rom_with((rom.host_ptr(), ROM, p), rom, true, |_| Ok(()), |_| unreachable!()).unwrap();
    assert_eq!(weak_rom.strong_count(), 2);
    for as_id in [AS_NORMAL, AS_SMM] {
        assert!(table.find_in(as_id, ROM, p).unwrap().is_readonly());
    }
    table.allocate(p, 0xf000_0000, p, 0, None).unwrap();
    let untouched = table
        .entries()
        .iter()
        .copied()
        .filter(|s| (s.as_id == AS_NORMAL && s.gpa == 0) || s.gpa >= LOW as u64)
        .collect::<Vec<_>>();
    let check_low = |entry: super::super::SlotEntry| {
        assert!(entry.end() <= LOW as u64);
        if entry.as_id == AS_NORMAL {
            assert!(entry.gpa >= 0xa0000);
            assert_eq!(entry.host_ptr, mem.host_ptr() as usize + entry.gpa as usize);
        }
        Ok(())
    };
    let closed = SmmMemoryLayout {
        smram_enabled: true,
        tseg_base: 24 << 20,
        tseg_size: 8 << 20,
        ..Default::default()
    };
    table.apply_smm_memory_map_with(&mem, &closed, SmramRelease::CopyBack, check_low, check_low).unwrap();
    assert!(table.find(0, 0xa0000).is_ok());
    assert!(table.find(0xc0000, (24 << 20) - 0xc0000).is_ok());
    assert!(table.find_in(AS_SMM, 0xa0000, 0x20000).is_ok());
    assert!(table.find_in(AS_SMM, 24 << 20, 8 << 20).is_ok());
    assert_ne!(table.find_in(AS_SMM, 0xa0000, 0x20000).unwrap().host_ptr, mem.host_ptr() as usize + 0xa0000);
    assert_ne!(
        table.find_in(AS_SMM, 24 << 20, 8 << 20).unwrap().host_ptr,
        mem.host_ptr() as usize + (24 << 20)
    );
    table
        .apply_smm_memory_map_with(
            &mem,
            &closed,
            SmramRelease::CopyBack,
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
    // A BAR in hidden ASEG must block reopening before any kernel changes.
    let open = SmmMemoryLayout::default();
    let bar = table.allocate(p, 0xa0000, p, 0, None).unwrap();
    let original = table.entries().to_vec();
    assert_eq!(
        table
            .apply_smm_memory_map_with(
                &mem,
                &open,
                SmramRelease::CopyBack,
                |_| unreachable!(),
                |_| unreachable!()
            )
            .map_err(|e| e.cause),
        Err(VmmError::Exists)
    );
    assert_eq!(table.entries(), original);
    assert_eq!(table.release(0xa0000, p).unwrap(), bar);
    table.apply_smm_memory_map_with(&mem, &open, SmramRelease::CopyBack, check_low, check_low).unwrap();
    assert!(table.find(0xa0000, 0x20000).is_ok());
    assert!(table.find(0xc0000, LOW - 0xc0000).is_ok());
    assert_eq!(table.find_in(AS_SMM, 0, LOW).unwrap().host_ptr, smm_low.host_ptr);
    assert!(untouched.iter().all(|slot| table.entries().contains(slot)));

    // Remove the split layout directly and retry a failed ROM deletion with its owner intact.
    table.apply_smm_memory_map_with(&mem, &closed, SmramRelease::CopyBack, check_low, check_low).unwrap();
    table.unmap_guest_memory_with(&mem, |_| Ok(())).unwrap();
    assert_eq!(Arc::strong_count(&mem), 1);
    assert_eq!(
        table.unmap_with(ROM, p, |s| if s.as_id == AS_NORMAL { Err(VmmError::Busy) } else { Ok(()) }),
        Err(VmmError::Busy)
    );
    assert_eq!(weak_rom.strong_count(), 1);
    table.unmap_with(ROM, p, |_| Ok(())).unwrap();
    assert!(weak_rom.upgrade().is_none());
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].gpa, 0xf000_0000);
}

#[test]
fn dual_ram_rollback_keeps_the_failed_smm_unmap_owned_and_retryable() {
    let p = host_page_size();
    let mem = Arc::new(GuestMemory::new_split(0, p, 1 << 32, 2 * p).unwrap());
    let mut table = SlotTable::new(2);
    let err = table.map_guest_memory_with(
        &mem,
        true,
        |entry| if entry.encoded_slot() == 0x10001 { Err(VmmError::NoResources) } else { Ok(()) },
        |entry| if entry.as_id == AS_SMM { Err(VmmError::Busy) } else { Ok(()) },
    );
    assert_eq!(err, Err(VmmError::NoResources));
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].encoded_slot(), 0x10000);
    assert_eq!(Arc::strong_count(&mem), 2);
    table.unmap_guest_memory_with(&mem, |_| Ok(())).unwrap();
    assert_eq!(Arc::strong_count(&mem), 1);
}

#[test]
fn tseg_resize_quiesces_peers_and_restores_dma_after_rollback() {
    const LOW: usize = 4 << 20;
    const TSEG: u64 = 3 << 20;
    let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
    let paused = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::clone(&paused);
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&events);
    let ram = Arc::clone(&mem);
    let fail_delete = AtomicBool::new(true);
    let fail_register = AtomicBool::new(true);
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
        log.lock().unwrap().push((
            entry.as_id,
            entry.gpa,
            delete,
            pause_flag.load(Ordering::Acquire),
            ram.checked_offset(0xa0000, 1).is_none(),
            ram.checked_offset(TSEG, 1).is_none(),
        ));
        if entry.as_id == AS_NORMAL
            && delete
            && entry.gpa == 0xc0000
            && fail_delete.swap(false, Ordering::AcqRel)
        {
            return Err(kvm_ioctls::Error::new(libc::EIO));
        }
        if entry.as_id == AS_NORMAL
            && !delete
            && entry.end() == TSEG
            && fail_register.swap(false, Ordering::AcqRel)
        {
            return Err(kvm_ioctls::Error::new(libc::ENOSPC));
        }
        Ok(())
    });
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let original = mapper.active_slots();
    events.lock().unwrap().clear();
    let take_quiesced_calls = || {
        let calls = std::mem::take(&mut *events.lock().unwrap());
        calls
            .into_iter()
            .filter_map(|(as_id, gpa, delete, paused, aseg_blocked, tseg_blocked)| {
                assert!(paused && aseg_blocked && tseg_blocked, "unsafe transition at GPA {gpa:#x}");
                (as_id == AS_NORMAL).then_some((gpa, delete))
            })
            .collect::<Vec<_>>()
    };
    let closed = SmmMemoryLayout {
        smram_enabled: true,
        tseg_base: TSEG,
        tseg_size: LOW as u64 - TSEG,
        ..Default::default()
    };
    mapper.set_quiesce_hooks(Arc::new(|| Err(VmmError::Busy)), Arc::new(|| unreachable!()));
    assert_eq!(mapper.apply_smm_memory_map(&closed), Err(VmmError::Busy));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(mem.checked_offset(0, LOW), Some(0));

    let pause = Arc::clone(&paused);
    let resume = Arc::clone(&paused);
    mapper.set_quiesce_hooks(
        Arc::new(move || {
            assert!(!pause.swap(true, Ordering::AcqRel));
            Ok(())
        }),
        Arc::new(move || {
            assert!(resume.swap(false, Ordering::AcqRel));
            Ok(())
        }),
    );
    assert_eq!(mapper.apply_smm_memory_map(&closed), Err(VmmError::Os(libc::EIO)));
    assert_eq!(take_quiesced_calls(), [(0xa0000, true), (0xc0000, true), (0xa0000, false)]);
    assert!(!paused.load(Ordering::Acquire));
    assert_eq!(mapper.active_slots(), original);
    assert_eq!(mem.checked_offset(0, LOW), Some(0));
    assert_eq!(mapper.apply_smm_memory_map(&closed), Err(VmmError::NoResources));
    assert_eq!(
        take_quiesced_calls(),
        [(0xa0000, true), (0xc0000, true), (0xc0000, false), (0xc0000, false), (0xa0000, false)]
    );
    assert!(!paused.load(Ordering::Acquire));
    assert!(!mapper.is_poisoned());
    assert_eq!(mapper.active_slots(), original);
    assert_eq!(mem.checked_offset(0, LOW), Some(0));
    mapper.apply_smm_memory_map(&closed).unwrap();
    assert_eq!(take_quiesced_calls(), [(0xa0000, true), (0xc0000, true), (0xc0000, false)]);
    assert!(!paused.load(Ordering::Acquire));
    assert_eq!(mem.checked_offset(0xa0000, 1), None);
    assert_eq!(mem.checked_offset(TSEG, 1), None);

    // Shrinking a closed TSEG must not release its old prefix early.
    let smaller = SmmMemoryLayout { tseg_base: TSEG + (1 << 19), tseg_size: 1 << 19, ..closed };
    mapper.apply_smm_memory_map(&smaller).unwrap();
    assert_eq!(take_quiesced_calls(), [(0xc0000, true), (0xc0000, false)]);
    assert_eq!(mem.checked_offset(TSEG, 1), Some(TSEG as usize));
    assert_eq!(mem.checked_offset(smaller.tseg_base, 1), None);
    assert!(!paused.load(Ordering::Acquire));
}

#[test]
fn smm_incomplete_rollback_poison_is_fatal_and_keeps_peers_parked() {
    const LOW: usize = 4 << 20;
    const TSEG: u64 = 3 << 20;
    const MESSAGE: &str = "KVM SMM memory rollback failed; RAM mapping incomplete";
    for fail_restore in [true, false] {
        let mem = Arc::new(GuestMemory::new_shm(0, LOW).unwrap());
        let fault = Arc::new(AtomicBool::new(false));
        let fail = Arc::clone(&fault);
        let mapper = Arc::new(KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
            if fail.load(Ordering::Acquire) {
                // Either the original tail cannot be restored after a failed registration,
                // or the first new slot cannot be removed after the second one fails.
                let reject = if fail_restore {
                    entry.as_id == AS_NORMAL && !delete && entry.gpa == 0xc0000
                } else {
                    entry.as_id == AS_NORMAL
                        && ((!delete && entry.gpa == TSEG) || (delete && entry.end() == TSEG))
                };
                if reject {
                    return Err(kvm_ioctls::Error::new(libc::EIO));
                }
            }
            Ok(())
        }));
        mapper.map_guest_memory_with_smm(&mem, true).unwrap();
        let original = mapper.active_slots();
        let fatal = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&fatal);
        let weak = Arc::downgrade(&mapper);
        mapper.set_on_fatal(Arc::new(move |message| {
            let mapper = weak.upgrade().unwrap();
            assert!(mapper.is_poisoned());
            assert!(!mapper.active_slots().is_empty());
            log.lock().unwrap().push(message);
        }));
        mapper.set_quiesce_hooks(Arc::new(|| Ok(())), Arc::new(|| panic!("resuming incomplete RAM")));
        let layout = SmmMemoryLayout {
            smram_enabled: true,
            tseg_base: TSEG,
            tseg_size: LOW as u64 - TSEG,
            tseg_visible_normal: !fail_restore,
            ..Default::default()
        };
        fault.store(true, Ordering::Release);
        assert_eq!(mapper.apply_smm_memory_map(&layout), Err(VmmError::hypervisor(MESSAGE)));
        assert!(mapper.is_poisoned());
        assert_eq!(mapper.apply_smm_memory_map(&layout), Err(VmmError::IllegalGuestState));
        assert_eq!(*fatal.lock().unwrap(), [MESSAGE]);
        assert_eq!(mem.checked_offset(0xa0000, 1), None);
        if fail_restore {
            assert_eq!(mem.checked_offset(TSEG, 1), None);
        }
        let slots = mapper.active_slots();
        assert!(slots.contains(&original[0]));
        if fail_restore {
            assert!(slots.contains(&original[3]));
        }
        assert!(!slots.contains(&original[2]));
        assert_eq!(
            slots.iter().any(|s| s.as_id == AS_NORMAL && s.gpa == 0xc0000 && s.end() == TSEG),
            !fail_restore
        );
        fault.store(false, Ordering::Release);
        mapper.unmap_guest_memory(&mem).unwrap();
        assert_eq!(mapper.map_guest_memory(&mem), Err(VmmError::IllegalGuestState));
        assert_eq!(Arc::strong_count(&mem), 1);
    }
}
