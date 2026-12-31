#!/usr/bin/env python3
"""Contracts of scripts/prove-network that need no build of cagents."""

import sys

sys.dont_write_bytecode = True

import argparse
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import script_loader

proof = script_loader.load_repo_script(ROOT, "scripts/prove-network")


class Versions(unittest.TestCase):
    def test_the_newest_is_the_highest_number(self):
        self.assertLess(proof.number("0.2.9"), proof.number("0.2.21"))
        self.assertLess(proof.number(None), proof.number("0.1.0"))

    def test_the_feed_s_newest_metadata_counts(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            latest = Path(folder, "latest/download")
            latest.mkdir(parents=True)
            for name, version in (("", "0.2.19"), ("-2", "0.2.20"), ("-10", "0.2.21")):
                (latest / f"release-metadata{name}.json").write_text(json.dumps({"version": version}))
            self.assertEqual(proof.newest_in(folder), "0.2.21")

    def test_a_folder_holds_one_release(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            with self.assertRaises(ValueError):
                proof.version_in(folder)
            Path(folder, "cagents-0.2.20-x86_64-unknown-linux-gnu.tar.gz").touch()
            self.assertEqual(proof.version_in(folder), "0.2.20")
            Path(folder, "cagents-0.2.21-x86_64-unknown-linux-gnu.tar.gz").touch()
            with self.assertRaises(ValueError):
                proof.version_in(folder)

    def test_a_published_version_is_named_instead_of_a_feed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            Path(folder, "cagents-0.2.20-x86_64-unknown-linux-gnu.tar.gz").touch()
            options = argparse.Namespace(install=folder, feed=None, published="0.2.21")
            network = proof.Network(options)
            for computer in network.computers:
                self.addCleanup(shutil.rmtree, computer.root)
            self.assertEqual((network.old, network.new), ("0.2.20", "0.2.21"))
            options.published = "0.2.20"
            with self.assertRaises(ValueError):
                proof.Network(options)

    def computer(self):
        computer = proof.Computer("desk")
        self.addCleanup(shutil.rmtree, computer.root)
        (computer.root / "bin").mkdir()
        asked = []
        computer.rehearse = lambda *arguments, **_: asked.append(arguments)
        return computer, asked

    def test_a_published_update_asks_github_directly(self):
        computer, asked = self.computer()
        computer.install("/var/tmp/release", "0.2.20", None)
        self.assertEqual(asked[:2], [("init",), ("feed", "--github")])
        self.assertIsNone(computer.github)

    def test_the_service_gets_the_private_feed_before_it_starts(self):
        computer, asked = self.computer()
        feed = computer.root / "feed-dir"
        (feed / "latest/download").mkdir(parents=True)
        (feed / "latest/download/release-metadata.json").write_text('{"version": "0.2.21"}')
        with patch.object(proof.github, "GitHub") as github:
            computer.install("/var/tmp/release", "0.2.20", feed)
        directory, newest, certificates = github.call_args.args
        self.assertEqual((directory, newest(), certificates), (feed, "0.2.21", computer.root / "github"))
        web = github.return_value
        self.assertEqual(asked[:2], [("init",), ("feed", "--https-only", feed, web.proxy, web.authority)])
        self.assertEqual(asked[2][0], "install")
        web.close.assert_not_called()
        computer.end(keep=True)
        self.assertEqual(asked[-1], ("stop",))
        web.close.assert_called_once_with()

    def test_a_private_server_closes_even_when_cleanup_times_out(self):
        computer, _ = self.computer()
        with patch.object(proof.github, "GitHub") as github:
            computer.install("/var/tmp/release", "0.2.20", "/var/tmp/feed")
        timeout = subprocess.TimeoutExpired("cleanup", 300)
        with patch.object(computer, "rehearse", side_effect=timeout) as rehearse, \
                self.assertRaises(subprocess.TimeoutExpired):
            computer.end(keep=False)
        rehearse.assert_called_once_with("cleanup", check=False)
        github.return_value.close.assert_called_once_with()

    def test_each_computer_needs_the_target_file_list_from_the_feed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            Path(folder, "cagents-0.2.20-x86_64-unknown-linux-gnu.tar.gz").touch()
            latest = Path(folder, "latest/download")
            latest.mkdir(parents=True)
            (latest / "release-metadata.json").write_text('{"version":"0.2.21"}')
            network = proof.Network(argparse.Namespace(install=folder, feed=folder, published=None))
            for computer in network.computers:
                self.addCleanup(shutil.rmtree, computer.root)
                computer.ask = lambda word: {} if word == "prepare" else {"status": {"ready": "0.2.21"}}
                computer.github = Mock(bytes=9000)
                computer.github.served.return_value = True
            network.laptop.github.served.return_value = False
            with self.assertRaisesRegex(proof.Failed, "laptop prepared 0.2.21 without reading"):
                network.is_ready()
            network.laptop.github.served.assert_called_once_with(
                "v0.2.21", "cagents-0.2.21-x86_64-unknown-linux-gnu.files.json")
            network.laptop.github.served.return_value = True
            network.is_ready()
            network.options.feed = None
            for computer in network.computers:
                computer.github = None
            network.is_ready()

    def test_a_release_that_ignores_the_feed_is_refused_before_it_is_installed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder, \
                patch.dict(os.environ), patch.object(proof.signal, "signal"), \
                patch.object(proof, "carry_out", return_value={"passed": True}) as carry_out, \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as said:
            os.environ.pop("CAGENTS_AGENT_AUTHORITY", None)
            archive = Path(folder, "cagents-0.2.19-x86_64-unknown-linux-gnu.tar.gz")
            archive.touch()
            with self.assertRaises(SystemExit):
                proof.main(["--install", folder, "--feed", folder, "together"])
            self.assertIn("0.2.19 would get the new release from GitHub", said.getvalue())
            carry_out.assert_not_called()
            self.assertEqual(proof.main(["--install", folder, "--published", "0.2.21", "together"]), 0)
            archive.rename(archive.with_name(archive.name.replace("0.2.19", "0.2.20")))
            self.assertEqual(proof.main(["--install", folder, "--feed", folder, "together"]), 0)

    def test_a_version_runs_once_it_serves_and_starts(self):
        there = {"running": "0.2.21", "selected": "0.2.21", "serving": True}
        self.assertTrue(proof.runs(there, "0.2.21"))
        for otherwise in ({"running": "0.2.20"}, {"selected": "0.2.20"}, {"serving": False}):
            self.assertFalse(proof.runs({**there, **otherwise}, "0.2.21"))


class Breaking(unittest.TestCase):
    def test_only_the_named_version_of_that_computer_is_broken(self):
        computer = proof.Computer("desk")
        self.addCleanup(shutil.rmtree, computer.root)
        kept = computer.root / "kept"
        kept.write_text("works")
        for name in ("0.2.20", "0.2.21-b62a34cdc1b8"):
            programs = computer.versions / name / "bin"
            programs.mkdir(parents=True)
            os.link(kept, programs / "cagentsd")
        proof.break_program(computer, "0.2.21")
        with self.assertRaises(proof.Failed):
            proof.starts_of(computer)
        self.assertIn("made to fail", (computer.versions / "0.2.21-b62a34cdc1b8/bin/cagentsd").read_text())
        self.assertEqual((computer.versions / "0.2.20/bin/cagentsd").read_text(), "works")
        self.assertEqual(kept.read_text(), "works")
        self.assertEqual(subprocess.run([computer.versions / "0.2.21-b62a34cdc1b8/bin/cagentsd"], check=False,
                                        stderr=subprocess.DEVNULL).returncode, 1)
        self.assertEqual(proof.starts_of(computer), 1)
        with self.assertRaises(proof.Failed):
            proof.break_program(computer, "0.2.2")


class Links(unittest.TestCase):
    def test_a_computer_lists_the_others(self):
        computers = [proof.Computer(name) for name in proof.NAMES]
        for computer in computers:
            self.addCleanup(shutil.rmtree, computer.root)
        desk, *others = computers
        desk.meet(others, {other.name: {"HOME": str(other.home)} for other in others})
        reached = json.loads((desk.root / "computers.json").read_text())
        listed = json.loads((desk.home / ".config/cagents/devices.json").read_text())["devices"]
        self.assertEqual([it["name"] for it in listed], ["laptop", "server"])
        self.assertEqual([it["host"] for it in listed], list(reached))


if __name__ == "__main__":
    unittest.main()
