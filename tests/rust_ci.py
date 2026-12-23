#!/usr/bin/python3
"""Contracts for scripts/rust-ci and the workflow that runs it; nothing here compiles Rust."""
import contextlib
from datetime import datetime, timezone
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock
from urllib.parse import parse_qsl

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
        return [lane for lane in ci.LANES if ci.needed(self.repo, lane, event, lanes, sha, environment)]

    def lanes(self, *changed):
        """The lanes a pull request changing CHANGED needs, judged from its merge result."""
        self.git("checkout", "-q", "-B", "change", "main")
        for path in changed:
            (self.repo / path).write_text("changed = 1\n" if path.endswith(".lock") else "// changed\n")
        self.commit("change")
        self.git("checkout", "-q", "-B", "merge", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "change")
        return self.needed("pull_request")

    def test_a_pull_request_gets_the_lanes_its_change_reaches(self):
        self.assertEqual(self.lanes("crates/cagents-cli/src/lib.rs"), ["cli"])
        self.assertEqual(self.lanes("crates/ceditor/src/lib.rs"), ["editor"])
        self.assertEqual(self.lanes("src/lib.rs"), ["cli", "editor"])
        self.assertEqual(self.lanes("Cargo.lock"), ["cli", "editor"])

    def test_a_change_no_covered_lane_builds_plans_nothing(self):
        self.assertEqual(self.lanes("docs/guide.md"), [])
        # The UI's own lane runs only when asked for.
        self.assertEqual(self.lanes("crates/cagents-ui/src/lib.rs"), [])

    def test_a_change_to_how_the_lanes_run_runs_them_all(self):
        for path in (".github/workflows/rust.yml", "scripts/rust-ci", "scripts/script_reads.py", "scripts/cargo-lane"):
            with self.subTest(path=path):
                self.assertEqual(self.lanes(path), list(ci.PULL_REQUEST_LANES))

    def test_a_script_runs_only_the_lanes_of_the_rust_that_uses_it(self):
        self.assertEqual(self.lanes("scripts/release"), [])
        self.assertEqual(self.lanes("scripts/install-ceditor"), ["cli"])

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
        for refused in ({"lanes": "dictate"}, {"lanes": "cli,cef"}, {"lanes": ""}, {"sha": "b" * 40}, {"sha": ""},
                        {"sha": SHA[:12]}, {"ref": "refs/tags/merge-train/1"}):
            with self.subTest(**refused), self.assertRaises(ci.Refused):
                self.dispatch(**refused)

    def test_the_plan_prints_only_its_answer(self):
        for wanted, printed in ((True, "true\n"), (False, "false\n")):
            with self.subTest(wanted=wanted), mock.patch.object(ci, "needed", return_value=wanted) as asked, \
                    contextlib.redirect_stdout(io.StringIO()) as shown:
                self.assertEqual(ci.main(["plan", "cli", "--event", "e", "--lanes", "l", "--sha", SHA]), 0)
                self.assertEqual(shown.getvalue(), printed)
                asked.assert_called_once_with(ci.ROOT, "cli", "e", "l", SHA, os.environ)
        with mock.patch.object(ci, "needed", side_effect=ci.Refused("no")), \
                contextlib.redirect_stdout(io.StringIO()) as shown, contextlib.redirect_stderr(io.StringIO()):
            self.assertNotEqual(ci.main(["plan", "cli", "--event", "e"]), 0)
            self.assertEqual(shown.getvalue(), "")

    def test_any_other_event_is_refused(self):
        for event in ("pull_request_target"):
            with self.subTest(event=event), self.assertRaises(ci.Refused):
                self.needed(event)


class Requests(unittest.TestCase):
    """`request`, against a GitHub that has RUNS of any workflow and one open pull request."""
    OLD = "b" * 40

    def test_a_push_compiles_what_the_requested_lanes_take_from_outside(self):
        self.assertEqual({lane for lane in ci.LANES if ci.needed(ROOT, lane, "push", "", "", {})}, set(ci.REQUESTED_LANES))

    def setUp(self):
        self.runs, self.draft, self.repository = [], True, "CarsonBurke/cagents"
        self.sent, self.asked, self.now, self.arrive = [], [], 1_800_000_000, None
        self.head, self.refuse = SHA, lambda path: None

    def run(self, result=None):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as self.cache, \
                mock.patch.object(ci.subprocess, "run", self.gh), mock.patch.object(ci.time, "sleep", self.sleep), \
                mock.patch.object(ci.time, "time", lambda: self.now), \
                mock.patch.dict(os.environ, {"XDG_CACHE_HOME": self.cache}):
            return super().run(result)

    def sleep(self, seconds):
        self.now += seconds
        if self.arrive:
            self.arrive()

    def add(self, lanes, status="queued", conclusion=None, sha=SHA, branch="fix/it", event="workflow_dispatch",
            age=600, did=(ci.PLAN_STEP, "Build and lint", "Test")):
        """A run with a job for each of LANES, the first in STATUS and any others queued, AGE seconds old."""
        created = datetime.fromtimestamp(self.now - age, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        run = {"id": len(self.runs) + 1, "event": event, "status": status, "head_sha": sha, "head_branch": branch,
               "created_at": created, "html_url": f"https://runs/{len(self.runs) + 1}"}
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
        if refusal := self.refuse(path):
            return subprocess.CompletedProcess(command, 1, f"HTTP/2.0 403 Forbidden\r\n{refusal}\r\n\r\n{{}}", "gh: refused")
        if command[1] == "workflow" or "POST" in command:
            self.sent.append(command[1:])
            return subprocess.CompletedProcess(command, 0, "https://new\nhint: advice\n", "")
        if path == "pulls/7":
            answer = {"head": {"ref": "fix/it", "repo": {"full_name": self.repository}}}
        elif path == "pulls":
            answer = [{"number": 7, "draft": self.draft, "head": {"sha": SHA}}]
        elif path.startswith("git/ref/heads/"):
            answer = {"object": {"sha": self.head}}
        elif path.endswith("/jobs"):
            answer = {"jobs": next(run["jobs"] for run in self.runs if str(run["id"]) == path.split("/")[-2])}
        else:
            self.assertIn(path, ("actions/runs", "actions/workflows/rust.yml/runs"))
            asked.pop("per_page")
            asked["head_branch"] = asked.pop("branch", None)
            answer = {"workflow_runs": [run for run in self.runs if all(
                run[name] == value for name, value in asked.items() if value)]}
        self.assertIn("--include", command)
        return subprocess.CompletedProcess(command, 0, f"HTTP/2.0 200 OK\r\nEtag: x\r\n\r\n{json.dumps(answer)}", "")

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
                                      "-f", "lanes=ui,host", "-f", f"sha={SHA}"]])
        self.assertEqual(self.request("merge-train/9", "--lanes", "cli,editor,ui")[0], "cli,editor,ui")
        self.assertIn("merge-train/9", self.sent[0])

    def test_a_request_asks_github_about_the_branch_it_names_and_no_other(self):
        asked = []
        with mock.patch.object(ci.subprocess, "run", side_effect=lambda command, **_: (
                asked.append(command[-1]), subprocess.CompletedProcess(command, 1, "", "Not Found"))[1]):
            with self.assertRaises(ci.Refused):
                ci.request(ROOT, "fix/it#7?", "ui")
        self.assertEqual(asked, ["repos/CarsonBurke/cagents/git/ref/heads/fix/it%237%3F"])

    def test_a_request_that_cannot_run_dispatches_nothing(self):
        for repository, arguments in (("someone/cagents", ["7"]), (self.repository, ["7", "--lanes", "cef"]),
                                      (self.repository, ["7", "--lanes", ""])):
            with self.subTest(repository=repository, arguments=arguments):
                self.repository = repository
                self.request(*arguments)
                self.assertEqual((self.sent, self.status), ([], 2))

    def test_a_lane_that_ran_at_the_head_or_is_going_to_is_not_started_again(self):
        self.add(["cli"], "in_progress", event="pull_request")
        self.add(["host"], "completed", "failure")
        self.add(["ui"], "completed", "success", sha=self.OLD)
        started, shown = self.request("7", "--lanes", "cli,ui,host")
        self.assertEqual(started, "ui")
        self.assertIn(f"cli at {SHA} (fix/it): https://runs/1 is already running or queued, for its pull request\n", shown)
        self.assertIn("https://runs/2 already ended in failure; to repeat it, gh run rerun 2 --failed", shown)
        self.add(["ui"], "completed", "success")
        self.assertEqual(self.request("7")[0], None)
        self.assertEqual((self.sent, self.status), ([], 0))

    def test_a_lane_that_was_cancelled_or_found_nothing_to_do_is_started(self):
        self.add(["cli"], "completed", "success", event="pull_request", did=(ci.PLAN_STEP,))
        self.add(["ui"], "completed", "cancelled")
        # Refused, as when the head moved before it started.
        self.add(["host"], "completed", "failure", did=("Check out",))
        self.assertEqual(self.request("7", "--lanes", "cli,ui,host")[0], "cli,ui,host")

    def test_a_request_waits_while_a_merge_trains_lane_waits_for_a_runner(self):
        # One lane of the pass has a runner and the other has none.
        train = self.add(["host", "ui"], "in_progress", branch="merge-train/9", sha=self.OLD)
        started = self.now

        def arrive():
            self.assertEqual(self.sent, [])
            if self.now - started >= 600:
                train["jobs"][1]["status"] = "in_progress"
        self.arrive = arrive
        lanes, shown = self.request("7")
        self.assertEqual((lanes, self.now - started), ("ui,host", 600))
        self.assertEqual(shown.count("merge-train/9's ui lane is waiting for a runner"), 1)

    def test_a_request_waits_for_the_checks_of_a_pull_request_only_when_it_is_ready(self):
        self.add(["x"], event="pull_request")
        self.assertNotIn("holding", self.request("fix/other", "--lanes", "ui")[1])
        self.draft = False
        self.now += ci.HOLD_INTERVAL
        started = self.now
        lanes, shown = self.request("fix/other", "--lanes", "ui")
        self.assertIn("a check of #7, which is ready to land, is waiting for a runner", shown)
        # It is not held for ever.
        self.assertEqual((lanes, self.now - started), ("ui", ci.HOLD))

    def test_neither_a_merge_train_nor_a_job_just_created_holds_or_is_held(self):
        self.add(["ui"], branch="merge-train/9", sha=self.OLD)
        started = self.now
        self.assertEqual(self.request("merge-train/10")[0], "ui,host")
        self.runs.clear()
        self.add(["ui"], branch="merge-train/9", sha=self.OLD, age=5)
        self.assertEqual(self.request("7")[0], "ui,host")
        self.assertEqual(self.now, started)

    def test_a_request_replaces_only_its_own_branchs_older_ones_that_have_not_started(self):
        self.add(["ui"], sha=self.OLD)                           # replaced
        self.add(["ui"], sha=self.OLD, branch="fix/other")       # another branch's
        self.add(["ui", "cli"], sha=self.OLD)                    # asks for more than this one
        self.add(["ui", "host"], "in_progress", sha=self.OLD)    # started
        self.add(["ui"], sha=self.OLD, event="pull_request")     # not a request
        started, shown = self.request("7")
        self.assertEqual((started, self.cancelled()), ("ui,host", [1]))
        self.assertIn(f"cancelled https://runs/1, this branch's request at {self.OLD[:12]}", shown)

    def test_a_request_that_could_not_replace_an_older_one_still_counts(self):
        self.add(["ui"], sha=self.OLD)
        self.refuse = lambda path: "X: y" if path.endswith("/cancel") else None
        started, shown = self.request("7")
        self.assertEqual((started, self.status), ("ui,host", 0))
        self.assertIn("could not cancel https://runs/1", shown)

    def test_a_branch_that_moves_during_a_hold_has_its_new_head_tested(self):
        train = self.add(["ui"], branch="merge-train/9", sha=self.OLD)
        self.add(["ui"])  # at the head this request started from
        new = "c" * 40

        def arrive():
            train["jobs"][0]["status"], self.head = "in_progress", new
            # Another request for the new head came first.
            self.add(["ui"], sha=new)
        self.arrive = arrive
        started, shown = self.request("7")
        # The one for the old head is replaced, and not the newer one.
        self.assertEqual((started, self.cancelled()), ("host", [2]))
        self.assertIn(f"sha={new}", self.sent[0])
        self.assertIn(f"ui at {new} (fix/it): https://runs/3 is already running or queued", shown)

    def test_a_branchs_own_checks_do_not_hold_its_request(self):
        self.draft = False
        self.add(["x"], event="pull_request")
        started = self.now
        self.assertEqual((self.request("7")[0], self.now), ("ui,host", started))

    def test_requests_held_together_share_one_look_at_what_waits(self):
        self.add(["ui"], branch="merge-train/9", sha=self.OLD)
        ask = ci.Requests(ROOT)
        first = ask.shared_waits(self.now + ci.HOLD)
        self.assertEqual(first, ([("merge-train/9's ui lane", "merge-train/9")], self.now + ci.HOLD_INTERVAL))
        self.asked.clear()
        self.assertEqual(ci.Requests(ROOT).shared_waits(self.now + ci.HOLD), first)
        self.assertEqual(self.asked, [])
        self.now += ci.HOLD_INTERVAL
        ask.shared_waits(self.now + ci.HOLD)
        self.assertTrue(self.asked)
        # A clock set back does not leave the look standing.
        self.asked.clear()
        self.now -= 10 * ci.HOLD_INTERVAL
        ask.shared_waits(self.now + ci.HOLD)
        self.assertTrue(self.asked)

    def test_a_look_that_cannot_be_shared_is_made_or_given_up_at_the_limit(self):
        self.add(["ui"], branch="merge-train/9", sha=self.OLD)
        ask, folder, deadline = ci.Requests(ROOT), Path(self.cache, "cagents-rust-ci"), self.now + 5
        seen = ([("merge-train/9's ui lane", "merge-train/9")], self.now + ci.HOLD_INTERVAL)
        folder.write_text("")  # No folder can be made here.
        self.assertEqual(ask.shared_waits(deadline), seen)
        folder.unlink()
        folder.mkdir()
        for content in ("", "[]", '{"waiting": 5, "again": 9e9}', '{"waiting": null, "again": "x"}', '{"waiting": [["x"]]'):
            with self.subTest(content=content):
                (folder / "landing-waits.json").write_text(content)
                self.assertEqual(ask.shared_waits(deadline), seen)
        # Another request holds the lock and never lets go.
        with open(folder / "landing-waits.json") as held:
            ci.fcntl.flock(held, ci.fcntl.LOCK_EX)
            self.assertEqual((ask.shared_waits(deadline), self.now), ((None, deadline), deadline))

    def test_a_held_request_asks_again_only_when_github_allows_and_starts_at_its_limit(self):
        begun = self.now
        for refusal, looks in ((f"Retry-After: {ci.HOLD_INTERVAL * 5}", 3), ("Retry-After: 7200", 1), ("X: y", 15),
                               (f"X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {begun + 10 ** 6}", 1)):
            with self.subTest(refusal=refusal):
                self.now, held = begun, []
                Path(self.cache, "cagents-rust-ci/landing-waits.json").unlink(missing_ok=True)
                # Everything but the first look at the branch's runs, and the start, is refused.
                self.refuse = lambda path: refusal if path == "actions/workflows/rust.yml/runs" and len(
                    held.append(self.now) or held) > 1 else None
                started, shown = self.request("7")
                self.assertEqual((started, self.now - begun, self.status), ("ui,host", ci.HOLD, 0))
                self.assertIn("GitHub did not say", shown)
                self.assertIn("starting without another look at GitHub: gh: refused", shown)
                # The first look, those of the hold, and one before the start.
                self.assertEqual(len(held), looks + 2)

    def test_the_steps_a_request_judges_a_job_by_are_the_workflows(self):
        for step in (ci.PLAN_STEP, *ci.landing().RUST_STEPS):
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

    def test_the_build_leaves_warnings_to_the_test_step_which_fails_on_them(self):
        commands = []
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                mock.patch.object(ci, "run", lambda command, log, environment: commands.append((log.name, command)) or 7), \
                mock.patch.object(ci, "side_by_side", lambda *asked: ci.run(*asked)):
            self.assertEqual([ci.main([step, "cli"]) for step in ("build", "test")], [7, 7])
        (build_log, build), (test_log, test) = commands
        self.assertEqual((build_log, test_log), ("build.log", "test.log"))
        self.assertEqual(test[-2:], ["--", "--show-output"])
        test = test[:-2]
        self.assertEqual(test, ci.lane_command(ROOT, "cli"))
        self.assertEqual([word for word in build if word not in ("--allow-warnings", "--no-run")], test)
        self.assertLess(build.index("--allow-warnings"), build.index("test"))
        self.assertEqual(build[-1], "--no-run")

    def test_a_copy_that_may_be_at_fault_is_built_without(self):
        elsewhere = "error: could not compile `serde`\n"
        # What rustc says of a crate cut off at its start, at its end, and of a missing one.
        unreadable = "error[E0786]: found invalid metadata files for crate `serde`\n --> src/lib.rs:1:1\n"
        cut = "error: linking with `cc` failed: exit status: 1\n  |\n  = note: truncated or malformed archive\n"
        missing = "error: extern location for serde does not exist: libserde.rlib\n --> src/lib.rs:1:1\n"
        wrong = "error[E0308]: mismatched types\n --> src/lib.rs:7:9\n"
        for copy, first, again in (("a-copy", elsewhere, True), ("a-copy", unreadable, True), ("a-copy", cut, True),
                                   ("a-copy", missing, True), ("a-copy", wrong, False), ("", elsewhere, False)):
            with self.subTest(copy=copy, first=first), tempfile.TemporaryDirectory(prefix="rust-ci-") as home, \
                    contextlib.redirect_stdout(io.StringIO()):
                root, out, built = Path(home), Path(home, "out"), []
                for folder in ("out", "target"):
                    (root / folder).mkdir()

                def run(command, log, environment, answer=None):
                    built.append((root / "target").exists())
                    status = 0 if len(built) > 1 else 101
                    log.write_text(first if status else "built\n")
                    log.with_suffix(".exit").write_text(f"{status}\n")
                    return status

                with mock.patch.dict(os.environ, {ci.COPY: copy}), mock.patch.object(ci, "ROOT", root), \
                        mock.patch.object(ci, "run", run), mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                        mock.patch.object(ci, "lane_command", lambda *asked: ["cargo"]), \
                        mock.patch.object(ci, "git", lambda *asked: "src/lib.rs\n"):
                    self.assertEqual(ci.build("ui", out), 0 if again else 101)
                self.assertEqual(built, [True, False] if again else [True])
                self.assertEqual((out / "build.log").read_text(), "built\n" if again else first)
                self.assertEqual((out / "build-from-copy.log").exists(), again)

    def test_only_the_newest_copy_stays_and_only_where_there_is_room(self):
        now, day = ci.timestamp("2026-01-08T12:00:00Z"), "2026-01-{:02}T0{}:00:00Z"

        def cache(number, key, gigabytes, created, read):
            return {"id": number, "key": key, "size_in_bytes": gigabytes * 1000 ** 3, "created_at": day.format(created, number % 10),
                    "last_accessed_at": day.format(read, 0)}
        ours = [cache(1, ci.COPIES + "ui-aa-bb", 1, 7, 8), cache(2, ci.COPIES + "ui-aa-cc", 1, 8, 8),
                cache(3, ci.COPIES + "host-aa-bb", 1, 7, 8)]
        # An older build's, which its newer one replaced, and one nothing read for days.
        others = [cache(4, f"release-core-{'a' * 64}-1", 4, 7, 8), cache(5, f"release-core-{'b' * 64}-2", 4, 8, 8),
                  cache(6, f"release-macos-{'a' * 64}", 6, 1, 2)]
        for more, dropped in (([], [1]), ([cache(7, "gradle-v2-" + "c" * 32, 4, 8, 8)], [1]),
                              ([cache(7, "gradle-v2-" + "c" * 32, 5, 8, 8)], [1, 2, 3])):
            with self.subTest(more=more):
                self.assertEqual([entry["id"] for entry in ci.unwanted_copies(others + more + ours, now)], dropped)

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
                    mock.patch.object(ci, "side_by_side", run), \
                    mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                    contextlib.redirect_stderr(io.StringIO()) as error:
                self.assertEqual([ci.main([step, "host"]) for step in ("build", "test")], [0, 0])
                tests = ci.lane_command(ROOT, "host")
                self.assertEqual(runs[1], ([sys.executable, "-B", str(ROOT / "scripts/cargo-host-test-helper.py"),
                                            *tests[tests.index("cargo"):]], "build.log", None))
                self.assertEqual(runs[2], ([*tests, "--", "--show-output"], "test.log", sys.executable))
                # Without it those tests would start whatever daemon they find.
                (out / "host-helper").write_text("")
                self.assertEqual((ci.main(["test", "host"]), len(runs)), (2, 3))
                self.assertIn("no daemon for the tests to start", error.getvalue())

    def test_test_programs_run_side_by_side_and_report_as_cargo_would_have(self):
        # A Cargo that runs three programs through its runner, each from its own folder.
        cargo = """
import os, shlex, subprocess, sys
for name in ("waits", "fails", "crashes"):
    print("Running", name, flush=True)
    status = subprocess.run([*shlex.split(os.environ[RUNNER]), HERE + "/" + name, "--show-output"],
                            cwd=HERE + "/in", env={**os.environ, "CARGO_PKG_NAME": name, "CARGO_BIN_EXE_my-tool": "x"}).returncode
    print("ended", status, flush=True)
"""
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, mock.patch.object(ci, "USER_SCOPE", ()), \
                contextlib.redirect_stdout(mock.Mock(buffer=io.BytesIO())):
            Path(home, "in").mkdir()
            Path(home, "cargo").write_text(f"#!{sys.executable}\nRUNNER, HERE = {ci.RUNNER!r}, {home!r}{cargo}")
            # `waits` ends only once the others have started.
            for name, does in (("waits", 'until [ -e fails ] && [ -e crashes ]; do sleep 0.1; done'),
                               ("fails", ": > fails; exit 101"), ("crashes", ": > crashes; kill -ABRT $$")):
                Path(home, name).write_text(f'#!/bin/sh\n{does}\n'.replace("; exit", '; echo "$CARGO_PKG_NAME $1 ${%s-none}"; env | grep ^CARGO_BIN; exit'
                                                                             % ci.RUNNER))
            for name in ("cargo", "waits", "fails", "crashes"):
                Path(home, name).chmod(0o755)
            log = Path(home, "test.log")
            started, run = [], ci.subprocess.run
            with mock.patch.object(ci.subprocess, "run", lambda *asked, **how: (
                    started.append(log.with_suffix(".exit").exists()), run(*asked, **how))[1]):
                status = ci.side_by_side([f"{home}/cargo", "test"], log, dict(os.environ))
            # A job stopped while they run must not leave an exit status, which would be a verdict. One
            # stopped while the two that failed run again must, since that they failed is known.
            self.assertEqual(started, [False] * 3 + [True] * 2)
            self.assertEqual((status, log.read_text()), (0, "Running waits\nended 0\nRunning fails\nfails --show-output none\nCARGO_BIN_EXE_my-tool=x\n"
                                                            "ended 101\nRunning crashes\nended -6\n"))
            # Each as before, in its own folder and environment.
            self.assertCountEqual(ci.repeats(Path(home)), [{"program": "fails", "test": None, "says": "failed both times"},
                                                           {"program": "crashes", "test": None, "says": "crashed both times"}])
            self.assertIn("==== fails \nfails --show-output none\nCARGO_BIN_EXE_my-tool=x\n", Path(home, "repeats.log").read_text())
            self.assertFalse(Path(home, "programs").exists())

    def test_what_failed_beside_others_runs_again_alone_and_the_verdict_says_how_it_did(self):
        failing = "---- a::x stdout ----\nskipped: no tool\nfailures:\n%s\ntest result: FAILED. 0 passed\n"
        tests = ("a::timing", "a::wrong", "a::gone", "a::hangs", "a::refused")

        def once(words, where, its_own, output, limit):
            alone = words[-1] if "--exact" in words else None
            asked.append((words[0], where, its_own, alone, limit))
            if alone == "a::hangs":
                output.write_text("still waiting")
                raise subprocess.TimeoutExpired(words, limit)
            if alone == "a::refused":
                raise ci.Refused("no scope")
            output.write_text({"a::wrong": failing % "    a::wrong\n", "a::gone": "test result: ok. 0 passed; 0 failed\n"}
                              .get(alone, "test result: ok. 1 passed; 0 failed\n"))
            return 101 if alone == "a::wrong" else 0

        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, contextlib.redirect_stdout(io.StringIO()):
            home, asked = Path(home), []
            crashed, one = home / "crashes.log", home / "one.log"
            crashed.write_text("half a li")
            one.write_text(failing % "".join(f"    {test}\n" for test in tests))
            for name, text in (("build.log", ""), ("build.exit", "0"), ("test.exit", "101"),
                               ("test.log", one.read_text() + "error: 1 target failed:\n    `-p x --lib`\n")):
                (home / name).write_text(text)
            ci.repeat([(["crashes"], "/c", {"C": "c"}, crashed, -6), (["one", "--show-output"], "/o", {}, one, 101)], home, once)
            self.assertEqual([entry[:4] for entry in asked], [("crashes", "/c", {"C": "c"}, None),
                                                             *(("one", "/o", {}, test) for test in tests)])
            self.assertTrue(all(0 < limit <= ci.REPEAT for *_, test, limit in asked if test))
            found = ci.verdict(SHA, "ui", home)
            self.assertEqual((found["result"], found["repeats"]), ("failed", [
                {"program": program, "test": test, "says": says} for program, test, says in (
                    ("crashes", None, "crashed beside others, passed alone"),
                    ("one", "a::timing", "failed beside others, passed alone"), ("one", "a::wrong", "failed both times"),
                    ("one", "a::gone", "failed beside others, was not run alone"),
                    ("one", "a::hangs", "failed beside others, did not end alone"),
                    ("one", "a::refused", "failed beside others, was not run alone"))]))
            # What it printed the second time counts for nothing else.
            self.assertEqual(found["failed_tests"], [{"target": "-p x --lib", "test": test} for test in tests])
            self.assertEqual(found["skipped_tests"], [{"test": "a::x", "says": "skipped: no tool"}])
            self.assertIn("- `a::timing` failed beside others, passed alone\n", ci.summary(found))
            printed = (home / "repeats.log").read_text()
            self.assertIn("==== one a::hangs\nstill waiting\n==== one a::refused\nno scope\n", printed)
            # A job stopped while it writes one keeps the others.
            with open(home / ci.REPEATED, "a") as cut:
                cut.write('{"program": "o')
            self.assertEqual(ci.verdict(SHA, "ui", home)["repeats"], found["repeats"])

    def test_too_many_failures_or_too_little_time_left_run_nothing_again(self):
        def once(*asked):
            raise AssertionError(asked)

        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, contextlib.redirect_stdout(io.StringIO()):
            output = Path(home, "one.log")
            for count, seconds in ((ci.REPEATS + 1, ci.REPEATING), (1, 0)):
                output.write_text("failures:\n" + "".join(f"    a::t{n}\n" for n in range(count)) + "\ntest result: FAILED\n")
                with mock.patch.object(ci, "REPEATING", seconds):
                    ci.repeat([(["one"], home, {}, output, 101)], Path(home), once)
                self.assertEqual([entry["says"] for entry in ci.repeats(Path(home))],
                                 ["failed beside others, was not run alone"] * count)

    def test_a_repeat_that_hangs_ends_and_keeps_the_failure(self):
        cargo = "import os, shlex, subprocess, sys; sys.exit(subprocess.run([*shlex.split(os.environ[%r]), %r]).returncode)"
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, mock.patch.object(ci, "USER_SCOPE", ()), \
                mock.patch.object(ci, "REPEATING", 0.5), mock.patch.object(ci, "GRACE", 0.5), contextlib.redirect_stdout(mock.Mock(buffer=io.BytesIO())):
            # It fails the first time, and hangs the second.
            program = Path(home, "hangs")
            program.write_text("#!/bin/sh\n[ -e \"$0.ran\" ] && exec sleep 60\n: > \"$0.ran\"\nexit 101\n")
            Path(home, "cargo").write_text(f"#!{sys.executable}\n" + cargo % (ci.RUNNER, str(program)))
            for name in ("cargo", "hangs"):
                Path(home, name).chmod(0o755)
            log = Path(home, "test.log")
            self.assertEqual(ci.side_by_side([f"{home}/cargo"], log, dict(os.environ)), 101)
            self.assertEqual((ci.ended(Path(home), "test"), ci.repeats(Path(home))),
                             (101, [{"program": "hangs", "test": None, "says": "failed beside others, did not end alone"}]))

    def test_a_test_program_that_did_not_run_fails(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, contextlib.redirect_stdout(io.StringIO()) as shown:
            self.assertEqual(ci.main(["program", home, "/bin/x", "--show-output"]), 0)
            self.assertEqual(len(list(Path(home).glob("*.json"))), 1)
            Path(home, "ran").touch()
            self.assertEqual(ci.main(["program", home, "/bin/x", "--show-output"]), 101)
            self.assertIn("/bin/x was not among the programs that ran", shown.getvalue())

    def test_when_the_programs_cannot_be_named_cargo_runs_them_itself(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, \
                mock.patch.object(ci, "run", side_effect=[101, 7]) as run:
            log = Path(home, "test.log")
            self.assertEqual(ci.side_by_side(["lane", "test"], log, {"A": "b"}), 7)
            self.assertEqual(run.call_args, mock.call([*ci.USER_SCOPE, "lane", "test"], log, {"A": "b"}))
            self.assertFalse(list(Path(home).rglob("*.json")))

    def test_a_program_the_machine_could_not_start_is_no_verdict(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, contextlib.redirect_stdout(io.StringIO()):
            log = Path(home, "test.log")
            log.with_suffix(".exit").write_text("0\n")  # An earlier run's.

            def note(command, _, environment):
                folder = Path(environment[ci.RUNNER].split()[-1])
                (folder / "a.json").write_text(json.dumps([["/bin/true"], home, {}]))
                return 0
            with mock.patch.object(ci, "run", side_effect=note), \
                    mock.patch.object(ci, "USER_SCOPE", ("/bin/sh", "-c", "echo no scope; exit 1")):
                with self.assertRaisesRegex(ci.Refused, "true could not be started: no scope"):
                    ci.side_by_side(["lane", "test"], log, {})
            self.assertIsNone(ci.ended(Path(home), "test"))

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
                self.assertLessEqual(int(ci.lane_environment("ui")["CARGO_BUILD_JOBS"]), 3)
                self.assertEqual(environment["RUSTC_WORKSPACE_WRAPPER"], str(driver))
                self.assertEqual(environment["CARGO_NET_OFFLINE"], "true")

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
# As many harnesses as results, though the crashed one gave none.
MISLEADING = """\
error: test failed, to rerun pass `-p cagents-os --lib`

Caused by:
  process didn't exit successfully: `cagents_os-0a1b` (signal: 11, SIGSEGV: invalid memory reference)
""" + CRASHED.replace("test result: FAILED. 0", "test result: FAILED. 0 passed\n\nfailures:\n    fake::test\n\ntest result: FAILED. 0")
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

    def test_a_lane_that_was_not_judged_says_why_and_what_to_do(self):
        killed = BROKEN + "  process didn't exit successfully: `clippy-driver` (signal: 9, SIGKILL: kill)\n"
        clear, listed = "No fault was recorded before that", "What is listed here was found before that"
        for status, steps, says in (
                ("failure", (None, None), ("a step before the build failed", "Read that step", "Cargo.lock")),
                ("cancelled", (None, None), ("the job was cancelled", clear, "If no newer commit was pushed")),
                ("cancelled", (0, None, "", FAILED), ("the job was cancelled", listed)),
                ("failure", (101, None, "signal: 9, SIGKILL"), ("the build was stopped", clear)),
                ("failure", (101, None, killed), ("the build was stopped", listed)),
                ("failure", (0, 2), ("the tests did not run to their end", clear))):
            with self.subTest(status=status, steps=steps), mock.patch.dict(
                    os.environ, {"GITHUB_RUN_ID": "7", "GITHUB_REPOSITORY": "o/r", "JOB_STATUS": status}):
                found = self.verdict(*steps)
                for words in (*says, "`gh run rerun 7 -R o/r --failed`"):
                    self.assertIn(words, found["note"])
                self.assertIn(f"Tested {SHA}\n\n{found['note']}\n", ci.summary(found))
        for steps in ((0, 0), (101, None, BROKEN), (0, 101)):
            self.assertIsNone(self.verdict(*steps)["note"])

    def test_every_download_of_the_workflow_is_tried_again(self):
        curls = re.findall(r"^ *curl (.*?[^\\])$", WORKFLOW, re.MULTILINE | re.DOTALL)
        self.assertEqual(len(curls), 3)
        for curl in curls:
            self.assertRegex(curl, r"--retry \d+ --retry-all-errors --retry-max-time \d+ --connect-timeout \d+ --speed-time \d+ --speed-limit \d+")
        for command in ("apt-get -qq install", "rustup toolchain install"):
            self.assertNotRegex(WORKFLOW, rf"(?m)^(?! *until ).*{command}")

    def test_a_lane_that_does_not_compile_names_the_errors(self):
        self.assertEqual(self.judged(101, None, BROKEN), ("failed", "build"))
        for quoted in ("No space left on device", "signal: 9"):
            for sign in "|~+-":
                self.assertEqual(self.judged(101, None, BROKEN + f'7 {sign}     fail("{quoted}");\n'), ("failed", "build"))
        self.assertEqual(self.verdict(101, None, BROKEN)["diagnostics"],
                         [{"level": "error", "message": "mismatched types", "path": "src/a.rs", "line": 7}])

    def test_failed_tests_are_named_with_their_harness(self):
        found = self.verdict(0, 101, WARNED, FAILED)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual([(entry["target"], entry["test"]) for entry in found["failed_tests"]],
                         [("-p cagents --lib", "a::one"), ("-p cagents-cli --test cli_contracts", "contract"),
                          ("-p cagents-cli --test cli_contracts", "other::contract - should panic")])

    def test_a_crashed_harness_is_named_and_leaves_the_others_unpaired(self):
        for log in (CRASHED, MISLEADING):
            found = self.verdict(0, 101, "", log)
            self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
            self.assertEqual({entry["target"] for entry in found["failed_tests"]}, {None})
            self.assertEqual(found["failed_targets"],
                             ["-p cagents-os --lib", "-p cagents --lib", "-p cagents-cli --test cli_contracts"])
            self.assertIn("harness `-p cagents-os --lib`", ci.summary(found))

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
        self.assertIn("- skipped `a::skipped`, which still needs the build host: skipped: keyring", ci.summary(found))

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


def steps():
    """The workflow's steps, by name: each one's text."""
    return dict(re.findall(r"^      - name: (.+)\n((?:(?!      - name: ).*\n)*)", WORKFLOW, re.MULTILINE))


def condition(name):
    return re.search(r"^        if: (.+)$", steps()[name], re.MULTILINE)[1]


def step_script(name):
    """What GitHub runs for a step, with its lane expanded."""
    lines = steps()[name].split("        run: |\n")[1].splitlines()
    return "\n".join(line[10:] for line in lines if line.startswith(" " * 10)).replace("${{ matrix.lane }}", "cli")


class Workflow(unittest.TestCase):
    def test_it_runs_for_pull_requests_and_dispatches_with_nothing_to_steal(self):
        triggers = WORKFLOW[WORKFLOW.index("\non:"):WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["pull_request", "push", "workflow_dispatch"])
        # Only by paths, which tests/lane_reads.py holds to the lanes: a filter on
        # branches or activity would leave some heads without a run, which land-pr refuses.
        self.assertRegex(triggers, r'(?m)^  pull_request:\n(?: +#.*\n)*    paths:\n(?:      (?:#.*|- ".*")\n)+(?:  #.*\n)*  push:\n    branches: \[main\]\n')
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", WORKFLOW), ["  contents: read\n"])
        self.assertNotIn("secrets.", WORKFLOW)
        # Every lane may read what main compiled, and only a push to main writes it.
        self.assertEqual(re.findall(r"uses: actions/cache(\S*)@", WORKFLOW), ["/restore", "/save"])
        self.assertTrue(condition("Save the compiled dependencies").endswith(
            " && github.event_name == 'push' && github.ref == 'refs/heads/main'"))
        self.assertEqual(len(set(re.findall(r"rust-dependencies-v1-\S+ \S+ \S+ \S+", WORKFLOW))), 1)
        checkouts = WORKFLOW.count("uses: actions/checkout@")
        self.assertEqual(WORKFLOW.count("persist-credentials: false"), checkouts)
        for action in re.findall(r"uses: (\S+)", WORKFLOW):
            self.assertRegex(action, r"@[0-9a-f]{40}$")

    def test_every_job_tests_the_events_own_commit(self):
        self.assertIsNone(re.search(r"^\s*ref:", WORKFLOW, re.MULTILINE))

    def test_no_run_step_expands_what_a_caller_wrote(self):
        for step in steps().values():
            for expression in re.findall(r"\$\{\{\s*(.+?)\s*\}\}", step.partition("        run: ")[2]):
                self.assertRegex(expression, r"^matrix\.lane$")

    def test_every_covered_lane_has_a_job(self):
        self.assertEqual(re.findall(r"^  (\w+):\n    name:", WORKFLOW, re.MULTILINE), ["lane"])
        self.assertIn("    strategy:\n      fail-fast: false\n      matrix:\n"
                      f"        lane: [{', '.join(ci.PULL_REQUEST_LANES)}]\n"
                      "        # A dispatch has", WORKFLOW)
        dispatched = WORKFLOW[WORKFLOW.index("        exclude:\n"):WORKFLOW.index("    steps:\n")]
        for lane in ci.PULL_REQUEST_LANES:
            self.assertIn(f"          - lane: ${{{{ (github.event_name == 'push' || inputs.lanes && !contains(inputs.lanes, '{lane}'))"
                          f" && '{lane}' || 'none' }}}}\n",
                          dispatched)
        # The first of these whose lanes are all named holds, so more lanes come before fewer.
        choices = [(set(re.findall(r"contains\(inputs\.lanes, '(\w+)'\)", names)), {entry["lane"] for entry in json.loads(jobs)})
                   for names, jobs in re.findall(r"^          (contains.+) && '(\[.*?\])'", dispatched, re.MULTILINE)]
        self.assertTrue(all(named == given for named, given in choices), choices)
        self.assertEqual([named for named, _ in choices], [{"ui", "host"}, {"ui"}, {"host"}])
        self.assertEqual({"ui", "host"}, set(ci.REQUESTED_LANES))
        self.assertIn("    name: Rust ${{ matrix.lane }}\n    runs-on: ", WORKFLOW)

    def test_the_host_lane_gets_the_zig_the_repository_pins(self):
        pinned = tomllib.loads((ROOT / "mise.toml").read_text())["tools"]["zig"]
        script = step_script("Install the pinned Zig")
        self.assertEqual(set(re.findall(r"\d+\.\d+\.\d+", script)), {pinned})
        self.assertRegex(script, r'"[0-9a-f]{64}  \$RUNNER_TEMP/zig\.tar\.xz" \| sha256sum --check --strict\n')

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

    def test_the_scripts_a_lane_does_not_use_are_gone_before_it_builds(self):
        names = list(steps())
        hide = "Take away the scripts the lane is not known to use"
        self.assertIn("rust-ci hide-scripts ${{ matrix.lane }}\n", steps()[hide])
        self.assertLess(names.index("Decide whether the lane has to run"), names.index(hide))
        self.assertLess(names.index(hide), names.index("Build and lint"))

    def test_a_failed_step_fails_its_lane(self):
        for step, command, unless in (("Build and lint", "build", ""), ("Test", "test", " && github.event_name != 'push'")):
            self.assertEqual(re.sub(r"        env:\n          RUST_CI_COPY: .+\n", "", steps()[step]),
                             f"        if: steps.plan.outputs.needed == 'true'{unless}\n"
                             f"        run: python3 -I -B scripts/rust-ci {command} ${{{{ matrix.lane }}}}\n\n")
        # Only what saves time and the upload of the logs may fail without failing the lane.
        self.assertEqual(WORKFLOW.count("continue-on-error"), 2)
        for name in ("Fetch the compiled dependencies", "Keep the verdict and logs"):
            self.assertIn("continue-on-error: true", steps()[name])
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
            self.assertEqual(conditions.pop(name), [f"always() && {needed} && github.event_name != 'push'"])
        # A push compiles the dependencies and nothing more; the rest only make a lane faster.
        self.assertEqual(conditions.pop("Test"), [f"{needed} && github.event_name != 'push'"])
        for name in ("Name the versions of what the dependencies link to", "Give the vendored sources one date",
                     "Drop a copy that did not arrive whole", "Fetch the compiled dependencies",
                     "Keep only what came from outside the workspace", "Save the compiled dependencies"):
            self.assertTrue(conditions.pop(name)[0].startswith(needed))
        self.assertEqual(conditions.pop("Install the fonts the UI's tests lay text out in"),
                         [f"{needed} && matrix.lane == 'ui'"])
        for name in ("Install the pinned Zig", "Download Ghostty's release"):
            self.assertEqual(conditions.pop(name), [f"{needed} && matrix.lane == 'host'"])
        self.assertEqual({condition for found in conditions.values() for condition in found}, {needed})
        self.assertTrue(all(len(found) == 1 for found in conditions.values()), conditions)
        self.assertEqual(re.findall(r"^    if:", WORKFLOW, re.MULTILINE), [])

    def test_only_a_copy_that_arrived_whole_is_built_from(self):
        whole = ("steps.dependencies.outcome == 'success'", "steps.dependencies.outputs.cache-matched-key")
        self.assertIn(f"          RUST_CI_COPY: ${{{{ {whole[0]} && {whole[1]} || '' }}}}\n", steps()["Build and lint"])
        drop = "Drop a copy that did not arrive whole"
        self.assertTrue(condition(drop).endswith(f" && ({whole[0].replace('==', '!=')} || {whole[1]} == '')"))
        names = list(steps())
        self.assertEqual(names[names.index("Fetch the compiled dependencies"):][:3],
                         ["Fetch the compiled dependencies", drop, "Build and lint"])

    def test_copies_are_dropped_only_by_what_main_itself_ran(self):
        tidying = (ROOT / ".github/workflows/rust-dependencies.yml").read_text()
        self.assertEqual(re.findall(r"^  (\w+):", tidying[tidying.index("\non:"):tidying.index("\npermissions:")], re.MULTILINE),
                         ["workflow_run"])
        self.assertIn("    branches: [main]\n", tidying)
        self.assertIn("      github.event.workflow_run.head_repository.full_name == github.repository && "
                      "(github.event.workflow_run.event == 'push'\n"
                      "      || github.event.workflow_run.event == 'workflow_dispatch' && github.event.workflow_run.name == 'Release')\n",
                      tidying)
        # It holds the right to delete, so it runs main's code and no other.
        self.assertNotIn("ref:", tidying)
        self.assertEqual(re.findall(r"^        run: (.+)$", tidying, re.MULTILINE), ["python3 -I -B scripts/rust-ci tidy"])
        for name in re.search(r"workflows: \[(.+)\]", tidying)[1].split(", "):
            self.assertTrue(any(f"name: {name}\n" in path.read_text() for path in (ROOT / ".github/workflows").glob("*.yml")), name)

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

    def test_a_push_supersedes_the_older_run(self):
        self.assertIn("  group: rust-${{ github.event_name == 'pull_request' && github.ref || github.run_id }}\n", WORKFLOW)
        self.assertIn("  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n", WORKFLOW)

    def test_a_job_waits_only_for_a_runner(self):
        # A group for the jobs would have them wait for one another first.
        self.assertEqual(re.findall(r"^( *)concurrency:", WORKFLOW, re.MULTILINE), [""])


if __name__ == "__main__":
    unittest.main()
