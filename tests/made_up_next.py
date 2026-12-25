"""Contracts for scripts/made-up-next, on a copy of the files it edits."""

import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SCRIPT = ROOT / "scripts" / "made-up-next"
script = script_loader.load_script("made_up_next", SCRIPT)
LITERAL = re.compile(r"^pub const PROTOCOL_VERSION: u16 = (\d+);$", re.MULTILINE)
ENVIRONMENT = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}


def git(root, *arguments, **options):
    return subprocess.run(["git", "-C", str(root), *arguments], check=True, env=ENVIRONMENT,
                          capture_output=True, **options).stdout


class MadeUpNext(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(dir="/var/tmp", prefix="made-up-next-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        edited = {edit.path for _, edits in script.CHANGES for edit in edits}
        archive = git(ROOT, "archive", "HEAD", "--", "Cargo.lock", "Cargo.toml", ":(glob)crates/*/Cargo.toml",
                      script.IPC, script.SOURCES, *sorted(edited))
        subprocess.run(["tar", "-x", "-C", str(self.root)], input=archive, check=True)
        git(self.root, "init", "-q")
        self.commit()

    def commit(self):
        git(self.root, "add", "-A")
        git(self.root, "-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-qm", "fixture")

    def run_script(self, *arguments):
        return subprocess.run([str(SCRIPT), str(self.root), *arguments], capture_output=True, text=True)

    def changed(self):
        return git(self.root, "status", "--porcelain", text=True)

    def assert_refused(self, result, reason):
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(reason, result.stderr)
        self.assertEqual(result.stdout, "")

    def protocol(self):
        (number,) = LITERAL.findall((self.root / script.IPC).read_text())
        return int(number)

    def test_it_applies_and_says_each_change(self):
        protocol = self.protocol()
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(result.stdout.splitlines()), len(script.CHANGES) + 2)
        self.assertEqual(self.protocol(), 334 if protocol == 332 else protocol + 1)  # 333 is withdrawn
        self.assertEqual((self.root / script.SOURCES).read_text().count(f"        protocol: {protocol},\n"), 1)
        # Edits only ever add lines, but for the numbers they raise.
        removed = re.findall(r"^-(?!--)(.*)$", git(self.root, "diff", "-U0", text=True), re.MULTILINE)
        self.assertEqual([line for line in removed if not re.match(r"version = |pub const PROTOCOL_VERSION", line)], [])

    def test_every_manifest_agrees_with_the_lock(self):
        old = script.VERSION.search((self.root / "Cargo.toml").read_text())[0]
        self.assertEqual(self.run_script().returncode, 0)
        new = script.VERSION.search((self.root / "Cargo.toml").read_text())[0]
        self.assertNotEqual(old, new)
        lock = (self.root / "Cargo.lock").read_text()
        for manifest in [self.root / "Cargo.toml", *self.root.glob("crates/*/Cargo.toml")]:
            text = manifest.read_text()
            name, version = script.PACKAGE.search(text)[0], re.search(r"^version = .*$", text, re.MULTILINE)[0]
            self.assertNotEqual(version, old, manifest)
            self.assertIn(f"\n{name}\n{version}\n", lock)

    def test_a_second_application_is_refused(self):
        self.assertEqual(self.run_script().returncode, 0)
        applied = git(self.root, "diff")
        self.assert_refused(self.run_script(), "already")
        self.assert_refused(self.run_script("--force"), "already")
        self.assertEqual(git(self.root, "diff"), applied)
        self.commit()
        self.assert_refused(self.run_script(), "already")
        self.assertEqual(self.changed(), "")

    def test_uncommitted_changes_are_edited_only_when_forced(self):
        with (self.root / script.CHAT).open("a") as chat:
            chat.write("// Mine.\n")
        self.assert_refused(self.run_script(), script.CHAT)
        self.assertEqual(self.changed(), f" M {script.CHAT}\n")
        self.assertEqual(self.run_script("--force").returncode, 0)
        self.assertTrue((self.root / script.CHAT).read_text().endswith("// Mine.\n"))

    def test_an_anchor_that_is_not_there_once_changes_nothing(self):
        edit = script.CHANGES[-1][1][0]
        file = self.root / edit.path
        text = file.read_text()
        for broken in (text.replace(f"\n{edit.anchor}\n", "\n"), f"{text}{edit.anchor}\n"):
            file.write_text(broken)
            self.commit()
            result = self.run_script()
            self.assert_refused(result, repr(edit.anchor))
            self.assertIn(edit.path, result.stderr)
            self.assertEqual(self.changed(), "")


if __name__ == "__main__":
    unittest.main()
