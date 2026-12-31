#!/usr/bin/env python3
"""Focused offline checks for the update rehearsal's Codex compatibility peer."""
import importlib.util
import json
import os
import socket
import subprocess
import sys
from pathlib import Path
import tempfile
import threading
import time
import unittest
import uuid
from unittest import mock



FIXTURES = Path(__file__).resolve().parent / "fixtures"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60


def module(name, filename):
    spec = importlib.util.spec_from_file_location(name, FIXTURES / filename)
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


adapter = module("rehearsal_codex", "rehearsal-codex.py")
peer = module("rehearsal_peer", "codex-tool-rows.py")


class ConfigurationTests(unittest.TestCase):
    def test_retained_server_requires_an_explicit_opt_in(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertFalse(adapter.configure_peer(root))
            path = root / "codex-fixture.json"
            for retained in (False, True):
                path.write_text(json.dumps({"retained": retained}))
                self.assertIs(adapter.configure_peer(root), retained)

    def test_private_configuration_restores_existing_peer_knobs(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory, mock.patch.dict(os.environ):
            root = Path(directory)
            (root / ".cagents-fixture-root").touch()
            (root / "codex-fixture.json").write_text(json.dumps({
                "pause": 90, "never_confirm_interrupt": True, "never_confirm_close": False}))
            adapter.configure_peer(root)
            self.assertEqual(os.environ["CAGENTS_TOOL_ROWS_PAUSE"], "90")
            scenario = peer.Scenario()
            self.assertTrue(scenario.never_confirm_interrupt)
            self.assertFalse(scenario.never_confirm_close)
            configured = module("configured_rehearsal_peer", "codex-tool-rows.py").Scenario()
            replies = configured.request({'id':1,'method':'turn/start','params':{
                'threadId':configured.thread}},str(root))
            self.assertIn({'_sleep':90},replies)

    def test_history_opens_only_the_first_turn_with_earlier_messages(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory, mock.patch.dict(os.environ):
            root = Path(directory)
            (root / ".cagents-fixture-root").touch()
            (root / "codex-fixture.json").write_text(json.dumps({"pause": 1, "history": [5, 200]}))
            adapter.configure_peer(root)
            self.assertEqual(os.environ["CAGENTS_TOOL_ROWS_HISTORY"], "5 200")
            scenario = peer.Scenario()
            def history(turn):
                replies = scenario.notifications(turn)
                completed = next(reply for reply in replies if reply.get("method") == "turn/completed"
                                 and reply["params"]["threadId"] == scenario.thread)
                return [item for item in completed["params"]["turn"]["items"]
                        if item["id"].startswith("history-")], replies
            first, replies = history("first")
            self.assertEqual([item["id"] for item in first], [f"history-{at}" for at in range(5)])
            self.assertTrue(all(len(item["text"]) == len(f"Step {at}: ") + 200
                                for at, item in enumerate(first)))
            started = [reply["params"]["item"]["id"] for reply in replies
                       if reply.get("method") == "item/completed"][:5]
            self.assertEqual(started, [item["id"] for item in first])
            self.assertEqual(history("second")[0], [])

    def test_rejects_unknown_invalid_and_symlink_configuration(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory, mock.patch.dict(os.environ):
            root = Path(directory)
            (root / ".cagents-fixture-root").touch()
            path = root / "codex-fixture.json"
            for settings in ({"arbitrary_env": "value"}, {"pause": True}, {"pause": 0},
                             {"pause": 301}, {"never_confirm_close": "1"}, {"history": 5},
                             {"history": [5]}, {"history": [5, -1]}, {"history": [5, True]},
                             {"retained": "true"}):
                path.write_text(json.dumps(settings))
                with self.subTest(settings=settings), self.assertRaises(ValueError):
                    adapter.configure_peer(root)
            path.unlink()
            target = root / "other.json"
            target.write_text('{}')
            path.symlink_to(target)
            with self.assertRaises(OSError):
                adapter.configure_peer(root)


class ListenerTests(unittest.TestCase):
    def test_accepts_private_runtime_and_old_build_convention(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            runtime = Path(directory)
            path = runtime / "control.sock"
            self.assertEqual(adapter.listener_path(["--listen", f"unix://{path}"], runtime), path)
            old = Path("/tmp") / f"cagents-codex-{uuid.uuid4()}"
            # Check the historical path convention without writing to /tmp.
            # Private-directory ownership is exercised by the real runtime case.
            with mock.patch.object(adapter, "private_directory", return_value=old):
                path = old / "control.sock"
                self.assertEqual(adapter.listener_path([f"--listen=unix://{path}"], runtime), path)

    def test_rejects_public_symlink_existing_and_unrelated_sockets(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            root = Path(directory)
            runtime = root / "runtime"
            runtime.mkdir(mode=0o700)
            public = runtime / "public"
            public.mkdir()
            # Set the mode explicitly: mkdir's mode is masked by the umask, and
            # under 077 the directory would be private, not public.
            public.chmod(0o755)
            unrelated = root / "other"
            unrelated.mkdir(mode=0o700)
            link = runtime / "link"
            link.symlink_to(unrelated, target_is_directory=True)
            existing = runtime / "control.sock"
            existing.touch()
            for path in (public / "control.sock", unrelated / "control.sock",
                         link / "control.sock", existing, runtime / "other.sock"):
                with self.subTest(path=path), self.assertRaises(ValueError):
                    adapter.listener_path(["--listen", f"unix://{path}"], runtime)


class PersistenceTests(unittest.TestCase):
    def start_paused(self, scenario, home):
        replies = scenario.request({"id": 2, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, str(home))
        generations = scenario.playback(replies)
        pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
        scenario.play(replies[:pause], lambda _: None, threading.Lock(), generations)
        return replies[pause + 1:], generations

    def interrupt(self, scenario, thread, home):
        replies = scenario.request({"id": 3, "method": "turn/interrupt", "params": {
            "threadId": thread, "turnId": scenario._latest(thread)["id"]}}, str(home))
        scenario.play(replies, lambda _: None, threading.Lock(), scenario.playback(replies))

    def test_resume_restores_exact_thread_and_history_across_listener_restart(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            first.request({"id": 1, "method": "thread/start"}, directory)
            first.request({"id": 2, "method": "turn/start", "params": {"threadId": first.thread}}, directory)
            restarted = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.assertEqual(restarted.state(), first.state())

            successor = adapter.scenario_class(peer, storage, Path("/second/control.sock"))()
            self.assertNotEqual(successor.thread, first.thread)
            resumed = successor.request({"id": 3, "method": "thread/resume",
                                         "params": {"threadId": first.thread}}, directory)[0]["result"]
            self.assertEqual(resumed["thread"]["id"], first.thread)
            self.assertEqual(resumed["initialTurnsPage"]["data"], [first.latest])
            self.assertEqual(successor.child, first.child)

    def test_a_new_server_tells_the_goal_of_a_saved_thread_before_it_is_resumed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            Path(directory, "fixture-goals").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            first.request({"id": 1, "method": "thread/start"}, directory)
            first.request({"id": 2, "method": "turn/start", "params": {"threadId": first.thread}}, directory)
            successor = adapter.scenario_class(peer, storage, Path("/second/control.sock"))()
            [told] = successor.request({"id": 3, "method": "thread/goal/get", "params": {
                "threadId": first.thread}}, directory)
            self.assertEqual(told, {"id": 3, "result": {"goal": None}})
            resumed = successor.request({"id": 4, "method": "thread/resume",
                                         "params": {"threadId": first.thread}}, directory)[0]["result"]
            self.assertEqual(resumed["initialTurnsPage"]["data"], [first.latest])
            [unknown] = successor.request({"id": 5, "method": "thread/goal/get", "params": {
                "threadId": str(uuid.uuid4())}}, directory)
            self.assertIn("error", unknown)

    def test_model_effort_and_permissions_survive_listener_restart_and_thread_resume(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            first.request({"id": 1, "method": "thread/start"}, directory)
            first.request({"id": 2, "method": "turn/start", "params": {
                "threadId": first.thread, "model": "fixture-mini", "effort": "high"}}, directory)
            first.request({"id": 4, "method": "thread/settings/update", "params": {
                "threadId": first.thread, "approvalPolicy": "never",
                "sandboxPolicy": {"type": "dangerFullAccess"}}}, directory)
            restarted = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.assertEqual((restarted.model, restarted.reasoning), ("fixture-mini", "high"))
            successor = adapter.scenario_class(peer, storage, Path("/second/control.sock"))()
            resumed = successor.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": first.thread}}, directory)[0]["result"]
            self.assertEqual(resumed["model"], "fixture-mini")
            self.assertEqual(resumed["reasoningEffort"], "high")
            self.assertEqual((resumed["approvalPolicy"], resumed["sandbox"]),
                             ("never", {"type": "dangerFullAccess"}))
            self.assertEqual(successor.state(), first.state())

    def test_a_thread_keeps_the_permissions_it_was_started_with(self):
        answering = adapter.answering_peer(module("rehearsal_review", "codex-permission-review.py"))
        for served in (peer, answering):  # the latter is what a rehearsal runs
            with self.subTest(served), tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
                Path(directory, ".cagents-fixture-root").touch()
                storage = Path(directory) / "state"
                first = adapter.scenario_class(served, storage, Path("/first/control.sock"))()
                started = first.request({"id": 1, "method": "thread/start", "params": {
                    "approvalPolicy": "never", "sandbox": "danger-full-access"}}, directory)[0]["result"]
                successor = adapter.scenario_class(served, storage, Path("/second/control.sock"))()
                resumed = successor.request({"id": 2, "method": "thread/resume", "params": {
                    "threadId": first.thread}}, directory)[0]["result"]
                for answer in (started, resumed):
                    self.assertEqual((answer["approvalPolicy"], answer["sandbox"]),
                                     ("never", {"type": "dangerFullAccess"}))

    def test_each_permission_setting_the_peer_keeps_survives_a_listener_restart(self):
        for method, named in (
                ("thread/settings/update", {"approvalPolicy": "never"}),
                ("thread/settings/update", {"sandboxPolicy": {"type": "dangerFullAccess"}}),
                ("thread/settings/update", {"approvalPolicy": "never", "permissions": "strict"}),
                ("thread/resume", {"approvalsReviewer": "user"}),
                ("thread/resume", {"permissions": "strict"})):
            with self.subTest(method=method, named=named), \
                    tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
                Path(directory, ".cagents-fixture-root").touch()
                storage = Path(directory) / "state"
                first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
                first.request({"id": 1, "method": "thread/start"}, directory)
                first.request({"id": 2, "method": method, "params": {
                    "threadId": first.thread, **named}}, directory)
                self.assertTrue(first.state()["permissions"])
                restarted = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
                self.assertEqual(restarted.state(), first.state())

    def test_invalid_model_effort_and_unknown_state_keys_are_rejected(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            scenario = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            scenario.request({"id": 1, "method": "thread/start"}, directory)
            baseline = scenario.state()
            index = next(storage.glob("listener-*.json"))
            for extra in ({"unknown": True}, {"model": None}, {"model": ""}, {"model": 42},
                          {"reasoning": ""}, {"reasoning": 42}, {"reasoning": []},
                          {"permissions": None}, {"permissions": []},
                          {"permissions": {"approvalPolicy": None}},
                          {"permissions": {"approvalPolicy": "never", "sandbox": "readOnly"}},
                          {"permissions": {"activePermissionProfile": "strict"}},
                          {"permissions": {"unknown": True}}):
                index.write_text(json.dumps({**baseline, **extra}))
                with self.subTest(extra=extra), self.assertRaisesRegex(ValueError, "invalid persisted rehearsal"):
                    adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            index.write_text(json.dumps(list(baseline)))
            with self.assertRaisesRegex(ValueError, "invalid persisted rehearsal"):
                adapter.scenario_class(peer, storage, Path("/first/control.sock"))()

    def test_observed_completion_is_saved_without_a_later_request(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            remaining, generations = self.start_paused(first, directory)
            first.play(remaining, lambda _: None, threading.Lock(), generations)
            restarted = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.assertEqual(restarted.state(), first.state())
            for thread in (first.thread, first.child):
                resumed = restarted.request({"id": 4, "method": "thread/resume", "params": {
                    "threadId": thread}}, directory)[0]["result"]
                self.assertEqual(resumed["thread"]["status"]["type"], "idle")
                self.assertEqual(resumed["initialTurnsPage"]["data"][0]["status"], "completed")

    def test_a_request_that_changes_nothing_saves_nothing(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            scenario = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            scenario.request({"id": 1, "method": "thread/start"}, directory)

            def files():
                return {path.name: path.stat().st_ino for path in storage.iterdir()}

            saved = files()
            scenario.request({"id": 2, "method": "model/list"}, directory)
            self.assertEqual(files(), saved)
            scenario.request({"id": 3, "method": "turn/start",
                              "params": {"threadId": scenario.thread}}, directory)
            # Each file against its own number: one that was freed is used again.
            now = files()
            self.assertEqual([name for name in saved if now[name] == saved[name]], [])

    def test_retained_playback_finishes_when_the_original_connection_is_lost(self):
        with tempfile.TemporaryDirectory() as directory:
            storage = Path(directory) / "state"
            scenario = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            remaining, generations = self.start_paused(scenario, directory)
            notifications = adapter.RetainedNotifications()
            lost, received = [], []

            def closed(response):
                lost.append(response)
                raise OSError("the original connection closed")

            notifications.subscribe(closed)
            notifications.subscribe(received.append)
            scenario.play(remaining, notifications.publish, threading.Lock(), generations)
            self.assertEqual(len(lost), 1)
            self.assertEqual(scenario.latest["status"], "completed")
            completed = [frame for frame in received if frame.get("method") == "turn/completed"
                         and frame["params"]["threadId"] == scenario.thread]
            self.assertEqual(len(completed), 1)

    def test_interrupted_parent_and_running_child_survive_listener_replacement(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            remaining, generations = self.start_paused(first, directory)
            self.interrupt(first, first.thread, directory)
            replacement = adapter.scenario_class(peer, storage, Path("/second/control.sock"))()
            parent = replacement.request({"id": 4, "method": "thread/resume", "params": {
                "threadId": first.thread}}, directory)[0]["result"]
            self.assertEqual(parent["initialTurnsPage"]["data"][0]["status"], "interrupted")
            child = replacement.request({"id": 5, "method": "thread/resume", "params": {
                "threadId": first.child}}, directory)[0]["result"]
            self.assertEqual(child["thread"]["status"]["type"], "active")
            self.assertEqual(child["initialTurnsPage"]["data"][0]["status"], "inProgress")
            # Explicitly stop the child in the still-owning original listener;
            # queued frames then cannot overwrite either terminal outcome.
            self.interrupt(first, first.child, directory)
            first.play(remaining, lambda _: None, threading.Lock(), generations)
            final = adapter.scenario_class(peer, storage, Path("/third/control.sock"))()
            final.request({"id": 6, "method": "thread/resume", "params": {
                "threadId": first.thread}}, directory)
            self.assertEqual(final.latest["status"], "interrupted")
            self.assertEqual(final.child_latest["status"], "interrupted")
            states = [item["agentsStates"][final.child]["status"] for item in final.latest["items"]
                      if item["type"] == "collabAgentToolCall"]
            self.assertEqual(states, ["interrupted", "interrupted"])

    def test_unconfirmed_interrupt_survives_listener_replacement(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory, mock.patch.dict(os.environ, {
                "CAGENTS_TOOL_ROWS_NEVER_CONFIRM_INTERRUPT": "1"}):
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            remaining, _ = self.start_paused(first, directory)
            self.interrupt(first, first.thread, directory)
            replacement = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.assertEqual(replacement.state(), first.state())
            sent = []
            replacement.play(remaining, sent.append, threading.Lock(), replacement.playback(remaining))
            self.assertEqual(replacement.latest["status"], "inProgress")
            self.assertFalse(any(frame.get("method") == "turn/completed"
                                 and frame["params"]["threadId"] == first.thread for frame in sent))

    def test_loading_named_history_fences_playback_of_the_previous_allocation(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            remaining, generations = self.start_paused(first, directory)
            other = adapter.scenario_class(peer, storage, Path("/other/control.sock"))()
            self.start_paused(other, directory)
            self.interrupt(other, other.thread, directory)
            self.interrupt(other, other.child, directory)
            first.request({"id": 4, "method": "thread/resume", "params": {
                "threadId": other.thread}}, directory)
            sent = []
            first.play(remaining, sent.append, threading.Lock(), generations)
            self.assertEqual(sent, [])
            self.assertEqual(first.state(), other.state())

    def test_legacy_state_defaults_model_effort_without_inventing_child_completion(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            first = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.start_paused(first, directory)
            legacy = first.state()
            del legacy["child_latest"]
            del legacy["model"]
            del legacy["reasoning"]
            for path in storage.glob("*.json"):
                path.write_text(json.dumps(legacy))
            restarted = adapter.scenario_class(peer, storage, Path("/first/control.sock"))()
            self.assertEqual(restarted.latest, first.latest)
            self.assertIsNone(restarted.child_latest)
            self.assertEqual(restarted.model, "fixture-mini")
            self.assertIsNone(restarted.reasoning)

    def test_probe_listener_does_not_replace_conversation_state(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            storage = Path(directory) / "state"
            conversation = adapter.scenario_class(peer, storage, Path("/chat/control.sock"))()
            conversation.request({"id": 1, "method": "thread/start"}, directory)
            probe = adapter.scenario_class(peer, storage, Path("/probe/control.sock"))()
            probe.request({"id": 2, "method": "account/read"}, directory)
            resumed = adapter.scenario_class(peer, storage, Path("/chat/control.sock"))()
            self.assertEqual(resumed.thread, conversation.thread)
            self.assertNotEqual(resumed.thread, probe.thread)


class PermissionReviewerTests(unittest.TestCase):
    """--permission-reviewer: one Codex peer plays the reviewer, the chat whose
    request it answers and every other conversation exactly as before."""

    def scenario(self, directory):
        Path(directory, ".cagents-fixture-root").touch()
        answering = adapter.answering_peer(module("rehearsal_review", "codex-permission-review.py"))
        scenario = adapter.scenario_class(answering, Path(directory) / "state", Path("/chat/control.sock"))()
        scenario.request({"id": 1, "method": "thread/start", "params": {}}, directory)
        return answering, scenario

    def prompt(self, scenario, text, directory):
        return scenario.request({"id": 2, "method": "turn/start", "params": {
            "threadId": scenario.thread, "input": [{"type": "text", "text": text}]}}, directory)

    def test_the_rehearsal_prompt_waits_on_an_approval_its_answer_finishes(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            _, scenario = self.scenario(directory)
            request = self.prompt(scenario, "Permission rehearsal: run the test suite", directory)[-1]
            self.assertEqual(request["method"], "item/commandExecution/requestApproval")
            self.assertEqual(request["params"]["command"], "cargo test --workspace")
            # Another reply goes to the tool rows, and finishes nothing.
            self.assertEqual(scenario.request({"id": "other", "result": {}}, directory), [])
            self.assertEqual(scenario.latest["status"], "inProgress")
            finished = scenario.request({"id": request["id"], "result": {"decision": "accept"}}, directory)
            self.assertEqual(finished[-1]["method"], "turn/completed")
            self.assertEqual(finished[-2]["params"]["item"]["text"], "All 214 tests pass.")
            # Its finished turn is saved, as a resumed listener reads it.
            resumed = adapter.scenario_class(peer, Path(directory) / "state", Path("/chat/control.sock"))()
            self.assertEqual(resumed.latest["status"], "completed")

    def test_stopping_the_turn_withdraws_its_approval(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            _, scenario = self.scenario(directory)
            request = self.prompt(scenario, "Permission rehearsal: run the test suite", directory)[-1]
            # An interrupt Codex refuses withdraws nothing.
            refused = scenario.request({"id": 3, "method": "turn/interrupt", "params": {
                "threadId": scenario.thread, "turnId": "another"}}, directory)
            self.assertIn("error", refused[0])
            frames = scenario.request({"id": 4, "method": "turn/interrupt", "params": {
                "threadId": scenario.thread, "turnId": scenario.latest["id"]}}, directory)
            self.assertEqual([frame.get("method") for frame in frames],
                             [None, "serverRequest/resolved", "turn/completed", "thread/status/changed"])
            self.assertEqual(frames[1]["params"]["requestId"], request["id"])
            # An answer that crossed it finishes nothing.
            self.assertEqual(scenario.request(
                {"id": request["id"], "result": {"decision": "accept"}}, directory), [])

    def test_the_reviewers_turn_approves_running_the_tests(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            _, scenario = self.scenario(directory)
            # As 0.2.12's src/permission_review.rs writes the reviewer's prompt.
            text = ("You are the Permission reviewer. The person who owns these agent sessions is away. "
                    "Each prompt below is a permission request or question that one of their sessions is "
                    "blocked on.\n\n## Prompt P1\nSession: Permission rehearsal\nTask (written by the person):\n"
                    "~~~~\nPermission rehearsal: run the test suite\n~~~~\nDetails:\n~~~~\n"
                    "cargo test --workspace\n~~~~\nActions (choose one id):\n- `accept`: accept\n"
                    "- `decline`: decline\n")
            frames = self.prompt(scenario, text, directory)
            self.assertEqual(frames[-1]["method"], "turn/completed")
            reply = json.loads(frames[-2]["params"]["item"]["text"])
            self.assertEqual([(row["ref"], row["decision"], row.get("action")) for row in reply["prompts"]],
                             [("P1", "answer", "accept")])

    def test_a_reviewer_told_by_its_thread_approves_running_the_tests(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            _, scenario = self.scenario(directory)
            rules = module("review_rules", "codex-permission-review.py").ANSWERING
            text = ("Decide the permission prompts below by your standing instructions.\n\n## Session\n"
                    "Written by the person, oldest first:\nMessage 1:\n~~~~\n"
                    "Permission rehearsal: run the test suite\n~~~~\n\n### Prompt P1\n"
                    "Details:\n~~~~\ncargo test --workspace\n~~~~\n"
                    "Actions (choose one id):\n- `accept`: accept\n- `decline`: decline\n")
            for method in ("thread/start", "thread/resume"):
                scenario.request({"id": 8, "method": method, "params": {
                    "threadId": scenario.thread, "developerInstructions": rules}}, directory)
                frames = self.prompt(scenario, text, directory)
                self.assertEqual(frames[-1]["method"], "turn/completed")
                reply = json.loads(frames[-2]["params"]["item"]["text"])
                self.assertEqual([(row["ref"], row["action"]) for row in reply["prompts"]],
                                 [("P1", "accept")])
                scenario.latest = None

    def test_other_conversations_play_the_tool_rows(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            _, scenario = self.scenario(directory)
            frames = self.prompt(scenario, "Offline Codex rehearsal", directory)
            plain = peer.Scenario()
            plain.request({"id": 1, "method": "thread/start", "params": {}}, directory)
            expected = plain.request({"id": 2, "method": "turn/start", "params": {
                "threadId": plain.thread, "input": [{"type": "text", "text": "Offline Codex rehearsal"}]}}, directory)
            self.assertEqual([frame.get("method") for frame in frames], [frame.get("method") for frame in expected])
            self.assertNotIn("item/commandExecution/requestApproval", [frame.get("method") for frame in frames])
            self.assertIsNone(scenario.approval)


class RetainedServerTests(unittest.TestCase):
    @staticmethod
    def user_agent(path, version):
        """What a client of `version` is told as it connects."""
        deadline = time.monotonic() + HANG_GUARD
        while not path.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        frame = json.dumps({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "cagents", "version": version}}}).encode()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(HANG_GUARD)
            while True:
                try:
                    connection.connect(str(path))
                    break
                except ConnectionRefusedError:
                    # Bound, and about to listen.
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.01)
            connection.sendall(b"GET / HTTP/1.1\r\nSec-WebSocket-Key: a2V5\r\n\r\n")
            with connection.makefile("rb") as stream:
                while stream.readline() != b"\r\n":
                    pass
                # Masked with zeros, as a client's frame has to be masked.
                connection.sendall(b"\x81\xfe" + len(frame).to_bytes(2, "big") + bytes(4) + frame)
                length = stream.read(2)[1]
                if length == 126:
                    length = int.from_bytes(stream.read(2), "big")
                return json.loads(stream.read(length))["result"]["userAgent"]

    def test_the_user_agent_names_the_client_that_asks(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            root = Path(directory)
            home, runtime = root / "home", root / "rt"
            home.mkdir(mode=0o700)
            runtime.mkdir(mode=0o700)
            (root / "codex-fixture.json").write_text(json.dumps({"retained": True}))
            path = runtime / "control.sock"
            server = subprocess.Popen(
                [sys.executable, "-I", str(FIXTURES / "rehearsal-codex.py"),
                 "app-server", "--listen", f"unix://{path}"],
                env={"PATH": "/usr/bin:/bin", "HOME": str(home), "CODEX_HOME": str(home),
                     "CAGENTS_TOOL_ROWS_FIXTURE_ROOT": str(root), "XDG_RUNTIME_DIR": str(runtime)})
            try:
                agents = [self.user_agent(path, version) for version in ("0.2.21", "0.2.22")]
            finally:
                server.kill()
                server.wait(HANG_GUARD)
            for agent, version in zip(agents, ("0.2.21", "0.2.22")):
                self.assertTrue(agent.endswith(f"(cagents; {version})"), agent)
            self.assertEqual(len({agent.split()[0] for agent in agents}), 1)

class StdioProbeTests(unittest.TestCase):
    def test_account_probe_answers_without_stderr_or_persisted_conversation(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            root = Path(directory)
            home, runtime = root / "home", root / "rt"
            home.mkdir(mode=0o700)
            runtime.mkdir(mode=0o700)
            (root / "codex-fixture.json").write_text(json.dumps({"retained": True}))
            frames = [{"id": 1, "method": "initialize", "params": {}},
                      {"method": "initialized"},
                      {"id": 2, "method": "account/read", "params": {}},
                      {"id": 3, "method": "account/rateLimits/read"},
                      {"id": 4, "method": "model/list", "params": {"limit": 100}}]
            result = subprocess.run([sys.executable, "-I", str(FIXTURES / "rehearsal-codex.py"), "app-server"],
                                    env={"PATH": "/usr/bin:/bin", "HOME": str(home),
                                         "CAGENTS_TOOL_ROWS_FIXTURE_ROOT": str(root),

                                         "CODEX_HOME": str(home), "XDG_RUNTIME_DIR": str(runtime)},
                                    input="".join(json.dumps(frame) + "\n" for frame in frames),
                                    text=True, capture_output=True, timeout=HANG_GUARD)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stderr, "")
            responses = {frame["id"]: frame["result"] for frame in map(json.loads, result.stdout.splitlines())}
            self.assertEqual(set(responses), {1, 2, 3, 4})
            self.assertEqual(responses[1]["userAgent"], "cagents-offline-tool-rows")
            self.assertEqual(responses[2]["account"]["email"], "fixture@invalid")
            self.assertTrue(responses[3]["ordinaryUsageAllowed"])
            self.assertFalse((home / "rehearsal-app-server").exists())
            events = list(map(json.loads, (root / "logs/codex-provider.jsonl").read_text().splitlines()))
            self.assertEqual([event["method"] for event in events if event["event"] == "probe-request"],
                             [frame["method"] for frame in frames])


if __name__ == "__main__":
    unittest.main()
