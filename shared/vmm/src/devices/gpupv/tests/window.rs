// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The window to the card's memory.

use super::*;

#[test]
fn rejects_unsealed_short_misaligned_or_wrapping_windows() {
    let mapper = Arc::new(FakeStage2Mapper::new());
    let page = host_page_size();
    let make = |fd, base, size| GpupvIomemWindow::from_sealed_memfd(fd, base, size, mapper.clone());
    assert!(make(unsealed_memfd(page), BASE, page).is_err());
    let fd = create_guest_ram_fd(page).unwrap();
    for (base, size) in [
        (BASE, 0),
        (BASE, 2 * page),
        (BASE, page - 1),
        (BASE + 1, page),
        (0u64.wrapping_sub(page as u64), page),
    ] {
        assert!(make(fd.try_clone().unwrap(), base, size).is_err());
    }
    assert!(mapper.mappings().is_empty());
}

#[test]
fn hugetlb_memfd_cannot_back_windows_overlays_or_arenas() {
    let Some(fd) = crate::mem::sealed_hugetlb_memfd() else { return };
    let page = host_page_size();
    let (window, mapper) = window();
    let before = mapper.mappings();
    let other = BASE + window.size() as u64;
    for err in [
        GpupvIomemWindow::from_sealed_memfd(fd.try_clone().unwrap(), other, page, mapper.clone())
            .err()
            .unwrap(),
        window.map_dmabuf(BASE, page as u64, &fd).unwrap_err(),
        window.map_arena(other, page as u64, fd).unwrap_err(),
    ] {
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("hugetlbfs"));
    }
    assert_eq!(mapper.mappings(), before);
}

// Inspect permissions and inode without dereferencing a guard or a lost mapping.
fn mapping_at(addr: usize) -> Option<(String, u64)> {
    std::fs::read_to_string("/proc/self/maps").unwrap().lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (start, end) = fields.next()?.split_once('-')?;
        let range = usize::from_str_radix(start, 16).ok()?..usize::from_str_radix(end, 16).ok()?;
        if !range.contains(&addr) {
            return None;
        }
        Some((fields.next()?.to_owned(), fields.nth(2)?.parse().ok()?))
    })
}

#[test]
fn failed_overlay_recovers_a_guard_and_allows_retry() {
    let page = host_page_size();
    let gpa = BASE + page as u64;
    let overlay = memfd(page, 0, 0x7b);
    // A concurrent test can win the race for the hole. In that case the
    // window must be revoked, and a fresh window can exercise recovery.
    for _ in 0..8 {
        let (window, mapper) = window();
        let before = mapper.mappings();
        window.fail_next_remap(|addr, len| {
            // SAFETY: simulate the kernel removing only the checked subrange.
            assert_eq!(unsafe { libc::munmap(addr as *mut _, len) }, 0);
        });
        let err = window.map_dmabuf(gpa, page as u64, &overlay).unwrap_err();
        if err.raw_os_error() == Some(libc::ENOTRECOVERABLE) {
            assert!(mapper.mappings().is_empty());
            continue;
        }
        assert_eq!(err.raw_os_error(), Some(libc::ENOMEM));
        assert_eq!(mapper.mappings(), before);
        assert_eq!(mapping_at(before[0].0 + page), Some(("---p".to_owned(), 0)));
        window.map_dmabuf(gpa, page as u64, &overlay).unwrap();
        assert_eq!(mapped_byte(&mapper, gpa), 0x7b);
        window.restore_window(gpa, page as u64).unwrap();
        assert_eq!(mapped_byte(&mapper, gpa), 0x42);
        return;
    }
    panic!("could not recover an unoccupied GPU-PV page");
}

#[test]
fn failed_remaps_revoke_stage2_and_leave_another_occupant_intact() {
    use std::os::unix::fs::MetadataExt;

    let page = host_page_size();
    let gpa = BASE + page as u64;
    let overlay = memfd(page, 0, 0x7b);
    for restore in [false, true] {
        let (window, mapper) = window();
        let base = mapper.mappings()[0].0;
        let original = mapping_at(base).unwrap().1;
        let other = File::from(memfd(page, 0, 0xad));
        let inode = other.metadata().unwrap().ino();
        window.fail_next_remap(move |addr, len| {
            // SAFETY: atomically simulate another owner claiming the checked
            // page after MAP_FIXED removed it. No unrelated VMA is touched.
            let ptr = unsafe {
                libc::mmap(
                    addr as *mut _,
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    other.as_raw_fd(),
                    0,
                )
            };
            assert_eq!(ptr as usize, addr);
        });
        let result = if restore {
            window.restore_window(gpa, page as u64)
        } else {
            window.map_dmabuf(gpa, page as u64, &overlay)
        };
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::ENOTRECOVERABLE));
        assert!(mapper.mappings().is_empty());
        assert_eq!(window.restore_window(BASE, page as u64).unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert!(window.map_dmabuf(gpa, page as u64, &overlay).is_err());
        drop(window);
        assert_eq!(mapping_at(base + page), Some(("r--s".to_owned(), inode)));
        for addr in [base, base + 2 * page] {
            assert_ne!(mapping_at(addr).map(|(_, ino)| ino), Some(original));
        }
        // SAFETY: the test still owns the single read-only replacement page.
        assert_eq!(unsafe { libc::munmap((base + page) as *mut _, page) }, 0);
    }
}

#[test]
fn arena_bounds_must_be_disjoint_aligned_nonempty_and_within_48_bits() {
    let mapper = Arc::new(FakeStage2Mapper::with_ipa_limit(1 << 48));
    let page = host_page_size() as u64;
    let start = BASE + 4 * page;
    let end = start + 2 * page;
    let make = |bounds| {
        GpupvIomemWindow::with_arena_bounds(
            create_guest_ram_fd(page as usize).unwrap(),
            BASE,
            page as usize,
            bounds,
            mapper.clone(),
        )
    };
    for bounds in [
        start..start,
        end..start,
        start + 1..end,
        start..end - 1,
        BASE - page..BASE + page,
        BASE..end,
        start..(1 << 48) + page,
    ] {
        assert!(make(bounds.clone()).is_err(), "{bounds:?}");
        assert!(mapper.mappings().is_empty());
    }

    let window = make(start..end).unwrap();
    let fd = create_guest_ram_fd(2 * page as usize).unwrap();
    let map = |gpa, len| window.map_arena(gpa, len, fd.try_clone().unwrap());
    for gpa in [0, 0xa_0000, 0xfee0_0000, 0xfed4_0000, 0xffe0_0000, BASE + page, start - page, end] {
        assert!(map(gpa, page).is_err(), "GPA {gpa:#x}");
    }
    assert!(map(start - page, 2 * page).is_err());
    assert!(map(end - page, 2 * page).is_err());
    assert_eq!(mapper.mappings().len(), 1);
    map(start, 2 * page).unwrap();
    assert_eq!(mapper.mappings().len(), 2);
}

#[test]
fn overlays_and_arenas_require_full_length_and_protection_against_truncation() {
    let (window, mapper) = window();
    let page = host_page_size();
    let len = (2 * page) as u64;
    let arena = BASE + 3 * page as u64;
    let tmp = tempfile::tempfile().unwrap();
    tmp.set_len(len).unwrap();
    let (pipe, _writer) = io::pipe().unwrap();
    let (socket, _peer) = UnixStream::pair().unwrap();
    let zero = File::options().read(true).write(true).open("/dev/zero").unwrap();
    let link = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open("/proc/self/exe")
        .unwrap();
    for (name, fd) in [
        ("unsealed", unsealed_memfd(2 * page)),
        ("one byte short", create_guest_ram_fd(2 * page - 1).unwrap()),
        ("ordinary file", tmp.into()),
        ("pipe", pipe.into()),
        ("socket", socket.into()),
        ("character device", zero.into()),
        ("directory", File::open("/").unwrap().into()),
        ("symlink", link.into()),
    ] {
        assert!(window.map_dmabuf(BASE, len, &fd).is_err(), "overlay accepted {name}");
        assert!(window.map_arena(arena, len, fd).is_err(), "arena accepted {name}");
    }
    assert_eq!(mapper.mappings().len(), 1);
    assert_eq!(mapped_byte(&mapper, BASE + page as u64), 0x42);

    let fd = unsealed_memfd(2 * page);
    // SAFETY: fd is an open, sealable memfd. Only the shrink seal is necessary.
    assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) }, 0);
    window.map_dmabuf(BASE, len, &fd).unwrap();
    window.map_arena(arena, len, fd).unwrap();
    assert_eq!(mapper.mappings().len(), 2);
}

#[test]
fn overlay_and_restore_keep_the_original_slot_and_file_offset() {
    let (window, mapper) = window();
    let page = host_page_size();
    let gpa = BASE + page as u64;
    let before = mapper.mappings();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0], (before[0].0, BASE, 3 * page, true));
    assert_eq!((window.gpa_base(), window.size()), (BASE, 3 * page));
    assert_eq!(mapped_byte(&mapper, gpa), 0x42);
    let overlay = memfd(2 * page, 0, 0xbc);
    window.map_dmabuf(gpa, 2 * page as u64, &overlay).unwrap();
    drop(overlay);
    assert_eq!(mapper.mappings(), before);
    assert_eq!(mapped_byte(&mapper, gpa), 0xbc);
    assert_eq!(mapped_byte(&mapper, BASE), 0);
    window.restore_window(gpa, 2 * page as u64).unwrap();
    assert_eq!(mapper.mappings(), before);
    assert_eq!(mapped_byte(&mapper, gpa), 0x42);
    drop(window);
    assert!(mapper.mappings().is_empty());
}

#[test]
fn rejects_invalid_ranges_before_replacing_pages_or_creating_slots() {
    let (window, mapper) = window();
    let page = host_page_size() as u64;
    let fd = create_guest_ram_fd(4 * host_page_size()).unwrap();
    for (gpa, len) in [
        (BASE, 0),
        (BASE + 1, page),
        (BASE, page - 1),
        (BASE - page, 2 * page),
        (BASE + 2 * page, 2 * page),
        (0u64.wrapping_sub(page), page),
        (BASE, 0u64.wrapping_sub(page)),
    ] {
        assert!(window.map_dmabuf(gpa, len, &fd).is_err());
        assert!(window.restore_window(gpa, len).is_err());
        assert!(window.map_arena(gpa, len, fd.try_clone().unwrap()).is_err());
    }
    assert!(window.map_dmabuf(BASE - page, page, &fd).is_err());
    let short = create_guest_ram_fd(page as usize).unwrap();
    assert!(window.map_dmabuf(BASE, 2 * page, &short).is_err());
    assert!(window.restore_window(BASE + 3 * page, page).is_err());
    assert_eq!(mapper.mappings().len(), 1);
    assert_eq!(mapped_byte(&mapper, BASE + page), 0x42);
}

#[test]
fn adjacent_arenas_drop_with_window_and_explicit_teardown_is_idempotent() {
    for explicit in [false, true] {
        let (window, mapper) = window();
        let page = host_page_size() as u64;
        let first = BASE + 3 * page;
        let fd = memfd(2 * host_page_size(), 0, 0x5a);
        let map = |start, len| window.map_arena(start, len, fd.try_clone().unwrap());
        assert!(map(first, 3 * page).is_err());
        assert!(map(first + 1, page).is_err());
        assert!(map(first, page + 1).is_err());
        window.map_arena_for_channel(0, first, 2 * page, fd.try_clone().unwrap()).unwrap();
        assert!(map(first + page, 2 * page).is_err());
        map(first + 2 * page, page).unwrap();
        assert_eq!(mapper.mappings().len(), 3);
        assert_eq!(mapped_byte(&mapper, first), 0x5a);
        if explicit {
            window.unmap_all();
            window.unmap_all();
            assert!(mapper.mappings().is_empty());
            assert!(map(first, page).is_err());
            assert!(window.restore_window(BASE, page).is_err());
            assert!(window.map_dmabuf(BASE, page, &fd).is_err());
        }
        drop(window);
        assert!(mapper.mappings().is_empty());
    }
}

#[test]
fn arena_cap_allows_replacement_but_never_overlaps_another_owner() {
    let mapper = Arc::new(FakeStage2Mapper::new());
    let page = host_page_size();
    let len = page as u64;
    let start = BASE + len;
    let window = GpupvIomemWindow::with_arena_bounds(
        create_guest_ram_fd(page).unwrap(),
        BASE,
        page,
        start..start + 17 * len,
        mapper.clone(),
    )
    .unwrap();
    let map = |key, index, marker| {
        window.map_arena_for_channel(key, start + index * len, len, memfd(page, 0, marker))
    };
    for key in 0..16 {
        map(key, u64::from(key), key).unwrap();
    }
    assert!(map(16, 16, 0xaa).is_err());
    assert!(map(0, 1, 0xaa).is_err());
    assert_eq!(mapped_byte(&mapper, start), 0);
    assert_eq!(mapped_byte(&mapper, start + len), 1);
    map(0, 0, 0xaa).unwrap();
    assert_eq!(mapped_byte(&mapper, start), 0xaa);
    map(0, 16, 0xbb).unwrap();
    assert!(!mapper.mappings().iter().any(|m| m.1 == start));
    assert_eq!(mapped_byte(&mapper, start + 16 * len), 0xbb);
    assert_eq!(mapper.mappings().len(), 17);
}

#[test]
fn failed_arena_replacement_retains_borrowed_backing_until_retry() {
    #[derive(Default)]
    struct BorrowingMapper {
        slots: FakeStage2Mapper,
        last: Mutex<Option<std::sync::Weak<dyn Any + Send + Sync>>>,
        fail: Mutex<bool>,
    }

    impl Stage2Mapper for BorrowingMapper {
        fn map(&self, ptr: *mut u8, gpa: u64, size: usize, writable: bool) -> Result<(), VmmError> {
            self.slots.map(ptr, gpa, size, writable)
        }

        unsafe fn map_shared_slice(
            &self,
            ptr: *mut u8,
            gpa: u64,
            size: usize,
            writable: bool,
            owner: Arc<dyn Any + Send + Sync>,
        ) -> Result<(), VmmError> {
            self.map(ptr, gpa, size, writable)?;
            *self.last.lock().unwrap() = Some(Arc::downgrade(&owner));
            Ok(())
        }

        fn unmap(&self, gpa: u64, size: usize) -> Result<(), VmmError> {
            if std::mem::take(&mut *self.fail.lock().unwrap()) {
                return Err(VmmError::Busy);
            }
            self.slots.unmap(gpa, size)
        }
    }

    let mapper = Arc::new(BorrowingMapper::default());
    let page = host_page_size();
    let start = BASE + page as u64;
    let window =
        GpupvIomemWindow::from_sealed_memfd(create_guest_ram_fd(page).unwrap(), BASE, page, mapper.clone())
            .unwrap();
    let map = |fd| window.map_arena(start, page as u64, fd);
    map(memfd(page, 0, 0xab)).unwrap();
    let old = mapper.last.lock().unwrap().clone().unwrap();
    assert!(map(unsealed_memfd(page)).is_err());
    *mapper.fail.lock().unwrap() = true;
    assert!(map(memfd(page, 0, 0xcd)).is_err());
    assert!(old.upgrade().is_some());
    assert_eq!(mapped_byte(&mapper.slots, start), 0xab);
    map(memfd(page, 0, 0xef)).unwrap();
    assert!(old.upgrade().is_none());
    assert_eq!(mapped_byte(&mapper.slots, start), 0xef);
    window.unmap_all();
    assert!(mapper.slots.mappings().is_empty());
}

/// Exercise the real KVM slot validator at the default GPA, including a failed
/// first unmap. No /dev/kvm or physical allocation of 64 GiB is needed.
#[test]
fn full_aperture_uses_one_owned_kvm_slot_and_retries_failed_unmap() {
    struct OwnedSlot {
        table: Mutex<SlotTable>,
        owner: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
        fail: Mutex<bool>,
    }

    impl Stage2Mapper for OwnedSlot {
        fn map(&self, _: *mut u8, _: u64, _: usize, _: bool) -> Result<(), VmmError> {
            panic!("a slot owner is required")
        }

        unsafe fn map_shared_slice(
            &self,
            ptr: *mut u8,
            gpa: u64,
            size: usize,
            writable: bool,
            owner: Arc<dyn Any + Send + Sync>,
        ) -> Result<(), VmmError> {
            assert!(writable);
            self.table.lock().unwrap().allocate(ptr as usize, gpa, size, 0, None)?;
            *self.owner.lock().unwrap() = Some(owner);
            Ok(())
        }

        fn unmap(&self, gpa: u64, size: usize) -> Result<(), VmmError> {
            if std::mem::take(&mut *self.fail.lock().unwrap()) {
                return Err(VmmError::Busy);
            }
            self.table.lock().unwrap().release(gpa, size)?;
            self.owner.lock().unwrap().take();
            Ok(())
        }
    }

    let mapper = Arc::new(OwnedSlot {
        table: Mutex::new(SlotTable::new(1)),
        owner: Mutex::default(),
        fail: Mutex::new(true),
    });
    let size = GPUPV_VMBUS_WINDOW_SIZE as usize;
    let base = GPUPV_VMBUS_WINDOW_BASE;
    let window =
        GpupvIomemWindow::from_sealed_memfd(create_guest_ram_fd(size).unwrap(), base, size, mapper.clone())
            .unwrap();
    let owner = Arc::downgrade(mapper.owner.lock().unwrap().as_ref().unwrap());
    let page = host_page_size() as u64;
    window.map_dmabuf(base + size as u64 - page, page, &memfd(page as usize, 0, 5)).unwrap();
    window.restore_window(base + size as u64 - page, page).unwrap();
    window.fail_next_remap(|addr, len| {
        // SAFETY: simulate a failed restore leaving a hole in the checked VMA.
        assert_eq!(unsafe { libc::munmap(addr as *mut _, len) }, 0);
    });
    let err = window.restore_window(base, page).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTRECOVERABLE));
    assert_eq!(window.restore_window(base, page).unwrap_err().kind(), io::ErrorKind::NotConnected);
    assert!(mapper.table.lock().unwrap().find(base, size).is_ok());
    assert!(owner.upgrade().is_some());
    window.unmap_all();
    assert!(mapper.table.lock().unwrap().entries().is_empty());
    assert!(owner.upgrade().is_none());
}
