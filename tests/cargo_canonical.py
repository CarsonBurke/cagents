#!/usr/bin/python3
"""Qualification of canonical paths and idle target reuse."""

import importlib.machinery
import importlib.util
from contextlib import nullcontext
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import cargo_canonical as canonical
import btrfs_build_space as btrfs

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
        self.space = Mock()
        self.space.extent_writer.side_effect = lambda: nullcontext(self.space.can_share_extents())
        self.space.can_share_extents.return_value = True
        self.enterContext(patch.object(canonical, "Space", return_value=self.space))
        self.enterContext(patch.object(dedupe_slots, "Space", return_value=self.space))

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

        def clone(args, *, timeout):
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

        def clone(args, *, timeout):
            shutil.copytree(args[-2], args[-1])

        def fail(args, *, timeout):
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

    def test_repository_cargo_config_is_part_of_the_donor_receipt(self):
        donor, receiver = self.slot(0, "same"), self.slot(1, "same")
        paths = {}
        for slot in (donor, receiver):
            paths[slot] = path = slot / "src/.cargo/config.toml"
            path.parent.mkdir()
            path.write_text("[build]\njobs = 2\n")
        sources = {b"lib.rs": "same"}
        canonical.publish(donor, canonical.manifest(donor / "src", sources), "lane", {})
        paths[receiver].write_text("[build]\njobs = 3\n")
        clone = Mock()
        self.assertIsNone(canonical.seed(receiver, canonical.manifest(receiver / "src", sources),
                                         "lane", copy=clone))
        clone.assert_not_called()

    def test_seed_shares_one_copy_budget_across_all_donors(self):
        receiver = self.slot(0, "same")
        sources = {b"lib.rs": "same"}
        for index in (1, 2, 3):
            donor = self.slot(index, "same")
            canonical.publish(donor, canonical.manifest(donor / "src", sources), "lane", {})
        elapsed, budgets = 0, []

        def copy(args, *, timeout):
            nonlocal elapsed
            budgets.append(timeout)
            elapsed += min(37, timeout)
            raise subprocess.TimeoutExpired(args, timeout)

        with patch.object(canonical.time, "monotonic", side_effect=lambda: elapsed):
            current = canonical.manifest(receiver / "src", sources)
            self.assertIsNone(canonical.seed(receiver, current, "lane", copy=copy))
        self.assertEqual(budgets, [60, 23])

    def test_metadata_guard_blocks_publication_seeding_and_dedupe(self):
        donor, receiver = self.slot(0, "same"), self.slot(1, "same")
        for slot in (donor, receiver):
            deps = slot / "src/target/debug/deps"
            deps.mkdir(parents=True)
            (deps / "library.rmeta").write_bytes(b"same")
        sources = {b"lib.rs": "same"}
        receipt = canonical.publish(donor, canonical.manifest(donor / "src", sources), "lane", {})
        self.space.can_share_extents.return_value = False
        copy = Mock()
        self.assertFalse(canonical.publish_snapshot(donor, receipt, floor=0, copy=copy))
        self.assertIsNone(canonical.seed(receiver, canonical.manifest(receiver / "src", sources),
                                         "lane", copy=copy))
        copy.assert_not_called()
        with patch.object(dedupe_slots, "dedupe") as dedupe:
            report = dedupe_slots.run(self.root, 4, time.monotonic() + 10, True)
        self.assertTrue(report["metadata_guarded"])
        self.assertEqual(report["compared_bytes"], 0)
        dedupe.assert_not_called()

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

    def test_dedupe_does_not_share_a_file_in_pieces(self):
        for index in (0, 1):
            directory = self.slot(index, "same") / canonical.TARGET / "debug/deps"
            directory.mkdir(parents=True)
            (directory / "library.rmeta").write_bytes(b"same")
        with patch.object(dedupe_slots, "MAX_RANGE", 2), patch.object(dedupe_slots, "dedupe") as share:
            report = dedupe_slots.run(self.root, 10, time.monotonic() + 10, True)
        self.assertEqual(report["oversize_groups"], 1)
        self.assertEqual(report["compared_bytes"], 0)
        share.assert_not_called()


class BtrfsSpace(unittest.TestCase):
    def test_dup_metadata_reservations_and_device_slack_both_matter(self):
        directory = tempfile.TemporaryDirectory(prefix="btrfs-counters-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        metadata = root / "allocation/metadata"
        metadata.mkdir(parents=True)
        counters = {
            "total_bytes": 35 * btrfs.GIB, "bytes_used": 28 * btrfs.GIB,
            "bytes_reserved": 0, "bytes_pinned": 0, "bytes_may_use": 2 * btrfs.GIB,
            "bytes_readonly": 0, "bytes_zone_unusable": 0,
            "chunk_size": btrfs.GIB, "disk_total": 70 * btrfs.GIB,
        }
        for key, value in counters.items():
            (metadata / key).write_text(str(value))
        with patch.object(btrfs, "is_btrfs", return_value=True), \
                patch.object(btrfs, "filesystem_info", return_value=root), \
                patch.object(btrfs, "unallocated_device_bytes", return_value=2**20) as device:
            space = btrfs.Space(root)
            self.assertEqual(space.headroom().available, 5 * btrfs.GIB)
            self.assertEqual(space.headroom().chunk, 2 * btrfs.GIB)
            self.assertEqual(space.levels()[0], "ok")
            self.assertFalse(space.can_share_extents())
            device.return_value = 4 * btrfs.GIB
            self.assertTrue(space.can_share_extents())
            device.return_value = 2**20
            (metadata / "bytes_may_use").write_text(str(4 * btrfs.GIB))
            self.assertEqual(space.levels()[0], "pressure")
            self.assertFalse(space.can_share_extents())
            (metadata / "bytes_pinned").write_text(str(2 * btrfs.GIB))
            self.assertEqual(space.levels()[0], "critical")
            (metadata / "bytes_used").unlink()
            self.assertIn("could not be verified", space.levels()[1])
            self.assertFalse(space.can_share_extents())
            (metadata / "bytes_used").write_text(str(10 * btrfs.GIB))
            metadata.rename(root / "allocation/mixed")
            device.return_value = 20 * btrfs.GIB
            self.assertEqual(space.levels()[0], "ok")
            self.assertFalse(space.can_share_extents())

    def test_an_empty_btrfs_can_grow_metadata_for_ordinary_builds(self):
        space = btrfs.Space.__new__(btrfs.Space)
        space.unknown = False
        chunk = 256 * 2**20
        headroom = btrfs.Headroom(chunk, chunk // 2, 20 * btrfs.GIB, 2 * chunk, chunk)
        with patch.object(space, "headroom", return_value=headroom):
            self.assertEqual(space.levels()[0], "ok")
            self.assertFalse(space.can_share_extents())


if __name__ == "__main__":
    unittest.main()
