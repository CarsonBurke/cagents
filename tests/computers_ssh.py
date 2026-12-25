#!/usr/bin/env python3
"""Contracts of tests/fixtures/computers-ssh.py, the ssh between the computers of scripts/prove-update."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

FIXTURE = Path(__file__).resolve().parent / "fixtures/computers-ssh.py"


class Ssh(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.here, self.there = Path(folder.name, "here"), Path(folder.name, "there")
        (self.here / "bin").mkdir(parents=True)
        (self.here / "asleep").mkdir()
        (self.there / "home").mkdir(parents=True)
        (self.there / ".cagents-fixture-root").touch()
        self.ssh = self.here / "bin/ssh"
        shutil.copyfile(FIXTURE, self.ssh)
        self.ssh.chmod(0o755)
        self.tell({"laptop": {"CAGENTS_REHEARSAL_ROOT": str(self.there), "HOME": str(self.there / "home"),
                              "PATH": "/usr/bin:/bin", "WHO": "laptop"}})

    def tell(self, computers):
        (self.here / "computers.json").write_text(json.dumps(computers))

    def run_ssh(self, *words, **options):
        return subprocess.run([str(self.ssh), *words], capture_output=True, text=True, timeout=20, **options)

    def test_a_command_runs_there_with_what_that_computer_has_and_nothing_of_this_one(self):
        ran = self.run_ssh("-T", "-o", "BatchMode=yes", "--", "laptop", "echo $WHO $HERE; pwd; cat; exit 3",
                           input="typed", env={"HERE": "desk", "PATH": "/usr/bin:/bin"})
        self.assertEqual((ran.returncode, ran.stdout), (3, f"laptop\n{self.there}/home\ntyped"))

    def test_its_log_names_the_process_that_can_be_cut(self):
        ran = self.run_ssh("laptop", "echo $$; cut -d' ' -f22 /proc/$$/stat")
        pid, started = ran.stdout.split()
        self.assertEqual((self.here / "ssh.log").read_text(), f"laptop {pid} {started}\n")

    @unittest.skipUnless(Path(f"/run/user/{os.getuid()}/systemd/private").exists(), "needs a user service manager")
    def test_apart_it_descends_from_no_program_of_this_computer(self):
        (self.here / "apart").touch()
        ran = self.run_ssh("laptop", "echo ${WHO}; cat; echo $PPID; echo why >&2; exit 3", input="typed\n")
        who, typed, parent = ran.stdout.split()
        self.assertEqual((ran.returncode, who, typed, ran.stderr), (3, "laptop", "typed", "why\n"))
        self.assertEqual(Path(f"/proc/{parent}/comm").read_text(), "systemd\n")
        self.assertRegex((self.here / "ssh.log").read_text(), r"^laptop \d+ \d+\n$")

    def test_one_that_is_unknown_or_asleep_is_not_reached(self):
        self.assertEqual(self.run_ssh("server", "true").returncode, 255)
        (self.here / "asleep/laptop").touch()
        ran = self.run_ssh("laptop", "true")
        self.assertEqual(ran.returncode, 255)
        self.assertIn("No route to host", ran.stderr)
        self.assertFalse((self.here / "ssh.log").exists())

    def test_only_a_private_user_beside_this_one_is_reached(self):
        (self.there / ".cagents-fixture-root").unlink()
        ran = self.run_ssh("laptop", "true")
        self.assertEqual(ran.returncode, 255)
        self.assertIn("no private user", ran.stderr)


if __name__ == "__main__":
    unittest.main()
