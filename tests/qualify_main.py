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
        display_title: str,
        *,
        compare_status="ahead",
        compares=None,
        runs=None,
        kept=None,
        cargo_toml=None,
        tags=None,
    ):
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
                "DISPLAY_TITLE": display_title,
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
        self.assertIn("workflows:\n      - Rust", text)
        self.assertIn("branches:\n      - main", text)
        self.assertIn("github.event.workflow_run.conclusion == 'success'", text)
        self.assertIn("github.event.workflow_run.head_branch == 'main'", text)
        self.assertIn("github.event.workflow_run.head_repository.id == github.repository_id", text)
        self.assertIn("github.event.workflow_run.event == 'workflow_run'", text)
        self.assertIn("github.event.workflow_run.display_title", text)
        non_comment = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("workflow_run.head_sha", non_comment)
        self.assertIsNone(re.search(r"\$\{\{[^}]*head_sha", non_comment))
        self.assertNotIn("actions/checkout", non_comment)
        self.assertNotIn("secrets.", non_comment)
        self.assertNotIn("contents: write", non_comment)

    def test_dispatches_release_for_plain_and_warning_passing_rust_titles(self):
        for title in (f"Rust at {COMMIT}", f"Rust at {COMMIT}, where it compiles"):
            with self.subTest(title=title):
                res, calls = self._run_step(title)
                self.assertEqual(res.returncode, 0, res.stderr)
                dispatches = [c for c in calls if c[:2] == ["workflow", "run"]]
                self.assertEqual(
                    dispatches,
                    [["workflow", "run", "release.yml", "-R", "CarsonBurke/cagents",
                      "--ref", "main", "-f", f"commit={COMMIT}", "-f", "verify_macos=true"]],
                )

    def test_ignores_branch_dispatch_titles(self):
        res, calls = self._run_step('Rust in {"cli": "place-1"}')
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(calls, [])

    def test_skips_commit_not_on_main(self):
        res, calls = self._run_step(f"Rust at {COMMIT}", compare_status="diverged")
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
                res, calls = self._run_step(f"Rust at {COMMIT}", runs=[existing])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

    def test_a_run_that_kept_no_bundle_is_no_qualification(self):
        for commit in (COMMIT, OTHER_COMMIT):
            run = {"id": 15, "display_title": f"Qualify {commit}", "status": "completed", "conclusion": "success"}
            for kept, code, dispatched in ((["qualified-linux-1", "qualified-release-metadata-1"], 0, True),
                                           (["expired qualified-release-1"], 0, True),
                                           (["qualified-release-2"], 0, False), ("fails", 1, False)):
                with self.subTest(commit=commit, kept=kept):
                    res, calls = self._run_step(f"Rust at {COMMIT}", runs=[run], kept={"15": kept})
                    self.assertEqual(res.returncode, code, res.stderr)
                    self.assertEqual(any(c[:2] == ["workflow", "run"] for c in calls), dispatched)

    def test_dispatches_even_if_older_run_for_other_commit_succeeded(self):
        runs = [{"id": 9, "display_title": f"Qualify {OTHER_COMMIT}", "status": "completed", "conclusion": "success"}]
        res, calls = self._run_step(
            f"Rust at {COMMIT}",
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
                    f"Rust at {COMMIT}",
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
                    f"Rust at {COMMIT}",
                    compares={f"{COMMIT}...main": "identical", f"{COMMIT}...{OTHER_COMMIT}": "behind"},
                    runs=runs,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                res, calls = self._run_step(
                    f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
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
            f"Rust at {COMMIT}",
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.2"\n',
            tags={"v0.2.2": [{"ref": "refs/tags/v0.2.20"}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(c[:2] == ["workflow", "run"] for c in calls))

        # An array response that includes the exact ref skips dispatch.
        res, calls = self._run_step(
            f"Rust at {COMMIT}",
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.2"\n',
            tags={"v0.2.2": [{"ref": "refs/tags/v0.2.2"}, {"ref": "refs/tags/v0.2.20"}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Transient API error checking tag existence fails closed.
        res, calls = self._run_step(
            f"Rust at {COMMIT}",
            tags={"v0.2.21": {"error": "gh: Bad Gateway (HTTP 502)"}},
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Empty, truncated, or unexpected HTTP 200 tag responses fail closed.
        for bad_tag in ({"raw": ""}, {"raw": "<html>502</html>"}, {}, None):
            with self.subTest(bad_tag=bad_tag):
                res, calls = self._run_step(f"Rust at {COMMIT}", tags={"v0.2.21": bad_tag})
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))

        # Cargo.toml fetch failure or invalid/duplicate version fails closed.
        for bad_manifest in (
            {"error": "gh: Bad Gateway (HTTP 502)"},
            '[package]\nname = "cagents"\nversion = "0.2.21-rc.1"\n',
            '[package]\nname = "cagents"\nversion = "0.2.21"\nversion = "0.2.22"\n',
        ):
            with self.subTest(bad_manifest=bad_manifest):
                res, calls = self._run_step(f"Rust at {COMMIT}", cargo_toml=bad_manifest)
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(any(c[:2] == ["workflow", "run"] for c in calls))


if __name__ == "__main__":
    unittest.main()
