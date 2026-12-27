#!/usr/bin/python3
"""Contracts for scripts/mobile-pair-fixture's directory and the processes it ends, with fake pkill and pgrep; no sshd, phone or cagents."""
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/mobile-pair-fixture"
# Bounds only a hang; a passing run returns at once.
HANG_GUARD = 60

# Stands in for pkill and pgrep, which would look at every process here: it
# records the call and finds nothing.
FAKE_PROCESS_SEARCH = """#!/bin/sh
printf '%s\\n' "${0##*/} $*" >>"$FAKE_RECORD"
exit 1
"""


class PairFixtureDirectoryTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-pair-fixture-test-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.temp = Path(directory.name)
        self.base = self.temp / "phone"
        self.record = self.temp / "searches"
        self.tools = self.temp / "tools"
        self.tools.mkdir()
        self.tool("pkill", FAKE_PROCESS_SEARCH)
        self.tool("pgrep", FAKE_PROCESS_SEARCH)
        self.bin = self.temp / "bin"
        self.bin.mkdir()
        for name in ("cagents", "cagentsd"):
            (self.bin / name).write_text("#!/bin/sh\nexit 0\n")
            (self.bin / name).chmod(0o755)
        self.env = {"HOME": str(self.temp), "USER": "fixture", "PATH": f"{self.tools}:/usr/bin:/bin",
                    "FAKE_RECORD": str(self.record), "CAGENTS_PAIR_FIXTURE": str(self.base)}

    def tool(self, name, text):
        (self.tools / name).write_text(text)
        (self.tools / name).chmod(0o755)

    def run_script(self, *arguments):
        self.assertTrue(self.base.is_relative_to("/var/tmp"), self.base)
        return subprocess.run(["bash", str(SCRIPT), *arguments], env=self.env, cwd=self.temp,
                              capture_output=True, text=True, timeout=HANG_GUARD)

    def test_stop_leaves_a_directory_that_start_did_not_make(self):
        self.base.mkdir()
        (self.base / "notes").write_text("mine\n")
        # An SSH configuration of the person's own doesn't make it a fixture.
        (self.base / "authorized_keys").write_text("")
        (self.base / "sshd_config").write_text("PidFile /run/sshd.pid\n")
        started = self.run_script("start", str(self.bin))
        self.assertNotEqual(started.returncode, 0)
        self.assertIn("is not a pairing fixture; name another directory", started.stderr)
        self.assertNotIn("stop it first", started.stderr)
        stopped = self.run_script("stop")
        self.assertNotEqual(stopped.returncode, 0, stopped.stdout)
        self.assertIn("is not a pairing fixture", stopped.stderr)
        self.assertEqual((self.base / "notes").read_text(), "mine\n")
        self.assertFalse(self.record.exists(), "it looked for processes to end")

    def test_stop_removes_what_a_start_that_failed_left(self):
        # Fails at the first thing `start` makes after its directories, long before the state file.
        self.tool("ssh-keygen", "#!/bin/sh\nexit 1\n")
        task = self.temp / "task"
        task.mkdir()
        (task / ".native-evidence").touch()
        start = ("start", str(self.bin), "--port", "2244", "--evidence-task", str(task))
        self.assertNotEqual(self.run_script(*start).returncode, 0)
        self.assertTrue(self.base.is_dir())
        self.assertFalse((self.base / "state").exists())
        self.assertIn("stop it first", self.run_script(*start).stderr)
        stopped = self.run_script("stop")
        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertFalse(self.base.exists())

    def test_stop_removes_a_fixture_from_before_the_marker(self):
        self.base.mkdir()
        (self.base / "sshd_config").write_text(f"ListenAddress 127.0.0.1:2244\nPidFile {self.base}/sshd.pid\n")
        stopped = self.run_script("stop")
        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertFalse(self.base.exists())

    def test_stop_ends_what_outlives_the_daemon(self):
        """A chat's process is named cagents-native, not cagentsd, and goes on without its daemon."""
        self.base.mkdir()
        (self.base / "sshd_config").write_text(f"PidFile {self.base}/sshd.pid\n")

        def process(runtime, *command):
            child = subprocess.Popen(command, env={"PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(runtime)},
                                     stdout=subprocess.PIPE, text=True)
            self.addCleanup(child.stdout.close)
            self.addCleanup(child.wait)
            self.addCleanup(child.kill)
            return child

        chat = process(self.base / "run", "sleep", "600")
        stubborn = process(self.base / "run", "bash", "-c", "trap '' TERM; echo ready; read -rt 600 <> <(:)")
        other = process(self.temp / "phone-two/run", "sleep", "600")
        self.assertEqual(stubborn.stdout.readline(), "ready\n")
        stopped = self.run_script("stop")
        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertEqual(chat.wait(HANG_GUARD), -signal.SIGTERM)
        self.assertEqual(stubborn.wait(HANG_GUARD), -signal.SIGKILL)
        self.assertIsNone(other.poll(), "it ended another fixture's process")

    def test_stop_without_a_fixture_is_harmless(self):
        self.assertEqual(self.run_script("stop").returncode, 0)


if __name__ == "__main__":
    unittest.main()
