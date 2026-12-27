#!/usr/bin/python3
"""Offline authentication and login-terminal controls used by native evidence."""

from pathlib import Path
import os
import runpy
import shutil
import subprocess
import tempfile
import time
import unittest

FIXTURES = Path(__file__).resolve().parent / "fixtures"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60
PEER = runpy.run_path(str(FIXTURES / "codex-child-errors.py"))


class BusyButtonsFixture(unittest.TestCase):
    def test_late_child_approval_replays_before_success_and_accepts_a_refusal(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 17, "method": "turn/start", "params": {
            "threadId": scenario.parent,
            "input": [{"type": "text", "text": "delete-with-late-approval"}],
        }}, "/fixture/home/.codex")
        approval, deletion, late, _, completion = replies[-5:]
        self.assertEqual((approval["id"], deletion["method"], late["id"]),
                         (71, "thread/deleted", 72))
        self.assertTrue(all(frame["params"]["threadId"] == scenario.child
                            for frame in (approval, deletion, late)))
        self.assertEqual(completion["method"], "turn/completed")
        self.assertEqual(completion["params"]["threadId"], scenario.parent)
        self.assertEqual(completion["params"]["turn"]["status"], "completed")
        self.assertEqual(scenario.request({"id": 72, "error": {
            "code": -32602, "message": "This Codex subagent is no longer available",
        }}, "/fixture/home/.codex"), [])

    def test_pending_approval_leaves_the_child_waiting_while_the_parent_finishes(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 17, "method": "turn/start", "params": {
            "threadId": scenario.parent,
            "input": [{"type": "text", "text": "pending-approval"}],
        }}, "/fixture/home/.codex")
        status, approval = (frame for frame in replies
                            if frame.get("method") in ("thread/status/changed",
                                                       "item/commandExecution/requestApproval"))
        self.assertEqual(status["params"]["status"]["activeFlags"], ["waitingOnApproval"])
        self.assertEqual((approval["id"], approval["params"]["threadId"]), (73, scenario.child))
        completed = {frame["params"]["threadId"] for frame in replies
                     if frame.get("method") == "turn/completed"}
        self.assertEqual(completed, {scenario.parent, scenario.sibling})

    def test_request_limit_leaves_more_parent_approvals_pending_than_cagents_holds(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 17, "method": "turn/start", "params": {
            "threadId": scenario.parent,
            "input": [{"type": "text", "text": "request-limit"}],
        }}, "/fixture/home/.codex")
        approvals = [frame for frame in replies
                     if frame.get("method") == "item/commandExecution/requestApproval"]
        self.assertEqual(len({frame["id"] for frame in approvals}), 130)
        self.assertTrue(all(frame["params"]["threadId"] == scenario.parent for frame in approvals))
        self.assertFalse(any(frame.get("method") == "turn/completed"
                             and frame["params"]["threadId"] == scenario.parent for frame in replies))

    def test_a_prompt_is_reported_as_its_turns_first_item(self):
        asked = [{"type": "text", "text": "failed-turn"}]
        for peer in ("Scenario", "SaturatedChildren"):
            with self.subTest(peer=peer):
                scenario = PEER[peer]()
                replies = scenario.request({"id": 17, "method": "turn/start", "params": {
                    "threadId": scenario.parent, "clientUserMessageId": "client-1", "input": asked,
                }}, "/fixture/home/.codex")
                turn = replies[0]["result"]["turn"]["id"]
                message = {"id": f"{turn}-user", "type": "userMessage", "content": asked,
                           "clientId": "client-1"}
                started, reported = replies[1:3]
                self.assertEqual((started["method"], started["params"]["turn"]["items"]),
                                 ("turn/started", []))
                self.assertEqual(reported, {"method": "item/completed", "params": {
                    "threadId": scenario.parent, "turnId": turn, "item": message}})
                self.assertEqual(sum(frame.get("params", {}).get("item", {}).get("type") == "userMessage"
                                     for frame in replies), 1)

    def test_a_reopened_conversation_still_has_its_prompt(self):
        for prompt, status in (("failed-turn", "completed"), ("request-limit", "inProgress")):
            with self.subTest(prompt=prompt):
                scenario = PEER["Scenario"]()
                asked = [{"type": "text", "text": prompt}]
                scenario.request({"id": 17, "method": "turn/start", "params": {
                    "threadId": scenario.parent, "input": asked,
                }}, "/fixture/home/.codex")
                [resumed] = scenario.request({"id": 18, "method": "thread/resume", "params": {
                    "threadId": scenario.parent,
                }}, "/fixture/home/.codex")
                [turn] = resumed["result"]["initialTurnsPage"]["data"]
                self.assertEqual(turn["status"], status)
                self.assertEqual(turn["items"], [
                    {"id": f"{turn['id']}-user", "type": "userMessage", "content": asked}])

    def test_authentication_refusal_is_a_parent_rpc_error_without_child_activity(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 17, "method": "turn/start", "params": {
            "threadId": scenario.parent,
            "input": [{"type": "text", "text": "auth-required"}],
        }}, "/fixture/home/.codex")
        self.assertEqual(replies, [{"id": 17, "error": {
            "code": -32000, "message": "Not logged in. Sign in again to continue."}}])
        self.assertFalse(scenario.turns)
        replies = scenario.request({"id": 18, "method": "turn/start", "params": {
            "threadId": scenario.child,
            "input": [{"type": "text", "text": "auth-required"}],
        }}, "/fixture/home/.codex")
        self.assertEqual(replies, [{"id": 18, "error": {
            "code": -32602, "message": "Prompt the fixture parent"}}])

    def test_login_holds_its_terminal_but_status_ignores_the_delay(self):
        with tempfile.TemporaryDirectory(prefix="codex-login-fixture-", dir="/var/tmp") as directory:
            root = Path(directory)
            (root / ".cagents-fixture-root").touch()
            (root / "bin").mkdir()
            home = root / "home/.codex"
            home.mkdir(parents=True)
            executable = root / "bin/codex"
            shutil.copy2(FIXTURES / "fixture-codex.sh", executable)
            shutil.copytree(FIXTURES / "lib", root / "bin/lib")
            switch = home / "fixture-sign-in-seconds"
            switch.write_text("1\n")
            environment = {"HOME": str(root / "home"), "CODEX_HOME": str(home),
                           "PATH": "/usr/bin:/bin"}

            def login(*arguments):
                return subprocess.run([str(executable), "login", *arguments],
                                      env=environment, capture_output=True, text=True, timeout=HANG_GUARD)

            started = time.monotonic()
            result = login()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertGreaterEqual(time.monotonic() - started, 1)
            switch.write_text("invalid\n")
            self.assertEqual(login("status").returncode, 0)
            result = login()
            self.assertEqual(result.returncode, 2)
            self.assertIn("fixture-sign-in-seconds", result.stderr)

            with tempfile.TemporaryDirectory(prefix="codex-login-outside-", dir="/var/tmp") as outside:
                alias = root / "linked-home"
                alias.symlink_to(outside, target_is_directory=True)
                for refused in [outside, str(alias)]:
                    environment["CODEX_HOME"] = refused
                    result = login()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("fixture-home: refusing CODEX_HOME=", result.stderr)
                    self.assertIn(str(Path(outside).resolve()), result.stderr)


if __name__ == "__main__":
    unittest.main()
