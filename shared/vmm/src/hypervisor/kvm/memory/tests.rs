// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use std::sync::atomic::AtomicU32;

use super::*;

const LOW: usize = 4 << 20;
const ASEG: u64 = X86_SMRAM_ASEG_BASE;
const TSEG: u64 = 3 << 20;

fn closed() -> SmmMemoryLayout {
    SmmMemoryLayout {
        smram_enabled: true,
        tseg_base: TSEG,
        tseg_size: LOW as u64 - TSEG,
        ..Default::default()
    }
}

fn shared_ram() -> (Arc<GuestMemory>, GuestMemory) {
    let fd = crate::os::create_guest_ram_fd(LOW).unwrap();
    let map = |fd| GuestMemory::from_sealed_memfd_split(0, LOW, 1 << 32, LOW, fd).unwrap();
    (Arc::new(map(fd.try_clone().unwrap())), map(fd))
}

fn private_slot(mapper: &KvmStage2Mapper, gpa: u64, size: u64) -> Arc<PrivateSmram> {
    let state = mapper.state.lock().unwrap();
    let table = &state.slots;
    let entry = table.find_in(AS_SMM, gpa, size as usize).unwrap();
    assert!(
        !table
            .entries()
            .iter()
            .any(|slot| slot.as_id == AS_NORMAL && slot.gpa < entry.end() && entry.gpa < slot.end())
    );
    let SlotKind::Smram(window) = &table.owners[&entry.encoded_slot()].kind else {
        panic!("expected private SMRAM")
    };
    assert_eq!(entry.host_ptr, window.ptr as usize);
    assert_eq!(entry.guest_memfd, None);
    window.clone()
}

// Simulate an SMM vCPU updating a word through the live AS 1 slot.
fn exchange(window: &PrivateSmram, gpa: u64, value: u32) -> u32 {
    assert!(gpa >= window.gpa && gpa + 4 <= window.end() && gpa.is_multiple_of(4));
    // SAFETY: the retained private mapping covers this aligned word.
    let word = unsafe { AtomicU32::from_ptr(window.ptr.add((gpa - window.gpa) as usize).cast()) };
    u32::from_le(word.swap(value.to_le(), Ordering::Relaxed))
}

#[test]
fn closing_isolates_both_windows_from_the_ram_fd_until_each_reopens() {
    let (mem, peer) = shared_ram();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(()));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let windows = [(ASEG, X86_SMRAM_ASEG_SIZE), (TSEG, closed().tseg_size)];
    for (gpa, size) in windows {
        mem.write_bytes(gpa, &vec![0xab; size as usize]).unwrap();
        mem.write_u32_le(gpa - 4, 17).unwrap();
    }
    mapper.apply_smm_memory_map(&closed()).unwrap();
    let owners = windows.map(|(gpa, size)| {
        let private = private_slot(&mapper, gpa, size);
        assert_ne!(private.ptr, mem.host_ptr().wrapping_add(gpa as usize));
        assert_eq!(mem.read_u32_le(gpa), None);
        assert_eq!(peer.read_u32_le(gpa - 4), Some(17));
        let mut bytes = vec![0xff; size as usize];
        peer.read_bytes(gpa, &mut bytes).unwrap();
        assert!(bytes.iter().all(|&b| b == 0));
        peer.write_u32_le(gpa, 0xfeed).unwrap();
        assert_eq!(exchange(&private, gpa, 0x1234), 0xabab_abab);
        assert_eq!(exchange(&private, gpa + size - 4, 0x5678), 0xabab_abab);
        assert_eq!(peer.read_u32_le(gpa), Some(0xfeed));
        assert_eq!(peer.read_u32_le(gpa + size - 4), Some(0));
        Arc::downgrade(&private)
    });
    mapper.apply_smm_memory_map(&SmmMemoryLayout { aseg_visible_normal: true, ..closed() }).unwrap();
    assert!(owners[0].upgrade().is_none());
    assert!(owners[1].upgrade().is_some());
    assert_eq!(peer.read_u32_le(ASEG), Some(0x1234));
    assert_eq!(mem.read_u32_le(TSEG), None);
    assert_eq!(peer.read_u32_le(TSEG), Some(0xfeed));
    mapper.apply_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    assert!(owners[1].upgrade().is_none());
    for (gpa, size) in windows {
        assert_eq!(peer.read_u32_le(gpa), Some(0x1234));
        assert_eq!(mem.read_u32_le(gpa + size - 4), Some(0x5678));
        assert_eq!(mem.read_u32_le(gpa + 4), Some(0xabab_abab));
    }
    for slot in mapper.active_slots() {
        assert_eq!(slot.host_ptr, mem.host_ptr() as usize + slot.gpa as usize);
    }
}

#[test]
fn reset_opens_both_windows_without_the_private_bytes_or_later_fd_writes() {
    let (mem, peer) = shared_ram();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(()));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let power_on = mapper.active_slots().len();
    let windows = [(ASEG, X86_SMRAM_ASEG_SIZE), (TSEG, closed().tseg_size)];
    mem.write_u32_le(TSEG - 4, 17).unwrap();
    mapper.apply_smm_memory_map(&closed()).unwrap();
    for (gpa, size) in windows {
        exchange(&private_slot(&mapper, gpa, size), gpa, 0x5e_c2e7);
        peer.write_u32_le(gpa + 8, 0xfeed).unwrap();
    }
    mapper.reset_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    for (gpa, size) in windows {
        let mut bytes = vec![0xff; size as usize];
        mem.read_bytes(gpa, &mut bytes).expect("DMA exclusion lifted");
        assert!(bytes.iter().all(|&b| b == 0));
    }
    assert_eq!(mem.read_u32_le(TSEG - 4), Some(17), "ordinary RAM survives a warm reset");
    assert_eq!(mapper.active_slots().len(), power_on);

    // An already open window belongs to the guest and keeps its bytes.
    mem.write_u32_le(ASEG, 18).unwrap();
    mapper.reset_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    assert_eq!(mem.read_u32_le(ASEG), Some(18));
}

#[test]
fn resizing_closed_tseg_preserves_private_overlap_and_releases_only_the_prefix() {
    let (mem, peer) = shared_ram();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(()));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    mapper.apply_smm_memory_map(&closed()).unwrap();
    let larger = SmmMemoryLayout { tseg_base: 2 << 20, tseg_size: 2 << 20, ..closed() };
    let prefix = larger.tseg_base;
    mem.write_u32_le(prefix, 11).unwrap();
    let private = private_slot(&mapper, TSEG, closed().tseg_size);
    assert_eq!(exchange(&private, TSEG, 22), 0);
    drop(private);
    peer.write_u32_le(TSEG, 33).unwrap();
    mapper.apply_smm_memory_map(&larger).unwrap();
    let private = private_slot(&mapper, prefix, larger.tseg_size);
    assert_eq!(exchange(&private, prefix, 44), 11);
    assert_eq!(exchange(&private, TSEG, 55), 22);
    drop(private);
    assert_eq!(peer.read_u32_le(prefix), Some(0));
    assert_eq!(peer.read_u32_le(TSEG), Some(0));
    mapper.apply_smm_memory_map(&closed()).unwrap();
    assert_eq!(mem.read_u32_le(prefix), Some(44));
    assert_eq!(peer.read_u32_le(TSEG), Some(0));
    mapper.apply_smm_memory_map(&SmmMemoryLayout::default()).unwrap();
    assert_eq!(mem.read_u32_le(TSEG), Some(55));
}

#[test]
fn failed_smm_registration_rolls_back_both_spaces_without_exposing_closed_bytes() {
    let (mem, peer) = shared_ram();
    let fault = Arc::new(AtomicBool::new(false));
    let fail = fault.clone();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
        if !delete
            && entry.as_id == AS_SMM
            && (entry.gpa == TSEG || entry.size == LOW as u64)
            && fail.swap(false, Ordering::AcqRel)
        {
            return Err(kvm_ioctls::Error::new(libc::EIO));
        }
        Ok(())
    });
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let initial = mapper.active_slots();
    mem.write_u32_le(ASEG, 17).unwrap();
    mem.write_u32_le(TSEG, 18).unwrap();
    fault.store(true, Ordering::Release);
    assert_eq!(mapper.apply_smm_memory_map(&closed()), Err(VmmError::Os(libc::EIO)));
    assert_eq!(mapper.active_slots(), initial);
    assert_eq!(mem.read_u32_le(ASEG), Some(17));
    assert_eq!(mem.read_u32_le(TSEG), Some(18));

    mapper.apply_smm_memory_map(&closed()).unwrap();
    let hidden = mapper.active_slots();
    fault.store(true, Ordering::Release);
    let open = SmmMemoryLayout::default();
    assert_eq!(mapper.apply_smm_memory_map(&open), Err(VmmError::Os(libc::EIO)));
    assert_eq!(mapper.active_slots(), hidden);
    assert!(!mapper.is_poisoned());
    for gpa in [ASEG, TSEG] {
        assert_eq!(mem.read_u32_le(gpa), None);
        assert_eq!(peer.read_u32_le(gpa), Some(0));
    }
    mapper.apply_smm_memory_map(&open).unwrap();
    assert_eq!(mem.read_u32_le(ASEG), Some(17));
    assert_eq!(mem.read_u32_le(TSEG), Some(18));
}

#[test]
fn failed_private_slot_rollback_retains_its_owner_until_teardown() {
    let (mem, peer) = shared_ram();
    let fault = Arc::new(AtomicBool::new(false));
    let fail = fault.clone();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, move |entry, delete| {
        if fail.load(Ordering::Acquire)
            && entry.as_id == AS_SMM
            && ((delete && entry.gpa == ASEG) || (!delete && entry.gpa == TSEG))
        {
            return Err(kvm_ioctls::Error::new(libc::EIO));
        }
        Ok(())
    });
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    mem.write_u32_le(ASEG, 11).unwrap();
    fault.store(true, Ordering::Release);
    assert_eq!(mapper.apply_smm_memory_map(&closed()), Err(VmmError::hypervisor(ROLLBACK_FAILED)));
    assert!(mapper.is_poisoned());
    assert_eq!(peer.read_u32_le(ASEG), Some(0));
    assert_eq!(mem.read_u32_le(ASEG), None);
    let private = private_slot(&mapper, ASEG, X86_SMRAM_ASEG_SIZE);
    assert_eq!(exchange(&private, ASEG, 22), 11);
    let owner = Arc::downgrade(&private);
    drop(private);
    assert!(mapper.unmap_guest_memory(&mem).is_err());
    assert!(owner.upgrade().is_some());
    fault.store(false, Ordering::Release);
    mapper.unmap_guest_memory(&mem).unwrap();
    assert!(owner.upgrade().is_none());
    assert!(mapper.active_slots().is_empty());
}

#[test]
fn worker_claim_during_aseg_pause_rejects_exclusions_and_resumes_once() {
    let (mem, _) = shared_ram();
    let mapper = KvmStage2Mapper::with_region_ioctl(4, false, |_, _| Ok(()));
    mapper.map_guest_memory_with_smm(&mem, true).unwrap();
    let before = mapper.active_slots();
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let pause = hooks.clone();
    let resume = hooks.clone();
    let worker = mem.clone();
    mapper.set_quiesce_hooks(
        Arc::new(move || {
            pause.lock().unwrap().push("pause");
            worker.mark_shared_with_external_worker()
        }),
        Arc::new(move || {
            resume.lock().unwrap().push("resume");
            Ok(())
        }),
    );
    let close_aseg = SmmMemoryLayout { smram_enabled: true, ..Default::default() };
    // The second attempt sees the already active worker before pausing.
    for _ in 0..2 {
        assert!(matches!(mapper.apply_smm_memory_map(&close_aseg), Err(VmmError::Unsupported(_))));
        assert_eq!(*hooks.lock().unwrap(), ["pause", "resume"]);
        assert_eq!(mapper.active_slots(), before);
        assert!(!mem.has_smm_dma_exclusions());
        assert!(!mapper.is_poisoned());
    }
}
