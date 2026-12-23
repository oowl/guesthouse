// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[test]
fn atomic_guest_copies_and_zero_preserve_unaligned_edges() {
    let mem = GuestMemory::new_shm(0, host_page_size()).unwrap();
    let src: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
    for offset in 0..4 {
        for len in 0..=23 {
            let mut expected = [0xaa; 32];
            mem.write_bytes(0, &expected).unwrap();
            let mut actual = [0; 32];
            let bytes = &src[1..1 + len];
            expected[offset..offset + len].copy_from_slice(bytes);
            mem.write_bytes(offset as u64, bytes).unwrap();
            mem.read_bytes(0, &mut actual).unwrap();
            assert_eq!(actual, expected);
            mem.read_bytes(offset as u64, &mut actual[1..1 + len]).unwrap();
            assert_eq!(&actual[1..1 + len], bytes);
            // SAFETY: the tested range is wholly inside an exclusively owned guest page.
            unsafe { volatile_zero_guest(mem.host_ptr().add(offset), len) };
            expected[offset..offset + len].fill(0);
            mem.read_bytes(0, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn zero_all_clears_both_spans_without_allocating_untouched_or_ballooned_pages() {
    let low = 32 << 20;
    let mem = GuestMemory::new_split(0, low, 1 << 32, 64 << 20).unwrap();
    let blocks = || {
        // SAFETY: fstat writes a plain C struct for this open descriptor.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(mem.as_raw_fd(), &raw mut st) }, 0);
        st.st_blocks
    };
    assert_eq!(mem.zero_all(), 0, "fresh RAM is all holes");
    let touched = [0, low as u64 - 8, 1 << 32, (1 << 32) + (32 << 20) - 8];
    for gpa in touched.into_iter().chain([8 << 20]) {
        mem.write_u64_le(gpa, u64::MAX).unwrap();
    }
    mem.discard_range(8 << 20, 2 << 20).unwrap();
    let before = blocks();
    let zeroed = mem.zero_all();
    // Each write allocates a page, or a huge page where the host uses them for memfds.
    assert!((4 * 8..=4 * SUPERPAGE_ALIGN).contains(&zeroed), "{zeroed}");
    assert_eq!(blocks(), before);
    for gpa in touched {
        assert_eq!(mem.read_u64_le(gpa), Some(0), "{gpa:#x}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn zero_all_waits_for_a_transfer_in_flight() {
    let mem = Arc::new(GuestMemory::new_shm(0, host_page_size()).unwrap());
    let dma = mem.begin_owned_dma();
    let clearing = {
        let mem = Arc::clone(&mem);
        std::thread::spawn(move || mem.zero_all())
    };
    while !mem.dma_drain_pending() {
        std::thread::yield_now();
    }
    // SAFETY: the transfer lands inside the mapping.
    unsafe { mem.host_ptr().write_volatile(0x5e) };
    drop(dma);
    clearing.join().unwrap();
    assert_eq!(mem.read_u32_le(0), Some(0));
}

#[cfg(target_os = "linux")]
#[test]
fn guest_ram_rejects_sealed_hugetlb_memfd_before_mapping() {
    let Some(fd) = sealed_hugetlb_memfd() else { return };
    let size = host_page_size();
    let err = GuestMemory::from_sealed_memfd_split(0, size, 1 << 32, size, fd).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("hugetlbfs"));
}

#[test]
fn shm_guest_memory_read_write_bounds_and_slices() {
    let size = 4 * host_page_size();
    let mem = GuestMemory::new_shm(RAM_BASE, size).expect("shared memory allocation");
    assert_eq!(mem.base_ipa(), RAM_BASE);
    assert_eq!(mem.size(), size);
    assert_eq!(mem.end_ipa(), RAM_BASE + size as u64);
    assert_eq!((mem.host_ptr() as usize) % host_page_size(), 0);
    assert!(mem.as_raw_fd() >= 0);

    // Read/write bytes & unaligned little-endian values (exercising atomic head/word/tail paths).
    let payload = b"guesthouse-vmm-shm-test";
    mem.write_bytes(RAM_BASE + 0x101, payload).unwrap();
    let mut readback = vec![0u8; payload.len()];
    mem.read_bytes(RAM_BASE + 0x101, &mut readback).unwrap();
    assert_eq!(&readback, payload);

    mem.write_u64_le(RAM_BASE + 0x200, 0xdead_beef_cafe_babe).unwrap();
    assert_eq!(mem.read_u64_le(RAM_BASE + 0x200), Some(0xdead_beef_cafe_babe));

    // Zero-copy slice resolution.
    let (ptr, len) = mem.resolve_slices(RAM_BASE + 0x101, payload.len()).unwrap();
    assert_eq!(len, payload.len());
    // SAFETY: test holds exclusive access to `mem`.
    let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
    assert_eq!(slice, payload);

    // Bounds checks: below base, past end, overflow.
    assert!(mem.read_bytes(RAM_BASE - 1, &mut [0u8; 4]).is_none());
    assert!(mem.write_bytes(RAM_BASE + size as u64 - 2, &[1, 2, 3, 4]).is_none());
    assert!(mem.resolve_slices(u64::MAX - 4, 8).is_none());
    assert!(mem.resolve_slices(RAM_BASE, size + 1).is_none());
}

#[test]
fn guest_memory_rejects_unaligned_or_oversized_layout() {
    assert!(GuestMemory::new_shm(RAM_BASE, 0).is_err());
    assert!(GuestMemory::new_shm(RAM_BASE + 512, host_page_size()).is_err());
    assert!(GuestMemory::new_shm(RAM_BASE, 512).is_err());
    assert!(GuestMemory::new_shm(IPA_LIMIT, host_page_size()).is_err());
}

#[test]
fn worker_sharing_and_smram_exclusion_are_mutually_exclusive() {
    for _ in 0..200 {
        let mem = GuestMemory::new(host_page_size()).unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let worker = s.spawn(|| {
                start.wait();
                mem.mark_shared_with_external_worker()
            });
            start.wait();
            let exclusions = mem.try_set_smm_dma_exclusions(true, None);
            let sharing = worker.join().unwrap();
            assert_ne!(sharing.is_ok(), exclusions.is_ok());
            assert_eq!(mem.is_shared_with_external_worker(), sharing.is_ok());
            assert_eq!(mem.has_smm_dma_exclusions(), exclusions.is_ok());
            assert!(!(mem.is_shared_with_external_worker() && mem.has_smm_dma_exclusions()));
        });
    }
}

#[test]
fn closed_smram_blocks_dma_including_partial_overlaps_but_preserves_backing() {
    const TSEG: (u64, u64) = (2 << 20, 1 << 20);
    const HIGH: u64 = 1 << 32;
    let mem = GuestMemory::new_split(0, 4 << 20, HIGH, (4 << 20) + host_page_size()).unwrap();
    let spans = mem.ram_spans();
    let windows = [(X86_SMRAM_ASEG_BASE, X86_SMRAM_ASEG_SIZE), TSEG];
    for (start, _) in windows {
        mem.write_u32_le(start, 0x1234_5678).unwrap();
    }
    mem.set_smm_dma_exclusions(true, Some(TSEG));
    assert_eq!(mem.ram_spans(), spans);
    for (start, size) in windows {
        let end = start + size;
        for gpa in [start - 3, start, end - 4, end - 1] {
            assert_eq!(mem.checked_offset(gpa, 4), None);
            assert_eq!(mem.resolve_slices(gpa, 4), None);
            assert_eq!(mem.read_bytes(gpa, &mut [0; 4]), None);
            assert_eq!(mem.write_bytes(gpa, &[1; 4]), None);
            assert_eq!(mem.read_u32_le(gpa), None);
            assert_eq!(mem.write_u32_le(gpa, 0), None);
            assert_eq!(mem.discard_range(gpa, 4), None);
            assert!(!mem.read_phys(gpa, &mut [0; 4]));
        }
        assert_eq!(mem.discard_range(start, size as usize), None);
        assert_eq!(mem.resolve_slices(start - 1, size as usize + 2), None);
        assert_eq!(mem.checked_offset(start, 0), Some(start as usize));
        for gpa in [start - 8, end, HIGH] {
            mem.write_u64_le(gpa, 42).unwrap();
            assert_eq!(mem.read_u64_le(gpa), Some(42));
        }
    }
    assert_eq!(mem.discard_range(0, host_page_size()), Some(host_page_size()));
    mem.set_smm_dma_exclusions(false, Some(TSEG));
    assert_eq!(mem.read_u32_le(X86_SMRAM_ASEG_BASE), Some(0x1234_5678));
    assert_eq!(mem.read_u32_le(TSEG.0), None);
    mem.set_smm_dma_exclusions(true, None);
    assert_eq!(mem.read_u32_le(X86_SMRAM_ASEG_BASE), None);
    assert_eq!(mem.read_u32_le(TSEG.0), Some(0x1234_5678));
    mem.set_smm_dma_exclusions(false, None);
    for (start, _) in windows {
        assert!(mem.resolve_slices(start, 4).is_some());
        mem.write_u32_le(start, 7).unwrap();
        assert_eq!(mem.read_u32_le(start), Some(7));
        assert_eq!(mem.discard_range(start, host_page_size()), Some(host_page_size()));
    }
}

#[test]
fn fake_stage2_mapper_enforces_configured_ipa_limit() {
    let mem = GuestMemory::new_shm(RAM_BASE, host_page_size()).unwrap();
    let mapper = FakeStage2Mapper::with_ipa_limit(crate::layout::IpaLayout::IPA36.ipa_limit);
    let ok_ipa = crate::layout::IpaLayout::IPA36.pcie_mmio64_base;
    assert!(mapper.map(mem.host_ptr(), ok_ipa, host_page_size(), true).is_ok());
    let past_limit = crate::layout::IpaLayout::IPA36.ipa_limit;
    assert!(matches!(
        mapper.map(mem.host_ptr(), past_limit, host_page_size(), true),
        Err(VmmError::BadArgument(_))
    ));
}

#[test]
fn discard_range_handles_resident_and_non_resident_pages_on_shm() {
    let size = 8 * host_page_size();
    let mem = GuestMemory::new_shm(RAM_BASE, size).expect("shared memory allocation");

    // Dirty pages 1 and 2; leave pages 0, 3..7 untouched (non-resident).
    mem.write_u64_le(RAM_BASE + host_page_size() as u64, 0x1122_3344_5566_7788).unwrap();
    mem.write_u64_le(RAM_BASE + 2 * host_page_size() as u64, 0x8877_6655_4433_2211).unwrap();

    // Discard full range covering both resident and non-resident pages.
    let discarded = mem.discard_range(RAM_BASE, size).expect("valid range");
    assert_eq!(discarded, size);

    // Partial sub-page range discards 0 bytes without touching live neighbors.
    mem.write_u64_le(RAM_BASE, 0xaabb_ccdd_eeff_0011).unwrap();
    let partial = mem.discard_range(RAM_BASE + 128, 512).expect("valid sub-page range");
    assert_eq!(partial, 0);
    assert_eq!(mem.read_u64_le(RAM_BASE), Some(0xaabb_ccdd_eeff_0011));

    // Out-of-bounds discard returns None.
    assert!(mem.discard_range(RAM_BASE + size as u64, host_page_size()).is_none());
}

#[test]
fn file_backed_guest_memory_in_temp_dir() {
    let dir = tempfile::tempdir().unwrap();
    let mem = GuestMemory::new_in_dir(dir.path(), RAM_BASE, 2 * host_page_size()).unwrap();
    mem.write_u32_le(RAM_BASE + 64, 0x1234_5678).unwrap();
    assert_eq!(mem.read_u32_le(RAM_BASE + 64), Some(0x1234_5678));
}

#[test]
fn default_guest_memory_supports_shared_fd_mapping_and_discard() {
    let size = 4 * host_page_size();
    let mem = GuestMemory::new(size).expect("anonymous shared memory allocation");
    assert_eq!(mem.base_ipa(), RAM_BASE);

    // Simulate a peer process mapping the shared SHM fd received via SCM_RIGHTS.
    // SAFETY: `mem.as_raw_fd()` is an open shared memory fd sized to `size` bytes.
    let peer_ptr = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            mem.as_raw_fd(),
            0,
        )
    };
    assert_ne!(peer_ptr, libc::MAP_FAILED);

    mem.write_u64_le(RAM_BASE + 0x40, 0xfeed_face_cafe_beef).unwrap();
    // SAFETY: `peer_ptr` maps the same `size`-byte SHM object as `mem`.
    let observed = unsafe { core::ptr::read_unaligned(peer_ptr.cast::<u8>().add(0x40).cast::<u64>()) };
    assert_eq!(u64::from_le(observed), 0xfeed_face_cafe_beef);

    // SAFETY: clean up peer test mapping.
    unsafe {
        libc::munmap(peer_ptr, size);
    }

    assert_eq!(mem.discard_range(RAM_BASE, size), Some(size));
}

#[test]
fn shm_and_file_backed_guest_memory_set_fd_cloexec() {
    let shm_mem = GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap();
    // SAFETY: `shm_mem.as_raw_fd()` is a live descriptor.
    let shm_flags = unsafe { libc::fcntl(shm_mem.as_raw_fd(), libc::F_GETFD) };
    assert!(shm_flags >= 0, "fcntl(F_GETFD) failed");
    assert_ne!(shm_flags & libc::FD_CLOEXEC, 0, "shared memory guest RAM fd must have FD_CLOEXEC set");

    let dir = tempfile::tempdir().unwrap();
    let file_mem = GuestMemory::new_in_dir(dir.path(), RAM_BASE, 2 * host_page_size()).unwrap();
    // SAFETY: `file_mem.as_raw_fd()` is a live descriptor.
    let file_flags = unsafe { libc::fcntl(file_mem.as_raw_fd(), libc::F_GETFD) };
    assert!(file_flags >= 0, "fcntl(F_GETFD) failed");
    assert_ne!(file_flags & libc::FD_CLOEXEC, 0, "file-backed guest RAM fd must have FD_CLOEXEC set");
}

#[test]
fn fake_stage2_mapper_enforces_alignment_and_overlap() {
    let mapper = FakeStage2Mapper::new();
    let mem = GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap();
    let ipa = crate::layout::PCIE_MMIO64_BASE;

    assert!(matches!(
        mapper.map(mem.host_ptr(), ipa + 512, host_page_size(), true),
        Err(VmmError::BadArgument(_))
    ));
    mapper.map(mem.host_ptr(), ipa, 2 * host_page_size(), true).unwrap();
    assert_eq!(
        mapper.map(mem.host_ptr(), ipa + host_page_size() as u64, host_page_size(), true),
        Err(VmmError::Exists)
    );
    assert_eq!(mapper.mappings().len(), 1);
    mapper.unmap(ipa, 2 * host_page_size()).unwrap();
    assert!(mapper.mappings().is_empty());
}

#[test]
fn guest_memory_superpage_2mib_alignment_and_shm_roundtrip() {
    let size = 4 * 1024 * 1024; // 4 MiB (>= 2 MiB superpage threshold)
    let mem = GuestMemory::new(size).expect("4 MiB shared memory allocation");
    assert_eq!(
        (mem.host_ptr() as usize) % SUPERPAGE_ALIGN,
        0,
        "GuestMemory >= 2 MiB must be 2 MiB aligned (got {:p})",
        mem.host_ptr()
    );
    // Verify edges of the trimmed mapping are readable/writable, FD_CLOEXEC is set,
    // SCM_RIGHTS peer mapping sees writes, and discard_range succeeds cleanly.
    let flags = unsafe { libc::fcntl(mem.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
    mem.write_u64_le(RAM_BASE, 0x0102_0304_0506_0708).unwrap();
    mem.write_u64_le(RAM_BASE + size as u64 - 8, 0xfeed_face_dead_beef).unwrap();
    assert_eq!(mem.read_u64_le(RAM_BASE), Some(0x0102_0304_0506_0708));
    assert_eq!(mem.read_u64_le(RAM_BASE + size as u64 - 8), Some(0xfeed_face_dead_beef));
    assert_eq!(mem.discard_range(RAM_BASE, size), Some(size));
}

#[test]
fn guest_memory_split_low_high_spans_share_single_memfd() {
    let p = host_page_size();
    let low_limit = 4 * p;
    let high_base = 0x1_0000_0000u64;
    let total_size = 7 * p;
    let mem = GuestMemory::new_split(0, low_limit, high_base, total_size).unwrap();
    assert_eq!(mem.low_size(), 4 * p);
    assert_eq!(mem.high_size(), 3 * p);
    assert_eq!(mem.high_base(), Some(high_base));
    assert_eq!(mem.end_ipa(), high_base + (3 * p) as u64);

    let spans = mem.ram_spans();
    assert_eq!(spans.len(), 2);
    assert_eq!((spans[0].gpa, spans[0].mem_offset, spans[0].size), (0, 0, 4 * p));
    assert_eq!((spans[1].gpa, spans[1].mem_offset, spans[1].size), (high_base, 4 * p, 3 * p));

    // Low span write/read.
    mem.write_u64_le(0x100, 0x1111_2222_3333_4444).unwrap();
    assert_eq!(mem.read_u64_le(0x100), Some(0x1111_2222_3333_4444));
    // PCI hole between low end and high_base is rejected.
    assert!(mem.read_u64_le(low_limit as u64).is_none());
    assert!(mem.read_u64_le(high_base - 8).is_none());
    // High span write/read.
    mem.write_u64_le(high_base + 0x200, 0xaaaa_bbbb_cccc_dddd).unwrap();
    assert_eq!(mem.read_u64_le(high_base + 0x200), Some(0xaaaa_bbbb_cccc_dddd));
    assert_eq!(mem.checked_offset(high_base + 0x200, 8), Some(4 * p + 0x200));
    // Discard inside high span works cleanly.
    assert_eq!(mem.discard_range(high_base, p), Some(p));
}

#[cfg(target_os = "linux")]
#[test]
fn guest_memory_from_sealed_memfd_split_validates_seals_and_size() {
    let p = host_page_size();
    let low_limit = 4 * p;
    let high_base = 0x1_0000_0000u64;
    let total_size = 6 * p;

    // Valid sealed memfd via create_guest_ram_fd succeeds and shares backing bytes.
    let fd = crate::os::create_guest_ram_fd(total_size).unwrap();
    let mem = GuestMemory::from_sealed_memfd_split(0, low_limit, high_base, total_size, fd).unwrap();
    assert_eq!(mem.low_size(), 4 * p);
    assert_eq!(mem.high_size(), 2 * p);
    mem.write_u64_le(high_base + 16, 0x1234_5678_9abc_def0).unwrap();
    assert_eq!(mem.read_u64_le(high_base + 16), Some(0x1234_5678_9abc_def0));

    // Undersized sealed memfd is rejected.
    let small_fd = crate::os::create_guest_ram_fd(4 * p).unwrap();
    assert!(GuestMemory::from_sealed_memfd_split(0, low_limit, high_base, total_size, small_fd).is_err());

    // Unsealed memfd (missing F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL) is rejected.
    let raw =
        unsafe { libc::memfd_create(c"unsealed-ram".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    assert!(raw >= 0);
    let unsealed_fd = unsafe { OwnedFd::from_raw_fd(raw) };
    assert_eq!(unsafe { libc::ftruncate(raw, total_size as libc::off_t) }, 0);
    assert!(GuestMemory::from_sealed_memfd_split(0, low_limit, high_base, total_size, unsealed_fd).is_err());
}
