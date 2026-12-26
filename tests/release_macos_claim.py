"""Unit tests for scripts/release-macos-claim."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

claim_mod = script_loader.load_sibling(
    ROOT / "scripts" / "release-macos-claim",
    "release_macos_claim",
    "release-macos-claim",
)
SCRIPT = ROOT / "scripts" / "release-macos-claim"


class ReleaseMacosClaimTests(unittest.TestCase):
    def test_decide_claim_handles_all_race_interleavings(self):
        # 1. Peer missing or still queued -> claim.
        self.assertEqual(claim_mod.decide_claim([], "A", "B"), "claim:no-peer")
        self.assertEqual(
            claim_mod.decide_claim(
                [
                    {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
                    {"id": 101, "name": "B", "status": "queued", "started_at": None, "steps": []},
                ],
                "A",
                "B",
            ),
            "claim:won",
        )

        # 2. Both arrive in the same second before either begins checkout:
        # lower id claims, higher yields; GitHub reports unstarted steps as pending, queued, or absent.
        for ahead in (
            [{"name": "Check out the release source", "status": "pending", "conclusion": None}],
            [{"name": "Check out the release source", "status": "queued", "conclusion": None}],
            [],
        ):
            simul = [
                {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": ahead},
                {"id": 101, "name": "B", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": ahead},
            ]
            with self.subTest(ahead=ahead):
                self.assertEqual(claim_mod.decide_claim(simul, "A", "B"), "claim:won")
                self.assertEqual(claim_mod.decide_claim(simul, "B", "A"), "yield:peer-earlier")
                # A second apart, the earlier timestamp wins regardless of job ID.
                simul[0]["started_at"] = "2026-12-26T00:00:02Z"
                self.assertEqual(claim_mod.decide_claim(simul, "A", "B"), "yield:peer-earlier")
                self.assertEqual(claim_mod.decide_claim(simul, "B", "A"), "claim:won")

        # 3. Peer already yielded (completed/success, checkout skipped) -> self must claim.
        self.assertEqual(
            claim_mod.decide_claim(
                [
                    {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
                    {
                        "id": 101,
                        "name": "B",
                        "status": "completed",
                        "conclusion": "success",
                        "started_at": "2026-12-26T00:00:02Z",
                        "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "skipped"}],
                    },
                ],
                "A",
                "B",
            ),
            "claim:won",
        )

        # 4. Peer started or finished checkout without failing -> self yields however late peer started.
        for state in (
            {"status": "in_progress", "conclusion": None},
            {"status": "completed", "conclusion": "success"},
        ):
            for checkout in (
                {"status": "in_progress", "conclusion": None},
                {"status": "completed", "conclusion": "success"},
            ):
                self.assertEqual(
                    claim_mod.decide_claim(
                        [
                            {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:05Z", "steps": []},
                            {
                                "id": 101,
                                "name": "B",
                                **state,
                                "started_at": "2026-12-26T00:00:09Z",
                                "steps": [{"name": "Check out the release source", **checkout}],
                            },
                        ],
                        "A",
                        "B",
                    ),
                    "yield:peer-started-work",
                )

        # 5. Peer failed after checkout -> self claims to recover.
        self.assertEqual(
            claim_mod.decide_claim(
                [
                    {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:05Z", "steps": []},
                    {
                        "id": 101,
                        "name": "B",
                        "status": "completed",
                        "conclusion": "failure",
                        "started_at": "2026-12-26T00:00:01Z",
                        "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "success"}],
                    },
                ],
                "A",
                "B",
            ),
            "claim:won",
        )

        # 6. Peer cancelled for want of a runner -> self claims.
        self.assertEqual(
            claim_mod.decide_claim(
                [
                    {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:15:05Z", "steps": []},
                    {"id": 101, "name": "B", "status": "completed", "conclusion": "cancelled", "started_at": "2026-12-26T00:00:01Z", "steps": []},
                ],
                "A",
                "B",
            ),
            "claim:won",
        )

    def test_decide_pre_upload_guards_duplicate_bundle_uploads(self):
        primary = "Qualify the Apple Silicon bundle (macos-15)"
        self.assertEqual(claim_mod.decide_pre_upload([]), "proceed")
        self.assertEqual(
            claim_mod.decide_pre_upload([
                {
                    "name": primary,
                    "status": "completed",
                    "conclusion": "success",
                    "steps": [{"name": "Keep the verified Apple Silicon assets", "conclusion": "success"}],
                }
            ]),
            "skip",
        )
        self.assertEqual(
            claim_mod.decide_pre_upload([
                {
                    "name": primary,
                    "status": "in_progress",
                    "conclusion": None,
                    "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "success"}],
                }
            ]),
            "wait",
        )
        # Primary yielded (skipped checkout) or failed -> fallback proceeds immediately.
        self.assertEqual(
            claim_mod.decide_pre_upload([
                {
                    "name": primary,
                    "status": "completed",
                    "conclusion": "success",
                    "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "skipped"}],
                }
            ]),
            "proceed",
        )
        self.assertEqual(
            claim_mod.decide_pre_upload([
                {
                    "name": primary,
                    "status": "completed",
                    "conclusion": "failure",
                    "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "success"}],
                }
            ]),
            "proceed",
        )

    def test_cli_writes_github_output_and_fails_open_on_missing_api(self):
        with tempfile.TemporaryDirectory(prefix="release-macos-claim-") as tmp:
            root = Path(tmp)
            jobs_file = root / "jobs.json"
            out_file = root / "github_output"
            jobs_file.write_text(
                json.dumps({
                    "jobs": [
                        {"id": 10, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
                        {"id": 20, "name": "B", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
                    ]
                }),
                encoding="utf-8",
            )
            env = {**os.environ, "GITHUB_OUTPUT": str(out_file)}
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT), "claim", "--self-job", "B", "--peer-job", "A", "--delay", "0", "--jobs-file", str(jobs_file)],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("yield:peer-earlier", res.stdout)
            self.assertEqual(out_file.read_text(encoding="utf-8").strip(), "claimed=false")

            # Missing API env fails open to claimed=true.
            out_file.write_text("", encoding="utf-8")
            env_no_gh = {k: v for k, v in env.items() if not k.startswith("GITHUB_")}
            env_no_gh["GITHUB_OUTPUT"] = str(out_file)
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT), "claim", "--self-job", "B", "--peer-job", "A", "--delay", "0"],
                env=env_no_gh,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("claim:api-error", res.stdout)
            self.assertEqual(out_file.read_text(encoding="utf-8").strip(), "claimed=true")

            # pre-upload CLI writes skip=true when primary uploaded.
            out_file.write_text("", encoding="utf-8")
            jobs_file.write_text(
                json.dumps({
                    "jobs": [
                        {
                            "name": "Qualify the Apple Silicon bundle (macos-15)",
                            "status": "completed",
                            "conclusion": "success",
                            "steps": [{"name": "Keep the verified Apple Silicon assets", "conclusion": "success"}],
                        }
                    ]
                }),
                encoding="utf-8",
            )
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT), "pre-upload", "--attempts", "1", "--interval", "0", "--jobs-file", str(jobs_file)],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out_file.read_text(encoding="utf-8").strip(), "skip=true")


if __name__ == "__main__":
    unittest.main()
