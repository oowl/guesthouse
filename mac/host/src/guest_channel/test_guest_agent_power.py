#!/usr/bin/env python3
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Run with python3 -m unittest discover -s mac/host/src/guest_channel -p 'test_*.py'.

The helper's `power` request with systemd-run and systemctl replaced by stand-ins on PATH:
systemd-run starts its command detached, as a transient unit would be, and systemctl writes
down what it was asked and when."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

HELPER_FILE = Path(__file__).with_name("guesthouse-guest-agent.py")
HELPER = runpy.run_path(str(HELPER_FILE))

SYSTEMD_RUN = """#!/bin/sh
echo "$*" >> "$STANDIN_DIR/systemd-run.calls"
while [ $# -gt 0 ]; do
    case "$1" in --*) shift ;; *) break ;; esac
done
PATH=/usr/bin:/bin nohup "$@" > /dev/null 2>&1 &
"""

SYSTEMCTL = """#!/usr/bin/env python3
import os, sys, time
with open(os.path.join(os.environ["STANDIN_DIR"], "systemctl.calls"), "a") as f:
    f.write(f"{time.time():.3f} {' '.join(sys.argv[1:])}\\n")
"""


class PowerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        for name, text in (("systemd-run", SYSTEMD_RUN), ("systemctl", SYSTEMCTL)):
            (self.dir / name).write_text(text)
            (self.dir / name).chmod(0o755)
        env = patch.dict(os.environ, {"PATH": str(self.dir), "STANDIN_DIR": str(self.dir)})
        env.start()
        self.addCleanup(env.stop)
        HELPER["power"].__globals__["power_asked"] = None

    def ask(self, what):
        return HELPER["handle"]({"op": "power", "what": what}, HELPER["Drops"]())

    def calls(self, name):
        path = self.dir / f"{name}.calls"
        return path.read_text().splitlines() if path.exists() else []

    def wait_for_systemctl(self, seconds=3):
        until = time.monotonic() + seconds
        while time.monotonic() < until and not self.calls("systemctl"):
            time.sleep(0.05)
        return self.calls("systemctl")

    def test_ok_first_then_poweroff_a_second_later_from_its_own_unit(self):
        asked = time.time()
        self.assertEqual(self.ask("off"), {"ok": True})
        answered = time.time()
        self.assertEqual(self.calls("systemctl"), [])
        self.assertLess(answered - asked, 0.5)
        run = self.calls("systemd-run")
        self.assertEqual(len(run), 1)
        self.assertIn("--unit=guesthouse-power", run[0])
        self.assertIn(f"sleep 1; exec {self.dir}/systemctl poweroff", run[0])
        done = self.wait_for_systemctl()
        self.assertEqual(len(done), 1)
        at, verb = done[0].split(" ", 1)
        self.assertEqual(verb, "poweroff")
        self.assertGreaterEqual(float(at) - answered, 0.9)

    def test_reboot_and_a_second_request_while_one_is_pending(self):
        self.assertEqual(self.ask("reboot"), {"ok": True})
        self.assertEqual(self.ask("reboot"), {"ok": True})
        self.assertEqual(self.ask("off"), {"ok": True})
        self.assertEqual(len(self.calls("systemd-run")), 1)
        time.sleep(2)
        self.assertEqual([line.split(" ", 1)[1] for line in self.calls("systemctl")], ["reboot"])

    def test_unknown_what_and_missing_commands_are_refused(self):
        for what in ("suspend", None, 1):
            reply = self.ask(what)
            self.assertFalse(reply["ok"])
            self.assertEqual(reply["error"], f"Unknown power request: {what}")
        (self.dir / "systemctl").unlink()
        self.assertEqual(self.ask("off"), {"ok": False, "error": "systemctl is missing."})
        self.assertEqual(self.calls("systemd-run"), [])
        time.sleep(1.5)
        self.assertEqual(self.calls("systemctl"), [])

    def test_refused_only_while_a_program_holds_shutdowns_back(self):
        busctl = self.dir / "busctl"
        for held, blocked in (("shutdown:sleep", True), ("handle-power-key:sleep", False), ("", False)):
            busctl.write_text(f"#!/bin/sh\necho 's \"{held}\"'\n")
            busctl.chmod(0o755)
            HELPER["power"].__globals__["power_asked"] = None
            self.assertEqual(self.ask("off")["ok"], not blocked, held)
        self.assertEqual(len(self.calls("systemd-run")), 2)
        busctl.write_text("#!/bin/sh\nexec /bin/sleep 5\n")
        HELPER["power"].__globals__["power_asked"] = None
        self.assertFalse(self.ask("off")["ok"], "too busy to say")
        busctl.write_text("#!/bin/sh\nexit 1\n")
        HELPER["power"].__globals__["power_asked"] = None
        self.assertTrue(self.ask("off")["ok"], "no logind to ask")

    def test_the_action_outlives_the_helper(self):
        # The helper answers on its port and is gone at once, as when the shutdown stops it.
        code = (
            "import json, os, runpy, sys\n"
            f"h = runpy.run_path({str(HELPER_FILE)!r})\n"
            "print(json.dumps(h['handle']({'op': 'power', 'what': 'off'}, h['Drops']())), flush=True)\n"
            "os._exit(0)\n"
        )
        said = subprocess.run([sys.executable, "-I", "-c", code], capture_output=True, text=True,
                              timeout=10, env=dict(os.environ))
        self.assertEqual(json.loads(said.stdout), {"ok": True})
        done = self.wait_for_systemctl()
        self.assertEqual([line.split(" ", 1)[1] for line in done], ["poweroff"])


if __name__ == "__main__":
    unittest.main()
