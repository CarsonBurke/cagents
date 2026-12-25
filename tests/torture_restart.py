#!/usr/bin/python3
"""Contract and invariant unit tests for scripts/torture-restart."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import unittest.mock

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import fixture_home
import script_loader

TORTURE_SCRIPT = SCRIPTS / "torture-restart"
torture = script_loader.load_script("_cagents_test_torture_restart", TORTURE_SCRIPT)


class TortureAuthorityAndPathGuardsTests(unittest.TestCase):
    def test_help_succeeds_even_with_agent_authority(self):
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": os.environ.get("HOME", "/tmp"),
            "CAGENTS_AGENT_AUTHORITY": "opaque-token",
        }
        res = subprocess.run(
            [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "--help"],
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("torture-restart", res.stdout)

    def test_refuses_every_authority_variable_by_presence_before_mutating_root(self):
        with tempfile.TemporaryDirectory(prefix="tt", dir="/var/tmp") as tmp:
            candidate_root = Path(tmp) / "sub"
            for var in ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN"):
                for value in ("present-token", ""):
                    with self.subTest(var=var, value=value):
                        env = {
                            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                            "HOME": os.environ.get("HOME", "/tmp"),
                            var: value,
                        }
                        res = subprocess.run(
                            [
                                sys.executable,
                                "-I",
                                "-B",
                                str(TORTURE_SCRIPT),
                                "run",
                                "--root",
                                str(candidate_root),
                                "--kills",
                                "1",
                            ],
                            env=env,
                            capture_output=True,
                            text=True,
                            timeout=15,
                        )
                        self.assertEqual(res.returncode, 77, res.stderr)
                        self.assertIn("genuine user shell", res.stderr)
                        self.assertFalse(candidate_root.exists())

    def test_validate_instance_name(self):
        self.assertEqual(torture.validate_instance_name("torture"), "torture")
        self.assertEqual(torture.validate_instance_name("scale-01"), "scale-01")
        for bad in ("", "-bad", "has space", "a" * 13, "../escape"):
            with self.assertRaises(ValueError):
                torture.validate_instance_name(bad)

    def test_validate_root_path_rejects_unsafe_and_overlong_paths(self):
        with tempfile.TemporaryDirectory(prefix="tv", dir="/var/tmp") as tmp:
            base = Path(tmp)
            target = base / "a"
            link = base / "lnk"
            target.mkdir()
            link.symlink_to(target)
            with self.assertRaises(ValueError):
                torture.validate_root_path(link, "torture")
            # Symlinked intermediate parent must also be rejected.
            with self.assertRaises(ValueError):
                torture.validate_root_path(link / "nested", "torture")
            with self.assertRaises(ValueError):
                torture.validate_root_path("/etc/torture-bad", "torture")
            with self.assertRaises(ValueError):
                torture.validate_root_path(ROOT / "nested-root", "torture")
            with self.assertRaises(ValueError):
                torture.validate_root_path(base, "torture", real_home=str(base))
            with self.assertRaises(ValueError):
                torture.validate_root_path(base / "sub", "torture", real_home=str(base))
            # Path exceeding 107-byte AF_UNIX socket limit.
            too_long = Path("/var/tmp") / ("x" * 50)
            with self.assertRaises(ValueError):
                torture.validate_root_path(too_long, "torture")
            # Valid short path passes.
            short_ok = base / "ok"
            self.assertEqual(torture.validate_root_path(short_ok, "torture"), short_ok.resolve())

    def test_strip_mise_shims(self):
        raw = "/opt/bin:/home/user/.local/share/mise/shims:/usr/bin:/x/mise/shims/sub:/bin"
        self.assertEqual(torture.strip_mise_shims(raw), "/opt/bin:/usr/bin:/bin")


class TortureInvariantEvaluatorTests(unittest.TestCase):
    def test_snapshot_sequence_contiguous_overlap_passes(self):
        s1 = [f"T1-LINE-{i:06d}" for i in range(1, 25)]
        r1, issues1 = torture.check_snapshot_sequence(None, s1, "T1")
        self.assertEqual(r1, (1, 24))
        self.assertEqual(issues1, [])

        s2 = [f"T1-LINE-{i:06d}" for i in range(10, 34)]
        r2, issues2 = torture.check_snapshot_sequence(r1, s2, "T1")
        self.assertEqual(r2, (1, 33))
        self.assertEqual(issues2, [])

        # Adjacent with zero gap (prev_max=33, next_min=34) is also contiguous.
        s3 = [f"T1-LINE-{i:06d}" for i in range(34, 40)]
        r3, issues3 = torture.check_snapshot_sequence(r2, s3, "T1")
        self.assertEqual(r3, (1, 39))
        self.assertEqual(issues3, [])

    def test_snapshot_sequence_detects_gaps_repeats_regression_and_lost_marker(self):
        _, issues_gap = torture.check_snapshot_sequence(None, ["T1-LINE-000001", "T1-LINE-000003"], "T1")
        self.assertIn("gap_in_snapshot:1->3", issues_gap)

        _, issues_rep = torture.check_snapshot_sequence(None, ["T1-LINE-000002", "T1-LINE-000002"], "T1")
        self.assertIn("repeat_in_snapshot:2", issues_rep)

        _, issues_x = torture.check_snapshot_sequence((1, 10), ["T1-LINE-000013", "T1-LINE-000014"], "T1")
        self.assertIn("gap_across_snapshots:10->13", issues_x)

        _, issues_reg = torture.check_snapshot_sequence((1, 20), ["T1-LINE-000005", "T1-LINE-000010"], "T1")
        self.assertIn("regressed_snapshot:20->10", issues_reg)

        _, issues_lost = torture.check_snapshot_sequence(
            (1, 5), [torture.LOST_OUTPUT_MARKER, "T1-LINE-000006"], "T1"
        )
        self.assertIn("lost_output_marker_present", issues_lost)

        _, issues_blank = torture.check_snapshot_sequence((1, 5), ["", "   "], "T1")
        self.assertIn("blank_snapshot_after_output", issues_blank)

    def test_transcript_repeats_and_osc_stripping(self):
        raw = (
            "\x1b]7717;cagents-size=80x24\x07"
            "T2-LINE-000001\nT2-LINE-000002\nT2-LINE-000003\nT2-LINE-000002\n"
            "\x1b]7717;cagents-size=80x24\x07"
            "T2-LINE-000005\nT2-LINE-000005\n"
        )
        metrics = torture.check_transcript_repeats(raw, "T2")
        self.assertEqual(metrics["count"], 6)
        self.assertEqual(metrics["repeats"], [2, 5])
        self.assertEqual(metrics["gaps"], [(2, 5)])

    def test_earlier_messages_and_batched_mail_frame_parsing(self):
        self.assertTrue(
            torture.is_earlier_messages_error(
                {"error": {"details": {"code": "EARLIER_MESSAGES"}}}, ""
            )
        )
        self.assertFalse(torture.is_earlier_messages_error({"ok": True}, ""))
        batched = (
            "From user (run `cagents reply 11111111-1111-1111-1111-111111111111`):\n"
            "First [torture-mail: m-1] reply-back=r-1\n\n"
            "From user (run `cagents reply 22222222-2222-2222-2222-222222222222`):\n"
            "Second [torture-mail: m-2]\n"
        )
        frames = torture.parse_mail_frames(batched)
        self.assertEqual(
            frames,
            [
                ("m-1", "11111111-1111-1111-1111-111111111111", "r-1"),
                ("m-2", "22222222-2222-2222-2222-222222222222", None),
            ],
        )

    def test_evaluate_ledger_counts(self):
        events = [
            {"event": "prompt_start", "token": "a"},
            {"event": "prompt_start", "token": "b"},
            {"event": "prompt_start", "token": "b"},
            {"event": "prompt_start", "token": "extra"},
            {"event": "other", "token": "c"},
        ]
        result = torture.evaluate_ledger_counts(["a", "b", "c"], events, "prompt_start")
        self.assertEqual(result["missing"], ["c"])
        self.assertEqual(result["doubled"], [("b", 2)])
        self.assertEqual(result["unexpected"], ["extra"])

    def test_summarize_timings(self):
        self.assertEqual(torture.summarize_timings([])["count"], 0)
        stats = torture.summarize_timings([100.0, 200.0, 300.0, 400.0, 1000.0])
        self.assertEqual(stats["count"], 5)
        self.assertEqual(stats["median_ms"], 300.0)
        self.assertEqual(stats["worst_ms"], 1000.0)

    def test_fifo_sequence_and_prompt_gone_error(self):
        self.assertEqual(torture.check_fifo_sequence(["a", "b", "c"], ["a", "b", "c"]), [])
        self.assertIn("fifo_out_of_order:b@2->c@1", torture.check_fifo_sequence(["a", "c", "b"], ["a", "b", "c"]))
        self.assertIn("fifo_missing:c", torture.check_fifo_sequence(["a", "b"], ["a", "b", "c"]))
        self.assertIn("fifo_doubled:b:2", torture.check_fifo_sequence(["a", "b", "b"], ["a", "b"]))

        good_err = json.dumps({
            "ok": False,
            "error": {
                "kind": "protocol",
                "message": "That prompt is no longer waiting: it was answered.",
                "details": {"code": "invalid_request", "retryable": False},
            },
        })
        good_err_2 = json.dumps({
            "ok": False,
            "error": {
                "kind": "protocol",
                "message": "No pending request req-bash-123",
                "details": {"code": "invalid_request", "retryable": False},
            },
        })
        self.assertEqual(torture.is_prompt_gone_error(1, good_err), (True, ""))
        self.assertEqual(torture.is_prompt_gone_error(1, good_err_2), (True, ""))
        self.assertFalse(torture.is_prompt_gone_error(0, good_err)[0])
        self.assertFalse(torture.is_prompt_gone_error(1, "{}")[0])

    def test_verify_workspace_sqlite_and_kill_at_receipt(self):
        with tempfile.TemporaryDirectory(prefix="tsql", dir="/var/tmp") as tmp:
            base = Path(tmp)
            db = base / "workspace-model.sqlite3"
            conn = sqlite3.connect(db)
            conn.executescript("""
                CREATE TABLE channels (id TEXT PRIMARY KEY, title TEXT, title_source INTEGER, repository TEXT);
                CREATE TABLE navigation_orders (repository TEXT PRIMARY KEY, items TEXT);
                CREATE TABLE panes (id TEXT PRIMARY KEY, title TEXT, user_title TEXT, width_fraction REAL);
                INSERT INTO channels VALUES ('c1', 'Renamed', 2, '/repo');
                INSERT INTO navigation_orders VALUES ('/repo', '[{"Channel":"c1"},{"Channel":"c0"}]');
                INSERT INTO panes VALUES ('p1', 'Auto', 'Pinned', 0.5);
            """)
            conn.commit()
            conn.close()

            self.assertEqual(
                torture.verify_workspace_sqlite(
                    db,
                    {"c1": {"title": "Renamed"}},
                    {"/repo": ["c1"]},
                    {"p1": {"user_title": "Pinned", "width_fraction": 0.5}},
                ),
                [],
            )
            bad = torture.verify_workspace_sqlite(
                db,
                {"c1": {"title": "Wrong"}},
                {"/repo": ["c0"]},
                {"p1": {"user_title": "Other", "width_fraction": 0.8}},
            )
            self.assertEqual(len(bad), 4)

            arm = base / "arm"
            receipt = base / "arm.fired"
            receipt.write_text(json.dumps({"instant": "schedule_after_fire_before_save", "pid": 4242}))
            self.assertEqual(
                torture.verify_kill_at_receipt(receipt, arm, "schedule_after_fire_before_save", 4242),
                [],
            )
            arm.touch()
            self.assertTrue(
                torture.verify_kill_at_receipt(receipt, arm, "wrong", 1)
            )
            arm.unlink()
            receipt.write_text("null")
            self.assertTrue(
                any("kill_at_receipt_unreadable" in x for x in torture.verify_kill_at_receipt(receipt, arm, "x", 1))
            )
            bad_db = base / "corrupt.sqlite3"
            bad_db.write_bytes(b"not a sqlite database")
            self.assertTrue(
                any("workspace_db_error" in x for x in torture.verify_workspace_sqlite(bad_db, {"c1": {"title": "x"}}, {}, {}))
            )


class TortureProviderHookTests(unittest.TestCase):
    def test_work_hook_refuses_unmarked_claude_config_dir(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            cfg = Path(tmp) / "unmarked"
            cfg.mkdir()
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "CLAUDE_CONFIG_DIR": str(cfg),
            }
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "s.jsonl"), "1", "1"],
                input="Hello [torture-prompt: tok-1 steps=1 sleep=0]",
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 1)
            self.assertIn("fixture-home: refusing", res.stderr)

    def test_work_hook_records_ledger_and_completes_under_marked_root(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            root = Path(tmp)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            cfg = root / "home/.claude"
            rt = root / "rt"
            cfg.mkdir(parents=True)
            rt.mkdir(parents=True)
            (root / "ledger.jsonl").touch()
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(root / "home"),
                "XDG_RUNTIME_DIR": str(rt),
                "CLAUDE_CONFIG_DIR": str(cfg),
            }
            prompt = "Test [torture-prompt: tok-42 steps=1 sleep=0]"
            step1 = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "sess.jsonl"), "1", "1"],
                input=prompt,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(step1.returncode, 0, step1.stderr)
            frames1 = [json.loads(line) for line in step1.stdout.splitlines() if line.strip()]
            self.assertEqual(frames1[-1], {"_sleep": 0.0})

            step2 = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "sess.jsonl"), "1", "2"],
                input=prompt,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(step2.returncode, 0, step2.stderr)
            frames2 = [json.loads(line) for line in step2.stdout.splitlines() if line.strip()]
            self.assertEqual(frames2[-1], {"_end": True})

            ledger = [json.loads(line) for line in (root / "ledger.jsonl").read_text().splitlines() if line.strip()]
            self.assertEqual([row["event"] for row in ledger], ["prompt_start", "prompt_done"])
            self.assertEqual([row["token"] for row in ledger], ["tok-42", "tok-42"])

    def test_work_hook_approval_roundtrip_and_cron_create(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            root = Path(tmp)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            cfg = root / "home/.claude"
            rt = root / "rt"
            cfg.mkdir(parents=True)
            rt.mkdir(parents=True)
            (root / "ledger.jsonl").touch()
            base_env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(root / "home"),
                "XDG_RUNTIME_DIR": str(rt),
                "CLAUDE_CONFIG_DIR": str(cfg),
            }
            appr_prompt = "Ask [torture-prompt: tok-a1 steps=1 sleep=0 approve=question]"
            step1 = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "s.jsonl"), "1", "1"],
                input=appr_prompt,
                env=base_env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(step1.returncode, 0, step1.stderr)
            frames1 = [json.loads(l) for l in step1.stdout.splitlines() if l.strip()]
            self.assertEqual(frames1[0]["type"], "control_request")
            self.assertEqual(frames1[-1], {"_sleep": 0.4})

            answer = json.dumps({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": frames1[0]["request_id"],
                    "response": {"behavior": "allow"},
                },
            })
            step2 = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "s.jsonl"), "1", "2"],
                input=appr_prompt,
                env={**base_env, "FIXTURE_ANSWER": answer},
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(step2.returncode, 0, step2.stderr)
            frames2 = [json.loads(l) for l in step2.stdout.splitlines() if l.strip()]
            self.assertEqual(frames2[-1], {"_end": True})

            cron_step = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "s.jsonl"), "2", "1"],
                input="Schedule [torture-prompt: tok-c1 steps=1 sleep=0 cron-create=cc-1]",
                env=base_env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(cron_step.returncode, 0, cron_step.stderr)
            cframes = [json.loads(l) for l in cron_step.stdout.splitlines() if l.strip()]
            self.assertEqual(cframes[0]["message"]["content"][0]["name"], "mcp__cagents__CronCreate")

    def test_find_matching_approval_request_supports_raw_and_opaque_ids(self):
        legacy = {
            "id": "req-question-appr-chat-1-0001-1",
            "kind": "Question",
            "fields": [{"id": "q1", "label": "Other text"}],
        }
        opaque_q = {
            "id": "0195f2e0-opaque-question-id",
            "kind": "Question",
            "fields": [{"id": "q1", "label": "Proceed with torture step appr-chat-2-0002?"}],
        }
        opaque_bash = {
            "id": "0195f2e0-opaque-bash-id",
            "kind": "Approval",
            "description": "Run torture command for appr-chat-3-0003",
            "subject": {"command": "echo approved-appr-chat-3-0003"},
        }
        empty_id = {
            "id": "",
            "kind": "Approval",
            "description": "Run torture command for appr-chat-4-0004",
        }
        reqs = [legacy, opaque_q, opaque_bash, empty_id]

        self.assertIs(
            torture.find_matching_approval_request(
                reqs, "req-question-appr-chat-1-0001-", "appr-chat-1-0001"
            ),
            legacy,
        )
        self.assertIs(
            torture.find_matching_approval_request(
                reqs, "req-question-appr-chat-2-0002-", "appr-chat-2-0002"
            ),
            opaque_q,
        )
        self.assertIs(
            torture.find_matching_approval_request(
                reqs, "req-bash-appr-chat-3-0003-", "appr-chat-3-0003"
            ),
            opaque_bash,
        )
        self.assertIsNone(
            torture.find_matching_approval_request(
                reqs, "req-bash-appr-chat-4-0004-", "appr-chat-4-0004"
            )
        )
        self.assertIsNone(
            torture.find_matching_approval_request(
                reqs, "req-bash-missing-", "missing-token"
            )
        )


class SetupTests(unittest.TestCase):
    def curl_after_setup(self, prepared):
        with tempfile.TemporaryDirectory(prefix="tr", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            (root / "bin").mkdir()
            (root / "bin/curl").write_text("reads a release feed\n")
            options = torture.build_parser().parse_args(["run", "--binaries", directory, "--root", directory])
            with unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True):
                run = torture.TortureRun(options)
            run.root_is_prepared = prepared
            with unittest.mock.patch.object(run, "start_daemon", return_value=0):
                run.setup()
            return (root / "bin/curl").read_text()

    def test_only_an_installed_release_keeps_a_curl_that_reads_its_feed(self):
        self.assertEqual(self.curl_after_setup(prepared=True), "reads a release feed\n")
        self.assertIn("no network access", self.curl_after_setup(prepared=False))


class EndingProcessesTests(unittest.TestCase):
    def signals(self, *searches):
        with (
            unittest.mock.patch.object(torture, "discover_root_processes", side_effect=searches),
            unittest.mock.patch.object(torture, "signal_owned_process") as sent,
            unittest.mock.patch.object(torture.time, "sleep"),
        ):
            torture.end_root_processes(Path("/var/tmp/tr12345678"))
        return [(call.args[0], call.args[1].name) for call in sent.call_args_list]

    def test_a_process_started_by_one_that_is_ending_is_ended_too(self):
        self.assertEqual(
            self.signals(["service"], ["service", "helper"], ["provider"], []),
            [("service", "SIGTERM"), ("service", "SIGKILL"), ("helper", "SIGKILL"), ("provider", "SIGKILL")],
        )

    def test_nothing_is_signalled_where_nothing_runs(self):
        self.assertEqual(self.signals([]), [])


if __name__ == "__main__":
    unittest.main()
