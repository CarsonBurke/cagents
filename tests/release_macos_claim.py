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


def _artifact(
    name: str,
    created_at: str,
    run_id: object,
    *,
    expired: bool = False,
    branch: str = "main",
    repo_id: int = 100,
    head_repo_id: int = 100,
) -> dict:
    return {
        "name": name,
        "created_at": created_at,
        "expired": expired,
        "workflow_run": {
            "id": run_id,
            "head_branch": branch,
            "repository_id": repo_id,
            "head_repository_id": head_repo_id,
        },
    }


def _run(event: str = "workflow_dispatch", path: str = ".github/workflows/release.yml@main") -> dict:
    return {"event": event, "path": path}


class ReleaseMacosClaimTests(unittest.TestCase):
    def test_parse_shard_job_matches_only_wave1_shards(self):
        self.assertEqual(
            claim_mod.parse_shard_job("Build Apple Silicon shard (ui, macos-15)"),
            ("ui", "macos-15"),
        )
        self.assertEqual(
            claim_mod.parse_shard_job("Build Apple Silicon shard (core, macos-26)"),
            ("core", "macos-26"),
        )
        # Wave-2 retries and bundle packaging jobs must race immediately without a grace wait.
        for non_wave1 in (
            "Build Apple Silicon shard (ui retry, macos-15)",
            "Build Apple Silicon shard (core retry, macos-26)",
            "Qualify the Apple Silicon bundle (macos-15)",
            "Qualify the Apple Silicon bundle (macos-26)",
            "A",
        ):
            self.assertIsNone(claim_mod.parse_shard_job(non_wave1), non_wave1)

    def test_choose_preferred_runner_selects_newest_valid_main_warm_base(self):
        now = claim_mod._parse_timestamp("2026-12-26T12:00:00Z")
        responses = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                "artifacts": [
                    # Newer fork / non-main / expired / bool-id / wrong-event artifacts are ignored.
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:58:00Z", True),
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:55:00Z", 901, head_repo_id=999),
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:50:00Z", 902, branch="other"),
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:45:00Z", 903, expired=True),
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:40:00Z", 904),  # push event
                    _artifact("release-warm-macos-15-ui", "2026-12-26T11:35:00Z", 905),  # other workflow
                    _artifact("release-warm-macos-15-ui", "2026-12-26T09:06:18Z", 101),  # valid!
                ]
            },
            "actions/artifacts?per_page=20&name=release-warm-macos-26-ui": {
                "artifacts": [
                    _artifact("release-warm-macos-26-ui", "2026-12-26T10:55:34Z", 102),  # valid & newer!
                ]
            },
            "actions/runs/904": _run(event="push"),
            "actions/runs/905": _run(path=".github/workflows/rust.yml@main"),
            "actions/runs/101": _run(),
            "actions/runs/102": _run(),
        }
        winner, detail = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), responses.get, now=now
        )
        self.assertEqual(winner, "macos-26")
        self.assertIn("macos-15=2026-12-26T09:06:18Z run 101", detail)
        self.assertIn("macos-26=2026-12-26T10:55:34Z run 102", detail)

        # Artifacts older than 24h are ignored for renewing runs, but accepted when max_age_hours=None.
        stale_responses = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                "artifacts": [_artifact("release-warm-macos-15-ui", "2026-12-25T11:00:00Z", 201)]
            },
            "actions/artifacts?per_page=20&name=release-warm-macos-26-ui": {"artifacts": []},
            "actions/runs/201": _run(),
        }
        winner, _ = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), stale_responses.get, now=now
        )
        self.assertIsNone(winner)
        winner_push, _ = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), stale_responses.get, now=now, max_age_hours=None
        )
        self.assertEqual(winner_push, "macos-15")

        # Only one image has a valid warm artifact -> prefer that image.
        single = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-core": {
                "artifacts": [_artifact("release-warm-macos-15-core", "2026-12-26T10:00:00Z", 301)]
            },
            "actions/artifacts?per_page=20&name=release-warm-macos-26-core": {"artifacts": []},
            "actions/runs/301": _run(),
        }
        winner, _ = claim_mod.choose_preferred_runner(
            "core", ("macos-15", "macos-26"), single.get, now=now
        )
        self.assertEqual(winner, "macos-15")

        # Exact timestamp tie -> no preference (immediate race); also verifies run_cache reuse.
        calls: list[str] = []
        tie = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                "artifacts": [_artifact("release-warm-macos-15-ui", "2026-12-26T10:00:00Z", 401)]
            },
            "actions/artifacts?per_page=20&name=release-warm-macos-26-ui": {
                "artifacts": [_artifact("release-warm-macos-26-ui", "2026-12-26T10:00:00Z", 401)]
            },
            "actions/runs/401": _run(),
        }

        def counting_read(path: str) -> dict | None:
            calls.append(path)
            return tie.get(path)

        winner, detail = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), counting_read, now=now
        )
        self.assertIsNone(winner)
        self.assertIn("tie", detail)
        self.assertEqual(calls.count("actions/runs/401"), 1)

        # Partial API failure (missing artifact response or missing run response) fails open to None.
        partial = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                "artifacts": [_artifact("release-warm-macos-15-ui", "2026-12-26T08:00:00Z", 501)]
            },
            "actions/runs/501": _run(),
        }
        winner, detail = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), partial.get, now=now
        )
        self.assertIsNone(winner)
        self.assertIn("artifact lookup failed", detail)

        missing_run = {
            "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                "artifacts": [_artifact("release-warm-macos-15-ui", "2026-12-26T08:00:00Z", 601)]
            },
            "actions/artifacts?per_page=20&name=release-warm-macos-26-ui": {"artifacts": []},
        }
        winner, detail = claim_mod.choose_preferred_runner(
            "ui", ("macos-15", "macos-26"), missing_run.get, now=now
        )
        self.assertIsNone(winner)
        self.assertIn("run lookup failed for 601", detail)

    def test_resolve_preferred_for_jobs_overrides_and_offline_guards(self):
        j15 = "Build Apple Silicon shard (ui, macos-15)"
        j26 = "Build Apple Silicon shard (ui, macos-26)"
        self.assertEqual(
            claim_mod.resolve_preferred_for_jobs(j15, j26, override="macos-15")[0], "self"
        )
        self.assertEqual(
            claim_mod.resolve_preferred_for_jobs(j15, j26, override="macos-26")[0], "peer"
        )
        self.assertIsNone(
            claim_mod.resolve_preferred_for_jobs(j15, j26, override="none")[0]
        )
        self.assertIsNone(
            claim_mod.resolve_preferred_for_jobs(j15, j26, override="macos-99")[0]
        )
        self.assertEqual(
            claim_mod.resolve_preferred_for_jobs(j15, j26, offline=True),
            (None, "offline jobs-file without artifacts-file"),
        )
        self.assertEqual(
            claim_mod.resolve_preferred_for_jobs(j15, j26, artifacts_file="/nonexistent/path.json"),
            (None, "artifacts fixture unreadable"),
        )
        old_repo = os.environ.pop("GITHUB_REPOSITORY", None)
        try:
            self.assertEqual(
                claim_mod.resolve_preferred_for_jobs(j15, j26),
                (None, "GITHUB_REPOSITORY unset"),
            )
        finally:
            if old_repo is not None:
                os.environ["GITHUB_REPOSITORY"] = old_repo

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

    def test_decide_claim_with_warm_base_preference(self):
        j15 = "Build Apple Silicon shard (ui, macos-15)"
        j26 = "Build Apple Silicon shard (ui, macos-26)"

        # Run #83 scenario: non-preferred macos-26 starts first while preferred macos-15 is queued.
        queued = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T04:58:23Z", "steps": []},
            {"id": 2, "name": j15, "status": "queued", "started_at": None, "steps": []},
        ]
        self.assertEqual(
            claim_mod.decide_claim(queued, j26, j15, preferred="peer", grace_elapsed=False),
            "wait:peer-preferred",
        )
        # Once the grace window elapses with preferred still queued, non-preferred steps in.
        self.assertEqual(
            claim_mod.decide_claim(queued, j26, j15, preferred="peer", grace_elapsed=True),
            "claim:preferred-grace-elapsed",
        )

        # 8 seconds later, preferred macos-15 arrives: macos-15 claims immediately, while
        # macos-26 confirms checkout (or recovers if macos-15 unexpectedly yields/crashes).
        arrived = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T04:58:23Z", "steps": []},
            {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T04:58:31Z", "steps": []},
        ]
        self.assertEqual(
            claim_mod.decide_claim(arrived, j15, j26, preferred="self"),
            "claim:preferred",
        )
        self.assertEqual(
            claim_mod.decide_claim(arrived, j26, j15, preferred="peer", confirm_elapsed=False),
            "wait:peer-confirming",
        )
        # On confirm_elapsed (e.g. opposite preferences or preferred hung >90s in setup),
        # tie-break deterministically by started_at/id so exactly one twin claims (no dual-yield).
        self.assertEqual(
            claim_mod.decide_claim(arrived, j26, j15, preferred="peer", confirm_elapsed=True),
            "claim:confirm-elapsed",
        )
        self.assertEqual(
            claim_mod.decide_claim(arrived, j15, j26, preferred="peer", confirm_elapsed=True),
            "yield:peer-earlier",
        )

        # If preferred macos-15 ends without starting checkout (e.g. cancelled or asymmetric
        # fallback yield), non-preferred macos-26 claims immediately instead of dual-yielding.
        peer_ended = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T04:58:23Z", "steps": []},
            {
                "id": 2,
                "name": j15,
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-12-26T04:58:31Z",
                "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "skipped"}],
            },
        ]
        self.assertEqual(
            claim_mod.decide_claim(peer_ended, j26, j15, preferred="peer", grace_elapsed=False),
            "claim:peer-completed",
        )

        # Buzzer zone: preferred arrives >= grace - buzzer_margin (150s) after non-preferred.
        # Non-preferred yields immediately; both preferred="self" AND preferred=None (e.g.
        # 24h boundary cliff or transient artifact failure on P) enter wait:peer-settling
        # instead of yielding immediately, preventing dual-yield.
        buzzer = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
            {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:02:50Z", "steps": []},
        ]
        self.assertEqual(
            claim_mod.decide_claim(buzzer, j15, j26, preferred="self", grace_seconds=180.0, buzzer_margin=30.0),
            "wait:peer-settling",
        )
        self.assertEqual(
            claim_mod.decide_claim(buzzer, j15, j26, preferred=None, grace_seconds=180.0, buzzer_margin=30.0),
            "wait:peer-settling",
        )
        self.assertEqual(
            claim_mod.decide_claim(buzzer, j26, j15, preferred="peer", grace_seconds=180.0, buzzer_margin=30.0),
            "yield:peer-preferred",
        )

        # Once non-preferred already started checkout after grace elapsed, even preferred yields.
        took_over = [
            {
                "id": 1,
                "name": j26,
                "status": "in_progress",
                "started_at": "2026-12-26T05:00:00Z",
                "steps": [{"name": "Check out the release source", "status": "in_progress", "conclusion": None}],
            },
            {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:03:05Z", "steps": []},
        ]
        self.assertEqual(
            claim_mod.decide_claim(took_over, j15, j26, preferred="self"),
            "yield:peer-started-work",
        )
        self.assertEqual(
            claim_mod.decide_claim(took_over, j15, j26, preferred=None),
            "yield:peer-started-work",
        )

    def test_run_claim_loop_waits_and_resolves_across_polls(self):
        j15 = "Build Apple Silicon shard (ui, macos-15)"
        j26 = "Build Apple Silicon shard (ui, macos-26)"

        # Case 1: Non-preferred retries a transient API None even on poll #1, waits while
        # preferred is queued, retries another None mid-wait, sees preferred arrive, then
        # yields once preferred starts checkout.
        clock = [0.0]
        sleeps = []

        def fake_sleep(dt: float) -> None:
            sleeps.append(dt)
            clock[0] += dt

        snapshots = iter([
            None,  # poll #1 transient API glitch -> must retry, not skip grace window!
            [
                {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
                {"id": 2, "name": j15, "status": "queued", "started_at": None, "steps": []},
            ],
            None,  # mid-wait API glitch -> must retry
            [
                {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
                {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:00:10Z", "steps": []},
            ],
            [
                {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
                {
                    "id": 2,
                    "name": j15,
                    "status": "in_progress",
                    "started_at": "2026-12-26T05:00:10Z",
                    "steps": [{"name": "Check out the release source", "status": "in_progress", "conclusion": None}],
                },
            ],
        ])
        decision = claim_mod.run_claim_loop(
            lambda: next(snapshots),
            j26,
            j15,
            preferred="peer",
            delay=2.0,
            grace_seconds=180.0,
            poll_interval=15.0,
            settle_interval=5.0,
            sleep_fn=fake_sleep,
            monotonic_fn=lambda: clock[0],
        )
        self.assertEqual(decision, "yield:peer-started-work")
        self.assertEqual(sleeps, [2.0, 15.0, 15.0, 15.0, 5.0])

        # Case 2: Preferred never arrives -> non-preferred claims right when grace elapses.
        clock2 = [0.0]
        sleeps2 = []

        def fake_sleep2(dt: float) -> None:
            sleeps2.append(dt)
            clock2[0] += dt

        always_queued = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
            {"id": 2, "name": j15, "status": "queued", "started_at": None, "steps": []},
        ]
        decision2 = claim_mod.run_claim_loop(
            lambda: always_queued,
            j26,
            j15,
            preferred="peer",
            delay=2.0,
            grace_seconds=35.0,
            poll_interval=15.0,
            sleep_fn=fake_sleep2,
            monotonic_fn=lambda: clock2[0],
        )
        self.assertEqual(decision2, "claim:preferred-grace-elapsed")
        self.assertEqual(sleeps2, [2.0, 15.0, 15.0, 3.0])

        # Case 3: Buzzer-zone asymmetric preference (N="peer" yields, P=None settles then claims).
        clock3 = [0.0]
        buzzer_snaps = iter([
            [
                {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
                {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:02:55Z", "steps": []},
            ],
            [
                {
                    "id": 1,
                    "name": j26,
                    "status": "completed",
                    "conclusion": "success",
                    "started_at": "2026-12-26T05:00:00Z",
                    "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "skipped"}],
                },
                {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:02:55Z", "steps": []},
            ],
        ])
        decision3 = claim_mod.run_claim_loop(
            lambda: next(buzzer_snaps),
            j15,
            j26,
            preferred=None,
            delay=0.0,
            grace_seconds=180.0,
            buzzer_margin=30.0,
            settle_seconds=30.0,
            settle_interval=5.0,
            sleep_fn=lambda dt: clock3.__setitem__(0, clock3[0] + dt),
            monotonic_fn=lambda: clock3[0],
        )
        self.assertEqual(decision3, "claim:won")
        self.assertEqual(clock3[0], 5.0)

        # Case 4: Settle timeout exhaustion claims (claim:preferred for self, claim:won for None).
        stuck_buzzer = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
            {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:02:55Z", "steps": []},
        ]
        for pref, expected in (("self", "claim:preferred"), (None, "claim:won")):
            c = [0.0]
            res = claim_mod.run_claim_loop(
                lambda: stuck_buzzer,
                j15,
                j26,
                preferred=pref,
                delay=0.0,
                grace_seconds=180.0,
                buzzer_margin=30.0,
                settle_seconds=10.0,
                settle_interval=5.0,
                sleep_fn=lambda dt, c=c: c.__setitem__(0, c[0] + dt),
                monotonic_fn=lambda c=c: c[0],
            )
            self.assertEqual(res, expected)
            self.assertEqual(c[0], 10.0)

        # Case 5: Confirm timeout exhaustion breaks opposite-preference deadlock deterministically.
        stuck_early = [
            {"id": 1, "name": j26, "status": "in_progress", "started_at": "2026-12-26T05:00:00Z", "steps": []},
            {"id": 2, "name": j15, "status": "in_progress", "started_at": "2026-12-26T05:00:10Z", "steps": []},
        ]
        c_early = [0.0]
        self.assertEqual(
            claim_mod.run_claim_loop(
                lambda: stuck_early,
                j26,
                j15,
                preferred="peer",
                delay=0.0,
                confirm_seconds=10.0,
                settle_interval=5.0,
                sleep_fn=lambda dt: c_early.__setitem__(0, c_early[0] + dt),
                monotonic_fn=lambda: c_early[0],
            ),
            "claim:confirm-elapsed",
        )
        c_late = [0.0]
        self.assertEqual(
            claim_mod.run_claim_loop(
                lambda: stuck_early,
                j15,
                j26,
                preferred="peer",
                delay=0.0,
                confirm_seconds=10.0,
                settle_interval=5.0,
                sleep_fn=lambda dt: c_late.__setitem__(0, c_late[0] + dt),
                monotonic_fn=lambda: c_late[0],
            ),
            "yield:peer-earlier",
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
            artifacts_file = root / "artifacts.json"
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

            # Non-dict jobs file fails open cleanly without crashing.
            bad_jobs = root / "bad-jobs.json"
            bad_jobs.write_text("[]", encoding="utf-8")
            out_file.write_text("", encoding="utf-8")
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT), "claim", "--self-job", "B", "--peer-job", "A", "--delay", "0", "--jobs-file", str(bad_jobs)],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("claim:api-error", res.stdout)
            self.assertEqual(out_file.read_text(encoding="utf-8").strip(), "claimed=true")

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

            # Wave-1 shard CLI reads warm artifacts fixture and claims for preferred twin
            # even when non-preferred started 8s earlier (Run #83 scenario).
            j15 = "Build Apple Silicon shard (ui, macos-15)"
            j26 = "Build Apple Silicon shard (ui, macos-26)"
            now_iso = claim_mod.datetime.now(claim_mod.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
            jobs_file.write_text(
                json.dumps({
                    "jobs": [
                        {"id": 10, "name": j26, "status": "in_progress", "started_at": "2026-12-26T04:58:23Z", "steps": []},
                        {"id": 20, "name": j15, "status": "in_progress", "started_at": "2026-12-26T04:58:31Z", "steps": []},
                    ]
                }),
                encoding="utf-8",
            )
            artifacts_file.write_text(
                json.dumps({
                    "actions/artifacts?per_page=20&name=release-warm-macos-15-ui": {
                        "artifacts": [_artifact("release-warm-macos-15-ui", now_iso, 701)]
                    },
                    "actions/artifacts?per_page=20&name=release-warm-macos-26-ui": {"artifacts": []},
                    "actions/runs/701": _run(),
                }),
                encoding="utf-8",
            )
            out_file.write_text("", encoding="utf-8")
            res = subprocess.run(
                [
                    sys.executable, "-I", "-B", str(SCRIPT), "claim",
                    "--self-job", j15, "--peer-job", j26,
                    "--delay", "0", "--jobs-file", str(jobs_file),
                    "--artifacts-file", str(artifacts_file),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("Warm base preference: ui -> macos-15", res.stdout)
            self.assertIn("claim:preferred", res.stdout)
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
