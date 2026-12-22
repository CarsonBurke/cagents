#!/usr/bin/python3
"""Contracts for scripts/rust-ci and the workflow that runs it; nothing here compiles Rust."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402

ci = script_loader.load_repo_script(ROOT, "scripts/rust-ci", name="rust_ci", register=False)
WORKFLOW = (ROOT / ".github/workflows/rust.yml").read_text()
SHA = "a" * 40


class Planning(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name)
        for path, text in {
                "Cargo.toml": '[package]\nname = "cagents"\n[workspace]\nmembers = ["crates/*"]\n',
                "src/lib.rs": "", "docs/guide.md": "", ".github/workflows/rust.yml": "",
                "crates/cagents-cli/Cargo.toml": '[package]\nname = "cagents-cli"\n', "crates/cagents-cli/src/lib.rs": "",
                "crates/cagents-ui/Cargo.toml": '[package]\nname = "cagents-ui"\n', "crates/cagents-ui/src/lib.rs": "",
                "crates/ceditor/Cargo.toml": '[package]\nname = "ceditor"\n[dependencies]\ncagents = "0"\n',
                "crates/ceditor/src/lib.rs": "", "Cargo.lock": "version = 4\n"}.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text)
        self.git("init", "-q", "-b", "main")
        self.commit("base")

    def git(self, *arguments):
        subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def planned(self, *changed, **environment):
        """The lanes for a pull request changing CHANGED, planned from its merge result."""
        self.git("checkout", "-q", "-B", "change", "main")
        for path in changed:
            (self.repo / path).write_text("changed = 1\n" if path.endswith(".lock") else "// changed\n")
        self.commit("change")
        self.git("checkout", "-q", "-B", "merge", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "change")
        return ci.plan(self.repo, "pull_request", "", "", environment)

    def lanes(self, *changed):
        return [entry["lane"] for entry in self.planned(*changed)]

    def test_a_pull_request_gets_the_lanes_its_change_reaches(self):
        self.assertEqual(self.lanes("crates/cagents-cli/src/lib.rs"), ["cli"])
        self.assertEqual(self.lanes("crates/ceditor/src/lib.rs"), ["editor"])
        self.assertEqual(self.lanes("src/lib.rs"), ["cli", "editor"])
        self.assertEqual(self.lanes("Cargo.lock"), ["cli", "editor"])

    def test_a_change_no_covered_lane_builds_plans_nothing(self):
        self.assertEqual(self.lanes("docs/guide.md"), [])
        self.assertEqual(self.lanes("crates/cagents-ui/src/lib.rs"), [])

    def test_a_change_to_the_workflow_runs_every_lane(self):
        self.assertEqual(self.lanes(".github/workflows/rust.yml"), list(ci.LANES))
        self.assertTrue(all((ROOT / path).is_file() for path in ci.OWN_FILES))

    def test_consecutive_runs_share_the_pool_out(self):
        places = [entry["place"] for number in range(1, 1 + ci.POOL // len(ci.LANES))
                  for entry in self.planned("src/lib.rs", GITHUB_RUN_NUMBER=str(number))]
        self.assertEqual(sorted(places), list(range(ci.POOL)))

    def dispatch(self, lanes="cli,editor", sha=SHA, ref="refs/heads/merge-train/1", at=SHA):
        return ci.plan(self.repo, "workflow_dispatch", lanes, sha, {"GITHUB_REF": ref, "GITHUB_SHA": at})

    def test_a_dispatch_runs_the_named_lanes_at_the_named_commit_of_a_train(self):
        self.assertEqual([entry["lane"] for entry in self.dispatch("editor, cli")], ["cli", "editor"])
        self.assertEqual([entry["lane"] for entry in self.dispatch("cli")], ["cli"])
        for refused in ({"lanes": "host"}, {"lanes": "cli,cef"}, {"lanes": ""}, {"sha": "b" * 40}, {"sha": ""},
                        {"sha": SHA[:12]}, {"ref": "refs/heads/main"}, {"ref": "refs/tags/merge-train/1"}):
            with self.subTest(**refused), self.assertRaises(ci.Refused):
                self.dispatch(**refused)

    def test_any_other_event_is_refused(self):
        for event in ("push", "pull_request_target"):
            with self.subTest(event=event), self.assertRaises(ci.Refused):
                ci.plan(self.repo, event, "", "", {})


class Running(unittest.TestCase):
    def test_a_lane_runs_what_its_mise_task_runs(self):
        tasks = tomllib.loads((ROOT / "mise.toml").read_text())
        for lane in ci.LANES:
            with self.subTest(lane=lane):
                task = tasks["tasks"][f"test:{lane}"]
                self.assertIn('default="--all-targets"', task["usage"])
                self.assertEqual(task["run"][0],
                                 'eval "set -- $usage_cargo_args"; case " $* " in *" --no-fail-fast "*) ;; '
                                 '*) set -- --no-fail-fast "$@" ;; esac; '
                                 f'exec scripts/cargo-lane test {{{{vars.{lane}}}}} "$@"')
                self.assertEqual(ci.lane_command(ROOT, lane)[1:],
                                 ["--gate", "cargo", "test", "--no-fail-fast", *tasks["vars"][lane].split(), "--all-targets"])

    def test_a_lane_only_the_build_host_runs_is_refused(self):
        with self.assertRaises(ci.Refused):
            ci.lane_command(ROOT, "cef")


# What two failing harnesses and their Cargo print, as the log keeps it.
FAILED = """\
     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b)
test a::one ... FAILED
test a::two ... ok

failures:

---- a::one stdout ----
thread 'a::one' panicked at src/a.rs:3:5:
failures:
    not::a_test

failures:
    a::one

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

failures:

---- contract stdout ----

failures:
    contract
    other::contract - should panic

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

error: 2 targets failed:
    `-p cagents --lib`
    `-p cagents-cli --test cli_contracts`
"""
CRASHED = FAILED.replace("error: 2 targets failed:\n", "error: 3 targets failed:\n    `-p cagents-os --lib`\n")
BROKEN = """\
\x1b[1m\x1b[31merror[E0308]\x1b[0m: mismatched types
   --> src/a.rs:7:9
    |
error: could not compile `cagents` (lib) due to 1 previous error
"""
WARNED = "warning: unused variable: `x`\n --> src/a.rs:7:9\n"


class Verdicts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.out = Path(temporary.name)

    def verdict(self, build, test, build_log="", test_log=""):
        (self.out / "build.log").write_text(build_log)
        (self.out / "test.log").write_text(test_log)
        found = ci.verdict(SHA, "cli", build, test, self.out)
        self.assertEqual((found["sha"], found["lane"]), (SHA, "cli"))
        ci.summary(found)
        return found

    def test_a_lane_passes_only_when_both_steps_did(self):
        for build in ("success", "failure", "cancelled", "skipped", ""):
            for test in ("success", "failure", "cancelled", "skipped", ""):
                with self.subTest(build=build, test=test):
                    self.assertEqual(self.verdict(build, test)["result"] == "passed", build == test == "success")

    def test_a_lane_that_was_not_judged_has_no_result(self):
        for build, test, step in (("skipped", "skipped", "setup"), ("", "", "setup"), ("cancelled", "skipped", "setup"),
                                  ("success", "cancelled", "tests"), ("success", "skipped", "tests")):
            with self.subTest(build=build, test=test):
                found = self.verdict(build, test)
                self.assertEqual((found["result"], found["step"]), ("none", step))

    def test_a_lane_that_does_not_compile_names_the_errors(self):
        found = self.verdict("failure", "skipped", BROKEN)
        self.assertEqual((found["result"], found["step"]), ("failed", "build"))
        self.assertEqual(found["diagnostics"], [{"level": "error", "message": "mismatched types", "path": "src/a.rs", "line": 7}])

    def test_failed_tests_are_named_with_their_harness(self):
        found = self.verdict("success", "failure", WARNED, FAILED)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual([(entry["target"], entry["test"]) for entry in found["failed_tests"]],
                         [("-p cagents --lib", "a::one"), ("-p cagents-cli --test cli_contracts", "contract"),
                          ("-p cagents-cli --test cli_contracts", "other::contract - should panic")])

    def test_a_crashed_harness_is_named_and_leaves_the_others_unpaired(self):
        found = self.verdict("success", "failure", "", CRASHED)
        self.assertEqual({entry["target"] for entry in found["failed_tests"]}, {None})
        self.assertEqual(found["failed_targets"],
                         ["-p cagents-os --lib", "-p cagents --lib", "-p cagents-cli --test cli_contracts"])
        self.assertIn("harness `-p cagents-os --lib`", ci.summary(found))

    def test_a_lane_only_warnings_fail_says_so(self):
        found = self.verdict("success", "failure", WARNED, "test result: ok. 3 passed; 0 failed\n")
        self.assertEqual((found["result"], found["step"]), ("failed", "lint"))


class Workflow(unittest.TestCase):
    def test_it_runs_for_pull_requests_and_dispatches_with_nothing_to_steal(self):
        triggers = WORKFLOW[WORKFLOW.index("\non:"):WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["pull_request", "workflow_dispatch"])
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", WORKFLOW), ["  contents: read\n"])
        self.assertNotIn("secrets.", WORKFLOW)
        self.assertNotIn("actions/cache", WORKFLOW)
        checkouts = WORKFLOW.count("uses: actions/checkout@")
        self.assertEqual(WORKFLOW.count("persist-credentials: false"), checkouts)
        for action in re.findall(r"uses: (\S+)", WORKFLOW):
            self.assertRegex(action, r"@[0-9a-f]{40}$")

    def test_every_job_tests_the_events_own_commit(self):
        self.assertIsNone(re.search(r"^\s*ref:", WORKFLOW, re.MULTILINE))

    def test_no_run_step_expands_what_a_caller_wrote(self):
        for step in re.findall(r"^ +run: (?:\|\n(?:(?: {10}.*)?\n)+|.+\n)", WORKFLOW, re.MULTILINE):
            for expression in re.findall(r"\$\{\{\s*(.+?)\s*\}\}", step):
                self.assertRegex(expression, r"^(matrix\.lane|steps\.\w+\.outcome)$")

    def test_the_planner_is_tested_before_it_can_skip_a_lane(self):
        self.assertLess(WORKFLOW.index("tests/rust_ci.py"), WORKFLOW.index("scripts/rust-ci plan"))

    def test_the_result_passes_only_when_every_planned_lane_passed(self):
        step = WORKFLOW[WORKFLOW.index("- name: Require every planned lane"):]
        script = "\n".join(line[10:] for line in step[step.index("        run: |\n") + 15:].splitlines())
        planned = '[{"lane": "cli", "place": 0}]'
        for plan, lane, matrix, passes in (
                ("success", "success", planned, True), ("success", "skipped", "[]", True),
                ("success", "skipped", planned, False), ("success", "failure", planned, False),
                ("success", "cancelled", planned, False), ("failure", "skipped", "", False),
                ("cancelled", "skipped", "", False), ("failure", "skipped", "[]", False)):
            with self.subTest(plan=plan, lane=lane, matrix=matrix):
                result = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", script],
                                        env={"PLAN": plan, "LANE": lane, "MATRIX": matrix, "GITHUB_SHA": SHA,
                                             "PATH": os.environ["PATH"]}, capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
