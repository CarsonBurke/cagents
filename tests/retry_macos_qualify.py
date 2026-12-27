#!/usr/bin/python3
"""Contracts for .github/workflows/retry-macos-qualify.yml."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/retry-macos-qualify.yml"
COMMIT = "c" * 40


def extract_run_block(workflow_path: Path) -> str:
    text = workflow_path.read_text(encoding="utf-8")
    match = re.search(r"(?m)^        run: \|\n((?:          .*\n|\n)+)", text)
    assert match, f"no run block found in {workflow_path}"
    lines = match.group(1).splitlines()
    return "\n".join(line[10:] if line.startswith("          ") else "" for line in lines) + "\n"


FAKE_GH = r"""#!/usr/bin/python3
import base64, json, os, sys
from pathlib import Path
state = Path(os.environ["FAKE_GH_DIR"])
args = sys.argv[1:]
with (state / "calls.jsonl").open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")
cfg = json.loads((state / "config.json").read_text(encoding="utf-8"))
if args[0] == "api":
    if "--method" in args and "POST" in args and args[-1].endswith("/rerun-failed-jobs"):
        sys.exit(0)
    headers = []
    i = 1
    while i < len(args):
        if args[i] in ("-H", "--header") and i + 1 < len(args):
            headers.append(args[i + 1].lower())
            i += 2
            continue
        i += 1
    endpoint = next(a for a in args[1:] if a.startswith("repos/"))
    if "/jobs?" in endpoint:
        print(json.dumps({"jobs": cfg.get("jobs", [])}))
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
    if "/actions/workflows/release.yml/runs" in endpoint:
        print(json.dumps({"workflow_runs": cfg.get("runs", [])}))
        sys.exit(0)
print(f"unexpected gh args: {args}", file=sys.stderr)
sys.exit(1)
"""


class RetryMacosQualifyWorkflowTests(unittest.TestCase):
    def _run_step(
        self,
        jobs,
        *,
        runs=None,
        run_id=100,
        attempt=1,
        title=f"Qualify {COMMIT}",
        head_sha=COMMIT,
        cargo_toml=None,
        tags=None,
    ):
        script = extract_run_block(WORKFLOW)
        with tempfile.TemporaryDirectory(prefix="retry-macos-") as tmp:
            tmp_path = Path(tmp)
            gh = tmp_path / "gh"
            gh.write_text(FAKE_GH, encoding="utf-8")
            gh.chmod(0o755)
            config = {"jobs": jobs, "runs": runs or [], "tags": tags or {}}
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
                "RUN_ID": str(run_id),
                "RUN_ATTEMPT": str(attempt),
                "DISPLAY_TITLE": title,
                "HEAD_SHA": head_sha,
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

    @staticmethod
    def _retried(calls) -> bool:
        return any(c[-1].endswith("/rerun-failed-jobs") for c in calls)

    def test_security_and_trigger_invariants(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertIn("workflows:\n      - Release", text)
        self.assertIn("branches:\n      - main", text)
        self.assertIn("github.event.workflow_run.event == 'workflow_dispatch'", text)
        self.assertIn("github.event.workflow_run.head_branch == 'main'", text)
        self.assertIn("github.event.workflow_run.head_repository.id == github.repository_id", text)
        self.assertIn("github.event.workflow_run.conclusion == 'failure'", text)
        self.assertIn("github.event.workflow_run.run_attempt < 3", text)
        non_comment = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("actions/checkout", non_comment)
        self.assertNotIn("secrets.", non_comment)
        self.assertNotIn("contents: write", non_comment)

    def test_retries_when_linux_passed_and_macos_had_no_runner(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Build Apple Silicon shard (ui)", "conclusion": "cancelled", "steps": [{"name": "a"}]},
            {"name": "Build Apple Silicon shard (core)", "conclusion": "cancelled", "steps": []},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "cancelled", "steps": []},
            {"name": "Qualify the Apple Silicon bundle (fallback)", "conclusion": "cancelled", "steps": []},
        ]
        res, calls = self._run_step(jobs)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self._retried(calls))

    def test_does_not_retry_real_macos_build_failure(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Build Apple Silicon shard (core)", "conclusion": "failure", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "skipped", "steps": []},
            {"name": "Qualify the Apple Silicon bundle (fallback)", "conclusion": "skipped", "steps": []},
        ]
        res, calls = self._run_step(jobs)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(self._retried(calls))

    def test_does_not_retry_when_linux_was_cancelled_manually(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "cancelled", "steps": [{"name": "a"}]},
            {"name": "Build Apple Silicon shard (core)", "conclusion": "cancelled", "steps": []},
        ]
        res, calls = self._run_step(jobs)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(self._retried(calls))

    def test_does_not_retry_when_fallback_succeeded(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle (macos-15)", "conclusion": "cancelled", "steps": []},
            {
                "name": "Qualify the Apple Silicon bundle (macos-26)",
                "conclusion": "success",
                "steps": [{"name": "Keep the verified Apple Silicon assets", "conclusion": "success"}],
            },
        ]
        res, calls = self._run_step(jobs)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(self._retried(calls))

    def test_retries_when_packaging_twin_only_yielded_and_other_was_unacquired(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Build Apple Silicon shard (ui, macos-15)", "conclusion": "cancelled", "steps": []},
            {"name": "Build Apple Silicon shard (ui, macos-26)", "conclusion": "cancelled", "steps": []},
            {
                "name": "Qualify the Apple Silicon bundle (macos-26)",
                "conclusion": "success",
                "steps": [{"name": "Claim Apple Silicon job", "conclusion": "success"}],
            },
        ]
        res, calls = self._run_step(jobs)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self._retried(calls))

    def test_does_not_retry_when_newer_qualification_is_active_or_succeeded(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "cancelled", "steps": []},
            {"name": "Qualify the Apple Silicon bundle (fallback)", "conclusion": "cancelled", "steps": []},
            {"name": "Compress the files updates fetch", "conclusion": "success", "steps": [{"name": "a"}]},
        ]
        for newer in (
            {"id": 101, "status": "in_progress", "conclusion": None},
            {"id": 101, "status": "waiting", "conclusion": None},
            {"id": 101, "status": "pending", "conclusion": None},
            {"id": 102, "status": "completed", "conclusion": "success"},
        ):
            with self.subTest(newer=newer):
                res, calls = self._run_step(jobs, runs=[newer])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(self._retried(calls))

    def test_ignores_unexpected_display_title(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "cancelled", "steps": []},
        ]
        res, calls = self._run_step(jobs, title="Release v0.2.20")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(calls, [])

    def test_does_not_retry_when_commit_version_is_already_tagged(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "cancelled", "steps": []},
        ]
        # Qualify <COMMIT> must read Cargo.toml at COMMIT even when HEAD_SHA differs.
        newer_head = "e" * 40
        res, calls = self._run_step(
            jobs,
            head_sha=newer_head,
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.20"\n',
            tags={"v0.2.20": {"ref": "refs/tags/v0.2.20"}},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("already tagged (v0.2.20)", res.stdout)
        self.assertTrue(any(f"Cargo.toml?ref={COMMIT}" in " ".join(c) for c in calls))
        self.assertFalse(any(f"Cargo.toml?ref={newer_head}" in " ".join(c) for c in calls))
        self.assertFalse(self._retried(calls))

        # Manual "Release" dispatch uses HEAD_SHA and also skips when tagged.
        manual_sha = "d" * 40
        res, calls = self._run_step(
            jobs,
            title="Release",
            head_sha=manual_sha,
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.20"\n',
            tags={"v0.2.20": {"ref": "refs/tags/v0.2.20"}},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(any(f"Cargo.toml?ref={manual_sha}" in " ".join(c) for c in calls))
        self.assertFalse(self._retried(calls))

        # Manual "Release" with missing/invalid HEAD_SHA is ignored cleanly.
        res, calls = self._run_step(jobs, title="Release", head_sha="not-a-sha")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(calls, [])

    def test_retries_on_prefix_only_tag_match_and_fails_closed_on_tag_or_manifest_error(self):
        jobs = [
            {"name": "Qualify the Linux bundle", "conclusion": "success", "steps": [{"name": "a"}]},
            {"name": "Qualify the Apple Silicon bundle", "conclusion": "cancelled", "steps": []},
        ]
        res, calls = self._run_step(
            jobs,
            cargo_toml='[package]\nname = "cagents"\nversion = "0.2.2"\n',
            tags={"v0.2.2": [{"ref": "refs/tags/v0.2.20"}]},
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(self._retried(calls))

        for bad_tag in (
            {"error": "gh: Bad Gateway (HTTP 502)"},
            {"raw": ""},
            {"raw": "<html>502</html>"},
            {},
            None,
        ):
            with self.subTest(bad_tag=bad_tag):
                res, calls = self._run_step(jobs, tags={"v0.2.21": bad_tag})
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(self._retried(calls))

        for bad_manifest in (
            {"error": "gh: Bad Gateway (HTTP 502)"},
            '[package]\nname = "cagents"\nversion = "0.2.21-rc.1"\n',
        ):
            with self.subTest(bad_manifest=bad_manifest):
                res, calls = self._run_step(jobs, cargo_toml=bad_manifest)
                self.assertNotEqual(res.returncode, 0)
                self.assertFalse(self._retried(calls))


if __name__ == "__main__":
    unittest.main()
