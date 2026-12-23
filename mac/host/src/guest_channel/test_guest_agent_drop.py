#!/usr/bin/env python3
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Run with python3 -m unittest discover -s mac/host/src/guest_channel -p 'test_*.py'."""
import base64
import hashlib
import json
import os
from pathlib import Path
import runpy
import struct
import tempfile
import threading
import unittest
from unittest.mock import patch

HELPER = runpy.run_path(str(Path(__file__).with_name("guesthouse-guest-agent.py")))
serve = HELPER["serve"]
Drops = HELPER["Drops"]


class Port:
    def __init__(self, chunks):
        self.chunks = iter(chunks)
        self.replies = []

    def read(self, _size):
        return next(self.chunks, b"")

    def write(self, data):
        self.replies.append(json.loads(data))


def request(op, **fields):
    return json.dumps({"op": op, "id": "test-drop", **fields}).encode() + b"\n"


class DropTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.desktop = Path(tmp.name)
        env = patch.dict(serve.__globals__, {
            "PORT": str(self.desktop / "absent-port"),
            "desktop_dir": lambda: (self.desktop, os.getuid(), os.getgid()),
        })
        env.start()
        self.addCleanup(env.stop)
        self.drops = Drops()
        self.addCleanup(self.drops.close)

    def exchange(self, *chunks):
        port = Port(chunks)
        serve(port, self.drops)
        return port.replies

    def test_only_the_flush_reply_carries_its_sync_id(self):
        with patch.object(os, "sync") as sync:
            replies = self.exchange(request("sync", sync_id=42) + request("hello"))
        sync.assert_called_once_with()
        self.assertEqual(replies[0], {"ok": True, "sync_id": 42})
        self.assertNotIn("sync_id", replies[1])

    def test_fragmented_stream_keeps_existing_files_and_dangling_symlinks(self):
        original = self.desktop / "notes.txt"
        original.write_bytes(b"existing file")
        symlink = self.desktop / "notes (2).txt"
        symlink.symlink_to("missing")
        payload = bytes(range(256)) * 769
        checksum = hashlib.sha256(payload).hexdigest()
        chunk = request("drop_chunk", data=base64.b64encode(payload).decode())
        replies = self.exchange(
            request("hello") + request("drop_begin", name="notes.txt", bytes=len(payload)),
            *(chunk[i:i + 4096] for i in range(0, len(chunk), 4096)),
            request("drop_end", sha256=checksum),
        )
        self.assertEqual(replies[0]["drop_stream"], 1)
        self.assertTrue(all(reply["ok"] for reply in replies))
        self.assertEqual(replies[-1]["name"], "notes (3).txt")
        self.assertEqual((self.desktop / "notes (3).txt").read_bytes(), payload)
        self.assertEqual(original.read_bytes(), b"existing file")
        self.assertEqual(os.readlink(symlink), "missing")
        self.assertEqual(len(list(self.desktop.iterdir())), 3)

    def test_legacy_requests_can_disconnect_between_chunks(self):
        for line in (request("drop_begin", name="old"),
                     request("drop_chunk", data="YWJj"),
                     request("drop_end")):
            self.assertTrue(self.exchange(line)[0]["ok"])
        self.assertEqual((self.desktop / "old").read_bytes(), b"abc")
        self.assertEqual(len(list(self.desktop.iterdir())), 1)

    def test_disconnect_in_the_middle_leaves_no_partial_file(self):
        replies = self.exchange(
            request("drop_begin", name="interrupted", bytes=12),
            request("drop_chunk", data="YWJj"),
            b'{"op":"drop_chunk","data":"',
        )
        self.assertEqual(replies, [{"ok": True}, {"ok": True}])
        self.assertEqual(list(self.desktop.iterdir()), [])
        self.assertFalse(self.drops.active)

    def test_next_client_cleans_a_stream_whose_eof_was_not_observed(self):
        replies = self.exchange(
            request("drop_begin", name="interrupted", bytes=12),
            request("drop_chunk", data="YWJj"),
            request("hello"),
            request("drop_end", sha256=hashlib.sha256(b"abc").hexdigest()),
        )
        self.assertEqual(replies[2]["drop_stream"], 1)
        self.assertEqual(replies[-1]["error"], "Unknown transfer.")
        self.assertEqual(list(self.desktop.iterdir()), [])

    def test_mismatched_sha256_or_size_is_discarded(self):
        for size, checksum in ((3, "bad checksum"), (4, hashlib.sha256(b"abc").hexdigest())):
            replies = self.exchange(
                request("drop_begin", name="rejected", bytes=size),
                request("drop_chunk", data="YWJj"),
                request("drop_end", sha256=checksum),
            )
            self.assertIn("SHA-256", replies[-1]["error"])
            self.assertFalse(self.drops.active)
            self.assertEqual(list(self.desktop.iterdir()), [])

    def test_invalid_length_name_or_chunk_is_refused(self):
        for reply in self.exchange(
            request("drop_begin", name="file", bytes=-1),
            request("drop_begin", name="file", bytes=256 * 1024 * 1024 + 1),
            request("drop_begin", name="../file", bytes=0),
        ):
            self.assertFalse(reply["ok"])
        replies = self.exchange(
            request("drop_begin", name="file", bytes=2),
            request("drop_chunk", data="YWJj"),
        )
        self.assertFalse(replies[-1]["ok"])
        self.assertEqual(list(self.desktop.iterdir()), [])

    def test_binary_stream_fragmented_and_coalesced_exact_sha256(self):
        payload = bytes((i * 37 + 11) % 256 for i in range(600_000))
        checksum = hashlib.sha256(payload).hexdigest()
        stream = bytearray()
        stream += request("hello")
        stream += request("drop_begin", name="photo.bin", bytes=len(payload), drop_bin=1)
        for off in range(0, len(payload), 131_072):
            part = payload[off:off + 131_072]
            stream += struct.pack("<I", len(part)) + part
        stream += struct.pack("<I", 0)
        stream += request("drop_end", sha256=checksum)
        # Fragment awkwardly across 4-byte headers, payloads, and JSON boundaries.
        pieces = [bytes(stream[i:i + 4099]) for i in range(0, len(stream), 4099)]
        replies = self.exchange(*pieces)
        self.assertEqual(replies[0]["drop_bin"], 1)
        self.assertEqual(replies[0]["drop_stream"], 1)
        self.assertTrue(all(r["ok"] for r in replies))
        self.assertEqual(replies[-1]["name"], "photo.bin")
        self.assertEqual((self.desktop / "photo.bin").read_bytes(), payload)

    def test_binary_stream_zero_byte_file_and_cancel_and_reconnect_recovery(self):
        empty_sha = hashlib.sha256(b"").hexdigest()
        replies = self.exchange(
            request("drop_begin", name="zero.bin", bytes=0, drop_bin=1)
            + struct.pack("<I", 0)
            + request("drop_end", sha256=empty_sha),
        )
        self.assertTrue(all(r["ok"] for r in replies))
        self.assertEqual((self.desktop / "zero.bin").read_bytes(), b"")

        # Cancelled mid-file via 0-length sentinel leaves no partial file.
        replies = self.exchange(
            request("drop_begin", name="cancelled.bin", bytes=100, drop_bin=1)
            + struct.pack("<I", 4) + b"abcd"
            + struct.pack("<I", 0)
            + request("hello"),
        )
        self.assertEqual(replies[0], {"ok": True})
        self.assertEqual(replies[1]["drop_bin"], 1)
        self.assertFalse(self.drops.active)
        self.assertEqual([p.name for p in self.desktop.iterdir()], ["zero.bin"])

        # Abrupt reconnect with immediate JSON hello at chunk boundary recovers cleanly.
        replies = self.exchange(
            request("drop_begin", name="abrupt.bin", bytes=100, drop_bin=1)
            + struct.pack("<I", 4) + b"abcd"
            + request("hello"),
        )
        self.assertEqual(replies[0], {"ok": True})
        self.assertEqual(replies[1]["drop_bin"], 1)
        self.assertFalse(self.drops.active)

    def test_binary_stream_byte_limit_overflow_fails_cleanly_on_drop_end(self):
        replies = self.exchange(
            request("drop_begin", name="over.bin", bytes=4, drop_bin=1)
            + struct.pack("<I", 6) + b"abcdef"
            + struct.pack("<I", 0)
            + request("drop_end", sha256=hashlib.sha256(b"abcdef").hexdigest()),
        )
        self.assertTrue(replies[0]["ok"])
        self.assertFalse(replies[1]["ok"])
        self.assertIn("byte limit", replies[1]["error"])
        self.assertFalse(self.drops.active)
        self.assertEqual(list(self.desktop.iterdir()), [])

    def test_drop_shm_advertised_only_when_device_exists_and_streams_large_file(self):
        # Absent device -> hello does not advertise drop_shm.
        absent = str(self.desktop / "no-such-kosm-drop")
        with patch.dict(os.environ, {"GUESTHOUSE_DROP_SHM_DEV": absent}):
            replies = self.exchange(request("hello"))
            self.assertEqual(replies[0]["version"], HELPER["HELPER_VERSION"])
            self.assertEqual(replies[0]["drop_bin"], 1)
            self.assertEqual(replies[0]["drop_stream"], 1)
            self.assertNotIn("drop_shm", replies[0])

        # Present readable stand-in file -> advertises drop_shm=1 and streams >2 MiB in 1 MiB chunks.
        payload = bytes((i * 53 + 7) % 256 for i in range(2 * 1024 * 1024 + 345_678))
        checksum = hashlib.sha256(payload).hexdigest()
        with tempfile.TemporaryDirectory() as dev_dir:
            shm_file = Path(dev_dir) / "kosm-drop"
            shm_file.write_bytes(payload)
            with patch.dict(os.environ, {"GUESTHOUSE_DROP_SHM_DEV": str(shm_file)}):
                replies = self.exchange(
                    request("hello"),
                    request("drop_begin", name="movie.bin", bytes=len(payload), drop_shm=1),
                    request("drop_end", sha256=checksum),
                )
        self.assertEqual(replies[0]["version"], HELPER["HELPER_VERSION"])
        self.assertEqual(replies[0]["drop_shm"], 1)
        self.assertEqual(replies[0]["drop_bin"], 1)
        self.assertEqual(replies[0]["drop_stream"], 1)
        self.assertEqual(replies[1], {"ok": True, "ready": True})
        self.assertTrue(replies[2]["ok"])
        self.assertEqual(replies[2]["name"], "movie.bin")
        self.assertEqual((self.desktop / "movie.bin").read_bytes(), payload)

    def test_drop_shm_fifo_pipe_and_zero_byte_and_truncated_stream(self):
        payload = bytes((i * 19 + 3) % 256 for i in range(1024 * 1024 + 4097))
        checksum = hashlib.sha256(payload).hexdigest()
        with tempfile.TemporaryDirectory() as dev_dir:
            fifo = Path(dev_dir) / "drop.fifo"
            os.mkfifo(fifo)

            def writer():
                with open(fifo, "wb") as f:
                    for off in range(0, len(payload), 65536):
                        f.write(payload[off:off + 65536])
                        f.flush()

            t = threading.Thread(target=writer)
            t.start()
            with patch.dict(os.environ, {"GUESTHOUSE_DROP_SHM_DEV": str(fifo)}):
                replies = self.exchange(
                    request("drop_begin", name="streamed.bin", bytes=len(payload), drop_shm=1),
                    request("drop_end", sha256=checksum),
                )
            t.join(timeout=5)
            self.assertFalse(t.is_alive())
            self.assertEqual(replies[0], {"ok": True, "ready": True})
            self.assertTrue(replies[1]["ok"])
            self.assertEqual((self.desktop / "streamed.bin").read_bytes(), payload)

            # Zero-byte file over drop_shm succeeds without reading from device.
            empty_dev = Path(dev_dir) / "empty-dev"
            empty_dev.write_bytes(b"")
            with patch.dict(os.environ, {"GUESTHOUSE_DROP_SHM_DEV": str(empty_dev)}):
                replies = self.exchange(
                    request("drop_begin", name="empty.bin", bytes=0, drop_shm=1),
                    request("drop_end", sha256=hashlib.sha256(b"").hexdigest()),
                )
            self.assertEqual(replies[0], {"ok": True, "ready": True})
            self.assertTrue(replies[1]["ok"])
            self.assertEqual((self.desktop / "empty.bin").read_bytes(), b"")

            # Truncated stream reports error on drop_end and leaves no partial file.
            short_dev = Path(dev_dir) / "short-dev"
            short_dev.write_bytes(b"abc")
            with patch.dict(os.environ, {"GUESTHOUSE_DROP_SHM_DEV": str(short_dev)}):
                replies = self.exchange(
                    request("drop_begin", name="trunc.bin", bytes=10, drop_shm=1),
                    request("drop_end", sha256=hashlib.sha256(b"0123456789").hexdigest()),
                )
            self.assertEqual(replies[0], {"ok": True, "ready": True})
            self.assertFalse(replies[1]["ok"])
            self.assertIn("ended unexpectedly", replies[1]["error"])
            self.assertFalse((self.desktop / "trunc.bin").exists())
            self.assertFalse(self.drops.active)


if __name__ == "__main__":
    unittest.main()
