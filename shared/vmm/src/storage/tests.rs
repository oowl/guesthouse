// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::PathBuf;
use std::sync::Barrier;
use std::thread;

use super::*;
use crate::machine::DiskCowMode;

const K: usize = COW_CLUSTER_SIZE;

fn disk(data: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("base.raw");
    fs::write(&path, data).unwrap();
    (dir, path)
}

fn overlay(path: &Path) -> CowOverlayBackend {
    let base = FileBlockBackend::open(path, "base".into(), BlockFlushMode::None, false, true).unwrap();
    let delta = create_unlinked_delta(path.parent().unwrap()).unwrap();
    assert_eq!(delta.metadata().unwrap().nlink(), 0);
    CowOverlayBackend::new(Arc::new(base), delta, BlockFlushMode::Barrier).unwrap()
}

fn write(backend: &dyn BlockBackend, offset: usize, data: &[u8]) {
    // SAFETY: data remains readable through the synchronous transfer.
    unsafe { backend.writev(offset as u64, &[(data.as_ptr(), data.len())]) }.unwrap();
}

fn read(backend: &dyn BlockBackend, offset: usize, len: usize) -> Vec<u8> {
    let mut data = vec![0xcc; len];
    // SAFETY: data owns len writable bytes for the duration of the read.
    unsafe { backend.readv(offset as u64, &mut [(data.as_mut_ptr(), len)]) }.unwrap();
    data
}

/// Gaps prevent merging across records. Split each record into two adjacent spans
/// with an empty descriptor in between to exercise coalescing and batching together.
fn scatter_round_trip(backend: &dyn BlockBackend, offset: usize, count: usize) {
    let mut src = vec![0; 513 * count];
    let mut dst = vec![0xee; src.len()];
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    for (i, (s, d)) in src.chunks_mut(513).zip(dst.chunks_mut(513)).enumerate() {
        s.fill(i as u8);
        let (a, b) = d.split_at_mut(131);
        writes.extend([(s.as_ptr(), 131), (std::ptr::null(), 0), (s[131..].as_ptr(), 381)]);
        reads.extend([(a.as_mut_ptr(), 131), (std::ptr::null_mut(), 0), (b.as_mut_ptr(), 381)]);
    }
    // SAFETY: each nonempty span points into its own live source or destination record.
    unsafe {
        backend.writev(offset as u64, &writes).unwrap();
        backend.readv(offset as u64, &mut reads).unwrap();
    }
    for (s, d) in src.chunks(513).zip(dst.chunks(513)) {
        assert_eq!(&d[..512], &s[..512]);
        assert_eq!(d[512], 0xee);
    }
    let dense: Vec<_> = src.chunks(513).flat_map(|s| s[..512].iter().copied()).collect();
    assert_eq!(read(backend, offset, dense.len()), dense);
}

fn check_bounds(backend: &dyn BlockBackend) {
    let end = backend.capacity_bytes();
    let mut buf = [1u8; 2];
    let invalid = io::ErrorKind::InvalidInput;
    // SAFETY: the two-byte buffer is live and valid for each request.
    unsafe {
        backend.readv(end, &mut []).unwrap();
        backend.writev(end, &[]).unwrap();
        for offset in [end - 1, u64::MAX] {
            assert_eq!(backend.readv(offset, &mut [(buf.as_mut_ptr(), 2)]).unwrap_err().kind(), invalid);
            assert_eq!(backend.writev(offset, &[(buf.as_ptr(), 2)]).unwrap_err().kind(), invalid);
            assert_eq!(backend.discard(offset, 2).unwrap_err().kind(), invalid);
            assert_eq!(backend.write_zeroes(offset, 2, true).unwrap_err().kind(), invalid);
        }
    }
    assert_eq!(buf, [1; 2]);
}

fn check_raw(backend: &dyn BlockBackend) {
    assert_eq!(backend.capacity_bytes(), (2 * K) as u64);
    assert_eq!(backend.logical_block_size(), 512);
    assert_eq!(backend.physical_block_size(), 4096);
    assert_eq!(backend.discard_granularity(), 4096);
    assert_eq!(backend.serial(), "raw");
    assert!(backend.writeback());
    assert!(!backend.read_only());
    check_bounds(backend);
    write(backend, 9, &[0x59; 4096]);
    assert_eq!(read(backend, 9, 4096), [0x59; 4096]);
    for count in [2, 16, 86] {
        scatter_round_trip(backend, K + 17, count);
    }
    write(backend, 0, &[0x95; 16384]);
    backend.discard(4096, 4096).unwrap();
    assert_eq!(read(backend, 4095, 1), [0x95]);
    assert_eq!(read(backend, 4096, 4096), [0; 4096]);
    assert_eq!(read(backend, 8192, 1), [0x95]);
    for unmap in [false, true] {
        write(backend, 0, &[0x31; 16384]);
        backend.write_zeroes(101, 12500, unmap).unwrap();
        let mut expected = vec![0x31; 16384];
        expected[101..12601].fill(0);
        assert_eq!(read(backend, 0, expected.len()), expected);
    }
    backend.flush().unwrap();
    backend.flush().unwrap();
}

#[test]
fn raw_auto_selection_and_direct_uring() {
    let (_dir, path) = disk(&vec![0; 2 * K]);
    let (backend, kind) =
        open_raw_backend(&path, "raw".into(), BlockFlushMode::Barrier, true, false).unwrap();
    eprintln!("selected raw backend {kind:?}");
    check_raw(backend.as_ref());
    drop(backend);
    #[cfg(target_os = "linux")]
    match IoUringBlockBackend::open(&path, "raw".into(), BlockFlushMode::Full, false, false) {
        Ok(direct) => {
            assert_eq!(kind, RawBackendKind::IoUring);
            check_raw(&direct);
        }
        Err(err) => {
            assert!(matches!(
                err.raw_os_error(),
                Some(
                    libc::ENOSYS
                        | libc::EPERM
                        | libc::EACCES
                        | libc::ENOMEM
                        | libc::EINVAL
                        | libc::EOPNOTSUPP
                )
            ));
            assert_eq!(kind, RawBackendKind::PreadvFallback);
        }
    }
    #[cfg(not(target_os = "linux"))]
    assert_eq!(kind, RawBackendKind::PreadvFallback);
}

#[test]
fn raw_read_only_and_invalid_images() {
    let (dir, path) = disk(&[0x5a; 4096]);
    let open = |p: &Path| open_raw_backend(p, "ro".into(), BlockFlushMode::Full, false, true);
    let (backend, _) = open(&path).unwrap();
    assert!(backend.read_only());
    assert_eq!(read(backend.as_ref(), 0, 3), [0x5a; 3]);
    let buf = [1u8; 512];
    // SAFETY: buf is readable for the entire call.
    let err = unsafe { backend.writev(0, &[(buf.as_ptr(), buf.len())]) }.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(backend.discard(0, 4096).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(backend.write_zeroes(0, 1, true).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    backend.flush().unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0x5a; 4096]);
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    assert!(open(&link).is_err());
    assert!(open(dir.path()).is_err());
    fs::write(&path, []).unwrap();
    assert!(matches!(open(&path), Err(e) if e.kind() == io::ErrorKind::InvalidData));
}

#[test]
fn qcow2_extension_and_magic_are_rejected_before_raw_or_throwaway_use() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir_in(dir.path()).unwrap();
    let mode = BlockFlushMode::None;
    for (name, prefix) in [("disk.qcow2", b"raw!"), ("disk.QcOw2", b"raw!"), ("disguised.raw", b"QFI\xfb")] {
        let path = dir.path().join(name);
        let mut original = vec![0x5a; 4096];
        original[..4].copy_from_slice(prefix);
        fs::write(&path, &original).unwrap();
        let rejected = |error: Option<io::Error>| {
            let err = error.unwrap_or_else(|| panic!("accepted {name}"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name}: {err}");
            assert!(err.to_string().contains("QCOW2"), "{name}: {err}");
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
        };
        for read_only in [false, true] {
            rejected(open_raw_backend(&path, "disk".into(), mode, false, read_only).err());
        }
        // Format errors must win even if creating a scratch file would fail.
        for dir in [scratch.path().to_owned(), scratch.path().join("missing")] {
            let made = || create_unlinked_delta(&dir);
            rejected(
                open_throwaway_backend(&path, made, DiskCowMode::Auto, "disk".into(), mode, false).err(),
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn uring_unsubmitted_submit_failure_retires_ring_and_falls_back_immediately() {
    let Some(_probe) = uring::try_setup().unwrap() else { return };
    let make_disabled = |mode: BlockFlushMode| {
        // An image each, as one serves a single writer at a time.
        let (_dir, path) = disk(&vec![0x42; 16384]);
        let disabled = io_uring::IoUring::builder().setup_r_disabled().build(64).unwrap();
        let file = open_image(&path, false).unwrap();
        IoUringBlockBackend::with_single_ring(file, "fallback".into(), mode, false, false, disabled).unwrap()
    };

    // 1. Write falls back immediately to pwritev on unsubmitted EBADFD and retires the ring.
    let b_write = make_disabled(BlockFlushMode::Barrier);
    assert_eq!(b_write.live_rings(), 1);
    write(&b_write, 4096, &[0x99; 4096]);
    assert_eq!(b_write.live_rings(), 0);
    assert_eq!(read(&b_write, 4096, 4096), [0x99; 4096]);

    // 2. Read falls back immediately to preadv on unsubmitted EBADFD and retires the ring.
    let b_read = make_disabled(BlockFlushMode::Barrier);
    assert_eq!(b_read.live_rings(), 1);
    assert_eq!(read(&b_read, 4096, 4096), [0x42; 4096]);
    assert_eq!(b_read.live_rings(), 0);

    // 3. Flush falls back immediately to sync_file_barrier / sync_file_full and retires the ring.
    for mode in [BlockFlushMode::Barrier, BlockFlushMode::Full] {
        let b_flush = make_disabled(mode);
        b_flush.write_zeroes(0, 512, false).unwrap();
        assert_eq!(b_flush.live_rings(), 1);
        b_flush.flush().unwrap();
        assert_eq!(b_flush.live_rings(), 0);
    }

    // 4. Discard falls back immediately to punch_hole_file and retires the ring.
    let b_discard = make_disabled(BlockFlushMode::Barrier);
    assert_eq!(b_discard.live_rings(), 1);
    b_discard.discard(4096, 4096).unwrap();
    assert_eq!(b_discard.live_rings(), 0);
}

#[test]
fn raw_short_read_then_eof() {
    let (_dir, path) = disk(&[0x6a; 512]);
    let (backend, _) = open_raw_backend(&path, "raw".into(), BlockFlushMode::None, false, true).unwrap();
    File::options().write(true).open(path).unwrap().set_len(91).unwrap();
    let mut buf = [0; 512];
    // SAFETY: buf remains writable for the requested 512 bytes.
    let err = unsafe { backend.readv(0, &mut [(buf.as_mut_ptr(), buf.len())]) }.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(&buf[..91], &[0x6a; 91]);
}

#[test]
fn short_transfers_retry_advance_across_iovecs_and_reject_no_progress() {
    let mut buf = [0; 32];
    let ptr = buf.as_mut_ptr();
    let parts = [(ptr, 3), (ptr.wrapping_add(3), 5), (ptr.wrapping_add(16), 10)];
    for write in [false, true] {
        let mut calls = Vec::new();
        transfer(
            7,
            &parts,
            |p| p,
            write,
            |pos, iovs| {
                calls.push((pos, iovs.len(), iovs[0].iov_base.addr() - ptr.addr(), iovs[0].iov_len));
                match calls.len() {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => Ok(11),
                    3 => Ok(2),
                    _ => Ok(5),
                }
            },
        )
        .unwrap();
        assert_eq!(calls, [(7, 2, 0, 8), (7, 2, 0, 8), (18, 1, 19, 7), (20, 1, 21, 5)]);
        let err = transfer(0, &parts, |p| p, write, |_, _| Ok(0)).unwrap_err();
        assert_eq!(err.kind(), if write { io::ErrorKind::WriteZero } else { io::ErrorKind::UnexpectedEof });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn restricted_uring_rejects_disallowed_opcodes_and_permits_block_ops() {
    use io_uring::opcode;

    let Some(mut ring) = uring::try_setup().unwrap() else { return };

    // Disallowed SQE opcodes MUST be rejected by kernel restriction enforcement with -EACCES.
    let nop = opcode::Nop::new().build();
    // SAFETY: `Nop` references no external memory buffers.
    let nop_err = unsafe { uring::execute(&mut ring, nop) }.expect_err("restricted ring must reject Nop");
    assert_eq!(
        nop_err.raw_os_error(),
        Some(libc::EACCES),
        "expected EACCES for disallowed io_uring Nop, got {nop_err:?}"
    );

    let sock = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
    // SAFETY: `Socket` references no external memory buffers.
    let sock_err =
        unsafe { uring::execute(&mut ring, sock) }.expect_err("restricted ring must reject Socket");
    assert_eq!(
        sock_err.raw_os_error(),
        Some(libc::EACCES),
        "expected EACCES for disallowed io_uring Socket, got {sock_err:?}"
    );

    // Permitted block operations (readv, writev, fsync, fallocate) succeed on the restricted ring.
    let (_dir, path) = disk(&vec![0u8; 32 * 1024]);
    let file = open_image(&path, false).unwrap();
    let backend =
        IoUringBlockBackend::with_ring(file, "restricted".into(), BlockFlushMode::Full, false, false, ring)
            .unwrap();
    write(&backend, 4096, &[0xAB; 8192]);
    assert_eq!(read(&backend, 4096, 8192), [0xAB; 8192]);
    backend.flush().unwrap();
    backend.discard(4096, 4096).unwrap();
    assert_eq!(read(&backend, 4096, 4096), [0u8; 4096]);
    assert_eq!(read(&backend, 8192, 4096), [0xAB; 4096]);
}

#[cfg(target_os = "linux")]
#[test]
fn uring_flush_coalesces_retains_late_writes_and_never_forgets_a_failure() {
    use std::sync::atomic::Ordering;

    let (_dir, path) = disk(&[0; 16384]);
    for mode in [BlockFlushMode::Barrier, BlockFlushMode::Full, BlockFlushMode::None] {
        let Some(ring) = uring::try_setup().unwrap() else { return };
        let file = open_image(&path, false).unwrap();
        let b = IoUringBlockBackend::with_ring(file, "flush".into(), mode, false, false, ring).unwrap();
        let calls = || b.sync_calls.load(Ordering::Relaxed);
        b.flush().unwrap();
        assert_eq!(calls(), 0);
        write(&b, 0, &[1; 512]);
        let start = Barrier::new(8);
        thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    b.flush().unwrap();
                });
            }
        });
        if mode == BlockFlushMode::None {
            assert_eq!(calls(), 0);
            assert!(!b.writeback());
            continue;
        }
        assert_eq!(calls(), 1);
        b.write_zeroes(0, 512, false).unwrap();
        b.flush_with_sync(|| {
            write(&b, 4096, &[2; 512]);
            Ok(())
        })
        .unwrap();
        b.flush().unwrap();
        b.flush().unwrap();
        assert_eq!(calls(), 2);
        b.discard(8192, 4096).unwrap();
        assert!(b.flush_with_sync(|| Err(io::Error::other("sync failed"))).is_err());
        // The sync succeeds now, and what the kernel has dropped would be taken for saved.
        assert!(b.flush().is_err());
        assert_eq!(calls(), 3);
        // What is written later is synced all the same.
        write(&b, 0, &[3; 512]);
        assert!(b.flush().is_err() && b.flush().is_err());
        assert_eq!(calls(), 4);
    }
}

#[test]
fn raw_parallel_workers_exceed_pool_capacity() {
    let (_dir, path) = disk(&vec![0; K]);
    let (b, _) = open_raw_backend(&path, "raw".into(), BlockFlushMode::None, false, false).unwrap();
    let start = Barrier::new(12);
    thread::scope(|s| {
        for worker in 0..12 {
            let (start, b) = (&start, b.as_ref());
            s.spawn(move || {
                start.wait();
                for i in 0..32 {
                    let block = [worker as u8 + i; 4096];
                    write(b, worker * 4096, &block);
                    assert_eq!(read(b, worker * 4096, 4096), block);
                }
            });
        }
    });
}

#[test]
fn cow_read_through_partial_full_and_tail_writes_leave_base_intact() {
    let original: Vec<u8> = (0..3 * K + 925).map(|i| (1 + i % 251) as u8).collect();
    let (_dir, path) = disk(&original);
    let b = overlay(&path);
    assert_eq!(b.capacity_bytes(), original.len() as u64);
    assert_eq!(b.cluster_size(), K);
    assert_eq!(b.discard_granularity(), K as u32);
    assert_eq!(b.serial(), "base");
    assert!(!b.read_only());
    assert!(b.writeback());
    assert_eq!(read(&b, 0, original.len()), original);
    check_bounds(&b);
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (0, 0));

    let mut expected = original.clone();
    for (offset, len, byte) in [
        (0, K, 0xa2),
        (K + 131, 777, 0x11),
        (K + 153, 10, 0x12),
        (3 * K - 47, 139, 0xe7),
        (3 * K + 917, 8, 0x1d),
    ] {
        write(&b, offset, &vec![byte; len]);
        expected[offset..offset + len].fill(byte);
        assert_eq!(read(&b, 0, original.len()), expected);
    }
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (4, 0));
    b.flush().unwrap();
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn cow_scatter_read_combines_base_zero_and_delta_in_one_request() {
    let (_dir, path) = disk(&vec![0x5f; 2 * K + 9]);
    let base = FileBlockBackend::open(&path, "disk".into(), BlockFlushMode::None, false, true).unwrap();
    let delta = tempfile::NamedTempFile::new().unwrap();
    let b = CowOverlayBackend::new(Arc::new(base), delta.reopen().unwrap(), BlockFlushMode::None).unwrap();
    assert_eq!(delta.as_file().metadata().unwrap().len(), b.capacity_bytes());
    assert!(!b.writeback());
    b.discard(K as u64, K as u64).unwrap();
    write(&b, 2 * K, &[0x79; 9]);

    let mut head = [0xaa; 5];
    let mut tail = vec![0xaa; K + 7];
    let mut parts =
        [(head.as_mut_ptr(), head.len()), (std::ptr::null_mut(), 0), (tail.as_mut_ptr(), tail.len())];
    // SAFETY: head and tail each own their entire nonempty destination span.
    unsafe { b.readv((K - 3) as u64, &mut parts) }.unwrap();
    assert_eq!(head, [0x5f, 0x5f, 0x5f, 0, 0]);
    assert!(tail[..K - 2].iter().all(|&byte| byte == 0));
    assert_eq!(&tail[K - 2..], &[0x79; 9]);
    b.flush().unwrap();
}

#[test]
fn cow_whole_scatter_and_tail_writes_skip_unreadable_base() {
    let (_dir, path) = disk(&vec![0x4f; 2 * K + 13]);
    let b = overlay(&path);
    // Truncation makes any accidental base read fail immediately.
    File::options().write(true).open(&path).unwrap().set_len(0).unwrap();
    scatter_round_trip(&b, 0, 128);
    write(&b, 2 * K, &[0x7d; 13]);
    assert_eq!(read(&b, 2 * K, 13), [0x7d; 13]);
    let data = [1u8; 100];
    // SAFETY: data remains readable during the partial write.
    let err = unsafe { b.writev(K as u64, &[(data.as_ptr(), data.len())]) }.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(b.allocated_clusters(), 2);
    b.discard(K as u64, K as u64).unwrap();
    write(&b, K + 30, &data);
    let mut expected = vec![0; K];
    expected[30..130].fill(1);
    assert_eq!(read(&b, K, K), expected);
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (3, 0));
}

#[test]
fn cow_discard_whole_clusters_only_including_short_tail() {
    let original = vec![0x42; 4 * K + 71];
    let (_dir, path) = disk(&original);
    let b = overlay(&path);
    scatter_round_trip(&b, K - 37, 86);
    let mut expected = read(&b, 0, original.len());
    assert_eq!(b.allocated_clusters(), 2);

    // Partial edges remain intact, both a written and an untouched interior cluster disappear.
    b.discard(1, (4 * K - 2) as u64).unwrap();
    expected[K..3 * K].fill(0);
    assert_eq!(read(&b, 0, original.len()), expected);
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (1, 2));
    b.discard((4 * K) as u64, 71).unwrap();
    expected[4 * K..].fill(0);
    assert_eq!(b.zero_clusters(), 3);
    write(&b, K + 1, &[0xfe, 0xed]);
    expected[K + 1..K + 3].copy_from_slice(&[0xfe, 0xed]);
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (2, 2));
    assert_eq!(read(&b, 0, original.len()), expected);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn cow_write_zeroes_handles_base_delta_zero_and_partial_edges() {
    for unmap in [false, true] {
        let original = vec![0x95; 3 * K + 301];
        let (_dir, path) = disk(&original);
        let b = overlay(&path);
        write(&b, K, &vec![0x81; K]);
        write(&b, 2 * K + 193, &[0x74; 100]);
        let mut expected = read(&b, 0, original.len());
        b.write_zeroes(53, (2 * K + 140) as u64, unmap).unwrap();
        expected[53..2 * K + 193].fill(0);
        b.write_zeroes((K + 30) as u64, 111, unmap).unwrap();
        b.write_zeroes((3 * K) as u64, 301, unmap).unwrap();
        expected[3 * K..].fill(0);
        assert_eq!((b.allocated_clusters(), b.zero_clusters()), (2, 2));
        assert_eq!(read(&b, 0, original.len()), expected);

        write(&b, K + 87, &[0x35; 9]);
        expected[K + 87..K + 96].fill(0x35);
        assert_eq!((b.allocated_clusters(), b.zero_clusters()), (3, 1));
        assert_eq!(read(&b, 0, original.len()), expected);
        b.flush().unwrap();
        assert_eq!(fs::read(path).unwrap(), original);
    }
}

#[test]
fn cow_packed_stripes_keep_independent_states() {
    let (_dir, path) = disk(&[]);
    File::options().write(true).open(&path).unwrap().set_len((257 * K) as u64).unwrap();
    let b = overlay(&path);
    for index in [0, 64, 128, 192, 256, 1, 255] {
        write(&b, index * K, &[0x99]);
    }
    for index in [64, 192, 1] {
        b.discard((index * K) as u64, K as u64).unwrap();
    }
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (4, 3));
    for index in [0, 128, 256, 255] {
        assert_eq!(read(&b, index * K, 1), [0x99]);
    }
    for index in [64, 192, 1] {
        assert_eq!(read(&b, index * K, 1), [0]);
    }
}

#[test]
fn cow_concurrent_copy_up_read_write_and_discard() {
    const WORKERS: usize = 8;
    let original = vec![0x75; (WORKERS + 2) * K];
    let (_dir, path) = disk(&original);
    let b = overlay(&path);
    let start = Barrier::new(WORKERS);
    let shared = WORKERS * K;
    let raced = shared + K;
    thread::scope(|s| {
        for worker in 0..WORKERS {
            let (start, b) = (&start, &b);
            s.spawn(move || {
                let tag = worker as u8 + 1;
                let data = vec![tag; K];
                let own = worker * K;
                start.wait();
                // Simultaneous disjoint patches in the same initially untouched cluster.
                write(b, shared + worker * 512, &data[..512]);
                for i in 0..32 {
                    write(b, own, &data);
                    assert_eq!(read(b, own, K), data);
                    b.discard(own as u64, K as u64).unwrap();
                    write(b, own + i, &data[..512]);
                    assert_eq!(read(b, own, i), vec![0; i]);
                    assert_eq!(read(b, own + i, 512), data[..512]);
                    b.write_zeroes(own as u64, K as u64, i.is_multiple_of(2)).unwrap();
                    assert_eq!(read(b, own, 1024), [0; 1024]);

                    // Full-cluster reads racing with writes and discards cannot tear.
                    if (worker + i).is_multiple_of(3) {
                        b.discard(raced as u64, K as u64).unwrap();
                    } else {
                        write(b, raced, &data);
                    }
                    let snapshot = read(b, raced, K);
                    assert!(snapshot.iter().all(|&byte| byte == snapshot[0]));
                }
            });
        }
    });
    let mut expected = vec![0x75; K];
    for worker in 0..WORKERS {
        expected[worker * 512..(worker + 1) * 512].fill(worker as u8 + 1);
    }
    assert_eq!(read(&b, shared, K), expected);
    b.discard(raced as u64, K as u64).unwrap();
    assert_eq!((b.allocated_clusters(), b.zero_clusters()), (1, WORKERS as u64 + 1));
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn cow_rejects_writable_base_or_invalid_delta() {
    let (_dir, path) = disk(&[1; 512]);
    let base =
        |ro| Arc::new(FileBlockBackend::open(&path, "disk".into(), BlockFlushMode::None, false, ro).unwrap());
    assert!(
        CowOverlayBackend::new(base(false), tempfile::tempfile().unwrap(), BlockFlushMode::None).is_err()
    );
    assert!(CowOverlayBackend::new(base(true), File::open(&path).unwrap(), BlockFlushMode::None).is_err());
    let delta = tempfile::NamedTempFile::new().unwrap();
    let append = File::options().read(true).append(true).open(delta.path()).unwrap();
    assert!(CowOverlayBackend::new(base(true), append, BlockFlushMode::None).is_err());
}

#[test]
fn throwaway_backend_is_private_and_never_leaves_a_scratch_path() {
    let original = vec![0x52; 2 * K + 9];
    let (dir, path) = disk(&original);
    let work_dir = tempfile::tempdir_in(dir.path()).unwrap();
    let scratch = || create_unlinked_delta(work_dir.path());
    let probe =
        crate::os::reflink_file(File::open(&path).unwrap().as_raw_fd(), scratch().unwrap().as_raw_fd());
    let shares_blocks = probe.unwrap();

    let open =
        |mode| open_throwaway_backend(&path, scratch, mode, "ephemeral".into(), BlockFlushMode::Full, true);
    for (wanted, shared) in [(DiskCowMode::Auto, shares_blocks), (DiskCowMode::Overlay, false)] {
        let (b, mode) = open(wanted).unwrap();
        eprintln!("selected throwaway mode {mode:?}");
        assert_eq!(mode, if shared { ThrowawayImageMode::Reflink } else { ThrowawayImageMode::CowOverlay });
        assert_eq!(b.serial(), "ephemeral");
        assert!(!b.read_only());
        assert_eq!(read(b.as_ref(), 0, original.len()), original);
        write(b.as_ref(), K - 1, &[0xaa, 0xbb]);
        b.write_zeroes((K + 1) as u64, 3, true).unwrap();
        assert_eq!(read(b.as_ref(), K - 2, 7), [0x52, 0xaa, 0xbb, 0, 0, 0, 0x52]);
        b.flush().unwrap();
        assert_eq!(fs::read_dir(work_dir.path()).unwrap().count(), 0);
        drop(b);
        assert_eq!(fs::read(&path).unwrap(), original);
        let (next, _) = open(wanted).unwrap();
        assert_eq!(read(next.as_ref(), 0, original.len()), original);
    }
    assert_eq!(open(DiskCowMode::Reflink).is_ok(), shares_blocks, "never an overlay in its place");
    let link = dir.path().join("link.raw");
    symlink(&path, &link).unwrap();
    assert!(open_raw_backend(&link, "link".into(), BlockFlushMode::None, false, false).is_err());
    fs::write(&path, []).unwrap();
    assert!(open(DiskCowMode::Auto).is_err());
    assert_eq!(fs::read_dir(work_dir.path()).unwrap().count(), 0);
}
