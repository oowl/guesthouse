// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The helper that starts the file service.

use super::*;

#[test]
fn fs_supervisor_does_not_start_without_the_file_service() {
    let dir = TempDir::new("no-fsd");
    // A copy, as fsd may be beside the original. By `cp`, or another test's fork could have it open to write.
    let helper = dir.path().join("guesthouse-kosm-helper");
    assert!(Command::new("cp").arg(HELPER_BIN).arg(&helper).status().unwrap().success());
    let sock = dir.path().join("fs.sock");
    let out = Command::new(&helper)
        .args(["fs-supervisor", "--socket", sock.to_str().unwrap()])
        .args(["--share-path", dir.path().to_str().unwrap()])
        .output()
        .expect("run fs-supervisor");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("guesthouse-fsd"), "{out:?}");
    assert!(!sock.exists());
}

struct MappedFsTest {
    ptr: *mut u8,
    len: usize,
}

impl MappedFsTest {
    pub(super) fn map(fd: RawFd) -> Self {
        let len = KOSM_BUS_BAR4_FS_SIZE as usize;
        // SAFETY: `fd` is a valid sealed memfd of size `KOSM_BUS_BAR4_FS_SIZE`.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap fs shm failed");
        Self { ptr: ptr.cast(), len }
    }

    pub(super) fn ring_hdr(&self, off: u32) -> &KosmRingHdr {
        // SAFETY: `off` is 16 KiB aligned within the mapped BAR 4 FS slice.
        unsafe { &*self.ptr.add(off as usize).cast::<KosmRingHdr>() }
    }

    fn push_req(&self, slot: u16, token: u64, opcode: u32, payload: &[u8]) {
        const FUSE_IN_HEADER_LEN: u32 = 40;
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
            nodeid: 1,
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
            flags: 0,
            _pad: 0,
            _reserved: 0,
        };
        // SAFETY: `desc_off` is inside the REQ ring region.
        unsafe { std::ptr::write_volatile(self.ptr.add(desc_off).cast::<KosmFsReqDesc>(), desc) };
        req_hdr.head.store(head.wrapping_add(1), Ordering::Release);
    }

    fn pop_rep(&self, timeout: Duration) -> Option<KosmFsRepDesc> {
        let rep_hdr = self.ring_hdr(KOSM_FS_REP_RING_OFF);
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let tail = rep_hdr.tail.load(Ordering::Relaxed);
            let head = rep_hdr.head.load(Ordering::Acquire);
            if head != tail {
                let idx = (tail & u64::from(KOSM_FS_RING_CAPACITY - 1)) as usize;
                let desc_off = KOSM_FS_REP_RING_OFF as usize
                    + KOSM_FS_RING_DESC_OFF as usize
                    + idx * size_of::<KosmFsRepDesc>();
                // SAFETY: `desc_off` is inside the REP ring region.
                let desc = unsafe { std::ptr::read_volatile(self.ptr.add(desc_off).cast::<KosmFsRepDesc>()) };
                rep_hdr.tail.store(tail.wrapping_add(1), Ordering::Release);
                return Some(desc);
            }
            thread::sleep(Duration::from_millis(2));
        }
        None
    }

    fn slot_bytes(&self, slot: u16, offset: usize, len: usize) -> Vec<u8> {
        let base = fs_slot_offset(slot).unwrap() as usize + offset;
        let mut out = vec![0u8; len];
        // SAFETY: `[base..base+len]` lies within the mapped BAR 4 FS slice.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(base), out.as_mut_ptr(), len) };
        out
    }
}

impl Drop for MappedFsTest {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from `mmap`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

fn compile_jailed_mock_fsd(dir: &Path) -> PathBuf {
    let src = dir.join("mock_jailed_fsd.c");
    let bin = dir.join("mock_jailed_fsd");
    let code = r#"
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/resource.h>
#include <sys/socket.h>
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

    /* Verify this spawned fsd child inherited BOTH NoNewPrivs and SECCOMP_MODE_FILTER. */
    if (prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1) return 21;
    if (prctl(PR_GET_SECCOMP, 0, 0, 0, 0) != 2) return 22;

    /* Verify Landlock permits reading the exported share, while denying /etc/passwd. */
    char seed_path[512];
    int sn = snprintf(seed_path, sizeof(seed_path), "%s/seed.txt", argv[3]);
    if (sn <= 0 || (size_t)sn >= sizeof(seed_path)) return 23;
    int seed_fd = open(seed_path, O_RDONLY);
    if (seed_fd < 0) return 24;
    char seed_buf[32];
    ssize_t seed_n = read(seed_fd, seed_buf, sizeof(seed_buf));
    close(seed_fd);
    if (seed_n != 11 || memcmp(seed_buf, "hello-share", 11) != 0) return 25;

    errno = 0;
    int denied_fd = open("/etc/passwd", O_RDONLY);
    if (denied_fd >= 0 || (errno != EACCES && errno != EPERM)) return 26;

    /* Verify Landlock granted ZERO access to run_dir (sibling of share). */
    char run_sibling[512];
    int rn = snprintf(run_sibling, sizeof(run_sibling), "%s/../run-dir-sibling.txt", argv[3]);
    if (rn <= 0 || (size_t)rn >= sizeof(run_sibling)) return 50;
    errno = 0;
    int sibling_fd = open(run_sibling, O_RDONLY);
    if (sibling_fd >= 0 || (errno != EACCES && errno != EPERM)) return 51;

    /* Verify kosm_fs_supervisor seccomp blocks AF_INET, AF_UNIX, chmod, fchmodat, utimensat,
     * cross-PID prlimit64, and ptrace with EPERM. */
    errno = 0;
    if (socket(AF_INET, SOCK_STREAM, 0) != -1 || errno != EPERM) return 27;
    errno = 0;
    if (socket(AF_UNIX, SOCK_STREAM, 0) != -1 || errno != EPERM) return 52;
    errno = 0;
    if (chmod(seed_path, 0600) != -1 || errno != EPERM) return 53;
    errno = 0;
    if (fchmodat(AT_FDCWD, seed_path, 0600, 0) != -1 || errno != EPERM) return 54;
    errno = 0;
    if (utimensat(AT_FDCWD, seed_path, NULL, 0) != -1 || errno != EPERM) return 55;
    struct rlimit prl;
    errno = 0;
    if (prlimit(getppid(), RLIMIT_NOFILE, NULL, &prl) != -1 || errno != EPERM) return 56;
    errno = 0;
    if (ptrace(PTRACE_TRACEME, 0, 0, 0) != -1 || errno != EPERM) return 28;

    /* Validate the 5 inherited FDs without touching /proc (which Landlock denies). */
    for (int fd = 0; fd <= 4; fd++) {
        struct stat info;
        if (fstat(fd, &info) != 0) return 30 + fd;
        if (fd <= 1 && !S_ISFIFO(info.st_mode)) return 35 + fd;
        if (fd >= 3) {
            int seals = fcntl(fd, F_GET_SEALS);
            int required = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
            if (!S_ISREG(info.st_mode) || seals < 0 || (seals & required) != required) return 40 + fd;
        }
    }
    for (int fd = 5; fd < 64; fd++) {
        errno = 0;
        if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) return 45;
    }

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
            struct fuse_out_hdr nh = { .len = 40, .error = 2, .unique = 0 };
            uint64_t body[3] = { 1, 0, 0 };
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
    fs::write(&src, code).expect("write mock_jailed_fsd.c");
    let out = Command::new("cc")
        .args(["-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("compile mock_jailed_fsd");
    assert!(out.status.success(), "cc mock_jailed_fsd failed:\n{}", String::from_utf8_lossy(&out.stderr));
    bin
}

#[test]
fn fs_supervisor_enters_landlock_and_seccomp_spawns_child_and_exits_cleanly_on_sigterm() {
    if !kernel_supports_strict_jail() {
        return;
    }
    let dir = TempDir::new("fs_sup");
    let share = dir.path().join("share");
    fs::create_dir_all(&share).unwrap();
    fs::write(share.join("seed.txt"), b"hello-share").unwrap();
    // Place a sibling file in `run_dir` (parent of `fsd-sup.sock`) so `mock_jailed_fsd` proves
    // `run_dir` was NOT granted Landlock access after pre-jail `BoundFsdSupervisor::bind`.
    fs::write(dir.path().join("run-dir-sibling.txt"), b"private-run-dir").unwrap();
    let mock_bin = compile_jailed_mock_fsd(dir.path());
    let sock = dir.path().join("fsd-sup.sock");

    let mut helper = ChildGuard::new(
        Command::new(HELPER_BIN)
            .args([
                "fs-supervisor",
                "--socket",
                sock.to_str().unwrap(),
                "--share",
                share.to_str().unwrap(),
                "--fsd-bin",
                mock_bin.to_str().unwrap(),
                "--writable",
                "0",
                "--cache-ms",
                "1000",
            ])
            .env_remove("GUESTHOUSE_JAIL")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn guesthouse-kosm-helper fs-supervisor"),
    );

    wait_for_socket(&mut helper, &sock, Duration::from_secs(5));
    assert_eq!(fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    // Assert BOTH NoNewPrivs: 1 AND Seccomp: 2 (`kosm_fs_supervisor`).
    wait_for_jail_status(&mut helper, true, Duration::from_secs(2));

    let rep_irqs = Arc::new(AtomicU64::new(0));
    let notify_irqs = Arc::new(AtomicU64::new(0));
    let rep_cb = Arc::clone(&rep_irqs);
    let notify_cb = Arc::clone(&notify_irqs);
    let callbacks = Arc::new(HostCallbacks {
        raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| {
            if vec == u32::from(KOSM_BUS_MSIX_FS_REP) {
                rep_cb.fetch_add(1, Ordering::AcqRel);
            } else if vec == u32::from(KOSM_BUS_MSIX_FS_NOTIFY) {
                notify_cb.fetch_add(1, Ordering::AcqRel);
            }
        })),
        ..HostCallbacks::default()
    });

    // Connect real FsService (performs SupervisorClient HELLO + SCM_RIGHTS BAR 4 memfd).
    let svc = FsService::start(
        dir.path(),
        &FsConfig {
            tag: "jailed-fs".to_owned(),
            cache_ms: 1000,
            writable: false,
            fs_supervisor_socket: Some(sock.clone()),
            ..FsConfig::default()
        },
        callbacks,
    )
    .expect("connect FsService to jailed fs-supervisor");

    // Drive a real REQ -> REP roundtrip proving mock_jailed_fsd was spawned (NOT dry-mode!)
    // and executed inside inherited Landlock + kosm_fs_supervisor seccomp.
    let view = MappedFsTest::map(svc.shm_fd());
    let payload = b"jailed-fs-supervisor-live-hello";
    view.push_req(0, 0x55aa, 1, payload);
    svc.kick_doorbell(KOSM_FS_QUEUE_REQ);

    let rep = view.pop_rep(Duration::from_secs(3)).expect("jailed fs-supervisor child did not return REP");
    assert_eq!(rep.token, 0x55aa);
    assert_eq!(rep.slot, 0);
    assert_eq!(rep.error, 0, "expected live spawned fsd reply (error 0), not dry-mode error");
    assert_eq!(rep.len, 16 + payload.len() as u32);
    assert_eq!(view.slot_bytes(0, 16, payload.len()), payload);

    let rep_deadline = Instant::now() + Duration::from_secs(2);
    while rep_irqs.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < rep_deadline, "expected KOSM_BUS_MSIX_FS_REP IRQ");
        thread::sleep(Duration::from_millis(2));
    }

    // Touch a file inside share to prove inotify inside jailed fs-supervisor forwards INVAL -> NOTIFY.
    fs::write(share.join("live-change.txt"), b"changed").unwrap();
    let notify_deadline = Instant::now() + Duration::from_secs(3);
    while notify_irqs.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < notify_deadline, "expected inotify KOSM_BUS_MSIX_FS_NOTIFY IRQ");
        thread::sleep(Duration::from_millis(5));
    }

    helper.send_sigterm();
    let status = helper.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "fs-supervisor did not exit cleanly on SIGTERM: {status}");
    drop(view);
    drop(svc);
}
