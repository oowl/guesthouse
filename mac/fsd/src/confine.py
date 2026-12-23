# SPDX-License-Identifier: GPL-2.0-or-later
"""Runs guesthouse-fsd for a test inside Landlock, as guesthouse-kosm-helper does on Linux:
python3 -IB confine.py /path/to/guesthouse-fsd [--shm] MODE SHARE [CACHE_MS]"""

import ctypes
import os
import struct
import sys

CREATE_RULESET, ADD_RULE, RESTRICT_SELF = 444, 445, 446
PR_SET_NO_NEW_PRIVS = 38
EXECUTE, WRITE_FILE, READ_FILE, READ_DIR = (1 << i for i in range(4))
EVERY_FILE_RIGHT = (1 << 15) - 1  # Landlock ABI 3: all of ABI 1's, and REFER and TRUNCATE
READ = EXECUTE | READ_FILE | READ_DIR
FILE_RIGHTS = EXECUTE | WRITE_FILE | READ_FILE | (1 << 14)

libc = ctypes.CDLL(None, use_errno=True)


def call(*args):
    result = libc.syscall(*(ctypes.c_long(a) if isinstance(a, int) else a for a in args))
    if result < 0:
        raise OSError(ctypes.get_errno(), f"syscall {args[0]}")
    return result


def allow(ruleset, path, access):
    if not os.path.exists(path):
        return
    fd = os.open(path, os.O_PATH | os.O_CLOEXEC)
    if not os.path.isdir(path):
        access &= FILE_RIGHTS
    call(ADD_RULE, ruleset, 1, ctypes.create_string_buffer(struct.pack("=Qi", access, fd)), 0)
    os.close(fd)


def main():
    helper, *args = sys.argv[1:]
    mode, share = args[1:3] if args[0] == "--shm" else args[:2]
    attr = struct.pack("=Q", EVERY_FILE_RIGHT)
    ruleset = call(CREATE_RULESET, ctypes.create_string_buffer(attr), len(attr), 0)
    allow(ruleset, share, EVERY_FILE_RIGHT & ~EXECUTE if mode.endswith("-rw") else READ_FILE | READ_DIR)
    for path in (helper, "/usr", "/lib", "/lib64", "/etc/ld.so.cache"):
        allow(ruleset, path, READ)
    allow(ruleset, "/dev/null", READ_FILE | WRITE_FILE)
    assert libc.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
    call(RESTRICT_SELF, ruleset, 0)
    os.close(ruleset)
    os.execve(helper, [helper, *args], {})


main()
