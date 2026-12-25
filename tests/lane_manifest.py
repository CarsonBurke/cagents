#!/usr/bin/python3
"""Contract tests for scripts/lane_manifest.py as the single lane source of truth."""

from __future__ import annotations

from pathlib import Path
import shlex
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import lane_manifest  # noqa: E402
import script_loader  # noqa: E402


def load_script(name: str, relative: str):
    return script_loader.load_repo_script(ROOT, relative, name=name, register=False)


class LaneManifestTests(unittest.TestCase):
    def test_parses_all_mise_lanes_with_locked_packages(self):
        lanes = lane_manifest.load_lanes(ROOT)
        for required in ("cli", "host", "ui", "editor", "dictate", "cef", "transcript"):
            self.assertIn(required, lanes)
            self.assertTrue(lanes[required].locked, required)
            self.assertTrue(lanes[required].packages, required)

    def test_the_ui_tests_have_the_main_threads_stack_however_they_run(self):
        task = tomllib.loads((ROOT / "mise.toml").read_text())["tasks"]["test:ui"]
        self.assertEqual(task["env"], {"RUST_MIN_STACK": str(lane_manifest.WINDOW_STACK)})

    def test_sentinel_lanes_are_derived_from_mise_manifest(self):
        sentinel = load_script("main_build_sentinel_manifest", "scripts/main-build-sentinel")
        self.assertEqual(sentinel.LANES, lane_manifest.sentinel_check_lanes(ROOT))
        self.assertEqual(sentinel.TEST_LANES, lane_manifest.sentinel_test_lanes(ROOT))
        self.assertNotIn("ghostty-vt", sentinel.LANES["daemon"])
        self.assertNotIn("ghostty-vt-sys", sentinel.LANES["daemon"])
        self.assertIn("cagents-ui/browser-protocol-fixture", sentinel.TEST_LANES["ui"][-1])

    def test_githubs_lanes_check_what_the_sentinel_leaves_to_them(self):
        # The sentinel runs none of these lanes on main itself, so a lane, package
        # or feature that GitHub's runs lack is checked nowhere.
        ci = load_script("rust_ci_manifest", "scripts/rust-ci")
        sentinel = load_script("main_build_sentinel_github", "scripts/main-build-sentinel")
        self.assertEqual(sentinel.GITHUB_LANES, lane_manifest.GITHUB_LANES)
        self.assertEqual(ci.LANES, lane_manifest.GITHUB_LANES)
        workflow = (ROOT / ".github/workflows/rust.yml").read_text()
        self.assertIn(f"        lane: [{', '.join(lane_manifest.GITHUB_LANES)}]\n", workflow)
        lanes = lane_manifest.load_lanes(ROOT)
        tested = lane_manifest.sentinel_test_lanes(ROOT)

        def features(lane):
            return {feature.rpartition("/")[2] for feature in lane.features}

        for name in lane_manifest.GITHUB_LANES:
            with self.subTest(lane=name):
                command = ci.lane_command(ROOT, name)
                github = lane_manifest.parse_lane(name, shlex.join(command))
                here = lane_manifest.parse_lane(name, shlex.join(tested[name]))
                self.assertLessEqual({*here.packages, *lanes[name].packages}, set(github.packages))
                self.assertLessEqual(features(here), features(github))
                self.assertIn("--all-targets", command)
        # Test code behind an opt-in feature compiles in no other lane.
        self.assertEqual(ci.FEATURES, {"ui": "cagents-ui/measurements,cagents-ui/browser-protocol-fixture",
                                       "host": "cagents-host/qualification"})

    def test_check_lane_isolation_and_test_lib_reference_known_manifest_lanes(self):
        lanes = lane_manifest.load_lanes(ROOT)
        manifests = lane_manifest.workspace_package_manifests(ROOT)
        isolation = load_script("check_lane_isolation_manifest", "scripts/check-lane-isolation")
        test_lib = load_script("test_lib_manifest", "scripts/test-lib")
        self.assertLessEqual(set(isolation.FORBIDDEN), set(lanes))
        for group, (lane_names, library_names) in isolation.SHARED_LIBRARY.items():
            self.assertLessEqual(set(lane_names), set(lanes), group)
            self.assertLessEqual({*library_names, isolation.OWN_TESTS[group]}, set(test_lib.LANES), group)
        self.assertEqual(set(test_lib.LANES), set(test_lib.CHECKED_AS))
        self.assertLessEqual(set(test_lib.CHECKED_AS.values()), set(lanes))
        for lane_name, (package, manifest_path, _features) in test_lib.LANES.items():
            self.assertIn(package, manifests, lane_name)
            self.assertEqual(manifest_path.resolve(), manifests[package], lane_name)
            checked_lane = test_lib.CHECKED_AS[lane_name]
            self.assertIn(
                package,
                lanes[checked_lane].packages,
                f"test-lib lane {lane_name!r} checks as {checked_lane!r} which omits {package!r}",
            )

    def test_missing_lane_raises_clear_error(self):
        with tempfile.TemporaryDirectory(prefix="lane-manifest-") as temp:
            root = Path(temp)
            (root / "mise.toml").write_text('[vars]\ncli = "--locked --package cagents"\n')
            with self.assertRaisesRegex(KeyError, "mise.toml has no lane host"):
                lane_manifest.lane_arguments(root, ["cli", "host"])


if __name__ == "__main__":
    unittest.main()
