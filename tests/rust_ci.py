#!/usr/bin/python3
"""Contracts for scripts/rust-ci and the workflow that runs it; nothing here compiles Rust."""
import contextlib
from datetime import datetime, timezone
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest
from unittest import mock
from urllib.parse import parse_qsl
import zipfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402
import warm_target as warm  # noqa: E402

ci = script_loader.load_repo_script(ROOT, "scripts/rust-ci", name="rust_ci", register=False)
WORKFLOW = (ROOT / ".github/workflows/rust.yml").read_text()
COMPILE_WORKFLOW = (ROOT / ".github/workflows/rust-compile.yml").read_text()
MACOS_WORKFLOW = (ROOT / ".github/workflows/rust-macos.yml").read_text()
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
                "crates/cagents-cli/tests/install.rs": 'root.join("scripts/install-ceditor")\n',
                **{f"scripts/{name}": "" for name in ("cargo-lane", "install-ceditor", "release", "rust-ci",
                                                      "script_reads.py")},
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

    def needed(self, event, lanes="", sha="", **environment):
        return [lane for lane in ci.LANES if ci.needed(lane, event, lanes, sha, environment)]

    def test_a_commit_of_main_runs_every_lane(self):
        self.assertEqual(self.needed("push"), list(ci.LANES))

    def test_only_scripts_the_lane_is_known_to_use_stay_in_its_checkout(self):
        self.assertEqual(ci.hide_scripts(self.repo, "editor"), ["scripts/install-ceditor", "scripts/release"])
        self.git("sparse-checkout", "disable")
        self.assertEqual(ci.hide_scripts(self.repo, "cli"), ["scripts/release"])
        self.assertEqual({path.name for path in (self.repo / "scripts").iterdir()},
                         {"cargo-lane", "install-ceditor", "rust-ci", "script_reads.py"})
        self.assertTrue((self.repo / "src/lib.rs").is_file())
        # The workflow ends by checking that the source did not change.
        self.git("diff", "--exit-code")
        self.git("diff", "--cached", "--exit-code")

    def dispatch(self, lanes="cli,editor", sha=SHA, ref="refs/heads/merge-train/1", at=SHA):
        return self.needed("workflow_dispatch", lanes, sha, GITHUB_REF=ref, GITHUB_SHA=at)

    def test_a_dispatch_runs_the_named_lanes_at_the_named_head_of_a_branch(self):
        self.assertEqual(self.dispatch("editor, cli"), ["cli", "editor"])
        self.assertEqual(self.dispatch("cli"), ["cli"])
        self.assertEqual(self.dispatch("ui", ref="refs/heads/fix/a-pull-request"), ["ui"])
        for refused in ({"lanes": "unknown"}, {"lanes": "cli,unknown"}, {"lanes": ""}, {"sha": "b" * 40}, {"sha": ""},
                        {"sha": SHA[:12]}, {"ref": "refs/tags/merge-train/1"}):
            with self.subTest(**refused), self.assertRaises(ci.Refused):
                self.dispatch(**refused)

    def test_the_plan_prints_only_its_answer(self):
        for wanted, printed in ((True, "true\n"), (False, "false\n")):
            with self.subTest(wanted=wanted), mock.patch.object(ci, "needed", return_value=wanted) as asked, \
                    contextlib.redirect_stdout(io.StringIO()) as shown:
                self.assertEqual(ci.main(["plan", "cli", "--event", "e", "--lanes", "l", "--sha", SHA]), 0)
                self.assertEqual(shown.getvalue(), printed)
                asked.assert_called_once_with("cli", "e", "l", SHA, os.environ)
        with mock.patch.object(ci, "needed", side_effect=ci.Refused("no")), \
                contextlib.redirect_stdout(io.StringIO()) as shown, contextlib.redirect_stderr(io.StringIO()):
            self.assertNotEqual(ci.main(["plan", "cli", "--event", "e"]), 0)
            self.assertEqual(shown.getvalue(), "")

    def test_any_other_event_is_refused(self):
        for event in ("workflow_run", "pull_request", "pull_request_target"):
            with self.subTest(event=event), self.assertRaises(ci.Refused):
                self.needed(event)


class Requests(unittest.TestCase):
    """`request`, against a GitHub that has RUNS of any workflow and one open pull request."""
    OLD = "b" * 40

    def setUp(self):
        self.runs, self.repository, self.workflow = [], "CarsonBurke/cagents", "rust.yml"
        self.sent, self.asked, self.now = [], [], 1_800_000_000
        self.head, self.refuse = SHA, lambda path: None

    def run(self, result=None):
        with mock.patch.object(ci, "LISTING", 0), mock.patch.object(ci.subprocess, "run", self.gh), mock.patch.object(ci.time, "sleep", self.sleep), \
                mock.patch.object(ci.time, "time", lambda: self.now), mock.patch.object(ci.random, "sample", lambda all, _: list(all)):
            return super().run(result)

    def sleep(self, seconds):
        self.now += seconds

    def add(self, lanes, status="queued", conclusion=None, sha=SHA, branch="fix/it", event="workflow_dispatch",
            age=600, did=(ci.PLAN_STEP, *ci.RUST_STEPS), title="Rust"):
        """A run with a job for each of LANES, the first in STATUS and any others queued, AGE seconds old."""
        created = datetime.fromtimestamp(self.now - age, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        run = {"id": len(self.runs) + 1, "event": event, "status": status, "head_sha": sha, "head_branch": branch,
               "created_at": created, "html_url": f"https://runs/{len(self.runs) + 1}", "display_title": title}
        run["jobs"] = [{"name": f"Rust {lane}", "status": status if lane == lanes[0] else "queued", "created_at": created,
                        "conclusion": conclusion, "steps": [{"name": name, "conclusion": "success"} for name in did]}
                       for lane in lanes]
        self.runs.insert(0, run)
        return run

    def gh(self, command, **_):
        path, _, query = command[-1].partition("?")
        path = path.removeprefix("repos/CarsonBurke/cagents/")
        asked = dict(parse_qsl(query))
        self.asked.append(path)
        if self.refuse(path):
            return subprocess.CompletedProcess(command, 1, "{}", "gh: refused")
        if command[1] == "workflow" or "POST" in command:
            self.sent.append(command[1:])
            return subprocess.CompletedProcess(command, 0, "https://new\nhint: advice\n", "")
        if path == "pulls/7":
            answer = {"head": {"ref": "fix/it", "repo": {"full_name": self.repository}}}
        elif path.startswith("git/ref/heads/"):
            answer = {"object": {"sha": self.head}}
        elif path.endswith("/jobs"):
            answer = {"jobs": next(run["jobs"] for run in self.runs if str(run["id"]) == path.split("/")[-2])}
        else:
            self.assertEqual(path, f"actions/workflows/{self.workflow}/runs")
            asked.pop("per_page")
            asked["head_branch"] = asked.pop("branch", None)
            answer = {"workflow_runs": [run for run in self.runs if all(
                run[name] == value for name, value in asked.items() if value)]}
        return subprocess.CompletedProcess(command, 0, json.dumps(answer), "")

    def request(self, *arguments):
        """The lanes REQUEST dispatches, or None, and what it prints."""
        self.sent.clear()
        with contextlib.redirect_stdout(io.StringIO()) as shown, contextlib.redirect_stderr(shown):
            self.status = ci.main(["request", *arguments])
        lanes = [part.removeprefix("lanes=") for command in self.sent for part in command if part.startswith("lanes=")]
        self.assertLessEqual(len(lanes), 1)
        return (lanes or [None])[0], shown.getvalue()

    def cancelled(self):
        return [int(command[-1].split("/")[-2]) for command in self.sent if "POST" in command]

    def test_a_request_dispatches_the_lanes_at_the_pull_requests_head(self):
        self.assertEqual(self.request("7"), ("ui,host", f"ui,host at {SHA} (fix/it): https://new\n"))
        self.assertEqual(self.sent, [["workflow", "run", "rust.yml", "-R", "CarsonBurke/cagents", "--ref", "fix/it",
                                      "-f", "lanes=ui,host", "-f", f"sha={SHA}",
                                      "-f", 'places={"ui": "place-1", "host": "place-2"}']])
        self.assertEqual(self.request("merge-train/9", "--lanes", "cli,editor,ui")[0], "cli,editor,ui")
        self.assertIn("merge-train/9", self.sent[0])

    def test_a_branch_from_before_the_places_is_tested_without_one(self):
        answer = self.gh

        def gh(command, **options):
            if any(part.startswith("places=") for part in command):
                return subprocess.CompletedProcess(command, 1, "", 'could not create workflow dispatch event: HTTP 422: Unexpected inputs provided: ["places"]')
            return answer(command, **options)
        self.add(["ui"], "in_progress", sha=self.OLD, branch="fix/other", title='Rust in {"ui": "place-1"}')
        with mock.patch.object(ci.subprocess, "run", gh), mock.patch.object(ci, "PLACES", ("place-1", "place-2")):
            started, shown = self.request("7")
        self.assertEqual((started, self.status, len(self.sent)), ("ui,host", 0, 1))
        self.assertIn("fix/it has the workflow from before branches took turns; merge main into it\n", shown)
        self.assertNotIn("starts after", shown)

    def test_a_request_asks_github_about_the_branch_it_names_and_no_other(self):
        asked = []
        with mock.patch.object(ci.subprocess, "run", side_effect=lambda command, **_: (
                asked.append(command[-1]), subprocess.CompletedProcess(command, 1, "", "Not Found"))[1]):
            with self.assertRaises(ci.Refused):
                ci.request(ROOT, "fix/it#7?", "ui")
        self.assertEqual(asked, ["repos/CarsonBurke/cagents/git/ref/heads/fix/it%237%3F"])

    def test_a_request_that_cannot_run_dispatches_nothing(self):
        for repository, arguments in (("someone/cagents", ["7"]), (self.repository, ["7", "--lanes", "unknown"]),
                                      (self.repository, ["7", "--lanes", ""])):
            with self.subTest(repository=repository, arguments=arguments):
                self.repository = repository
                self.request(*arguments)
                self.assertEqual((self.sent, self.status), ([], 2))

    def test_a_lane_that_ran_at_the_head_or_is_going_to_is_not_started_again(self):
        self.add(["cli"], "in_progress", event="push")
        self.add(["host"], "completed", "failure")
        self.add(["ui"], "completed", "success", sha=self.OLD)
        started, shown = self.request("7", "--lanes", "cli,ui,host")
        self.assertEqual(started, "ui")
        self.assertIn(f"cli at {SHA} (fix/it): https://runs/1 is already running or queued\n", shown)
        self.assertIn("https://runs/2 already ended in failure; to repeat it, gh run rerun 2 --failed", shown)
        self.add(["ui"], "completed", "success")
        self.assertEqual(self.request("7")[0], None)
        self.assertEqual((self.sent, self.status), ([], 0))

    def test_a_lane_that_was_cancelled_or_found_nothing_to_do_is_started(self):
        self.add(["cli"], "completed", "success", did=(ci.PLAN_STEP,))
        self.add(["ui"], "completed", "cancelled")
        # Refused, as when the head moved before it started.
        self.add(["host"], "completed", "failure", did=("Check out",))
        self.assertEqual(self.request("7", "--lanes", "cli,ui,host")[0], "cli,ui,host")

    def test_a_run_of_main_is_not_taken_for_one_at_the_commit_it_is_listed_at(self):
        self.add(["ui", "host"], "completed", "success", event="workflow_run", branch="main")
        self.assertEqual(self.request("7", "--lanes", "ui,host")[0], "ui,host")

    def test_a_request_replaces_only_its_own_branchs_older_ones_that_have_not_started(self):
        self.add(["ui"], sha=self.OLD)                           # replaced
        self.add(["ui"], sha=self.OLD, branch="fix/other")       # another branch's
        self.add(["ui", "cli"], sha=self.OLD)                    # asks for more than this one
        self.add(["ui", "host"], "in_progress", sha=self.OLD)    # started
        self.add(["ui"], sha=self.OLD, event="push")             # not a request
        started, shown = self.request("7")
        self.assertEqual((started, self.cancelled()), ("ui,host", [1]))
        self.assertIn(f"cancelled https://runs/1, this branch's request at {self.OLD[:12]}", shown)

    def test_a_request_that_could_not_replace_an_older_one_still_counts(self):
        self.add(["ui"], sha=self.OLD)
        self.refuse = lambda path: path.endswith("/cancel")
        started, shown = self.request("7")
        self.assertEqual((started, self.status), ("ui,host", 0))
        self.assertIn("could not cancel https://runs/1", shown)

    def test_a_request_ends_once_its_run_is_listed_so_that_the_next_one_finds_it(self):
        answer, listed = self.gh, []

        def gh(command, **options):
            if command[1] == "workflow":
                # GitHub lists a run some seconds after it starts.
                listed.append((self.now + 5, [part.removeprefix("lanes=") for part in command if "lanes=" in part][0].split(",")))
            for at, lanes in list(listed):
                if self.now >= at:
                    listed.remove((at, lanes))
                    self.add(lanes, sha=self.head, age=5)["html_url"] = "https://new"
            return answer(command, **options)
        with mock.patch.object(ci, "LISTING", 30), mock.patch.object(ci.subprocess, "run", gh):
            self.assertEqual([self.request("7")[0] for _ in range(2)], ["ui,host", None])
            self.head = "c" * 40
            self.assertEqual((self.request("7")[0], self.cancelled()), ("ui,host", [1]))
            # One that is never listed ends all the same.
            listed.clear()
            self.head, begun = "d" * 40, self.now
            with mock.patch.object(ci.subprocess, "run", answer):
                self.assertEqual((self.request("7")[0], self.status), ("ui,host", 0))
            self.assertEqual(self.now - begun, 30)

    def test_a_branch_that_moves_meanwhile_has_its_new_head_tested(self):
        self.add(["ui"])  # at the head this request started from
        new = "c" * 40

        def move(path):
            if path == "actions/workflows/rust.yml/runs" and self.head != new:
                self.head = new
                # Another request for the new head came first.
                self.add(["ui"], sha=new)
        self.refuse = move
        started, shown = self.request("7")
        # The one for the old head is replaced, and not the newer one.
        self.assertEqual((started, self.cancelled()), ("host", [1]))
        self.assertIn(f"sha={new}", self.sent[0])
        self.assertIn(f"ui at {new} (fix/it): https://runs/2 is already running or queued", shown)

    def test_a_request_starts_when_github_does_not_say_what_ran(self):
        self.refuse = lambda path: path == "actions/workflows/rust.yml/runs"
        started, shown = self.request("7")
        self.assertEqual((started, self.status), ("ui,host", 0))
        self.assertIn("starting without another look at GitHub: gh: refused", shown)
        self.assertIn('places={"ui": "place-1", "host": "place-2"}', self.sent[0])

    def test_a_lane_takes_its_turn_where_the_fewest_branches_jobs_do(self):
        def add(places, *state, branch="fix/other"):
            return self.add(list(places), *state, sha=self.OLD, branch=branch, title=f"Rust in {json.dumps(places)}")
        with mock.patch.object(ci, "PLACES", ("place-1", "place-2", "place-3")):
            add({"ui": "place-1", "host": "place-1"}, "in_progress")
            add({"ui": "place-2"}, "in_progress")
            add({"host": "place-2"}, "pending")
            add({"ui": "place-3"}, "completed", "success")
            add({"cli": "place-9"}, "in_progress")         # from a branch that has more of them
            for title in ("Rust", "Rust in {", 'Rust in {"ui": ["place-3"]}'):
                self.add(["ui"], "in_progress", sha=self.OLD, branch="fix/other", title=title)
            add({"cli": "place-3", "ui": "place-1"}, "in_progress")["jobs"][0]["status"] = "completed"
            started, shown = self.request("7", "--lanes", "ui,host")
            self.assertIn('places={"ui": "place-3", "host": "place-2"}', self.sent[0])
            self.assertNotIn("ui starts after", shown)
            self.assertIn("\nhost starts after 2 other jobs: branches take turns on 3 machines, so that main finds one\n", shown)
            # What this request replaces is in nobody's way.
            replaced = add({"ui": "place-3"}, "pending", branch="fix/it")
            self.request("7", "--lanes", "ui")
            self.assertIn('places={"ui": "place-3"}', self.sent[0])
            self.assertEqual(self.cancelled(), [replaced["id"]])

    def test_a_check_for_a_mac_takes_its_turn_where_the_fewest_others_do(self):
        self.workflow = "rust-macos.yml"
        ask = ci.MacosRequests(ROOT)
        for busy, place in ([], "mac-1"), (["mac-1"], "mac-2"), (["mac-1", "mac-2", "mac-2"], "mac-1"):
            with self.subTest(busy=busy):
                self.runs.clear(), self.sent.clear()
                self.add(["cli"], "completed", "success", title="Rust for a Mac in mac-1")
                for taken in busy:
                    self.add(["cli"], title=f"Rust for a Mac in {taken}")
                ask.start("fix/it")
                self.assertEqual(self.sent, [["workflow", "run", "rust-macos.yml", "-R", ci.REPOSITORY, "--ref", "fix/it",
                                              "-f", f"place={place}"]])

    def test_a_lane_is_judged_by_its_build_and_test_steps(self):
        def job(conclusion, *ended, status="completed"):
            return {"status": status, "conclusion": conclusion, "steps": [
                {"name": name, "conclusion": end} for name, end in zip(("Set up job", "Build and lint", "Test"), ended)]}
        for verdict, *said in (("passed", "success", "success", "success", "success"),
                               ("failed", "failure", "success", "failure", "skipped"),
                               ("failed", "failure", "success", "success", "failure"),
                               (None, "success", "success", "skipped", "skipped"),    # nothing to do
                               (None, "failure", "failure"),
                               (None, "failure", "success", None, None),              # its machine was lost
                               (None, "cancelled", "success", "cancelled", "skipped")):
            with self.subTest(said=said):
                self.assertEqual(ci.verdict_of(job(*said)), verdict)
        self.assertEqual(ci.verdict_of(job(None, "success", status="in_progress")), "running")

    def test_the_steps_a_request_judges_a_job_by_are_the_workflows(self):
        for step in (ci.PLAN_STEP, *ci.RUST_STEPS):
            self.assertIn(f"- name: {step}\n", WORKFLOW)


class Running(unittest.TestCase):
    def test_a_lane_runs_what_its_mise_task_runs(self):
        tasks = tomllib.loads((ROOT / "mise.toml").read_text())
        for lane in ci.LANES:
            with self.subTest(lane=lane):
                task = tasks["tasks"][f"test:{lane}"]
                self.assertIn('default="--all-targets"', task["usage"])
                features = ["--features", ci.FEATURES[lane]] if lane in ci.FEATURES else []
                more = f'case " $* " in *" --all-targets "*) set -- "$@" {" ".join(features)} ;; esac; ' if features else ""
                self.assertEqual(task["run"][0],
                                 f'eval "set -- $usage_cargo_args"; {more}case " $* " in *" --no-fail-fast "*) ;; '
                                 '*) set -- --no-fail-fast "$@" ;; esac; '
                                 f'exec scripts/cargo-lane test {{{{vars.{lane}}}}} "$@"')
                self.assertEqual(ci.lane_command(ROOT, lane)[1:],
                                 ["--gate", "cargo", "test", "--no-fail-fast", *tasks["vars"][lane].split(), "--all-targets",
                                  *features])

    def test_a_lane_checks_the_executable_a_release_builds(self):
        release = (ROOT / "scripts/package-linux.sh").read_text()
        for lane in ci.LANES:
            with self.subTest(lane=lane):
                command = ci.shipped_command(ROOT, lane)
                self.assertEqual(command[:5], [str(ROOT / "scripts/cargo-lane"), "--gate", "cargo", "check", "--locked"])
                # This workspace's code without what only debug assertions keep, and other packages' as the tests built it.
                self.assertEqual(command[5:9], ["--config", "profile.dev.debug-assertions=false",
                                                "--config", 'profile.dev.package."*".debug-assertions=true'])
                tail = command[9:]
                features = ci.lane_manifest.PRODUCT_FEATURES.get(lane, ())
                if features:
                    _, package, _, selected, _, executable = tail
                    self.assertEqual(tail[::2], ["--package", "--features", "--bin"])
                    self.assertEqual(selected, ",".join(features))
                    pattern = (rf"\$\(build_target {executable} (?:--no-default-features )?(-p|--package) {package}"
                               rf"(?:\s|\\\n\s)+--features {re.escape(selected)} --bin {executable}\)")
                else:
                    _, package, _, executable = tail
                    self.assertEqual(tail[::2], ["--package", "--bin"])
                    pattern = rf"\$\(build_target {executable} (-p|--package) {package} --bin {executable}\)"
                # With the features a release gives it, and no test target, which would add others.
                self.assertRegex(release, pattern)
                self.assertIn(package, ci.lane_manifest.load_lanes(ROOT)[lane].packages)
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), \
                mock.patch.object(ci, "lane_environment", lambda lane: {"LANE": lane}), \
                mock.patch.object(ci, "run", lambda *run: self.assertEqual(
                    run, (ci.shipped_command(ROOT, "host"), Path(out, "shipped.log"), {"LANE": "host"})) or 7):
            self.assertEqual(ci.main(["shipped", "host"]), 7)

    def test_a_check_compiles_what_the_tests_do_and_fails_on_a_warning(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), \
                mock.patch.object(ci, "lane_environment", lambda lane: {}), mock.patch.object(ci, "run", return_value=7) as run:
            for lane in ci.LANES:
                self.assertEqual(ci.main(["check", lane]), 7)
                command, log, _ = run.call_args.args
                self.assertEqual(log, Path(out, "check.log"))
                tests = ci.lane_command(ROOT, lane)
                self.assertEqual(command, ["check" if word == "test" else word for word in tests if word != "--no-fail-fast"])
                self.assertNotIn("--allow-warnings", command)

    def macos(self, *endings):
        """What `macos` ends with and prints when the lanes end as ENDINGS say: (status, log)."""
        endings, commands = iter(endings), []

        def run(command, log, environment):
            commands.append((command, environment))
            status, text = next(endings)
            log.write_text(text)
            return status
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                mock.patch.dict(os.environ, {"RUST_CI_OUT": out, "GITHUB_STEP_SUMMARY": f"{out}/summary"}), \
                mock.patch.object(ci, "lane_environment", lambda lane: {
                    "LANE": lane, "CARGO_BUILD_JOBS": "2", "RUSTC_WORKSPACE_WRAPPER": "clippy-driver"}), \
                mock.patch.object(ci, "run", run), contextlib.redirect_stdout(io.StringIO()) as shown:
            status = ci.main(["macos"])
            self.assertIn("### macos: ", Path(out, "summary").read_text())
        # As scripts/land-pr reads it from the job's log.
        return status, ci.landing().sentinel.github_runs.rust_verdict(shown.getvalue()), commands

    ERROR = "error[E0433]: cannot find `Ordering`\n  --> src/lib.rs:3:9\n"

    def test_what_ships_for_a_mac_compiles_as_its_mise_task_compiles_it(self):
        status, found, commands = self.macos((0, ""), (0, "warning: unused\n --> src/lib.rs:1:1\n"), (0, ""))
        self.assertEqual((status, found["result"], found["diagnostics"]), (0, "passed", []))
        tasks = tomllib.loads((ROOT / "mise.toml").read_text())
        for (command, environment), lane in zip(commands, ("cli", "host", "ui"), strict=True):
            self.assertEqual(tasks["tasks"][f"check:macos:{lane}"]["run"].partition("exec ")[2],
                             f'scripts/check-macos {{{{vars.{lane}}}}} "$@"')
            self.assertEqual(command, [str(ROOT / "scripts/check-macos"), "--gate", "cargo",
                                       *tasks["vars"][lane].split(), "--lib", "--bins"])
            self.assertEqual(environment, {"LANE": lane, "CARGO_BUILD_JOBS": str(os.cpu_count())})

    def test_only_an_error_in_the_code_fails_the_check_for_a_mac(self):
        status, found, commands = self.macos((101, "warning: unused\n --> src/a.rs:1:1\n" + self.ERROR), (101, self.ERROR), (0, ""))
        self.assertEqual((status, found["result"], len(commands)), (1, "failed", 3))
        self.assertEqual(found["diagnostics"], [{"level": "error", "message": "cannot find `Ordering`", "path": "src/lib.rs", "line": 3}])
        for case, ending in {
                "a build script's tool failed": (101, "error: failed to run custom build command for `ghostty-vt-sys`\n"),
                "a killed compiler": (101, self.ERROR + "process didn't exit successfully: `rustc` (signal: 9, SIGKILL: kill)\n"),
                "a dependency's output that doesn't fit": (101, "error[E0514]: found crate `os` compiled by another\n --> src/lib.rs:1:1\n"),
                "Cargo never ran": (2, self.ERROR)}.items():
            with self.subTest(case):
                status, found, _ = self.macos((0, ""), ending, (0, ""))
                self.assertEqual((status, found["result"], found["diagnostics"]), (1, "none", []))

    def test_the_check_for_a_mac_can_run_without_the_build_gate(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as folder:
            scripts = Path(folder, "scripts")
            scripts.mkdir()
            shutil.copy(ROOT / "scripts/check-macos", scripts)
            (scripts / "cargo-lane").write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            (scripts / "cargo-lane").chmod(0o755)

            def lane(*arguments):
                return subprocess.run([str(scripts / "check-macos"), *arguments], capture_output=True, text=True, check=True).stdout.split("\n")
            self.assertEqual(lane("--locked")[:3], ["clippy", "--target", "aarch64-apple-darwin"])
            gated = lane("--gate", "my cargo", "--locked", "--lib")
            self.assertEqual(gated[:4], ["--allow-warnings", "--gate", "my cargo", "check"])
            self.assertEqual(gated[-3:], ["--locked", "--lib", ""])

    def test_the_build_leaves_warnings_to_the_test_step_which_fails_on_them(self):
        commands = []
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                mock.patch.object(ci, "MEMINFO", Path(out, "no-meminfo")), \
                mock.patch.object(ci, "run", lambda command, log, environment: commands.append((log.name, command)) or 7):
            self.assertEqual([ci.main([step, "cli"]) for step in ("build", "test")], [7, 7])
        (build_log, build), (test_log, test) = commands
        self.assertEqual((build_log, test_log), ("build.log", "test.log"))
        # The tests, and not this lane's build, run below the user's own systemd manager.
        self.assertEqual(test[:len(ci.USER_SCOPE)], list(ci.USER_SCOPE))
        test = test[len(ci.USER_SCOPE):]
        self.assertEqual(test[-2:], ["--", "--show-output"])
        # What the verdict reads there pairs what Cargo says with what its programs printed.
        self.assertEqual(test[:-2], ci.lane_command(ROOT, "cli", "--in-order"))
        self.assertEqual([word for word in build if word not in ("--allow-warnings", "--no-run")], ci.lane_command(ROOT, "cli"))
        self.assertLess(build.index("--allow-warnings"), build.index("test"))
        self.assertEqual(build[-1], "--no-run")

    def test_only_the_build_of_ui_is_kept_from_taking_all_of_the_machines_memory(self):
        limit = [*ci.USER_SCOPE, "--property=MemoryMax=87%"]
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), \
                mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                mock.patch.object(ci, "MEMINFO", Path(out, "no-meminfo")), mock.patch.object(ci, "run", return_value=7) as run:
            for lane in ci.LANES:
                with self.subTest(lane=lane):
                    self.assertEqual(ci.main(["build", lane]), 7)
                    self.assertEqual(run.call_args.args[0], [*(limit if lane == "ui" else ()),
                                                             *ci.lane_command(ROOT, lane, "--allow-warnings"), "--no-run"])

    def test_a_failed_build_says_that_processes_were_killed_for_memory(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out:
            vmstat = Path(out, "vmstat")

            def build(status, before, after):
                vmstat.write_text(before)
                written = []
                with mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), mock.patch.object(ci, "VMSTAT", vmstat), \
                        mock.patch.object(ci, "MEMINFO", Path(out, "no-meminfo")), \
                        mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                        mock.patch.object(ci, "_write_stdout", lambda data: written.append(data.decode())), \
                        mock.patch.object(ci, "run", lambda *_: vmstat.write_text(after) and status):
                    self.assertEqual(ci.main(["build", "ui"]), status)
                return written

            self.assertEqual(build(101, "pgfault 9\noom_kill 2\n", "pgfault 12\noom_kill 5\n"),
                             ["rust-ci: the kernel killed 3 processes for memory during the build\n"])
            self.assertEqual(build(101, "oom_kill 2\n", "oom_kill 2\n"), [])
            self.assertEqual(build(0, "oom_kill 2\n", "oom_kill 5\n"), [])
            self.assertEqual(build(101, "pgfault 9\n", "pgfault 9\n"), [])

    def test_the_host_tests_get_the_daemon_built_for_them(self):
        runs = []
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home:
            out = Path(home, "out")

            def run(command, log, environment, answer=None):
                runs.append((command, log.name, environment.get(ci.HOST_HELPER)))
                if answer:
                    answer.write_text(f"{sys.executable}\n")
                return 0

            with mock.patch.dict(os.environ, {"RUST_CI_OUT": str(out)}), mock.patch.object(ci, "run", run), \
                    mock.patch.object(ci, "MEMINFO", Path(home, "no-meminfo")), \
                    mock.patch.object(ci, "run_in_two", lambda command, out, environment, longest: run(
                        command, out / "test.log", environment)), \
                    mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                    contextlib.redirect_stderr(io.StringIO()) as error:
                self.assertEqual([ci.main([step, "host"]) for step in ("build", "test")], [0, 0])
                tests = ci.lane_command(ROOT, "host")
                self.assertEqual(runs[1], ([sys.executable, "-B", str(ROOT / "scripts/cargo-host-test-helper.py"),
                                            *tests[tests.index("cargo"):]], "build.log", None))
                self.assertEqual(runs[2], ([*ci.USER_SCOPE, *ci.lane_command(ROOT, "host", "--in-order"), "--", "--show-output"],
                                           "test.log", sys.executable))
                # Without it those tests would start whatever daemon they find.
                (out / "host-helper").write_text("")
                self.assertEqual((ci.main(["test", "host"]), len(runs)), (2, 3))
                self.assertIn("no daemon for the tests to start", error.getvalue())

    def test_the_longest_program_runs_beside_the_others_and_each_runs_once(self):
        # A Cargo that starts three programs through its runner, one after another, and ends as the last failure.
        cargo = f"""#!{sys.executable}
import os, shlex, subprocess, sys
ended = 0
for name in ("first-0a1b", "long_one-0a1b", "long_one_more-0a1b"):
    print("Running", name, flush=True)
    here = os.path.dirname(os.path.abspath(__file__))
    ended = subprocess.run([*shlex.split(os.environ[{ci.RUNNER!r}]), here + "/" + name, "--show-output"],
                           cwd=here + "/in", env={{**os.environ, "CARGO_BIN_EXE_my-tool": "x"}}).returncode or ended
sys.exit(ended)
"""
        # Not a shell script: dash, which is `sh` on Ubuntu, drops a variable with a hyphen in its name.
        tells = f"""#!{sys.executable}
import os, sys
for name in ("CARGO_BIN_EXE_my-tool", {ci.RUNNER!r}):
    if name in os.environ:
        print(name + "=" + os.environ[name])
open(sys.argv[0] + ".ran", "a").write(sys.argv[1] + " ran\\n")
print("said by", os.path.basename(sys.argv[0]))
"""
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, \
                mock.patch.object(sys, "stdout", mock.Mock(buffer=io.BytesIO())) as shown:
            home = Path(home)
            (home / "in").mkdir()
            waits = "for _ in $(seq 100); do [ -e ../%s ] && break; sleep 0.1; done; [ -e ../%s ] || exit 9; "
            # The longest and the first each end only once the other has started.
            for name, does in (("cargo", cargo), ("long_one_more-0a1b", tells), ("first-0a1b", ": > ../first; " + waits % (("long",) * 2)),
                               ("long_one-0a1b", ": > ../long; " + waits % (("first",) * 2))):
                (home / name).write_text(does if does.startswith("#!") else f'#!/bin/sh\n{does}echo "$1 ran, ${{RUST_TEST_THREADS-as many}} at once" >> "$0.ran"; echo "said by ${{0##*/}}"\n')
                (home / name).chmod(0o755)
            environment = {name: value for name, value in os.environ.items() if name != "RUST_TEST_THREADS"}
            with mock.patch.dict(ci.LONGEST_SETTINGS, long_one={"RUST_TEST_THREADS": "7"}):
                self.assertEqual(ci.run_in_two([str(home / "cargo")], home, environment, "long_one"), 0)
            for name, ran in (("first", "ran, as many at once"), ("long_one", "ran, 7 at once"), ("long_one_more", "ran")):
                self.assertEqual((home / f"{name}-0a1b.ran").read_text(), f"--show-output {ran}\n")
            elsewhere = f"{ci.OTHER_PART}\n"
            longest = f"Running first-0a1b\n{elsewhere}Running long_one-0a1b\nsaid by long_one-0a1b\nRunning long_one_more-0a1b\n{elsewhere}"
            others = (f"Running first-0a1b\nsaid by first-0a1b\nRunning long_one-0a1b\n{elsewhere}Running long_one_more-0a1b\n"
                      "CARGO_BIN_EXE_my-tool=x\nsaid by long_one_more-0a1b\n")
            self.assertEqual([(home / f"{part}.log").read_text() for part in ("test", "test-others")], [longest, others])
            self.assertEqual(shown.buffer.getvalue().decode(), longest + others)
            # A failure in either part is the step's.
            for name in ("first", "long_one"):
                was = (home / f"{name}-0a1b").read_text()
                (home / f"{name}-0a1b").write_text(was + "exit 101\n")
                self.assertEqual(ci.run_in_two([str(home / "cargo")], home, dict(os.environ), "long_one"), 101)
                (home / f"{name}-0a1b").write_text(was)

    def test_the_longest_program_is_one_the_lane_has(self):
        for lane, longest in ci.LONGEST.items():
            self.assertIn(longest.replace("_", "-"), ci.lane_command(ROOT, lane))
        self.assertLessEqual(ci.LONGEST_SETTINGS.keys(), set(ci.LONGEST.values()))

    def test_a_command_that_answers_adds_the_rest_to_the_log(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, mock.patch.object(sys, "stdout", mock.Mock()):
            log, answer = Path(out, "build.log"), Path(out, "answer")
            log.write_text("before\n")
            self.assertEqual(ci.run(["sh", "-c", "echo it; echo progress >&2; exit 3"], log, dict(os.environ), answer), 3)
            self.assertEqual((answer.read_text(), log.read_text()), ("it\n", "before\nprogress\n"))
            self.assertEqual(ci.ended(Path(out), "build"), 3)

    def test_a_step_ends_as_its_command_did_and_keeps_its_output(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out:
            log = Path(out, "build.log")
            for status in (0, 1, 101):
                with mock.patch.object(sys, "stdout", mock.Mock()) as shown:
                    self.assertEqual(ci.run(["sh", "-c", f"echo out; echo err >&2; exit {status}"], log, dict(os.environ)), status)
                self.assertEqual(shown.buffer.write.call_count, 2)
                self.assertEqual(log.read_text(), "out\nerr\n")
                self.assertEqual(ci.ended(Path(out), "build"), status)

    def test_the_workspace_compiles_through_clippy_or_not_at_all(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home:
            Path(home, "bin").mkdir()
            Path(home, "rustc").write_text(f"#!/bin/sh\necho {home}\n")
            Path(home, "rustc").chmod(0o755)
            with mock.patch.dict(os.environ, {"PATH": f"{home}:{os.environ['PATH']}"}):
                with self.assertRaises(ci.Refused):
                    ci.lane_environment("cli")
                driver = Path(home, "bin/clippy-driver")
                driver.write_text("")
                driver.chmod(0o755)
                environment = ci.lane_environment("cli")
                self.assertEqual(ci.lane_environment("ui")["CARGO_PROFILE_TEST_DEBUG"], "0")
                # What the build scripts take for "leave the checkout's commit alone".
                self.assertEqual((environment["CAGENTS_BUILD_METADATA_SUPPLIED"], environment["CAGENTS_BUILD_METADATA"]), ("1", ""))
                self.assertEqual(ci.JOBS["ui"], 2)
                # Only where fewer compilers run than there are cores.
                self.assertEqual([ci.lane_environment(lane).get("CAGENTS_COMPILER_TOKENS") for lane in ("ui", "host", "cli")],
                                 [str(ci.COMPILER_TOKENS)] * 2 + [None])
                self.assertLessEqual(int(ci.lane_environment("ui")["CARGO_BUILD_JOBS"]), 2)
                self.assertEqual(environment["RUSTC_WORKSPACE_WRAPPER"], str(driver))
                self.assertTrue(os.access(environment["RUSTC_WRAPPER"], os.X_OK))
                self.assertEqual(environment["CARGO_NET_OFFLINE"], "true")

    def test_the_workspaces_crates_alone_get_the_parallel_frontend(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home:
            compiler = Path(home, "clippy-driver")
            compiler.write_text('#!/bin/sh\necho "$RUSTC_BOOTSTRAP" "$@"\n')
            compiler.chmod(0o755)
            environment = {name: value for name, value in os.environ.items() if not name.startswith(("CAGENTS_", "RUSTC"))}
            environment["CAGENTS_BUILD_OFFLOAD_WORKSPACE_DIRS"] = json.dumps(ci.members(ROOT))
            # As a lane leaves the checkout: without what only the build host's slots need.
            wrapper = shutil.copy(ROOT / ci.COMPILER, home)
            for package, threads in ((ROOT, True), (ROOT / "crates/cagents-ui", True), (Path(home), False)):
                with self.subTest(package=package):
                    said = subprocess.run([wrapper, compiler, "rustc", "--crate-name", "a"], check=True, capture_output=True, text=True,
                                          env={**environment, "CARGO_MANIFEST_DIR": str(package)}).stdout.split()
                    self.assertEqual(said, ["a", "rustc", "--crate-name", "a", "-Zthreads=8", "-Zallow-features="] if threads
                                     else ["rustc", "--crate-name", "a"])

    def test_the_tests_files_are_where_the_job_put_them_in_memory(self):
        prepares = steps()["Keep the tests' files in memory"]
        self.assertIn(f"install -d -m 700 {ci.TEMPORARY}\n", prepares)
        self.assertIn(f"sudo mount -o loop,discard \"$image\" {ci.TEMPORARY.parent}\n", prepares)
        self.assertIn("image=/dev/shm/", prepares)
        names = list(steps())
        self.assertLess(names.index("Keep the tests' files in memory"), names.index("Build and lint"))

    def test_an_unknown_lane_is_refused(self):
        with self.assertRaises(ci.Refused):
            ci.lane_command(ROOT, "unknown")


# What Cargo and its harnesses print where two of them fail, as the log keeps it. One of the
# tests, and one that passes, runs a harness of its own that fails.
AGAIN = """\

running 1 test
test {0} ... FAILED

failures:

---- {0} stdout ----
thread '{0}' panicked at src/a.rs:3:5:

failures:
    {0}

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.01s

"""
FAILED = f"""\
     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)

running 2 tests
test a::one ... FAILED
test a::two ... ok

failures:

---- a::one stdout ----
{AGAIN.format("a::one")}
failures:
    not::a_test

failures:
    a::one

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

error: test failed, to rerun pass `-p cagents --lib`
     Running unittests src/lib.rs (target/debug/deps/cagents_ids-0a1b2c3d4e5f6071)

running 1 test
test i::one ... ok

successes:

---- i::one stdout ----
{AGAIN.format("a::helper")}
successes:
    i::one

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

     Running tests/cli_contracts.rs (target/debug/deps/cli_contracts-0a1b2c3d4e5f6071)

running 2 tests

failures:

---- contract stdout ----

failures:
    contract
    other::contract - should panic

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

what a process says that a test left behind
error: test failed, to rerun pass `-p cagents-cli --test cli_contracts`
error: 2 targets failed:
    `-p cagents --lib`
    `-p cagents-cli --test cli_contracts`
"""
CRASHED = FAILED.replace("     Running tests/cli_contracts.rs", """\
     Running unittests src/lib.rs (target/debug/deps/cagents_os-0a1b2c3d4e5f6071)

running 1 test
error: test failed, to rerun pass `-p cagents-os --lib`

Caused by:
  process didn't exit successfully: `cagents_os-0a1b2c3d4e5f6071` (signal: 11, SIGSEGV: invalid memory reference)
     Running tests/cli_contracts.rs""").replace("error: 2 targets failed:\n    `-p cagents --lib`\n",
                                                "error: 3 targets failed:\n    `-p cagents --lib`\n    `-p cagents-os --lib`\n")
BROKEN = """\
\x1b[1m\x1b[31merror[E0308]\x1b[0m: mismatched types
   --> src/a.rs:7:9
    |
error: could not compile `cagents` (lib) due to 1 previous error
"""
WARNED = "warning: unused variable: `x`\n --> src/a.rs:7:9\n"
CLOSING = "cargo-lane: 1 warning from the workspace's crates (src/a.rs:7); main's build check fails on them\n"


class Verdicts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.out = Path(temporary.name)

    def verdict(self, build, test, build_log="", test_log=""):
        """The verdict on steps that ended with these statuses, None for one that did not end."""
        for name, status, log in (("build", build, build_log), ("test", test, test_log)):
            (self.out / f"{name}.log").write_text(log)
            (self.out / f"{name}.exit").unlink(missing_ok=True)
            if status is not None:
                (self.out / f"{name}.exit").write_text(f"{status}\n")
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["sha"], found["lane"]), (SHA, "cli"))
        self.assertIn(f"cli: {found['result']}", ci.summary(found))
        return found

    def judged(self, *steps):
        found = self.verdict(*steps)
        return found["result"], found["step"]

    def test_a_lane_passes_only_when_both_steps_did(self):
        for build in (0, 1, 2, 101, 137, None):
            for test in (0, 1, 2, 101, 137, None):
                with self.subTest(build=build, test=test):
                    self.assertEqual(self.judged(build, test) == ("passed", None), build == test == 0)

    def test_a_lane_that_was_not_judged_has_no_result(self):
        self.assertEqual(ci.verdict(SHA, "cli", self.out / "missing")["step"], "setup")
        killed = BROKEN + "  process didn't exit successfully: `clippy-driver` (signal: 9, SIGKILL: kill)\n"
        driver = "error: linking with `cc` failed: signal: 9 (SIGKILL)\n"
        linker = "  = note: collect2: fatal error: ld terminated with signal 9 [Killed]\n"
        disk = "error: failed to write target/debug/a.rlib: No space left on device (os error 28)\n"
        for steps, step in (((None, None), "setup"), ((None, None, "   Compiling cagents"), "build"), ((2, None), "build"),
                            ((101, None, killed), "build"), ((101, None, driver), "build"), ((101, None, linker), "build"),
                            ((101, None, disk), "build"),
                            ((0, None), "tests"), ((0, 2, WARNED, CLOSING), "tests"), ((0, 1, WARNED), "tests")):
            with self.subTest(steps=steps):
                self.assertEqual(self.judged(*steps), ("none", step))

    def test_a_lane_that_does_not_compile_names_the_errors(self):
        self.assertEqual(self.judged(101, None, BROKEN), ("failed", "build"))
        # The build allows warnings, so whatever ended this with 1 was not the code.
        self.assertEqual(self.judged(1, None, WARNED + CLOSING), ("none", "build"))
        for quoted in ("No space left on device", "signal: 9"):
            for sign in "|~+-":
                self.assertEqual(self.judged(101, None, BROKEN + f'7 {sign}     fail("{quoted}");\n'), ("failed", "build"))
        self.assertEqual(self.verdict(101, None, BROKEN)["diagnostics"],
                         [{"level": "error", "message": "mismatched types", "path": "src/a.rs", "line": 7}])

    def compiled(self, check, shipped, check_log="", shipped_log=""):
        out = Path(tempfile.mkdtemp(prefix="rust-ci-"))
        self.addCleanup(shutil.rmtree, out)
        for name, status, log in (("check", check, check_log), ("shipped", shipped, shipped_log)):
            if log or status is not None:
                (out / f"{name}.log").write_text(log)
            if status is not None:
                (out / f"{name}.exit").write_text(f"{status}\n")
        return ci.compile_verdict(SHA, "cli", out)

    def test_a_lane_compiles_when_its_targets_and_its_executable_do(self):
        warned = WARNED + CLOSING
        killed = BROKEN + "  (signal: 9, SIGKILL: kill)\n"
        for steps_, expected in (((0, 0), ("passed", None)),
                                 ((101, 0, BROKEN), ("failed", "check")),
                                 ((0, 101, "", BROKEN), ("failed", "shipped")),
                                 ((1, 0, warned), ("failed", "lint")),
                                 ((0, 1, "", warned), ("failed", "shipped")),
                                 # An error outranks a warning, whichever step has it, and an answer none.
                                 ((1, 101, warned, BROKEN), ("failed", "shipped")),
                                 ((None, 101, "", BROKEN), ("failed", "shipped")),
                                 ((101, 0, killed), ("none", "check")),
                                 ((0, 2), ("none", "setup")),
                                 ((0, None, "Checking", "Checking"), ("none", "shipped")),
                                 ((None, None), ("none", "setup"))):
            with self.subTest(steps=steps_[:2], expected=expected):
                found = self.compiled(*steps_)
                self.assertEqual((found["result"], found["step"]), expected)
        found = self.compiled(1, 101, warned, BROKEN)
        self.assertEqual({entry["level"] for entry in found["diagnostics"]}, {"error", "warning"})
        self.assertEqual(set(found), set(self.verdict(0, 0)))

    def test_failed_tests_are_named_with_their_harness(self):
        found = self.verdict(0, 101, WARNED, FAILED)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual([(entry["target"], entry["test"]) for entry in found["failed_tests"]],
                         [("-p cagents --lib", "a::one"), ("-p cagents-cli --test cli_contracts", "contract"),
                          ("-p cagents-cli --test cli_contracts", "other::contract - should panic")])

    def test_a_lane_tested_in_two_parts_is_judged_by_both(self):
        def judged(longest, others, *logs):
            self.verdict(0, longest)
            for part, log in zip(("test", "test-others"), logs):
                (self.out / f"{part}.log").write_text(log)
            (self.out / "test-others.exit").unlink(missing_ok=True)
            if others is not None:
                (self.out / "test-others.exit").write_text(f"{others}\n")
            return ci.verdict(SHA, "host", self.out)

        for longest, others, result in ((0, 0, "passed"), (101, 0, "failed"), (0, 101, "failed"), (0, None, "none"),
                                        (None, 101, "none"), (0, 137, "none"), (101, 2, "none")):
            with self.subTest(longest=longest, others=others):
                self.assertEqual(judged(longest, others)["result"], result)
        self.assertEqual(judged(1, 1, CLOSING, CLOSING)["step"], "lint")
        # Each log's results pair with its own closing list, whatever the other holds.
        own = FAILED.replace("`-p cagents --lib`", "`-p cagents-host --lib`").replace("a::one", "h::one")
        for logs in ((own, FAILED), (FAILED, own)):
            found = judged(101, 101, *logs)
            self.assertIn({"target": "-p cagents-host --lib", "test": "h::one"}, found["failed_tests"])
            self.assertIn({"target": "-p cagents --lib", "test": "a::one"}, found["failed_tests"])
            self.assertEqual(len(found["failed_targets"]), 4)

    def test_tests_that_were_stopped_say_where_and_hide_no_failure(self):
        again = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n"
        ended = "     Running unittests src/lib.rs (target/debug/deps/cagents_os-0a1b2c3d4e5f6071)\n" \
                "running 1 test\ntest o::one ... ok\n\n" + again
        hung = (ended + "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\nrunning 4 tests\n"
                "test a::slow has been running for over 60 seconds\ntest a::hangs has been running for over 60 seconds\n"
                "test a::slow - should panic ... ok\nrunning 1 test\ntest a::again ... ok\n\n" + again)
        before_it_ended = "was stopped before it ended, as at the step's time limit"
        for status, log, says, *running in (
                (None, hung, f"{before_it_ended}, in `cagents`", "a::hangs"),
                (137, hung.partition("test a::slow")[0], "ended with status 137, in `cagents`"),
                (None, ended, before_it_ended), (None, "", "never started its tests"),
                (None, f"{ended}     Running tests/b.rs (target/debug/deps/b-0a1b2c3d4e5f6071)\n{ci.OTHER_PART}\n", before_it_ended)):
            with self.subTest(status=status, log=log):
                found = self.verdict(0, status, "", log)
                self.assertEqual((found["result"], found["step"]), ("none", "tests"))
                self.assertEqual(found["stopped"], [{"part": "test", "says": says, "running": running}])
                self.assertIn("\n".join([f"- `test` {says}", *(f"  - `{test}` had" for test in running)]), ci.summary(found))
        found = self.verdict(0, None, "", hung + "test a::breaks ... FAILED\n")
        self.assertEqual((found["result"], found["failed_tests"]), ("failed", [{"target": None, "test": "a::breaks"}]))
        # What one part found failing stands beside another that was stopped.
        self.verdict(0, 101, "", FAILED)
        (self.out / "test-others.log").write_text(hung)
        (self.out / "test-others.exit").unlink(missing_ok=True)
        found = ci.verdict(SHA, "host", self.out)
        self.assertEqual((found["result"], len(found["failed_tests"])), ("failed", 3))
        self.assertEqual([entry["part"] for entry in found["stopped"]], ["test-others"])
        self.verdict(0, 1, WARNED, CLOSING)
        found = ci.verdict(SHA, "host", self.out)
        self.assertEqual((found["result"], found["step"], len(found["stopped"])), ("failed", "lint", 1))
        for steps in ((0, 0), (0, 101, "", FAILED), (0, 1, WARNED, CLOSING), (101, None, BROKEN), (None, None)):
            self.assertEqual(self.verdict(*steps)["stopped"], [])

    def test_the_end_of_a_stopped_part_is_in_the_jobs_log_before_the_verdict(self):
        self.verdict(0, None, "", "".join(f"line {number}\n" for number in range(100)))
        with mock.patch.dict(os.environ, RUST_CI_OUT=str(self.out)), contextlib.redirect_stdout(io.StringIO()) as printed:
            os.environ.pop("GITHUB_STEP_SUMMARY", None)
            self.assertEqual(ci.main(["verdict", "cli"]), 0)
        lines = printed.getvalue().splitlines()
        self.assertEqual(lines[:2] + lines[-2:-1], ["The end of test.log:", "line 60", "line 99"])
        self.assertEqual(json.loads(lines[-1])["stopped"][0]["part"], "test")

    def test_a_crashed_harness_is_named_beside_the_failed_tests_of_others(self):
        found, others = self.verdict(0, 101, "", CRASHED), self.verdict(0, 101, "", FAILED)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual(found["failed_tests"], others["failed_tests"])
        self.assertEqual(found["failed_targets"], ["-p cagents --lib", "-p cagents-os --lib", "-p cagents-cli --test cli_contracts"])
        self.assertIn("harness `-p cagents-os --lib`", ci.summary(found))
        self.assertNotIn("harness", ci.summary(others))

    def test_a_passing_test_that_skipped_what_it_is_for_is_named(self):
        log = ("running 3 tests\ntest a::skipped ... ok\ntest a::real ... ok\ntest b::scope ... ok\n\nsuccesses:\n\n"
               "---- a::real stdout ----\ntest a::skipped ... ok\nran it all\n\n"
               "---- a::skipped stdout ----\nsetting up\nskipped: keyring is not installed\nskipping the rest\n\n"
               "---- b::scope stdout ----\nscope isolation unqualified: no user scope\n\n"
               "successes:\n    a::real\n    a::skipped\n    b::scope\n\ntest result: ok. 3 passed; 0 failed; 0 ignored\n")
        found = self.verdict(0, 0, test_log=log)
        self.assertEqual(found["result"], "passed")
        self.assertEqual(found["skipped_tests"], [
            {"test": "a::skipped", "says": "skipped: keyring is not installed"},
            {"test": "b::scope", "says": "scope isolation unqualified: no user scope"}])
        self.assertIn("- skipped `a::skipped`, which nothing else runs, so main's run fails: skipped: keyring", ci.summary(found))

    def test_a_run_of_main_fails_on_a_skipped_check_and_a_dispatch_only_says_so(self):
        skipped = {"result": "passed", "stopped": [], "skipped_tests": [{"test": "a::b", "says": "skipped: no keyring"}]}
        for event, found, status in (("push", skipped, 1), ("workflow_dispatch", skipped, 0),
                                     ("push", skipped | {"skipped_tests": []}, 0)):
            with self.subTest(event=event, found=found), mock.patch.object(ci, "verdict", return_value=found), \
                    mock.patch.dict(os.environ, RUST_CI_OUT=str(self.out), GITHUB_EVENT_NAME=event), \
                    contextlib.redirect_stdout(io.StringIO()):
                os.environ.pop("GITHUB_STEP_SUMMARY", None)
                self.assertEqual(ci.main(["verdict", "cli"]), status)

    def test_a_failed_lane_says_which_script_it_lacked(self):
        def missed(tests, line):
            (self.out / "hidden-scripts").write_text("scripts/release\nscripts/helper.py\n")
            return self.verdict(0, tests, test_log=line + "\n")

        for line, script in (("sh: 1: /home/x/scripts/release: not found", "scripts/release"),
                             ("ModuleNotFoundError: No module named 'helper'", "scripts/helper.py")):
            with self.subTest(line=line):
                found = missed(101, line)
                self.assertEqual(found["hidden_scripts"], [script])
                self.assertIn(f"the log names `{script}`", ci.summary(found))
        self.assertEqual(missed(101, "scripts/release-metadata: failed")["hidden_scripts"], [])
        self.assertEqual(missed(0, "ran scripts/release")["hidden_scripts"], [])

    def test_a_lane_only_warnings_fail_says_so(self):
        self.assertIn("from the workspace's crates\"", (ROOT / "scripts/cargo-lane").read_text())
        # Whether or not the warning is one whose place can be read.
        for warning in (WARNED, "warning: two\nlines\n"):
            self.assertEqual(self.judged(0, 1, warning, "test result: ok. 3 passed; 0 failed\n" + CLOSING), ("failed", "lint"))

    def test_a_handful_of_failed_tests_are_retried_once_and_passing_clears_the_lane(self):
        # FAILED has 3 tests across 2 binaries (<= RETRY_LIMIT) and no crashes/warnings.
        self.verdict(0, 101, "", FAILED)
        entries = ci.retryable_failures("cli", self.out, 101)
        self.assertEqual(
            [(e["binary"], e["target"], e["test"]) for e in entries],
            [
                ("cagents-0a1b2c3d4e5f6071", "-p cagents --lib", "a::one"),
                ("cli_contracts-0a1b2c3d4e5f6071", "-p cagents-cli --test cli_contracts", "contract"),
                ("cli_contracts-0a1b2c3d4e5f6071", "-p cagents-cli --test cli_contracts", "other::contract"),
            ],
        )

        retry_ok = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one ... ok\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.01s\n"
            "     Running tests/cli_contracts.rs (target/debug/deps/cli_contracts-0a1b2c3d4e5f6071)\n"
            "running 2 tests\ntest contract ... ok\ntest other::contract - should panic ... ok\n\n"
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
        )

        def fake_run(command, log, environment, answer=None):
            self.assertIn(ci.RUNNER, environment)
            self.assertIn("retry-program", environment[ci.RUNNER])
            log.write_text(retry_ok)
            log.with_suffix(".exit").write_text("0\n")
            return 0

        with mock.patch.object(ci, "run", side_effect=fake_run), contextlib.redirect_stdout(io.StringIO()):
            status = ci.run_retry("cli", ["cargo", "test"], self.out, {}, entries)
        self.assertEqual(status, 0)
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["result"], found["step"]), ("passed", None))
        self.assertEqual(found["failed_tests"], [])
        self.assertEqual(found["failed_targets"], [])
        self.assertEqual(len(found["retried_tests"]), 3)
        self.assertIn("- passed only on the second try: `a::one` in `-p cagents --lib`", ci.summary(found))

        # `verdict` CLI writes retried-report.json and sets GITHUB_OUTPUT retried=true.
        gh_out = self.out / "gh_output"
        with mock.patch.dict(os.environ, RUST_CI_OUT=str(self.out), GITHUB_EVENT_NAME="push",
                             GITHUB_OUTPUT=str(gh_out)), contextlib.redirect_stdout(io.StringIO()):
            os.environ.pop("GITHUB_STEP_SUMMARY", None)
            self.assertEqual(ci.main(["verdict", "cli"]), 0)
        self.assertIn("retried=true\n", gh_out.read_text())
        report = json.loads((self.out / "retried-report.json").read_text())
        self.assertEqual((report["lane"], len(report["retried_tests"])), ("cli", 3))

    def test_a_retry_that_fails_or_runs_nothing_stays_red(self):
        self.verdict(0, 101, "", FAILED)
        entries = ci.retryable_failures("cli", self.out, 101)

        # Case 1: retry exits 0 without actually printing `... ok` for every planned test (fail-safe).
        def fake_empty(command, log, environment, answer=None):
            log.write_text("     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\nrunning 0 tests\n")
            log.with_suffix(".exit").write_text("0\n")
            return 0

        with mock.patch.object(ci, "run", side_effect=fake_empty), contextlib.redirect_stdout(io.StringIO()):
            status = ci.run_retry("cli", ["cargo", "test"], self.out, {}, entries)
        self.assertEqual(status, ci.CARGO_FAILED)
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["result"], found["step"], found["retried_tests"]), ("failed", "tests", []))
        self.assertEqual(len(found["failed_tests"]), 3)

        # Case 2: retry fails again on one of the tests.
        retry_failed = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one ... FAILED\n\nfailures:\n    a::one\n\n"
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n"
            "error: test failed, to rerun pass `-p cagents --lib`\n"
            "error: 1 target failed:\n    `-p cagents --lib`\n"
        )

        def fake_fail(command, log, environment, answer=None):
            log.write_text(retry_failed)
            log.with_suffix(".exit").write_text("101\n")
            return 101

        with mock.patch.object(ci, "run", side_effect=fake_fail), contextlib.redirect_stdout(io.StringIO()):
            status = ci.run_retry("cli", ["cargo", "test"], self.out, {}, entries)
        self.assertEqual(status, 101)
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["result"], found["step"], found["retried_tests"]), ("failed", "tests", []))
        self.assertEqual(found["failed_tests"], [{"target": "-p cagents --lib", "test": "a::one"}])

    def test_a_retried_test_that_passes_by_skipping_still_fails_main(self):
        self.verdict(0, 101, "", FAILED)
        entries = ci.retryable_failures("cli", self.out, 101)
        retry_skipped = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one ... ok\n\nsuccesses:\n\n---- a::one stdout ----\nskipped: missing tool\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
            "     Running tests/cli_contracts.rs (target/debug/deps/cli_contracts-0a1b2c3d4e5f6071)\n"
            "running 2 tests\ntest contract ... ok\ntest other::contract - should panic ... ok\n\n"
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
        )

        def fake_run(command, log, environment, answer=None):
            log.write_text(retry_skipped)
            log.with_suffix(".exit").write_text("0\n")
            return 0

        with mock.patch.object(ci, "run", side_effect=fake_run), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(ci.run_retry("cli", ["cargo", "test"], self.out, {}, entries), 0)
        gh_out = self.out / "gh_output"
        with mock.patch.dict(os.environ, RUST_CI_OUT=str(self.out), GITHUB_EVENT_NAME="push",
                             GITHUB_OUTPUT=str(gh_out)), contextlib.redirect_stdout(io.StringIO()):
            os.environ.pop("GITHUB_STEP_SUMMARY", None)
            self.assertEqual(ci.main(["verdict", "cli"]), 1)
        self.assertFalse(gh_out.exists())

    def test_pass_one_failure_stdout_skip_word_does_not_taint_clean_retry_pass(self):
        fail_with_skip_word = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one ... FAILED\n\nfailures:\n\n"
            "---- a::one stdout ----\nskipping cleanup after transient failure\n\n"
            "failures:\n    a::one\n\n"
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
            "error: test failed, to rerun pass `-p cagents --lib`\n"
            "error: 1 target failed:\n    `-p cagents --lib`\n"
        )
        self.verdict(0, 101, "", fail_with_skip_word)
        entries = ci.retryable_failures("cli", self.out, 101)
        retry_clean = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one ... ok\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
        )

        def fake_run(command, log, environment, answer=None):
            log.write_text(retry_clean)
            log.with_suffix(".exit").write_text("0\n")
            return 0

        with mock.patch.object(ci, "run", side_effect=fake_run), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(ci.run_retry("cli", ["cargo", "test"], self.out, {}, entries), 0)
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["result"], found["skipped_tests"]), ("passed", []))

    def test_interrupted_retry_without_retried_json_reports_stopped_retry_part(self):
        self.verdict(0, 101, "", FAILED)
        (self.out / "retry-plan.json").write_text(json.dumps({"lane": "cli", "binaries": {}}))
        (self.out / "retry.log").write_text(
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a::one has been running for over 60 seconds\n"
        )
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual(len(found["stopped"]), 1)
        self.assertEqual(found["stopped"][0]["part"], "retry")
        self.assertEqual(found["stopped"][0]["running"], ["a::one"])

    def test_all_retried_passed_ignores_show_output_stdout_and_checks_summary_counts(self):
        # Test a passes and prints `test b ... ok` in its captured stdout while b never ran.
        spoofed = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            "running 1 test\ntest a ... ok\n\nsuccesses:\n\n---- a stdout ----\ntest b ... ok\n\n"
            "successes:\n    a\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 0.01s\n"
        )
        self.assertFalse(ci.all_retried_passed(spoofed, {"cagents-0a1b2c3d4e5f6071": ["a", "b"]}))
        # A test printing OTHER_PART in its stdout still counts as passed.
        prints_other = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            f"running 1 test\ntest a ... ok\n\nsuccesses:\n\n---- a stdout ----\n{ci.OTHER_PART}\n\n"
            "successes:\n    a\n\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 0.01s\n"
        )
        self.assertTrue(ci.all_retried_passed(prints_other, {"cagents-0a1b2c3d4e5f6071": ["a"]}))

    def test_crashes_warnings_interrupts_and_many_failures_are_never_retried(self):
        # Harness crash alongside normal failures.
        self.verdict(0, 101, "", CRASHED)
        self.assertEqual(ci.retryable_failures("cli", self.out, 101), [])
        # Two-part lane where one part exited 101 without named test failures (e.g. linker error)
        # while the other part had 1 normal test failure must NOT retry and swallow the 101.
        self.verdict(0, 101, "", "error: linking with `cc` failed: exit status: 1\n")
        (self.out / "test-others.log").write_text(FAILED)
        (self.out / "test-others.exit").write_text("101\n")
        self.assertEqual(ci.retryable_failures("host", self.out, 101), [])
        # Two-part lane where part 1 exited 101 with an unknown empty failure (no link error text either).
        self.verdict(0, 101, "", "unexpected harness failure\n")
        (self.out / "test-others.log").write_text(FAILED)
        (self.out / "test-others.exit").write_text("101\n")
        self.assertEqual(ci.retryable_failures("host", self.out, 101), [])
        # Single-target harness crash without `error: N targets failed:`.
        single_crash = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents_os-0a1b2c3d4e5f6071)\n"
            "running 1 test\nerror: test failed, to rerun pass `-p cagents-os --lib`\n\n"
            "Caused by:\n  process didn't exit successfully: `cagents_os-0a1b2c3d4e5f6071` (signal: 11, SIGSEGV)\n"
        )
        self.verdict(0, 101, "", single_crash)
        self.assertEqual(ci.retryable_failures("cli", self.out, 101), [])
        # Workspace warnings alongside failures.
        self.verdict(0, 101, "", FAILED + CLOSING)
        self.assertEqual(ci.retryable_failures("cli", self.out, 101), [])
        # Too many failed tests (> RETRY_LIMIT).
        many_names = "\n".join(f"    t{i}" for i in range(ci.RETRY_LIMIT + 1))
        many = (
            "     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b2c3d4e5f6071)\n"
            f"running 10 tests\nfailures:\n{many_names}\n\n"
            f"test result: FAILED. 0 passed; {ci.RETRY_LIMIT + 1} failed; 0 ignored; 0 measured; 0 filtered out\n"
            "error: test failed, to rerun pass `-p cagents --lib`\nerror: 1 target failed:\n    `-p cagents --lib`\n"
        )
        self.verdict(0, 101, "", many)
        self.assertEqual(ci.retryable_failures("cli", self.out, 101), [])
        # Non-CARGO_FAILED status (e.g. killed/signal/warnings).
        self.verdict(0, 137, "", FAILED)
        self.assertEqual(ci.retryable_failures("cli", self.out, 137), [])

    def test_retry_program_runs_only_planned_binaries_with_exact_test_names_and_stack(self):
        plan_path = self.out / "retry-plan.json"
        plan_path.write_text(json.dumps({
            "lane": "ui",
            "binaries": {"cagents_ui-0123456789abcdef": ["chat::one", "chat::two"]},
        }))
        with contextlib.redirect_stdout(io.StringIO()) as shown:
            self.assertEqual(ci.retry_program(str(plan_path), ["/t/target/debug/deps/other-0123456789abcdef"]), 0)
        self.assertEqual(shown.getvalue().strip(), ci.OTHER_PART)
        with mock.patch.dict(os.environ, {ci.RUNNER: "x"}, clear=False), \
                mock.patch.object(ci.os, "execve") as execve:
            ci.retry_program(str(plan_path), ["/t/target/debug/deps/cagents_ui-0123456789abcdef", "--show-output"])
        execve.assert_called_once()
        path, argv, env = execve.call_args.args
        self.assertEqual(path, "/t/target/debug/deps/cagents_ui-0123456789abcdef")
        self.assertEqual(argv, [path, "--exact", "--show-output", "chat::one", "chat::two"])
        self.assertNotIn(ci.RUNNER, env)
        self.assertEqual(env["RUST_MIN_STACK"], str(ci.lane_manifest.WINDOW_STACK))


# The steps that leave a run's build output to later ones.
KEEPING = ["Pack the build output for later runs", "Keep the build output"]


def steps(workflow=WORKFLOW):
    """The WORKFLOW's steps, by name: each one's text."""
    return dict(re.findall(r"^      - name: (.+)\n((?:(?!      - name: ).*\n)*)", workflow, re.MULTILINE))


def step_script(name):
    """What GitHub runs for a step, with its lane expanded."""
    lines = steps()[name].split("        run: |\n")[1].splitlines()
    return "\n".join(line[10:] for line in lines if line.startswith(" " * 10)).replace("${{ matrix.lane }}", "cli")


class Workflow(unittest.TestCase):
    def test_it_runs_for_main_and_dispatches_with_nothing_to_steal(self):
        triggers = WORKFLOW[WORKFLOW.index("\non:"):WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["push", "workflow_dispatch"])
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", WORKFLOW), ["  contents: read\n  # To start from what an earlier run of main built.\n  actions: read\n"])
        self.assertNotIn("secrets.", WORKFLOW)
        self.assertNotIn("actions/cache", WORKFLOW)
        checkouts = WORKFLOW.count("uses: actions/checkout@")
        self.assertEqual(WORKFLOW.count("persist-credentials: false"), checkouts)
        for action in re.findall(r"uses: (\S+)", WORKFLOW):
            self.assertRegex(action, r"@[0-9a-f]{40}$")

    def test_a_step_runs_out_of_time_before_its_job_does(self):
        # GitHub ends a job at its limit as cancelled, which main's issue ignores.
        [job] = re.findall(r"^    timeout-minutes: (\d+)$", WORKFLOW, re.MULTILINE)
        limits = {name: int(found[1]) for name, step in steps().items()
                  if (found := re.search(r"^        timeout-minutes: (\d+)$", step, re.MULTILINE))}
        self.assertEqual(set(limits), {"Add swap for the UI build", "Build and lint", "Test",
                                       "Start from main's build output", "Keep the verdict and logs",
                                       "Keep the retried tests", "Pack the build output for later runs",
                                       "Keep the build output"})
        self.assertLessEqual(sum(limits.values()) + 5, int(job))

    def test_main_is_tested_beside_its_compile_check_at_the_same_pushes(self):
        def push(workflow):
            return re.search(r"^  push:\n(?:    .*\n)+", workflow, re.MULTILINE)[0]

        self.assertEqual(push(WORKFLOW), push(COMPILE_WORKFLOW))
        self.assertIn("    branches:\n      - main\n", push(WORKFLOW))
        self.assertNotRegex(WORKFLOW, r"(?m)^    if:")

    def test_every_job_tests_the_commit_its_run_is_named_after(self):
        self.assertIn("      TESTED: ${{ github.sha }}\n", WORKFLOW)
        self.assertEqual(re.findall(r"^\s*ref: (.+)$", WORKFLOW, re.MULTILINE), ["${{ env.TESTED }}"])
        self.assertIn('test "$(git rev-parse HEAD)" = "$TESTED"\n', steps()["Verify the source remains unchanged"])
        [title] = re.findall(r"^run-name: >-\n((?:  .+\n)+)", WORKFLOW, re.MULTILINE)
        self.assertEqual(" ".join(title.split()), "${{ github.event_name == 'push' && format('Rust at {0}', github.sha) "
                                                  "|| inputs.places && format('Rust in {0}', inputs.places) || 'Rust' }}")

    def test_no_run_step_expands_what_a_caller_wrote(self):
        for step in steps().values():
            for expression in re.findall(r"\$\{\{\s*(.+?)\s*\}\}", step.partition("        run: ")[2]):
                self.assertRegex(expression, r"^matrix\.lane$")

    def test_every_covered_lane_has_a_job(self):
        self.assertEqual(re.findall(r"^  (\w+):\n    name:", WORKFLOW, re.MULTILINE), ["lane"])
        self.assertIn("    strategy:\n      fail-fast: false\n      matrix:\n"
                      f"        lane: [{', '.join(ci.LANES)}]\n"
                      "        # A dispatch has", WORKFLOW)
        dispatched = WORKFLOW[WORKFLOW.index("        exclude:\n"):WORKFLOW.index("    steps:\n")]
        for lane in ci.LANES:
            self.assertIn(f"          - lane: ${{{{ inputs.lanes && !contains(inputs.lanes, '{lane}') && '{lane}' || 'none' }}}}\n",
                          dispatched)
        self.assertIn("    name: Rust ${{ matrix.lane }}\n    runs-on: ", WORKFLOW)

    def test_the_host_lane_gets_the_zig_the_repository_pins(self):
        pinned = tomllib.loads((ROOT / "mise.toml").read_text())["tools"]["zig"]
        script = step_script("Install the pinned Zig")
        self.assertEqual(set(re.findall(r"\d+\.\d+\.\d+", script)), {pinned})
        # The build output it is kept in only goes where there is no target directory yet.
        order = list(steps())
        self.assertLess(order.index("Start from main's build output"), order.index("Install the pinned Zig"))
        self.assertLess(order.index("Install the pinned Zig"), order.index("Build and lint"))
        self.assertRegex(script, r'"[0-9a-f]{64}  \$archive" \| sha256sum --check --strict;')

    def test_zig_is_downloaded_only_without_the_one_the_output_kept(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            root = Path(scratch)
            (root / "bin").mkdir()
            for name, body in (("curl", 'for path; do :; done; echo "$SENT" > "$path"; echo >> "$RUNNER_TEMP/downloads"'),
                               ("tar", "exit 0")):
                (root / "bin" / name).write_text(f"#!/bin/sh\n{body}\n")
                (root / "bin" / name).chmod(0o755)
            good = hashlib.sha256(b"zig\n").hexdigest()
            script = re.sub(r"[0-9a-f]{64}", good, step_script("Install the pinned Zig"))

            def install(sent):
                (root / "downloads").unlink(missing_ok=True)
                result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c", script], cwd=root, capture_output=True, text=True,
                                        env={"PATH": f"{root}/bin:{os.environ['PATH']}", "RUNNER_TEMP": scratch, "SENT": sent,
                                             "GITHUB_PATH": str(root / "path")})
                return result.returncode == 0, (root / "downloads").exists()

            self.assertEqual(install("another"), (False, True), "one with another checksum was taken")
            self.assertEqual(install("zig"), (True, True), "the wrong one it kept was not replaced")
            self.assertEqual(install("another"), (True, False), "it was downloaded again")

    def test_a_download_the_server_refuses_for_a_moment_is_tried_again(self):
        downloads = [line for line in WORKFLOW.splitlines() if line.strip().startswith("curl ")]
        self.assertEqual(len(downloads), 3)
        for line in downloads:
            self.assertIn(" --retry 3 ", line)

    def test_a_missing_font_fails_the_ui_lane_by_name(self):
        check = "fc-cache -f\n" + step_script("Install the fonts the UI's tests lay text out in").split("fc-cache -f\n")[1]
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            (Path(scratch) / "fc-cache").write_text("#!/bin/sh\n")
            for sans, status in (("Noto Sans", 0), ("DejaVu Sans", 1)):
                (Path(scratch) / "fc-match").write_text(
                    '#!/bin/sh\ncase $3 in sans-serif) echo "%s" ;; monospace) echo "Noto Sans Mono" ;; *) echo "$3" ;; esac\n'
                    % sans)
                for name in ("fc-cache", "fc-match"):
                    (Path(scratch) / name).chmod(0o755)
                result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c", check], capture_output=True, text=True,
                                        env={"PATH": f"{scratch}:{os.environ['PATH']}"})
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual("need Noto Sans for sans-serif, and this machine has DejaVu Sans" in result.stdout, status == 1)

    def test_the_ui_lane_adds_swap_before_building_without_risking_the_job(self):
        names = list(steps())
        swap = "Add swap for the UI build"
        self.assertLess(names.index("Start from main's build output"), names.index(swap))
        self.assertLess(names.index(swap), names.index("Build and lint"))
        script = step_script(swap)

        def run_swap(df_rows, *, fail_cmd="", existing_swapfile=False, ro_mounts=(), fail_df_h=False, fail_swapon_show=False):
            with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
                root = Path(scratch)
                bin_dir = root / "bin"
                bin_dir.mkdir()
                mnt = root / "mnt"
                disk_root = root / "disk-root"
                loop_dir = root / "loop-ct"
                spaced = root / "my disk"
                ro_dir = root / "ro-mnt"
                for path in (mnt, disk_root, loop_dir, spaced, ro_dir):
                    path.mkdir()
                if existing_swapfile:
                    (mnt / "cagents-ci-swapfile").write_text("existing")
                fmt = dict(mnt=mnt, disk_root=disk_root, loop_dir=loop_dir, spaced=spaced, ro_dir=ro_dir)
                table = "\n".join(df_rows).format(**fmt)
                ro_paths = {str(fmt[name]) for name in ro_mounts}
                calls = root / "sudo-calls"
                (bin_dir / "df").write_text(
                    "#!/bin/sh\n"
                    'if [ "$1" = "-h" ]; then '
                    + ('echo "df: inaccessible mount" >&2; exit 1' if fail_df_h else 'echo "df -h ok"; exit 0')
                    + '; fi\n'
                    f"cat <<'EOF'\nFilesystem Type Avail Mounted on\n{table}\nEOF\n"
                )
                (bin_dir / "free").write_text("#!/bin/sh\necho 'free -h ok'\n")
                ro_case = "|".join(re.escape(p).replace(r"\/", "/") for p in ro_paths)
                (bin_dir / "sudo").write_text(
                    "#!/bin/sh\n"
                    f'printf "%s\\n" "$*" >> "{calls}"\n'
                    'cmd=$1; shift\n'
                    f'if [ "$cmd" = "swapon" ] && [ "${{1:-}}" = "--show" ]; then exit {1 if fail_swapon_show else 0}; fi\n'
                    f'if [ "$cmd" = "{fail_cmd}" ]; then exit 1; fi\n'
                    'case $cmd in\n'
                    '  test)\n'
                    + (f'    case "${{2:-}}" in {ro_case}) exit 1 ;; esac\n' if ro_paths else '')
                    + '    [ -d "${2:-}" ]\n'
                    '    ;;\n'
                    f'  fallocate) case "$3" in "{root}"/*) : > "$3" ;; esac ;;\n'
                    f'  dd) for a; do case $a in of="{root}"/*) : > "${{a#of=}}" ;; esac; done ;;\n'
                    f'  rm) for a; do case $a in "{root}"/*) rm -f "$a" ;; esac; done ;;\n'
                    '  chmod|mkswap|swapon) ;;\n'
                    'esac\n'
                )
                for name in ("df", "free", "sudo"):
                    (bin_dir / name).chmod(0o755)
                result = subprocess.run(
                    ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", script],
                    capture_output=True, text=True,
                    env={"PATH": f"{bin_dir}:{os.environ['PATH']}"},
                )
                recorded = calls.read_text().splitlines() if calls.exists() else []
                leftover = [str(p) for p in (mnt, disk_root, loop_dir, spaced, ro_dir) if (p / "cagents-ci-swapfile").exists()]
                return result.returncode, result.stdout, recorded, leftover

        # Picks /mnt (roomiest non-loop ext4), caps at 12288M, ignores RAM-backed loop ext4, tmpfs, and diagnostic errors.
        code, _, recorded, leftover = run_swap([
            "tmpfs tmpfs 99999 /dev/shm",
            "/dev/loop0 ext4 90000 {loop_dir}",
            "/dev/sda1 ext4 20000 {disk_root}",
            "/dev/sdb1 ext4 70000 {mnt}",
        ], fail_df_h=True, fail_swapon_show=True)
        self.assertEqual(code, 0)
        self.assertTrue(any(line.startswith("fallocate -l 12288M ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
        self.assertTrue(any(line.startswith("swapon ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
        self.assertEqual(len(leftover), 1)

        # Skips read-only mount even when it has the most space and falls through to the next writable disk.
        code, _, recorded, leftover = run_swap([
            "/dev/sdc1 ext4 90000 {ro_dir}",
            "/dev/sdb1 ext4 30000 {mnt}",
        ], ro_mounts=("ro_dir",))
        self.assertEqual(code, 0)
        self.assertTrue(any(line.startswith("swapon ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
        self.assertEqual(len(leftover), 1)

        # Handles mountpoints containing spaces and root `/` cleanly.
        code, _, recorded, leftover = run_swap(["/dev/sdc1 xfs 30000 {spaced}"])
        self.assertEqual(code, 0)
        self.assertTrue(any(line.startswith("swapon ") and line.endswith("/my disk/cagents-ci-swapfile") for line in recorded), recorded)
        self.assertEqual(len(leftover), 1)

        code, _, recorded, _ = run_swap(["/dev/sda1 ext4 30000 /"])
        self.assertEqual(code, 0)
        self.assertTrue(any(line == "swapon /cagents-ci-swapfile" for line in recorded), recorded)

        # Caps size to leave 4096M headroom when disk has less than 16384M free.
        code, _, recorded, _ = run_swap(["/dev/sdb1 ext4 10000 {mnt}"])
        self.assertEqual(code, 0)
        self.assertTrue(any(line.startswith("fallocate -l 5904M ") for line in recorded), recorded)

        # Falls back to dd if fallocate fails.
        code, _, recorded, leftover = run_swap(["/dev/sdb1 ext4 70000 {mnt}"], fail_cmd="fallocate")
        self.assertEqual(code, 0)
        self.assertTrue(any("dd if=/dev/zero" in line and "count=12288" in line for line in recorded), recorded)
        self.assertEqual(len(leftover), 1)

        # Cleans up swapfile via EXIT trap when mkswap or swapon activation fails (after fallocate actually created it).
        for fail_step in ("mkswap", "swapon"):
            with self.subTest(fail_step=fail_step):
                code, _, recorded, leftover = run_swap(["/dev/sdb1 ext4 70000 {mnt}"], fail_cmd=fail_step)
                self.assertNotEqual(code, 0)
                self.assertTrue(any(line.startswith("fallocate -l 12288M ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
                self.assertTrue(any(line.startswith(f"{fail_step} ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
                self.assertTrue(any(line.startswith("rm -f ") and line.endswith("/mnt/cagents-ci-swapfile") for line in recorded), recorded)
                self.assertEqual(leftover, [])

        # Turns zswap on last, once it knows how to compress; a kernel without it still gets the swap.
        for fail_step in ("", "tee", "sysctl"):
            with self.subTest(fail_step=fail_step):
                code, _, recorded, leftover = run_swap(["/dev/sdb1 ext4 70000 {mnt}"], fail_cmd=fail_step)
                self.assertEqual((code, len(leftover)), (0, 1))
                self.assertEqual([line.rsplit("/", 1)[1] for line in recorded if line.startswith("tee ")],
                                 ["compressor", "max_pool_percent", "enabled"])
                self.assertIn("sysctl vm.page-cluster=0 vm.swappiness=100", recorded)

        # Skips cleanly without failing when no local disk has enough room or swapfile already exists.
        code, out, recorded, _ = run_swap(["/dev/loop0 ext4 90000 {loop_dir}", "/dev/sda1 ext4 4096 {disk_root}"])
        self.assertEqual(code, 0)
        self.assertIn("no writable local disk with enough free space", out)
        self.assertFalse(any("fallocate" in line or "swapon /" in line for line in recorded), recorded)

        code, out, recorded, _ = run_swap(["/dev/sdb1 ext4 70000 {mnt}"], existing_swapfile=True)
        self.assertEqual(code, 0)
        self.assertIn("already exists", out)
        self.assertFalse(any("fallocate" in line or "mkswap" in line for line in recorded), recorded)

    def test_the_scripts_a_lane_does_not_use_are_gone_before_it_builds(self):
        names = list(steps())
        hide = "Take away the scripts the lane is not known to use"
        self.assertIn("rust-ci hide-scripts ${{ matrix.lane }}\n", steps()[hide])
        self.assertLess(names.index("Decide whether the lane has to run"), names.index(hide))
        self.assertLess(names.index(hide), names.index("Build and lint"))

    def test_a_failed_step_fails_its_lane(self):
        for step, command in (("Build and lint", "build"), ("Test", "test")):
            text = re.sub(r"^        timeout-minutes: \d+\n", "", steps()[step], flags=re.MULTILINE)
            text = re.sub(r"\n(?:      # .+\n)+$", "\n", text)
            self.assertEqual(text, ("        id: build\n" if command == "build" else "") +
                             "        if: steps.plan.outputs.needed == 'true'\n"
                             f"        run: python3 -I -B scripts/rust-ci {command} ${{{{ matrix.lane }}}}\n\n")
        # Without main's output the lane builds everything, and what is kept once
        # the lane is judged may be lost without failing it.
        lenient = [name for name, text in steps().items() if "continue-on-error: true" in text]
        self.assertEqual(lenient, ["Start from main's build output", "Add swap for the UI build",
                                   "Keep the verdict and logs", "Keep the retried tests", *KEEPING])
        self.assertEqual(WORKFLOW.count("continue-on-error"), len(lenient))
        self.assertNotIn("|| true", WORKFLOW)
        # GitHub's own shell stops a step at its first failed command.
        self.assertNotIn("shell:", WORKFLOW)

    def test_only_the_plan_can_excuse_a_lane_from_running(self):
        needed = "steps.plan.outputs.needed == 'true'"
        conditions = {name: re.findall(r"^        if: (.+)$", text, re.MULTILINE) for name, text in steps().items()}
        self.assertEqual(conditions.pop("Check out the tested revision"), [])
        self.assertEqual(conditions.pop("Decide whether the lane has to run"), [])
        self.assertIn("        id: plan\n", steps()["Decide whether the lane has to run"])
        for name in ("Record the verdict", "Keep the verdict and logs"):
            self.assertEqual(conditions.pop(name), [f"always() && {needed}"])
        self.assertIn("        id: verdict\n", steps()["Record the verdict"])
        self.assertEqual(conditions.pop("Keep the retried tests"),
                         ["always() && steps.verdict.outputs.retried == 'true' && github.event_name == 'push' && !cancelled()"])
        for name in ("Install the fonts the UI's tests lay text out in", "Add swap for the UI build"):
            self.assertEqual(conditions.pop(name), [f"{needed} && matrix.lane == 'ui'"])
        for name in ("Install the CEF runtime libraries and headless compositor", "Prepare the pinned CEF distribution"):
            self.assertEqual(conditions.pop(name), [f"{needed} && matrix.lane == 'cef'"])
        self.assertEqual(conditions.pop("Prepare the pinned sherpa-onnx libraries"),
                         [f"{needed} && matrix.lane == 'dictate'"])
        for name in ("Install the pinned Zig", "Download Ghostty's release"):
            self.assertEqual(conditions.pop(name), [f"{needed} && matrix.lane == 'host'"])
        self.assertEqual(conditions.pop("Verify the source remains unchanged"), [f"{needed} && !cancelled()"])
        self.assertIn("        id: source\n", steps()["Verify the source remains unchanged"])
        # Only main's own runs leave anything that another run builds on, and only
        # of the sources their commit has.
        self.assertEqual([conditions.pop(name) for name in KEEPING],
                         [["steps.build.outcome != 'skipped' && steps.source.outcome == 'success' && github.event_name == 'push' && !cancelled()"],
                          ["steps.keep.outcome == 'success' && !cancelled()"]])
        self.assertEqual({condition for found in conditions.values() for condition in found}, {needed})
        self.assertTrue(all(len(found) == 1 for found in conditions.values()), conditions)

    def test_the_plan_step_passes_on_the_answer_or_fails(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            fake, output = Path(scratch, "python3"), Path(scratch, "output")
            environment = {"PATH": f"{scratch}:{os.environ['PATH']}", "GITHUB_OUTPUT": str(output), "LANES": "cli; x",
                           "GITHUB_EVENT_NAME": "workflow_dispatch", "SHA": SHA}
            for answer, status in (("true", 0), ("false", 0), ("", 2), ("true", 2), ("", 0), ("yes", 0), ("false x", 0)):
                with self.subTest(answer=answer, status=status):
                    fake.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > {scratch}/called\necho {answer}\nexit {status}\n')
                    fake.chmod(0o755)
                    output.write_text("")
                    result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c",
                                             step_script("Decide whether the lane has to run")],
                                            env=environment, cwd=ROOT, capture_output=True, text=True)
                    accepted = status == 0 and answer in ("true", "false")
                    self.assertEqual(result.returncode == 0, accepted, result.stderr)
                    self.assertEqual(output.read_text(), f"needed={answer}\n" if accepted else "")
                    self.assertEqual(Path(scratch, "called").read_text().splitlines(),
                                     ["-I", "-B", "scripts/rust-ci", "plan", "cli", "--event", "workflow_dispatch",
                                      "--lanes", "cli; x", "--sha", SHA])

    def test_a_dispatch_is_planned_with_the_commit_and_lanes_its_caller_named(self):
        self.assertIn("          LANES: ${{ inputs.lanes }}\n          SHA: ${{ inputs.sha }}\n",
                      steps()["Decide whether the lane has to run"])

    def test_landings_made_while_main_is_tested_share_the_next_run(self):
        # Two groups, so that one run of main compiles while the other tests.
        group = " ".join(re.search(r"^  group: >-\n((?:    .*\n)+)", WORKFLOW, re.MULTILINE)[1].split())
        even = " || ".join(f"endsWith(github.run_number, '{digit}')" for digit in "02468")
        self.assertEqual(group, f"rust-${{{{ github.event_name == 'push' && (({even}) && 'main-even' || 'main-odd') || github.run_id }}}}")
        self.assertNotIn("cancel-in-progress", WORKFLOW)

    def test_a_branchs_job_waits_for_its_place_and_mains_only_for_a_runner(self):
        [group] = re.findall(r"^    concurrency:\n(?:      #.*\n)+((?:      \w.*\n)+)", WORKFLOW, re.MULTILINE)
        # Without `max`, a job that waits would be cancelled by the next one.
        self.assertEqual(group, "      group: rust-${{ fromJSON(inputs.places || '{}')[matrix.lane] || format('{0}-{1}', github.run_id, matrix.lane) }}\n"
                                "      queue: max\n")
        self.assertEqual(len(re.findall(r"^ *concurrency:", WORKFLOW, re.MULTILINE)), 2)
        self.assertGreaterEqual(len(ci.PLACES), len(ci.LANES))


class CompileWorkflow(unittest.TestCase):
    """What says whether main compiles, beside the workflow that tests it."""

    def test_it_runs_for_main_alone_in_a_queue_of_its_own(self):
        triggers = COMPILE_WORKFLOW[COMPILE_WORKFLOW.index("\non:"):COMPILE_WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["push"])
        self.assertIn("  push:\n    branches:\n      - main\n    paths-ignore:\n", triggers)
        self.assertEqual(re.findall(r"^ *concurrency:\n(?:.*#.*\n)*(.+)\n", COMPILE_WORKFLOW, re.MULTILINE), ["  group: rust-compile-main"])
        self.assertNotIn("cancel-in-progress", COMPILE_WORKFLOW)
        self.assertIn(f"        lane: [{', '.join(ci.LANES)}]\n", COMPILE_WORKFLOW)
        self.assertIn("    name: Compile ${{ matrix.lane }}\n", COMPILE_WORKFLOW)

    def test_nothing_in_it_can_be_stolen_or_replaced(self):
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", COMPILE_WORKFLOW),
                         ["  contents: read\n  # To start from what an earlier run of main left.\n  actions: read\n"])
        self.assertNotIn("secrets.", COMPILE_WORKFLOW)
        self.assertNotIn("actions/cache", COMPILE_WORKFLOW)
        self.assertIsNone(re.search(r"^\s*ref:", COMPILE_WORKFLOW, re.MULTILINE))
        self.assertEqual(COMPILE_WORKFLOW.count("uses: actions/checkout@"), COMPILE_WORKFLOW.count("persist-credentials: false"))
        for action in re.findall(r"uses: (\S+)", COMPILE_WORKFLOW):
            self.assertIn(action, re.findall(r"uses: (\S+)", WORKFLOW))
        for step in steps(COMPILE_WORKFLOW).values():
            for expression in re.findall(r"\$\{\{\s*(.+?)\s*\}\}", step.partition("        run: ")[2]):
                self.assertEqual(expression, "matrix.lane")

    def test_it_builds_with_what_the_tests_build_with(self):
        def script(workflow, name):
            return steps(workflow)[name].split("        run: ")[1].split("\n      #")[0].strip()

        for name in ("Install the pinned toolchain", "Download crates", "Download Ghostty's release", "Install the pinned Zig",
                     "Prepare the pinned sherpa-onnx libraries", "Prepare the pinned CEF distribution",
                     "Pack the build output for later runs"):
            self.assertEqual(script(COMPILE_WORKFLOW, name), script(WORKFLOW, name))
        self.assertEqual(script(COMPILE_WORKFLOW, "Verify the source remains unchanged"),
                         script(WORKFLOW, "Verify the source remains unchanged").replace("$TESTED", "$GITHUB_SHA"))

        def libraries(workflow, name):
            return set(re.findall(r"\S+-dev\b", steps(workflow)[name]))

        self.assertEqual(libraries(COMPILE_WORKFLOW, "Install native build dependencies"),
                         libraries(WORKFLOW, "Install native build and test dependencies"))
        environment = r"^env:\n(?:  .+\n)+"
        self.assertEqual(re.search(environment, COMPILE_WORKFLOW, re.MULTILINE)[0], re.search(environment, WORKFLOW, re.MULTILINE)[0])

    def test_either_step_fails_the_lane_and_both_run(self):
        found = steps(COMPILE_WORKFLOW)
        names = list(found)
        checks = {"Check and lint every target": "check", "Check the executable as it ships": "shipped"}
        # Before anything can fail, since the verdict is recorded there.
        self.assertEqual(names[1], "Choose where the logs go")
        for name, command in checks.items():
            self.assertIn(f"        run: python3 -I -B scripts/rust-ci {command} ${{{{ matrix.lane }}}}\n", found[name])
            self.assertLess(names.index("Install the pinned Zig"), names.index(name))
            self.assertLess(names.index(name), names.index("Record the verdict"))
        conditions = {name: re.findall(r"^        if: (.+)$", text, re.MULTILINE) for name, text in found.items()}
        self.assertEqual({name: condition for name, condition in conditions.items() if condition}, {
            "Download Ghostty's release": ["matrix.lane == 'host'"], "Install the pinned Zig": ["matrix.lane == 'host'"],
            "Prepare the pinned sherpa-onnx libraries": ["matrix.lane == 'dictate'"],
            "Prepare the pinned CEF distribution": ["matrix.lane == 'cef'"],
            "Check the executable as it ships": ["steps.check.outcome != 'skipped' && !cancelled()"],
            "Record the verdict": ["always()"], "Keep the verdict and logs": ["always()"],
            # Unquoted, a leading ! would be YAML's.
            "Verify the source remains unchanged": ["${{ !cancelled() }}"],
            KEEPING[0]: ["steps.check.outcome != 'skipped' && steps.source.outcome == 'success' && !cancelled()"],
            KEEPING[1]: ["steps.keep.outcome == 'success' && !cancelled()"]})
        self.assertEqual([name for name, text in found.items() if "continue-on-error: true" in text],
                         ["Start from main's build output", "Keep the verdict and logs", *KEEPING])
        self.assertNotIn("|| true", COMPILE_WORKFLOW)
        self.assertNotIn("shell:", COMPILE_WORKFLOW)
        [job] = re.findall(r"^    timeout-minutes: (\d+)$", COMPILE_WORKFLOW, re.MULTILINE)
        self.assertLessEqual(sum(map(int, re.findall(r"^        timeout-minutes: (\d+)$", COMPILE_WORKFLOW, re.MULTILINE))) + 5, int(job))

    def test_its_output_is_its_own(self):
        found = steps(COMPILE_WORKFLOW)
        self.assertIn("rust-ci warm --compile ${{ matrix.lane }}\n", found["Start from main's build output"])
        self.assertIn("rust-ci verdict --compile ${{ matrix.lane }}\n", found["Record the verdict"])
        for workflow, path in ((COMPILE_WORKFLOW, warm.COMPILE_WORKFLOW), (WORKFLOW, warm.WORKFLOW)):
            name = re.search(r"^          name: (rust-warm-.+)$", workflow, re.MULTILINE)[1]
            self.assertEqual(name.replace("${{ matrix.lane }}", "ui"), warm.artifact_name("ui", path))
            self.assertTrue((ROOT / path).is_file())

    def test_the_commands_ask_for_what_the_step_names(self):
        said = {"stopped": [], "skipped_tests": []}
        for options, workflow in (([], warm.WORKFLOW), (["--compile"], warm.COMPILE_WORKFLOW)):
            with self.subTest(options=options), tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                    mock.patch.dict(os.environ, RUST_CI_OUT=out, GITHUB_EVENT_NAME="push"), \
                    mock.patch.object(ci.warm_target, "start", return_value="") as start, \
                    mock.patch.object(ci, "verdict", return_value=said) as tested, \
                    mock.patch.object(ci, "compile_verdict", return_value=said) as compiled, \
                    mock.patch.object(ci, "summary", return_value=""), contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(ci.main(["warm", *options, "ui"]), 0)
                self.assertEqual(start.call_args.args[4].workflow, workflow)
                self.assertEqual(ci.main(["verdict", *options, "ui"]), 0)
                self.assertEqual((tested.called, compiled.called), (not options, bool(options)))

    def test_it_starts_only_from_its_own_workflows_output(self):
        ours = {"head_branch": "main", "head_repository_id": 1, "repository_id": 1}
        for workflow, other in ((warm.WORKFLOW, warm.COMPILE_WORKFLOW), (warm.COMPILE_WORKFLOW, warm.WORKFLOW)):
            github, asked = warm.GitHub("o/r", workflow), []

            def read(path):
                asked.append(path)
                if path.startswith("actions/artifacts"):
                    return {"artifacts": [{"id": run, "created_at": str(run), "expired": False, "workflow_run": {**ours, "id": run}}
                                          for run in (1, 2)]}
                return {"event": "push", "path": other if path.endswith("/2") else f"{workflow}@refs/heads/main"}

            with self.subTest(workflow=workflow), mock.patch.object(github, "read", read):
                self.assertEqual(github.newest("ui", "main")["id"], 1)
                self.assertTrue(asked[0].endswith(f"name={warm.artifact_name('ui', workflow)}"), asked)


class MacosWorkflow(unittest.TestCase):
    """What says before a landing whether a change compiles for a Mac."""

    def test_it_runs_for_main_and_on_request(self):
        triggers = MACOS_WORKFLOW[MACOS_WORKFLOW.index("\non:"):MACOS_WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["push", "workflow_dispatch"])
        self.assertEqual(re.search(r"^  push:\n(?:    .*\n)+", MACOS_WORKFLOW, re.MULTILINE)[0],
                         re.search(r"^  push:\n(?:    .*\n)+", WORKFLOW, re.MULTILINE)[0])
        self.assertIn("run-name: ${{ inputs.place && format('Rust for a Mac in {0}', inputs.place) || 'Rust for a Mac' }}\n", MACOS_WORKFLOW)
        # A branch's newer head replaces its older one, and a started run of main ends.
        self.assertIn("  group: rust-macos-${{ github.ref }}\n  cancel-in-progress: ${{ github.event_name != 'push' }}\n", MACOS_WORKFLOW)
        self.assertIn("      group: rust-macos-${{ inputs.place || github.run_id }}\n      queue: max\n", MACOS_WORKFLOW)
        # Together branches hold as many machines as before there was this one.
        self.assertEqual(len({*ci.PLACES, *ci.MACOS_PLACES}), 12)

    def test_a_branch_leaves_nothing_and_there_is_nothing_to_steal(self):
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", MACOS_WORKFLOW), re.findall(
            r"permissions:\n((?:  +.+\n)+)", COMPILE_WORKFLOW))
        self.assertNotIn("secrets.", MACOS_WORKFLOW)
        self.assertNotIn("actions/cache", MACOS_WORKFLOW)
        self.assertEqual(MACOS_WORKFLOW.count("uses: actions/checkout@"), MACOS_WORKFLOW.count("persist-credentials: false"))
        for action in re.findall(r"uses: (\S+)", MACOS_WORKFLOW):
            self.assertIn(action, re.findall(r"uses: (\S+)", WORKFLOW))
        found = steps(MACOS_WORKFLOW)
        self.assertNotIn("${{", "".join(step.partition("        run: ")[2] for step in found.values()))
        self.assertIn("github.event_name == 'push'", found[KEEPING[0]])
        self.assertIn("if: steps.keep.outcome == 'success' && !cancelled()\n", found[KEEPING[1]])
        self.assertIn(f"          name: {warm.artifact_name(ci.MACOS, warm.MACOS_WORKFLOW)}\n", found[KEEPING[1]])
        self.assertIn("scripts/rust-ci warm macos\n", found["Start from main's build output"])
        self.assertIn('scripts/rust-ci keep macos "$RUNNER_TEMP/warm"\n', found[KEEPING[0]])

    def test_it_builds_with_what_the_other_checks_build_with(self):
        def script(workflow, name):
            return steps(workflow)[name].split("        run: ")[1].split("\n      #")[0].strip()

        for name in ("Download crates", "Download Ghostty's release", "Install the pinned Zig", "Verify the source remains unchanged"):
            self.assertEqual(script(MACOS_WORKFLOW, name), script(COMPILE_WORKFLOW, name))
        self.assertEqual(script(MACOS_WORKFLOW, "Install the pinned toolchain").replace(" --target aarch64-apple-darwin", ""),
                         script(COMPILE_WORKFLOW, "Install the pinned toolchain"))
        environment = r"^env:\n(?:  .+\n)+"
        self.assertEqual(re.search(environment, MACOS_WORKFLOW, re.MULTILINE)[0], re.search(environment, WORKFLOW, re.MULTILINE)[0])
        self.assertEqual([name for name, text in steps(MACOS_WORKFLOW).items() if "continue-on-error: true" in text],
                         ["Start from main's build output", *KEEPING])

    def test_it_starts_from_mains_output_for_a_mac_and_no_other(self):
        for lane, options, workflow in ("macos", [], warm.MACOS_WORKFLOW), ("ui", ["--compile"], warm.COMPILE_WORKFLOW), ("ui", [], warm.WORKFLOW):
            with self.subTest(lane=lane, options=options), tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                    mock.patch.dict(os.environ, {"RUST_CI_OUT": out, "GITHUB_EVENT_NAME": "push"}), \
                    mock.patch.object(ci.warm_target, "start", return_value="") as start, contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(ci.main(["warm", *options, lane]), 0)
                self.assertEqual((start.call_args.args[3], start.call_args.args[4].workflow), (lane, workflow))
        self.assertEqual(warm.artifact_name("macos", warm.MACOS_WORKFLOW), "rust-warm-macos")


class WarmStart(unittest.TestCase):
    """What Cargo would compare: each source's time with that of the output built from it."""

    HOUR = 3600 * 10 ** 9

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.scratch = Path(temporary.name)
        (self.scratch / "rust-ci").mkdir()
        self.runs, self.now = [], 10 ** 18
        self.enterContext(mock.patch.object(warm.time, "time_ns", lambda: self.now))
        self.origin = self.scratch / "origin"
        self.write({"src/lib.rs": "a", "src/deep/b.rs": "b", "Cargo.toml": ""})

    def git(self, *arguments):
        subprocess.run(["git", "-C", str(self.origin), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True)

    def write(self, files):
        """Commits FILES, by path; None takes one away."""
        for path, text in files.items():
            (self.origin / path).parent.mkdir(parents=True, exist_ok=True)
            (self.origin / path).write_text(text) if text is not None else (self.origin / path).unlink()
        if not (self.origin / ".git").exists():
            self.git("init", "-q", "-b", "main")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")

    # What a run finds on GitHub: the outputs earlier ones kept.
    def newest(self, lane, branch):
        if not self.runs:
            raise warm.Cold("none")
        return self.runs[-1]

    def download(self, kept, path):
        with zipfile.ZipFile(path, "w") as packed:
            for file in kept.iterdir():
                packed.write(file, file.name)

    def run_lane(self, builds=(), renews=True):
        """One run at the origin's head, which builds the outputs it is told to; returns
        its checkout and what `start` said."""
        root = self.scratch / f"run-{self.now}"
        subprocess.run(["git", "clone", "-q", str(self.origin), str(root)], check=True)
        said = warm.start(root, root / "target", self.scratch / "rust-ci/warm.json", "ui", self, renews=renews)
        self.assertEqual((root / "target/tmp").is_dir(), said.startswith("starting from"), said)
        for name in builds:
            output = root / "target/debug" / name
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text("built")
            os.utime(output, ns=(self.now + 5, self.now + 5))
        # Cargo makes this once, and tests put files there.
        self.assertEqual(list(root.glob("target/tmp/*")), [])
        (root / "target/tmp").mkdir(parents=True, exist_ok=True)
        (root / "target/tmp/scratch").write_text("")
        self.runs.append(self.scratch / f"kept-{self.now}")
        warm.keep(root / "target", self.scratch / "rust-ci/warm.json", self.runs[-1], SHA)
        self.now += self.HOUR
        return root, said

    def stale(self, root, output, *sources):
        built = (root / "target/debug" / output).stat().st_mtime_ns
        return [source for source in sources if (root / source).stat().st_mtime_ns > built]

    def test_only_what_changed_is_newer_than_what_was_built(self):
        self.run_lane(["lib"])
        self.write({"src/deep/b.rs": "changed", "src/new.rs": ""})
        root, said = self.run_lane()
        self.assertIn(f"starting from main's output at {SHA}", said)
        self.assertEqual(self.stale(root, "lib", ".", "Cargo.toml", "src", "src/lib.rs", "src/deep", "src/deep/b.rs", "src/new.rs"),
                         [".", "src", "src/deep", "src/deep/b.rs", "src/new.rs"])

    def test_output_a_run_did_not_rebuild_stays_older_than_a_change_it_missed(self):
        self.run_lane(["lib"])
        self.write({"src/lib.rs": "changed"})
        self.run_lane()  # It failed before it built this again.
        root, _ = self.run_lane()
        self.assertEqual(self.stale(root, "lib", "src/lib.rs", "Cargo.toml"), ["src/lib.rs"])

    def test_content_that_comes_back_is_new(self):
        self.run_lane(["lib"])
        self.write({"src/lib.rs": "changed", "src/deep/b.rs": None})
        self.run_lane(["lib"])
        self.write({"src/lib.rs": "a", "src/deep/b.rs": "b"})
        root, _ = self.run_lane()
        self.assertEqual(self.stale(root, "lib", "src/lib.rs", "src/deep/b.rs"), ["src/lib.rs", "src/deep/b.rs"])

    def test_main_starts_over_once_a_day_and_a_request_does_not(self):
        self.run_lane(["lib"])
        self.now += warm.CLEAN_HOURS * self.HOUR
        root, said = self.run_lane(renews=False)
        self.assertTrue((root / "target/debug/lib").exists(), said)
        root, said = self.run_lane()
        self.assertIn("building from nothing: the output goes back", said)
        self.assertFalse((root / "target/debug").exists())
        # That run is the first of a new chain.
        self.assertIn("first built 1.0 hours ago", self.run_lane()[1])

    def test_a_broken_download_costs_only_the_warm_start(self):
        self.run_lane(["lib"])
        (self.runs[-1] / warm.ARCHIVE).write_bytes(b"cut short")
        root, said = self.run_lane()
        self.assertIn("building from nothing: ", said)
        self.assertFalse((root / "target/debug").exists())

    def test_clippy_settings_that_come_or_go_start_over(self):
        self.run_lane(["lib"])
        self.write({"crates/a/clippy.toml": ""})
        self.assertIn("building from nothing: Clippy's settings", self.run_lane()[1])
        self.assertIn("starting from", self.run_lane()[1])
        self.write({"crates/a/clippy.toml": None})
        self.assertIn("building from nothing: Clippy's settings", self.run_lane()[1])

    def test_a_start_stopped_halfway_leaves_nothing_to_build_on(self):
        self.run_lane(["lib"])
        with mock.patch.object(warm, "give", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.run_lane()
        self.assertFalse((self.scratch / f"run-{self.now}" / "target").exists())
        self.assertNotIn("warm-target", os.listdir(self.scratch / "rust-ci"))

    def test_only_a_run_of_main_here_that_nobody_asked_for_is_built_on(self):
        artifact = {"id": 1, "expired": False, "created_at": "2026-12-24T10:00:00Z",
                    "workflow_run": {"id": 7, "head_branch": "main", "repository_id": 1, "head_repository_id": 1}}
        run = {"event": "push", "path": warm.WORKFLOW}

        def newest(artifact, run):
            github = warm.GitHub("a/b")
            github.read = lambda path: run if path == "actions/runs/7" else {"artifacts": [artifact]}
            return github.newest("ui", "main")

        self.assertEqual(newest(artifact, run)["id"], 1)
        self.assertEqual(newest(artifact, run | {"event": "workflow_run"})["id"], 1)
        of = artifact["workflow_run"]
        for changed, by in ((artifact | {"expired": True}, run), (artifact | {"workflow_run": of | {"head_branch": "fix"}}, run),
                            (artifact | {"workflow_run": of | {"head_repository_id": 2}}, run),
                            (artifact, run | {"event": "workflow_dispatch"}), (artifact, run | {"event": "pull_request"}),
                            (artifact, run | {"path": ".github/workflows/mobile.yml"})):
            with self.subTest(changed=changed, by=by), self.assertRaises(warm.Cold):
                newest(changed, by)


class WarmDownload(unittest.TestCase):
    """Reading a kept output from GitHub's storage in parts."""

    CONTENT = bytes(range(256)) * 5000 + b"end"

    def setUp(self):
        test, self.asked, self.breaks, self.whole = self, [], set(), False
        self.trickles, self.garbles = False, False

        class Answers(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                asked = self.headers.get("Range")
                test.asked.append((self.path, asked, self.headers.get("Authorization")))
                if self.path != "/stored?signed":
                    self.send_response(302)
                    self.send_header("Location", f"http://127.0.0.1:{self.server.server_port}/stored?signed")
                    self.end_headers()
                    return
                if test.garbles:
                    self.wfile.write(b"no answer\r\n")
                    return
                start, end = map(int, asked.removeprefix("bytes=").split("-"))
                body = test.CONTENT[start:end + 1]
                self.send_response(200 if test.whole else 206)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if start in test.breaks:
                    test.breaks.remove(start)
                    body = body[:1000]
                while test.trickles and body:
                    try:
                        # The client hangs up, and a signal would end the tests.
                        self.connection.send(body[:1], socket.MSG_NOSIGNAL)
                    except OSError:
                        return
                    body = body[1:]
                    test.pause.wait(0.02)
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        self.pause = threading.Event()
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Answers)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(self.pause.set)
        threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()
        scratch = self.enterContext(tempfile.TemporaryDirectory(prefix="rust-ci-"))
        self.path = Path(scratch, "warm.zip")
        gh = Path(scratch, "gh")
        gh.write_text('#!/bin/sh\n[ "$*" = "auth token" ] && echo secret\n')
        gh.chmod(0o755)
        self.enterContext(mock.patch.dict(os.environ, PATH=f"{scratch}:{os.environ['PATH']}", no_proxy="*"))
        self.enterContext(mock.patch.object(warm.time, "sleep"))
        self.github = warm.GitHub("a/b")
        self.github.API = f"http://127.0.0.1:{server.server_port}"

    def download(self, content=CONTENT):
        self.github.download({"id": 5, "size_in_bytes": len(self.CONTENT),
                              "digest": f"sha256:{hashlib.sha256(content).hexdigest()}"}, self.path)

    def test_the_parts_make_the_whole_and_storage_never_sees_the_token(self):
        self.download()
        self.assertEqual(self.path.read_bytes(), self.CONTENT)
        self.assertEqual(self.asked[0], ("/repos/a/b/actions/artifacts/5/zip", None, "Bearer secret"))
        self.assertEqual({(path, token) for path, _, token in self.asked[1:]}, {("/stored?signed", None)})
        self.assertEqual(len(self.asked), 1 + warm.CONNECTIONS)

    def test_a_part_whose_connection_broke_goes_on_from_there(self):
        self.breaks = {0}
        self.download()
        self.assertEqual(self.path.read_bytes(), self.CONTENT)
        self.assertEqual(len([asked for _, asked, _ in self.asked if asked and asked.startswith("bytes=1000-")]), 1)

    def test_an_answer_that_is_not_the_part_or_not_what_github_lists_is_refused(self):
        with self.assertRaisesRegex(warm.Cold, "not what GitHub lists"):
            self.download(b"another")
        self.whole = True
        with self.assertRaisesRegex(warm.Cold, "storage answered 200"):
            self.download()

    def test_storage_that_only_trickles_ends_at_the_deadline(self):
        # No single read is silent for long.
        self.trickles = True
        began = time.monotonic()
        with mock.patch.object(warm, "DEADLINE", 0.3), self.assertRaisesRegex(warm.Cold, "took over 0.3 seconds"):
            self.download()
        self.assertLess(time.monotonic() - began, 10)
        self.assertEqual(len(self.asked), 1 + warm.CONNECTIONS)

    def test_a_part_that_never_comes_leaves_nothing_to_start_from(self):
        # An answer that isn't HTTP is no OSError, which would end `rust-ci plan` in a traceback.
        self.garbles = True
        with self.assertRaisesRegex(warm.Cold, "did not send a part of the output: BadStatusLine"):
            self.download()
        self.assertEqual(len(self.asked), 1 + warm.CONNECTIONS * warm.TRIES)


class BuildMemoryWatch(unittest.TestCase):
    """Low-memory and swap monitoring during `rust-ci build`."""

    @staticmethod
    def write_meminfo(path, avail_mib, swap_total_mib=12288, swap_used_mib=0, *, omit_available=False):
        swap_free_mib = max(0, swap_total_mib - swap_used_mib)
        lines = [
            f"MemTotal:       {16384 * 1024} kB",
            f"MemFree:        {avail_mib * 1024} kB",
        ]
        if not omit_available:
            lines.append(f"MemAvailable:   {avail_mib * 1024} kB")
        lines.extend([
            f"SwapTotal:      {swap_total_mib * 1024} kB",
            f"SwapFree:       {swap_free_mib * 1024} kB",
        ])
        path.write_text("\n".join(lines) + "\n")

    def test_reads_memavailable_or_falls_back_and_fails_open(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            meminfo = Path(scratch, "meminfo")
            self.assertIsNone(ci.read_meminfo(meminfo))
            self.write_meminfo(meminfo, 2048, swap_total_mib=12288, swap_used_mib=512)
            self.assertEqual(ci.read_meminfo(meminfo), (2048 * 1024, 512 * 1024, 0, 0))
            self.write_meminfo(meminfo, 600, swap_total_mib=4096, swap_used_mib=100, omit_available=True)
            self.assertEqual(ci.read_meminfo(meminfo), (600 * 1024, 100 * 1024, 0, 0))

    def test_logs_stepped_low_watermarks_under_1gb_and_final_summary(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            meminfo = Path(scratch, "meminfo")
            emitted = []
            watch = ci.MemoryWatch(meminfo, interval=60.0, write=lambda data: emitted.append(data.decode()))
            # Above 1 GiB: silent, tracks minimum.
            self.write_meminfo(meminfo, 4096, swap_used_mib=0)
            watch.sample()
            self.assertEqual(emitted, [])
            # First crossing below 1 GiB: prints immediately.
            self.write_meminfo(meminfo, 1000, swap_used_mib=128)
            watch.sample()
            # Small drop (< 64 MiB step): silent, still updates min_available and max_swap.
            self.write_meminfo(meminfo, 960, swap_used_mib=256)
            watch.sample()
            # Recovery above previous low does not re-print.
            self.write_meminfo(meminfo, 1500, swap_used_mib=200)
            watch.sample()
            # Drop >= 64 MiB below reported 1000 MiB: prints.
            self.write_meminfo(meminfo, 900, swap_used_mib=512)
            watch.sample()
            # Critical zone (< 256 MiB): prints, then steps every 16 MiB, and always logs crossing to 0 MiB.
            self.write_meminfo(meminfo, 240, swap_used_mib=2048)
            watch.sample()
            self.write_meminfo(meminfo, 230, swap_used_mib=2100)
            watch.sample()
            self.write_meminfo(meminfo, 10, swap_used_mib=2400)
            watch.sample()
            self.write_meminfo(meminfo, 0, swap_used_mib=2600)
            watch.sample()
            watch.emit_summary()
            watch.emit_summary()  # idempotent
            self.assertEqual(emitted, [
                "rust-ci: memory low: 1000 MiB available, 128 MiB swap used\n",
                "rust-ci: memory low: 900 MiB available, 512 MiB swap used\n",
                "rust-ci: memory low: 240 MiB available, 2048 MiB swap used\n",
                "rust-ci: memory low: 10 MiB available, 2400 MiB swap used\n",
                "rust-ci: memory low: 0 MiB available, 2600 MiB swap used\n",
                "rust-ci: memory: least available 0 MiB, most swap used 2600 MiB\n",
            ])

    def test_the_lines_on_swap_say_what_zswap_held_of_it(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            meminfo = Path(scratch, "meminfo")
            emitted = []
            watch = ci.MemoryWatch(meminfo, interval=60.0, write=lambda data: emitted.append(data.decode()))
            for available, swap, held, takes in ((3000, 3500, 3106, 842), (900, 2000, 1200, 300), (4000, 100, 0, 0)):
                self.write_meminfo(meminfo, available, swap_used_mib=swap)
                with meminfo.open("a") as more:
                    more.write(f"Zswap: {takes * 1024} kB\nZswapped: {held * 1024} kB\n")
                watch.sample()
            watch.emit_summary()
            self.assertEqual(emitted, [
                "rust-ci: memory low: 900 MiB available, 2000 MiB swap used, 1200 MiB held by zswap in 300 MiB\n",
                "rust-ci: memory: least available 900 MiB, most swap used 3500 MiB, at most 3106 MiB held by zswap in 842 MiB\n",
            ])

    def test_build_command_emits_memory_summary_at_end(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            out = Path(scratch, "out")
            meminfo = Path(scratch, "meminfo")
            self.write_meminfo(meminfo, 3200, swap_used_mib=64)
            # Live run(): memory lines go to stdout, never build.log, and verdict stays clean.
            emitted = []
            with mock.patch.dict(os.environ, {"RUST_CI_OUT": str(out)}), \
                    mock.patch.object(ci, "MEMINFO", meminfo), \
                    mock.patch.object(ci, "MEMORY_POLL_SECONDS", 0.05), \
                    mock.patch.object(ci, "BUILD_SCOPES", {}), \
                    mock.patch.object(ci, "lane_environment", lambda lane: dict(os.environ)), \
                    mock.patch.object(ci, "lane_command", lambda root, lane, *opts, **kw: [
                        sys.executable, "-c",
                        f"from pathlib import Path; Path({str(meminfo)!r}).write_text("
                        "'MemTotal: 16777216 kB\\nMemAvailable: 524288 kB\\nSwapTotal: 12582912 kB\\nSwapFree: 11534336 kB\\n'); "
                        "print('   Compiling cagents-ui'); import time; time.sleep(0.15)"
                    ]), \
                    mock.patch.object(ci, "_write_stdout", lambda data: emitted.append(data.decode())):
                self.assertEqual(ci.main(["build", "ui"]), 0)
            stdout_text = "".join(emitted)
            self.assertIn("   Compiling cagents-ui\n", stdout_text)
            self.assertIn("rust-ci: memory low: 512 MiB available, 1024 MiB swap used\n", stdout_text)
            self.assertIn("rust-ci: memory: least available 512 MiB, most swap used 1024 MiB\n", stdout_text)
            self.assertEqual((out / "build.log").read_text(), "   Compiling cagents-ui\n")
            self.assertEqual(ci.ended(out, "build"), 0)

            # Non-zero build exit and two-command host build each emit one summary line.
            for lane, status in (("ui", 101), ("host", 0)):
                with self.subTest(lane=lane, status=status):
                    emitted.clear()
                    self.write_meminfo(meminfo, 2048, swap_used_mib=128)
                    with mock.patch.dict(os.environ, {"RUST_CI_OUT": str(out)}), \
                            mock.patch.object(ci, "MEMINFO", meminfo), \
                            mock.patch.object(ci, "lane_environment", lambda l: {}), \
                            mock.patch.object(ci, "_write_stdout", lambda data: emitted.append(data.decode())), \
                            mock.patch.object(ci, "run", lambda command, log, env, answer=None: status):
                        self.assertEqual(ci.main(["build", lane]), status)
                    self.assertEqual(emitted, ["rust-ci: memory: least available 2048 MiB, most swap used 128 MiB\n"])

    def test_build_logs_memory_summary_and_exits_with_sigterm_without_build_exit(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            out = Path(scratch, "out")
            meminfo = Path(scratch, "meminfo")
            ready = Path(scratch, "ready")
            self.write_meminfo(meminfo, 768, swap_used_mib=512)
            child_code = (
                f"from pathlib import Path; import time; "
                f"print('   Compiling cagents-ui', flush=True); "
                f"Path({str(ready)!r}).write_text('ok'); "
                f"time.sleep(30)"
            )
            harness = (
                "import os, sys\n"
                "from pathlib import Path\n"
                f"sys.path.insert(0, {str(ROOT / 'scripts')!r})\n"
                "import script_loader\n"
                f"ci = script_loader.load_repo_script(Path({str(ROOT)!r}), 'scripts/rust-ci', name='rust_ci', register=False)\n"
                f"ci.MEMINFO = Path({str(meminfo)!r})\n"
                "ci.lane_environment = lambda lane: dict(os.environ)\n"
                "ci.BUILD_SCOPES = {}\n"
                f"ci.lane_command = lambda root, lane, *opts, **kw: [sys.executable, '-c', {child_code!r}]\n"
                "sys.exit(ci.main(['build', 'ui']))\n"
            )
            env = {**os.environ, "RUST_CI_OUT": str(out)}
            with subprocess.Popen([sys.executable, "-c", harness], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
                try:
                    deadline = ci.time.time() + 10
                    while not ready.exists() and ci.time.time() < deadline:
                        if proc.poll() is not None:
                            break
                        ci.time.sleep(0.05)
                    self.assertTrue(ready.exists(), f"child build process did not start (rc={proc.poll()})")
                    while not (out / "build.log").exists() or not (out / "build.log").read_text():
                        if ci.time.time() >= deadline:
                            break
                        ci.time.sleep(0.02)
                    proc.terminate()
                    stdout, stderr = proc.communicate(timeout=10)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
            self.assertEqual(proc.returncode, -ci.signal.SIGTERM, stderr)
            self.assertIn("rust-ci: memory: least available 768 MiB, most swap used 512 MiB\n", stdout)
            self.assertFalse((out / "build.exit").exists())
            found = ci.verdict(SHA, "ui", out)
            self.assertEqual((found["result"], found["step"]), ("none", "build"))


if __name__ == "__main__":
    unittest.main()
