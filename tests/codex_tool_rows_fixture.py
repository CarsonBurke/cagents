#!/usr/bin/env python3
"""Offline app-server lifecycle contracts; no provider or daemon is started."""
from contextlib import contextmanager, redirect_stderr
import io
import json
from pathlib import Path
import os
import runpy
import socket
import threading
import tempfile
import time
import uuid
import unittest
from unittest import mock


PEER = runpy.run_path(str(Path(__file__).resolve().parent / "fixtures/codex-tool-rows.py"))
# Bounds only a hang; a passing wait returns as soon as its event arrives.
HANG_GUARD = 60


class CodexToolRowsFixture(unittest.TestCase):
    @contextmanager
    def connected_peer(self, never_confirm_close, home="/private/codex"):
        with mock.patch.dict(os.environ, {
                "CAGENTS_TOOL_ROWS_NEVER_CONFIRM_CLOSE": "1" if never_confirm_close else "0"}):
            scenario = PEER["Scenario"]()
        server, client = socket.socketpair()
        server.settimeout(HANG_GUARD)
        client.settimeout(HANG_GUARD)
        done, failures = threading.Event(), []

        def serve():
            try:
                PEER["serve"](server, str(home), scenario, threading.Lock())
            except (EOFError, ConnectionError):
                pass
            except BaseException as error:
                failures.append(error)
            finally:
                server.close()
                done.set()

        worker = threading.Thread(target=serve, daemon=True)
        worker.start()
        try:
            client.sendall(b"GET / HTTP/1.1\r\nHost: fixture\r\nUpgrade: websocket\r\n"
                           b"Connection: Upgrade\r\nSec-WebSocket-Key: dGVzdC1maXh0dXJl\r\n\r\n")
            handshake = bytearray()
            while not handshake.endswith(b"\r\n\r\n"):
                handshake.extend(PEER["transport"].exact(client, 1))
            self.assertTrue(handshake.startswith(b"HTTP/1.1 101 Switching Protocols\r\n"))
            yield client, done
        finally:
            client.close()
            worker.join(HANG_GUARD)
            self.assertFalse(worker.is_alive(), "fixture worker survived its peer's disconnect")
            if failures:
                raise failures[0]

    def paused_turn(self, scenario, home="/private/codex"):
        replies = scenario.request({"id": 1, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, str(home))
        generations = scenario.playback(replies)
        origin = replies[0]["result"]["turn"]["id"]
        pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
        self.publish(scenario, replies[:pause], generations)
        return origin, replies[pause + 1:], generations

    def publish(self, scenario, replies, generations=None):
        sent = []
        scenario.play(replies, sent.append, threading.Lock(),
                      scenario.playback(replies) if generations is None else generations)
        return sent

    def interrupt(self, scenario, thread, turn):
        return scenario.request({"id": 99, "method": "turn/interrupt", "params": {
            "threadId": thread, "turnId": turn}}, "/private/codex")

    def start_paused(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 1, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        generations = scenario.playback(replies)
        pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
        scenario.play(replies[:pause], lambda _: None, threading.Lock(), generations)
        return scenario, replies[pause + 1:], generations

    def confirm_interrupt(self, scenario, thread, request_lock=None):
        lock = request_lock or threading.Lock()
        with lock:
            replies = scenario.request({"id": 2, "method": "turn/interrupt", "params": {
                "threadId": thread, "turnId": scenario._latest(thread)["id"]}}, "/private/codex")
            generations = scenario.playback(replies)
        sent = []
        scenario.play(replies, sent.append, lock, generations)
        self.assertEqual(sent[0], {"id": 2, "result": {}})
        completed = [frame for frame in sent if frame.get("method") == "turn/completed"]
        self.assertEqual(len(completed), 1)
        self.assertEqual(completed[0]["params"]["threadId"], thread)
        self.assertEqual(completed[0]["params"]["turn"]["status"], "interrupted")
        return sent

    def test_limited_fixture_home_reports_a_failed_turn(self):
        with tempfile.TemporaryDirectory(prefix="codex-usage-limit-", dir="/var/tmp") as directory:
            home = Path(directory)
            (home / ".cagents-fixture-root").touch()
            (home / "fixture-enforce-usage").touch()
            (home / "fixture-rate-limits.json").write_text('{"ordinaryUsageAllowed": false}')
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            sent = self.publish(scenario, [reply for reply in replies if "_sleep" not in reply])
            self.assertEqual([reply["method"] for reply in sent[1:]],
                             ["turn/started", "turn/completed", "thread/status/changed"])
            self.assertEqual(scenario.latest["status"], "failed")
            self.assertEqual(scenario.latest["error"]["codexErrorInfo"], "usageLimitExceeded")
            self.assertIsNone(scenario.child_latest)

    def test_private_diagnostics_scene_preserves_original_failed_turn_without_child(self):
        with tempfile.TemporaryDirectory(prefix="codex-row-diagnostics-", dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory)
            (home / "fixture-row-diagnostics").touch()
            # This marker takes precedence even after the web scene ran.
            (home / "fixture-web-rows").touch()
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            generations = scenario.playback(replies)
            pause = next(i for i, reply in enumerate(replies) if "_sleep" in reply)
            self.publish(scenario, replies[:pause], generations)
            self.assertEqual(scenario.latest["status"], "inProgress")
            self.assertIsNone(scenario.child_latest)
            sent = self.publish(scenario, replies[pause + 1:], generations)
            error = next(frame["params"] for frame in sent if frame.get("method") == "error")
            self.assertFalse(error["willRetry"])
            self.assertEqual(scenario.latest["status"], "failed")
            self.assertEqual(scenario.latest["items"], [])
            self.assertEqual(scenario.latest["error"], error["error"])
            self.assertIn("fixture-original-diagnostic", error["error"]["message"])
            self.assertEqual(scenario.request({"id": 2, "method": "thread/list"}, str(home))[0]
                             ["result"]["data"], [])
            resumed = scenario.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, str(home))[0]["result"]
            self.assertEqual(resumed["initialTurnsPage"]["data"], [scenario.latest])

    def test_private_web_scene_publishes_results_without_child_or_diff(self):
        with tempfile.TemporaryDirectory(prefix="codex-web-rows-", dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory)
            (home / "fixture-web-rows").touch()
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            generations = scenario.playback(replies)
            pause = next(i for i, reply in enumerate(replies) if "_sleep" in reply)
            self.publish(scenario, replies[:pause], generations)
            self.assertIsNone(scenario.child_latest)
            self.assertEqual(scenario.latest["items"][0]["type"], "webSearch")
            self.assertEqual(scenario.latest["items"][0]["results"], [])
            self.assertFalse(any(reply.get("method") == "turn/diff/updated" for reply in replies))
            self.assertFalse(any(reply.get("params", {}).get("threadId") == scenario.child
                                 for reply in replies))
            self.publish(scenario, replies[pause + 1:], generations)
            self.assertEqual(scenario.latest["status"], "completed")
            search, answer = scenario.latest["items"]
            self.assertEqual(search["type"], "webSearch")
            self.assertEqual(len(search["results"]), 2)
            self.assertTrue(all(result["url"].startswith("https://example.test/")
                                for result in search["results"]))
            self.assertEqual(answer["text"], "Web references ready.")
            threads = scenario.request({"id": 2, "method": "thread/list"}, str(home))
            self.assertEqual(threads[0]["result"]["data"], [])
            resumed = scenario.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, str(home))
            self.assertEqual(resumed[0]["result"]["initialTurnsPage"]["data"], [scenario.latest])

    def test_private_plan_has_a_step_in_progress_while_the_turn_works(self):
        with tempfile.TemporaryDirectory(prefix="codex-plan-", dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory)
            (home / "fixture-plan").write_text("30\n")
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            pause = next(i for i, reply in enumerate(replies) if "_sleep" in reply)
            self.assertEqual(replies[pause]["_sleep"], 30.0)
            plans = [(i, reply["params"]["plan"]["plan"]) for i, reply in enumerate(replies)
                     if reply.get("method") == "turn/plan/updated"]
            self.assertEqual(len(plans), 2)
            (working, steps), (settled, done) = plans
            self.assertLess(working, pause)
            self.assertGreater(settled, pause)
            self.assertEqual([step["status"] for step in steps],
                             ["completed", "in_progress", "pending"])
            self.assertTrue(all(step["status"] == "completed" for step in done))
            self.assertEqual(replies[-1]["method"], "turn/completed")

    def test_unnamed_child_is_named_only_by_its_own_thread_read(self):
        with tempfile.TemporaryDirectory(prefix="codex-unnamed-child-", dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory)
            (home / "fixture-unnamed-child").touch()
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            states = [reply["params"]["item"]["agentsStates"][scenario.child]
                      for reply in replies
                      if reply.get("params", {}).get("item", {}).get("type") == "collabAgentToolCall"]
            self.assertTrue(states)
            self.assertTrue(all(state["agentNickname"] is None for state in states))
            listed = scenario.request({"id": 2, "method": "thread/list"}, str(home))
            self.assertEqual([thread["agentNickname"] for thread in listed[0]["result"]["data"]],
                             [None])
            read = scenario.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": scenario.child}}, str(home))
            self.assertEqual(read[0]["result"]["thread"]["agentNickname"], "Quinn")

    def test_multi_agent_v2_announces_children_only_by_activity_and_lists_them_once_started(self):
        with tempfile.TemporaryDirectory(prefix="codex-multi-agent-v2-") as directory:
            home = Path(directory)
            (home / "fixture-multi-agent-v2").touch()
            scenario = PEER["Scenario"]()
            children = [scenario.child, scenario.second]
            self.assertEqual(scenario.request({"id": 1, "method": "thread/list"}, str(home))[0]
                             ["result"]["data"], [])
            _, remaining, generations = self.paused_turn(scenario, home)
            methods = [reply.get("method") for reply in remaining]
            items = [reply["params"]["item"] for reply in remaining
                     if reply.get("method", "").startswith("item/")]
            # Like Codex 0.172: no thread/started, and no call names a child.
            self.assertNotIn("thread/started", methods)
            self.assertTrue(all(item.get("receiverThreadIds", []) == [] for item in items
                                if item["type"] == "collabAgentToolCall"))
            started = [item for item in scenario.latest["items"] if item["type"] == "subAgentActivity"]
            self.assertEqual([(item["kind"], item["agentThreadId"], item["agentPath"]) for item in started],
                             [("started", children[0], "/root/review_tool_rows"),
                              ("started", children[1], "/root/check_docs_links")])
            for child in children:
                self.assertEqual(scenario.metadata(child)["status"]["type"], "active")
            listed = scenario.request({"id": 2, "method": "thread/list"}, str(home))[0]["result"]["data"]
            self.assertEqual([(thread["id"], thread["agentNickname"],
                               thread["source"]["subAgent"]["thread_spawn"]["agent_path"])
                              for thread in listed],
                             [(children[1], "Hume", "/root/check_docs_links"),
                              (children[0], "Arendt", "/root/review_tool_rows")])
            # Its history is read with full items, as the app asks for it.
            self.assertEqual(scenario.latest["itemsView"], "full")
            self.publish(scenario, remaining, generations)
            self.assertEqual(scenario.latest["status"], "completed")
            self.assertEqual(scenario.latest["itemsView"], "full")
            self.assertEqual([item["kind"] for item in scenario.latest["items"]
                              if item["type"] == "subAgentActivity"],
                             ["started", "started", "completed", "completed", "interacted", "completed"])
            # Arendt answered a follow-up in a second turn; its history pages
            # both, newest first, so each report finds its answer.
            pages = scenario.request({"id": 4, "method": "thread/turns/list", "params": {
                "threadId": children[0], "sortDirection": "desc"}}, str(home))[0]["result"]["data"]
            self.assertEqual([turn["items"][0]["text"] for turn in pages],
                             [PEER["V2_FOLLOWUP_REPORT"], PEER["V2_CHILDREN"][0][2]])
            self.assertTrue(all(turn["status"] == "completed" for turn in pages))
            for child in children:
                read = scenario.request({"id": 3, "method": "thread/resume", "params": {
                    "threadId": child}}, str(home))[0]["result"]
                self.assertEqual(read["thread"]["status"]["type"], "idle")
                report = read["initialTurnsPage"]["data"][0]
                self.assertEqual(report["status"], "completed")
                self.assertEqual(report["items"][0]["type"], "agentMessage")

    def test_restarted_server_lists_unloaded_children_and_reads_nested_ones_through_parents(self):
        with tempfile.TemporaryDirectory(prefix="codex-nested-child-") as directory:
            home = Path(directory)
            (home / "fixture-nested-child").touch()
            earlier = PEER["Scenario"]()
            for reply in earlier.request({"id": 1, "method": "turn/start", "params": {
                    "threadId": earlier.thread}}, str(home)):
                if "_sleep" not in reply:
                    earlier.observe(reply)
            self.assertEqual(earlier.child_latest["status"], "completed")
            self.assertEqual(earlier.metadata(earlier.child)["status"]["type"], "idle")
            # A new server process restores the history but has loaded nothing.
            scenario = PEER["Scenario"]()
            scenario.restore(earlier.state())
            self.assertEqual(scenario.grandchild, earlier.grandchild)
            scenario.request({"id": 2, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, str(home))
            listed = scenario.request({"id": 3, "method": "thread/list"}, str(home))[0]["result"]["data"]
            self.assertEqual([(thread["id"], thread["parentThreadId"], thread["status"]["type"])
                              for thread in listed],
                             [(scenario.grandchild, scenario.child, "notLoaded"),
                              (scenario.child, scenario.thread, "notLoaded")])
            refused = scenario.request({"id": 4, "method": "thread/resume", "params": {
                "threadId": scenario.grandchild}}, str(home))[0]
            self.assertIn("resume the parent first", refused["error"]["message"])
            for identifier, thread in ((5, scenario.child), (6, scenario.grandchild)):
                read = scenario.request({"id": identifier, "method": "thread/resume", "params": {
                    "threadId": thread}}, str(home))[0]["result"]
                self.assertEqual(read["thread"]["status"]["type"], "idle")

    def test_many_settled_children_are_listed_unloaded_in_pages(self):
        with tempfile.TemporaryDirectory(prefix="codex-settled-", dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-many-settled-children").touch()
            scenario = PEER["Scenario"]()
            call = lambda method, **params: scenario.request(
                {"id": 1, "method": method, "params": params}, home)[0]["result"]
            opened = call("thread/start")
            turn, = opened["initialTurnsPage"]["data"]
            started = [item["agentThreadId"] for item in turn["items"]]
            listed, cursor = [], None
            while True:
                page = call("thread/list", ancestorThreadId=scenario.thread, limit=32,
                            **({"cursor": cursor} if cursor else {}))
                listed += page["data"]
                cursor = page["nextCursor"]
                if cursor is None:
                    break
            self.assertEqual([child["id"] for child in listed], started[::-1])
            self.assertEqual({child["status"]["type"] for child in listed}, {"notLoaded"})
            cut_off = call("thread/resume", threadId=started[3])
            self.assertEqual(cut_off["thread"]["status"], {"type": "idle"})
            self.assertEqual(cut_off["initialTurnsPage"]["data"][0]["status"], "interrupted")

    def test_interrupt_private_web_scene_fences_delayed_results(self):
        with tempfile.TemporaryDirectory(prefix="codex-web-rows-", dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory)
            (home / "fixture-web-rows").touch()
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, str(home))
            generations = scenario.playback(replies)
            pause = next(i for i, reply in enumerate(replies) if "_sleep" in reply)
            self.publish(scenario, replies[:pause], generations)
            interrupted = self.interrupt(scenario, scenario.thread, scenario.latest["id"])
            self.publish(scenario, interrupted)
            self.assertEqual(scenario.latest["status"], "interrupted")
            self.assertEqual(self.publish(scenario, replies[pause + 1:], generations), [])
            self.assertIsNone(scenario.child_latest)
            self.assertNotIn("answer", [item["id"] for item in scenario.latest["items"]])
    def test_rate_limits_come_from_the_fixture_home_when_it_has_them(self):
        import json
        import tempfile
        scenario = PEER["Scenario"]()
        request = {"id": 3, "method": "account/rateLimits/read"}
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            [missing] = scenario.request(request, home)
            self.assertEqual(missing["error"]["code"], -32601)
            limits = {"rateLimits": {"credits": {"hasCredits": True, "balance": "12.5"}}}
            Path(home, "fixture-rate-limits.json").write_text(json.dumps(limits))
            self.assertEqual(scenario.request(request, home), [{"id": 3, "result": limits}])

    def test_scripted_turn_opt_in_reports_prompt_usage_for_its_exact_thread(self):
        import json

        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            usage = {"last": {"inputTokens": 5_000, "cachedInputTokens": 4_200},
                     "total": {"inputTokens": 5_000}}
            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Notes", "answer": "Done.", "items": [], "tokenUsage": usage,
            }))
            reply, *events = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            [observed] = (event for event in events
                          if event.get("method") == "thread/tokenUsage/updated")
            self.assertEqual(observed["params"], {
                "threadId": scenario.thread, "turnId": reply["result"]["turn"]["id"],
                "tokenUsage": usage,
            })

    def test_a_failing_script_retries_then_ends_on_its_error(self):
        import json

        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            done = {"id": "find", "type": "commandExecution", "command": "rg race", "status": "completed"}
            script = {"name": "Race", "answer": "", "items": [done],
                      "failure": {"message": "Request blocked.", "retries": 2}}
            Path(home, "fixture-turn.json").write_text(json.dumps(script))
            _, *events = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            *_, first, second, last, completed = events
            self.assertEqual([event["params"]["willRetry"] for event in (first, second, last)],
                             [True, True, False])
            turn = completed["params"]["turn"]
            self.assertEqual((turn["status"], turn["error"]["message"]), ("failed", "Request blocked."))
            self.assertEqual([item["id"] for item in turn["items"]], ["find"])

            script["failure"]["retries"] = 11
            Path(home, "fixture-turn.json").write_text(json.dumps(script))
            with self.assertRaisesRegex(ValueError, "retries"):
                scenario.request({"id": 2, "method": "turn/start", "params": {
                    "threadId": scenario.thread}}, home)

    def test_a_running_script_reports_its_work_then_holds_its_live_items(self):
        import json

        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            done = {"id": "find", "type": "commandExecution", "command": "rg race", "status": "completed"}
            live = {"id": "suite", "type": "commandExecution", "command": "cargo test"}
            plan = [{"step": "Write the test", "status": "completed"},
                    {"step": "Run the suite", "status": "in_progress"}]
            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Race", "answer": "Done.", "items": [done],
                "running": {"seconds": 900, "plan": plan, "items": [live]},
            }))
            _, *events = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            pause = next(index for index, event in enumerate(events) if "_sleep" in event)
            self.assertEqual(events[pause], {"_sleep": 900})
            before = [(event["method"], event["params"].get("item", {}).get("id"))
                      for event in events[:pause]]
            self.assertEqual(before, [("turn/started", None), ("item/completed", "find"),
                                      ("turn/plan/updated", None), ("item/started", "suite")])
            self.assertEqual(events[pause - 1]["params"]["item"]["status"], "inProgress")
            self.assertEqual(events[pause - 2]["params"]["plan"]["plan"], plan)
            finished = events[-1]["params"]["turn"]
            self.assertEqual((finished["status"], [item["id"] for item in finished["items"]]),
                             ("completed", ["find", "suite", "answer"]))

            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Race", "answer": "Done.", "items": [],
                "running": {"seconds": 7200, "items": [live]},
            }))
            with self.assertRaisesRegex(ValueError, "seconds"):
                scenario.request({"id": 2, "method": "turn/start", "params": {
                    "threadId": scenario.thread}}, home)

    def test_a_running_script_streams_its_thinking_across_its_seconds(self):
        import json

        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Retries", "answer": "Done.", "items": [],
                "running": {"seconds": 6, "items": [], "thinking": "Compare the settings"},
            }))
            _, *events = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            pauses = [event["_sleep"] for event in events if "_sleep" in event]
            self.assertEqual(pauses, [2, 2, 2])
            sent = [event for event in events if "_sleep" not in event]
            self.assertEqual([event["method"] for event in sent], [
                "turn/started", "item/started", *["item/reasoning/summaryTextDelta"] * 3,
                "item/completed", "item/completed", "turn/completed"])
            started, *deltas, whole = (event["params"] for event in sent[1:6])
            self.assertEqual(started["item"]["summary"], [])
            self.assertEqual("".join(delta["delta"] for delta in deltas), "Compare the settings")
            self.assertEqual({delta["itemId"] for delta in deltas}, {whole["item"]["id"]})
            self.assertEqual(whole["item"]["summary"], ["Compare the settings"])

    def test_a_running_script_records_its_thinking_where_it_streamed(self):
        import json

        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            live = {"id": "c1", "type": "commandExecution", "command": "cargo test", "cwd": "/project",
                    "commandActions": [], "aggregatedOutput": "", "exitCode": 0, "status": "completed"}
            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Retries", "answer": "Done.", "items": [],
                "running": {"seconds": 6, "items": [live], "thinking": "Compare the settings"},
            }))
            _, *events = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            started = [event["params"]["item"]["type"] for event in events
                       if event.get("method") == "item/started"]
            self.assertEqual(started, ["commandExecution", "reasoning"])
            recorded = [item["type"] for item in events[-1]["params"]["turn"]["items"]]
            self.assertEqual(recorded, [*started, "agentMessage"])

    def test_each_account_home_has_its_own_login_and_takes_over_a_switched_thread(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            first, second = Path(directory, "first"), Path(directory, "second")
            for home in (first, second):
                home.mkdir()
            read = {"id": 1, "method": "account/read"}
            [shared] = PEER["Scenario"]().request(read, str(first))
            self.assertEqual(shared["result"]["account"]["email"], "fixture@invalid")
            Path(second, "fixture-account-email").write_text("second@invalid\n")
            [own] = PEER["Scenario"]().request(read, str(second))
            self.assertEqual(own["result"]["account"]["email"], "second@invalid")
            Path(second, "fixture-account-key").touch()
            Path(second, "fixture-rate-limits.json").write_text("{}")
            [key] = PEER["Scenario"]().request(read, str(second))
            self.assertEqual(key["result"], {"account": {"type": "apiKey"}, "requiresOpenaiAuth": True})
            [limits] = PEER["Scenario"]().request({"id": 1, "method": "account/rateLimits/read"}, str(second))
            self.assertEqual(limits["error"]["code"], -32600)
            Path(second, "fixture-account-key").unlink()

            original = PEER["Scenario"]()
            original.request({"id": 2, "method": "thread/start", "params": {}}, str(first))
            self.assertEqual(list(first.glob("sessions/*/*/*")), [], "rollouts are opt-in")
            Path(first, "fixture-rollouts").touch()
            original = PEER["Scenario"]()
            original.request({"id": 2, "method": "thread/start", "params": {"cwd": directory}},
                             str(first))
            [written] = first.glob(f"sessions/*/*/*/rollout-*-{original.thread}.jsonl")
            meta = json.loads(written.read_text())
            self.assertEqual((meta["type"], meta["payload"]["id"], meta["payload"]["cwd"]),
                             ("session_meta", original.thread, directory))

            resume = {"id": 3, "method": "thread/resume", "params": {"threadId": original.thread}}
            replacement = PEER["Scenario"]()
            [unknown] = replacement.request(resume, str(second))
            missing = f"no rollout found for thread id {original.thread}"
            self.assertEqual(unknown["error"], {"code": -32600, "message": missing})
            [unread] = replacement.request({**resume, "method": "thread/read"}, str(second))
            self.assertEqual(unread["error"]["message"], f"thread not loaded: {original.thread}")
            copy = second / written.relative_to(first)
            copy.parent.mkdir(parents=True)
            copy.write_bytes(written.read_bytes())
            [resumed] = replacement.request(resume, str(second))
            self.assertEqual(resumed["result"]["thread"]["id"], original.thread)
            self.assertEqual(replacement.thread, original.thread)
            self.assertEqual(resumed["result"]["initialTurnsPage"]["data"], [])

            # What the first home recorded of its turns comes with the copy.
            for turn, prompt, answer in (("one", "Draft the notes.", "Drafted."),
                                         ("two", "Add the steps.", "Added.")):
                PEER["append_turn"](str(first), original.thread, {
                    "id": turn, "items": [{"id": "answer", "type": "agentMessage", "text": answer}]},
                    prompt)
            copy.write_bytes(written.read_bytes())
            Path(second, "fixture-thread-history").touch()
            [replayed] = PEER["Scenario"]().request(resume, str(second))
            said = [(turn["id"], turn["status"],
                     [item.get("text") or item["content"][0]["text"] for item in turn["items"]])
                    for turn in replayed["result"]["initialTurnsPage"]["data"]]
            self.assertEqual(said, [("two", "completed", ["Add the steps.", "Added."]),
                                    ("one", "completed", ["Draft the notes.", "Drafted."])])

    def test_a_resume_is_answered_with_the_permissions_it_names(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            home = Path(directory)
            chosen = {"approvalPolicy": "never", "sandbox": {"type": "workspaceWrite"}}
            Path(home, "fixture-permissions.json").write_text(json.dumps(chosen))
            scenario = PEER["Scenario"]()

            def resumed(**named):
                [reply] = scenario.request({"id": 1, "method": "thread/resume", "params": {
                    "threadId": scenario.thread, **named}}, str(home))
                return {key: reply["result"][key] for key in chosen}

            self.assertEqual(resumed(), chosen)
            held = {**chosen, "sandbox": {"type": "readOnly"}}
            self.assertEqual(resumed(sandbox="read-only"), held)
            self.assertEqual(resumed(), held)
            self.assertEqual(resumed(approvalPolicy="untrusted"),
                             {**held, "approvalPolicy": "untrusted"})

    def test_a_resume_that_configures_the_sandbox_gives_up_the_saved_one(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            home = Path(directory)
            saved = {"type": "workspaceWrite", "networkAccess": True}
            Path(home, "fixture-permissions.json").write_text(
                json.dumps({"approvalPolicy": "never", "sandbox": saved}))
            Path(home, "config.toml").write_text('sandbox_mode = "danger-full-access"\n')
            resume = {"id": 1, "method": "thread/resume"}

            def resumed(**named):
                scenario = PEER["Scenario"]()
                params = {"threadId": scenario.thread, **named}
                [reply] = scenario.request({**resume, "params": params}, str(home))
                return reply["result"]["approvalPolicy"], reply["result"]["sandbox"]

            own = {"type": "dangerFullAccess"}
            self.assertEqual(resumed(config={"web_search": "disabled"}), ("never", saved))
            self.assertEqual(
                resumed(config={"sandbox_workspace_write": {"exclude_slash_tmp": True}}),
                ("never", own))
            Path(home, "fixture-forgets-sandbox").touch()
            self.assertEqual(resumed(), ("never", own))

    def test_a_permission_set_alone_keeps_the_other(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            home = Path(directory)
            chosen = {"approvalPolicy": "never", "sandbox": {"type": "workspaceWrite"}}
            Path(home, "fixture-permissions.json").write_text(json.dumps(chosen))
            scenario = PEER["Scenario"]()
            held = {"type": "workspaceWrite", "writableRoots": [], "networkAccess": False,
                    "excludeTmpdirEnvVar": False, "excludeSlashTmp": False}
            [answer, updated] = scenario.request({"id": 1, "method": "thread/settings/update", "params": {
                "threadId": scenario.thread, "sandboxPolicy": held}}, str(home))
            self.assertEqual(answer["result"], {})
            settings = updated["params"]["threadSettings"]
            self.assertEqual((settings["approvalPolicy"], settings["sandboxPolicy"]), ("never", held))

    def test_a_server_that_resumes_a_thread_in_its_home_replays_the_last_finished_turn(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            earlier = PEER["Scenario"]()
            earlier.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}},
                            str(home))
            resume = {"id": 3, "method": "thread/resume", "params": {"threadId": earlier.thread}}
            # Its goal can be read before it is resumed, and an unknown one's can't.
            Path(home, "fixture-idle-goal.json").write_text("null")
            for thread, answer in ((earlier.thread, "result"), ("unknown", "error")):
                [goal] = PEER["Scenario"]().request(
                    {"id": 2, "method": "thread/goal/get", "params": {"threadId": thread}}, str(home))
                self.assertIn(answer, goal)
            # A thread that finished nothing comes back with nothing.
            [empty] = PEER["Scenario"]().request(resume, str(home))
            self.assertEqual(empty["result"]["initialTurnsPage"]["data"], [])

            replies = earlier.request({"id": 2, "method": "turn/start", "params": {
                "threadId": earlier.thread}}, str(home))
            pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
            for reply in replies[:pause]:
                earlier.observe(reply)
            # The turn still under way when its server died was not kept.
            [working] = PEER["Scenario"]().request(resume, str(home))
            self.assertEqual(working["result"]["initialTurnsPage"]["data"], [])
            for reply in replies[pause:]:
                if "_sleep" not in reply:
                    earlier.observe(reply)
            self.assertEqual(earlier.latest["status"], "completed")

            later = PEER["Scenario"]()
            [resumed] = later.request(resume, str(home))
            self.assertEqual(resumed["result"]["thread"]["id"], earlier.thread)
            [turn] = resumed["result"]["initialTurnsPage"]["data"]
            self.assertEqual(turn["id"], earlier.latest["id"])
            self.assertEqual(turn["status"], "completed")
            self.assertEqual(turn["items"], earlier.latest["items"])
            self.assertEqual(later.child, earlier.child, "its rows name the same subagent")
            # Whatever was still running did not survive the server.
            for latest in (later.child_latest, later.second_latest):
                self.assertNotEqual((latest or {}).get("status"), "inProgress")
            self.assertEqual(resumed["result"]["thread"]["status"], {"type": "idle"})
            kept = [path.name for path in home.glob("sessions/*/*/*/*")]
            self.assertEqual(sorted(kept), sorted(
                [f"turn-{earlier.thread}.json",
                 next(name for name in kept if name.startswith("rollout-"))]))

    def test_a_rollout_tells_the_settings_of_each_turn_from_its_start(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            scenario = PEER["Scenario"]()
            thread = scenario.thread
            scenario.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}}, str(home))

            def recorded():
                [path] = home.glob("sessions/*/*/*/rollout-*")
                records = [json.loads(line) for line in path.read_text().splitlines()][-2:]
                self.assertEqual([record["type"] for record in records], ["turn_context", "event_msg"])
                turn, applied = (record["payload"] for record in records)
                self.assertEqual((applied["type"], applied["thread_id"]),
                                 ("thread_settings_applied", thread))
                settings = applied["thread_settings"]
                self.assertEqual(turn["effort"], settings["reasoning_effort"])
                for field in ("model", "approval_policy", "permission_profile"):
                    self.assertEqual(turn[field], settings[field])
                files = settings["permission_profile"].get("file_system", {}).get("entries", [])
                return (settings["model"], settings["reasoning_effort"], settings["approval_policy"],
                        [entry["access"] for entry in files])

            def ask(**params):
                scenario.request({"id": 2, "method": "turn/start", "params": {
                    "threadId": thread, **params}}, str(home))
                scenario.latest["status"] = "completed"

            ask()
            self.assertEqual(recorded(), ("fixture-mini", None, "on-request", ["read"]))
            for sandbox, access in (({"type": "workspaceWrite"}, ["read", "write"]),
                                    ({"type": "dangerFullAccess"}, [])):
                scenario.request({"id": 3, "method": "thread/settings/update", "params": {
                    "threadId": thread, "approvalPolicy": "never", "sandboxPolicy": sandbox}}, str(home))
                ask(model="fixture-large", effort="high")
                self.assertEqual(recorded(), ("fixture-large", "high", "never", access))

    def test_a_server_runs_what_is_still_queued_when_it_resumes_the_thread(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            queue = Path(home, "fixture-queue.json")
            queue.write_text("[]")
            earlier = PEER["Scenario"]()
            earlier.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}},
                            str(home))
            thread = {"threadId": earlier.thread}
            ids = [earlier.request({"id": 2, "method": "thread/queue/add", "params": {
                **thread, "input": [{"type": "text", "text": text}]}},
                str(home))[0]["result"]["queuedSubmission"]["id"] for text in ("One", "Two")]
            later = PEER["Scenario"]()
            [deleted] = later.request({"id": 3, "method": "thread/queue/delete", "params": {
                **thread, "queuedSubmissionId": ids[0]}}, str(home))
            self.assertTrue(deleted["result"]["deleted"])
            later.request({"id": 4, "method": "thread/resume", "params": thread}, str(home))
            [left] = later.request({"id": 5, "method": "thread/queue/list", "params": thread},
                                   str(home))
            self.assertEqual(left["result"]["data"], [])
            ran = json.loads(Path(home, "fixture-queue-ran.json").read_text())
            self.assertEqual([entry["id"] for entry in ran], ids[1:])

    def test_a_server_keeps_the_mode_of_a_thread_unless_it_forgets_and_takes_the_one_named(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            permissions = Path(home, "fixture-permissions.json")
            account = {"approvalPolicy": "on-request", "sandbox": {"type": "readOnly"},
                       "sandbox_workspace_write": {"network_access": True, "writable_roots": ["/srv"]}}
            permissions.write_text(json.dumps(account))
            earlier = PEER["Scenario"]()
            earlier.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}},
                            str(home))
            thread = {"threadId": earlier.thread}
            [answer, told] = earlier.request({"id": 2, "method": "thread/settings/update", "params": {
                **thread, "approvalPolicy": "on-request",
                "sandboxPolicy": {"type": "workspaceWrite"}}}, str(home))
            self.assertEqual(answer["result"], {})
            chosen = told["params"]["threadSettings"]["sandboxPolicy"]
            self.assertFalse(chosen["networkAccess"])
            self.assertIsNone(told["params"]["threadSettings"]["activePermissionProfile"])
            [answer, named] = PEER["Scenario"]().request({
                "id": 2, "method": "thread/settings/update", "params": {
                    **thread, "approvalPolicy": "on-request", "permissions": "mine"}}, str(home))
            self.assertEqual(answer["result"], {})
            self.assertEqual(named["params"]["threadSettings"]["activePermissionProfile"],
                             {"id": "mine"})
            for fault, replies in (("unanswered", 0), ("refused", 1)):
                Path(home, "fixture-mode-updates").write_text(fault)
                frames = earlier.request({"id": 2, "method": "thread/settings/update", "params": {
                    **thread, "approvalPolicy": "never",
                    "sandboxPolicy": {"type": "dangerFullAccess"}}}, str(home))
                self.assertEqual(["error" in frame for frame in frames], [True] * replies)
            Path(home, "fixture-mode-updates").unlink()

            def resumed(scenario, **named):
                [answer, *_] = scenario.request({"id": 3, "method": "thread/resume", "params": {
                    **thread, **named}}, str(home))
                return answer["result"]["sandbox"]

            self.assertEqual(resumed(earlier), chosen)
            later = PEER["Scenario"]
            self.assertEqual(resumed(later()), chosen)
            account["forgetsPermissions"] = True
            permissions.write_text(json.dumps(account))
            self.assertEqual(resumed(earlier), chosen)
            self.assertEqual(resumed(later()), {"type": "readOnly"})
            # Nor does it have it where its goal is read first.
            Path(home, "fixture-goals").touch()
            goal_first = later()
            goal_first.request({"id": 4, "method": "thread/goal/get", "params": thread}, str(home))
            self.assertEqual(resumed(goal_first), {"type": "readOnly"})
            Path(home, "fixture-goals").unlink()
            configured = resumed(later(), sandbox="workspace-write")
            self.assertTrue(configured["networkAccess"])
            self.assertEqual(configured["writableRoots"], ["/srv"])
            self.assertEqual(resumed(later(), sandbox="workspace-write", config={
                "sandbox_workspace_write": {"network_access": False, "writable_roots": []}}), chosen)
            permissions.write_text(json.dumps({**account, "ignoresResume": True}))
            self.assertEqual(resumed(later(), sandbox="danger-full-access"), {"type": "readOnly"})

    def test_a_thread_the_session_index_names_keeps_its_name(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            named, unnamed = str(uuid.uuid4()), str(uuid.uuid4())
            for thread in (named, unnamed):
                PEER["write_rollout"](str(home), thread, directory)
            Path(home, "session_index.jsonl").write_text("".join(line + "\n" for line in (
                json.dumps({"id": named, "thread_name": "Page the orders"}), "{cut off",
                json.dumps({"id": named, "thread_name": "Page the orders by cursor"}))))
            peer = PEER["Scenario"]()

            def name(method, thread):
                [reply] = peer.request({"id": 1, "method": method, "params": {"threadId": thread}}, str(home))
                return reply["result"]["thread"]["name"]

            self.assertEqual(name("thread/read", named), "Page the orders by cursor")
            self.assertEqual(name("thread/resume", named), "Page the orders by cursor")
            self.assertEqual(name("thread/resume", unnamed), "Offline tool rows")
            # A script written since names the threads it plays, not that one.
            Path(home, "fixture-turn.json").write_text(json.dumps(
                {"name": "Race", "answer": "Done.", "items": []}))
            self.assertEqual(name("thread/resume", named), "Page the orders by cursor")
            [started] = PEER["Scenario"]().request(
                {"id": 2, "method": "thread/start", "params": {"cwd": directory}}, str(home))
            self.assertEqual(started["result"]["thread"]["name"], "Race")

    def test_a_resumed_thread_serves_its_every_turn_with_thread_history(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            Path(home, "fixture-thread-history").touch()
            played = PEER["Scenario"]()
            played.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}},
                           str(home))
            answers = ["First answer.", "Second answer."]
            for number, answer in enumerate(answers, 2):
                Path(home, "fixture-turn.json").write_text(json.dumps(
                    {"name": "History", "items": [], "answer": answer}))
                for reply in played.request({"id": number, "method": "turn/start", "params": {
                        "threadId": played.thread}}, str(home)):
                    if "_sleep" not in reply:
                        played.observe(reply)
                self.assertEqual(played.latest["status"], "completed")

            def said(turns):
                return [item["text"] for turn in turns for item in turn["items"]
                        if item["type"] == "agentMessage"]

            resume = {"id": 9, "method": "thread/resume", "params": {"threadId": played.thread}}
            later = PEER["Scenario"]()
            [resumed] = later.request(resume, str(home))
            # Newest first, as Codex pages a resumed thread.
            self.assertEqual(said(resumed["result"]["initialTurnsPage"]["data"]),
                             list(reversed(answers)))
            [listed] = later.request({"id": 10, "method": "thread/turns/list", "params": {
                "threadId": played.thread}}, str(home))
            self.assertEqual(said(listed["result"]["data"]), list(reversed(answers)))
            # As many as were asked for, and the rest after the cursor.
            [paged] = PEER["Scenario"]().request({**resume, "params": {
                **resume["params"], "excludeTurns": True,
                "initialTurnsPage": {"limit": 1, "sortDirection": "desc"}}}, str(home))
            page = paged["result"]["initialTurnsPage"]
            self.assertEqual(said(page["data"]), answers[1:])
            [rest] = later.request({"id": 11, "method": "thread/turns/list", "params": {
                "threadId": played.thread, "limit": 1, "cursor": page["nextCursor"]}}, str(home))
            self.assertEqual(said(rest["result"]["data"]), answers[:1])
            self.assertIsNone(rest["result"]["nextCursor"])
            # Without it, only the last turn comes back, as before, and a
            # thread keeps no earlier turns.
            Path(home, "fixture-thread-history").unlink()
            [last] = PEER["Scenario"]().request(resume, str(home))
            self.assertEqual(said(last["result"]["initialTurnsPage"]["data"]), answers[1:])
            Path(home, "fixture-turn.json").write_text(json.dumps(
                {"name": "History", "items": [], "answer": "Third answer."}))
            for reply in played.request({"id": 12, "method": "turn/start", "params": {
                    "threadId": played.thread}}, str(home)):
                if "_sleep" not in reply:
                    played.observe(reply)
            self.assertEqual(len(played.earlier), 1, "only turns kept while it asked")

    def test_a_finished_turn_is_appended_to_the_rollout_with_its_edits(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            Path(directory, ".cagents-fixture-root").touch()
            home = Path(directory, "home")
            home.mkdir()
            Path(home, "fixture-rollouts").touch()
            Path(home, "fixture-turn-pause").write_text("0\n")
            Path(home, "fixture-turn.json").write_text(json.dumps({
                "name": "Edits", "answer": "Done.", "items": [
                    {"id": "edit", "type": "fileChange", "status": "completed", "changes": [
                        {"path": "src/lib.rs", "kind": {"type": "update", "move_path": None},
                         "diff": "@@ -1 +1 @@\n-a\n+b\n"},
                        {"path": "fix.patch", "kind": {"type": "add"}, "diff": "@@ -1 +1 @@\n-a\n+b\n"},
                        {"path": "src/a.rs", "kind": {"type": "update", "move_path": "src/b.rs"},
                         "diff": "@@ -2 +2 @@\n-c\n+d\n"}]}]}))
            scenario = PEER["Scenario"]()
            scenario.request({"id": 1, "method": "thread/start", "params": {"cwd": directory}},
                             str(home))
            for reply in scenario.request({"id": 2, "method": "turn/start", "params": {
                    "threadId": scenario.thread,
                    "input": [{"type": "text", "text": "Fix it"}]}}, str(home)):
                if "_sleep" not in reply:
                    scenario.observe(reply)
            self.assertEqual(scenario.latest["status"], "completed")
            [written] = home.glob(f"sessions/*/*/*/rollout-*-{scenario.thread}.jsonl")
            records = [json.loads(line) for line in written.read_text().splitlines()]
            kinds = [(record["type"], record["payload"].get("type")) for record in records]
            self.assertEqual(kinds[0], ("session_meta", None))
            self.assertEqual(kinds[1:5], [
                ("turn_context", None), ("event_msg", "thread_settings_applied"),
                ("event_msg", "task_started"), ("response_item", "message")])
            self.assertEqual(records[4]["payload"]["content"][0]["text"], "Fix it")
            self.assertEqual(kinds[-1], ("event_msg", "task_complete"))
            call = kinds.index(("response_item", "custom_tool_call"))
            self.assertEqual(records[call]["payload"]["name"], "apply_patch")
            self.assertEqual(kinds[call + 1], ("event_msg", "item_completed"))
            item = records[call + 1]["payload"]["item"]
            self.assertEqual((item["type"], item["id"]), ("FileChange", records[call]["payload"]["call_id"]))
            self.assertEqual(item["changes"], {
                f"{directory}/src/lib.rs": {"type": "update", "unified_diff": "@@ -1 +1 @@\n-a\n+b\n",
                                            "move_path": None},
                f"{directory}/fix.patch": {"type": "add", "content": "@@ -1 +1 @@\n-a\n+b\n"},
                f"{directory}/src/a.rs": {"type": "update", "unified_diff": "@@ -2 +2 @@\n-c\n+d\n",
                                          "move_path": f"{directory}/src/b.rs"},
            })
            self.assertIn(("response_item", "message"), kinds[call + 2:])

    def test_rollout_and_sidecar_refuse_a_redirected_file(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as directory:
            home = Path(directory, "fixture")
            home.mkdir()
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-rollouts").touch()
            destination = Path(directory, "outside.json")
            destination.write_text("original state\n")
            for filename, writer in (("rollout-test-thread.jsonl", "write_rollout"),
                                     ("turn-thread.json", "save_state")):
                with self.subTest(filename=filename):
                    date = home / "sessions/2024/01/01"
                    date.mkdir(parents=True, exist_ok=True)
                    rollout = date / "rollout-test-thread.jsonl"
                    target = date / filename
                    if writer == "save_state":
                        rollout.touch()
                    target.symlink_to(destination)
                    stderr = io.StringIO()
                    with redirect_stderr(stderr), self.assertRaises(SystemExit):
                        if writer == "write_rollout":
                            PEER[writer](home, "thread", None)
                        else:
                            PEER[writer](home, {"thread": "thread"})
                    self.assertIn(f"CODEX_HOME={destination}", stderr.getvalue())
                    self.assertEqual(target.readlink(), destination)
                    self.assertEqual(destination.read_text(), "original state\n")
                    self.assertCountEqual(date.iterdir(), {rollout, target})
                    target.unlink()

    def test_model_catalog_and_resolved_selection_come_from_the_fixture_home(self):
        import json
        import tempfile
        scenario = PEER["Scenario"]()
        catalog = {"data": [{"id": "offline-mini", "model": "offline-mini",
                             "displayName": "Offline Mini", "isDefault": True,
                             "defaultReasoningEffort": "medium",
                             "supportedReasoningEfforts": [{"reasoningEffort": effort}
                                                           for effort in ("low", "medium", "high")]}],
                   "nextCursor": None}
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-models.json").write_text(json.dumps(catalog))
            self.assertEqual(scenario.request({"id": 1, "method": "model/list"}, home),
                             [{"id": 1, "result": catalog}])
            [started] = scenario.request({"id": 2, "method": "thread/start", "params": {}}, home)
            self.assertEqual(started["result"]["model"], "offline-mini")
            self.assertIsNone(started["result"]["reasoningEffort"])
            [explicit] = scenario.request({"id": 3, "method": "thread/start", "params": {
                "model": "offline-mini", "config": {"model_reasoning_effort": "high"}}}, home)
            self.assertEqual(explicit["result"]["reasoningEffort"], "high")
            restored = PEER["Scenario"]()
            restored.restore(scenario.state())
            [resumed] = restored.request({"id": 4, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, home)
            self.assertEqual(resumed["result"]["model"], "offline-mini")
            self.assertEqual(resumed["result"]["reasoningEffort"], "high")
            restored.request({"id": 5, "method": "turn/start", "params": {
                "threadId": restored.thread, "model": "offline-mini", "effort": "low"}}, home)
            [resumed] = restored.request({"id": 6, "method": "thread/resume", "params": {
                "threadId": restored.thread}}, home)
            self.assertEqual(resumed["result"]["reasoningEffort"], "low")

    def test_chosen_permissions_are_kept_for_a_resumed_thread(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            scenario = PEER["Scenario"]()
            [started] = scenario.request({"id": 1, "method": "thread/start", "params": {}}, home)
            self.assertEqual(started["result"]["sandbox"], {"type": "readOnly"})
            sandbox = {"type": "workspaceWrite", "writableRoots": ["/srv"], "networkAccess": False,
                       "excludeTmpdirEnvVar": False, "excludeSlashTmp": False}
            chosen = {"approvalPolicy": "never", "sandboxPolicy": sandbox}
            self.assertEqual(
                scenario.request({"id": 2, "method": "thread/settings/update",
                                  "params": {"threadId": scenario.thread, **chosen}}, home),
                [{"id": 2, "result": {}},
                 {"method": "thread/settings/updated", "params": {
                     "threadId": scenario.thread, "threadSettings": {
                         **chosen, "activePermissionProfile": None,
                         "model": scenario.model, "effort": scenario.reasoning}}}])
            restored = PEER["Scenario"]()
            restored.restore(scenario.state())
            [resumed] = restored.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": restored.thread}}, home)
            self.assertEqual(resumed["result"]["approvalPolicy"], "never")
            self.assertEqual(resumed["result"]["sandbox"], sandbox)

    def test_a_configured_model_is_what_runs_though_model_list_flags_another(self):
        import json
        catalog = {"data": [{"model": "offline-mini", "isDefault": True},
                            {"model": "offline-max"}], "nextCursor": None}
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, "fixture-models.json").write_text(json.dumps(catalog))
            scenario = PEER["Scenario"]()
            [unset] = scenario.request({"id": 1, "method": "config/read", "params": {}}, home)
            self.assertEqual(unset["result"]["config"]["model"], None)
            Path(home, "config.toml").write_text('model = "offline-max"\n')
            [read] = scenario.request({"id": 2, "method": "config/read", "params": {}}, home)
            self.assertEqual(read["result"]["config"]["model"], "offline-max")
            self.assertNotIn("layers", read["result"])
            Path(home, "config.toml").write_text('model = "offline-max"\ndefault_permissions = "mine"\n')
            [read] = scenario.request(
                {"id": 4, "method": "config/read", "params": {"includeLayers": True}}, home)
            self.assertEqual(read["result"]["config"]["default_permissions"], "mine")
            [layer] = read["result"]["layers"]
            self.assertEqual(layer["config"]["default_permissions"], "mine")
            self.assertIsNone(layer["disabledReason"])
            [started] = scenario.request({"id": 3, "method": "thread/start", "params": {}}, home)
            self.assertEqual(started["result"]["model"], "offline-max")

    def test_unconfirmed_model_preserves_busy_turn_and_reports_when_resumed_after_marker_removal(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            marker = Path(home, "fixture-unconfirmed-model")
            marker.touch()
            scenario = PEER["Scenario"]()
            [started] = scenario.request({"id": 1, "method": "thread/start", "params": {}}, home)
            self.assertNotIn("model", started["result"])
            self.assertIn("thread", started["result"])
            replies = scenario.request({"id": 2, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            self.assertTrue(any(frame.get("method") == "turn/started" for frame in replies))
            self.assertEqual(scenario.latest["status"], "inProgress")
            [unconfirmed] = scenario.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, home)
            self.assertNotIn("model", unconfirmed["result"])
            marker.unlink()
            [confirmed] = scenario.request({"id": 4, "method": "thread/resume", "params": {
                "threadId": scenario.thread}}, home)
            self.assertEqual(confirmed["result"]["model"], "fixture-mini")
            self.assertEqual(confirmed["result"]["initialTurnsPage"]["data"][0]["status"], "inProgress")

    def test_an_empty_fixture_model_catalog_reports_its_cause(self):
        import tempfile
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-models.json").write_text('{"data": []}')
            with self.assertRaisesRegex(ValueError, "nonempty model/list result"):
                PEER["Scenario"]().request({"id": 1, "method": "model/list"}, home)

    def test_opt_in_turn_audit_is_bounded_and_excludes_prompt_input(self):
        import json
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            audit = Path(home, "fixture-turn-audit.json")
            scenario = PEER["Scenario"]()
            request = {"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread, "model": "offline-mini", "effort": "high",
                "input": [{"type": "text", "text": "private fixture prompt"}]}}
            scenario.request(request, home)
            self.assertFalse(audit.exists(), "auditing must be explicitly enabled")
            audit.write_text(json.dumps([{"turnId": f"old-{index}"} for index in range(20)]))
            # A fresh scenario accepts this turn immediately, without playing
            # the earlier turn or its synthetic collaboration notifications.
            scenario = PEER["Scenario"]()
            request["params"]["threadId"] = scenario.thread
            replies = scenario.request(request, home)
            records = json.loads(audit.read_text())
            self.assertEqual(len(records), 16)
            self.assertEqual(records[0], {"turnId": "old-5"})
            self.assertEqual(records[-1], {
                "turnId": replies[0]["result"]["turn"]["id"],
                "model": "offline-mini", "effort": "high"})
            self.assertNotIn("private fixture prompt", audit.read_text())
            self.assertEqual(list(Path(home).glob(".fixture-turn-audit.json-*")), [])
            scenario = PEER["Scenario"]()
            scenario.request({"id": 2, "method": "turn/start", "params": {
                "threadId": scenario.thread, "effort": None}}, home)
            self.assertEqual(json.loads(audit.read_text())[-1] | {"turnId": None}, {
                "turnId": None, "effort": None})

    def test_turn_audit_preserves_concurrent_processes_sharing_one_private_home(self):
        import json
        import multiprocessing
        context = multiprocessing.get_context("fork")
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            audit = Path(home, "fixture-turn-audit.json")
            audit.write_text("[]")
            barrier = context.Barrier(8)

            def record(index):
                scenario = PEER["Scenario"]()
                barrier.wait(HANG_GUARD)
                scenario.request({"id": index, "method": "turn/start", "params": {
                    "threadId": scenario.thread, "model": f"offline-{index}", "effort": "high"}}, home)

            workers = [context.Process(target=record, args=(index,)) for index in range(8)]
            try:
                for worker in workers:
                    worker.start()
                for worker in workers:
                    worker.join(HANG_GUARD)
                    self.assertEqual(worker.exitcode, 0, "audit writer did not finish successfully")
            finally:
                for worker in workers:
                    if worker.is_alive():
                        worker.terminate()
                    worker.join(HANG_GUARD)
            records = json.loads(audit.read_text())
            self.assertEqual(len(records), 8)
            self.assertEqual({row["model"] for row in records}, {f"offline-{index}" for index in range(8)})
            self.assertEqual(len({row["turnId"] for row in records}), 8)
            self.assertTrue(all(row["effort"] == "high" for row in records))

    def test_malformed_turn_audit_does_not_mutate_the_selection_or_turn(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-turn-audit.json").write_text("{}")
            scenario = PEER["Scenario"]()
            scenario.model, scenario.reasoning = "offline-original", "low"
            with self.assertRaisesRegex(ValueError, "must hold an array"):
                scenario.request({"id": 1, "method": "turn/start", "params": {
                    "threadId": scenario.thread, "model": "offline-new", "effort": "high"}}, home)
            self.assertEqual((scenario.model, scenario.reasoning), ("offline-original", "low"))
            self.assertIsNone(scenario.latest)
            self.assertIsNone(scenario.child_latest)

    def test_native_evidence_can_hold_a_turn_without_environment_forwarding(self):
        import tempfile
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-turn-pause").write_text("20\n")
            scenario = PEER["Scenario"]()
            responses = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            self.assertEqual([frame["_sleep"] for frame in responses if "_sleep" in frame], [20])
            for invalid in ("NaN", "-1", "301", "not seconds"):
                Path(home, "fixture-turn-pause").write_text(invalid)
                scenario = PEER["Scenario"]()
                with self.assertRaisesRegex(ValueError, "seconds between 0 and 300"):
                    scenario.request({"id": 1, "method": "turn/start", "params": {
                        "threadId": scenario.thread}}, home)

    def test_stale_parent_idle_is_sent_before_the_pause_without_changing_turn_history(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-stale-idle").touch()
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
            sent = self.publish(scenario, replies[:pause], scenario.playback(replies))
            self.assertEqual(sent[-1], {"method": "thread/status/changed", "params": {
                "threadId": scenario.thread, "status": {"type": "idle"}}})
            self.assertEqual(scenario.latest["status"], "inProgress")
            self.publish(scenario, replies[pause + 1:], scenario.playback(replies))
            self.assertEqual(scenario.latest["status"], "completed")

    def test_adopted_idle_attachment_has_no_exact_completion_receipt(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-adopted-idle").touch()
            scenario = PEER["Scenario"]()
            thread = "cde198c4-60ea-41d3-bc7e-589b13e9af6f"
            PEER["write_rollout"](home, thread, home)
            replies = scenario.request({"id": 1, "method": "thread/resume", "params": {
                "threadId": thread}}, home)
            attached, idle = self.publish(scenario, replies)
            self.assertEqual(attached["result"]["thread"]["id"], thread)
            self.assertEqual(attached["result"]["thread"]["status"], {"type": "active"})
            turn, = attached["result"]["initialTurnsPage"]["data"]
            self.assertEqual(turn["status"], "inProgress")
            self.assertEqual(idle, {"method": "thread/status/changed", "params": {
                "threadId": thread, "status": {"type": "idle"}}})
            self.assertEqual(scenario.latest["status"], "completed")

    def test_a_held_turn_start_answers_after_its_delay_and_accepts_a_steer_once_known(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-turn-start-delay").write_text("5\n")
            scenario = PEER["Scenario"]()
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread}}, home)
            self.assertEqual(replies[0], {"_sleep": 5})
            self.assertEqual(replies[1]["id"], 1)
            turn = replies[1]["result"]["turn"]["id"]
            self.assertEqual(replies[2]["method"], "turn/started")
            steer = scenario.request({"id": 2, "method": "turn/steer", "params": {
                "threadId": scenario.thread, "expectedTurnId": turn,
                "input": [{"type": "text", "text": "and then"}]}}, home)
            self.assertEqual(steer, [{"id": 2, "result": {"turnId": turn}}])
            stale = scenario.request({"id": 3, "method": "turn/steer", "params": {
                "threadId": scenario.thread, "expectedTurnId": "earlier",
                "input": [{"type": "text", "text": "and then"}]}}, home)
            self.assertIn("error", stale[0])
            for invalid in ("NaN", "-1", "31"):
                Path(home, "fixture-turn-start-delay").write_text(invalid)
                scenario = PEER["Scenario"]()
                with self.assertRaisesRegex(ValueError, "seconds between 0 and 30"):
                    scenario.request({"id": 1, "method": "turn/start", "params": {
                        "threadId": scenario.thread}}, home)

    def test_a_home_that_echoes_reports_the_prompt_and_steer_in_the_turn(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-user-items").touch()
            Path(home, "fixture-turn-pause").write_text("0\n")
            scenario = PEER["Scenario"]()
            scenario.history = []
            asked = [{"type": "text", "text": "List the open pull requests."}]
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread, "input": asked}}, home)
            turn = replies[0]["result"]["turn"]["id"]
            pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
            generations = scenario.playback(replies)
            sent = self.publish(scenario, replies[:pause], generations)
            echoed = [frame["params"]["item"] for frame in sent if frame.get("method") == "item/completed"
                      and frame["params"]["item"]["type"] == "userMessage"]
            self.assertEqual(echoed, [{"id": f"{turn}-user", "type": "userMessage", "content": asked}])
            steered = [{"type": "text", "text": "Also note any failures."}]
            steer = scenario.request({"id": 2, "method": "turn/steer", "params": {
                "threadId": scenario.thread, "expectedTurnId": turn, "input": steered}}, home)
            self.assertEqual(steer[0], {"id": 2, "result": {"turnId": turn}})
            self.publish(scenario, steer[1:])
            finished = self.publish(scenario, replies[pause + 1:], generations)
            completed = next(frame["params"]["turn"] for frame in finished
                             if frame.get("method") == "turn/completed"
                             and frame["params"]["threadId"] == scenario.thread)
            users = [item["content"] for item in completed["items"] if item["type"] == "userMessage"]
            self.assertEqual(users, [asked, steered])
            self.assertEqual(completed["items"][-1]["type"], "agentMessage")

    def test_a_steer_held_back_is_accepted_and_gone_once_the_turn_is_stopped(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-user-items").touch()
            Path(home, "fixture-unread-steers").touch()
            scenario = PEER["Scenario"]()
            scenario.history = []
            replies = scenario.request({"id": 1, "method": "turn/start", "params": {
                "threadId": scenario.thread, "clientUserMessageId": "client-1",
                "input": [{"type": "text", "text": "List the open pull requests."}]}}, home)
            turn = replies[0]["result"]["turn"]["id"]
            pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
            sent = self.publish(scenario, replies[:pause], scenario.playback(replies))
            self.assertEqual([frame["params"]["item"]["clientId"] for frame in sent
                              if frame.get("method") == "item/completed"
                              and frame["params"]["item"]["type"] == "userMessage"], ["client-1"])
            steer = scenario.request({"id": 2, "method": "turn/steer", "params": {
                "threadId": scenario.thread, "expectedTurnId": turn, "clientUserMessageId": "client-2",
                "input": [{"type": "text", "text": "Also note any failures."}]}}, home)
            self.assertEqual(steer, [{"id": 2, "result": {"turnId": turn}}])
            stopped = scenario.request({"id": 3, "method": "turn/interrupt", "params": {
                "threadId": scenario.thread, "turnId": turn}}, home)
            completed = next(frame["params"]["turn"] for frame in stopped
                             if frame.get("method") == "turn/completed")
            self.assertEqual(completed["status"], "interrupted")
            self.assertEqual([item["clientId"] for item in completed["items"]
                              if item["type"] == "userMessage"], ["client-1"])

    def test_turn_access_outlives_the_mode_change_only_in_the_turn_that_asked(self):
        for target in ("turn", "child"):
            with self.subTest(target=target), tempfile.TemporaryDirectory(dir="/var/tmp") as home:
                Path(home, "fixture-turn-access").write_text(target)
                Path(home, "fixture-user-items").touch()
                scenario = PEER["Scenario"]()

                def ask(method, **params):
                    return self.publish(scenario, scenario.request({
                        "id": 1, "method": method, "params": {"threadId": scenario.thread, **params}}, home))

                self.assertEqual(ask("thread/start")[0]["result"]["sandbox"], {"type": "readOnly"})
                self.assertEqual(ask("thread/list")[0]["result"]["data"], [])
                frames = ask("turn/start", input=[{"type": "text", "text": "Check the release notes."}])
                request = frames[-1]
                self.assertEqual(request["method"], "item/permissions/requestApproval")
                thread = scenario.child if target == "child" else scenario.thread
                turn = scenario._latest(thread)["id"]
                self.assertEqual(request["params"]["threadId"], thread)
                self.assertEqual(request["params"]["turnId"], turn)
                self.assertEqual(request["params"]["permissions"], {"network": {"enabled": True}})
                if target == "child":
                    self.assertEqual([frame["method"] for frame in frames[1:-1]], [
                        "turn/started", "item/completed", "item/completed", "thread/settings/updated", "turn/started"])
                    self.assertEqual(frames[-3]["params"]["threadSettings"]["sandboxPolicy"], {"type": "readOnly"})
                    self.assertEqual(ask("thread/resume", threadId=thread)[0]["result"][
                        "initialTurnsPage"]["data"][0]["id"], turn)

                # The app answers the waiting request once the person chooses YOLO.
                ask("thread/settings/update", approvalPolicy="never", sandboxPolicy={"type": "dangerFullAccess"})
                answer = {"permissions": request["params"]["permissions"], "scope": "turn"}
                self.assertEqual(scenario.request({"id": "other", "result": answer}, home), [])
                self.publish(scenario, scenario.request({"id": request["id"], "result": answer}, home))
                self.assertEqual(scenario.request({"id": request["id"], "result": answer}, home), [])
                ask("thread/settings/update", approvalPolicy="on-request", sandboxPolicy={"type": "workspaceWrite"})
                self.assertEqual(scenario._latest(thread)["id"], turn)
                self.assertEqual(scenario._latest(thread)["status"], "inProgress")
                if target == "child":
                    self.assertEqual(scenario.latest["status"], "completed")
                    self.assertEqual(ask("thread/list")[0]["result"]["data"][0]["status"]["type"], "active")
                    later = ask("turn/start", input=[{"type": "text", "text": "Review the local changes too."}])
                    self.assertEqual([frame["method"] for frame in later[1:]], ["turn/started", "item/completed"])
                    self.assertEqual(scenario.latest["status"], "inProgress")
                    ask("turn/interrupt", turnId=scenario.latest["id"])
                    self.assertEqual(scenario.latest["status"], "interrupted")
                    self.assertEqual(scenario.child_latest["id"], turn)
                    self.assertEqual(scenario.child_latest["status"], "inProgress")
                ask("turn/interrupt", threadId=thread, turnId=turn)
                self.assertEqual(scenario.metadata(thread)["status"]["type"], "idle")

    def test_only_an_answer_for_the_turn_keeps_the_access_scene_open(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, "fixture-turn-access").write_text("turn")
            scenario = PEER["Scenario"]()

            def start():
                return self.publish(scenario, scenario.request({"id": 1, "method": "turn/start",
                                    "params": {"threadId": scenario.thread}}, home))[-1]

            request = start()
            self.publish(scenario, scenario.request({"id": request["id"], "result": {
                "scope": "turn", "permissions": {}}}, home))
            self.assertEqual(scenario.latest["status"], "completed")
            request = start()
            self.publish(scenario, scenario.request({"id": request["id"], "result": {
                "scope": "session", "permissions": request["params"]["permissions"]}}, home))
            self.assertEqual(scenario.latest["status"], "completed")
            self.assertIn("whole chat", scenario.latest["items"][-1]["text"])
            request = start()
            stopped = self.publish(scenario, scenario.request({"id": 2, "method": "turn/interrupt",
                                   "params": {"threadId": scenario.thread, "turnId": scenario.latest["id"]}}, home))
            self.assertEqual(stopped[1], {"method": "serverRequest/resolved", "params": {
                "threadId": scenario.thread, "requestId": request["id"]}})
            self.assertEqual(scenario.request({"id": request["id"], "result": {
                "scope": "turn", "permissions": request["params"]["permissions"]}}, home), [])
            self.assertEqual(scenario.latest["status"], "interrupted")

    def test_parent_and_child_complete_after_the_pause_without_phantom_work(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 1, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        pause = next(index for index, reply in enumerate(replies) if "_sleep" in reply)
        for reply in replies[:pause]:
            scenario.observe(reply)
        for thread in (scenario.thread, scenario.child):
            self.assertEqual(scenario.metadata(thread)["status"]["type"], "active")
            page = scenario.request({"id": 2, "method": "thread/turns/list", "params": {
                "threadId": thread}}, "/private/codex")[0]["result"]
            self.assertEqual(page["data"][0]["status"], "inProgress")

        remaining = replies[pause + 1:]
        collaboration = [index for index, reply in enumerate(remaining)
                         if reply.get("method") == "item/completed"
                         and reply["params"]["item"]["type"] == "collabAgentToolCall"]
        child_end = next(index for index, reply in enumerate(remaining)
                         if reply.get("method") == "turn/completed"
                         and reply["params"]["threadId"] == scenario.child)
        parent_end = next(index for index, reply in enumerate(remaining)
                          if reply.get("method") == "turn/completed"
                          and reply["params"]["threadId"] == scenario.thread)
        self.assertLess(max(collaboration), child_end)
        self.assertLess(child_end, parent_end)
        for reply in remaining:
            scenario.observe(reply)

        for thread in (scenario.thread, scenario.child):
            resumed = scenario.request({"id": 3, "method": "thread/resume", "params": {
                "threadId": thread}}, "/private/codex")[0]["result"]
            self.assertEqual(resumed["thread"]["status"]["type"], "idle")
            self.assertEqual(resumed["initialTurnsPage"]["data"][0]["status"], "completed")
        # Replaying the parent's settled collaboration items must not recreate
        # a permanently Running child after its lifecycle receipt was received.
        settled = scenario.latest["items"]
        children = [item["agentsStates"][scenario.child]["status"] for item in settled
                    if item["type"] == "collabAgentToolCall"]
        self.assertEqual(children, ["completed", "completed"])

    def test_interrupt_parent_completes_it_without_stopping_background_child(self):
        scenario, remaining, generations = self.start_paused()
        interrupted = self.confirm_interrupt(scenario, scenario.thread)
        self.assertEqual(scenario.metadata(scenario.thread)["status"]["type"], "idle")
        self.assertEqual(scenario.metadata(scenario.child)["status"]["type"], "active")
        turn = interrupted[1]["params"]["turn"]
        self.assertTrue(turn["items"], "interrupted history must keep the steps already shown")
        self.assertNotIn("answer", [item["id"] for item in turn["items"]])
        self.assertTrue(all(item.get("status") != "inProgress" for item in turn["items"]))
        self.assertTrue(any(item.get("agentsStates", {}).get(scenario.child, {}).get("status") == "running"
                            for item in turn["items"]))
        sent = []
        scenario.play(remaining, sent.append, threading.Lock(), generations)
        self.assertTrue(all(frame.get("params", {}).get("threadId") == scenario.child for frame in sent))
        self.assertEqual(scenario.latest["status"], "interrupted")
        self.assertEqual(scenario.child_latest["status"], "completed")

    def test_interrupt_child_does_not_end_parent_or_report_late_child_success(self):
        scenario, remaining, generations = self.start_paused()
        self.confirm_interrupt(scenario, scenario.child)
        self.assertEqual(scenario.latest["status"], "inProgress")
        self.assertEqual(scenario.child_latest["status"], "interrupted")
        sent = []
        scenario.play(remaining, sent.append, threading.Lock(), generations)
        self.assertEqual(scenario.latest["status"], "completed")
        self.assertEqual(scenario.child_latest["status"], "interrupted")
        self.assertFalse(any(frame.get("method") == "turn/completed"
                             and frame["params"]["threadId"] == scenario.child for frame in sent))
        states = [item["agentsStates"][scenario.child]["status"] for item in scenario.latest["items"]
                  if item["type"] == "collabAgentToolCall"]
        self.assertEqual(states, ["interrupted", "interrupted"])

    def test_interrupting_both_scopes_cancels_a_long_playback_promptly(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 1, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        next(frame for frame in replies if "_sleep" in frame)["_sleep"] = 600
        generations, lock, sent = scenario.playback(replies), threading.Lock(), []
        paused = threading.Event()
        pause = scenario._pause

        def enter_pause(*args):
            paused.set()
            return pause(*args)

        with mock.patch.object(scenario, "_pause", side_effect=enter_pause):
            worker = threading.Thread(target=scenario.play, args=(replies, sent.append, lock, generations))
            worker.start()
            try:
                self.assertTrue(paused.wait(HANG_GUARD), "fixture did not reach its delayed turn")
                self.confirm_interrupt(scenario, scenario.thread, lock)
                self.assertTrue(worker.is_alive(), "the untouched child still owns delayed work")
                self.confirm_interrupt(scenario, scenario.child, lock)
                worker.join(HANG_GUARD)
                self.assertFalse(worker.is_alive(), "cancelled playback slept for its original 600 seconds")
            finally:
                # Keep failures bounded without leaving a delayed fixture thread.
                with lock:
                    scenario.restore({"thread": scenario.thread, "child": scenario.child,
                                      "latest": None, "child_latest": None})
                worker.join(HANG_GUARD)
        self.assertFalse(any(frame.get("method") == "turn/completed" for frame in sent),
                         "the cancelled original playback must publish no success")

    def test_next_parent_turn_preserves_child_and_fences_the_previous_turn(self):
        scenario, remaining, previous = self.start_paused()
        self.confirm_interrupt(scenario, scenario.thread)
        child_turn = scenario.child_latest["id"]
        replies = scenario.request({"id": 3, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        next_turn = scenario.latest["id"]
        self.assertEqual(scenario.child_latest["id"], child_turn)

        self.assertFalse(any(frame.get("method") == "turn/started"
                             and frame["params"]["threadId"] == scenario.child for frame in replies))
        sent = []
        scenario.play(remaining, sent.append, threading.Lock(), previous)
        self.assertEqual(scenario.latest["id"], next_turn)
        self.assertEqual(scenario.latest["status"], "inProgress")
        self.assertTrue(all(frame["params"]["threadId"] == scenario.child for frame in sent))
        self.assertEqual(scenario.child_latest["id"], child_turn)

    def test_followup_and_background_playbacks_wake_for_their_own_interruptions(self):
        scenario, child_remaining, child_generation = self.start_paused()
        self.confirm_interrupt(scenario, scenario.thread)
        followup = scenario.request({"id": 3, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        parent_generation = scenario.playback(followup)
        pause_at = next(index for index, frame in enumerate(followup) if "_sleep" in frame)
        lock, paused, pause = threading.Lock(), threading.Barrier(3), scenario._pause
        scenario.play(followup[:pause_at], lambda _: None, lock, parent_generation)

        def enter_pause(*args):
            paused.wait(HANG_GUARD)
            return pause(*args)

        batches = [([{"_sleep": 600}, *child_remaining], child_generation),
                   ([{"_sleep": 600}, *followup[pause_at + 1:]], parent_generation)]
        with mock.patch.object(scenario, "_pause", side_effect=enter_pause):
            workers = [threading.Thread(target=scenario.play, args=(frames, lambda _: None, lock, generation))
                       for frames, generation in batches]
            for worker in workers:
                worker.start()
            try:
                paused.wait(HANG_GUARD)
                self.confirm_interrupt(scenario, scenario.thread, lock)
                workers[1].join(HANG_GUARD)
                self.assertFalse(workers[1].is_alive(), "followup cancellation must not lose its wakeup")
                self.assertTrue(workers[0].is_alive(), "the background child has not been interrupted")
                self.confirm_interrupt(scenario, scenario.child, lock)
                workers[0].join(HANG_GUARD)
                self.assertFalse(workers[0].is_alive(), "background cancellation must not lose its wakeup")
            finally:
                scenario.restore({"thread": scenario.thread, "child": scenario.child,
                                  "latest": None, "child_latest": None})
                for worker in workers:
                    worker.join(HANG_GUARD)
    def test_wrong_interrupt_scope_and_unsubscribe_do_not_end_work(self):
        scenario, _, _ = self.start_paused()
        for thread, turn in ((scenario.thread, "stale-turn"), ("unknown-thread", scenario.latest["id"])):
            replies = scenario.request({"id": 4, "method": "turn/interrupt", "params": {
                "threadId": thread, "turnId": turn}}, "/private/codex")
            self.assertIn("error", replies[0])
        self.assertEqual(scenario.request({"id": 5, "method": "thread/unsubscribe", "params": {
            "threadId": scenario.thread}}, "/private/codex"), [{"id": 5, "result": {}}])
        self.assertEqual(scenario.latest["status"], "inProgress")
        self.assertEqual(scenario.child_latest["status"], "inProgress")

    @contextmanager
    def goals(self):
        with tempfile.TemporaryDirectory(prefix="codex-goals-", dir="/var/tmp") as home:
            for marker in ("fixture-goals", "fixture-web-rows"):
                Path(home, marker).touch()
            scenario = PEER["Scenario"]()

            def ask(method, **params):
                return self.publish(scenario, scenario.request({"id": 1, "method": f"thread/{method}", "params": {
                    "threadId": scenario.thread, **params}}, home))
            yield scenario, home, ask

    def carry_on(self, scenario, home):
        """Plays what a goal starts by itself up to its pause; returns the rest."""
        frames = scenario.carry_on(home)
        generations = scenario.playback(frames)
        pause = next(index for index, frame in enumerate(frames) if "_sleep" in frame)
        self.publish(scenario, frames[:pause], generations)
        return frames[pause + 1:], generations

    def test_goal_calls_answer_before_they_report_and_first_repeat_the_old_status(self):
        with self.goals() as (scenario, _, ask):
            def told(sent):
                return [frame["params"]["goal"]["status"] for frame in sent[1:]]

            self.assertEqual(ask("goal/get"), [{"id": 1, "result": {"goal": None}}])
            self.assertEqual(ask("goal/clear"), [{"id": 1, "result": {"cleared": False}}])
            self.assertTrue(ask("goal/set", status="paused")[0]["error"]["message"].endswith("no goal exists"))
            for refused in ("", "x" * 4001):
                self.assertIn("error", ask("goal/set", objective=refused)[0])
            sent = ask("goal/set", objective="Fix the build", status="active")
            self.assertEqual(sent[0]["result"]["goal"]["objective"], "Fix the build")
            self.assertEqual(told(sent), ["active"])
            self.assertEqual(told(ask("goal/set", status="paused")), ["active", "paused"])
            self.assertEqual(ask("goal/get")[0]["result"]["goal"]["status"], "paused")
            self.assertEqual(ask("resume")[1]["params"]["goal"]["status"], "paused")
            sent = ask("goal/clear")
            self.assertEqual(sent[0]["result"], {"cleared": True})
            self.assertEqual(sent[1]["method"], "thread/goal/cleared")
            self.assertEqual(ask("resume")[1]["method"], "thread/goal/cleared")

    def test_an_active_goal_goes_on_after_an_interrupt_until_paused_and_ends_after_its_turns(self):
        with self.goals() as (scenario, home, ask):
            ask("goal/set", objective="Fix the build", status="active")
            self.carry_on(scenario, home)
            first = scenario.latest["id"]
            self.assertEqual(scenario.carry_on(home), [])
            self.publish(scenario, self.interrupt(scenario, scenario.thread, first))
            self.carry_on(scenario, home)
            self.assertNotEqual(scenario.latest["id"], first)
            ask("goal/set", status="paused")
            self.publish(scenario, self.interrupt(scenario, scenario.thread, scenario.latest["id"]))
            self.assertEqual(scenario.carry_on(home), [])
            ask("goal/set", status="active")
            for _ in range(PEER["GOAL_TURNS"]):
                self.publish(scenario, *self.carry_on(scenario, home))
                self.assertEqual(scenario.latest["status"], "completed")
            [report] = scenario.carry_on(home)
            self.assertEqual(report["params"]["goal"]["status"], "complete")
            self.assertEqual(scenario.carry_on(home), [])

    def test_a_saved_goal_can_be_paused_before_its_thread_is_resumed_and_starts_nothing_until_then(self):
        with self.goals() as (scenario, home, ask):
            Path(home, ".cagents-fixture-root").touch()
            Path(home, "fixture-rollouts").touch()
            scenario.request({"id": 1, "method": "thread/start", "params": {"cwd": home}}, home)
            ask("goal/set", objective="Fix the build", status="active")
            PEER["save_state"](home, scenario.state())
            audit = Path(home, "fixture-goal-audit")
            audit.touch()

            replacement = PEER["Scenario"]()

            def request(method, **params):
                return replacement.request({"id": 1, "method": f"thread/{method}", "params": {
                    "threadId": scenario.thread, **params}}, home)
            self.assertEqual(request("goal/get")[0]["result"]["goal"]["status"], "active")
            self.assertEqual(replacement.carry_on(home), [])
            request("goal/set", status="paused")
            request("resume")
            self.assertEqual(replacement.carry_on(home), [])
            request("settings/update", approvalPolicy="on-request", sandboxPolicy={"type": "readOnly"})
            request("goal/set", status="active")
            self.assertTrue(replacement.carry_on(home))
            self.assertEqual(audit.read_text().splitlines(), [
                "thread/goal/set paused", "thread/resume",
                "thread/settings/update readOnly", "thread/goal/set active"])
            [unknown] = PEER["Scenario"]().request({"id": 1, "method": "thread/goal/get", "params": {
                "threadId": "unknown"}}, home)
            self.assertIn("error", unknown)

    def test_a_home_without_goals_answers_as_an_older_codex(self):
        scenario = PEER["Scenario"]()
        for method in ("set", "get", "clear"):
            [reply] = scenario.request({"id": 1, "method": f"thread/goal/{method}", "params": {
                "threadId": scenario.thread, "objective": "Fix the build"}}, "/private/codex")
            self.assertEqual(reply["error"]["code"], -32600)
            self.assertIn(f"unknown variant `thread/goal/{method}`, expected one of `",
                          reply["error"]["message"])

    def test_optional_prediction_has_successful_response_and_correlated_absence(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 4, "method": "thread/prediction/request", "params": {
            "threadId": scenario.thread, "sourceTurnId": "finished-turn"}}, "/private/codex")
        self.assertEqual(replies, [
            {"id": 4, "result": {}},
            {"method": "thread/prediction/updated", "params": {
                "threadId": scenario.thread, "sourceTurnId": "finished-turn",
                "result": {"type": "completed", "text": None}}},
        ])

    def test_interrupt_history_stays_active_until_its_receipt_is_published(self):
        scenario, remaining, generations = self.start_paused()
        turn = scenario.latest["id"]
        replies = self.interrupt(scenario, scenario.thread, turn)
        self.assertEqual(scenario.latest["status"], "inProgress")
        self.assertEqual(scenario.metadata(scenario.thread)["status"]["type"], "active")
        sent = self.publish(scenario, remaining, generations)
        self.assertTrue(all(frame["params"]["threadId"] == scenario.child for frame in sent))
        self.assertEqual(scenario.latest["status"], "inProgress")
        self.publish(scenario, replies)
        self.assertEqual(scenario.latest["status"], "interrupted")

    def test_parent_interrupt_confirms_exact_turn_and_discards_its_delayed_success(self):
        scenario = PEER["Scenario"]()
        origin, delayed, generations = self.paused_turn(scenario)
        child_turn = scenario.child_latest["id"]
        confirmed = self.publish(scenario, self.interrupt(scenario, scenario.thread, origin))
        self.assertEqual(confirmed[0], {"id": 99, "result": {}})
        receipts = [frame["params"] for frame in confirmed if frame.get("method") == "turn/completed"]
        self.assertEqual([(item["threadId"], item["turn"]["id"], item["turn"]["status"])
                          for item in receipts], [(scenario.thread, origin, "interrupted")])
        self.assertEqual(scenario.child_latest["status"], "inProgress")
        remaining = self.publish(scenario, delayed, generations)
        self.assertEqual([(frame["method"], frame["params"]["threadId"])
                          for frame in remaining], [
                              ("turn/completed", scenario.child),
                              ("thread/status/changed", scenario.child),
                          ])
        self.assertEqual(remaining[0]["params"]["turn"]["id"], child_turn)
        self.assertEqual(scenario.latest["status"], "interrupted")
        self.assertEqual(scenario.child_latest["status"], "completed")
        for thread in (scenario.thread, scenario.child):
            self.assertEqual(scenario.metadata(thread)["status"]["type"], "idle")
        self.assertFalse(any(item.get("text") == "Done." for item in scenario.latest["items"]))
        self.assertTrue(all(item.get("status") != "inProgress" for item in scenario.latest["items"]))
        next_origin, _, _ = self.paused_turn(scenario)
        self.assertEqual(self.publish(scenario, confirmed[1:]), [])
        self.assertEqual(scenario.latest["id"], next_origin)
        self.assertEqual(scenario.latest["status"], "inProgress")

    def test_child_interrupt_does_not_interrupt_parent_or_resurrect_child(self):
        scenario = PEER["Scenario"]()
        origin, delayed, generations = self.paused_turn(scenario)
        confirmed = self.publish(scenario, self.interrupt(scenario, scenario.child, scenario.child_latest["id"]))
        receipts = [frame["params"] for frame in confirmed if frame.get("method") == "turn/completed"]
        self.assertEqual(len(receipts), 1)
        self.assertEqual(receipts[0]["threadId"], scenario.child)
        self.assertEqual(receipts[0]["turn"]["status"], "interrupted")
        self.assertEqual(scenario.latest["status"], "inProgress")
        emitted = self.publish(scenario, delayed, generations)
        self.assertFalse(any(frame["params"]["threadId"] == scenario.child for frame in emitted))
        self.assertEqual(scenario.latest["status"], "completed")
        self.assertEqual(scenario.child_latest["status"], "interrupted")
        self.assertEqual([item["agentsStates"][scenario.child]["status"]
                          for item in scenario.latest["items"] if "agentsStates" in item],
                         ["interrupted", "interrupted"])

    def test_interrupt_rejects_wrong_and_stale_identifiers_without_changing_turn(self):
        scenario = PEER["Scenario"]()
        origin, delayed, generations = self.paused_turn(scenario)
        for thread, turn in [("unknown", origin), (scenario.thread, "stale"),
                             (scenario.child, origin), (scenario.thread, None)]:
            with self.subTest(thread=thread, turn=turn):
                reply = self.interrupt(scenario, thread, turn)
                self.assertEqual(reply[0]["error"]["code"], -32602)
                self.assertEqual(scenario.interrupting, set())
                self.assertEqual(scenario.latest["status"], "inProgress")
        self.publish(scenario, delayed, generations)
        self.assertIn("error", self.interrupt(scenario, scenario.thread, origin)[0])
        next_origin, _, _ = self.paused_turn(scenario)
        self.assertNotEqual(next_origin, origin)
        self.assertIn("error", self.interrupt(scenario, scenario.thread, origin)[0])
        self.assertEqual(self.publish(scenario, delayed, generations), [])
        self.assertEqual(scenario.latest["id"], next_origin)
        self.assertEqual(scenario.latest["status"], "inProgress")

    def test_never_confirm_interrupt_acknowledges_but_keeps_target_active(self):
        for targets in (("parent",), ("child",), ("parent", "child")):
            with self.subTest(targets=targets), mock.patch.dict(os.environ, {
                    "CAGENTS_TOOL_ROWS_NEVER_CONFIRM_INTERRUPT": "1"}):
                scenario = PEER["Scenario"]()
                origin, delayed, generations = self.paused_turn(scenario)
                threads = [scenario.child if target == "child" else scenario.thread for target in targets]
                for target in threads:
                    turn = scenario._latest(target)["id"]
                    replies = self.interrupt(scenario, target, turn)
                    self.assertEqual(replies, [{"id": 99, "result": {}}])
                    self.publish(scenario, replies)
                emitted = self.publish(scenario, delayed, generations)
                for target in threads:
                    self.assertFalse(any(frame.get("method") == "turn/completed"
                                         and frame["params"]["threadId"] == target for frame in emitted))
                    self.assertEqual(scenario._latest(target)["status"], "inProgress")
                    self.assertEqual(scenario.metadata(target)["status"]["type"], "active")
                # A new script must not replace the still-owned child turn.
                next_turn = scenario.request({"id": 100, "method": "turn/start", "params": {
                    "threadId": scenario.thread}}, "/private/codex")
                self.assertIn("error", next_turn[0])

    def test_delayed_playback_stays_settled_after_parent_and_explicit_child_interrupts(self):
        scenario = PEER["Scenario"]()
        replies = scenario.request({"id": 1, "method": "turn/start", "params": {
            "threadId": scenario.thread}}, "/private/codex")
        origin = replies[0]["result"]["turn"]["id"]
        lock, paused, release = threading.Lock(), threading.Event(), threading.Event()
        sent, failures = [], []

        def wait(_duration, _generations):
            paused.set()
            if not release.wait(HANG_GUARD):
                raise TimeoutError("test did not release the scripted turn")
            return True

        def playback():
            try:
                scenario.play(replies, sent.append, lock, scenario.playback(replies))
            except BaseException as error:
                failures.append(error)

        worker = threading.Thread(target=playback)
        patch = mock.patch.object(scenario, "_pause", side_effect=wait)
        patch.start()
        worker.start()
        try:
            self.assertTrue(paused.wait(HANG_GUARD))
            with lock:
                interrupt = self.interrupt(scenario, scenario.thread, origin)
            scenario.play(interrupt, sent.append, lock, scenario.playback(interrupt))
            self.assertEqual(scenario.latest["status"], "interrupted")
            self.assertEqual(scenario.child_latest["status"], "inProgress")
            with lock:
                interrupt = self.interrupt(scenario, scenario.child, scenario.child_latest["id"])
            scenario.play(interrupt, sent.append, lock, scenario.playback(interrupt))
            self.assertEqual(scenario.child_latest["status"], "interrupted")
            confirmed = len(sent)
        finally:
            release.set()
            worker.join(HANG_GUARD)
            patch.stop()
        self.assertFalse(worker.is_alive())
        if failures:
            raise failures[0]
        self.assertEqual(len(sent), confirmed, "late scripted frames escaped the interruption fence")
        self.assertEqual(scenario.latest["status"], "interrupted")

    def test_close_confirmation_can_be_withheld_until_peer_disconnect(self):
        for never_confirm in (False, True):
            with self.subTest(never_confirm=never_confirm), self.connected_peer(never_confirm) as (client, done):
                client.sendall(PEER["transport"].frame(b"", opcode=8))
                if never_confirm:
                    client.settimeout(0.05)
                    with self.assertRaises(TimeoutError):
                        client.recv(1)
                    self.assertFalse(done.is_set(), "a WebSocket close frame is not a transport disconnect")
                else:
                    self.assertTrue(done.wait(HANG_GUARD), "the default peer did not close its connection")
                    self.assertEqual(client.recv(1), b"")

    def test_a_crash_ends_the_server_once_its_turn_has_begun(self):
        endings = []

        def crash(ending):
            endings.append(ending)
            raise EOFError()

        asked = {"stderr": "Error: the store is damaged\n", "status": 3}
        with tempfile.TemporaryDirectory() as home, \
                mock.patch.dict(PEER["serve"].__globals__, {"crash": crash}):
            (Path(home) / "fixture-exit.json").write_text(json.dumps(asked))
            with self.connected_peer(False, home) as (client, done):
                def ask(identifier, method, **params):
                    client.sendall(PEER["transport"].frame(
                        {"id": identifier, "method": method, "params": params}))

                def heard():
                    return PEER["transport"].receive(client, lambda _payload: None)

                ask(1, "thread/start", cwd=home)
                while (started := heard()).get("id") != 1:
                    pass
                ask(2, "turn/start", threadId=started["result"]["thread"]["id"], input=[])
                sent = []
                while not any(frame.get("method") == "turn/started" for frame in sent):
                    sent.append(heard())
                self.assertTrue(done.wait(HANG_GUARD), "the server outlived its crash")
        self.assertEqual(endings, [asked])
        self.assertFalse(any(frame.get("method") == "turn/completed" for frame in sent))

    def test_a_held_resume_is_reported_and_answers_once_released(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            held = Path(home, "fixture-hold-thread-resume")
            held.touch()
            with self.connected_peer(False, home) as (client, _done):
                def ask(identifier, method, **params):
                    client.sendall(PEER["transport"].frame(
                        {"id": identifier, "method": method, "params": params}))

                def heard():
                    return PEER["transport"].receive(client, lambda _payload: None)

                ask(1, "thread/start", cwd=home)
                while (started := heard()).get("id") != 1:
                    pass
                thread = started["result"]["thread"]["id"]
                ask(2, "thread/resume", threadId=thread)
                deadline = time.monotonic() + HANG_GUARD
                while held.read_text() != f"{thread}\n":
                    self.assertLess(time.monotonic(), deadline, "the peer never reported the resume")
                    time.sleep(0.01)
                client.settimeout(0.05)
                with self.assertRaises(TimeoutError):
                    client.recv(1)
                client.settimeout(HANG_GUARD)
                held.unlink()
                while (resumed := heard()).get("id") != 2:
                    pass
                self.assertEqual(resumed["result"]["thread"]["id"], thread)

    def test_never_confirm_close_does_not_hold_a_disconnected_peer(self):
        with self.connected_peer(True) as (client, done):
            client.shutdown(socket.SHUT_WR)
            self.assertTrue(done.wait(HANG_GUARD), "transport EOF left the fixture worker waiting")
            self.assertEqual(client.recv(1), b"")


if __name__ == "__main__":
    unittest.main()
