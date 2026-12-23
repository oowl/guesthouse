// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Security regression tests for Kosm-FS & `guesthouse-fsd`:
//! - `T-FS-1`: Single snapshot copy verified via `-DGHFS_TEST_POISON_SLOT`.
//! - `T-FS-2`: Concurrent BAR-4 SHM mutation races (zero TOCTOU, PID invariant).
//! - `T-FS-3`: Zero hidden host paths in BAR-4 slice + corrupt-header restart recovery.
//! - `T-FS-4`: `GETATTR` with `FORGET` flag keeps PID + 100 `RESET_SVC` capped by limiter.
//! - `P1-7`: Unicode default-ignorable / zero-width dotfile bypass checks & SHM hygiene.

use super::limiter::{MAX_RESTARTS_PER_WINDOW, RESTART_WINDOW, RestartDecision, RestartLimiter};
#[cfg(target_os = "macos")]
use super::shm::FUSE_IN_HEADER_LEN;
use super::shm::{FUSE_OUT_HEADER_LEN, GHFS_CTRL_FD, LINUX_EINVAL, canonicalize_share_path};
use super::tests::{MappedFs, MsixLog, TempDir, build_mock_fsd};
use super::*;
use crate::RaiseMsixHandler;
use guesthouse_kosm_bus_proto::{KOSM_BUS_BAR4_FS_SIZE, KOSM_FS_QUEUE_REQ, KOSM_FS_REQ_F_FORGET};
#[cfg(target_os = "macos")]
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_PAGE_SIZE, KOSM_BUS_RING_MAGIC, KOSM_FS_CTRL_MAGIC, KOSM_FS_CTRL_OFF, KOSM_FS_DEPTH,
    KOSM_FS_GHFS_SHM_MAGIC, KOSM_FS_GHFS_SHM_VERSION, KOSM_FS_JUMBO_BYTES, KOSM_FS_NOTIFY_RING_OFF,
    KOSM_FS_REP_RING_OFF, KOSM_FS_REQ_RING_OFF, KOSM_FS_SLOT_BYTES, fs_slot_offset,
};
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const FUSE_LOOKUP: u32 = 1;
const FUSE_GETATTR: u32 = 3;
#[cfg(target_os = "macos")]
const FUSE_MKDIR: u32 = 9;
#[cfg(target_os = "macos")]
const FUSE_UNLINK: u32 = 10;
#[cfg(target_os = "macos")]
const FUSE_RMDIR: u32 = 11;
#[cfg(target_os = "macos")]
const FUSE_RENAME: u32 = 12;
#[cfg(target_os = "macos")]
const FUSE_OPEN: u32 = 14;
#[cfg(target_os = "macos")]
const FUSE_READ: u32 = 15;
#[cfg(target_os = "macos")]
const FUSE_WRITE: u32 = 16;
#[cfg(target_os = "macos")]
const FUSE_RELEASE: u32 = 18;
const FUSE_INIT: u32 = 26;
#[cfg(target_os = "macos")]
const FUSE_CREATE: u32 = 35;
#[cfg(target_os = "macos")]
const FUSE_DESTROY: u32 = 38;
#[cfg(target_os = "macos")]
const FUSE_BATCH_FORGET: u32 = 42;
const FUSE_ROOT_ID: u64 = 1;

#[cfg(target_os = "macos")]
fn locate_qemu_include() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("QEMU_INCLUDE_DIR") {
        let p = PathBuf::from(env_dir);
        if p.join("standard-headers/linux/fuse.h").is_file() {
            return Some(p);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../../../../../build/mac-usb-host/qemu/include",
        "../../../build/mac-usb-host/qemu/include",
        "../../qemu/include",
    ] {
        let candidate = manifest.join(rel);
        if candidate.join("standard-headers/linux/fuse.h").is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub(super) fn compile_real_fsd(out_dir: &Path, poison_slot: bool) -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("../../mac/fsd/src/guesthouse-fsd.c");
    assert!(src.is_file(), "guesthouse-fsd.c not found at {}", src.display());
    let inc =
        locate_qemu_include().unwrap_or_else(|| super::test_fuse_hdr::materialize_fallback_include(out_dir));
    let bin = out_dir.join(if poison_slot { "guesthouse-fsd-poison" } else { "guesthouse-fsd" });

    let mut cmd = Command::new("/usr/bin/clang");
    cmd.args(["-std=gnu11", "-O2", "-Wall", "-Wextra", "-Werror"]);
    if poison_slot {
        cmd.arg("-DGHFS_TEST_POISON_SLOT");
    }
    cmd.arg("-I").arg(&inc).arg(&src).arg("-o").arg(&bin);
    let out = cmd.output().expect("run clang for guesthouse-fsd");
    assert!(out.status.success(), "clang guesthouse-fsd failed:\n{}", String::from_utf8_lossy(&out.stderr));
    bin
}

pub(super) fn fuse_init_payload() -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&7u32.to_le_bytes()); // major
    b[4..8].copy_from_slice(&35u32.to_le_bytes()); // minor
    b[8..12].copy_from_slice(&(256 * 1024u32).to_le_bytes()); // max_readahead
    let flags: u32 = (1 << 3) | (1 << 5) | (1 << 18) | (1 << 22);
    b[12..16].copy_from_slice(&flags.to_le_bytes());
    b
}

#[cfg(target_os = "macos")]
pub(super) fn fuse_io_payload(fh: u64, offset: u64, size: u32, flags: u32) -> [u8; 40] {
    let mut b = [0u8; 40];
    b[0..8].copy_from_slice(&fh.to_le_bytes());
    b[8..16].copy_from_slice(&offset.to_le_bytes());
    b[16..20].copy_from_slice(&size.to_le_bytes());
    b[32..36].copy_from_slice(&flags.to_le_bytes());
    b
}

#[cfg(target_os = "macos")]
pub(super) fn fuse_create_payload(flags: u32, mode: u32, name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(16 + name.len() + 1);
    v.extend_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&mode.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(name);
    v.push(0);
    v
}

#[cfg(target_os = "macos")]
pub(super) fn fuse_mkdir_payload(mode: u32, name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + name.len() + 1);
    v.extend_from_slice(&mode.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(name);
    v.push(0);
    v
}

#[cfg(target_os = "macos")]
fn fuse_open_payload(flags: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&flags.to_le_bytes());
    b
}

#[cfg(target_os = "macos")]
pub(super) fn fuse_release_payload(fh: u64) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[0..8].copy_from_slice(&fh.to_le_bytes());
    b
}

#[cfg(target_os = "macos")]
fn fuse_rename_payload(newdir: u64, src: &[u8], dst: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + src.len() + dst.len() + 2);
    v.extend_from_slice(&newdir.to_le_bytes());
    v.extend_from_slice(src);
    v.push(0);
    v.extend_from_slice(dst);
    v.push(0);
    v
}

pub(super) fn fuse_rpc(
    svc: &FsService,
    view: &MappedFs,
    slot: u16,
    token: u64,
    op: u32,
    nodeid: u64,
    payload: &[u8],
) -> (i32, Vec<u8>) {
    view.push_req_full(slot, token, op, nodeid, 0, payload);
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep = view.pop_rep(Duration::from_secs(3)).expect("FUSE reply received");
    assert_eq!(rep.token, token);
    assert_eq!(rep.slot, slot);
    let body_len = (rep.len as usize).saturating_sub(FUSE_OUT_HEADER_LEN as usize);
    let body =
        if body_len > 0 { view.slot_bytes(slot, FUSE_OUT_HEADER_LEN as usize, body_len) } else { Vec::new() };
    (rep.error, body)
}

#[cfg(target_os = "macos")]
pub(super) fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn start_service(
    work: &Path,
    share: &Path,
    bin: PathBuf,
    writable: bool,
    project: bool,
) -> (FsService, Arc<MsixLog>) {
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let cfg = FsConfig {
        share_path: share.to_path_buf(),
        fsd_bin: Some(bin),
        tag: "sectest".to_owned(),
        cache_ms: 1000,
        writable,
        project,
        noflush: true,
        quarantine: false,
        fs_supervisor_socket: None,
    };
    let svc = FsService::start(
        work,
        &cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start FsService");
    (svc, msix)
}

#[cfg(target_os = "macos")]
pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(target_os = "macos")]
#[test]
fn t_fs_1_poison_slot_end_to_end() {
    let work = TempDir::new("tfs1");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).expect("create share");
    let bin = compile_real_fsd(work.path(), true);

    let (svc, _msix) = start_service(work.path(), &share, bin, true, false);
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    let pid0 = svc.fsd_pid();
    assert!(pid0 > 0);

    // INIT
    let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
    assert_eq!(err, 0);

    // MKDIR + CREATE + 256 KiB WRITE + READ + RENAME + UNLINK + RMDIR all while
    // guesthouse-fsd overwrites the entire guest slot with 0xFF immediately after its single copy.
    let (err, dir_body) =
        fuse_rpc(&svc, &view, 1, 2, FUSE_MKDIR, FUSE_ROOT_ID, &fuse_mkdir_payload(0o40700, b"sub"));
    assert_eq!(err, 0);
    let dir_ino = read_u64_le(&dir_body, 0);

    let (err, create_body) = fuse_rpc(
        &svc,
        &view,
        2,
        3,
        FUSE_CREATE,
        dir_ino,
        &fuse_create_payload(2 | 0o300, 0o100600, b"blob.bin"),
    );
    assert_eq!(err, 0);
    let file_ino = read_u64_le(&create_body, 0);
    let fh = read_u64_le(&create_body, 128);

    // Full 256 KiB patterned payload (never 0xFF!).
    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 37 + 11) % 251) as u8).collect();
    let mut write_req = Vec::with_capacity(40 + payload.len());
    write_req.extend_from_slice(&fuse_io_payload(fh, 0, payload.len() as u32, 2));
    write_req.extend_from_slice(&payload);
    let (err, w_body) = fuse_rpc(&svc, &view, 3, 4, FUSE_WRITE, file_ino, &write_req);
    assert_eq!(err, 0);
    assert_eq!(u32::from_le_bytes(w_body[0..4].try_into().unwrap()) as usize, payload.len());

    // Verify exact bytes on host disk (zero 0xFF poison corruption!).
    assert_eq!(std::fs::read(share.join("sub/blob.bin")).unwrap(), payload);

    // READ back via async worker (> 64 KiB) and verify bytes.
    let (err, r_body) =
        fuse_rpc(&svc, &view, 4, 5, FUSE_READ, file_ino, &fuse_io_payload(fh, 0, payload.len() as u32, 2));
    assert_eq!(err, 0);
    assert_eq!(r_body, payload);

    // RENAME + RELEASE + UNLINK + RMDIR + DESTROY.
    let (err, _) = fuse_rpc(
        &svc,
        &view,
        5,
        6,
        FUSE_RENAME,
        dir_ino,
        &fuse_rename_payload(dir_ino, b"blob.bin", b"final.bin"),
    );
    assert_eq!(err, 0);
    let (err, _) = fuse_rpc(&svc, &view, 6, 7, FUSE_RELEASE, file_ino, &fuse_release_payload(fh));
    assert_eq!(err, 0);
    let (err, _) = fuse_rpc(&svc, &view, 7, 8, FUSE_UNLINK, dir_ino, b"final.bin\0");
    assert_eq!(err, 0);
    let (err, _) = fuse_rpc(&svc, &view, 8, 9, FUSE_RMDIR, FUSE_ROOT_ID, b"sub\0");
    assert_eq!(err, 0);
    let (err, _) = fuse_rpc(&svc, &view, 9, 10, FUSE_DESTROY, 0, &[]);
    assert_eq!(err, 0);

    assert_eq!(svc.fsd_pid(), pid0);
    assert_eq!(svc.spawn_count(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn t_fs_2_concurrent_shm_race_no_toctou() {
    let work = TempDir::new("tfs2");
    let share = work.path().join("share");
    std::fs::create_dir_all(share.join(".git")).expect("create .git");
    std::fs::write(share.join(".env"), b"TOP_SECRET_ENV=1\n").unwrap();
    std::fs::write(share.join(".git/config"), b"[core]\n\trepositoryformatversion = 0\n").unwrap();
    std::fs::write(share.join("a.txt"), b"visible-a").unwrap();
    std::fs::write(share.join("w.txt"), b"").unwrap();

    let bin = compile_real_fsd(work.path(), false);
    let (svc, _msix) = start_service(work.path(), &share, bin, true, false);
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    let pid0 = svc.fsd_pid();
    assert!(pid0 > 0);

    let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
    assert_eq!(err, 0);

    // Lookup and open w.txt for write racing.
    let (err, w_entry) = fuse_rpc(&svc, &view, 0, 2, FUSE_LOOKUP, FUSE_ROOT_ID, b"w.txt\0");
    assert_eq!(err, 0);
    let w_ino = read_u64_le(&w_entry, 0);
    let (err, w_open) = fuse_rpc(&svc, &view, 0, 3, FUSE_OPEN, w_ino, &fuse_open_payload(2));
    assert_eq!(err, 0);
    let w_fh = read_u64_le(&w_open, 0);

    let slot0_addr = (view.ptr as usize) + fs_slot_offset(0).unwrap() as usize;
    let mut tok = 10u64;

    // 1. Race fuse_write_in.size -> 0x7fffffff (10_000 iterations).
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let flipper = thread::spawn(move || {
            let size_ptr = (slot0_addr + FUSE_IN_HEADER_LEN as usize + 16) as *mut u32;
            while !stop_t.load(Ordering::Relaxed) {
                unsafe {
                    std::ptr::write_volatile(size_ptr, 0x7fff_ffff);
                    std::ptr::write_volatile(size_ptr, 16);
                }
            }
        });
        let mut req = Vec::with_capacity(56);
        req.extend_from_slice(&fuse_io_payload(w_fh, 0, 16, 2));
        req.extend_from_slice(b"0123456789abcdef");
        for _ in 0..10_000 {
            tok += 1;
            let (e, _) = fuse_rpc(&svc, &view, 0, tok, FUSE_WRITE, w_ino, &req);
            assert!(e == 0 || e == LINUX_EINVAL, "unexpected write err {e}");
        }
        stop.store(true, Ordering::Release);
        flipper.join().unwrap();
        let meta = std::fs::metadata(share.join("w.txt")).unwrap();
        assert!(meta.len() <= 16, "OOB write grew w.txt to {} bytes!", meta.len());
    }

    // 2. Race FUSE_RENAME source between "a.txt\0" and ".env\0\0" (10_000 iterations).
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let flipper = thread::spawn(move || {
            let name_ptr = (slot0_addr + FUSE_IN_HEADER_LEN as usize + 8) as *mut u8;
            let evil = b".env\0\0";
            let good = b"a.txt\0";
            while !stop_t.load(Ordering::Relaxed) {
                unsafe {
                    for (i, &b) in evil.iter().enumerate() {
                        std::ptr::write_volatile(name_ptr.add(i), b);
                    }
                    for (i, &b) in good.iter().enumerate() {
                        std::ptr::write_volatile(name_ptr.add(i), b);
                    }
                }
            }
        });
        let req = fuse_rename_payload(FUSE_ROOT_ID, b"a.txt", b"b.txt");
        for _ in 0..10_000 {
            tok += 1;
            let _ = fuse_rpc(&svc, &view, 0, tok, FUSE_RENAME, FUSE_ROOT_ID, &req);
            if share.join("b.txt").exists() {
                let _ = std::fs::rename(share.join("b.txt"), share.join("a.txt"));
            }
        }
        stop.store(true, Ordering::Release);
        flipper.join().unwrap();
        assert_eq!(std::fs::read(share.join(".env")).unwrap(), b"TOP_SECRET_ENV=1\n");
    }

    // 3. Race FUSE_UNLINK name between "nonexist000\0" and ".git/config\0" (10_000 iterations).
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let flipper = thread::spawn(move || {
            let name_ptr = (slot0_addr + FUSE_IN_HEADER_LEN as usize) as *mut u8;
            let evil = b".git/config\0";
            let good = b"nonexist000\0";
            while !stop_t.load(Ordering::Relaxed) {
                unsafe {
                    for (i, &b) in evil.iter().enumerate() {
                        std::ptr::write_volatile(name_ptr.add(i), b);
                    }
                    for (i, &b) in good.iter().enumerate() {
                        std::ptr::write_volatile(name_ptr.add(i), b);
                    }
                }
            }
        });
        for _ in 0..10_000 {
            tok += 1;
            let _ = fuse_rpc(&svc, &view, 0, tok, FUSE_UNLINK, FUSE_ROOT_ID, b"nonexist000\0");
        }
        stop.store(true, Ordering::Release);
        flipper.join().unwrap();
        assert_eq!(
            std::fs::read(share.join(".git/config")).unwrap(),
            b"[core]\n\trepositoryformatversion = 0\n"
        );
    }

    // 4. Race FUSE_BATCH_FORGET count -> 0x7fffffff (10_000 iterations).
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let flipper = thread::spawn(move || {
            let cnt_ptr = (slot0_addr + FUSE_IN_HEADER_LEN as usize) as *mut u32;
            while !stop_t.load(Ordering::Relaxed) {
                unsafe {
                    std::ptr::write_volatile(cnt_ptr, 0x7fff_ffff);
                    std::ptr::write_volatile(cnt_ptr, 0);
                }
            }
        });
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&0u32.to_le_bytes());
        for _ in 0..10_000 {
            tok += 1;
            let (e, _) = fuse_rpc(&svc, &view, 0, tok, FUSE_BATCH_FORGET, 0, &req);
            assert!(e == 0 || e == LINUX_EINVAL, "unexpected batch_forget err {e}");
        }
        stop.store(true, Ordering::Release);
        flipper.join().unwrap();
    }

    // 5. Race fuse_in_header.len -> mismatched values (10_000 iterations).
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let flipper = thread::spawn(move || {
            let len_ptr = slot0_addr as *mut u32;
            while !stop_t.load(Ordering::Relaxed) {
                unsafe {
                    std::ptr::write_volatile(len_ptr, 0xffff_ffff);
                    std::ptr::write_volatile(len_ptr, FUSE_IN_HEADER_LEN + 16);
                }
            }
        });
        let getattr = [0u8; 16];
        for _ in 0..10_000 {
            tok += 1;
            let (e, _) = fuse_rpc(&svc, &view, 0, tok, FUSE_GETATTR, FUSE_ROOT_ID, &getattr);
            assert!(e == 0 || e == LINUX_EINVAL, "unexpected getattr err {e}");
        }
        stop.store(true, Ordering::Release);
        flipper.join().unwrap();
    }

    // Daemon PID must never have changed across all 50,000 races!
    assert_eq!(svc.fsd_pid(), pid0, "guesthouse-fsd restarted during SHM race!");
    assert_eq!(svc.spawn_count(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn t_fs_3_no_hidden_path_in_bar4_and_corrupt_header_recovery() {
    let work = TempDir::new("tfs3");
    let share = work.path().join("share");
    std::fs::create_dir_all(share.join(".hidden")).expect("create .hidden");
    let bin = compile_real_fsd(work.path(), false);

    let (svc, msix) = start_service(work.path(), &share, bin, true, false);
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);

    let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
    assert_eq!(err, 0);

    // Touch hidden file AND a visible file so we know FSEvents actually delivered events.
    std::fs::write(share.join(".hidden/secret-name"), b"classified").unwrap();
    std::fs::write(share.join("visible-probe.txt"), b"ping").unwrap();
    let _ = msix.wait_at_least(
        u32::from(guesthouse_kosm_bus_proto::KOSM_BUS_MSIX_FS_NOTIFY),
        1,
        Duration::from_secs(3),
    );
    thread::sleep(Duration::from_millis(100));

    // Scan the ENTIRE 26 MiB guest-visible BAR-4 FS slice for hidden names.
    let bar4 = view.slice_bytes();
    assert!(!contains_subslice(bar4, b"secret-name"), "hidden filename leaked into BAR-4 slice!");
    assert!(!contains_subslice(bar4, b".hidden"), "hidden dir name leaked into BAR-4 slice!");
    // Also verify visible host path never entered BAR-4's reserved inval_paths region [0x4000..0x14000).
    let reserved_inval = &bar4[0x4000..0x14000];
    assert!(reserved_inval.iter().all(|&b| b == 0), "BAR-4 reserved inval region must remain zeroed");

    // Corrupt EVERY header field in the guest-visible BAR-4 slice:
    // - offset 0x0000 (legacy ghfs_shm_header page)
    // - offset 0x0190_0000 (KosmFsCtrlHeader)
    // - geometry fields of REQ / REP / NOTIFY ring headers (leaving ring cursors consistent)
    unsafe {
        std::ptr::write_bytes(view.ptr, 0xAA, KOSM_BUS_PAGE_SIZE as usize);
        std::ptr::write_bytes(view.ptr.add(KOSM_FS_CTRL_OFF as usize), 0xBB, 256);
    }
    for ring_off in [KOSM_FS_REQ_RING_OFF, KOSM_FS_REP_RING_OFF, KOSM_FS_NOTIFY_RING_OFF] {
        let hdr = view.ring_hdr(ring_off);
        hdr.magic.store(0xDEAD_BEEF, Ordering::Release);
        hdr.version.store(999, Ordering::Release);
        hdr.capacity.store(0, Ordering::Release);
    }

    let pid_before = svc.fsd_pid();
    svc.reset();

    // Wait for restarted child with a fresh PID.
    let deadline = Instant::now() + Duration::from_secs(3);
    while svc.fsd_pid() == 0 || svc.fsd_pid() == pid_before {
        assert!(Instant::now() < deadline, "guesthouse-fsd did not restart cleanly after BAR-4 corruption");
        thread::sleep(Duration::from_millis(10));
    }

    // Verify guest-visible headers were restored from host-private authority.
    assert_eq!(view.ghfs_hdr().magic.load(Ordering::Acquire), KOSM_FS_GHFS_SHM_MAGIC);
    assert_eq!(view.ghfs_hdr().version.load(Ordering::Relaxed), KOSM_FS_GHFS_SHM_VERSION);
    assert_eq!(view.ghfs_hdr().depth.load(Ordering::Relaxed), KOSM_FS_DEPTH);
    assert_eq!(view.ghfs_hdr().slot_bytes.load(Ordering::Relaxed), KOSM_FS_SLOT_BYTES);
    assert_eq!(view.ghfs_hdr().jumbo_bytes.load(Ordering::Relaxed), KOSM_FS_JUMBO_BYTES);
    assert_eq!(view.ctrl_hdr().magic.load(Ordering::Acquire), KOSM_FS_CTRL_MAGIC);
    assert_eq!(view.ring_hdr(KOSM_FS_REQ_RING_OFF).magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(view.ring_hdr(KOSM_FS_REP_RING_OFF).magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(view.ring_hdr(KOSM_FS_NOTIFY_RING_OFF).magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);

    // Fresh FUSE_INIT + FUSE_GETATTR succeeds cleanly on the restarted daemon.
    let (err, _) = fuse_rpc(&svc, &view, 1, 100, FUSE_INIT, 0, &fuse_init_payload());
    assert_eq!(err, 0);
    let (err, _) = fuse_rpc(&svc, &view, 1, 101, FUSE_GETATTR, FUSE_ROOT_ID, &[0u8; 16]);
    assert_eq!(err, 0);
}

#[test]
fn t_fs_4_forget_flag_mismatch_and_unified_restart_limiter() {
    let work = TempDir::new("tfs4");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).expect("create share");
    let mock_bin = build_mock_fsd(work.path());
    #[cfg(target_os = "macos")]
    let fsd_bin = compile_real_fsd(work.path(), false);
    #[cfg(target_os = "linux")]
    let fsd_bin = mock_bin.clone();

    // Part A: GETATTR with KOSM_FS_REQ_F_FORGET gets -EINVAL and keeps fsd PID unchanged.
    {
        let (svc, _msix) = start_service(work.path(), &share, fsd_bin.clone(), true, false);
        let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
        let pid0 = svc.fsd_pid();
        assert!(pid0 > 0);

        let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
        assert_eq!(err, 0);

        view.push_req_full(0, 2, FUSE_GETATTR, FUSE_ROOT_ID, KOSM_FS_REQ_F_FORGET, &[0u8; 16]);
        svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
        let rep = view.pop_rep(Duration::from_secs(2)).expect("reply for FORGET+GETATTR");
        assert_eq!(rep.token, 2);
        assert_eq!(rep.error, LINUX_EINVAL);
        assert_eq!(svc.fsd_pid(), pid0, "FORGET flag on GETATTR must not kill fsd");
        assert_eq!(svc.spawn_count(), 1);
    }

    // Part A2: Defense-in-depth with mock_fsd returning a non-empty reply when opcode races
    // past FsWorker's initial check: handle_fsd_rep fails only that request, never kills fsd.
    {
        let (svc, _msix) = start_service(work.path(), &share, mock_bin, true, false);
        let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
        let pid0 = svc.fsd_pid();
        assert!(pid0 > 0);

        // Send FUSE_FORGET (opcode 2) with FORGET flag AND extra payload so mock_fsd echoes
        // len = 16 + 8 = 24 bytes (!= FUSE_OUT_HEADER_LEN).
        view.push_req_full(0, 10, 2 /* FUSE_FORGET */, FUSE_ROOT_ID, KOSM_FS_REQ_F_FORGET, &[0u8; 8]);
        svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
        let rep = view.pop_rep(Duration::from_secs(2)).expect("reply for mismatched forget len");
        assert_eq!(rep.token, 10);
        assert_eq!(rep.error, LINUX_EINVAL);
        assert_eq!(svc.fsd_pid(), pid0, "mismatched forget reply must not restart fsd");
        assert_eq!(svc.spawn_count(), 1);
    }

    // Part B: 100 RESET_SVC in 1 second -> spawn count strictly capped by unified limiter.
    {
        let (svc, _msix) = start_service(work.path(), &share, fsd_bin, true, false);
        assert_eq!(svc.spawn_count(), 1);

        let start = Instant::now();
        for i in 0..100 {
            svc.reset();
            let target = start + Duration::from_millis((i + 1) * 10);
            if let Some(rem) = target.checked_duration_since(Instant::now()) {
                thread::sleep(rem);
            }
        }

        // Initial spawn (1) + at most MAX_RESTARTS_PER_WINDOW restarts in the 10 s window.
        let total_spawns = svc.spawn_count();
        let restarts = total_spawns.saturating_sub(1);
        assert!(
            restarts <= MAX_RESTARTS_PER_WINDOW as u64,
            "100 RESET_SVC in 1 s spawned {restarts} restarts (limit {MAX_RESTARTS_PER_WINDOW})"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn hidden_name_unicode_ignorable_rejected() {
    let work = TempDir::new("unicode");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).expect("create share");
    std::fs::write(share.join(".env"), b"SECRET=42\n").unwrap();
    std::fs::write(share.join("visible.txt"), b"ok").unwrap();
    let bin = compile_real_fsd(work.path(), false);

    // Non-project mode: reject all HFS+/Unicode default-ignorable dotfile aliases.
    {
        let (svc, _msix) = start_service(work.path(), &share, bin.clone(), true, false);
        let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
        let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
        assert_eq!(err, 0);

        let aliases: &[&str] = &[
            "\u{200c}.env",
            "\u{200d}.env",
            "\u{feff}.env",
            "\u{00ad}.env",
            "\u{202e}.env",
            "\u{206a}.env",
            "\u{200b}.env",
            "a\u{200c}b.txt",
        ];
        let mut tok = 10u64;
        for alias in aliases {
            let mut nul = alias.as_bytes().to_vec();
            nul.push(0);
            tok += 1;
            assert!(fuse_rpc(&svc, &view, 0, tok, FUSE_LOOKUP, FUSE_ROOT_ID, &nul).0 < 0, "LOOKUP {alias:?}");
            tok += 1;
            assert!(
                fuse_rpc(
                    &svc,
                    &view,
                    0,
                    tok,
                    FUSE_CREATE,
                    FUSE_ROOT_ID,
                    &fuse_create_payload(2 | 0o300, 0o100600, alias.as_bytes())
                )
                .0 < 0,
                "CREATE {alias:?}"
            );
            tok += 1;
            assert!(
                fuse_rpc(
                    &svc,
                    &view,
                    0,
                    tok,
                    FUSE_MKDIR,
                    FUSE_ROOT_ID,
                    &fuse_mkdir_payload(0o40700, alias.as_bytes())
                )
                .0 < 0,
                "MKDIR {alias:?}"
            );
            tok += 1;
            assert!(fuse_rpc(&svc, &view, 0, tok, FUSE_UNLINK, FUSE_ROOT_ID, &nul).0 < 0, "UNLINK {alias:?}");
            tok += 1;
            assert!(
                fuse_rpc(
                    &svc,
                    &view,
                    0,
                    tok,
                    FUSE_RENAME,
                    FUSE_ROOT_ID,
                    &fuse_rename_payload(FUSE_ROOT_ID, alias.as_bytes(), b"stolen.txt")
                )
                .0 < 0,
                "RENAME src {alias:?}"
            );
            tok += 1;
            assert!(
                fuse_rpc(
                    &svc,
                    &view,
                    0,
                    tok,
                    FUSE_RENAME,
                    FUSE_ROOT_ID,
                    &fuse_rename_payload(FUSE_ROOT_ID, b"visible.txt", alias.as_bytes())
                )
                .0 < 0,
                "RENAME dst {alias:?}"
            );
        }
        assert_eq!(std::fs::read(share.join(".env")).unwrap(), b"SECRET=42\n");
    }

    // Project mode: dot names work, but ignorable-padded "." and ".." traversal aliases are rejected.
    {
        let (svc, _msix) = start_service(work.path(), &share, bin, true, true);
        let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
        let (err, _) = fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload());
        assert_eq!(err, 0);

        assert_eq!(fuse_rpc(&svc, &view, 0, 2, FUSE_LOOKUP, FUSE_ROOT_ID, b".env\0").0, 0);
        for bad in ["\u{200c}.", "\u{200c}..", ".\u{200c}.", "\u{feff}..", "\u{200c}"] {
            let mut nul = bad.as_bytes().to_vec();
            nul.push(0);
            assert!(
                fuse_rpc(&svc, &view, 0, 10, FUSE_LOOKUP, FUSE_ROOT_ID, &nul).0 < 0,
                "project LOOKUP {bad:?}"
            );
            assert!(
                fuse_rpc(
                    &svc,
                    &view,
                    0,
                    11,
                    FUSE_CREATE,
                    FUSE_ROOT_ID,
                    &fuse_create_payload(2 | 0o300, 0o100600, bad.as_bytes())
                )
                .0 < 0,
                "project CREATE {bad:?}"
            );
        }
    }
}

#[test]
fn restart_limiter_unit_unified_budget_and_window_rollover() {
    let mut lim = RestartLimiter::with_limits(RESTART_WINDOW, MAX_RESTARTS_PER_WINDOW);
    let t0 = Instant::now();

    // First clean reset spawns immediately.
    assert_eq!(lim.schedule_restart(t0, true), RestartDecision::Now);
    lim.record_spawn(t0);

    // Subsequent restarts (whether crash or RESET_SVC) back off exponentially and share the cap.
    let mut now = t0;
    for expected_ms in [50u64, 100, 200, 400] {
        now += Duration::from_millis(10);
        assert_eq!(
            lim.schedule_restart(now, true),
            RestartDecision::Backoff(Duration::from_millis(expected_ms))
        );
        now += Duration::from_millis(expected_ms);
        lim.record_spawn(now);
    }

    // 5 spawns recorded inside 10 s -> next restart is throttled until window expires.
    let throttled = lim.schedule_restart(now + Duration::from_millis(10), true);
    assert!(matches!(throttled, RestartDecision::Throttled(d) if d > Duration::from_secs(8)));

    // After RESTART_WINDOW elapses from oldest spawn, a new slot opens.
    let after_window = t0 + RESTART_WINDOW + Duration::from_millis(1);
    assert!(lim.throttle_remaining(after_window).is_none());
}

#[test]
fn shm_hygiene_cloexec_and_canonical_share_rejects_symlink() {
    let work = TempDir::new("hygiene");
    let real_dir = work.path().join("real");
    let link_dir = work.path().join("link");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

    // Canonicalization resolves /tmp -> /private/tmp on a real directory.
    let canon = canonicalize_share_path(&real_dir).expect("canonicalize real dir");
    assert!(canon.starts_with("/private/tmp") || canon == real_dir);
    // Final-component symlink share root is rejected.
    assert!(canonicalize_share_path(&link_dir).is_err());

    // Verify FD_CLOEXEC is set on FsService's SHM FD and FD > GHFS_CTRL_FD.
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let cfg = FsConfig { share_path: PathBuf::new(), fsd_bin: None, ..FsConfig::default() };
    let svc = FsService::start(
        work.path(),
        &cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .unwrap();
    let fd = svc.shm_fd();
    assert!(fd > GHFS_CTRL_FD);
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0, "SHM FD must carry FD_CLOEXEC");
}

#[cfg(target_os = "macos")]
#[test]
fn inval_filters_disallowed_symlink_hardlink_and_unknown_deleted_names() {
    let work = TempDir::new("inval_filter");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).expect("create share");
    std::fs::write(share.join("known.txt"), b"hello").unwrap();
    std::fs::write(share.join("base.txt"), b"hardlink-target").unwrap();
    let bin = compile_real_fsd(work.path(), false);

    let (svc, msix) = start_service(work.path(), &share, bin, true, false);
    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    assert_eq!(fuse_rpc(&svc, &view, 0, 1, FUSE_INIT, 0, &fuse_init_payload()).0, 0);

    // Guest looks up `known.txt` and `base.txt` so they are tracked in fsd's node table.
    assert_eq!(fuse_rpc(&svc, &view, 0, 2, FUSE_LOOKUP, FUSE_ROOT_ID, b"known.txt\0").0, 0);
    assert_eq!(fuse_rpc(&svc, &view, 0, 3, FUSE_LOOKUP, FUSE_ROOT_ID, b"base.txt\0").0, 0);

    // Create disallowed entries (symlink + hardlink) and delete an untracked file on the host.
    std::os::unix::fs::symlink("/etc/hosts", share.join("secret-symlink-leak")).unwrap();
    std::fs::hard_link(share.join("base.txt"), share.join("secret-hardlink-leak")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", share.join("deleted-symlink-leak")).unwrap();
    std::fs::remove_file(share.join("deleted-symlink-leak")).unwrap();
    std::fs::create_dir_all(share.join("untracked-parent/secret-child-dir")).unwrap();
    std::fs::write(share.join("untracked-parent/secret-child-dir/deep-secret-name"), b"x").unwrap();
    std::fs::remove_dir_all(share.join("untracked-parent")).unwrap();

    // Also delete the previously looked-up `known.txt` and touch an allowed visible file.
    std::fs::remove_file(share.join("known.txt")).unwrap();
    std::fs::write(share.join("allowed-visible-probe.txt"), b"ok").unwrap();

    let _ = msix.wait_at_least(
        u32::from(guesthouse_kosm_bus_proto::KOSM_BUS_MSIX_FS_NOTIFY),
        1,
        Duration::from_secs(3),
    );
    thread::sleep(Duration::from_millis(120));

    let bar4 = view.slice_bytes();
    assert!(!contains_subslice(bar4, b"secret-symlink-leak"), "symlink filename leaked into BAR-4 notify!");
    assert!(!contains_subslice(bar4, b"secret-hardlink-leak"), "hardlink filename leaked into BAR-4 notify!");
    assert!(
        !contains_subslice(bar4, b"deleted-symlink-leak"),
        "deleted symlink filename leaked into BAR-4 notify!"
    );
    assert!(
        !contains_subslice(bar4, b"deep-secret-name"),
        "untracked subdir filename leaked into BAR-4 notify!"
    );
    assert!(
        !contains_subslice(bar4, b"secret-child-dir"),
        "untracked intermediate dir filename leaked into BAR-4 notify!"
    );
    assert!(
        contains_subslice(bar4, b"allowed-visible-probe.txt"),
        "allowed visible file invalidation should still be emitted"
    );
}
