#!/usr/bin/env python3
"""Exercise scripts/prebuild-release against a private repository whose
commits carry stand-in build scripts, a private store and sentinel state, and
stand-in memory, pressure and lock readings. Nothing builds, and the host's
user manager is never asked."""

import contextlib
import fcntl
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

prebuild = script_loader.load_repo_script(ROOT, "scripts/prebuild-release", name="prebuild_release")

# Bounds only a hang.
HANG_GUARD = 60

GATE = """#!/bin/sh
# As the gate's exec: runs the command within the build's shares, once
# admitted after PREBUILD_GATE_WAIT seconds when that is set.
[ "$1" = exec ] || exit 99
shift
if [ -n "${PREBUILD_GATE_WAIT:-}" ]; then
    echo "cargo-gate: waiting for 2 of the 6 build memory shares on fixture; the others are in use"
    sleep "$PREBUILD_GATE_WAIT"
fi
exec "$@"
"""

# Records how it was run, then makes a bundle as build-release-linux would,
# after waiting for its release file when PREBUILD_HOLD is set.
BUILDER = r"""#!/bin/bash
set -euo pipefail
while (($#)); do
    case $1 in --ref) ref=$2; shift 2 ;; --output) out=$2; shift 2 ;; --notes) notes=$2; shift 2 ;; *) shift ;; esac
done
printf '%s\n' "$(git rev-parse HEAD) $ref ${CAGENTS_BUILD_IDLE:-normal} ${CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS:-unbounded} $CAGENTS_RELEASE_CACHE $CAGENTS_RELEASE_SMOKE_CACHE" \
    >> "$PREBUILD_FIXTURE/builds"
if [[ -n ${PREBUILD_HOLD:-} ]]; then
    trap 'touch "$PREBUILD_FIXTURE/stopped-$ref"; exit 143' TERM
    touch "$PREBUILD_FIXTURE/started-$ref"
    while [[ ! -e $PREBUILD_FIXTURE/release-$ref ]]; do sleep 0.02; done
fi
if [[ -e $PREBUILD_FIXTURE/admission ]]; then
    echo 'cargo-gate: build admission timed out'
    exit 124
fi
if [[ -e $PREBUILD_FIXTURE/smoke-hangs ]]; then
    echo 'smoke check timed out'
    exit 124
fi
if [[ -e $PREBUILD_FIXTURE/fail ]]; then
    rm -f "$PREBUILD_FIXTURE/fail-once"
    echo 'the build broke'
    exit 3
fi
[[ -s $notes ]]
mkdir -p "$out"
printf 'archive\n' > "$out/cagents-0.2.4-x86_64-unknown-linux-gnu.tar.gz"
if [[ -e $PREBUILD_FIXTURE/other-commit ]]; then ref=0000000000000000000000000000000000000000; fi
printf '{"version":"0.2.4","source_commit":"%s","protocol":9,"assets":{"cagents-0.2.4-x86_64-unknown-linux-gnu.tar.gz":{"size":8}}}\n' "$ref" > "$out/release-metadata.json"
if [[ -e $PREBUILD_FIXTURE/missing-asset ]]; then rm "$out/cagents-0.2.4-x86_64-unknown-linux-gnu.tar.gz"; fi
exit 0
"""


class Prebuild(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="cagents-prebuild-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.repository = self.root / "repository"
        (self.repository / "scripts").mkdir(parents=True)
        (self.repository / ".gitignore").write_text(".worktrees/\n")
        (self.repository / "scripts/cargo-gate").write_text(GATE)
        (self.repository / "scripts/build-release-linux").write_text(BUILDER)
        for script in ("cargo-gate", "build-release-linux"):
            (self.repository / "scripts" / script).chmod(0o755)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "user.name", "fixture")
        self.first = self.commit("first")
        self.store = prebuild.Store(self.root / "store")
        self.sentinel = self.root / "sentinel"
        (self.sentinel / "verdicts").mkdir(parents=True)
        self.cache = self.root / "cache"
        self.proc = self.root / "proc"
        (self.proc / "pressure").mkdir(parents=True)
        self.memory(32)
        (self.proc / "pressure/memory").write_text(
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n")
        # The host's own lock table: a waiter below takes a real lock.
        (self.proc / "locks").symlink_to("/proc/locks")
        self.holders = []
        self.addCleanup(self.release_waiters)
        self.lock = self.root / "cargo.lock"
        Path(f"{self.lock}.queue").touch()
        bin_directory = self.root / "bin"
        bin_directory.mkdir()
        (bin_directory / "systemctl").write_text(
            f"#!/bin/sh\necho \"$*\" >> {self.root / 'systemctl'}\n")
        (bin_directory / "systemctl").chmod(0o755)
        environment = patch.dict(os.environ, {
            "PREBUILD_FIXTURE": str(self.root), "CAGENTS_PREBUILD_PROC": str(self.proc),
            "CAGENTS_BUILD_LOCK": str(self.lock), "PATH": f"{bin_directory}:{os.environ['PATH']}"})
        environment.start()
        self.addCleanup(environment.stop)
        # The caller's own build admission, which every build here would record.
        for name in ("CAGENTS_BUILD_IDLE", "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS"):
            os.environ.pop(name, None)
        hand_over_patch = patch.object(prebuild, "hand_over", lambda *_: None)
        hand_over_patch.start()
        self.addCleanup(hand_over_patch.stop)
        for name, value in (("WATCH_SECONDS", 0.05), ("GRACE_SECONDS", 10), ("BACKOFF_SECONDS", 600),
                            ("SMOKE_CACHE", self.root / "smoke-cache")):
            patcher = patch.object(prebuild, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.pauses = []

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repository), *args], check=True, text=True,
                              capture_output=True).stdout.strip()

    def commit(self, message):
        self.git("add", ".")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def memory(self, gib):
        (self.proc / "meminfo").write_text(f"MemTotal: 48000000 kB\nMemAvailable: {int(gib * 2**20)} kB\n")

    def compiled(self, sha):
        (self.sentinel / "state.json").write_text(json.dumps({"compiled": sha, "checked": sha}))

    def verdict(self, sha, passed, hours=0):
        (self.sentinel / "verdicts" / f"{sha}.json").write_text(
            json.dumps({"sha": sha, "passed": passed, "finished": time.time() - hours * 3600}))

    def github(self, **results):
        (self.sentinel / "github-runs.json").write_text(json.dumps(
            {"rust": {sha: {"number": 1, "result": result} for sha, result in results.items()}}))

    def version(self, value):
        (self.repository / "Cargo.toml").write_text(f'[package]\nname = "cagents"\nversion = "{value}"\n')

    def waiter(self):
        """A build waiting for shares, holding the gate's queue lock in a
        process of its own, as the host's lock table then shows."""
        holder = subprocess.Popen(
            [sys.executable, "-c", "import fcntl, sys; f = open(sys.argv[1], 'a'); "
             "fcntl.flock(f, fcntl.LOCK_EX); print('held', flush=True); sys.stdin.read()", f"{self.lock}.queue"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.holders.append(holder)
        self.assertEqual(holder.stdout.readline(), "held\n")

    def release_waiters(self):
        for holder in self.holders:
            holder.stdin.close()
            holder.wait(HANG_GUARD)
        self.holders = []

    def builds(self):
        path = self.root / "builds"
        return [line.split() for line in path.read_text().splitlines()] if path.exists() else []

    def pause(self, seconds):
        """Ends the run where it would wait: the test then looks at what it did."""
        self.pauses.append(seconds)
        raise Waited

    def run_once(self, keep=3):
        with patch.object(prebuild, "pause", self.pause):
            try:
                return prebuild.run(self.repository, self.store, self.sentinel, self.cache, keep)
            except Waited:
                return "waited"

    def start(self, keep=3):
        """Runs the service in a thread, for what changes while it builds."""
        outcome = []
        thread = threading.Thread(target=lambda: outcome.append(self.run_once(keep)), daemon=True)
        thread.start()
        return thread, outcome

    def wait_for(self, predicate, label):
        deadline = time.monotonic() + HANG_GUARD
        while not predicate():
            if time.monotonic() > deadline:
                self.fail(f"timed out waiting for {label}")
            time.sleep(0.01)

    def test_the_compiled_commit_is_bundled_in_the_background_by_its_own_scripts(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [[self.first, self.first, "1", "10", str(self.cache),
                                          str(self.root / "smoke-cache")]])
        bundle = self.store.bundle(self.first)
        bundled = json.loads((bundle / "bundle.json").read_text())
        self.assertEqual((bundled["sha"], bundled["version"], bundled["protocol"], bundled["priority"]),
                         (self.first, "0.2.4", 9, "background"))
        self.assertTrue((bundle / "dist/cagents-0.2.4-x86_64-unknown-linux-gnu.tar.gz").is_file())
        self.assertTrue((bundle / "build.log").is_file())
        self.assertEqual(list(self.store.bundles.glob(".*")), [])
        self.assertEqual(self.store.root.stat().st_mode & 0o777, 0o700)
        # Bundled once: the next run has nothing to do.
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(len(self.builds()), 1)

    def test_a_commit_whose_tests_failed_is_not_bundled_but_one_still_testing_is(self):
        self.compiled(self.first)
        self.verdict(self.first, False)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])
        self.verdict(self.first, True)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(len(self.builds()), 1)

    def test_failed_tip_falls_back_to_the_newest_passing_commit_of_its_version(self):
        self.version("0.2.4")
        older = self.commit("earlier passing commit")
        passing = self.commit("newest passing commit")
        # An on-demand verdict from a branch merged into main is insufficient.
        self.git("switch", "-qc", "fixture-branch")
        side = self.commit("passing branch commit")
        self.git("switch", "-q", "main")
        self.git("merge", "-q", "--no-ff", "fixture-branch", "-m", "passing code merged")
        tip = self.commit("failing tip")
        for sha in (passing, side, older):
            self.verdict(sha, True)
        self.compiled(tip)
        self.verdict(tip, False)
        with patch.object(prebuild, "pause", self.pause), self.assertRaises(Waited):
            prebuild.wait(self.repository, self.store, self.sentinel, passing, timeout=None)
        self.assertIn(f"start --no-block {prebuild.SERVICE}", (self.root / "systemctl").read_text())
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [passing])

        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            prebuild.status(self.repository, self.store, self.sentinel, as_json=True)
        self.assertEqual(json.loads(output.getvalue())["target"], passing)
        self.assertEqual(prebuild.wait(self.repository, self.store, self.sentinel, passing, timeout=0), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [passing])

    def test_a_tip_whose_github_run_failed_waits_for_that_run_to_start_again(self):
        self.version("0.2.4")
        passing = self.commit("passing commit")
        self.verdict(passing, True)
        tip = self.commit("tip GitHub found failing")
        self.compiled(tip)
        self.github(**{tip: "failure"})
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [passing])
        # Its second attempt.
        self.github(**{tip: "running"})
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [passing, tip])

    def test_a_request_builds_a_commit_whose_github_run_failed(self):
        self.compiled(self.first)
        self.github(**{self.first: "failure"})
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])
        with patch.object(sys, "argv", [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                                        "--sentinel-state", str(self.sentinel), "request", self.first]):
            self.assertEqual(prebuild.main(), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [self.first])

    def test_a_failed_speculative_bundle_does_not_hide_a_passing_ancestor(self):
        self.version("0.2.4")
        passing = self.commit("passing predecessor")
        self.verdict(passing, True)
        newest_passing = self.commit("unavailable passing predecessor")
        self.verdict(newest_passing, True)
        tip = self.commit("speculative tip")
        self.compiled(tip)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(tip))
        self.store.fail(newest_passing, "build failed")
        self.verdict(tip, False)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [tip, passing])
        self.assertTrue(self.store.built(passing))

    def test_speculative_bundles_leave_a_slot_for_the_tested_candidate(self):
        self.version("0.2.4")
        passing = self.commit("passing release candidate")
        self.compiled(passing)
        self.verdict(passing, True)
        self.assertEqual(self.run_once(keep=2), 0)
        speculative = [self.commit(f"still testing {index}") for index in range(2)]
        for sha in speculative:
            self.compiled(sha)
            self.assertEqual(self.run_once(keep=2), 0)
        self.assertEqual([path.name for path, _ in self.store.kept()], [speculative[-1], passing])
        self.verdict(speculative[-1], False)
        self.assertEqual(self.run_once(keep=2), 0)
        self.assertEqual([build[0] for build in self.builds()], [passing, *speculative])

    def test_fallback_never_selects_a_previous_version_or_a_pending_verdict(self):
        self.version("0.2.3")
        prior = self.commit("passing older version")
        self.verdict(prior, True)
        self.version("0.2.4")
        self.commit("same version still testing")
        tip = self.commit("failing tip of new version")
        self.compiled(tip)
        self.verdict(tip, False)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])

    def test_exact_request_refuses_known_test_failure_and_can_retry_after_verdict_removal(self):
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel)]
        self.verdict(self.first, False)
        for command in ("request", "wait"):
            with patch.object(sys, "argv", [*arguments, command, self.first]):
                self.assertEqual(prebuild.main(), 1)
        self.assertEqual(list(self.store.requests.iterdir()), [])
        self.assertFalse((self.root / "systemctl").exists())
        (self.sentinel / "verdicts" / f"{self.first}.json").unlink()
        with patch.object(sys, "argv", [*arguments, "request", self.first]):
            self.assertEqual(prebuild.main(), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[:3] for build in self.builds()], [[self.first, self.first, "normal"]])
        self.verdict(self.first, False)
        with patch.object(sys, "argv", [*arguments, "wait", self.first]):
            self.assertEqual(prebuild.main(), 1)

    def test_a_commit_of_a_released_version_waits_for_mains_bump(self):
        prebuild.UNRELEASED.clear()
        self.addCleanup(prebuild.UNRELEASED.clear)
        origin = self.root / "origin.git"
        subprocess.run(["git", "init", "-q", "--bare", str(origin)], check=True)
        self.git("remote", "add", "origin", str(origin))
        (self.repository / "Cargo.toml").write_text(
            '[package]\nname = "cagents"\nversion = "0.2.3"\n\n[dependencies]\nx = { version = "1" }\n')
        tagged = self.commit("chore(release): set version 0.2.3")
        self.git("tag", "-a", "v0.2.3", "-m", "v0.2.3")
        self.git("push", "-q", "origin", "main", "v0.2.3")
        self.compiled(tagged)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])
        # Kept in the store: later runs ask origin no more, and say why.
        self.git("remote", "set-url", "origin", str(self.root / "gone.git"))
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            prebuild.status(self.repository, self.store, self.sentinel, as_json=False)
        self.assertIn(f"skipped  {tagged}  0.2.3, released already", output.getvalue())
        self.assertEqual(prebuild.wait(self.repository, self.store, self.sentinel, tagged, timeout=None), 1)
        self.git("remote", "set-url", "origin", str(origin))
        # Requested, it builds all the same.
        with patch.object(sys, "argv", [PROGRAM_PATH, "--repository", str(self.repository),
                                        "--store", str(self.store.root), "request", tagged]):
            prebuild.main()
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(len(self.builds()), 1)
        (self.repository / "Cargo.toml").write_text('[package]\nname = "cagents"\nversion = "0.2.4"\n')
        bump = self.commit("chore(release): start 0.2.4 after v0.2.3")
        self.compiled(bump)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[0] for build in self.builds()], [tagged, bump])

    def test_a_failed_build_is_recorded_with_its_log_and_tried_once_more_an_hour_later(self):
        self.compiled(self.first)
        (self.root / "fail").touch()
        self.assertEqual(self.run_once(), 0)
        failure = json.loads((self.store.failures / f"{self.first}.json").read_text())
        self.assertIn("status 3", failure["status"])
        self.assertIn("the build broke", (self.store.failures / f"{self.first}.log").read_text())
        self.assertFalse(self.store.built(self.first))
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(len(self.builds()), 1)
        for attempts in (2, 2):
            failure["failed_at"] -= prebuild.RETRY_FAILED_SECONDS + 1
            (self.store.failures / f"{self.first}.json").write_text(json.dumps(failure))
            self.assertEqual(self.run_once(), 0)
            failure = json.loads((self.store.failures / f"{self.first}.json").read_text())
            self.assertEqual(failure["attempts"], attempts)
        # The second failure is final.
        self.assertEqual(len(self.builds()), 2)

    def test_idle_maintenance_trims_only_owned_failure_logs(self):
        self.store.prepare()
        self.verdict(self.first, True)
        verdict = self.sentinel / "verdicts" / f"{self.first}.json"
        now = time.time()

        def failed_log(digit, size, age):
            log = self.store.failures / f"{digit * 40}.log"
            log.write_bytes(b"x" * size)
            os.utime(log, (now - age, now - age))
            return log

        expired = failed_log("0", 1, prebuild.FAILURE_LOG_SECONDS + 1)
        failure_record = expired.with_suffix(".json")
        failure_record.write_text('{"attempts": 2, "log_tail": "details"}\n')
        over_count = failed_log("1", 0, 40)
        over_budget = failed_log("2", 5, 15)
        recent = failed_log("3", 3, 20)
        newest = failed_log("4", 3, 10)
        outside = self.root / "outside.log"
        outside.write_text("outside log")
        symlink = self.store.failures / ("5" * 40 + ".log")
        symlink.symlink_to(outside)
        hardlink = self.store.failures / ("6" * 40 + ".log")
        hardlink.hardlink_to(outside)
        unrelated = self.store.failures / "notes.log"
        unrelated.write_text("operator notes")

        recorded = verdict.read_text()
        with patch.multiple(prebuild, FAILURE_LOG_BYTES=7, FAILURE_LOG_COUNT=2):
            self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds(), [])
        self.assertFalse(expired.exists())
        self.assertFalse(over_budget.exists())
        self.assertFalse(over_count.exists())
        self.assertEqual(recent.read_bytes(), b"xxx")
        self.assertEqual(newest.read_bytes(), b"xxx")
        self.assertEqual(json.loads(failure_record.read_text()), {"attempts": 2, "log_tail": "details"})
        self.assertEqual(verdict.read_text(), recorded)
        self.assertEqual(symlink.readlink(), outside)
        self.assertEqual(hardlink.stat().st_ino, outside.stat().st_ino)
        self.assertEqual(outside.read_text(), "outside log")
        self.assertEqual(unrelated.read_text(), "operator notes")

    def test_a_failure_over_the_budget_keeps_a_bounded_unicode_tail_and_retry_state(self):
        self.store.prepare()
        build_log = self.root / "build.log"
        tail = "\U0001f642" * prebuild.FAILURE_TAIL_CHARACTERS
        build_log.write_bytes(b"older output\n" + tail.encode())
        with patch.object(prebuild, "FAILURE_LOG_BYTES", 128):
            self.store.fail(self.first, "build failed", build_log)
        failure = self.store.failure(self.first)
        self.assertEqual(failure["log_tail"], tail)
        self.assertEqual(failure["attempts"], 1)
        self.assertEqual(self.store.final_failure(self.first), failure)
        self.assertFalse((self.store.failures / f"{self.first}.log").exists())

    def test_a_bundle_naming_another_commit_is_a_failure_not_a_bundle(self):
        self.compiled(self.first)
        (self.root / "other-commit").touch()
        self.assertEqual(self.run_once(), 0)
        self.assertIn("does not name this commit", self.store.failure(self.first)["status"])
        self.assertFalse(self.store.bundle(self.first).exists())
        self.assertEqual(list(self.store.bundles.glob(".*.partial")), [])

    def test_successful_builder_without_a_listed_asset_does_not_publish_a_bundle(self):
        self.compiled(self.first)
        (self.root / "missing-asset").touch()
        self.assertEqual(self.run_once(), 0)
        self.assertFalse(self.store.bundle(self.first).exists())
        self.assertIn("missing release assets", self.store.failure(self.first)["status"])

    def test_incomplete_cached_bundles_are_hidden_and_can_be_requested_again(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        bundle = self.store.bundle(self.first)
        archive = bundle / "dist/cagents-0.2.4-x86_64-unknown-linux-gnu.tar.gz"
        receipt = bundle / "bundle.json"
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel)]
        for damage in ("missing", "truncated", "unreadable receipt"):
            with self.subTest(damage=damage):
                if damage == "missing":
                    archive.unlink()
                elif damage == "truncated":
                    archive.write_bytes(b"short")
                else:
                    receipt.write_text("[")
                with patch.object(sys, "argv", [*arguments, "status", "--json"]), \
                        contextlib.redirect_stdout(io.StringIO()) as output:
                    self.assertEqual(prebuild.main(), 0)
                self.assertEqual(json.loads(output.getvalue())["bundles"], [])
                with patch.object(sys, "argv", [*arguments, "pin", self.first]):
                    self.assertEqual(prebuild.main(), 1)
                with patch.object(sys, "argv", [*arguments, "wait", self.first, "--timeout", "0"]):
                    self.assertEqual(prebuild.main(), 124)
                with patch.object(sys, "argv", [*arguments, "request", self.first]):
                    self.assertEqual(prebuild.main(), 0)
                self.assertEqual(self.store.requested(), [self.first])
                self.assertEqual(self.run_once(), 0)
                with patch.object(sys, "argv", [*arguments, "wait", self.first, "--timeout", "0"]):
                    self.assertEqual(prebuild.main(), 0)
                self.assertEqual(archive.read_bytes(), b"archive\n")
        self.assertEqual([build[2] for build in self.builds()], ["1", "normal", "normal", "normal"])

    def test_an_existing_pin_defers_repair_without_blocking_other_requests(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        second = self.commit("another request")
        bundle = self.store.bundle(self.first)
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel)]
        with patch.object(sys, "argv", [*arguments, "pin", self.first]):
            self.assertEqual(prebuild.main(), 0)
        (bundle / "dist/release-metadata.json").unlink()
        for sha in (self.first, second):
            with patch.object(sys, "argv", [*arguments, "request", sha]):
                self.assertEqual(prebuild.main(), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue((bundle / "pinned").exists())
        self.assertEqual(self.store.requested(), [self.first])
        self.assertEqual([build[1] for build in self.builds()], [self.first, second])
        with patch.object(sys, "argv", [*arguments, "unpin", self.first]):
            self.assertEqual(prebuild.main(), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(self.first))
        self.assertEqual([build[1] for build in self.builds()], [self.first, second, self.first])

    def test_an_incomplete_bundle_a_crash_left_is_replaced_and_stale_cache_runs_cleared(self):
        self.compiled(self.first)
        self.store.prepare()
        (self.store.bundle(self.first) / "dist").mkdir(parents=True)
        self.cache.mkdir(mode=0o700)
        (self.cache / ".cagents-release-cache").write_text(
            "cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.17.1 "
            "242cd8898b33ea806ef5f13b1076ed7c76f9f989d18384452f7166692438ff1a\n"
        )
        stale = self.cache / "run.ABC123"
        stale.mkdir(mode=0o700)
        (stale / "dist").mkdir()
        unrelated = self.cache / "run.left"
        unrelated.mkdir()
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(self.first))
        self.assertFalse(stale.exists())
        self.assertTrue(unrelated.is_dir())

    def test_a_checkout_removed_by_hand_is_made_again(self):
        checkout = prebuild.prepare_checkout(self.repository, self.first)
        theirs = self.repository / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(theirs))
        shutil.rmtree(theirs)
        shutil.rmtree(checkout)
        self.assertEqual(prebuild.prepare_checkout(self.repository, self.first), checkout)
        self.assertTrue((checkout / ".git").exists())
        # Its record may hold the only trace of somebody's staged work.
        self.assertIn(str(theirs), self.git("worktree", "list"))

    def test_historical_builder_recovers_pending_cache_identities(self):
        # This checkout has the earlier build-cache helper. Its builder and
        # smoke preparation require a published identity for a nonempty cache.
        (self.repository / "scripts/release-build-cache").write_text("# Historical helper\n")
        require_published = """\
[[ -s $CAGENTS_RELEASE_CACHE/.cagents-release-cache ]]
[[ ! -e $CAGENTS_RELEASE_CACHE/.cagents-release-cache.pending ]]
[[ -s $CAGENTS_RELEASE_SMOKE_CACHE/.cagents-release-smoke-cache ]]
[[ ! -e $CAGENTS_RELEASE_SMOKE_CACHE/.cagents-release-smoke-cache.pending ]]
"""
        (self.repository / "scripts/build-release-linux").write_text(
            BUILDER.replace("set -euo pipefail\n", "set -euo pipefail\n" + require_published, 1))
        historical = self.commit("historical builder and smoke preparation")

        self.cache = Path(f"cache-{historical[:12]}")
        checkout = prebuild.prepare_checkout(self.repository, historical)
        build_marker = checkout / self.cache / ".cagents-release-cache"
        smoke_marker = prebuild.SMOKE_CACHE / ".cagents-release-smoke-cache"
        for marker, prefix in ((build_marker, "cagents-local-release-v1"),
                               (smoke_marker, "cagents-release-smoke-v6")):
            marker.parent.mkdir(mode=0o700)
            (marker.parent / ".lock").touch(mode=0o600)
            pending = marker.with_name(f"{marker.name}.pending")
            pending.touch(mode=0o600)
            pending.write_text(prefix)

        self.compiled(historical)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(historical))

    def test_it_does_not_start_while_memory_is_short_or_under_pressure_or_a_build_waits(self):
        self.compiled(self.first)
        for prepare in (lambda: self.memory(prebuild.START_GIB - 1),
                        lambda: (self.proc / "pressure/memory").write_text("some avg10=40.00 avg60=0 avg300=0 total=0\n"),
                        self.waiter):
            with self.subTest(prepare=prepare):
                self.setUp_readings()
                prepare()
                self.assertEqual(self.run_once(), "waited")
                self.assertEqual(self.builds(), [])

    def setUp_readings(self):
        self.memory(32)
        (self.proc / "pressure/memory").write_text("some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n")
        self.release_waiters()

    def test_a_build_waiting_for_shares_stops_the_background_build_which_resumes_later(self):
        self.compiled(self.first)
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the build")
            # A build only passing through admission does not stop it; one
            # that keeps waiting does.
            self.waiter()
            thread.join(HANG_GUARD)
        self.assertEqual(outcome, ["waited"])
        self.assertTrue((self.root / f"stopped-{self.first}").exists())
        state = json.loads((self.store.root / "state.json").read_text())
        self.assertIn("waiting for build memory shares", state["stopped"])
        self.assertGreater(state["retry_after"], time.time() + 500)
        self.assertFalse(self.store.built(self.first))
        self.assertIsNone(self.store.failure(self.first))
        # Until the backoff passes it waits, however free the host is.
        self.setUp_readings()
        self.assertEqual(self.run_once(), "waited")
        self.assertEqual(len(self.builds()), 1)
        state["retry_after"] = time.time() - 1
        (self.store.root / "state.json").write_text(json.dumps(state))
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(self.first))
        self.assertEqual(list(self.store.bundles.glob(".*")), [])

    def old_commit(self, message, hours):
        stamp = f"@{int(time.time() - hours * 3600)} +0000"
        with patch.dict(os.environ, GIT_COMMITTER_DATE=stamp, GIT_AUTHOR_DATE=stamp):
            return self.commit(message)

    def health(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            prebuild.status(self.repository, self.store, self.sentinel, as_json=True)
            prebuild.status(self.repository, self.store, self.sentinel, as_json=False)
        report, _, text = output.getvalue().partition("\n}\n")
        report = json.loads(report + "\n}")
        self.assertEqual(text.startswith(f"problem  {report['problem']}\n"), report["problem"] is not None)
        self.assertEqual(report["healthy"] is False, report["problem"] is not None)
        return report["healthy"]

    def problem(self):
        self.assertIs(self.health(), False)
        return prebuild.health(self.repository, self.store, self.sentinel)[1]

    def test_three_commits_failing_since_the_newest_bundle_are_a_problem(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        self.assertIs(self.health(), True)
        # Failing before that bundle, or for their tests, doesn't count.
        built = json.loads((self.store.bundle(self.first) / "bundle.json").read_text())["built_at"]
        for digit, status, failed_at in (("a", "the build broke", built - 1), ("b", "tests failed", built + 1)):
            (self.store.failures / f"{digit * 40}.json").write_text(
                json.dumps({"sha": digit * 40, "status": status, "failed_at": failed_at, "log_tail": ""}))
        (self.root / "fail").touch()
        for index in range(3):
            self.assertIs(self.health(), True)
            sha = self.commit(f"failing {index}")
            self.compiled(sha)
            self.assertEqual(self.run_once(), 0)
        problem = self.problem()
        self.assertIn(f"The newest bundle is {self.first} (0.2.4)", problem)
        self.assertIn(f"most recently {sha}: build-release-linux exited with status 3: the build broke", problem)
        # Failed builds of anything else, once the newest compiled commit is bundled, are not.
        self.compiled(self.first)
        self.assertIs(self.health(), True)
        (self.root / "fail").unlink()
        self.compiled(self.commit("fixed"))
        self.assertEqual(self.run_once(), 0)
        self.assertIs(self.health(), True)

    def test_two_days_of_commits_to_bundle_are_a_problem(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        # However old the bundle, a first newer commit is new.
        bundled = json.loads((self.store.bundle(self.first) / "bundle.json").read_text())
        bundled["built_at"] -= 10 * 24 * 3600
        (self.store.bundle(self.first) / "bundle.json").write_text(json.dumps(bundled))
        self.assertIs(self.health(), True)
        self.compiled(self.old_commit("newer", 47))
        self.assertIs(self.health(), True)
        self.git("reset", "-q", "--hard", self.first)
        self.old_commit("older", 49)
        overdue = self.commit("newest")
        self.compiled(overdue)
        self.assertIn("Main has had commits to bundle since", self.problem())
        # A released version is not bundled again.
        (self.store.root / "released.json").write_text(json.dumps({overdue: "0.2.4"}))
        self.assertIsNone(self.health())
        # The next version's commits are to be bundled from its bump on.
        self.version("0.2.5")
        self.compiled(self.commit("bump"))
        self.assertIsNone(self.health())
        self.git("reset", "-q", "--hard", overdue)
        self.version("0.2.5")
        self.old_commit("bump", 49)
        self.compiled(self.commit("after the bump"))
        self.problem()

    def test_a_main_failing_its_tests_owes_no_bundle(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        failing = self.old_commit("failing", 72)
        self.old_commit("still failing", 60)
        tip = self.old_commit("untested", 50)
        self.compiled(tip)
        self.problem()
        self.verdict(failing, False)
        self.problem()
        self.verdict(tip, False)
        self.assertIsNone(self.health())
        # Each new tip is untested at first, which reports nothing either.
        self.compiled(self.commit("untested too"))
        self.assertIsNone(self.health())

    def test_a_main_failing_on_github_owes_no_bundle(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        tip = self.old_commit("failing", 72)
        self.compiled(tip)
        self.problem()
        self.github(**{tip: "failure"})
        self.assertIsNone(self.health())

    def test_a_tested_commit_owes_a_bundle_whatever_fails_later(self):
        self.compiled(self.first)
        self.assertEqual(self.run_once(), 0)
        tested = self.old_commit("tested", 72)
        self.verdict(self.old_commit("failing", 60), False, hours=59)
        tip = self.commit("failing too")
        self.compiled(tip)
        self.verdict(tip, False)
        self.assertIsNone(self.health())
        # It could be built in place of the failing tip only once it passed.
        self.verdict(tested, True, hours=47)
        self.assertIsNone(self.health())
        self.verdict(tested, True, hours=49)
        self.problem()
        self.compiled(self.commit("untested"))
        self.problem()
        # It is of a version since released.
        self.version("0.2.5")
        self.compiled(self.commit("bump"))
        self.assertIsNone(self.health())

    def test_a_host_that_never_made_a_bundle_says_so(self):
        self.version("0.2.4")
        self.old_commit("start 0.2.4", 49)
        self.compiled(self.commit("new"))
        self.assertIn("There is no bundle. Main has had commits to bundle since", self.problem())

    def test_main_two_hours_without_a_bundle_starves_the_prebuild_which_builds_as_any_other(self):
        old = self.old_commit("old", 3)
        self.compiled(old)
        # No bundle, and its commit is three hours old: starved at once, it
        # builds in the build slice and queues without a deadline.
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["normal", "unbounded"])
        self.assertEqual(json.loads((self.store.bundle(old) / "bundle.json").read_text())["priority"], "starved")
        # After a quiet night the morning's commit is new: it yields as ever.
        morning = self.commit("morning")
        self.compiled(morning)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["1", "10"])
        # Commits newer than every bundle for two hours starve it again,
        # however new the tip.
        self.old_commit("unbundled", 2.5)
        later = self.commit("later")
        self.compiled(later)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["normal", "unbounded"])

    def test_half_an_hour_of_making_way_starves_it_and_waiters_no_longer_stop_it(self):
        self.compiled(self.first)
        self.store.prepare()
        (self.store.root / "state.json").write_text(json.dumps({
            "sha": self.first, "first_tried_at": time.time() - 3600, "stopped_since": time.time() - 31 * 60,
            "retry_after": time.time() - 1, "stopped": "a build is waiting for build memory shares"}))
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the build")
            self.waiter()
            time.sleep(prebuild.WATCH_SECONDS * (prebuild.SUSTAINED + 3))
            self.assertFalse((self.root / f"stopped-{self.first}").exists())
            # Less than 6 GiB, which stops a background build, does not stop
            # it; memory running out does.
            self.memory(4)
            time.sleep(prebuild.WATCH_SECONDS * (prebuild.SUSTAINED + 3))
            self.assertFalse((self.root / f"stopped-{self.first}").exists())
            self.memory(1)
            thread.join(HANG_GUARD)
        self.assertEqual(outcome, ["waited"])
        state = json.loads((self.store.root / "state.json").read_text())
        self.assertIn("GiB of memory", state["stopped"])
        self.assertEqual(state["starved"], "waited")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            prebuild.status(self.repository, self.store, self.sentinel, as_json=False)
        self.assertIn(f"starved  {self.first}  (waited)", output.getvalue())
        # Starved, it takes no backoff: it queues again at once.
        self.assertEqual(state["retry_after"], 0)
        self.assertNotIn("stopped  ", output.getvalue())
        self.release_waiters()
        self.setUp_readings()
        state["retry_after"] = time.time() - 1
        (self.store.root / "state.json").write_text(json.dumps(state))
        with patch.dict(os.environ, PREBUILD_GATE_WAIT="0.3"):
            self.assertEqual(self.run_once(), 0)
        bundled = json.loads((self.store.bundle(self.first) / "bundle.json").read_text())
        self.assertEqual(bundled["priority"], "starved")
        # Its wait counts from the first try, an hour ago, to the admission.
        self.assertGreaterEqual(bundled["waited_seconds"], 3600)
        self.assertLess(bundled["seconds"], 60)
        # A bundle ends the starvation.
        self.assertEqual(json.loads((self.store.root / "state.json").read_text()), {})

    def test_a_prebuild_never_started_counts_its_wait_and_starved_starts_on_less_memory(self):
        self.compiled(self.first)
        self.memory(10)
        self.assertEqual(self.run_once(), "waited")
        state = json.loads((self.store.root / "state.json").read_text())
        self.assertLessEqual(time.time() - state["stopped_since"], 5)
        state["stopped_since"] -= 31 * 60
        (self.store.root / "state.json").write_text(json.dumps(state))
        # Starved, it starts above the floor rather than the 16 GiB a
        # background one waits for.
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["normal", "unbounded"])

    def test_the_admission_splits_the_wait_from_the_build(self):
        self.compiled(self.first)
        gate_wait = 1.6
        with patch.dict(os.environ, PREBUILD_GATE_WAIT=str(gate_wait)):
            self.assertEqual(self.run_once(), 0)
        bundled = json.loads((self.store.bundle(self.first) / "bundle.json").read_text())
        # The gate's queue is the wait; the quick build after it is the build.
        self.assertGreaterEqual(bundled["waited_seconds"], gate_wait - 0.1)
        self.assertLess(bundled["seconds"], gate_wait)
        self.assertIn("prebuild-release: admitted ", (self.store.bundle(self.first) / "build.log").read_text())

    def test_queued_at_the_gate_memory_does_not_stop_it_and_once_admitted_does(self):
        self.compiled(self.first)
        with patch.dict(os.environ, PREBUILD_HOLD="1", PREBUILD_GATE_WAIT="0.6"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.store.root / "building.json").exists(), "the queued build")
            self.memory(4)
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the admission")
            thread.join(HANG_GUARD)
        self.assertTrue((self.root / f"stopped-{self.first}").exists())
        self.assertEqual(outcome, ["waited"])
        self.assertIn("6 GiB", json.loads((self.store.root / "state.json").read_text())["stopped"])

    def test_crossing_into_starvation_mid_build_skips_the_backoff(self):
        self.compiled(self.first)
        self.store.prepare()
        (self.store.root / "state.json").write_text(json.dumps({
            "sha": self.first, "first_tried_at": time.time(), "stopped_since": time.time()}))
        with patch.object(prebuild, "STARVED_SECONDS", 1), patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the build")
            time.sleep(1)
            self.waiter()
            # Stopped for the waiter, it is starved by then and queues again
            # at once rather than back off, the waiter no longer stopping it.
            self.wait_for(lambda: len(self.builds()) == 2, "the starved build")
            state = json.loads((self.store.root / "state.json").read_text())
            (self.root / f"release-{self.first}").touch()
            thread.join(HANG_GUARD)
        self.assertEqual([build[2:4] for build in self.builds()], [["1", "10"], ["normal", "unbounded"]])
        self.assertEqual(state["retry_after"], 0)
        self.assertIn("waiting for build memory shares", state["stopped"])
        self.assertEqual(outcome, [0])
        self.assertEqual(self.pauses, [])

    def test_only_a_bundle_of_the_targets_history_holds_off_starvation(self):
        old = self.old_commit("old", 3)
        side = self.commit("side")
        self.compiled(side)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(self.store.built(side))
        self.git("reset", "-q", "--hard", old)
        self.compiled(old)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["normal", "unbounded"])

    def test_a_target_built_by_any_route_ends_its_record(self):
        self.compiled(self.first)
        self.store.prepare()
        long_ago = time.time() - 31 * 60
        record = {"sha": self.first, "first_tried_at": long_ago, "stopped_since": long_ago,
                  "starved": "waited", "retry_after": time.time() + 300, "stopped": "a build is waiting"}
        (self.store.root / "state.json").write_text(json.dumps(record))
        # A request builds the target: nothing is left to build, and the
        # record ends rather than starve whatever comes next.
        with patch.object(sys, "argv", [PROGRAM_PATH, "--repository", str(self.repository),
                                        "--store", str(self.store.root), "request", self.first]):
            prebuild.main()
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(json.loads((self.store.root / "state.json").read_text()), {})
        # Had main moved on before the record ended, the next target still
        # starts afresh: a background build, with no starved status.
        (self.store.root / "state.json").write_text(json.dumps(record))
        second = self.commit("second")
        self.compiled(second)
        self.memory(10)
        self.assertEqual(self.run_once(), "waited")
        state = json.loads((self.store.root / "state.json").read_text())
        self.assertEqual(state["sha"], second)
        self.assertNotIn("starved", state)
        self.assertNotIn("retry_after", state)
        self.assertLessEqual(time.time() - state["stopped_since"], 5)
        self.memory(32)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual(self.builds()[-1][2:4], ["1", "10"])

    def test_a_newer_target_keeps_the_backoff_and_a_request_keeps_the_record(self):
        self.compiled(self.first)
        self.store.prepare()
        since = time.time() - 600
        (self.store.root / "state.json").write_text(json.dumps({
            "sha": self.first, "first_tried_at": since, "stopped_since": since,
            "retry_after": time.time() + 300, "stopped": "a build is waiting for build memory shares"}))
        second = self.commit("second")
        self.compiled(second)
        self.assertEqual(self.run_once(), "waited")
        self.assertEqual(self.builds(), [])
        state = json.loads((self.store.root / "state.json").read_text())
        self.assertEqual((state["sha"], state["stopped_since"]), (second, since))
        # A request builds without touching it.
        with patch.object(sys, "argv", [PROGRAM_PATH, "--repository", str(self.repository),
                                        "--store", str(self.store.root), "request", self.first]):
            prebuild.main()
        self.assertEqual(self.run_once(), "waited")
        self.assertTrue(self.store.built(self.first))
        self.assertEqual(json.loads((self.store.root / "state.json").read_text())["stopped_since"], since)

    def test_memory_running_short_stops_the_background_build(self):
        self.compiled(self.first)
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the build")
            self.memory(prebuild.FLOOR_GIB - 1)
            thread.join(HANG_GUARD)
        self.assertEqual(outcome, ["waited"])
        self.assertTrue((self.root / f"stopped-{self.first}").exists())

    def test_failing_tests_stop_the_build_and_count_as_its_failure(self):
        self.compiled(self.first)
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the build")
            self.verdict(self.first, False)
            thread.join(HANG_GUARD)
        self.assertEqual(outcome, [0])
        self.assertEqual(self.store.failure(self.first)["status"], "tests failed")
        self.assertIn(prebuild.ADMITTED, (self.store.failures / f"{self.first}.log").read_text())
        self.assertFalse(self.store.built(self.first))

    def test_a_request_preempts_the_background_build_and_builds_at_normal_priority(self):
        self.compiled(self.first)
        second = self.commit("second")
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the background build")
            (self.root / f"release-{second}").touch()
            with patch.object(sys, "argv", [PROGRAM_PATH, "--repository", str(self.repository),
                                            "--store", str(self.store.root), "request", second]):
                self.assertEqual(prebuild.main(), 0)
            # Even short of memory, which the background build yields to.
            self.memory(prebuild.FLOOR_GIB - 1)
            self.wait_for(lambda: self.store.built(second), "the requested bundle")
            self.assertEqual(json.loads((self.store.bundle(second) / "bundle.json").read_text())["priority"],
                             "normal")
            thread.join(HANG_GUARD)
        self.assertEqual(self.builds()[1][:5], [second, second, "normal", "unbounded", str(self.cache)])
        self.assertIn(f"start --no-block {prebuild.SERVICE}", (self.root / "systemctl").read_text())
        self.assertEqual(list(self.store.requests.iterdir()), [])

    def test_the_newest_bundles_and_pinned_ones_are_kept(self):
        commits = [self.first] + [self.commit(f"commit {index}") for index in range(4)]
        for sha in commits:
            self.compiled(sha)
            self.assertEqual(self.run_once(keep=10), 0)
        pinned = self.store.bundle(commits[0]) / "pinned"
        pinned.touch()
        self.compiled(commits[-1])
        self.assertEqual(self.run_once(keep=2), 0)
        self.assertEqual(sorted(path.name for path, _ in self.store.kept()),
                         sorted([commits[0], commits[3], commits[4]]))
        # A pin lapses after a day.
        old = time.time() - prebuild.PIN_SECONDS - 1
        os.utime(pinned, (old, old))
        self.assertEqual(self.run_once(keep=2), 0)
        self.assertEqual(sorted(path.name for path, _ in self.store.kept()), sorted(commits[3:]))

    def test_requests_build_in_order_and_one_already_bundled_is_not_requested(self):
        second = self.commit("second")
        third = self.commit("third")
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root)]
        for sha in (third, second):
            with patch.object(sys, "argv", [*arguments, "request", sha]):
                prebuild.main()
            time.sleep(0.01)
        self.assertEqual(self.run_once(), 0)
        self.assertEqual([build[1] for build in self.builds()], [third, second])
        self.assertEqual(list(self.store.requests.iterdir()), [])
        # Once evicted, a commit requested while it was bundled is not rebuilt.
        with patch.object(sys, "argv", [*arguments, "request", second]):
            prebuild.main()
        self.assertEqual(list(self.store.requests.iterdir()), [])
        self.assertEqual(self.run_once(keep=0), 0)
        self.assertEqual(len(self.builds()), 2)

    def test_a_lock_on_another_file_with_the_same_inode_number_is_no_waiter(self):
        found = Path(f"{self.lock}.queue").stat()
        (self.proc / "locks").unlink()
        # The test's own process holds no lock on the queue file.
        (self.proc / "locks").write_text(f"1: FLOCK  ADVISORY  WRITE {os.getpid()} 00:20:{found.st_ino} 0 EOF\n")
        self.assertFalse(prebuild.share_waiter())
        self.waiter()
        (self.proc / "locks").unlink()
        (self.proc / "locks").symlink_to("/proc/locks")
        self.assertTrue(prebuild.share_waiter())

    def test_wait_gives_up_at_its_timeout_and_starts_the_service_meanwhile(self):
        self.compiled(self.first)
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel)]
        with patch.object(prebuild, "pause", lambda seconds: None), \
                patch.object(sys, "argv", [*arguments, "wait", self.first, "--timeout", "0.2"]):
            self.assertEqual(prebuild.main(), 124)
        self.assertIn(f"start --no-block {prebuild.SERVICE}", (self.root / "systemctl").read_text())

    def test_only_the_gates_admission_timeout_is_a_stop_and_a_smoke_timeout_a_failure(self):
        self.compiled(self.first)
        (self.root / "admission").touch()
        self.assertEqual(self.run_once(), "waited")
        self.assertIsNone(self.store.failure(self.first))
        self.assertIn("admission", json.loads((self.store.root / "state.json").read_text())["stopped"])
        (self.root / "admission").unlink()
        (self.store.root / "state.json").unlink()
        (self.root / "smoke-hangs").touch()
        self.assertEqual(self.run_once(), 0)
        self.assertIn("status 124", self.store.failure(self.first)["status"])

    def test_requesting_the_commit_building_in_the_background_restarts_it_at_normal_priority(self):
        self.compiled(self.first)
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root)]
        with patch.dict(os.environ, PREBUILD_HOLD="1"):
            thread, outcome = self.start()
            self.wait_for(lambda: (self.root / f"started-{self.first}").exists(), "the background build")
            with patch.object(sys, "argv", [*arguments, "request", self.first]):
                prebuild.main()
            self.wait_for(lambda: (self.root / f"stopped-{self.first}").exists(), "the background build to stop")
            (self.root / f"release-{self.first}").touch()
            thread.join(HANG_GUARD)
        self.assertEqual(outcome, [0])
        self.assertEqual([build[2] for build in self.builds()], ["1", "normal"])
        self.assertEqual(json.loads((self.store.bundle(self.first) / "bundle.json").read_text())["priority"],
                         "normal")

    def test_a_starved_build_satisfies_the_first_request_without_restarting(self):
        other = self.commit("earlier request")
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel), "request"]
        for sha in (other, self.first):
            with patch.object(sys, "argv", [*arguments, sha]):
                self.assertEqual(prebuild.main(), 0)
        self.assertEqual(prebuild.why_stop(self.store, self.sentinel, self.first, "starved"),
                         f"{other} was requested")
        self.store.done(other)
        self.assertIsNone(prebuild.why_stop(self.store, self.sentinel, self.first, "starved"))
        self.assertEqual(prebuild.why_stop(self.store, self.sentinel, self.first, "background"),
                         "it was requested at normal priority")

    def test_wait_for_a_commit_nothing_will_build_says_so(self):
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel)]
        with patch.object(prebuild, "pause", lambda seconds: None), \
                patch.object(sys, "argv", [*arguments, "wait", self.first]):
            self.assertEqual(prebuild.main(), 1)

    def test_another_run_holding_the_store_leaves_it_alone(self):
        self.compiled(self.first)
        self.store.prepare()
        log = self.store.failures / f"{self.first}.log"
        log.write_text("complete log")
        os.utime(log, (0, 0))
        with (self.store.root / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertEqual(self.run_once(), 0)
        self.assertEqual(log.read_text(), "complete log")
        self.assertEqual(self.builds(), [])

    def test_wait_reports_a_bundle_or_a_failure(self):
        self.compiled(self.first)
        (self.root / "fail").touch()
        self.run_once()
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root)]
        log = self.store.failures / f"{self.first}.log"
        for full_log_available in (True, False):
            if not full_log_available:
                os.utime(log, (0, 0))
                self.assertEqual(self.run_once(), 0)
                self.assertFalse(log.exists())
            with patch.object(sys, "argv", [*arguments, "wait", self.first]), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(prebuild.main(), 1)
            self.assertIn(str(log.with_suffix(".json")), output.getvalue())
            self.assertEqual(str(log) in output.getvalue(), full_log_available)
            self.assertIn("the build broke", self.store.failure(self.first)["log_tail"])
        # A request clears the failure, to build it again.
        (self.root / "fail").unlink()
        with patch.object(sys, "argv", [*arguments, "request", self.first]):
            prebuild.main()
        self.assertEqual(self.run_once(), 0)
        with patch.object(sys, "argv", [*arguments, "wait", self.first]):
            self.assertEqual(prebuild.main(), 0)

    def test_cache_path_is_keyed_by_builder_identity_and_reclaims_stale_caches(self):
        # Matches the real scripts/release-build-cache --print-cache-id output.
        real_id = subprocess.run(
            [str(ROOT / "scripts/release-build-cache"), "--print-cache-id"],
            check=True, text=True, capture_output=True,
        ).stdout.strip()
        self.assertEqual(prebuild.builder_cache_id(ROOT), real_id)

        old_id = "cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.15.2 deadbeef"
        new_id = "cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.17.1 deadbeef"
        (self.repository / "scripts/release-build-cache").write_text(
            'BASE_SHA256=deadbeef\n'
            'CACHE_ID="cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.15.2 $BASE_SHA256"\n'
        )
        old_commit = self.commit("zig 0.15.2 builder")

        # Seed a legacy unkeyed cache (the pre-keyed path) and an unrelated directory.
        self.cache.mkdir(mode=0o700)
        (self.cache / ".cagents-release-cache").write_text(old_id + "\n")
        unrelated = self.cache.parent / "unrelated-dir"
        unrelated.mkdir(mode=0o700)
        (unrelated / "keep").write_text("do not touch")

        self.compiled(old_commit)
        self.assertEqual(self.run_once(), 0)
        old_keyed = prebuild.keyed_cache_path(self.cache, old_id)
        self.assertNotEqual(old_keyed, self.cache)
        self.assertEqual(self.builds()[-1][4], str(old_keyed))
        # Legacy cache had the same old_id so it is still kept until the identity bumps.
        self.assertTrue(self.cache.is_dir())
        old_keyed.mkdir(mode=0o700, exist_ok=True)
        (old_keyed / ".cagents-release-cache").write_text(old_id + "\n")

        # Hold a lock on another stale cache to confirm locked caches are left alone.
        locked_id = "cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.92.0 zig-0.15.2 deadbeef"
        locked_cache = prebuild.keyed_cache_path(self.cache, locked_id)
        locked_cache.mkdir(mode=0o700)
        (locked_cache / ".cagents-release-cache").write_text(locked_id + "\n")
        lock_file = (locked_cache / ".lock").open("a")
        self.addCleanup(lock_file.close)
        fcntl.flock(lock_file, fcntl.LOCK_EX)

        # Bump builder identity (e.g. Zig 0.17.1): new keyed path is used and unlocked stale caches are reclaimed.
        (self.repository / "scripts/release-build-cache").write_text(
            'BASE_SHA256=deadbeef\n'
            'CACHE_ID="cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.17.1 $BASE_SHA256"\n'
        )
        new_commit = self.commit("zig 0.17.1 builder")
        self.compiled(new_commit)
        self.assertEqual(self.run_once(), 0)
        new_keyed = prebuild.keyed_cache_path(self.cache, new_id)
        self.assertNotEqual(new_keyed, old_keyed)
        self.assertEqual(self.builds()[-1][4], str(new_keyed))
        self.assertFalse(self.cache.exists())
        self.assertFalse(old_keyed.exists())
        self.assertTrue(locked_cache.is_dir())
        self.assertTrue(unrelated.is_dir())

    def test_a_build_reclaims_the_smoke_images_of_earlier_versions(self):
        def smoke(name, version):
            image = self.root / name
            (image / "rootfs").mkdir(parents=True)
            image.chmod(0o700)
            (image / ".cagents-release-smoke-cache").write_text(f"cagents-release-smoke-v{version} fixture\n")
            return image

        current, first, earlier = smoke("smoke-image-v6", 6), smoke("smoke-image", 1), smoke("smoke-image-v5", 5)
        interrupted, in_use = smoke(".evict-smoke-image-v4", 4), smoke("smoke-image-v3", 3)
        (interrupted / ".lock").touch(mode=0o600)
        other, unmarked = smoke("smoke-image-v5-mine", 5), self.root / "smoke-image-v2"
        unmarked.mkdir(mode=0o700)
        lock = (in_use / ".lock").open("a")
        self.addCleanup(lock.close)
        fcntl.flock(lock, fcntl.LOCK_EX)
        self.compiled(self.commit("newer"))
        with patch.object(prebuild, "SMOKE_CACHE", current):
            self.assertEqual(self.run_once(), 0)
        for kept in (current, in_use, other, unmarked):
            self.assertTrue(kept.is_dir(), kept)
        for removed in (first, earlier, interrupted):
            self.assertFalse(removed.exists(), removed)

    def test_builder_cache_id_parser_and_reclaim_safety_boundaries(self):
        # Supports legacy scripts/build-release-linux, ${VAR}, unquoted, single-quoted,
        # inline comments, ignores indented assignments, and resets variables per file.
        self.assertEqual(
            prebuild.parse_cache_id_text(
                'BASE=abc123 # comment\n'
                'f() {\n'
                '    CACHE_ID="indented-should-be-ignored"\n'
                '}\n'
                'CACHE_ID=prefix-${BASE} # trailing comment\n'
            ),
            "prefix-abc123",
        )
        self.assertEqual(
            prebuild.parse_cache_id_text("CACHE_ID='literal-$NO_EXPAND' # ok\n"),
            "literal-$NO_EXPAND",
        )
        # Unresolved variable in CACHE_ID returns None.
        self.assertIsNone(prebuild.parse_cache_id_text('CACHE_ID="v1 $MISSING"\n'))

        # Legacy scripts/build-release-linux fallback & symlink refusal.
        legacy_dir = self.root / "legacy-checkout"
        (legacy_dir / "scripts").mkdir(parents=True)
        (legacy_dir / "scripts/build-release-linux").write_text('CACHE_ID="legacy-id-v1"\n')
        self.assertEqual(prebuild.builder_cache_id(legacy_dir), "legacy-id-v1")
        outside = self.root / "outside-cache-file"
        outside.write_text('CACHE_ID="evil-id"\n')
        (legacy_dir / "scripts/release-build-cache").symlink_to(outside)
        # Symlink release-build-cache is ignored and falls back to regular build-release-linux.
        self.assertEqual(prebuild.builder_cache_id(legacy_dir), "legacy-id-v1")

        # Reclaim safety: parent must be owned and non-group/world-writable.
        cache_parent = self.root / "reclaim-parent"
        cache_parent.mkdir(mode=0o700)
        base = cache_parent / "ubuntu-22.04-amd64"
        active_id = "active-builder-id"
        active = prebuild.keyed_cache_path(base, active_id)

        # Read-only subdir (0555) inside a stale cache is cleanly reclaimed.
        stale_id = "stale-builder-id"
        stale = prebuild.keyed_cache_path(base, stale_id)
        stale.mkdir(mode=0o700)
        (stale / ".cagents-release-cache").write_text(stale_id + "\n")
        ro_dir = stale / "rootfs/usr"
        ro_dir.mkdir(parents=True)
        (ro_dir / "file").write_text("immutable")
        ro_dir.chmod(0o555)

        # Non-0700 directory, symlinked dir, symlinked .lock, unreadable marker, and
        # unrelated .evict- prefix must all be left untouched.
        wrong_mode = prebuild.keyed_cache_path(base, "wrong-mode-id")
        wrong_mode.mkdir(mode=0o755)
        wrong_mode.chmod(0o755)
        (wrong_mode / ".cagents-release-cache").write_text("wrong-mode-id\n")

        symlink_target = self.root / "symlink-target"
        symlink_target.mkdir(mode=0o700)
        (symlink_target / ".cagents-release-cache").write_text("sym-id\n")
        symlink_entry = prebuild.keyed_cache_path(base, "sym-id")
        symlink_entry.symlink_to(symlink_target)

        unreadable = prebuild.keyed_cache_path(base, "unreadable-id")
        unreadable.mkdir(mode=0o700)
        unreadable_marker = unreadable / ".cagents-release-cache"
        unreadable_marker.write_text("unreadable-id\n")
        unreadable_marker.chmod(0o000)
        self.addCleanup(lambda: unreadable_marker.chmod(0o600) if unreadable_marker.exists() else None)

        symlink_lock_cache = prebuild.keyed_cache_path(base, "symlock-id")
        symlink_lock_cache.mkdir(mode=0o700)
        (symlink_lock_cache / ".cagents-release-cache").write_text("symlock-id\n")
        (symlink_lock_cache / ".lock").symlink_to(outside)

        unrelated_evict = cache_parent / ".evict-ubuntu-22.04-amd64-unrelated"
        unrelated_evict.mkdir(mode=0o700)

        prebuild.reclaim_stale_caches(base, {active}, {active_id})
        self.assertFalse(stale.exists())
        self.assertTrue(wrong_mode.is_dir())
        self.assertTrue(symlink_entry.is_symlink())
        self.assertTrue(symlink_target.is_dir())
        self.assertTrue(unreadable.is_dir())
        self.assertTrue(symlink_lock_cache.is_dir())
        self.assertTrue(unrelated_evict.is_dir())

        # When repository working tree lags behind sentinel compiled commit,
        # keep_ids protects the compiled commit's cache, not the stale working tree's.
        (self.repository / "scripts/release-build-cache").write_text('CACHE_ID="id-v1"\n')
        c1 = self.commit("v1")
        (self.repository / "scripts/release-build-cache").write_text('CACHE_ID="id-v2"\n')
        c2 = self.commit("v2")
        # Reset working tree to c1 while sentinel compiled points to c2.
        (self.repository / "scripts/release-build-cache").write_text('CACHE_ID="id-v1"\n')
        self.compiled(c2)
        v1_cache = prebuild.keyed_cache_path(self.cache, "id-v1")
        v2_cache = prebuild.keyed_cache_path(self.cache, "id-v2")
        v1_cache.mkdir(mode=0o700, exist_ok=True)
        (v1_cache / ".cagents-release-cache").write_text("id-v1\n")
        v2_cache.mkdir(mode=0o700, exist_ok=True)
        (v2_cache / ".cagents-release-cache").write_text("id-v2\n")
        # Requesting c1 must keep c2's cache (compiled on main), not evict it.
        arguments = [PROGRAM_PATH, "--repository", str(self.repository), "--store", str(self.store.root),
                     "--sentinel-state", str(self.sentinel), "request", c1]
        with patch.object(sys, "argv", arguments):
            self.assertEqual(prebuild.main(), 0)
        self.assertEqual(self.run_once(), 0)
        self.assertTrue(v2_cache.is_dir())


class HandOverTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="cagents-prebuild-handover-")
        self.addCleanup(self.directory.cleanup)
        root = Path(self.directory.name)
        self.origin = root / "origin"
        self.repo = root / "repo"
        self.runner = self.repo / ".worktrees" / prebuild.RUNNER
        self.origin.mkdir()
        self.git("init", "-q", "-b", "main", cwd=self.origin)
        self.publish("first")
        self.git("clone", "-q", str(self.origin), str(self.repo))

    def git(self, *args, cwd=None):
        return subprocess.run(["git", "-c", "user.email=fixture@example.invalid", "-c", "user.name=Fixture",
                               *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()

    def publish(self, version):
        script = self.origin / "scripts/prebuild-release"
        script.parent.mkdir(exist_ok=True)
        lock = "$(dirname \"$0\")/../../.prebuild-release-runner.lock"
        script.write_text(f"#!/bin/sh\nflock -n -x \"{lock}\" true && held=free || held=held\n"
                          f"echo {version} \"$CAGENTS_PREBUILD_HANDED_OVER\" $held \"$@\"\n")
        script.chmod(0o755)
        self.git("add", "-A", cwd=self.origin)
        self.git("commit", "-qm", version, cwd=self.origin)

    def fetch(self):
        self.git("fetch", "-q", "origin", "main", cwd=self.repo)

    def runner_copy(self):
        found = prebuild.newest_runner(self.repo)
        self.assertIsNotNone(found)
        self.addCleanup(found[1].close)
        return found

    def test_the_runner_follows_fetched_main(self):
        script, lock = self.runner_copy()
        self.assertEqual(script, self.runner / "scripts/prebuild-release")
        self.assertIn("first", script.read_text())
        lock.close()
        self.publish("second")
        self.fetch()
        script, _ = self.runner_copy()
        self.assertIn("second", script.read_text())
        self.assertEqual(self.git("rev-parse", "HEAD", cwd=self.runner),
                         self.git("rev-parse", "origin/main", cwd=self.repo))

    def test_it_fetches_main_once_an_interval_has_passed(self):
        _, lock = self.runner_copy()
        lock.close()
        self.publish("second")
        script, lock = self.runner_copy()
        self.assertIn("first", script.read_text())
        lock.close()
        stamp = self.repo / f".worktrees/.{prebuild.RUNNER}.fetched"
        past = time.time() - prebuild.MAIN_FETCH_INTERVAL
        os.utime(stamp, (past, past))
        script, _ = self.runner_copy()
        self.assertIn("second", script.read_text())

    def test_a_removed_runner_is_checked_out_again(self):
        _, lock = self.runner_copy()
        lock.close()
        theirs = self.repo / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(theirs), cwd=self.repo)
        shutil.rmtree(theirs)
        shutil.rmtree(self.runner)
        script, _ = self.runner_copy()
        self.assertIn("first", script.read_text())
        # Its record may hold the only trace of somebody's staged work.
        self.assertIn(str(theirs), self.git("worktree", "list", cwd=self.repo))

    def test_a_running_prebuilder_keeps_its_copy_in_place(self):
        self.runner_copy()
        self.publish("second")
        self.fetch()
        script, _ = self.runner_copy()
        self.assertIn("first", script.read_text())

    def test_main_without_the_prebuilder_or_with_symlink_runs_this_one(self):
        script = self.origin / "scripts/prebuild-release"
        script.unlink()
        self.git("commit", "-qam", "removed", cwd=self.origin)
        self.fetch()
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            self.assertIsNone(prebuild.newest_runner(self.repo))
        self.assertEqual(stdout.getvalue(), "")
        self.assertIn("running this checkout's prebuilder", stderr.getvalue())

        script.symlink_to("/bin/true")
        self.git("add", "-A", cwd=self.origin)
        self.git("commit", "-qm", "symlinked", cwd=self.origin)
        self.fetch()
        with patch("sys.stderr"):
            self.assertIsNone(prebuild.newest_runner(self.repo))

        # Non-executable prebuild-release is refused.
        script.unlink()
        script.write_text("#!/bin/sh\necho nonexec\n")
        script.chmod(0o644)
        self.git("add", "-A", cwd=self.origin)
        self.git("commit", "-qm", "nonexec", cwd=self.origin)
        self.fetch()
        with patch("sys.stderr"):
            self.assertIsNone(prebuild.newest_runner(self.repo))

        # Symlinked runner worktree directory is refused without modifying its target.
        outside = Path(self.directory.name) / "outside-checkout"
        outside.mkdir()
        self.git("init", "-q", "-b", "main", cwd=outside)
        (outside / "sentinel.txt").write_text("keep\n")
        shutil.rmtree(self.runner, ignore_errors=True)
        self.runner.symlink_to(outside)
        with patch("sys.stderr"):
            self.assertIsNone(prebuild.newest_runner(self.repo))
        self.assertEqual((outside / "sentinel.txt").read_text(), "keep\n")

    def test_absent_origin_main_and_failed_fetch_fall_back_cleanly(self):
        # Failed fetch still runs previously fetched origin/main.
        self.git("remote", "set-url", "origin", str(Path(self.directory.name) / "missing.git"), cwd=self.repo)
        script, lock = self.runner_copy()
        self.assertIn("first", script.read_text())
        lock.close()

        # Repo with no origin/main ref at all falls back to local checkout on stderr only.
        local_only = Path(self.directory.name) / "local-only"
        local_only.mkdir()
        self.git("init", "-q", "-b", "main", cwd=local_only)
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            self.assertIsNone(prebuild.newest_runner(local_only))
        self.assertEqual(stdout.getvalue(), "")
        self.assertIn("running this checkout's prebuilder", stderr.getvalue())

    def hand_over(self, environment):
        program = ("import sys\n"
                   f"sys.path.insert(0, {str(Path(PROGRAM_PATH).parent)!r})\n"
                   "from script_loader import load_script\n"
                   f"prebuild = load_script('prebuild', {PROGRAM_PATH!r})\n"
                   "sys.argv = ['prebuild-release', '--repository', sys.argv[1], 'status']\n"
                   "prebuild.hand_over(prebuild.Path(sys.argv[2]))\n"
                   "print('not handed over')\n")
        return subprocess.run([sys.executable, "-c", program, str(self.repo), str(self.repo)],
                              env=environment, check=True, capture_output=True, text=True).stdout

    def test_a_run_continues_as_mains_prebuilder_once(self):
        environment = {name: value for name, value in os.environ.items()
                       if name != prebuild.HANDED_OVER}
        self.assertEqual(self.hand_over(environment), f"first 1 held --repository {self.repo} status\n")
        self.assertEqual(self.hand_over(environment | {prebuild.HANDED_OVER: "1"}), "not handed over\n")


class Waited(Exception):
    pass


PROGRAM_PATH = str(ROOT / "scripts/prebuild-release")


if __name__ == "__main__":
    unittest.main()
