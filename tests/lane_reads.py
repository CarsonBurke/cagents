#!/usr/bin/python3
"""Check scripts/land-pr's lanes against what the repository's Rust reads outside its own crate, and the
paths that start CI for a pull request against those lanes; compiles nothing."""
import os
from pathlib import Path
import re
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

land = script_loader.load_repo_script(ROOT, "scripts/land-pr", name="land_pr")
contracts = script_loader.load_repo_script(ROOT, "scripts/script-contracts", name="script_contracts", register=False)

# `concat!(env!("CARGO_MANIFEST_DIR"), "/../..")` or `env!("CARGO_MANIFEST_DIR")`,
# then an optional literal `.join("...")`.
MANIFEST_PATH = re.compile(r'(?:concat!\(\s*env!\("CARGO_MANIFEST_DIR"\)\s*,\s*"([^"]*)"\s*\)'
                           r'|env!\("CARGO_MANIFEST_DIR"\))\s*\)?\s*(?:\.join\(\s*"([^"]+)"\s*\))?')

# Read only by an #[ignore]d measurement, which no sentinel lane runs.
UNTESTED_READS = {("cagents-ui", "docs")}


class LaneReads(unittest.TestCase):
    def test_every_read_outside_a_crate_reaches_the_lanes_that_build_its_reader(self):
        # The repository's own include!s, literal manifest-directory paths and
        # build-script scripts, against EXTRA_READS and script_reads.
        packages, lock = land.workspace(ROOT, "HEAD")
        script_readers = land.script_reads.readers(ROOT, "HEAD")
        reach = {lane: land.lane_reach(packages, lock, selection)
                 for lane, selection in land.SENTINEL_LANES.items()}
        directories = {package["directory"]: name for name, package in packages.items()}
        sources = subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z", "crates/*.rs", "vendor/*/build.rs"],
                                 capture_output=True, text=True, check=True).stdout.split("\0")
        reads = []
        for source in filter(None, sources):
            owner = max((directory for directory in directories if source.startswith(directory + "/")),
                        key=len, default=None)
            if owner is None:
                continue
            text = (ROOT / source).read_text(errors="replace")
            # Compiled in, or run by a build script: wherever the package builds.
            built = [os.path.normpath(os.path.join(os.path.dirname(source), path)) for path in
                     re.findall(r'include(?:_str|_bytes)?!\(\s*"([^"]+)"', text)]
            if source.endswith("build.rs"):
                built += re.findall(r'join\("(scripts/[^"]+)"\)', text)
            # Read from the manifest directory as its tests run: where they run.
            # A join of a variable names no file; the root package covers those.
            tested = [os.path.normpath(os.path.join(owner, relative.lstrip("/"), joined))
                      for relative, joined in MANIFEST_PATH.findall(text) if joined or relative.strip("/./")]
            reads += [(directories[owner], path, kind) for kind, paths in (("built", built), ("tested", tested))
                      for path in paths if not path.startswith(owner + "/")]
        self.assertTrue(any(path.startswith("build/") for _, path, _ in reads))
        self.assertIn(("cagents-cli", "install.sh", "tested"), reads)
        for reader, path, kind in reads:
            if (reader, path) in UNTESTED_READS:
                continue
            for lane, reached in reach.items():
                selected = reader in land.SENTINEL_LANES[lane]
                if selected if kind == "tested" else reader in reached:
                    with self.subTest(reader=reader, path=path, lane=lane):
                        self.assertTrue(land.affected(packages, path, script_readers) & reached)

    def starts(self, workflow):
        """Whether a change to a path starts WORKFLOW for a pull request, as GitHub reads its filter."""
        block = re.search(r"^  pull_request:\n(?: +#.*\n)*    paths:\n((?:      (?:- |#).*\n)+)",
                          (ROOT / workflow).read_text(), re.MULTILINE)[1]
        patterns = re.findall(r'^      - "(.*)"$', block, re.MULTILINE)
        self.assertEqual(len(patterns), len(re.findall(r"^      - ", block, re.MULTILINE)))
        # The last pattern that matches a path decides.
        decided = [(not pattern.startswith("!"), contracts.glob_pattern(pattern.removeprefix("!")))
                   for pattern in reversed(patterns)]
        return lambda path: next((starts for starts, glob in decided if glob.fullmatch(path)), False)

    def test_a_change_that_needs_a_pull_requests_rust_lane_starts_their_workflow(self):
        lanes = [lane.strip() for lane in land.RUST_LANES.findall((ROOT / land.RUST_WORKFLOW).read_text())[0].split(",")]
        packages, lock = land.workspace(ROOT, "HEAD")
        script_readers = land.script_reads.readers(ROOT, "HEAD")
        reached = set().union(*(land.lane_reach(packages, lock, land.SENTINEL_LANES[lane]) for lane in lanes))
        starts = self.starts(land.RUST_WORKFLOW)
        unstarted = [path for path in sorted(contracts.tracked_files(ROOT)) if not starts(path)]
        self.assertIn("docs/development.md", unstarted)
        self.assertEqual([path for path in unstarted if path in land.RUST_CI_FILES or land.EVERY_LANE.fullmatch(path)
                          or land.affected(packages, path, script_readers) & reached], [])

    def test_every_change_starts_a_check_for_landing_to_wait_for(self):
        workflows = [str(path.relative_to(ROOT)) for path in (ROOT / ".github/workflows").glob("*.yml")
                     if "\n  pull_request:\n" in path.read_text()]
        self.assertIn(land.RUST_WORKFLOW, workflows)
        started = [self.starts(workflow) for workflow in workflows]
        self.assertEqual([path for path in sorted(contracts.tracked_files(ROOT))
                          if not any(starts(path) for starts in started)], [])


if __name__ == "__main__":
    unittest.main()
