// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::shm::{
    FUSE_IN_HEADER_LEN, FUSE_OUT_HEADER_LEN, GHFS_CTRL_FD, GhfsShmHeader, LINUX_ECONNRESET, LINUX_EINVAL,
    LINUX_ENODEV,
};
use super::*;
use crate::RaiseMsixHandler;
use guesthouse_kosm_bus_proto::{
    KOSM_BUS_MSIX_ADMIN, KOSM_BUS_MSIX_FS_NOTIFY, KOSM_BUS_MSIX_FS_REP, KOSM_BUS_RING_MAGIC,
    KOSM_FS_CTRL_MAGIC, KOSM_FS_DEPTH, KOSM_FS_GHFS_SHM_MAGIC, KOSM_FS_GHFS_SHM_VERSION, KOSM_FS_JUMBO_BYTES,
    KOSM_FS_NOTIFY_RING_OFF, KOSM_FS_REP_RING_OFF, KOSM_FS_REQ_RING_OFF, KOSM_FS_RING_CAPACITY,
    KOSM_FS_RING_DESC_OFF, KOSM_FS_SLOT_BYTES, KosmFsCtrlHeader, KosmFsNotifyDesc, KosmFsRepDesc,
    KosmFsReqDesc, KosmRingHdr, fs_notify_buf_offset, fs_slot_offset,
};
use std::mem::size_of;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Condvar;
use std::sync::atomic::{AtomicU64, fence};
use std::time::{Duration, Instant};

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/kfs_test_{}_{}_{}",
            label,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct MsixLog {
    counts: Mutex<[u64; 64]>,
    cv: Condvar,
}

impl MsixLog {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self { counts: Mutex::new([0; 64]), cv: Condvar::new() })
    }

    pub(super) fn raise(&self, vec: u32) {
        if let Ok(mut g) = self.counts.lock() {
            if (vec as usize) < g.len() {
                g[vec as usize] += 1;
            }
            self.cv.notify_all();
        }
    }

    pub(super) fn wait_at_least(&self, vec: u32, min_count: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut g = self.counts.lock().unwrap();
        while g[vec as usize] < min_count {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
            g = next;
            if res.timed_out() {
                break;
            }
        }
        g[vec as usize]
    }
}

pub(super) struct MappedFs {
    pub(super) ptr: *mut u8,
    pub(super) len: usize,
}

impl MappedFs {
    pub(super) fn map(fd: RawFd, len: usize) -> Self {
        // SAFETY: `fd` is a live POSIX shm descriptor of size `len`.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed: {}", io::Error::last_os_error());
        Self { ptr: ptr.cast(), len }
    }

    pub(super) fn ghfs_hdr(&self) -> &GhfsShmHeader {
        // SAFETY: offset 0 is page-aligned and valid for `len`.
        unsafe { &*self.ptr.cast::<GhfsShmHeader>() }
    }

    pub(super) fn ctrl_hdr(&self) -> &KosmFsCtrlHeader {
        // SAFETY: `KOSM_FS_CTRL_OFF` is 16 KiB aligned and within `len`.
        unsafe { &*self.ptr.add(KOSM_FS_CTRL_OFF as usize).cast::<KosmFsCtrlHeader>() }
    }

    pub(super) fn ring_hdr(&self, off: u32) -> &KosmRingHdr {
        // SAFETY: `off` is 16 KiB aligned and within `len`.
        unsafe { &*self.ptr.add(off as usize).cast::<KosmRingHdr>() }
    }

    pub(super) fn push_req_full(
        &self,
        slot: u16,
        token: u64,
        opcode: u32,
        nodeid: u64,
        flags: u16,
        payload: &[u8],
    ) {
        let slot_off = fs_slot_offset(slot).unwrap() as usize;
        let total_len = FUSE_IN_HEADER_LEN + payload.len() as u32;
        #[repr(C)]
        struct FuseInHdr {
            len: u32,
            opcode: u32,
            unique: u64,
            nodeid: u64,
            uid: u32,
            gid: u32,
            pid: u32,
            total_extlen: u16,
            padding: u16,
        }
        let in_hdr = FuseInHdr {
            len: total_len,
            opcode,
            unique: token,
            nodeid,
            uid: 0,
            gid: 0,
            pid: 1,
            total_extlen: 0,
            padding: 0,
        };
        // SAFETY: writing request into guest-owned slot inside mapped BAR 4 SHM.
        unsafe {
            let base = self.ptr.add(slot_off);
            std::ptr::write_unaligned(base.cast::<FuseInHdr>(), in_hdr);
            if !payload.is_empty() {
                std::ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    base.add(FUSE_IN_HEADER_LEN as usize),
                    payload.len(),
                );
            }
        }
        fence(Ordering::Release);

        let req_hdr = self.ring_hdr(KOSM_FS_REQ_RING_OFF);
        let head = req_hdr.head.load(Ordering::Relaxed);
        let idx = (head & u64::from(KOSM_FS_RING_CAPACITY - 1)) as usize;
        let desc_off =
            KOSM_FS_REQ_RING_OFF as usize + KOSM_FS_RING_DESC_OFF as usize + idx * size_of::<KosmFsReqDesc>();
        let desc = KosmFsReqDesc {
            token,
            len: total_len,
            aux: KOSM_FS_SLOT_BYTES,
            slot,
            flags,
            _pad: 0,
            _reserved: 0,
        };
        // SAFETY: `desc_off` is inside the 16 KiB REQ ring region.
        unsafe {
            std::ptr::write_volatile(self.ptr.add(desc_off).cast::<KosmFsReqDesc>(), desc);
        }
        req_hdr.head.store(head.wrapping_add(1), Ordering::Release);
    }

    pub(super) fn push_req(&self, slot: u16, token: u64, opcode: u32, payload: &[u8]) {
        self.push_req_full(slot, token, opcode, 1, 0, payload);
    }

    pub(super) fn pop_rep(&self, timeout: Duration) -> Option<KosmFsRepDesc> {
        let rep_hdr = self.ring_hdr(KOSM_FS_REP_RING_OFF);
        let deadline = Instant::now() + timeout;
        let mut spins = 0u32;
        loop {
            let tail = rep_hdr.tail.load(Ordering::Relaxed);
            let head = rep_hdr.head.load(Ordering::Acquire);
            if head != tail {
                let idx = (tail & u64::from(KOSM_FS_RING_CAPACITY - 1)) as usize;
                let desc_off = KOSM_FS_REP_RING_OFF as usize
                    + KOSM_FS_RING_DESC_OFF as usize
                    + idx * size_of::<KosmFsRepDesc>();
                // SAFETY: `desc_off` is inside the 16 KiB REP ring region.
                let desc = unsafe { std::ptr::read_volatile(self.ptr.add(desc_off).cast::<KosmFsRepDesc>()) };
                rep_hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
                return Some(desc);
            }
            if Instant::now() >= deadline {
                return None;
            }
            if spins < 256 {
                spins += 1;
                std::hint::spin_loop();
            } else if spins < 512 {
                spins += 1;
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub(super) fn pop_notify(&self, timeout: Duration) -> Option<KosmFsNotifyDesc> {
        let notify_hdr = self.ring_hdr(KOSM_FS_NOTIFY_RING_OFF);
        let deadline = Instant::now() + timeout;
        loop {
            let tail = notify_hdr.tail.load(Ordering::Relaxed);
            let head = notify_hdr.head.load(Ordering::Acquire);
            if head != tail {
                let idx = (tail & u64::from(KOSM_FS_RING_CAPACITY - 1)) as usize;
                let desc_off = KOSM_FS_NOTIFY_RING_OFF as usize
                    + KOSM_FS_RING_DESC_OFF as usize
                    + idx * size_of::<KosmFsNotifyDesc>();
                // SAFETY: `desc_off` is inside the 16 KiB NOTIFY ring region.
                let desc =
                    unsafe { std::ptr::read_volatile(self.ptr.add(desc_off).cast::<KosmFsNotifyDesc>()) };
                notify_hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
                return Some(desc);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn slot_bytes(&self, slot: u16, offset: usize, len: usize) -> Vec<u8> {
        let base = fs_slot_offset(slot).unwrap() as usize + offset;
        let mut out = vec![0u8; len];
        // SAFETY: `[base .. base + len]` lies within the mapped SHM region.
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.add(base), out.as_mut_ptr(), len);
        }
        out
    }

    #[cfg(target_os = "macos")]
    pub(super) fn slice_bytes(&self) -> &[u8] {
        // SAFETY: `self.ptr` is mapped readable for `self.len` bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for MappedFs {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from `mmap`.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

/// Compiles a tiny mock `guesthouse-fsd` binary that enforces the exact same
/// 5-FD table (`PROX_FDTYPE_PSHM` on FD 3 and host-private FD 4, exactly 5 FDs:
/// 0, 1, 2, 3, 4) and host-private `ghfs_ctrl_shm` checks as real
/// `guesthouse-fsd --shm`, then echoes requests, emits `GHFS_DB_NOTIFY` on
/// `GHFS_DB_INVAL` or opcode 9001, and simulates a crash (`_exit(42)`) on opcode 9999.
pub(super) fn build_mock_fsd(dir: &Path) -> PathBuf {
    let src = dir.join("mock_fsd.c");
    let bin = dir.join("mock_fsd");
    let code = r#"
#ifdef __linux__
#define _GNU_SOURCE
#include <dirent.h>
#include <fcntl.h>
#else
#include <libproc.h>
#endif
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define GHFS_SHM_FD 3
#define GHFS_CTRL_FD 4
#define GHFS_SHM_MAGIC 0x4b4f534d46533032ULL
#define GHFS_SHM_SIZE 0x018a0000U
#define GHFS_DATA_SHM_OFF 0x00014000U
#define GHFS_DATA_SHM_SIZE (GHFS_SHM_SIZE - GHFS_DATA_SHM_OFF)
#define GHFS_CTRL_SHM_SIZE 0x00014000U
#define GHFS_SLOTS_DATA_OFF 0x00008000U
#define GHFS_SLOT_BYTES (528U * 1024U)
#define GHFS_NOTIFY_BYTES 512U

struct ghfs_doorbell {
    uint64_t token;
    uint32_t len;
    int32_t  error;
    uint16_t slot;
    uint8_t  kind;
    uint8_t  flags;
    uint32_t aux;
};

struct ghfs_shm_header {
    uint64_t magic;
    uint32_t version;
    uint32_t depth;
    uint32_t slot_bytes;
    uint32_t jumbo_bytes;
    uint64_t host_epoch;
    uint64_t fsd_epoch;
    uint64_t inval_consumed;
    uint64_t inval_dropped;
    uint64_t notify_consumed;
    uint64_t notify_emitted;
    uint64_t notify_dropped;
};

struct fuse_in_hdr {
    uint32_t len;
    uint32_t opcode;
    uint64_t unique;
    uint64_t nodeid;
    uint32_t uid, gid, pid;
    uint16_t extlen, pad;
};

struct fuse_out_hdr {
    uint32_t len;
    int32_t  error;
    uint64_t unique;
};

static int write_all(const void *buf, size_t len) {
    const uint8_t *p = buf;
    while (len) {
        ssize_t n = write(STDOUT_FILENO, p, len);
        if (n <= 0) return 0;
        p += n;
        len -= (size_t)n;
    }
    return 1;
}

static int read_all(void *buf, size_t len) {
    uint8_t *p = buf;
    while (len) {
        ssize_t n = read(STDIN_FILENO, p, len);
        if (n <= 0) return 0;
        p += n;
        len -= (size_t)n;
    }
    return 1;
}

int main(int argc, char **argv) {
    if (argc < 4 || strcmp(argv[1], "--shm") != 0) return 10;

    /* Enforce exact 5 open FDs matching guesthouse-fsd.c::service_pipes(true). */
#ifdef __linux__
    DIR *dir = opendir("/proc/self/fd");
    if (!dir) return 11;
    int ok = 0;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        if (entry->d_name[0] == '.') continue;
        int fd = atoi(entry->d_name);
        if (fd == dirfd(dir)) continue;
        if (fd < 0 || fd > 4) return 12;
        struct stat info;
        if (fstat(fd, &info)) return 12;
        if (fd <= 1 && !S_ISFIFO(info.st_mode)) return 12;
        if (fd >= 3) {
            int seals = fcntl(fd, F_GET_SEALS);
            int required = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
            if (!S_ISREG(info.st_mode) || seals < 0 || (seals & required) != required) return 12;
        }
        ok |= 1 << fd;
    }
    closedir(dir);
#else
    struct proc_fdinfo fds[6];
    int bytes = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, fds, sizeof(fds));
    if (bytes != 5 * (int)sizeof(*fds)) return 11;
    int ok = 0;
    for (int i = 0; i < 5; i++) {
        if (fds[i].proc_fd == 0 && fds[i].proc_fdtype == PROX_FDTYPE_PIPE) ok |= 1;
        else if (fds[i].proc_fd == 1 && fds[i].proc_fdtype == PROX_FDTYPE_PIPE) ok |= 2;
        else if (fds[i].proc_fd == 2) ok |= 4;
        else if (fds[i].proc_fd == 3 && fds[i].proc_fdtype == PROX_FDTYPE_PSHM) ok |= 8;
        else if (fds[i].proc_fd == 4 && fds[i].proc_fdtype == PROX_FDTYPE_PSHM) ok |= 16;
        else return 12;
    }
#endif
    if (ok != 31) return 13;

    struct stat st, ctrl_st;
    if (fstat(GHFS_SHM_FD, &st) != 0 || (size_t)st.st_size < GHFS_SHM_SIZE) return 14;
    if (fstat(GHFS_CTRL_FD, &ctrl_st) != 0 || (size_t)ctrl_st.st_size < GHFS_CTRL_SHM_SIZE) return 14;
    uint8_t *ctrl = mmap(NULL, GHFS_CTRL_SHM_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, GHFS_CTRL_FD, 0);
    if (ctrl == MAP_FAILED) return 15;
    uint8_t *data = mmap(NULL, GHFS_DATA_SHM_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED,
                         GHFS_SHM_FD, GHFS_DATA_SHM_OFF);
    if (data == MAP_FAILED) return 15;
    close(GHFS_SHM_FD);
    close(GHFS_CTRL_FD);

    struct ghfs_shm_header *hdr = (struct ghfs_shm_header *)ctrl;
    if (hdr->magic != GHFS_SHM_MAGIC || hdr->version != 2 || hdr->depth != 32) return 16;

    uint64_t notify_seq = 0;
    struct ghfs_doorbell db;
    while (read_all(&db, sizeof(db))) {
        if (db.kind == 3 /* GHFS_DB_INVAL */) {
            if (db.len > 0) {
                __atomic_fetch_add(&hdr->inval_consumed, 1, __ATOMIC_RELEASE);
            }
            __atomic_store_n(&hdr->fsd_epoch, db.token, __ATOMIC_RELEASE);
            uint16_t nslot = (uint16_t)(notify_seq % 64);
            uint8_t *nbuf = data + (size_t)nslot * GHFS_NOTIFY_BYTES;
            struct fuse_out_hdr nh = { .len = 40, .error = 2 /* INVAL_INODE */, .unique = 0 };
            uint64_t body[3] = { 1 /* FUSE_ROOT_ID */, 0, 0 };
            memcpy(nbuf, &nh, sizeof(nh));
            memcpy(nbuf + sizeof(nh), body, sizeof(body));
            __atomic_thread_fence(__ATOMIC_RELEASE);
            notify_seq++;
            __atomic_fetch_add(&hdr->notify_emitted, 1, __ATOMIC_RELEASE);
            struct ghfs_doorbell ndb = {
                .token = notify_seq, .len = 40, .error = 2,
                .slot = nslot, .kind = 4 /* GHFS_DB_NOTIFY */, .flags = 0, .aux = 0,
            };
            if (!write_all(&ndb, sizeof(ndb))) return 17;
            continue;
        }
        if (db.kind != 1 /* GHFS_DB_REQ */) return 18;
        uint8_t *slot_ptr = data + GHFS_SLOTS_DATA_OFF + (size_t)db.slot * GHFS_SLOT_BYTES;
        struct fuse_in_hdr ih;
        memcpy(&ih, slot_ptr, sizeof(ih));

        if (ih.opcode == 9999) {
            /* Simulate sudden crash while slot is in-flight! */
            _exit(42);
        }
        if (ih.opcode == 9001) {
            /* Emit an explicit GHFS_DB_NOTIFY before replying. */
            uint16_t nslot = (uint16_t)(notify_seq % 64);
            uint8_t *nbuf = data + (size_t)nslot * GHFS_NOTIFY_BYTES;
            struct fuse_out_hdr nh = { .len = 40, .error = 2, .unique = 0 };
            uint64_t body[3] = { 42, 0, 0 };
            memcpy(nbuf, &nh, sizeof(nh));
            memcpy(nbuf + sizeof(nh), body, sizeof(body));
            __atomic_thread_fence(__ATOMIC_RELEASE);
            notify_seq++;
            __atomic_fetch_add(&hdr->notify_emitted, 1, __ATOMIC_RELEASE);
            struct ghfs_doorbell ndb = {
                .token = notify_seq, .len = 40, .error = 2,
                .slot = nslot, .kind = 4, .flags = 0, .aux = 0,
            };
            if (!write_all(&ndb, sizeof(ndb))) return 19;
        }

        uint32_t payload_len = ih.len > sizeof(ih) ? (ih.len - (uint32_t)sizeof(ih)) : 0;
        uint8_t tmp[256];
        if (payload_len > sizeof(tmp)) payload_len = sizeof(tmp);
        if (payload_len > 0) {
            memcpy(tmp, slot_ptr + sizeof(ih), payload_len);
        }
        struct fuse_out_hdr oh = {
            .len = (uint32_t)sizeof(oh) + payload_len,
            .error = 0,
            .unique = db.token,
        };
        memcpy(slot_ptr, &oh, sizeof(oh));
        if (payload_len > 0) {
            memcpy(slot_ptr + sizeof(oh), tmp, payload_len);
        }
        __atomic_thread_fence(__ATOMIC_RELEASE);
        struct ghfs_doorbell rdb = {
            .token = db.token, .len = oh.len, .error = 0,
            .slot = db.slot, .kind = 2 /* GHFS_DB_REP */, .flags = 0, .aux = 0,
        };
        if (!write_all(&rdb, sizeof(rdb))) return 20;
    }
    return 0;
}
"#;
    std::fs::write(&src, code).expect("write mock_fsd.c");
    let out = Command::new(if cfg!(target_os = "macos") { "/usr/bin/clang" } else { "cc" })
        .args(["-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("compile mock_fsd");
    assert!(out.status.success(), "clang mock_fsd failed:\n{}", String::from_utf8_lossy(&out.stderr));
    bin
}

#[test]
fn anonymous_shm_type_size_and_headers_initialized() {
    let dir = TempDir::new("pshm");
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let cfg = FsConfig {
        share_path: PathBuf::new(),
        fsd_bin: None,
        tag: "kosmtest".to_owned(),
        cache_ms: 2500,
        writable: true,
        project: true,
        noflush: true,
        quarantine: false,
        fs_supervisor_socket: None,
    };
    let svc = FsService::start(
        dir.path(),
        &cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start FsService");

    let fd = svc.shm_fd();
    assert!(fd > GHFS_CTRL_FD);

    // Verify fstat size is exact 26 MiB BAR 4 FS slice.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(fd, &mut st) }, 0);
    assert_eq!(st.st_size as u64, KOSM_BUS_BAR4_FS_SIZE);

    crate::os_fd::validate_pshm_fd(fd, KOSM_BUS_BAR4_FS_SIZE).unwrap();

    let view = MappedFs::map(fd, KOSM_BUS_BAR4_FS_SIZE as usize);
    let ghfs = view.ghfs_hdr();
    assert_eq!(ghfs.magic.load(Ordering::Acquire), KOSM_FS_GHFS_SHM_MAGIC);
    assert_eq!(ghfs.version.load(Ordering::Relaxed), KOSM_FS_GHFS_SHM_VERSION);
    assert_eq!(ghfs.depth.load(Ordering::Relaxed), KOSM_FS_DEPTH);
    assert_eq!(ghfs.slot_bytes.load(Ordering::Relaxed), KOSM_FS_SLOT_BYTES);
    assert_eq!(ghfs.jumbo_bytes.load(Ordering::Relaxed), KOSM_FS_JUMBO_BYTES);

    let ctrl = view.ctrl_hdr();
    assert_eq!(ctrl.magic.load(Ordering::Acquire), KOSM_FS_CTRL_MAGIC);
    assert_eq!(ctrl.cache_ms.load(Ordering::Relaxed), 2500);
    assert_eq!(ctrl.fsd_epoch.load(Ordering::Relaxed), 1);
    assert_eq!(ctrl.req_ring_off.load(Ordering::Relaxed), KOSM_FS_REQ_RING_OFF);
    assert_eq!(ctrl.rep_ring_off.load(Ordering::Relaxed), KOSM_FS_REP_RING_OFF);
    assert_eq!(ctrl.notify_ring_off.load(Ordering::Relaxed), KOSM_FS_NOTIFY_RING_OFF);
    assert_eq!(&ctrl.tag_bytes()[..9], b"kosmtest\0");

    let req_ring = view.ring_hdr(KOSM_FS_REQ_RING_OFF);
    let rep_ring = view.ring_hdr(KOSM_FS_REP_RING_OFF);
    let notify_ring = view.ring_hdr(KOSM_FS_NOTIFY_RING_OFF);
    assert_eq!(req_ring.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(req_ring.capacity.load(Ordering::Relaxed), KOSM_FS_RING_CAPACITY);
    assert_eq!(rep_ring.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(rep_ring.msix_vector.load(Ordering::Relaxed), u32::from(KOSM_BUS_MSIX_FS_REP));
    assert_eq!(notify_ring.magic.load(Ordering::Acquire), KOSM_BUS_RING_MAGIC);
    assert_eq!(notify_ring.msix_vector.load(Ordering::Relaxed), u32::from(KOSM_BUS_MSIX_FS_NOTIFY));
}

#[test]
fn mock_fsd_req_rep_notify_msix8_fsevents_and_crash_recovery() {
    let work = TempDir::new("e2e");
    let share = work.path().join("share");
    std::fs::create_dir_all(&share).expect("create share dir");
    let mock_bin = build_mock_fsd(work.path());

    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let cfg = FsConfig {
        share_path: share.clone(),
        fsd_bin: Some(mock_bin),
        tag: "hostshare".to_owned(),
        cache_ms: 5000,
        writable: true,
        project: false,
        noflush: true,
        quarantine: false,
        fs_supervisor_socket: None,
    };
    let svc = FsService::start(
        work.path(),
        &cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start FsService with mock_fsd");

    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);

    // 1. Standard REQ -> REP roundtrip over BAR 4 slot 3 with MSI-X 6.
    let payload = b"zero-vmm-copy-kosm-fs";
    view.push_req(3, 0x1001, 1 /* FUSE_LOOKUP */, payload);
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);

    let rep = view.pop_rep(Duration::from_secs(3)).expect("REP received");
    assert_eq!(rep.token, 0x1001);
    assert_eq!(rep.slot, 3);
    assert_eq!(rep.error, 0);
    assert_eq!(rep.len, FUSE_OUT_HEADER_LEN + payload.len() as u32);
    assert_eq!(view.slot_bytes(3, FUSE_OUT_HEADER_LEN as usize, payload.len()), payload);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_REP), 1, Duration::from_secs(2)) >= 1);

    // 2. Async GHFS_DB_NOTIFY -> KosmFsNotifyDesc + MSI-X 8 + notify_consumed ack.
    view.push_req(4, 0x2002, 9001, b"trigger-notify");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);

    let notify = view.pop_notify(Duration::from_secs(3)).expect("NOTIFY received");
    assert_eq!(notify.notify_code, 2);
    assert_eq!(notify.len, 40);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_secs(2)) >= 1);
    // Verify payload at ghfs_shm.notify_bufs[notify.slot] contains inode 42.
    let n_off = fs_notify_buf_offset(notify.slot).unwrap() as usize;
    let ino =
        unsafe { std::ptr::read_unaligned(view.ptr.add(n_off + FUSE_OUT_HEADER_LEN as usize).cast::<u64>()) };
    assert_eq!(ino, 42);

    // Kick queue 1 (NOTIFY ack) and confirm host-private ctrl_shm.hdr.notify_consumed advances
    // while guest-visible BAR-4 offset 0 notify_consumed remains 0.
    svc.kick_doorbell(KOSM_FS_QUEUE_NOTIFY);
    let deadline = Instant::now() + Duration::from_secs(2);
    while svc.ctrl_shm_notify_consumed() < 1 {
        assert!(Instant::now() < deadline, "notify_consumed did not advance");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(view.ghfs_hdr().notify_consumed.load(Ordering::Acquire), 0);

    let rep2 = view.pop_rep(Duration::from_secs(3)).expect("REP #2 received");
    assert_eq!(rep2.token, 0x2002);
    assert_eq!(rep2.error, 0);

    // 3. Native macOS FSEvents host file edit -> host-private ctrl_shm -> GHFS_DB_INVAL -> MSI-X 8.
    let prev_notify_irqs =
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), 1, Duration::from_millis(10));
    std::fs::write(share.join("live_edit.txt"), b"hello-from-macos").expect("write host file");
    assert!(
        msix.wait_at_least(u32::from(KOSM_BUS_MSIX_FS_NOTIFY), prev_notify_irqs + 1, Duration::from_secs(5),)
            > prev_notify_irqs,
        "FSEvents did not trigger MSI-X 8 notification"
    );
    assert!(svc.ctrl_shm_host_epoch() >= 1);
    assert_eq!(view.ghfs_hdr().host_epoch.load(Ordering::Acquire), 0);
    // Drain any FSEvents notifications and ack them.
    while view.pop_notify(Duration::from_millis(20)).is_some() {}
    svc.kick_doorbell(KOSM_FS_QUEUE_NOTIFY);

    // 4. Crash recovery: trigger mock_fsd _exit(42) with slot 7 in flight.
    let epoch_before = view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire);
    let restarts_before = view.ctrl_hdr().host_restarts.load(Ordering::Acquire);
    view.push_req(7, 0xdead, 9999, b"crash-now");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);

    let crash_rep = view.pop_rep(Duration::from_secs(3)).expect("in-flight -ECONNRESET rep");
    assert_eq!(crash_rep.token, 0xdead);
    assert_eq!(crash_rep.slot, 7);
    assert_eq!(crash_rep.error, LINUX_ECONNRESET);
    assert!(msix.wait_at_least(u32::from(KOSM_BUS_MSIX_ADMIN), 1, Duration::from_secs(2)) >= 1);
    assert_eq!(view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire), epoch_before + 1);
    assert_eq!(view.ctrl_hdr().host_restarts.load(Ordering::Acquire), restarts_before + 1);

    // 5. After respawn on the SAME SHM FD, a fresh request succeeds cleanly!
    view.push_req(2, 0x3003, 1, b"after-respawn");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let post_rep = view.pop_rep(Duration::from_secs(3)).expect("post-respawn REP");
    assert_eq!(post_rep.token, 0x3003);
    assert_eq!(post_rep.slot, 2);
    assert_eq!(post_rep.error, 0);
    assert_eq!(view.slot_bytes(2, FUSE_OUT_HEADER_LEN as usize, b"after-respawn".len()), b"after-respawn");

    // 6. Malformed slot/len returns immediate -EINVAL without crashing mock_fsd.
    let bad_epoch = view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire);
    let req_hdr = view.ring_hdr(KOSM_FS_REQ_RING_OFF);
    let h = req_hdr.head.load(Ordering::Relaxed);
    let idx = (h & u64::from(KOSM_FS_RING_CAPACITY - 1)) as usize;
    let desc_off =
        KOSM_FS_REQ_RING_OFF as usize + KOSM_FS_RING_DESC_OFF as usize + idx * size_of::<KosmFsReqDesc>();
    unsafe {
        std::ptr::write_volatile(
            view.ptr.add(desc_off).cast::<KosmFsReqDesc>(),
            KosmFsReqDesc {
                token: 0xbad1,
                len: 10, // < 40 (FUSE_IN_HEADER_LEN)
                aux: 0,
                slot: 1,
                flags: 0,
                _pad: 0,
                _reserved: 0,
            },
        );
    }
    req_hdr.head.store(h.wrapping_add(1), Ordering::Release);
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let bad_rep = view.pop_rep(Duration::from_secs(2)).expect("bad req -EINVAL rep");
    assert_eq!(bad_rep.token, 0xbad1);
    assert_eq!(bad_rep.error, LINUX_EINVAL);
    assert_eq!(view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire), bad_epoch);

    // 7. Explicit host reset() bumps fsd_epoch and cleanly restarts fsd on same SHM.
    let epoch_pre_reset = view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire);
    svc.reset();
    assert_eq!(view.ctrl_hdr().fsd_epoch.load(Ordering::Acquire), epoch_pre_reset + 1);
    view.push_req(5, 0x4004, 1, b"post-reset-ok");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let reset_rep = view.pop_rep(Duration::from_secs(3)).expect("post-reset REP");
    assert_eq!(reset_rep.token, 0x4004);
    assert_eq!(reset_rep.error, 0);
    assert_eq!(view.slot_bytes(5, FUSE_OUT_HEADER_LEN as usize, b"post-reset-ok".len()), b"post-reset-ok");
}

#[test]
fn dry_mode_returns_enodev_cleanly() {
    let dir = TempDir::new("dry");
    let msix = MsixLog::new();
    let m = Arc::clone(&msix);
    let cfg = FsConfig {
        share_path: PathBuf::new(),
        fsd_bin: None,
        tag: "dry".to_owned(),
        cache_ms: 0,
        writable: false,
        project: false,
        noflush: false,
        quarantine: false,
        fs_supervisor_socket: None,
    };
    let svc = FsService::start(
        dir.path(),
        &cfg,
        Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |v| m.raise(v))),
            ..HostCallbacks::default()
        }),
    )
    .expect("start dry FsService");

    let view = MappedFs::map(svc.shm_fd(), KOSM_BUS_BAR4_FS_SIZE as usize);
    view.push_req(0, 0x5555, 26 /* FUSE_INIT */, b"init");
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);
    let rep = view.pop_rep(Duration::from_secs(2)).expect("dry ENODEV rep");
    assert_eq!(rep.token, 0x5555);
    assert_eq!(rep.error, LINUX_ENODEV);
}
