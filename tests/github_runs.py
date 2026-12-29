#!/usr/bin/python3
"""Contracts for scripts/github_runs.py, with a stand-in for gh and disposable Git history."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import github_runs  # noqa: E402

REPOSITORY = "fixture/repository"
RUST, COMPILES, SCRIPTS = ".github/workflows/rust.yml", ".github/workflows/rust-compile.yml", ".github/workflows/script-contracts.yml"
WEBSITE, MAC = ".github/workflows/pages.yml", ".github/workflows/macos.yml"
LIST = "actions/runs?"

# Answers each request from a file of [part of the path, status, headers, body].
GH = r"""#!/usr/bin/python3
import json, os, sys
from pathlib import Path
root = Path(os.environ["GITHUB_RUNS_FIXTURE"])
arguments = sys.argv[1:]
with (root / "asked").open("a") as asked:
    asked.write(json.dumps(arguments) + "\n")
assert arguments[:3] == ["api", "--include", "--allow-escape-sequences"], arguments
for part, status, headers, body in json.loads((root / "answers").read_text()):
    if part in arguments[-1]:
        if f"If-None-Match: {headers.get('Etag')}" in arguments:
            status, body = 304, ""
        sys.stdout.write(f"HTTP/2.0 {status} Said\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers.items()) + "\r\n" + body)
        sys.exit(0 if status == 200 else 1)
print("could not resolve host", file=sys.stderr)
sys.exit(1)
"""


def stamped(text):
    return "".join(f"2026-12-23T01:08:20.9284101Z {line}\n" for line in text.splitlines())


RUST_LOG = stamped("""##[group]Run python3 -I -B scripts/rust-ci test cli
\x1b[31mtest one::breaks ... FAILED\x1b[0m
##[error]Process completed with exit code 101.
##[group]Run python3 -I -B scripts/rust-ci verdict cli
{"sha": "abc", "lane": "cli", "result": "failed", "step": "tests", "diagnostics": [{"level": "warning", "message": "unused", "path": "src/a.rs", "line": 3}], "failed_tests": [{"target": "-p cagents --lib", "test": "one::breaks"}], "failed_targets": ["-p cagents --lib", "--test crashed"], "skipped_tests": [], "hidden_scripts": []}""")


class GitHub(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="github-runs-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.repo, self.state = self.root / "repository", self.root / "state"
        self.state.mkdir()
        self.git("init", "-q", "-b", "main", str(self.repo))
        self.commits = [self.commit(f"change {index}") for index in range(5)]
        gh = self.root / "gh"
        gh.write_text(GH)
        gh.chmod(0o755)
        environment = patch.dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}", GITHUB_RUNS_FIXTURE=str(self.root))
        environment.start()
        self.addCleanup(environment.stop)
        self.now, self.runs, self.answers = 1_000_000, [], []
        clock = patch.object(github_runs.time, "time", side_effect=lambda: self.now)
        clock.start()
        self.addCleanup(clock.stop)

    def git(self, *arguments):
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false",
                               *arguments], check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, message, path="code", text=None):
        (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
        (self.repo / path).write_text(text or message)
        self.git("-C", str(self.repo), "add", ".")
        self.git("-C", str(self.repo), "commit", "-q", "-m", message)
        return self.git("-C", str(self.repo), "rev-parse", "HEAD")

    def run_at(self, number, conclusion, path=RUST, attempt=1, **more):
        """GitHub's listing gains run NUMBER of PATH, or its new ATTEMPT."""
        self.runs = [run for run in self.runs if (run["path"], run["run_number"]) != (path, number)]
        self.runs.append({"id": 100 + number, "path": path, "run_number": number, "run_attempt": attempt, "event": "push",
                          "head_branch": "main", "head_sha": self.commits[number], "status": "completed",
                          "conclusion": conclusion, "html_url": f"https://github.example/runs/{100 + number}",
                          "created_at": self.stamp(), "head_repository": {"full_name": REPOSITORY}} | more)

    def stamp(self):
        """Now, as GitHub writes it."""
        return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(self.now))

    def job(self, number, name="Rust cli", log=RUST_LOG, conclusion="failure", step="Test", status=200, headers=None):
        """What run NUMBER's one job is, and its log."""
        self.answers[:0] = [
            [f"runs/{100 + number}/jobs", 200, {}, json.dumps({"jobs": [
                {"id": 7000 + number, "name": name, "conclusion": conclusion, "steps": [
                    {"name": "Check out", "conclusion": "success"}, {"name": step, "conclusion": conclusion}]},
                {"id": 1, "name": "Another", "conclusion": "success", "steps": []}]})],
            [f"jobs/{7000 + number}/logs", status, headers or {}, log]]

    def lanes(self, number, etag=None, prefix="Rust ", **ended):
        """How run NUMBER's jobs stand: lane=None goes on, "success", "untaken" by any machine, or the log it failed with."""
        self.answers = [answer for answer in self.answers if f"runs/{100 + number}/" not in answer[0]]
        jobs = []
        for index, (lane, log) in enumerate(ended.items()):
            conclusion = log if log in (None, "success", "cancelled") else "cancelled" if log == "untaken" else "failure"
            jobs.append({"id": number * 1000 + index, "name": prefix + lane, "conclusion": conclusion,
                         "steps": [] if log == "untaken" else [{"name": "Test", "conclusion": conclusion}]})
            if conclusion == "failure":
                self.answers.insert(0, [f"jobs/{number * 1000 + index}/logs", 200, {}, log])
        body = json.dumps({"jobs": jobs})
        self.answers.insert(0, [f"runs/{100 + number}/jobs", 200, {"Etag": f'W/"{hash(body)}"'}, body])

    @staticmethod
    def failed(lane, test):
        return stamped(json.dumps({"sha": "a", "lane": lane, "result": "failed", "step": "tests", "diagnostics": [],
                                   "failed_tests": [{"target": None, "test": test}], "failed_targets": [], "skipped_tests": []}))

    def read(self, wait=github_runs.INTERVAL, **options):
        """Reads after WAIT seconds; returns what is known and the paths asked for."""
        self.now += wait
        body = json.dumps({"workflow_runs": self.runs})
        answers = [*self.answers, [LIST, 200, {"Etag": f'W/"{hash(body)}"'}, body]]
        (self.root / "answers").write_text(json.dumps(answers))
        (self.root / "asked").write_text("")
        with contextlib.redirect_stderr(io.StringIO()) as self.said:
            known = github_runs.read(self.repo, self.state, REPOSITORY, **options)
        return known, [json.loads(line)[-1].split("/", 3)[-1] for line in (self.root / "asked").read_text().splitlines()]


class Reading(GitHub):
    def test_a_run_github_could_not_start_is_no_pass(self):
        self.run_at(1, "success")
        self.run_at(2, "startup_failure")
        self.lanes(2)
        entry = self.read()[0][RUST]
        self.assertEqual(entry["detail"].splitlines()[-1], "No job failed: GitHub could not start the run.")
        self.assertEqual(entry["passed"], self.commits[1])

    def test_a_failed_run_says_what_failed_and_what_changed_since_the_last_pass(self):
        self.run_at(0, "success")
        self.run_at(1, "success")
        self.run_at(2, "cancelled")
        self.run_at(3, "failure")
        self.job(3)
        known, asked = self.read()
        self.assertEqual(len(asked), 3, asked)
        entry = known[RUST]
        self.assertIn(f"[Rust run 3](https://github.example/runs/103) of main failed at `{self.commits[3]}`", entry["opening"])
        self.assertIn(f"/compare/{self.commits[1]}...{self.commits[3]}", entry["opening"])
        self.assertEqual(entry["detail"].splitlines()[2:], [
            f"Commits since {self.commits[1][:12]}, which passed:",
            f"  {self.git('-C', str(self.repo), 'log', '-1', '--format=%h', self.commits[3])} change 3",
            f"  {self.git('-C', str(self.repo), 'log', '-1', '--format=%h', self.commits[2])} change 2",
            "",
            "Rust cli: failed in Test",
            "  test one::breaks in -p cagents --lib",
            "  harness --test crashed"])
        # Read once: the same list costs one request without a body.
        self.assertEqual(self.read(), (known, asked[:1]))
        # Until a later run passes, which needs no more than the list.
        self.run_at(4, "success")
        known, asked = self.read()
        self.assertEqual(len(asked), 1)
        self.assertIsNone(known[RUST]["detail"])
        self.assertIn(self.commits[4], known[RUST]["recovery"])
        self.assertEqual(known[RUST]["opening"], entry["opening"])

    def test_the_last_pass_is_remembered_once_it_leaves_the_list(self):
        self.run_at(0, "success")
        self.read()
        self.runs = []
        self.run_at(2, "failure")
        self.job(2)
        self.assertIn(f"Commits since {self.commits[0][:12]}", self.read()[0][RUST]["detail"])

    def test_without_an_earlier_pass_it_says_so(self):
        self.run_at(2, "failure")
        self.job(2)
        entry = self.read()[0][RUST]
        self.assertIn("No earlier run is known to have passed.", entry["detail"])
        self.assertNotIn("compare", entry["opening"])

    def test_a_failed_run_names_the_lanes_whose_code_failed(self):
        self.run_at(1, "failure")
        self.job(1)
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli"])
        # One stopped by its runner holds nobody's landing, and clears no other.
        stopped = stamped(json.dumps({"sha": "abc", "lane": "ui", "result": "none", "step": "setup"}))
        self.run_at(2, "failure")
        self.job(2, name="Rust ui", log=stopped)
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli"])
        # A log that is gone leaves the step to say it.
        self.run_at(3, "failure")
        self.job(3, name="Rust host", status=410, log="")
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli", "host"])
        # The lane that passes while another fails is green again.
        self.run_at(4, "failure")
        self.job(4, name="Rust ui", log=stopped)
        [jobs] = [answer for answer in self.answers if "runs/104/jobs" in answer[0]]
        jobs[3] = jobs[3].replace('"name": "Another"', '"name": "Rust host"')
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli"])

    def test_a_lane_failed_only_by_warnings_does_not_read_as_a_failed_test(self):
        verdict = {"sha": "a", "lane": "host", "result": "failed", "step": "lint", "failed_tests": [], "failed_targets": [], "skipped_tests": [],
                   "diagnostics": [{"level": "warning", "message": "said", "path": "a.rs", "line": 1}]}
        self.run_at(1, "failure")
        self.job(1, name="Rust host", log=stamped(json.dumps(verdict)))
        entry = self.read()[0][RUST]
        self.assertEqual(entry["detail"].splitlines()[-2:],
                         ["Rust host: failed only for warnings; its tests passed", "  a.rs:1: warning: said"])
        # It holds nobody's landing, but has not passed.
        self.assertEqual((entry["lanes"], entry["warned"], entry["lane_passed"]), ([], ["host"], {"Another": self.commits[1]}))
        # A test that skipped its purpose fails the run too.
        verdict["skipped_tests"] = [{"test": "a::keyring", "says": "skipped: no keyring"}]
        self.run_at(2, "failure")
        self.job(2, name="Rust host", log=stamped(json.dumps(verdict)))
        entry = self.read()[0][RUST]
        self.assertIn("\nRust host: failed in Test\n", entry["detail"])
        self.assertEqual((entry["lanes"], entry["warned"]), (["host"], []))

    def test_a_lane_that_only_warns_now_is_red_no_more_and_stays_listed_until_it_passes(self):
        def verdict(result="failed", step=None, lane="host"):
            return stamped(json.dumps({"sha": "a", "lane": lane, "result": result, "step": step, "failed_tests": [], "failed_targets": [],
                                       "skipped_tests": [], "diagnostics": []}))

        def lanes():
            entry = self.read()[0][RUST]
            return {name: entry[name] for name in ("lanes", "unbuilt", "warned")}

        self.run_at(1, "failure")
        self.job(1, name="Rust host", log=verdict(step="build"))
        self.assertEqual(lanes(), {"lanes": ["host"], "unbuilt": ["host"], "warned": []})
        # A run that has not judged the lane changes nothing of it.
        self.run_at(2, "failure")
        self.job(2, name="Rust ui", log=verdict(step="tests", lane="ui"))
        self.assertEqual(lanes(), {"lanes": ["host", "ui"], "unbuilt": ["host"], "warned": []})
        self.run_at(3, "failure")
        self.job(3, name="Rust host", log=verdict(step="lint"))
        self.assertEqual(lanes(), {"lanes": ["ui"], "unbuilt": [], "warned": ["host"]})
        self.run_at(4, "failure")
        # Its tests failed before, and may still once it compiles.
        self.job(4, name="Rust ui", log=verdict(step="build", lane="ui"))
        self.assertEqual(lanes(), {"lanes": ["ui"], "unbuilt": [], "warned": ["host"]})
        [jobs] = [answer for answer in self.answers if "runs/104/jobs" in answer[0]]
        jobs[3] = jobs[3].replace('"name": "Another"', '"name": "Rust host"')
        self.run_at(4, "failure", attempt=2)
        self.assertEqual(lanes(), {"lanes": ["ui"], "unbuilt": [], "warned": []})

    def test_main_that_does_not_compile_says_so_before_its_tests_end(self):
        verdict = {"sha": "a", "lane": "host", "result": "failed", "step": "check", "failed_tests": [], "failed_targets": [], "skipped_tests": [],
                   "diagnostics": [{"level": "error", "message": "unresolved import", "path": "a.rs", "line": 1}]}
        self.run_at(1, None, status="in_progress")
        self.run_at(2, "failure", path=COMPILES)
        self.job(2, name="Compile host", step="Check and lint every target", log=stamped(json.dumps(verdict)))
        known, _ = self.read()
        self.assertNotIn(RUST, known)
        self.assertEqual(known[COMPILES]["detail"].splitlines()[-2:],
                         ["Compile host: failed in Check and lint every target", "  a.rs:1: error: unresolved import"])
        self.assertEqual(known[COMPILES]["lanes"], ["host"])
        # A warning alone says nothing of tests, which this doesn't run, and a lane that compiles again is off the list.
        verdict |= {"lane": "ui", "step": "lint", "diagnostics": [{"level": "warning", "message": "said", "path": "a.rs", "line": 1}]}
        self.run_at(3, "failure", path=COMPILES)
        self.job(3, name="Compile ui", step="Check and lint every target", log=stamped(json.dumps(verdict)))
        [jobs] = [answer for answer in self.answers if "runs/103/jobs" in answer[0]]
        jobs[3] = jobs[3].replace('"name": "Another"', '"name": "Compile host"')
        entry = self.read()[0][COMPILES]
        self.assertEqual(entry["detail"].splitlines()[-2:], ["Compile ui: failed only for warnings", "  a.rs:1: warning: said"])
        self.assertEqual((entry["lanes"], entry["warned"]), ([], ["ui"]))
        # Without its log, the step says that it was the code.
        self.run_at(4, "failure", path=COMPILES)
        self.job(4, name="Compile cli", step="Check the executable as it ships", status=410, log="")
        entry = self.read()[0][COMPILES]
        self.assertEqual((entry["lanes"], entry["warned"]), (["cli"], ["ui"]))

    def test_a_failed_test_stands_while_its_lane_does_not_compile(self):
        def unbuilt(path):
            return stamped(json.dumps({"sha": "a", "lane": "host", "result": "failed", "step": "build", "failed_tests": [], "failed_targets": [],
                                       "skipped_tests": [], "diagnostics": [{"level": "error", "message": "said", "path": path, "line": 1}]}))

        self.run_at(0, "failure")
        self.lanes(0, cli="success", host=self.failed("host", "b::two"))
        self.read()
        # Said of a run that goes on, and once it ended. An error that is gone stays out.
        for number, path, status in ((1, "a.rs", "in_progress"), (1, "a.rs", "completed"), (2, "c.rs", "completed")):
            with self.subTest(number=number, status=status):
                self.run_at(number, "failure" if status == "completed" else None, status=status)
                self.lanes(number, cli="success", host=unbuilt(path))
                entry = self.read()[0][RUST]
                # What repairs only the build is no repair of the test.
                self.assertEqual((entry["failed_at"], entry["unbuilt"]), ({"host": self.commits[0]}, []))
                self.assertEqual(sorted(entry["found"]), [f"{path}: error: said (1)", "test b::two"])
                self.assertIn("test b::two", entry["detail"])
        self.assertEqual(entry["detail"].splitlines()[-2:], ["Failed before in a lane not tested since:", "  test b::two"])
        # It compiles again, and another test fails.
        self.run_at(3, "failure")
        self.lanes(3, cli="success", host=self.failed("host", "a::one"))
        entry = self.read()[0][RUST]
        self.assertEqual((entry["failed_at"], list(entry["found"])), ({"host": self.commits[3]}, ["test a::one"]))

    def test_a_pass_between_two_failures_clears_the_lanes(self):
        self.run_at(1, "failure")
        self.job(1)
        self.read()
        self.run_at(2, "success")
        self.run_at(3, "failure")
        self.job(3, name="Rust ui", log=stamped(json.dumps({"sha": "abc", "lane": "ui", "result": "none", "step": "setup"})))
        self.assertEqual(self.read()[0][RUST]["lanes"], [])

    def test_the_rust_runs_are_kept_by_commit_as_they_go_on(self):
        def stood():
            self.read()
            return {self.commits.index(sha): run["result"] for sha, run in github_runs.rust(self.state).items()}

        self.assertEqual(github_runs.rust(self.state), {})
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        # Queued, another workflow's, a branch's: none of them says main is being tested there.
        self.run_at(2, None, status="queued")
        self.run_at(3, "success", path=SCRIPTS)
        self.run_at(4, "success", head_branch="topic")
        self.assertEqual(stood(), {0: "success", 1: "running"})
        self.run_at(1, "failure")
        self.job(1)
        self.run_at(2, None, status="in_progress")
        self.assertEqual(stood(), {0: "success", 1: "failure", 2: "running"})
        # Cancelled, and the first has left the list.
        self.runs = [run for run in self.runs if run["run_number"] != 0]
        self.run_at(2, "cancelled")
        self.assertEqual(stood(), {0: "success", 1: "failure"})
        with patch.object(github_runs, "RUST_KEPT", 1):
            self.run_at(3, "success")
            self.assertEqual(stood(), {3: "success"})

    def test_a_run_another_one_started_counts_for_the_commit_its_title_has(self):
        def follows(number, conclusion, **more):
            self.run_at(number, conclusion, event="workflow_run", head_sha=self.commits[4],
                        display_title=f"Rust at {self.commits[number]}", **more)

        follows(1, "success")
        # Its commit didn't compile, so nothing was tested.
        follows(2, "skipped")
        follows(3, "failure")
        self.job(3)
        known = self.read()[0][RUST]
        self.assertEqual((known["passed"], known["sha"]), (self.commits[1], self.commits[3]))
        self.assertIn(f"failed at `{self.commits[3]}`", known["opening"])
        self.assertEqual({sha: run["result"] for sha, run in github_runs.rust(self.state).items()},
                         {self.commits[1]: "success", self.commits[3]: "failure"})
        # One that has left the list by the time it ends.
        follows(4, None, status="in_progress")
        self.read()
        follows(4, "success")
        [run] = [run for run in self.runs if run["run_number"] == 4]
        self.runs.remove(run)
        self.answers = [[f"runs/{run['id']}", 200, {}, json.dumps(run)]]
        self.assertEqual(self.read()[0][RUST]["passed"], self.commits[4])

    def test_a_commits_newest_run_says_how_it_stands(self):
        # `Rust compile` failed for want of a runner, ran again and passed.
        here = {"event": "workflow_run", "head_sha": self.commits[1], "display_title": f"Rust at {self.commits[1]}"}
        for older in ("skipped", "cancelled", "failure"):
            for newest_first in (True, False):
                with self.subTest(older=older, newest_first=newest_first):
                    self.runs = []
                    self.run_at(1, older, **here)
                    self.run_at(2, "success", **here)
                    self.runs.sort(key=lambda run: run["run_number"], reverse=newest_first)
                    self.read()
                    self.assertEqual(github_runs.rust(self.state), {self.commits[1]: {"number": 2, "result": "success"}})

    def test_a_cancelled_replaced_or_foreign_run_says_nothing(self):
        self.run_at(1, "failure")
        self.job(1)
        before = self.read()[0][RUST]
        self.run_at(2, "cancelled")
        self.run_at(3, "success", event="workflow_dispatch")
        self.run_at(4, "success", head_repository={"full_name": "someone/fork"})
        self.run_at(4, "success", path=".github/workflows/release.yml")
        self.assertEqual(self.read()[0], {RUST: before})

    def test_a_push_the_website_does_not_run_for_leaves_what_its_last_run_said(self):
        self.run_at(0, "success", path=WEBSITE)
        self.run_at(1, "failure", path=WEBSITE)
        self.job(1, name="Build website", step="Test and build website", log=stamped("##[error]Out of time"))
        failed = self.read()[0][WEBSITE]
        self.assertIn(f"[Deploy website to GitHub Pages run 1](https://github.example/runs/101) of main failed", failed["opening"])
        # Other workflows' runs, first beside it and then in its place on the list.
        self.run_at(2, "success")
        self.assertEqual(self.read()[0][WEBSITE], failed)
        self.runs = []
        self.run_at(3, "success")
        self.assertEqual(self.read()[0][WEBSITE], failed)
        # A release has it run on main without a push.
        self.run_at(4, "success", path=WEBSITE, event="workflow_dispatch")
        self.assertIsNone(self.read()[0][WEBSITE]["detail"])

    def test_a_nightly_failure_stands_whatever_a_push_runs_until_the_mac_passes(self):
        self.run_at(0, "success", path=MAC, event="workflow_dispatch")
        self.run_at(1, "failure", path=MAC, event="schedule")
        self.job(1, name="Behavior on Apple Silicon", step="Files, folders, ports and tools", log=stamped("""##[group]Run scripts/test-macos system
##[group]os
test volumes::fine ... ok
test volumes::unmounts ... FAILED
error: test failed, to rerun pass `-p cagents-os --lib`
##[endgroup]
##[error]os failed
test-macos: failed: os
##[error]Process completed with exit code 1."""))
        failed = self.read()[0][MAC]
        self.assertIn("[macOS behavior run 1](https://github.example/runs/101) of main failed", failed["opening"])
        self.assertEqual(failed["detail"].splitlines()[-5:], [
            "Behavior on Apple Silicon: failed in Files, folders, ports and tools",
            "  test volumes::unmounts ... FAILED",
            "  error: test failed, to rerun pass `-p cagents-os --lib`",
            "  os failed",
            "  test-macos: failed: os"])
        # Newer runs that pass: another workflow's, and this one's for a push, for a branch and in a fork.
        self.run_at(2, "success")
        self.run_at(2, "success", path=MAC)
        self.run_at(3, "success", path=MAC, event="workflow_dispatch", head_branch="fix")
        self.run_at(4, "success", path=MAC, event="schedule", head_repository={"full_name": "someone/fork"})
        known = self.read()[0]
        self.assertEqual(known[MAC], failed)
        self.assertIsNone(known[RUST]["detail"])
        # Nor does a night's run speak for what a push runs.
        self.run_at(3, "failure")
        self.job(3)
        red = self.read()[0][RUST]
        self.run_at(4, "success", event="schedule")
        self.assertEqual(self.read()[0][RUST], red)
        # Started by hand on main, it confirms a fix the same day.
        self.runs = [run for run in self.runs if run["path"] == RUST]
        self.run_at(4, "success", path=MAC, event="workflow_dispatch")
        known = self.read()[0]
        self.assertIsNone(known[MAC]["detail"])
        self.assertEqual(known[RUST], red)

    def test_a_run_going_again_neither_clears_nor_repeats_its_failure(self):
        self.run_at(1, "success")
        self.run_at(2, "failure")
        self.job(2)
        failed = self.read()[0][RUST]
        self.runs = [run for run in self.runs if run["run_number"] == 1]
        self.assertEqual(self.read()[0][RUST], failed)
        self.run_at(2, "success", attempt=2)
        self.assertIsNone(self.read()[0][RUST]["detail"])

    def test_each_workflow_is_judged_by_its_own_runs(self):
        self.run_at(1, "success")
        self.run_at(2, "failure", path=SCRIPTS)
        self.job(2, name="Script contracts 1", step="Run this job's suites", log=stamped("""##[group]Run exec run --units
##[group]a passing suite
error: printed by a fixture
##[endgroup]
##[group]a suite 1/2
======
FAIL: test_a (__main__.Case.test_a)
ERROR: test_b (__main__.Case.test_b)
##[endgroup]
a suite 1/2: FAIL (exit 1)
Started another
##[group]release signatures
OK
##[endgroup]
release signatures: FAIL (exit 3)
release signatures reads install.sh, which its entry does not declare
##[error]Process completed with exit code 3.
Post job cleanup."""))
        known, _ = self.read()
        self.assertIsNone(known[RUST]["detail"])
        self.assertEqual(known[SCRIPTS]["detail"].splitlines()[4:10], [
            "Script contracts 1: failed in Run this job's suites",
            "  a suite 1/2: FAIL (exit 1)",
            "    FAIL: test_a (__main__.Case.test_a)",
            "    ERROR: test_b (__main__.Case.test_b)",
            "  release signatures: FAIL (exit 3)",
            "    release signatures reads install.sh, which its entry does not declare"])

    def test_it_asks_at_most_once_an_interval_and_not_before_it_may(self):
        self.run_at(1, "success")
        self.assertEqual(len(self.read()[1]), 1)
        self.assertEqual(self.read(wait=github_runs.INTERVAL - 1)[1], [])
        self.assertEqual(self.read(wait=10, not_before=self.now + 60)[1], [])
        self.assertEqual(len(self.read(wait=60)[1]), 1)

    def test_a_limited_request_waits_as_long_as_github_says(self):
        self.run_at(1, "failure")
        limits = (({"Retry-After": "900"}, "", 900),
                  ({"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": "{reset}"}, "", 1800),
                  ({}, "You have exceeded a secondary rate limit", github_runs.LIMITED))
        for headers, body, wait in limits:
            with self.subTest(headers=headers):
                self.answers = []
                start = self.now + github_runs.INTERVAL
                headers = {name: value.format(reset=start + wait) for name, value in headers.items()}
                # Refused at the log, so the whole failure is read again later.
                self.job(1, log=body, status=403, headers=headers)
                known, asked = self.read()
                self.assertEqual((known, len(asked)), ({}, 3))
                self.assertIn("HTTP 403", self.said.getvalue())
                self.assertEqual(self.read(wait=wait - 1)[1], [])
                self.now += 1
        self.answers = []
        self.job(1)
        self.assertIn("test one::breaks", self.read(wait=0)[0][RUST]["detail"])

    def test_a_log_that_is_gone_still_leaves_the_job_and_step(self):
        self.run_at(1, "failure")
        self.job(1, status=410, log="")
        self.assertIn("Rust cli: failed in Test\n  its log could not be read: HTTP 410", self.read()[0][RUST]["detail"])

    def test_a_log_nobody_could_read_leaves_the_lane_to_its_step(self):
        self.run_at(1, "failure")
        self.job(1, status=403, log="no")
        entry = self.read()[0][RUST]
        self.assertIn("its log could not be read", entry["detail"])
        self.assertEqual(entry["lanes"], ["cli"])

    def test_a_commit_the_checkout_lacks_is_fetched_for_the_list(self):
        elsewhere = self.root / "elsewhere"
        self.git("clone", "-q", str(self.repo), str(elsewhere))
        self.git("-C", str(self.repo), "remote", "add", "origin", str(elsewhere))
        self.repo, here = elsewhere, self.repo
        self.commits[3] = self.commit("change made elsewhere")
        self.repo = here
        self.run_at(2, "success")
        self.run_at(3, "failure")
        self.job(3)
        self.assertIn(" change made elsewhere", self.read()[0][RUST]["detail"])
        self.assertFalse((here / ".git/FETCH_HEAD").exists())

    def test_a_run_that_leaves_the_list_before_it_ends_is_still_judged(self):
        self.run_at(1, None, status="in_progress")
        self.read()
        going, self.runs = self.runs[0], []
        self.answers = [["actions/runs/101", 200, {}, json.dumps(going)]]
        self.run_at(2, "success", path=SCRIPTS)
        self.assertNotIn(RUST, self.read()[0])
        self.answers = [["actions/runs/101", 200, {}, json.dumps(going | {"status": "completed", "conclusion": "failure"})]]
        self.job(1)
        self.run_at(3, "success", path=SCRIPTS)
        known, asked = self.read()
        self.assertEqual(known[RUST]["lanes"], ["cli"])
        self.assertIn("actions/runs/101", asked)
        self.run_at(4, "success", path=SCRIPTS)
        self.assertEqual(len(self.read()[1]), 1)

    def test_a_run_off_the_list_is_judged_though_the_list_stays_as_it_was(self):
        self.run_at(1, None, status="in_progress")
        self.read()
        going, self.runs = self.runs[0], []
        self.run_at(2, "success", path=SCRIPTS)
        self.answers = [["actions/runs/101", 200, {}, json.dumps(going)]]
        self.read()
        self.answers = [["actions/runs/101", 200, {}, json.dumps(going | {"status": "completed", "conclusion": "success"})]]
        self.assertEqual(self.read()[0][RUST]["passed"], self.commits[1])
        self.assertEqual(len(self.read()[1]), 1)

    def test_runs_that_ended_off_the_list_are_not_asked_for_while_another_stays_unread(self):
        self.run_at(1, None, status="in_progress")
        self.run_at(2, None, path=SCRIPTS, status="in_progress")
        self.read()
        ended = {run["path"]: run | {"status": "completed"} for run in self.runs}
        self.runs = []
        self.answers = [["runs/101/jobs", 502, {}, ""],
                        ["actions/runs/101", 200, {}, json.dumps(ended[RUST] | {"conclusion": "failure"})],
                        ["actions/runs/102", 200, {}, json.dumps(ended[SCRIPTS] | {"conclusion": "success"})]]
        self.assertEqual(list(self.read()[0]), [SCRIPTS])
        _, asked = self.read()
        self.assertEqual([path for path in asked if path.startswith("actions/runs/10")],
                         ["actions/runs/101", "actions/runs/101/jobs?per_page=100"])
        self.job(1)
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli"])
        self.assertEqual(len(self.read()[1]), 1)

    def test_a_rerun_that_ended_off_the_list_is_asked_for_until_its_jobs_are_read(self):
        self.run_at(1, "failure")
        self.job(1)
        self.read()
        self.run_at(1, None, status="in_progress", attempt=2)
        self.read()
        ended = self.runs[0] | {"status": "completed", "conclusion": "failure"}
        self.runs = []
        self.answers = [["runs/101/jobs", 502, {}, ""], ["actions/runs/101", 200, {}, json.dumps(ended)]]
        self.assertEqual(self.read()[0][RUST]["attempt"], 1)
        self.job(1)
        self.assertEqual(self.read()[0][RUST]["attempt"], 2)

    def test_a_workflow_nobody_answers_for_leaves_the_others_their_turn(self):
        self.run_at(1, "failure")
        self.run_at(2, "failure", path=SCRIPTS)
        self.job(2, name="Script contracts 1", log=stamped("a suite 1/2: FAIL (exit 1)"))
        known, _ = self.read()
        self.assertEqual(list(known), [SCRIPTS])
        # The same list is read again for the one that is missing.
        self.job(1)
        self.assertEqual(set(self.read()[0]), {RUST, SCRIPTS})

    def test_hours_without_a_word_are_reported(self):
        def quiet():
            return github_runs.quiet(self.repo, self.state)

        self.assertIsNone(quiet())
        landed = int(self.git("-C", str(self.repo), "log", "-1", "--format=%ct", self.commits[2]))
        self.now = landed
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commits[1])
        self.run_at(1, "success")
        self.read()
        self.now += github_runs.QUIET * 2
        self.read()
        self.assertIsNone(quiet(), "nothing landed since")
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commits[4])
        said = quiet()
        self.assertIn(f"tested every lane since the one at {self.commits[1][:12]}", said)
        self.assertTrue(said.endswith(" change 2"), said)
        # What the workflow does not run for is not waited for.
        self.git("-C", str(self.repo), "checkout", "-q", "--detach", self.commits[1])
        for path in ("docs/a/b.md", "website/index.html", "mobile/app.kt"):
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text("new\n")
        # As the last change, so that only those files differ.
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commit("change 1"))
        self.assertIsNone(quiet())
        (self.repo / "docs/a/b.sh").write_text("new\n")
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commit("a script"))
        self.assertTrue(quiet().endswith(" a script"))
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commits[4])
        # A run in progress says nothing yet, and one that ends does.
        self.run_at(4, None, status="in_progress")
        self.read()
        self.assertEqual(quiet(), said)
        self.run_at(4, "failure")
        self.job(4)
        self.read()
        self.assertIsNone(quiet())
        # Going again takes nothing back.
        self.run_at(4, None, status="in_progress", attempt=2)
        self.read()
        self.assertIsNone(quiet())
        with patch.object(github_runs, "ask", side_effect=[github_runs.Refused("no network"), github_runs.Refused("still none")]):
            self.read()
            self.assertIsNone(quiet())
            self.read(wait=github_runs.QUIET)
        self.assertRegex(quiet(), r"could not all be read since [\d-]+ [\d:]+ UTC: no network")
        self.read()
        self.assertIsNone(quiet())
        # Neither is a failure whose jobs stay unread passed over.
        self.answers = []
        self.run_at(4, "failure", attempt=3)
        self.read()
        self.assertIsNone(quiet())
        self.read(wait=github_runs.QUIET)
        self.assertIn("could not all be read", quiet())

    def nightly(self):
        """The Mac's run becomes due each day. Returns when it next is, what `read` asks of it at a
        time, and the paths that list its runs and start one."""
        self.commit("a nightly run", MAC, 'on:\n  schedule:\n    - cron: "41 9 * * *"\n')
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", "HEAD")

        def asked(at):
            return [path for path in self.read(wait=at - self.now)[1] if "/workflows/" in path]

        workflow = "actions/workflows/macos.yml"
        return ((20 * 24 + 9) * 60 + 41) * 60, asked, f"{workflow}/runs?branch=main&per_page=20", f"{workflow}/dispatches"

    def test_a_daily_run_that_github_leaves_out_is_started_an_hour_late(self):
        hour = 60 * 60
        due, asked, runs, start = self.nightly()
        # Yesterday's is long off the list of main's newest runs, and no run of a branch counts.
        self.now = due - 24 * hour + 300
        listed = [{"path": MAC, "run_number": 1, "event": "schedule", "head_branch": "main",
                   "head_repository": {"full_name": REPOSITORY}, "created_at": self.stamp()}]
        self.answers = [["workflows/macos.yml/runs", 200, {}, json.dumps({"workflow_runs": listed})], [start, 204, {}, ""]]
        self.assertEqual(asked(due - 2 * hour), [runs], "yesterday's came")
        self.assertEqual(asked(due - hour), [], "which is remembered")
        self.now = due + 600
        self.run_at(1, "success", path=MAC, event="workflow_dispatch", head_branch="a/branch")
        self.assertEqual(asked(due + hour - 300), [])
        self.assertEqual(asked(due + hour + 1), [runs, start])
        self.assertEqual(json.loads((self.root / "asked").read_text().splitlines()[-1])[3:-1], ["--method", "POST", "-f", "ref=main"])
        self.assertEqual(self.said.getvalue(), "main-build-sentinel: macOS behavior started, as GitHub had not\n")
        self.assertEqual(asked(due + 24 * hour), [], "once a day")

        # GitHub's own within the hour is enough, and so is one that a person started.
        for day, event in ((1, "schedule"), (2, "workflow_dispatch")):
            self.now = due + day * 24 * hour + 50 * 60
            self.run_at(1 + day, None, path=MAC, event=event, status="queued")
            self.assertEqual(asked(due + (day * 24 + 1) * hour + 1), [], event)
            self.assertEqual(asked(due + (day + 1) * 24 * hour), [], event)

        # One that GitHub refuses is tried again an hour later, and hides nothing that was read.
        self.answers[-1] = [start, 403, {}, "Resource not accessible"]
        self.run_at(4, "failure")
        self.job(4)
        self.assertEqual(asked(due + 73 * hour + 1), [runs, start])
        self.assertRegex(self.said.getvalue(), r"^main-build-sentinel: macOS behavior could not be started: .+ HTTP 403\n$")
        known, _ = self.read()
        self.assertEqual(known[RUST]["lanes"], ["cli"])
        self.assertEqual(asked(due + 74 * hour - 300), [])
        self.assertEqual(asked(due + 74 * hour + 1), [runs, start])

        # One started while the clock was a day ahead stands for none that comes due once it is right.
        self.answers[-1] = [start, 204, {}, ""]
        self.assertEqual(asked(due + 121 * hour + 1), [runs, start])
        self.assertEqual(asked(due + 97 * hour + 1), [runs, start])
        self.assertEqual(asked(due + 98 * hour + 1), [])

    def test_a_daily_run_no_machine_took_says_nothing_and_is_started_again_an_hour_later(self):
        hour = 60 * 60
        due, asked, runs, start = self.nightly()
        self.answers = [["workflows/macos.yml/runs", 200, {}, json.dumps({"workflow_runs": []})], [start, 204, {}, ""]]

        def idle(number, **more):
            self.run_at(number, "failure", path=MAC, **more)
            self.lanes(number, prefix="", **{"macOS behavior": "untaken"})

        self.now = due
        self.run_at(1, "failure", path=MAC, event="schedule")
        self.job(1, name="macOS behavior")
        self.assertEqual(asked(due + 600), [])
        failed, _ = self.read()
        self.assertIn("macOS behavior: failed in Test", failed[MAC]["detail"])

        # The next one leaves that failure as it was, and one that passed since cleared it.
        self.now = due + 24 * hour
        idle(2, event="schedule")
        self.assertEqual(asked(due + 24 * hour + 600), [], "a machine may be long in coming")
        known, _ = self.read()
        self.assertEqual({name: known[MAC][name] for name in ("opening", "detail", "found")},
                         {name: failed[MAC][name] for name in ("opening", "detail", "found")})
        self.assertEqual(asked(due + 25 * hour - 300), [])
        self.assertEqual(asked(due + 25 * hour + 601), [runs, start])
        self.assertEqual(asked(due + 26 * hour), [], "once")
        self.run_at(3, "success", path=MAC, event="workflow_dispatch")
        idle(4, event="workflow_dispatch")
        self.assertEqual(asked(due + 27 * hour), [])
        known, _ = self.read()
        self.assertIsNone(known[MAC]["detail"])
        self.assertEqual(known[MAC]["passed"], self.commits[3])
        self.assertIn("runs/103) passed at", known[MAC]["recovery"])
        self.assertEqual(asked(due + 28 * hour + 1), [runs, start])

        # A failure after it is told as ever, and the day's run has come.
        self.run_at(4, "failure", path=MAC, attempt=2, event="workflow_dispatch")
        self.job(4, name="macOS behavior")
        self.assertEqual(asked(due + 29 * hour + 600), [])
        self.assertIn("macOS behavior: failed in Test", self.read()[0][MAC]["detail"])
        self.assertEqual(asked(due + 48 * hour), [])

    def test_a_narrow_macos_dispatch_neither_clears_failure_nor_suppresses_daily_run(self):
        hour = 60 * 60
        due, asked, runs, start = self.nightly()
        self.answers = [["workflows/macos.yml/runs", 200, {}, json.dumps({"workflow_runs": []})], [start, 204, {}, ""]]

        self.now = due
        self.run_at(1, "failure", path=MAC, event="schedule", display_title="macOS behavior")
        self.job(1, name="macOS behavior")
        failed, _ = self.read()
        self.assertIn("macOS behavior: failed in Test", failed[MAC]["detail"])

        # A passing narrow dispatch on main must neither clear the failure nor count as the day's run.
        self.now = due + 24 * hour + 30 * 60
        narrow_title = "macOS behavior [narrow: step=daemon suite=chat-host filter=push_tests]"
        self.run_at(2, "success", path=MAC, event="workflow_dispatch", display_title=narrow_title)
        known, _ = self.read()
        self.assertEqual(known[MAC]["detail"], failed[MAC]["detail"])
        self.assertIsNone(known[MAC].get("passed"))
        self.assertEqual(asked(due + 25 * hour + 1), [runs, start])

        # A failing narrow dispatch on main must not replace main's reported state either.
        self.run_at(3, "failure", path=MAC, event="workflow_dispatch", display_title=narrow_title)
        self.job(3, name="macOS behavior")
        self.assertEqual(self.read()[0][MAC]["detail"], failed[MAC]["detail"])

    def test_a_daily_run_no_machine_took_hides_no_failure(self):
        self.run_at(1, "success", path=MAC, event="schedule")
        self.run_at(2, "failure", path=MAC, event="schedule")
        self.job(2, name="macOS behavior")
        self.run_at(3, "failure", path=MAC, event="workflow_dispatch")
        self.lanes(3, prefix="", **{"macOS behavior": "untaken"})
        known, _ = self.read()
        self.assertIn("macOS behavior: failed in Test", known[MAC]["detail"], "nobody read the one before it yet")
        self.assertEqual(known[MAC]["passed"], self.commits[1])

        # A job that ran until GitHub stopped it had a machine, and so did one that failed.
        for attempt, (jobs, said) in enumerate([
                ({"macOS behavior": "cancelled"}, "No job failed"),
                ({"Another": "untaken", "macOS behavior": stamped("##[error]No such file")}, "macOS behavior: failed in Test")], 1):
            self.run_at(4, "failure", path=MAC, attempt=attempt, event="schedule")
            self.lanes(4, prefix="", **jobs)
            known, _ = self.read()
            self.assertIn(said, known[MAC]["detail"])
            self.assertNotIn("idle", known[MAC])

    def test_the_files_no_rust_run_is_for_are_the_workflows_own(self):
        listed = (ROOT / COMPILES).read_text().partition("paths-ignore:\n")[2]
        self.assertEqual(tuple(re.findall(r'^ +- "(.+)"\n', listed.partition("  # ")[0], re.MULTILINE)), github_runs.RUST_IGNORES)

    def test_a_log_without_a_verdict_blames_no_lane(self):
        self.run_at(1, "failure")
        self.job(1, log=stamped("##[group]Run python3 -I -B scripts/rust-ci test cli\nNo space left on device\n##[error]failed"))
        self.assertEqual(self.read()[0][RUST]["lanes"], [])

    def test_a_runner_shutdown_log_is_reported_as_unjudged_and_blames_no_lane(self):
        self.run_at(1, "failure")
        self.job(1, name="Rust ui", log=stamped(
            "##[group]Run python3 -I -B scripts/rust-ci build ui\n"
            "   Compiling cagents-ui v0.2.20\n"
            "##[error]Process completed with exit code 143.\n"
            "##[error]The runner has received a shutdown signal. This can happen when the runner service is stopped.\n"))
        entry = self.read()[0][RUST]
        self.assertEqual(entry["lanes"], [])
        self.assertIn("not judged: the runner received a shutdown signal", entry["detail"])
        self.assertNotIn("Compiling cagents-ui", entry["detail"])

        # A real test failure quoting the shutdown string in a traceback must NOT be hijacked.
        self.run_at(2, "failure", path=SCRIPTS)
        self.job(2, name="Script contracts 1", log=stamped(
            "##[group]Run scripts/script-contracts\n"
            "FAIL: test_shutdown (__main__.Tests.test_shutdown)\n"
            "AssertionError: 'The runner has received a shutdown signal.' not found\n"
            "suite 1/1: FAIL (exit 1)\n"
            "##[error]Process completed with exit code 1.\n"))
        script_entry = self.read()[0][SCRIPTS]
        self.assertNotIn("not judged: the runner received a shutdown signal", script_entry["detail"])
        self.assertIn("FAIL: test_shutdown", script_entry["detail"])

    def test_no_answer_keeps_what_is_known(self):
        self.run_at(1, "success")
        known, _ = self.read()
        with patch.object(github_runs, "ask", side_effect=github_runs.Refused("no network")):
            self.assertEqual(self.read()[0], known)
        self.assertIn("no network", self.said.getvalue())


HEADING = "Likely (changed a file or test named below):"


class Suspects(GitHub):
    """Which of the commits since the last pass an issue names first."""

    def setUp(self):
        super().setUp()
        self.commits = self.commits[-1:] + [
            self.commit("rename a field", "src/a.rs", "one\n"),
            self.commit("add a test", "src/tests.rs", "fn it_breaks() {}\nfn it_breaks_too() {}\n"),
            self.commit("both", "src/a.rs", "two\n"),
            self.commit("something else")]

    def verdict(self, lane="host", errors=(), tests=(), step="check", level="error"):
        return stamped(json.dumps({
            "sha": "a", "lane": lane, "result": "failed", "step": step, "failed_targets": [], "skipped_tests": [],
            "diagnostics": [{"level": level, "message": "said", "path": path, "line": 1} for path in errors],
            "failed_tests": [{"target": None, "test": test} for test in tests]}))

    def likely(self, path=RUST):
        lines = self.read()[0][path]["detail"].splitlines()
        if HEADING not in lines:
            return []
        start = lines.index(HEADING) + 1
        return [line.split(" ", 3)[3] for line in lines[start:lines.index("", start)]]

    def test_the_commits_that_changed_what_failed_come_first(self):
        self.run_at(0, "success")
        self.read()
        self.run_at(4, "failure")
        self.job(4, name="Rust host", log=self.verdict(errors=["src/a.rs"], tests=["app::tests::it_breaks"]))
        detail = self.read()[0][RUST]["detail"].splitlines()
        short = [self.git("-C", str(self.repo), "rev-parse", "--short", commit) for commit in self.commits]
        self.assertEqual(detail[2:13], [
            HEADING, f"  {short[3]} both", f"  {short[1]} rename a field", f"  {short[2]} add a test", "",
            f"Commits since {self.commits[0][:12]}, which passed:",
            *(f"  {short[index]} {said}" for index, said in ((4, "something else"), (3, "both"), (2, "add a test"), (1, "rename a field"))), ""])

    def test_a_main_that_no_longer_compiles_for_a_mac_names_the_commit(self):
        path = ".github/workflows/rust-macos.yml"
        self.run_at(0, "success", path=path)
        self.read()
        self.run_at(4, "failure", path=path)
        self.job(4, name="Compile for a Mac", step="Compile what ships", log=self.verdict(lane="macos", errors=["src/tests.rs"]))
        entry = self.read()[0][path]
        self.assertIn(f"[Rust for a Mac run 4](https://github.example/runs/104) of main failed at `{self.commits[4]}`", entry["opening"])
        self.assertEqual(self.likely(path), ["add a test"])
        self.assertIn("  src/tests.rs:1: error: said", entry["detail"])
        # It ends with the next run that passes.
        self.commits.append(self.commit("mend it", "src/tests.rs", "fn mended() {}\n"))
        self.run_at(5, "success", path=path)
        self.assertIsNone(self.read()[0][path]["detail"])

    def test_nothing_is_likely_when_no_commit_changed_what_failed(self):
        self.run_at(0, "success")
        self.read()
        self.run_at(4, "failure")
        # A name inside another's, a file main never had, a dependency's, and an error beside which there are warnings.
        self.job(4, name="Rust host", log=self.verdict(tests=["it_brea", "src/lib.rs - doc (line 3)"], errors=["src/gone.rs", "/registry/b.rs"]))
        self.assertEqual(self.likely(), [])
        self.job(4, name="Rust host", log=self.verdict(errors=["src/a.rs"], level="warning"))
        self.run_at(4, "failure", attempt=2)
        self.assertEqual(self.likely(), [])

    def test_a_lane_is_judged_from_its_own_last_pass(self):
        self.run_at(0, "success")
        self.read()
        self.run_at(2, "failure")
        self.job(2, name="Rust ui", log=self.verdict("ui", ["src/a.rs"]))
        [jobs] = [answer for answer in self.answers if "runs/102/jobs" in answer[0]]
        jobs[3] = jobs[3].replace('"name": "Another"', '"name": "Rust host"')
        self.assertEqual(self.likely(), ["rename a field"])
        # The host lane passed there, so what came before didn't break it.
        self.run_at(4, "failure")
        self.job(4, name="Rust host", log=self.verdict("host", ["src/a.rs"]))
        entry = self.read()[0][RUST]
        self.assertIn(" both\n", entry["detail"].split("Commits since")[0])
        self.assertNotIn("rename a field", entry["detail"].split("Commits since")[0])
        self.assertIn(f"Commits since {self.commits[0][:12]}", entry["detail"])

    def test_a_pass_of_the_whole_run_counts_for_each_lane(self):
        self.run_at(0, "failure")
        self.job(0, name="Rust ui", log=self.verdict("ui", ["src/a.rs"]))
        [jobs] = [answer for answer in self.answers if "runs/100/jobs" in answer[0]]
        jobs[3] = jobs[3].replace('"name": "Another"', '"name": "Rust host"')
        self.read()
        self.run_at(2, "success")
        self.run_at(3, "failure")
        self.job(3, name="Rust host", log=self.verdict(errors=["src/a.rs"]))
        self.assertEqual(self.likely(), ["both"])

    def test_a_failed_python_test_is_looked_up_by_name(self):
        self.commits[4] = self.commit("test it", "tests/it.py", "def test_it(self):\n")
        self.run_at(0, "success", path=SCRIPTS)
        self.read()
        self.run_at(4, "failure", path=SCRIPTS)
        self.job(4, name="Script contracts 1", log=stamped("##[group]Run it\nFAIL: test_it (__main__.Case.test_it)\nit 1/1: FAIL (exit 1)\n##[error]No"))
        self.assertEqual(self.likely(SCRIPTS), ["test it"])

    def test_a_merge_is_named_for_what_it_brought_and_shows_none_of_it(self):
        self.git("-C", str(self.repo), "checkout", "-q", "-b", "topic", self.commits[3])
        self.commit("on a branch", "src/c.rs", "fn deep() {}\n")
        self.git("-C", str(self.repo), "checkout", "-q", "main")
        self.git("-C", str(self.repo), "merge", "-q", "--no-ff", "-m", "merge it", "topic")
        merge = self.git("-C", str(self.repo), "rev-parse", "--short", "HEAD")
        for search in (github_runs.on_path("src/c.rs"), github_runs.on_test("a::deep")):
            self.assertEqual(github_runs.suspects(self.repo, "HEAD", [(self.commits[0], search)]), [HEADING, f"  {merge} merge it"])

    def test_only_the_likeliest_are_named(self):
        self.commits[4:] = [self.commit(f"edit {index}", "src/b.rs", f"{index}\n") for index in range(github_runs.SUSPECTS_SHOWN + 2)]
        searches = [(self.commits[0], github_runs.on_path("src/b.rs"))]
        found = github_runs.suspects(self.repo, self.commits[-1], searches)
        self.assertEqual(len(found), github_runs.SUSPECTS_SHOWN + 2)
        self.assertEqual(found[-1], "  and 2 more")

    def test_a_log_names_the_files_and_tests_that_failed(self):
        log = """warning: unused
  --> src/w.rs:1:2
error[E0063]: missing field
   --> src/a.rs:10:5
test a::one ... FAILED
test a::two ... ok
"""
        self.assertEqual(github_runs.log_searches(log, False), [github_runs.on_path("src/a.rs"), github_runs.on_test("a::one")])
        self.assertEqual(github_runs.log_searches(log.partition("test ")[0], True), [github_runs.on_path("src/w.rs")])


    def test_what_failed_is_the_same_wherever_it_is_seen_again(self):
        self.run_at(0, "success")
        self.read()
        self.run_at(3, "failure")
        self.job(3, name="Rust host", log=self.verdict(errors=["src/a.rs", "src/a.rs", "src/tests.rs"], tests=["it_breaks"]))
        before = self.read()[0][RUST]["found"]
        self.assertEqual(list(before), ["src/a.rs: error: said (1)", "src/a.rs: error: said (2)", "src/tests.rs: error: said (1)", "test it_breaks"])
        # In another run, in another lane, further down the file.
        self.run_at(4, "failure")
        self.job(4, name="Rust ui", log=self.verdict(lane="ui", errors=["src/tests.rs", "src/a.rs"]).replace('"line": 1', '"line": 9'))
        after = self.read()[0][RUST]["found"]
        self.assertLess(set(after), set(before))
        self.assertEqual(after["src/a.rs: error: said (1)"]["says"], "src/a.rs:9: error: said")

    def test_a_comment_says_what_failed_and_the_commits_likely_to_have_broken_it(self):
        self.run_at(0, "success")
        self.read()
        self.run_at(4, "failure")
        self.job(4, name="Rust host", log=self.verdict(errors=["src/tests.rs"], tests=["never_there"]))
        found = self.read()[0][RUST]["found"]
        short = self.git("-C", str(self.repo), "rev-parse", "--short", self.commits[2])
        run = f"New in GitHub's [Rust run 4](https://github.example/runs/104) at `{self.commits[4]}`:"
        self.assertEqual(github_runs.remark(self.repo, found),
                         f"{run}\n\n```text\n{HEADING}\n  {short} add a test\n\nsrc/tests.rs:1: error: said\ntest never_there\n```")
        # No list is too long for a comment, and none ends its block.
        many = {str(index): found["test never_there"] | {"says": f"test ```{index}"} for index in range(github_runs.LINES_SHOWN + 2)}
        said = github_runs.remark(self.repo, many)
        self.assertTrue(said.endswith("\nand 2 more\n```"), said[-60:])
        self.assertEqual(said.count("```"), 2)


    def test_a_failure_returned_when_its_lane_passed_after_it_was_seen(self):
        def returned(seen_at, passed, failed=4):
            return github_runs.returned(self.repo, self.commits[seen_at], {
                "passed": passed if passed is None else self.commits[passed], "sha": self.commits[failed]})

        self.assertTrue(returned(1, 2))
        # It passed before it was seen, as in an older run that ends later, or on the same commit, as a rerun can.
        self.assertFalse(returned(2, 1))
        self.assertFalse(returned(2, 2))
        self.assertFalse(returned(2, None))


class UnderWay(GitHub):
    """A Rust run on main whose lanes end one after another."""

    def test_a_job_that_failed_is_told_before_its_run_ends(self):
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=None, host=None, ui=None)
        self.assertIsNone(self.read()[0][RUST]["detail"])
        # The list of runs stays as it was when only a job ends.
        self.lanes(1, cli=self.failed("cli", "a::one"), host=None, ui="success")
        known, asked = self.read()
        self.assertEqual(asked, ["actions/runs?branch=main&per_page=100", "actions/runs/101/jobs?per_page=100", "actions/jobs/1000/logs"])
        entry = known[RUST]
        self.assertIn(f"of main failed at `{self.commits[1]}`. It has not finished, so more may fail.", entry["opening"])
        self.assertTrue(entry["detail"].startswith(f"Run 1, attempt 1, at {self.commits[1]}, not finished\n"), entry["detail"])
        self.assertIn("\nRust cli: failed in Test\n  test a::one", entry["detail"])
        self.assertEqual(entry["lanes"], ["cli"])
        # Nothing new costs two conditional requests.
        self.assertEqual(self.read(), (known, asked[:2]))
        # Another job, then the end.
        self.lanes(1, cli=self.failed("cli", "a::one"), host=self.failed("host", "b::two"), ui="success")
        known, asked = self.read()
        # Only the log it has not read.
        self.assertEqual(asked[1:], ["actions/runs/101/jobs?per_page=100", "actions/jobs/1001/logs"])
        entry = known[RUST]
        self.assertIn("test b::two", entry["detail"])
        self.assertEqual(entry["lanes"], ["cli", "host"])
        self.run_at(1, "failure")
        known, asked = self.read()
        self.assertEqual(asked[1:], ["actions/runs/101/jobs?per_page=100"])
        entry = known[RUST]
        self.assertIn("test b::two", entry["detail"])
        self.assertNotIn("not finished", entry["opening"] + entry["detail"])
        self.assertEqual(entry["lanes"], ["cli", "host"])
        self.assertEqual(len(self.read()[1]), 1)

    def test_a_run_that_goes_on_clears_no_lane_and_hides_no_failure(self):
        self.run_at(0, "failure")
        self.lanes(0, cli=self.failed("cli", "a::one"), host="success")
        self.read()
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli="success", host=None)
        self.assertEqual(self.read()[0][RUST]["lanes"], ["cli"])
        self.lanes(1, cli="success", host=self.failed("host", "b::two"))
        entry = self.read()[0][RUST]
        self.assertEqual(entry["failed_at"], {"cli": self.commits[0], "host": self.commits[1]})
        self.assertIn("test a::one", entry["detail"])
        self.assertEqual(list(entry["found"]), ["test a::one", "test b::two"])
        self.assertLess(entry["detail"].index("test b::two"), entry["detail"].index("test a::one"))
        # Before the run ends, a lane that only warns there is as red as it was.
        self.lanes(1, cli=self.failed("cli", "a::one").replace('"tests"', '"lint"'), host=self.failed("host", "b::two"))
        entry = self.read()[0][RUST]
        self.assertEqual((entry["lanes"], entry["warned"]), (["cli", "host"], []))
        self.lanes(1, cli="success", host=self.failed("host", "b::two"))
        self.run_at(1, "failure")
        self.assertEqual(self.read()[0][RUST]["failed_at"], {"host": self.commits[1]})

    def test_an_earlier_run_that_passes_leaves_what_a_later_one_said(self):
        self.run_at(0, "success")
        for number in (1, 2):
            self.run_at(number, None, status="in_progress")
        self.lanes(1, cli=None)
        self.lanes(2, cli=self.failed("cli", "a::one"), ui=None)
        self.assertIn(f"Commits since {self.commits[0][:12]}", self.read()[0][RUST]["detail"])
        self.run_at(1, "success")
        # The commits it cleared are suspected no more.
        self.assertIn(f"Commits since {self.commits[1][:12]}", self.read()[0][RUST]["detail"])
        self.run_at(3, "success")
        self.assertIsNone(self.read()[0][RUST]["detail"])
        self.assertEqual(len(self.read()[1]), 1, "a run that no longer matters is still read")

    def test_what_a_run_said_stands_when_it_is_cancelled_or_goes_again(self):
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=self.failed("cli", "a::one"), ui=None)
        said = self.read()[0][RUST]
        self.run_at(1, "cancelled")
        self.assertEqual(self.read()[0][RUST], said)
        self.assertEqual(len(self.read()[1]), 1)
        self.run_at(1, None, status="in_progress", attempt=2)
        self.lanes(1, cli=None, ui=None)
        self.assertEqual(self.read()[0][RUST], said)
        self.run_at(1, "success", attempt=2)
        self.assertIsNone(self.read()[0][RUST]["detail"])

    def test_a_lane_that_failed_just_before_its_run_was_cancelled_is_told(self):
        for host_failed, said in ((True, ["cli", "host"]), (False, ["host"])):
            with self.subTest(host_failed=host_failed):
                self.setUp()
                self.run_at(0, "success")
                self.run_at(1, None, status="in_progress")
                self.lanes(1, cli=None, host=self.failed("host", "b::two") if host_failed else None, ui=None)
                self.read()
                self.run_at(1, "cancelled")
                lanes = {"cli": self.failed("cli", "a::one")} if host_failed else {"cli": "success"}
                self.lanes(1, **lanes, host=self.failed("host", "b::two"), ui="cancelled")
                read, self.answers = self.answers, [["runs/101/jobs", 502, {}, ""]]
                self.read()
                self.answers = read
                entry = self.read()[0][RUST]
                self.assertEqual(sorted(entry["lanes"]), said)
                self.assertNotIn("not finished", entry["detail"])
                self.assertEqual(len(self.read()[1]), 1, "it is read again")

    def test_a_cancelled_run_in_which_nothing_failed_says_nothing(self):
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=None, ui=None)
        self.read()
        self.run_at(1, "cancelled")
        self.lanes(1, cli="success", ui="cancelled")
        self.assertIsNone(self.read()[0][RUST]["detail"])
        self.assertEqual(len(self.read()[1]), 1, "it is read again")

    def test_a_failure_whose_run_ended_unread_stands_until_it_is(self):
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=self.failed("cli", "a::one"), ui=None)
        said = self.read()[0][RUST]
        self.run_at(1, "failure")
        read, self.answers = self.answers, [["runs/101/jobs", 502, {}, ""]]
        self.assertEqual(self.read()[0][RUST], said)
        self.answers = read
        self.assertNotIn("not finished", self.read()[0][RUST]["detail"])

    def test_a_log_not_there_yet_is_asked_for_again(self):
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=self.failed("cli", "a::one"))
        read = self.answers
        self.answers = [["jobs/1000/logs", 404, {}, ""], *read]
        self.assertEqual(self.read()[0], {})
        self.answers = read
        self.assertIn("test a::one", self.read()[0][RUST]["detail"])

    def test_a_limit_met_while_a_run_goes_on_is_waited_out(self):
        self.run_at(1, None, status="in_progress")
        self.answers = [["runs/101/jobs", 429, {"Retry-After": "900"}, ""]]
        self.read()
        self.assertEqual(self.read(wait=899)[1], [])
        self.lanes(1, cli=None)
        self.assertEqual(self.read(wait=1)[1], ["actions/runs?branch=main&per_page=100", "actions/runs/101/jobs?per_page=100"])

    def test_the_state_of_an_earlier_sentinel_is_read_on(self):
        self.run_at(0, "failure")
        self.lanes(0, cli=self.failed("cli", "a::one"))
        self.read()
        path = self.state / "github-runs.json"
        state = json.loads(path.read_text())
        for name in ("failed_at", "sha", "found", "unbuilt", "warned"):
            del state["workflows"][RUST][name]
        del state["under_way"]
        path.write_text(json.dumps(state))
        self.run_at(1, None, status="in_progress")
        self.lanes(1, host=self.failed("host", "b::two"))
        entry = self.read()[0][RUST]
        self.assertEqual(entry["failed_at"], {"cli": None, "host": self.commits[1]})
        # What it had found is not known, so nothing can be called new.
        self.assertIsNone(entry["found"])
        # An earlier sentinel, which knows only `workflows`, judges the run once it ends.
        self.assertEqual(json.loads(path.read_text())["workflows"][RUST]["number"], 0)


class WhereItCompiles(GitHub):
    """Rust runs on main at commits where a lane doesn't compile, which test only the others."""
    UNTESTED = stamped(json.dumps({"sha": "a", "lane": "host", "result": "none", "step": "compile", "diagnostics": []}))

    def partly(self, number, conclusion="failure", **more):
        self.run_at(number, conclusion, event="workflow_run", head_sha=self.commits[4],
                    display_title=f"Rust at {self.commits[number]}, where it compiles", **more)

    def test_a_lane_that_does_not_compile_is_no_failed_test(self):
        self.run_at(0, "success")
        self.partly(1)
        self.lanes(1, cli="success", host=self.UNTESTED, ui="success")
        entry = self.read()[0][RUST]
        self.assertIsNone(entry["detail"])
        self.assertEqual(entry["recovery"], "GitHub's [Rust run 1](https://github.example/runs/101) passed "
                                            f"at `{self.commits[1]}` in the lanes that compile there.")
        # That is no pass of main, nor a commit for fw16 to build.
        self.assertEqual((entry["passed"], entry["lanes"]), (self.commits[0], []))
        self.assertEqual(list(github_runs.rust(self.state)), [self.commits[0]])
        # A test that fails beside it is named, with what changed since its own lane passed.
        self.partly(2)
        self.lanes(2, cli="success", host=self.UNTESTED, ui=self.failed("ui", "a::one"))
        entry = self.read()[0][RUST]
        self.assertEqual(entry["detail"].splitlines()[-3:],
                         ["Rust host: not tested, as it does not compile there", "Rust ui: failed in Test", "  test a::one"])
        self.assertEqual((entry["failed_at"], entry["warned"], list(entry["found"])), ({"ui": self.commits[2]}, [], ["test a::one"]))
        self.assertEqual(entry["found"]["test a::one"]["passed"], self.commits[1])

    def test_a_failed_test_stands_until_its_lane_is_tested_again(self):
        self.run_at(0, "failure")
        self.lanes(0, cli="success", host=self.failed("host", "b::two"), ui=self.failed("ui", "a::one"))
        for number in (1, 2):
            self.partly(number)
            self.lanes(number, cli="success", host=self.UNTESTED, ui="success")
            entry = self.read()[0][RUST]
            self.assertEqual((entry["failed_at"], list(entry["found"])), ({"host": self.commits[0]}, ["test b::two"]))
            self.assertEqual(entry["detail"].splitlines()[-4:], ["Rust host: not tested, as it does not compile there", "",
                                                                 "Failed before in a lane not tested since:", "  test b::two"])
        self.run_at(3, "success")
        self.assertIsNone(self.read()[0][RUST]["detail"])

    def test_one_that_passes_tested_every_lane(self):
        # As where all that `Rust compile` found were warnings.
        self.run_at(0, "failure")
        self.lanes(0, cli="success", ui=self.failed("ui", "a::one"))
        self.partly(1, "success")
        entry = self.read()[0][RUST]
        self.assertEqual((entry["detail"], entry["passed"]), (None, self.commits[1]))
        self.assertEqual(github_runs.rust(self.state)[self.commits[1]], {"number": 1, "result": "success"})

    def test_one_says_nothing_before_an_earlier_run_of_every_lane_has(self):
        self.run_at(0, "success")
        self.run_at(1, None, status="in_progress")
        self.lanes(1, cli=None, host=None, ui=None)
        self.partly(2)
        self.lanes(2, cli="success", host=self.UNTESTED, ui=self.failed("ui", "a::one"))
        self.partly(3, None, status="in_progress")
        self.lanes(3, cli=None, host=self.UNTESTED, ui=None)
        self.assertEqual(self.read()[0][RUST]["number"], 0)
        # Which would never be heard once a later one had been.
        self.run_at(1, "failure")
        self.lanes(1, cli="success", host=self.failed("host", "b::two"), ui="success")
        entry = self.read()[0][RUST]
        self.assertEqual((entry["number"], entry["failed_at"]), (2, {"host": self.commits[1], "ui": self.commits[2]}))
        # Nor is one needed that a later run of every lane has overtaken.
        self.partly(3)
        self.run_at(4, "success")
        known, asked = self.read()
        self.assertIsNone(known[RUST]["detail"])
        self.assertEqual(len(asked), 1)

    def test_while_one_goes_on_only_its_failed_tests_are_told(self):
        self.run_at(0, "success")
        self.partly(1, None, status="in_progress")
        self.lanes(1, cli=None, host=self.UNTESTED, ui=None)
        self.assertIsNone(self.read()[0][RUST]["detail"])
        self.lanes(1, cli=None, host=self.UNTESTED, ui=self.failed("ui", "a::one"))
        entry = self.read()[0][RUST]
        self.assertEqual((entry["lanes"], list(entry["found"])), (["ui"], ["test a::one"]))
        self.assertIn("It has not finished", entry["opening"])

    def test_it_is_no_run_of_every_lane_for_main_that_waits_for_one(self):
        self.run_at(1, "success")
        self.partly(2)
        self.lanes(2, cli="success", host=self.UNTESTED)
        self.git("-C", str(self.repo), "update-ref", "refs/remotes/origin/main", self.commits[2])
        self.now = int(self.git("-C", str(self.repo), "log", "-1", "--format=%ct", self.commits[2])) + github_runs.QUIET
        self.read()
        self.assertIn(f"tested every lane since the one at {self.commits[1][:12]}", github_runs.quiet(self.repo, self.state))


class Failures(unittest.TestCase):
    def test_a_lane_nobody_judged_is_not_blamed_on_the_code(self):
        verdict = {"sha": "a", "lane": "ui", "result": "none", "step": "setup"}
        self.assertEqual(github_runs.failure_lines(stamped(json.dumps(verdict))),
                         ["not judged: it stopped in setup, for a reason outside the code"])

    def test_tests_that_were_stopped_say_where(self):
        verdict = {"sha": "a", "lane": "host", "result": "none", "step": "tests", "failed_tests": [], "failed_targets": [],
                   "diagnostics": [], "skipped_tests": [], "stopped": [{"part": "test-others", "says": "ended with status 137", "running": ["a::hangs"]}]}
        stopped = ["test-others ended with status 137", "  a::hangs had been running for over a minute"]
        self.assertEqual(github_runs.failure_lines(stamped(json.dumps(verdict))),
                         ["not judged: its tests gave no answer", *stopped])
        verdict |= {"result": "failed", "failed_tests": [{"target": None, "test": "a::one"}]}
        self.assertEqual(github_runs.failure_lines(stamped(json.dumps(verdict))),
                         ["test a::one", *stopped])

    def test_compile_errors_come_without_the_warnings_beside_them(self):
        verdict = {"sha": "a", "lane": "ui", "result": "failed", "step": "build", "failed_tests": [], "failed_targets": [], "skipped_tests": [],
                   "diagnostics": [{"level": level, "message": "said", "path": "a.rs", "line": 1} for level in ("warning", "error")]}
        self.assertEqual(github_runs.failure_lines(stamped(json.dumps(verdict))), ["a.rs:1: error: said"])
        verdict["step"] = "lint"
        self.assertEqual(len(github_runs.failure_lines(stamped(json.dumps(verdict)))), 2)

    def test_a_passing_lane_whose_test_skipped_its_purpose_says_which(self):
        verdict = {"sha": "a", "lane": "host", "result": "passed", "step": None, "failed_tests": [], "failed_targets": [],
                   "diagnostics": [], "skipped_tests": [{"test": "a::keyring", "says": "skipped: no keyring"}]}
        self.assertEqual(github_runs.failure_lines(stamped(json.dumps(verdict))),
                         ["test a::keyring skipped what it is for: skipped: no keyring"])

    def test_a_gradle_failure_names_the_task_and_the_error(self):
        self.assertEqual(github_runs.failure_lines(stamped("""##[group]Run ./gradlew
> Task :shared:jvmTest
> Task :androidApp:compileDebugKotlin FAILED
e: file:///mobile/Sheet.kt:1185:52 Unresolved reference 'namesRule'.
BUILD FAILED in 1m
##[error]Process completed with exit code 1.
Post job cleanup.""")), ["> Task :androidApp:compileDebugKotlin FAILED",
                         "e: file:///mobile/Sheet.kt:1185:52 Unresolved reference 'namesRule'."])

    def test_a_node_failure_names_the_tests_and_says_each_error_once(self):
        self.assertEqual(github_runs.failure_lines(stamped("""##[group]Run npm run build
TAP version 13
# Error: broken links in the docs:
#   docs/guide.md: \\#gone names no heading of docs/guide.md
#     at renderDocs (docs.js:708:30)
# Subtest: test/docs.test.js
not ok 1 - test/docs.test.js
  ---
  error: 'test failed'
  ...
ok 2 - fine
not ok 3 - a page
  ---
  error: |-
    broken links in the docs:
      docs/guide.md: #gone names no heading of docs/guide.md
  code: 'ERR_TEST_FAILURE'
  ...
    not ok 1 - asks
      ---
      error: "can't ask"
      ...
not ok 4 - a title
  ---
  error: '1 subtest failed'
  ...
# fail 3
##[error]Process completed with exit code 1.""")), [
            "  Error: broken links in the docs:",
            "    docs/guide.md: #gone names no heading of docs/guide.md",
            "not ok 1 - test/docs.test.js",
            "not ok 3 - a page",
            "    not ok 1 - asks",
            "  can't ask",
            "not ok 4 - a title"])
        # Without a failed test, what a passing one printed is not what failed.
        self.assertEqual(github_runs.failure_lines(stamped("##[group]Run it\n# Error: expected\nok 1 - fine\nBuild failed\n##[error]No")),
                         ["# Error: expected", "ok 1 - fine", "Build failed", "No"])

    def test_any_other_step_ends_with_what_it_printed_last(self):
        lines = "\n".join(f"line {index}" for index in range(100))
        found = github_runs.failure_lines(stamped(f"##[group]Run earlier\nfine\n##[group]Run it\n{lines}\n##[error]Out of time"))
        self.assertEqual(found[-1], "and 1 more lines")
        self.assertEqual(found[0], "line 75")

    def test_every_workflow_it_watches_runs_on_main(self):
        for path, name in github_runs.WORKFLOWS.items():
            text = (ROOT / path).read_text()
            self.assertRegex(text, rf"(?m)^name: {re.escape(name)}$")
            # Runs of Rust that `Rust compile` started are from before its workflow changed.
            for event in ("push",) if path == RUST else github_runs.EVENTS.get(path, ("push",)):
                self.assertRegex(text, {"push": r"(?m)^  push:\n    branches:\n      - main$",
                                        # GitHub runs a schedule on the default branch alone.
                                        "schedule": rf"(?m)^  schedule:\n{github_runs.DAILY.pattern[1:-1]}$",
                                        "workflow_dispatch": r"(?m)^  workflow_dispatch:$"}[event])

    def test_a_step_runs_out_of_time_before_its_job_does(self):
        # GitHub ends a job at its limit as cancelled, which says nothing here. tests/rust_ci.py has the Rust workflows.
        suites = {"contracts": {"Run this job's suites"}}
        limited = {
            SCRIPTS: suites | {"more": {"Run this job's suites"}}, ".github/workflows/script-contracts-daily.yml": {},
            ".github/workflows/mobile.yml": {"test": {"Test the shared protocol client and the app", "Build the minified preview"}},
            ".github/workflows/rust-macos.yml": {"check": {"Start from main's build output", "Compile what ships",
                                                           "Pack the build output for later runs", "Keep the build output"}},
            WEBSITE: {"build": {"Install dependencies", "Test and build website", "List the pages this deployment changes"},
                      "deploy": {"Deploy to GitHub Pages"}},
            MAC: {"behavior": {"Files, folders, ports and tools", "Processes", "Coming back and changing versions",
                               "The interface and the Trash", "Open the app"}}}
        self.assertEqual(set(limited), set(github_runs.WORKFLOWS) - set(github_runs.LANE_JOBS))
        for path, expected in limited.items():
            found = {}
            for job in re.split(r"(?m)^  (?=[\w-]+:$)", (ROOT / path).read_text().partition("\njobs:\n")[2])[1:]:
                limits = {step.partition("\n")[0]: int(limit[1]) for step in re.split(r"(?m)^      - name: ", job)[1:]
                          if (limit := re.search(r"(?m)^        timeout-minutes: (\d+)$", step))}
                if limits:
                    found[job.partition(":")[0]] = set(limits)
                    [total] = re.findall(r"(?m)^    timeout-minutes: (\d+)$", job)
                    self.assertLessEqual(sum(limits.values()) + 5, int(total), f"{path}: {job.partition(':')[0]}")
            self.assertEqual(found, expected, path)


if __name__ == "__main__":
    unittest.main()
