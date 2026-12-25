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
import unittest.mock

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
        self.directory = self.root / "1"
        self.directory.mkdir()
        self.process = self.open()
        launches = self.directory / "launches"
        rehearsal.wait_for(lambda: launches.exists() and launches.read_text(), 10, "never launched")
        pid = int(launches.read_text())
        rehearsal.wait_for((self.directory / "count").exists, 10, "never counted")
        running = rehearsal.processes()
        self.program = {"name": "terminal 1", "directory": self.directory, "pid": pid,
                        "started": running[pid]["started"], "owner": self.process.pid}
        self.run.programs, self.run.listening = [self.program], []
        self.run.holding = self.run.owners()

    def hold(self, name, *command):
        """A shell that stands in for the process holding a terminal or chat."""
        process = subprocess.Popen([name, "-c", *command], executable=shutil.which("sh"),
                                   env={"PATH": os.environ["PATH"], "HOME": str(self.root / "home")},
                                   stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True)
        self.addCleanup(process.wait)
        self.addCleanup(process.stdin.close)
        return process

    def open(self):
        return self.hold("cagents-holder", '"$@"; :', "sh", sys.executable, "-I", self.root / "count.py",
                         self.directory)

    def test_a_program_left_alone_passes_and_answers_once(self):
        self.assertEqual(list(self.run.holding), [self.process.pid])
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

    def test_a_second_owner_without_a_program_is_noticed(self):
        # Only its environment says that it belongs to this rehearsal.
        extra = self.hold("cagents-native", "read -r line")
        self.assertEqual(sorted(self.run.settled_owners()), sorted([self.process.pid, extra.pid]))
        with unittest.mock.patch.object(rehearsal, "FORK_SECONDS", 0.5), \
                self.assertRaisesRegex(Failure, rf"\[\] ended and \{{{extra.pid}: .* were added"):
            self.run.check_owners()

    def test_an_owner_that_ended_is_noticed(self):
        self.run.holding = {**self.run.holding, 1: "Thu Jan 1 00:00:00 1970"}
        with unittest.mock.patch.object(rehearsal, "FORK_SECONDS", 0.5), \
                self.assertRaisesRegex(Failure, r"\[1\] ended"):
            self.run.check_owners()

    def test_everything_started_here_is_found_to_be_stopped(self):
        self.assertEqual(sorted(self.run.ours()), sorted([self.process.pid, self.program["pid"]]))


class Afterwards(unittest.TestCase):
    """Reading a refused start, and what a rehearsal leaves."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-rehearse-macos-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        (self.root / "versions.json").write_text('{"old": "1.2.3", "new": "1.2.4"}')
        (self.root / "logs").mkdir()
        self.run = rehearsal.Rehearsal(self.root, self.root, self.root)

    def service(self, script):
        daemon = self.run.prefix / "versions/1.2.4/bin/cagentsd"
        daemon.parent.mkdir(parents=True, exist_ok=True)
        daemon.write_text(f"#!/bin/sh\n{script}\n")
        daemon.chmod(0o755)
        if not (self.run.prefix / "current").is_symlink():
            (self.run.prefix / "current").symlink_to("versions/1.2.4")

    def test_each_refusal_is_read_from_its_own_start(self):
        self.service(f"echo 'cagentsd: the successor {rehearsal.UNFINISHED}' >&2; exit 1")
        self.assertIn(rehearsal.UNFINISHED, self.run.refusal("first"))
        self.service("echo 'cagentsd: something else' >&2; exit 1")
        self.assertEqual(self.run.refusal("second"), "cagentsd: something else")

    def test_a_start_that_is_not_refused_fails(self):
        self.service("exit 0")
        with self.assertRaisesRegex(Failure, "without a refusal"):
            self.run.refusal("first")
        self.service("exec sleep 5")
        with unittest.mock.patch.object(rehearsal, "REFUSAL_SECONDS", 0.2):
            with self.assertRaisesRegex(Failure, "was not refused"):
                self.run.refusal("second")
        self.assertEqual(self.run.ours(), {})

    def test_only_the_chats_own_socket_directories_are_removed(self):
        temporary = self.root / "temporary"
        name = "cagents-codex-01234567-89ab-cdef-0123-456789abcdef"
        kept = [temporary / "cagents-codex-other", self.root / name, temporary / "other" / name]
        for directory in (temporary / name, *kept):
            directory.mkdir(parents=True)
            (directory / "control.sock").touch()
        linked = temporary / name.replace("0123", "4567", 1)
        linked.symlink_to(kept[0])
        events = [{"event": "listening", "pid": 1, "socket": str(directory / "control.sock")}
                  for directory in (temporary / name, *kept, linked, temporary / name.replace("0", "f"))]
        text = "".join(json.dumps(event) + "\n" for event in events)
        self.run.provider_log.write_text(text + '{"event": "liste')
        self.run.remove_listeners([temporary])
        self.assertFalse((temporary / name).exists())
        self.assertTrue(linked.is_symlink())
        for directory in kept:
            self.assertTrue((directory / "control.sock").exists(), directory)

    def test_a_log_removed_while_it_is_kept_is_passed_over(self):
        (self.root / "logs/daemon.log").touch()
        with unittest.mock.patch.object(shutil, "copyfile", side_effect=FileNotFoundError):
            self.run.keep_logs()
        self.assertTrue((self.root / "processes.txt").exists())


class Runner(unittest.TestCase):
    def test_the_nightly_workflow_runs_the_step(self):
        workflow = (ROOT / ".github/workflows/macos.yml").read_text()
        [expect] = re.findall(r'run: scripts/test-macos update "\$RUNNER_TEMP/macos" (\w+)$', workflow, re.MULTILINE)
        self.assertIn(expect, ("recovers", "refuses"))
        # Nothing here may reach a signing key.
        self.assertNotIn("secrets.", workflow)


if __name__ == "__main__":
    unittest.main()
