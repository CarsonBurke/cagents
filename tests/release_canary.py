#!/usr/bin/python3
"""Contracts for scripts/release-canary and .github/workflows/release-canary.yml."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402

canary = script_loader.load_sibling(ROOT / "scripts/script-contracts", "release_canary", "release-canary")
WORKFLOW = ROOT / ".github/workflows/release-canary.yml"
REHEARSE = ROOT / "scripts/rehearse-update"


class SelectFromVersionTests(unittest.TestCase):
    def _release(self, tag, *, draft=False, prerelease=False, macos=True, linux=True):
        version = tag.removeprefix("v")
        assets = []
        if linux:
            assets += [
                {"name": f"cagents-{version}-x86_64-unknown-linux-gnu.tar.gz"},
                {"name": "install.sh"},
                {"name": "SHA256SUMS"},
            ]
        if macos:
            assets += [
                {"name": f"cagents-{version}-aarch64-apple-darwin.tar.gz"},
                {"name": "install-macos.sh"},
                {"name": "SHA256SUMS-macos"},
            ]
        return {"tag_name": tag, "draft": draft, "prerelease": prerelease, "assets": assets}

    def test_selects_newest_offered_release_older_than_target(self):
        releases = [
            self._release("v0.2.20", prerelease=True),
            self._release("v0.2.19", draft=True),
            self._release("v0.2.19"),
            self._release("v0.2.18"),
            self._release("v0.2.15"),
        ]
        self.assertEqual(
            canary.select_from_version(releases, "0.2.20", "x86_64-unknown-linux-gnu"),
            "0.2.19",
        )
        self.assertEqual(
            canary.select_from_version(releases, "0.2.19", "aarch64-apple-darwin"),
            "0.2.18",
        )

    def test_skips_releases_missing_platform_assets(self):
        releases = [
            self._release("v0.2.19", macos=False),
            self._release("v0.2.18", macos=True),
        ]
        self.assertEqual(
            canary.select_from_version(releases, "0.2.20", "aarch64-apple-darwin"),
            "0.2.18",
        )
        self.assertEqual(
            canary.select_from_version(releases, "0.2.20", "x86_64-unknown-linux-gnu"),
            "0.2.19",
        )


class ProbeMetadataTests(unittest.TestCase):
    def test_probe_requires_metadata_sig_and_all_platform_assets(self):
        meta_obj = {
            "version": "0.2.20",
            "assets": {
                "cagents-0.2.20-aarch64-apple-darwin.tar.gz": {"size": 10, "sha256": "a" * 64},
                "install-macos.sh": {"size": 10, "sha256": "b" * 64},
                "SHA256SUMS-macos": {"size": 10, "sha256": "c" * 64},
                "cagents-0.2.20-aarch64-apple-darwin.files.json": {"size": 10, "sha256": "d" * 64},
                "cagents-0.2.20-aarch64-apple-darwin.pieces": {"size": 10, "sha256": "e" * 64},
            },
        }
        raw = json.dumps(meta_obj).encode("utf-8")
        digest = hashlib.sha256(raw).hexdigest()

        def fake_get(url, *, timeout=20.0):
            if url.endswith("/release-metadata-2.json"):
                return 200, raw
            if url.endswith("/release-metadata-2.json.sig"):
                return 200, b"-----BEGIN SSH SIGNATURE-----\n"
            return 404, b""

        found = canary.probe_published_metadata(
            "CarsonBurke/cagents",
            "0.2.20",
            "aarch64-apple-darwin",
            fetch_bytes=fake_get,
            head_ok=lambda _url: True,
        )
        self.assertEqual(found, ("release-metadata-2.json", digest))

        # Missing pieces on disk on GitHub must still wait.
        self.assertIsNone(
            canary.probe_published_metadata(
                "CarsonBurke/cagents",
                "0.2.20",
                "aarch64-apple-darwin",
                fetch_bytes=fake_get,
                head_ok=lambda url: not url.endswith(".pieces"),
            )
        )

    def test_pre_0_2_20_does_not_require_files_json(self):
        meta_obj = {
            "version": "0.2.19",
            "assets": {
                "cagents-0.2.19-x86_64-unknown-linux-gnu.tar.gz": {"size": 10, "sha256": "a" * 64},
                "install.sh": {"size": 10, "sha256": "b" * 64},
                "SHA256SUMS": {"size": 10, "sha256": "c" * 64},
            },
        }
        raw = json.dumps(meta_obj).encode("utf-8")

        def fake_get(url, *, timeout=20.0):
            if url.endswith("/release-metadata-2.json"):
                return 200, raw
            if url.endswith("/release-metadata-2.json.sig"):
                return 200, b"sig"
            return 404, b""

        found = canary.probe_published_metadata(
            "CarsonBurke/cagents",
            "0.2.19",
            "x86_64-unknown-linux-gnu",
            fetch_bytes=fake_get,
            head_ok=lambda _url: True,
        )
        self.assertIsNotNone(found)


class MergePartsTests(unittest.TestCase):
    DIGEST = "a" * 64
    OTHER_DIGEST = "b" * 64

    def _part(self, platform, to_this, *, runner="r", digest=DIGEST, version="0.2.20", from_this="not run"):
        return {
            "version": version,
            "platform": platform,
            "runner": runner,
            "from_version": "0.2.19",
            "metadata_sha256": digest,
            "to_this": to_this,
            "from_this": from_this,
        }

    def test_exact_schema_and_dual_mac_combination(self):
        parts = [
            self._part("x86_64-unknown-linux-gnu", "passed", runner="ubuntu-24.04"),
            self._part("aarch64-apple-darwin", "not run", runner="macos-15", digest=""),
            self._part("aarch64-apple-darwin", "passed", runner="macos-26"),
        ]
        merged, warnings = canary.merge_parts("0.2.20", parts)
        self.assertEqual(warnings, [])
        self.assertEqual(sorted(merged.keys()), ["canaries", "metadata_sha256", "version"])
        self.assertEqual(merged["version"], "0.2.20")
        self.assertEqual(merged["metadata_sha256"], self.DIGEST)
        self.assertEqual(
            merged["canaries"],
            [
                {"platform": "x86_64-unknown-linux-gnu", "from_version": "0.2.19", "to_this": "passed", "from_this": "not run"},
                {"platform": "aarch64-apple-darwin", "from_version": "0.2.19", "to_this": "passed", "from_this": "not run"},
            ],
        )

    def test_any_mac_failure_blocks_even_if_other_mac_passed(self):
        parts = [
            self._part("x86_64-unknown-linux-gnu", "passed", runner="ubuntu-24.04"),
            self._part("aarch64-apple-darwin", "failed", runner="macos-15"),
            self._part("aarch64-apple-darwin", "passed", runner="macos-26"),
        ]
        merged, _ = canary.merge_parts("0.2.20", parts)
        mac = next(c for c in merged["canaries"] if c["platform"] == "aarch64-apple-darwin")
        self.assertEqual(mac["to_this"], "failed")

    def test_missing_mac_machine_produces_not_run(self):
        parts = [
            self._part("x86_64-unknown-linux-gnu", "passed", runner="ubuntu-24.04"),
        ]
        merged, warnings = canary.merge_parts("0.2.20", parts)
        self.assertEqual(warnings, [])
        mac = next(c for c in merged["canaries"] if c["platform"] == "aarch64-apple-darwin")
        self.assertEqual(mac, {"platform": "aarch64-apple-darwin", "from_version": "", "to_this": "not run", "from_this": "not run"})

    def test_the_version_updated_from_is_that_of_the_runners_that_decide(self):
        parts = [
            self._part("aarch64-apple-darwin", "failed", runner="macos-15"),
            self._part("aarch64-apple-darwin", "passed", runner="macos-26") | {"from_version": "0.2.18"},
        ]
        merged, _ = canary.merge_parts("0.2.20", parts)
        self.assertEqual((merged["canaries"][1]["to_this"], merged["canaries"][1]["from_version"]), ("failed", "0.2.19"))

    def test_runners_that_updated_from_different_versions_name_none(self):
        parts = [
            self._part("aarch64-apple-darwin", "passed", runner="macos-15"),
            self._part("aarch64-apple-darwin", "passed", runner="macos-26") | {"from_version": "0.2.18"},
        ]
        merged, warnings = canary.merge_parts("0.2.20", parts)
        self.assertTrue(any("from different versions" in w for w in warnings))
        self.assertEqual(merged["canaries"][1]["from_version"], "")

    def test_disagreeing_metadata_digests_fail_both_platforms(self):
        parts = [
            self._part("x86_64-unknown-linux-gnu", "passed", runner="ubuntu-24.04", digest=self.DIGEST),
            self._part("aarch64-apple-darwin", "passed", runner="macos-15", digest=self.OTHER_DIGEST),
        ]
        merged, warnings = canary.merge_parts("0.2.20", parts)
        self.assertTrue(any("disagreed" in w for w in warnings))
        self.assertEqual(merged["metadata_sha256"], "")
        self.assertTrue(all(c["to_this"] == "failed" for c in merged["canaries"]))


class ClassificationAndVersionTreeTests(unittest.TestCase):
    def test_network_vs_update_failure_classification(self):
        for transient in (
            "curl: (28) Connection timed out",
            "Could not resolve host: github.com",
            "github.com is unreachable. Check your network connection.",
            "github.com returned HTTP 503 while downloading the release.",
            "checking for a new release timed out",
            "downloading the release failed (exit status: 16)",
            "The connection to objects.example broke off. Try again.",
            "A secure connection to github.com could not be established.",
            "The release server has no asset at https://x/y.",
        ):
            with self.subTest(transient=transient):
                self.assertEqual(canary.classify_update_failure(transient), "not run")
        for real_failure in (
            "release signature verification failed",
            "daemon exited with status 1",
            "installer family settlement timed out",
            "Daemon inventory verification timed out",
            "the release signature is malformed",
            "release metadata names unexpected files",
            "downloading the release exceeds its size limit",
        ):
            with self.subTest(real_failure=real_failure):
                self.assertEqual(canary.classify_update_failure(real_failure), "failed")

    def test_version_matches_both_legacy_and_hashed_trees(self):
        self.assertTrue(canary.version_matches_tree("/tmp/x/versions/0.2.19/bin/cagents-ui", "0.2.19"))
        self.assertTrue(canary.version_matches_tree("/tmp/x/versions/0.2.20-deadbeef/bin/cagentsd", "0.2.20"))
        self.assertFalse(canary.version_matches_tree("/tmp/x/versions/0.2.19/bin/cagents-ui", "0.2.20"))

    def test_linux_window_leases_match_slot_locks_and_ignore_update_fences(self):
        with tempfile.TemporaryDirectory(prefix="canary-rt-") as tmp:
            rt = Path(tmp)
            (rt / "cagents-ui.lock.primary").touch()
            (rt / "cagents-ui.lock.update").touch()
            (rt / "cagents-ui.lock-startup-notice").touch()
            (rt / "cagents").mkdir()
            (rt / "cagents/cagentsd.lock").touch()
            found = [p.name for p in canary.linux_window_leases(rt)]
            self.assertEqual(found, ["cagents-ui.lock.primary"])

    def test_seed_chat_provider_uses_codex_for_pre_0_2_20_macos_and_verifies_claude_after(self):
        self.assertEqual(canary.seed_chat_provider("x86_64-unknown-linux-gnu", "0.2.18"), "claude")
        self.assertEqual(canary.seed_chat_provider("x86_64-unknown-linux-gnu", "0.2.19"), "claude")
        self.assertEqual(canary.seed_chat_provider("aarch64-apple-darwin", "0.2.18"), "codex")
        self.assertEqual(canary.seed_chat_provider("aarch64-apple-darwin", "0.2.19"), "codex")
        self.assertEqual(canary.seed_chat_provider("aarch64-apple-darwin", "0.2.20"), "claude")
        self.assertFalse(canary.should_verify_claude_after("aarch64-apple-darwin", "0.2.18", "0.2.19"))
        self.assertTrue(canary.should_verify_claude_after("aarch64-apple-darwin", "0.2.19", "0.2.20"))
        self.assertFalse(canary.should_verify_claude_after("aarch64-apple-darwin", "0.2.20", "0.2.21"))
        self.assertFalse(canary.should_verify_claude_after("x86_64-unknown-linux-gnu", "0.2.19", "0.2.20"))

    def test_collect_diagnostics_copies_confined_files_and_skips_symlinks(self):
        with tempfile.TemporaryDirectory(prefix="canary-diag-") as tmp:
            outside = Path(tmp) / "outside-secret.txt"
            outside.write_text("do-not-leak\n", encoding="utf-8")
            root = Path(tmp) / "root"
            out = Path(tmp) / "out"
            (root / "logs").mkdir(parents=True)
            (root / "logs/install.log").write_text("installed\n", encoding="utf-8")
            (root / "logs/escape.log").symlink_to(outside)
            (root / "logs/dangling.log").symlink_to(root / "logs/missing.log")
            (root / "home/.claude").mkdir(parents=True)
            (root / "home/.claude/fixture-launches").write_text("new\n", encoding="utf-8")
            (root / "ledger.jsonl").symlink_to(outside)
            mac_update = root / "home/Library/Application Support/cagents-install/.update"
            mac_update.mkdir(parents=True)
            (mac_update / "worker.log").write_text("staged\n", encoding="utf-8")
            mac_logs = root / "home/Library/Application Support/dev.cagents.cagents/logs"
            mac_logs.mkdir(parents=True)
            (mac_logs / "daemon.log").write_text("started\n", encoding="utf-8")

            canary.collect_diagnostics(root, out)

            self.assertEqual((out / "rehearsal-logs/install.log").read_text(encoding="utf-8"), "installed\n")
            self.assertFalse((out / "rehearsal-logs/escape.log").exists())
            self.assertFalse((out / "rehearsal-logs/dangling.log").exists())
            self.assertFalse((out / "diagnostics/ledger.jsonl").exists())
            self.assertEqual((out / "diagnostics/claude-fixture-launches").read_text(encoding="utf-8"), "new\n")
            self.assertEqual(
                (out / "diagnostics/update-logs/macos/worker.log").read_text(encoding="utf-8"),
                "staged\n",
            )
            self.assertEqual(
                (out / "diagnostics/daemon-logs/dev.cagents.cagents/daemon.log").read_text(encoding="utf-8"),
                "started\n",
            )

    def test_capture_chat_diagnostics_and_wait_tolerate_timeouts_and_bad_json(self):
        with tempfile.TemporaryDirectory(prefix="canary-cap-") as tmp:
            args = canary.build_parser().parse_args(
                ["run", "--version", "0.2.20", "--output-dir", str(Path(tmp) / "out")]
            )
            session = canary.CanarySession(args)

            def raise_timeout(*_a, **_kw):
                raise subprocess.TimeoutExpired(cmd=["cagents"], timeout=15.0)

            session.cli = raise_timeout
            session.capture_chat_diagnostics("agent-1", "timeout-case")
            saved = json.loads((session.output_dir / "diagnostics/chat-timeout-case.json").read_text(encoding="utf-8"))
            self.assertEqual(saved["status"]["rc"], -1)
            self.assertIn("TimeoutExpired", saved["status"]["stderr"])
            self.assertEqual(session.wait_for_transcript_token("agent-1", "tok", timeout=0.05), 0)

            session.cli = lambda *_a, **_kw: (0, ["not-a-dict"], "[]", "")
            session.capture_chat_diagnostics("agent-1", "non-dict")
            self.assertTrue((session.output_dir / "diagnostics/chat-non-dict.json").is_file())

    def test_the_command_may_follow_the_service_later_but_has_to_follow(self):
        with tempfile.TemporaryDirectory(prefix="canary-command-") as tmp, patch.object(canary.time, "sleep"):
            args = canary.build_parser().parse_args(
                ["run", "--version", "0.2.21", "--output-dir", str(Path(tmp) / "out")]
            )
            session = canary.CanarySession(args)
            session.from_version = "0.2.20"

            def says(*answers, rc=0):
                left = list(answers)
                session.cli = lambda *_a, **_kw: (rc, None, left.pop(0) if len(left) > 1 else left[0], "")

            says("cagents 0.2.20\n", "cagents 0.2.20\n", "cagents 0.2.21\n")
            session.verify_command_version(within=60.0)
            says("cagents 0.2.21\n")
            session.verify_command_version()
            # Not at once where it has to be, never, neither of the two, and no answer.
            says("cagents 0.2.20\n")
            for within in (0.0, 0.05):
                with self.assertRaisesRegex(canary.CanaryError, "is 'cagents 0.2.20', expected cagents 0.2.21"):
                    session.verify_command_version(within=within)
            says("cagents 0.2.19\n")
            with self.assertRaisesRegex(canary.CanaryError, "is 'cagents 0.2.19'"):
                session.verify_command_version(within=60.0)
            says("cagents 0.2.20\n", rc=1)
            with self.assertRaisesRegex(canary.CanaryError, "exited 1"):
                session.verify_command_version(within=60.0)

    def test_the_new_command_has_to_reach_the_new_service(self):
        with tempfile.TemporaryDirectory(prefix="canary-reach-") as tmp:
            args = canary.build_parser().parse_args(
                ["run", "--version", "0.2.21", "--output-dir", str(Path(tmp) / "out")]
            )
            session = canary.CanarySession(args)
            good = {"running": True, "daemon_version": "0.2.21", "cli_version": "0.2.21"}

            def answers(data, rc=0, ok=True):
                session.cli = lambda *_a, **_kw: (rc, {"ok": ok, "data": data}, "", "no socket")

            answers(good)
            session.verify_command_reaches_service()
            for wrong in ({**good, "running": False}, {**good, "daemon_version": "0.2.20"},
                          {**good, "cli_version": "0.2.20"}, {"running": True}, None):
                answers(wrong)
                with self.subTest(wrong=wrong), self.assertRaises(canary.CanaryError) as raised:
                    session.verify_command_reaches_service()
                self.assertEqual(raised.exception.status, "failed")
            for refused in ({"rc": 1}, {"ok": False}):
                answers(good, **refused)
                with self.subTest(refused=refused), self.assertRaisesRegex(canary.CanaryError, "no socket"):
                    session.verify_command_reaches_service()

    def test_install_fixture_providers_sets_up_counting_codex_in_marked_root(self):
        with tempfile.TemporaryDirectory(prefix="cag", dir="/tmp") as tmp:
            root = Path(tmp) / "r"
            root.mkdir(mode=0o700)
            (root / ".cagents-fixture-root").touch(mode=0o600)
            (root / "home/.codex").mkdir(mode=0o700, parents=True)
            (root / "home/.claude").mkdir(mode=0o700, parents=True)
            (root / "bin").mkdir(mode=0o700, parents=True)
            (root / "logs").mkdir(mode=0o700, parents=True)
            args = canary.build_parser().parse_args(
                ["run", "--version", "0.2.20", "--output-dir", str(Path(tmp) / "out")]
            )
            session = canary.CanarySession(args)
            session.root = root
            session.install_fixture_providers()
            self.assertTrue((root / "libexec/codex/peer/rehearsal-codex.py").is_file())
            self.assertTrue((root / "home/.claude/fixture-work").is_file())
            ver = subprocess.run(
                [str(root / "bin/codex"), "--version"],
                cwd=str(root),
                env={
                    "HOME": str(root / "home"),
                    "CODEX_HOME": str(root / "home/.codex"),
                    "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                },
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("codex-cli", ver.stdout)


AUTHORITY = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")


class RehearseFeedGithubAndWorkflowTests(unittest.TestCase):
    @unittest.skipIf(
        any(name in os.environ for name in AUTHORITY),
        "rehearse-update feed --github runs in a genuine user shell; never strip authority",
    )
    def test_rehearse_feed_github_allows_only_repo_releases(self):
        with tempfile.TemporaryDirectory(prefix="cag", dir="/tmp") as tmp:
            root = Path(tmp) / "r"
            subprocess.run([str(REHEARSE), "--root", str(root), "init"], check=True, capture_output=True)
            subprocess.run(
                [str(REHEARSE), "--root", str(root), "feed", "--github", "CarsonBurke/cagents"],
                check=True,
                capture_output=True,
            )
            self.assertFalse((root / "feed").exists())
            for bad_args in (
                ["https://example.invalid/evil"],
                ["https://github.com/CarsonBurke/cagents/releases/../archive/main.zip"],
                ["-K/tmp/curl-config"],
                ["--url=https://example.invalid/evil"],
                ["example.invalid"],
            ):
                with self.subTest(bad_args=bad_args):
                    blocked = subprocess.run(
                        [str(root / "bin/curl"), *bad_args],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(blocked.returncode, 7)
                    self.assertIn("reads only https://github.com/CarsonBurke/cagents/releases/", blocked.stderr)
            # The exact curl option flags src/update/feed.rs passes must not be rejected by the wrapper.
            curl_text = (root / "bin/curl").read_text(encoding="utf-8")
            probe_wrapper = root / "bin/curl-probe"
            probe_wrapper.write_text(
                curl_text.replace('exec /usr/bin/curl "$@"', 'printf "ALLOWED\\n"'),
                encoding="utf-8",
            )
            probe_wrapper.chmod(0o755)
            allowed = subprocess.run(
                [
                    str(probe_wrapper),
                    "--disable", "--silent", "--fail",
                    "--write-out", "%{stderr}%{http_code}",
                    "--location", "--max-redirs", "10",
                    "--proto", "=https", "--proto-redir", "=https",
                    "--connect-timeout", "30",
                    "--speed-limit", "1024", "--speed-time", "120",
                    "--user-agent", "cagents-updater",
                    "--max-filesize", "1048576",
                    "--continue-at", "0",
                    "--", "https://github.com/CarsonBurke/cagents/releases/download/v0.2.19/release-metadata-2.json",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(allowed.returncode, 0, allowed.stderr)
            self.assertEqual(allowed.stdout.strip(), "ALLOWED")

    def test_workflow_matches_ship_contract_and_has_no_secrets(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        self.assertRegex(text, r"(?m)^run-name: Canary \$\{\{ inputs\.version \}\}$")
        self.assertIn("macos-15", text)
        self.assertIn("macos-26", text)
        self.assertIn("peer-passed", text)
        self.assertIn("steps.peer.outputs.skip != 'true'", text)
        self.assertIn("- name: Run Apple Silicon release canary", text)
        self.assertIn("- name: Upload Apple Silicon canary part", text)
        self.assertIn("name: canaries", text)
        self.assertIn("canaries.json", text)
        self.assertIn("    if: always() && (github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/tags/v'))\n", text)
        self.assertNotIn("secrets.", text)
        self.assertNotIn("contents: write", text)
        self.assertNotIn("actions: write", text)


class PeerPassedTests(unittest.TestCase):
    def _job(self, name, *, status="completed", conclusion="success", run_step="success", upload_step="success"):
        return {
            "name": name,
            "status": status,
            "conclusion": conclusion,
            "steps": [
                {"name": "Check out the canary scripts", "conclusion": "success"},
                {"name": "Run Apple Silicon release canary", "conclusion": run_step},
                {"name": "Upload Apple Silicon canary part", "conclusion": upload_step},
            ],
        }

    def test_peer_job_passed_requires_completed_run_and_part_upload(self):
        peer = "Canary on Apple Silicon (macos-26)"
        self.assertTrue(canary.peer_job_passed([self._job(peer)], peer))
        self.assertFalse(canary.peer_job_passed([self._job(peer, status="in_progress", conclusion=None)], peer))
        self.assertFalse(canary.peer_job_passed([self._job(peer, conclusion="failure", run_step="failure")], peer))
        self.assertFalse(canary.peer_job_passed([self._job(peer, run_step="skipped", upload_step="skipped")], peer))
        self.assertFalse(canary.peer_job_passed([self._job(peer, upload_step="failure")], peer))
        self.assertFalse(canary.peer_job_passed([self._job("Canary on Apple Silicon (macos-15)")], peer))

    def test_cmd_peer_passed_returns_zero_only_when_peer_passed_and_fails_open(self):
        peer = "Canary on Apple Silicon (macos-26)"
        argv = [
            "peer-passed",
            "--repository", "CarsonBurke/cagents",
            "--run-id", "12345",
            "--run-attempt", "1",
            "--peer-job", peer,
        ]
        passed_body = json.dumps({"jobs": [self._job(peer)]}).encode("utf-8")
        with patch.object(canary, "http_get_bytes", return_value=(200, passed_body)) as mock_get:
            self.assertEqual(canary.main(argv), 0)
            self.assertIn("/actions/runs/12345/attempts/1/jobs?per_page=100", mock_get.call_args.args[0])

        pending_body = json.dumps({"jobs": [self._job(peer, status="in_progress", conclusion=None)]}).encode("utf-8")
        with patch.object(canary, "http_get_bytes", return_value=(200, pending_body)):
            self.assertEqual(canary.main(argv), 1)

        with patch.object(canary, "http_get_bytes", return_value=(502, b"bad gateway")):
            self.assertEqual(canary.main(argv), 1)

        with patch.object(canary, "http_get_bytes", side_effect=OSError("network down")):
            self.assertEqual(canary.main(argv), 1)

        bad_repo = [
            "peer-passed", "--repository", "not a repo", "--run-id", "1", "--run-attempt", "1", "--peer-job", peer
        ]
        self.assertEqual(canary.main(bad_repo), 1)


if __name__ == "__main__":
    unittest.main()
