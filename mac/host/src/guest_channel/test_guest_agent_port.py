#!/usr/bin/env python3
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Run with python3 -m unittest discover -s mac/host/src/guest_channel -p 'test_*.py'.

Which device the helper opens: a guest on Kosm-Bus has the port as /dev/kosm/agent, and the name
it had over virtio-serial only where a udev rule adds it."""
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

HELPER = runpy.run_path(str(Path(__file__).with_name("guesthouse-guest-agent.py")))


class PortTests(unittest.TestCase):
    def test_the_kosm_bus_port_is_used_where_the_old_name_is_missing(self):
        port_path = HELPER["port_path"]
        with tempfile.TemporaryDirectory() as folder:
            old, kosm = Path(folder, "old"), Path(folder, "kosm")
            with patch.dict(port_path.__globals__, {"PORT": str(old), "KOSM_PORT": str(kosm)}):
                self.assertEqual(port_path(), str(old), "neither is there yet")
                kosm.touch()
                self.assertEqual(port_path(), str(kosm))
                old.touch()
                self.assertEqual(port_path(), str(old), "the name a rule gave it")
                kosm.unlink()
                self.assertEqual(port_path(), str(old))

    def test_a_client_that_left_before_its_answer_does_not_close_the_port(self):
        class Port:
            def __init__(self):
                self.reads = [b'{"op":"hello"}\n{"op":"hello"}\n', b"", b'{"op":"hello"}\n', b""]
                self.said = []
                self.gone = True

            def read(self, _size):
                return self.reads.pop(0)

            def write(self, data):
                if self.gone:
                    self.gone = False
                    raise BrokenPipeError
                self.said.append(data)

        serve = HELPER["serve"]
        port = Port()
        here = iter([True, False])
        with patch.dict(serve.__globals__, {"port_path": lambda: "/" if next(here) else "/absent/port"}):
            serve(port, HELPER["Drops"]())
        self.assertEqual(len(port.said), 1, "the next client is answered, once")


if __name__ == "__main__":
    unittest.main()
