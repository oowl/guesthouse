#!/usr/bin/env python3
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Run with python3 -m unittest discover -s mac/host/src/guest_channel -p 'test_*.py'.

Unit tests for `trim_caches` (`warn`, `critical`, cooldowns, `force`, mock `/proc/sys/vm/*` and
mock `/proc/meminfo`)."""
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

HELPER_FILE = Path(__file__).with_name("guesthouse-guest-agent.py")
HELPER = runpy.run_path(str(HELPER_FILE))
G = HELPER["trim_caches"].__globals__


def format_meminfo(total_kib, free_kib, avail_kib, cached_kib):
    return (
        f"MemTotal:       {total_kib} kB\n"
        f"MemFree:        {free_kib} kB\n"
        f"MemAvailable:   {avail_kib} kB\n"
        f"Buffers:          32768 kB\n"
        f"Cached:         {cached_kib} kB\n"
    )


class TrimCachesTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.meminfo = self.dir / "meminfo"
        self.drop_caches = self.dir / "drop_caches"
        self.compact_memory = self.dir / "compact_memory"
        self.drop_caches.write_text("")
        self.compact_memory.write_text("")
        self.meminfo.write_text(format_meminfo(8388608, 1048576, 4194304, 2621440))
        self.clock = 100.0
        self.writes = []

        def fake_write(path, value):
            self.writes.append((path, value))
            with open(path, "w", encoding="ascii") as f:
                f.write(value)
            if path == str(self.drop_caches):
                if value.strip() == "1":
                    self.meminfo.write_text(format_meminfo(8388608, 2621440, 4456448, 1048576))
                elif value.strip() == "3":
                    self.meminfo.write_text(format_meminfo(8388608, 3670016, 4718592, 524288))

        env = patch.dict(G, {
            "PROC_MEMINFO": str(self.meminfo),
            "PROC_DROP_CACHES": str(self.drop_caches),
            "PROC_COMPACT_MEMORY": str(self.compact_memory),
            "write_sysctl": fake_write,
            "trim_last_any": None,
            "trim_last_critical": None,
        })
        env.start()
        self.addCleanup(env.stop)

        mono = patch.object(G["time"], "monotonic", side_effect=lambda: self.clock)
        mono.start()
        self.addCleanup(mono.stop)

    def ask(self, **fields):
        return HELPER["handle"]({"op": "trim_caches", **fields}, HELPER["Drops"]())

    def test_hello_reports_the_helper_version(self):
        reply = HELPER["handle"]({"op": "hello"}, HELPER["Drops"]())
        self.assertTrue(reply["ok"])
        self.assertEqual(reply["guest"], "linux")
        self.assertEqual(reply["version"], HELPER["HELPER_VERSION"])

    def test_warn_drops_clean_pagecache_without_compaction(self):
        reply = self.ask(level="warn")
        self.assertEqual(reply, {
            "ok": True,
            "level": "warn",
            "throttled": False,
            "compacted": False,
            "freed_kib": 1572864,
            "mem_available_kib": 4456448,
            "cached_kib": 1048576,
        })
        self.assertEqual(self.writes, [(str(self.drop_caches), "1\n")])
        self.assertEqual(self.drop_caches.read_text(), "1\n")
        self.assertEqual(self.compact_memory.read_text(), "")

        # Even if compact=True is supplied with warn, warn never runs compact_memory.
        reply_compact = self.ask(level="warn", force=True, compact=True)
        self.assertTrue(reply_compact["ok"])
        self.assertFalse(reply_compact["compacted"])
        self.assertEqual(self.writes, [
            (str(self.drop_caches), "1\n"),
            (str(self.drop_caches), "1\n"),
        ])
        self.assertEqual(self.compact_memory.read_text(), "")

    def test_critical_defaults_to_drop_caches_3_without_compaction(self):
        reply = self.ask(level="critical")
        self.assertEqual(reply, {
            "ok": True,
            "level": "critical",
            "throttled": False,
            "compacted": False,
            "freed_kib": 2621440,
            "mem_available_kib": 4718592,
            "cached_kib": 524288,
        })
        self.assertEqual(self.writes, [(str(self.drop_caches), "3\n")])
        self.assertEqual(self.drop_caches.read_text(), "3\n")
        self.assertEqual(self.compact_memory.read_text(), "")

    def test_critical_compacts_only_when_explicitly_requested(self):
        reply = self.ask(level="critical", compact=True)
        self.assertEqual(reply, {
            "ok": True,
            "level": "critical",
            "throttled": False,
            "compacted": True,
            "freed_kib": 2621440,
            "mem_available_kib": 4718592,
            "cached_kib": 524288,
        })
        self.assertEqual(self.writes, [
            (str(self.drop_caches), "3\n"),
            (str(self.compact_memory), "1\n"),
        ])
        self.assertEqual(self.drop_caches.read_text(), "3\n")
        self.assertEqual(self.compact_memory.read_text(), "1\n")

    def test_critical_compact_tolerates_missing_compact_memory(self):
        missing = str(self.dir / "no-such-dir" / "compact_memory")
        with patch.dict(G, {"PROC_COMPACT_MEMORY": missing}):
            reply = self.ask(level="critical", compact=True)
        self.assertTrue(reply["ok"])
        self.assertFalse(reply["compacted"])
        self.assertEqual(reply["freed_kib"], 2621440)

    def test_cooldown_throttles_sustained_repeats_and_allows_escalation_and_force(self):
        first = self.ask(level="warn")
        self.assertFalse(first["throttled"])
        self.assertEqual(len(self.writes), 1)

        # Sustained warn inside 25 s cooldown is throttled without writing sysctl.
        self.clock += 10.0
        second = self.ask(level="warn")
        self.assertTrue(second["ok"])
        self.assertTrue(second["throttled"])
        self.assertFalse(second["compacted"])
        self.assertEqual(second["freed_kib"], 0)
        self.assertEqual(second["mem_available_kib"], 4456448)
        self.assertEqual(len(self.writes), 1)

        self.clock += 14.0  # t = 124.0 (< 25 s)
        self.assertTrue(self.ask(level="warn")["throttled"])
        self.assertEqual(len(self.writes), 1)

        # Escalating from warn to critical is allowed immediately (default: no compact).
        self.clock += 0.5  # t = 124.5
        escalated = self.ask(level="critical")
        self.assertTrue(escalated["ok"])
        self.assertFalse(escalated["throttled"])
        self.assertFalse(escalated["compacted"])
        self.assertEqual(len(self.writes), 2)

        # Second critical inside 5 s cooldown is throttled.
        self.clock += 3.0  # t = 127.5
        crit_throttled = self.ask(level="critical")
        self.assertTrue(crit_throttled["ok"])
        self.assertTrue(crit_throttled["throttled"])
        self.assertEqual(len(self.writes), 2)

        # Warn right after critical is throttled by the 25 s warn cooldown.
        warn_after_crit = self.ask(level="warn")
        self.assertTrue(warn_after_crit["throttled"])
        self.assertEqual(len(self.writes), 2)

        # force=True bypasses cooldown.
        forced = self.ask(level="warn", force=True)
        self.assertTrue(forced["ok"])
        self.assertFalse(forced["throttled"])
        self.assertEqual(len(self.writes), 3)

        # After 5.5 s critical is allowed again, while warn still waits until 25 s.
        self.clock += 5.5  # t = 133.0
        self.assertTrue(self.ask(level="warn")["throttled"])
        crit_again = self.ask(level="critical")
        self.assertFalse(crit_again["throttled"])
        self.assertFalse(crit_again["compacted"])
        self.assertEqual(len(self.writes), 4)

        # After 25.1 s sustained warn is allowed again.
        self.clock += 25.1
        warn_again = self.ask(level="warn")
        self.assertFalse(warn_again["throttled"])
        self.assertEqual(len(self.writes), 5)

    def test_invalid_level_and_unwritable_sysctl_return_error(self):
        for bad in ("normal", "", None, 1):
            reply = self.ask(level=bad)
            self.assertFalse(reply["ok"])
            self.assertIn("Unknown trim_caches level", reply["error"])
        self.assertEqual(self.writes, [])

        with patch.dict(G, {"PROC_DROP_CACHES": str(self.dir / "missing" / "drop_caches")}):
            reply = self.ask(level="warn", force=True)
        self.assertFalse(reply["ok"])
        self.assertIn("error", reply)


if __name__ == "__main__":
    unittest.main()
