# SPDX-License-Identifier: GPL-2.0-or-later
"""Offline service check: python3 -IB test-service.py /path/to/guesthouse-fsd"""

import os
from pathlib import Path
from random import Random
import signal
from struct import Struct, pack, unpack, unpack_from
import subprocess
import sys
import tempfile
from time import time_ns


# Linux FUSE 7.31+ (standard-headers/linux/fuse.h), including Linux open flags.
OP = dict(LOOKUP=1, FORGET=2, GETATTR=3, SETATTR=4, SYMLINK=6, MKDIR=9, UNLINK=10,
          RMDIR=11, RENAME=12, LINK=13, OPEN=14, READ=15, WRITE=16, RELEASE=18,
          FSYNC=20, FLUSH=25, INIT=26, OPENDIR=27, READDIR=28, RELEASEDIR=29,
          FSYNCDIR=30, CREATE=35, DESTROY=38, BATCH_FORGET=42, RENAME2=45)
REQUEST = Struct("=IIQQIIII")
REPLY = Struct("=IiQ")
DIRENT = Struct("=QQII")
ENTRY_SIZE = 128
ROOT = 1
RDONLY, WRONLY, RDWR, TRUNC = 0, 1, 2, 0o1000
DIRECT_IO = 1
NOFLUSH = 1 << 5
PARALLEL_DIROPS = 1 << 18
MAX_WRITE = 256 * 1024
MAX_PAGES = 128
MAX_READ = MAX_PAGES * 65536
EROFS = -30
MODE, UID, GID, SIZE, ATIME, MTIME, FH, ATIME_NOW, MTIME_NOW = (1 << i for i in range(9))
SECOND = 10**9
EXCLUSIVE = 0o100 | 0o200  # O_CREAT | O_EXCL
CREATE = pack("=IIII", RDWR | EXCLUSIVE, 0o100600, 0, 0)
MKDIR = pack("=II", 0o40700, 0)


def service(helper, *args):
    """What starts the service. On Linux it only runs confined, and guesthouse-kosm-helper sees to that."""
    if sys.platform == "darwin":
        return [helper, *args]
    return [sys.executable, "-IB", Path(__file__).with_name("confine.py"), helper, *args]


def io(fh, offset, size, flags=RDONLY):
    # fuse_read_in and fuse_write_in have the same layout.
    return pack("=QQIIQII", fh, offset, size, 0, 0, flags, 0)


def setattr_in(valid, *, fh=0, size=0, mode=0, uid=0, gid=0, atime=0, mtime=0):
    a, an = divmod(atime, SECOND)
    m, mn = divmod(mtime, SECOND)
    return pack("=I4xQQ8xQQ8xII4xI4xII4x", valid, fh, size, a, m, an, mn, mode, uid, gid)


def truncate(fh, size):
    return setattr_in(SIZE | FH, fh=fh, size=size)


def project_attr(reply, owner_mode):
    # fuse_entry_out and fuse_attr_out both end in a fuse_attr.
    assert len(reply) in (ENTRY_SIZE, 104)
    mode, uid, gid = unpack("=60xI4xII12x", reply[-88:])
    assert (uid, gid) == (1000, 1000), (uid, gid)
    assert mode & 0o7777 == owner_mode, oct(mode)


def metadata(path):
    st = path.stat()
    return st.st_mode, st.st_uid, st.st_gid, st.st_atime_ns, st.st_mtime_ns


def deny_metadata(fs, ino, path):
    before = metadata(path)
    for data in (setattr_in(MODE, mode=0o755), setattr_in(MTIME, mtime=1234567890 * SECOND)):
        fs("SETATTR", ino, data, error=None if fs.writable else EROFS)
        assert metadata(path) == before, path


def node(entry):
    assert len(entry) == ENTRY_SIZE
    ident, = unpack_from("=Q", entry)
    assert ident > ROOT
    return ident


class Fuse:
    def __init__(self, process, option, requested_minor=35):
        self.process = process
        self.writable = option.endswith("-rw")
        self.project = option.startswith("--sandbox-project")
        self.quarantine = "quarantine" in option
        self.unique = 0
        flags = (1 << 3) | (1 << 5) | (1 << 22)  # ATOMIC_O_TRUNC, BIG_WRITES, MAX_PAGES
        if requested_minor >= 35:
            flags |= PARALLEL_DIROPS
        init = self("INIT", 0, pack("=IIII", 7, requested_minor, MAX_WRITE, flags))
        assert unpack_from("=I", init, 12)[0] & PARALLEL_DIROPS == flags & PARALLEL_DIROPS
        major, minor, max_write = unpack("=II12xI40x", init)
        assert unpack_from("=H", init, 28) == (MAX_PAGES,)
        self.noflush = requested_minor >= 35
        assert (major, minor) == (7, 35 if self.noflush else 31), (major, minor)
        if self.writable:
            assert max_write == MAX_WRITE, max_write

    def __call__(self, op, ino, data=b"", *, error=0):
        """One outstanding frame. error=None accepts any Linux error."""
        self.unique += 1
        label = f"{op} node={ino} unique={self.unique}"
        header = REQUEST.pack(REQUEST.size + len(data), OP[op], self.unique, ino,
                              0, 0, os.getpid(), 0)
        self.process.stdin.write(header + data)
        self.process.stdin.flush()
        header = self.process.stdout.read(REPLY.size)
        assert len(header) == REPLY.size, f"{label}: short reply header"
        size, status, token = REPLY.unpack(header)
        assert token == self.unique and REPLY.size <= size <= REPLY.size + MAX_READ, label
        if not (status < 0 if error is None else status == error):
            expected = "an error" if error is None else error
            raise AssertionError(f"{label}: got {status}, expected {expected}")
        body = self.process.stdout.read(size - REPLY.size)
        assert len(body) == size - REPLY.size and (not status or not body), label
        return body

    def raw(self, opcode, ino, data=b"", *, length=None):
        """Any frame at all. Only the reply's framing is checked, and its status is returned."""
        self.unique += 1
        size = REQUEST.size + len(data) if length is None else length
        self.process.stdin.write(REQUEST.pack(size, opcode, self.unique, ino, 0, 0, os.getpid(), 0) + data)
        self.process.stdin.flush()
        header = self.process.stdout.read(REPLY.size)
        assert len(header) == REPLY.size, f"opcode {opcode} unique={self.unique}: service ended"
        size, status, token = REPLY.unpack(header)
        assert token == self.unique and REPLY.size <= size <= REPLY.size + MAX_READ and status <= 0
        body = self.process.stdout.read(size - REPLY.size)
        assert len(body) == size - REPLY.size and (not status or not body)
        return status, body

    def file_handle(self, reply):
        fh, flags = unpack("=QI4x", reply)
        assert bool(flags & NOFLUSH) == self.noflush, flags
        if self.writable:
            assert flags & DIRECT_IO, flags
        return fh

    def open(self, ino, flags):
        return self.file_handle(self("OPEN", ino, pack("=II", flags, 0)))

    def release(self, ino, fh, flags):
        self("RELEASE", ino, pack("=QI12x", fh, flags))

    def write(self, ino, fh, offset, data, flags=RDWR):
        result = self("WRITE", ino, io(fh, offset, len(data), flags) + data)
        assert unpack("=I4x", result) == (len(data),), "short write"

    def listing(self, ino, sync=False, size=4096):
        fh, = unpack("=Q8x", self("OPENDIR", ino, bytes(8)))
        data = self("READDIR", ino, io(fh, 0, size))
        names = set()
        pos = 0
        while pos < len(data):
            _, _, length, _ = DIRENT.unpack_from(data, pos)
            pos += DIRENT.size
            name = data[pos:pos + length]
            assert length and name not in names, name
            names.add(name)
            pos += (length + 7) & ~7
        assert pos == len(data)
        if sync:
            self("FSYNCDIR", ino, pack("=Q8x", fh))
        self("RELEASEDIR", ino, pack("=Q16x", fh))
        return names - {b".", b".."}


def read_only(fs, ino, fh):
    for flags in (WRONLY, RDWR, WRONLY | TRUNC):
        fs("OPEN", ino, pack("=II", flags, 0), error=EROFS)
    fs("WRITE", ino, io(fh, 0, 1) + b"x", error=EROFS)
    fs("SETATTR", ino, truncate(fh, 0), error=EROFS)
    fs("CREATE", ROOT, CREATE + b"new\0", error=EROFS)
    fs("MKDIR", ROOT, MKDIR + b"new\0", error=EROFS)
    fs("RMDIR", ROOT, b"empty\0", error=EROFS)
    fs("RENAME", ROOT, pack("=Q", ROOT) + b"file\0new\0", error=EROFS)
    fs("RENAME2", ROOT, pack("=Q8x", ROOT) + b"file\0new\0", error=EROFS)
    fs("UNLINK", ROOT, b"file\0", error=EROFS)


def read_write(fs, root, old, reader, visible):
    directory = node(fs("MKDIR", ROOT, MKDIR + b"work\0"))
    assert node(fs("LOOKUP", ROOT, b"work\0")) == directory
    created = fs("CREATE", directory, CREATE + b"draft\0")
    ino = node(created[:ENTRY_SIZE])
    fh = fs.file_handle(created[ENTRY_SIZE:])
    assert node(fs("LOOKUP", directory, b"draft\0")) == ino != old
    assert fs.listing(directory) == {b"draft"}
    draft = root / "work" / "draft"

    payload = Random(0).randbytes(MAX_WRITE)
    fs.write(ino, fh, 0, payload)
    writer = fs.open(ino, WRONLY)
    other = fs.open(ino, RDONLY)
    assert len({reader, writer, other, fh}) == 4
    fs("READ", ino, io(writer, 0, 1), error=None)
    fs("WRITE", ino, io(other, 0, 1, RDWR) + b"x", error=None)
    fs("SETATTR", ino, truncate(other, 0), error=None)
    fs("READ", old, io(other, 0, 1), error=None)
    fs("WRITE", old, io(fh, 0, 1) + b"x", error=None)
    fs("WRITE", ino, io(fh, 0, 2) + b"x", error=None)
    fs("WRITE", ino, io(fh, 2**63 - 1, 1) + b"x", error=None)
    fs("SETATTR", ino, truncate(fh, 2**63), error=None)

    fs.write(ino, writer, 4093, b"changed", WRONLY)
    expected = payload[:4093] + b"changed" + payload[4100:]
    assert fs("READ", ino, io(other, 4091, 12)) == expected[4091:4103]
    assert fs("READ", ino, io(other, 0, MAX_WRITE)) == draft.read_bytes() == expected
    fs.release(ino, writer, WRONLY)
    fs("WRITE", ino, io(writer, 0, 1, WRONLY) + b"x", error=None)
    fs.release(ino, other, RDONLY)

    expected = expected[:8193]
    result = fs("SETATTR", ino, truncate(fh, len(expected)))
    assert unpack_from("=Q", result, 24) == (len(expected),)  # fuse_attr_out.attr.size
    fs("FLUSH", ino, pack("=Q16x", fh))
    fs("FSYNC", ino, pack("=Q8x", fh))
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == draft.read_bytes() == expected

    # Publish over an existing file while both versions are still open.
    fs("RENAME2", directory, pack("=QI4x", ROOT, 1) + b"draft\0file\0", error=-17)
    assert (root / "file").read_bytes() == b"original"
    identity = draft.stat().st_ino
    fs("RENAME", directory, pack("=Q", ROOT) + b"draft\0file\0")
    assert not draft.exists() and (root / "file").stat().st_ino == identity
    fs("LOOKUP", directory, b"draft\0", error=None)
    assert node(fs("LOOKUP", ROOT, b"file\0")) == ino
    assert unpack_from("=Q", fs("GETATTR", ino, bytes(16)), 24) == (len(expected),)
    assert fs.listing(directory, sync=True) == set()
    assert fs.listing(ROOT, sync=True) == visible | {b"file", b"work"}
    assert fs("READ", old, io(reader, 0, 32)) == b"original"
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == expected
    assert (root / "file").read_bytes() == expected
    published = root.parent.name.encode() + b".bin"
    fs("RENAME2", ROOT, pack("=Q8x", ROOT) + b"file\0" + published + b"\0")
    assert node(fs("LOOKUP", ROOT, published + b"\0")) == ino
    assert fs.listing(ROOT) == visible | {published, b"work"}
    fresh = fs.open(ino, RDONLY)
    assert fresh not in (reader, fh)
    assert fs("READ", ino, io(fresh, 0, MAX_WRITE)) == expected
    fs.release(ino, fresh, RDONLY)
    fs("UNLINK", ROOT, published + b"\0")
    fs("WRITE", ino, io(fh, 0, 1) + b"x", error=None)
    assert fs("READ", ino, io(fh, 0, MAX_WRITE, RDWR)) == expected
    fs.release(ino, fh, RDWR)
    fs("RMDIR", ROOT, b"work\0")
    assert fs.listing(ROOT) == visible


def moved_entries(fs, root):
    # A host move, hidden rename, or hard link must revoke new opens, stats, and writes.
    folder = root / "moving"
    folder.mkdir()
    item = folder / "data"
    item.write_bytes(b"keep")
    directory = node(fs("LOOKUP", ROOT, b"moving\0"))
    ino = node(fs("LOOKUP", directory, b"data\0"))
    outside = root.parent / "moved"
    targets = (outside,) if fs.project else (root / ".hidden-dir", outside)

    def check_denied(fh=None):
        fs("OPEN", ino, pack("=II", RDONLY, 0), error=None)
        fs("GETATTR", ino, bytes(16), error=None)
        if fs.writable:
            fs("OPEN", ino, pack("=II", WRONLY | TRUNC, 0), error=None)
            if fh is not None:
                fs("WRITE", ino, io(fh, 0, 1, RDWR) + b"x", error=None)
                fs("SETATTR", ino, truncate(fh, 0), error=None)

    # First while unopened (pinned only in dcache), then while already open.
    for open_mode in (None, RDWR if fs.writable else RDONLY):
        fh = fs.open(ino, open_mode) if open_mode is not None else None
        os.link(item, outside)
        deny_metadata(fs, ino, outside)
        check_denied(fh)
        assert outside.read_bytes() == b"keep"
        outside.unlink()
        if not fs.project:
            dot = folder / ".dot"
            item.rename(dot)
            check_denied(fh)
            dot.rename(item)
        for target in targets:
            folder.rename(target)
            deny_metadata(fs, ino, target / "data")
            fs("GETATTR", directory, bytes(16), error=None)
            if fs.writable:
                fs("CREATE", directory, CREATE + b"bad\0", error=None)
                fs("UNLINK", directory, b"data\0", error=None)
            check_denied(fh)
            assert (target / "data").read_bytes() == b"keep"
            target.rename(folder)
        if fh is not None:
            fs.release(ino, fh, open_mode)
    if fs.writable:
        fh = fs.open(ino, WRONLY | TRUNC)
        assert item.read_bytes() == b""
        fs.write(ino, fh, 0, b"new", WRONLY)
        fs.release(ino, fh, WRONLY)
        assert item.read_bytes() == b"new"
        fs("SETATTR", ino, setattr_in(SIZE, size=2))
        assert item.read_bytes() == b"ne"
    item.unlink()
    folder.rmdir()


def project_times(fs, ino, path):
    def change(valid, **times):
        reply = fs("SETATTR", ino, setattr_in(valid, **times))
        a, m, an, mn = unpack_from("=QQ8xII", reply, 40)
        result = a * SECOND + an, m * SECOND + mn
        assert result == metadata(path)[-2:], result
        return result

    atime = 1600000000 * SECOND + 250000000
    mtime = 1600000100 * SECOND + 750000000
    assert change(ATIME | MTIME, atime=atime, mtime=mtime) == (atime, mtime)
    assert change(ATIME, atime=atime + SECOND) == (atime + SECOND, mtime)
    assert change(MTIME, mtime=mtime + SECOND) == (atime + SECOND, mtime + SECOND)
    start = time_ns() - SECOND
    a, m = change(ATIME | MTIME | ATIME_NOW | MTIME_NOW)
    end = time_ns() + SECOND
    assert start <= a <= end and start <= m <= end, (start, a, m, end)


def project_files(fs, root, ino):
    writable = fs.writable
    project_attr(fs("GETATTR", ROOT, bytes(16)), 0o700 if writable else 0o500)
    project_attr(fs("GETATTR", ino, bytes(16)), 0o600 if writable else 0o400)
    project_attr(fs("LOOKUP", ROOT, b".hidden\0"), 0o700 if writable else 0o500)
    git = node(fs("LOOKUP", ROOT, b".git\0"))
    assert fs.listing(git) == {b"HEAD"}
    project_attr(fs("LOOKUP", git, b"HEAD\0"), 0o400)
    deny_metadata(fs, ROOT, root)

    # Git writes a new object through its creation handle even with mode 0444.
    create = pack("=IIII", WRONLY | EXCLUSIVE, 0o100444, 0, 0) + b".tmp\0"
    if not writable:
        fs("CREATE", git, create, error=EROFS)
        return
    created = fs("CREATE", git, create)
    entry = created[:ENTRY_SIZE]
    obj = node(entry)
    project_attr(entry, 0o400)
    fh = fs.file_handle(created[ENTRY_SIZE:])
    fs.write(obj, fh, 0, b"object", WRONLY)
    fs.release(obj, fh, WRONLY)
    temp = root / ".git" / ".tmp"
    assert temp.stat().st_mode & 0o7777 == 0o600
    if sys.platform == "darwin":
        attribute = subprocess.run(["/usr/bin/xattr", "-p", "com.apple.quarantine", temp], capture_output=True)
        assert (attribute.returncode == 0) == fs.quarantine
        if fs.quarantine:
            assert attribute.stdout.strip().endswith(b";Guesthouse;")
    assert fs.listing(git) == {b"HEAD", b".tmp"}
    assert node(fs("LOOKUP", git, b".tmp\0")) == obj
    fs("RENAME", git, pack("=Q", git) + b".tmp\0object\0")
    assert (temp.parent / "object").read_bytes() == b"object"
    fs("UNLINK", git, b"object\0")
    exe = pack("=IIII", WRONLY | EXCLUSIVE, 0o100755, 0, 0) + b"tool\0"
    created = fs("CREATE", git, exe)
    project_attr(created[:ENTRY_SIZE], 0o700)
    tool = node(created[:ENTRY_SIZE])
    fs.release(tool, fs.file_handle(created[ENTRY_SIZE:]), WRONLY)
    assert (root / ".git/tool").stat().st_mode & 0o7777 == 0o600
    project_attr(fs("GETATTR", tool, bytes(16)), 0o700)
    fs("UNLINK", git, b"tool\0")

    path = root / "file"
    host_mode = path.stat().st_mode
    for mode in (0o755, 0o644):
        reply = fs("SETATTR", ino, setattr_in(MODE, mode=mode))
        project_attr(reply, mode & 0o700)
        assert path.stat().st_mode == host_mode
    before = metadata(path)
    for bit in (0o4000, 0o2000, 0o1000):
        fs("SETATTR", ino, setattr_in(MODE, mode=bit | 0o755), error=None)
        bad = pack("=IIII", RDWR | EXCLUSIVE, bit | 0o100644, 0, 0)
        fs("CREATE", git, bad + b".bad\0", error=None)
    fs("SETATTR", ino, setattr_in(UID, uid=1234), error=None)
    fs("SETATTR", ino, setattr_in(GID, gid=1234), error=None)
    fs("SETATTR", ino, setattr_in(MODE | MTIME, mode=0o700), error=None)
    fs("SETATTR", ino, setattr_in(MODE, mode=0o200), error=None)
    fs("SETATTR", ino, setattr_in(ATIME | MTIME_NOW), error=-22)
    fs("SETATTR", ino, setattr_in(MODE | FH, mode=0o700, fh=fh), error=-9)
    assert metadata(path) == before and fs.listing(git) == {b"HEAD"}
    project_times(fs, ino, path)
    fs("SETATTR", git, setattr_in(MODE, mode=0o600), error=None)
    host_mode = (root / ".git").stat().st_mode
    for mode in (0o555, 0o755):
        project_attr(fs("SETATTR", git, setattr_in(MODE, mode=mode)), mode & 0o700)
        assert (root / ".git").stat().st_mode == host_mode
    project_times(fs, git, root / ".git")


def node_reuse(fs, root):
    """FORGET drops lookup references. Open handles still pin a node."""
    name = b"x" * 255
    path = root / name.decode()
    path.write_bytes(b"pinned")
    assert name in fs.listing(ROOT)
    old = node(fs("LOOKUP", ROOT, name + b"\0"))
    assert node(fs("LOOKUP", ROOT, name + b"\0")) == old
    fh = fs.open(old, RDONLY)
    fs("FORGET", old, pack("=Q", 1))
    fs("GETATTR", old, bytes(16))
    other = node(fs("LOOKUP", ROOT, b"empty\0"))
    fs("BATCH_FORGET", 0, pack("=I4xQQQQ", 2, old, 1, other, 1))
    fs("GETATTR", other, bytes(16), error=-2)
    assert fs("READ", old, io(fh, 0, 8)) == b"pinned"
    fs.release(old, fh, RDONLY)
    fresh = node(fs("LOOKUP", ROOT, name + b"\0"))
    assert fresh not in (old, other)
    fs("GETATTR", old, bytes(16), error=-2)
    fs("BATCH_FORGET", 0, pack("=I4xQQ", 1, old, 1))
    fs("GETATTR", fresh, bytes(16))
    fs("FORGET", fresh, pack("=Q", 1))
    path.unlink()


def handle_reuse(fs, ino):
    """Recycling a slot must not revive an old file or directory handle."""
    files = [fs.open(ino, RDONLY) for _ in range(1024)]
    assert len(set(files)) == len(files)
    fs("OPEN", ino, bytes(8), error=-24)
    for slot in (1023, 0, 511):
        old = files[slot]
        fs.release(ino, old, RDONLY)
        files[slot] = fs.open(ino, RDONLY)
        fs("READ", ino, io(old, 0, 8), error=-9)
        fs("RELEASE", ino, pack("=Q16x", old), error=-9)
        assert fs("READ", ino, io(files[slot], 0, 8)) == b"original"
    for fh in files:
        fs.release(ino, fh, RDONLY)

    def opendir():
        return unpack("=Q8x", fs("OPENDIR", ROOT, bytes(8)))[0]

    old = opendir()
    fs("RELEASEDIR", ROOT, pack("=Q16x", old))
    current = opendir()
    fs("READDIR", ROOT, io(old, 0, 4096), error=-22)
    fs("RELEASEDIR", ROOT, pack("=Q16x", old), error=-9)
    assert fs("READDIR", ROOT, io(current, 0, 4096))
    fs("RELEASEDIR", ROOT, pack("=Q16x", current))


def mixed_reads(fs, root):
    """Keep four requests in flight. Replies may arrive in any order."""
    path = root / "mixed"
    path.write_bytes(b"old")
    first = fs("LOOKUP", ROOT, b"mixed\0")
    ino = node(first)
    fh = fs.open(ino, RDONLY)
    payload = Random(31).randbytes(MAX_PAGES * 4096)
    path.write_bytes(payload)
    refreshed = fs("LOOKUP", ROOT, b"mixed\0")
    assert node(refreshed) == ino
    # Entry and attr timeouts stay zero, even when reusing an existing node.
    assert unpack_from("=QQII", refreshed, 16) == (0, 0, 0, 0)
    assert unpack_from("=Q", refreshed, 48) == (len(payload),)

    pending = {}
    frames = bytearray()
    for offset, size in ((0, len(payload)), (13, 65536), (999, 65537), (len(payload) - 7, 16)):
        fs.unique += 1
        data = io(fh, offset, size)
        frames += REQUEST.pack(REQUEST.size + len(data), OP["READ"], fs.unique,
                               ino, 0, 0, os.getpid(), 0) + data
        pending[fs.unique] = payload[offset:offset + size]
    # Leave only part of a fifth header in the pipe. It must survive the
    # preceding batch and must not hold up any of its four replies.
    fs.unique += 1
    header = REQUEST.pack(REQUEST.size + 16, OP["GETATTR"], fs.unique,
                          ino, 0, 0, os.getpid(), 0)
    fs.process.stdin.write(frames + header[:11])
    fs.process.stdin.flush()
    while pending:
        size, status, token = REPLY.unpack(fs.process.stdout.read(REPLY.size))
        expected = pending.pop(token)
        assert status == 0 and size == REPLY.size + len(expected)
        assert fs.process.stdout.read(len(expected)) == expected

    fs.process.stdin.write(header[11:] + bytes(16))
    fs.process.stdin.flush()
    assert REPLY.unpack(fs.process.stdout.read(REPLY.size)) == (REPLY.size + 104, 0, fs.unique)
    assert unpack_from("=Q", fs.process.stdout.read(104), 24) == (len(payload),)
    assert fs("READ", ino, io(fh, 0, MAX_READ)) == payload
    fs("READ", ino, io(fh, 0, MAX_READ + 1), error=-22)

    replacement = root / "replacement"
    replacement.write_bytes(b"new")
    replacement.replace(path)
    assert node(fs("LOOKUP", ROOT, b"mixed\0")) != ino
    assert unpack_from("=Q", fs("GETATTR", ino, bytes(16)), 24) == (len(payload),)
    assert unpack_from("=Q", fs("GETATTR", ino, pack("=IIQ", 1, 0, fh)), 24) == (len(payload),)
    fs("GETATTR", ino, pack("=IIQ", 1, 0, fh + 1), error=-9)
    fs("OPEN", ino, pack("=II", RDONLY, 0), error=None)
    assert fs("READ", ino, io(fh, 0, 4096)) == payload[:4096]
    fs.release(ino, fh, RDONLY)
    fs("GETATTR", ino, bytes(16), error=-2)
    path.unlink()
    fs("LOOKUP", ROOT, b"mixed\0", error=-2)


def paged_listing(fs, root):
    """Reassemble one snapshot in small pages while the host renames a file."""
    folder = root / "empty"
    ino = node(fs("LOOKUP", ROOT, b"empty\0"))
    names = {f"{i:03d}-" + "x" * (i % 41) for i in range(130)}
    names.update({"a" * 255, "old"})
    for name in names:
        (folder / name).touch()
    fh, = unpack("=Q8x", fs("OPENDIR", ino, bytes(8)))
    (folder / "old").rename(folder / "new")
    whole = fs("READDIR", ino, io(fh, 0, 16384))
    seen = set()
    cookie = 0
    pages = bytearray()
    while True:
        page = fs("READDIR", ino, io(fh, cookie, 320))
        if not page:
            break
        assert len(page) <= 320
        pages.extend(page)
        pos = 0
        while pos < len(page):
            _, next_cookie, length, kind = DIRENT.unpack_from(page, pos)
            pos += DIRENT.size
            name = page[pos:pos + length]
            assert next_cookie == cookie + 1 and len(name) == length and name not in seen
            assert kind == (4 if name in (b".", b"..") else 8)
            end = pos + ((length + 7) & ~7)
            assert not any(page[pos + length:end])
            seen.add(name)
            cookie, pos = next_cookie, end
        assert pos == len(page)
    assert pages == whole
    assert seen - {b".", b".."} == {name.encode() for name in names}
    fs("RELEASEDIR", ino, pack("=Q16x", fh))
    current = (names - {"old"}) | {"new"}
    assert fs.listing(ino, size=16384) == {name.encode() for name in current}
    for name in current:
        (folder / name).unlink()
    assert not fs.listing(ino)


def exercise(fs, root):
    node_reuse(fs, root)
    mixed_reads(fs, root)
    visible = {b"empty", b".hidden", b".git"} if fs.project else {b"empty"}
    assert fs.listing(ROOT) == visible
    # A host file appearing after INIT must be visible to a new directory stream.
    (root / "file").write_bytes(b"original")
    (root / "file").chmod(0o644)
    assert fs.listing(ROOT) == visible | {b"file"}
    ino = node(fs("LOOKUP", ROOT, b"file\0"))
    if fs.project and fs.writable and fs.noflush:
        paged_listing(fs, root)
        handle_reuse(fs, ino)
    reader = fs.open(ino, RDONLY)
    assert fs("READ", ino, io(reader, 0, 32)) == b"original"
    denied = [
        b".\0", b"..\0", b"symbolic\0", b"internal\0", b"hard\0", b"../outside\0",
        "\u200c.\0".encode(), "\u200c..\0".encode(), ".\u200c.\0".encode(),
        "\ufeff..\0".encode(), "\u200c\0".encode(),
    ]
    if not fs.project:
        denied.extend((
            b".hidden\0", b".git\0",
            "\u200c.hidden\0".encode(), "\u200d.hidden\0".encode(),
            "\ufeff.hidden\0".encode(), "\u00ad.hidden\0".encode(),
            "\u202e.hidden\0".encode(), "\u206a.hidden\0".encode(),
            "\u200c.env\0".encode(),
        ))
    for name in denied:
        fs("LOOKUP", ROOT, name, error=None)
        if fs.writable:
            fs("UNLINK", ROOT, name, error=None)
            fs("RENAME", ROOT, pack("=Q", ROOT) + b"file\0" + name, error=None)
            fs("RENAME", ROOT, pack("=Q", ROOT) + name + b"stolen\0", error=None)
    if fs.project:
        project_files(fs, root, ino)
    if not fs.project or not fs.writable:
        deny_metadata(fs, ino, root / "file")
    moved_entries(fs, root)
    if fs.writable:
        if not fs.project:
            for hidden_new in (b".new\0", "\u200c.env\0".encode(), "\u00ad.env\0".encode(), "\ufeff.env\0".encode()):
                fs("CREATE", ROOT, CREATE + hidden_new, error=None)
        for name in (b".\0", b"..\0", b"../new\0", b"empty/new\0", b"a\0b\0", b"no-null",
                     "\u200c.\0".encode(), "\u200c..\0".encode()):
            fs("CREATE", ROOT, CREATE + name, error=None)
        fs("LINK", ROOT, pack("=Q", ino) + b"alias\0", error=None)
        fs("SYMLINK", ROOT, b"alias\0file\0", error=None)
        read_write(fs, root, ino, reader, visible)
    else:
        read_only(fs, ino, reader)
    fs.release(ino, reader, RDONLY)
    fs("DESTROY", 0)


def check(helper, option, minor=35):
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
        with subprocess.Popen(service(helper, option, root), cwd="/", env={},
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            try:
                fs = Fuse(proc, option, minor)
                exercise(fs, root)
                proc.stdin.close()
                assert proc.wait(timeout=5) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
        assert outside.read_bytes() == b"private" and outside.samefile(root / "hard")
        assert (root / "symbolic").is_symlink() and (root / "internal").is_symlink()
        assert (root / ".hidden").read_bytes() == b"hidden"
        assert list(head.parent.iterdir()) == [head]
        assert head.read_bytes() == b"ref: refs/heads/main\n"
        remaining = {"empty", ".hidden", ".git", "symbolic", "internal", "hard"}
        if not fs.writable:
            assert (root / "file").read_bytes() == b"original"
            remaining.add("file")
        assert {p.name for p in root.iterdir()} == remaining
        print(f"{option} with client 7.{minor} passed ({fs.unique} requests)")


def cache_lifetime(helper):
    option = "--sandbox-project-rw"
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        (root / "file").touch()
        (root / "dir").mkdir()
        for value, expected in [(None, (0, 0)), ("0", (0, 0)), ("1000", (1, 0)),
                                ("1234", (1, 234000000)), ("5000", (5, 0))]:
            args = service(helper, option, root) + ([] if value is None else [value])
            with subprocess.Popen(args, cwd="/", env={}, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE) as proc:
                fs = Fuse(proc, option)
                for name in (b"file\0", b"dir\0"):
                    entry = fs("LOOKUP", ROOT, name)
                    sec, nsec = expected
                    assert unpack_from("=QQII", entry, 16) == (sec, sec, nsec, nsec)
                    ino = node(entry)
                    assert unpack_from("=QI", fs("GETATTR", ino, bytes(16))) == expected
                assert unpack_from("=QI", fs("GETATTR", ROOT, bytes(16))) == expected
                fs("LOOKUP", ROOT, b"missing\0", error=-2)
                (root / "missing").touch()
                assert node(fs("LOOKUP", ROOT, b"missing\0"))
                (root / "missing").unlink()
                proc.stdin.close()
                assert proc.wait(timeout=3) == 0
        for invalid in ("", "5001", "-1", "1.5", "1ms", " 1", "99999999999999999999"):
            result = subprocess.run(service(helper, option, root) + [invalid], cwd="/", env={},
                                    input=b"", stdout=subprocess.PIPE, timeout=3)
            assert result.returncode == 1 and not result.stdout
    print("Default, explicit zero, 1000 ms, fractional seconds, upper bound and uncached misses passed")


def disconnect(helper):
    """A broken pipe in the middle of WRITE must leave earlier data intact."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        path = root / ".draft"
        path.write_bytes(b"before")
        for option in ("--sandbox-project-rw", "--sandbox-project"):
            with subprocess.Popen(service(helper, option, root), cwd="/", env={},
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
                try:
                    fs = Fuse(proc, option)
                    ino = node(fs("LOOKUP", ROOT, b".draft\0"))
                    fh = fs.open(ino, RDWR if fs.writable else RDONLY)
                    if fs.writable:
                        fs.write(ino, fh, 0, b"saved!")
                        fs("FSYNC", ino, pack("=Q8x", fh))
                        data = io(fh, 0, 6, RDWR) + b"broken"
                        frame = REQUEST.pack(REQUEST.size + len(data), OP["WRITE"],
                                             fs.unique + 1, ino, 0, 0, os.getpid(), 0)
                        proc.stdin.write(frame + data[:-1])
                    else:
                        assert fs("READ", ino, io(fh, 0, 32)) == b"saved!"
                        fs("WRITE", ino, io(fh, 0, 1) + b"x", error=EROFS)
                        fs.release(ino, fh, RDONLY)
                    proc.stdin.close()
                    assert proc.wait(timeout=3) == (1 if fs.writable else 0)
                    assert not proc.stdout.read()
                finally:
                    if proc.poll() is None:
                        proc.kill()
            assert path.read_bytes() == b"saved!"
        print("Interrupted write, read-only restart and data check passed")


# Fixed argument sizes of FUSE 7.31 requests, by opcode.
FIXED = {3: 16, 4: 88, 14: 8, 15: 40, 16: 40, 18: 24, 20: 16, 25: 24, 27: 8, 28: 40, 29: 24,
         30: 16, 2: 8, 42: 8, 35: 16, 9: 8, 12: 8, 45: 16}
NAMES = (b"", b"\0", b"x", b"x\0y\0", b"a/b\0", b".\0", b"..\0", b"../outside\0", b"/\0",
         b"n" * 255 + b"\0", b"n" * 256 + b"\0", b"n" * 300, b"symbolic\0", b"hard\0", b"\xff\xfe\0")
HUGE = (0, 1, 2**31, 2**32 - 1, 2**63 - 1, 2**63, 2**64 - 1)


def malformed_frames(fs, root, ino, folder):
    """What a guest kernel never sends. Every frame gets one bounded reply and changes nothing
    outside the folder. A sanitizer build ends the service on the first bad access."""
    sent = fs.unique
    fh = fs.open(ino, RDWR if fs.writable else RDONLY)
    dh, = unpack("=Q8x", fs("OPENDIR", ROOT, bytes(8)))
    stale = (0, 2, ino + 2048, ino + 32768, ino ^ 1, 2**64 - 1)
    for opcode, need in FIXED.items():
        for cut in {0, 1, need // 2, need - 1}:
            for target in (ROOT, ino, folder):
                status, _ = fs.raw(opcode, target, bytes(cut))
                assert status < 0 or opcode in (2, 42), (opcode, cut, status)
        for target in stale:
            assert fs.raw(opcode, target, bytes(need))[0] < 0 or opcode == 42
    # Names with no end, two ends, separators and more than 255 bytes, wherever a name is read.
    prefixes = {1: b"", 10: b"", 11: b"", 9: MKDIR, 35: CREATE, 12: pack("=Q", ROOT),
                45: pack("=QII", ROOT, 0, 0), 6: b"", 13: pack("=Q", ino), 8: bytes(16)}
    for opcode, prefix in prefixes.items():
        for name in NAMES:
            for body in (prefix + name, prefix + b"file\0" + name, prefix + name + b"file\0"):
                fs.raw(opcode, ROOT, body)
                fs.raw(opcode, ino, body)
    for count in HUGE:
        fs.raw(42, 0, pack("=II", count & 0xffffffff, 0) + bytes(16))
        fs.raw(2, ino ^ 1, pack("=Q", count))
        for handle in (fh, dh, fh + 1024, 0, count):
            for size in (0, 1, 4096, MAX_READ, MAX_READ + 1, 2**32 - 1):
                for opcode in (15, 28):
                    for target in (ino, ROOT):
                        status, body = fs.raw(opcode, target, io(handle, count, size))
                        assert len(body) <= size
            # A write whose length field disagrees with the bytes that follow, or leaves the file.
            fs.raw(16, ino, io(handle, count, 2**32 - 1, RDWR) + b"x")
            fs.raw(16, ino, io(handle, count, 0, RDWR) + b"x")
            status, _ = fs.raw(16, ino, io(handle, count, 1, RDWR) + b"x")
            assert status < 0 or (fs.writable and handle == fh and count < 2**31)
            for valid in (SIZE, SIZE | FH, MODE, UID | GID, ATIME | MTIME, 2**32 - 1):
                fs.raw(4, ino, setattr_in(valid, fh=handle, size=count, mode=0o7777 | 0o100000,
                                          atime=count % 2**62, mtime=(count % 2**62) * 3 + 2 * SECOND))
            for opcode in (18, 29, 20, 30, 25, 3):
                fs.raw(opcode, ROOT, pack("=QQQ", count, count, count))
                fs.raw(opcode, ino, pack("=QQQ", handle ^ count, 0, 0))
    for opcode in (0, 5, 7, 8, 19, 21, 22, 23, 24, 31, 32, 33, 34, 36, 37, 39, 40, 43, 44, 46,
                   47, 48, 52, 4096, 2**32 - 1):
        for target in (ROOT, ino, 0, 2**64 - 1):
            assert fs.raw(opcode, target, bytes(64))[0] < 0, (opcode, target)
    # The same shapes with bytes drawn from one seed, so a failure can be run again.
    random = Random(1215)
    live = [ROOT, ino, folder, 0, ino + 2048, ino + 32768]
    for _ in range(1500):
        opcode = random.choice((random.randrange(53), random.choice(list(FIXED) + [1, 10, 11])))
        if opcode in (26, 38):  # INIT and DESTROY forget every node. They end this run below.
            continue
        body = bytearray(random.randbytes(random.choice((0, 8, 16, 24, 40, 41, 88, 96, 300))))
        if body and random.random() < 0.5:
            pack_into = min(len(body), 8)
            body[:pack_into] = pack("=Q", random.choice((fh, dh, ROOT, ino)))[:pack_into]
        if len(body) > 20 and opcode in (15, 28):
            body[16:20] = pack("=I", random.choice((0, 512, 2**20, MAX_READ)))
        status, reply = fs.raw(opcode, random.choice(live), bytes(body))
        if not status and len(body) >= 8 and (opcode == 1 or opcode == 9 and reply):
            live.append(unpack_from("=Q", reply)[0])
    assert fs.raw(26, 0, bytes(15))[0] < 0 and fs.raw(26, 0, pack("=IIII", 8, 0, 0, 0))[0] < 0
    assert fs.raw(26, 0, pack("=IIII", 7, 30, 0, 0))[0] < 0
    fs.raw(38, 0)
    assert fs.raw(3, ROOT, bytes(16))[0] == 0, "the root must outlive DESTROY"
    assert fs.raw(3, ino, bytes(16))[0] < 0, "DESTROY must forget every node"
    return fs.unique - sent


def malformed(helper):
    total = 0
    for option in ("--sandbox", "--sandbox-rw", "--sandbox-project", "--sandbox-project-rw"):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve() / "Shared Files"
            (root / "folder").mkdir(parents=True)
            (root / "folder" / "inner").write_bytes(b"inner")
            (root / "file").write_bytes(b"original")
            outside = root.parent / "outside"
            outside.write_bytes(b"private")
            (root / "symbolic").symlink_to(outside)
            os.link(outside, root / "hard")
            with subprocess.Popen(service(helper, option, root), cwd="/", env={},
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
                try:
                    fs = Fuse(proc, option)
                    ino = node(fs("LOOKUP", ROOT, b"file\0"))
                    folder = node(fs("LOOKUP", ROOT, b"folder\0"))
                    total += malformed_frames(fs, root, ino, folder)
                    proc.stdin.close()
                    assert proc.wait(timeout=5) == 0
                finally:
                    if proc.poll() is None:
                        proc.kill()
            assert outside.read_bytes() == b"private" and outside.samefile(root / "hard")
            assert (root / "symbolic").is_symlink() and outside.stat().st_mode & 0o7777 == 0o644
            assert {p.name for p in root.parent.iterdir()} == {"Shared Files", "outside"}
            if not fs.writable:
                assert (root / "file").read_bytes() == b"original"
                assert {p.name for p in root.iterdir()} == {"file", "folder", "symbolic", "hard"}
    # A frame shorter than its own header, or longer than any request, ends the service with
    # no reply: nothing after it can be told from data.
    for length in (0, 1, REQUEST.size - 1, REQUEST.size + 40 + MAX_WRITE + 1, 2**32 - 1):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            with subprocess.Popen(service(helper, "--sandbox-rw", root), cwd="/", env={},
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
                try:
                    fs = Fuse(proc, "--sandbox-rw")
                    proc.stdin.write(REQUEST.pack(length, OP["GETATTR"], 99, ROOT, 0, 0, 0, 0) + bytes(64))
                    proc.stdin.close()
                    assert proc.wait(timeout=5) == 1 and not proc.stdout.read(), length
                finally:
                    if proc.poll() is None:
                        proc.kill()
    print(f"Malformed frames passed ({total} requests, five bad lengths)")


def timeout(signum, frame):
    raise TimeoutError("guesthouse-fsd did not finish in time")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not __debug__:
        sys.exit(__doc__)
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(60)
    helper = Path(sys.argv[1]).resolve(strict=True)
    for option in ("--sandbox", "--sandbox-rw", "--sandbox-project", "--sandbox-project-rw"):
        check(helper, option)
    check(helper, "--sandbox-project-rw", 31)
    if sys.platform == "darwin":
        check(helper, "--sandbox-quarantine-rw")
        check(helper, "--sandbox-project-quarantine-rw")
    cache_lifetime(helper)
    disconnect(helper)
    malformed(helper)
