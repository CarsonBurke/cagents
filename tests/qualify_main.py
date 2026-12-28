#!/usr/bin/python3
"""Contracts for .github/workflows/qualify-main.yml."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/qualify-main.yml"
COMMIT = "a" * 40
OTHER_COMMIT = "b" * 40
ASKED = "2026-12-27T12:00:00Z"


def extract_run_block(workflow_path: Path) -> str:
    text = workflow_path.read_text(encoding="utf-8")
    match = re.search(r"(?m)^        run: \|\n((?:          .*\n|\n)+)", text)
    assert match, f"no run block found in {workflow_path}"
    lines = match.group(1).splitlines()
    return "\n".join(line[10:] if line.startswith("          ") else "" for line in lines) + "\n"


FAKE_GH = r"""#!/usr/bin/python3
import base64, json, os, subprocess, sys
from pathlib import Path
state = Path(os.environ["FAKE_GH_DIR"])
args = sys.argv[1:]
with (state / "calls.jsonl").open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")
cfg = json.loads((state / "config.json").read_text(encoding="utf-8"))
if args[0] == "api":
    headers = []
    i = 1
    while i < len(args):
        if args[i] in ("-H", "--header") and i + 1 < len(args):
            headers.append(args[i + 1].lower())
            i += 2
            continue
        i += 1
    endpoint = next(a for a in args[1:] if a.startswith("repos/"))
    if "/compare/" in endpoint:
        pair = endpoint.split("/compare/", 1)[1]
        compares = cfg.get("compares", {})
        entry = compares.get(pair, cfg.get("compare_status", "ahead"))
        if isinstance(entry, dict) and entry.get("error"):
            print(entry["error"], file=sys.stderr)
            sys.exit(1)
        if "--jq" in args:
            print(entry)
        else:
            print(json.dumps({"status": entry}))
        sys.exit(0)
    if "/contents/Cargo.toml?ref=" in endpoint:
        entry = cfg.get("cargo_toml", '[package]\nname = "cagents"\nversion = "0.2.21"\n')
        if isinstance(entry, dict) and entry.get("error"):
            print(entry["error"], file=sys.stderr)
            sys.exit(1)
        wants_raw = any(
            h.replace(" ", "") in ("accept:application/vnd.github.raw", "accept:application/vnd.github.raw+json")
            for h in headers
        )
        if wants_raw:
            print(entry, end="")
        else:
            encoded = base64.b64encode(entry.encode("utf-8")).decode("ascii")
            print(json.dumps({"encoding": "base64", "content": encoded}))
        sys.exit(0)
    if "/git/ref/tags/" in endpoint:
        tag = endpoint.split("/git/ref/tags/", 1)[1]
        tags = cfg.get("tags", {})
        if tag in tags:
            entry = tags[tag]
            if isinstance(entry, dict) and entry.get("error"):
                print(entry["error"], file=sys.stderr)
                sys.exit(1)
            if isinstance(entry, dict) and "raw" in entry:
                print(entry["raw"], end="")
                sys.exit(0)
            print(json.dumps(entry))
            sys.exit(0)
        print("gh: Not Found (HTTP 404)", file=sys.stderr)
        sys.exit(1)
    if "/artifacts?" in endpoint:
        run = int(endpoint.split("/actions/runs/", 1)[1].split("/", 1)[0])
        kept = cfg.get("kept", {}).get(str(run), ["qualified-linux-1", "qualified-release-1", "qualified-release-metadata-1"])
        if kept == "fails":
            sys.exit("gh: Bad Gateway (HTTP 502)")
        answer = {"artifacts": [{"name": name.removeprefix("expired "), "expired": name.startswith("expired ")} for name in kept]}
        sys.exit(subprocess.run(["jq", "-r", args[args.index("--jq") + 1]], input=json.dumps(answer), text=True).returncode)
    asked = endpoint.split("/actions/workflows/", 1)[-1]
    answer = None
    if asked.startswith("rust.yml/runs?branch=main&event=push&"):
        answer = [dict(zip(("head_sha", "status", "conclusion"), run)) for run in cfg["tests"]]
    if asked.startswith("rust-compile.yml/runs?branch=main&event=push&head_sha="):
        sha = asked.split("head_sha=", 1)[1].split("&", 1)[0]
        answer = [{"conclusion": cfg["compiles"][sha]}] if sha in cfg["compiles"] else []
    if answer is not None:
        sys.exit(subprocess.run(["jq", "-r", args[args.index("--jq") + 1]], input=json.dumps({"workflow_runs": answer}), text=True).returncode)
    if "/actions/workflows/release.yml/runs" in endpoint:
        print(json.dumps({"workflow_runs": cfg.get("runs", [])}))
        sys.exit(0)
if args[:2] == ["workflow", "run"]:
    sys.exit(0)
print(f"unexpected gh args: {args}", file=sys.stderr)
sys.exit(1)
"""


class QualifyMainWorkflowTests(unittest.TestCase):
    def _run_step(
        self,
        *,
        compare_status="ahead",
        compares=None,
        runs=None,
        kept=None,
        cargo_toml=None,
        tags=None,
        ended=None,
        tests=((COMMIT, "in_progress", None),),
        compiles=None,
    ):
        """Run the step for a commit whose tests started or, with `ended`, for the end of that release run."""
        script = extract_run_block(WORKFLOW)
        with tempfile.TemporaryDirectory(prefix="qualify-main-") as tmp:
            tmp_path = Path(tmp)
            gh = tmp_path / "gh"
            gh.write_text(FAKE_GH, encoding="utf-8")
            gh.chmod(0o755)
            config = {
                "compare_status": compare_status,
                "compares": compares or {},
                "runs": runs or [],
                "kept": kept or {},
                "tags": tags or {},
                "tests": tests,
                "compiles": compiles or {},
            }
            if cargo_toml is not None:
                config["cargo_toml"] = cargo_toml
            (tmp_path / "config.json").write_text(
                json.dumps(config),
                encoding="utf-8",
            )
            env = {
                **os.environ,
                "PATH": f"{tmp_path}:{os.environ['PATH']}",
                "FAKE_GH_DIR": str(tmp_path),
                "GH_TOKEN": "fixture-token",
                "COMMIT": "" if ended else COMMIT,
                "ASKED": "" if ended else ASKED,
                "ENDED": str(ended or 1),
                "REPOSITORY": "CarsonBurke/cagents",
            }
            res = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True)
            calls_file = tmp_path / "calls.jsonl"
            calls = (
                [json.loads(line) for line in calls_file.read_text(encoding="utf-8").splitlines()]
                if calls_file.exists()
                else []
            )
            return res, calls

    def test_security_and_trigger_invariants(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        # It starts beside the tests, which a tag needs as well.
        self.assertIn("workflows:\n      - Rust\n      - Release\n", text)
        for file, name in (("rust.yml", "Rust"), ("release.yml", "Release")):
            self.assertIn(f"\nname: {name}\n", "\n" + (ROOT / ".github/workflows" / file).read_text(encoding="utf-8"))
        self.assertIn("branches:\n      - main", text)
        self.assertIn("\n  group: qualify-main-${{ github.event.workflow_run.id }}-${{ github.event.action }}\n", text)
        non_comment = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("actions/checkout", non_comment)
        self.assertNotIn("secrets.", non_comment)
        self.assertNotIn("contents: write", non_comment)

    def test_starts_for_a_commit_whose_tests_start_and_the_end_of_a_run_somebody_started(self):
        condition = re.search(r"(?m)^    if: >-\n((?:      .*\n)+)", WORKFLOW.read_text(encoding="utf-8")).group(1)
        condition = " ".join(condition.split()).replace("&&", "and").replace("||", "or")
        fields = {
            "github.event.workflow_run.head_repository.id": "repository",
            "github.event.workflow_run.triggering_actor.type": "actor",
            "github.event.workflow_run.head_branch": "branch",
            "github.event.action": "action",
            "github.event.workflow_run.event": "event",
            "github.event.workflow.name": "workflow",
            "github.repository_id": "7",
        }
        for field, name in fields.items():
            condition = condition.replace(field, name)
        self.assertNotIn("github.", condition)
        testing = {"workflow": "Rust", "action": "in_progress", "event": "push", "actor": "User", "branch": "main", "repository": 7}
        chosen = testing | {"workflow": "Release", "action": "completed", "event": "workflow_dispatch"}
        for run, starts in (
            (testing, True),
            (testing | {"action": "completed"}, False),
            # One for a branch, and those from before a push started them, whose head_sha is another commit.
            (testing | {"event": "workflow_dispatch"}, False),
            (testing | {"event": "workflow_run"}, False),
            (testing | {"branch": "other"}, False),
            (testing | {"repository": 8}, False),
            (chosen, True),
            # It would otherwise compete with the run that somebody just started.
            (chosen | {"action": "in_progress"}, False),
            (chosen | {"actor": "Bot"}, False),
            (chosen | {"event": "push"}, False),
            (chosen | {"branch": "other"}, False),
            (chosen | {"repository": 8}, False),
        ):
            with self.subTest(run=run):
                self.assertEqual(eval(condition, {"__builtins__": {}}, dict(run)), starts)
        # A release run's head_sha is main's tip when it started, not what it qualified.
        for name, field in (("COMMIT", "head_sha"), ("ASKED", "run_started_at")):
            self.assertIn(f"{name}: ${{{{ github.event.workflow.name == 'Rust' && github.event.workflow_run.{field} || '' }}}}\n",
                          WORKFLOW.read_text(encoding="utf-8"))

    def test_dispatches_a_qualification_that_waits_its_turn(self):
        res, calls = self._run_step()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]],
                         [["workflow", "run", "release.yml", "-R", "CarsonBurke/cagents", "--ref", "main",
                           "-f", f"commit={COMMIT}", "-f", "verify_macos=true", "-f", "automatic=true"]])

    def test_skips_a_commit_that_is_known_not_to_compile(self):
        # The check may still go on, or have been left out for a newer commit's.
        for conclusion, dispatched in (("failure", False), ("success", True), (None, True), ("cancelled", True)):
            for ended in (None, 16):
                with self.subTest(conclusion=conclusion, ended=ended):
                    res, calls = self._run_step(compiles={COMMIT: conclusion}, ended=ended)
                    self.assertEqual(res.returncode, 0, res.stderr)
                    self.assertEqual(any(c[:2] == ["workflow", "run"] for c in calls), dispatched)

    def test_tests_that_say_again_that_they_started_build_nothing_twice(self):
        automatic = {"id": 15, "display_title": f"Qualify {COMMIT}", "status": "completed", "conclusion": "failure",
                     "created_at": "2026-12-27T12:00:09Z", "triggering_actor": {"type": "Bot"}}
        for name, run, ended, dispatched in (
            ("failed", {}, None, False),
            ("cancelled", {"conclusion": "cancelled"}, None, False),
            ("got no Mac", {"conclusion": "success"}, None, False),
            ("the tests were run again since", {"created_at": "2026-12-27T11:00:00Z"}, None, True),
            ("somebody's own", {"triggering_actor": {"type": "User"}}, None, True),
            ("made way for a run somebody chose", {"conclusion": "cancelled"}, 16, True),
        ):
            with self.subTest(name):
                res, calls = self._run_step(runs=[automatic | run], kept={"15": []}, ended=ended)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(any(c[:2] == ["workflow", "run"] for c in calls), dispatched)

    def test_skips_commit_not_on_main(self):
        res, calls = self._run_step(compare_status="diverged")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_skips_when_qualification_already_running_or_succeeded(self):
        for existing in (
            {"id": 10, "display_title": f"Qualify {COMMIT}", "status": "in_progress", "conclusion": None},
            {"id": 11, "display_title": f"Qualify {COMMIT}", "status": "queued", "conclusion": None},
            {"id": 11, "display_title": f"Qualify {COMMIT}", "status": "waiting", "conclusion": None},
            {"id": 12, "display_title": f"Qualify {COMMIT}", "status": "completed", "conclusion": "success"},
            {"id": 13, "display_title": "Release", "head_sha": COMMIT, "status": "queued", "conclusion": None},
            {"id": 14, "display_title": "Release", "head_sha": COMMIT, "status": "completed", "conclusion": "success"},
        ):
            with self.subTest(existing=existing):
                res, calls = self._run_step(runs=[existing])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_leaves_the_macs_to_a_commit_somebody_chose(self):
        run = {"id": 16, "display_title": f"Qualify {OTHER_COMMIT}", "conclusion": None}
        for actor, status, dispatched in (("User", "in_progress", False), ("User", "queued", False),
                                          ("User", "completed", True), ("Bot", "in_progress", True)):
            with self.subTest(actor=actor, status=status):
                res, calls = self._run_step(compares={f"{COMMIT}...{OTHER_COMMIT}": "behind"},
                                            runs=[run | {"status": status, "triggering_actor": {"type": actor}}])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(any(c[:2] == ["workflow", "run"] for c in calls), dispatched)

    def test_the_end_of_a_run_somebody_started_makes_up_for_the_tip_it_held_back(self):
        chosen = {"id": 16, "display_title": f"Qualify {OTHER_COMMIT}", "triggering_actor": {"type": "User"}}
        ended = chosen | {"status": "completed", "conclusion": "success"}
        still_listed = chosen | {"status": "in_progress", "conclusion": None}
        another = still_listed | {"id": 17}
        tip = {"id": 18, "display_title": f"Qualify {COMMIT}", "status": "completed", "conclusion": "success"}
        testing, waiting, failed = (COMMIT, "in_progress", None), (OTHER_COMMIT, "pending", None), (OTHER_COMMIT, "completed", "failure")
        for name, runs, tests, dispatched in (
            ("skipped", [ended], [testing], True),
            ("its tests passed", [ended], [(COMMIT, "completed", "success")], True),
            ("newer ones wait, failed or were left out", [ended], [waiting, (OTHER_COMMIT, "completed", "cancelled"), failed, testing], True),
            ("list lags", [still_listed], [testing], True),
            ("another is going", [another, ended], [testing], False),
            ("qualified already", [tip, ended], [testing], False),
            ("nothing is tested", [ended], [waiting, failed], False),
        ):
            with self.subTest(name):
                res, calls = self._run_step(ended=16, runs=runs, tests=tests,
                                            compares={f"{COMMIT}...{OTHER_COMMIT}": "behind"})
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual([c for c in calls if c[:2] == ["workflow", "run"]],
                                 [["workflow", "run", "release.yml", "-R", "CarsonBurke/cagents", "--ref", "main",
                                   "-f", f"commit={COMMIT}", "-f", "verify_macos=true", "-f", "automatic=true"]] if dispatched else [])

    def test_a_run_that_kept_no_bundle_is_no_qualification(self):
        for commit in (COMMIT, OTHER_COMMIT):
            run = {"id": 15, "display_title": f"Qualify {commit}", "status": "completed", "conclusion": "success"}
            for kept, code, dispatched in ((["qualified-linux-1", "qualified-release-metadata-1"], 0, True),
                                           (["expired qualified-release-1"], 0, True),
                                           (["qualified-release-2"], 0, False), ("fails", 1, False)):
                with self.subTest(commit=commit, kept=kept):
                    res, calls = self._run_step(runs=[run], kept={"15": kept})
                    self.assertEqual(res.returncode, code, res.stderr)
                    self.assertEqual(any(c[:2] == ["workflow", "run"] for c in calls), dispatched)

    def test_dispatches_even_if_older_run_for_other_commit_succeeded(self):
        runs = [{"id": 9, "display_title": f"Qualify {OTHER_COMMIT}", "status": "completed", "conclusion": "success"}]
        res, calls = self._run_step(
            compares={f"{COMMIT}...main": "identical", f"{COMMIT}...{OTHER_COMMIT}": "behind"},
            runs=runs,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_leaves_alone_waiting_running_or_succeeded_qualification_of_newer_commit(self):
        for newer_run in (
            {"id": 20, "display_title": f"Qualify {OTHER_COMMIT}", "status": "queued", "conclusion": None},
            {"id": 21, "display_title": f"Qualify {OTHER_COMMIT}", "status": "waiting", "conclusion": None},
            {"id": 22, "display_title": f"Qualify {OTHER_COMMIT}", "status": "pending", "conclusion": None},
            {"id": 23, "display_title": f"Qualify {OTHER_COMMIT}", "status": "requested", "conclusion": None},
            {"id": 24, "display_title": f"Qualify {OTHER_COMMIT}", "status": "in_progress", "conclusion": None},
            {"id": 25, "display_title": f"Qualify {OTHER_COMMIT}", "status": "completed", "conclusion": "success"},
            {"id": 26, "display_title": "Release", "head_sha": OTHER_COMMIT, "status": "queued", "conclusion": None},
            {"id": 27, "display_title": "Release", "head_sha": OTHER_COMMIT, "status": "completed", "conclusion": "success"},
        ):
            with self.subTest(newer_run=newer_run):
                res, calls = self._run_step(
                    compares={f"{COMMIT}...main": "ahead", f"{COMMIT}...{OTHER_COMMIT}": "ahead"},
                    runs=[newer_run],
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))
                self.assertIn(OTHER_COMMIT, res.stdout)

    def test_dispatches_when_waiting_run_is_for_older_commit_or_newer_run_failed_or_cancelled(self):
        for runs in (
            [{"id": 30, "display_title": f"Qualify {OTHER_COMMIT}", "status": "queued", "conclusion": None}],
            [{"id": 31, "display_title": "Release", "head_sha": OTHER_COMMIT, "status": "queued", "conclusion": None}],
        ):
            with self.subTest(older_waiting=runs):
                res, calls = self._run_step(
                    compares={f"{COMMIT}...main": "identical", f"{COMMIT}...{OTHER_COMMIT}": "behind"},
                    runs=runs,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                res, calls = self._run_step(
                    compares={f"{COMMIT}...main": "ahead", f"{COMMIT}...{OTHER_COMMIT}": "ahead"},
                    runs=[{"id": 32, "display_title": f"Qualify {OTHER_COMMIT}", "status": "completed", "conclusion": conclusion}],
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_deduplicates_compares_and_checks_waiting_runs_past_three_older_successes(self):
        old1, old2, old3 = "1" * 40, "2" * 40, "3" * 40
        # Duplicate succeeded runs for old1/old2 still allow checking a 3rd distinct succeeded commit,
        # and a waiting newer run listed after >3 older successes still blocks dispatch with 1 compare per SHA.
        runs = [
            {"id": 50, "display_title": f"Qualify {old1}", "status": "completed", "conclusion": "success"},
            {"id": 51, "display_title": f"Qualify {old1}", "status": "completed", "conclusion": "success"},
            {"id": 52, "display_title": f"Qualify {old2}", "status": "completed", "conclusion": "success"},
            {"id": 53, "display_title": f"Qualify {old3}", "status": "completed", "conclusion": "success"},
            {"id": 54, "display_title": f"Qualify {OTHER_COMMIT}", "status": "queued", "conclusion": None},
            {"id": 55, "display_title": f"Qualify {OTHER_COMMIT}", "status": "in_progress", "conclusion": None},
        ]
        res, calls = self._run_step(
            compares={
                f"{COMMIT}...main": "ahead",
                f"{COMMIT}...{old1}": "behind",
                f"{COMMIT}...{old2}": "behind",
                f"{COMMIT}...{old3}": "behind",
                f"{COMMIT}...{OTHER_COMMIT}": "ahead",
            },
            runs=runs,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))
        compare_calls = [c[1] for c in calls if c[0] == "api" and "/compare/" in c[1]]
        self.assertEqual(compare_calls, [
            f"repos/CarsonBurke/cagents/compare/{COMMIT}...main",
            f"repos/CarsonBurke/cagents/compare/{COMMIT}...{OTHER_COMMIT}",
        ])

        # Duplicate older successes do not crowd out the 3rd distinct succeeded newer commit.
        runs_dedup = [
            {"id": 60, "display_title": f"Qualify {old1}", "status": "completed", "conclusion": "success"},
            {"id": 61, "display_title": f"Qualify {old1}", "status": "completed", "conclusion": "success"},
            {"id": 62, "display_title": f"Qualify {old2}", "status": "completed", "conclusion": "success"},
            {"id": 63, "display_title": f"Qualify {OTHER_COMMIT}", "status": "completed", "conclusion": "success"},
        ]
        res, calls = self._run_step(
            compares={
                f"{COMMIT}...main": "ahead",
                f"{COMMIT}...{old1}": "behind",
                f"{COMMIT}...{old2}": "behind",
                f"{COMMIT}...{OTHER_COMMIT}": "ahead",
            },
            runs=runs_dedup,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))
        compare_calls = [c[1] for c in calls if c[0] == "api" and "/compare/" in c[1]]
        self.assertEqual(compare_calls.count(f"repos/CarsonBurke/cagents/compare/{COMMIT}...{old1}"), 1)

    def test_handles_non_qualify_titles_404_and_transient_compare_errors(self):
        # Non-SHA titles, null titles, Release without valid head_sha, and 404 compare answers do not block dispatch.
        runs = [
            {"id": 40, "display_title": "Other", "status": "queued", "conclusion": None},
            {"id": 41, "display_title": None, "status": "queued", "conclusion": None},
            {"id": 42, "display_title": "Release", "status": "queued", "conclusion": None},
            {"id": 43, "display_title": f"Qualify {OTHER_COMMIT}", "status": "queued", "conclusion": None},
        ]
        res, calls = self._run_step(
            compares={
                f"{COMMIT}...main": "ahead",
                f"{COMMIT}...{OTHER_COMMIT}": {"error": "gh: Not Found (HTTP 404)"},
            },
            runs=runs,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

        # Transient API errors fail closed instead of replacing a waiting run.
        res, calls = self._run_step(
            compares={
                f"{COMMIT}...main": "ahead",
                f"{COMMIT}...{OTHER_COMMIT}": {"error": "gh: Bad Gateway (HTTP 502)"},
            },
            runs=[{"id": 44, "display_title": f"Qualify {OTHER_COMMIT}", "status": "queued", "conclusion": None}],
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_skips_when_commit_version_is_already_tagged(self):
        cargo_toml = '[workspace]\nmembers = ["crates/a"]\n\n[package]\nname = "cagents"\nversion = "0.2.20"\n\n[dependencies]\nfoo = { version = "1.0.0" }\n'
        res, calls = self._run_step(
            cargo_toml=cargo_toml,
            tags={"v0.2.20": {"ref": "refs/tags/v0.2.20"}},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("already tagged (v0.2.20)", res.stdout)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))
        self.assertFalse(any("/actions/workflows/release.yml/runs" in " ".join(c) for c in calls))

    def test_dispatches_on_prefix_only_tag_match_and_fails_closed_on_tag_or_manifest_error(self):
        # GitHub's /git/ref endpoint can return a JSON array of prefix matches;
        # only an exact refs/tags/v<version> match means that version is tagged.
        res, calls = self._run_step(
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.2"\n',
            tags={"v0.2.2": [{"ref": "refs/tags/v0.2.20"}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

        # An array response that includes the exact ref skips dispatch.
        res, calls = self._run_step(
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.2"\n',
            tags={"v0.2.2": [{"ref": "refs/tags/v0.2.2"}, {"ref": "refs/tags/v0.2.20"}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Transient API error checking tag existence fails closed.
        res, calls = self._run_step(
            tags={"v0.2.21": {"error": "gh: Bad Gateway (HTTP 502)"}},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Empty, truncated, or unexpected HTTP 200 tag responses fail closed.
        for bad_tag in ({"raw": ""}, {"raw": "<html>502</html>"}, {}, None):
            with self.subTest(bad_tag=bad_tag):
                res, calls = self._run_step(tags={"v0.2.21": bad_tag})
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Cargo.toml fetch failure or invalid/duplicate version fails closed.
        for bad_manifest in (
            {"error": "gh: Bad Gateway (HTTP 502)"},
            '[package]\nname = "cagents"\nversion = "0.2.21-rc.1"\n',
            '[package]\nname = "cagents"\nversion = "0.2.21"\nversion = "0.2.22"\n',
        ):
            with self.subTest(bad_manifest=bad_manifest):
                res, calls = self._run_step(cargo_toml=bad_manifest)
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))


if __name__ == "__main__":
    unittest.main()
