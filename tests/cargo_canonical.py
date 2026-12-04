#!/usr/bin/python3
"""Qualification of canonical paths and idle target reuse."""

import importlib.machinery
import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import cargo_canonical as canonical

loader = importlib.machinery.SourceFileLoader("dedupe_build_slots", str(ROOT / "scripts/dedupe-build-slots"))
spec = importlib.util.spec_from_loader(loader.name, loader)
dedupe_slots = importlib.util.module_from_spec(spec)
loader.exec_module(dedupe_slots)


class CanonicalPaths(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="canonical-cargo-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.alias = Path("/run/user/1000/cb1")

    def slot(self, index, source):
        slot = self.root / f"slot-{index}"
        (slot / canonical.TARGET).mkdir(parents=True)
        (slot / "src/lib.rs").write_text(source)
        return slot

    def test_source_settings_targets_and_test_scratch_have_the_same_paths_in_two_slots(self):
        settings = []
        for index in (0, 1):
            slot = self.slot(index, "lib")
            temporary = self.root / f"scratch-{index}"
            namespace = canonical.Namespace(slot, temporary, self.alias, "/usr/bin/bwrap")
            environment = namespace.environment({"TMPDIR": str(temporary),
                                                 "CAGENTS_OFFLOAD_SLOT": str(slot)})
            arguments = namespace.command(["cargo", "check",
                                           f"--manifest-path={slot}/src/Cargo.toml"], slot / "src")
            self.assertIn(str(self.alias / "src"), arguments)
            self.assertEqual(arguments[-1], f"--manifest-path={self.alias}/src/Cargo.toml")
            self.assertEqual(namespace.physical(str(self.alias / "target/debug/deps/example")),
                             str(slot / canonical.TARGET / "debug/deps/example"))
            settings.append(environment)
        self.assertEqual(settings[0], settings[1])

    def test_cold_clone_preserves_unchanged_mtime_and_rebuilds_changed_sources(self):
        donor, receiver = self.slot(0, "old"), self.slot(1, "new")
        for slot in (donor, receiver):
            (slot / "src/Cargo.toml").write_text("manifest")
        stamp = time.time_ns() - 10**9
        os.utime(donor / "src/Cargo.toml", ns=(stamp, stamp))
        artifact = donor / canonical.TARGET / "libexample.rmeta"
        artifact.write_text("built metadata")
        prior = canonical.manifest(donor / "src", {b"Cargo.toml": "same", b"lib.rs": "old"})
        current = canonical.manifest(receiver / "src", {b"Cargo.toml": "same", b"lib.rs": "new"})
        canonical.publish(donor, prior, "lane", {})

        def clone(args, **options):
            self.assertIn("--reflink=always", args)
            shutil.copytree(args[-2], args[-1])

        with patch.object(canonical.subprocess, "run", clone):
            self.assertEqual(canonical.seed(receiver, current, "lane"), "slot-0")
        self.assertEqual((receiver / canonical.TARGET / artifact.name).read_text(), "built metadata")
        self.assertEqual((receiver / "src/Cargo.toml").stat().st_mtime_ns, stamp)
        self.assertGreaterEqual((receiver / "src/lib.rs").stat().st_mtime_ns, current["lib.rs"][1])

    def test_new_source_membership_or_a_manifest_change_refuses_the_seed(self):
        donor, receiver = self.slot(0, "old"), self.slot(1, "new")
        for slot in (donor, receiver):
            (slot / "src/Cargo.toml").write_text("manifest")
        old = canonical.manifest(donor / "src", {b"Cargo.toml": "old", b"lib.rs": "old"})
        canonical.publish(donor, old, "lane", {})
        (receiver / "src/new.rs").write_text("new module")
        added = canonical.manifest(receiver / "src", {b"Cargo.toml": "old", b"lib.rs": "old", b"new.rs": "new"})
        with patch.object(canonical.subprocess, "run", side_effect=AssertionError("unexpected clone")):
            self.assertIsNone(canonical.seed(receiver, added, "lane"))
        changed = canonical.manifest(receiver / "src", {b"Cargo.toml": "new", b"lib.rs": "old"})
        with patch.object(canonical.subprocess, "run", side_effect=AssertionError("unexpected clone")):
            self.assertIsNone(canonical.seed(receiver, changed, "lane"))

    def test_snapshot_seeds_while_its_original_slot_is_building(self):
        donor, receiver = self.slot(0, "same"), self.slot(1, "same")
        product = donor / canonical.TARGET / "libexample.rmeta"
        product.write_text("built metadata")
        prior = canonical.manifest(donor / "src", {b"lib.rs": "same"})
        current = canonical.manifest(receiver / "src", {b"lib.rs": "same"})
        receipt = canonical.publish(donor, prior, "full-lane", {}, group="metadata")

        def clone(args):
            self.assertIn("--reflink=always", args)
            shutil.copytree(args[-2], args[-1])

        with canonical.idle_slot(donor) as held:
            self.assertTrue(held)
            self.assertTrue(canonical.publish_snapshot(donor, receipt, floor=0, copy=clone))
            product.write_text("next build")
            self.assertIsNone(canonical.seed(receiver, current, "package", group="linked", copy=clone))
            local = receiver / canonical.TARGET / "local.rmeta"
            local.write_text("receiver's warm output")
            self.assertIsNone(canonical.seed(receiver, current, "package", group="metadata",
                                             replace=True, copy=clone))
            self.assertEqual(local.read_text(), "receiver's warm output")
            local.unlink()
            self.assertEqual(canonical.seed(receiver, current, "package", group="metadata", copy=clone),
                             canonical.SNAPSHOT)
        self.assertEqual((receiver / canonical.TARGET / product.name).read_text(), "built metadata")
        self.assertEqual((receiver / "src/lib.rs").stat().st_mtime_ns, prior["lib.rs"][1])

    def test_snapshot_retains_last_complete_publish_and_can_be_reclaimed(self):
        donor = self.slot(0, "same")
        source = canonical.manifest(donor / "src", {b"lib.rs": "same"})
        receipt = canonical.publish(donor, source, "lane", {})
        snapshot = self.root / canonical.SNAPSHOT

        def clone(args):
            shutil.copytree(args[-2], args[-1])

        def fail(args):
            Path(args[-1]).mkdir()
            raise subprocess.TimeoutExpired(args, 60)

        self.assertFalse(canonical.publish_snapshot(donor, receipt, floor=2**90, copy=fail))
        self.assertTrue(canonical.publish_snapshot(donor, receipt, floor=0, copy=clone))
        self.assertFalse(canonical.publish_snapshot(donor, receipt, floor=0, copy=fail))
        attempt = self.root / (canonical.SNAPSHOT + ".attempt")
        os.utime(attempt, ns=(0, 0))
        update = canonical.publish(donor, source, "another-lane", receipt)
        with self.assertRaises(subprocess.TimeoutExpired):
            canonical.publish_snapshot(donor, update, floor=0, copy=fail)
        self.assertEqual(canonical.read_baseline(snapshot), receipt)
        self.assertFalse(canonical.publish_snapshot(donor, update, floor=0, copy=fail))
        with canonical.snapshot_lock(self.root) as held:
            self.assertTrue(held)
            canonical.retire_snapshot(self.root)
            self.assertTrue(snapshot.is_dir())
        canonical.retire_snapshot(self.root)
        self.assertFalse(snapshot.exists())
        self.assertEqual(len(list((self.root / "evicted").iterdir())), 1)

    def test_noncanonical_target_is_invisible_to_the_seed(self):
        slot = self.slot(0, "unchanged")
        path = slot / "src/target/debug"
        path.mkdir()
        (path / "legacy.rlib").write_text("old")
        self.assertEqual(list((slot / canonical.TARGET).iterdir()), [])
        self.assertEqual((path / "legacy.rlib").read_text(), "old")

    def test_receipt_requires_symlink_targets_to_be_sealed(self):
        slot = self.slot(0, "same")
        source = slot / "src"
        (source / "linked.rs").symlink_to("lib.rs")
        with self.assertRaisesRegex(ValueError, "leaves sealed inputs"):
            canonical.manifest(source, {b"linked.rs": "l:lib.rs"})
        with_both = canonical.manifest(source, {b"linked.rs": "l:lib.rs", b"lib.rs": "same"})
        self.assertEqual(with_both["linked.rs"][0], "l:lib.rs")

    def test_dedupe_checks_regular_files_and_uses_the_filesystems_comparison(self):
        left, right = self.root / "a", self.root / "b"
        left.write_bytes(b"same")
        right.write_bytes(b"same")

        def ioctl(source, code, request, write_back):
            self.assertEqual(code, dedupe_slots.FIDEDUPERANGE)
            self.assertTrue(write_back)
            self.assertEqual(dedupe_slots.HEADER.unpack_from(request), (0, 4, 1, 0, 0))
            offset = dedupe_slots.HEADER.size
            destination, _, _, _, _ = dedupe_slots.DESTINATION.unpack_from(request, offset)
            self.assertNotEqual(source, destination)
            dedupe_slots.DESTINATION.pack_into(request, offset, destination, 0, 4, 0, 0)

        with patch.object(dedupe_slots.fcntl, "ioctl", ioctl):
            self.assertEqual(dedupe_slots.dedupe(left, right, 4), 4)
            self.assertEqual(dedupe_slots.dedupe(left, left, 4), 0)

    def test_dedupe_budget_does_not_read_a_leased_slot(self):
        slots = [self.slot(index, "same") for index in range(3)]
        for slot in slots:
            dependencies = slot / canonical.TARGET / "debug/deps"
            dependencies.mkdir(parents=True)
            (dependencies / "library.rmeta").write_bytes(b"same")
        with canonical.idle_slot(slots[2]) as held, patch.object(dedupe_slots, "dedupe", return_value=4) as compare:
            self.assertTrue(held)
            report = dedupe_slots.run(self.root, 4, time.monotonic() + 10, True)
        self.assertEqual(report["busy_slots"], 1)
        self.assertEqual(report["compared_bytes"], 4)
        self.assertEqual(report["shared_bytes"], 4)
        compare.assert_called_once()


if __name__ == "__main__":
    unittest.main()
