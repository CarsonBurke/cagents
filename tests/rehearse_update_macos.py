"""Check what the Mac update rehearsal does before and around a real update.

The update itself needs a Mac: `scripts/test-macos update` runs it.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
from script_loader import load_repo_script

rehearsal = load_repo_script(ROOT, "scripts/rehearse-update-macos")
Failure = rehearsal.Failure


class Admission(unittest.TestCase):
    def test_only_a_runner_or_an_explicit_choice_is_admitted(self):
        rehearsal.admit({"GITHUB_ACTIONS": "true"}, "darwin", False)
        rehearsal.admit({}, "darwin", True)
        for environment, platform, on_this_mac, reason in (
                ({}, "darwin", False, "--on-this-mac"),
                ({"GITHUB_ACTIONS": "false"}, "darwin", False, "--on-this-mac"),
                ({"GITHUB_ACTIONS": "true"}, "linux", True, "needs a Mac"),
                ({"GITHUB_ACTIONS": "true", "CAGENTS_AGENT_AUTHORITY": ""}, "darwin", True, "inside cagents")):
            with self.subTest(environment=environment, platform=platform):
                with self.assertRaisesRegex(Failure, reason):
                    rehearsal.admit(environment, platform, on_this_mac)

    def test_an_interrupted_case_states_what_it_expects(self):
        given = ["run", "--builds", "builds", "--case"]
        self.assertEqual(rehearsal.arguments([*given, "interrupted", "--expect", "recovers"]).expect, "recovers")
        self.assertIsNone(rehearsal.arguments([*given, "complete"]).expect)
        for wrong in ([*given, "interrupted"], [*given, "complete", "--expect", "refuses"]):
            with self.subTest(wrong=wrong), self.assertRaises(SystemExit), open(os.devnull, "w") as null:
                stderr, sys.stderr = sys.stderr, null
                try:
                    rehearsal.arguments(wrong)
                finally:
                    sys.stderr = stderr


class Build(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-rehearse-macos-")
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)

    def test_the_next_version_changes_only_the_packages_that_state_this_one(self):
        source = self.directory / "source"
        manifests = [ROOT / "Cargo.toml", *(ROOT / "crates").glob("*/Cargo.toml")]
        for path in (*manifests, ROOT / "Cargo.lock"):
            copy = source / path.relative_to(ROOT)
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, copy)
        old = rehearsal.package_version((ROOT / "Cargo.toml").read_text())
        new = rehearsal.next_patch(old)
        rehearsal.bump(source, old, new)
        bumped = 0
        for path in manifests:
            before, after = path.read_text(), (source / path.relative_to(ROOT)).read_text()
            if rehearsal.package_version(before) == old:
                bumped += 1
                self.assertEqual(rehearsal.package_version(after), new)
                self.assertEqual(after.replace(f'version = "{new}"', f'version = "{old}"', 1), before)
            else:
                self.assertEqual(after, before)
        before = (ROOT / "Cargo.lock").read_text().splitlines()
        after = (source / "Cargo.lock").read_text().splitlines()
        self.assertEqual(len(before), len(after))
        changed = [(at, line) for at, line in enumerate(after) if line != before[at]]
        self.assertEqual(len(changed), bumped)
        for at, line in changed:
            self.assertEqual(line, f'version = "{new}"')
            self.assertRegex(after[at - 1], r'^name = "(cagents|ceditor)')

    def test_a_version_that_is_not_a_release_has_no_successor(self):
        self.assertEqual(rehearsal.next_patch("1.2.9"), "1.2.10")
        for version in ("1.2", "1.2.3+local.1", "v1.2.3", ""):
            with self.subTest(version=version), self.assertRaises(Failure):
                rehearsal.next_patch(version)

    def test_the_metadata_is_what_the_updater_reads(self):
        for name in ("cagents-1.2.4-aarch64-apple-darwin.tar.gz", "install-macos.sh", "SHA256SUMS-macos"):
            (self.directory / name).write_text(name)
        path = rehearsal.write_metadata(self.directory, "1.2.4", "0" * 40, 7)
        feed = (ROOT / "src/update/feed.rs").read_text()
        self.assertIn(f'("{path.name}", "{path.name}.sig")', feed)
        metadata = json.loads(path.read_text())
        self.assertIn(f"const SCHEMA: u32 = {metadata['schema_version']};", feed)
        self.assertEqual((metadata["version"], metadata["protocol"]), ("1.2.4", 7))
        [target] = metadata["targets"]
        self.assertIn(f'target: "{target["target"]}"', feed)
        product = target["products"]["cagents"]
        for field in ("installer", "checksums"):
            self.assertIn(f'{field}: "{product[field]}"', feed)
        for name, asset in metadata["assets"].items():
            self.assertEqual(asset["size"], len(name))
            self.assertRegex(asset["sha256"], "^[0-9a-f]{64}$")
        self.assertEqual(sorted(metadata["assets"]), sorted(product.values()))


class Interruption(unittest.TestCase):
    """The startup file that keeps the new daemon between its two receipts."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-rehearse-macos-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "hold").mkdir()
        self.state = self.root / "home/Library/Application Support/cagents-install/.update"
        self.state.mkdir(parents=True)
        self.script = self.root / "hold-start"
        self.script.write_text(rehearsal.HOLD.replace("@ROOT@", str(self.root)))

    def passes(self):
        subprocess.run(["sh", self.script], check=True, timeout=5)
        return not (self.root / "hold/held").exists()

    def test_only_one_shell_is_held_and_only_between_the_receipts(self):
        started = self.state / "job.ready-init-start.json"
        self.assertTrue(self.passes(), "nothing asked for a hold")
        started.touch()
        self.assertTrue(self.passes(), "the undisturbed update must not be held")
        started.unlink()
        (self.root / "hold/armed").touch()
        self.assertTrue(self.passes(), "initialization has not begun")
        started.touch()
        completed = self.state / "job.ready-init-complete.json"
        completed.touch()
        self.assertTrue(self.passes(), "initialization is complete")
        completed.unlink()
        with subprocess.Popen(["sh", self.script]) as held:
            rehearsal.wait_for((self.root / "hold/held").exists, 5, "never held")
            self.assertIsNone(held.poll())
            subprocess.run(["sh", self.script], check=True, timeout=5)
            shutil.rmtree(self.root / "hold")
            self.assertEqual(held.wait(5), 0)

    def test_the_refusal_is_the_one_the_product_gives(self):
        source = (ROOT / "src/upgrade/recovery/ready_admission.rs").read_text()
        self.assertIn(rehearsal.UNFINISHED, source)


@unittest.skipUnless(sys.platform == "linux", "a Mac refuses to run copies of its own programs")
class Programs(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-rehearse-macos-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        builds = self.root / "builds"
        builds.mkdir()
        (builds / "versions.json").write_text('{"old": "1.2.3", "new": "1.2.4"}')
        self.run = rehearsal.Rehearsal(self.root, builds, self.root)
        (self.root / "count.py").write_text(rehearsal.PROGRAM)
        # A shell of this root stands in for a terminal's holder.
        self.holder = self.root / "holder"
        shutil.copy2(shutil.which("dash") or shutil.which("bash"), self.holder)
        self.directory = self.root / "1"
        self.directory.mkdir()
        self.process = self.open()
        launches = self.directory / "launches"
        rehearsal.wait_for(lambda: launches.exists() and launches.read_text(), 10, "never launched")
        pid = int(launches.read_text())
        rehearsal.wait_for((self.directory / "count").exists, 10, "never counted")
        running = rehearsal.processes()
        self.program = {"name": "terminal 1", "directory": self.directory, "pid": pid,
                        "started": running[pid]["started"], "owner": self.run.owner(pid, running)}
        self.run.programs, self.run.listening = [self.program], []

    def open(self):
        process = subprocess.Popen([self.holder, "-c", '"$@"; :', "sh", sys.executable, "-I",
                                    self.root / "count.py", self.directory], stdin=subprocess.PIPE,
                                   stdout=subprocess.DEVNULL, text=True)
        self.addCleanup(process.wait)
        self.addCleanup(process.stdin.close)
        return process

    def test_a_program_left_alone_passes_and_answers_once(self):
        self.assertEqual(self.program["owner"], self.process.pid)
        self.run.check_untouched()
        self.process.stdin.write("token\n")
        self.process.stdin.flush()
        answers = self.directory / "answers"
        rehearsal.wait_for(answers.exists, 5, "never answered")
        self.assertEqual(answers.read_text(), "token\n")

    def test_a_program_that_ended_is_missed(self):
        os.kill(self.program["pid"], 9)
        rehearsal.wait_for(lambda: self.program["pid"] not in rehearsal.processes(), 5, "still running")
        with self.assertRaisesRegex(Failure, "did not survive"):
            self.run.check_untouched()

    def test_a_program_launched_again_is_noticed(self):
        self.open()
        launches = self.directory / "launches"
        rehearsal.wait_for(lambda: len(launches.read_text().split()) == 2, 10, "never launched again")
        with self.assertRaisesRegex(Failure, "was launched as"):
            self.run.check_untouched()

    def test_a_program_that_changed_hands_is_noticed(self):
        self.program["owner"] += 1
        with self.assertRaisesRegex(Failure, "from owner"):
            self.run.check_untouched()

    def test_everything_started_here_is_found_to_be_stopped(self):
        self.assertEqual(sorted(self.run.ours()), sorted([self.process.pid, self.program["pid"]]))


class Runner(unittest.TestCase):
    def test_the_nightly_workflow_runs_the_step(self):
        workflow = (ROOT / ".github/workflows/macos.yml").read_text()
        [expect] = re.findall(r'run: scripts/test-macos update "\$RUNNER_TEMP/macos" (\w+)$', workflow, re.MULTILINE)
        self.assertIn(expect, ("recovers", "refuses"))
        # Nothing here may reach a signing key.
        self.assertNotIn("secrets.", workflow)


if __name__ == "__main__":
    unittest.main()
