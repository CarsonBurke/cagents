#!/usr/bin/python3
"""Contracts of scripts/rehearsal-key."""

import sys

sys.dont_write_bytecode = True

import contextlib
import io
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import script_loader

key = script_loader.load_repo_script(ROOT, "scripts/rehearsal-key")
NAME = "cagents-0.2.20-x86_64-unknown-linux-gnu.tar.gz"
TRUSTED = b"ssh-ed25519 " + b"A" * 68


class RehearsalKey(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.key, self.release, self.copy = (self.root / name for name in ("keys/key", "0.2.20", "copy"))
        self.keys = self.root / "release-keys.pub"
        self.keys.write_bytes(b"# keys\nsk-ssh-ed25519@openssh.com AAAA\n" + TRUSTED + b"\n")
        self.release.mkdir()
        (self.release / "install.sh").write_text("#!/bin/sh\n")
        self.pack({name: b"\x7fELF" + TRUSTED + b"\0tail" for name in key.PROGRAMS})

    def pack(self, programs):
        with tarfile.open(self.release / NAME, "w:gz") as archive:
            for name, data in {**{f"bin/{name}": data for name, data in programs.items()},
                               "share/doc/keys": TRUSTED}.items():
                member = tarfile.TarInfo(f"cagents-0.2.20/{name}")
                member.size, member.mode = len(data), 0o755
                archive.addfile(member, io.BytesIO(data))
        (self.release / "SHA256SUMS").write_text("".join(
            f"{key.digest(self.release / name)}  {name}\n" for name in (NAME, "install.sh")))

    def contents(self, directory):
        with tarfile.open(directory / NAME) as archive:
            return {member.name: (member.mode, archive.extractfile(member).read()) for member in archive}

    def test_the_copy_trusts_the_hosts_key_and_differs_in_nothing_else(self):
        key.trust(self.key, self.release, self.copy, self.keys)
        ours = key.public_key(self.key)
        before, after = self.contents(self.release), self.contents(self.copy)
        self.assertEqual(list(before), list(after))
        for name, (mode, data) in before.items():
            expected = data.replace(TRUSTED, ours) if "/bin/" in name else data
            self.assertEqual(after[name], (mode, expected), name)
        subprocess.run(["sha256sum", "-c", "--quiet", "--strict", "SHA256SUMS"], cwd=self.copy, check=True)
        self.assertEqual(self.key.stat().st_mode & 0o077, 0)

    def test_a_copy_is_made_once_and_again_for_another_release(self):
        key.trust(self.key, self.release, self.copy, self.keys)
        made = (self.copy / NAME).stat().st_ino
        key.trust(self.key, self.release, self.copy, self.keys)
        self.assertEqual((self.copy / NAME).stat().st_ino, made)
        self.pack({name: TRUSTED + b"another" for name in key.PROGRAMS})
        key.trust(self.key, self.release, self.copy, self.keys)
        self.assertIn(b"another", self.contents(self.copy)["cagents-0.2.20/bin/cagentsd"][1])

    def test_a_program_without_the_key_or_with_two_leaves_no_copy(self):
        good = {name: TRUSTED for name in key.PROGRAMS}
        for programs in ({**good, "cagentsd": b"none"}, {**good, "cagents": TRUSTED * 2},
                         {name: TRUSTED for name in key.PROGRAMS[:2]}):
            self.pack(programs)
            with self.assertRaises(key.Refused):
                key.trust(self.key, self.release, self.copy, self.keys)
            self.assertFalse(self.copy.exists())
            self.assertEqual([path.name for path in self.root.iterdir() if path.name.startswith(".")], [])

    def test_only_the_service_of_a_release_up_to_0_2_19_goes_without_the_key(self):
        good = {name: TRUSTED for name in key.PROGRAMS}
        for version, programs, taken in (("0.2.19", {**good, "cagentsd": b"none"}, True), ("0.2.19", good, False),
                                         ("0.2.19", {**good, "cagents": b"none"}, False)):
            old, name = self.root / "old", f"cagents-{version}-x86_64-unknown-linux-gnu.tar.gz"
            self.pack(programs)
            shutil.rmtree(old, ignore_errors=True)
            shutil.copytree(self.release, old)
            (old / NAME).rename(old / name)
            (old / "SHA256SUMS").write_text((self.release / "SHA256SUMS").read_text().replace(NAME, name))
            with contextlib.nullcontext() if taken else self.assertRaises(key.Refused):
                key.trust(self.key, old, self.root / "old-copy", self.keys)
            shutil.rmtree(self.root / "old-copy", ignore_errors=True)

    def test_a_damaged_release_and_a_directory_that_is_no_copy_are_refused(self):
        self.copy.mkdir()
        (self.copy / "somebodys").touch()
        with self.assertRaisesRegex(key.Refused, "isn't a copy"):
            key.trust(self.key, self.release, self.copy, self.keys)
        self.assertTrue((self.copy / "somebodys").exists())
        (self.release / "install.sh").write_text("changed\n")
        with self.assertRaisesRegex(key.Refused, "SHA256SUMS"):
            key.trust(self.key, self.release, self.root / "other", self.keys)

    def test_a_bundle_is_signed_for_releases_and_never_over_another_signature(self):
        metadata = self.release / "release-metadata.json"
        metadata.write_text("{}\n")
        key.sign(self.key, self.release)
        signers = self.root / "signers"
        signers.write_bytes(b"us " + key.public_key(self.key) + b"\n")
        verify = ["ssh-keygen", "-Y", "verify", "-f", signers, "-I", "us", "-n", "cagents-release",
                  "-s", self.release / "release-metadata.json.sig"]
        with metadata.open("rb") as signed:
            subprocess.run(verify, stdin=signed, check=True, capture_output=True)
        with self.assertRaisesRegex(key.Refused, "signed already"):
            key.sign(self.key, self.release)

    def test_the_repository_names_one_plain_release_key(self):
        self.assertTrue(key.KEY_LINE.fullmatch(key.release_key()))


if __name__ == "__main__":
    unittest.main()
