#!/usr/bin/python3
"""Contracts for scripts/mobile-emulator's messages, with a fake SDK; no emulator, adb or phone."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/mobile-emulator"
# Bounds only a hang; a passing run returns at once.
HANG_GUARD = 60


class MobileEmulatorTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-mobile-emulator-test-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.temp = Path(directory.name)
        self.lock = self.temp / "slot"
        self.env = {"HOME": str(self.temp), "USER": "fixture", "PATH": "/usr/bin:/bin",
                    "ANDROID_HOME": str(self.temp / "sdk"), "CAGENTS_EMULATOR_LOCK": str(self.lock),
                    "CAGENTS_EMULATOR_STATE": str(self.temp / "state"), "CAGENTS_EMULATOR_OWNER": "fixture"}

    def run_script(self, *arguments):
        return subprocess.run(["bash", str(SCRIPT), *arguments], env=self.env, cwd=self.temp,
                              capture_output=True, text=True, timeout=HANG_GUARD)

    def test_a_busy_slot_names_its_owner_and_no_process_that_has_ended(self):
        self.lock.write_text("owner someone, emulator-5600\n")
        self.assertIn(f"slot 0 ({self.lock}): free\n", self.run_script("status").stdout)
        with self.lock.open("a") as slot:
            # As start takes it: the command ends, and the descriptor keeps the lock.
            subprocess.run(["flock", "-n", str(slot.fileno())], pass_fds=[slot.fileno()], check=True)
            busy = self.run_script("status")
        self.assertIn(f"slot 0 ({self.lock}): owner someone, emulator-5600\n", busy.stdout)

    def test_a_setup_that_fails_after_the_boot_says_how_to_go_on(self):
        for tool in ("emulator/emulator", "platform-tools/adb"):
            path = self.temp / "sdk" / tool
            path.parent.mkdir(parents=True)
            path.write_text('#!/bin/sh\ncase "$*" in *sys.boot_completed) echo 1 ;; *) exit 1 ;; esac\n')
            path.chmod(0o755)
        # An emulator of this owner's that runs, as start finds it by its state.
        supervisor = subprocess.Popen([sys.executable, "-c", "input()", "__supervise", "fixture", "60"],
                                      stdin=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.addCleanup(supervisor.communicate)
        state = self.temp / "state/fixture"
        state.mkdir(parents=True)
        for name, text in (("supervisor.pid", f"{supervisor.pid}\n"), ("port", "5600\n"), ("ready", "")):
            (state / name).write_text(text)
        started = self.run_script("start")
        self.assertNotEqual(started.returncode, 0)
        self.assertIn("run start again to finish, or stop to free its slot", started.stderr)


if __name__ == "__main__":
    unittest.main()
