# SPDX-License-Identifier: GPL-2.0-or-later
"""Offline --shm security and poison test:
python3 -IB test-shm.py [--expect-poison] /path/to/guesthouse-fsd
"""

import ctypes
import fcntl
import importlib.util
import mmap
import os
from pathlib import Path
from random import Random
import secrets
import signal
from struct import Struct, pack, unpack, unpack_from
import sys
import tempfile


DOORBELL = Struct("=QIiHBB I")
GHFS_HDR = Struct("=QIIII QQQQQQQ")
GHFS_SHM_FD = 3
GHFS_CTRL_FD = 4
GHFS_SHM_MAGIC = 0x4B4F534D46533032
GHFS_SHM_VERSION = 2
FS_DEPTH = 32
GHFS_SLOT_BYTES = 528 * 1024
GHFS_SLOT_MAX_READ = 512 * 1024
MAX_READ = 128 * 64 * 1024
GHFS_JUMBO_BYTES = MAX_READ + 16 * 1024
GHFS_PAGE_ALIGN = 16 * 1024
GHFS_INVAL_RING = 64
GHFS_INVAL_PATH_MAX = 1024
GHFS_NOTIFY_RING = 64
GHFS_NOTIFY_BYTES = 512
GHFS_DATA_SHM_OFF = GHFS_PAGE_ALIGN + GHFS_INVAL_RING * GHFS_INVAL_PATH_MAX
GHFS_NOTIFY_BUFS_OFF = GHFS_DATA_SHM_OFF
GHFS_SLOTS_OFF = GHFS_NOTIFY_BUFS_OFF + GHFS_NOTIFY_RING * GHFS_NOTIFY_BYTES
GHFS_JUMBO_OFF = GHFS_SLOTS_OFF + FS_DEPTH * GHFS_SLOT_BYTES
GHFS_SHM_SIZE = GHFS_JUMBO_OFF + GHFS_JUMBO_BYTES
GHFS_CTRL_SHM_SIZE = GHFS_DATA_SHM_OFF

GHFS_DB_REQ = 1
GHFS_DB_REP = 2
GHFS_DB_INVAL = 3
GHFS_DB_NOTIFY = 4
GHFS_DB_FLAG_JUMBO = 1 << 0
GHFS_DB_FLAG_FORGET = 1 << 1

POSIX_SPAWN_CLOEXEC_DEFAULT = 0x4000
F_DUPFD_CLOEXEC = 67

MAC = sys.platform == "darwin"
if MAC:
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.shm_open.argtypes = [ctypes.c_char_p, ctypes.c_int, ctypes.c_uint]
    libc.shm_open.restype = ctypes.c_int
    libc.shm_unlink.argtypes = [ctypes.c_char_p]
    libc.shm_unlink.restype = ctypes.c_int
    libc.fcntl.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_int]
    libc.fcntl.restype = ctypes.c_int
    libc.posix_spawnattr_init.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    libc.posix_spawnattr_setflags.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_short]
    libc.posix_spawnattr_destroy.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    libc.posix_spawn_file_actions_init.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    libc.posix_spawn_file_actions_addchdir_np.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_char_p]
    libc.posix_spawn_file_actions_adddup2.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_int, ctypes.c_int]
    libc.posix_spawn_file_actions_addinherit_np.argtypes = [ctypes.POINTER(ctypes.c_void_p), ctypes.c_int]
    libc.posix_spawn_file_actions_destroy.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    libc.posix_spawn.argtypes = [
        ctypes.POINTER(ctypes.c_int),
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.POINTER(ctypes.c_char_p),
        ctypes.POINTER(ctypes.c_char_p),
    ]


def load_service_module():
    path = Path(__file__).with_name("test-service.py")
    spec = importlib.util.spec_from_file_location("test_service", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


SVC = load_service_module()


def move_fd_above(fd, min_fd):
    if not MAC:
        duped = fcntl.fcntl(fd, fcntl.F_DUPFD_CLOEXEC, min_fd)
        os.close(fd)
        return duped
    duped = libc.fcntl(fd, F_DUPFD_CLOEXEC, min_fd)
    err = ctypes.get_errno()
    os.close(fd)
    if duped < 0:
        raise OSError(err, "F_DUPFD_CLOEXEC failed")
    return duped


def create_pshm(size):
    if MAC:
        name = f"/kfst_{secrets.token_hex(8)}".encode()
        fd = libc.shm_open(name, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600)
        if fd < 0:
            raise OSError(ctypes.get_errno(), "shm_open failed")
        libc.shm_unlink(name)
    else:
        fd = os.memfd_create("kfst")
    fd = move_fd_above(fd, GHFS_CTRL_FD + 1)
    os.ftruncate(fd, size)
    mm = mmap.mmap(fd, size, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
    return fd, mm


def read_exact(fd, n):
    out = bytearray()
    while len(out) < n:
        chunk = os.read(fd, n - len(out))
        if not chunk:
            raise EOFError("unexpected EOF from guesthouse-fsd")
        out.extend(chunk)
    return bytes(out)


def write_exact(fd, data):
    view = memoryview(data)
    while view:
        n = os.write(fd, view)
        view = view[n:]


def spawn(args, fds):
    """Starts args with fds as stdin, stdout, GHFS_SHM_FD and GHFS_CTRL_FD, and nothing else but stderr."""
    targets = (0, 1, GHFS_SHM_FD, GHFS_CTRL_FD)
    if not MAC:
        actions = [(os.POSIX_SPAWN_DUP2, fd, target) for fd, target in zip(fds, targets)]
        return os.posix_spawn(args[0], args, {}, file_actions=actions)
    argv = (ctypes.c_char_p * (len(args) + 1))(*args, None)
    envp = (ctypes.c_char_p * 1)(None)
    attr = ctypes.c_void_p()
    fa = ctypes.c_void_p()
    assert libc.posix_spawnattr_init(ctypes.byref(attr)) == 0
    assert libc.posix_spawnattr_setflags(ctypes.byref(attr), POSIX_SPAWN_CLOEXEC_DEFAULT) == 0
    assert libc.posix_spawn_file_actions_init(ctypes.byref(fa)) == 0
    assert libc.posix_spawn_file_actions_addchdir_np(ctypes.byref(fa), b"/") == 0
    for fd, target in zip(fds, targets):
        assert libc.posix_spawn_file_actions_adddup2(ctypes.byref(fa), fd, target) == 0
    assert libc.posix_spawn_file_actions_addinherit_np(ctypes.byref(fa), 2) == 0
    pid = ctypes.c_int(-1)
    rc = libc.posix_spawn(ctypes.byref(pid), args[0], ctypes.byref(fa), ctypes.byref(attr), argv, envp)
    libc.posix_spawn_file_actions_destroy(ctypes.byref(fa))
    libc.posix_spawnattr_destroy(ctypes.byref(attr))
    if rc != 0:
        raise OSError(rc, "posix_spawn guesthouse-fsd failed")
    return pid.value


class ShmSession:
    def __init__(self, helper, option, root, cache_ms=None, poison_guest_hdr=True):
        self.data_fd, self.data_mm = create_pshm(GHFS_SHM_SIZE)
        self.ctrl_fd, self.ctrl_mm = create_pshm(GHFS_CTRL_SHM_SIZE)

        # Initialize authoritative host-private control SHM header.
        self.ctrl_mm[:GHFS_HDR.size] = GHFS_HDR.pack(
            GHFS_SHM_MAGIC, GHFS_SHM_VERSION, FS_DEPTH, GHFS_SLOT_BYTES, GHFS_JUMBO_BYTES,
            0, 0, 0, 0, 0, 0, 0,
        )
        # Deliberately corrupt the guest-visible [0..80 KiB) prefix so we prove
        # guesthouse-fsd never reads geometry or metadata from BAR-4 memory!
        if poison_guest_hdr:
            self.data_mm[:GHFS_DATA_SHM_OFF] = b"\xcc" * GHFS_DATA_SHM_OFF

        req_r, req_w = os.pipe()
        rep_r, rep_w = os.pipe()
        req_r = move_fd_above(req_r, GHFS_CTRL_FD + 1)
        req_w = move_fd_above(req_w, GHFS_CTRL_FD + 1)
        rep_r = move_fd_above(rep_r, GHFS_CTRL_FD + 1)
        rep_w = move_fd_above(rep_w, GHFS_CTRL_FD + 1)

        args = SVC.service(helper, "--shm", option, root)
        if cache_ms is not None:
            args.append(cache_ms)
        try:
            self.pid = spawn([str(arg).encode() for arg in args], (req_r, rep_w, self.data_fd, self.ctrl_fd))
        except OSError:
            os.close(req_w)
            os.close(rep_r)
            raise
        finally:
            os.close(req_r)
            os.close(rep_w)

        self.tx = req_w
        self.rx = rep_r
        self.cache_ms = cache_ms or 0
        self.notifications = []
        self.closed = False

    def slot_off(self, slot):
        return GHFS_SLOTS_OFF + slot * GHFS_SLOT_BYTES

    def close(self):
        if self.closed:
            return 0
        self.closed = True
        os.close(self.tx)
        os.close(self.rx)
        _, status = os.waitpid(self.pid, 0)
        self.data_mm.close()
        self.ctrl_mm.close()
        os.close(self.data_fd)
        os.close(self.ctrl_fd)
        return os.waitstatus_to_exitcode(status)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if not self.closed:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.close()


class ShmFuse(SVC.Fuse):
    def __init__(self, session, option, requested_minor=35):
        self.session = session
        self.slot = 0
        super().__init__(None, option, requested_minor)

    def _roundtrip(self, opcode, ino, data, *, wire_len=None, db_len=None, db_flags=0):
        self.unique += 1
        slot = self.slot
        self.slot = (self.slot + 1) % FS_DEPTH
        actual_len = SVC.REQUEST.size + len(data)
        hdr_len = actual_len if wire_len is None else wire_len
        send_len = actual_len if db_len is None else db_len
        frame = SVC.REQUEST.pack(hdr_len, opcode, self.unique, ino, 0, 0, os.getpid(), 0) + data
        off = self.session.slot_off(slot)
        self.session.data_mm[off:off + len(frame)] = frame

        jumbo = bool(db_flags & GHFS_DB_FLAG_JUMBO)
        if opcode == SVC.OP["READ"] and len(data) >= 20:
            req_size = unpack_from("=I", data, 16)[0]
            if req_size > GHFS_SLOT_MAX_READ:
                jumbo = True
                db_flags |= GHFS_DB_FLAG_JUMBO

        db = DOORBELL.pack(self.unique, send_len, 0, slot, GHFS_DB_REQ, db_flags, GHFS_SLOT_BYTES)
        write_exact(self.session.tx, db)

        while True:
            raw_db = read_exact(self.session.rx, DOORBELL.size)
            tok, rlen, err, rslot, kind, rflags, _ = DOORBELL.unpack(raw_db)
            if kind == GHFS_DB_NOTIFY:
                self.session.notifications.append((tok, rlen, err, rslot))
                # Credit host-private notify_consumed.
                cur = unpack_from("=Q", self.session.ctrl_mm, 56)[0]
                self.session.ctrl_mm[56:64] = pack("=Q", cur + 1)
                continue
            assert kind == GHFS_DB_REP and tok == self.unique and rslot == slot, (kind, tok, rslot)
            rep_off = GHFS_JUMBO_OFF if (rflags & GHFS_DB_FLAG_JUMBO) else off
            rep_hdr = self.session.data_mm[rep_off:rep_off + SVC.REPLY.size]
            hsize, hstatus, htok = SVC.REPLY.unpack(rep_hdr)
            assert hsize == rlen and hstatus == err and htok == self.unique, (hsize, rlen, hstatus, err)
            body = bytes(self.session.data_mm[rep_off + SVC.REPLY.size:rep_off + rlen])
            return err, body, slot

    def __call__(self, op, ino, data=b"", *, error=0):
        status, body, _ = self._roundtrip(SVC.OP[op], ino, data)
        if not (status < 0 if error is None else status == error):
            expected = "an error" if error is None else error
            raise AssertionError(f"{op} node={ino}: got {status}, expected {expected}")
        assert not status or not body
        return body

    def file_handle(self, reply):
        fh, flags = unpack("=QI4x", reply)
        assert bool(flags & SVC.NOFLUSH) == self.noflush, flags
        if self.writable and self.session.cache_ms == 0:
            assert flags & SVC.DIRECT_IO, flags
        return fh

    def raw(self, opcode, ino, data=b"", *, length=None):
        status, body, _ = self._roundtrip(opcode, ino, data, wire_len=length)
        assert status <= 0 and (not status or not body)
        return status, body


def run_service_suite_over_shm(helper, expect_poison):
    modes = [
        ("--sandbox", 35),
        ("--sandbox-rw", 35),
        ("--sandbox-project", 35),
        ("--sandbox-project-rw", 35),
        ("--sandbox-project-rw", 31),
        ("--sandbox-quarantine-rw", 35),
        ("--sandbox-project-quarantine-rw", 35),
    ]
    if not MAC:
        modes = [mode for mode in modes if "quarantine" not in mode[0]]
    for option, minor in modes:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve() / "Shared Files"
            root.mkdir()
            root.chmod(0o700)
            (root / "empty").mkdir()
            (root / ".hidden").write_bytes(b"hidden")
            (root / ".hidden").chmod(0o755)
            (root / ".git").mkdir()
            head = root / ".git" / "HEAD"
            head.write_bytes(b"ref: refs/heads/main\n")
            head.chmod(0o444)
            outside = root.parent / "outside"
            outside.write_bytes(b"private")
            (root / "symbolic").symlink_to(outside)
            (root / "internal").symlink_to(head)
            os.link(outside, root / "hard")
            with ShmSession(helper, option, root) as sess:
                fs = ShmFuse(sess, option, minor)
                # Run full test-service.py exercise (skipping mixed_reads which writes raw pipe bytes).
                SVC.node_reuse(fs, root)
                visible = {b"empty", b".hidden", b".git"} if fs.project else {b"empty"}
                assert fs.listing(SVC.ROOT) == visible
                (root / "file").write_bytes(b"original")
                (root / "file").chmod(0o644)
                assert fs.listing(SVC.ROOT) == visible | {b"file"}
                ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"file\0"))
                if fs.project and fs.writable and fs.noflush:
                    SVC.paged_listing(fs, root)
                    SVC.handle_reuse(fs, ino)
                reader = fs.open(ino, SVC.RDONLY)
                assert fs("READ", ino, SVC.io(reader, 0, 32)) == b"original"
                if fs.project:
                    SVC.project_files(fs, root, ino)
                if not fs.project or not fs.writable:
                    SVC.deny_metadata(fs, ino, root / "file")
                SVC.moved_entries(fs, root)
                if fs.writable:
                    SVC.read_write(fs, root, ino, reader, visible)
                else:
                    SVC.read_only(fs, ino, reader)
                fs.release(ino, reader, SVC.RDONLY)
                fs("DESTROY", 0)
                if expect_poison:
                    # Confirm slot bytes past the 16-byte reply header were poisoned to 0xFF!
                    off = sess.slot_off((fs.slot - 1) % FS_DEPTH)
                    assert sess.data_mm[off + 64:off + 128] == b"\xff" * 64
                assert sess.close() == 0
        print(f"--shm {option} (7.{minor}) passed ({fs.unique} requests)")


def run_project_workload_over_shm(helper):
    """Mirrors test-project.py operations (atomic saves, modes, times, multi-MiB jumbo reads)."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        with ShmSession(helper, "--sandbox-project-rw", root, cache_ms=1000) as sess:
            fs = ShmFuse(sess, "--sandbox-project-rw")
            # 1. Atomic editor replaces & project mode + timestamps.
            vscode = SVC.node(fs("MKDIR", SVC.ROOT, SVC.MKDIR + b".vscode\0"))
            created = fs("CREATE", vscode, SVC.CREATE + b"settings.json\0")
            s_ino = SVC.node(created[:SVC.ENTRY_SIZE])
            s_fh = fs.file_handle(created[SVC.ENTRY_SIZE:])
            fs.write(s_ino, s_fh, 0, b"{}\n")
            fs.release(s_ino, s_fh, SVC.RDWR)
            for i in range(64):
                tmp_c = fs("CREATE", vscode, SVC.CREATE + b".settings.tmp\0")
                t_ino, t_fh = SVC.node(tmp_c[:SVC.ENTRY_SIZE]), fs.file_handle(tmp_c[SVC.ENTRY_SIZE:])
                body = f'{{"rev":{i}}}\n'.encode()
                fs.write(t_ino, t_fh, 0, body)
                fs("FSYNC", t_ino, pack("=Q8x", t_fh))
                fs("RENAME", vscode, pack("=Q", vscode) + b".settings.tmp\0settings.json\0")
                fs.release(t_ino, t_fh, SVC.RDWR)
            assert (root / ".vscode/settings.json").read_bytes() == b'{"rev":63}\n'

            # 2. Large 2 MiB + 17 B unaligned transfer + jumbo (>512 KiB) read + truncate.
            payload = Random(7).randbytes(2 * 1024 * 1024 + 17)
            tc = fs("CREATE", SVC.ROOT, SVC.CREATE + b"transfer.bin\0")
            f_ino, f_fh = SVC.node(tc[:SVC.ENTRY_SIZE]), fs.file_handle(tc[SVC.ENTRY_SIZE:])
            pos = 0
            while pos < len(payload):
                chunk = payload[pos:pos + SVC.MAX_WRITE]
                fs.write(f_ino, f_fh, pos, chunk)
                pos += len(chunk)
            # Jumbo read of the full 2 MiB + 17 B in one FUSE_READ!
            assert fs("READ", f_ino, SVC.io(f_fh, 0, len(payload), SVC.RDWR)) == payload
            patch = Random(9).randbytes(SVC.MAX_WRITE)
            fs.write(f_ino, f_fh, 4093, patch)
            expected = payload[:4093] + patch + payload[4093 + len(patch):]
            assert fs("READ", f_ino, SVC.io(f_fh, 0, len(expected), SVC.RDWR)) == expected
            fs("SETATTR", f_ino, SVC.truncate(f_fh, 8191))
            assert fs("READ", f_ino, SVC.io(f_fh, 0, 8193, SVC.RDWR)) == expected[:8191]
            fs.release(f_ino, f_fh, SVC.RDWR)
            assert sess.close() == 0
    print("--shm project workload (atomic replaces + 2 MiB jumbo transfer) passed")


def run_shm_security_checks(helper):
    """Verify request-shape errors fail only the request (same PID), and INVAL
    blocks intermediate symlinks and hidden dotfiles."""
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp).resolve()
        root = base / "share"
        root.mkdir()
        (root / ".hidden").mkdir()
        (root / ".hidden/secret-name").write_bytes(b"secret")
        outside = base / "outside_dir"
        outside.mkdir()
        (outside / "target").write_bytes(b"nope")
        (root / "symdir").symlink_to(outside)
        (root / "live.txt").write_bytes(b"hello")

        with ShmSession(helper, "--sandbox-rw", root, cache_ms=1000) as sess:
            fs = ShmFuse(sess, "--sandbox-rw")
            ino = SVC.node(fs("LOOKUP", SVC.ROOT, b"live.txt\0"))

            # 1. h.len != db->len -> -EINVAL, daemon stays alive.
            st, _, _ = fs._roundtrip(SVC.OP["GETATTR"], SVC.ROOT, bytes(16), wire_len=999)
            assert st == -22
            # 2. db->len too short / too large -> -EINVAL, daemon stays alive.
            st, _, _ = fs._roundtrip(SVC.OP["GETATTR"], SVC.ROOT, bytes(16), db_len=12)
            assert st == -22
            st, _, _ = fs._roundtrip(SVC.OP["GETATTR"], SVC.ROOT, bytes(16), db_len=GHFS_SLOT_BYTES)
            assert st == -22
            # 3. GETATTR with GHFS_DB_FLAG_FORGET -> -EINVAL, daemon stays alive.
            st, _, _ = fs._roundtrip(SVC.OP["GETATTR"], SVC.ROOT, bytes(16), db_flags=GHFS_DB_FLAG_FORGET)
            assert st == -22

            # 4. GHFS_DB_INVAL with hidden dotfiles -> zero notifies.
            #    Intermediate symlink (ELOOP on openat O_NOFOLLOW) -> only parent
            #    FUSE_NOTIFY_INVAL_INODE(FUSE_ROOT_ID) with zero filenames disclosed.
            def send_inval(rel_bytes, slot_idx, epoch):
                off = GHFS_PAGE_ALIGN + slot_idx * GHFS_INVAL_PATH_MAX
                sess.ctrl_mm[off:off + len(rel_bytes) + 1] = rel_bytes + b"\0"
                write_exact(sess.tx, DOORBELL.pack(epoch, len(rel_bytes), 0, slot_idx, GHFS_DB_INVAL, 0, 0))

            sess.notifications.clear()
            send_inval(b".hidden/secret-name", 0, 1)
            send_inval(b"\xe2\x80\x8c.hidden/secret-name", 2, 2)
            # Roundtrip a GETATTR to flush pipe ordering.
            fs("GETATTR", ino, bytes(16))
            assert not sess.notifications, f"unexpected notifies for hidden dotfiles: {sess.notifications}"

            send_inval(b"symdir/target", 1, 3)
            fs("GETATTR", ino, bytes(16))
            for _seq, length, code, slot in sess.notifications:
                assert code == 2, f"unexpected notify code for symlink (expected FUSE_NOTIFY_INVAL_INODE=2): {(code, slot)}"
                assert length >= 40, f"short FUSE_NOTIFY_INVAL_INODE payload: {length}"
                off = GHFS_NOTIFY_BUFS_OFF + slot * GHFS_NOTIFY_BYTES + 16
                target_ino, _, _ = unpack_from("=Qqq", sess.data_mm, off)
                assert target_ino == SVC.ROOT, f"expected root inode invalidation, got ino={target_ino}"

            # 5. GHFS_DB_INVAL on visible pinned file DOES emit notify!
            sess.notifications.clear()
            send_inval(b"live.txt", 3, 4)
            fs("GETATTR", ino, bytes(16))
            assert len(sess.notifications) >= 1, "expected notify for visible live.txt"

            # 6. Full malformed_frames (17,500+ frames) over --shm!
            (root / "folder").mkdir()
            folder = SVC.node(fs("LOOKUP", SVC.ROOT, b"folder\0"))
            total = SVC.malformed_frames(fs, root, ino, folder)
            assert sess.close() == 0
    print(f"--shm security & malformed checks passed ({total} malformed frames)")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, lambda *_: (_ for _ in ()).throw(TimeoutError("timeout")))
    signal.alarm(120)
    args = sys.argv[1:]
    expect_poison = False
    if args and args[0] == "--expect-poison":
        expect_poison = True
        args = args[1:]
    if len(args) != 1 or not __debug__:
        sys.exit(__doc__)
    helper = Path(args[0]).resolve(strict=True)
    run_service_suite_over_shm(helper, expect_poison)
    run_project_workload_over_shm(helper)
    run_shm_security_checks(helper)
