#!/usr/bin/env python3
"""Contracts of scripts/prove-update that need no build of cagents."""

import sys

sys.dont_write_bytecode = True

from collections import Counter
from contextlib import closing
import fcntl
import http.client
import io
import json
import mmap
import os
from pathlib import Path
import random
import re
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import script_loader

proof = script_loader.load_repo_script(ROOT, "scripts/prove-update")


def said(kind, text):
    return {"kind": kind, ("output" if kind == "tool" else "text"): text}


class Route(unittest.TestCase):
    def test_a_route_is_walked_again_from_where_it_ended(self):
        self.assertEqual(proof.repeat_route(["a", "b", "a"], 3), ["a", "b", "a", "b", "a", "b", "a"])
        self.assertEqual(proof.repeat_route(["a", "b"], 2), ["a", "b", "a", "b"])

    def test_versions_and_routes_are_checked_before_anything_starts(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            for program in ("cagents", "cagentsd"):
                path = Path(folder, program)
                path.write_text("#!/bin/sh\n")
                path.chmod(0o755)
            versions = proof.parse_versions([f"a={folder}", f"b={folder}"])
            self.assertEqual(proof.parse_route("a,b", versions), ["a", "b"])
            for route in ("a", "a,c"):
                with self.assertRaises(ValueError):
                    proof.parse_route(route, versions)
            for values in ([folder], [f"a={folder}", f"a={folder}"], [f"a={folder}/nowhere"]):
                with self.assertRaises(ValueError):
                    proof.parse_versions(values)


class Flushes(unittest.TestCase):
    def test_flushes_and_looks_are_counted_between_two_times(self):
        root = "/var/tmp/r"
        lines = [
            f'10<cagentsd> 99.000000 fsync(5<{root}/home/early>) = 0 <0.500000>',
            f'10<cagentsd> 100.000000 fsync(5<{root}/home/lineage/0123456789abcdef.json> <unfinished ...>',
            f'11<tokio> 100.100000 fdatasync(6<{root}/home/store-wal>) = 0 <0.010000>',
            '11<tokio> 100.200000 getdents64(7</proc>, 0x1 /* 900 entries */, 32768) = 27000 <0.001000>',
            '10<cagentsd> 100.250000 <... fsync resumed>) = 0 <0.250000>',
            '11<tokio> 100.300000 getdents64(7</proc>, 0x1 /* 0 entries */, 32768) = 0 <0.000010>',
            f'11<tokio> 100.400000 getdents64(8<{root}/home>, 0x1 /* 0 entries */, 32768) = 0 <0.000010>',
            '12<tokio> 100.500000 +++ exited with 0 +++',
            f'10<cagentsd> 200.000000 fsync(5<{root}/home/late>) = 0 <0.500000>',
        ]
        self.assertEqual(proof.flushes.summary(proof.flushes.calls_of(lines), root, 99.5, 150.0), {
            "count": 2, "ms": 260.0, "of": {"home/lineage/HASH.json": 1, "home/store-wal": 1},
            "looks_through_processes": 1})


class GitHub(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.feed = Path(folder.name) / "feed"
        (self.feed / "download/v0.2.4").mkdir(parents=True)
        (self.feed / "download/v0.2.4/pieces").write_bytes(b"0123456789")
        (self.feed / "secret").write_text("not a release")
        self.github = proof.github.GitHub(self.feed, lambda: "0.2.4", Path(folder.name) / "github")
        self.addCleanup(self.github.close)

    def ask(self, path, host="github.com", **headers):
        """What a service gets that knows the proxy and the certificates from its environment alone."""
        web = self.github.environment
        proxy = web["HTTPS_PROXY"].removeprefix("http://")
        tls = proof.github.ssl.create_default_context(cafile=web["SSL_CERT_FILE"])
        client = http.client.HTTPSConnection(proxy, context=tls, timeout=10)
        self.addCleanup(client.close)
        client.set_tunnel(host, 443)
        client.request("GET", path, headers=headers)
        answer = client.getresponse()
        return answer.status, answer.read(), answer.headers

    def test_a_published_version_reads_the_feed_as_from_github(self):
        releases = "/CarsonBurke/cagents/releases"
        status, _, headers = self.ask(f"{releases}/latest/download/release-metadata-2.json")
        self.assertEqual((status, headers["Location"]),
                         (302, f"https://github.com{releases}/download/v0.2.4/release-metadata-2.json"))
        self.assertEqual(self.ask(f"{releases}/download/v0.2.4/pieces")[:2], (200, b"0123456789"))
        for wanted, piece in (("2-4", b"234"), ("7-", b"789"), ("8-99", b"89")):
            status, body, headers = self.ask(f"{releases}/download/v0.2.4/pieces", Range=f"bytes={wanted}")
            self.assertEqual((status, body), (206, piece))
            self.assertRegex(headers["Content-Range"], rf"^bytes {wanted[0]}-[0-9]/10$")
        self.assertEqual(self.ask(f"{releases}/download/v0.2.4/pieces", Range="bytes=10-12")[0], 416)
        self.assertEqual(self.github.bytes, 18)
        self.assertTrue(self.github.served("v0.2.4", "pieces"))
        self.assertFalse(self.github.served("v0.2.3", "pieces"))
        self.assertFalse(self.github.served("v0.2.4", "release-metadata-2.json"))

    def test_nothing_else_is_there(self):
        releases = "/CarsonBurke/cagents/releases"
        for path in (f"{releases}/download/nightly/cagents-nightly.json", f"{releases}/download/../secret",
                     f"{releases}/download/v0.2.4/..", f"{releases}/download/../../secret", "/"):
            self.assertEqual(self.ask(path)[0], 404, path)
        with self.assertRaisesRegex(OSError, "403"):
            self.ask("/", host="example.com")
        with self.assertRaises(proof.github.ssl.SSLError):  # nobody else trusts it
            context = proof.github.ssl.create_default_context()
            client = http.client.HTTPSConnection(self.github.proxy.removeprefix("http://"), context=context, timeout=10)
            self.addCleanup(client.close)
            client.set_tunnel("github.com", 443)
            client.request("GET", "/")


class Commands(unittest.TestCase):
    def traffic(self, cli, seconds=0.3):
        """What is found when `cli` answers during a switch. Returns the kinds of failures and the traffic."""
        run = object.__new__(proof.Proof)
        run.held, run.chats, run.accepted_prompts = {"chat-1": "t"}, {}, {}
        run.typist = {"id": "t", "answered": [], "unanswered": []}
        failures = []
        run.next_token = lambda stem: stem
        run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, detail))
        with patch.object(proof.Proof, "cli", lambda _, *command, **__: cli(command)), proof.Traffic(run, 1) as traffic:
            time.sleep(seconds)
        self.assertFalse(set(run.typist["answered"]) & set(run.typist["unanswered"]))
        return failures, traffic

    def test_a_command_that_never_ends_or_breaks_is_a_failure(self):
        def cli(command):
            if command[0] == "terminal":
                raise proof.subprocess.TimeoutExpired("cagents", 60.0)
            if command[1] == "list":
                raise RuntimeError("the run is over")
            return 0, {"ok": True, "data": {"run": {"id": "r"}}}, "", ""

        failures, traffic = self.traffic(cli)
        self.assertEqual({kind for kind, _ in failures}, {"request_failed"})
        self.assertIn("type", " ".join(detail for _, detail in failures))
        self.assertIn("did not end within 60 s", " ".join(detail for _, detail in failures))
        self.assertIn("the run is over", " ".join(detail for _, detail in failures))
        self.assertGreater(traffic.summary()["send"]["count"], 0)

    def test_what_an_old_release_puts_off_is_tried_again_as_the_same_prompt_and_as_another_line(self):
        run = object.__new__(proof.Proof)
        run.held, run.chats, run.accepted_prompts = {"chat-1": "t"}, {}, {}
        run.typist = {"id": "t", "answered": [], "unanswered": []}
        tokens = iter(range(9))
        run.next_token = lambda stem: f"{stem}-{next(tokens)}"
        for again_for, tries in ((60.0, 2), (0.0, 1)):  # any later release may put none off
            asked = {"send": [], "write": []}

            def cli(command):
                asked[command[1]].append(command)
                if len(asked[command[1]]) == 1:
                    return 1, None, "", '{"retryable":true}' if command[1] == "send" else "Connection reset by peer"
                return 0, {"ok": True, "data": {"run": {"id": "r"}}}, "", ""

            traffic = proof.Traffic(run, 1, again_for=again_for)
            with patch.object(proof.Proof, "cli", lambda _, *command, **__: cli(command)), \
                    patch.object(proof.time, "sleep"):
                ended = [traffic.answered(action, 1, time.monotonic())[0] for action in (traffic.send, traffic.type)]
            self.assertEqual(ended, [0, 0] if again_for else [1, 1])
            self.assertEqual(traffic.put_off, 2 if again_for else 0)
            self.assertEqual([len(commands) for commands in asked.values()], [tries, tries])
        # Again, it is the same prompt and another line.
        traffic = proof.Traffic(run, 2, again_for=60.0)
        with patch.object(proof.Proof, "cli", lambda _, *command, **__: (asked[command[1]].append(command)
                                                                         or (1, None, "", "no"))):
            for commands in asked.values():
                commands.clear()
            for tries in (1, 2):
                traffic.send(1, tries)
                traffic.type(1, tries)
        self.assertEqual(asked["send"][0], asked["send"][1])
        self.assertNotEqual(asked["write"][0], asked["write"][1])

    def test_only_what_says_try_again_is_and_not_for_ever(self):
        traffic = proof.Traffic(None, 1, again_for=60.0)
        with patch.object(proof.time, "sleep"):
            said = iter([(1, "Connection refused"), (1, "no such chat"), (0, "")])
            self.assertEqual(traffic.answered(lambda *_: next(said), 1, time.monotonic()), (1, "no such chat"))
            late = time.monotonic() - 61.0
            self.assertEqual(traffic.answered(lambda *_: (1, "Connection refused"), 1, late), (1, "Connection refused"))
        self.assertEqual(traffic.put_off, 0)

    def test_a_full_chat_is_counted_and_nothing_tried_is_a_failure(self):
        failures, traffic = self.traffic(lambda command: (1, None, "", "chat-1 already has 8 prompts waiting")
                                         if command[1] == "send" else (0, {"ok": True}, "", ""))
        self.assertEqual(failures, [])
        self.assertGreater(traffic.summary()["refused_as_full"], 0)
        with patch.object(proof.Traffic, "repeat", lambda *_: None):
            failures, _ = self.traffic(None, 0.0)
        self.assertEqual([kind for kind, *_ in failures], ["nothing_asked"] * 3)

    def test_slow_commands_keep_the_intervals_of_their_neighbors(self):
        traffic = proof.Traffic(None, 1)
        traffic.fail = lambda *_a, **_kw: None
        traffic.done = [(kind, 7, 7.02, 0, "private reply") for kind in traffic.KINDS]
        normal = {}
        traffic.check_waits(10, 300, normal, (10, 10.2))
        self.assertNotIn("commands_ms", normal)
        steps = {"steps": {}}
        traffic.check_waits(10, 300, steps, (10, 10.2))
        self.assertEqual(steps["commands_ms"]["send"], [[-3000, -2980]])

        # The list began later. Both calls ended together, after measurement stopped.
        traffic.done += [("type", 10.1, 10.2, 0, ""), ("look", 10.3, 10.6, 0, "private"),
                         ("send", 9.9, 10.6, 0, "private")]
        leg = {}
        traffic.check_waits(10, 300, leg, (10, 10.2))
        self.assertEqual(leg["commands_ms"], {
            "type": [[-3000, -2980], [100, 200]],
            "look": [[-3000, -2980], [300, 600]],
            "send": [[-3000, -2980], [-100, 600]],
        })

    def test_a_command_may_not_wait_much_longer_than_before_the_switch(self):
        traffic, leg = proof.Traffic(None, 1), {
            "measured_ms": 1000, "cpu_stalled": 0.5, "cpu_s": 10.0, "others_cpu_s": 8.0}
        measured = (9.9, 10.9)
        traffic.fail = lambda kind, detail, **more: failures.append((kind, detail, more))
        before = [("look", at, at + took) for at, took in ((0.0, 0.1), (1.0, 0.15))]
        for since, expected in (([("look", 9.9, 10.45)], []), ([("look", 9.9, 10.65)], ["command_waited_too_long"]),
                                ([("look", 9.9, 30.0), ("look", 30.0, 50.0)], ["command_waited_too_long"])):
            failures = []
            traffic.done = [(*command, 0, "") for command in (*before, *since)]
            with patch.object(proof.Traffic, "KINDS", ("look",)):
                traffic.check_waits(10.0, 300, leg, measured)
            self.assertEqual([kind for kind, *_ in failures], expected)
        self.assertEqual(failures[0][1], "one look took 20100 ms, and 150 ms before the switch; "
                                         "it began -100 ms from the press")
        self.assertEqual(failures[0][2], {"waited_ms": 20100, "too_busy": False})
        # The limit is 600 ms, and others can have cost 400 of the measured second.
        for since, excused in (([(9.9, 10.65)], True), ([(9.9, 11.0)], False),
                               ([(10.95, 11.65)], False), ([(9.3, 10.1)], False),  # after it, and mostly before
                               ([(9.9, 10.85), (10.95, 11.6)], False)):  # the longest is explained, but not the other
            failures, traffic.done = [], [(*command, 0, "") for command in
                                          (*before, *(("look", *times) for times in since))]
            with patch.object(proof.Traffic, "KINDS", ("look",)):
                traffic.check_waits(10.0, 300, leg, measured)
            self.assertEqual(failures[0][2]["too_busy"], excused)
        failures = []
        traffic.done = [("look", 9.9, 30.0, 0, "")]
        with patch.object(proof.Traffic, "KINDS", ("look",)):
            traffic.check_waits(10.0, 300, leg, measured)
        self.assertEqual([kind for kind, *_ in failures], ["nothing_asked"])


class Ending(unittest.TestCase):
    def test_after_the_end_only_the_first_thread_runs_commands(self):
        run = object.__new__(proof.Proof)
        run.commands, run.under_way, run.stopping = threading.Condition(), 0, False
        begun, may_end, said = threading.Event(), threading.Event(), []

        def cli(*_, **__):
            if threading.current_thread() is not threading.main_thread():
                begun.set()
                may_end.wait(10.0)
            said.append(threading.current_thread() is threading.main_thread())

        with patch.object(proof.torture.TortureRun, "cli", cli):
            slow = threading.Thread(target=run.cli)
            slow.start()
            begun.wait(10.0)
            threading.Timer(0.1, may_end.set).start()
            run.stop()
            self.assertEqual(said, [False])  # it waited for the one under way
            refused = []

            def late():
                try:
                    run.cli()
                except RuntimeError as error:
                    refused.append(str(error))

            thread = threading.Thread(target=late)
            thread.start()
            thread.join()
            slow.join()
            run.cli()
        self.assertEqual((said, refused), ([False, True], ["the run is over"]))

    def test_the_version_that_serves_is_known_by_its_program(self):
        run = object.__new__(proof.Proof)
        here = Path(proof.os.readlink("/proc/self/exe")).resolve()
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            for name in ("a", "b", "c"):
                Path(folder, name).mkdir()
                Path(folder, name, "cagentsd").symlink_to(here if name != "a" else "/bin/sh")
            run.versions = {name: Path(folder, name) for name in ("a", "b", "c")}
            pid = proof.os.getpid()
            self.assertEqual([run.version_of(pid, name) for name in ("a", "b", "c")], ["b", "b", "c"])
            run.versions = {"a": Path(folder, "a")}
            with self.assertRaises(RuntimeError):
                run.version_of(pid, "a")

    def test_a_window_that_stayed_on_the_old_version_is_known_by_its_program(self):
        run = object.__new__(proof.InstalledProof)
        run.root, run.version = Path("/var/tmp/tr12345678"), "new"
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            run.versions = {name: Path(folder, name) for name in ("old", "new")}
            old, new = (str(path.resolve() / "cagents-ui") for path in run.versions.values())
            running = [{"exe": old, "argv": [old, "--window", "primary"]}, {"exe": new, "argv": [new, "--watch-window", "7"]},
                       {"exe": "/bin/sh", "argv": ["sh"]}, {"exe": "", "argv": [old]}, {"exe": "", "argv": []}]
            with patch.object(proof.torture, "discover_root_processes", return_value=running):
                self.assertEqual((run.window_versions(), run.window_versions(watchers=True)), (["old"], ["new"]))

    def after_a_switch(self, follows=1.0, watcher_ends=11.0, titles=lambda at: ["a chat"],
                       says=lambda at: ["Completed prompt t1 in 2 steps."], no_picture=False, chat_after=1.0):
        """What is found wrong with a window that follows and changes at these seconds after the switch."""
        run, failures, at = object.__new__(proof.InstalledProof), [], [0.0]
        run.binaries = Path("/nowhere")  # it brings no editor

        def rehearse(*arguments):
            if arguments[0] == "shot" and no_picture:
                raise RuntimeError("no picture")
            if arguments == ("drive", "--json", "--observer", "ocr", "observe"):
                return json.dumps({"runs": [{"ref": f"t{number}", "text": text, "x": 9}
                                            for number, text in enumerate(says(at[0]))]})
            return ""

        def window_versions(watchers=False):
            return ["old"] * (at[0] < watcher_ends) if watchers else ["new" if at[0] >= follows else "old"]
        run.shown, run.version, run.legs, run.has_desktop = "a chat", "new", [{"leg": 1}], True
        run.windows = SimpleNamespace(stopped=threading.Event(), join=lambda timeout: None, error=None,
                                      is_alive=lambda: False, now=lambda: titles(at[0]),
                                      seen=[(0.0, ["a chat"]), (0.5, []), (1.0, ["a chat"])],
                                      longest_without_ms=lambda title=None: 90)
        run.chat_back = SimpleNamespace(is_alive=lambda: chat_after is None or at[0] < chat_after,
                                        join=lambda timeout: proof.time.sleep(min(timeout, (chat_after or 99.0) - at[0])),
                                        stopped=threading.Event(), after_ms=chat_after and chat_after * 1000.0)
        run.rehearse, run.window_versions = rehearse, window_versions
        run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, kill_index))
        with patch.object(proof.Proof, "verify_post_restart"), patch.object(proof.Proof, "settle_and_verify_end"), \
                patch.object(proof.InstalledProof, "verify_editor"), \
                patch.object(proof.time, "sleep", lambda seconds: at.__setitem__(0, at[0] + seconds)), \
                patch.object(proof.time, "monotonic", lambda: at[0]):
            run.verify_post_restart(1, 10, 20)
            run.settle_and_verify_end()
        self.leg, self.waited = run.legs[-1], at[0]
        return failures

    def test_a_window_has_a_moment_to_follow_and_its_watcher_to_end(self):
        self.assertEqual(self.after_a_switch(follows=20.0, watcher_ends=30.0), [])
        self.assertEqual(self.after_a_switch(follows=60.0), [("window_stayed", 1)])
        self.assertEqual(self.after_a_switch(watcher_ends=60.0), [("watcher_stayed", None)])

    def test_a_window_is_judged_after_it_followed(self):
        for then in ([], ["another chat"], ["a chat", "a chat"]):
            self.assertEqual(self.after_a_switch(follows=7.0, titles=lambda at: ["a chat"] if at < 8.0 else then),
                             [("window_differs", 1)])
        self.assertEqual(self.after_a_switch(follows=3.5, titles=lambda at: ["a chat"] * (not 2.5 < at < 3.5)), [])

    def test_the_chat_in_a_window_is_connected_again_in_the_end(self):
        gave_up, tries = ["Could not reconnect this chat. Retry to"], ["Reconnecting", "Completed prompt t1"]
        self.assertEqual(self.after_a_switch(follows=7.0, says=lambda at: gave_up if at > 9.0 else []),
                         [("chat_not_reconnected", 1), ("chat_not_reconnected", None)])
        for wrong in (tries, ["Message"], []):
            self.assertEqual(self.after_a_switch(says=lambda at: wrong), [("chat_not_reconnected", None)])
        self.assertEqual(self.after_a_switch(says=lambda at: tries if at < 12.0 else ["Ran echo step-1-t1"]), [])

    def test_a_window_nobody_can_read_ends_no_run(self):
        def unread(at):
            raise RuntimeError("no picture")
        self.assertEqual(self.after_a_switch(says=unread), [("window_unread", 1), ("window_unread", None)])
        self.assertEqual(self.after_a_switch(no_picture=True), [("window_unread", 1), ("window_unread", None)])

    def test_a_press_without_an_answer_is_written_down_and_the_run_goes_on(self):
        for strikes, failures in ((0, [("request_failed", 4)]), (3, [])):
            run, seen = object.__new__(proof.Proof), []
            run.options, run.legs, run.socket_path = SimpleNamespace(strikes=strikes), [{"leg": 4}], Path("socket")
            run.versions = {"next": Path("next/bin")}
            run.record_failure = lambda kind, area, detail, kill_index=None: seen.append((kind, kill_index))
            with patch.object(proof, "ask", side_effect=ConnectionError("closed")):
                self.assertEqual(run.press("next")[1], 1)
            self.assertEqual(seen, failures)

    def test_a_chat_that_comes_later_is_waited_for_and_gets_a_picture(self):
        self.after_a_switch(watcher_ends=0.0)
        at_once = self.waited
        for after, took in ((40.0, 40000.0), (None, None)):
            self.assertEqual(self.after_a_switch(watcher_ends=0.0, chat_after=after, no_picture=True),
                             [("window_unread", 1), ("window_unread", 1), ("window_unread", None)])
            self.assertEqual(self.leg["chat_in_window_ms"], took)
        self.assertAlmostEqual(self.waited - at_once, 60.0, delta=0.5)

    def test_a_chat_is_looked_for_from_the_windows_return_on(self):
        windows, looks = SimpleNamespace(seen=[(0.0, ["a"])]), []

        def shows_it():
            looks.append(True)
            if len(looks) == 1:
                raise RuntimeError("not yet")
            return len(looks) == 3
        back = proof.ChatBack(windows, shows_it)
        back.stopped = SimpleNamespace(wait=lambda seconds: next(waits))
        waits = iter([False, False, True])
        back.run()
        self.assertEqual((looks, back.after_ms), ([], None))
        windows.seen += [(1.0, []), (2.0, ["a"])]
        waits = iter([False] * 9)
        with patch.object(proof.time, "monotonic", lambda: 4.5):
            back.run()
        self.assertEqual((len(looks), back.after_ms), (3, 2500))

    def test_a_switch_that_begins_without_a_window_is_a_failure_and_not_watched(self):
        run, failures = object.__new__(proof.InstalledProof), []
        run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, kill_index))
        run.has_desktop, run.root, run.shown, run.rehearse = True, Path("/"), None, lambda *_: ""
        for titles, watched in (([], False), (["a chat"], True)):
            started = []
            window = SimpleNamespace(now=lambda: titles, start=lambda: started.append(True))
            with patch.object(proof, "Windows", return_value=window), \
                    patch.object(proof, "ChatBack", lambda *_: SimpleNamespace(start=lambda: started.append(True))):
                run.watch_windows({"leg": 2})
            self.assertEqual((run.shown, len(started)), ("a chat" if watched else None, 2 * watched))
        self.assertEqual(failures, [("window_missing", 2)])

    def test_a_chat_is_opened_although_the_list_changes_before_the_click(self):
        def opened(*chats):
            """What is clicked when each click opens the next of `chats`."""
            run, clicks, shows, at = object.__new__(proof.InstalledProof), [], [], [0.0]
            window = object.__new__(proof.Windows)
            window.now = lambda: shows[-1:]

            def rehearse(*arguments):
                if arguments[1] == "click":
                    clicks.append(arguments[-1])
                    shows.append(chats[len(clicks) - 1])
                return json.dumps({"runs": [{"ref": f"t{len(clicks)}", "text": "Initial check for chat-1..."}]})
            run.rehearse, run.windows = rehearse, window
            with patch.object(proof.time, "sleep", lambda seconds: at.__setitem__(0, at[0] + seconds)), \
                    patch.object(proof.time, "monotonic", lambda: at[0]):
                run.open_chat()
            return clicks
        self.assertEqual(opened("chat-1 · Initial"), ["t0"])
        self.assertEqual(opened("chat-2 · Initial", "chat-2 · Initial", "chat-1 · Initial"), ["t0", "t1", "t2"])
        with self.assertRaises(RuntimeError):
            opened("chat-2 · Initial", "chat-2 · Initial", "chat-2 · Initial")

    def test_open_chat_scrolls_the_sidebar_for_out_of_view_chats(self):
        pages = [
            {"t1": "Initial check for chat-1"},
            {"t2": "Work of codex-1"},
            {"t3": "Work of claude-ended-1"},
        ]

        def open_target(start_index, target):
            run = object.__new__(proof.InstalledProof)
            position, scrolls, clicks = [start_index], [], []
            run.version = "0.2.28"
            run.windows = SimpleNamespace(wait_for=lambda met, what, _: self.assertTrue(met([target]), what))
            run.seen = lambda: pages[position[0]]

            def drive(*what):
                if what[0] == "scroll":
                    notches = int(what[-1])
                    scrolls.append(notches)
                    step = 1 if notches > 0 else -1
                    position[0] = max(0, min(len(pages) - 1, position[0] + step))

            def rehearse(*args):
                clicks.append(args)

            run.drive, run.rehearse = drive, rehearse
            name = run.open_chat(target)
            return name, scrolls, clicks

        self.assertEqual(open_target(0, "claude-ended-1"),
                         ("claude-ended-1", [8, 8], [("drive", "click", "--stale-ok", "t3")]))
        self.assertEqual(open_target(2, "chat-1"),
                         ("chat-1", [8, -8, -8], [("drive", "click", "--stale-ok", "t1")]))
        with self.assertRaisesRegex(RuntimeError, "lists no chat"):
            open_target(0, "missing-1")


class Environment(unittest.TestCase):
    def test_a_service_that_is_asked_to_update_has_its_supervisor(self):
        for way, expected in (("update", {}), ("kill", {"CAGENTS_DAEMON_SUPERVISOR": "off"})):
            run = object.__new__(proof.Proof)
            run.options = SimpleNamespace(way=way)
            with patch.object(proof.torture.TortureRun, "env", return_value={"CAGENTS_DAEMON_SUPERVISOR": "off"}):
                self.assertEqual(run.env(), expected)

    def test_proof_disables_torture_extra_providers_under_full_profile(self):
        self.assertFalse(proof.Proof.include_extra_providers)
        run = object.__new__(proof.Proof)
        run.options = proof.build_parser().parse_args(["--version", "a=/tmp", "--route", "a,a"])
        self.assertEqual(run.options.profile, "full")
        self.assertEqual((run.codex_chat_count(), run.acp_chat_count()), (0, 0))


class Past(unittest.TestCase):
    def test_the_past_is_copies_of_what_finished_under_ids_of_their_own(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            store = Path(folder, "store")
            db = sqlite3.connect(store)
            db.executescript("""
                CREATE TABLE agents(id TEXT PRIMARY KEY, origin TEXT NOT NULL, record TEXT NOT NULL,
                    session_id TEXT UNIQUE, closed INTEGER NOT NULL, workspace_visible INTEGER NOT NULL) STRICT;
                CREATE TABLE agent_runs(id TEXT PRIMARY KEY, agent TEXT NOT NULL REFERENCES agents(id),
                    origin TEXT NOT NULL, idempotency_key TEXT NOT NULL, request TEXT NOT NULL, state TEXT NOT NULL,
                    revision INTEGER NOT NULL, record TEXT NOT NULL, stop_asked INTEGER NOT NULL DEFAULT 0,
                    UNIQUE(origin, idempotency_key)) STRICT;""")
            with self.assertRaises(RuntimeError):
                proof.add_past(store, 3)
            agent = {"id": "a", "name": "chat-1", "closed": False, "session": {"Chat": {"id": "s", "launch": {}}}}
            db.execute("INSERT INTO agents VALUES ('a', '\"User\"', ?, 's', 0, 1)", (json.dumps(agent),))
            for number, state in enumerate(("succeeded", "running")):
                db.execute("INSERT INTO agent_runs VALUES (?, 'a', '\"User\"', ?, '{}', ?, 3, ?, 0)",
                           (f"r{number}", f"k{number}", state, json.dumps({"id": f"r{number}", "agent": "a"})))
            db.commit()
            self.assertEqual(proof.add_past(store, 10), (10, 45))
            self.assertEqual(proof.count_past(store), (10, 45))
            rows = db.execute("SELECT id, session_id, closed, record FROM agents WHERE id != 'a'").fetchall()
            self.assertEqual(len({row[1] for row in rows}), 10)
            for id, session, closed, record in rows:
                record = json.loads(record)
                self.assertEqual((record["id"], record["session"]["Chat"]["id"], record["closed"], closed),
                                 (id, session, True, 1))
            states = db.execute("SELECT state, count(*) FROM agent_runs GROUP BY state").fetchall()
            self.assertEqual(dict(states), {"running": 1, "succeeded": 46})
            db.close()


class Conversation(unittest.TestCase):
    PROMPT = "Hold [torture-prompt: t1 steps=2 sleep=1]"

    def shown(self, *more):
        return [said("user", self.PROMPT), said("tool", "step-1-t1\n"), said("tool", "step-2-t1\n"),
                said("assistant", "Completed prompt t1 in 2 steps."), *more]

    def test_a_turn_shown_whole_and_once_is_as_it_should_be(self):
        self.assertEqual(proof.conversation_issues(self.shown(), [self.PROMPT]), [])

    def test_whatever_is_lost_doubled_or_out_of_order_is_named(self):
        whole = self.shown()
        for entries, issue in (
            (whole[1:], "prompt t1 is shown 0 times"),
            ([whole[0], *whole], "prompt t1 is shown 2 times"),
            (whole[:3], "the reply to t1 is shown 0 times"),
            ([*whole, whole[3]], "the reply to t1 is shown 2 times"),
            ([whole[0], whole[2], whole[1], whole[3]], "t1 shows steps [2, 1], not 1 to 2"),
            ([whole[0], whole[1], whole[3]], "t1 shows steps [1], not 1 to 2"),
        ):
            with self.subTest(issue=issue):
                self.assertEqual(proof.conversation_issues(entries, [self.PROMPT]), [issue])

    def test_a_token_that_begins_another_is_told_apart(self):
        other = "Hold [torture-prompt: t11 steps=1 sleep=1]"
        entries = self.shown(said("user", other), said("tool", "step-1-t11"),
                             said("assistant", "Completed prompt t11 in 1 steps."))
        self.assertEqual(proof.conversation_issues(entries, [self.PROMPT, other]), [])

    def test_what_was_typed_arrives_once_and_in_order(self):
        issues = proof.typing_issues
        self.assertEqual(issues(["a", "x", "b"], ["a", "b"], ["x", "y"]), [])
        self.assertEqual(issues(["a"], ["a", "b"], []), ["b arrived 0 times"])
        self.assertEqual(issues(["a", "a"], ["a"], []), ["a arrived 2 times"])
        self.assertEqual(issues(["x", "x"], [], ["x"]), ["x arrived 2 times"])
        self.assertEqual(issues(["b", "a"], ["a", "b"], []), ["lines arrived in another order"])
        self.assertEqual(issues(["ab"], [], []), ["nobody typed 'ab'"])

    def test_turns_in_hand_have_started_and_not_finished(self):
        events = [{"event": "prompt_start", "token": "a"}, {"event": "prompt_done", "token": "a"},
                  {"event": "prompt_start", "token": "b"}]
        self.assertEqual(proof.turns_in_hand(events, ["a", "b", "c"]), {"b"})

    def test_turns_in_hand_at_a_time_are_those_of_that_time(self):
        events = [{"event": "prompt_start", "token": "a", "at": 1.0}, {"event": "prompt_done", "token": "a", "at": 9.0},
                  {"event": "prompt_start", "token": "b", "at": 6.0}]
        self.assertEqual(proof.turns_in_hand(events, ["a", "b"], at=5.0), {"a"})
        self.assertEqual(proof.turns_in_hand(events, ["a", "b"], at=9.0), {"b"})


class FakeProof:
    """Stands in for a run: a ledger, and a service that refuses the prompts of `refuses`."""

    project = "/nowhere"

    def __init__(self, refuses=()):
        self.ledger, self.failures, self.refuses, self.tokens = [], [], refuses, 0

    def whole_ledger(self):
        return self.ledger

    def next_token(self, stem):
        self.tokens += 1
        return f"{stem}-{self.tokens}"

    def record_failure(self, kind, area, detail, kill_index=None):
        self.failures.append((kind, detail))

    def note(self, at, token, *events):
        self.ledger += [{"event": event, "token": token, "at": at} for event in events]

    def cli(self, *arguments, **_):
        name = arguments[arguments.index("--name") + 1] if "--name" in arguments else arguments[2]
        if name in self.refuses:
            return 1, None, 0, "no\n"
        token = proof.counting.ASKED.search(arguments[-1])[2]
        self.note(100.0, token, "prompt_start", "prompt_done")
        return 0, {"ok": True, "data": {"run": {"id": f"run of {token}"}}}, 0, ""


class Others(unittest.TestCase):
    def test_a_turn_is_judged_by_what_its_provider_wrote(self):
        for events, became in {
            ("prompt_start", "prompt_done"): "finished",
            ("prompt_start", "prompt_cut", "prompt_resumed", "prompt_done"): "cut and went on",
            ("prompt_start", "prompt_cut"): "cut",
            ("prompt_start", "prompt_stopped"): "stopped",
            ("prompt_start", "prompt_start", "prompt_done"): "doubled",
            (): "lost",
        }.items():
            rows = [{"event": event, "token": "t"} for event in events] + [{"event": "prompt_done", "token": "other"}]
            self.assertEqual(proof.outcome(rows, "t"), became)

    def test_a_turn_that_finished_has_lost_its_result_when_its_run_says_otherwise(self):
        events = [{"event": "prompt_done", "token": token} for token in "abc"] + [{"event": "prompt_cut", "token": "d"}]
        runs = {token: f"run-{token}" for token in "abcd"}
        states = {"run-a": "succeeded", "run-b": "interrupted", "run-d": "interrupted"}
        self.assertEqual(proof.results_lost(events, runs, states), {"b": "interrupted", "c": None})

    def test_every_turn_and_the_next_prompt_are_accounted_for_by_provider(self):
        run = FakeProof(refuses=("omp-1",))
        others = proof.OtherChats(run, ["codex", "omp"], 1)
        others.held = {"codex-1": "c", "omp-1": "o"}
        run.note(1.0, "c", "prompt_start")
        run.note(2.0, "o", "prompt_start")
        run.note(9.0, "c", "prompt_done")
        result = others.verify(1, ended_at=5.0, patience=0.0)
        self.assertEqual(result, {"codex": {"turns": {"finished": 1}, "next": {"finished": 1}},
                                  "omp": {"turns": {"cut": 1}, "next": {"refused": 1}}})
        self.assertEqual(run.failures, [("turn_cut", "omp-1: o"), ("next_prompt_refused", "omp-1: no")])
        self.assertEqual(others.runs, {"after-codex-1-1": "run of after-codex-1-1"})

    def test_each_provider_needs_a_turn_in_hand_on_each_leg(self):
        run = FakeProof()
        run.others = proof.OtherChats(run, ["codex", "omp"], 2)
        run.to_work = 5
        for leg in (1, 2):
            run.held = {"chat-1": f"claude-{leg}"}
            run.others.held = {name: f"{leg}-{name}" for name in run.others.chats}
            for token in (*run.held.values(), *run.others.held.values()):
                run.note(1.0, token, "prompt_start")
            run.note(2.0, f"{leg}-codex-1", "prompt_done")
            if leg == 2:
                run.note(2.0, "2-codex-2", "prompt_done")
            report = {"leg": leg}
            proof.Proof.service_ended(run, report, time.monotonic())
            self.assertEqual(report["turns_in_hand"], 4 if leg == 1 else 3)
            if leg == 1:
                self.assertEqual(run.failures, [])
        failure, = run.failures
        self.assertEqual(failure[0], "nothing_at_work")
        self.assertIn("codex", failure[1])

    def test_a_turn_that_ended_before_the_switch_proves_nothing_about_it(self):
        run = FakeProof()
        others = proof.OtherChats(run, ["muse"], 1)
        others.held = {"muse-1": "m"}
        run.note(1.0, "m", "prompt_start", "prompt_done")
        self.assertEqual(others.verify(1, ended_at=5.0, patience=0.0)["muse"]["turns"], {"finished before": 1})

    def test_a_chat_that_never_started_is_told_once_and_left_out(self):
        run = FakeProof(refuses=("agy-2",))
        others = proof.OtherChats(run, ["agy"], 2)
        others.seed()
        self.assertEqual(list(others.chats), ["agy-1"])
        self.assertEqual(run.failures, [("chat_did_not_start", "agy-2: no")])


class Talked(unittest.TestCase):
    def run_with(self, talked, silent=()):
        asked, failures = [], []
        run = SimpleNamespace(
            options=SimpleNamespace(talked=talked), chats={"chat-1": {}},
            others=SimpleNamespace(
                chats={"agy-1": "agy", "omp-1": "omp"},
                tell_all=lambda names, *_: {"agy-1": ("a", None), "omp-1": ("o", "no")},
                wait_for=lambda tokens, event, seconds: asked.append((tokens, event)) or set(silent),
                fail=lambda kind, detail, kill_index: failures.append((kind, detail, kill_index))),
            send_all=lambda kind, work, kill_index: {name: "c" for name in work},
            record_failure=lambda kind, area, detail, kill_index: failures.append((kind, detail, kill_index)))
        proof.Proof.talk(run)
        return asked, failures

    def test_every_chat_answers_each_prompt_before_the_next(self):
        self.assertEqual(self.run_with(0), ([], []))
        self.assertEqual(self.run_with(2), ([(["a", "c"], "prompt_done")] * 2, [("prompt_refused", "omp-1: no", 0)] * 2))

    def test_a_chat_that_never_answers_ends_it(self):
        asked, failures = self.run_with(3, silent=["c"])
        self.assertEqual(len(asked), 1)
        self.assertEqual(failures[-1], ("prompt_stuck", "no answer within 60 s before the first switch: c", 0))


class Modes(unittest.TestCase):
    def test_only_an_accepted_prompt_can_be_stuck(self):
        failures = []
        run = SimpleNamespace(
            modes={"chat-1": "plan", "chat-2": "plan", "chat-3": "plan"}, idle={"chat-2"},
            options=SimpleNamespace(hold=4.0),
            send_all=lambda kind, work, kill_index: {"chat-1": "t1", "chat-2": "t2"},
            started_in=lambda tokens, seconds: {"chat-1": "plan"},
            record_failure=lambda kind, category, message, kill_index=None: failures.append((kind, message)),
        )
        self.assertEqual(proof.Proof.verify_modes(run, 1), 1)
        self.assertEqual(failures, [("prompt_stuck", "chat-2, idle during the switch and changed to plan: "
                                     "its next prompt wasn't done after 64.0 s"),
                                    ("mode_unchecked", "chat-3, at work during the switch: "
                                     "its next prompt wasn't accepted")])


class Strikes(unittest.TestCase):
    def test_every_victim_there_is_is_hit_at_every_moment(self):
        rng = random.Random(1)
        strikes = [proof.Strike.choose(index, rng) for index in range(200)]
        hit = Counter((strike.victims, strike.moment) for strike in strikes)
        for moment in proof.MOMENTS:
            for victims in proof.VICTIMS:
                # Nothing else can be there alone at these moments.
                there = not (victims == ("old",) and moment not in ("press", "start")
                             or victims == ("new",) and moment == "press")
                self.assertEqual(hit[victims, moment] > 0, there, (victims, moment))
        self.assertLessEqual(max(hit.values()) - min(hit.values()), 1)
        self.assertTrue(all(0 <= strike.delay <= proof.MOMENTS[strike.moment] for strike in strikes))

    def test_where_nobody_asks_only_processes_tell_the_moment(self):
        strikes = [proof.Strike.choose(index, random.Random(1), proof.UNASKED_MOMENTS) for index in range(40)]
        self.assertEqual({strike.moment for strike in strikes}, {"press", "start", "end"})
        self.assertIn(("keeper",), {strike.victims for strike in strikes if strike.moment == "end"})

    def test_the_same_seed_strikes_the_same(self):
        first, second = (
            [proof.Strike.choose(index, rng) for index in range(30)]
            for rng in (random.Random(7), random.Random(7))
        )
        self.assertEqual(first, second)


class SavedText(unittest.TestCase):
    PRINTED = "".join(f"T1-LINE-{number:06}\r\n" for number in range(1, 269))

    def lost(self, saved, **options):
        run = proof.Proof.__new__(proof.Proof)
        run.options = SimpleNamespace(**{"way": "update", "strikes": None, "install": None, **options})
        run.transcript_metrics = {"term-1": {**proof.torture.check_transcript_repeats(saved, "T1"), "printed": 268}}
        failures = []
        run.record_failure = lambda kind, area, detail, **_: failures.append((kind, detail))
        run.verify_saved_text()
        return failures

    def test_what_was_not_written_out_is_a_failure(self):
        lines = self.PRINTED.splitlines(keepends=True)
        for saved, missing in (
            (lines, None),
            (lines[:179] + lines[180:], "line 180"),
            (lines[:179] + lines[190:], "lines 180 to 190"),
            (lines[1:], "line 1"),
            (lines[:179], "lines 180 to 268"),
            ([], "lines 1 to 268"),
        ):
            with self.subTest(missing=missing):
                self.assertEqual(self.lost("".join(saved)), [] if missing is None else [
                    ("terminal_text_lost", f"term-1: {missing} of 268 missing from what is saved of it")])

    def test_only_a_killed_service_may_leave_some_out(self):
        self.assertEqual(len(self.lost("", way="kill", install="release")), 1)
        self.assertEqual(self.lost("", strikes=1), [])
        self.assertEqual(self.lost("", way="kill"), [])


class Steps(unittest.TestCase):
    def test_the_last_start_that_is_over_names_its_parts(self):
        said = "".join(
            f'2026-12-25T13:21:3{at}Z  INFO cagents_host::host: cagents daemon is ready instance="production" '
            f'answering_ms=14 ready_ms={ready} helpers=9 slowest_helper_ms=41 parts_ms="process 0.2, Work board {took}"\n'
            for at, ready, took in ((1, 1985, 23.2), (2, 529, 1.3))
        )
        self.assertEqual(proof.start_steps(said + "2026 INFO cagents_host::host: starting cagentsd\n"),
                         {"answering_ms": 14, "ready_ms": 529, "helpers": 9, "slowest_helper_ms": 41,
                          "parts_ms": {"process": 0.2, "Work board": 1.3}})
        parting = ("2026-12-25T13:24:13Z  INFO cagents_host::host::parting: let go for the daemon that takes this one's "
                   "place closed_ms=3 took_ms=21 sessions=111 windows=1 without=[] remembered=true\n")
        self.assertEqual(proof.start_steps(parting + said)["let_go"],
                         {"closed_ms": 3, "took_ms": 21, "sessions": 111, "windows": 1})
        self.assertNotIn("change_ms", proof.start_steps(parting + said))
        change = (
            '2026-12-25T13:24:14.700000Z  INFO cagentsd: starting cagentsd version="0.2.26"\n'
            "2026-12-25T13:24:14.710000Z  INFO cagents_host::supervisor: how long ago each step of the change of daemons was "
            "began_ms=2710 waiting_ms=2500 asked_ms=1800 ended_ms=60 placed_ms=50 disk_faults=7\n"
            '2026-12-25T13:24:15.200000Z  INFO cagents_host::host: cagents daemon is ready ready_ms=480 parts_ms="lease 2.1"\n'
        )
        self.assertEqual(proof.start_steps(said + parting + change)["change_ms"],
                         {"began": -1000, "waiting": -790, "asked": -90, "ended": 1650, "placed": 1660,
                          "first_line": 1700, "ready": 2200, "disk_faults": 7})
        self.assertNotIn("change_ms", proof.start_steps(said + parting + change.replace("2026-12-25T13:24:14.71", "?")))
        for half in ("", "starting cagentsd\n", "cagents daemon is ready ready_ms=5\n", said.rstrip()[:-3]):
            self.assertIsNone(proof.start_steps(half.splitlines(keepends=True)[-1] if half else half))

    def test_only_what_was_written_since_the_press_counts(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as root:
            log = Path(root, "service.log")
            before = 'cagents daemon is ready ready_ms=1 parts_ms="a 1.0"\n'
            log.write_text(before)
            run = proof.Proof.__new__(proof.Proof)
            run.root = Path(root)
            with patch.object(proof.time, "monotonic", side_effect=(0.0, 9.0)):
                self.assertIsNone(run.steps_since(len(before)))
            log.write_text(before + before.replace("1", "2"))
            self.assertEqual(run.steps_since(len(before)), {"ready_ms": 2, "parts_ms": {"a": 2.0}})


@unittest.skipUnless(sys.platform == "linux", "asks Linux what it has in memory")
class ColdPrograms(unittest.TestCase):
    def cool(self, dropped=None):
        """What a run notes of a program that was just written, and what it holds against it."""
        with tempfile.TemporaryDirectory(dir="/var/tmp") as version:
            program = Path(version, "cagentsd")
            program.write_bytes(os.urandom(4 << 20) + b"and a part of a page")
            run, failures, leg = proof.Proof.__new__(proof.Proof), [], {"leg": 1}
            run.record_failure = lambda kind, *_, **more: failures.append(kind)
            with patch.object(proof.sys, "stderr", io.StringIO()) as said, \
                    patch.object(proof.os, "posix_fadvise", dropped or os.posix_fadvise):
                with proof.ColdProgram(program) as cold:
                    run.cool(cold, leg, "next")
                    program.read_bytes()
                    comes_back = time.monotonic() + 10
                    while time.monotonic() < comes_back and (not cold.seen or cold.seen[-1][1] < cold.pages):
                        time.sleep(0.01)
            return cold.summary(0.0), failures, said.getvalue()

    def test_a_program_leaves_memory_before_the_press(self):
        cold, failures, said = self.cool()
        self.assertEqual((cold["before"], cold["pages"]), (cold["pages"], (4 << 20) // mmap.PAGESIZE + 1))
        self.assertEqual((cold["left"], failures), (0, []))
        self.assertEqual(cold["back"][-1][1], cold["pages"])
        self.assertIn(f"0 of {cold['pages']} pages in memory at the press", said)

    def test_a_program_that_stays_in_memory_fails_the_run(self):
        cold, failures, _ = self.cool(dropped=lambda *_: None)
        self.assertEqual((cold["left"], failures), (cold["pages"], ["program_still_in_memory"]))


class Families(unittest.TestCase):
    def test_a_service_and_its_supervisor_are_told_apart_and_seen_to_end(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as version:
            shell = Path(version, "cagentsd")
            shutil.copy("/bin/sleep", shell)
            service = subprocess.Popen(["cagentsd", "30"], executable=shell)
            try:
                began = time.monotonic()
                with proof.Family(service.pid) as family:
                    self.assertEqual(list(family.running()), [service.pid])
                    self.assertIsNone(family.ended(service.pid))
                    service.kill()
                    service.wait()
                    killed = time.monotonic()
                    self.assertEqual(family.running(), {})
                    time.sleep(0.05)
                line, = family.summary(began)
                self.assertAlmostEqual(family.ended(service.pid), killed, delta=0.05)
            finally:
                service.kill()
            self.assertRegex(line, rf"^{service.pid} service of {version}, child of {os.getpid()}, .*, gone \d+, its last thread \d+$")


    def test_the_programs_own_helpers_are_no_services(self):
        self.assertTrue(proof.is_service([b"/x/bin/cagentsd", b""]))
        self.assertTrue(proof.is_service([b"cagentsd", b"--supervised", b"--beside-another", b""]))
        self.assertFalse(proof.is_service([b"/x/bin/cagentsd", b"--prepare-update", b""]))
        self.assertFalse(proof.is_service([b"/usr/bin/sleep", b"30", b""]))

    def test_the_one_that_follows_is_found_whoever_started_it(self):
        """The supervisor may have ended just before, and another have taken over."""
        family = proof.Family(1 << 30)
        family.members = {10: ["service of old", 1, 1.0, 5.0], 11: ["supervisor of old", 10, 2.0, None],
                          12: ["service of new", 11, 3.0, None], 13: ["service of older", 1, 0.5, None],
                          14: ["service of new", 12, 4.0, None], 15: ["service of old", 10, 2.5, None]}  # not yet a program
        with patch.object(proof, "is_running", lambda pid: family.members[pid][3] is None):
            self.assertEqual(family.successor(10), 12)
            family.members[12][3] = 6.0
            self.assertIsNone(family.successor(10))

    def test_a_process_is_no_service_once_it_runs_another_program(self):
        """It is seen first as a copy of its parent, which is what a process is until it runs its own."""
        with tempfile.TemporaryDirectory(dir="/var/tmp") as version:
            shell = Path(version, "cagentsd")
            shutil.copy("/bin/bash", shell)
            service = subprocess.Popen(["cagentsd", "-c", "(read -r; exec sleep 30) <&0; :"], executable=shell,
                                       stdin=subprocess.PIPE)
            try:
                with proof.Family(service.pid) as family:
                    time.sleep(0.1)
                    self.assertEqual(len(family.running()), 2)
                    service.stdin.write(b"\n")
                    service.stdin.close()
                    time.sleep(0.1)
                    self.assertEqual(list(family.running()), [service.pid])
            finally:
                for child in proof.children_of(service.pid):
                    os.kill(child, signal.SIGKILL)
                service.kill()
                service.wait()


class Installers(unittest.TestCase):
    def test_another_installer_keeps_the_fence_once_it_has_it(self):
        with tempfile.NamedTemporaryFile(dir="/var/tmp") as fence:
            begun = threading.Event()
            with open(fence.name, "r+b") as service, proof.Installer(fence.name, begun, 0.0, 0.2) as installer:
                fcntl.flock(service, fcntl.LOCK_EX)
                begun.set()
                time.sleep(0.1)
                freed = time.monotonic()
                fcntl.flock(service, fcntl.LOCK_UN)
                time.sleep(0.1)
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(service, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.assertTrue(installer.at_work.wait(1.0))
            self.assertGreaterEqual(installer.since, freed)
            self.assertAlmostEqual(installer.until - installer.since, 0.2, delta=0.1)
            fcntl.flock(fence.file, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_a_switch_may_be_put_off_only_while_it_works(self):
        installer = proof.Installer("fence", threading.Event(), 0.0, 2.0)
        self.assertFalse(installer.worked(1.0, 2.0))
        installer.since = 3.0
        self.assertFalse(installer.worked(1.0, 2.0))
        self.assertTrue(installer.worked(1.0, 3.5))
        installer.until = 5.0
        self.assertTrue(installer.worked(4.0, 9.0))
        self.assertFalse(installer.worked(6.0, 9.0))

    def test_it_met_a_switch_only_where_that_had_to_wait_for_it(self):
        installer = proof.Installer("fence", threading.Event(), 0.0, 2.0)
        self.assertFalse(installer.met(1.0, 2.0))
        installer.since = 1.5
        self.assertFalse(installer.met(1.0, 2.0), "the new service had given the fence back by then")
        self.assertTrue(installer.met(1.7, 2.0))
        installer.until = 3.5
        self.assertTrue(installer.met(1.0, 3.6))

    def test_a_run_that_failed_does_not_wait_for_the_installer(self):
        with tempfile.NamedTemporaryFile() as fence:
            begun = threading.Event()
            began = time.monotonic()
            with self.assertRaisesRegex(RuntimeError, "over"):
                with proof.Installer(fence.name, begun, 0.0, 30.0) as installer:
                    begun.set()
                    self.assertTrue(installer.at_work.wait(5.0))
                    raise RuntimeError("the run is over")
            self.assertLess(time.monotonic() - began, 5.0)
            self.assertFalse(installer.is_alive())

    def test_held_turns_outlast_the_installer_by_half_of_their_time_at_least(self):
        for installer, shortest, longest in ((None, 6.0, 12.0), (15.0, 21.0, 27.0), (60.0, 66.0, 72.0)):
            with self.subTest(installer=installer):
                run, sent = object.__new__(proof.Proof), {}
                run.options, run.installer_hold = SimpleNamespace(hold=12 + int(installer or 0)), int(installer or 0)
                run.chats, run.pending_approvals, run.idle = dict.fromkeys(map(str, range(50))), {}, set()
                run.others = SimpleNamespace(chats={}, hold=lambda *_: None)
                run.rng, run._read_ledger = random.Random(1), lambda: []
                run.send_all = lambda kind, prompts, kill_index: sent.update(prompts) or {}
                run.hold_turns(1)
                lengths = [int(steps) * float(sleep) for steps, sleep in
                           (re.fullmatch(r"steps=(\d+) sleep=([\d.]+)", prompt).groups() for prompt in sent.values())]
                self.assertEqual(len(lengths), 50)
                self.assertGreaterEqual(min(lengths), shortest - 0.2)
                self.assertLessEqual(max(lengths), longest + 0.2)

    def test_a_release_that_is_replaced_from_outside_says_that_no_installer_was_in_its_way(self):
        run, failures = object.__new__(proof.InstalledProof), []
        run.route, run.version, run.legs, run.next_ready_ms = ["0.2.19", "0.2.20"], "0.2.19", [], {}
        run.asks, run.watch_windows, run.through_its_updater = lambda: [], lambda leg: None, lambda *_: "changed"
        run.options = SimpleNamespace(strikes=None, unasked=False, installer=15.0, flushes=False, steps=False,
                                      cold=False)
        run.record_failure = lambda kind, area, detail, kill_index: failures.append((kind, detail))
        self.assertEqual(run.replace_service(1, 10, 11), "changed")
        self.assertEqual([kind for kind, *_ in failures], ["option_without_effect"])
        self.assertIn("--installer", failures[0][1])

    def test_a_switch_waits_for_an_installer_that_was_there_first_and_not_much_longer(self):
        run = proof.Proof.__new__(proof.Proof)
        for flushes, usable, found in ((False, 14.4, ["installer_ignored"]), (False, 15.2, []),
                                       (False, 21.0, ["update_held_up"]), (True, 21.0, []),
                                       (True, 14.4, ["installer_ignored"])):
            with self.subTest(flushes=flushes, usable=usable):
                run.options, failures, leg = SimpleNamespace(flushes=flushes), [], {"leg": 1}
                run.record_failure = lambda kind, area, detail, kill_index: failures.append(kind)
                self.assertEqual(run.verify_after_installer(leg, 15.0, usable), usable > 15.0)
                self.assertEqual((failures, leg["after_installer_ms"]), (found, round((usable - 15.0) * 1000)))


class Switching(unittest.TestCase):
    """What the old service says while nobody serves yet, and what the run makes of it."""

    def run_on(self, said, asks_itself=True, installer=None, rc=None, leg=1):
        """A switch in which another service serves once the old one has said all of `said`."""
        run = proof.Proof.__new__(proof.Proof)
        run.asks_itself, run.patience = asks_itself, 5.0
        run.legs = [{"leg": leg, "presses": 1}]
        run.press = lambda target: (time.monotonic(), 1)
        run.gave_up = lambda: rc is not None and not said
        said = list(said)
        run.goes_on = lambda old: said.pop(0) if said else (False, None)
        watch = SimpleNamespace(answers=[], serving=lambda but: None if said else (7.0, {"pid": 2}))
        if rc is not None:
            watch.serving = lambda but: None
        steps = iter(range(10_000))
        with patch.object(proof.time, "sleep"), patch.object(proof.time, "monotonic", lambda: next(steps) * 0.01):
            return run.switched(run.legs[0], "next", watch, 0.0, 1, installer), run.legs[0]

    def test_a_command_that_has_not_asked_yet_is_waited_for(self):
        (served, _), leg = self.run_on([(False, None), (False, None), (True, None), None], asks_itself=False)
        self.assertEqual((served, "put_off" in leg), (7.0, False))

    def test_the_service_naming_why_it_refused_is_an_update_failure(self):
        failures = []
        run = SimpleNamespace(setup=lambda: None, give_up=lambda: None,
                              run_kills=lambda: self.run_on([(True, None), (False, "background work")], asks_itself=False),
                              record_failure=lambda *args: failures.append(args))
        proof.carry_out(run)
        self.assertEqual(failures, [("update_failed", "switch", "the old service goes on: background work")])

    def test_a_first_press_can_fail_before_the_first_poll(self):
        with self.assertRaisesRegex(proof.UpdateRefused, "background work"):
            self.run_on([(False, "background work")], asks_itself=False)
        # A previous refusal is still visible when the next command hasn't asked yet.
        (served, _), _ = self.run_on([(False, "previous failure"), (True, None)], asks_itself=False, leg=2)
        self.assertEqual(served, 7.0)

    def test_a_service_asks_again_by_itself_for_what_a_command_wants(self):
        _, leg = self.run_on([(True, None), (False, None), (True, None)], asks_itself=False)
        self.assertEqual((leg["put_off"], leg["presses"]), (1, 1))

    def test_a_command_that_fails_ends_the_wait(self):
        with self.assertRaisesRegex(RuntimeError, "command"):
            self.run_on([(False, None)], asks_itself=False, rc=1)

    def test_an_update_an_installer_held_up_is_waited_for_after_its_command_has_failed(self):
        installer = SimpleNamespace(worked=lambda since, until: True)
        run = proof.Proof.__new__(proof.Proof)
        run.asks_itself, run.patience, run.legs = False, 5.0, [{"leg": 1}]
        run.gave_up = lambda: True
        said = [(False, None), (True, None)]
        run.goes_on = lambda old: said.pop(0) if said else None
        watch = SimpleNamespace(answers=[], serving=lambda but: None if said else (7.0, {"pid": 2}))
        steps = iter(range(10_000))
        with patch.object(proof.time, "sleep"), patch.object(proof.time, "monotonic", lambda: next(steps) * 0.01):
            self.assertEqual(run.switched(run.legs[0], "next", watch, 0.0, 1, installer), (7.0, 2))

    def test_what_is_put_off_for_an_installer_is_asked_for_again(self):
        installer = SimpleNamespace(worked=lambda since, until: True)
        _, leg = self.run_on([(False, None), (True, None)], installer=installer)
        self.assertEqual((leg["put_off"], leg["presses"]), (1, 2))
        with self.assertRaisesRegex(RuntimeError, "nobody was in its way"):
            self.run_on([(False, None), (True, None)])

    def test_a_version_that_breaks_is_a_failure_whoever_is_at_work(self):
        installer = SimpleNamespace(worked=lambda since, until: True)
        with self.assertRaisesRegex(RuntimeError, "signal: 11"):
            self.run_on([(True, None), (False, "it ended (signal: 11)")], installer=installer)


class Service(threading.Thread):
    """Answers `hello` as each of `answers` says; `None` closes the connection instead."""

    def __init__(self, path, answers):
        super().__init__(daemon=True)
        self.answers = iter(answers)
        self.last = None
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(str(path))
        self.listener.listen()

    def run(self):
        while True:
            try:
                stream, _ = self.listener.accept()
            except OSError:
                return
            with stream:
                size = struct.unpack(">I", stream.recv(4, socket.MSG_WAITALL))[0]
                stream.recv(size, socket.MSG_WAITALL)
                self.last = next(self.answers, self.last)
                if self.last is not None:
                    answer = json.dumps({"hello": self.last}).encode()
                    stream.sendall(struct.pack(">I", len(answer)) + answer)


class Watching(unittest.TestCase):
    def test_the_longest_wait_spans_every_answer_of_a_service_that_does_not_serve(self):
        watch = proof.Watch("/nowhere")
        serving = lambda pid: {"serving": True, "pid": pid}
        watch.answers = [(0.0, 0.01, serving(1)), (0.03, 0.04, None), (0.06, 0.07, {"serving": False, "pid": 2}),
                         (0.09, 0.21, serving(2)), (0.23, 0.24, serving(2))]
        self.assertEqual(watch.longest_wait_ms(), 200.0)
        # Where the system doesn't tell of memory, the rest is said all the same.
        watch.stalled = {0.01: {"cpu": 1.0, "io": 2.0, "memory": 0.0}, 0.07: {"cpu": 1.5}, 0.21: {"cpu": 1.05, "io": 2.15}}
        self.assertEqual(watch.stalled_meanwhile(), {"cpu": 0.25, "io": 0.75})
        self.assertEqual(proof.Watch("/nowhere").stalled_meanwhile(), {})
        self.assertEqual(watch.serving(but=1), (0.24, serving(2)))
        self.assertIsNone(watch.serving(but=2))
        self.assertIsNone(watch.serving(after=0.3))

    def test_a_refused_connection_and_a_closed_one_are_no_answer(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            path = Path(folder, "s")
            with proof.Watch(path) as watch:
                time.sleep(0.05)
                service = Service(path, [None, {"serving": True, "pid": 5}])
                service.start()
                deadline = time.monotonic() + 10.0
                while not watch.serving() and time.monotonic() < deadline:
                    time.sleep(0.01)
            service.listener.close()
            self.assertIsNone(watch.answers[0][2])
            self.assertEqual(watch.serving()[1]["pid"], 5)


class Refusals(unittest.TestCase):
    def test_the_same_refusal_is_told_once_with_the_time_it_lasted(self):
        why = "updating; retry with ik-during-chat-{}"
        done = [("send", 1.0, 1.1, 1, why.format(1)), ("send", 3.0, 3.1, 1, why.format(2)),
                ("send", 0.0, 0.5, 0, "fine"), ("look", 2.0, 2.1, 1, "gone")]
        self.assertEqual(proof.refusals(done), {("send", "updating; retry with ID"): [1.1, 3.1], ("look", "gone"): [2.1]})


class Installed(unittest.TestCase):
    def test_the_versions_are_those_of_the_release_and_of_the_feed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            source, feed = Path(folder, "old"), Path(folder, "feed")
            source.mkdir()
            (feed / "latest/download").mkdir(parents=True)
            (feed / "latest/download/release-metadata.json").write_text('{"version": "0.2.20"}')
            with self.assertRaises(ValueError):
                proof.installed_versions(source, feed)
            (source / "cagents-0.2.19-x86_64-unknown-linux-gnu.tar.gz").touch()
            self.assertEqual(proof.installed_versions(source, feed), ("0.2.19", "0.2.20"))

    def windows(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/var/tmp")))
        (root / "desktop").mkdir()
        (root / "desktop/app-env").write_text(f"WAYLAND_DISPLAY=wayland-1\nNIRI_SOCKET={root}/niri\n")
        return proof.Windows(root)

    def test_the_longest_time_without_a_window_counts_one_that_stays_away(self):
        windows = self.windows()
        windows.seen = [(0.0, []), (1.0, ["a"]), (1.5, []), (3.0, ["b"]), (3.1, ["b"])]
        self.assertEqual(windows.longest_without_ms(), 2000)
        windows.seen.append((9.1, []))
        self.assertEqual(windows.longest_without_ms(), 6000)

    def test_a_window_is_back_since_the_end_of_its_last_absence(self):
        self.assertIsNone(proof.back_since([(0.0, ["a"]), (1.0, ["a"])]))
        self.assertEqual(proof.back_since([(0.0, ["a"]), (1.0, []), (2.0, ["a"]), (3.0, []), (4.0, []), (5.0, ["b"]),
                                           (6.0, ["b"])]), 5.0)

    def test_what_is_wrong_with_a_chat_is_read_from_the_picture(self):
        seen = {"t3": "chat-1", "t12": "Could not reconnect this chat. Retry to", "t13": "Retry"}
        self.assertEqual(proof.chat_trouble(seen, over=False), "says 'Could not reconnect this chat. Retry to'")
        self.assertEqual(proof.chat_trouble({"t1": "Disconnected"}, over=False), "says 'Disconnected'")
        self.assertIsNone(proof.chat_trouble({"t1": "Reconnecting"}, over=False))
        self.assertIsNone(proof.chat_trouble({"t1": "Reopen chat"}, over=False))
        self.assertEqual(proof.chat_trouble({"t1": "step-1", "t2": "Reopen chat"}, over=True), "says 'Reopen chat'")
        stopped = {"t1": "This chat stopped after the update."}
        self.assertIsNone(proof.chat_trouble(stopped, over=False))
        self.assertEqual(proof.chat_trouble(stopped, over=True), "says 'This chat stopped after'")

    def test_the_chat_to_open_is_one_in_the_list(self):
        seen = {"t1": "quiet-heron", "t2": "4 Work of omp-5 [torture-pro", "t3": "* Initial check for chat-12..."}
        self.assertEqual(proof.chat_to_open(seen), ("t3", "chat-12"))
        seen["t3"] = "check for chat-12 [torture-pr"
        self.assertEqual(proof.chat_to_open(seen, "chat-12"), ("t3", "chat-12"))
        for read in ("@ work of codex-idle-1", "of codex-idle-1 [tortu"):
            self.assertEqual(proof.chat_to_open({**seen, "t4": read}, "codex-idle-1"), ("t4", "codex-idle-1"))
        del seen["t3"]
        self.assertEqual(proof.chat_to_open(seen), ("t2", "omp-5"))
        with self.assertRaises(RuntimeError):
            proof.chat_to_open(seen, "chat-12")
        del seen["t2"]
        with self.assertRaises(RuntimeError):
            proof.chat_to_open(seen)
        seen = {"t1": f"Work of {proof.BOT} · idle"}
        self.assertEqual(proof.chat_to_open(seen, proof.BOT), ("t1", proof.BOT))
        with self.assertRaisesRegex(RuntimeError, "lists no chat"):
            proof.chat_to_open(seen)

    def test_a_release_with_bot_channels_still_opens_the_channel(self):
        run = object.__new__(proof.InstalledProof)
        run.version = "0.2.24"
        run.seen = lambda: {"t1": "Work of bot-1 · idle"}
        pressed = []
        run.rehearse = lambda *args: pressed.append(args)
        run.windows = SimpleNamespace(wait_for=lambda met, what, _: self.assertTrue(met(["Work of bot-1"]), what))
        self.assertEqual(run.open_chat(proof.BOT), proof.BOT)
        self.assertEqual(pressed, [("drive", "click", "--stale-ok", "t1")])

    def test_the_bot_is_opened_in_its_own_place_and_projects_return(self):
        more = "5 more bots, 1 needs a look, switch sidebar to Bots"
        back = "Back to Projects"
        row = "Work of bot-1 · ~/proj · Finished"
        other = "Work of bot-10 · ~/proj · Finished"
        pane = "Chat pane Work of bot-1, ~/proj, focused, Claude Code"

        def open_from(sidebar, *, listed=True, opened=pane, focused=None):
            run = object.__new__(proof.InstalledProof)
            run.version = "0.2.25"
            clicks, tabs = [], [focused] if focused else []
            run.windows = SimpleNamespace(wait_for=lambda met, what, _: self.assertTrue(
                met(["Work of bot-1 — cagents"]) and not met(["Work of bot-10 — cagents"]), what))

            def named():
                return [{"text": text, "role": "button", "x": 10, "y": 20 * n, "width": 8, "height": 10}
                        for n, text in enumerate(["New tab", *sidebar, *tabs])]

            def drive(verb, at):
                if verb == "hover":
                    return
                self.assertEqual(verb, "click")
                text = next(c["text"] for c in named() if at == f"14,{c['y'] + 5}")
                clicks.append(text)
                if text == more:
                    sidebar[:] = [back, other] + ([row] if listed else [])
                elif text == row:
                    tabs[:] = [opened]
                elif text == back:
                    sidebar[:] = ["Open channel Initial check for chat-1"]
                else:
                    self.fail(f"the wrong control was pressed: {text}")

            run.named, run.drive = named, drive
            with patch.object(proof.app, "until", twice):
                self.assertEqual(run.open_chat(proof.BOT), proof.BOT)
            return clicks

        self.assertEqual(open_from([more]), [more, row, back])
        self.assertEqual(open_from([row, more]), [row])
        self.assertEqual(open_from([back, other, row]), [row, back])
        self.assertEqual(open_from([row, more], focused=pane), [])
        with self.assertRaisesRegex(RuntimeError, "0 controls"):
            open_from([more], listed=False)
        for wrong in (pane.replace("focused", "not focused"), pane.replace("bot-1", "bot-10"), "Bots pane Work of bot-1"):
            with self.assertRaisesRegex(RuntimeError, "window shows no"):
                open_from([row], opened=wrong)

    def test_a_control_not_found_is_told_from_one_not_read(self):
        run = object.__new__(proof.InstalledProof)
        run.at_desktop = threading.Lock()
        answer = {}
        run.rehearse = lambda *args: json.dumps(answer)
        walk = proof.app.App(run, None)

        def look(*names, forgone=None):
            answer.update(forgone=forgone, runs=[
                {"text": name, "role": "button", "x": 1, "y": 2, "width": 3, "height": 4} for name in names])
            try:
                with patch.object(proof.app, "until", twice):
                    return walk.find("Stop the turn")
            except RuntimeError as error:
                return str(error)
            except proof.app.Unexpected as error:
                return str(error)

        self.assertEqual(look("New tab", "Stop the turn"), "2,4")
        self.assertIn("but 'Stop before the turn begins'", look("New tab", "Stop before the turn begins"))
        cut = "it wasn't read to its end within 15s"
        self.assertIn(cut, look("New tab", forgone=cut))
        self.assertFalse(walk.named()[1], "such a list proves nothing gone")

    def test_a_window_is_back_once_it_shows_what_it_showed(self):
        windows = self.windows()
        windows.seen = [(0.0, ["a"]), (1.0, []), (2.0, ["cagents"]), (4.0, ["a"]), (4.1, ["a"])]
        self.assertEqual((windows.longest_without_ms(), windows.longest_without_ms("a")), (2000, 4000))
        self.assertEqual(windows.longest_without_ms("never there"), 4100)

    def test_a_version_may_shorten_a_title_its_own_way(self):
        long = "chat-6 · Initial check for chat-6 [torture-prompt: init steps=2… — cagents"
        self.assertTrue(proof.same_title(long, "chat-6 · Initial check for chat-6… — cagents"))
        self.assertTrue(proof.same_title("a", "a"))
        self.assertTrue(proof.same_title("chat-2 · Initial check steps=2… — cagents", "chat-2 · Initial check steps=2 — cagents"))
        self.assertFalse(proof.same_title("chat-2 · Initial check steps=2 — cagents", "chat-2 · Initial check — cagents"))
        for other in ("chat-6 — cagents", "chat-5 · Initial check for chat-5… — cagents", "… — cagents", "cagents"):
            self.assertFalse(proof.same_title(long, other))
        windows = self.windows()
        windows.seen = [(0.0, [long]), (1.0, []), (2.0, ["chat-6 · Initial check for chat-6… — cagents"])]
        self.assertEqual(windows.longest_without_ms(long), 2000)

    def test_the_titles_are_the_compositors(self):
        windows = self.windows()
        with socket.socket(socket.AF_UNIX) as server:
            server.bind(windows.compositor)
            server.listen()
            asked = []

            def answer():
                client, _ = server.accept()
                with client, client.makefile("rwb") as stream:
                    asked.append(stream.readline())
                    stream.write(json.dumps({"Ok": {"Windows": [{"id": 1, "title": "(3) sh (1)"}, {"id": 2, "title": None}]}})
                                 .encode() + b"\n")

            thread = threading.Thread(target=answer)
            thread.start()
            self.assertEqual(windows.now(), ["", "sh (1)"])
            thread.join()
        self.assertEqual(asked, [b'"Windows"\n'])

    def test_a_watch_that_breaks_off_says_so(self):
        windows = self.windows()  # there is no compositor
        windows.start()
        windows.join(timeout=5.0)
        self.assertIsInstance(windows.error, OSError)


class BackgroundTurn(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.store = Path(folder.name) / "workspace.sqlite3"
        with closing(sqlite3.connect(self.store)) as db, db:
            db.execute("CREATE TABLE agent_runs(id, agent, state)")
            db.execute("INSERT INTO agent_runs VALUES ('original','a','running'),('newer','a','running')")
        self.events = [{"event": "prompt_start", "token": "held", "at": 1}]
        self.count = 2
        self.errors = []

        def cli(*command):
            if command[:2] == ("agent", "spawn"):
                self.assertIn("agents=yes", command[-1])
                return 0, {"data": {"agent": {"id": "a"}, "run": {"id": "original"}}}, "", ""
            self.assertEqual(command, ("daemon", "restart", "--check"))
            return 0, {"data": {"background_subagents": self.count}}, "", ""

        run = SimpleNamespace(workspace_db_path=self.store, cli=cli, whole_ledger=lambda: self.events,
                              project=folder.name, launches_besides=0, next_token=lambda _: "held",
                              record_failure=lambda kind, area, detail: self.errors.append((kind, area)))
        self.turn = proof.BackgroundTurn(run)
        self.turn.run, self.turn.agent = "original", "a"
        self.leg = {"ended_at": 3}

    def state(self, state):
        with closing(sqlite3.connect(self.store)) as db, db:
            db.execute("UPDATE agent_runs SET state = ? WHERE id='original'", (state,))

    def test_an_unavailable_count_is_neither_no_agents_nor_a_stuck_agent(self):
        for expected in (2, 0):
            self.count = None
            with patch.object(proof.time, "sleep", side_effect=lambda _: setattr(self, "count", expected)):
                self.assertEqual(self.turn.count(), expected)
        self.count = None
        with patch.object(proof, "comes_true", side_effect=lambda check, _: check()):
            with self.assertRaisesRegex(RuntimeError, "couldn't count"):
                self.turn.count()
        for malformed in (False, -1, "0"):
            self.count = malformed
            with self.assertRaisesRegex(RuntimeError, "couldn't count"):
                self.turn.count()

    def test_carries_the_original_run_and_does_not_leave_work_running(self):
        self.turn.start(2, 1)
        self.turn.carried(self.leg, ())
        self.count = 0
        self.state("succeeded")
        self.events.append({"event": "prompt_done", "token": "held", "at": 4})
        self.turn.proof.conversation = lambda _: [said("user", self.turn.prompt), said("tool", "step-1-held"),
                                                   said("tool", "step-2-held"), said("assistant", "Completed held")]
        self.turn.settled()
        self.assertEqual(self.errors, [])
        self.assertEqual(self.leg["background_agents"], {"before": 2, "remaining": 0, "run_after": "running",
                                                        "stop_announced": False, "final": "succeeded"})

    def test_when_a_chat_is_already_waiting_and_the_other_idle_both_keep_their_work(self):
        run = object.__new__(proof.Proof)
        run.options, run.installer_hold = SimpleNamespace(hold=12), 0
        run.chats, run.pending_approvals, run.idle = {"one": {}, "two": {}}, {"one": {}}, {"two"}
        run.others = SimpleNamespace(chats={}, hold=lambda *_: None)
        run.send_all = lambda kind, prompts, kill: self.assertFalse(prompts) or {}
        run.whole_ledger = lambda: self.events + [{"event": "prompt_start", "token": "ordinary"}]
        run.background_turn = self.turn
        run.hold_turns(1)
        self.assertEqual(run.to_work, 1)
        self.assertEqual([row["token"] for row in run._read_ledger()], ["ordinary"])
        self.assertEqual((run.pending_approvals, run.idle), ({"one": {}}, {"two"}))

    def test_a_different_active_run_and_another_chats_warning_do_not_cover_the_loss(self):
        self.state("interrupted")
        self.turn.carried(self.leg, ["check-build-2: its current turn stops"])
        self.assertEqual(self.errors, [("background_turn_lost", "chats")])
        self.errors.clear()
        self.turn.carried(self.leg, ["check-build: its current turn does not stop"])
        self.assertEqual(self.errors, [("background_turn_lost", "chats")])
        self.errors.clear()
        for warning in ("its current turn is interrupted", "its current turn will be interrupted",
                        "its current turn and its 2 background tasks stop",
                        "its current turn and its 2 background tasks (“Map” and “Check”) stop",
                        "Updating now stops this agent’s current turn"):
            with self.subTest(warning=warning):
                self.turn.carried(self.leg, [f"check-build: {warning}; after the update it carries on."])
                self.assertFalse(self.errors)
        self.turn.settled()
        self.assertEqual(self.errors, [("background_agents_stuck", "chats")])

    def test_ending_before_the_handoff_is_a_missed_case_afterwards_is_allowed(self):
        self.state("succeeded")
        self.events.append({"event": "prompt_done", "token": "held", "at": 4})
        self.turn.carried(self.leg, ())
        self.assertFalse(self.errors)
        self.events[-1]["at"] = 2
        self.turn.carried(self.leg, ())
        self.assertEqual(self.errors, [("background_turn_missed", "harness")])

    def test_absent_or_unknown_before_the_update_is_not_a_success(self):
        with patch.object(proof, "comes_true", lambda met, seconds: met()):
            for self.count in (0, 1, None):
                with self.subTest(count=self.count), self.assertRaises(RuntimeError):
                    self.turn.start(2, 1)


class WaitingBot(unittest.TestCase):
    """The headless run that asks permission before the first switch."""

    def setUp(self):
        proof_run = object.__new__(proof.InstalledProof)
        proof_run.launches_besides = 0
        proof_run.next_token = lambda _: "T"
        proof_run.answered_approvals = []
        proof_run.pending_approvals = {"other": {"kind": "Question"}}
        proof_run.record_failure = lambda *args, **kw: self.fail(str(args))
        self.enabled = True
        self.definition = {"agent": {"permission_mode": None}, "prompt": "Check tests"}
        self.run_row = {"id": "run", "state": "waiting", "agent": "owner", "run": "execution"}
        self.events = ["sched_start", "approval_asked"]
        self.answers = []
        self.firings = [self.run_row]

        def create(name, prompt, **options):
            self.assertIsNone(options["permission_mode"])
            self.assertIn("[torture-sched: T approve=bash]", prompt)
            return 0, {"data": {"automation": {"id": "bot", "revision": 3}}}, "", ""

        def cli(command, action, target, *args, **kw):
            if command == "agent":
                self.assertEqual(target, "owner")
                if action == "answer":
                    self.assertEqual(args, ("opaque", "one-time"))
                    self.answers.append(args)
                    if len(self.answers) == 2:
                        error = {"kind": "protocol", "message": "No pending request opaque",
                                 "details": {"code": "invalid_request", "retryable": False}}
                        return 1, None, "", json.dumps({"ok": False, "error": error})
                    self.events.extend(["approval_answered", "sched_done"])
                    self.run_row.update(state="succeeded")
                    return 0, {"ok": True}, "", ""
                self.assertEqual(action, "requests")
                data = {"requests": [{"id": "other", "kind": "Command"},
                                     {"id": "opaque", "kind": "Command", "subject": {"allows": "one-time"},
                                      "command": "echo T"}]}
            else:
                self.assertEqual((command, target), ("automation", "bot"))
                data = {"show": {"automation": {"id": "bot", "enabled": self.enabled,
                                                "definition": self.definition, "execution_revision": 7}},
                        "enable": {}, "history": {"history": {"firings": self.firings}},
                        "run-now": {"firing": {"id": "run"}}}[action]
            return 0, {"data": data}, "", ""

        proof_run.create_automation = create
        proof_run.cli = cli
        proof_run.whole_ledger = lambda: [{"event": event, "token": "T"} for event in self.events]
        self.bot = proof.WaitingBot(proof_run)
        polling = patch.object(proof, "comes_true", lambda met, seconds: met() or met())
        polling.start()
        self.addCleanup(polling.stop)
        self.bot.seed()

    def test_same_run_once_even_with_new_settings_and_opaque_request_id(self):
        self.definition = {**self.definition, "new_field": "default"}
        self.bot.finish()
        self.bot.verify()
        self.assertEqual(self.bot.proof.launches_besides, 1)
        self.assertEqual(len(self.answers), 2)  # the second must be refused
        self.assertEqual(len(self.bot.proof.answered_approvals), 1)
        self.assertIn("other", self.bot.proof.pending_approvals)
        self.events.append("sched_done")
        with self.assertRaisesRegex(RuntimeError, "provider"):
            self.bot.verify()

    def test_an_ended_run_is_acceptable_only_if_the_bot_stays_on(self):
        self.run_row.update(state="interrupted")
        self.bot.finish()
        self.bot.verify()
        self.assertFalse(self.answers)
        self.enabled = False
        with self.assertRaisesRegex(RuntimeError, "turned.*off"):
            self.bot.verify()

    def test_it_waits_at_the_first_switch_after_preparation_and_never_starts_a_second_run(self):
        run = self.bot.proof
        run.route = ["0.2.23", "0.2.24"]
        with patch.object(proof.Proof, "hold_turns"), patch.object(proof, "WaitingBot") as waiting:
            run.hold_turns(1)
            waiting.assert_not_called()
            run.bot = {"id": "the continuing bot"}
            run.hold_turns(1)
            run.hold_turns(2)
            waiting.assert_called_once_with(run)
            waiting.return_value.seed.assert_called_once_with()

    def test_the_same_agent_and_execution_must_stay_through_restart(self):
        self.bot.finish()
        for field, different in (("agent", None), ("run", "another")):
            with self.subTest(field=field), patch.dict(self.run_row, {field: different}):
                with self.assertRaisesRegex(RuntimeError, "agent or execution changed"):
                    self.bot.verify()

    def test_an_unanswered_command_cannot_succeed(self):
        self.run_row.update(state="succeeded")
        with self.assertRaisesRegex(RuntimeError, "without approval"):
            self.bot.finish()

    def test_a_changed_rule_or_a_second_run_fails(self):
        old = self.definition
        self.definition = {"agent": {"permission_mode": "bypassPermissions"}, "prompt": "Check tests"}
        with self.assertRaisesRegex(RuntimeError, "settings"):
            self.bot.finish()
        self.definition = old
        self.firings.append({"id": "extra"})
        with self.assertRaisesRegex(RuntimeError, "original run"):
            self.bot.finish()

    def test_no_scheduled_runs_around_the_end_of_the_year(self):
        for month in range(1, 13):
            with patch.object(proof.time, "gmtime", return_value=SimpleNamespace(tm_mon=month)):
                scheduled = int(proof.manual_schedule().split()[3])
            self.assertIn(scheduled, range(1, 13))
            self.assertNotIn(scheduled, (month, month % 12 + 1))

    def test_cannot_leave_a_release_pending(self):
        self.run_row.update(state="interrupted", release_pending=True)
        with self.assertRaisesRegex(RuntimeError, "did not settle"):
            self.bot.finish()


class Bot(unittest.TestCase):
    """One that goes on in one chat, which the window shows."""

    def ran(self, *, pane="new", asked=2, again=(), said=(), beside=(), state="succeeded", agent="a", opens=True, runs=1, told=True, version="0.2.20"):
        """What is recorded when it runs once more, after so many `runs`. Its chat says each of `said` in one look
        after another, and the last of them from then on. `beside` is in the sidebar. Its chat holds its instructions
        `asked` times, and was told to carry out those of each of the bots `again`."""
        looks = iter(said)
        says = [next(looks, "")]
        with tempfile.TemporaryDirectory() as folder:
            run = object.__new__(proof.InstalledProof)
            run.failures, store = [], Path(folder, "workspace.sqlite3")
            with closing(sqlite3.connect(store)) as db, db:
                db.execute("CREATE TABLE panes (id TEXT, kind TEXT, descriptor TEXT)")
                if pane:
                    db.execute("INSERT INTO panes VALUES ('a', 'chat', ?)", (json.dumps({"id": pane}),))
            run.version = version
            run.bot, run.opened, shown = {"id": "b", "token": "T-1", "runs": runs, "agent": "a" if runs else None}, "chat-1", []

            def open_chat(name):
                if not opens:
                    raise RuntimeError("the window lists no chat")
                shown.append(name)
                return name
            run.open_chat, run.picture = open_chat, lambda *_: None
            run.bot_run = lambda: {"state": state, "agent": agent}

            def cli(*_):
                if not told:
                    raise RuntimeError("This caller does not own the agent")
                return 0, {"data": {"agent": {"session": {"Chat": {"id": "new"}}}}}, "", ""
            run.cli = cli
            run.conversation = lambda _: [{"kind": "user", "text": "Work [torture-sched: T-1 steps=1]"}] * asked + [
                {"kind": "user", "text": f"{proof.RUNS_AGAIN} They haven't changed: `cagents bot show {bot}`."} for bot in again] + [
                {"kind": "assistant", "text": "T-1 done"}, {"kind": "user", "text": "[torture-sched: T-10 steps=1]"}]

            def look():
                now, says[0] = says[0], next(looks, says[0])
                return [{"text": now, "x": 600, "y": 400}, *({"text": text, "x": 90, "y": 400} for text in beside)]
            run.look = look
            run.record_failure = lambda kind, area, detail: run.failures.append((kind, area, detail))
            with patch.object(proof, "comes_true", lambda met, seconds: met() or met()), patch.object(proof.time, "sleep"), \
                    patch.object(proof.InstalledProof, "workspace_db_path", store):
                run.run_bot("after the restart")
        return run.failures, shown

    def test_one_whose_pane_follows_it_is_left_as_the_window_was(self):
        self.assertEqual(self.ran(), ([], [proof.BOT, proof.BOT, "chat-1"]))

    def test_one_that_its_pane_or_its_conversation_lost_is_left_behind(self):
        for how, said in ((dict(pane="old"), "its pane names old, and it goes on in new"),
                          (dict(pane=None), "its pane names None, and it goes on in new"),
                          (dict(asked=1), "its conversation holds 1 of its 2 runs"),
                          (dict(said=["Can’t reconnect to this chat"]), "the window says 'Can’t reconnect to this chat'")):
            with self.subTest(**how):
                self.assertEqual(self.ran(**how)[0], [("bot_left_behind", "windows", f"after the restart: {said}")])

    def test_a_run_that_names_the_instructions_its_chat_has_is_one_of_its_runs(self):
        self.assertEqual(self.ran(asked=1, again=["b"])[0], [])
        for how, held in ((dict(asked=1, again=["another"]), 1), (dict(asked=1, again=["b", "b"]), 3),
                          (dict(asked=0, again=["b"]), 1)):
            with self.subTest(**how):
                self.assertEqual(self.ran(**how)[0], [("bot_left_behind", "windows",
                                                       f"after the restart: its conversation holds {held} of its 2 runs")])
        self.assertIn(f'const OPENS: &str = "{proof.RUNS_AGAIN} ', (ROOT / "src/chat/run_again.rs").read_text())

    def test_what_its_chat_says_for_a_moment_or_another_chat_says_is_no_trouble(self):
        self.assertEqual(self.ran(said=["Claude Code isn’t connected. Send a message to continue.", ""])[0], [])
        self.assertEqual(self.ran(beside=["Why a pane was closed"])[0], [])

    def test_one_that_does_not_run_in_its_chat_fails(self):
        for how in (dict(state="failed"), dict(agent="another")):
            with self.subTest(**how):
                [(kind, area, _)] = self.ran(**how)[0]
                self.assertEqual((kind, area), ("bot_did_not_run", "schedules"))

    def test_only_from_its_second_run_on_must_the_service_tell_its_chat(self):
        self.assertEqual(self.ran(runs=0, told=False), ([], [proof.BOT, "chat-1"]))
        [(kind, area, _)] = self.ran(told=False)[0]
        self.assertEqual((kind, area), ("bot_did_not_run", "schedules"))

    def test_a_release_that_would_give_its_chat_away_does_not_show_it(self):
        self.assertEqual(self.ran(runs=0, told=False, version="0.2.19"), ([], []))
        for version, gives in (("0.2.9", True), ("0.1.30", True), ("0.2.20", False), ("0.10.0", False), ("new", False)):
            with self.subTest(version):
                self.assertEqual(proof.gives_opened_bots_away(version), gives)

    def test_a_window_that_does_not_open_its_chat_proves_nothing(self):
        [(kind, area, _)] = self.ran(opens=False)[0]
        self.assertEqual((kind, area), ("window_unread", "harness"))


class Drafts(unittest.TestCase):
    def test_the_composer_is_the_lowest_text_that_asks_for_a_message_beside_the_sidebar(self):
        runs = [{"ref": "a", "text": "Message everyone", "x": 40, "y": 900},
                {"ref": "b", "text": "a message in the chat", "x": 500, "y": 200},
                {"ref": "c", "text": "Steer this turn", "x": 500, "y": 800}]
        self.assertEqual(proof.composer_in(runs), "c")
        self.assertIsNone(proof.composer_in(runs[:1]))
        for says in ("Send while it works", "Send when it’s done", "Send once it has stopped"):
            self.assertEqual(proof.composer_in([*runs[:1], {"ref": "d", "text": says, "x": 400, "y": 900}]), "d")

    def test_a_composer_whose_words_are_not_read_is_beside_its_plus(self):
        runs = [{"ref": "a", "text": "+", "x": 238, "y": 780}, {"ref": "b", "text": "+", "x": 714, "y": 22}]
        self.assertIsNone(proof.composer_in(runs))
        self.assertEqual(proof.composer_in([*runs, {"ref": "c", "text": "+", "x": 291.6, "y": 714}]), "372,714")

    def test_a_draft_is_read_across_lines_and_without_its_first_word(self):
        self.assertTrue(proof.shows_draft(["x", "|arbour lanterns", "before midnight"]))
        self.assertFalse(proof.shows_draft(["Harbour lanterns before"]))
        self.assertFalse(proof.shows_draft([]))

    def test_a_draft_is_found_in_whichever_table_and_window_store_holds_it(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            data = Path(folder)
            (data / "windows/second").mkdir(parents=True)
            stores = {"sessions.sqlite3": "nothing", "carried.sqlite3": json.dumps({"text": proof.DRAFT}),
                      "windows/second/sessions.sqlite3": f"[{proof.DRAFT}]".encode()}
            for name, value in stores.items():
                with sqlite3.connect(data / name) as store:
                    store.execute('CREATE TABLE "odd ""name" (value)')
                    store.execute('INSERT INTO "odd ""name" VALUES (?)', (value,))
                store.close()
            self.assertEqual(sorted(proof.stores_with(data, proof.DRAFT)),
                             ["carried.sqlite3", "windows/second/sessions.sqlite3"])
            self.assertEqual(proof.stores_with(data / "nowhere", proof.DRAFT), [])

    def test_a_draft_the_update_sent_is_no_kept_one(self):
        run, failures = object.__new__(proof.InstalledProof), []
        run.chats, run.others, run.draft_left = {"chat-1": {}}, SimpleNamespace(chats={"codex-1": "codex"}), True
        run.record_failure = lambda kind, area, detail, **_: failures.append((kind, detail))
        run.conversation = lambda name: [said("user", "Work"), said("assistant", f"No {proof.DRAFT} here")]
        run.verify_draft_unsent()
        self.assertEqual(failures, [])
        run.conversation = lambda name: [said("user", proof.DRAFT)] if name == "codex-1" else []
        run.verify_draft_unsent()
        self.assertEqual(failures, [("draft_sent", "codex-1 got the draft as a prompt")])


class Editor(unittest.TestCase):
    def test_a_release_without_its_editor_fails(self):
        run, failures = object.__new__(proof.InstalledProof), []
        run.versions, run.version = {"0.2.23": Path("/nowhere")}, "0.2.23"
        run.record_failure = lambda kind, area, detail, **_: failures.append(kind)
        with patch.object(proof.InstalledProof, "binaries", Path("/nowhere"), create=True):
            run.verify_editor()
        self.assertEqual(failures, ["editor_missing"])


class Asks(unittest.TestCase):
    def test_only_a_release_up_to_0_2_19_may_hang_up_on_the_question(self):
        run = object.__new__(proof.InstalledProof)
        run.socket_path = "/nowhere"
        with patch.object(proof, "ask", side_effect=ConnectionError("closed")):
            run.version = "0.2.19"
            self.assertEqual(run.asks(), ())
            for run.version in ("0.2.20", "0.3.0"):
                with self.assertRaises(ConnectionError):
                    run.asks()


class Restart(unittest.TestCase):
    def test_what_is_gone_or_differs_is_named_and_what_is_new_is_not(self):
        before = {"bot": {"1": ("review", True, 3)}, "agent": {"a": "chat-1", "b": "chat-2"}}
        self.assertEqual(proof.lost_in(before, {**before, "channel": {"c": "new"}}), [])
        lost = proof.lost_in(before, {"bot": {"1": ("review", False, 4)}, "agent": {"a": "chat-1"}})
        self.assertEqual(len(lost), 2)
        self.assertIn("bot 1: was", lost[0])
        self.assertEqual(lost[1], "agent b: gone")

    def restarted(self, *, bots=None, codex=None, no_terminal=None):
        """What a restart is found to have lost that leaves these bots and this Codex conversation."""
        run, failures, stopped, typed = object.__new__(proof.InstalledProof), [], [], []

        def cli(*command, **_):
            if command[:2] == ("terminal", no_terminal):
                raise RuntimeError("no terminal")
            typed.extend(command[3:] if command[:2] == ("terminal", "write") else ())
            bot = [{"id": "b", "name": "review", "enabled": True, "revision": 1}]
            return 0, {"data": {"agents": [], "channels": [], "automations": bots if stopped and bots is not None else bot,
                                "terminal": {"session": {"id": "t"}}}}, "", ""
        whole = [said("user", "Work"), said("assistant", "Done")]
        run.root, run.runtime_subdir, run.daemon_bin, run.project = "/nowhere", "run", Path("/nowhere"), Path("/nowhere")
        run.has_desktop, run.version = False, "0.2.23"
        run.chats, run.others = {"chat-1": {"id": "1"}}, SimpleNamespace(chats={"codex-1": "codex"})
        run.cli, run.serves_again = cli, lambda: True
        run.conversation = lambda name: codex if stopped and codex is not None and name == "codex-1" else whole
        run.rehearse = lambda *command: stopped.append(command)
        run.record_failure = lambda kind, area, detail, **_: failures.append((kind, detail))
        with patch.object(proof.torture, "verify_owned_daemon", return_value=(1, 0)), \
                patch.object(proof.torture, "close_process_pin"), \
                patch.object(proof.select, "select", return_value=([0], [], [])), \
                patch.object(proof, "comes_true", lambda condition, seconds: condition()):
            run.restart_after_update()
        self.assertEqual(stopped, [("stop-daemon",)])
        self.assertIsNotNone(run.restarted_ms)
        self.assertEqual(typed, [] if no_terminal in ("spawn", "write") else ["a line\n"])
        return failures

    def test_bots_and_the_chats_of_every_provider_have_to_outlive_it(self):
        self.assertEqual(self.restarted(), [])
        self.assertEqual(self.restarted(bots=[]), [("lost_by_restart", "bot b: gone")])
        [(kind, detail)] = self.restarted(codex=[])
        self.assertEqual(kind, "lost_by_restart")
        self.assertIn("conversation codex-1", detail)

    def test_a_new_terminal_has_to_work_after_it(self):
        for command in ("spawn", "write", "wait", "close"):
            with self.subTest(fails=command):
                self.assertEqual([kind for kind, _ in self.restarted(no_terminal=command)], ["no_new_terminal"])

    def test_a_new_terminal_claimed_during_close_must_still_answer_and_close(self):
        changed = "Saved terminal ownership changed before close; no cleanup was started"

        def check(*, message=changed, code="terminal_unavailable", retryable=True, fail_at=None,
                  malformed=False, desktop=True):
            error = {"kind": "protocol", "message": message, "details": {"code": code, "retryable": retryable}}
            stderr = "connection closed" if malformed else json.dumps({"ok": False, "error": error})
            run = object.__new__(proof.InstalledProof)
            calls, failures = [], []

            def cli(kind, command, *args, check=True, **_):
                self.assertEqual(kind, "terminal")
                calls.append((command, *args))
                if command == "spawn":
                    return 0, {"data": {"terminal": {"session": {"id": "t"}}}}, "", ""
                if len(calls) == 4:
                    self.assertFalse(check)
                    return 1, None, "", stderr
                self.assertTrue(check)
                if command == fail_at and len(calls) > 4:
                    raise RuntimeError(f"second {command} failed")
                return 0, {}, "", ""

            run.project, run.cli, run.has_desktop = Path("/work"), cli, desktop
            run.record_failure = lambda kind, *_: failures.append(kind)
            run.verify_new_terminal()
            return calls[3:], failures, run.terminal_close_retried

        close = ("close", "t")
        again = [close, ("write", "t", "after refusal\n"), ("wait", "t", "--text", "got after refusal"), close]
        self.assertEqual(check(), (again, [], True))
        for index in (1, 2, 3):
            with self.subTest(failure=again[index][0]):
                self.assertEqual(check(fail_at=again[index][0]), (again[:index + 1], ["no_new_terminal"], index == 3))
        for other in ({"message": "cleanup remains unconfirmed"}, {"retryable": False},
                      {"code": "internal"}, {"malformed": True}, {"desktop": False}):
            with self.subTest(reply=other):
                self.assertEqual(check(**other), ([close], ["no_new_terminal"], False))

    def test_it_needs_an_installed_release(self):
        with patch.object(proof.torture, "check_caller_authority"), patch("sys.stderr"), \
                self.assertRaises(SystemExit) as refused:
            proof.main(["--version", "a=/nowhere", "--route", "a,a", "--restart"])
        self.assertEqual(refused.exception.code, 2)


class Busy(unittest.TestCase):
    """What the computer had to wait for, and the wait for it to have less to do."""

    def test_the_shares_are_of_the_time_since(self):
        totals = iter(({"cpu": 10.0, "io": 5.0}, {"cpu": 12.0, "io": 5.5, "memory": 1.0}))
        clock = iter((100.0, 104.0))
        with patch.object(proof.Stalls, "read", staticmethod(lambda: next(totals))), \
                patch.object(proof.time, "monotonic", lambda: next(clock)):
            self.assertEqual(proof.Stalls().shares(), {"cpu_stalled": 0.5, "io_stalled": 0.12})

    def test_only_the_time_others_can_have_cost_is_excused(self):
        def leg(stalled, others, measured_ms=60000):
            return {"measured_ms": measured_ms, "cpu_stalled": stalled, "cpu_s": 20.0, "others_cpu_s": 20.0 * others}
        for waited, stalled, others, excused in (
                (329.2, 0.45, 0.8, True), (310.8, 0.42, 0.8, True), (386.0, 0.45, 0.8, True), (478.0, 0.46, 0.85, True),
                (30000.0, 0.21, 1.0, False), (30000.0, 0.95, 0.9, False),
                (900.0, 0.95, 0.1, False),  # the new version itself keeps the CPUs busy
                (500.0, 0.9, 0.9, True), (501.0, 0.9, 0.9, False), (2500.0, 0.95, 0.95, False),  # it may, beside others
                (465.0, 0.06, 1.0, False), (None, 0.9, 1.0, False)):
            with self.subTest(waited=waited, stalled=stalled, others=others):
                self.assertEqual(proof.only_too_busy(leg(stalled, others), waited, 300), excused)
        # Nothing is known from after the switch, however long a command went on.
        self.assertFalse(proof.only_too_busy(leg(0.5, 0.92, measured_ms=300), 960.0, 540))
        self.assertTrue(proof.only_too_busy(leg(0.5, 0.92, measured_ms=300), 670.0, 540))
        for missing in ("measured_ms", "cpu_stalled", "cpu_s", "others_cpu_s"):
            self.assertFalse(proof.only_too_busy({k: v for k, v in leg(0.9, 1.0).items() if k != missing}, 301.0, 300))

    def test_a_switch_says_whether_others_can_have_made_it_too_slow(self):
        for stalled, others, excused in ((0.5, 9.0, True), (0.5, 1.0, False), (0.05, 9.0, False)):
            run, failures, checked = object.__new__(proof.Proof), [], []
            run.options = SimpleNamespace(unasked=False, strikes=None, flushes=False, installer=None, steps=False,
                                          cold=True)
            run.versions = {"next": Path("/nowhere")}
            run.cool = lambda program, leg, target: order.append(f"cool {target}")
            run.root, run.socket_path, run.before_switch = Path("/nowhere"), None, None
            order = []
            run.aim = lambda target: order.append(f"aim at {target}")
            run.press = lambda target: order.append("press") or (100.0, 1)
            run.switched = lambda *_: (100.4, 7)
            run.pressed = lambda leg: None
            run.record_failure = lambda kind, *_, **more: failures.append((kind, more["too_busy"]))
            run.run_on = lambda _: (_ for _ in ()).throw(InterruptedError)  # what follows isn't about waiting
            run.version_of = lambda *_: None
            traffic = SimpleNamespace(summary=dict, check_waits=lambda *what: checked.append(what))
            leg = {"leg": 1}
            with patch.object(proof, "Traffic", lambda *_: proof.nullcontext(traffic)), \
                    patch.object(proof, "Watch", lambda *_, **__: proof.nullcontext(
                        SimpleNamespace(longest_wait_ms=lambda: 400.0, stalled_meanwhile=dict))), \
                    patch.object(proof, "Family", lambda _: proof.nullcontext(SimpleNamespace(summary=lambda _: {}))), \
                    patch.object(proof, "Stalls", lambda: order.append("measure") or SimpleNamespace(
                        shares=lambda: {"cpu_stalled": stalled})), \
                    patch.object(proof, "CpuTime", lambda _: order.append("measure") or SimpleNamespace(
                        began=99.9, until=100.3, since=lambda: {"measured_ms": 400, "cpu_s": 10.0, "others_cpu_s": others})), \
                    patch.object(proof.torture, "close_process_pin", lambda _: None), \
                    self.assertRaises(InterruptedError):
                run.update(leg, "next", 5, None)
            self.assertEqual(order, ["aim at next", "cool next", "measure", "measure", "press"])
            self.assertEqual(failures, [("client_waited_too_long", excused)])
            self.assertEqual(checked, [(100.0, 300, leg, (99.9, 100.3))])
            self.assertEqual((leg["measured_ms"], leg["others_cpu_s"]), (400, others))

    def test_the_cpu_time_of_the_proof_and_its_private_user_is_not_others(self):
        me = os.getpid()
        def stat(parent, ticks, childrens=0, began=5):
            return f"1 (a) b) S {parent} {'0 ' * 9}{ticks} 0 {childrens} 0 0 0 0 0 {began} 0".encode()
        files = {"stat": b"cpu  100 0 50 900 9 0 0 0 0 0\ncpu0 1", f"{me}/stat": stat(1, 10), "7001/stat": stat(me, 20),
                 "7002/stat": stat(1, 30), "7002/environ": b"HOME=/var/tmp/ti12/home", "7003/stat": stat(7002, 5),
                 "7004/stat": stat(1, 7), "7004/cmdline": b"kwin\0--socket\0rehearsal-ti12", "7005/stat": stat(1, 40),
                 "7006/stat": stat(1, 3), "7008/stat": stat(1, 1), "7009/stat": stat(1, 1)}
        links = {"7008/exe": b"/var/tmp/ti12/versions/1/cagentsd", "7009/cwd": b"/var/tmp/ti12"}
        with patch.object(proof.CpuTime, "file", staticmethod(lambda name: files.get(name, b""))), \
                patch.object(proof.os, "listdir", lambda _: ["stat", str(me), *map(str, range(7001, 7010))]), \
                patch.object(proof.CpuTime, "link", staticmethod(lambda name: links.get(name, b""))), \
                patch.object(proof.os, "sysconf", lambda _: 100):
            spent = proof.CpuTime("/var/tmp/ti12")

            def since():
                said = spent.since()
                self.assertIsInstance(said.pop("measured_ms", 0), int)
                return said
            # The private user's service is ending, 7006 has reaped another of theirs, and 7007 is new.
            files |= {"stat": b"cpu  300 0 50 900 9 0 0 0 0 0", "7002/stat": stat(1, 130), "7002/environ": b"",
                      "7005/stat": stat(1, 90), "7006/stat": stat(1, 4, childrens=5000), "7007/stat": stat(1, 9),
                      # All of these are the proof's or its user's.
                      "7001/stat": stat(me, 21), "7003/stat": stat(7002, 7), "7004/stat": stat(1, 11),
                      "7008/stat": stat(1, 9), "7009/stat": stat(1, 17)}
            self.assertEqual(since(), {"cpu_s": 2.0, "others_cpu_s": 0.6})
            files["7005/stat"] = stat(1, 2, began=77)  # another process by the same number; what ended isn't known
            self.assertEqual(since(), {"cpu_s": 2.0, "others_cpu_s": 0.12})
            files["7006/stat"] = stat(1, 900)  # read a little later than the whole
            self.assertEqual(since(), {"cpu_s": 2.0, "others_cpu_s": 2.0})
            files.clear()
            self.assertEqual(since(), {})

    def quiet(self, shares, patience):
        now, left = [0.0], list(shares)

        class Stalls:
            def shares(self):
                return left.pop(0)
        with patch.object(proof, "Stalls", Stalls), patch.object(proof.time, "monotonic", lambda: now[0]), \
                patch.object(proof.time, "sleep", lambda seconds: now.__setitem__(0, now[0] + seconds)):
            return proof.wait_for_quiet(patience), len(left)

    def test_a_switch_waits_for_a_quiet_moment_and_not_for_ever(self):
        busy, calm = {"cpu_stalled": 0.5}, {"cpu_stalled": 0.1}
        self.assertEqual(self.quiet([calm, busy], 60.0), ({"waited_s": 5, **calm}, 1))
        self.assertEqual(self.quiet([busy, busy, calm], 60.0), ({"waited_s": 15, **calm}, 0))
        self.assertEqual(self.quiet([busy] * 9, 20.0), ({"waited_s": 20, **busy}, 5))
        self.assertEqual(self.quiet([{}, busy], 60.0), ({"waited_s": 5}, 1))  # nothing says how busy it is


until = proof.app.until


class StoppedChats(unittest.TestCase):
    def setUp(self):
        self.failures, self.running, self.woken = [], set(), []
        rows = [{"event": "prompt_start", "token": f"claude-{how}", "session": how, "ppid": agent, "pid": 1}
                for how, agent in (("ended", 11), ("idle", 12), ("killed", 13))]
        rows += [{"event": "prompt_start", "token": f"codex-{how}", "session": f"c-{how}", "ppid": 1, "pid": agent}
                 for how, agent in (("ended", 21), ("idle", 22), ("killed", 23))]
        self.proof = SimpleNamespace(
            whole_ledger=lambda: rows, resumed=lambda chat: chat["session"] in self.woken, project="/p", launches_besides=0, spawned=[], opened="chat-1",
            next_token=lambda name: name.removesuffix("-1"), chat_choice=lambda _: (), codex_chat_choice=lambda _: (),
            cli=lambda *command: self.proof.spawned.append(command[-1]),
            record_failure=lambda *failure, kill_index=None: self.failures.append(failure[:2]))
        self.stopped = proof.StoppedChats(self.proof, ["claude", "codex"])
        self.stopped.seed()
        self.stopped.note_stopped = lambda: None
        for name, value in (("helper_of", lambda pid: pid + 100), ("is_running", lambda pid: pid in self.running), ("comes_true", lambda met, _: met())):
            patched = patch.object(proof, name, value)
            patched.start()
            self.addCleanup(patched.stop)

    def test_waits_for_the_agent_itself(self):
        self.assertEqual([re.search(r"\S+(?=\]$)", prompt)[0] for prompt in self.proof.spawned],
                         ["then=exit", "cache=5m", "sleep=0.1"] * 2)
        self.assertEqual(self.proof.launches_besides, 3)
        self.running = {13, 23}  # until they are killed
        self.stopped.wait()
        self.assertEqual({chat["session"]: chat["agent"] for chat in self.stopped.chats.values()},
                         {"ended": 11, "idle": 12, "killed": 13, "c-ended": 21, "c-idle": 22, "c-killed": 23})
        self.assertEqual(self.failures, [])

    def test_one_that_still_runs_says_nothing_of_the_version(self):
        self.running, self.woken = {21}, ["ended"]
        self.stopped.wait()
        self.assertEqual(self.failures, [("agents_not_stopped", "harness")])
        self.assertEqual(list(self.stopped.chats), ["claude-idle-1", "claude-killed-1", "codex-idle-1", "codex-killed-1"])
        # Its prompt is still none of the chats that torture-restart counts.
        self.assertTrue(self.stopped.ran({"token": "codex-ended", "session": "c-ended"}))
        self.assertTrue(self.stopped.ran({"token": "written", "session": "idle"}))
        self.assertFalse(self.stopped.ran({"token": "written", "session": "other"}))

    def test_a_stopped_codex_chat_goes_on_with_the_model_and_permissions_it_had(self):
        run = object.__new__(proof.InstalledProof)
        first = {"model": "m", "approvalPolicy": "never", "sandbox": "danger-full-access"}
        policy = {"approvalPolicy": "never", "sandboxPolicy": {"type": "dangerFullAccess"}}
        for later, says in (([first], None), ([{"model": "m"}, policy], None),
                            ([{"model": "m"}], "went on with"),
                            ([first, {"sandboxPolicy": {"type": "readOnly"}}], "'sandbox': 'readonly'")):
            with self.subTest(later), tempfile.TemporaryDirectory(dir="/var/tmp") as root:
                run.root = Path(root)
                (run.root / "logs").mkdir()
                rows = [{"pid": 1, "method": "thread/start", "settings": first}, {"pid": 1, "method": "initialize"},
                        *({"pid": 2, "method": "turn/start", "settings": settings} for settings in later),
                        {"pid": 3, "method": "thread/start", "settings": {"model": "of another chat"}}]
                (run.root / "logs/codex-provider.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))
                chat = {"provider": "codex", "agent": 1}
                said = run.went_on_with(chat, {"pid": 2})
                self.assertIn(says, said) if says else self.assertIsNone(said)
                self.assertEqual(len(chat["asked"]), 1 + len(later))

    def test_what_a_look_finds_wrong_fails_the_update_and_so_does_one_that_never_ends(self):
        self.proof.resumed = lambda chat: 1
        for wrong, ended, failures in (({}, True, 0), ({"claude-idle-1": "shows nothing"}, True, 1), ({}, False, 1),
                                       ({"claude-idle-1": "shows nothing"}, False, 2)):
            self.failures.clear()
            self.stopped.thread = SimpleNamespace(join=lambda timeout: None, is_alive=lambda: not ended)
            self.stopped.wrong = dict(wrong)
            self.stopped.finish()
            self.stopped.finish()
            self.assertEqual(self.failures, [("app_stopped", "windows")] * failures)
        self.assertEqual(self.proof.launches_besides, 3 + 4 * 3)

    def test_a_killed_agents_helper_has_to_be_there_when_the_update_comes(self):
        self.running = {13, 23, 113}  # not that of Codex, which ends with it
        self.proof.kill_own = lambda pid: self.running.discard(pid) or True
        self.stopped.wait()
        self.stopped.kill()
        self.assertEqual(self.running, {113})
        self.stopped.expect_helpers()
        self.assertEqual(self.failures, [])
        self.running.clear()
        self.stopped.expect_helpers()
        self.assertEqual(self.failures, [("helpers_gone", "harness")])
        self.proof.kill_own = lambda pid: False
        self.stopped.kill()
        self.assertEqual(self.failures[1:], [("agents_not_stopped", "harness")] * 2)
        self.assertNotIn("claude-killed-1", self.stopped.chats)


def twice(look, said, patience=0):
    """`until`, without its waits: two looks and it gives up."""
    return look() or until(look, said, 0.0)


class AppPass(unittest.TestCase):
    """--app's own rules, against a service of which each test says how it behaves."""

    class Service:
        project = Path("/nowhere/project")
        has_desktop = False
        unread = None
        windows = SimpleNamespace(now=lambda: ["cagents"])

        def __init__(self, **answers):
            self.answers, self.failures, self.ledger, self.tokens = answers, [], [], 0

        def next_token(self, prefix):
            self.tokens += 1
            return f"{prefix}-{self.tokens}"

        def chat_choice(self, index):
            return ()

        def _read_ledger(self):
            return self.ledger

        def record_failure(self, kind, area, detail):
            self.failures.append((kind, area, detail))

        opened = "chat-1"

        def open_chat(self, name):
            pass

        def cli(self, *command, check=True, timeout=0):
            answer = self.answers["_".join(command[:2])]
            data = answer(*command) if callable(answer) else answer
            return (1, None, "", data) if isinstance(data, str) else (0, {"ok": True, "data": data}, "", "")

    def test_three_turns_may_take_longer_than_one_but_not_forever(self):
        def turns(seconds):
            clock = SimpleNamespace(now=0.0)
            def later(pause):
                clock.now += pause
            def listed(*_):
                if clock.now >= seconds and not service.ledger:
                    service.ledger += [{"event": event, "token": token} for token in "abc"
                                       for event in ("prompt_start", "prompt_done")]
                return {"agents": [{"name": "turns", "state": "succeeded" if service.ledger else "running"}]}
            service = self.Service(agent_list=listed)
            service._read_ledger = lambda: listed() and service.ledger
            run = proof.app.App(service, kill=None)
            with patch.object(proof.app, "time", SimpleNamespace(monotonic=lambda: clock.now, sleep=later)):
                run.finished("turns", *"abc")

        turns(80)
        with self.assertRaisesRegex(Exception, "turns is running and ran"):
            turns(95)

    def stop(self, obeys, withdraws):
        """A chat of one turn that is stopped, by a service that obeys or not and withdraws what waits or not."""
        state, waiting = ["running"], []

        def note(event, token):
            service.ledger.append({"event": event, "token": token, "session": "s", "ppid": 7})

        def send(*command):
            token = command[4].removeprefix("ik-")
            if state[0] == "running":
                waiting.append(token)
            else:
                note("prompt_start", token), note("prompt_done", token)
                state[0] = "succeeded"
            return {}

        def interrupt(*command):
            if not obeys:
                note("prompt_done", "app-stop-1")
            for token in () if withdraws else waiting:
                note("prompt_start", token), note("prompt_done", token)
            state[0] = "cancelled"
            return {}

        service = self.Service(agent_spawn=lambda *_: note("prompt_start", "app-stop-1") or {}, agent_send=send,
                               agent_interrupt=interrupt,
                               agent_list=lambda *_: {"agents": [{"name": "app-stop", "state": state[0]}]})
        run = proof.app.App(service, kill=None)
        run.PARTS = ("stop",)
        run.carry_out()
        return service.failures

    def test_a_stopped_chat_ends_its_turn_and_takes_back_what_waits(self):
        self.assertEqual(self.stop(obeys=True, withdraws=True), [])
        self.assertEqual(self.stop(obeys=False, withdraws=True),
                         [("app_stop", "app", "the stopped turn went on to its end")])
        self.assertEqual(self.stop(obeys=True, withdraws=False),
                         [("app_stop", "app", "a prompt that was taken back ran")])

    def look_at_stopped(self, opens=lambda name: "Completed prompt a", settings="Haiku", starts=0, answers=1, session=None,
                        went_on=None):
        """What is wrong with two chats whose agents had stopped, one of which, `bad`, is as it is said here."""
        service, shown = self.Service(), []
        service.agents, service.whole_ledger = {"good": 0, "bad": 0}, lambda: service.ledger
        # As `rehearse-update shot` takes them.
        service.picture = lambda name, _: self.assertRegex(name, r"^[A-Za-z0-9][A-Za-z0-9-]*$")
        service.went_on_with = lambda chat, ran: went_on if chat["session"] == "bad" else None

        def open_chat(name):
            service.agents[name] += starts if name == "bad" and name not in shown else 0
            shown.append(name)

        def write(_):
            name = shown[-1]
            token = service.next_token("wrote")
            service.agents[name] += answers if name == "bad" else 1
            service.ledger += [{"event": event, "token": token, "session": (name == "bad" and session) or name}
                               for event in ("prompt_start", "prompt_done")]
            return token

        service.open_chat, service.resumed = open_chat, lambda chat: service.agents[chat["session"]]
        service.in_chat = lambda: opens(shown[-1])
        run = proof.app.App(service, kill=None)
        run.write, run.settings = write, lambda: [settings if shown[-1] == "bad" else "Haiku"]
        with patch.object(proof.app, "until", twice), patch.object(proof.app.time, "sleep"):
            wrong = {}
            run.stopped({name: {"session": name, "settings": ["Haiku"]} for name in ("bad", "good")}, wrong)
            return wrong, shown

    def test_a_chat_whose_agent_had_stopped_opens_and_goes_on_with_one_agent(self):
        wrong, shown = self.look_at_stopped()
        self.assertEqual(wrong, {})
        self.assertEqual(self.look_at_stopped(starts=1, answers=0)[0], {})
        self.assertEqual(shown, ["bad", "good", "bad", "good"])  # each is opened before any is written to
        for says, kept in (
            ("shows no message of before", {"opens": lambda name: "" if name == "bad" else "Completed prompt a"}),
            (r"were \['Haiku'\] and are \['Opus'\]", {"settings": "Opus"}),
            ("2 agents were started", {"answers": 2}),
            ("2 agents were started", {"starts": 1}),
            ("went to another conversation", {"session": "other"}),
            ("went on with another model", {"went_on": "it went on with another model"}),
            # A chat that lost its settings is written to all the same.
            (r"are \['Opus'\]; then it went on with", {"settings": "Opus", "went_on": "it went on with another model"}),
        ):
            with self.subTest(says):
                wrong, _ = self.look_at_stopped(**kept)
                self.assertEqual(list(wrong), ["bad"])
                self.assertRegex(wrong["bad"], says)

    def test_opens_stopped_polls_settings_and_handles_codex_plain_model_id(self):
        service = self.Service()
        service.open_chat = lambda name: None
        service.in_chat = lambda: "Completed prompt a"
        run = proof.app.App(service, kill=None)

        # Transient settings on the first poll succeed once the window finishes filling them in.
        polls = iter([
            ["Choose a model, now Haiku", "Choose permissions, now Default"],
            ["Choose a model, now Haiku", "Choose permissions, now Bypass permissions"],
        ])
        run.settings = lambda: next(polls)
        with patch.object(proof.app, "until", twice):
            run.opens_stopped("claude-idle-1", {
                "provider": "claude",
                "settings": ["Choose a model, now Haiku", "Choose permissions, now Bypass permissions"],
            })

        # Stopped Codex chats show plain ID when not in the live list, matching display name and effort.
        codex_live = ["Choose a model, now Offline Mini · High", "Choose permissions, now Never ask · Danger full access"]
        for stopped_model in ("offline-mini · High", "Offline Mini · High"):
            run.settings = lambda m=stopped_model: [f"Choose a model, now {m}", codex_live[1]]
            with patch.object(proof.app, "until", twice):
                run.opens_stopped("codex-idle-1", {"provider": "codex", "settings": codex_live})

        run.settings = lambda: ["Choose a model, now fixture-mini", codex_live[1]]
        with patch.object(proof.app, "until", twice):
            run.opens_stopped("codex-killed-1", {
                "provider": "codex",
                "settings": ["Choose a model, now Fixture Codex", codex_live[1]],
            })

        for bad_actual in (
            ["Choose a model, now offline-mini · Low", codex_live[1]],
            ["Choose a model, now other-model · High", codex_live[1]],
            ["Choose a model, now offline-mini · High", "Choose permissions, now Default"],
        ):
            run.settings = lambda actual=bad_actual: actual
            with patch.object(proof.app, "until", twice), self.assertRaises(proof.app.Unexpected):
                run.opens_stopped("codex-idle-1", {"provider": "codex", "settings": codex_live})

    def tabs(self, closes=lambda focused: True, focuses=True):
        """The buttons and tabs of a window whose x closes a tab or not and whose titles focus theirs or not."""
        service, tabs, focused, clicked, pointed = self.Service(), [], [None], [], [None]

        def named():
            texts = ["New tab", "Settings", "Candidates"]
            for tab in tabs:
                texts += [f"{tab} pane {tab}, Application-wide, {'' if tab == focused[0] else 'not '}focused",
                          f"Close {tab} pane {tab}"]
            return [{"text": text, "role": "button", "x": 10, "y": 20 * row, "width": 8, "height": 10}
                    for row, text in enumerate(texts)]

        def drive(verb, at):
            # Tabs that were pointed at move once the pointer leaves, as it does before every press.
            moves, pointed[0] = pointed[0] != proof.app.ASIDE, at
            if verb == "hover":
                return
            x, y = map(int, at.split(","))
            text = next(control["text"] for control in named() if control["y"] + 5 == y and x == 14)
            clicked.append(text)
            tab = text.removeprefix("Close ").split(" pane ")[0]
            if not text.startswith("Close "):
                if tab not in tabs:
                    tabs.append(tab)
                    focused[0] = tab
                elif focuses:
                    focused[0] = tab
            elif not moves and closes(tab == focused[0]):
                tabs.remove(tab)
                focused[0] = tabs[0] if tabs and tab == focused[0] else focused[0]
            else:
                focused[0] = tab

        service.named, service.drive, service.has_desktop = named, drive, True
        service.pictures = []
        service.picture = lambda name, leg: service.pictures.append(name)
        run = proof.app.App(service, kill=None)
        run.PARTS, run.IN_WINDOW = (), ("tabs",)
        with patch.object(proof.app, "until", twice):
            run.carry_out()
        self.assertEqual(service.pictures, ["app-tabs"] * len(service.failures))
        return [said for _, _, said in service.failures], clicked

    def test_the_x_of_a_tab_has_to_close_it_focused_or_not(self):
        failed, clicked = self.tabs()
        self.assertEqual(failed, [])
        self.assertEqual(clicked[-2:], ["Close Settings pane Settings", "Close Candidates pane Candidates"])
        # As from 0.2.20 to 0.2.23: the x only focuses.
        self.assertEqual(self.tabs(closes=lambda focused: False)[0],
                         ["the x of a tab that isn't focused doesn't close it"])
        self.assertEqual(self.tabs(closes=lambda focused: not focused)[0],
                         ["the x of the focused tab doesn't close it"])
        [said] = self.tabs(focuses=False)[0]
        self.assertRegex(said, "^the window shows no 'Settings pane .*, focused.*', but 'Settings pane .*, not focused'")

    def in_window(self, **parts):
        """What the parts of a window leave behind, in the order they run in, by what each does to it."""
        service, said = self.Service(), []
        service.has_desktop, service.state = True, {"New tab"}
        service.picture = lambda name, leg: said.append(name)
        service.named = lambda: [{"text": text.partition("/")[0], "role": text.partition("/")[2] or "button", "x": 0,
                                  "y": 20 * row, "width": 8, "height": 10} for row, text in enumerate(sorted(service.state))]
        service.open_chat = lambda name: said.append(f"open {name}")

        def drive(verb, *what):
            if verb == "key":
                service.state = service.hidden
            elif verb == "click":
                pressed = sorted(service.state)[int(what[0].split(",")[1]) // 20]
                said.append(f"press {pressed}")
                service.state -= {"Show Projects sidebar", "Search projects/entry"} if "/" in pressed or "Show" in pressed else set()
        service.drive = drive
        run = proof.app.App(service, kill=None)
        run.PARTS, run.IN_WINDOW = (), tuple(parts)
        for name, does in parts.items():
            setattr(run, name, lambda does=does: does(service))
        with patch.object(proof.app, "until", twice):
            run.carry_out()
        return service.failures, said

    def test_what_a_failed_part_left_open_is_undone_and_later_failures_name_it(self):
        def fails(*left, hidden=None):
            def part(service):
                service.hidden, service.state = {"New tab"}, {"New tab", *left} if hidden is None else {hidden}
                raise proof.app.Unexpected("no")
            return part
        failures, said = self.in_window(
            sidebar=fails("Show Projects sidebar"), search=fails("Search projects/entry", "Search projects/toggle button"),
            chat=lambda _: None, terminal=fails(hidden="Cancel"))
        self.assertEqual(failures, [("app_sidebar", "windows", "no"), ("app_search", "windows", "after sidebar failed: no"),
                                    ("app_terminal", "windows", "after sidebar failed: no")])
        self.assertEqual(said, ["app-sidebar", "press Show Projects sidebar", "open chat-1",
                                "app-search", "press Search projects/toggle button", "open chat-1", "app-terminal", "open chat-1"])

    def test_a_window_that_went_by_itself_is_no_slip_of_a_part(self):
        """What is recorded when each part of the walk loses the last window, and what is opened after it."""
        def in_window(*names, pressed="the x of a tab", **does):
            service = self.Service()
            service.has_desktop, shown, opened = True, ["cagents"], []
            service.picture = lambda *_: None
            service.drive = lambda *what: shown.clear() if what[0] == "click" else None
            service.windows = SimpleNamespace(now=lambda: list(shown), wait_for=lambda met, what: self.assertTrue(met(shown), what))
            service.rehearse = lambda *what: (opened.append(what), shown.append("cagents"))
            service.named = lambda: [{"text": "New tab"}] if shown else []
            service.serves_again = lambda: True
            for name, answer in does.items():
                setattr(service, name, answer)
            run = proof.app.App(service, kill=None)
            run.PARTS, run.IN_WINDOW = (), names
            run.find = lambda called, role=None: "1,1"
            run.click = lambda called, role=None: shown.clear() if called == pressed else None
            run.shown = lambda called: proof.app.expect(shown, f"no {called}")
            run.tabs = lambda: (run.click("the x of a tab"), run.shown("Candidates"))
            run.carry_out()
            return [kind for kind, _, _ in service.failures], opened

        launched = [("launch", "main")]
        self.assertEqual(in_window("tabs"), (["app_tabs", "window_gone"], launched))
        # Close was never pressed.
        self.assertEqual(in_window("window", pressed="Maximize"), (["app_window", "window_gone"], launched))
        self.assertEqual(in_window("window"), ([], launched))
        # It was, and what follows went wrong before another was opened, or after.
        self.assertEqual(in_window("window", serves_again=lambda: False), (["app_window"], launched))

        def lost(_):
            raise RuntimeError("no chat in the window")
        self.assertEqual(in_window("window", open_chat=lost), (["app_window"], launched))

    def test_a_service_that_ends_during_the_walk_is_no_slip_of_a_part(self):
        def ended(*pids):
            run, failures = object.__new__(proof.InstalledProof), []
            answers = iter(pids)
            run.service_now = lambda: next(answers)
            run.options = SimpleNamespace(app=SimpleNamespace(App=lambda *_: SimpleNamespace(carry_out=lambda: ["parts"])))
            run.record_failure = lambda kind, area, detail: failures.append((kind, detail))
            with patch.object(proof, "comes_true", lambda met, seconds: met() or met()):
                run.go_through_app()
            self.assertEqual(run.app_parts, ["parts"])
            return failures
        self.assertEqual(ended(7, 7), [])
        # One look that found nothing says nothing.
        self.assertEqual(ended(None, 7, None, 7), [])
        # It went with the window, and nothing or the next window started another.
        self.assertEqual(ended(7, None, None), [("service_gone", "it was 7 before --app and is None after it")])
        self.assertEqual(ended(7, 9), [("service_gone", "it was 7 before --app and is 9 after it")])

    def test_a_message_goes_before_the_prompts_that_wait(self):
        def order(*arrived):
            """What the part says where the provider got these, of the message and two prompts."""
            service = self.Service(**{"send_app-order": {}})
            run, prompts = proof.app.App(service, kill=None), iter(("turn", "first", "second"))
            run.start = lambda *_: next(prompts)
            run.send = lambda *_: next(prompts)
            run.begun = run.finished = lambda *_: None
            service.next_token = lambda _: "message"
            run.events = lambda: [{"event": "prompt_start", "token": "turn"}, *(
                {"event": "mail_received" if token == "message" else "prompt_start", "token": token} for token in arrived)]
            run.order()
        order("message", "first", "second")
        for arrived in (("first", "message", "second"), ("message", "second", "first"), ("first", "second"),
                        ("message", "message", "first", "second")):
            with self.subTest(arrived=arrived), self.assertRaisesRegex(proof.app.Unexpected, "reached the provider as"):
                order(*arrived)

    def test_an_entry_of_a_menu_is_found_by_the_others_where_it_cannot_be_read(self):
        def controls(*texts):
            return [{"text": text, "role": "button", "x": 4, "y": 46 + 51 * row, "width": 292, "height": 49}
                    for row, text in enumerate(texts)]
        # As read from a picture of the menu over a chat, whose text ran into "Terminal".
        read = [dict(zip(("text", "x", "y", "width", "height"), run)) for run in (
            ("Editor", 60, 400, 35, 10), ("New chat", 601, 93, 56, 10), ("Resume chat", 601, 145, 77, 10),
            ("Mode across switchO[", 418, 203, 146, 13), ("=1 sleep=0.1", 864, 203, 76, 14), ("Editor", 602, 246, 35, 10),
            ("Browser", 602, 298, 49, 9))]
        service = self.Service()
        clicked = []
        service.drive = lambda *what: clicked.append(what)
        menu = controls("New chat", "Resume chat", "Terminal", "Editor", "Browser")
        run = proof.app.App(service, kill=None)
        for named, runs, at in ((menu, read, "629,200"), (menu, read[:2], None), (menu, [], None),
                                ([entry for entry in menu if entry["text"] != "Terminal"], read, None)):
            clicked.clear()
            service.named, service.look = lambda named=named: named, lambda runs=runs: runs
            with patch.object(proof.app, "until", twice):
                if at:
                    run.choose("Terminal")
                else:
                    with self.assertRaisesRegex(proof.app.Unexpected, "no menu with 'Terminal'"):
                        run.choose("Terminal")
            self.assertEqual([what for what in clicked if what[0] == "click"], [("click", at)] if at else [])

    def test_a_click_needs_the_one_control_of_that_name(self):
        service = self.Service()
        run, clicked = proof.app.App(service, kill=None), []
        service.drive = lambda *what: clicked.append(what)
        entry, toggle = ({"text": "Search projects", "role": role, "x": 0, "y": y, "width": 20, "height": 10}
                         for role, y in (("entry", 0), ("toggle button", 50)))
        service.named = lambda: [entry, toggle]
        with patch.object(proof.app, "until", twice):
            with self.assertRaisesRegex(proof.app.Unexpected, "2 controls called 'Search projects'"):
                run.click("Search projects")
            with self.assertRaisesRegex(proof.app.Unexpected, "0 controls called 'Search'"):
                run.click("Search")
            run.click("Search projects", role="toggle button")
        self.assertEqual([what for what in clicked if what[0] == "click"], [("click", "10,55")])
        # Another tab closed, and this one is still on its way.
        places = iter((90, 70, 50, 50))
        service.named = lambda: [{"text": text, "role": "button", "x": x, "y": 0, "width": 20, "height": 10}
                                 for text, x in (("New tab", 0), ("Close it", next(places)))]
        with patch.object(proof.app, "until", twice), \
                self.assertRaisesRegex(proof.app.Unexpected, "not one that stands still"):
            run.click("Close it")
        with patch.object(proof.app, "until", twice):
            run.click("Close it")
        self.assertEqual(clicked[-2:], [("hover", proof.app.ASIDE), ("click", "60,5")])
        # An open tooltip hides the name of everything else, so that nothing is known to be gone.
        with (patch.object(proof.app, "until", twice),
              self.assertRaisesRegex(proof.app.Unexpected, "still there")):
            service.named = lambda: [entry]
            run.gone("Settings pane .*", "still there")
        self.assertEqual(clicked[-1], ("hover", proof.app.ASIDE))

    def test_a_part_that_fails_is_named_and_the_next_goes_on(self):
        service = self.Service(automation_create="no such command", work_rm={})
        run = proof.app.App(service, kill=None)
        run.bot = lambda: run.ask("automation", "create")
        run.order = lambda: None
        run.worktree = lambda: run.refused("work", "rm")
        run.stop = lambda: {}["missing"]
        run.killed = lambda: None
        self.assertEqual([part["part"] for part in run.carry_out()], ["bot", "order", "worktree", "stop", "killed"])
        self.assertEqual(service.failures, [
            ("app_bot", "app", "`automation create` failed: no such command"),
            ("app_worktree", "app", "`work rm` wasn't refused: "), ("app_stop", "app", "KeyError('missing')")])

    def test_what_the_services_said_is_kept_beside_the_report(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            root, report = Path(folder, "root"), Path(folder, "from-0.2.22.json")
            root.mkdir()
            proof.keep_log(root, report)  # one that ended before a service began
            self.assertEqual(list(Path(folder).glob("*.log")), [])
            (root / "service.log").write_text("ready")
            proof.keep_log(root, report)
            self.assertEqual(Path(folder, "from-0.2.22.service.log").read_text(), "ready")

    def test_the_button_is_clicked_once_it_is_offered_and_missed_when_it_is_not(self):
        for texts, clicks, failed in (([{}, {"t4": "Update to 0.2.23"}], [("click", "--stale-ok", "t4")], []),
                                      ([{"t1": "a chat"}], [], ["no_update_button"])):
            run = object.__new__(proof.InstalledProof)
            run.options, run.version, run.gone_from = SimpleNamespace(button=True, back=False), "0.2.22", set()
            run.route, run.legs, clicked, failures = ["0.2.22", "0.2.23"], [{"leg": 1}], [], []
            looks = iter(texts)
            run.seen = lambda: next(looks, texts[-1])
            run.drive = lambda *what: clicked.append(what)
            run.picture = lambda *_: None
            run.record_failure = lambda kind, *_, **__: failures.append(kind)
            with patch.object(proof, "comes_true", lambda condition, seconds: condition() or condition()):
                run.aim("0.2.23")
                self.assertEqual(clicked, [])
                run.seen = None  # no look belongs to the press
                _, presses = run.press("0.2.23")
            self.assertEqual((clicked, failures, presses), (clicks, failed, 1))

    def test_the_pictures_of_a_failed_run_outlive_its_root(self):
        with tempfile.TemporaryDirectory() as folder:
            root, report = Path(folder, "root"), Path(folder, "from-0.2.22.json")
            proof.keep_pictures(root, report)
            (root / "shots").mkdir(parents=True)
            proof.keep_pictures(root, report)
            self.assertFalse(report.with_suffix(".shots").exists())
            for name in ("earlier", "later"):
                (root / "shots" / name).write_bytes(b"picture")
                proof.keep_pictures(root, report)
                (root / "shots" / name).unlink()
            self.assertEqual([path.name for path in Path(folder, "from-0.2.22.shots").iterdir()], ["later"])

    def test_pictures_that_cannot_be_kept_leave_no_private_user_behind(self):
        ended = []
        run = SimpleNamespace(seed=1, root=Path("/nowhere"), route=["a", "b"], failures=[{"kind": "app_tabs"}], stop=lambda: None,
                              teardown=lambda: ended.append(True),
                              report=lambda: {"failure_count": 1, "failures": [], "legs": []})
        with tempfile.TemporaryDirectory() as folder, patch.object(proof, "InstalledProof", lambda _: run), \
                patch.object(proof, "carry_out", lambda _: None), patch.object(proof, "tell", lambda _: None), \
                patch.object(proof, "keep_pictures", side_effect=OSError(28, "No space left on device")), \
                patch.object(proof.torture, "check_caller_authority", lambda: None), \
                patch.object(proof.signal, "signal", lambda *_: None):
            report = Path(folder, "report.json")
            self.assertEqual(proof.main(["--install", "old", "--feed", "feed", "--windows", "--report", str(report)]), 1)
            self.assertTrue(report.exists())
        self.assertEqual(ended, [True])

    def test_what_goes_wrong_before_the_update_is_not_the_new_versions_fault(self):
        run = object.__new__(proof.InstalledProof)
        run.failures, run.seed, run.version, run.legs = [], 1, "0.2.24", []
        with patch.object(proof.InstalledProof, "desktop_ran_out", lambda _: False):
            run.record_failure("bot_did_not_run", "schedules", "it failed")
            run.legs.append({"leg": 1})
            run.record_failure("bot_did_not_run", "schedules", "it failed")
        self.assertEqual([(each["area"], each["detail"]) for each in run.failures],
                         [("harness", "before any update, in 0.2.24: it failed"), ("schedules", "it failed")])

    def test_what_a_window_does_not_show_after_the_desktops_limit_is_nobodys_fault(self):
        with tempfile.TemporaryDirectory() as folder:
            run = object.__new__(proof.InstalledProof)
            run.root, run.failures, run.seed, run.legs = Path(folder), [], 1, [{"leg": 1}]
            log = Path(folder, "logs/desktop.log")
            log.parent.mkdir()
            for said in (None, "holding native slot 1\n", "holding native slot 1\ndesktop reached its 2400s limit\n"):
                if said:
                    log.write_text(said)
                run.record_failure("app_tabs", "windows", "gone")
                run.record_failure("prompt_stuck", "chats", "stuck", kill_index=1)
        self.assertEqual([failure["area"] for failure in run.failures], ["windows", "chats"] * 2 + ["harness", "chats"])
        self.assertEqual(run.failures[-2]["detail"], "the desktop had reached its limit: gone")
        limit = re.search(r"printf '(.*) %ss limit", (ROOT / "scripts/rehearse-update").read_text())[1]
        self.assertTrue("desktop reached its 2400s limit".startswith(limit))

    def test_the_file_named_is_what_goes_through_the_app(self):
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder, "walk.py")
            file.write_text("def App(proof, kill): return proof\n")
            options = []
            with patch.object(proof, "InstalledProof", lambda each: options.append(each) or (_ for _ in ()).throw(RuntimeError())), \
                    patch.object(proof.torture, "check_caller_authority", lambda: None), \
                    patch.object(proof.signal, "signal", lambda *_: None):
                for named in ((), (str(file),)):
                    self.assertEqual(proof.main(["--install", "old", "--feed", "feed", "--app", *named, "--restart"]), 1)
                file.write_text("def (")
                with self.assertRaises(SystemExit):
                    proof.main(["--install", "old", "--feed", "feed", "--app", str(file)])
            self.assertEqual([hasattr(each.app, "until") for each in options], [True, False])
            self.assertEqual(options[1].app.App("proof", None), "proof")

    def test_only_a_process_of_the_private_user_is_killed(self):
        run = object.__new__(proof.InstalledProof)
        run.root, killed = Path("/nowhere"), []
        with patch.object(proof.torture, "discover_root_processes", lambda root: [{"pid": 5, "start_ticks": 1}]), \
                patch.object(proof.torture, "signal_owned_process", lambda process, *_: killed.append(process["pid"]) or True):
            self.assertTrue(run.kill_own(5))
            self.assertFalse(run.kill_own(6))
        self.assertEqual(killed, [5])


class Trial(unittest.TestCase):
    def test_the_end_waits_until_the_last_version_can_no_longer_be_given_up(self):
        run = object.__new__(proof.Proof)
        run.version, run.root, run.runtime_subdir, run.daemon_bin = "next", None, None, None
        found = []
        run.record_failure = lambda kind, *_, **__: found.append(kind)
        for since, waited in ((None, []), (100.0, [35.0]), (0.0, [0.0])):
            run.serving_since, slept = since, []
            with (patch.object(proof.time, "sleep", slept.append), patch.object(proof.time, "monotonic", lambda: 130.0),
                  patch.object(proof.torture, "verify_owned_daemon", side_effect=RuntimeError("gone"))):
                run.verify_version()
            self.assertEqual(slept, waited)
        self.assertEqual(found, ["another_version_serves"] * 3)


class DarwinProof(unittest.TestCase):
    def test_darwin_target_installer_prefix_and_allow_runs(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            root = Path(folder)
            (root / ".cagents-fixture-root").touch()
            source, feed = root / "old", root / "feed"
            source.mkdir()
            (feed / "latest/download").mkdir(parents=True)
            (feed / "latest/download/release-metadata-2.json").write_text('{"version": "0.2.20"}')
            (source / "cagents-0.2.19-aarch64-apple-darwin.tar.gz").touch()
            with patch.object(proof.torture.sys, "platform", "darwin"):
                self.assertEqual(proof.platform_target(), "aarch64-apple-darwin")
                self.assertEqual(proof.platform_installer(), "install-macos.sh")
                self.assertEqual(
                    proof.platform_install_prefix(root),
                    root / "home/Library/Application Support/cagents-install",
                )
                self.assertEqual(proof.installed_versions(source, feed), ("0.2.19", "0.2.20"))
                run = object.__new__(proof.Proof)
                run.home = root / "home"
                run.runtime_subdir = root / "rt/cagents"
                run.options = SimpleNamespace(chats=4)
                run.others = SimpleNamespace(chats={})
                run.allow_runs()
                limits = run.home / "Library/Application Support/dev.cagents.cagents/agent-concurrency.toml"
                self.assertTrue(limits.is_file())
                self.assertIn("total = 24", limits.read_text(encoding="utf-8"))
                # When --chats is omitted (the default with --profile smoke/full), fall back to the profile default.
                run.options = SimpleNamespace(chats=None, profile="smoke", providers=["omp"], other_chats=2)
                run.others = SimpleNamespace(chats={})
                run.allow_runs()
                self.assertIn("total = 24", limits.read_text(encoding="utf-8"))
        with patch.object(proof.flushes.sys, "platform", "darwin"):
            reason = proof.flushes.cant_trace()
            self.assertIsNotNone(reason)
            self.assertIn("Linux-only", reason)

    def test_point_feed_atomically_switches_feeds_and_parser_validates_flags(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            root = Path(folder)
            for name, ver in (("f1", "0.2.20"), ("f2", "0.2.21")):
                (root / name / "latest/download").mkdir(parents=True)
                (root / name / f"download/v{ver}").mkdir(parents=True)
                (root / name / "latest/download/release-metadata-2.json").write_text(
                    json.dumps({"version": ver})
                )
            active = root / "active-feed"
            proof.point_feed(active, root / "f1")
            self.assertEqual(proof.feed_version(active), "0.2.20")
            proof.point_feed(active, root / "f2")
            self.assertEqual(proof.feed_version(active), "0.2.21")
        import contextlib, io
        with patch.object(proof.torture, "check_caller_authority"), \
                patch.object(proof.torture.sys, "platform", "darwin"):
            buf = io.StringIO()
            with contextlib.redirect_stderr(buf), self.assertRaises(SystemExit) as cm:
                proof.main(["--install", "/tmp/a", "--feed", "/tmp/b", "--windows"])
            self.assertEqual(cm.exception.code, 2)
            self.assertIn("unsupported on macOS", buf.getvalue())
            buf = io.StringIO()
            with contextlib.redirect_stderr(buf), self.assertRaises(SystemExit) as cm:
                proof.main(["--version", "a=/tmp", "--route", "a,a", "--then-feed", "/tmp/c"])
            self.assertEqual(cm.exception.code, 2)
            self.assertIn("--then-feed", buf.getvalue())


class FreshEyesTrials(unittest.TestCase):
    def test_link_and_state_helpers_read_installation_state(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            prefix = Path(folder)
            self.assertIsNone(proof.install_link(prefix, "current"))
            self.assertEqual(proof.install_state(prefix), {})
            (prefix / "current").symlink_to("versions/0.2.21-1c7fc09e3d79")
            self.assertEqual(proof.install_link(prefix, "current"), "versions/0.2.21-1c7fc09e3d79")
            self.assertEqual(proof.link_version(proof.install_link(prefix, "current")), "0.2.21")
            (prefix / "state.json").write_text(json.dumps({
                "failed": [{"tree": "0.2.21-1c7fc09e3d79", "version": "0.2.21", "reason": "went back"}]
            }))
            self.assertEqual(proof.failed_versions(proof.install_state(prefix)), ["0.2.21"])
            watch = proof.LinkWatch(prefix, "current")
            watch.sample()
            (prefix / "current").unlink()
            (prefix / "current").symlink_to("versions/0.2.20")
            watch.sample()
            self.assertEqual(watch.seen, ["versions/0.2.21-1c7fc09e3d79", "versions/0.2.20"])

    def test_window_button_and_false_error_detection(self):
        seen = {"r1": "chat-1", "r2": "- Update to 0.2.21"}
        self.assertEqual(proof.update_button_ref(seen, "0.2.21"), "r2")
        self.assertEqual(proof.update_button_text(seen, "0.2.21"), "Update to 0.2.21")
        self.assertIsNone(proof.update_button_ref({"r1": "chat-1"}, "0.2.21"))
        short = {"r1": "Updates", "r2": "Updated to 0.2.21", "r3": "Update failed", "r4": " Update "}
        self.assertEqual(proof.update_button_ref(short, "0.2.21"), "r4")
        self.assertEqual(proof.update_button_text(short, "0.2.21"), "Update")
        self.assertEqual(proof.update_button_ref({"r1": "chat-1", "r2": "A © Update"}, "0.2.21"), "r2")
        self.assertIsNone(proof.update_button_ref({"r1": "Couldn't Update", "r2": "The next Update"}, "0.2.21"))
        self.assertIsNone(
            proof.update_button_ref(
                {"r1": "Updates", "r2": "Updated to 0.2.21", "r3": "Update failed"},
                "0.2.21",
            )
        )
        updating = {"r1": "Updating this chat…", "r3": "Updating to 0.2.21"}
        self.assertIsNone(proof.update_button_ref(updating, "0.2.21"))
        self.assertEqual(proof.update_button_text(updating, "0.2.21", include_updating=True), "Updating to 0.2.21")
        short_updating = {"r1": "Updating this chat…", "r4": "Updating…"}
        self.assertIsNone(proof.update_button_ref(short_updating, "0.2.21"))
        self.assertEqual(proof.update_button_ref(short_updating, "0.2.21", include_updating=True), "r4")
        self.assertEqual(proof.update_button_text(short_updating, "0.2.21", include_updating=True), "Updating…")
        self.assertEqual(
            proof.update_button_text({"r1": "Updating..."}, "0.2.21", include_updating=True),
            "Updating...",
        )
        self.assertIsNone(proof.update_button_text({"r1": "Updating this chat…"}, "0.2.21", include_updating=True))
        self.assertIsNone(proof.window_update_error(seen))
        self.assertEqual(
            proof.window_update_error({"r1": "Couldn't update to 0.2.21"}),
            "Couldn't update",
        )
        self.assertEqual(
            proof.window_update_error({"r1": "This version has only just taken over. Try again in a minute"}),
            "Try again in a minute",
        )

    def test_window_double_press_skips_stale_second_click_once_button_vanishes(self):
        run = object.__new__(proof.InstalledProof)
        run.at_desktop = threading.Lock()
        run.extra_presses = []
        run.extra_presses_lock = threading.Lock()
        clicks, focuses = [], []
        seen_frames = iter([
            {"r1": "chat-1"},  # main window already followed to 0.2.21: button is gone
            {"r2": "Updating to 0.2.21"},  # second window still shows Updating, then disappears during click
        ])
        run.seen = lambda: next(seen_frames)
        run.focus_window_id = lambda wid: focuses.append(wid)

        def fake_rehearse(*args):
            clicks.append(args)
            if args == ("drive", "--observer", "ocr", "click", "Updating to 0.2.21"):
                raise RuntimeError("no visible text matching 'Updating to 0.2.21'")

        run.rehearse = fake_rehearse
        leg = {"leg": 1}
        run.start_window_double_press(leg, "0.2.21", "t1", 10, 20)
        for thread in run.extra_presses:
            thread.join(timeout=5.0)
        self.assertEqual(clicks, [
            ("drive", "click", "--stale-ok", "t1"),
            ("drive", "--observer", "ocr", "click", "Updating to 0.2.21"),
        ])
        self.assertEqual(focuses, [20, 10])
        self.assertEqual(leg["window_presses"], [
            {"window": "main_window", "click": 1, "clicked": "t1"},
            {"window": "main_window", "click": 2, "clicked": None},
            {
                "window": "second_window",
                "id": 20,
                "clicked": None,
                "gone": "no visible text matching 'Updating to 0.2.21'",
            },
        ])

    def test_leg_hold_extra_scales_for_owners_size_reprepare(self):
        run = object.__new__(proof.InstalledProof)
        run.options = SimpleNamespace(back_in_trial=True, broken_current=False, chats=60, profile="full")
        run.route = ["0.2.20", "0.2.21", "0.2.20", "0.2.21"]
        run.next_ready_ms = {"0.2.21": 15000}
        run.asks = lambda: ()
        self.assertEqual(run.leg_hold_extra(1), proof.OLD_UPDATE_SECONDS)
        run.asks = lambda: ("hello", "prepare")
        self.assertEqual(run.leg_hold_extra(1), 0)
        self.assertEqual(run.leg_hold_extra(3), 62)
        run.options.chats = 4
        self.assertEqual(run.leg_hold_extra(3), 27)
        run.options.chats = None
        run.options.profile = "full"
        self.assertEqual(run.leg_hold_extra(3), 27)
        run.options.profile = "scale"
        self.assertEqual(run.leg_hold_extra(3), 62)
        run.options = SimpleNamespace(back_in_trial=True, broken_current=False)
        self.assertEqual(run.leg_hold_extra(3), 27)

    def test_back_in_trial_checks_links_and_state_failed(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            prefix = Path(folder)
            (prefix / "current").symlink_to("versions/0.2.20")
            (prefix / "state.json").write_text(json.dumps({
                "failed": [{"tree": "0.2.21-abc", "version": "0.2.21", "reason": "Somebody went back to 0.2.20"}]
            }))
            run = object.__new__(proof.InstalledProof)
            run.prefix = prefix
            run.initial_current = "versions/0.2.20"
            run.initial_previous = None
            run.serving_since = 100.0
            run.current_watch = SimpleNamespace(seen=["versions/0.2.20"], stop=lambda: None)
            failures = []
            run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, area, kill_index))
            leg = {"leg": 2, "from": "0.2.21", "to": "0.2.20"}
            with patch.object(proof.time, "monotonic", lambda: 115.0):
                run.check_trial_before_back(leg)
            run.verify_back_in_trial(leg)
            self.assertEqual(failures, [])
            self.assertEqual(leg["trial_elapsed_ms"], 15000)
            self.assertEqual(leg["state_failed"], ["0.2.21"])

            # Detect when current moved during the trial or previous changed.
            run.current_watch = SimpleNamespace(seen=["versions/0.2.20", "versions/0.2.21-abc"], stop=lambda: None)
            (prefix / "previous").symlink_to("versions/0.2.20")
            (prefix / "state.json").write_text(json.dumps({"failed": []}))
            with patch.object(proof, "comes_true", lambda cond, seconds: cond()):
                run.verify_back_in_trial(leg)
            self.assertEqual(
                [kind for kind, _, _ in failures],
                ["current_moved_during_trial", "previous_changed_during_trial", "failed_not_recorded"],
            )

    def test_broken_current_recovery_checks_links_and_refusal(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            prefix = Path(folder)
            (prefix / "current").symlink_to("versions/0.2.20")
            (prefix / "state.json").write_text(json.dumps({
                "failed": [{"tree": "0.2.21-abc", "version": "0.2.21", "reason": "it could not start on this computer"}]
            }))
            run = object.__new__(proof.InstalledProof)
            run.prefix = prefix
            run.broken_name = "0.2.21-abc"
            run.broken_previous = "versions/0.2.20"
            run.broken_tries_log = Path(folder) / "broken-tries.log"
            run.broken_tries_log.write_text("cagents\ncagentsd\n", encoding="utf-8")
            run.serving_since = 0.0
            run.legs = [{"leg": 2}]
            failures = []
            run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, kill_index))
            with patch.object(proof, "comes_true", lambda cond, seconds: cond()):
                run.wait_for_broken_current_recovery("0.2.21", 3)
            self.assertEqual(failures, [])
            self.assertEqual(run.legs[-1]["recovered_current"], "versions/0.2.20")
            self.assertEqual(run.legs[-1]["state_failed"], ["0.2.21"])
            self.assertEqual(run.legs[-1]["broken_tries"], {"cagents": 1, "cagentsd": 1})

            # Missing replacement, refusal, and exceeding the try cap are reported as switch failures on leg 2.
            (prefix / "current").unlink()
            (prefix / "current").symlink_to("versions/0.2.21-abc")
            (prefix / "previous").symlink_to("versions/0.2.20")
            (prefix / "state.json").write_text(json.dumps({"failed": []}))
            run.broken_tries_log.write_text("cagents\n" + "cagentsd\n" * 4, encoding="utf-8")
            with patch.object(proof, "comes_true", lambda cond, seconds: cond()):
                run.wait_for_broken_current_recovery("0.2.21", 3)
            self.assertEqual(
                failures,
                [
                    ("broken_current_not_replaced", 2),
                    ("previous_not_cleared", 2),
                    ("broken_current_not_refused", 2),
                    ("broken_current_retried_too_many_times", 2),
                ],
            )

            # Zero invocations of the broken shim also reports a switch failure.
            failures.clear()
            (prefix / "current").unlink()
            (prefix / "current").symlink_to("versions/0.2.20")
            (prefix / "previous").unlink()
            (prefix / "state.json").write_text(json.dumps({
                "failed": [{"tree": "0.2.21-abc", "version": "0.2.21", "reason": "it could not start on this computer"}]
            }))
            run.broken_tries_log.write_text("", encoding="utf-8")
            with patch.object(proof, "comes_true", lambda cond, seconds: cond()):
                run.wait_for_broken_current_recovery("0.2.21", 3)
            self.assertEqual(failures, [("broken_current_never_tried", 2)])

    def test_double_press_in_trial_records_presses_and_rejects_failures(self):
        run = object.__new__(proof.InstalledProof)
        run.version = "0.2.21"
        run.serving_since = 100.0
        run.legs = [{"leg": 1}]
        run.extra_presses_lock = threading.Lock()
        run.second_window_opened = False
        failures, commands = [], []
        run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, detail, kill_index))

        def cli(*args, **kwargs):
            commands.append(args)
            return (0, {"ok": True}, "", "") if args == ("update", "0.2.21") else (1, None, "", "Try again in a minute")

        run.cli = cli
        with patch.object(proof.time, "monotonic", lambda: 110.0):
            run.double_press_in_trial(1)
        self.assertEqual(commands, [("update", "0.2.21"), ("update",)])
        self.assertEqual(len(run.legs[-1]["extra_presses"]), 2)
        self.assertEqual(len(failures), 1)
        self.assertEqual(failures[0][0], "double_press_failed")
        self.assertIn("Try again in a minute", failures[0][1])

    def test_link_watch_start_stop_and_stop_before_start(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            prefix = Path(folder)
            (prefix / "current").symlink_to("versions/0.2.20")
            unstarted = proof.LinkWatch(prefix, "current")
            unstarted.stop()
            self.assertEqual(unstarted.seen, ["versions/0.2.20"])

            watch = proof.LinkWatch(prefix, "current")
            watch.start()
            time.sleep(0.06)
            # As the installer does: there is no moment without one.
            (prefix / "next").symlink_to("versions/0.2.21-abc")
            (prefix / "next").replace(prefix / "current")
            time.sleep(0.06)
            watch.stop()
            self.assertEqual(watch.seen, ["versions/0.2.20", "versions/0.2.21-abc"])

    def test_broken_current_fallback_preserves_hard_linked_previous(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as folder:
            root = Path(folder)
            prefix = root / "install"
            (root / "bin").mkdir()
            prev_bin = prefix / "versions/0.2.20/bin"
            cur_bin = prefix / "versions/0.2.21-abc/bin"
            prev_bin.mkdir(parents=True)
            cur_bin.mkdir(parents=True)
            for name in ("cagents", "cagentsd"):
                src = prev_bin / name
                src.write_bytes(b"#!/bin/sh\necho intact\n")
                src.chmod(0o755)
                os.link(src, cur_bin / name)
            (prefix / "current").symlink_to("versions/0.2.21-abc")
            (prefix / "previous").symlink_to("versions/0.2.20")
            starter = prefix / "start"
            starter.write_text("#!/bin/sh\nexit 0\n")
            starter.chmod(0o755)

            run = object.__new__(proof.InstalledProof)
            run.root = root
            run.prefix = prefix
            run.project = root
            run.runtime_subdir = root / "rt"
            run.socket_path = root / "rt/cagentsd.sock"
            run.command = root / "bin/cagents"
            run.starter_cli = root / "bin/cagents-via-start"
            run.broken_name = "0.2.21-abc"
            run.versions = {"0.2.20": prev_bin, "0.2.21": cur_bin}
            run.use_starter = False
            run.stop_keeper = lambda: None
            run.env = lambda: dict(os.environ)
            run.type_across = lambda *_: None
            run.service_ended = lambda *_: None
            failures = []
            run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, detail))
            leg = {"leg": 2, "from": "0.2.21", "to": "0.2.20", "way": "fallback"}
            with patch.object(proof.torture, "kill_pidfd", return_value=1.0), \
                    patch.object(proof, "ask", return_value={"hello": {"serving": True}}), \
                    patch.object(proof.torture, "verify_owned_daemon", return_value=(42, 99)), \
                    patch.object(proof.torture, "close_process_pin"):
                ended, _, pid = run.broken_current_fallback(leg, "0.2.20", 10, 11)
            self.assertEqual((ended, pid, failures), (1.0, 42, []))
            self.assertEqual(run.broken_tries_log, root / "broken-tries.log")
            self.assertIn(b"exit 126\n", (cur_bin / "cagents").read_bytes())
            self.assertIn(b"exit 126\n", (cur_bin / "cagentsd").read_bytes())
            self.assertEqual((prev_bin / "cagents").read_bytes(), b"#!/bin/sh\necho intact\n")
            self.assertEqual((prev_bin / "cagentsd").read_bytes(), b"#!/bin/sh\necho intact\n")
            self.assertTrue(run.use_starter)
            self.assertEqual(run.cli_bin, run.starter_cli)

    def test_computer_proof_double_press_skips_peer_forward_update_on_back_leg(self):
        started = []
        desk = object.__new__(proof.ComputerProof)
        laptop = object.__new__(proof.ComputerProof)
        computers = SimpleNamespace(proofs=[desk, laptop], meet=lambda: None, wait_for_press=lambda leg: 5.0)
        laptop.computers = computers
        laptop.route = ["0.2.20", "0.2.21", "0.2.20"]
        laptop.options = SimpleNamespace(double_press=True, back=True, back_in_trial=False)
        laptop.start_extra_press = lambda leg, label, command, delay: started.append((leg["leg"], label, command))

        laptop.legs = [{"leg": 1}]
        laptop.press("0.2.21")
        laptop.legs = [{"leg": 2}]
        laptop.press("0.2.20")
        self.assertEqual(started, [(1, "peer_while_switching", ("update",))])

    def test_window_focus_uses_niri_window_id_not_column_position(self):
        run = object.__new__(proof.InstalledProof)
        calls, failures = [], []
        run.shown = "chat-1 · Initial check…"
        run.windows = SimpleNamespace(list_windows=lambda: [(10, "cagents"), (22, "chat-1 · Initial check…")])
        run.rehearse = lambda *args: calls.append(args) or ""
        run.seen = lambda: {"r1": "chat-1"}
        run.record_failure = lambda kind, area, detail, kill_index=None: failures.append((kind, detail))
        run.focus_chat_window(1, shown="chat-1 · Initial check…")
        run.check_windows_for_update_errors(1, shown="chat-1 · Initial check…")
        self.assertEqual(failures, [])
        self.assertEqual(calls, [
            ("wm", "action", "focus-window", "--id", "22"),
            ("wm", "action", "focus-window", "--id", "10"),
            ("wm", "action", "focus-window", "--id", "22"),
            ("wm", "action", "focus-window", "--id", "22"),
        ])

    def test_fresh_eyes_flags_validation(self):
        import contextlib, io
        with patch.object(proof.torture, "check_caller_authority"):
            for argv, expected in (
                (["--version", "a=/tmp", "--route", "a,a", "--back-in-trial"], "--back-in-trial"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--back", "--back-in-trial"], "cannot be combined"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--back-in-trial", "--double-press"], "--back-in-trial"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--broken-current", "--windows"], "--broken-current"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--broken-current", "--steps"], "--broken-current"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--broken-current", "--cold"], "--cold"),
                (["--version", "a=/tmp", "--route", "a,a", "--way", "kill", "--cold"], "--cold"),
                (["--version", "a=/tmp", "--route", "a,b,a", "--way", "update", "--cold"], "one way only"),
                (["--install", "/tmp/a", "--feed", "/tmp/b", "--back", "--cold"], "one way only"),
            ):
                buf = io.StringIO()
                with contextlib.redirect_stderr(buf), self.assertRaises(SystemExit) as cm:
                    proof.main(argv)
                self.assertEqual(cm.exception.code, 2, argv)
                self.assertIn(expected, buf.getvalue(), argv)


if __name__ == "__main__":
    unittest.main()
