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
import json, os, sys
from pathlib import Path
state = Path(os.environ["FAKE_GH_DIR"])
args = sys.argv[1:]
with (state / "calls.jsonl").open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")
cfg = json.loads((state / "config.json").read_text(encoding="utf-8"))
if args[0] == "api":
    if "--method" in args and "POST" in args and args[-1].endswith("/rerun-failed-jobs"):
        sys.exit(0)
    endpoint = args[-1]
    if "/jobs?" in endpoint:
        print(json.dumps({"jobs": cfg.get("jobs", [])}))
        sys.exit(0)
    if "/actions/workflows/release.yml/runs" in endpoint:
        print(json.dumps({"workflow_runs": cfg.get("runs", [])}))
        sys.exit(0)
print(f"unexpected gh args: {args}", file=sys.stderr)
sys.exit(1)
"""


class RetryMacosQualifyWorkflowTests(unittest.TestCase):
    def _run_step(self, jobs, *, runs=None, run_id=100, attempt=1, title=f"Qualify {COMMIT}"):
        script = extract_run_block(WORKFLOW)
        with tempfile.TemporaryDirectory(prefix="retry-macos-") as tmp:
            tmp_path = Path(tmp)
            gh = tmp_path / "gh"
            gh.write_text(FAKE_GH, encoding="utf-8")
            gh.chmod(0o755)
            (tmp_path / "config.json").write_text(
                json.dumps({"jobs": jobs, "runs": runs or []}),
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


if __name__ == "__main__":
    unittest.main()
