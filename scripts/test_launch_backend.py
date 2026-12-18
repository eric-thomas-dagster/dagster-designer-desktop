"""Tests for launch_backend.ignore_stray_console_events. Standard library only: python3 scripts/test_launch_backend.py"""

import importlib.util
import os
import signal
import sys
import unittest
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("launch_backend", Path(__file__).with_name("launch_backend.py"))
lb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lb)


class IgnoreStrayConsoleEvents(unittest.TestCase):
    def run_with(self, platform, *, tty=False, env=None, has_sigbreak=True):
        calls = []
        patches = [
            mock.patch.object(lb.sys, "platform", platform),
            mock.patch.object(lb.signal, "signal", lambda sig, handler: calls.append(sig)),
            mock.patch.dict(os.environ, env or {}, clear=False),
            mock.patch.object(lb.sys, "stdin", mock.Mock(isatty=lambda: tty)),
        ]
        if has_sigbreak:
            patches.append(mock.patch.object(lb.signal, "SIGBREAK", 21, create=True))
        for p in patches:
            p.start()
        try:
            if env is None:
                os.environ.pop("DESIGNER_IGNORE_CONSOLE_CTRL", None)
            return lb.ignore_stray_console_events(), calls
        finally:
            for p in reversed(patches):
                p.stop()

    def test_no_op_off_windows(self):
        self.assertEqual(self.run_with("linux"), ([], []))
        self.assertEqual(self.run_with("darwin"), ([], []))

    def test_app_launch_ignores_break_and_ctrl_c(self):
        self.assertEqual(self.run_with("win32", tty=False), (["SIGBREAK", "SIGINT"], [21, signal.SIGINT]))

    def test_terminal_keeps_ctrl_c(self):
        self.assertEqual(self.run_with("win32", tty=True), (["SIGBREAK"], [21]))

    def test_env_switch(self):
        self.assertEqual(self.run_with("win32", env={"DESIGNER_IGNORE_CONSOLE_CTRL": "0"}), ([], []))
        self.assertEqual(self.run_with("win32", tty=True, env={"DESIGNER_IGNORE_CONSOLE_CTRL": "1"}),
                         (["SIGBREAK", "SIGINT"], [21, signal.SIGINT]))


if __name__ == "__main__":
    unittest.main()
