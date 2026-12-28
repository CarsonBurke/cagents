#!/usr/bin/python3
"""Contracts for .github/workflows/rust-follow-up.yml."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from urllib.parse import parse_qs, urlsplit
import zipfile

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/rust-follow-up.yml"
RUST = (ROOT / ".github/workflows/rust.yml").read_text(encoding="utf-8")
# What GitHub said of two runs whose ui lane lost its machine: 3829, in which two other
# lanes failed, ended as GitHub gave the lane up, and 3789 as a person cancelled it.
LOST_RUNS = json.loads((ROOT / "tests/fixtures/rust-lost-machines.json").read_text(encoding="utf-8"))
COMMIT = "a" * 40
OTHER_COMMIT = "b" * 40
RETRY = "Retry lanes lost to runner shutdown"
FREE = "Cancel a run of main that only lost machines hold"
CANCEL = "Cancel the automatic release run of a commit whose tests failed"
RUN_STARTED_AT = "2026-12-26T01:00:00Z"


def extract_step_script(workflow_path: Path, step_name: str) -> str:
    text = workflow_path.read_text(encoding="utf-8")
    marker = f"      - name: {step_name}\n"
    self_part = text.split(marker, 1)[1].split("\n      - name:", 1)[0]
    match = re.search(r"(?m)^        run: \|\n((?:          .*\n|\n)+)", self_part)
    assert match, f"no run block found for step {step_name!r} in {workflow_path}"
    lines = match.group(1).splitlines()
    return "\n".join(line[10:] if line.startswith("          ") else "" for line in lines) + "\n"


FAKE_GH = r"""#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
state = Path(os.environ["FAKE_GH_DIR"])
args = sys.argv[1:]
with (state / "calls.jsonl").open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")
cfg = json.loads((state / "config.json").read_text(encoding="utf-8"))
if args[:2] == ["run", "cancel"]:
    sys.exit(1 if args[2] in cfg.get("uncancellable", []) else 0)
if args[0] != "api":
    print(f"unexpected gh: {args}", file=sys.stderr)
    sys.exit(1)
method = "GET"
if "--method" in args:
    method = args[args.index("--method") + 1]
slurp = "--slurp" in args
if "--jq" in args:
    endpoint = args[1]
    if endpoint.endswith("/actions/runs/200"):
        listed = cfg["tests_now"]
    elif "/release.yml/runs?" in endpoint:
        listed = {"workflow_runs": cfg["builds"]}
    elif "/release-macos.yml/runs?" in endpoint:
        listed = {"workflow_runs": cfg["macs"]}
    else:
        sys.exit(f"unexpected endpoint: {endpoint}")
    sys.exit(subprocess.run(["jq", "-r", args[args.index("--jq") + 1]], input=json.dumps(listed), text=True).returncode)
endpoint = args[-1]
if method == "POST" and endpoint.endswith("cancel"):
    if endpoint.endswith("/" + cfg.get("ends_on", "")):
        (state / "ended").touch()
    sys.exit(cfg.get("cancel_exit", 0))
if "/contents/.github/workflows/rust.yml?ref=" in endpoint:
    sys.stdout.write(cfg["workflows"][endpoint.split("ref=")[1]])
    sys.exit(0)
if endpoint.split("/")[-2] == "runs" and endpoint.split("/")[-1].isdigit():
    run = cfg["live"][endpoint.split("/")[-1]]
    print(json.dumps(run["ended"] if (state / "ended").exists() else run["run"]))
    sys.exit(0)
if "/jobs?" in endpoint and "live" in cfg:
    print(json.dumps({"jobs": cfg["live"][endpoint.split("/runs/")[1].split("/")[0]]["jobs"]}))
    sys.exit(0)
if method == "POST" and endpoint.endswith("/rerun-failed-jobs"):
    sys.exit(cfg.get("rerun_exit", 0))
if method == "POST" and "/issues/" in endpoint and endpoint.endswith("/comments"):
    body = json.loads(sys.stdin.read())
    with (state / "posted.jsonl").open("a", encoding="utf-8") as fh:
        fh.write(json.dumps({"endpoint": endpoint, "body": body}) + "\n")
    print(json.dumps({"id": 999}))
    sys.exit(0)
if "/artifacts?" in endpoint:
    print(json.dumps({"artifacts": cfg.get("artifacts", [])}))
    sys.exit(0)
if "/artifacts/" in endpoint and endpoint.endswith("/zip"):
    art_id = endpoint.split("/artifacts/")[1].split("/")[0]
    sys.stdout.buffer.write((state / f"art-{art_id}.zip").read_bytes())
    sys.exit(0)
if endpoint.startswith("search/issues?"):
    print(json.dumps({"items": cfg.get("issues", [])}))
    sys.exit(0)
if "/issues/" in endpoint and "/comments?" in endpoint:
    # Enforce GitHub's ascending-only order and `since` filtering.
    qs = parse_qs(urlsplit(endpoint).query)
    if "direction" in qs:
        print("direction is unsupported on issue comments", file=sys.stderr)
        sys.exit(1)
    since = qs.get("since", [""])[0]
    comments = sorted(cfg.get("comments", []), key=lambda c: c.get("updated_at", ""))
    filtered = [c for c in comments if not since or c.get("updated_at", "") >= since]
    per_page = int(qs.get("per_page", ["30"])[0])
    if slurp:
        pages = [filtered[i:i + per_page] for i in range(0, len(filtered), per_page)] or [[]]
        print(json.dumps(pages))
    else:
        print(json.dumps(filtered[:per_page]))
    sys.exit(0)
if "/jobs?" in endpoint:
    print(json.dumps({"jobs": cfg.get("jobs", [])}))
    sys.exit(0)
if "/jobs/" in endpoint and endpoint.endswith("/logs"):
    job_id = endpoint.split("/jobs/")[1].split("/")[0]
    logs = cfg.get("logs", {})
    if job_id not in logs:
        sys.exit(1)
    sys.stdout.write(logs[job_id])
    sys.exit(0)
if "/actions/workflows/rust.yml/runs" in endpoint:
    print(json.dumps({"workflow_runs": cfg.get("runs", [])}))
    sys.exit(0)
print(f"unexpected endpoint: {method} {endpoint}", file=sys.stderr)
sys.exit(1)
"""


class RustFollowUpWorkflowTests(unittest.TestCase):
    def _run_step(self, step_name: str, cfg: dict, *, zip_files=None, run_id=200, run_number=3500,
                  attempt=1, conclusion="failure", title=f"Rust at {COMMIT}", started_at=RUN_STARTED_AT,
                  lost=""):
        script = extract_step_script(WORKFLOW, step_name)
        with tempfile.TemporaryDirectory(prefix="rust-follow-up-") as tmp:
            tmp_path = Path(tmp)
            gh = tmp_path / "gh"
            gh.write_text(FAKE_GH, encoding="utf-8")
            gh.chmod(0o755)
            (tmp_path / "config.json").write_text(json.dumps(cfg), encoding="utf-8")
            for art_id, members in (zip_files or {}).items():
                with zipfile.ZipFile(tmp_path / f"art-{art_id}.zip", "w") as zf:
                    for name, content in members.items():
                        zf.writestr(name, content)
            env = {
                **os.environ,
                "PATH": f"{tmp_path}:{os.environ['PATH']}",
                "FAKE_GH_DIR": str(tmp_path),
                "GH_TOKEN": "fixture-token",
                "RUN_ID": str(run_id),
                "RUN_NUMBER": str(run_number),
                "RUN_ATTEMPT": str(attempt),
                "RUN_CONCLUSION": conclusion,
                "RUN_URL": f"https://github.com/CarsonBurke/cagents/actions/runs/{run_id}",
                "RUN_STARTED_AT": started_at,
                "DISPLAY_TITLE": title,
                "HEAD_SHA": COMMIT,
                "RUN_EVENT": "push",
                "LOST": lost,
                "REPOSITORY_ID": "7",
                "WAIT_SECONDS": "0",
                "GITHUB_OUTPUT": str(tmp_path / "output"),
                "REPOSITORY": "CarsonBurke/cagents",
            }
            res = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True)
            self.outputs = (tmp_path / "output").read_text(encoding="utf-8") if (tmp_path / "output").exists() else ""
            calls = (
                [json.loads(line) for line in (tmp_path / "calls.jsonl").read_text(encoding="utf-8").splitlines()]
                if (tmp_path / "calls.jsonl").exists() else []
            )
            posted = (
                [json.loads(line) for line in (tmp_path / "posted.jsonl").read_text(encoding="utf-8").splitlines()]
                if (tmp_path / "posted.jsonl").exists() else []
            )
            return res, calls, posted

    def test_security_and_trigger_invariants(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflows:\n      - Rust", text)
        self.assertIn("branches:\n      - main", text)
        self.assertIn("github.event.workflow_run.head_branch == 'main'", text)
        self.assertIn("github.event.workflow_run.head_repository.id == github.repository_id", text)
        self.assertIn("env.RUN_ATTEMPT < 3", text)
        self.assertIn("always() && !cancelled()", text)
        non_comment = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("actions/checkout", non_comment)
        self.assertNotIn("secrets.", non_comment)
        self.assertNotIn("contents: write", non_comment)

    def test_report_exits_in_one_call_when_no_retried_artifacts_exist(self):
        res, calls, posted = self._run_step(
            "Report tests that passed only on the second try",
            {"artifacts": [{"id": 1, "name": "rust-ui-1", "expired": False}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(len(calls), 1)
        self.assertEqual(posted, [])

    def test_report_posts_second_try_lines_and_stays_idempotent_past_30_older_comments(self):
        report_json = json.dumps({
            "sha": COMMIT,
            "lane": "cef",
            "retried_tests": [{"target": "-p cagents-browser --test pane_downloads", "test": "pane_downloads::flaky"}],
        })
        old_comments = [
            {"body": f"old comment {i}", "updated_at": f"2026-12-20T00:{i:02d}:00Z"}
            for i in range(45)
        ]
        cfg = {
            "artifacts": [
                {"id": 10, "name": "rust-retried-cef-1", "expired": False},
                {"id": 11, "name": "rust-retried-ui-2", "expired": False},  # different attempt
            ],
            "issues": [
                {"number": 9098, "title": "Main GitHub sentinel: Rust failed", "author_association": "OWNER"},
                {"number": 9999, "title": "Main GitHub sentinel: Rust failed", "author_association": "NONE"},
            ],
            "comments": old_comments,
        }
        res, calls, posted = self._run_step(
            "Report tests that passed only on the second try",
            cfg,
            zip_files={10: {"retried-report.json": report_json}},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(len(posted), 1)
        self.assertEqual(posted[0]["endpoint"], "repos/CarsonBurke/cagents/issues/9098/comments")
        expected_line = (
            f"passed only on the second try: cef pane_downloads::flaky, "
            f"[Rust run 3500](https://github.com/CarsonBurke/cagents/actions/runs/200) (attempt 1), `{COMMIT}`\n"
        )
        self.assertEqual(posted[0]["body"]["body"], expected_line)

        # Already reported after 45 older comments -> `since` filter + pagination finds it and skips.
        cfg_dup = {
            **cfg,
            "comments": [*old_comments, {"body": expected_line, "updated_at": "2026-12-26T01:12:00Z"}],
        }
        res2, _, posted2 = self._run_step(
            "Report tests that passed only on the second try",
            cfg_dup,
            zip_files={10: {"retried-report.json": report_json}},
        )
        self.assertEqual(res2.returncode, 0, res2.stderr)
        self.assertEqual(posted2, [])

    def test_retries_when_all_failed_jobs_were_runner_shutdown_or_unacquired(self):
        shutdown_log = (
            "2026-12-26T00:56:19Z ##[error]Process completed with exit code 143.\n"
            "2026-12-26T00:56:19Z ##[error]The runner has received a shutdown signal.\n"
        )
        cfg = {
            "jobs": [
                {"id": 1, "name": "Rust cli", "conclusion": "success", "steps": [{"name": "Test", "conclusion": "success"}]},
                {"id": 2, "name": "Rust ui", "conclusion": "failure",
                 "steps": [{"name": "Build and lint", "conclusion": "failure"}]},
                {"id": 3, "name": "Rust cef", "conclusion": "cancelled", "steps": []},
                # GitHub lost contact with its machine, so nothing says how the step ended.
                {"id": 4, "name": "Rust host", "conclusion": "failure",
                 "steps": [{"name": "Set up job", "conclusion": "success"}, {"name": "Build and lint", "conclusion": None},
                           {"name": "Test", "conclusion": None}]},
            ],
            "logs": {"2": shutdown_log},
            # Newer partly run does not supersede a full run.
            "runs": [{"id": 201, "event": "workflow_run", "status": "in_progress",
                      "conclusion": None, "display_title": f"Rust at {'b' * 40}, where it compiles"}],
        }
        res, calls, _ = self._run_step("Retry lanes lost to runner shutdown", cfg)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(c[-1].endswith("/rerun-failed-jobs") for c in calls))
        self.assertEqual(self.outputs, "reran=true\n")

        # A rerun that GitHub refuses is not said to have started.
        res_r, _, _ = self._run_step(RETRY, cfg | {"rerun_exit": 1})
        self.assertNotEqual(res_r.returncode, 0)
        self.assertEqual(self.outputs, "")

        # A cancelled run where all jobs had 0 steps (manual cancel while queued) is NOT retried.
        queued_cancel = {
            "jobs": [
                {"id": 1, "name": "Rust cli", "conclusion": "cancelled", "steps": []},
                {"id": 2, "name": "Rust ui", "conclusion": "cancelled", "steps": []},
            ],
        }
        res_q, calls_q, _ = self._run_step(
            "Retry lanes lost to runner shutdown", queued_cancel, conclusion="cancelled",
        )
        self.assertEqual(res_q.returncode, 0, res_q.stderr)
        self.assertFalse(any(c[-1].endswith("/rerun-failed-jobs") for c in calls_q))

    def test_does_not_retry_real_failures_even_when_followed_by_shutdown_or_quoting_message(self):
        cases = (
            ("normal test failure",
             [{"name": "Test", "conclusion": "failure"}],
             'test a::b ... FAILED\n{"sha": "a", "result": "failed", "step": "tests"}\n'),
            ("failed verdict then shutdown",
             [{"name": "Test", "conclusion": "failure"}],
             '{"sha": "a", "result": "failed", "step": "tests"}\n'
             "##[error]The runner has received a shutdown signal.\n"),
            ("skipped_tests verdict then shutdown",
             [{"name": "Record the verdict", "conclusion": "failure"}],
             '{"sha": "a", "result": "passed", "skipped_tests": [{"test": "a::b", "says": "skipped"}]}\n'
             "##[error]The runner has received a shutdown signal.\n"),
            ("test failed exit 101 then verdict step hit shutdown",
             [{"name": "Test", "conclusion": "failure"}, {"name": "Record the verdict", "conclusion": "failure"}],
             "##[error]Process completed with exit code 101.\n"
             "##[error]Process completed with exit code 143.\n"
             "##[error]The runner has received a shutdown signal.\n"),
            ("verify source failed exit 1 then post step hit shutdown",
             [{"name": "Verify the source remains unchanged", "conclusion": "failure"}],
             '{"sha": "a", "result": "passed", "skipped_tests": []}\n'
             "##[error]Process completed with exit code 1.\n"
             "##[error]The runner has received a shutdown signal.\n"),
            ("failed step before contact was lost",
             [{"name": "Test", "conclusion": "failure"}, {"name": "Record the verdict", "conclusion": None}],
             "##[error]Process completed with exit code 101.\n"),
            ("quoted shutdown text in ordinary test failure",
             [{"name": "Test", "conclusion": "failure"}],
             "AssertionError: The runner has received a shutdown signal.\n"
             "##[error]Process completed with exit code 101.\n"),
        )
        for label, job_steps, log in cases:
            with self.subTest(label=label):
                cfg = {
                    "jobs": [
                        {"id": 1, "name": "Rust cli", "conclusion": "success",
                         "steps": [{"name": "Test", "conclusion": "success"}]},
                        {"id": 2, "name": "Rust ui", "conclusion": "failure", "steps": job_steps},
                    ],
                    "logs": {"2": log},
                }
                res, calls, _ = self._run_step("Retry lanes lost to runner shutdown", cfg)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(c[-1].endswith("/rerun-failed-jobs") for c in calls))
                self.assertEqual(self.outputs, "")

    def test_does_not_retry_when_superseded_by_newer_full_rust_run(self):
        shutdown_log = (
            "##[error]Process completed with exit code 143.\n"
            "##[error]The runner has received a shutdown signal.\n"
        )
        for newer in (
            {"id": 201, "event": "workflow_run", "status": "in_progress", "conclusion": None,
             "display_title": f"Rust at {'b' * 40}"},
            {"id": 202, "event": "workflow_run", "status": "completed", "conclusion": "success",
             "display_title": f"Rust at {'b' * 40}"},
        ):
            with self.subTest(newer=newer):
                cfg = {
                    "jobs": [{"id": 2, "name": "Rust ui", "conclusion": "failure",
                              "steps": [{"name": "Build and lint", "conclusion": "failure"}]}],
                    "logs": {"2": shutdown_log},
                    "runs": [newer],
                }
                res, calls, _ = self._run_step("Retry lanes lost to runner shutdown", cfg)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(c[-1].endswith("/rerun-failed-jobs") for c in calls))
                self.assertEqual(self.outputs, "")

    def test_a_build_is_cancelled_only_for_tests_that_failed_and_were_not_rerun(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        # What the retry did is known only after it.
        self.assertEqual(re.findall(r"(?m)^      - name: (.*)$", text), [FREE, "Report tests that passed only on the second try", RETRY, CANCEL])
        self.assertIn(f"      - name: {RETRY}\n        id: retry\n", text)
        step = text.split(f"      - name: {CANCEL}\n", 1)[1]
        condition = " ".join(re.search(r"(?m)^        if: >-\n((?:          .*\n)+)", step).group(1).split())
        for field, name in (("!cancelled()", "True"), ("env.RUN_EVENT", "event"), ("env.RUN_CONCLUSION", "conclusion"), ("env.LOST", "lost"),
                            ("steps.retry.outcome", "retry"), ("steps.retry.outputs.reran", "reran"), ("&&", "and"), ("||", "or")):
            self.assertIn(field, condition)
            condition = condition.replace(field, name)
        failed = {"event": "push", "conclusion": "failure", "retry": "success", "reran": "", "lost": ""}
        for name, changed, cancels in (
            ("a real failure", {}, True),
            ("tried three times", {"retry": "skipped"}, True),
            ("a lost lane that is rerun", {"reran": "true"}, False),
            ("the retry broke off", {"retry": "failure"}, False),
            ("passed", {"conclusion": "success", "retry": "skipped"}, False),
            ("left out or stopped", {"conclusion": "cancelled"}, False),
            ("cancelled here for a lost machine, and a newer run goes on", {"conclusion": "cancelled", "lost": "[3]"}, True),
            ("cancelled here for a lost machine, and rerun", {"conclusion": "cancelled", "lost": "[3]", "reran": "true"}, False),
            ("not a push's", {"event": "workflow_run"}, False),
        ):
            with self.subTest(name):
                self.assertEqual(eval(condition, {"__builtins__": {}}, failed | changed), cancels)

    def test_failed_tests_cancel_the_automatic_build_of_their_commit_with_its_macs(self):
        build = {"id": 80, "display_title": f"Qualify {COMMIT}", "status": "in_progress", "triggering_actor": {"type": "Bot"}}
        mac = {"id": 90, "display_title": f"Apple Silicon {COMMIT} for run 80", "status": "in_progress"}
        usual = {"tests_now": {"status": "completed", "conclusion": "failure"}, "builds": [build], "macs": [mac]}
        for name, changed, cancelled in (
            ("at work", {}, ["80", "90"]),
            ("waiting its turn", {"builds": [build | {"status": "pending"}], "macs": []}, ["80"]),
            ("ended", {"builds": [build | {"status": "completed"}]}, []),
            ("somebody's own", {"builds": [build | {"triggering_actor": {"type": "User"}}]}, []),
            ("another commit's", {"builds": [build | {"display_title": f"Qualify {OTHER_COMMIT}"}]}, []),
            ("a run for the tip", {"builds": [build | {"display_title": "Release", "head_sha": COMMIT}]}, []),
            ("its Macs ended", {"macs": [mac | {"status": "completed"}]}, ["80"]),
            ("another run's Macs", {"macs": [mac | {"display_title": f"Apple Silicon {COMMIT} for run 81"}]}, ["80"]),
            ("it just ended", {"uncancellable": ["80"]}, ["80", "90"]),
            ("the tests were run again", {"tests_now": {"status": "in_progress", "conclusion": None}}, []),
            ("and passed", {"tests_now": {"status": "completed", "conclusion": "success"}}, []),
        ):
            with self.subTest(name):
                res, calls, _ = self._run_step(CANCEL, usual | changed)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual([c[2:] for c in calls if c[:2] == ["run", "cancel"]],
                                 [[run, "-R", "CarsonBurke/cagents"] for run in cancelled])

    def _live(self, number, minutes_past, **run):
        """The records of LOST_RUNS as they stood while the lane's step was MINUTES_PAST its limit."""
        recorded = LOST_RUNS[number]
        limit = int(re.search(r"- name: Build and lint\n(?:        .*\n)*?        timeout-minutes: (\d+)", RUST)[1])
        started = datetime.now(timezone.utc) - timedelta(minutes=limit + minutes_past)
        jobs = json.loads(json.dumps(recorded["jobs"]))
        for job in jobs:
            for step in job["steps"]:
                if step["status"] == "in_progress":
                    job.update(status="in_progress", conclusion=None, completed_at=None)
                    step["started_at"] = started.strftime("%Y-%m-%dT%H:%M:%SZ")
        run = recorded["run"] | {"event": "push", "status": "in_progress", "conclusion": None, "head_repository": {"id": 7}} | run
        return {"run": run, "ended": run | {"status": "completed", "conclusion": "cancelled"}, "jobs": jobs}

    def _free(self, *lives, **cfg):
        """The cancelling asked for with LIVES going, and what the step says of the run it cancelled."""
        res, calls, _ = self._run_step(FREE, {
            "runs": [live["run"] for live in lives], "live": {str(live["run"]["id"]): live for live in lives},
            "workflows": {live["run"]["head_sha"]: RUST for live in lives}, "ends_on": "force-cancel"} | cfg)
        self.asked, self.freed = res, dict(line.split("=", 1) for line in self.outputs.splitlines())
        return ["/".join(c[-1].split("/")[-2:]) for c in calls if "POST" in c]

    def test_a_run_that_only_a_lost_machine_holds_is_cancelled(self):
        for number in LOST_RUNS:
            with self.subTest(number=number):
                live = self._live(number, 3.5)
                run = live["run"]["id"]
                self.assertEqual(self._free(live), [f"{run}/cancel", f"{run}/force-cancel"])
                self.assertEqual(self.asked.returncode, 0, self.asked.stderr)
                self.assertEqual(json.loads(self.freed["run"])["id"], run)
                ui = next(job["id"] for job in live["jobs"] if job["name"] == "Rust ui")
                self.assertEqual(json.loads(self.freed["lost"]), [ui])
                # A machine that answers after all needs no more than being asked.
                self.assertEqual(self._free(live, ends_on="cancel"), [f"{run}/cancel"])
                self.assertIn("run", self.freed)

    def test_no_other_run_is_cancelled(self):
        def going(live, **job):
            live["jobs"].append({"id": 5, "name": "Rust host", "status": "in_progress", "conclusion": None, "steps": []} | job)
            return live

        now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        unlimited = [{"name": "Record the verdict", "status": "in_progress", "conclusion": None, "started_at": "2026-12-28T06:00:00Z"}]
        for name, live in (
            ("within the three minutes", self._live("3829", 2.5)),
            ("within the limit", self._live("3829", -5)),
            ("not started by a push, as 3789 was", self._live("3789", 30, event="workflow_run")),
            ("asked for by hand", self._live("3829", 30, event="workflow_dispatch")),
            ("a branch's", self._live("3829", 30, head_branch="other")),
            ("a fork's", self._live("3829", 30, head_repository={"id": 8})),
            ("ended since", self._live("3829", 30, status="completed")),
            ("another lane at work", going(self._live("3829", 30), steps=[{"name": "Test", "status": "in_progress", "conclusion": None, "started_at": now}])),
            ("another lane waiting for a machine", going(self._live("3829", 30), status="queued")),
            ("a step without a limit", {**self._live("3829", 30), "jobs": [{"id": 5, "name": "Rust ui", "status": "in_progress", "conclusion": None, "steps": unlimited}]}),
            ("nothing started", {**self._live("3829", 30), "jobs": [{"id": 5, "name": "Rust ui", "status": "queued", "conclusion": None, "steps": []}]}),
        ):
            with self.subTest(name):
                self.assertEqual(self._free(live), [])
                self.assertEqual(self.asked.returncode, 0, self.asked.stderr)
                self.assertEqual(self.freed, {})

    def test_the_limit_is_the_one_of_the_commit_under_test(self):
        live = self._live("3829", 3.5)
        at = live["run"]["head_sha"]
        step = re.search(r"      - name: Build and lint\n(?:        .*\n)+", RUST)[0]
        for name, text, cancelled in (
            ("longer there", RUST.replace(step, re.sub(r"timeout-minutes: \d+", "timeout-minutes: 55", step)), False),
            ("none there", RUST.replace(step, re.sub(r"        timeout-minutes: \d+\n", "", step)), False),
            ("two steps of that name", RUST.replace(step, step + step), False),
            ("as here", RUST, True),
        ):
            with self.subTest(name):
                self.assertEqual(bool(self._free(live, workflows={at: text})), cancelled)

    def test_one_run_is_freed_at_a_time_and_one_that_stays_is_left_for_the_next_event(self):
        first, second = self._live("3789", 9), self._live("3829", 9)
        self.assertEqual({asked.split("/")[0] for asked in self._free(second, first)}, {str(first["run"]["id"])})
        self.assertEqual(self._free(self._live("3829", 9), ends_on="never")[-1].split("/")[1], "force-cancel")
        self.assertNotEqual(self.asked.returncode, 0)
        self.assertEqual(self.freed, {})
        # Refused, as when the run ended by itself just then: what it ended as still counts.
        passed = self._live("3829", 9)
        passed["ended"]["conclusion"] = "success"
        self._free(passed, ends_on="cancel", cancel_exit=1)
        self.assertEqual((self.asked.returncode, self.freed), (0, {}))

    def _after(self, number, *, attempt=1, by_hand=False, runs=()):
        """Whether the retry reran the lanes of LOST_RUNS' run once it was cancelled, here or BY_HAND."""
        jobs = json.loads(json.dumps(LOST_RUNS[number]["jobs"]))
        ui = next(job for job in jobs if job["name"] == "Rust ui")
        ui["conclusion"] = "cancelled"
        failed = {str(job["id"]): "##[error]Process completed with exit code 101.\n" for job in jobs if job["conclusion"] == "failure"}
        res, calls, _ = self._run_step(RETRY, {"jobs": jobs, "logs": failed, "runs": [*runs]}, run_id=LOST_RUNS[number]["run"]["id"],
                                       attempt=attempt, conclusion="cancelled", lost="" if by_hand else json.dumps([ui["id"]]))
        self.assertEqual(res.returncode, 0, res.stderr)
        reran = any(c[-1].endswith("/rerun-failed-jobs") for c in calls)
        self.assertEqual(self.outputs, "reran=true\n" if reran else "")
        return reran

    def test_a_lost_lane_is_rerun_once_and_only_for_a_run_cancelled_here(self):
        self.assertTrue(self._after("3789"))
        self.assertFalse(self._after("3789", attempt=2))
        self.assertFalse(self._after("3789", by_hand=True))
        # Its cli and host lanes failed by themselves, so its build stops instead.
        self.assertFalse(self._after("3829"))
        newer = {"id": LOST_RUNS["3789"]["run"]["id"] + 1, "event": "push", "status": "pending", "conclusion": None,
                 "display_title": f"Rust at {OTHER_COMMIT}"}
        self.assertFalse(self._after("3789", runs=[newer]))
        # One that GitHub gave up on by itself is not tried a third time either.
        given_up = [job for job in LOST_RUNS["3829"]["jobs"] if job["name"] == "Rust ui"]
        for attempt, reruns in ((1, True), (2, False)):
            res, calls, _ = self._run_step(RETRY, {"jobs": given_up, "runs": []}, attempt=attempt)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(any(c[-1].endswith("/rerun-failed-jobs") for c in calls), reruns)

    def test_a_run_cancelled_here_has_its_build_stopped(self):
        build = {"id": 80, "display_title": f"Qualify {COMMIT}", "status": "in_progress", "triggering_actor": {"type": "Bot"}}
        for conclusion, cancelled in (("cancelled", ["80"]), ("success", [])):
            res, calls, _ = self._run_step(CANCEL, {"tests_now": {"status": "completed", "conclusion": conclusion},
                                                    "builds": [build], "macs": []}, conclusion="cancelled", lost="[3]")
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual([c[2] for c in calls if c[:2] == ["run", "cancel"]], cancelled)

    def test_the_run_cancelled_here_gets_the_same_follow_up(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertEqual(text.count("    steps: &follow-up\n"), 1)
        freed = text.split("\n  freed:\n", 1)[1]
        self.assertIn("    needs: [free]\n    if: needs.free.outputs.run != ''\n", freed)
        self.assertTrue(freed.endswith("    steps: *follow-up\n"))
        # Both jobs name every field, and the step that frees a place keeps each.
        named = re.findall(r"(?m)^      (\w+): \$\{\{ fromJSON\(needs\.free\.outputs\.run\)\.(\w+) }}$", freed)
        self._free(self._live("3829", 9))
        self.assertEqual({field for _, field in named}, set(json.loads(self.freed["run"])))
        followed = text.split("\n  follow-up:\n", 1)[1].split("    steps:", 1)[0]
        for name, field in named:
            self.assertIn(f"      {name}: ${{{{ github.event.workflow_run.{field} ", followed)
        self.assertIn("      github.event.action == 'completed'\n", followed)


if __name__ == "__main__":
    unittest.main()
