#!/usr/bin/python3
"""Contract tests for scripts/lane_manifest.py as the single lane source of truth."""

from __future__ import annotations

import importlib.machinery
import importlib.util
from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import lane_manifest  # noqa: E402


def load_script(name: str, relative: str):
    loader = importlib.machinery.SourceFileLoader(name, str(ROOT / relative))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


class LaneManifestTests(unittest.TestCase):
    def test_parses_all_mise_lanes_with_locked_packages(self):
        lanes = lane_manifest.load_lanes(ROOT)
        for required in ("cli", "host", "ui", "editor", "dictate", "cef", "transcript"):
            self.assertIn(required, lanes)
            self.assertTrue(lanes[required].locked, required)
            self.assertTrue(lanes[required].packages, required)

    def test_sentinel_lanes_are_derived_from_mise_manifest(self):
        sentinel = load_script("main_build_sentinel_manifest", "scripts/main-build-sentinel")
        self.assertEqual(sentinel.LANES, lane_manifest.sentinel_check_lanes(ROOT))
        self.assertEqual(sentinel.TEST_LANES, lane_manifest.sentinel_test_lanes(ROOT))
        self.assertNotIn("ghostty-vt", sentinel.LANES["daemon"])
        self.assertNotIn("ghostty-vt-sys", sentinel.LANES["daemon"])
        self.assertIn("cagents-ui/browser-protocol-fixture", sentinel.TEST_LANES["ui"][-1])

    def test_check_lane_isolation_and_test_lib_reference_known_manifest_lanes(self):
        lanes = lane_manifest.load_lanes(ROOT)
        isolation = load_script("check_lane_isolation_manifest", "scripts/check-lane-isolation")
        test_lib = load_script("test_lib_manifest", "scripts/test-lib")
        self.assertLessEqual(set(isolation.FORBIDDEN), set(lanes))
        self.assertLessEqual(set(test_lib.CHECKED_AS.values()), set(lanes))

    def test_missing_lane_raises_clear_error(self):
        with tempfile.TemporaryDirectory(prefix="lane-manifest-") as temp:
            root = Path(temp)
            (root / "mise.toml").write_text('[vars]\ncli = "--locked --package cagents"\n')
            with self.assertRaisesRegex(KeyError, "mise.toml has no lane host"):
                lane_manifest.lane_arguments(root, ["cli", "host"])


if __name__ == "__main__":
    unittest.main()
