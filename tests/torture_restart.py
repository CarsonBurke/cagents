#!/usr/bin/python3
"""Contract and invariant unit tests for scripts/torture-restart."""

from __future__ import annotations

import argparse
import io
import json
import os
from pathlib import Path
import selectors
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock
import uuid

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

            self.assertFalse(any(frame.get("task_id") for frame in frames1 + frames2))

            def with_agents(step):
                got = subprocess.run(
                    [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "sess.jsonl"), "2", str(step)],
                    input="Check [torture-prompt: T-1 steps=2 sleep=1 agents=yes]", env=env, text=True,
                    timeout=15, capture_output=True, check=True)
                return [json.loads(line) for line in got.stdout.splitlines()]

            first, middle, last = map(with_agents, (1, 2, 3))
            starts = {f["task_id"]: f["tool_use_id"] for f in first if f.get("subtype") == "task_started"}
            self.assertEqual(len(starts), 2)
            self.assertEqual(set(starts.values()), {call["id"] for f in first if f.get("type") == "assistant"
                                                    for call in f["message"]["content"]
                                                    if call["input"].get("run_in_background")})
            self.assertFalse(any(f.get("task_id") for f in middle))
            self.assertEqual(starts, {f["task_id"]: f["tool_use_id"] for f in last
                                      if f.get("subtype") == "task_notification" and f["status"] == "completed"})
            self.assertEqual([f["_sleep"] for f in first + middle + last if "_sleep" in f], [1, 1])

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

            # A scheduled run uses the same hook but must stay out of the chat's prompt counts.
            prompt = "Check [torture-sched: T-1 approve=bash]"
            work = [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_work", str(cfg / "bot.jsonl"), "1"]
            asked = subprocess.run([*work, "1"], input=prompt, env=base_env, text=True, timeout=15,
                                   capture_output=True, check=True)
            frames = [json.loads(line) for line in asked.stdout.splitlines()]
            request, = [f for f in frames if f.get("type") == "control_request"]
            self.assertEqual(request["request"]["tool_name"], "Bash")
            approval = json.loads(answer)
            approval["response"]["request_id"] = request["request_id"]
            subprocess.run([*work, "2"], input=prompt, env={**base_env, "FIXTURE_ANSWER": json.dumps(approval)},
                           capture_output=True, text=True, timeout=15, check=True)
            entries = (json.loads(line) for line in (root / "ledger.jsonl").read_text().splitlines())
            self.assertEqual([e["event"] for e in entries if e["token"] == "T-1"],
                             ["sched_start", "approval_asked", "approval_answered", "sched_done"])

    def test_steer_hook_refuses_unmarked_claude_config_dir(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            cfg = Path(tmp) / "unmarked"
            cfg.mkdir()
            env = {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "CLAUDE_CONFIG_DIR": str(cfg),
            }
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_steer", str(cfg / "s.jsonl"), "1"],
                input="Steered [torture-mail: mtok-1]",
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 1)
            self.assertIn("fixture-home: refusing", res.stderr)

            for bad_args in (["_steer"], ["_steer", str(cfg / "s.jsonl")]):
                with self.subTest(bad_args=bad_args):
                    missing = subprocess.run(
                        [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), *bad_args],
                        input="",
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    self.assertEqual(missing.returncode, 2)
                    self.assertIn("_steer requires HISTORY TURN", missing.stderr)

    @unittest.skipIf(sys.platform == "darwin", "only Linux has a runtime directory in memory")
    def test_a_runtime_directory_in_memory_is_followed_and_removed(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            root = Path(tmp)
            self.assertEqual(torture.runtime_directory(root), root / "rt")
            (root / "runtime-in-memory").touch()
            runtime = torture.runtime_directory(root)
            self.assertEqual(runtime, Path("/dev/shm", f"{root.name}-rt"))
            self.addCleanup(shutil.rmtree, runtime, True)
            runtime.mkdir(mode=0o700)
            self.assertEqual(torture.filesystem_type(runtime), "tmpfs")
            # Empty if the run was killed while it wrote the name.
            for owner, ours in ((f"/tmp/{root.name}\n", False), (f"{root}\n", True), ("", True)):
                (runtime / ".rehearse-update").write_text(owner)
                self.assertEqual(torture.runtime_directory(root), runtime if ours else root / "rt")

            # Known by its runtime directory alone, as it has another HOME.
            peer = subprocess.Popen(["sleep", "600"], env={"XDG_RUNTIME_DIR": str(runtime)})
            self.addCleanup(peer.wait)
            self.addCleanup(peer.kill)
            deadline = time.monotonic() + 10
            while not (found := torture.discover_root_processes(root)) and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertEqual([process["pid"] for process in found], [peer.pid])
            torture.signal_owned_process(found[0], signal.SIGTERM, root)
            self.assertEqual(peer.wait(10), -signal.SIGTERM)

            run = object.__new__(torture.TortureRun)
            run.root, run.runtime, run.runtime_subdir = root, runtime, None
            run.recorded_scopes, run._created_root = set(), True
            run._persist_slow_start_logs = lambda **_: None
            for keep in (True, False):
                run.options = argparse.Namespace(keep=keep)
                run.teardown()
                self.assertEqual((runtime.exists(), root.exists()), (keep, keep))
            root.mkdir()  # for the test's own cleanup

    def test_steer_hook_records_batched_mail_and_retries_reply_back(self):
        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as tmp:
            root = Path(tmp)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            cfg = root / "home/.claude"
            rt = root / "rt"
            bin_dir = root / "bin"
            work_dir = root / "work"
            for path in (cfg, rt, bin_dir, work_dir):
                path.mkdir(parents=True)
            (root / "ledger.jsonl").touch()

            calls_log = work_dir / "cagents-calls.jsonl"
            fail_once = work_dir / "fail-once"
            fail_once.touch()
            fake_cagents = bin_dir / "cagents"
            fake_cagents.write_text(
                f"#!{os.path.realpath(sys.executable)}\n"
                "import json, os, sys\n"
                f"fail_once = {str(fail_once)!r}\n"
                "if os.path.exists(fail_once):\n"
                "    os.unlink(fail_once)\n"
                '    print("daemon is not running", file=sys.stderr)\n'
                "    sys.exit(1)\n"
                f"with open({str(calls_log)!r}, 'a', encoding='utf-8') as out:\n"
                "    out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                'print(json.dumps({"ok": True}))\n',
                encoding="utf-8",
            )
            fake_cagents.chmod(0o755)

            env = {
                "PATH": f"{bin_dir}:/usr/local/bin:/usr/bin:/bin",
                "HOME": str(root / "home"),
                "XDG_RUNTIME_DIR": str(rt),
                "CLAUDE_CONFIG_DIR": str(cfg),
                "FIXTURE_MODE": "bypassPermissions",
                "CAGENTS_AGENT_AUTHORITY": "test-authority",
            }
            history = str(cfg / "sess-steer.jsonl")
            msg_id = "11111111-1111-4111-8111-111111111111"
            batched_mail = (
                "[cagents message from the user]\n"
                "First steered [torture-mail: mtok-1] reply-back=rtok-1\n"
                f'[Reply in a shell: cagents reply {msg_id} "…"]\n\n'
                "[cagents message from peer]\n"
                "Second steered relay [torture-mail: mtok-2]\n"
            )
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_steer", history, "3"],
                input=batched_mail,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(fail_once.exists(), "transient daemon error should have been retried")

            prompt_steer = "Relay [torture-prompt: ptok-1 send-mail-to=peer-2 mail-token=smtok-1]"
            res2 = subprocess.run(
                [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_steer", history, "4"],
                input=prompt_steer,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res2.returncode, 0, res2.stderr)

            for extra_input in (
                "Scheduled [torture-sched: stok-1]",
                "Cron [torture-chat-cron: ctok-1]",
                "Plain steered note without markers",
            ):
                extra = subprocess.run(
                    [sys.executable, "-I", "-B", str(TORTURE_SCRIPT), "_steer", history, "5"],
                    input=extra_input,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(extra.returncode, 0, extra.stderr)

            ledger = [
                json.loads(line)
                for line in (root / "ledger.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertTrue(all(row.get("steered") is True for row in ledger), ledger)
            self.assertEqual(
                [(row["event"], row.get("token")) for row in ledger],
                [
                    ("mail_received", "mtok-1"),
                    ("mail_received", "mtok-2"),
                    ("mail_reply_sent", "rtok-1"),
                    ("mail_done", "mtok-1"),
                    ("mail_done", "mtok-2"),
                    ("prompt_start", "ptok-1"),
                    ("session_mail_sent", "smtok-1"),
                    ("prompt_done", "ptok-1"),
                    ("sched_start", "stok-1"),
                    ("sched_done", "stok-1"),
                    ("chat_cron_start", "ctok-1"),
                    ("chat_cron_done", "ctok-1"),
                    ("other_start", None),
                    ("other_done", None),
                ],
            )
            reply_row = next(row for row in ledger if row["event"] == "mail_reply_sent")
            self.assertEqual(reply_row["source_token"], "mtok-1")
            self.assertEqual(reply_row["reply_to"], msg_id)
            self.assertEqual(reply_row["returncode"], 0)
            self.assertEqual(reply_row["turn"], 3)
            self.assertEqual(reply_row["session"], "sess-steer")

            send_row = next(row for row in ledger if row["event"] == "session_mail_sent")
            self.assertEqual(send_row["source_token"], "ptok-1")
            self.assertEqual(send_row["target"], "peer-2")
            self.assertEqual(send_row["returncode"], 0)
            self.assertEqual(send_row["turn"], 4)

            calls = [
                json.loads(line)
                for line in calls_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(
                calls,
                [
                    ["--json", "--no-start", "reply", msg_id, "Reply from sess-ste [torture-reply: rtok-1]"],
                    ["--json", "--no-start", "send", "peer-2", "Relay from sess-ste [torture-mail: smtok-1]"],
                ],
            )

    def test_setup_installs_fixture_steer_and_claude_mid_turn_steer_runs_it(self):
        with tempfile.TemporaryDirectory(prefix="ts", dir="/var/tmp") as tmp:
            bins = Path(tmp) / "b"
            bins.mkdir()
            for program in ("cagents", "cagentsd"):
                stub = bins / program
                stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                stub.chmod(0o755)
            root = Path(tmp) / "r"
            options = torture.build_parser().parse_args([
                "run",
                "--binaries", str(bins),
                "--root", str(root),
                "--instance", "s",
                "--codex-chats", "0",
                "--acp-chats", "0",
            ])
            run = torture.TortureRun(options)
            run.setup()

            steer_hook = run.home / ".claude/fixture-steer"
            self.assertTrue(steer_hook.is_file())
            self.assertEqual(steer_hook.stat().st_mode & 0o777, 0o755)
            self.assertIn(" _steer ", steer_hook.read_text(encoding="utf-8"))

            calls_log = run.root / "work/cagents-calls.jsonl"
            fake_cagents = run.root / "bin/cagents"
            fake_cagents.write_text(
                f"#!{os.path.realpath(sys.executable)}\n"
                "import json, sys\n"
                f"with open({str(calls_log)!r}, 'a', encoding='utf-8') as out:\n"
                "    out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                'print(json.dumps({"ok": True}))\n',
                encoding="utf-8",
            )
            fake_cagents.chmod(0o755)

            session = str(uuid.uuid4())
            claude_env = {
                **run.env(),
                "PATH": f"{run.root / 'bin'}:{run.env()['PATH']}",
                "CAGENTS_AGENT_AUTHORITY": "test-authority",
            }
            proc = subprocess.Popen(
                [
                    str(run.root / "bin/claude"),
                    "--session-id", session,
                    "--permission-mode", "bypassPermissions",
                ],
                cwd=run.project,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
                env=claude_env,
            )
            selector = selectors.DefaultSelector()
            selector.register(proc.stdout, selectors.EVENT_READ)
            buf = b""
            frames = []

            def read_until(predicate, timeout=15.0):
                nonlocal buf
                deadline = time.monotonic() + timeout
                while True:
                    while b"\n" in buf:
                        line, buf = buf.split(b"\n", 1)
                        frame = json.loads(line)
                        frames.append(frame)
                        if predicate(frame):
                            return frame
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not selector.select(remaining):
                        raise AssertionError(f"timed out waiting for Claude frame; saw {frames[-5:]}")
                    chunk = os.read(proc.stdout.fileno(), 65536)
                    if not chunk:
                        raise AssertionError(f"Claude closed stdout early; saw {frames[-5:]}")
                    buf += chunk

            msg_id = "22222222-2222-4222-8222-222222222222"
            try:
                turn_prompt = {
                    "type": "user",
                    "uuid": "prompt-1",
                    "origin": {"kind": "human"},
                    "message": {
                        "role": "user",
                        "content": "Run [torture-prompt: ptok-e2e-1 steps=2 sleep=0.1]",
                    },
                }
                steer_mail = {
                    "type": "user",
                    "uuid": "steer-mail-1",
                    "priority": "next",
                    "message": {
                        "role": "user",
                        "content": (
                            "[cagents message from the user]\n"
                            "Mid-turn mail [torture-mail: mtok-e2e-1] reply-back=rtok-e2e-1\n"
                            f'[Reply in a shell: cagents reply {msg_id} "…"]'
                        ),
                    },
                }
                # Write both frames upfront so steer_mail stays buffered in fd 3 until
                # step 1's wait_stream_input drains it deterministically.
                proc.stdin.write(
                    (json.dumps(turn_prompt) + "\n" + json.dumps(steer_mail) + "\n").encode("utf-8")
                )
                proc.stdin.flush()

                read_until(lambda f: f.get("type") == "result")
                stdout_rest, stderr_bytes = proc.communicate(timeout=15)
                for line in (buf + stdout_rest).splitlines():
                    if line.strip():
                        frames.append(json.loads(line))
                self.assertEqual(proc.returncode, 0, stderr_bytes.decode("utf-8", errors="replace"))
            finally:
                selector.close()
                if proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=10)
                for stream in (proc.stdin, proc.stdout, proc.stderr):
                    if stream is not None:
                        stream.close()

            steer_lifecycle = [
                frame["state"]
                for frame in frames
                if frame.get("type") == "command_lifecycle" and frame.get("command_uuid") == "steer-mail-1"
            ]
            self.assertEqual(steer_lifecycle, ["queued", "started", "completed"])

            ledger = [
                json.loads(line)
                for line in (run.root / "ledger.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(
                [(row["event"], row.get("token")) for row in ledger],
                [
                    ("prompt_start", "ptok-e2e-1"),
                    ("mail_received", "mtok-e2e-1"),
                    ("mail_reply_sent", "rtok-e2e-1"),
                    ("mail_done", "mtok-e2e-1"),
                    ("prompt_done", "ptok-e2e-1"),
                ],
            )
            reply_row = next(row for row in ledger if row["event"] == "mail_reply_sent")
            self.assertEqual(reply_row["returncode"], 0)
            self.assertEqual(reply_row["source_token"], "mtok-e2e-1")
            self.assertEqual(reply_row["reply_to"], msg_id)
            self.assertTrue(reply_row["steered"])

            calls = [
                json.loads(line)
                for line in calls_log.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(
                calls,
                [[
                    "--json",
                    "--no-start",
                    "reply",
                    msg_id,
                    f"Reply from {session[:8]} [torture-reply: rtok-e2e-1]",
                ]],
            )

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

    def test_resolve_allow_action_across_providers_and_fallbacks(self):
        self.assertEqual(
            torture.resolve_allow_action({
                "id": "r1",
                "subject": {"allows": "allow"},
                "actions": [{"id": "allow"}, {"id": "deny"}],
            }),
            "allow",
        )
        # Codex modern decision-N ID from subject.allows takes precedence over actions fallback.
        self.assertEqual(
            torture.resolve_allow_action({
                "id": "r2",
                "subject": {"allows": "decision-0"},
                "actions": [{"id": "decision-0"}, {"id": "decision-1"}],
            }),
            "decision-0",
        )
        self.assertEqual(
            torture.resolve_allow_action({
                "id": "r3",
                "subject": {"allows": "accept"},
                "actions": [{"id": "decline"}, {"id": "accept"}],
            }),
            "accept",
        )
        # Without subject.allows, fall back to the first matching ID among allow/accept/proceed_once.
        self.assertEqual(
            torture.resolve_allow_action({
                "id": "r4",
                "actions": [{"id": "decline"}, {"id": "accept"}],
            }),
            "accept",
        )
        self.assertEqual(
            torture.resolve_allow_action({
                "id": "r5",
                "subject": {"allows": None},
                "actions": [{"id": "cancel"}, {"id": "proceed_once"}],
            }),
            "proceed_once",
        )
        # Default fallback when neither subject.allows nor known actions are present.
        self.assertEqual(torture.resolve_allow_action({"id": "r6", "actions": [{"id": "other"}]}), "allow")
        self.assertEqual(torture.resolve_allow_action({"id": "r7"}), "allow")
        self.assertEqual(torture.resolve_allow_action(None), "allow")

    def test_only_an_open_agent_long_without_work_is_at_rest(self):
        agent = {"closed": False, "session": {"Chat": {"id": "c"}}}
        idle = torture.IDLE_PROVIDER_MS
        self.assertTrue(torture.is_at_rest(agent, {"finished_ms": 1000}, 1000 + idle))
        for what, other, run, now in (
            ("it worked just now", agent, {"finished_ms": 1000}, 999 + idle),
            ("it is at work", agent, {"finished_ms": None}, 1000 + idle),
            ("nothing is known of its work", agent, None, 1000 + idle),
            ("it is closed", {**agent, "closed": True}, {"finished_ms": 1000}, 1000 + idle),
            ("it never had a conversation", {**agent, "session": None}, {"finished_ms": 1000}, 1000 + idle),
            ("the service doesn't know it", None, {"finished_ms": 1000}, 1000 + idle),
        ):
            with self.subTest(what):
                self.assertFalse(torture.is_at_rest(other, run, now))

    def test_is_transient_prelaunch_child_edge_cases(self):
        for state in ("Accepted", "accepted", "Running", "running"):
            with self.subTest(allowed_state=state):
                self.assertTrue(
                    torture.is_transient_prelaunch_child(
                        {"closed": False, "session": None},
                        {"state": state},
                        ever_bound=False,
                    )
                )
        # Once ever bound, disappearing from sessions --all is never transient.
        self.assertFalse(
            torture.is_transient_prelaunch_child(
                {"closed": False, "session": None}, {"state": "Accepted"}, ever_bound=True
            )
        )
        # Closed child is never transient.
        self.assertFalse(
            torture.is_transient_prelaunch_child(
                {"closed": True, "session": None}, {"state": "Accepted"}, ever_bound=False
            )
        )
        # Bound session must appear in sessions --all.
        self.assertFalse(
            torture.is_transient_prelaunch_child(
                {"closed": False, "session": {"Chat": {"id": "s1"}}},
                {"state": "Running"},
                ever_bound=False,
            )
        )
        # Terminal, waiting, or missing run states are never transient prelaunch.
        for bad_state in ("Interrupted", "Failed", "Succeeded", "Cancelled", "Waiting", "", None):
            with self.subTest(disallowed_state=bad_state):
                self.assertFalse(
                    torture.is_transient_prelaunch_child(
                        {"closed": False, "session": None},
                        {"state": bad_state},
                        ever_bound=False,
                    )
                )
        self.assertFalse(torture.is_transient_prelaunch_child(None, {"state": "Accepted"}, False))
        self.assertFalse(torture.is_transient_prelaunch_child({"closed": False, "session": None}, None, False))

    def test_is_codex_durable(self):
        self.assertTrue(
            torture.is_codex_durable({"id": "s1", "native_continuity": {"Durable": {"provider_version": "0.162.0"}}})
        )
        self.assertFalse(torture.is_codex_durable({"id": "s1", "native_continuity": "ReconnectOnly"}))
        self.assertFalse(
            torture.is_codex_durable({"id": "s1", "native_continuity": {"RetainedClaudeActor": {"protocol": 2}}})
        )
        self.assertFalse(torture.is_codex_durable({}))
        self.assertFalse(torture.is_codex_durable(None))

    def test_per_provider_launch_counters_filter_probes(self):
        with tempfile.TemporaryDirectory(prefix="tlc", dir="/var/tmp") as tmp:
            base = Path(tmp)
            claude_log = base / "fixture-launches"
            claude_log.write_text("pid=1\n\npid=2\npid=3\n", encoding="utf-8")
            self.assertEqual(len(torture.count_claude_launches(claude_log)), 3)
            self.assertEqual(torture.count_claude_launches(base / "missing"), [])

            codex_log = base / "codex-provider.jsonl"
            codex_rows = [
                {"event": "launch", "argv": ["--version"]},
                {"event": "launch", "argv": ["app-server"]},
                {"event": "launch", "argv": ["app-server", "--listen", "unix:///tmp/cagents-codex-1/control.sock"]},
                {"event": "listening", "socket": "/tmp/cagents-codex-1/control.sock"},
                {"event": "launch", "argv": ["app-server", "--listen=unix:///tmp/cagents-codex-2/control.sock"]},
            ]
            codex_log.write_text(
                "\n".join(json.dumps(r) for r in codex_rows) + "\nnot-json\n",
                encoding="utf-8",
            )
            codex_launches = torture.count_codex_launches(codex_log)
            self.assertEqual(len(codex_launches), 2)
            self.assertEqual(codex_launches[0][1], "--listen")
            self.assertTrue(codex_launches[1][1].startswith("--listen="))

            agy_log = base / "launches"
            agy_rows = [
                ["acp", "--app-data-dir", "probe-123"],
                ["acp", "--app-data-dir=probe-456"],
                ["acp", "--cli_dir_name", "../../rt/priv"],
                ["acp", "--dangerously-skip-permissions"],
            ]
            agy_log.write_text(
                "\n".join(json.dumps(r) for r in agy_rows) + "\nbad-json\n",
                encoding="utf-8",
            )
            agy_launches = torture.count_agy_launches(agy_log)
            self.assertEqual(len(agy_launches), 2)
            self.assertIn("--cli_dir_name", agy_launches[0])
            self.assertIn("--dangerously-skip-permissions", agy_launches[1])

    def test_provider_cycling_and_drive_steady_work_hits_every_provider(self):
        with tempfile.TemporaryDirectory(prefix="tcyc", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            options = torture.build_parser().parse_args(
                ["run", "--binaries", directory, "--root", directory, "--profile", "full", "--seed", "7"]
            )
            with unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True):
                run = torture.TortureRun(options)
            run.chats = {
                "chat-1": {"id": "a1", "provider": "claude"},
                "chat-2": {"id": "a2", "provider": "claude"},
                "codex-1": {"id": "a3", "provider": "codex"},
                "codex-2": {"id": "a4", "provider": "codex"},
                "agy-1": {"id": "a5", "provider": "agy"},
                "agy-2": {"id": "a6", "provider": "agy"},
            }
            calls = []

            def fake_cli(*args, **kwargs):
                calls.append(args)
                if args[:2] == ("agent", "send"):
                    return 0, {"ok": True, "data": {"run": {"id": f"r-{len(calls)}"}, "start": {"Queued": {}}}}, "", ""
                if args[:3] == ("--no-start", "agent", "send"):
                    return 0, {"ok": True, "data": {"run": {"id": f"rr-{len(calls)}"}}}, "", ""
                if args[:2] == ("agent", "requests"):
                    target = args[2]
                    prov = run.chats[target]["provider"]
                    last_prompt = next(
                        a[-1] for a in reversed(calls) if a[:3] == ("agent", "send", target)
                    )
                    tok = last_prompt.split("[torture-prompt: ")[1].split()[0]
                    is_q = "approve=question" in last_prompt
                    allow_id = "allow" if prov == "claude" else ("accept" if prov == "codex" else "allow")
                    return 0, {
                        "ok": True,
                        "data": {
                            "requests": [{
                                "id": f"req-{tok}",
                                "kind": "Question" if is_q else "Approval",
                                "description": f"Run torture command for {tok}",
                                "subject": {"allows": allow_id},
                                "actions": [{"id": allow_id}, {"id": "deny"}],
                                "fields": (
                                    [{"id": "f1", "choices": [{"label": "Yes"}]}] if is_q else []
                                ),
                            }]
                        },
                    }, "", ""
                if args[:1] == ("send",):
                    return 0, {"ok": True, "data": {"message": {"id": f"m-{len(calls)}"}}}, "", ""
                return 0, {"ok": True, "data": {}}, "", ""

            with unittest.mock.patch.object(run, "cli", side_effect=fake_cli):
                for kill_index in range(1, 16):
                    # Clear pending approvals between kills just as post-restart answering does.
                    run.pending_approvals.clear()
                    inflight = run.drive_steady_work(kill_index)
                    if inflight is not None:
                        inflight[0].join(timeout=5.0)

            approval_providers = set()
            for meta in run.accepted_prompts.values():
                prompt = meta["prompt"]
                prov = run.chats[meta["agent"]]["provider"]
                if "approve=" in prompt:
                    approval_providers.add(prov)
                    if prov != "claude":
                        self.assertIn("approve=bash", prompt)
                if "spawn-child=" in prompt:
                    self.assertEqual(prov, "claude")
            self.assertEqual(approval_providers, {"claude", "codex", "agy"})

            fifo_providers = {run.chats[entry["agent"]]["provider"] for entry in run.expected_fifo}
            self.assertEqual(fifo_providers, {"claude", "codex", "agy"})

            mail_senders = {
                run.chats[meta["agent"]]["provider"]
                for meta in run.accepted_prompts.values()
                if meta.get("expected_session_mail")
            }
            self.assertEqual(mail_senders, {"claude", "codex", "agy"})

            reply_targets = {
                run.chats[meta["target"]]["provider"]
                for meta in run.expected_user_replies.values()
            }
            self.assertEqual(reply_targets, {"claude", "codex", "agy"})

            race_providers = {
                run.chats[args[3]]["provider"]
                for args in calls
                if args[:3] == ("--no-start", "agent", "send")
            }
            self.assertEqual(race_providers, {"claude", "codex", "agy"})

    def test_answer_surviving_approvals_resolves_provider_action(self):
        with tempfile.TemporaryDirectory(prefix="tans", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            options = torture.build_parser().parse_args(["run", "--binaries", directory, "--root", directory])
            with unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True):
                run = torture.TortureRun(options)
            run.pending_approvals = {
                "codex-1": {"request_id": "req-c", "kind": "Approval", "token": "tok-c"},
                "muse-1": {"request_id": "req-m", "kind": "Approval", "token": "tok-m"},
            }
            answers = []
            answered_once = set()

            def fake_cli(*args, **kwargs):
                if args[:2] == ("agent", "requests"):
                    if args[2] == "codex-1":
                        return 0, {
                            "ok": True,
                            "data": {"requests": [{
                                "id": "req-c",
                                "kind": "Approval",
                                "subject": {"allows": "decision-0"},
                                "actions": [{"id": "decision-0"}, {"id": "decision-1"}],
                            }]},
                        }, "", ""
                    return 0, {
                        "ok": True,
                        "data": {"requests": [{
                            "id": "req-m",
                            "kind": "Approval",
                            "actions": [{"id": "cancel"}, {"id": "proceed_once"}],
                        }]},
                    }, "", ""
                if args[:2] == ("agent", "answer"):
                    key = (args[2], args[3])
                    if key not in answered_once:
                        answered_once.add(key)
                        answers.append(args)
                        return 0, {"ok": True, "data": {}}, "", ""
                    return 1, None, "", json.dumps({
                        "ok": False,
                        "error": {
                            "kind": "protocol",
                            "message": "That prompt is no longer waiting: it was answered.",
                            "details": {"code": "invalid_request", "retryable": False},
                        },
                    })
                raise AssertionError(f"unexpected cli call: {args}")

            with unittest.mock.patch.object(run, "cli", side_effect=fake_cli):
                run._answer_surviving_approvals(kill_index=1)
            self.assertEqual(run.failures, [])
            self.assertEqual(
                answers,
                [
                    ("agent", "answer", "codex-1", "req-c", "decision-0"),
                    ("agent", "answer", "muse-1", "req-m", "proceed_once"),
                ],
            )

    def test_transient_prelaunch_child_suppression_is_bounded_by_ever_bound(self):
        with tempfile.TemporaryDirectory(prefix="tchild", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            options = torture.build_parser().parse_args(
                ["run", "--binaries", directory, "--root", directory, "--profile", "full"]
            )
            with unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True):
                run = torture.TortureRun(options)
            run.child_agents = {
                "cid-1": {"name": "child-3-1", "token": "ch-1", "source_token": "sp-1", "ever_bound": False}
            }
            phase = {"step": 1}

            def fake_cli(*args, **kwargs):
                if args == ("agent", "status", "cid-1"):
                    if phase["step"] in (1, 3):
                        return 0, {
                            "ok": True,
                            "data": {
                                "agent": {"name": "child-3-1", "closed": False, "session": None},
                                "run": {"state": "Accepted"},
                            },
                        }, "", ""
                    return 0, {
                        "ok": True,
                        "data": {
                            "agent": {"name": "child-3-1", "closed": False, "session": {"Chat": {"id": "s1"}}},
                            "run": {"state": "Running"},
                        },
                    }, "", ""
                if args == ("sessions", "--all"):
                    if phase["step"] == 2:
                        return 0, {"ok": True, "data": {"sessions": [{"agent": "cid-1", "owner": "agent"}]}}, "", ""
                    return 0, {"ok": True, "data": {"sessions": []}}, "", ""
                raise AssertionError(f"unexpected cli call: {args}")

            with unittest.mock.patch.object(run, "cli", side_effect=fake_cli):
                # Step 1: unbound Accepted child missing from sessions --all -> transiently suppressed.
                run._verify_full_features_post_restart(kill_index=3)
                self.assertEqual(run.failures, [])
                self.assertEqual(run.transient_prelaunch_children, 1)
                self.assertFalse(run.child_agents["cid-1"]["ever_bound"])

                # Step 2: child appears in sessions --all -> ever_bound becomes True.
                phase["step"] = 2
                run._verify_full_features_post_restart(kill_index=4)
                self.assertEqual(run.failures, [])
                self.assertTrue(run.child_agents["cid-1"]["ever_bound"])

                # Step 3: once ever_bound=True, disappearing again MUST fail even if Accepted/session=None.
                phase["step"] = 3
                run._verify_full_features_post_restart(kill_index=5)
                self.assertEqual([f["kind"] for f in run.failures], ["child_agent_missing_in_sessions"])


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

    def test_full_profile_installs_codex_and_agy_and_respects_subclass_isolation(self):
        self.assertEqual(torture.PROFILES["full"]["codex_chats"], 2)
        self.assertEqual(torture.PROFILES["full"]["acp_chats"], 2)
        self.assertEqual(torture.PROFILES["smoke"]["codex_chats"], 0)
        self.assertEqual(torture.PROFILES["smoke"]["acp_chats"], 0)
        self.assertEqual(torture.PROFILES["scale"]["codex_chats"], 0)
        self.assertEqual(torture.PROFILES["scale"]["acp_chats"], 0)

        with tempfile.TemporaryDirectory(prefix="tr", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            options = torture.build_parser().parse_args([
                "run", "--binaries", directory, "--root", directory, "--profile", "full",
            ])
            with unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True):
                run = torture.TortureRun(options)
            self.assertEqual((run.codex_chat_count(), run.acp_chat_count(), run.acp_provider()), (2, 2, "agy"))
            run.setup()
            self.assertTrue((root / "bin/codex").is_file())
            self.assertTrue((root / "bin/agy").is_file())
            launches_file = root / "acp/agy/launches"
            self.assertTrue(launches_file.is_file())
            self.assertEqual(launches_file.stat().st_mode & 0o777, 0o600)
            self.assertNotIn("TMPDIR", run.env())

        class IsolatedSubclass(torture.TortureRun):
            include_extra_providers = False

        with tempfile.TemporaryDirectory(prefix="tr", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            # Simulate a subclass parser (such as scripts/prove-update) without codex/acp CLI flags.
            options = torture.argparse.Namespace(
                binaries=directory, root=directory, instance="proof", profile="full",
                terminals=None, chats=4, term_interval=None, kills=1, seed=1,
                pace_min=0.2, pace_max=1.0, kill_at=None, wait_schedules=False,
                restart_via="daemon-start", keep=False, json=False, report=None,
            )
            with unittest.mock.patch.object(IsolatedSubclass, "root_is_prepared", True):
                isolated = IsolatedSubclass(options)
            self.assertEqual((isolated.codex_chat_count(), isolated.acp_chat_count()), (0, 0))
            isolated.setup()
            self.assertFalse((root / "bin/codex").exists())
            self.assertFalse((root / "bin/agy").exists())

    def test_cli_overrides_codex_and_acp_options(self):
        opts = torture.build_parser().parse_args([
            "run", "--profile", "smoke", "--codex-chats", "3", "--acp-chats", "1", "--acp-provider", "muse",
        ])
        self.assertEqual((opts.codex_chats, opts.acp_chats, opts.acp_provider), (3, 1, "muse"))

    def test_cli_kill_at_kind_option_and_work_send_child(self):
        opts = torture.build_parser().parse_args([
            "run", "--kill-at", "agent_dispatch_after_arm_before_input", "--kill-at-kind", "owner",
        ])
        self.assertEqual(opts.kill_at, "agent_dispatch_after_arm_before_input")
        self.assertEqual(opts.kill_at_kind, "owner")
        default_opts = torture.build_parser().parse_args(["run"])
        self.assertEqual(default_opts.kill_at_kind, "prompt")

        with tempfile.TemporaryDirectory(prefix="tw", dir="/var/tmp") as directory:
            root = Path(directory)
            (root / ".cagents-fixture-root").write_text("fixture\n", encoding="utf-8")
            home = root / "home"
            config = root / "claude"
            runtime = root / "run"
            for path in (home, config, runtime):
                path.mkdir(parents=True, exist_ok=True)
            recorded_arm = {}

            def fake_run(cmd, **kwargs):
                arm_path = home / ".cagents-torture-kill-arm"
                recorded_arm["contents"] = arm_path.read_text(encoding="utf-8") if arm_path.is_file() else None
                recorded_arm["cmd"] = cmd
                return torture.subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps({"ok": True, "data": {"run": {"id": "run-owner-1"}}}), stderr=""
                )

            env_patch = {
                "HOME": str(home),
                "CLAUDE_CONFIG_DIR": str(config),
                "XDG_RUNTIME_DIR": str(runtime),
            }
            prompt = (
                "Send owner prompt [torture-prompt: ptok-1 steps=1 sleep=0.05 "
                "send-child=fault-child-1 child-token=otok-1 arm-fault=agent_dispatch_after_arm_before_input]"
            )
            with (
                unittest.mock.patch.dict(torture.os.environ, env_patch, clear=False),
                unittest.mock.patch.object(torture.sys, "stdin", io.StringIO(prompt)),
                unittest.mock.patch.object(torture.subprocess, "run", side_effect=fake_run),
                unittest.mock.patch("sys.stdout", new=io.StringIO()),
            ):
                rc = torture.run_provider_work(str(config / "sess-1.jsonl"), "1", "1")
            self.assertEqual(rc, 0)
            self.assertEqual(recorded_arm["contents"], "agent_dispatch_after_arm_before_input\n")
            self.assertIn("fault-child-1", recorded_arm["cmd"])
            ledger_rows = [
                json.loads(line)
                for line in (root / "ledger.jsonl").read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            child_sent = [r for r in ledger_rows if r.get("event") == "child_sent"]
            self.assertEqual(len(child_sent), 1)
            self.assertEqual(child_sent[0]["token"], "otok-1")
            self.assertEqual(child_sent[0]["child_run_id"], "run-owner-1")

    def test_an_agent_says_its_prompt_is_cached_and_ends_only_when_asked(self):
        def frames(step, options):
            with tempfile.TemporaryDirectory(prefix="tr", dir="/var/tmp") as folder:
                (Path(folder) / ".cagents-fixture-root").write_text("fixture\n", encoding="utf-8")
                home = Path(folder) / "home"
                config = home / ".claude"
                config.mkdir(parents=True)
                with (
                    unittest.mock.patch.dict(torture.os.environ, {
                        "HOME": str(home), "CLAUDE_CONFIG_DIR": str(config), "XDG_RUNTIME_DIR": str(home)}),
                    unittest.mock.patch.object(torture.sys, "stdin",
                                               io.StringIO(f"Work [torture-prompt: t steps=1 sleep=0{options}]")),
                    unittest.mock.patch("sys.stdout", new=io.StringIO()) as said,
                ):
                    self.assertEqual(torture.run_provider_work(str(config / "sess-1.jsonl"), "1", step), 0)
                return [json.loads(line) for line in said.getvalue().splitlines()]

        cached = [frame["event"]["message"]["usage"]["cache_creation"]["ephemeral_5m_input_tokens"]
                  for frame in frames("1", " cache=5m") if frame.get("type") == "stream_event"]
        self.assertEqual(len(cached), 1)
        self.assertGreater(cached[0], 0)
        self.assertFalse([frame for frame in frames("1", "") if frame.get("type") == "stream_event"])
        self.assertEqual(frames("2", " then=exit")[-1], {"_exit": 0})
        self.assertEqual(frames("2", "")[-1], {"_end": True})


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


class DarwinPlatformTests(unittest.TestCase):
    def test_darwin_path_budget_and_allowed_prefixes(self):
        with unittest.mock.patch.object(torture.sys, "platform", "darwin"):
            self.assertTrue(torture.is_darwin())
            self.assertEqual(torture.unix_path_limit(), 103)
            self.assertEqual(torture.default_temp_dir(), "/private/tmp")
            # 18-byte /private/tmp/t1a2b + /rt/cagents-development-torture/native-holders/<uuid> = 101 <= 103.
            self.assertEqual(
                torture.validate_root_path("/private/tmp/t1a2b", "torture", real_home="/Users/tester"),
                Path("/private/tmp/t1a2b"),
            )
            # 23-byte /private/tmp/tr12345678 exceeds Darwin's 103-byte sun_path limit (106 > 103).
            with self.assertRaisesRegex(ValueError, "103 bytes"):
                torture.validate_root_path("/private/tmp/tr12345678", "torture", real_home="/Users/tester")
            # /dev/shm is Linux-only.
            with self.assertRaisesRegex(ValueError, "/private/tmp"):
                torture.validate_root_path("/dev/shm/t1", "torture", real_home="/Users/tester")

    def test_darwin_workspace_db_and_env(self):
        with tempfile.TemporaryDirectory(prefix="td", dir="/var/tmp") as directory:
            root = Path(directory)
            for program in ("cagents", "cagentsd"):
                (root / program).write_text("#!/bin/sh\n")
                (root / program).chmod(0o755)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            options = torture.build_parser().parse_args(
                ["run", "--binaries", directory, "--root", directory, "--instance", "mac"]
            )
            with (
                unittest.mock.patch.object(torture.sys, "platform", "darwin"),
                unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True),
                unittest.mock.patch.object(torture, "validate_root_path", return_value=root),
            ):
                run = torture.TortureRun(options)
                run.runtime_subdir = root / "rt/cagents-development-mac"
                self.assertEqual(run.data_home, root / "home/Library/Application Support")
                expected_db = (
                    root / "home/Library/Application Support/dev.cagents.cagents-development-mac/workspace-model.sqlite3"
                )
                self.assertEqual(run.workspace_db_path, expected_db)
                env = run.env()
                path_parts = env["PATH"].split(os.pathsep)
                self.assertIn("/opt/homebrew/bin", path_parts)
                self.assertLess(path_parts.index("/opt/homebrew/bin"), path_parts.index("/usr/bin"))
                self.assertEqual(env["LANG"], "en_US.UTF-8")

    def test_darwin_procargs2_and_bsdinfo_parsers(self):
        raw = (
            torture.struct.pack("i", 3)
            + b"/Users/me/Library/Application Support/cagents-install/versions/0.2.20/bin/cagentsd\0\0\0"
            + b"cagentsd\0--supervised\0--flag\0"
            + b"HOME=/private/tmp/t1a2b/home\0XDG_RUNTIME_DIR=/private/tmp/t1a2b/rt\0"
            + b"APP_DIR=/Users/me/Library/Application Support/cagents\0\0"
            + b"executable_path=/ignored\0"
        )
        parsed = torture.parse_darwin_procargs2(raw)
        self.assertIsNotNone(parsed)
        argv, env = parsed
        self.assertEqual(argv, [b"cagentsd", b"--supervised", b"--flag"])
        self.assertEqual(
            env,
            [
                b"HOME=/private/tmp/t1a2b/home",
                b"XDG_RUNTIME_DIR=/private/tmp/t1a2b/rt",
                b"APP_DIR=/Users/me/Library/Application Support/cagents",
            ],
        )
        self.assertEqual(torture.parse_darwin_procargs2(torture.struct.pack("i", 0) + b"/bin/x"), ([], []))
        self.assertIsNone(torture.parse_darwin_procargs2(b"\x01\x00"))
        self.assertIsNone(torture.parse_darwin_procargs2(torture.struct.pack("i", -1) + b"/bin/x\0"))

        bsd = bytearray(torture._DARWIN_BSDINFO_SIZE)
        torture.struct.pack_into("I", bsd, 4, 3)  # SSLEEP -> "S"
        torture.struct.pack_into("I", bsd, 12, 4242)
        torture.struct.pack_into("I", bsd, 16, 1001)
        torture.struct.pack_into("QQ", bsd, 120, 1700000000, 123456)
        self.assertEqual(
            torture.parse_darwin_bsdinfo(bytes(bsd), expected_pid=4242),
            ("S", 1001, 1700000000_123456),
        )
        torture.struct.pack_into("I", bsd, 4, 5)  # SZOMB -> "Z"
        self.assertEqual(torture.parse_darwin_bsdinfo(bytes(bsd), expected_pid=4242)[0], "Z")
        self.assertIsNone(torture.parse_darwin_bsdinfo(bytes(bsd), expected_pid=9999))
        self.assertIsNone(torture.parse_darwin_bsdinfo(b"short"))

    def test_darwin_process_pin_and_cgroup_noop(self):
        class FakeKqueue:
            def __init__(self):
                self.events = []
                self.closed = False

            def control(self, changelist, max_events, timeout):
                self.events.extend(changelist)
                return []

            def fileno(self):
                return 77

            def close(self):
                self.closed = True

        fake_kq = FakeKqueue()
        with (
            unittest.mock.patch.object(torture.sys, "platform", "darwin"),
            unittest.mock.patch.object(torture.select, "kqueue", return_value=fake_kq, create=True),
            unittest.mock.patch.object(
                torture.select, "kevent", side_effect=lambda ident, **kw: (ident, kw), create=True
            ),
            unittest.mock.patch.object(torture.select, "KQ_FILTER_PROC", -5, create=True),
            unittest.mock.patch.object(torture.select, "KQ_EV_ADD", 1, create=True),
            unittest.mock.patch.object(torture.select, "KQ_EV_ENABLE", 4, create=True),
            unittest.mock.patch.object(torture.select, "KQ_NOTE_EXIT", 0x80000000, create=True),
            unittest.mock.patch.object(torture, "read_proc_stat", return_value=("S", 1, 555)),
        ):
            self.assertIsNone(torture.read_proc_cgroup_scope(1234))
            pin = torture.ProcessPin(1234)
            self.assertEqual(pin.fileno(), 77)
            self.assertEqual(pin.start_ticks, 555)
            with (
                unittest.mock.patch.object(torture.select, "select", return_value=([], [], [])),
                unittest.mock.patch.object(torture.os, "kill") as killed,
            ):
                pin.send_signal(torture.signal.SIGKILL)
                killed.assert_called_once_with(1234, torture.signal.SIGKILL)
            torture.close_process_pin(pin)
            self.assertTrue(fake_kq.closed)
            # Closing a second time is safe.
            torture.close_process_pin(pin)
            # Invalid or init PIDs are rejected before creating a kqueue pin.
            for bad_pid in (-1, 0, 1):
                with self.assertRaises(ValueError):
                    torture.ProcessPin(bad_pid)

    def test_darwin_verify_live_processes_matches_unlinked_cloned_images(self):
        with tempfile.TemporaryDirectory(prefix="tdi", dir="/var/tmp") as directory:
            root = Path(directory)
            (root / "bin").mkdir()
            for program in ("cagents", "cagentsd"):
                (root / "bin" / program).write_text("#!/bin/sh\n")
                (root / "bin" / program).chmod(0o755)
            (root / "rt/images").mkdir(parents=True)
            daemon_bin = (root / "bin/cagentsd").resolve()
            options = torture.build_parser().parse_args(
                ["run", "--binaries", str(root / "bin"), "--root", str(root), "--instance", "mac"]
            )
            with (
                unittest.mock.patch.object(torture.sys, "platform", "darwin"),
                unittest.mock.patch.object(torture.TortureRun, "root_is_prepared", True),
                unittest.mock.patch.object(torture, "validate_root_path", return_value=root),
            ):
                run = torture.TortureRun(options)
                cloned_term = str(root / "rt/images/200-0/cagentsd")
                cloned_native = str(root / "rt/images/200-1/cagentsd")
                # Also verify parse_darwin_procargs2_full extracts exec_path cleanly.
                raw_clone = (
                    torture.struct.pack("i", 2)
                    + cloned_term.encode() + b"\0\0"
                    + b"cagentsd\0--cagents-terminal-holder\0"
                    + f"HOME={root}/home\0\0".encode()
                )
                exec_path, argv_b, _ = torture.parse_darwin_procargs2_full(raw_clone)
                self.assertEqual(exec_path, cloned_term)
                self.assertEqual(argv_b, [b"cagentsd", b"--cagents-terminal-holder"])

                # Simulate Darwin unlinked own_image() holders (proc_exe -> "" or unlinked path)
                # alongside an unrelated process and a path-traversal spoofing attempt.
                fake_procs = [
                    {
                        "pid": 200, "ppid": 1, "state": "S", "start_ticks": 10,
                        "exe": str(daemon_bin), "exec_path": str(daemon_bin),
                        "argv": [str(daemon_bin), "--supervised"], "scope": None,
                    },
                    {
                        "pid": 201, "ppid": 200, "state": "S", "start_ticks": 11,
                        "exe": "", "exec_path": cloned_term,
                        "argv": [cloned_term, "--cagents-terminal-holder"], "scope": None,
                    },
                    {
                        "pid": 202, "ppid": 200, "state": "S", "start_ticks": 12,
                        "exe": cloned_native, "exec_path": cloned_native,
                        "argv": [cloned_native, "--cagents-native-actor"], "scope": None,
                    },
                    {
                        "pid": 203, "ppid": 200, "state": "S", "start_ticks": 13,
                        "exe": "", "exec_path": str(root / "rt/images/200-2/../../evil/cagentsd"),
                        "argv": ["cagentsd", "--unexpected-flag"], "scope": None,
                    },
                ]
                holder_recs = {"t1": {"holder": {"pid": 201, "start": 11}}}
                native_recs = {"s1": {"holder": {"pid": 202, "start": 12}}}
                with unittest.mock.patch.object(torture, "discover_root_processes", return_value=fake_procs):
                    run.verify_live_processes(1, 200, holder_recs, native_recs)
                self.assertEqual(run.failures, [])
                # Verify traversal attempt is NOT treated as a daemon image.
                self.assertFalse(
                    torture.is_daemon_program_process(fake_procs[3], run.daemon_programs(), run.runtime)
                )


class StartStepsAndSlowLogTests(unittest.TestCase):
    def _make_bins(self, base):
        bins = base / "bins"
        bins.mkdir(parents=True, exist_ok=True)
        for program in ("cagents", "cagentsd"):
            stub = bins / program
            stub.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            stub.chmod(0o755)
        return bins

    def test_parse_start_steps_variants_and_edge_cases(self):
        line1 = (
            '2026-12-25T13:21:31Z  INFO cagents_host::host: cagents daemon is ready '
            'instance="development-torture" answering_ms=11 ready_ms=250 helpers=2 slowest_helper_ms=7 '
            'parts_ms="lease 0.4, own records 12.5, Work board 23.2, bundled CLI 3.1, other services 4.0"\n'
        )
        parsed = torture.parse_start_steps(line1)
        self.assertEqual(
            parsed,
            {
                "answering_ms": 11,
                "ready_ms": 250,
                "helpers": 2,
                "slowest_helper_ms": 7,
                "parts_ms": {
                    "lease": 0.4,
                    "own records": 12.5,
                    "Work board": 23.2,
                    "bundled CLI": 3.1,
                    "other services": 4.0,
                },
            },
        )

        # Multiple starts: returns the LAST complete ready line.
        line2 = (
            '2026-12-25T13:21:35Z  INFO cagents_host::host: cagents daemon is ready '
            'answering_ms=22 ready_ms=410 parts_ms="lease 1.0, Work board 80.5, "\n'
        )
        self.assertEqual(
            torture.parse_start_steps(line1 + "2026 INFO cagentsd: starting cagentsd\n" + line2),
            {"answering_ms": 22, "ready_ms": 410, "parts_ms": {"lease": 1.0, "Work board": 80.5}},
        )

        # Truncated trailing ready line (no newline) is ignored.
        truncated = line2.rstrip("\n")
        self.assertIsNone(torture.parse_start_steps(truncated))
        self.assertEqual(torture.parse_start_steps(line1 + truncated), parsed)

        # Optional integer fields may be omitted independently, and trailing word boundary rejects malformed ints.
        only_parts = 'INFO cagents daemon is ready parts_ms="lease 2.5"\n'
        self.assertEqual(torture.parse_start_steps(only_parts), {"parts_ms": {"lease": 2.5}})
        only_ready = 'INFO cagents daemon is ready ready_ms=77 parts_ms="lease 2.5"\n'
        self.assertEqual(
            torture.parse_start_steps(only_ready),
            {"ready_ms": 77, "parts_ms": {"lease": 2.5}},
        )
        malformed_int = 'INFO cagents daemon is ready answering_ms=10abc ready_ms=77 parts_ms="lease 2.5"\n'
        self.assertEqual(
            torture.parse_start_steps(malformed_int),
            {"ready_ms": 77, "parts_ms": {"lease": 2.5}},
        )

        # Missing or malformed parts_ms -> None (including when a later complete line lacks parts_ms).
        for bad in (
            "",
            None,
            "2026 INFO cagentsd: starting cagentsd\n",
            "2026 INFO cagents daemon is ready answering_ms=5 ready_ms=10\n",
            '2026 INFO cagents daemon is ready parts_ms=""\n',
            '2026 INFO cagents daemon is ready parts_ms=" , "\n',
            '2026 INFO cagents daemon is ready parts_ms="missingnumber"\n',
            '2026 INFO cagents daemon is ready parts_ms="lease notanumber"\n',
            '2026 INFO cagents daemon is ready parts_ms="lease nan"\n',
            '2026 INFO cagents daemon is ready parts_ms="lease inf"\n',
            line1 + "2026 INFO cagents daemon is ready answering_ms=5 ready_ms=10\n",
        ):
            with self.subTest(bad=bad):
                self.assertIsNone(torture.parse_start_steps(bad))

    def test_summarize_format_and_is_slow_start(self):
        empty = torture.summarize_start_steps([None, "bad"])
        self.assertEqual(empty["count"], 0)
        self.assertEqual(empty["parts"], {})
        self.assertIsNone(empty["slowest_part"])
        self.assertEqual(empty["answering"], torture.summarize_timings([]))
        self.assertEqual(empty["ready"], torture.summarize_timings([]))
        self.assertEqual(torture.format_start_steps_summary({"start_steps": empty}), "")
        self.assertEqual(torture.format_start_steps_summary({}), "")
        self.assertEqual(torture.format_start_steps_summary(None), "")

        samples = [
            None,
            {
                "answering_ms": 10,
                "ready_ms": 100,
                "parts_ms": {
                    "Work board": 50.0,
                    "beta": 20.0,
                    "alpha": 20.0,
                    "gamma": 20.0,
                    "tiny": 1.0,
                },
            },
            {
                "answering_ms": 30,
                "ready_ms": 300,
                "parts_ms": {
                    "Work board": 90.0,
                    "beta": 20.0,
                    "alpha": 20.0,
                    "gamma": 20.0,
                    "tiny": 3.0,
                },
            },
            {
                "answering_ms": 20,
                "ready_ms": 200,
                "parts_ms": {
                    "Work board": 70.0,
                    "beta": 40.0,  # median 20.0, worst 40.0 -> ahead of alpha/gamma
                    "alpha": 20.0,  # median 20.0, worst 20.0 -> ahead of gamma by name
                    "gamma": 20.0,
                    "tiny": 2.0,
                },
            },
        ]
        summary = torture.summarize_start_steps(samples)
        self.assertEqual(summary["count"], 3)
        self.assertEqual(summary["answering"]["median_ms"], 20.0)
        self.assertEqual(summary["ready"]["worst_ms"], 300.0)
        self.assertEqual(
            list(summary["parts"].keys()),
            ["Work board", "beta", "alpha", "gamma", "tiny"],
        )
        self.assertEqual(
            summary["slowest_part"],
            {"name": "Work board", **summary["parts"]["Work board"]},
        )

        line_no_slow = torture.format_start_steps_summary({"start_steps": summary})
        self.assertIn("answering(med/p95/max)=20.0/30.0/30.0ms", line_no_slow)
        self.assertIn("ready(med/p95/max)=200.0/300.0/300.0ms", line_no_slow)
        self.assertIn("Work board=70.0/90.0ms", line_no_slow)
        self.assertIn("beta=20.0/40.0ms", line_no_slow)
        self.assertIn("alpha=20.0/20.0ms", line_no_slow)
        self.assertNotIn("gamma=", line_no_slow)
        self.assertNotIn("slow_start_log=", line_no_slow)

        line_with_slow = torture.format_start_steps_summary({
            "start_steps": summary,
            "slow_start_log": "/var/tmp/torture-slow-starts-1-2.log",
        })
        self.assertIn("slow_start_log=/var/tmp/torture-slow-starts-1-2.log", line_with_slow)

        # is_slow_start boundary checks (strictly > 2000.0 ms, finite values only).
        self.assertFalse(torture.is_slow_start())
        self.assertFalse(
            torture.is_slow_start(
                first_answer_ms=2000.0,
                usable_ms=2000.0,
                start_steps={"ready_ms": 2000, "answering_ms": 2000},
                ready_wait_timed_out_ms=2000.0,
            )
        )
        self.assertFalse(torture.is_slow_start(first_answer_ms=float("inf"), usable_ms=float("nan")))
        self.assertTrue(torture.is_slow_start(first_answer_ms=2000.1))
        self.assertTrue(torture.is_slow_start(usable_ms=2000.1))
        self.assertTrue(torture.is_slow_start(start_steps={"ready_ms": 2001}))
        self.assertTrue(torture.is_slow_start(start_steps={"answering_ms": 2001}))
        self.assertTrue(torture.is_slow_start(ready_wait_timed_out_ms=2000.1))
        self.assertFalse(torture.is_slow_start(start_steps=None))

    def test_daemon_log_env_and_offset_reading_fast_exits(self):
        with tempfile.TemporaryDirectory(prefix="tss", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            options = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root), "--instance", "steps",
            ])
            run = torture.TortureRun(options)
            run.setup()

            # setup() must not pre-create daemon.log and env() must stay untouched.
            self.assertFalse(run.daemon_log_path.exists())
            base_env = run.env()
            self.assertNotIn("CAGENTS_LOCAL_DEBUG", base_env)
            self.assertNotIn("CAGENTS_DEVELOPMENT_DAEMON_LOG", base_env)

            injected = run._daemon_log_env({"EXTRA": "yes"})
            self.assertEqual(injected["CAGENTS_LOCAL_DEBUG"], "1")
            self.assertEqual(injected["CAGENTS_DEVELOPMENT_DAEMON_LOG"], str(run.daemon_log_path))
            self.assertEqual(injected["EXTRA"], "yes")

            # Release fast-exit: missing file returns (None, "", None) without sleeping.
            with unittest.mock.patch.object(torture.time, "sleep") as sleep_mock:
                self.assertEqual(run._read_start_steps_since(0, timeout=5.0), (None, "", None))
                sleep_mock.assert_not_called()

            # Start 1 writes to daemon.log; offset isolates Start 2 from Start 1.
            s1 = (
                '2026 INFO cagentsd: starting cagentsd\n'
                '2026 INFO cagents_host::host: cagents daemon is ready '
                'answering_ms=10 ready_ms=110 parts_ms="lease 1.0, own records 10.0"\n'
            )
            run.daemon_log_path.write_text(s1, encoding="utf-8")
            steps1, raw1, timed_out1 = run._read_start_steps_since(0, timeout=1.0)
            self.assertEqual(steps1, {"answering_ms": 10, "ready_ms": 110, "parts_ms": {"lease": 1.0, "own records": 10.0}})
            self.assertEqual(raw1, s1)
            self.assertIsNone(timed_out1)

            off2 = run._daemon_log_size()
            # Release fast-exit: size <= offset returns (None, "", None) without sleeping.
            with unittest.mock.patch.object(torture.time, "sleep") as sleep_mock:
                self.assertEqual(run._read_start_steps_since(off2, timeout=5.0), (None, "", None))
                sleep_mock.assert_not_called()

            s2 = (
                '2026 INFO cagentsd: starting cagentsd\n'
                '2026 INFO cagents_host::host: cagents daemon is ready '
                'answering_ms=25 ready_ms=225 parts_ms="Work board 95.5"\n'
            )
            with open(run.daemon_log_path, "a", encoding="utf-8") as stream:
                stream.write(s2)
            steps2, raw2, timed_out2 = run._read_start_steps_since(off2, timeout=1.0)
            self.assertEqual(steps2, {"answering_ms": 25, "ready_ms": 225, "parts_ms": {"Work board": 95.5}})
            self.assertEqual(raw2, s2)
            self.assertNotIn("own records", raw2)
            self.assertIsNone(timed_out2)

            # Older binary emitting ready line without parts_ms fast-exits with (None, chunk, None) and no sleep.
            off3 = run._daemon_log_size()
            s3 = "2026 INFO cagents_host::host: cagents daemon is ready instance=\"dev\"\n"
            with open(run.daemon_log_path, "a", encoding="utf-8") as stream:
                stream.write(s3)
            with unittest.mock.patch.object(torture.time, "sleep") as sleep_mock:
                self.assertEqual(run._read_start_steps_since(off3, timeout=5.0), (None, s3, None))
                sleep_mock.assert_not_called()

            # Partial line without newline polls until newline arrives (incremental cursor reads only suffix).
            off4 = run._daemon_log_size()
            partial = '2026 INFO cagents_host::host: cagents daemon is ready ready_ms=42 parts_ms="lease 1.5"'
            with open(run.daemon_log_path, "a", encoding="utf-8") as stream:
                stream.write(partial)

            def finish_line(_):
                with open(run.daemon_log_path, "a", encoding="utf-8") as stream:
                    stream.write("\n")

            with unittest.mock.patch.object(torture.time, "sleep", side_effect=finish_line) as sleep_mock:
                steps4, raw4, timed_out4 = run._read_start_steps_since(off4, timeout=1.0)
                self.assertEqual(steps4, {"ready_ms": 42, "parts_ms": {"lease": 1.5}})
                self.assertEqual(raw4, partial + "\n")
                self.assertIsNone(timed_out4)
                sleep_mock.assert_called_once()

    def test_proof_like_subclass_isolation(self):
        class ProofLikeSubclass(torture.TortureRun):
            include_extra_providers = False

        with tempfile.TemporaryDirectory(prefix="tiso", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            # Simulate scripts/prove-update's Namespace (no capture_start_steps attribute).
            options = torture.argparse.Namespace(
                binaries=str(bins),
                root=str(root),
                instance="proof",
                profile="smoke",
                terminals=0,
                chats=0,
                term_interval=None,
                kills=1,
                seed=99,
                pace_min=0.0,
                pace_max=0.0,
                kill_at=None,
                wait_schedules=False,
                restart_via="daemon-start",
                keep=False,
                json=False,
                report=None,
            )
            run = ProofLikeSubclass(options)
            self.assertFalse(run._captures_start_steps())
            self.assertIsNone(run._daemon_log_env(None))
            self.assertEqual(run._daemon_log_env({"K": "V"}), {"K": "V"})

            # Even if a daemon.log exists, _read_start_steps_since is a 0ms no-op.
            run.daemon_log_path.write_text(
                '2026 INFO cagents daemon is ready answering_ms=5 ready_ms=3500 parts_ms="lease 3500.0"\n',
                encoding="utf-8",
            )
            with unittest.mock.patch.object(torture.time, "sleep") as sleep_mock:
                self.assertEqual(run._read_start_steps_since(0, timeout=5.0), (None, "", None))
                sleep_mock.assert_not_called()

            seen_extra_envs = []

            def fake_cli(*args, extra_env=None, **kwargs):
                seen_extra_envs.append((args, extra_env))
                if args[:2] == ("daemon", "start"):
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                if args[:2] == ("daemon", "status"):
                    return 0, {"ok": True, "data": {"running": True}}, "", ""
                return 0, {"ok": True, "data": {}}, "", ""

            # Simulate a 3.5s start (would trigger slow-start log if enabled).
            tick = iter([0.0, 3.5, 10.0, 13.5, 13.6])
            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli),
                unittest.mock.patch.object(run, "seed_workload"),
                unittest.mock.patch.object(run, "drive_steady_work", return_value=None),
                unittest.mock.patch.object(run, "verify_post_restart"),
                unittest.mock.patch.object(torture, "verify_owned_daemon", side_effect=lambda *a: (next(pids), 42)),
                unittest.mock.patch.object(torture, "close_process_pin"),
                unittest.mock.patch.object(torture, "kill_pidfd", return_value=10.0),
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                unittest.mock.patch.object(torture.time, "sleep"),
                unittest.mock.patch.object(torture.time, "monotonic", side_effect=lambda: next(tick, 14.0)),
            ):
                # verify_owned_daemon is called in start_daemon (init), before kill, and in start_daemon (restart).
                pids = iter([1001, 1001, 1002])
                run.run_kills()
                run.teardown()

            for args, extra_env in seen_extra_envs:
                if args[:2] == ("daemon", "start"):
                    self.assertIsNone(extra_env)

            report = run.report()
            self.assertNotIn("initial_start_steps", report)
            self.assertNotIn("start_steps", report)
            self.assertNotIn("slow_start_log", report)
            self.assertEqual(len(report["kills"]), 1)
            self.assertNotIn("start_steps", report["kills"][0])
            self.assertNotIn("loadavg", report["kills"][0])
            self.assertEqual(list(base.glob("torture-slow-starts-*")), [])

    def test_run_kills_end_to_end_across_daemon_start_and_cli_paths(self):
        for restart_via in ("daemon-start", "cli"):
            with self.subTest(restart_via=restart_via):
                with tempfile.TemporaryDirectory(prefix="te2e", dir="/var/tmp") as tmp:
                    base = Path(tmp)
                    bins = self._make_bins(base)
                    root = base / "r"
                    options = torture.build_parser().parse_args([
                        "run",
                        "--binaries", str(bins),
                        "--root", str(root),
                        "--instance", "e2e",
                        "--kills", "2",
                        "--seed", "42",
                        "--pace-min", "0",
                        "--pace-max", "0",
                        "--restart-via", restart_via,
                    ])
                    run = torture.TortureRun(options)
                    start_logs = iter([
                        (
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=8 ready_ms=90 parts_ms="lease 1.0, own records 15.0"\n'
                        ),
                        (
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=14 ready_ms=210 parts_ms="Work board 120.0, own records 30.0"\n'
                        ),
                        (
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=20 ready_ms=330 parts_ms="Work board 180.0, own records 50.0"\n'
                        ),
                    ])
                    spawn_envs = []
                    events = []

                    def append_next_log(extra_env):
                        spawn_envs.append(extra_env)
                        log_path = Path(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"])
                        with open(log_path, "a", encoding="utf-8") as stream:
                            stream.write(next(start_logs))

                    def fake_cli(*args, extra_env=None, **kwargs):
                        if args[:2] == ("daemon", "start"):
                            append_next_log(extra_env)
                            return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                        if args[:2] == ("agent", "list") and restart_via == "cli":
                            append_next_log(extra_env)
                            return 0, {"ok": True, "data": {"agents": []}}, "", ""
                        if args[:2] == ("daemon", "status"):
                            return 0, {"ok": True, "data": {"running": True}}, "", ""
                        return 0, {"ok": True, "data": {}}, "", ""

                    real_read = run._read_start_steps_since

                    def tracked_read(offset, *, timeout=5.0):
                        events.append(("read_steps", len(run.first_answer_ms), len(run.usable_ms)))
                        return real_read(offset, timeout=timeout)

                    def tracked_verify(kill_index, old_pid, new_pid):
                        events.append(("verify_post_restart", kill_index, len(run.first_answer_ms), len(run.usable_ms)))

                    pid_seq = iter([2001, 2001, 2002, 2002, 2003])
                    with (
                        unittest.mock.patch.object(run, "cli", side_effect=fake_cli),
                        unittest.mock.patch.object(run, "seed_workload"),
                        unittest.mock.patch.object(run, "drive_steady_work", return_value=None),
                        unittest.mock.patch.object(run, "verify_post_restart", side_effect=tracked_verify),
                        unittest.mock.patch.object(run, "_read_start_steps_since", side_effect=tracked_read),
                        unittest.mock.patch.object(torture, "verify_owned_daemon", side_effect=lambda *a: (next(pid_seq), 7)),
                        unittest.mock.patch.object(torture, "close_process_pin"),
                        unittest.mock.patch.object(torture, "kill_pidfd", side_effect=lambda *a: torture.time.monotonic()),
                        unittest.mock.patch.object(torture, "current_loadavg", return_value=[0.5, 0.4, 0.3]),
                        unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                        unittest.mock.patch.object(torture.time, "sleep"),
                    ):
                        run.run_kills()
                        run.teardown()

                    self.assertEqual(len(spawn_envs), 3)
                    for env_dict in spawn_envs:
                        self.assertEqual(env_dict["CAGENTS_LOCAL_DEBUG"], "1")
                        self.assertEqual(env_dict["CAGENTS_DEVELOPMENT_DAEMON_LOG"], str(run.daemon_log_path))

                    # Timing integrity: kill 1 read happened AFTER first_answer_ms & usable_ms (count=1),
                    # and kill 2 read happened AFTER first_answer_ms & usable_ms (count=2).
                    self.assertEqual(
                        events,
                        [
                            ("read_steps", 0, 0),
                            ("verify_post_restart", 1, 1, 0),
                            ("read_steps", 1, 1),
                            ("verify_post_restart", 2, 2, 1),
                            ("read_steps", 2, 2),
                        ],
                    )

                    report = run.report()
                    self.assertEqual(report["failure_count"], 0)
                    self.assertEqual(
                        report["initial_start_steps"],
                        {"answering_ms": 8, "ready_ms": 90, "parts_ms": {"lease": 1.0, "own records": 15.0}},
                    )
                    self.assertEqual(len(report["kills"]), 2)
                    self.assertEqual(report["kills"][0]["start_steps"]["ready_ms"], 210)
                    self.assertEqual(report["kills"][1]["start_steps"]["ready_ms"], 330)
                    self.assertEqual(report["kills"][0]["loadavg"], [0.5, 0.4, 0.3])
                    self.assertEqual(report["kills"][1]["loadavg"], [0.5, 0.4, 0.3])
                    self.assertEqual(report["start_steps"]["count"], 2)
                    self.assertEqual(report["start_steps"]["ready"]["median_ms"], 270.0)
                    self.assertEqual(report["start_steps"]["slowest_part"]["name"], "Work board")
                    self.assertEqual(report["start_steps"]["slowest_part"]["worst_ms"], 180.0)
                    # Fast starts <= 2000ms produce NO slow-start log.
                    self.assertNotIn("slow_start_log", report)
                    self.assertEqual(list(base.glob("torture-slow-starts-*")), [])

    def test_slow_start_log_preserved_with_zero_failures_and_keep_false(self):
        with tempfile.TemporaryDirectory(prefix="tslow", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            options = torture.build_parser().parse_args([
                "run",
                "--binaries", str(bins),
                "--root", str(root),
                "--instance", "slow",
                "--kills", "2",
                "--seed", "77",
                "--pace-min", "0",
                "--pace-max", "0",
            ])
            run = torture.TortureRun(options)
            init_log = (
                '2026 INFO cagentsd: starting cagentsd init-marker\n'
                '2026 INFO cagents_host::host: cagents daemon is ready '
                'answering_ms=50 ready_ms=2500 parts_ms="Work board 2400.0"\n'
            )
            fast_kill_log = (
                '2026 INFO cagentsd: starting cagentsd fast-kill-marker\n'
                '2026 INFO cagents_host::host: cagents daemon is ready '
                'answering_ms=10 ready_ms=120 parts_ms="Work board 80.0"\n'
            )
            slow_kill_log = (
                '2026 INFO cagentsd: starting cagentsd slow-kill-marker\n'
                '2026 INFO cagents_host::host: cagents daemon is ready '
                'answering_ms=30 ready_ms=900 parts_ms="own records 850.0"\n'
            )
            logs_iter = iter([init_log, fast_kill_log, slow_kill_log])

            def fake_cli(*args, extra_env=None, **kwargs):
                if args[:2] == ("daemon", "start"):
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write(next(logs_iter))
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                if args[:2] == ("daemon", "status"):
                    return 0, {"ok": True, "data": {"running": True}}, "", ""
                return 0, {"ok": True, "data": {}}, "", ""

            # Kill 1 is fast (first=100ms, usable=200ms); Kill 2 has usable_ms=2400ms (> 2000ms).
            # Initial start has ready_ms=2500 (> 2000ms).
            clock = [0.0]

            def fake_monotonic():
                return clock[0]

            def fake_replace(kill_index, pinned_pid, pinned_fd):
                new_pid = run.start_daemon()
                if kill_index == 1:
                    clock[0] = 100.1
                    return 100.0, 100.1, new_pid
                clock[0] = 200.2
                return 200.0, 200.2, new_pid

            def fake_verify(kill_index, old_pid, new_pid):
                if kill_index == 1:
                    clock[0] = 100.2  # 200ms usable -> fast
                else:
                    clock[0] = 202.4  # 2400ms usable -> slow

            def fake_cli_with_clock(*args, extra_env=None, **kwargs):
                res = fake_cli(*args, extra_env=extra_env, **kwargs)
                if args[:2] == ("daemon", "start") and clock[0] == 0.0:
                    clock[0] = 0.1  # 100ms init wall time (ready_ms=2500 triggers slow!)
                return res

            pid_seq = iter([3001, 3001, 3002, 3002, 3003])
            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli_with_clock),
                unittest.mock.patch.object(run, "seed_workload"),
                unittest.mock.patch.object(run, "drive_steady_work", return_value=None),
                unittest.mock.patch.object(run, "verify_post_restart", side_effect=fake_verify),
                unittest.mock.patch.object(run, "replace_service", side_effect=fake_replace),
                unittest.mock.patch.object(torture, "verify_owned_daemon", side_effect=lambda *a: (next(pid_seq), 9)),
                unittest.mock.patch.object(torture, "close_process_pin"),
                unittest.mock.patch.object(torture, "current_loadavg", return_value=[1.25, 0.9, 0.5]),
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                unittest.mock.patch.object(torture.time, "sleep"),
                unittest.mock.patch.object(torture.time, "monotonic", side_effect=fake_monotonic),
            ):
                run.run_kills()
                # Match main() order: teardown() deletes root BEFORE report().
                run.teardown()

            self.assertFalse(root.exists(), "keep=False must still remove root")
            report = run.report()
            self.assertEqual(report["failure_count"], 0)
            self.assertIn("slow_start_log", report)
            slow_path = Path(report["slow_start_log"])
            self.assertTrue(slow_path.is_file())
            self.assertEqual(slow_path.parent, base)
            self.assertEqual(slow_path.stat().st_mode & 0o777, 0o600)

            contents = slow_path.read_text(encoding="utf-8")
            self.assertIn("=== slow start: initial seed=77", contents)
            self.assertIn("init-marker", contents)
            self.assertIn("=== slow start: kill_2 seed=77", contents)
            self.assertIn("usable_ms=2400.0", contents)
            self.assertIn("slow-kill-marker", contents)
            self.assertIn("loadavg=[1.25, 0.9, 0.5]", contents)
            self.assertNotIn("fast-kill-marker", contents)

    def test_slow_log_dir_and_keep_root_destinations_and_report_before_teardown(self):
        with tempfile.TemporaryDirectory(prefix="td", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)

            # 1. Explicit --slow-log-dir creates directory and writes 0o600 log there, even if report() precedes teardown().
            out_dir = base / "collected-slow"
            root1 = base / "r1"
            opts1 = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root1), "--instance", "s",
                "--seed", "11", "--slow-log-dir", str(out_dir),
            ])
            run1 = torture.TortureRun(opts1)
            run1._record_slow_start_if_needed(
                "kill_1",
                first_answer_ms=250.0,
                usable_ms=2150.0,
                start_steps={"answering_ms": 40, "ready_ms": 500, "parts_ms": {"lease": 5.0}},
                loadavg=[0.1, 0.2, 0.3],
                raw_log="slice-for-slow-dir\n",
            )
            rep1 = run1.report()
            slow1 = Path(rep1["slow_start_log"])
            self.assertEqual(slow1.parent, out_dir)
            self.assertEqual(slow1.stat().st_mode & 0o777, 0o600)
            self.assertIn("slice-for-slow-dir", slow1.read_text(encoding="utf-8"))
            with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                run1.teardown()
            self.assertFalse(root1.exists())
            self.assertTrue(slow1.is_file())

            # 2. With --keep and no --slow-log-dir, slow log is written inside root/slow-starts.log.
            root2 = base / "r2"
            opts2 = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root2), "--instance", "s",
                "--seed", "12", "--keep",
            ])
            run2 = torture.TortureRun(opts2)
            run2._record_slow_start_if_needed(
                "initial",
                first_answer_ms=2100.0,
                raw_log="slice-inside-kept-root\n",
            )
            with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                run2.teardown()
            rep2 = run2.report()
            slow2 = Path(rep2["slow_start_log"])
            self.assertEqual(slow2, root2 / "slow-starts.log")
            self.assertEqual(slow2.stat().st_mode & 0o777, 0o600)
            self.assertIn("slice-inside-kept-root", slow2.read_text(encoding="utf-8"))

            # 3. Fast run (<= 2000.0ms) creates no slow log in --slow-log-dir either.
            empty_dir = base / "should-stay-empty"
            root3 = base / "r3"
            opts3 = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root3), "--instance", "s",
                "--seed", "13", "--slow-log-dir", str(empty_dir),
            ])
            run3 = torture.TortureRun(opts3)
            run3._record_slow_start_if_needed(
                "kill_1",
                first_answer_ms=2000.0,
                usable_ms=2000.0,
                start_steps={"answering_ms": 100, "ready_ms": 2000, "parts_ms": {"lease": 1.0}},
                raw_log="fast-boundary-slice\n",
            )
            with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                run3.teardown()
            rep3 = run3.report()
            self.assertNotIn("slow_start_log", rep3)
            self.assertFalse(empty_dir.exists())

    def test_run_named_instant_startup_fault_wires_daemon_log_env_and_steps(self):
        with tempfile.TemporaryDirectory(prefix="tki", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            options = torture.build_parser().parse_args([
                "run",
                "--binaries", str(bins),
                "--root", str(root),
                "--instance", "ki",
                "--kill-at", "startup_after_bind_before_restore",
                "--seed", "55",
            ])
            run = torture.TortureRun(options)
            run.home.mkdir(parents=True, exist_ok=True)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            seen_envs = []

            def fake_cli(*args, extra_env=None, **kwargs):
                seen_envs.append((args, extra_env))
                if args[:2] == ("daemon", "start"):
                    log_path = Path(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"])
                    if "CAGENTS_TORTURE_KILL_AT" in extra_env:
                        # Simulate victim writing arm consumption + receipt + dying before ready.
                        arm = Path(extra_env["CAGENTS_TORTURE_ARM_FILE"])
                        arm.unlink(missing_ok=True)
                        Path(extra_env["CAGENTS_TORTURE_RECEIPT_FILE"]).write_text(
                            json.dumps({"instant": "startup_after_bind_before_restore", "pid": 4002}),
                            encoding="utf-8",
                        )
                        with open(log_path, "a", encoding="utf-8") as stream:
                            stream.write("2026 INFO cagentsd: starting cagentsd victim-fault\n")
                        return 1, None, "", "victim killed"
                    if len(seen_envs) == 1:
                        with open(log_path, "a", encoding="utf-8") as stream:
                            stream.write(
                                '2026 INFO cagentsd: starting cagentsd\n'
                                '2026 INFO cagents_host::host: cagents daemon is ready '
                                'answering_ms=9 ready_ms=80 parts_ms="lease 1.0"\n'
                            )
                    else:
                        with open(log_path, "a", encoding="utf-8") as stream:
                            stream.write(
                                '2026 INFO cagentsd: starting cagentsd\n'
                                '2026 INFO cagents_host::host: cagents daemon is ready '
                                'answering_ms=15 ready_ms=160 parts_ms="Work board 90.0"\n'
                            )
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                return 0, {"ok": True, "data": {}}, "", ""

            pids = iter([4001, 4001, 4003])
            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli),
                unittest.mock.patch.object(run, "seed_workload"),
                unittest.mock.patch.object(run, "verify_post_restart"),
                unittest.mock.patch.object(torture, "verify_owned_daemon", side_effect=lambda *a: (next(pids), 5)),
                unittest.mock.patch.object(torture, "close_process_pin"),
                unittest.mock.patch.object(torture, "kill_pidfd", return_value=1.0),
                unittest.mock.patch.object(torture, "read_proc_stat", return_value=None),
                unittest.mock.patch.object(torture, "current_loadavg", return_value=[0.2, 0.3, 0.4]),
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
            ):
                run.run_named_instant()
                run.teardown()

            self.assertEqual(len(seen_envs), 3)
            victim_env = seen_envs[1][1]
            self.assertEqual(victim_env["CAGENTS_TORTURE_KILL_AT"], "startup_after_bind_before_restore")
            self.assertEqual(victim_env["CAGENTS_LOCAL_DEBUG"], "1")
            self.assertEqual(victim_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], str(run.daemon_log_path))

            report = run.report()
            self.assertEqual(report["failure_count"], 0)
            self.assertEqual(report["initial_start_steps"]["ready_ms"], 80)
            self.assertEqual(report["kills"][0]["start_steps"]["ready_ms"], 160)
            self.assertEqual(report["kills"][0]["loadavg"], [0.2, 0.3, 0.4])
            self.assertEqual(report["start_steps"]["slowest_part"]["name"], "Work board")

    def test_cli_autostart_fallback_preserves_offset_when_daemon_already_started(self):
        with tempfile.TemporaryDirectory(prefix="tcf", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            options = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root),
                "--instance", "cf", "--restart-via", "cli",
            ])
            run = torture.TortureRun(options)

            def fake_cli(*args, extra_env=None, **kwargs):
                if args[:2] == ("agent", "list"):
                    # Simulate CLI auto-starting cagentsd (which logs ready), then failing the RPC.
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write(
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=12 ready_ms=155 parts_ms="own records 75.0"\n'
                        )
                    return 1, None, "", "transient list error"
                if args[:2] == ("daemon", "start"):
                    # Fallback sees the daemon already running; unrelated helper stderr arrives without starting cagentsd.
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write("2026 WARN helper: unrelated background stderr line\n")
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                raise AssertionError(f"unexpected cli call: {args}")

            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli),
                unittest.mock.patch.object(torture, "kill_pidfd", return_value=1.0),
                unittest.mock.patch.object(torture, "verify_owned_daemon", return_value=(5002, 8)),
                unittest.mock.patch.object(torture, "close_process_pin"),
            ):
                run.replace_service(1, 5001, 7)
            steps, _, timed_out = run._read_start_steps_since(run._last_start_log_offset, timeout=1.0)
            self.assertEqual(steps, {"answering_ms": 12, "ready_ms": 155, "parts_ms": {"own records": 75.0}})
            self.assertIsNone(timed_out)

            # When fallback start_daemon() genuinely spawns a new daemon ("starting cagentsd"), keep new offset.
            def fake_cli_new_spawn(*args, extra_env=None, **kwargs):
                if args[:2] == ("agent", "list"):
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write(
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=1 ready_ms=999 parts_ms="stale 999.0"\n'
                        )
                    return 1, None, "", "dead"
                if args[:2] == ("daemon", "start"):
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write(
                            '2026 INFO cagentsd: starting cagentsd\n'
                            '2026 INFO cagents_host::host: cagents daemon is ready '
                            'answering_ms=9 ready_ms=111 parts_ms="fresh 50.0"\n'
                        )
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                raise AssertionError(f"unexpected cli call: {args}")

            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli_new_spawn),
                unittest.mock.patch.object(torture, "kill_pidfd", return_value=1.0),
                unittest.mock.patch.object(torture, "verify_owned_daemon", return_value=(5003, 9)),
                unittest.mock.patch.object(torture, "close_process_pin"),
            ):
                run.replace_service(2, 5002, 8)
            steps2, raw2, timed_out2 = run._read_start_steps_since(run._last_start_log_offset, timeout=1.0)
            self.assertEqual(steps2, {"answering_ms": 9, "ready_ms": 111, "parts_ms": {"fresh": 50.0}})
            self.assertNotIn("stale", raw2)
            self.assertIsNone(timed_out2)

    def test_slow_start_log_atomic_unique_allocation_and_symlink_refusal(self):
        with tempfile.TemporaryDirectory(prefix="tuq", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            shared_dir = base / "shared-slow"

            # Two runs sharing the same seed + --slow-log-dir must allocate distinct files via O_EXCL.
            paths = []
            for idx in (1, 2):
                root = base / f"r{idx}"
                opts = torture.build_parser().parse_args([
                    "run", "--binaries", str(bins), "--root", str(root), "--instance", f"u{idx}",
                    "--seed", "4242", "--slow-log-dir", str(shared_dir),
                ])
                run = torture.TortureRun(opts)
                run._record_slow_start_if_needed("kill_1", usable_ms=2500.0, raw_log=f"run-{idx}-slice\n")
                rep = run.report()
                slow_path = Path(rep["slow_start_log"])
                self.assertEqual(slow_path.parent, shared_dir)
                self.assertEqual(slow_path.stat().st_mode & 0o777, 0o600)
                paths.append(slow_path)
                # Appending a second slow start to the SAME run rewrites its own already-allocated path.
                run._record_slow_start_if_needed("kill_2", usable_ms=2600.0, raw_log=f"run-{idx}-second\n")
                with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                    run.teardown()
                self.assertEqual(run.slow_start_log_path, slow_path)
                text = slow_path.read_text(encoding="utf-8")
                self.assertIn(f"run-{idx}-slice", text)
                self.assertIn(f"run-{idx}-second", text)
            self.assertNotEqual(paths[0], paths[1])
            self.assertIn("run-1-slice", paths[0].read_text(encoding="utf-8"))
            self.assertIn("run-2-slice", paths[1].read_text(encoding="utf-8"))

            # Two runs sharing seed + root.parent (keep=False, no --slow-log-dir) also produce distinct files.
            parent_paths = []
            for idx in (3, 4):
                root = base / f"r{idx}"
                opts = torture.build_parser().parse_args([
                    "run", "--binaries", str(bins), "--root", str(root), "--instance", f"u{idx}",
                    "--seed", "4242",
                ])
                run = torture.TortureRun(opts)
                run._record_slow_start_if_needed("initial", first_answer_ms=2300.0, raw_log=f"parent-{idx}\n")
                with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                    run.teardown()
                parent_paths.append(Path(run.report()["slow_start_log"]))
            self.assertNotEqual(parent_paths[0], parent_paths[1])
            self.assertEqual(parent_paths[0].parent, base)
            self.assertEqual(parent_paths[1].parent, base)

            # O_NOFOLLOW refuses a pre-placed symlink at root / "slow-starts.log" without clobbering target.
            root_sym = base / "rsym"
            victim = base / "victim.txt"
            victim.write_text("must-not-be-overwritten\n", encoding="utf-8")
            opts_sym = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root_sym), "--instance", "sym",
                "--seed", "99", "--keep",
            ])
            run_sym = torture.TortureRun(opts_sym)
            (root_sym / "slow-starts.log").symlink_to(victim)
            run_sym._record_slow_start_if_needed("kill_1", usable_ms=2500.0, raw_log="attacker-payload\n")
            stderr_capture = io.StringIO()
            with unittest.mock.patch("sys.stderr", stderr_capture):
                result = run_sym._persist_slow_start_logs()
            self.assertIsNone(result)
            self.assertIsNone(run_sym.slow_start_log_path)
            self.assertEqual(victim.read_text(encoding="utf-8"), "must-not-be-overwritten\n")
            self.assertIn("could not write slow-start log", stderr_capture.getvalue())

    def test_oversized_raw_log_head_tail_truncation_and_total_cap(self):
        # 1. Pure truncate_log_text preserves head + tail lines within exact byte cap.
        head = "2026 INFO cagentsd: starting cagentsd head-sentinel\n"
        middle = ("2026 DEBUG cagents_host::noise: repetitive diagnostic payload line\n") * 5000
        tail = (
            '2026 INFO cagents_host::host: cagents daemon is ready '
            'answering_ms=20 ready_ms=2500 parts_ms="Work board 2400.0"\n'
        )
        oversized = head + middle + tail
        self.assertGreater(len(oversized.encode("utf-8")), torture.MAX_SLOW_LOG_ENTRY_BYTES)
        truncated = torture.truncate_log_text(oversized, max_bytes=torture.MAX_SLOW_LOG_ENTRY_BYTES)
        self.assertLessEqual(len(truncated.encode("utf-8")), torture.MAX_SLOW_LOG_ENTRY_BYTES)
        self.assertIn("starting cagentsd head-sentinel", truncated)
        self.assertIn("cagents daemon is ready", truncated)
        self.assertIn("[... truncated ", truncated)
        self.assertIn(" bytes ...]", truncated)

        # 2. _read_start_steps_since reads oversized daemon.log in bounded head+tail chunks while still parsing ready line.
        with tempfile.TemporaryDirectory(prefix="tov", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            opts = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root), "--instance", "ov", "--seed", "8",
            ])
            run = torture.TortureRun(opts)
            run.daemon_log_path.write_text(oversized, encoding="utf-8")
            steps, raw_log, timed_out = run._read_start_steps_since(0, timeout=1.0)
            self.assertEqual(steps, {"answering_ms": 20, "ready_ms": 2500, "parts_ms": {"Work board": 2400.0}})
            self.assertIsNone(timed_out)
            self.assertLessEqual(len(raw_log.encode("utf-8")), torture.MAX_SLOW_LOG_ENTRY_BYTES)
            self.assertIn("starting cagentsd head-sentinel", raw_log)
            self.assertIn("cagents daemon is ready", raw_log)
            self.assertIn("[... truncated ", raw_log)

            # 3. Total run cap bounds accumulated slow-start logs on disk/RAM.
            big_slice = "A" * (torture.MAX_SLOW_LOG_ENTRY_BYTES + 1024)
            for idx in range(25):
                run._record_slow_start_if_needed(f"kill_{idx}", usable_ms=3000.0, raw_log=big_slice)
            with unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]):
                run.teardown()
            slow_path = Path(run.report()["slow_start_log"])
            self.assertLessEqual(slow_path.stat().st_size, torture.MAX_SLOW_LOG_TOTAL_BYTES + 256)
            self.assertGreater(run._slow_start_dropped_count, 0)
            self.assertIn("additional slow start(s) omitted", slow_path.read_text(encoding="utf-8"))

    def test_timed_out_initial_start_preserved_in_slow_start_log(self):
        with tempfile.TemporaryDirectory(prefix="tto", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            opts = torture.build_parser().parse_args([
                "run",
                "--binaries", str(bins),
                "--root", str(root),
                "--instance", "to",
                "--kills", "0",
                "--seed", "33",
            ])
            run = torture.TortureRun(opts)
            seen_timeouts = []
            clock = [0.0]

            def fake_cli(*args, extra_env=None, **kwargs):
                if args[:2] == ("daemon", "start"):
                    # Dev daemon started logging but never emitted "cagents daemon is ready" before timeout.
                    with open(extra_env["CAGENTS_DEVELOPMENT_DAEMON_LOG"], "a", encoding="utf-8") as stream:
                        stream.write("2026 INFO cagentsd: starting cagentsd stalled-init-marker\n")
                    clock[0] += 0.1  # fast socket answer (100ms)
                    return 0, {"ok": True, "data": {"socket": str(root / "rt/sub/cagentsd.sock")}}, "", ""
                return 0, {"ok": True, "data": {}}, "", ""

            real_read = run._read_start_steps_since

            def capture_timeout_read(offset, *, timeout=torture.START_STEPS_TIMEOUT):
                seen_timeouts.append(timeout)
                return real_read(offset, timeout=timeout)

            def advance_clock(_):
                clock[0] += 5.0  # advance virtual time past timeout without actually waiting

            with (
                unittest.mock.patch.object(run, "cli", side_effect=fake_cli),
                unittest.mock.patch.object(run, "seed_workload"),
                unittest.mock.patch.object(run, "_read_start_steps_since", side_effect=capture_timeout_read),
                unittest.mock.patch.object(torture, "verify_owned_daemon", return_value=(6001, 4)),
                unittest.mock.patch.object(torture, "close_process_pin"),
                unittest.mock.patch.object(torture, "current_loadavg", return_value=[0.7, 0.6, 0.5]),
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                unittest.mock.patch.object(torture.time, "monotonic", side_effect=lambda: clock[0]),
                unittest.mock.patch.object(torture.time, "sleep", side_effect=advance_clock),
            ):
                run.run_kills()
                run.teardown()

            self.assertEqual(seen_timeouts, [torture.INITIAL_START_STEPS_TIMEOUT])
            report = run.report()
            self.assertEqual(report["failure_count"], 0)
            self.assertIsNone(report["initial_start_steps"])
            self.assertIn("slow_start_log", report)
            slow_path = Path(report["slow_start_log"])
            self.assertTrue(slow_path.is_file())
            contents = slow_path.read_text(encoding="utf-8")
            self.assertIn("=== slow start: initial seed=33", contents)
            self.assertIn("ready_wait_timed_out_ms=15000.0", contents)
            self.assertIn("stalled-init-marker", contents)

    def test_interrupted_teardown_announces_outside_slow_start_log_once(self):
        with tempfile.TemporaryDirectory(prefix="tint", dir="/var/tmp") as tmp:
            base = Path(tmp)
            bins = self._make_bins(base)
            root = base / "r"
            opts = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root), "--instance", "int", "--seed", "61",
            ])
            run = torture.TortureRun(opts)
            run._record_slow_start_if_needed("kill_1", usable_ms=2500.0, raw_log="interrupted-slice\n")
            stderr_capture = io.StringIO()
            with (
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                unittest.mock.patch("sys.stderr", stderr_capture),
            ):
                try:
                    raise KeyboardInterrupt()
                except KeyboardInterrupt:
                    run.teardown()
            out = stderr_capture.getvalue()
            self.assertIn(f"slow_start_log={run.slow_start_log_path}", out)
            self.assertEqual(out.count("slow_start_log="), 1)

            # Normal (non-interrupted) teardown must not duplicate slow_start_log on stderr.
            root2 = base / "r2"
            opts2 = torture.build_parser().parse_args([
                "run", "--binaries", str(bins), "--root", str(root2), "--instance", "ok2", "--seed", "62",
            ])
            run2 = torture.TortureRun(opts2)
            run2._record_slow_start_if_needed("kill_1", usable_ms=2500.0, raw_log="normal-slice\n")
            stderr_normal = io.StringIO()
            with (
                unittest.mock.patch.object(torture, "discover_root_processes", return_value=[]),
                unittest.mock.patch("sys.stderr", stderr_normal),
            ):
                run2.teardown()
            self.assertNotIn("slow_start_log=", stderr_normal.getvalue())
            self.assertTrue(run2.slow_start_log_path.is_file())


if __name__ == "__main__":
    unittest.main()
