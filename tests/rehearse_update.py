#!/usr/bin/env python3
"""Pure contracts for the update rehearsal; no compositor or installed daemon."""
from __future__ import annotations

import importlib.util
import io
import copy
import hashlib
import json
import fcntl
from contextlib import closing, contextmanager, nullcontext, redirect_stdout
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import tempfile
import tarfile
import time
import signal
import select
import struct
import termios
import threading
import shutil
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

REPOSITORY = Path(__file__).resolve().parent.parent
SCRIPT = REPOSITORY / "scripts/rehearse-update"
# The harness modules import their siblings, as they do when run from
# scripts/. Without this, an unisolated run finds tests/native_slots.py, the
# slot suite, under that name instead, and an isolated run finds nothing.
sys.path.insert(0, str(REPOSITORY / "scripts"))
import rehearse_update_records as records
AUTHORITY = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")
# Bounds only a hang; a passing wait returns as soon as its event arrives.
HANG_GUARD = 60
# Lifetime of helper processes whose liveness a test asserts: longer than any
# test, but finite, so a killed runner leaks nothing for long.
HELPER_LIFETIME = str(10 * HANG_GUARD)


def require_user_manager(test: unittest.TestCase) -> None:
    """Skip TEST unless the real systemd user manager answers as `stop` asks it.

    `stop` lists running scopes there to prove none it attributed survive, so
    it fails, as it should, on a host whose user has no manager.
    """
    try:
        listed = subprocess.run(
            ["systemctl", "--user", "--plain", "--no-legend", "--no-pager",
             "list-units", "--type=scope", "--state=running"],
            env={"HOME": os.environ.get("HOME", "/"), "XDG_RUNTIME_DIR": f"/run/user/{os.getuid()}",
                 "PATH": "/usr/local/bin:/usr/bin:/bin"},
            capture_output=True, text=True, timeout=HANG_GUARD)
    except (OSError, subprocess.TimeoutExpired) as error:
        test.skipTest(f"stop needs the systemd user manager: {error}")
    if listed.returncode:
        test.skipTest("stop needs the systemd user manager: " + (listed.stderr.strip() or f"exit {listed.returncode}"))


def snapshot() -> dict:
    return {"schema": 1, "errors": [], "windows": {
        "main": {"id": 1, "app_id": "cagents", "title": "Main", "size": [1000, 800], "painted": True}},
        "terminals": {"terminal": {"id": "terminal", "state": "running"}},
        "sessions": {"lineage": {"id": "chat-old", "lineage": "lineage", "state": "Working"}},
        "agents": {"agent": {"agent": {"id": "agent", "name": "named"}, "state": "Running"}},
        "channels": {"channel": {"id": "channel", "title": "Release Details: rollout"}},
        "projects": {},
        "stores": {"windows/main/sessions.sqlite3": {"rows": {
            "cards": [{"card_id": "pane", "workspace_id": "workspace", "ordinal": 0,
                       "kind_tag": "terminal", "title": "Shell", "existence": "open"}],
            "terminal_recipes": [{"card_id": "pane", "terminal_id": "terminal"}]}}},
        "processes": [{"pid": 42, "ppid": 10, "start_ticks": 123,
                       "terminal_id": "terminal", "argv": ["sleep", "86400"]}]}


class Comparison(unittest.TestCase):
    def paused_replacement(self):
        before, after = snapshot(), snapshot()
        source = {"host_session_id": "source", "boot_id": "boot", "host_incarnation": "old"}
        serving = {**source, "host_session_id": "target", "host_incarnation": "new"}
        before["serving"], after["serving"] = source, serving
        chat = {"id": "chat-old", "proof": source, "launch": {"session_id": "provider-issued-thread"}}
        for value in (before, after):
            value["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"].append({
                "card_id": "chat-pane", "workspace_id": "workspace", "ordinal": 1,
                "kind_tag": "chat", "existence": "open", "content": copy.deepcopy(chat)})
        census = {"version": 1, "transaction": "12345678-1234-1234-1234-123456789abc",
                  "source": source, "chats": [chat], "terminals": [], "checkpoint_before": None}
        receipt = {"version": 1, "transaction": census["transaction"],
                   "census_digest": hashlib.sha256(records.dump(census).encode()).hexdigest(),
                   "checkpoint_before": None, "outcome": {"state": "usable", "serving": serving,
                   "chats": 0, "terminals": 1, "paused_chats": ["chat-old"], "paused_terminals": []}}
        after["recovery"] = {"census": census, "digest": receipt["census_digest"],
                             "issued": receipt, "current": copy.deepcopy(receipt)}
        before['fixture_events'] = [
            {'event': 'listening', 'pid': 21, 'socket': '/private/original.sock'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'provider-issued-thread',
             'parent': True, 'pid': 21, 'socket': '/private/original.sock'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'provider-child-thread',
             'parent': False, 'pid': 21, 'socket': '/private/original.sock'},
        ]
        after['fixture_events'] = copy.deepcopy(before['fixture_events'])
        del after["sessions"]["lineage"]
        return before, after

    def paused_codex_replacement(self):
        before, after = self.paused_replacement()
        original = before['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content']
        original['launch']['provider'] = 'Codex'
        after['recovery']['census']['chats'] = [copy.deepcopy(original)]
        after['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content'] = records.paused_history_projection(before, after, original)
        return before, after

    def test_receipt_paused_codex_parent_or_bound_child_cannot_resume(self):
        for thread in ('provider-issued-thread', 'provider-child-thread'):
            with self.subTest(thread=thread):
                before, after = self.paused_codex_replacement()
                self.assertFalse(any(row['regression'] for row in records.compare(before, after)))
                after['fixture_events'] += [
                    {'event': 'listening', 'pid': 31, 'socket': '/private/successor.sock'},
                    {'event': 'request', 'method': 'thread/resume', 'thread_id': thread,
                     'parent': thread == 'provider-issued-thread', 'pid': 31,
                     'socket': '/private/successor.sock', 'errors': []}]
                failures = [row for row in records.compare(before, after) if row['regression']]
                self.assertEqual({row['kind'] for row in failures}, {'paused-history'})
                self.assertEqual(failures[0]['thread_id'], thread)

    def test_paused_codex_binding_is_fail_closed_when_missing_or_ambiguous(self):
        for case in ('thread', 'listener', 'missing-listening', 'late-listening', 'ambiguous-pane', 'ambiguous-parent', 'truncated-events'):
            with self.subTest(case=case):
                before, after = self.paused_codex_replacement()
                rows = before['stores']['windows/main/sessions.sqlite3']['rows']['cards']
                if case == 'thread':
                    rows[1]['content']['launch']['session_id'] = None
                elif case == 'listener':
                    before['fixture_events'] = []
                    after['fixture_events'] = []
                elif case in ('missing-listening', 'late-listening'):
                    listening = before['fixture_events'].pop(0)
                    if case == 'late-listening':
                        before['fixture_events'].append(listening)
                    after['fixture_events'] = copy.deepcopy(before['fixture_events'])
                elif case == 'ambiguous-pane':
                    alias = copy.deepcopy(rows[1])
                    alias['card_id'] = 'other-pane'
                    alias['content']['launch']['session_id'] = 'foreign-thread'
                    rows.append(alias)
                elif case == 'ambiguous-parent':
                    before['fixture_events'].append({'event': 'notification', 'method': 'turn/started',
                        'thread_id': 'other-parent', 'parent': True, 'pid': 21, 'socket': '/private/original.sock'})
                    after['fixture_events'] = copy.deepcopy(before['fixture_events'])
                else:
                    after['fixture_events'] = after['fixture_events'][1:]
                self.assertTrue(any(row['regression'] and row['kind'] == 'paused-history'
                                    for row in records.compare(before, after)))

    def test_paused_codex_does_not_block_a_different_retained_listener_thread(self):
        before, after = self.paused_codex_replacement()
        before['fixture_events'] += [{'event': 'listening', 'pid': 41, 'socket': '/private/retained.sock'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'retained-thread',
             'parent': True, 'pid': 41, 'socket': '/private/retained.sock'}]
        after['fixture_events'] = copy.deepcopy(before['fixture_events']) + [
            {'event': 'request', 'method': 'thread/resume', 'thread_id': 'retained-thread',
             'parent': True, 'pid': 41, 'socket': '/private/retained.sock', 'errors': []}]
        self.assertFalse(any(row['regression'] for row in records.compare(before, after)))

    def test_first_receipt_paused_history_stays_blocked_through_later_retry_events(self):
        before, restored = self.paused_codex_replacement()
        original_receipt = copy.deepcopy(restored['recovery'])
        later = copy.deepcopy(restored['fixture_events']) + [
            {'event': 'listening', 'pid': 51, 'socket': '/private/retry.sock'},
            {'event': 'request', 'method': 'thread/resume', 'thread_id': 'provider-child-thread',
             'parent': False, 'pid': 51, 'socket': '/private/retry.sock', 'errors': []}]
        paused, _ = records.verified_pauses(before, restored)
        changes = records.paused_codex_reattachments(before, restored, paused, observed_events=later)
        self.assertEqual(len(changes), 1)
        self.assertTrue(changes[0]['regression'])
        self.assertEqual(changes[0]['thread_id'], 'provider-child-thread')
        self.assertEqual(restored['recovery'], original_receipt)

    def test_same_record_does_not_lose_items(self):
        self.assertEqual(records.compare(snapshot(), snapshot()), [])

    def test_a_session_listed_in_compact_rows_after_the_update_is_the_same_session(self):
        before, after = snapshot(), snapshot()
        before["sessions"]["lineage"].update(provider="Claude", surface="Chat", state="Idle")
        after["sessions"]["lineage"].update(provider="claude", state="idle")
        self.assertEqual(records.compare(before, after), [])
        after["sessions"]["lineage"]["surface"] = "terminal"
        self.assertEqual([(row["change"], row["regression"]) for row in records.compare(before, after)],
                         [("surface", True)])

    def test_a_blank_fact_a_compact_row_leaves_out_is_unchanged(self):
        # The older listing stated an untitled conversation's title, and a
        # session without a failure, as empty; compact rows leave both out.
        before, after = snapshot(), snapshot()
        before["sessions"]["lineage"].update(title="", failure="", channel=None, directory="/repo")
        after["sessions"]["lineage"].update(directory="/repo")
        self.assertEqual(records.compare(before, after), [])
        # A title that goes blank was still lost.
        before["sessions"]["lineage"]["title"] = "Release notes"
        self.assertEqual([(row["change"], row["before"], row["after"], row["regression"])
                          for row in records.compare(before, after)],
                         [("title", "Release notes", None, True)])

    def test_window_compositor_id_and_focus_are_not_persistent_identity(self):
        before, after = snapshot(), snapshot()
        after["windows"]["main"].update(id=20, focused=True)
        self.assertEqual(records.compare(before, after), [])

    def test_schema_61_clearing_legacy_main_checkout_channel_title_is_not_a_regression(self):
        before, after = snapshot(), snapshot()
        repo = "/repo/.git"
        before["workspace_model_schema"] = 60
        after["workspace_model_schema"] = 65
        before["main_checkout_names"] = {repo: "main"}
        before["channels"] = {
            "legacy-main": {
                "id": "legacy-main", "repository": repo, "checkout": None,
                "internal": False, "ordinal": 2, "title": "main", "title_source": "Manual",
            },
            "later-manual-main": {
                "id": "later-manual-main", "repository": repo, "checkout": None,
                "internal": False, "ordinal": 5, "title": "main", "title_source": "Manual",
            },
            "worktree-main": {
                "id": "worktree-main", "repository": repo, "checkout": "/repo-wt",
                "internal": False, "ordinal": 1, "title": "main", "title_source": "Manual",
            },
            "named": {
                "id": "named", "repository": repo, "checkout": None,
                "internal": False, "ordinal": 3, "title": "Release Details", "title_source": "Manual",
            },
        }
        after["channels"] = {k: dict(v) for k, v in before["channels"].items()}
        after["channels"]["legacy-main"]["title"] = ""

        changes = records.compare(before, after)
        self.assertEqual(len(changes), 1)
        self.assertEqual(changes[0]["kind"], "channels")
        self.assertEqual(changes[0]["id"], "legacy-main")
        self.assertFalse(changes[0]["regression"])
        self.assertEqual(changes[0]["disposition"], records.MAIN_CHANNEL_CLEARED)

        # Clearing a later manual channel of the same name, a linked worktree
        # channel, or any channel when already on schema >= 61 still regresses.
        for candidate in ("later-manual-main", "worktree-main", "named"):
            other = {**after, "channels": {k: dict(v) for k, v in before["channels"].items()}}
            other["channels"][candidate]["title"] = ""
            regressions = [row for row in records.compare(before, other) if row["regression"]]
            self.assertEqual([row["id"] for row in regressions], [candidate], candidate)

        already_migrated = {**before, "workspace_model_schema": 61}
        regressions = [row for row in records.compare(already_migrated, after) if row["regression"]]
        self.assertEqual([row["id"] for row in regressions], ["legacy-main"])

    def test_checkout_channel_name_reads_git_branch_detached_head_and_folder(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            git_repo = root / "alpha" / ".git"
            git_repo.mkdir(parents=True)
            (git_repo / "HEAD").write_text("ref: refs/heads/main\n")
            self.assertEqual(records.checkout_channel_name(str(git_repo), "Git"), "main")
            (git_repo / "HEAD").write_text("0123456789abcdef\n")
            self.assertEqual(records.checkout_channel_name(str(git_repo), "Git"), "alpha")
            self.assertEqual(records.checkout_channel_name(str(root / "notes"), "Folder"), "notes")

    def test_reports_losses_state_changes_and_reused_pid(self):
        before, after = snapshot(), snapshot()
        del after["windows"]["main"]
        del after["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"][0]
        del after["channels"]["channel"]
        after["agents"]["agent"]["state"] = "Failed"
        after["terminals"]["terminal"]["state"] = "exited"
        after["processes"][0]["start_ticks"] = 124
        changes = records.compare(before, after)
        self.assertEqual({row["kind"] for row in changes},
                         {"windows", "panes", "channels", "agents", "terminals", "terminal-child"})
        self.assertTrue(all(row["regression"] for row in changes))

    def test_chat_resume_and_healthy_completion_are_reported(self):
        before, after = snapshot(), snapshot()
        after["sessions"]["lineage"].update(id="chat-new", state="Idle")
        changes = records.compare(before, after)
        self.assertEqual({row["change"] for row in changes}, {"id", "state"})
        self.assertFalse(any(row["regression"] for row in changes))
        after["sessions"]["lineage"]["state"] = "Stopped"
        self.assertTrue(any(row["regression"] for row in records.compare(before, after)))

    def test_exact_receipt_accounted_chat_is_paused_not_lost_or_live(self):
        before, after = self.paused_replacement()
        changes = records.compare(before, after)
        self.assertFalse(any(row["regression"] for row in changes), changes)
        self.assertTrue(any(row["change"] == "verified paused by update" for row in changes))
        after["sessions"]["lineage"] = {**before["sessions"]["lineage"], "state": "Stopped", "failure": "Update paused this chat"}
        changes = records.compare(before, after)
        self.assertFalse(any(row["regression"] for row in changes), changes)

    def test_paused_acceptance_rejects_unbound_foreign_or_stale_receipt(self):
        mutations = {
            "transaction": lambda b, a: a["recovery"]["current"].update(transaction="foreign"),
            "digest": lambda b, a: a["recovery"]["issued"].update(census_digest="foreign"),
            "checkpoint": lambda b, a: a["recovery"]["current"].update(checkpoint_before="foreign"),
            "not-ready": lambda b, a: a["recovery"]["current"]["outcome"].update(state="unverified"),
            "other-serving-owner": lambda b, a: a.update(serving={**a["serving"], "host_incarnation": "foreign"}),
            "other-source-owner": lambda b, a: b.update(serving={**b["serving"], "host_incarnation": "foreign"}),
            "foreign-chat": lambda b, a: a["recovery"]["census"]["chats"][0].update(id="foreign"),
            "foreign-pane-proof": lambda b, a: b["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"][1]["content"].update(proof={"host_session_id": "foreign"}),
            "no-receipt": lambda b, a: a.pop("recovery"),
        }
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                before, after = self.paused_replacement()
                mutate(before, after)
                self.assertTrue(any(row["regression"] for row in records.compare(before, after)))

    @staticmethod
    def strip(snapshot: dict, store: str, ordinals: dict) -> None:
        rows = snapshot["stores"].setdefault(store, {"rows": {"cards": []}})["rows"]
        rows["cards"] = [{"card_id": card, "workspace_id": "workspace", "ordinal": ordinal,
                          "kind_tag": "chat", "title": card, "existence": "open"}
                         for card, ordinal in ordinals.items()]

    def pane_changes(self, before: dict, after: dict) -> list:
        return [(row["id"].rpartition(":")[2], row["change"], row["regression"])
                for row in records.compare(before, after) if row["kind"] == "panes"]

    def test_a_window_closing_a_hole_in_its_pane_ordinals_keeps_their_order(self):
        before, after = snapshot(), snapshot()
        store = "windows/second/sessions.sqlite3"
        self.strip(before, store, {"a": 0, "b": 1, "c": 3, "d": 4})
        self.strip(after, store, {"a": 0, "b": 1, "c": 2, "d": 3})
        self.assertEqual(self.pane_changes(before, after), [])

    def test_a_reordered_pane_strip_is_a_regression(self):
        before, after = snapshot(), snapshot()
        store = "windows/second/sessions.sqlite3"
        self.strip(before, store, {"a": 0, "b": 1, "c": 2})
        self.strip(after, store, {"a": 0, "b": 2, "c": 1})
        self.assertEqual(self.pane_changes(before, after),
                         [("b", "position", True), ("c", "position", True)])

    def test_a_lost_or_added_pane_does_not_shift_the_panes_after_it(self):
        before, after = snapshot(), snapshot()
        store = "windows/second/sessions.sqlite3"
        self.strip(before, store, {"a": 0, "lost": 1, "b": 2, "c": 3})
        self.strip(after, store, {"a": 0, "b": 1, "added": 2, "c": 3})
        self.assertEqual(self.pane_changes(before, after),
                         [("lost", "disappeared", True), ("added", "added", False)])

    def test_each_window_store_orders_its_own_panes(self):
        before, after = snapshot(), snapshot()
        # The main store keeps its shell at ordinal 0; the second store's panes
        # sort after it numerically but are ranked only among themselves.
        self.strip(before, "windows/second/sessions.sqlite3", {"a": 5, "b": 7})
        self.strip(after, "windows/second/sessions.sqlite3", {"a": 0, "b": 1})
        self.assertEqual(self.pane_changes(before, after), [])
        self.strip(after, "windows/second/sessions.sqlite3", {"a": 1, "b": 0})
        self.assertEqual(self.pane_changes(before, after),
                         [("a", "position", True), ("b", "position", True)])

    def test_a_pane_moved_to_another_workspace_does_not_shift_its_new_neighbours(self):
        before, after = snapshot(), snapshot()
        store = "windows/second/sessions.sqlite3"
        self.strip(before, store, {"a": 0, "moved": 1, "b": 0})
        self.strip(after, store, {"a": 0, "moved": 0, "b": 1})
        for snapshot_value, workspaces in ((before, ("one", "one", "two")), (after, ("one", "two", "two"))):
            for card, workspace in zip(snapshot_value["stores"][store]["rows"]["cards"], workspaces):
                card["workspace_id"] = workspace
        self.assertEqual(self.pane_changes(before, after), [("moved", "workspace_id", True)])

    def test_card_ids_containing_a_colon_are_ranked_within_their_store(self):
        before, after = snapshot(), snapshot()
        store = "windows/second/sessions.sqlite3"
        self.strip(before, store, {"p:1": 0, "q:2": 1})
        self.strip(after, store, {"p:1": 1, "q:2": 0})
        self.assertEqual(self.pane_changes(before, after),
                         [("1", "position", True), ("2", "position", True)])

    def test_verified_pause_still_requires_saved_pane_and_original_terminal_child(self):
        before, after = self.paused_replacement()
        after["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"].pop()
        after["processes"] = []
        regressions = [row for row in records.compare(before, after) if row["regression"]]
        self.assertEqual({row["kind"] for row in regressions}, {"panes", "terminal-child"})

    def test_plain_restart_uses_fresh_verifier_on_the_original_census(self):
        before, after = self.paused_replacement()
        fresh = {**after['serving'],'host_session_id':'restarted','host_incarnation':'restarted-owner'}
        after['serving'] = fresh
        after['recovery']['current']['outcome']['serving'] = fresh
        self.assertEqual(records.verified_pauses(before,after),({'chat-old'},set()))
        for name, mutate in {
            'old-serving':lambda a:a.update(serving=before['serving']),
            'foreign-transaction':lambda a:a['recovery']['current'].update(transaction='foreign'),
            'foreign-digest':lambda a:a['recovery']['current'].update(census_digest='foreign'),
            'different-partition':lambda a:a['recovery']['current']['outcome'].update(paused_chats=[]),
            'different-count':lambda a:a['recovery']['current']['outcome'].update(chats=999),
            'unverified':lambda a:a['recovery']['current']['outcome'].update(state='unverified'),
            'wrong-boot':lambda a:a['recovery']['current']['outcome']['serving'].update(boot_id='foreign'),
        }.items():
            with self.subTest(name=name):
                candidate = copy.deepcopy(after)
                mutate(candidate)
                self.assertIsNone(records.verified_recovery(before,candidate))

    def test_a_chat_moving_to_the_new_helper_leaves_the_recovery_verified(self):
        before, after = self.paused_replacement()
        after['recovery']['issued']['outcome']['chats'] = 7
        for chats, verified in ((7, True), (6, True), (8, False), (-1, False), (None, False), (True, False)):
            with self.subTest(chats=chats):
                candidate = copy.deepcopy(after)
                candidate['recovery']['current']['outcome']['chats'] = chats
                self.assertEqual(records.verified_recovery(before, candidate) is not None, verified)

    def test_a_recovery_that_counts_no_chats_stays_verified(self):
        before, after = self.paused_replacement()
        for receipt in ('issued', 'current'):
            after['recovery'][receipt]['outcome'].pop('chats', None)
        self.assertIsNotNone(records.verified_recovery(before, after))
        for receipt in ('issued', 'current'):
            for chats in (0, None):
                with self.subTest(only=receipt, chats=chats):
                    candidate = copy.deepcopy(after)
                    candidate['recovery'][receipt]['outcome']['chats'] = chats
                    self.assertIsNone(records.verified_recovery(before, candidate))

    def test_verified_pause_does_not_accept_foreign_history_in_original_pane(self):
        before, after = self.paused_replacement()
        after["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"][1]["content"]["launch"]["session_id"] = "foreign-thread"
        self.assertTrue(any(row["regression"] for row in records.compare(before, after)))

    def test_paused_history_requires_exact_verified_source_and_read_only_projection(self):
        before, after = self.paused_replacement()
        source = before['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content']
        source.update(native_continuity='ReconnectOnly',terminal=None,
                      owned_codex_listener={'socket':'/tmp/cagents-codex-chat-old/control.sock'})
        source['launch'].update(provider='Codex',recipe={'program':'codex',
                                'arguments':['--remote','unix:///tmp/cagents-codex-chat-old/control.sock']})
        after['recovery']['census']['chats'] = [copy.deepcopy(source)]
        after['recovery']['census']['chats'][0]['launch']['session_id'] = None
        projection = records.paused_history_projection(before,after,source)
        self.assertIsNotNone(projection)
        self.assertEqual(projection['launch']['recipe']['arguments'],['--remote','unix://'])
        target = after['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]
        target['content'] = projection
        self.assertFalse(any(row['regression'] for row in records.compare(before,after)))
        for field, value in [('proof',before['serving']),('terminal',{'id':'writer'}),
                             ('owned_codex_listener',source['owned_codex_listener'])]:
            with self.subTest(field=field):
                target['content'] = {**projection,field:value}
                self.assertTrue(any(row['regression'] for row in records.compare(before,after)))
        target['content'] = copy.deepcopy(projection)
        target['content']['launch']['recipe']['program'] = 'foreign'
        self.assertTrue(any(row['regression'] for row in records.compare(before,after)))
        target['content'] = projection
        after['recovery']['current']['outcome']['state'] = 'unverified'
        self.assertIsNone(records.paused_history_projection(before,after,source))

    def test_paused_agent_state_requires_its_exact_source_chat_and_keeps_agent(self):
        before, after = self.paused_replacement()
        chat = before["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"][1]["content"]
        before["agents"]["agent"]["agent"]["session"] = {"Chat": copy.deepcopy(chat)}
        after["agents"]["agent"]["state"] = "Stopped"
        self.assertFalse(any(row["regression"] for row in records.compare(before, after)))
        before["agents"]["agent"]["agent"]["session"]["Chat"]["id"] = "foreign"
        self.assertTrue(any(row["regression"] for row in records.compare(before, after)))
        before["agents"]["agent"]["agent"]["session"]["Chat"]["id"] = "chat-old"
        del after["agents"]["agent"]
        self.assertTrue(any(row["regression"] for row in records.compare(before, after)))

    def test_history_socket_reset_uses_only_the_first_remote_argument(self):
        before, after = self.paused_replacement()
        source = before['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content']
        arguments = ['--remote','ssh://other','--remote','unix:///tmp/cagents-codex-chat-old/control.sock']
        source['launch'].update(provider='Codex',recipe={'program':'codex','arguments':arguments})
        after['recovery']['census']['chats'] = [copy.deepcopy(source)]
        projection = records.paused_history_projection(before,after,source)
        self.assertEqual(projection['launch']['recipe']['arguments'],arguments)

    def test_a_cli_without_launch_environments_is_compared_without_the_stores(self):
        recipe = {'program':'claude','arguments':[],'working_directory':'/repo'}
        stored = {'id':'chat','launch':{'recipe':{**recipe,'environment':{'TOKEN':'value'}}}}
        printed = {'id':'chat','launch':{'recipe':recipe}}
        self.assertEqual(records.as_printed(stored,printed),printed)
        # An older CLI that printed the environment is compared with all of it.
        self.assertEqual(records.as_printed(stored,stored),stored)
        other = {'id':'chat','launch':{'recipe':{**recipe,'environment':{'TOKEN':'other'}}}}
        self.assertNotEqual(records.as_printed(stored,other),other)
        # Only a recipe's environment goes, not another object's.
        settings = {'environment':{'KEEP':'1'},'program':'x'}
        self.assertEqual(records.without_launch_environments(settings),settings)

    def test_console_program_change_requires_exact_target_same_run_and_pane(self):
        before, after = self.paused_replacement()
        before['root'] = after['root'] = '/var/tmp/cr/test'
        after['target'] = {'version':'new'}
        after['update_status'] = {'phase':'Complete','version':'new','id':after['recovery']['census']['transaction']}
        program = '/var/tmp/cr/test/home/.local/share/cagents-install/versions/new/bin/cagents'
        recipe = {'program':'old/cagents','arguments':['agent','console','agent'],'environment':{},
                  'working_directory':'/private/project'}
        for value in (before,after):
            value['agents']['agent'].update(run='accepted-run',state='Running')
            value['agents']['agent']['agent']['console'] = {'id':'terminal','launch':copy.deepcopy(recipe)}
        after['agents']['agent']['agent']['console']['launch']['program'] = program
        before['terminals']['terminal']['program'] = 'old/cagents'
        after['terminals']['terminal']['program'] = program
        self.assertTrue(records.console_relaunch(before,after,'terminal'))
        changes = records.compare(before,after)
        self.assertFalse(any(row['regression'] for row in changes),changes)
        # An older CLI printed the launch environment the new one leaves out.
        with_environment = copy.deepcopy(before)
        with_environment['agents']['agent']['agent']['console']['launch']['environment'] = {'TOKEN':'value'}
        without_environment = copy.deepcopy(after)
        del without_environment['agents']['agent']['agent']['console']['launch']['environment']
        self.assertTrue(records.console_relaunch(with_environment,without_environment,'terminal'))
        # And a rollback to a CLI that prints it again.
        rollback_before = copy.deepcopy(before)
        del rollback_before['agents']['agent']['agent']['console']['launch']['environment']
        rollback_after = copy.deepcopy(after)
        rollback_after['agents']['agent']['agent']['console']['launch']['environment'] = {'TOKEN':'value'}
        self.assertTrue(records.console_relaunch(rollback_before,rollback_after,'terminal'))
        # In the app an older worker records Failed when it does not know NEW's
        # protocol (#3877); NEW's usable recovery still decides.
        old_worker = copy.deepcopy(after)
        old_worker['update_status'].update(phase='Failed',message='could not configure the daemon connection: '
                                           'The running cagents service uses protocol 203; live updates support only 198.')
        self.assertTrue(records.console_relaunch(before,old_worker,'terminal'))
        mutations = {
            'refused-old-worker':lambda a:a['update_status'].update(
                phase='Failed',message='uses protocol 203; live updates support only 198',refusal={'kind':'busy'}),
            'wrong-target':lambda a:a['target'].update(version='other'),
            'failed-update':lambda a:a['update_status'].update(phase='Failed'),
            'new-run':lambda a:a['agents']['agent'].update(run='new-run'),
            'interrupted':lambda a:a['agents']['agent'].update(state='Interrupted'),
            'new-recipe':lambda a:a['agents']['agent']['agent']['console']['launch'].update(working_directory='/other'),
            'new-pane':lambda a:a['stores']['windows/main/sessions.sqlite3']['rows']['terminal_recipes'][0].update(terminal_id='foreign'),
            'unverified':lambda a:a['recovery']['current']['outcome'].update(state='unverified')}
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                candidate = copy.deepcopy(after)
                mutate(candidate)
                self.assertFalse(records.console_relaunch(before,candidate,'terminal'))
                self.assertTrue(any(row['regression'] for row in records.compare(before,candidate)))

    def test_cancelled_run_requires_consent_and_the_exact_parent_interrupt_receipt(self):
        before, after = self.paused_replacement()
        after['target'] = {'working':'i','started':1.5}
        source = before['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content']
        source['launch']['provider'] = 'Codex'
        after['stores']['windows/main/sessions.sqlite3']['rows']['cards'][1]['content'] = copy.deepcopy(source)
        after['recovery']['census']['chats'] = [copy.deepcopy(source)]
        before['agents']['agent'].update(run='same-run',state='Running')
        before['agents']['agent']['agent']['session'] = {'Chat':source}
        after['agents']['agent'].update(run='same-run',state='Cancelled')
        identity = {'parent':True,'thread_id':'provider-issued-thread','turn_id':'parent-turn','socket':'/private/control.sock','pid':21}
        before['fixture_events'] = [{'event':'listening','pid':21,'socket':'/private/control.sock','time':0.5},
                                   {**identity,'event':'notification','method':'turn/started','time':1}]
        after['fixture_events'] = copy.deepcopy(before['fixture_events']) + [
            {**identity,'event':'request','method':'turn/interrupt','time':2,'errors':[]},
            {**identity,'event':'notification','method':'turn/completed','status':'interrupted','time':3}]
        self.assertTrue(records.confirmed_interruption(before,after,'agent'))
        self.assertFalse(any(row['regression'] for row in records.compare(before,after)))
        # A yes to the review of an update that interrupts by default (#5589).
        by_default = copy.deepcopy(after)
        by_default['target'].update(working='',interrupt_consented=['named'])
        self.assertTrue(records.confirmed_interruption(before,by_default,'agent'))
        # A window card saved before Codex named its thread (#5607): the
        # daemon's record of the chat names it.
        unnamed = copy.deepcopy(before)
        cards = unnamed['stores']['windows/main/sessions.sqlite3']['rows']['cards']
        cards[1]['content'] = copy.deepcopy(cards[1]['content'])
        cards[1]['content']['launch']['session_id'] = None
        self.assertTrue(records.confirmed_interruption(unnamed,after,'agent'))
        unnamed['agents']['agent']['agent']['session']['Chat']['launch']['session_id'] = None
        self.assertFalse(records.confirmed_interruption(unnamed,after,'agent'))
        for name, mutate in {
            'enter':lambda a:a['target'].update(working=''),
            'waited':lambda a:a['target'].update(working='',interrupt_consented=[]),
            'another-agent':lambda a:a['target'].update(working='',interrupt_consented=['other']),
            'new-run':lambda a:a['agents']['agent'].update(run='other'),
            'no-receipt':lambda a:a['fixture_events'].pop(),
            'child-only':lambda a:a['fixture_events'][3].update(parent=False),
            'wrong-turn':lambda a:a['fixture_events'][3].update(turn_id='other'),
            'wrong-thread':lambda a:a['fixture_events'][3].update(thread_id='other'),
            'normal-completion':lambda a:a['fixture_events'][3].update(status='completed'),
            'no-request':lambda a:a['fixture_events'].pop(2),
            'request-error':lambda a:a['fixture_events'][2].update(errors=['refused']),
            'stale-receipt':lambda a:a['target'].update(started=4),
        }.items():
            with self.subTest(name=name):
                candidate = copy.deepcopy(after)
                mutate(candidate)
                self.assertFalse(records.confirmed_interruption(before,candidate,'agent'))
                self.assertTrue(any(row['regression'] for row in records.compare(before,candidate)))

    def test_recovery_capture_keeps_raw_digest_and_requires_fresh_verifier(self):
        before, after = self.paused_replacement()
        evidence = after["recovery"]
        with tempfile.TemporaryDirectory(prefix="rehearse-receipt-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            state = root / "home/.local/share/cagents-install/.update"
            out = root / "records/after"
            state.mkdir(parents=True)
            out.mkdir(parents=True)
            job = evidence["census"]["transaction"]
            (state / "status.json").write_text(records.dump({"id": job, "version": "candidate"}))
            raw = records.dump(evidence["census"]).encode()
            (state / f"{job}.census.json").write_bytes(raw)
            (state / f"{job}.recovery.json").write_text(records.dump(evidence["issued"]))
            (state / f"{job}.census.json").chmod(0o600)
            (state / f"{job}.recovery.json").chmod(0o600)
            printed = io.StringIO()
            with redirect_stdout(printed):
                self.assertTrue(records.prepare_recovery(root, out))
            # cmd_record runs the verifier this names: the target's own CLI.
            self.assertEqual(printed.getvalue(),
                             f"{root}/home/.local/share/cagents-install/versions/candidate/bin/cagents\n")
            self.assertEqual((out / "recovery-census.json").read_bytes(), raw)
            self.assertEqual((out / "recovery-census.json").stat().st_mode & 0o777, 0o600)
            self.assertEqual((out / "recovery-issued.json").stat().st_mode & 0o777, 0o600)
            errors = []
            self.assertIsNone(records.recovery_evidence(out, errors))
            self.assertTrue(errors)
            (out / "recovery-current.json").write_text(records.dump(evidence["current"]))
            (out / "recovery-current.json").chmod(0o600)
            errors = []
            captured = records.recovery_evidence(out, errors)
            self.assertEqual(errors, [])
            self.assertEqual(captured, evidence)
            (state / "status.json").write_text(records.dump({"id": "../../foreign"}))
            with self.assertRaises(ValueError):
                records.prepare_recovery(root, out)
            (state / f"{job}.recovery.json").unlink()
            (state / "status.json").write_text(records.dump({"id": job, "phase": "Failed", "version": "candidate"}))
            self.assertFalse(records.prepare_recovery(root, out))
            (state / "status.json").write_text(records.dump({"id": job, "phase": "Complete", "version": "candidate"}))
            with self.assertRaises(ValueError):
                records.prepare_recovery(root, out)

    def test_recovery_evidence_rejects_public_oversized_and_linked_inputs(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-private-", dir="/var/tmp") as temporary:
            path = Path(temporary) / "receipt.json"
            path.write_text("{}")
            path.chmod(0o644)
            with self.assertRaises(ValueError):
                records.private_evidence(path)
            path.chmod(0o600)
            with path.open("r+b") as stream:
                stream.truncate(records.EVIDENCE_LIMIT + 1)
            with self.assertRaises(ValueError):
                records.private_evidence(path)
            alias = Path(temporary) / "alias.json"
            alias.symlink_to(path)
            with self.assertRaises(OSError):
                records.private_evidence(alias)

    def test_titles_that_follow_content_are_changes_and_blank_titles_are_losses(self):
        before, after = snapshot(), snapshot()
        after["windows"]["main"]["title"] = "~/s/alpha (2) \u2014 cagents"
        after["channels"]["channel"]["title"] = "Offline tool rows"
        after["stores"]["windows/main/sessions.sqlite3"]["rows"]["cards"][0]["title"] = "bash \u00b7 alpha"
        changes = records.compare(before, after)
        self.assertEqual(len(changes), 3)
        self.assertFalse(any(row["regression"] for row in changes))
        after["channels"]["channel"]["title"] = ""
        self.assertTrue(any(row["regression"] and row["kind"] == "channels"
                            for row in records.compare(before, after)))

    def test_evidence_failure_is_not_an_empty_successful_inventory(self):
        before, after = snapshot(), snapshot()
        after["errors"].append("terminals.json: command refused")
        self.assertTrue(records.compare(before, after)[0]["regression"])

    def test_comparing_desktop_and_no_desktop_records_is_an_evidence_regression(self):
        for desktop in (True, False):
            with self.subTest(desktop=desktop):
                before, after = snapshot(), snapshot()
                before["desktop"] = after["desktop"] = desktop
                self.assertEqual(records.compare(before, after), [])
                after["desktop"] = not desktop
                message = ("before was recorded with a desktop and after without one" if desktop else
                           "before was recorded without a desktop and after with one")
                self.assertEqual(records.compare(before, after), [
                    {"kind": "evidence", "id": "desktop", "change": message, "regression": True}])
        with tempfile.TemporaryDirectory(prefix="rehearse-old-snapshot-", dir="/var/tmp") as temporary:
            path = Path(temporary) / "snapshot.json"
            path.write_text(records.dump(snapshot()))
            old = records.load_snapshot(path)
            desktop = {**snapshot(), "desktop": True}
            self.assertEqual(records.compare(old, desktop), [])
            self.assertEqual(records.compare(desktop, old), [])

    def empty_record_directory(self, root):
        out = root / "records/before"
        out.mkdir(parents=True)
        for name in records.COLLECTIONS:
            (out / f"{name}.json").write_text(records.dump({"ok": True, "data": {name: []}}))
        return out

    def test_a_no_desktop_record_expects_no_windows_or_stores(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-no-desktop-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            out = self.empty_record_directory(root)
            captured = records.record(root, out, None, desktop=False)
            self.assertEqual(captured["errors"], [])
            self.assertEqual(captured["windows"], {})
            self.assertEqual(captured["stores"], {})
            self.assertIs(captured["desktop"], False)
            self.assertEqual(records.load_snapshot(out), captured)
            self.assertFalse((out / "windows.json").exists())
            with self.assertRaisesRegex(ValueError, "^a no-desktop record has no window observations$"):
                records.record(root, out, out / "windows.json", desktop=False)

    def test_a_desktop_record_still_reports_missing_windows_and_stores(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-desktop-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            out = self.empty_record_directory(root)
            windows = out / "windows.json"
            windows.write_text("{}\n")
            captured = records.record(root, out, windows, desktop=True)
            self.assertIn("no mapped windows observed", captured["errors"])
            self.assertIn("no sessions.sqlite3 stores found; pane inventory unavailable", captured["errors"])
            self.assertIs(captured["desktop"], True)

    def test_a_no_desktop_record_still_reads_an_existing_store(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-no-desktop-store-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            out = self.empty_record_directory(root)
            database = root / "home/.local/share/cagents/sessions.sqlite3"
            database.parent.mkdir(parents=True)
            with closing(sqlite3.connect(database)) as db, db:
                db.execute("CREATE TABLE cards(card_id TEXT, title TEXT, existence_json TEXT, kind_tag TEXT)")
                db.execute("INSERT INTO cards VALUES ('a', 'Codex agent', '\"open\"', 'chat')")
                db.commit()
            captured = records.record(root, out, None, desktop=False)
            self.assertEqual(captured["errors"], [])
            self.assertEqual(captured["stores"]["sessions.sqlite3"]["rows"]["cards"], [
                {"card_id": "a", "title": "Codex agent", "existence": "open", "kind_tag": "chat"}])
            self.assertIn("sessions.sqlite3:a", records.panes(captured))

    def test_a_no_desktop_record_still_reports_store_errors(self):
        for corrupt in (False, True):
            with self.subTest(corrupt=corrupt), tempfile.TemporaryDirectory(prefix="rehearse-bad-store-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                out = self.empty_record_directory(root)
                database = root / "home/.local/share/cagents/sessions.sqlite3"
                database.parent.mkdir(parents=True)
                if corrupt:
                    database.write_text("not a sqlite database\n")
                    message = "sessions.sqlite3: file is not a database"
                else:
                    with closing(sqlite3.connect(database)) as db, db:
                        db.execute("CREATE TABLE other(id TEXT)")
                    message = "sessions.sqlite3: no cards table; pane inventory unavailable"
                captured = records.record(root, out, None, desktop=False)
                self.assertEqual(captured["errors"], [message])

    def test_record_cli_refuses_windows_with_no_desktop(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-record-arguments-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            command = [sys.executable, "-I", "-B", str(REPOSITORY / "scripts/rehearse_update_records.py"),
                       "record", str(root), str(root / "records/before"),
                       "--windows", str(root / "windows.json"), "--no-desktop"]
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertIn("not allowed with argument --windows", result.stderr)
            self.assertFalse((root / "records/before").exists())

    def test_record_reads_old_cli_envelopes_and_main_window_database(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-old-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            out = root / "records/before"
            out.mkdir(parents=True)
            inventories = {
                "agents": [{"agent": {"id": "a", "name": "codex-alpha", "spec": {"provider": "Codex"}},
                            "state": "Running", "run": "r"}],
                "terminals": [{"id": "t", "state": "running", "title": "shell"}],
                "sessions": [{"id": "s", "lineage": "lineage", "surface": "Chat", "state": "Idle"}],
                "channels": [{"id": "c", "title": "Release Details: rollout", "repository": "/alpha/.git"}],
                "projects": [{"repository": "/alpha/.git", "name": "alpha"},
                             {"repository": "/beta/.git", "name": "beta"}],
            }
            for name, rows in inventories.items():
                (out / f"{name}.json").write_text(records.dump({"ok": True, "data": {name: rows}}))
            database = root / "home/.local/share/cagents/sessions.sqlite3"
            database.parent.mkdir(parents=True)
            with closing(sqlite3.connect(database)) as db, db:
                db.execute("CREATE TABLE cards(card_id TEXT, title TEXT, existence_json TEXT, kind_tag TEXT)")
                db.execute("INSERT INTO cards VALUES ('a', 'Codex agent', '\"open\"', 'chat')")
                db.commit()
            windows = out / "windows.json"
            windows.write_text(records.dump({"main": {"window": {"id": 1, "app_id": "cagents", "title": "cagents"},
                                                    "painted": True}}))
            captured = records.record(root, out, windows)
            self.assertEqual(captured["errors"], [])
            self.assertEqual(set(captured["projects"]), {"/alpha/.git", "/beta/.git"})
            self.assertEqual(captured["agents"]["a"]["agent"]["name"], "codex-alpha")
            self.assertIn("sessions.sqlite3:a", records.panes(captured))

    def test_record_completes_compact_agent_rows_from_agent_status(self):
        record = {"id": "00000000-0000-4000-8000-00000000000a", "name": "codex-alpha",
                  "spec": {"provider": "Codex", "surface": "Chat"}, "placement": {"Channel": "c"}, "closed": False}
        listed = {"Running": [{"agent": record, "state": "Running", "run": "r"}],
                  "running": [{"id": record["id"], "name": "codex-alpha", "state": "running", "run": "r"}]}
        captured = {}
        for shape, rows in listed.items():
            with self.subTest(shape=shape), tempfile.TemporaryDirectory(prefix="rehearse-compact-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                out = root / "records/before"
                out.mkdir(parents=True)
                for name in records.COLLECTIONS:
                    value = rows if name == "agents" else []
                    (out / f"{name}.json").write_text(records.dump({"ok": True, "data": {name: value}}))
                compact = subprocess.run([sys.executable, "-I", "-B", str(REPOSITORY / "scripts/rehearse_update_records.py"), "compact-agents", str(out)],
                                         capture_output=True, text=True, check=True).stdout.split()
                self.assertEqual(compact, [] if shape == "Running" else [record["id"]])
                for agent in compact:
                    (out / "agents").mkdir(exist_ok=True)
                    (out / "agents" / f"{agent}.json").write_text(records.dump(
                        {"ok": True, "command": "agent.status",
                         "data": {"agent": record, "run": {"id": "r", "state": "Running"}, "timed_out": False}}))
                captured[shape] = records.record(root, out, None)
                self.assertFalse([error for error in captured[shape]["errors"] if "agent" in error])
        # Both CLIs record the same agent, so an update across them loses nothing.
        self.assertEqual(captured["Running"]["agents"], captured["running"]["agents"])
        self.assertFalse([change for change in records.compare(captured["Running"], captured["running"])
                          if change["kind"] == "agents"])
        with tempfile.TemporaryDirectory(prefix="rehearse-compact-", dir="/var/tmp") as temporary:
            out = Path(temporary)
            (out / "agents.json").write_text(records.dump({"ok": True, "data": {"agents": listed["running"]}}))
            (out / "agents").mkdir()
            (out / "agents" / f"{record['id']}.json").write_text("")
            (out / "agents" / f"{record['id']}.stderr").write_text('{"ok":false,"error":"no such agent"}\n')
            errors = []
            self.assertEqual(records.agent_rows(out, listed["running"], errors), listed["running"])
            self.assertEqual(len(errors), 1)
            self.assertIn(f"agents/{record['id']}.json", errors[0])
            self.assertIn("no such agent", errors[0])

    def test_child_pid_file_tracks_identity_without_terminal_environment(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-process-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            peer = subprocess.Popen(["sleep", "86400"], env={**os.environ, "HOME": str(root / "home")})
            try:
                (root / "child.pid").write_text(str(peer.pid))
                errors = []
                captured = records.processes(root, errors)
                self.assertEqual(errors, [])
                child = next(row for row in captured if row["pid"] == peer.pid)
                self.assertEqual(child["role"], "long-lived-child")
                before, after = snapshot(), snapshot()
                before["processes"] = [child]
                after["processes"] = []
                changes = records.compare(before, after)
                self.assertEqual(changes[0]["kind"], "terminal-child")
                self.assertTrue(changes[0]["regression"])
            finally:
                peer.terminate()
                peer.wait()

    def test_process_executable_is_kernel_image_even_when_argv_claims_other_daemon(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-exe-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            sleep_image = str(Path(shutil.which("sleep")).resolve())
            peer = subprocess.Popen(["bash", "-c", 'exec -a /fake/old-version/bin/cagentsd sleep ' + HELPER_LIFETIME],
                                    env={**os.environ, "HOME": str(root / "home")})
            try:
                deadline = time.monotonic() + HANG_GUARD
                while os.readlink(f"/proc/{peer.pid}/exe") != sleep_image:
                    self.assertIsNone(peer.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.01)
                row = next(row for row in records.processes(root) if row["pid"] == peer.pid)
                self.assertEqual(row["argv"][0], "/fake/old-version/bin/cagentsd")
                self.assertEqual(row["executable"], os.readlink(f"/proc/{peer.pid}/exe"))
                self.assertEqual(row["executable"], sleep_image)
                self.assertGreater(row["start_ticks"], 0)
            finally:
                peer.terminate()
                peer.wait(timeout=HANG_GUARD)

    def test_cli_accepts_record_directories_and_returns_failure(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-record-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            for name in ("before", "after"):
                (root / name).mkdir()
                (root / name / "snapshot.json").write_text(records.dump(snapshot()))
            command = [str(REPOSITORY / "scripts/rehearse_update_records.py"), "compare",
                       str(root / "before"), str(root / "after")]
            self.assertEqual(subprocess.run(command, capture_output=True).returncode, 0)
            value = snapshot()
            value["terminals"] = {}
            (root / "after/snapshot.json").write_text(records.dump(value))
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1)
            self.assertIn("terminals terminal: disappeared", result.stdout)

    def test_database_capture_reads_wal_and_does_not_mutate_database(self):
        with tempfile.TemporaryDirectory(prefix="rehearse-store-", dir="/var/tmp") as temporary:
            home = Path(temporary)
            path = home / ".local/share/cagents/windows/main/sessions.sqlite3"
            path.parent.mkdir(parents=True)
            with closing(sqlite3.connect(path)) as db, db:
                db.execute("PRAGMA journal_mode=WAL")
                db.execute("CREATE TABLE cards(card_id TEXT, title TEXT, existence_json TEXT)")
                db.execute("INSERT INTO cards VALUES ('one', 'Details: pane', '\"open\"')")
                db.commit()
                original = path.read_bytes()
                errors = []
                captured = records.stores(home, errors)
                self.assertEqual(errors, [])
                self.assertEqual(captured["windows/main/sessions.sqlite3"]["rows"]["cards"][0]["title"],
                                 "Details: pane")
                self.assertEqual(path.read_bytes(), original)


class ReopenedWindows(unittest.TestCase):
    def test_success_requires_the_new_ui_image_in_both_named_windows(self):
        spec = importlib.util.spec_from_file_location("rehearsal_run", REPOSITORY / "scripts/rehearse_update_run.py")
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        rehearsal = scenario.Rehearsal('/var/tmp/rehearsal-test', str(SCRIPT))
        windows = {'main': {'pid': 1}, 'second': {'pid': 2}}
        expected = '/var/tmp/rehearsal-test/home/.local/share/cagents-install/versions/new/bin/cagents-ui'
        with patch.object(rehearsal, 'mapped', return_value=windows), \
                patch.object(scenario.os, 'readlink', side_effect=[expected, expected]):
            self.assertEqual(rehearsal.wait_windows(['main','second'], timeout=HANG_GUARD, version='new'), windows)
        with patch.object(rehearsal, 'mapped', return_value=windows), \
                patch.object(scenario.os, 'readlink', side_effect=[expected, expected.replace('/new/', '/old/')]), \
                patch.object(scenario.time, 'monotonic', side_effect=[0, .1, 2]), \
                patch.object(scenario.time, 'sleep'):
            with self.assertRaisesRegex(RuntimeError, 'windows did not map on new'):
                rehearsal.wait_windows(['main','second'], timeout=1, version='new')

    def test_each_window_opens_once_the_previous_one_maps(self):
        spec = importlib.util.spec_from_file_location("rehearsal_run", REPOSITORY / "scripts/rehearse_update_run.py")
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        rehearsal = scenario.Rehearsal('/var/tmp/rehearsal-test', str(SCRIPT))
        events = []
        with patch.object(rehearsal, 'call', side_effect=lambda *a, **k: events.append(a)), \
                patch.object(rehearsal, 'wait_windows', side_effect=lambda slots, **k: events.append(('wait', slots))):
            rehearsal.open_windows(['main','second'])
        self.assertEqual(events, [('launch', 'main'), ('wait', ['main']),
                                  ('launch', 'second'), ('wait', ['main','second'])])


class BundledCeditor(unittest.TestCase):
    def test_public_launcher_must_open_the_matched_editor_and_leave_its_daemon_serving(self):
        spec = importlib.util.spec_from_file_location('bundled_ceditor_rehearsal',
                                                     REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        with tempfile.TemporaryDirectory(prefix='ru-ceditor-') as temporary:
            root = Path(temporary).resolve()
            (root/'.rehearse-update').write_text(f'{root}\n')
            prefix = root/'home/.local/share/cagents-install'
            bin_dir = prefix/'versions/new/bin'
            bin_dir.mkdir(parents=True)
            (prefix/'.cagents-install-root').write_text('cagents install root\n')
            (prefix/'current').symlink_to('versions/new')
            public = root/'home/.local/bin'
            public.mkdir()
            (public/'cagents').symlink_to(prefix/'current/bin/cagents')
            (bin_dir/'cagents').touch()
            (root/'records/after').mkdir(parents=True)
            window = {'id': 3, 'pid': 30}
            observation = {'window': window, 'painted': True, 'frame': '/private/editor.png'}

            for failure in ('', 'stale editor version', 'stale editor process', 'unpainted window',
                            'replaced daemon', 'wrong daemon image', 'wrong daemon version'):
                with self.subTest(failure=failure or 'matched release'):
                    rehearsal = scenario.Rehearsal(root, str(SCRIPT))
                    status = {'data': {'running': True,
                                       'daemon_version': 'old' if failure == 'wrong daemon version' else 'new'}}
                    cli = 'cagents new\n'
                    editor = 'ceditor old\n' if failure == 'stale editor version' else 'ceditor new\n'
                    old_bin = prefix/'versions/old/bin'
                    images = [
                        (old_bin if failure == 'stale editor process' else bin_dir)/'ceditor',
                        (old_bin if failure == 'wrong daemon image' else bin_dir)/'cagentsd',
                    ]
                    owners = [(40, 2), (41, 3) if failure == 'replaced daemon' else (40, 2)]
                    observed = {**observation, 'painted': failure != 'unpainted window'}
                    with patch.object(rehearsal, 'call', side_effect=[(0, cli), (0, editor), (0, ''), (0, '')]) as call, \
                            patch.object(rehearsal, 'mapped', return_value={'ceditor': window}), \
                            patch.object(rehearsal, 'observe_window', return_value=observed), \
                            patch.object(rehearsal, 'cli', return_value=(0, status)), \
                            patch.object(scenario, 'daemon_owner', side_effect=owners), \
                            patch.object(Path, 'readlink', side_effect=images):
                        if failure:
                            with self.assertRaises(RuntimeError):
                                rehearsal.verify_bundled_ceditor('new')
                        else:
                            rehearsal.verify_bundled_ceditor('new')
                            self.assertEqual([entry.args for entry in call.call_args_list], [
                                ('env', public/'cagents', '--version'), ('env', public/'ceditor', '--version'),
                                ('ceditor', 'start-installed'), ('shot', 'after-ceditor',
                                                                '--frame', observation['frame']),
                            ])
            evidence = json.loads((root/'records/after/bundled-ceditor.json').read_text())
            self.assertEqual(evidence['ceditor_executable'], str(bin_dir/'ceditor'))
            self.assertEqual(evidence['daemon_executable'], str(bin_dir/'cagentsd'))
            self.assertEqual(evidence['window'], observation)


class SeedEvidence(unittest.TestCase):
    def test_ended_provider_requires_exact_exit_and_preserved_agent(self):
        import rehearse_update_run as scenario

        before = {'agent':'a','id':'chat','run':'run','state':'idle','run_state':'succeeded'}
        exited = {**before,'state':'exited'}
        owner = {'agent':{'id':'a','name':'codex-ended','session':{'Chat':{'id':'chat'}}},
                 'run':{'id':'run','state':'Succeeded'}}
        for label, rows, code, status, live, passed in (
            ('absent', [], 0, owner, False, True),
            ('exited', [exited], 0, owner, False, True),
            ('failed inventory', [], 1, owner, False, False),
            ('malformed inventory', None, 0, owner, False, False),
            ('session without identity', [{}], 0, owner, False, False),
            ('duplicate session identities', [exited,exited], 0, owner, False, False),
            ('still idle', [before], 0, owner, False, False),
            ('provider still live', [], 0, owner, True, False),
            ('replaced chat', [{**exited,'id':'other'}], 0, owner, False, False),
            ('replaced run', [], 0, {**owner,'run':{'id':'other','state':'Succeeded'}}, False, False),
        ):
            with self.subTest(label=label), tempfile.TemporaryDirectory(prefix='ru-ended-',dir='/var/tmp') as directory:
                root = Path(directory)
                registry = root/'rt/cagents/native-holders'
                registry.mkdir(parents=True)
                (registry/'chat.json').write_text(json.dumps({
                    'terminal':'chat','holder':{'pid':200,'start':20},'root':{'pid':300,'start':30},
                }))
                rehearsal = scenario.Rehearsal(root,SCRIPT)
                killed = False
                def kill(*_args):
                    nonlocal killed
                    killed = True
                def identity(pid):
                    return (pid,pid//10) if not killed or live else None
                def cli(*args, **_kwargs):
                    if args==('--no-start','sessions','--all'):
                        return (code if killed else 0), {'data':{'sessions':rows if killed else [before]}}
                    self.assertEqual(args,('--no-start','agent','status','a'))
                    return 0, {'data':status}
                ticks = iter(range(200))
                with patch.object(rehearsal,'cli',side_effect=cli), \
                        patch.object(Path,'read_bytes',return_value=f'HOME={root}/home\0'.encode()), \
                        patch.object(scenario,'process_identity',side_effect=identity), \
                        patch.object(scenario.os,'getpgid',return_value=300), \
                        patch.object(scenario.os,'killpg') as kill_group, \
                        patch.object(scenario.os,'kill',side_effect=kill) as kill_holder, \
                        patch.object(scenario.time,'monotonic',side_effect=lambda:next(ticks)), \
                        patch.object(scenario.time,'sleep'):
                    evidence = rehearsal.end_provider('codex-ended','a')
                kill_group.assert_called_once_with(300,signal.SIGKILL)
                kill_holder.assert_called_once_with(200,signal.SIGKILL)
                self.assertEqual(evidence['exit']==0,passed)
                self.assertEqual(not rehearsal.errors,passed)
                if passed:
                    self.assertEqual(evidence['after'],rows[0] if rows else None)
                    self.assertEqual(evidence['killed_identities'],[(200,20),(300,30)])

    def test_seed_accepts_the_prompt_derived_title_and_preserves_the_exact_chat(self):
        import argparse
        import rehearse_update_run as scenario

        parser = argparse.ArgumentParser()
        scenario.seed_options(parser)
        args = parser.parse_args(['--untitled','1','--no-console','--no-child','--ended-provider'])
        with tempfile.TemporaryDirectory(prefix='ru-seed-',dir='/var/tmp') as directory:
            root = Path(directory)
            rehearsal = scenario.Rehearsal(root,SCRIPT)
            agents = {'chat-alpha':'claude','codex-alpha':'codex','codex-ended':'ended',
                      'Untitled conversation 1':'untitled'}
            initial = {'id':'untitled-chat','agent':'untitled','channel':'channel',
                       'title':'Untitled conversation 1','state':'working','run_state':'running'}
            renamed = {**initial,'title':'Provider title'}
            sessions = [renamed, *({'id':f'{name}-chat','agent':name} for name in ('claude','codex','ended'))]
            listed = [{'id':agent,'name':name,'state':'succeeded'} for name,agent in agents.items()]
            untitled_observations = []
            def cli(*argv, **_kwargs):
                if argv[:2]==('agent','spawn'):
                    name = argv[argv.index('--name')+1] if '--name' in argv else argv[-1]
                    return 0, {'data':{'agent':{'id':agents[name]}}}
                if argv[:2]==('channel','spawn'):
                    return 0, {'data':{'channel':{'id':'channel'}}}
                if argv==('--no-start','sessions','--all'):
                    untitled_observations.append(initial)
                    return 0, {'data':{'sessions':[initial]}}
                if argv==('sessions','--all'):
                    return 0, {'data':{'sessions':sessions}}
                return 0, {'data':{argv[0]+'s':[]}}
            def agent_record(agent_id, **_kwargs):
                return {'agent':{'id':agent_id,'session':{'Chat':{'id':f'{agent_id}-chat'}}}}
            def end_provider(name, agent_id):
                self.assertEqual((name,agent_id),('codex-ended','ended'))
                self.assertEqual(untitled_observations,[initial])
                return {'state':'ended-provider','exit':0}
            with patch.object(rehearsal,'require_fixture_state'), \
                    patch.object(rehearsal,'cli',side_effect=cli), \
                    patch.object(rehearsal,'listed_agents',return_value=listed), \
                    patch.object(rehearsal,'agent_record',side_effect=agent_record), \
                    patch.object(rehearsal,'end_provider',side_effect=end_provider), \
                    patch.object(scenario.time,'sleep'), redirect_stdout(io.StringIO()):
                self.assertFalse(rehearsal.seed(args))
            seeds = json.loads((root/'seeds.json').read_text())
            evidence = next(row for row in seeds['items'] if row['state']=='untitled-chat-1')
            self.assertEqual(evidence['seeded_chat'],initial)
            self.assertEqual(evidence['verified_chats'],[renamed])


class ScaleSeed(unittest.TestCase):
    def module(self):
        spec = importlib.util.spec_from_file_location('rehearsal_scale', REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        return scenario

    def test_scale_options_reach_the_seed_command(self):
        import argparse
        scenario = self.module()
        parser = argparse.ArgumentParser()
        scenario.seed_options(parser)
        args = parser.parse_args(['--scale-chats', '120', '--scale-entries', '300', '--scale-bytes', '2048'])
        self.assertEqual(parser.parse_args(scenario.seed_flags(args)), args)
        self.assertNotIn('--scale-chats', scenario.seed_flags(parser.parse_args([])))

    def test_scale_chats_open_long_and_idle_then_their_switches_are_removed(self):
        # An older CLI lists whole records; a newer one compact rows.
        for shape, row in (('records', lambda name, state: {'agent': {'name': name, 'origin': 'User'},
                                                             'state': state}),
                           ('compact', lambda name, state: {'name': name, 'state': state.lower()})):
            with self.subTest(shape=shape):
                self.scale_seed(row)

    def scale_seed(self, row):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-scale-', dir="/var/tmp") as temporary:
            root = Path(temporary)
            (root / ".cagents-fixture-root").touch()
            claude = root/'home/.claude'
            claude.mkdir(parents=True)
            original = json.dumps({'pause': 6}, sort_keys=True)+'\n'
            (root/'codex-fixture.json').write_text(original)
            rehearsal = scenario.Rehearsal(str(root), str(SCRIPT))
            spawned, channels = [], []
            states = {}
            def seed(name, argv, project=None):
                self.assertEqual((claude/'fixture-long-history').read_text(), '300 2048\n')
                self.assertEqual((claude/'fixture-first-turn-seconds').read_text(), '1\n')
                self.assertEqual(json.loads((root/'codex-fixture.json').read_text()),
                                 {'pause': 6, 'history': [300, 2048]})
                if argv[:2] == ['channel','spawn']:
                    channels.append(argv[argv.index('--title')+1])
                    return {'response': {'data': {'channel': {'id': f'channel-{len(channels)}'}}}}
                self.assertLess(sum(state == 'Running' for state in states.values()), 8)
                spawned.append((argv[argv.index('--provider')+1], project, argv[argv.index('--channel')+1]))
                states[argv[argv.index('--name')+1]] = 'Running'
            def cli(*arguments, **options):
                listing = {'data': {'agents': [row(name, state) for name, state in states.items()]}}
                # Each listing lets one scale run finish; the seed's own chats never do.
                finished = next((name for name, state in states.items()
                                 if state == 'Running' and name.startswith('scale-')), None)
                if finished:
                    states[finished] = 'Succeeded'
                return 0, listing
            # Seven held slots leave room for one scale chat at a time.
            states.update({f'held-{n}': 'Running' for n in range(7)})
            args = type('Args', (), {'scale_chats': 4, 'scale_entries': 300, 'scale_bytes': 2048})
            with patch.object(rehearsal, 'cli', side_effect=cli), patch.object(scenario.time, 'sleep'):
                rehearsal.seed_scale(args, seed)
            self.assertEqual(channels, ['Scale alpha', 'Scale beta'])
            self.assertEqual(spawned, [('codex','alpha','channel-1'),('claude','beta','channel-2'),
                                       ('claude','alpha','channel-1'),('codex','beta','channel-2')])
            self.assertEqual(rehearsal.errors, [])
            self.assertEqual({states[f'scale-{n}'] for n in range(1, 5)}, {'Succeeded'})
            self.assertFalse((claude/'fixture-long-history').exists())
            self.assertFalse((claude/'fixture-first-turn-seconds').exists())
            self.assertEqual((root/'codex-fixture.json').read_text(), original)
            self.assertEqual(json.loads((root/'scale-seed.json').read_text())['codex'], 2)


class QueuedWork(unittest.TestCase):
    """Work queued behind a running turn, measured from the fake's own records."""
    NEW = "0.2.6+local.bbbbbbbbb"
    OLD = "0.2.6+local.aaaaaaaaa"

    def setUp(self):
        import rehearse_update_queued as queued
        self.queued = queued

    def daemon(self, version):
        return [{"pid": 7, "executable": "/usr/bin/bash"},
                {"pid": 5, "executable": f"/r/home/.local/share/cagents-install/versions/{version}/bin/cagentsd"}]

    def work(self, *kinds):
        return {"agent": "chat-alpha", "agent_id": "agent", "items": [
            {"kind": kind, "token": f"T{index}", "run": f"run-{index}"} for index, kind in enumerate(kinds)]}

    def turn(self, at, token, version, *, pid=40, turn=2, event="started"):
        return {"event": event, "time": at, "pid": pid, "turn": turn, "session": "s",
                "ancestors": self.daemon(version), "prompts": [f"Queued prompt: {token}"] if token else []}

    PHASES = [{"time": 0, "phase": "AwaitingConfirmation"}, {"time": 10, "phase": "WaitingForIdle"},
              {"time": 20, "phase": "ClosingWindows"}, {"time": 40, "phase": "Complete"}]

    def test_only_a_report_of_loss_counts_as_lost(self):
        lost = self.queued.LOST
        for line in ("2 prompts were lost", "Not sent: Earlier message: x", "UNVERIFIED_BEHIND chat"):
            self.assertTrue(lost.search(line), line)
        for line in ("It was kept running; nothing was lost. Run `cagents daemon status`, then retry.",
                     "Nothing is lost", "no work was lost", "closed 3 conversations"):
            self.assertFalse(self.queued.reports_loss(line), line)
        self.assertTrue(self.queued.reports_loss("nothing was lost, but 2 prompts were lost"))

    def assess(self, work, turns, phases=PHASES, **options):
        counts = {item["token"]: sum(item["token"] in p for row in turns if row["event"] == "started"
                                     for p in row["prompts"]) for item in work["items"]}
        outcomes = {item["run"]: "succeeded" for item in work["items"]}
        return self.queued.assess(work, turns, counts, phases, new_version=self.NEW,
                                  outcomes=outcomes, **options)

    def test_the_message_goes_after_the_first_prompt(self):
        self.assertEqual(self.queued.queue_order(3), [("prompt", 1), ("message", 1), ("prompt", 2), ("prompt", 3)])
        self.assertEqual(self.queued.queue_order(0), [("message", 1)])

    def test_run_ids_come_from_an_agent_send_or_a_message_handed_as_a_run(self):
        self.assertEqual(self.queued.run_id({"data": {"run": {"id": "r1"}, "start": {"Queued": {"behind": "r0"}}}}), "r1")
        self.assertEqual(self.queued.run_id({"data": {"agent": {"Run": {"agent": "a", "run": "r2", "start": {}}}}}), "r2")
        self.assertIsNone(self.queued.run_id({"data": {"agent": {"Waiting": {"agent": "a", "behind": None}}}}))

    def test_work_delivered_once_in_order_on_new_passes(self):
        work = self.work("prompt", "message", "prompt")
        turns = [self.turn(30 + n, f"T{n}", self.NEW, turn=n + 2) for n in range(3)]
        result, errors = self.assess(work, turns)
        self.assertEqual(errors, [])
        self.assertTrue(result["in_order"])
        self.assertEqual((result["on_new"], result["before_confirmation"], result["drain_seconds"]), (3, 0, 10))

    def test_prompts_one_turn_takes_together_keep_their_order(self):
        # Tokens sorted as text would put T10 before T9.
        work = {"agent": "chat-alpha", "agent_id": "agent", "items": [
            {"kind": "prompt", "token": token, "run": f"run-{token}"} for token in ("T9", "T10")]}
        turn = self.turn(30, None, self.NEW)
        turn["prompts"] = ["Queued prompt: T9", "Queued prompt: T10"]
        result, errors = self.assess(work, [turn])
        self.assertEqual(errors, [])
        self.assertTrue(result["in_order"])
        turn["prompts"].reverse()
        result, errors = self.assess(work, [turn])
        self.assertFalse(result["in_order"])

    def test_a_duplicate_a_missing_item_or_a_reordering_fails(self):
        work = self.work("prompt", "message", "prompt")
        turns = [self.turn(30, "T1", self.NEW), self.turn(31, "T0", self.NEW), self.turn(32, "T0", self.NEW)]
        _, errors = self.assess(work, turns)
        text = "\n".join(errors)
        self.assertIn("T0 (prompt) started 2 times", text)
        self.assertIn("T2 (prompt) never reached the provider", text)
        self.assertIn("appears in 2 transcript prompts", text)
        work = self.work("prompt", "message")
        _, errors = self.assess(work, [self.turn(30, "T1", self.NEW), self.turn(31, "T0", self.NEW)])
        self.assertTrue(any("out of order" in error for error in errors), errors)

    def test_work_started_on_old_after_confirmation_or_a_failed_run_fails(self):
        work = self.work("prompt")
        _, errors = self.assess(work, [self.turn(12, "T0", self.OLD)])
        self.assertTrue(any(f"on {self.OLD}, not on NEW" in error for error in errors), errors)
        # Before confirmation, OLD may take queued work as usual.
        _, errors = self.assess(work, [self.turn(5, "T0", self.OLD)])
        self.assertEqual(errors, [])
        turns = [self.turn(30, "T0", self.NEW)]
        counts = {"T0": 1}
        _, errors = self.queued.assess(work, turns, counts, self.PHASES, new_version=self.NEW,
                                       outcomes={"run-0": "cancelled"})
        self.assertIn("ended cancelled, not succeeded", errors[0])

    def owners(self, old_until):
        old = f"/r/home/.local/share/cagents-install/versions/{self.OLD}/bin/cagentsd"
        new = f"/r/home/.local/share/cagents-install/versions/{self.NEW}/bin/cagentsd"
        return [{"pid": 5, "start_ticks": 1, "executable": old, "first_seen": 0, "last_seen": old_until},
                {"pid": None, "start_ticks": None, "executable": None, "first_seen": old_until + .02,
                 "last_seen": old_until + .03},
                {"pid": 8, "start_ticks": 2, "executable": new, "first_seen": old_until + .05, "last_seen": 60}]

    def test_a_carried_provider_counts_as_new_only_once_the_old_daemon_is_gone(self):
        # A retained Claude actor keeps OLD's holder above the provider.
        work = self.work("prompt", "message")
        turns = [self.turn(30, "T0", self.OLD), self.turn(31, "T1", self.OLD)]
        result, errors = self.assess(work, turns, owners=self.owners(25))
        self.assertEqual(errors, [])
        self.assertEqual([(row["served_by"], row["carried"]) for row in result["items"]],
                         [("NEW", True), ("NEW", True)])
        self.assertEqual(result["on_new"], 2)
        # Started after confirmation while OLD still held the lock: not held.
        result, errors = self.assess(work, turns, owners=self.owners(30.5))
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("T0 started after the update was confirmed while the old daemon still held", errors[0])
        # A record that never saw OLD, or NEW after it, cannot place anything.
        _, errors = self.assess(work, turns, owners=self.owners(25)[1:])
        self.assertIn("old daemon was never seen holding the daemon lock", "\n".join(errors))
        _, errors = self.assess(work, turns, owners=self.owners(25)[:2])
        self.assertIn("was never seen holding the daemon lock after OLD", "\n".join(errors))
        # Between OLD's last sighting and NEW's first, nobody is known to serve.
        result, errors = self.assess(work, [self.turn(25.04, "T0", self.OLD), self.turn(31, "T1", self.OLD)],
                                     owners=self.owners(25))
        self.assertEqual(result["items"][0]["served_by"], "handover")
        self.assertIn("while no daemon was seen holding the daemon lock", "\n".join(errors))

    def test_a_confirmation_in_advance_still_counts(self):
        # --yes: the job goes straight to WaitingForIdle.
        phases = [{"time": 0, "phase": "Verifying"}, *self.PHASES[1:]]
        self.assertEqual(self.queued.phase_times(phases), (10, 20))

    def test_the_turn_queued_behind_must_end_by_itself(self):
        work = {**self.work("prompt"), "original_run": "first"}
        turns = [self.turn(2, None, self.OLD, turn=1), self.turn(12, None, self.OLD, turn=1, event="interrupted"),
                 self.turn(30, "T0", self.NEW)]
        _, errors = self.assess(work, turns, original_outcome="Cancelled")
        text = "\n".join(errors)
        self.assertIn("logged 1 interrupted turn", text)
        self.assertIn("first, ended Cancelled, not succeeded", text)
        _, errors = self.assess(work, turns[2:], original_outcome="Succeeded")
        self.assertEqual(errors, [])

    def codex(self, turn, started, completed=None, *, parent=True):
        events = [{"event": "notification", "method": "turn/started", "time": started, "turn_id": turn,
                   "parent": parent}]
        if completed is not None:
            events.append({"event": "notification", "method": "turn/completed", "time": completed,
                           "turn_id": turn, "parent": parent})
        return events

    def test_the_drain_lasts_only_as_long_as_the_codex_turn_it_waits_for(self):
        work = self.work("prompt")
        slow = [*self.PHASES[:2], {"time": 60, "phase": "ClosingWindows"}]
        turns = [self.turn(70, "T0", self.NEW)]
        # A Claude turn, however long, is carried, not waited for.
        _, errors = self.assess(work, turns, slow, turn_seconds=60, wait_for_idle=True)
        self.assertTrue(any("drained for 50s" in error for error in errors), errors)
        # A turn that ended before confirmation, or a child's, is not waited for either.
        events = [*self.codex("early", 1, 5), *self.codex("child", 5, 58, parent=False)]
        _, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True, codex_events=events)
        self.assertTrue(any("drained for 50s" in error for error in errors), errors)
        events += self.codex("parent", 5, 50)
        result, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True, codex_events=events)
        self.assertEqual(errors, [])
        self.assertEqual(result["drain_limit_seconds"], 55)
        self.assertEqual(result["codex_running_at_confirmation"], [{"turn": "parent", "remaining_seconds": 40}])
        _, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True,
                                codex_events=self.codex("parent", 5, 20))
        self.assertTrue(any("drained for 50s" in error for error in errors), errors)
        _, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True,
                                codex_events=self.codex("parent", 5))
        self.assertIn("never completed", "\n".join(errors))
        # Only a prompt sent during the drain on NEW leaves the case invalid.
        work = self.work("prompt", "held")
        turns = [self.turn(5, "T0", self.OLD), self.turn(70, "T1", self.NEW)]
        _, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True, codex_events=events)
        self.assertTrue(any("case-invalid" in error for error in errors), errors)

    def test_a_lock_holder_of_unknown_executable_is_not_old(self):
        owners = [*self.owners(25)[:2],
                  {"pid": 8, "start_ticks": 2, "executable": None, "first_seen": 25.05, "last_seen": 60}]
        self.assertEqual(self.queued.handover(owners, self.NEW)[0], 25)

    def test_a_confirmation_counts_only_after_the_job_began(self):
        self.assertEqual(self.queued.phase_times([{"time": 0, "phase": "Complete"}, *self.PHASES]), (10, 20))

    def test_the_review_names_the_interruptions_a_yes_consents_to(self):
        from rehearse_update_run import interruptions_consented
        review = (
            "  Keep running (8)        4 terminals, 4 agents; work continues\n"
            "    console-alpha · Seeded console · alpha: keeps working\n"
            "  Interrupted and resumed (1)   stop their current turn, then restart on the same conversation\n"
            "    codex-alpha · Offline Codex rehearsal · Codex rehearsal · alpha: its current turn stops\n"
            "Update now? [Y/n] \n")
        self.assertEqual(list(interruptions_consented(review + "[rehearsal prompt='Update now? [Y/n]' answer='yes']\n")),
                         ["codex-alpha"])
        self.assertEqual(list(interruptions_consented(review + "[rehearsal prompt='Update now? [Y/n]' answer='n']\n")), [])
        self.assertEqual(list(interruptions_consented(review)), [])
        self.assertEqual(list(interruptions_consented(review, approved=True)), ["codex-alpha"])
        # Enter confirms as yes does; the stop list's [y/N] is not this question.
        self.assertEqual(list(interruptions_consented(review + "[rehearsal prompt='Update now? [Y/n]' answer='']\n")),
                         ["codex-alpha"])
        self.assertEqual(list(interruptions_consented(review + "[rehearsal prompt='Stop them? [y/N]' answer='y']\n")), [])
        # The PTY's line endings are not part of the label.
        self.assertEqual(list(interruptions_consented(
            review.replace("\n", "\r\n") + "[rehearsal prompt='Update now? [Y/n]' answer='y']\r\n")), ["codex-alpha"])
        # A review that changes while open is shown again as only its changes.
        changed = ("Update review changed:\n"
                   "  codex-alpha · Offline Codex rehearsal · alpha: finishing its turn; the update waits\n"
                   "  codex-beta · Second Codex · alpha: its current turn will be interrupted\n"
                   "Update now? [Y/n] \n[rehearsal prompt='Update now? [Y/n]' answer='yes']\n")
        self.assertEqual(list(interruptions_consented(review + changed)), ["codex-beta"])
        # The first yes was refused for the change, so only the second stands.
        refused = review + "[rehearsal prompt='Update now? [Y/n]' answer='yes']\n" + changed
        self.assertEqual(list(interruptions_consented(refused)), ["codex-beta"])
        # A later review starts afresh; what an earlier yes consented to stays consented.
        again = ("Update cagents 0.2.7 -> 0.2.8\n"
                 "  Keep running (1)        1 agent; work continues\n"
                 "    codex-alpha · Offline Codex rehearsal · alpha: keeps working\n"
                 "Update now? [Y/n] \n[rehearsal prompt='Update now? [Y/n]' answer='yes']\n")
        self.assertEqual(list(interruptions_consented(
            review + "[rehearsal prompt='Update now? [Y/n]' answer='yes']\n" + again)), ["codex-alpha"])
        self.assertEqual(list(interruptions_consented("Update cagents 0.2.7 -> 0.2.8\n" + review + "x\n" + again)), [])

    def test_a_held_send_starts_no_daemon_and_a_fenced_one_leaves_the_case_invalid(self):
        class Rehearsal:
            def __init__(self, root, code, response):
                self.root, self.errors, self.calls, self.reply = root, [], [], (code, response)

            def cli(self, *args, check=True, timeout=90):
                self.calls.append(args)
                return self.reply

        accepted = {"data": {"run": {"id": "r1"}, "start": {"Queued": {"behind": "r0"}}}}
        fenced = {"ok": False, "error": {"message": "An update is in progress. Try sending the prompt again when it finishes."}}
        with tempfile.TemporaryDirectory(prefix="ru-held-", dir="/var/tmp") as temporary:
            work = {"agent": "chat-alpha", "nonce": "n", "items": []}
            rehearsal = Rehearsal(Path(temporary), 0, accepted)
            item = self.queued.send_item(rehearsal, work, "prompt", 1, held=True)
            self.assertEqual(rehearsal.calls[0][:3], ("--no-start", "agent", "send"))
            self.assertEqual((item["kind"], item["run"], rehearsal.errors), ("held", "r1", []))
            self.queued.send_item(rehearsal, work, "prompt", 2)
            self.assertEqual(rehearsal.calls[1][:2], ("agent", "send"))
            rehearsal = Rehearsal(Path(temporary), 1, fenced)
            self.queued.send_item(rehearsal, work, "prompt", 3, held=True)
            self.assertIn("case-invalid", "\n".join(rehearsal.errors))
            rehearsal = Rehearsal(Path(temporary), 1, fenced)
            self.queued.send_item(rehearsal, work, "prompt", 4)
            self.assertIn("exited 1", "\n".join(rehearsal.errors))
            rehearsal = Rehearsal(Path(temporary), 0, {"data": {}})
            self.queued.send_item(rehearsal, work, "message", 1)
            self.assertIn("accepted without a run", "\n".join(rehearsal.errors))

    def test_the_queue_leaves_room_for_the_message_and_the_held_prompt(self):
        import rehearse_update_run as scenario
        base = ['script', '/var/tmp/unused', str(SCRIPT), 'run', '--old-dir', 'old', '--old-version', 'old', '--old-installer', 'old/install.sh',
                '--new-dir', 'new', '--new-version', 'new', '--new-installer', 'new/install.sh', '--turn-seconds', '30']
        for flags, message in ((['--queue-behind', '64'], 'at most 63'),
                               (['--queue-behind', '63', '--send-while-draining'], 'at most 62'),
                               (['--queue-behind', '3', '--fail-new-daemon'], 'cannot be combined'),
                               (['--queue-behind', '3', '--expect-refusal', 'interrupt'], 'cannot be combined')):
            with self.subTest(flags=flags), patch.object(sys, 'argv', base + flags), \
                    patch('sys.stderr', new=io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as error:
                    scenario.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn(message, stderr.getvalue())

    def test_wait_for_idle_must_leave_work_for_new_and_drain_within_one_turn(self):
        work = self.work("prompt", "prompt", "held")
        running = [self.turn(2, None, self.OLD, pid=9, turn=1),
                   self.turn(18, None, self.OLD, pid=9, turn=1, event="succeeded")]
        turns = running + [self.turn(30, "T0", self.NEW), self.turn(31, "T1", self.NEW), self.turn(32, "T2", self.NEW)]
        result, errors = self.assess(work, turns, turn_seconds=20, wait_for_idle=True)
        self.assertEqual(errors, [])
        self.assertEqual(result["running_at_confirmation"],
                         [{"session": "s", "turn": 1, "pid": 9, "ended": "succeeded", "remaining_seconds": 8}])
        # A drain past one turn and the update's own work fails.
        slow = [*self.PHASES[:2], {"time": 50, "phase": "ClosingWindows"}]
        _, errors = self.assess(work, turns, slow, turn_seconds=20, wait_for_idle=True)
        self.assertTrue(any("drained for 40s" in error for error in errors), errors)
        # Everything but the prompt sent during the drain ran before it.
        early = running + [self.turn(3, "T0", self.OLD), self.turn(5, "T1", self.OLD), self.turn(30, "T2", self.NEW)]
        _, errors = self.assess(work, early, turn_seconds=20, wait_for_idle=True)
        self.assertTrue(any("case-invalid" in error for error in errors), errors)

    def test_transcripts_must_stay_unchanged_prefixes(self):
        with tempfile.TemporaryDirectory(prefix="ru-transcripts-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            base = root / "home/.claude/projects/p"
            base.mkdir(parents=True)
            (base / "kept.jsonl").write_text("a\n")
            (base / "rewritten.jsonl").write_text("b\n")
            (base / "removed.jsonl").write_text("c\n")
            before = self.queued.snapshot_transcripts(root, root / "before.json")
            (base / "kept.jsonl").write_text("a\nmore\n")
            (base / "rewritten.jsonl").write_text("B\n")
            (base / "removed.jsonl").unlink()
            rows, errors = self.queued.verify_transcripts(root, before, root / "after.json")
            self.assertTrue(rows["p/kept.jsonl"]["prefix_intact"])
            self.assertEqual(sorted(errors), ["transcript p/removed.jsonl disappeared after the update",
                                              "transcript p/rewritten.jsonl changed what it held before the update"])

    def test_comparison_accepts_an_agent_going_on_to_its_queued_runs_only(self):
        before, after = snapshot(), snapshot()
        before["agents"]["agent"]["run"] = "original"
        after["agents"]["agent"]["run"] = "run-1"
        after["queued_work"] = {"agent_id": "agent", "items": [{"run": "run-1"}]}
        changes = [c for c in records.compare(before, after) if c["kind"] == "agents" and c["change"] == "run"]
        self.assertEqual([(c["regression"], c.get("disposition")) for c in changes],
                         [(False, "queued work the agent took")])
        after["agents"]["agent"]["run"] = "elsewhere"
        changes = [c for c in records.compare(before, after) if c["kind"] == "agents" and c["change"] == "run"]
        self.assertTrue(changes[0]["regression"])

    def test_queue_options_reach_the_seed_command(self):
        import argparse
        spec = importlib.util.spec_from_file_location('rehearsal_queue', REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        parser = argparse.ArgumentParser()
        scenario.seed_options(parser)
        args = parser.parse_args(['--queue-behind', '3', '--turn-seconds', '20'])
        self.assertEqual(parser.parse_args(scenario.seed_flags(args)), args)

    def test_the_desktop_outlasts_the_queued_turns(self):
        spec = importlib.util.spec_from_file_location('rehearsal_desktop', REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        seconds = lambda **run: scenario.desktop_seconds(
            SimpleNamespace(**{'go_back': None, 'queue_behind': 0, 'turn_seconds': 0, **run}))
        self.assertEqual(seconds(), 900)
        self.assertEqual(seconds(turn_seconds=240), 900)
        self.assertEqual(seconds(queue_behind=1, turn_seconds=150), 1350)
        self.assertEqual(seconds(go_back='converted'), 1500)
        # A desktop may hold a native slot for no longer.
        self.assertEqual(seconds(queue_behind=2, turn_seconds=240), 1800)


class PermissionReviewer(unittest.TestCase):
    """--permission-reviewer: OLD's own reviewer, carried over by NEW's built-in."""
    SESSION = 'reviewed-chat'
    REVIEWER = 'reviewer-agent'

    def setUp(self):
        import rehearse_update_reviewer as reviewer
        self.reviewer = reviewer
        directory = tempfile.TemporaryDirectory(prefix='ru-reviewer-', dir='/var/tmp')
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.data = self.root/'home/.local/share/cagents'
        self.data.mkdir(parents=True)

    def legacy_store(self, *, agents=(REVIEWER,), opt_outs=(SESSION,)):
        with closing(sqlite3.connect(self.data/'permission-review.sqlite3')) as db, db:
            db.execute('CREATE TABLE config(key INTEGER PRIMARY KEY, record TEXT NOT NULL)')
            db.execute('CREATE TABLE opt_outs(session TEXT PRIMARY KEY)')
            config = {'enabled': True, 'ttl_ms': 45*60_000, 'retiring': list(agents[1:]),
                      'reviewer': {'agent': agents[0], 'last_decision_ms': 1} if agents else None}
            db.execute('INSERT INTO config VALUES (0, ?)', (json.dumps(config),))
            db.executemany('INSERT INTO opt_outs VALUES (?)', [(session,) for session in opt_outs])

    def model_store(self, opt_outs=(), agents=()):
        """NEW's store, or OLD's without the opt-out table; AGENTS are (id, closed)."""
        (self.data/'workspace-model.sqlite3').unlink(missing_ok=True)
        with closing(sqlite3.connect(self.data/'workspace-model.sqlite3')) as db, db:
            db.execute('CREATE TABLE agents(id TEXT PRIMARY KEY, closed INTEGER NOT NULL)')
            db.executemany('INSERT INTO agents VALUES (?, ?)', agents)
            db.execute('CREATE TABLE automation_prompt_opt_outs(session TEXT PRIMARY KEY)')
            db.executemany('INSERT INTO automation_prompt_opt_outs VALUES (?)', [(session,) for session in opt_outs])

    def test_the_seed_turns_the_reviewer_on_and_has_it_decide_before_the_update(self):
        self.legacy_store()
        self.model_store(agents=[(self.REVIEWER, 0), ('retired', 1)])
        decision = {'id': 'decision', 'session': self.SESSION, 'outcome': 'Approved'}
        spawned = []
        def spawn(name, argv, project=None):
            spawned.append(argv)
            response = {'data': {'channel': {'id': 'channel'}}} if argv[:2] == ['channel', 'spawn'] else \
                {'data': {'agent': {'id': 'reviewed'}}} if argv[:2] == ['agent', 'spawn'] else {'data': {}}
            return {'state': name, 'exit': 0, 'response': response}
        def cli(*argv, **_kwargs):
            if argv == ('agent', 'status', 'reviewed'):
                return 0, {'data': {'agent': {'session': {'Chat': {'id': self.SESSION}}},
                                    'run': {'state': 'Succeeded'}}}
            if argv == ('sessions', '--all'):
                return 0, {'data': {'sessions': [
                    {'id': 'reviewer-chat', 'agent': self.REVIEWER, 'channel': 'reviewer-channel', 'state': 'idle'},
                    {'id': 'closed-chat', 'agent': 'retired', 'state': 'exited'}]}}
            if argv[:2] == ('permission-reviewer', 'history'):
                return 0, {'data': [decision]}
            self.assertEqual(argv, ('permission-reviewer', 'status'))
            return 0, {'data': {'enabled': True, 'ttl_ms': 45*60_000, 'disabled_sessions': [self.SESSION],
                                'recent': [decision]}}
        rehearsal = SimpleNamespace(root=self.root, cli=cli)
        with patch.object(self.reviewer.time, 'sleep'):
            evidence = self.reviewer.seed(rehearsal, spawn, '/alpha')
        self.assertEqual(evidence['errors'], [])
        self.assertEqual(spawned[:2], [['permission-reviewer', 'configure', '--provider', 'codex',
                                        '--reuse-minutes', '45'], ['permission-reviewer', 'enable']])
        self.assertIn(['permission-reviewer', 'session', self.SESSION, 'off'], spawned)
        self.assertIn(self.reviewer.PROMPT, spawned[3])
        self.assertNotIn('retried', evidence)
        self.assertEqual(evidence['opt_outs'], [self.SESSION])
        self.assertEqual(evidence['reviewers'], [{'agent': self.REVIEWER, 'open': True,
                                                  'session': 'reviewer-chat', 'channel': 'reviewer-channel'}])
        # No reviewer agent left open for the update to meet is a failed seed.
        (self.data/'permission-review.sqlite3').unlink()
        self.legacy_store(agents=('retired',))
        with patch.object(self.reviewer.time, 'sleep'):
            evidence = self.reviewer.seed(rehearsal, spawn, '/alpha')
        self.assertIn('no open reviewer agent', ' '.join(evidence['errors']))

    def test_a_request_left_for_the_person_is_retried_once_in_a_new_chat(self):
        self.legacy_store()
        self.model_store(agents=[(self.REVIEWER, 0)])
        names = []
        def spawn(name, argv, project=None):
            if '--name' in argv:
                names.append(argv[argv.index('--name')+1])
            response = {'data': {'channel': {'id': 'channel'}, 'agent': {'id': names[-1] if names else ''}}}
            return {'state': name, 'exit': 0, 'response': response}
        def cli(*argv, **_kwargs):
            agent = names[-1]
            if argv[:2] == ('agent', 'status'):
                return 0, {'data': {'agent': {'session': {'Chat': {'id': f'{argv[2]}-chat'}}},
                                    'run': {'state': 'Succeeded' if agent.endswith('again') else 'Waiting'}}}
            if argv[:2] == ('permission-reviewer', 'history'):
                return 0, {'data': [{'id': 'decision', 'session': argv[3], 'outcome': 'Approved'}]
                           if agent.endswith('again') else []}
            if argv == ('sessions', '--all'):
                return 0, {'data': {'sessions': [{'id': 'reviewer-chat', 'agent': self.REVIEWER, 'state': 'idle'}]}}
            return 0, {'data': {'left': [{'session': 'codex-reviewed-chat', 'request_id': 'r'}],
                                'enabled': True, 'ttl_ms': 45*60_000, 'disabled_sessions': ['codex-reviewed-again-chat'],
                                'recent': [{'id': 'decision'}]}}
        with patch.object(self.reviewer.time, 'sleep'):
            evidence = self.reviewer.seed(SimpleNamespace(root=self.root, cli=cli), spawn, '/alpha')
        self.assertEqual(names, ['codex-reviewed', 'codex-reviewed-again'])
        self.assertEqual(evidence['errors'], [])
        self.assertTrue(evidence['attempts'][0]['left'])
        self.assertIn('retried with codex-reviewed-again', evidence['retried'])

    def test_a_reviewer_that_never_decides_fails_the_seed(self):
        def spawn(name, argv, project=None):
            response = {'data': {'channel': {'id': 'channel'}, 'agent': {'id': 'reviewed'}}}
            return {'state': name, 'exit': 0, 'response': response}
        def cli(*argv, **_kwargs):
            if argv[:2] == ('agent', 'status'):
                return 0, {'data': {'agent': {'session': {'Chat': {'id': self.SESSION}}},
                                    'run': {'state': 'Waiting'}}}
            return 0, {'data': []}
        ticks = iter(range(0, 1000, 10))
        with patch.object(self.reviewer.time, 'sleep'), \
                patch.object(self.reviewer.time, 'monotonic', side_effect=lambda: next(ticks)):
            evidence = self.reviewer.seed(SimpleNamespace(root=self.root, cli=cli), spawn, '/alpha')
        self.assertIn('did not approve', ' '.join(evidence['errors']))

    def saved(self):
        (self.root/self.reviewer.EVIDENCE).write_text(json.dumps({
            'decision': {'id': 'decision'}, 'opt_outs': [self.SESSION],
            'reviewers': [{'agent': self.REVIEWER, 'session': 'reviewer-chat', 'channel': 'reviewer-channel'}]}))

    def verify(self, *, enabled=True, reuse=45, closed=True, decisions=('decision',), opt_outs=(SESSION,)):
        self.saved()
        self.model_store(opt_outs, [] if closed is None else [(self.REVIEWER, int(closed))])
        automation = {'enabled': enabled, 'definition': {'reuse_minutes': reuse,
                                                         'builtin': {'key': 'permission-reviewer', 'version': 2}}}
        def cli(*argv, **_kwargs):
            if argv[1:3] == ('automation', 'show'):
                self.assertEqual(argv[3], self.reviewer.AUTOMATION)
                return 0, {'data': {'automation': automation}}
            if argv[1:3] == ('automation', 'decisions'):
                return 0, {'data': {'decisions': [{'id': value} for value in decisions]}}
            self.fail(f'unexpected command {argv}')
        ticks = iter(range(0, 1000, 10))
        with patch.object(self.reviewer.time, 'sleep'), \
                patch.object(self.reviewer.time, 'monotonic', side_effect=lambda: next(ticks)):
            return self.reviewer.verify(SimpleNamespace(root=self.root, cli=cli))[1]

    def test_new_must_carry_the_reviewer_over_and_close_its_agents(self):
        self.assertEqual(self.verify(), [])
        for label, change, message in (
                ('off', {'enabled': False}, 'is off on NEW'),
                ('reuse time', {'reuse': 30}, 'for 30 min'),
                ('still open', {'closed': False}, 'still open on NEW'),
                ('missing', {'closed': None}, 'does not say whether'),
                ('decision', {'decisions': ()}, 'decision decision is not among'),
                ('opt-out', {'opt_outs': ()}, 'opt-outs did not carry over')):
            with self.subTest(label=label):
                errors = self.verify(**change)
                self.assertEqual(len(errors), 1, errors)
                self.assertIn(message, errors[0])

    def test_the_comparison_accepts_closing_only_the_reviewers_own_work(self):
        before, after = snapshot(), snapshot()
        before['permission_reviewer'] = {'reviewers': [
            {'agent': 'reviewer', 'session': 'reviewer-chat', 'channel': 'reviewer-channel'}]}
        before['agents']['reviewer'] = {'agent': {'id': 'reviewer', 'closed': False}, 'state': 'Succeeded'}
        after['agents']['reviewer'] = {'agent': {'id': 'reviewer', 'closed': True}, 'state': 'Succeeded'}
        before['sessions']['reviewer-chat'] = {'id': 'reviewer-chat', 'state': 'Idle'}
        before['channels']['reviewer-channel'] = {'id': 'reviewer-channel', 'title': 'Permission reviewer'}
        changes = records.compare(before, after)
        self.assertEqual({(change['kind'], change['id']) for change in changes},
                         {('agents', 'reviewer'), ('sessions', 'reviewer-chat'), ('channels', 'reviewer-channel')})
        self.assertFalse(any(change['regression'] for change in changes))
        self.assertTrue(all(change['disposition'] == records.RETIRED for change in changes))
        # Anything else closing is still lost.
        del after['agents']['agent']
        self.assertTrue(any(change['regression'] for change in records.compare(before, after)
                            if change['id'] == 'agent'))


class AgentRecords(unittest.TestCase):
    def test_a_record_read_by_id_must_still_be_open(self):
        spec = importlib.util.spec_from_file_location('rehearsal_agents', REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        rehearsal = scenario.Rehearsal('/unused-root', str(SCRIPT))
        for closed in (False, True):
            status = {'ok': True, 'data': {'agent': {'id': 'a', 'closed': closed},
                                           'run': {'id': 'r', 'state': 'Running'}}}
            with self.subTest(closed=closed), patch.object(rehearsal, 'cli', return_value=(0, status)) as cli:
                if closed:
                    with self.assertRaisesRegex(ValueError, 'closed'):
                        rehearsal.agent_record('a')
                else:
                    self.assertEqual(rehearsal.agent_record('a'),
                                     {'agent': {'id': 'a', 'closed': False}, 'run': 'r', 'state': 'Running'})
                self.assertEqual(cli.call_args.args, ('--no-start', 'agent', 'status', 'a'))


class ChatViews(unittest.TestCase):
    def module(self):
        spec = importlib.util.spec_from_file_location('rehearsal_chat_views', REPOSITORY/'scripts/rehearse_update_run.py')
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        return scenario

    def test_channel_navigation_uses_sidebar_reference_not_header_or_tooltip(self):
        scenario = self.module()
        observation = {'runs':[
            {'ref':'header','text':'Codex rehearsal','x':269,'y':71},
            {'ref':'row','text':'© Codex rehearsal','x':12,'y':134},
            {'ref':'tooltip','text':'Codex rehearsal - 1 chat','x':40,'y':168}]}
        self.assertEqual(scenario.sidebar_channel_ref(observation,'Codex rehearsal'),'row')
        # OCR may read the provider icon as a letter (#3003): the rest names the row.
        for icon in ('S','é','B®','@','ES)'):
            with self.subTest(icon=icon):
                observation['runs'][1]['text'] = f'{icon} Codex rehearsal'
                self.assertEqual(scenario.sidebar_channel_ref(observation,'Codex rehearsal'),'row')
        # A longer word is part of another label, not an icon.
        observation['runs'][1]['text'] = 'Old Codex rehearsal'
        with self.assertRaisesRegex(RuntimeError,r'no unique sidebar reference.*"Old Codex rehearsal"'):
            scenario.sidebar_channel_ref(observation,'Codex rehearsal')
        observation['runs'][1]['text'] = 'S Codex rehearsal'
        observation['runs'].append({'ref':'other','text':'Codex rehearsal','x':33,'y':200})
        with self.assertRaisesRegex(RuntimeError,'no unique sidebar reference'):
            scenario.sidebar_channel_ref(observation,'Codex rehearsal')
        # OCR read one letter twice.
        observation = {'runs':[{'ref':'row','text':'Seeded d console','x':40,'y':300},
                               {'ref':'other','text':'Release Details: rollout','x':40,'y':320}]}
        self.assertEqual(scenario.sidebar_channel_ref(observation,'Seeded console'),'row')

    def test_channel_navigation_reobserves_after_a_row_moves_under_the_click(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-sidebar-',dir='/var/tmp') as directory:
            root = Path(directory)
            database = scenario.window_store(root,'main')
            database.parent.mkdir(parents=True)
            key = 'workspace:workspace:navigation:active_thread'
            with closing(sqlite3.connect(database)) as db, db:
                db.executescript('CREATE TABLE workspaces(workspace_id TEXT,focused_card_id TEXT);'
                                 'CREATE TABLE cards(card_id TEXT,workspace_id TEXT,existence_json TEXT);'
                                 'CREATE TABLE metadata(key TEXT,value TEXT);')
                db.execute('INSERT INTO workspaces VALUES (?,?)', ('workspace','console-card'))
                db.execute('INSERT INTO cards VALUES (?,?,?)', ('claude-card','workspace','"open"'))
                db.execute('INSERT INTO metadata VALUES (?,?)', (key,'"console-channel"'))
            rehearsal = scenario.Rehearsal(root,SCRIPT)
            window = {'id':2,'focused':True}
            title = 'Release Details: rollout'
            observations = iter([{'window':window,'runs':[{'ref':ref,'text':title,'x':33,'y':y}]}
                                 for ref,y in [('expired',198),('before-shift',198),('after-shift',230)]])
            clicks = []
            now = 0
            def call(*arguments, **_kwargs):
                nonlocal now
                if arguments==('drive','--json','observe'):
                    return 0,json.dumps(next(observations))
                if arguments==('drive','--json','observe','--no-text'):
                    if clicks[-1]=='after-shift':
                        # This observation finishes after the deadline, but
                        # the final read still sees the correct saved card.
                        now += 20
                        with closing(sqlite3.connect(database)) as db, db:
                            db.execute('UPDATE workspaces SET focused_card_id=?', ('claude-card',))
                            db.execute('UPDATE metadata SET value=? WHERE key=?', ('"claude-channel"',key))
                    else:
                        now += 1
                    return 0,json.dumps({'window':window})
                if arguments[:2]==('drive','click'):
                    reference = arguments[3]
                    clicks.append(reference)
                    if reference=='expired':
                        return 1,"no such reference 'expired'; re-run observe"
                    # The before-shift click leaves the console selected.
                return 0,''
            with patch.object(rehearsal,'call',side_effect=call), \
                    patch.object(scenario.time,'monotonic',side_effect=lambda:now), \
                    patch.object(scenario.time,'sleep',side_effect=AssertionError('navigation slept')):
                self.assertTrue(rehearsal.focus_seeded_card('main',window,title,'claude-card','claude-channel'))
            self.assertEqual(clicks,['expired','before-shift','after-shift'])
            self.assertFalse(scenario.focused_card_in_channel(root,'main','claude-card','console-channel'))

    def test_paused_capture_requires_connected_history_and_only_clicks_reconnect(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-history-', dir="/var/tmp") as directory:
            root = Path(directory)
            (root/'logs').mkdir()
            rehearsal = scenario.Rehearsal(root,str(SCRIPT))
            window = {'id':42,'focused':True}
            disconnected = {'window':window,'painted':True,'runs':[{'text':'Reconnect','ref':'reconnect','x':400}]}
            connected = {'window':window,'painted':True,'runs':[
                {'text':'Paused after an incomplete update','x':400},
                {'text':'Resume conversation','ref':'resume','x':400}]}
            replies = iter([disconnected,connected])
            calls = []
            def call(*args,**kwargs):
                calls.append(args)
                return 0,json.dumps(next(replies)) if args[:2]==('drive','--json') else ''
            with patch.object(rehearsal,'call',side_effect=call),patch.object(scenario.time,'sleep'):
                rehearsal.observe_paused(window,'after-codex-main')
            self.assertIn(('drive','click','--stale-ok','reconnect'),calls)
            self.assertFalse(any('resume' in args for args in calls))
            self.assertTrue(json.loads((root/'logs/after-codex-main-history.json').read_text())['reconnected'])
            incomplete = {**connected,'runs':[{'text':'Transcript preview could not attach','x':400}]}
            with patch.object(rehearsal,'call',return_value=(0,json.dumps(incomplete))), \
                    patch.object(scenario.time,'monotonic',side_effect=[0,1,31]), \
                    patch.object(scenario.time,'sleep'):
                with self.assertRaisesRegex(RuntimeError,'did not show'):
                    rehearsal.observe_paused(window,'failed-codex-main')
            self.assertTrue(scenario.visible_phrase('Resume Resu conversation','Resume conversation'))

    def test_expected_refusal_requires_bound_old_processes_install_and_inventory(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-refusal-', dir="/var/tmp") as directory:
            root = Path(directory)
            prefix = root/'home/.local/share/cagents-install'
            (prefix/'versions/old').mkdir(parents=True)
            (prefix/'current').symlink_to('versions/old')
            (prefix/'.update').mkdir()
            before = snapshot()
            proof = {'host_session_id':'old','boot_id':'boot','host_incarnation':'old-owner'}
            before['serving'] = proof
            daemon = str(prefix/'versions/old/bin/cagentsd')
            before['processes'] += [
                {'pid':50,'start_ticks':2,'state':'S','executable':daemon,'argv':[daemon]},
                # Frozen builds run native actors and holders from the daemon ELF.
                {'pid':53,'start_ticks':5,'state':'S','executable':daemon,'argv':['cagents-native','--cagents-native-actor','47']},
                {'pid':54,'start_ticks':6,'state':'S','executable':daemon,'argv':['cagents-holder','--cagents-holder','48']},
                {'pid':51,'start_ticks':3,'state':'S','argv':['/private/cagents-ui']},
                {'pid':52,'start_ticks':4,'state':'S','argv':['/private/cagents-ui']}]
            after = copy.deepcopy(before)
            after['target'] = {'version':'new','started':10,'finished':40.5}
            after['fixture_events'] = [{'event':'request','method':'turn/interrupt','parent':True,'errors':[],'time':10.1}]
            status = {'version':'new','phase':'Failed','message':'did not stop in time; nothing was changed'}
            def write(after_value,status_value):
                for side,value in [('before',before),('after',after_value)]:
                    path = root/'records'/side
                    path.mkdir(parents=True,exist_ok=True)
                    (path/'snapshot.json').write_text(json.dumps(value))
                    (path/'terminals.json').write_text(json.dumps({'data':{'proof':value['serving']}}))
                (prefix/'.update/status.json').write_text(json.dumps(status_value))
            write(after,status)
            self.assertEqual(scenario.expected_refusal(root,'interrupt','old'),[])
            for name,mutate in {
                'late':lambda a:a['target'].update(finished=90),
                'new-daemon':lambda a:a['processes'][1].update(pid=60),
                'reused-daemon-pid':lambda a:a['processes'][1].update(start_ticks=20),
                'daemon-became-holder':lambda a:a['processes'][1].update(argv=['cagents-holder','--cagents-holder','49']),
                'extra-daemon':lambda a:a['processes'].append({'pid':60,'start_ticks':20,'state':'S','executable':daemon,'argv':[daemon]}),
                'new-run':lambda a:a['agents']['agent'].update(run='new-run'),
                'missing-pane':lambda a:a['stores']['windows/main/sessions.sqlite3']['rows']['cards'].clear(),
                # A refusal leaves storage untouched, so even a closed ordinal hole is a change.
                'moved-pane':lambda a:a['stores']['windows/main/sessions.sqlite3']['rows']['cards'][0].update(ordinal=1),
                'unexpected-receipt':lambda a:a['fixture_events'].append({'event':'notification','method':'turn/completed','status':'interrupted','time':20}),
            }.items():
                with self.subTest(name=name):
                    candidate = copy.deepcopy(after)
                    mutate(candidate)
                    write(candidate,status)
                    self.assertTrue(scenario.expected_refusal(root,'interrupt','old'))
            cancelled = copy.deepcopy(after)
            cancelled['fixture_events'] = []
            write(cancelled,{**status,'phase':'Cancelled','message':'Update cancelled'})
            self.assertEqual(scenario.expected_refusal(root,'cancel','old'),[])
            write(after,{**status,'phase':'Cancelled'})
            self.assertTrue(scenario.expected_refusal(root,'cancel','old'))

            window_failure = {**status,'message':'cagents new could not present its first window frame'}
            write(cancelled, window_failure)
            self.assertEqual(scenario.expected_refusal(root,'window-startup','old'),[])
            write(after, window_failure)
            self.assertIn('window-startup refusal sent an interrupt request',
                          scenario.expected_refusal(root,'window-startup','old'))
            write(cancelled, status)
            self.assertIn('update did not report the candidate first-frame failure',
                          scenario.expected_refusal(root,'window-startup','old'))

            # The current installer's --stage-only selects the candidate before the
            # update; a refusal must keep that staged current and its deferred owner.
            (prefix/'versions/new').mkdir()
            (prefix/'current').unlink()
            (prefix/'current').symlink_to('versions/new')
            write(after,status)
            self.assertIn('refusal changed the installed current version',
                          scenario.expected_refusal(root,'interrupt','old'))
            (root/'staged-candidate.json').write_text(json.dumps({'current':str((prefix/'versions/new').resolve())}))
            owner = prefix/'versions/new/.deferred-owner.json'
            owner.write_text(json.dumps({'version':1,'owner_version':'old'}))
            self.assertEqual(scenario.expected_refusal(root,'interrupt','old'),[])
            owner.write_text(json.dumps({'version':1,'owner_version':'new'}))
            self.assertEqual(scenario.expected_refusal(root,'interrupt','old'),
                             ['refusal lost the deferred owner of the running service'])
            owner.unlink()
            (prefix/'current').unlink()
            (prefix/'current').symlink_to('versions/old')
            self.assertIn('refusal changed the installed current version',
                          scenario.expected_refusal(root,'interrupt','old'))

    def test_restart_presentation_rejects_third_owner_and_zombie_provider(self):
        spec = importlib.util.spec_from_file_location('rehearsal_restart',REPOSITORY/'scripts/rehearse_update_restart.py')
        restart = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(restart)
        root = Path('/var/tmp/cr/test')
        executable = root/'home/.local/share/cagents-install/versions/new/bin/cagentsd'
        proof = {'host_session_id':'new','boot_id':'boot','host_incarnation':'new-owner'}
        with patch.object(restart,'owned_daemon',return_value=50):
            restart.verify_same_daemon(root,executable,proof,50,proof)
            with self.assertRaisesRegex(RuntimeError,'ownership changed'):
                restart.verify_same_daemon(root,executable,proof,50,{**proof,'host_incarnation':'third-owner'})
        with patch.object(restart,'owned_daemon',return_value=51):
            with self.assertRaisesRegex(RuntimeError,'ownership changed'):
                restart.verify_same_daemon(root,executable,proof,50,proof)
        provider = {'pid':42,'start_ticks':123,'state':'S','argv':[str(root/'bin/claude')]}
        self.assertEqual(restart.provider_identities({'processes':[provider]},root),{(42,123)})
        for state in ('Z','X'):
            self.assertEqual(restart.provider_identities({'processes':[{**provider,'state':state}]},root),set())

    def test_selection_requires_exact_card_channel_provider_and_thread(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-selection-', dir="/var/tmp") as temporary:
            root = Path(temporary)
            path = root/'home/.local/share/cagents/sessions.sqlite3'
            path.parent.mkdir(parents=True)
            descriptor = {'id':'session','proof':{'host_session_id':'source','boot_id':'boot','host_incarnation':'first'},
                          'launch':{'provider':'Claude','session_id':'issued-thread'}}
            with closing(sqlite3.connect(path)) as db, db:
                db.executescript('CREATE TABLE workspaces(workspace_id TEXT,focused_card_id TEXT);'
                                 'CREATE TABLE cards(card_id TEXT,workspace_id TEXT,kind_tag TEXT,content_json TEXT,existence_json TEXT);'
                                 'CREATE TABLE metadata(key TEXT,value TEXT);')
                db.execute('INSERT INTO workspaces VALUES (?,?)', ['workspace','exact-card'])
                db.execute('INSERT INTO cards VALUES (?,?,?,?,?)',
                           ['exact-card','workspace','chat',json.dumps(descriptor),'"open"'])
                db.execute('INSERT INTO metadata VALUES (?,?)',
                           ['workspace:workspace:navigation:active_thread','"exact-channel"'])
                db.commit()
                original = path.read_bytes()
                selected = scenario.selected_chat(root,'main','exact-card','exact-channel',descriptor)
                self.assertEqual(selected['session'], descriptor)
                self.assertEqual(path.read_bytes(), original)
                # The CLI's record leaves out the launch environment the store keeps.
                recipe = {'program':'claude','arguments':[],'working_directory':'/repo'}
                stored = {**descriptor,'launch':{**descriptor['launch'],
                                                 'recipe':{**recipe,'environment':{'TOKEN':'value'}}}}
                db.execute('UPDATE cards SET content_json=?',[json.dumps(stored)])
                db.commit()
                printed = {**descriptor,'launch':{**descriptor['launch'],'recipe':recipe}}
                self.assertEqual(scenario.selected_chat(root,'main','exact-card','exact-channel',printed)['session'],
                                 stored)
                self.assertIsNone(scenario.selected_chat(root,'main','exact-card','exact-channel',
                    {**printed,'launch':{**printed['launch'],'recipe':{**recipe,'program':'foreign'}}}))
                # A copy that states its environment is still compared whole.
                self.assertIsNotNone(scenario.selected_chat(root,'main','exact-card','exact-channel',stored))
                self.assertIsNone(scenario.selected_chat(root,'main','exact-card','exact-channel',
                    {**stored,'launch':{**stored['launch'],'recipe':{**recipe,'environment':{'TOKEN':'other'}}}}))
                db.execute('UPDATE cards SET content_json=?',[json.dumps(descriptor)])
                db.commit()
                for expected in ({**descriptor,'id':'foreign'},
                                 {**descriptor,'launch':{'provider':'Codex','session_id':'issued-thread'}},
                                 {**descriptor,'launch':{'provider':'Claude','session_id':'foreign-thread'}},
                                 {**descriptor,'launch':{**descriptor['launch'],'recipe':{'program':'foreign'}}},
                                 {**descriptor,'proof':{**descriptor['proof'],'host_incarnation':'foreign'}}):
                    self.assertIsNone(scenario.selected_chat(root,'main','exact-card','exact-channel',expected))
                # Frozen owners can publish a null provider thread after their
                # exact issued UI projection learns it. Bind that first view,
                # then require its actual provider thread on the second view.
                unpromoted = {**descriptor,'launch':{'provider':'Claude','session_id':None}}
                self.assertIsNotNone(scenario.selected_chat(root,'main','exact-card','exact-channel',unpromoted))
                self.assertIsNotNone(scenario.selected_chat(root,'main','exact-card','exact-channel',unpromoted,'issued-thread'))
                self.assertIsNone(scenario.selected_chat(root,'main','exact-card','exact-channel',unpromoted,'foreign-thread'))
                self.assertIsNone(scenario.selected_chat(root,'main','foreign-card','exact-channel',descriptor))
                self.assertIsNone(scenario.selected_chat(root,'main','exact-card','foreign-channel',descriptor))
                db.execute('UPDATE workspaces SET focused_card_id=?',['foreign-card'])
                db.commit()
                self.assertIsNone(scenario.selected_chat(root,'main','exact-card','exact-channel',descriptor))

    def test_source_builds_can_use_the_exact_codex_thread_from_the_shared_pane(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-shared-thread-',dir='/var/tmp') as directory:
            root = Path(directory)
            local = scenario.window_store(root,'main')
            local.parent.mkdir(parents=True)
            expected = {'id':'chat','proof':{'host_session_id':'source','boot_id':'boot','host_incarnation':'host'},
                        'launch':{'provider':'Codex','session_id':'known-thread','recipe':{'program':'codex'}}}
            local_chat = {**expected,'launch':{**expected['launch'],'session_id':None}}
            with closing(sqlite3.connect(local)) as db, db:
                db.executescript('CREATE TABLE workspaces(workspace_id TEXT,focused_card_id TEXT);'
                                 'CREATE TABLE cards(card_id TEXT,workspace_id TEXT,kind_tag TEXT,content_json TEXT,existence_json TEXT);'
                                 'CREATE TABLE metadata(key TEXT,value TEXT);')
                db.execute('INSERT INTO workspaces VALUES (?,?)', ('workspace','agent'))
                db.execute('INSERT INTO cards VALUES (?,?,?,?,?)',
                           ('agent','workspace','chat',json.dumps(local_chat),'"open"'))
                db.execute('INSERT INTO metadata VALUES (?,?)',
                           ('workspace:workspace:navigation:active_thread','"channel"'))
            def selected(required_thread=None, *, source_version='0.2.4', agent=expected):
                return scenario.selected_chat(root,'main','agent','channel',agent,required_thread,
                                              source_version=source_version)
            for version in ('0.2.4', '0.2.7'):
                self.assertIsNone(selected(source_version=version))
            shared = local.with_name('workspace-model.sqlite3')
            with closing(sqlite3.connect(shared)) as db, db:
                db.executescript('CREATE TABLE view_scopes(id INTEGER,channel TEXT);'
                                 'CREATE TABLE panes(id TEXT,scope INTEGER,kind TEXT,descriptor_format INTEGER,descriptor TEXT);')
                db.execute('INSERT INTO view_scopes VALUES (?,?)', (1,'channel'))
                db.execute('INSERT INTO panes VALUES (?,?,?,?,?)',
                           ('agent',1,'chat',1,json.dumps({'kind':'chat',**expected})))
            # Published 0.2.6 keeps the early window copy too (the 0.2.8
            # rehearsal's before capture); no source release is exempt.
            for version in ('0.2.4', '0.2.6', '0.2.7', '0.2.7+local.9b007edb2', '0.2.8'):
                with self.subTest(source_version=version):
                    bound = selected('known-thread', source_version=version)
                    self.assertEqual(bound['session'],expected)
                    self.assertEqual(bound['thread_source'],'workspace-model.sqlite3')
                    self.assertIsNone(selected('different-thread', source_version=version))
            # The build under test must name the thread in its own window.
            self.assertIsNone(selected('known-thread', source_version=None))
            with closing(sqlite3.connect(local)) as db:
                # The shared pane cannot repair a foreign local chat or proof.
                for foreign in ({**local_chat,'id':'other'},
                                {**local_chat,'proof':{**expected['proof'],'boot_id':'other'}},
                                {**local_chat,'launch':{**local_chat['launch'],'provider':'Claude'}},
                                {**local_chat,'launch':{**local_chat['launch'],'session_id':'another-thread'}}):
                    with db:
                        db.execute('UPDATE cards SET content_json=?', (json.dumps(foreign),))
                    self.assertIsNone(selected('known-thread'))
                with db:
                    db.execute('UPDATE cards SET content_json=?', (json.dumps(local_chat),))
                with closing(sqlite3.connect(shared)) as db_shared, db_shared:
                    db_shared.execute('UPDATE panes SET descriptor=?',
                                      (json.dumps({'kind':'chat',**expected,'proof':{**expected['proof'],'boot_id':'other'}}),))
                self.assertIsNone(selected())
                # The restored view and agent must both name the old thread.
                with db:
                    db.execute('UPDATE cards SET content_json=?', (json.dumps(expected),))
                self.assertEqual(selected('known-thread', source_version=None)['thread_source'],'sessions.sqlite3')
                self.assertIsNone(selected('different-thread', source_version=None))
                self.assertIsNone(selected('known-thread', source_version=None, agent=local_chat))

    def test_codex_resume_requires_a_post_update_ack_for_the_original_parent_thread(self):
        scenario = self.module()
        source = {'launch':{'session_id':'original-thread'}}
        restored = {'owned_codex_listener':{'socket':'/codex.sock'}}
        ack = {'event':'request','method':'thread/resume','thread_id':'original-thread',
               'socket':'/codex.sock','parent':True,'errors':[],'time':20,'pid':200}
        before = {'fixture_events':[{**ack,'time':8,'pid':100}]}
        after = {'root':'/private','target':{'started':10},'processes':[
            {'pid':200,'state':'S','argv':['/private/libexec/codex/rehearsal-codex.py','unix:///codex.sock']}]}
        def verify(*events):
            observed = {**after,'fixture_events':before['fixture_events']+list(events)}
            scenario.verify_codex_resume(before,observed,source,restored)
        verify(ack)
        for wrong in ({'time':9},{'pid':100},{'thread_id':'fresh-thread'},{'socket':'/other.sock'},
                      {'parent':False},{'errors':[{'message':'thread not found'}]}):
            with self.subTest(wrong=wrong), self.assertRaisesRegex(RuntimeError,'did not confirm resuming'):
                verify({**ack,**wrong})
        with self.assertRaisesRegex(RuntimeError,'started a new Codex thread'):
            verify(ack,{**ack,'method':'thread/start'})
        with self.assertRaisesRegex(RuntimeError,'evidence was replaced or truncated'):
            scenario.verify_codex_resume(before,{**after,'fixture_events':[ack]},source,restored)

    def test_capture_uses_seed_ids_and_labels_only_to_navigate(self):
        scenario = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-chat-view-', dir="/var/tmp") as temporary:
            root = Path(temporary)
            seed = {'id':'seed-agent','name':'old-name','placement':{'Channel':'seed-channel'},
                    'spec':{'provider':'Claude','target':{'repository':'/private/alpha/.git'}}}
            chat = {'id':'seed-session','proof':{'host_session_id':'source','boot_id':'boot','host_incarnation':'first'},
                    'launch':{'provider':'Claude','session_id':'issued-thread'}}
            current = {**seed,'name':'changed-name','session':{'Chat':chat}}
            (root/'seeds.json').write_text(json.dumps({'items':[
                {'state':'named-chat','response':{'data':{'agent':seed}}}]}))
            rehearsal = scenario.Rehearsal(root,str(SCRIPT))
            calls = []
            def cli(*args, **options):
                calls.append(args)
                if args[1:]==('channel','list'):
                    return 0, {'data':{'channels':[{'id':'seed-channel','title':'Visible canonical channel'}]}}
                # The seeded agent is read by its ID, never found by its name.
                self.assertEqual(args,('--no-start','agent','status','seed-agent'))
                return 0, {'data':{'agent':current,'run':{'id':'seed-run','state':'Succeeded'}}}
            window = {'id':42,'focused':True}
            def call(*args,**kwargs):
                calls.append(args)
                return 0, json.dumps({'window':window,'painted':True,'frame':'/private/frame.png','runs':[
                    {'ref':'sidebar-row','text':'Visible canonical channel','x':33,'y':134}]})
            with patch.object(rehearsal,'cli',side_effect=cli), \
                    patch.object(rehearsal,'call',side_effect=call), \
                    patch.object(rehearsal,'mapped',return_value={'main':window,'second':window}), \
                    patch.object(scenario,'focused_card_in_channel',return_value=True), \
                    patch.object(scenario,'selected_chat',return_value={'session':chat}) as selected:
                evidence = rehearsal.capture_chats('before',source_version='0.2.4')
            self.assertEqual(len(evidence),2)
            self.assertTrue(all(item['agent']=='seed-agent' for item in evidence))
            for selection_call in selected.call_args_list:
                self.assertEqual(selection_call.args[2:4],('seed-agent','seed-channel'))
                self.assertEqual(selection_call.kwargs,{'source_version':'0.2.4'})
            self.assertIn(('drive','click','--stale-ok','sidebar-row','--settle','0'),calls)
            self.assertIn(('shot','before-claude-main','--frame','/private/frame.png'),calls)
            self.assertFalse(any('spawn' in call for call in calls))
            chat['launch']['session_id'] = None
            def conflicting_view(root,slot,*args,**kwargs):
                return {'session':{**chat,'launch':{**chat['launch'],'session_id':f'thread-{slot}'}}}
            with patch.object(rehearsal,'cli',side_effect=cli), \
                    patch.object(rehearsal,'call',side_effect=call), \
                    patch.object(rehearsal,'mapped',return_value={'main':window,'second':window}), \
                    patch.object(scenario,'focused_card_in_channel',return_value=True), \
                    patch.object(scenario,'selected_chat',side_effect=conflicting_view):
                with self.assertRaisesRegex(RuntimeError,'two windows disagree'):
                    rehearsal.capture_chats('before')


class HeaderDriver(unittest.TestCase):
    def test_tile_cache_reuses_exact_input_and_geometry(self):
        import rehearse_update_driver as driver

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            engine = SimpleNamespace(_ocr_tile=Mock(
                side_effect=[[{'text': 'original'}], [{'text': 'moved'}], [{'text': 'changed'}], [], []]))
            read = engine._ocr_tile
            driver.cache_ocr_tiles(engine, root/'cache')

            def recognize(name, pixels, x=0):
                tile = root/name
                tile.write_bytes(pixels)
                return engine._ocr_tile((str(tile), x, 0, 45.0))

            self.assertEqual(recognize('first', b'header'), [{'text': 'original'}])
            self.assertEqual(recognize('repeat', b'header'), [{'text': 'original'}])
            self.assertFalse((root/'repeat').exists())
            self.assertEqual(recognize('shifted', b'header', x=1), [{'text': 'moved'}])
            self.assertEqual(recognize('changed', b'Header'), [{'text': 'changed'}])
            self.assertEqual(recognize('empty', b'blank'), [])
            self.assertEqual(recognize('empty-again', b'blank'), [])
            self.assertEqual(read.call_count, 5)

    def test_only_focused_painted_frames_supply_new_or_cached_text(self):
        import rehearse_update_driver as driver

        frame = Mock(width=1280, height=800)
        frame.convert.return_value.tobytes.return_value = b'captured pixels'
        key = driver.frame_key(frame)
        harness = Mock()
        harness.session_awake.return_value = nullcontext()
        harness.wait_stable.return_value = frame
        harness.frame_stats.return_value = (0.2, (1280, 800))
        harness.PAINTED_MIN_VARIETY = 0.02
        harness.ocr_runs.return_value = [SimpleNamespace(text="Update failed")]
        harness.a11y_runs.return_value = (None, None)
        session = Mock()
        session.niri_json.return_value = {"id": 1}

        with patch.object(driver.time, 'sleep') as wait:
            changed = driver.hover_observe(harness, session, 1, 1160, 21, ())
            cached = driver.hover_observe(harness, session, 1, 1136, 21, (key,))
            session.niri_json.side_effect = [{"id": 1}, {"id": 2}]
            wrong = driver.hover_observe(harness, session, 1, 1112, 21, (key,))

        self.assertEqual(changed, {"frame_key": key, "source": "ocr", "runs": [{"text": "Update failed"}]})
        self.assertEqual(cached, {"frame_key": key})
        self.assertIsNone(wrong)
        self.assertEqual(wait.call_count, 3)
        harness.ocr_runs.assert_called_once_with(frame)
        self.assertEqual(harness.wait_stable.call_count, 3)
        harness.wait_stable.assert_called_with(session, settle=driver.FRAME_SETTLE_SECONDS)

    def test_a_cached_frame_still_reads_newly_available_accessibility(self):
        import rehearse_update_driver as driver

        frame = Mock(mode="RGB", width=1280, height=800)
        frame.tobytes.return_value = b"identical pixels"
        key = driver.frame_key(frame)
        declared = SimpleNamespace(text="Update failed")
        recognized = SimpleNamespace(text="Channels")
        harness = Mock()
        harness.session_awake.return_value = nullcontext()
        harness.wait_stable.return_value = frame
        harness.ocr_runs.return_value = [recognized]
        harness.a11y_runs.side_effect = [(None, None), ([declared], None)]
        harness.merge_sources.return_value = [declared, recognized]
        session = Mock()
        session.niri_json.return_value = {"id": 1}

        with patch.object(driver.time, "sleep"):
            cached = driver.hover_observe(harness, session, 1, 1160, 21, (key,))
            current = driver.hover_observe(harness, session, 1, 1136, 21, (key,))

        self.assertEqual(cached, {"frame_key": key})
        self.assertEqual(current, {"frame_key": key, "source": "a11y+ocr",
                                   "runs": [vars(declared), vars(recognized)]})
        harness.ocr_runs.assert_called_once_with(frame)
        harness.merge_sources.assert_called_once_with([declared], [recognized])


class UpdateCompleted(unittest.TestCase):
    def test_only_a_complete_status_for_the_target_without_refusal_passes(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory) / "home/.local/share/cagents-install/.update"
            self.assertIn("no readable status", run.update_completed(directory, "2.0.0")[0])
            state.mkdir(parents=True)
            status = state / "status.json"
            for phase, version, refusal, failures in (("Complete", "2.0.0", None, 0),
                                                      ("Failed", "2.0.0", None, 1),
                                                      ("Complete", "1.0.0", None, 1),
                                                      ("Complete", "2.0.0", {"reason": "x"}, 1)):
                with self.subTest(phase=phase, version=version, refusal=refusal):
                    status.write_text(json.dumps({"phase": phase, "version": version, "refusal": refusal,
                                                  "message": "could not configure the daemon connection"}))
                    self.assertEqual(len(run.update_completed(directory, "2.0.0")), failures)


class ShownUpdateOutcome(unittest.TestCase):
    def observation(self, *texts):
        return {"runs": [{"text": text} for text in texts]}

    def test_a_window_showing_a_failure_or_refusal_fails_and_a_confirmation_is_read(self):
        import rehearse_update_run as run
        failed, updated = run.shown_update_outcome({
            "main": self.observation("Update failed: the running cagents service uses protocol 203."),
            "second": self.observation("Updated", "to cagents", "2.0.0"),
            "empty": self.observation("Update not installed: 1 agent is working"),
            "quiet": self.observation("Channels", "New chat"),
        }, "2.0.0")
        self.assertEqual(failed, {"main": "Update failed", "empty": "Update not installed"})
        self.assertEqual(updated, ["second"])

    def test_a_confirmation_for_another_version_is_not_this_update(self):
        import rehearse_update_run as run
        self.assertEqual(run.shown_update_outcome({"main": self.observation("Updated to cagents 1.9.0")}, "2.0.0"),
                         ({}, []))

    def test_a_notices_control_fails_on_an_error_or_an_update_warning_only(self):
        import rehearse_update_run as run
        self.assertEqual(run.notices_problem("Application errors", "Could not open a file", "2.0.0"),
                         "Application errors")
        self.assertEqual(run.notices_problem("Notices: something failed", "Could not open a file", "2.0.0"),
                         "Notices: something failed")
        self.assertIsNone(run.notices_problem("Notices: done", "Updated to cagents 2.0.0", "2.0.0"))
        self.assertEqual(run.notices_problem("Notices: needs attention",
                                             "The update couldn't reopen every saved session, so", "2.0.0"),
                         "Notices: needs attention")
        self.assertEqual(run.notices_problem("Notices: needs attention",
                                             "The update couldn't reopen some chats and terminals.", "2.0.0"),
                         "Notices: needs attention")
        self.assertIsNone(run.notices_problem("Application notices: success", "Updated to cagents 2.0.0", "2.0.0"))
        self.assertEqual(run.notices_problem("Application notices",
                                             "The update couldn't reopen every saved session, so", "2.0.0"),
                         "Application notices")
        self.assertIsNone(run.notices_problem("Application notices", "Provider login expires soon", "2.0.0"))
        # After a deliberate restart, only errors about the update count.
        self.assertIsNone(run.notices_problem("Application errors", "3 saved panes could not reconnect", "2.0.0",
                                              any_error=False))
        self.assertEqual(run.notices_problem("Application errors", "Update failed: protocol 203", "2.0.0",
                                             any_error=False), "Application errors")
        self.assertEqual(run.shown_update_outcome({"main": self.observation("Updated to cagents 2.0.41")}, "2.0.4"),
                         ({}, []))

    def rehearsal(self, root, status, tooltips, shown=None):
        """A rehearsal whose one window shows SHOWN while watched, then TOOLTIPS[x] when its header is hovered at x."""
        import rehearse_update_run as run
        state = root / "home/.local/share/cagents-install/.update"
        state.mkdir(parents=True)
        (state / "status.json").write_text(json.dumps(status))
        rehearsal = run.Rehearsal(root, "fixture")
        rehearsal.update_worker_running = lambda: False
        rehearsal.mapped = lambda: {"main": {"id": 1}}
        rehearsal.actions = []
        pointer = {"x": None, "popover": False}
        def call(*args, **_):
            rehearsal.actions.append(args)
            if args[:2] == ("drive", "hover"):
                pointer["x"] = int(args[2].split(",")[0])
            elif args[:2] == ("drive", "click"):
                pointer["popover"] = tooltips.get("opens", True)
            elif args[:2] == ("drive", "key"):
                pointer["popover"] = False
            elif args[:2] == ("drive", "--json"):
                text = tooltips.get(pointer["x"], shown or "Channels")
                if pointer["popover"]:
                    text = "Notices " + tooltips.get("popover", "")
                return 0, json.dumps({"window": {"id": 1, "size": [1280, 800], "focused": True},
                                      "runs": [{"text": text}]})
            return 0, ""
        rehearsal.call = call
        return rehearsal

    def test_a_failure_only_in_a_header_tooltip_fails_the_rehearsal(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Failed", "version": "2.0.0"},
                                       {1136: "Update failed: protocol 203. Check again"})
            with patch.object(run.time, "sleep"):
                failed, _ = rehearsal.watch_shown_update("2.0.0", settle=0)
            self.assertEqual(failed, {"main": "Update failed"})
            self.assertIn('main window shows "Update failed"', rehearsal.errors[0])
            self.assertIn(("drive", "hover", "1136,21"), rehearsal.actions)

    def test_a_success_notice_is_opened_read_and_closed_and_does_not_fail(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Complete", "version": "2.0.0"},
                                       {1136: "Notices: done",
                                        "popover": "Updated to cagents 2.0.0"})
            with patch.object(run.time, "sleep"):
                failed, updated = rehearsal.watch_shown_update("2.0.0", settle=0)
            self.assertEqual((failed, updated, rehearsal.errors), ({}, ["main"], []))
            self.assertIn(("drive", "key", "Escape", "--settle", "0"), rehearsal.actions)

    def test_the_header_scan_must_find_the_offered_update_before_it_counts(self):
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Starting", "version": "2.0.0"},
                                       {1112: "Update to 2.0.0 (saves and restarts application windows)"})
            self.assertIn("Update to 2.0.0", rehearsal.header_offers_update("2.0.0"))
            self.assertEqual(rehearsal.errors, [])
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Starting", "version": "2.0.0"}, {})
            self.assertIsNone(rehearsal.header_offers_update("2.0.0"))
            self.assertIn("would prove nothing", rehearsal.errors[0])
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Starting", "version": "2.0.0"},
                                       {1136: "Termin Update jpdate to 2.0.0 (saves and restarts application"})
            self.assertIn("2.0.0", rehearsal.header_offers_update("2.0.0"))
            self.assertEqual(rehearsal.errors, [])

    def test_header_scan_reuses_only_identical_ocr_frames_from_the_focused_window(self):
        import rehearse_update_run as run
        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1, "size": [1280, 800], "focused": True}
        initial = {"window": window, "frame": "initial", "source": "ocr", "runs": []}
        tooltip = {"window": window, "frame": "tooltip", "source": "ocr",
                   "runs": [{"text": "Update failed: fixture"}]}
        tooltip["frame_key"] = "changed"
        with patch.object(rehearsal, "image_key", return_value="initial") as pixels, \
                patch.object(rehearsal, "run_step", side_effect=[
                    (0, '{"frame_key": "initial"}'), (0, json.dumps(tooltip)),
                    (0, '{"frame_key": "initial"}'), (0, 'null'),
                ]) as call:
            scan = rehearsal.header_observations(window, initial, 21, (1160, 1136, 1112, 1088))
            self.assertEqual(next(scan), (1160, initial))
            self.assertEqual(next(scan), (1136, tooltip))
            self.assertEqual(list(scan), [(1112, initial), (1088, None)])

        pixels.assert_called_once_with("initial")
        self.assertEqual([step.args for step in call.call_args_list], [
            ("__native-observe", "header-hover", 1, 1160, 21, "initial"),
            ("__native-observe", "header-hover", 1, 1136, 21, "initial"),
            ("__native-observe", "header-hover", 1, 1112, 21, "initial", "changed"),
            ("__native-observe", "header-hover", 1, 1088, 21, "initial", "changed"),
        ])

    def test_an_older_driver_falls_back_to_the_focused_cli_observation(self):
        import rehearse_update_run as run
        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1, "size": [1280, 800], "focused": True}
        initial = {"window": window, "frame": "initial", "source": "ocr", "runs": []}
        current = initial | {"source": "a11y+ocr", "runs": [{"text": "Update failed: fixture"}]}
        wrong = current | {"window": window | {"id": 2}}
        with patch.object(rehearsal, "image_key", return_value="same"), \
                patch.object(rehearsal, "run_step", side_effect=[
                    (run.UNSUPPORTED, ""), (0, ""), (0, json.dumps(current)), (0, ""), (0, json.dumps(wrong)),
                ]) as call:
            self.assertEqual(list(rehearsal.header_observations(window, initial, 21, (1160, 1136))),
                             [(1160, current), (1136, None)])
        self.assertEqual([step.args for step in call.call_args_list], [
            ("__native-observe", "header-hover", 1, 1160, 21, "same"),
            ("drive", "hover", "1160,21"), ("drive", "--json", "observe"),
            ("drive", "hover", "1136,21"), ("drive", "--json", "observe"),
        ])

    def test_header_scan_prefers_fresh_accessibility_to_cached_ocr(self):
        import rehearse_update_run as run

        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1, "size": [1280, 800], "focused": True}
        initial = {"window": window, "frame_key": "same", "source": "ocr", "runs": []}
        current = {"frame_key": "same", "source": "a11y+ocr", "runs": [{"text": "Update failed"}]}
        with patch.object(rehearsal, "run_step", return_value=(0, json.dumps(current))):
            observed = list(rehearsal.header_observations(window, initial, 21, (1160,)))

        self.assertEqual(observed, [(1160, current)])

    def test_a_broken_native_observer_gets_a_full_budget_for_the_cli_retry(self):
        import rehearse_update_run as run

        cli = (0, '{"window": {"id": 1, "focused": true}, "runs": []}')
        for attempt in ((124, "timed out"), (0, "{}"), (0, "invalid JSON")):
            with self.subTest(attempt=attempt):
                rehearsal = run.Rehearsal("/private", "fixture")
                with patch.object(rehearsal, "run_step", side_effect=[attempt, cli, cli]) as step:
                    self.assertEqual(rehearsal.call("drive", "--json", "observe", timeout=30), cli)
                    self.assertEqual(rehearsal.call("drive", "--json", "observe", timeout=30), cli)
                self.assertEqual([call.args for call in step.call_args_list],
                                 [("__native-observe", "observe"), ("drive", "--json", "observe"),
                                  ("drive", "--json", "observe")])
                self.assertEqual([call.kwargs["timeout"] for call in step.call_args_list], [30, 30, 30])

    def test_header_scan_reads_accessibility_observations_even_when_the_pixels_match(self):
        import rehearse_update_run as run
        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1, "size": [1280, 800], "focused": True}
        initial = {"window": window, "frame": "same", "source": "a11y+ocr", "runs": []}
        tooltip = initial | {"runs": [{"text": "Update failed: fixture"}]}
        with patch.object(rehearsal, "image_key") as pixels, \
                patch.object(rehearsal, "call", side_effect=[(0, ""), (0, json.dumps(tooltip))]) as call:
            results = list(rehearsal.header_observations(window, initial, 21, (1160,)))

        pixels.assert_not_called()
        self.assertEqual(results, [(1160, tooltip)])
        self.assertEqual([step.args for step in call.call_args_list], [
            ("drive", "hover", "1160,21"), ("drive", "--json", "observe"),
        ])

    def test_the_deferred_header_positions_are_scanned_if_a_control_appears(self):
        import rehearse_update_run as run

        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1}
        initial = {"window": window, "source": "ocr"}
        final = initial | {"frame": "later.png", "runs": [{"text": "Update failed"}]}
        with patch.object(rehearsal, "blank_header_positions", side_effect=[{1160, 1136}, {1160}]), \
                patch.object(rehearsal, "park_pointer"), \
                patch.object(rehearsal, "observe_focused_window", return_value=final), \
                patch.object(rehearsal, "header_observations",
                             side_effect=lambda window, observation, row, positions:
                             ((x, observation) for x in positions)):
            self.assertEqual(list(rehearsal.settled_header_observations(window, initial, 21, (1160, 1136, 1112))),
                             [(1112, initial), (1160, final), (1136, final)])

    def test_deferred_header_positions_get_scanned_when_accessibility_appears(self):
        import rehearse_update_run as run

        rehearsal = run.Rehearsal("/private", "fixture")
        window = {"id": 1}
        initial = {"window": window, "source": "ocr", "runs": []}
        current = initial | {"source": "a11y+ocr", "runs": [{"text": "Update failed"}]}
        with patch.object(rehearsal, "blank_header_positions", return_value={1160}), \
                patch.object(rehearsal, "park_pointer"), \
                patch.object(rehearsal, "observe_focused_window", return_value=current) as observe, \
                patch.object(rehearsal, "header_observations",
                             side_effect=lambda window, observation, row, positions:
                             ((x, observation) for x in positions)):
            self.assertEqual(list(rehearsal.settled_header_observations(window, initial, 21, (1160, 1136))),
                             [(1136, initial), (1160, current)])
        observe.assert_called_once_with(window)

    def test_only_uniform_positions_in_a_painted_full_output_are_deferred(self):
        import rehearse_update_run as run

        observation = {"window": {"app_id": "dev.cagents.Cagents", "size": [1280, 800]},
                       "output": {"scale": 1, "width": 1280, "height": 800},
                       "painted": True, "frame": "fixture.png"}
        image = Mock(size=(1280, 800), width=1280, height=800, mode="RGB")
        image.crop.return_value.getextrema.side_effect = [
            ((22, 22), (23, 24), (25, 25)), ((22, 22), (23, 23), (25, 25)),
        ]
        image_module = SimpleNamespace(open=lambda path: nullcontext(image))
        with patch.dict(sys.modules, {"PIL": SimpleNamespace(Image=image_module)}):
            blank = run.Rehearsal.blank_header_positions
            self.assertEqual(blank(observation, 21, (1160, 1136)), {1136})
            self.assertEqual(blank(observation | {"painted": False}, 21, (1160,)), set())
            self.assertEqual(blank(observation | {"output": observation["output"] | {"scale": 2}},
                                   21, (1160,)), set())
            self.assertEqual(blank(observation | {"window": observation["window"] | {"size": [900, 650]}},
                                   21, (1160,)), set())

    def test_a_notices_popover_that_does_not_open_is_an_unknown_outcome(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Complete", "version": "2.0.0"},
                                       {1136: "Notices: needs attention", "opens": False})
            with patch.object(run.time, "sleep"):
                rehearsal.watch_shown_update("2.0.0", settle=0)
            self.assertIn("main window could not be observed", rehearsal.errors[0])

    def test_a_window_never_observed_is_an_unknown_outcome(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            rehearsal = self.rehearsal(Path(directory), {"phase": "Complete", "version": "2.0.0"}, {})
            rehearsal.mapped = lambda: {"main": {"id": 2}}
            with patch.object(run.time, "sleep"):
                rehearsal.watch_shown_update("2.0.0", settle=0)
            self.assertIn("main window could not be observed", rehearsal.errors[0])

    def test_watching_waits_for_the_worker_to_exit_before_settling(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            state = root / "home/.local/share/cagents-install/.update"
            state.mkdir(parents=True)
            (state / "status.json").write_text(json.dumps({"phase": "Failed", "version": "2.0.0"}))
            rehearsal = run.Rehearsal.__new__(run.Rehearsal)
            rehearsal.root, rehearsal.errors = root, []
            # OLD's worker records Failed early, then verifies the reopened windows.
            working = iter([True, True, False])
            rehearsal.update_worker_running = lambda: next(working, False)
            rehearsal.mapped = lambda: {"main": {"id": 1}, "ceditor": {"id": 9}}
            shown = iter(["Channels", "Channels", "Update failed: protocol 203"])
            def call(*args, **_):
                if args[:2] == ("drive", "--json"):
                    return 0, json.dumps({"window": {"id": 1, "focused": True},
                                          "runs": [{"text": next(shown, "Channels")}]})
                return 0, ""
            rehearsal.call = call
            with patch.object(run.time, "sleep"):
                failed, updated = rehearsal.watch_shown_update("2.0.0", settle=0)
            self.assertEqual((failed, updated), ({"main": "Update failed"}, []))
            self.assertIn('main window shows "Update failed"', rehearsal.errors[0])
            evidence = json.loads((root / "records/after/update-shown.json").read_text())
            self.assertEqual([row["worker"] for row in evidence["rounds"]], [True, True, False])


    def restarted(self, root, before, after, shown="Channels", *, same_window=False, same_daemon=False, tooltips=None):
        """Runs restart_after_update on a desktop whose one window and daemon are
        replaced, unless SAME_*, and whose status reads BEFORE then AFTER."""
        import rehearse_update_run as run
        rehearsal = self.rehearsal(root, {"phase": before, "version": "2.0.0"}, tooltips or {})
        rehearsal.notes, rehearsal.steps, order = [], [], []
        status = root / "home/.local/share/cagents-install/.update/status.json"
        live = {"window": (10, 1), "daemon": (20, 1)}
        windows = {"main": {"id": 1, "pid": 10}}
        rehearsal.mapped = lambda: dict(windows)
        watched = rehearsal.call
        def call(*args, **kwargs):
            if args[:3] == ("wm", "action", "close-window"):
                order.append("close")
                windows.clear()
                live["window"] = (10, 1) if same_window else None
            elif args == ("stop-daemon",):
                order.append("stop")
                status.write_text(json.dumps({"phase": after, "version": "2.0.0"}))
                live["daemon"] = (20, 1) if same_daemon else (21, 1)
            elif args[:1] == ("launch",):
                order.append("launch")
                windows["main"] = {"id": 1, "pid": 10 if same_window else 11}
            elif args[:2] == ("drive", "--json") and tooltips is None:
                return 0, json.dumps({"window": {"id": 1, "size": [1280, 800], "focused": True},
                                      "runs": [{"text": shown}]})
            return watched(*args, **kwargs)
        rehearsal.call = call
        rehearsal.open_windows = lambda slots: [call("launch", slot) for slot in slots]
        rehearsal.wait_windows = lambda *_, **__: dict(windows)
        rehearsal.cli = lambda *_, **__: (0, {"data": {"running": True, "daemon_version": "2.0.0"}})
        identity = lambda pid: {10: live["window"] if not windows else (10, 1), 11: (11, 1)}.get(pid)
        clock = [0.0]
        def sleep(seconds):
            clock[0] += seconds
        with patch.object(run.time, "sleep", sleep), patch.object(run.time, "monotonic", lambda: clock[0]), \
                patch.object(run, "process_identity", identity), \
                patch.object(run, "daemon_owner", lambda _: live["daemon"]):
            rehearsal.restart_after_update("2.0.0", ["main"], settle=0)
        self.assertEqual(order, ["close", "stop", "launch"])
        return rehearsal, [error.split(";")[0] for error in rehearsal.errors]

    def test_a_restart_after_the_update_must_keep_it_complete_and_unshown(self):
        stale = "after the restart following the update, the update status is Failed for 2.0.0, not Complete for 2.0.0: None"
        for before, after, shown, errors in (
                ("Complete", "Complete", "Channels", []),
                # OLD's worker recorded Failed and NEW settles it (#3877).
                ("Failed", "Complete", "Channels", []),
                ("Complete", "Failed", "Channels", [stale]),
                # A window whose words miss the failure still fails on the record.
                ("Failed", "Failed", "Channels", [stale]),
                ("Failed", "Failed", "Update failed: protocol 203", ['the reopened main window shows "Update failed"', stale])):
            with self.subTest(before=before, after=after), tempfile.TemporaryDirectory() as directory:
                rehearsal, found = self.restarted(Path(directory), before, after, shown)
                self.assertEqual(found, errors)
                self.assertEqual(rehearsal.steps[-1]["exit"], int(bool(errors)))
                self.assertEqual(rehearsal.notes, [f"update status across the restart after the update: {before} -> {after}"])
                self.assertTrue((Path(directory) / "records/after/update-shown-after-restart.json").exists())

    def test_after_a_restart_only_errors_about_the_update_count(self):
        for popover, errors in (("3 saved panes could not reconnect", []),
                                ("Update failed: protocol 203", ['the reopened main window shows "Notices: something failed"'])):
            with self.subTest(popover=popover), tempfile.TemporaryDirectory() as directory:
                rehearsal, found = self.restarted(Path(directory), "Complete", "Complete",
                                                  tooltips={1136: "Notices: something failed", "popover": popover})
                self.assertEqual(found, errors)
                self.assertEqual(any("errors not about the update" in note for note in rehearsal.notes), not errors)

    def test_a_restart_needs_fresh_window_processes_and_a_fresh_daemon(self):
        with tempfile.TemporaryDirectory() as directory:
            rehearsal, found = self.restarted(Path(directory), "Complete", "Complete", same_daemon=True)
            self.assertEqual(found, ["a fresh NEW 2.0.0 daemon is not serving after the restart following the update"])
            self.assertEqual(rehearsal.steps[-1]["exit"], 1)
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "did not close"):
                self.restarted(Path(directory), "Complete", "Complete", same_window=True)

class CandidateNamespace(unittest.TestCase):
    def module(self):
        spec=importlib.util.spec_from_file_location('candidate_namespace_rehearsal',REPOSITORY/'scripts/rehearse_update_run.py')
        scenario=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        return scenario

    def evidence(self):
        source={'ok':True,'data':{'instance':'production','running':True,'daemon_version':'old',
                                  'socket':'/var/tmp/private/rt/cagents/cagentsd.sock','cli_version':'old'}}
        candidate=copy.deepcopy(source)
        candidate['data']['cli_version']='new'
        proof={'host_session_id':'source','boot_id':'boot','host_incarnation':'original'}
        return {'source':source,'candidate_status':{'exit':0,'payload':candidate},'candidate_version':'cagents new\n',
                'source_snapshot':{'root':'/var/tmp/private','errors':[],'serving':proof,'processes':[
                    {'pid':100,'start_ticks':200,'executable':'/var/tmp/private/home/.local/share/cagents-install/versions/old/bin/cagentsd',
                     'argv':['/var/tmp/private/home/.local/share/cagents-install/versions/old/bin/cagentsd']}]},
                'census':{'transaction':'transaction','source':proof},'census_digest':'digest',
                'receipt':{'transaction':'transaction','census_digest':'digest','outcome':{'state':'usable','serving':proof}}}

    def test_candidate_must_observe_the_exact_serving_production_namespace(self):
        scenario=self.module()
        evidence=self.evidence()
        scenario.candidate_namespace_contract(evidence,'old','new')
        for field,value in (('instance','development'),('running',False),('daemon_version','new'),
                            ('socket','/var/tmp/private/rt/cagents-development/cagentsd.sock'),('cli_version','wrong')):
            with self.subTest(field=field):
                changed=copy.deepcopy(evidence)
                changed['candidate_status']['payload']['data'][field]=value
                with self.assertRaisesRegex(RuntimeError,'disagrees'):
                    scenario.candidate_namespace_contract(changed,'old','new')

    def test_a_refused_probe_names_what_it_found(self):
        scenario=self.module()
        evidence=self.evidence()
        evidence['candidate_version']='cagents new+local.0123abc\n'
        with self.assertRaisesRegex(RuntimeError,"reports 'cagents new\\+local.0123abc', not 'cagents new'"):
            scenario.candidate_namespace_contract(evidence,'old','new')
        evidence=self.evidence()
        evidence['receipt']['outcome']['state']='unverified'
        with self.assertRaisesRegex(RuntimeError,'does not bind that serving proof'):
            scenario.candidate_namespace_contract(evidence,'old','new')

    def test_protocol_rejected_status_requires_exact_ready_source_and_kernel_owner(self):
        scenario=self.module()
        evidence=self.evidence()
        evidence['candidate_status']={'exit':1,'payload':{'ok':False,'error':{'kind':'protocol','message':'unsupported source protocol'}}}
        scenario.candidate_namespace_contract(evidence,'old','new')
        cases=[]
        for value in (None,{},dict(evidence['census']['source'],host_incarnation='foreign')):
            changed=copy.deepcopy(evidence);changed['census']['source']=value;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['receipt']['outcome']={'state':'no_source'};cases.append(changed)
        changed=copy.deepcopy(evidence);changed['candidate_version']='cagents wrong';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['source_snapshot']['processes'][0]['executable']='/usr/bin/foreign';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['source_snapshot']['processes'].append(
            {'pid':101,'start_ticks':201,'executable':'/other/bin/cagentsd','argv':['/other/bin/cagentsd']});cases.append(changed)
        changed=copy.deepcopy(evidence);changed['source']['data']['instance']='development';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['receipt']['census_digest']='foreign';cases.append(changed)
        for changed in cases:
            with self.subTest(evidence=changed):
                with self.assertRaisesRegex(RuntimeError,'same namespace'):
                    scenario.candidate_namespace_contract(changed,'old','new')

    def test_probe_extracts_only_a_verified_regular_cli_inside_the_private_root(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-namespace-', dir="/var/tmp") as temporary:
            base=Path(temporary)
            root,shared=base/'private',base/'shared'
            root.mkdir();shared.mkdir()
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            archive=shared/'cagents-new-x86_64-unknown-linux-gnu.tar.gz'
            payload=b'#!/bin/sh\nexit 0\n'
            with tarfile.open(archive,'w:gz') as output:
                info=tarfile.TarInfo('cagents-new/bin/cagents');info.size=len(payload)
                output.addfile(info,io.BytesIO(payload))
                other=tarfile.TarInfo('cagents-new/bin/cagentsd');other.size=100
                output.addfile(other,io.BytesIO(b'x'*100))
            digest=hashlib.sha256(archive.read_bytes()).hexdigest()
            (shared/'SHA256SUMS').write_text(f'{digest}  {archive.name}\n')
            cli=scenario.candidate_namespace_cli(root,shared,'new')
            self.assertEqual(cli.read_bytes(),payload)
            self.assertEqual(cli.stat().st_mode&0o777,0o700)
            self.assertEqual({p.name for p in cli.parent.iterdir()},{'cagents','archive.json'})
            manifest=json.loads((cli.parent/'archive.json').read_text())
            self.assertEqual(manifest['archive_sha256'],digest)
            self.assertEqual(manifest['cli_sha256'],hashlib.sha256(payload).hexdigest())
            self.assertEqual((cli.parent/'archive.json').stat().st_mode&0o777,0o600)
            (shared/'SHA256SUMS').write_text(f'{"0"*64}  {archive.name}\n')
            with self.assertRaisesRegex(RuntimeError,'checksum-verified'):
                scenario.candidate_namespace_cli(root,shared,'new')

    def test_probe_refuses_a_linked_archive_cli(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-namespace-link-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            archive=root/'cagents-new-x86_64-unknown-linux-gnu.tar.gz'
            with tarfile.open(archive,'w:gz') as output:
                info=tarfile.TarInfo('cagents-new/bin/cagents')
                info.type=tarfile.SYMTYPE;info.linkname='/usr/bin/false'
                output.addfile(info)
            digest=hashlib.sha256(archive.read_bytes()).hexdigest()
            (root/'SHA256SUMS').write_text(f'{digest}  {archive.name}\n')
            with self.assertRaisesRegex(RuntimeError,'regular CLI'):
                scenario.candidate_namespace_cli(root,root,'new')

    def test_headless_namespace_capture_does_not_claim_full_window_or_store_evidence(self):
        with tempfile.TemporaryDirectory(prefix='ru-namespace-headless-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            proof={'host_session_id':'source','boot_id':'boot','host_incarnation':'original'}
            terminals=root/'baseline-terminals.json'
            terminals.write_text(json.dumps({'ok':True,'data':{'proof':proof,'terminals':[]}}))
            terminals.chmod(0o600)
            owner={'pid':100,'start_ticks':200,'executable':str(root/'old/bin/cagentsd')}
            with patch.object(records,'processes',return_value=[owner]):
                captured=records.namespace_source(root,terminals)
                self.assertEqual(captured,{'root':str(root),'serving':proof,'processes':[owner],'errors':[]})
                out=root/'full-record';out.mkdir()
                for collection in records.COLLECTIONS:
                    (out/f'{collection}.json').write_text(json.dumps({'ok':True,'data':{collection:[],'proof':proof}}))
                full=records.record(root,out,None)
                self.assertIn('window observations unavailable',full['errors'])
                self.assertTrue(any('store' in error or 'sessions.sqlite3' in error for error in full['errors']))
            terminals.write_text(json.dumps({'ok':True,'data':{'proof':None,'terminals':[]}}))
            with self.assertRaisesRegex(ValueError,'socket proof'):
                records.namespace_source(root,terminals)


class NativeLockWaiter(unittest.TestCase):
    def test_queued_admission_records_only_the_wait_for_the_slot(self):
        import rehearse_update_run as run
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / '.rehearse-update').write_text(f'{root}\n')
            (root / 'desktop').mkdir()
            output = io.StringIO()
            with patch.object(run.native_slots, 'acquire', return_value=1), \
                    patch.object(run.time, 'monotonic', side_effect=[100.25, 102.5]), redirect_stdout(output):
                self.assertEqual(run.wait_native_lock(root, [4, 5], os.getppid(), queue=3), 0)
            self.assertEqual(output.getvalue(), '1\n')
            self.assertEqual((root / 'desktop/slot-wait-seconds').read_text(), '2.250\n')

    def waiting_child(self, peer):
        deadline=time.monotonic()+HANG_GUARD
        while time.monotonic()<deadline:
            self.assertIsNone(peer.poll())
            try:
                children=Path(f'/proc/{peer.pid}/task/{peer.pid}/children').read_text().split()
                for name in children:
                    p=Path('/proc')/name
                    args=p.joinpath('cmdline').read_bytes().split(b'\0')
                    if args and Path(args[0].decode()).name=='flock':
                        stat=p.joinpath('stat').read_text().rsplit(')',1)[1].split()
                        return int(name),int(stat[19])
            except OSError:
                pass
            time.sleep(.02)
        self.fail('the single blocking native-lock waiter did not enter flock')

    def assert_child_gone(self, identity):
        pid,start=identity
        deadline=time.monotonic()+HANG_GUARD
        while time.monotonic()<deadline:
            try:
                stat=Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()
                if int(stat[19])!=start:
                    return
            except OSError:
                return
            time.sleep(.02)
        self.fail(f'owned lock waiter {pid}/{start} survived cancellation')

    def exercise(self, mode):
        with tempfile.TemporaryDirectory(prefix='ru-native-lock-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'desktop').mkdir()
            path=root/'native.lock'
            with path.open('w') as holder,path.open('w') as inherited,path.open('w') as probe:
                fcntl.flock(holder,fcntl.LOCK_EX)
                command=[sys.executable,str(REPOSITORY/'scripts/rehearse_update_run.py'),str(root),str(SCRIPT),
                         'wait-native-lock','--fd',str(inherited.fileno()),'--parent-pid',str(os.getpid())]
                peer=subprocess.Popen(command,pass_fds=(inherited.fileno(),),stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE,text=True,start_new_session=True)
                try:
                    child=self.waiting_child(peer)
                    child_pidfd=os.pidfd_open(child[0])
                    time.sleep(1.2)
                    self.assertEqual(self.waiting_child(peer),child)
                    if mode=='acquire':
                        fcntl.flock(holder,fcntl.LOCK_UN)
                        output,error=peer.communicate(timeout=HANG_GUARD)
                        self.assertEqual(peer.returncode,0,output+error)
                        self.assert_child_gone(child)
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(probe,fcntl.LOCK_EX|fcntl.LOCK_NB)
                        inherited.close()
                    else:
                        if mode=='stop':
                            (root/'desktop/stop').touch()
                        else:
                            peer.send_signal(signal.SIGTERM if mode=='signal' else signal.SIGKILL)
                        output,error=peer.communicate(timeout=HANG_GUARD)
                        self.assertEqual(peer.returncode,{'stop':75,'signal':143,'abandon':-signal.SIGKILL}[mode],output+error)
                        if mode=='abandon':
                            self.assertEqual(select.select([child_pidfd],[],[],HANG_GUARD)[0],[child_pidfd])
                            self.assertFalse(any(Path(f'/proc/{child[0]}/fd').glob('*')))
                        else:
                            self.assert_child_gone(child)
                        fcntl.flock(holder,fcntl.LOCK_UN)
                    # A forgotten child would later lock the inherited open
                    # description, which remains open here after cancellation.
                    for _ in range(2):
                        fcntl.flock(probe,fcntl.LOCK_EX|fcntl.LOCK_NB)
                        fcntl.flock(probe,fcntl.LOCK_UN)
                        time.sleep(.1)
                finally:
                    if 'child_pidfd' in locals():
                        os.close(child_pidfd)
                    if peer.poll() is None:
                        os.killpg(peer.pid,signal.SIGKILL)
                        peer.communicate(timeout=HANG_GUARD)

    def test_one_stable_waiter_transfers_the_lock_to_the_inherited_description(self):
        self.exercise('acquire')

    def test_stop_marker_cancels_and_joins_without_any_later_lock_grab(self):
        self.exercise('stop')

    def test_termination_cancels_and_joins_without_any_later_lock_grab(self):
        self.exercise('signal')

    def test_abandoned_supervisor_cannot_leave_a_future_lock_owner(self):
        self.exercise('abandon')

    def test_supervisor_refuses_an_already_missing_expected_parent(self):
        with tempfile.TemporaryDirectory(prefix='ru-lock-parent-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            with (root/'native.lock').open('w') as inherited:
                result=subprocess.run([sys.executable,str(REPOSITORY/'scripts/rehearse_update_run.py'),str(root),str(SCRIPT),
                    'wait-native-lock','--fd',str(inherited.fileno()),'--parent-pid',str(os.getpid()+10000000)],
                    pass_fds=(inherited.fileno(),),capture_output=True,text=True,timeout=HANG_GUARD)
                self.assertEqual(result.returncode,75,result.stdout+result.stderr)

    def test_parent_death_before_child_arms_pdeathsig_cannot_enter_flock(self):
        with tempfile.TemporaryDirectory(prefix='ru-lock-arm-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'desktop').mkdir();(root/'bin').mkdir()
            ready,release=root/'ready',root/'release'
            real_setpriv=shutil.which('setpriv')
            shim=root/'bin/setpriv'
            shim.write_text(f'#!{sys.executable}\nimport os,sys,time\nfrom pathlib import Path\n'
                f'Path({str(ready)!r}).touch()\nwhile not Path({str(release)!r}).exists(): time.sleep(.01)\n'
                f'os.execv({real_setpriv!r},[{real_setpriv!r},*sys.argv[1:]])\n')
            shim.chmod(0o755)
            path=root/'native.lock'
            with path.open('w') as holder,path.open('w') as inherited,path.open('w') as probe:
                fcntl.flock(holder,fcntl.LOCK_EX)
                command=[sys.executable,str(REPOSITORY/'scripts/rehearse_update_run.py'),str(root),str(SCRIPT),
                         'wait-native-lock','--fd',str(inherited.fileno()),'--parent-pid',str(os.getpid())]
                peer=subprocess.Popen(command,pass_fds=(inherited.fileno(),),stdout=subprocess.PIPE,stderr=subprocess.PIPE,
                    text=True,start_new_session=True,env={**os.environ,'PATH':str(root/'bin')+':'+os.environ['PATH']})
                child_fd=None
                try:
                    deadline=time.monotonic()+HANG_GUARD
                    child=None
                    while time.monotonic()<deadline:
                        self.assertIsNone(peer.poll())
                        if ready.exists():
                            children=Path(f'/proc/{peer.pid}/task/{peer.pid}/children').read_text().split()
                            if children:
                                child=int(children[0])
                                fd=os.open(f'/proc/{child}/fd/0',os.O_RDONLY|os.O_NONBLOCK)
                                try:
                                    available=struct.unpack('I',fcntl.ioctl(fd,termios.FIONREAD,struct.pack('I',0)))[0]
                                finally:
                                    os.close(fd)
                                if available==1:
                                    break
                        time.sleep(.02)
                    else:self.fail('the lock child was not gated before its delayed prctl')
                    child_fd=os.pidfd_open(child)
                    peer.kill();peer.wait(timeout=HANG_GUARD)
                    release.touch()
                    self.assertEqual(select.select([child_fd],[],[],HANG_GUARD)[0],[child_fd])
                    self.assertFalse(any(Path(f'/proc/{child}/fd').glob('*')))
                    peer.communicate(timeout=HANG_GUARD)
                    fcntl.flock(holder,fcntl.LOCK_UN)
                    fcntl.flock(probe,fcntl.LOCK_EX|fcntl.LOCK_NB)
                    fcntl.flock(probe,fcntl.LOCK_UN)
                finally:
                    release.touch()
                    if peer.poll() is None:
                        peer.kill();peer.communicate(timeout=HANG_GUARD)
                    if child_fd is not None:
                        try:signal.pidfd_send_signal(child_fd,signal.SIGTERM)
                        except ProcessLookupError:pass
                        os.close(child_fd)


class WindowCloseTracing(unittest.TestCase):
    @contextmanager
    def private_locked_process(self, sanitized=False):
        """A copied sleep models only process/lease ownership, never an application."""
        with tempfile.TemporaryDirectory(prefix='ru-window-trace-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'rt').mkdir()
            executable=root/'home/.local/share/cagents-install/versions/fixture/bin/cagents-ui'
            executable.parent.mkdir(parents=True)
            shutil.copyfile(shutil.which('sleep'),executable)
            executable.chmod(0o700)
            slot=root/'rt/cagents-ui.lock.primary'
            owner=slot.open('w')
            fcntl.flock(owner,fcntl.LOCK_EX)
            peer=subprocess.Popen([executable,HELPER_LIFETIME],pass_fds=(owner.fileno(),),
                env={} if sanitized else {**os.environ,'HOME':str(root/'home'),'XDG_RUNTIME_DIR':str(root/'rt')})
            try:
                fields=(Path('/proc')/str(peer.pid)/'stat').read_text().rsplit(')',1)[1].split()
                row={'pid':peer.pid,'start_ticks':int(fields[19]),'executable':str(executable),
                     'argv':[str(executable),HELPER_LIFETIME]}
                before=root/'records/before/snapshot.json'
                before.parent.mkdir(parents=True)
                before.write_text(json.dumps({'processes':[row]}))
                yield root,slot,owner,peer,row
            finally:
                if peer.poll() is None:
                    peer.terminate()
                peer.wait(timeout=HANG_GUARD)
                owner.close()

    def test_real_window_lease_observation_cannot_retain_or_acquire_the_lock(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            with records.WindowCloseMonitor(root) as monitor:
                first=json.loads((root/'window-close-trace.jsonl').read_text().splitlines()[1])
                sampled=next(item for item in first['snapshot']['processes'] if item['pid']==peer.pid)
                self.assertTrue(sampled['original_ui'])
                self.assertTrue(any('FLOCK' in item['fdinfo'] for item in sampled['slot_descriptors']))
                self.assertEqual(first['snapshot']['slots'][0]['inode'],slot.stat().st_ino)
                peer.terminate();peer.wait(timeout=HANG_GUARD);owner.close()
                # This succeeds while the observer and its pidfd are still alive.
                with slot.open('r') as probe:
                    fcntl.flock(probe,fcntl.LOCK_EX|fcntl.LOCK_NB)
                self.assertTrue(monitor.thread.is_alive())
                descriptors=list(monitor.pidfds)
            self.assertFalse(monitor.thread.is_alive())
            self.assertTrue(monitor.output.closed)
            for descriptor in descriptors:
                with self.assertRaises(OSError):os.fstat(descriptor)

    def test_original_slot_identity_survives_path_replacement(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            first=records.window_close_snapshot(root,[row])
            old=slot.stat().st_ino
            slot.unlink();slot.touch()
            self.assertNotEqual(slot.stat().st_ino,old)
            second=records.window_close_snapshot(root,[row],original_slots=first['slots'])
            process=next(item for item in second['processes'] if item['pid']==peer.pid)
            self.assertTrue(any(item['inode']==old and 'FLOCK' in item['fdinfo']
                                for item in process['slot_descriptors']))
            self.assertEqual(second['original_slots'][0]['inode'],old)
            self.assertEqual(second['slots'][0]['inode'],slot.stat().st_ino)

    def test_sanitized_inheritor_is_found_by_its_actual_private_slot_descriptor(self):
        with self.private_locked_process(sanitized=True) as (root,slot,owner,peer,row):
            self.assertNotIn(peer.pid,[item['pid'] for item in records.processes(root,require_seeded_child=False)])
            captured=records.window_close_snapshot(root,[])
            process=next(item for item in captured['processes'] if item['pid']==peer.pid)
            self.assertEqual(process['discovery'],'matching_private_slot_descriptor')
            self.assertTrue(any('FLOCK' in item['fdinfo'] for item in process['slot_descriptors']))

    def test_kernel_lock_identity_excludes_foreign_devices_and_binds_btrfs_bridge(self):
        slot={'device':os.makedev(1,2),'inode':123}
        local='1: FLOCK ADVISORY WRITE 42 01:02:123 0 EOF'
        foreign='2: FLOCK ADVISORY WRITE 43 01:03:123 0 EOF'
        btrfs='3: FLOCK ADVISORY WRITE 42 00:45:123 0 EOF'
        self.assertEqual(records.traced_kernel_locks([local,foreign,btrfs],[slot],[]),[local])
        descriptor={**slot,'fdinfo':'ino:\t123\nlock: 1: FLOCK ADVISORY WRITE 42 00:45:123 0 EOF'}
        self.assertEqual(records.traced_kernel_locks([local,foreign,btrfs],[slot],[descriptor]),[local,btrfs])
        descriptor['device']=os.makedev(1,9)
        self.assertEqual(records.traced_kernel_locks([local,foreign,btrfs],[slot],[descriptor]),[local])

    def test_reused_process_diagnostics_are_discarded(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            identity=(row['start_ticks'],row['executable'])
            original=records.trace_process_identity
            calls=[]
            def identity_read(path):
                if path==Path('/proc')/str(peer.pid):
                    calls.append(path)
                    return identity if len(calls)==1 else (identity[0]+1,identity[1])
                return original(path)
            with patch.object(records,'trace_process_identity',side_effect=identity_read):
                captured=records.window_close_snapshot(root,[row])
            process=next(item for item in captured['processes'] if item['pid']==peer.pid)
            self.assertEqual(process['state'],'ended_or_reused')
            self.assertNotIn('threads',process)
            self.assertNotIn('slot_descriptors',process)

    def test_reused_descriptor_is_not_attributed_to_the_slot(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            target=Path('/proc')/str(peer.pid)/'fd'/str(owner.fileno())
            original=Path.stat
            reads=[]
            def metadata(path,*args,**kwargs):
                value=original(path,*args,**kwargs)
                if path==target:
                    reads.append(path)
                    if len(reads)>1:
                        changed=list(value);changed[2]+=1
                        return os.stat_result(changed)
                return value
            with patch.object(Path,'stat',metadata):
                captured=records.window_close_snapshot(root,[row])
            process=next(item for item in captured['processes'] if item['pid']==peer.pid)
            self.assertGreaterEqual(len(reads),2)
            self.assertEqual(process['slot_descriptors'],[])

    def test_body_exception_cancels_and_joins_the_observer(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            ready=threading.Event()
            monitor=records.WindowCloseMonitor(root)
            def observe():
                ready.set()
                monitor.stop.wait(HANG_GUARD)
            with patch.object(monitor,'observe',side_effect=observe):
                with self.assertRaisesRegex(RuntimeError,'update failed'):
                    with monitor:
                        self.assertTrue(ready.wait(HANG_GUARD))
                        raise RuntimeError('update failed')
            self.assertFalse(monitor.thread.is_alive())
            self.assertTrue(monitor.stop.is_set())
            self.assertTrue(monitor.output.closed)
            events=[json.loads(line)['event'] for line in (root/'window-close-trace.jsonl').read_text().splitlines()]
            self.assertEqual(events[-1],'update_command_exited')

    def test_thread_start_failure_closes_every_pinned_pidfd(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            monitor=records.WindowCloseMonitor(root)
            descriptors=[]
            original_open=os.pidfd_open
            def opened(pid):
                descriptor=original_open(pid)
                descriptors.append(descriptor)
                return descriptor
            with patch.object(records.os,'pidfd_open',side_effect=opened), \
                    patch.object(threading.Thread,'start',side_effect=RuntimeError('thread start failed')):
                with self.assertRaisesRegex(RuntimeError,'thread start failed'):
                    monitor.__enter__()
            self.assertTrue(monitor.output.closed)
            self.assertTrue(monitor.stop.is_set())
            self.assertTrue(descriptors)
            for descriptor in descriptors:
                with self.assertRaises(OSError):os.fstat(descriptor)

    def test_interruption_during_exit_still_cancels_and_joins_before_reraising(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            ready,release=threading.Event(),threading.Event()
            monitor=records.WindowCloseMonitor(root)
            def observe():
                ready.set()
                monitor.stop.wait(HANG_GUARD)
                release.wait(HANG_GUARD)
            waited=monitor.finished.wait
            interruptions=[]
            def interrupted_wait(timeout):
                if not interruptions:
                    interruptions.append(True);release.set()
                    raise KeyboardInterrupt()
                return waited(timeout)
            with patch.object(monitor,'observe',side_effect=observe), \
                    patch.object(monitor.finished,'wait',side_effect=interrupted_wait):
                with self.assertRaises(KeyboardInterrupt):
                    with monitor:
                        self.assertTrue(ready.wait(HANG_GUARD))
            self.assertTrue(monitor.finished.is_set())
            self.assertFalse(monitor.thread.is_alive())
            self.assertTrue(monitor.output.closed)
            self.assertEqual(monitor.pidfds,[])

    def test_failed_post_pin_identity_check_closes_and_excludes_the_pidfd(self):
        with self.private_locked_process() as (root,slot,owner,peer,row):
            monitor=records.WindowCloseMonitor(root)
            identity=(row['start_ticks'],row['executable'])
            opened=os.pidfd_open(peer.pid)
            with patch.object(records,'trace_process_identity',side_effect=[identity,(identity[0]+1,identity[1])]), \
                    patch.object(records.os,'pidfd_open',return_value=opened), \
                    patch.object(records,'window_close_snapshot',return_value={'slots':[]}):
                with monitor:
                    self.assertEqual(monitor.pidfds,[])
                    self.assertEqual(monitor.pinned,[])
                    with self.assertRaises(OSError):os.fstat(opened)
            begin=json.loads((root/'window-close-trace.jsonl').read_text().splitlines()[0])
            self.assertIn('pin_error',begin['pinned'][0])
            self.assertNotIn('pidfd_pinned',begin['pinned'][0])

    def test_phase_milestones_are_observed_without_asserting_commit_ack(self):
        with tempfile.TemporaryDirectory(prefix='ru-trace-timeline-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            status=root/'home/.local/share/cagents-install/.update/status.json'
            status.parent.mkdir(parents=True)
            status.write_text(json.dumps({'id':'job','phase':'ClosingWindows'}))
            monitor=records.WindowCloseMonitor(root)
            monitor.output=io.StringIO()
            clock=[0]
            reasons=[]
            def advance(_):
                clock[0]+=1
                if clock[0]>45:monitor.stop.set()
            with patch.object(records.time,'monotonic',side_effect=lambda:clock[0]), \
                    patch.object(monitor.stop,'wait',side_effect=advance), \
                    patch.object(monitor,'sample',side_effect=reasons.append):
                monitor.observe()
            for seconds in (1,5,15,40,45):
                self.assertIn(f'ClosingWindows+{seconds}s (not a commit ACK timestamp)',reasons)
            events=[json.loads(line) for line in monitor.output.getvalue().splitlines()]
            self.assertEqual(events[0]['event'],'phase')
            self.assertEqual(events[-1]['event'],'observer_stopped')

    def test_trace_size_and_private_root_bounds(self):
        with tempfile.TemporaryDirectory(prefix='ru-trace-bound-',dir='/var/tmp') as temporary:
            root=Path(temporary)
            with self.assertRaises(FileNotFoundError):
                records.WindowCloseMonitor(root).__enter__()
            self.assertFalse((root/'window-close-trace.jsonl').exists())
            monitor=records.WindowCloseMonitor(root)
            monitor.output=io.StringIO()
            monitor.write({'event':'sample','snapshot':'x'*(512*1024)})
            self.assertEqual(json.loads(monitor.output.getvalue())['event'],'sample_truncated')
            monitor.bytes=16*1024*1024-1024
            monitor.write({'event':'sample','snapshot':'x'*2048})
            self.assertTrue(monitor.stop.is_set())
            size=len(monitor.output.getvalue())
            monitor.write({'event':'ignored_after_bound'})
            self.assertEqual(len(monitor.output.getvalue()),size)


class NativeTerminalAfterRestore(unittest.TestCase):
    def module(self):
        spec=importlib.util.spec_from_file_location('native_terminal_rehearsal',REPOSITORY/'scripts/rehearse_update_run.py')
        scenario=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        return scenario

    def evidence(self):
        root=Path('/var/tmp/native-action')
        version=root/'home/.local/share/cagents-install/versions/new'
        old={'host_session_id':'old','boot_id':'boot','host_incarnation':'old'}
        new={'host_session_id':'new','boot_id':'boot','host_incarnation':'new'}
        session={'id':'new-terminal','launch':{'program':'/bin/bash','working_directory':str(root)},'continuity':{'live':new}}
        def process(pid,image,argv,**fields):
            return {'pid':pid,'start_ticks':pid+1000,'executable':image,'argv':argv,**fields}
        windows={'main':10,'second':20}
        uis=[process(100,str(version/'bin/cagents-ui'),[str(version/'bin/cagents-ui'),'--restore-existing-only']),
             process(200,str(version/'bin/cagents-ui'),[str(version/'bin/cagents-ui'),'--restore-existing-only','--window','second'])]
        before={'root':str(root),'errors':[],'processes':uis+[process(300,str(version/'bin/cagentsd'),[str(version/'bin/cagentsd')])]}
        after={'root':str(root),'errors':[],'processes':copy.deepcopy(uis)+[
            process(400,str(version/'bin/cagentsd'),[str(version/'bin/cagentsd')]),
            process(500,str(Path('/bin/bash').resolve()),['/bin/bash'],terminal_id='new-terminal')]}
        activity={'claude_chat_launches':1,'claude_user_prompts':1,'codex_chat_launches':2,'codex_thread_starts':1,'codex_turn_starts':1}
        return version,{'before_processes':before,'after_processes':after,'before_windows':windows,'after_windows':windows,
            'before_serving':old,'after_status':{'ok':True,'data':{'instance':'production','running':True,'daemon_version':'new',
                'socket':str(root/'rt/cagents/cagentsd.sock')}},'terminal':{'ok':True,'data':{'terminal':{'session':session},'proof':new}},
            'census':{'transaction':'tx','source':new,'terminals':[session]},'census_digest':'digest',
            'receipt':{'transaction':'tx','census_digest':'digest','outcome':{'state':'usable','serving':new}},
            'selected_card':{'focused':True,'card':'new-card','terminal_id':'new-terminal','recipe':session['launch'],'continuity':{'live':new}},
            'cards_before_input':['old-card'],'token':'UNIQUE_OUTPUT','output_line':'UNIQUE_OUTPUT pid=500','shell_pid':500,
            'terminal_snapshot':{'data':{'snapshot':{'terminal_id':'new-terminal','lines':['$ command','UNIQUE_OUTPUT pid=500']}}},
            'activity_before':copy.deepcopy(activity),'activity_after':copy.deepcopy(activity)}

    def test_normal_action_requires_native_focus_real_shell_and_new_ready_owner(self):
        scenario=self.module()
        version,evidence=self.evidence()
        result=scenario.new_terminal_action_contract(evidence,version)
        self.assertEqual(result['shell']['pid'],500)
        self.assertEqual(result['daemon']['pid'],400)
        # The census and the store keep the launch environment `terminal show` leaves out.
        stored=copy.deepcopy(evidence)
        recipe={**stored['terminal']['data']['terminal']['session']['launch'],'arguments':[]}
        stored['terminal']['data']['terminal']['session']['launch']=recipe
        stored['census']['terminals'][0]['launch']={**recipe,'environment':{'TOKEN':'value'}}
        stored['selected_card']['recipe']={**recipe,'environment':{'TOKEN':'value'}}
        self.assertEqual(scenario.new_terminal_action_contract(stored,version)['shell']['pid'],500)
        cases=[]
        changed=copy.deepcopy(evidence);changed['after_processes']['processes'][0]['pid']=101;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['after_windows']={'main':11,'second':20};cases.append(changed)
        changed=copy.deepcopy(evidence);changed['before_serving']=changed['terminal']['data']['proof'];cases.append(changed)
        changed=copy.deepcopy(evidence);changed['selected_card']['card']='old-card';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['selected_card']['focused']=False;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['after_processes']['processes'][-1]['terminal_id']='foreign';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['after_processes']['processes'][-1]['executable']='/usr/bin/foreign';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['receipt']['census_digest']='foreign';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['census']['terminals']=[];cases.append(changed)
        changed=copy.deepcopy(evidence);changed['activity_after']['codex_turn_starts']=2;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['activity_after']['claude_user_prompts']=2;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['terminal_snapshot']['data']['snapshot']['lines']=['printf UNIQUE_OUTPUT pid=500'];cases.append(changed)
        changed=copy.deepcopy(evidence);changed['terminal_snapshot']['data']['snapshot']['terminal_id']='foreign';cases.append(changed)
        for changed in cases:
            with self.subTest(evidence=changed),self.assertRaises(RuntimeError):
                scenario.new_terminal_action_contract(changed,version)

    def test_live_and_detached_terminal_variants_require_the_entire_current_proof(self):
        scenario=self.module()
        for shown_state in ('live','detached_same_boot'):
            for captured_state in ('live','detached_same_boot'):
                version,evidence=self.evidence()
                proof=evidence['terminal']['data']['proof']
                evidence['terminal']['data']['terminal']['session']=copy.deepcopy(evidence['terminal']['data']['terminal']['session'])
                evidence['terminal']['data']['terminal']['session']['continuity']={shown_state:proof}
                evidence['census']['terminals'][0]['continuity']={captured_state:proof}
                with self.subTest(shown=shown_state,captured=captured_state):
                    scenario.new_terminal_action_contract(evidence,version)
        for field in ('host_session_id','boot_id','host_incarnation'):
            version,evidence=self.evidence()
            proof=evidence['terminal']['data']['proof']
            evidence['selected_card']['continuity']={'detached_same_boot':{**proof,field:'stale'}}
            with self.subTest(stale=field),self.assertRaises(RuntimeError):
                scenario.new_terminal_action_contract(evidence,version)
        for mutation in ('non-live','foreign-terminal','changed-recipe'):
            version,evidence=self.evidence()
            if mutation=='non-live':evidence['terminal']['data']['terminal']['session']['continuity']={'relaunch_available':{}}
            elif mutation=='foreign-terminal':evidence['census']['terminals']=[{**evidence['census']['terminals'][0],'id':'foreign'}]
            else:evidence['census']['terminals']=[{**evidence['census']['terminals'][0],'launch':{'program':'/usr/bin/foreign'}}]
            with self.subTest(mutation=mutation),self.assertRaises(RuntimeError):
                scenario.new_terminal_action_contract(evidence,version)

    def test_expected_before_failure_requires_typed_failure_and_absent_daemon(self):
        scenario=self.module()
        version,evidence=self.evidence()
        evidence['after_status']['data'].update(running=False,daemon_present=False)
        evidence['after_processes']['processes']=evidence['before_processes']['processes'][:2]
        evidence['selected_card']['continuity']={'relaunch_available':{'recipe':{'program':'/bin/bash'},'last_exit':None}}
        evidence['failure_diagnostic']='Code: runtime_hydration_failed\nMessage: The terminal could not be restored.\nTerminal: new-terminal\nDirectory: /var/tmp/native-action'
        evidence['failure_observation']={'window':{'id':10}}
        result=scenario.terminal_restart_failure_contract(evidence,version)
        self.assertEqual(result['outcome'],'expected_terminal_restart_failure')
        for mutation in ('missing-error','foreign-error','daemon','old-card','replayed-prompt','claude-replayed-prompt'):
            changed=copy.deepcopy(evidence)
            if mutation=='missing-error':changed['failure_diagnostic']=''
            elif mutation=='foreign-error':changed['failure_diagnostic']=evidence['failure_diagnostic'].replace('new-terminal','foreign-terminal')
            elif mutation=='daemon':changed['after_status']['data']['running']=True
            elif mutation=='old-card':changed['selected_card']['card']='old-card'
            elif mutation=='replayed-prompt':changed['activity_after']['codex_turn_starts']=2
            else:changed['activity_after']['claude_user_prompts']=2
            with self.subTest(mutation=mutation),self.assertRaises(RuntimeError):
                scenario.terminal_restart_failure_contract(changed,version)

    def test_pending_before_failure_requires_exact_bounded_native_and_typed_absence_evidence(self):
        scenario=self.module()
        version,evidence=self.evidence()
        evidence['after_status']['data'].update(running=False,daemon_present=False)
        evidence['after_processes']['processes']=evidence['before_processes']['processes'][:2]
        evidence['selected_card']['continuity']={'relaunch_available':{'recipe':{'program':'/bin/bash'},'last_exit':None}}
        evidence['failure_kind']='pending_without_daemon'
        observation={'window':{'id':10},'runs':[{'text':'Starting terminal…'},{'text':'The daemon is unreachable'}]}
        evidence['failure_observation']=observation
        sample={'monotonic':100,'card':copy.deepcopy(evidence['selected_card']),'snapshot_terminal_id':'new-terminal',
                'snapshot_exit':1,'snapshot_refusal':{'ok':False,'error':{'kind':'daemon_not_running'}},
                'status':copy.deepcopy(evidence['after_status']),'observation':observation,
                'processes':copy.deepcopy(evidence['after_processes']),'windows':dict(evidence['after_windows'])}
        evidence['pending_observations']=[copy.deepcopy(sample),{**copy.deepcopy(sample),'monotonic':104}]
        self.assertEqual(scenario.terminal_restart_failure_contract(evidence,version)['observed_state'],'pending_without_daemon')
        cases=[]
        changed=copy.deepcopy(evidence);changed['pending_observations']=[];cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['monotonic']=101;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['observation']['runs']=[{'text':'Unknown state'}];cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['snapshot_refusal']['error']['kind']='protocol';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['snapshot_terminal_id']='foreign';cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['status']['data']['running']=True;cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['processes']['processes'].append(
            {'pid':500,'start_ticks':1500,'terminal_id':'new-terminal','executable':'/usr/bin/bash','argv':['bash']});cases.append(changed)
        changed=copy.deepcopy(evidence);changed['pending_observations'][1]['windows']['main']=99;cases.append(changed)
        for changed in cases:
            with self.subTest(evidence=changed),self.assertRaises(RuntimeError):
                scenario.terminal_restart_failure_contract(changed,version)

    def test_shortcut_is_read_from_the_actual_private_settings_without_a_default(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-action-key-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            path=root/'home/.config/cagents/settings.toml';path.parent.mkdir(parents=True)
            path.write_text('[keyboard_shortcuts]\nnew_terminal=["Ctrl+Shift+N"]\n')
            result=scenario.terminal_shortcut(root)
            self.assertEqual(result['chord'],'ctrl+shift+n')
            self.assertEqual(result['sha256'],hashlib.sha256(path.read_bytes()).hexdigest())
            path.write_text('[keyboard_shortcuts]\nnew_thread=["Ctrl+T"]\n')
            with self.assertRaisesRegex(RuntimeError,'unavailable'):
                scenario.terminal_shortcut(root)

    def test_output_probe_uses_the_issued_shell_syntax_and_refuses_unknown_programs(self):
        scenario=self.module()
        for program,variable in (('/usr/bin/fish','$fish_pid'),('/bin/bash','$$'),('/bin/sh','$$')):
            probe=scenario.terminal_probe_command({'launch':{'program':program}},'TOKEN','/var/tmp/private/output.txt')
            self.assertEqual(probe['pid_variable'],variable)
            self.assertIn(f'"{variable}"',probe['command'])
            self.assertNotIn('\n',probe['command'])
        with self.assertRaisesRegex(RuntimeError,'unsupported'):
            scenario.terminal_probe_command({'launch':{'program':'/usr/bin/unknown-shell'}},'TOKEN','/var/tmp/private/output.txt')

    def test_native_probe_submits_the_same_command_with_a_separate_return(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-input-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            rehearsal=scenario.Rehearsal(root,str(SCRIPT))
            receipt=root/'typed-output.txt'
            probe=scenario.terminal_probe_command({'launch':{'program':'/bin/fish'}},'TOKEN',receipt)
            evidence={'events':[]}
            saved=[]
            actions=[]
            def call(*args,**kwargs):
                if args[0]=='drive':
                    actions.append(args)
                    self.assertEqual(saved[-1]['typed_command'],probe['command'])
                    if args==('drive','key','Return'):
                        receipt.write_text('TOKEN pid=123\n')
                return 0,''
            with patch.object(rehearsal,'call',side_effect=call), \
                    patch.object(rehearsal,'cli',return_value=(0,{'data':{}})), \
                    patch.object(rehearsal,'private_processes',return_value={'processes':[]}):
                result=rehearsal.type_terminal_probe({'terminal_id':'issued'},probe,'TOKEN',receipt,
                    evidence,lambda:saved.append(copy.deepcopy(evidence)))
            self.assertEqual(actions,[('drive','type',probe['command']),('drive','key','Return')])
            self.assertEqual(result,('TOKEN pid=123',123))
            self.assertIn('before-type',saved[-1])
            self.assertEqual([event['event'] for event in evidence['events']],
                ['native_terminal_text_requested','native_terminal_text_completed',
                 'native_terminal_return_requested','native_terminal_return_completed'])

    def test_input_process_diagnostics_discard_fields_if_pid_is_reused(self):
        scenario=self.module()
        original='123 (fish) '+' '.join(['0']*19+['456'])
        reused='123 (other) '+' '.join(['0']*19+['789'])
        process={'pid':123,'start_ticks':456}
        with patch.object(Path,'read_text',side_effect=[original,'wait_woken','read',original]):
            self.assertEqual(scenario.terminal_process_input_state(process),
                {'state':'same_process','wchan':'wait_woken','syscall':'read'})
        with patch.object(Path,'read_text',side_effect=[original,'unrelated_wait','other_syscall',reused]):
            self.assertEqual(scenario.terminal_process_input_state(process),{'state':'ended_or_reused'})
        with patch.object(Path,'read_text',side_effect=FileNotFoundError('exited')):
            self.assertEqual(scenario.terminal_process_input_state(process)['state'],'unavailable')

    def test_native_probe_failure_preserves_command_and_exact_terminal_evidence(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-input-failure-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            rehearsal=scenario.Rehearsal(root,str(SCRIPT))
            receipt=root/'typed-output.txt'
            probe=scenario.terminal_probe_command({'launch':{'program':'/bin/fish'}},'TOKEN',receipt)
            evidence={'events':[]}
            saved=[]
            def call(*args,**kwargs):
                if args==('drive','key','Return'):
                    raise RuntimeError('native Return failed')
                return 0,''
            with patch.object(rehearsal,'call',side_effect=call), \
                    patch.object(rehearsal,'cli',return_value=(0,{'exact_terminal':'issued'})) as cli, \
                    patch.object(rehearsal,'private_processes',return_value={'processes':[]}):
                with self.assertRaisesRegex(RuntimeError,'native Return failed'):
                    rehearsal.type_terminal_probe({'terminal_id':'issued'},probe,'TOKEN',receipt,
                        evidence,lambda:saved.append(copy.deepcopy(evidence)))
            failure=saved[-1]
            self.assertEqual(failure['typed_command'],probe['command'])
            self.assertIn('native Return failed',failure['input_failure'])
            self.assertEqual(failure['input-failed']['show']['value'],{'exact_terminal':'issued'})
            self.assertFalse(failure['input-failed']['receipt_exists'])
            cli.assert_any_call('--no-start','terminal','snapshot','issued',check=False)
            cli.assert_any_call('--no-start','terminal','show','issued',check=False)

    def test_successful_native_input_without_shell_output_still_fails_with_evidence(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-input-no-output-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            rehearsal=scenario.Rehearsal(root,str(SCRIPT))
            receipt=root/'typed-output.txt'
            probe=scenario.terminal_probe_command({'launch':{'program':'/bin/fish'}},'TOKEN',receipt)
            evidence={'events':[]}
            saved=[]
            with patch.object(rehearsal,'call',return_value=(0,'')), \
                    patch.object(rehearsal,'cli',return_value=(0,{'data':{}})), \
                    patch.object(rehearsal,'private_processes',return_value={'processes':[]}), \
                    patch.object(scenario.time,'monotonic',side_effect=[0,1,2,3,4,20]):
                with self.assertRaisesRegex(RuntimeError,'did not execute'):
                    rehearsal.type_terminal_probe({'terminal_id':'issued'},probe,'TOKEN',receipt,
                        evidence,lambda:saved.append(copy.deepcopy(evidence)))
            self.assertFalse(saved[-1]['input-failed']['receipt_exists'])
            self.assertIn('did not execute',saved[-1]['input_failure'])

    def test_terminal_card_is_bound_through_normalized_recipe_and_live_proof(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-action-card-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            database=root/'home/.local/share/cagents/sessions.sqlite3'
            database.parent.mkdir(parents=True)
            recipe={'program':'/bin/bash'}
            continuity={'live':{'host_session_id':'new','boot_id':'boot','host_incarnation':'new'}}
            with closing(sqlite3.connect(database)) as connection, connection:
                connection.executescript('CREATE TABLE cards(card_id TEXT,workspace_id TEXT,kind_tag TEXT,existence_json TEXT);'
                    'CREATE TABLE workspaces(workspace_id TEXT,focused_card_id TEXT);'
                    'CREATE TABLE terminal_recipes(card_id TEXT,terminal_id TEXT,recipe_json TEXT,continuity_json TEXT);')
                connection.execute('INSERT INTO cards VALUES(?,?,?,?)',['card','workspace','terminal',json.dumps('open')])
                connection.execute('INSERT INTO workspaces VALUES(?,?)',['workspace','card'])
                connection.execute('INSERT INTO terminal_recipes VALUES(?,?,?,?)',['card','terminal',json.dumps(recipe),json.dumps(continuity)])
            cards=scenario.terminal_cards(root)
            self.assertEqual(len(cards),1)
            self.assertEqual((cards[0]['card'],cards[0]['terminal_id'],cards[0]['focused']),('card','terminal',True))
            self.assertEqual(cards[0]['recipe'],recipe)
            self.assertEqual(cards[0]['continuity'],continuity)

    def test_only_new_terminal_flags_require_the_complete_healthy_restore_flow(self):
        scenario=self.module()
        base=['script','/var/tmp/unused',str(SCRIPT),'run','--old-dir','old','--old-version','old',
              '--old-installer','old/install.sh','--new-dir','new','--new-version','new','--new-installer','new/install.sh']
        for flags in (['--new-terminal-after-restore'],['--expect-terminal-restart-failure']):
            with self.subTest(flags=flags),patch.object(sys,'argv',base+flags),patch('sys.stderr',new=io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    scenario.main()
                self.assertEqual(error.exception.code,2)

    def test_ended_original_child_is_allowed_only_after_the_deliberate_stop(self):
        with tempfile.TemporaryDirectory(prefix='ru-action-ended-child-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'child.pid').write_text(str(int(Path('/proc/sys/kernel/pid_max').read_text())+1))
            strict=records.private_process_snapshot(root)
            self.assertTrue(any('child.pid' in error for error in strict['errors']))
            after_stop=records.private_process_snapshot(root,after_intentional_stop=True)
            self.assertEqual(after_stop['errors'],[])
            self.assertIs(after_stop['after_intentional_stop'],True)
            errors=[]
            records.processes(root,errors)
            self.assertTrue(any('child.pid' in error for error in errors))


class ExistingOnlyReopen(unittest.TestCase):
    def module(self):
        spec=importlib.util.spec_from_file_location('existing_only_rehearsal',REPOSITORY/'scripts/rehearse_update_run.py')
        scenario=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        return scenario

    def samples(self):
        root=Path('/var/tmp/private-reopen')
        version=root/'home/.local/share/cagents-install/versions/new'
        def process(pid,image,argv,**fields):
            return {'pid':pid,'start_ticks':pid+1000,'executable':image,'argv':argv,**fields}
        before={'root':str(root),'errors':[],'serving':{'host_session_id':'serving','boot_id':'boot','host_incarnation':'one'},
            'processes':[
                process(1,str(version/'bin/cagentsd'),[str(version/'bin/cagentsd')]),
                process(2,str(version/'bin/cagents-ui'),[str(version/'bin/cagents-ui')]),
                process(3,str(version/'bin/cagents-ui'),[str(version/'bin/cagents-ui'),'--window','second']),
                process(4,'/usr/bin/sh',['sh',str(root/'bin/claude')]),
                process(5,'/usr/bin/python3',['python3',str(root/'libexec/codex/rehearsal-codex.py'),'app-server','--listen','unix:///private/control.sock']),
                process(6,'/usr/bin/sleep',['sleep','86400'],role='long-lived-child'),
            ]}
        after=copy.deepcopy(before)
        for row in after['processes'][1:3]:
            row['pid']+=10;row['start_ticks']+=10;row['argv'].append('--restore-existing-only')
        activity={'claude_chat_launches':1,'codex_chat_launches':1,'codex_thread_starts':1,'codex_turn_starts':1}
        return before,after,activity,version

    def test_actual_new_ui_policy_preserves_serving_owners(self):
        scenario=self.module()
        before,after,activity,version=self.samples()
        result=scenario.existing_only_contract(before,after,activity,activity,version)
        self.assertEqual(result['ui_after'],[(12,1012),(13,1013)])
        self.assertEqual(result['daemon_processes'],[(1,1001)])
        self.assertEqual(result['provider_processes'],{'claude':[(4,1004)],'codex':[(5,1005)]})
        self.assertEqual(result['terminal_children'],[(6,1006)])

    def test_reopen_rejects_hidden_turn_replay_provider_restart_or_ordinary_ui(self):
        scenario=self.module()
        mutations={
            'same-process-turn-replay':lambda a,c:c.update(codex_turn_starts=2),
            'extra-provider-start':lambda a,c:c.update(claude_chat_launches=2),
            'daemon-owner-changed':lambda a,c:a['serving'].update(host_incarnation='foreign'),
            'daemon-process-replaced':lambda a,c:a['processes'][0].update(pid=101),
            'provider-process-replaced':lambda a,c:a['processes'][3].update(pid=104),
            'child-pid-reused':lambda a,c:a['processes'][5].update(start_ticks=2000),
            'ordinary-ui-focused':lambda a,c:a['processes'][1]['argv'].remove('--restore-existing-only'),
            'old-ui-not-replaced':lambda a,c:a['processes'][1].update(pid=2,start_ticks=1002),
            'wrong-kernel-ui-image':lambda a,c:a['processes'][1].update(executable='/unrelated/cagents-ui'),
        }
        for name,change in mutations.items():
            with self.subTest(name=name):
                before,after,activity,version=self.samples()
                current=copy.deepcopy(activity);change(after,current)
                with self.assertRaises(RuntimeError):
                    scenario.existing_only_contract(before,after,activity,current,version)

    def test_launch_counters_distinguish_probes_from_conversation_resume(self):
        scenario=self.module()
        with tempfile.TemporaryDirectory(prefix='ru-provider-counts-', dir="/var/tmp") as temporary:
            root=Path(temporary)
            (root/'home/.claude').mkdir(parents=True);(root/'logs').mkdir()
            (root/'home/.claude/fixture-launches').write_text('new\nresumed-thread\n')
            history=root/'home/.claude/projects/project/session.jsonl'
            history.parent.mkdir(parents=True)
            rows=[{'type':'user','message':{'content':'first prompt'}},
                  {'type':'user','message':{'content':[{'type':'text','text':'second prompt'}]}},
                  {'type':'user','message':{'content':[{'type':'tool_result','content':'tool output'}]}},
                  {'type':'user','isMeta':True,'message':{'content':'metadata'}},
                  {'type':'user','origin':{'kind':'task-notification'},'message':{'content':'background'}}]
            history.write_text(''.join(json.dumps(row)+'\n' for row in rows))
            events=[
                {'event':'launch','pid':1,'argv':['app-server','--listen','unix:///conversation/control.sock']},
                {'event':'request','pid':1,'method':'thread/start'},
                {'event':'request','pid':1,'method':'turn/start'},
                {'event':'launch','pid':2,'argv':['app-server']},
                {'event':'probe-request','pid':2,'method':'account/read'},
                {'event':'launch','pid':3,'argv':['app-server']},
                {'event':'probe-request','pid':3,'method':'thread/resume'},
            ]
            path=root/'logs/codex-provider.jsonl'
            path.write_text(''.join(json.dumps(event)+'\n' for event in events))
            expected={'claude_chat_launches':2,'claude_user_prompts':2,'codex_chat_launches':2,'codex_thread_starts':1,'codex_turn_starts':1}
            self.assertEqual(scenario.provider_activity(root),expected)
            with path.open('a') as stream:
                stream.write(json.dumps({'event':'launch','pid':4,'argv':['app-server']})+'\n')
                stream.write(json.dumps({'event':'probe-request','pid':4,'method':'model/list'})+'\n')
            self.assertEqual(scenario.provider_activity(root),expected)
            with history.open('a') as stream:
                stream.write(json.dumps(rows[0])+'\n')
            self.assertEqual(scenario.provider_activity(root)['claude_user_prompts'],3)

    def test_option_refuses_failure_or_missing_codex_before_actions(self):
        with tempfile.TemporaryDirectory(prefix='ru-policy-args-', dir="/var/tmp") as temporary:
            root=Path(temporary)/'absent'
            command=[sys.executable,str(REPOSITORY/'scripts/rehearse_update_run.py'),str(root),str(SCRIPT),'run',
                     '--old-dir','/unused','--old-version','old','--old-installer','/unused/install.sh',
                     '--new-dir','/unused','--new-version','new','--new-installer','/unused/install.sh',
                     '--reopen-existing-only']
            for option in (['--fail-new-daemon'],['--no-codex'],['--ceditor','/unused']):
                result=subprocess.run([*command,*option],capture_output=True,text=True)
                self.assertEqual(result.returncode,2,result.stdout+result.stderr)
                self.assertIn('requires a healthy update',result.stderr)
                self.assertFalse(root.exists())


class Pty(unittest.TestCase):
    def run_peer(self, body, *options, **kwargs):
        command = [sys.executable, str(REPOSITORY / "scripts/rehearse_update_pty.py"),
                   *options, "--", sys.executable, "-c", body]
        # Outlasts a helper given --timeout HANG_GUARD, so the helper's own
        # deadline, which also ends the peer, reports a hang first.
        return subprocess.run(command, capture_output=True, text=True, timeout=2 * HANG_GUARD, **kwargs)

    def test_waits_for_split_prompt_and_answers_each_prompt_on_controlling_tty(self):
        result = self.run_peer(
            "import os,sys,time; "
            "assert sys.stdin.isatty(); "
            "tty=open('/dev/tty','r'); "
            "sys.stdout.write('Proceed with this update? [y/'); sys.stdout.flush(); "
            "time.sleep(.1); sys.stdout.write('N] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "sys.stdout.write('End them and continue? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "print('both confirmations received')", "--answer", "yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("[rehearsal prompt="), 2)
        self.assertIn("both confirmations received", result.stdout)

    def test_a_settled_answer_goes_to_the_last_prompt_shown(self):
        result = self.run_peer(
            "import sys,time; "
            "tty=open('/dev/tty','r'); "
            "sys.stdout.write('Update now? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "sys.stdout.write('Type \"stop\" to stop these and update. Anything else cancels.\\n'); sys.stdout.flush(); "
            "time.sleep(.1); sys.stdout.write('Update now? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "print('the last prompt was answered')", "--answer", "yes", "--settle", "1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("[rehearsal prompt="), 2)
        self.assertIn("the last prompt was answered", result.stdout)

    def test_answers_the_working_choice_and_the_stop_list_separately(self):
        result = self.run_peer(
            "import sys; "
            "tty=open('/dev/tty','r'); "
            "sys.stdout.write('Update now? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "sys.stdout.write('Enter: update when they finish   i: interrupt them now   n: cancel\\n'); sys.stdout.flush(); "
            "assert tty.readline() == '\\n'; "
            "sys.stdout.write('Type \"stop\" to stop these and update. Anything else cancels.\\n'); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'stop'; "
            "print('all three answered')", "--answer", "yes", "--stop", "stop")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("[rehearsal prompt="), 3)
        self.assertIn("all three answered", result.stdout)

    def test_idle_stop_review_uses_ordinary_consent_before_typed_stop(self):
        for answer in ('yes', 'no'):
            with self.subTest(answer=answer):
                result = self.run_peer(
                    "import sys,time; tty=open('/dev/tty','r'); "
                    "sys.stdout.write('Enter: review what stops'); sys.stdout.flush(); "
                    "time.sleep(.05); sys.stdout.write('   n: cancel\\n'); sys.stdout.flush(); "
                    f"assert tty.readline().strip() == {answer!r}; "
                    + ("sys.stdout.write('Type \\\"stop\\\" to stop these and update. Anything else cancels.\\n'); "
                       "sys.stdout.flush(); assert tty.readline().strip() == 'stop'; " if answer == 'yes' else '')
                    + "print('idle review answered')", '--answer', answer, '--working', 'i', '--stop', 'stop', '--timeout', str(HANG_GUARD))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout.count('[rehearsal prompt='), 2 if answer == 'yes' else 1)
                self.assertIn('idle review answered', result.stdout)

    def test_stop_list_is_cancelled_unless_asked(self):
        result = self.run_peer(
            "import sys; tty=open('/dev/tty','r'); "
            "sys.stdout.write('Type \"stop\" to stop these and update. Anything else cancels.\\n'); sys.stdout.flush(); "
            "raise SystemExit(0 if tty.readline() == '\\n' else 3)", "--answer", "yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_child_exit_status_is_preserved(self):
        result = self.run_peer("raise SystemExit(7)")
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)

    def test_timeout_allows_peer_to_finish_sigterm_handler_before_pty_closes(self):
        with tempfile.TemporaryDirectory(prefix="ru-pty-", dir="/var/tmp") as temporary:
            marker = Path(temporary) / "terminated"
            # The peer starts with SIGTERM blocked and unblocks it once its
            # handler exists, so a slow interpreter start cannot let the .3 s
            # deadline's SIGTERM kill it before the handler is installed.
            result = self.run_peer(
                "import signal,time,pathlib; "
                f"signal.signal(signal.SIGTERM, lambda *_: (time.sleep(.1), pathlib.Path({str(marker)!r}).write_text('done'), exit(0))); "
                "signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM}); "
                "print('ready',flush=True); time.sleep(30)", "--timeout", ".3",
                preexec_fn=lambda: signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM}))
            self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
            self.assertEqual(marker.read_text(), "done")

    def test_timeout_kills_peer_that_ignores_sigterm(self):
        result = self.run_peer("import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); signal.signal(signal.SIGHUP, signal.SIG_IGN); time.sleep(30)",
                               "--timeout", ".2")
        self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
        self.assertIn("exceeded PTY timeout", result.stdout)


class Arguments(unittest.TestCase):
    def test_inherited_authority_is_refused_before_any_action(self):
        for name in AUTHORITY:
            with self.subTest(name=name):
                result = subprocess.run([str(SCRIPT), "--root", "/var/tmp/should-not-create", "init"],
                                        env={**os.environ, name: "fixture-authority"},
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 77)
                self.assertIn("inherited agent authority was not modified", result.stderr)

    def test_help_is_available_with_inherited_authority(self):
        for arguments in (["-h"], ["--help"], ["--root", "/var/tmp/unused", "--help"],
                          ["--root", "/var/tmp/unused", "run", "--help"]):
            result = subprocess.run([str(SCRIPT), *arguments],
                                    env={**os.environ, AUTHORITY[0]: "fixture-authority"},
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("usage:", result.stdout.lower())

    @unittest.skipIf(any(name in os.environ for name in AUTHORITY),
                     "stop is tested in a genuine user shell; never strip authority")
    def test_stop_restores_only_its_private_preservation_fault(self):
        require_user_manager(self)
        for fault in ("marker", "interrupted-rename", "unrelated-file", "unrelated-symlink"):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory(prefix="ru-stop-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                (root / ".rehearse-update").write_text(str(root)+"\n")
                (root / ".cagents-fixture-root").touch()
                saved = root / "rt/cagents/holders.rehearsal-saved"
                saved.mkdir(parents=True)
                (saved / "private.json").write_text("private registry bytes")
                holders = saved.with_name("holders")
                if fault == "marker":
                    holders.write_text("rehearse-update: preservation unavailable\n")
                elif fault == "unrelated-file":
                    holders.write_text("unrelated file; preserve me")
                elif fault == "unrelated-symlink":
                    (root / "unrelated-target").write_text("unrelated file; preserve me")
                    holders.symlink_to(root / "unrelated-target")
                result = subprocess.run([str(SCRIPT), "--root", str(root), "stop"],
                                        capture_output=True, text=True, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 1 if fault.startswith("unrelated-") else 0,
                                 result.stdout + result.stderr)
                if fault.startswith("unrelated-"):
                    if fault == "unrelated-symlink":
                        self.assertTrue(holders.is_symlink())
                    self.assertEqual(holders.read_text(), "unrelated file; preserve me")
                    self.assertEqual((saved / "private.json").read_text(), "private registry bytes")
                else:
                    self.assertTrue(holders.is_dir(), result.stdout + result.stderr)
                    self.assertFalse(saved.exists())
                    self.assertEqual((holders / "private.json").read_text(), "private registry bytes")

    @unittest.skipIf(any(name in os.environ for name in AUTHORITY),
                     "argument parsing is tested in a genuine user shell; never strip authority")
    def test_argument_checks(self):
        for arguments in (["--root", "/" + "x" * 41, "init"],
                          ["--root", "/var/tmp/bad space", "init"],
                          ["--root", "/var/tmp/nonexistent-rehearsal", "unknown"],
                          ["--root", "/home/rehearsal", "init"],
                          ["--root", "/dev/shm", "init"]):
            with self.subTest(arguments=arguments):
                result = subprocess.run([str(SCRIPT), *arguments], capture_output=True, text=True)
                self.assertEqual(result.returncode, 2)


@unittest.skipIf(any(name in os.environ for name in AUTHORITY),
                 "harness actions require a genuine user shell; never strip authority")
class PrivateRoot(unittest.TestCase):
    def setUp(self):
        # A sandbox that masks .git in /var/tmp leaves an empty /var/tmp/.git,
        # which init rightly refuses; REHEARSE_UPDATE_TEST_PARENT=/dev/shm moves the roots.
        parent = os.environ.get("REHEARSE_UPDATE_TEST_PARENT", "/var/tmp")
        self.temporary = tempfile.TemporaryDirectory(prefix="ru-contract-", dir=parent)
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def call(self, *args, **kwargs):
        return subprocess.run([str(SCRIPT), "--root", str(self.root), *args],
                              capture_output=True, text=True, timeout=HANG_GUARD, **kwargs)

    def test_init_skips_empty_git_ancestors_and_refuses_gitfiles(self):
        marker = self.root / ".git"
        marker.mkdir()
        initial = self.root / "first"
        initialized = subprocess.run(
            [str(SCRIPT), "--root", str(initial), "init"],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(initialized.returncode, 0, initialized.stderr)
        self.assertTrue((initial / ".rehearse-update").is_file())

        marker.rmdir()
        marker.write_text("gitdir: /elsewhere/worktrees/rehearsal\n")
        second = self.root / "second"
        refused = subprocess.run(
            [str(SCRIPT), "--root", str(second), "init"],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn(f"root must be outside Git ancestry; found {marker}", refused.stderr)
        self.assertFalse(second.exists())

    def test_counted_daemon_stop_is_private_and_leaves_other_private_processes_alive(self):
        self.assertEqual(self.call('init').returncode,0)
        prefix=self.root/'home/.local/share/cagents-install'
        cli=prefix/'versions/new/bin/cagents';cli.parent.mkdir(parents=True)
        cli.write_text('''#!/usr/bin/python3
import json,os,sys
from pathlib import Path
args=sys.argv[1:]
if args==['--no-start','daemon','preflight']:
 print('fixture-private-counted-capability')
elif args==['--no-start','--json','daemon','stop','--confirm','fixture-private-counted-capability']:
 Path(os.environ['CAGENTS_REHEARSAL_ROOT'],'logs','stop-only.json').write_text(json.dumps({'home':os.environ['HOME']}))
 print(json.dumps({'ok':True,'data':{'stopped':True}}))
else:sys.exit(2)
''')
        cli.chmod(0o755)
        (prefix/'current').symlink_to('versions/new')
        launcher=self.root/'home/.local/bin/cagents';launcher.symlink_to(prefix/'current/bin/cagents')
        peer=subprocess.Popen(['sleep',HELPER_LIFETIME],env={**os.environ,'HOME':str(self.root/'home')})
        try:
            result=self.call('stop-daemon')
            self.assertEqual(result.returncode,0,result.stdout+result.stderr)
            self.assertNotIn('fixture-private-counted-capability',result.stdout+result.stderr)
            self.assertIsNone(peer.poll())
            self.assertEqual(json.loads((self.root/'logs/stop-only.json').read_text())['home'],str(self.root/'home'))
            launcher.unlink();launcher.symlink_to('/usr/bin/false')
            refused=self.call('stop-daemon')
            self.assertEqual(refused.returncode,2)
            self.assertIn('installed CLI',refused.stderr)
        finally:
            peer.terminate();peer.wait(timeout=HANG_GUARD)

    def test_init_records_root_and_cleanup_refuses_mismatched_or_symlink_marker(self):
        result = self.call("init")
        self.assertEqual(result.returncode, 0, result.stderr)
        marker = self.root / ".rehearse-update"
        self.assertEqual(marker.read_text(), str(self.root)+"\n")
        self.assertTrue((self.root / ".cagents-fixture-root").is_file())
        for kind in ("mismatch", "symlink"):
            with self.subTest(kind=kind):
                marker.unlink()
                if kind == "mismatch":
                    marker.write_text("/var/tmp/somewhere-else\n")
                else:
                    target = self.root / "other-marker"
                    target.write_text(str(self.root)+"\n")
                    marker.symlink_to(target)
                result = self.call("cleanup")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("matching root marker", result.stderr)
                self.assertTrue(self.root.exists())

    def test_an_existing_rehearsal_gains_the_shared_fixture_marker(self):
        self.assertEqual(self.call("init").returncode, 0)
        marker = self.root / ".cagents-fixture-root"
        marker.unlink()
        result = self.call("env", "test", "-f", str(marker))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(marker.is_file())

    def test_reinitializing_refuses_a_curl_wrapper_linked_outside_the_fixture(self):
        self.assertEqual(self.call("init").returncode, 0)
        with tempfile.TemporaryDirectory(prefix="rehearsal-account-", dir="/var/tmp") as outside:
            account = Path(outside) / "account.json"
            account.write_text("invented account")
            curl = self.root / "bin/curl"
            curl.unlink()
            curl.symlink_to(account)
            result = self.call("init")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("fixture-home: refusing", result.stderr)
            self.assertEqual(account.read_text(), "invented account")

    def test_update_refuses_existing_noncurrent_version(self):
        self.assertEqual(self.call("init").returncode, 0)
        prefix = self.root / "home/.local/share/cagents-install"
        for version in ("old", "new"):
            (prefix / "versions" / version).mkdir(parents=True)
        (prefix / "current").symlink_to("versions/old")
        result = self.call("update", "/missing", "new", "/missing/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exists but is not current; remove it to reinstall", result.stderr)
        self.assertEqual((prefix / "current").readlink(), Path("versions/old"))
        (prefix / "current").unlink()
        (prefix / "current").symlink_to("versions/new")
        result = self.call("update", "/missing", "new", "/missing/install.sh")
        self.assertIn("already current; skipping staging", result.stdout)
        self.assertNotIn("exists but is not current", result.stderr)

    def feed(self, version="2.0.0"):
        """A file feed serving VERSION's archive, as scripts/release feed lays it out."""
        # `ROOT/feed` is where the harness records the feed it serves.
        feed = self.root / "releases"
        (feed / "latest/download").mkdir(parents=True)
        (feed / "latest/download/release-metadata.json").write_text('{"version":"%s"}' % version)
        release = feed / f"download/v{version}"
        release.mkdir(parents=True)
        name = f"cagents-{version}-x86_64-unknown-linux-gnu.tar.gz"
        (release / name).write_bytes(b"archive")
        (release / "SHA256SUMS").write_text(f"{'0' * 64}  {name}\n{'1' * 64}  install.sh\n")
        self.assertEqual(self.call("feed", str(feed)).returncode, 0)
        return feed, name

    def test_feed_refuses_a_release_whose_checksums_omit_the_installer(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed()
        sums = feed / "download/v2.0.0/SHA256SUMS"
        sums.write_text(sums.read_text().splitlines()[0] + "\n")
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("does not cover install.sh", refused.stderr)
        # Only the release the feed offers matters; an older archive-only one is fine.
        (feed / "latest/download/release-metadata.json").write_text('{"version":"3.0.0"}')
        (feed / "download/v3.0.0").mkdir()
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("latest release 3.0.0 has no SHA256SUMS", refused.stderr)
        (feed / "download/v3.0.0/SHA256SUMS").write_text(f"{'1' * 64}  install.sh\n")
        self.assertEqual(self.call("feed", str(feed)).returncode, 0)

    def test_feed_offers_the_generation_2_release_over_the_bridge_release(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed("0.2.4")
        # After 0.2.4 the old name keeps 0.2.4's metadata for 0.2.3; the
        # release the feed offers is the one release-metadata-2.json names.
        (feed / "latest/download/release-metadata-2.json").write_text('{"version":"0.2.5"}')
        (feed / "download/v0.2.5").mkdir()
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("latest release 0.2.5 has no SHA256SUMS", refused.stderr)

    def test_feed_answers_a_published_builds_github_requests_from_the_feed(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, name = self.feed()
        curl = self.root / "bin/curl"
        github = "https://github.com/CarsonBurke/cagents/releases"
        # The exact request a published build's updater makes.
        published = ["--disable", "--silent", "--fail", "--location", "--max-redirs", "10",
                     "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30",
                     "--user-agent", "cagents-updater", "--max-filesize", "1000", "--"]
        fetched = subprocess.run([curl, *published, f"{github}/latest/download/release-metadata.json"],
                                 capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, '{"version":"2.0.0"}'), fetched.stderr)
        fetched = subprocess.run([curl, *published, f"{github}/download/v2.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, b"archive"))
        # A missing asset reads as GitHub's 404, which the updater treats as absent.
        missing = subprocess.run([curl, *published, f"{github}/download/v9.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual(missing.returncode, 22)
        local = [argument if argument != "=https" else "=file" for argument in published]
        fetched = subprocess.run([curl, *local, f"file://{feed}/download/v2.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, b"archive"))
        for url in ("https://github.com/someone/else/releases/x", "https://example.com/x",
                    f"{github}/download/../../etc/passwd", "file:///etc/passwd",
                    # curl decodes these in a file path, which would leave the feed.
                    f"{github}/download/%2e%2e/%2e%2e/etc/passwd", f"file://{feed}/%2e%2e/x",
                    f"{github}/download/v2.0.0/{name}?x=1", f"{github}/download/v2.0.0/{name}#x"):
            with self.subTest(url=url):
                refused = subprocess.run([curl, *published, url], capture_output=True, text=True,
                                         timeout=HANG_GUARD)
                self.assertEqual(refused.returncode, 7, refused.stderr)

    def test_a_proxy_and_its_certificates_last_until_another_feed_is_named(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed()
        web = self.root / "web"
        self.assertEqual(self.call("feed", str(feed), "http://127.0.0.1:9").returncode, 2)
        self.assertFalse(web.exists())
        for *other, name in ((str(feed), "a directory alone"), ("--github", "GitHub itself")):
            with self.subTest(then=name):
                self.assertEqual(self.call("feed", str(feed), "http://127.0.0.1:9", "/certificates.pem").returncode, 0)
                self.assertEqual(web.read_text(), "http://127.0.0.1:9\n/certificates.pem\n")
                self.assertEqual(self.call("feed", *other).returncode, 0)
                self.assertFalse(web.exists())

    def test_in_app_update_runs_the_installed_builds_upgrade_to_the_feeds_release(self):
        self.assertEqual(self.call("init").returncode, 0)
        prefix = self.root / "home/.local/share/cagents-install"
        cli = prefix / "versions/1.0.0/bin/cagents"
        cli.parent.mkdir(parents=True)
        cli.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >"$CAGENTS_REHEARSAL_ROOT/logs/upgrade-argv"\n')
        cli.chmod(0o755)
        (prefix / "current").symlink_to("versions/1.0.0")
        (self.root / "home/.local/bin/cagents").symlink_to(prefix / "current/bin/cagents")
        archives = self.root / "archives"
        archives.mkdir()
        refused = self.call("update", str(archives), "2.0.0", "/missing/install.sh", "--in-app")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("run feed DIR first", refused.stderr)
        feed, name = self.feed()
        (archives / name).write_bytes(b"another archive")
        refused = self.call("update", str(archives), "2.0.0", "/missing/install.sh", "--in-app")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("serves a different", refused.stderr)
        (archives / name).write_bytes(b"archive")
        for extra, reason in ((["--use-staged"], "cannot combine"), (["--fail-new-daemon"], "cannot combine"),
                              (["--version", "3.0.0"], "already selects VERSION")):
            with self.subTest(extra=extra):
                refused = self.call("update", str(archives), "2.0.0", "/missing/install.sh", "--in-app", *extra)
                self.assertEqual(refused.returncode, 2, refused.stderr)
                self.assertIn(reason, refused.stderr)
        (prefix / "versions/2.0.0").symlink_to("missing")
        refused = self.call("update", str(archives), "2.0.0", "/missing/install.sh", "--in-app")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("the in-app update installs it", refused.stderr)
        (prefix / "versions/2.0.0").unlink()
        result = self.call("update", str(archives), "2.0.0", "/missing/install.sh", "--in-app", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.root / "logs/upgrade-argv").read_text(), "daemon upgrade --version 2.0.0 --yes\n")
        self.assertFalse((prefix / "versions/2.0.0").exists(), "the in-app update stages nothing itself")

    def test_existing_only_launch_executes_the_ui_directly_with_private_environment(self):
        self.assertEqual(self.call('init').returncode,0)
        desktop=self.root/'desktop'
        (desktop/'home').mkdir(parents=True)
        (desktop/'pid').write_text(str(os.getpid()))
        (desktop/'ready').touch()
        (desktop/'app-env').write_text('WAYLAND_DISPLAY=fixture-wayland\n'
                                      f'NIRI_SOCKET={desktop}/rt/niri.sock\n')
        prefix=self.root/'home/.local/share/cagents-install'
        binary=prefix/'versions/new/bin/cagents-ui'
        binary.parent.mkdir(parents=True)
        output=self.root/'ui-launch.json'
        binary.write_text('#!/usr/bin/python3\nimport json,os,pathlib,sys\n'
            f'pathlib.Path({str(output)!r}).write_text(json.dumps({{"argv":sys.argv[1:],"home":os.environ["HOME"],"secret":os.environ.get("PRIVATE_SECRET")}}))\n')
        binary.chmod(0o755)
        (prefix/'current').symlink_to('versions/new')
        cli=self.root/'home/.local/bin/cagents'
        cli.write_text('#!/bin/sh\nexit 91\n');cli.chmod(0o755)
        result=self.call('launch','--restore-existing-only','second',
            env={**os.environ,'PRIVATE_SECRET':'must-not-pass'})
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        deadline=time.monotonic()+HANG_GUARD
        log=self.root/'logs/ui-second.log'
        while not output.exists():
            if log.is_file():
                self.assertEqual(log.read_text(),'')
            self.assertLess(time.monotonic(),deadline)
            time.sleep(.01)
        value=json.loads(output.read_text())
        self.assertEqual(value,{'argv':['--restore-existing-only','--window','second'],
                                'home':str(self.root/'home'),'secret':None})

    def test_desktop_waiting_for_lock_exits_on_stop_without_starting_compositor(self):
        self.assertEqual(self.call("init").returncode, 0)
        desktop = self.root / "desktop"
        desktop.mkdir()
        with (self.root / "native.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with (self.root / "waiter.log").open("w") as output:
                peer = subprocess.Popen([str(SCRIPT), "--root", str(self.root), "__desktop", "60"],
                                        env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_LOCK": str(self.root / "native.lock")},
                                        stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
                try:
                    deadline = time.monotonic()+HANG_GUARD
                    while "waiting for the native lock" not in (self.root / "waiter.log").read_text():
                        self.assertIsNone(peer.poll())
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(.05)
                    (desktop / "stop").touch()
                    self.assertEqual(peer.wait(timeout=HANG_GUARD), 0)
                    self.assertFalse((self.root / "logs/kwin.log").exists())
                finally:
                    if peer.poll() is None:
                        os.killpg(peer.pid, signal.SIGKILL)
                        peer.wait()

    def test_stop_reports_surviving_attributed_scope_without_stopping_other_members(self):
        require_user_manager(self)
        self.assertEqual(self.call("init").returncode, 0)
        unit = self.root.name+".scope"
        # The wrapper and second child retain the real environment. Only the
        # first child's HOME attributes this scope to the private root.
        body = (f'env HOME="$1/home" sleep {HELPER_LIFETIME} & echo $! >"$1/private.pid"; '
                f'sleep {HELPER_LIFETIME} & echo $! >"$1/unrelated.pid"; wait')
        peer = subprocess.Popen(["systemd-run", "--user", "--scope", "--unit="+unit,
                                 "bash", "-c", body, "bash", str(self.root)],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                start_new_session=True)
        try:
            deadline = time.monotonic()+HANG_GUARD
            while not (self.root / "unrelated.pid").exists():
                if peer.poll() is not None:
                    self.fail("scope fixture failed: "+peer.communicate()[1])
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)
            unrelated = int((self.root / "unrelated.pid").read_text())
            result = self.call("stop")
            self.assertNotEqual(result.returncode, 0, result.stdout+result.stderr)
            self.assertIn("attributed scopes still running:\n"+unit, result.stderr)
            os.kill(unrelated, 0)
        finally:
            # This test created the whole group, unlike stop's attributed PID
            # cleanup. End it here even when an assertion failed.
            try:
                os.killpg(peer.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            peer.communicate(timeout=HANG_GUARD)

    def test_drive_and_app_receive_only_their_private_environments(self):
        self.assertEqual(self.call("init").returncode, 0)
        desktop = self.root / "desktop"
        (desktop / "home").mkdir(parents=True)
        (desktop / "pid").write_text(str(os.getpid()))
        (desktop / "ready").touch()
        (desktop / "env").write_text("WAYLAND_DISPLAY=fixture-wayland\n"
                                     "DBUS_SESSION_BUS_ADDRESS=unix:path=/fixture\n"
                                     f"XDG_RUNTIME_DIR={desktop}/rt\n"
                                     "PRIVATE_SECRET=must-not-pass\n")
        (desktop / "app-env").write_text("WAYLAND_DISPLAY='nested-wayland'\n"
                                         f"NIRI_SOCKET='{desktop}/rt/niri.sock'\n"
                                         "DBUS_SESSION_BUS_ADDRESS=unix:path=/nested\n"
                                         "HOME=/real-home\nPATH=/real-bin\nCODEX_HOME=/real-provider\n"
                                         "/unexpected-command\n")
        tools = self.root / "caller-tools"
        tools.mkdir()
        harness = tools / "niri-harness"
        harness.write_text("#!/usr/bin/python3\nimport json,os\nprint(json.dumps(dict(os.environ)))\n")
        harness.chmod(0o755)
        caller = {**os.environ, "PATH": str(tools)+":"+os.environ["PATH"],
                  "PRIVATE_SECRET": "caller-secret", "CODEX_HOME": "/real-provider"}
        result = self.call("drive", "observe", env=caller)
        self.assertEqual(result.returncode, 0, result.stderr)
        environment = json.loads(result.stdout)
        result = self.call("app", "/usr/bin/python3", "-c", "import json,os; print(json.dumps(dict(os.environ)))",
                           env=caller)
        self.assertEqual(result.returncode, 0, result.stderr)
        app = json.loads(result.stdout)
        self.assertEqual(app["WAYLAND_DISPLAY"], str(desktop / "rt/nested-wayland"))
        self.assertEqual(app["NIRI_SOCKET"], str(desktop / "rt/niri.sock"))
        self.assertEqual(app["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/nested")
        nested = (desktop / "app-env").read_text()
        (desktop / "app-env").write_text(nested.replace("path=/nested", f"path=/run/user/{os.getuid()}/bus"))
        refused = self.call("app", "/usr/bin/true", env=caller)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("no bus of its own", refused.stderr)
        # Without one no control would have a name, which isn't the app's fault.
        for none in ("DBUS_SESSION_BUS_ADDRESS=", ""):
            (desktop / "app-env").write_text(re.sub("DBUS_SESSION_BUS_ADDRESS=.*", none, nested))
            refused = self.call("app", "/usr/bin/true", env=caller)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("no bus of its own", refused.stderr)
        (desktop / "app-env").write_text(nested)
        self.assertEqual(app["HOME"], str(self.root / "home"))
        self.assertEqual(app["CODEX_HOME"], str(self.root / "home/.codex"))
        self.assertTrue(app["PATH"].startswith(str(self.root / "bin")+":"))
        self.assertNotIn("PRIVATE_SECRET", app)
        self.assertEqual(set(environment) - {"LC_CTYPE"},
                         {"HOME", "PATH", "LANG", "TERM", "WAYLAND_DISPLAY",
                          "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"})
        self.assertEqual(environment["HOME"], str(desktop / "home"))
        self.assertEqual(environment["PATH"], str(desktop / "tools")+":/usr/local/bin:/usr/bin:/bin")


class RefusalIdentity(unittest.TestCase):
    def test_same_versions_cannot_hide_replaced_daemon_or_windows(self):
        spec = importlib.util.spec_from_file_location("rehearsal_run", REPOSITORY / "scripts/rehearse_update_run.py")
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        with tempfile.TemporaryDirectory(prefix="ru-refusal-", dir="/var/tmp") as temporary:
            records = Path(temporary)
            proof = {'host_session_id':'original','host_incarnation':'first','boot_id':'boot'}
            processes = [{'pid':42,'start_ticks':100,'argv':['/private/bin/cagents-ui']},
                         {'pid':43,'start_ticks':101,'argv':['/private/bin/cagents-ui','--window','second']}]
            for name in ('before','after'):
                folder = records/name
                folder.mkdir()
                (folder/'terminals.json').write_text(json.dumps({'data':{'proof':proof}}))
                (folder/'snapshot.json').write_text(json.dumps({'processes':processes}))
            self.assertEqual(scenario.refusal_preserved_processes(records), [])
            (records/'after/terminals.json').write_text(json.dumps({'data':{'proof':dict(proof,host_incarnation='second')}}))
            processes[0]['start_ticks'] = 999
            (records/'after/snapshot.json').write_text(json.dumps({'processes':processes}))
            errors = scenario.refusal_preserved_processes(records)
            self.assertEqual(len(errors), 2)
            self.assertIn('original daemon', errors[0])
            self.assertIn('original windows', errors[1])


class StartupFault(unittest.TestCase):
    def module(self):
        spec = importlib.util.spec_from_file_location('rehearsal_fault', REPOSITORY/'scripts/rehearse_update_fault.py')
        fault = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fault)
        return fault

    def test_fault_archive_is_verified_before_staging_without_changing_shared_build(self):
        fault = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-fault-archive-', dir="/var/tmp") as temporary:
            base = Path(temporary)
            root, shared = base/'private', base/'shared'
            root.mkdir()
            shared.mkdir()
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'logs').mkdir()
            candidate = base/'tree/cagents-new'
            (candidate/'bin').mkdir(parents=True)
            daemon = candidate/'bin/cagentsd'
            daemon.write_text('#!/bin/sh\nprintf "maintenance %s\\n" "$*"\n')
            daemon.chmod(0o755)
            cli = candidate/'bin/cagents'
            cli.write_text('#!/bin/sh\nprintf "cagents new\\n"\n')
            cli.chmod(0o755)
            name = 'cagents-new-x86_64-unknown-linux-gnu.tar.gz'
            archive = shared/name
            with tarfile.open(archive,'w:gz') as output:
                output.add(candidate,arcname='cagents-new')
            original = archive.read_bytes()
            digest = hashlib.sha256(original).hexdigest()
            (shared/'SHA256SUMS').write_text(f'{digest}  {name}\n')
            destination = fault.failing_archive(root,'new',shared)
            self.assertEqual(archive.read_bytes(),original)
            self.assertEqual((shared/'SHA256SUMS').read_text(),f'{digest}  {name}\n')
            actual = hashlib.sha256((destination/name).read_bytes()).hexdigest()
            self.assertEqual((destination/'SHA256SUMS').read_text(),f'{actual}  {name}\n')
            self.assertNotEqual(actual,digest)
            extracted = root/'inspect'
            extracted.mkdir()
            with tarfile.open(destination/name,'r:gz') as output:
                with tarfile.open(archive,'r:gz') as original_archive:
                    self.assertEqual(set(output.getnames()),set(original_archive.getnames()))
                output.extractall(extracted,filter='data')
            wrapped = extracted/'cagents-new/bin/cagentsd'
            result = subprocess.run([wrapped],capture_output=True,text=True)
            self.assertEqual(result.returncode,1)
            self.assertIn('forced rehearsal daemon startup failure',result.stderr)
            self.assertEqual((root/'logs/daemon-start-failure.txt').read_text().split()[0],'new')
            result = subprocess.run([wrapped,'--stored-schema'],capture_output=True,text=True)
            self.assertEqual((result.returncode,result.stdout),(0,'maintenance --stored-schema\n'))
            result = subprocess.run([wrapped,'--ceditor-notifications'],capture_output=True,text=True)
            self.assertEqual(result.returncode,1)
            with self.assertRaises(FileExistsError):
                fault.failing_archive(root,'new',shared)

    def test_fault_archive_refuses_unverified_or_escaping_members(self):
        fault = self.module()
        with tempfile.TemporaryDirectory(prefix='ru-fault-escape-', dir="/var/tmp") as temporary:
            base = Path(temporary)
            root, shared = base/'private', base/'shared'
            root.mkdir()
            shared.mkdir()
            (root/'.rehearse-update').write_text(str(root)+'\n')
            (root / ".cagents-fixture-root").touch()
            (root/'logs').mkdir()
            name = 'cagents-new-x86_64-unknown-linux-gnu.tar.gz'
            archive = shared/name
            with tarfile.open(archive,'w:gz') as output:
                entry = tarfile.TarInfo('cagents-new/../../escaped')
                entry.size = 3
                output.addfile(entry,io.BytesIO(b'bad'))
            (shared/'SHA256SUMS').write_text(f'{"0"*64}  {name}\n')
            with self.assertRaisesRegex(ValueError,'checksum-verified'):
                fault.failing_archive(root,'new',shared)
            self.assertFalse((root/'startup-fault-archive').exists())
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            (shared/'SHA256SUMS').write_text(f'{digest}  {name}\n')
            with self.assertRaises(tarfile.TarError):
                fault.failing_archive(root,'new',shared)
            self.assertFalse((root/'escaped').exists())

    def test_fault_only_changes_marked_private_candidate_and_preserves_maintenance(self):
        spec = importlib.util.spec_from_file_location("rehearsal_fault", REPOSITORY / "scripts/rehearse_update_fault.py")
        fault = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(fault)
        with tempfile.TemporaryDirectory(prefix="ru-fault-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            (root / ".cagents-fixture-root").touch()
            prefix = root / 'home/.local/share/cagents-install'
            candidate = prefix / 'versions/new'
            (candidate / 'bin').mkdir(parents=True)
            (root / 'logs').mkdir()
            (prefix / 'current').symlink_to('versions/new')
            daemon = candidate / 'bin/cagentsd'
            daemon.write_text('#!/bin/sh\nprintf "maintenance %s\\n" "$*"\n')
            daemon.chmod(0o755)
            with self.assertRaises(FileNotFoundError):
                fault.fail_start(root, 'new')
            (root / '.rehearse-update').write_text(str(root))
            with self.assertRaises(ValueError):
                fault.fail_start(root, '../../outside')
            fault.fail_start(root, 'new')
            result = subprocess.run([daemon], capture_output=True, text=True)
            self.assertEqual(result.returncode, 1)
            self.assertIn('forced rehearsal daemon startup failure', result.stderr)
            receipt = (root / 'logs/daemon-start-failure.txt').read_text().split()
            self.assertEqual(receipt[0], 'new')
            self.assertGreater(int(receipt[1]), 1)
            result = subprocess.run([daemon, '--stored-schema'], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0)
            self.assertEqual(result.stdout, 'maintenance --stored-schema\n')
            self.assertTrue((root / 'logs/startup-fault.txt').exists())
            with self.assertRaises(ValueError):
                fault.fail_start(root, 'new')


class FailedInitialization(unittest.TestCase):
    def test_partial_init_still_records_failure_and_stops(self):
        spec = importlib.util.spec_from_file_location("rehearsal_run", REPOSITORY / "scripts/rehearse_update_run.py")
        scenario = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(scenario)
        with tempfile.TemporaryDirectory(prefix="ru-run-", dir="/var/tmp") as temporary:
            root = Path(temporary) / "fresh"
            rehearsal = scenario.Rehearsal(root, str(SCRIPT))
            commands = []
            def call(command, *args, **kwargs):
                commands.append(command)
                if command == "init":
                    root.mkdir()
                    raise RuntimeError("partly failed init")
                return 1, "not initialized"
            args = type("Args", (), dict(old_version="old", new_version="new", ceditor=None,
                                         bundled_ceditor=False))()
            printed = io.StringIO()
            with patch.object(rehearsal, "call", side_effect=call), redirect_stdout(printed):
                self.assertEqual(rehearsal.run(args), 1)
            self.assertEqual(printed.getvalue(), f"Report: {root}/report.txt\n")
            self.assertEqual(commands, ["init", "record", "stop"])
            self.assertIn("Outcome: FAIL", (root / "report.txt").read_text())
            self.assertIn("partly failed init", (root / "report.txt").read_text())
            with patch.object(rehearsal, "call") as call:
                with self.assertRaisesRegex(RuntimeError, "fresh, absent root"):
                    rehearsal.run(args)
                call.assert_not_called()


class WindowStallUnderLock(unittest.TestCase):
    """The lock-held stall stops a real writer inside its final_flush append."""

    WRITER = r"""
import fcntl, json, os, sys, time
log, lock, hold = sys.argv[1:]
descriptor = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)
sys.stdin.read(1)
fcntl.flock(descriptor, fcntl.LOCK_EX)
with open(log, 'a') as stream:
    stream.write(json.dumps({'pid': os.getpid(), 'at_unix_ms': 1,
                             'event': {'kind': 'final_flush', 'complete': True}}) + '\n')
# Model the append's sync_data and directory sync, holding the lock until the
# monitor stops this writer; cleanup kills it, and HOLD, which outlasts the
# test's guards, bounds a failed run.
time.sleep(float(hold))
"""

    def test_stop_lands_while_the_window_holds_its_diagnostics_lock(self):
        with tempfile.TemporaryDirectory(prefix='ru-lock-', dir='/var/tmp') as directory:
            root = Path(directory)
            diagnostics = root/'home/.local/state/cagents/diagnostics'
            diagnostics.mkdir(parents=True)
            log, lock = diagnostics/'cagents-ui.0.jsonl', diagnostics/'cagents-ui.lock'
            log.write_text('')
            writer = subprocess.Popen([sys.executable, '-I', '-c', self.WRITER, str(log), str(lock), str(2 * HANG_GUARD)],
                                      stdin=subprocess.PIPE, text=True)
            self.addCleanup(writer.wait)
            self.addCleanup(writer.stdin.close)
            self.addCleanup(writer.kill)
            descriptor = os.pidfd_open(writer.pid)
            self.addCleanup(os.close, descriptor)
            monitor = records.WindowCloseMonitor(root, 'main', under_lock=True)
            monitor.pinned, monitor.pidfds = [{'pid': writer.pid}], [descriptor]
            monitor.originals_by_pin = [{'argv': ['cagents-ui']}]
            events = []
            monitor.write = events.append
            # The stall reads the log's starting offset before its first stop
            # check; release the writer only once that check has run.
            polling = threading.Event()

            class Stop(threading.Event):
                def is_set(self):
                    polling.set()
                    return super().is_set()

            monitor.stop = Stop()
            stall = threading.Thread(target=monitor.stall_after_flush)
            stall.start()
            self.addCleanup(stall.join, HANG_GUARD)
            # Registered last, so it runs first: a surviving stall thread ends
            # before the pidfd it polls is closed and possibly reused.
            self.addCleanup(monitor.stop.set)
            self.assertTrue(polling.wait(HANG_GUARD))
            writer.stdin.write('x')
            writer.stdin.flush()
            stall.join(HANG_GUARD)
            self.assertFalse(stall.is_alive())
            [event] = events
            self.assertEqual(event['event'], 'stalled_window_after_flush')
            self.assertTrue(event['diagnostics_lock_held_before_stop'])
            self.assertTrue(event['stopped_under_lock'], event)
            self.assertEqual(records.WindowCloseMonitor.flock_holder(lock), writer.pid)
            self.assertFalse(records.WindowCloseMonitor.diagnostics_unlocked(lock))


class UnfinishedWork(unittest.TestCase):
    """Unsent text, held approvals and going back a release."""

    def setUp(self):
        import rehearse_update_unfinished as unfinished
        self.unfinished = unfinished
        temporary = tempfile.TemporaryDirectory(prefix="ru-unfinished-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def rehearsal(self, replies):
        """A rehearsal whose CLI answers each command with its next reply, then its last."""
        asked = []

        def cli(*args, **_):
            asked.append(args)
            rows = replies[args[:2]]
            return rows.pop(0) if len(rows) > 1 else rows[0]

        return SimpleNamespace(root=self.root, cli=cli, errors=[]), asked

    def hold(self):
        self.unfinished.write(self.root, {"held": [{"name": "claude-approval", "agent": "a"}]})

    def test_a_held_approval_must_take_its_answer_and_carry_on(self):
        self.hold()
        request = {"id": "r", "actions": [{"id": "deny"}, {"id": "allow"}]}
        replies = {("agent", "requests"): [(0, {"data": {"requests": [request]}})],
                   ("agent", "status"): [(0, {"data": {"run": {"state": "Waiting"}}}),
                                         (0, {"data": {"run": {"state": "Succeeded"}}})],
                   ("agent", "answer"): [(0, {"ok": True})]}
        rehearsal, asked = self.rehearsal(replies)
        evidence, errors = self.unfinished.verify_approvals(rehearsal, timeout=0)
        self.assertEqual(errors, [])
        self.assertIn(("agent", "answer", "a", "r", "allow"), asked)
        self.assertEqual(evidence[0]["after"]["state"], "succeeded")
        replies[("agent", "answer")] = [(1, {"ok": False})]
        replies[("agent", "status")] = [(0, {"data": {"run": {"state": "Waiting"}}})]
        _, errors = self.unfinished.verify_approvals(rehearsal, timeout=0)
        self.assertIn("its answer was refused", errors[0])

    def test_a_run_waiting_on_nothing_is_a_loss_and_an_ended_one_is_not(self):
        self.hold()
        replies = {("agent", "requests"): [(0, {"data": {"requests": []}})],
                   ("agent", "status"): [(0, {"data": {"run": {"state": "Waiting"}}})]}
        rehearsal, _ = self.rehearsal(replies)
        _, errors = self.unfinished.verify_approvals(rehearsal, timeout=0)
        self.assertIn("waits on nothing a person can answer", errors[0])
        replies[("agent", "status")] = [(0, {"data": {"run": {"state": "Cancelled"}}})]
        _, errors = self.unfinished.verify_approvals(rehearsal, timeout=0)
        self.assertEqual(errors, [])

    def test_unsent_text_must_be_whole_but_for_the_word_beside_the_caret(self):
        import rehearse_update_run as scenario
        for shown, kept in (("rchard ladders after breakfast", True), ("Orchard ladders after", False),
                            ("Message Codex", False)):
            called = []
            rehearsal = SimpleNamespace(call=lambda *args, **_: called.append(args),
                                        observe_window=lambda _, shown=shown: {"runs": [{"text": shown}]})
            found, _ = self.unfinished.painted(rehearsal, {}, "Orchard ladders after breakfast",
                                               scenario.visible_phrase, timeout=0)
            self.assertEqual(found, kept, shown)
            self.assertIn(("drive", "key", "Home"), called)

    def test_what_going_back_lost_is_named(self):
        before = {"channels": ["One", "Two"], "agents": ["chat-alpha"]}
        self.assertEqual(self.unfinished.missing(before, before), [])
        self.assertEqual(self.unfinished.missing(before, {"channels": ["One"], "agents": []}),
                         ["channels missing: Two", "agents missing: chat-alpha"])
        before["steward queue"] = ["marked"]
        self.assertEqual(self.unfinished.missing(before, {**before, "steward queue": []}), ["steward queue missing: marked"])
        self.assertEqual(self.unfinished.missing(before, {**before, "steward queue": []}, without=("steward queue",)), [])


class AutomationWork(unittest.TestCase):
    """An automation with a waiting run, and work marked for the steward queue."""

    def setUp(self):
        import rehearse_update_automations as automations
        self.automations = automations
        self.saved = {"id": "a", "enabled": True, "definition": automations.definition("/alpha")}
        self.seeded = {"settings": automations.settings(self.saved), "firing": "f"}

    def rehearsal(self, *states, automation=None, requests=({"id": "r", "actions": [{"id": "allow"}]},), answer=0):
        asked, states = [], list(states)

        def cli(*args, **_):
            asked.append(args)
            if args[:2] == ("automation", "list"):
                return 0, {"data": {"automations": [{"id": "a", "name": self.automations.NAME}]}}
            if args[:2] == ("automation", "show"):
                return 0, {"data": {"automation": automation or self.saved}}
            if args[:2] == ("automation", "run"):
                state = states.pop(0) if len(states) > 1 else states[0]
                return 0, {"data": {"run": {"firing": {"state": "running"}, "agent": {"id": "agent"}, "run": {"state": state}}}}
            if args[:2] == ("agent", "requests"):
                return 0, {"data": {"requests": list(requests)}}
            return answer, {"ok": not answer}

        return SimpleNamespace(cli=cli), asked

    def test_a_waiting_run_must_take_its_answer(self):
        rehearsal, asked = self.rehearsal("Waiting", "Succeeded")
        self.assertEqual(self.automations.verify(rehearsal, self.seeded, timeout=0, settled=0)[1], [])
        self.assertIn(("agent", "answer", "agent", "r", "allow"), asked)
        for rehearsal, problem in ((self.rehearsal("Waiting", answer=1), "took no answer"),
                                   (self.rehearsal("Waiting", requests=()), "waits on nothing"),
                                   (self.rehearsal("Waiting", "Failed"), "took its answer but is failed")):
            self.assertIn(problem, self.automations.verify(rehearsal[0], self.seeded, timeout=0, settled=0)[1][0])

    def test_an_ended_run_is_no_loss_but_a_changed_automation_is(self):
        self.assertEqual(self.automations.verify(self.rehearsal("Cancelled")[0], self.seeded, timeout=0, settled=0)[1], [])
        newer = {**self.saved, "definition": {**self.saved["definition"], "steward_queue": None}}
        self.assertEqual(self.automations.verify(self.rehearsal("Succeeded", automation=newer)[0], self.seeded, settled=0)[1], [])
        off = {**self.saved, "enabled": False}
        self.assertIn("the automation changed", self.automations.verify(
            self.rehearsal("Succeeded", automation=off)[0], self.seeded, settled=0)[1][0])

    def test_an_automation_its_run_turned_off_is_a_change(self):
        rehearsal, _ = self.rehearsal("Interrupted")
        automations = iter([self.saved, {**self.saved, "enabled": False}])
        with patch.object(self.automations, "listed", lambda _: next(automations)):
            _, errors = self.automations.verify(rehearsal, self.seeded, timeout=0, settled=0)
        self.assertIn("changed as its run ended", errors[0])

    def test_going_back_compares_everything_the_person_set(self):
        def inventory(automation, state="Succeeded"):
            def cli(*args, **_):
                return 0, {"data": {"history": {"firings": [{"id": "f", "state": state}]}} if args[1] == "history" else {}}
            with patch.object(self.automations, "listed", lambda _: automation):
                return self.automations.inventory(SimpleNamespace(cli=cli), self.seeded)

        newer = {**self.saved, "definition": {**self.saved["definition"], "steward_queue": None}}
        self.assertEqual(inventory(self.saved), inventory(newer))
        changed = {**self.saved, "definition": {**self.saved["definition"], "prompt": "Something else"}}
        self.assertNotEqual(inventory(self.saved)["automations"], inventory(changed)["automations"])
        self.assertNotEqual(inventory(self.saved)["runs"], inventory(self.saved, "Interrupted")["runs"])

    def test_marked_work_has_a_worktree_and_waits_for_the_board(self):
        answers, called = iter([1, 1, 0]), []

        def cli(*args, **_):
            if args[:3] == ("work", "steward", "add"):
                return next(answers), {}
            return 0, {"data": {"items": [{"id": "1", "item": self.automations.MARKED}]}}

        rehearsal = SimpleNamespace(root=Path("/rehearsal"), cli=cli,
                                    call=lambda *args, **_: (called.append(args), (0, "oid"))[1])
        with patch.object(self.automations.time, "sleep"):
            self.assertEqual(self.automations.mark(rehearsal, "/alpha"), [])
        self.assertTrue(any("worktree" in args for args in called))


class CarriedWork(unittest.TestCase):
    """What an update carries on from busy work."""

    def setUp(self):
        import rehearse_update_carried as carried
        self.carried = carried

    def test_a_stopped_run_must_carry_on_as_itself(self):
        events = [{"event": "request", "method": "turn/interrupt", "parent": True, "time": 12},
                  {"event": "request", "method": "turn/start", "parent": True, "time": 5},
                  {"event": "request", "method": "turn/start", "parent": False, "time": 30}]
        _, errors = self.carried.continuation("run", "Cancelled", events, 10)
        text = "\n".join(errors)
        self.assertIn("ended Cancelled", text)
        self.assertIn("started no turn after", text)
        events.append({"event": "request", "method": "turn/start", "parent": True, "time": 31})
        # Settled as the update stopped it, its continuation under another run.
        _, errors = self.carried.continuation("run", "Succeeded", events, 10, 12)
        self.assertIn("not after the turn that continued it", "\n".join(errors))
        evidence, errors = self.carried.continuation("run", "Succeeded", events, 10, 40)
        self.assertEqual(errors, [])
        self.assertEqual((evidence["interrupted_at"], evidence["turns_started_after_confirmation"]), ([12], [31]))
        _, errors = self.carried.continuation(None, None, events, 10)
        self.assertIn("case-invalid", "\n".join(errors))

    def test_background_agents_need_a_review_line_and_no_late_refusal(self):
        started = {"event": "started", "pid": 4, "prompts": ["Seeded subagents chat"], "time": 1}
        carried_on = ("  Keep running (2)        1 terminal, 1 agent; work continues\n"
                      "    chat-subagents · Seeded subagents chat · beta: keeps working\nUpdate now? [Y/n]\n")
        evidence, errors = self.carried.background_review(carried_on, [started], ("run", "Running"), ("run", "Running"))
        self.assertEqual(errors, [])
        self.assertEqual(evidence["review_lines"], ["chat-subagents · Seeded subagents chat · beta: keeps working"])
        # Saying it keeps working proves nothing once its run is gone.
        _, errors = self.carried.background_review(carried_on, [started], ("run", "Running"), ("run", "Failed"))
        self.assertIn("neither carried", "\n".join(errors))
        waits = "    chat-subagents · beta: finishing its turn; the update waits for its background task\n"
        self.assertEqual(self.carried.background_review(waits, [started])[1], [])
        interrupted = [started, {"event": "interrupted", "pid": 4, "time": 9}]
        _, errors = self.carried.background_review(carried_on, interrupted)
        self.assertIn("did not say it would stop", "\n".join(errors))
        stops = ("    chat-subagents · Seeded subagents chat · beta: its current turn and its 2 background tasks "
                 "(\u201cMap the submission pipeline\u201d and \u201cPlan a retry that fits the time limit\u201d) stop\n")
        evidence, errors = self.carried.background_review(stops, interrupted)
        self.assertEqual(errors, [])
        self.assertEqual(len(evidence["tasks_named"]), 2)
        refused = carried_on + "This source cannot safely interrupt this conversation without also stopping...\n"
        self.assertIn("the update refused", "\n".join(self.carried.background_review(refused, [started])[1]))
        self.assertIn("never named", "\n".join(self.carried.background_review("", [started])[1]))
        self.assertIn("case-invalid", "\n".join(self.carried.background_review(carried_on, [])[1]))

    def test_a_carried_chat_may_be_counted_rather_than_named(self):
        started = {"event": "started", "pid": 4, "prompts": ["Seeded subagents chat"], "time": 1}
        counted = "  Keep running (9)        4 terminals, 5 agents; work continues\nUpdate now? [Y/n]\n"
        evidence, errors = self.carried.background_review(counted, [started], ("run", "Running"), ("run", "Running"))
        self.assertEqual(errors, [])
        self.assertTrue(evidence["carried_on"])
        for after in (("run", "Cancelled"), ("other", "Running"), None):
            _, errors = self.carried.background_review(counted, [started], ("run", "Running"), after)
            self.assertIn("neither carried", "\n".join(errors))
        _, errors = self.carried.background_review("Update now? [Y/n]\n", [started], ("run", "Running"),
                                                   ("run", "Running"))
        self.assertIn("never named", "\n".join(errors))
        interrupted = [started, {"event": "interrupted", "pid": 4, "time": 9}]
        _, errors = self.carried.background_review(counted, interrupted, ("run", "Running"), ("run", "Running"))
        self.assertIn("did not say it would stop", "\n".join(errors))

    def test_vi_is_told_by_its_tilde_lines(self):
        screen = {"data": {"snapshot": {"text": "\n~\n~\n~\n\"x\" [New]"}}}
        self.assertTrue(self.carried.held_tui_running(self.carried.strings(screen)))
        self.assertFalse(self.carried.held_tui_running("marvin@fw16 ~> \n~/src>\n"))

    def test_consent_reads_a_changed_review_of_an_agent_that_carries_on(self):
        from rehearse_update_run import interruptions_consented
        changed = ("Update cagents 0.2.7 -> 0.2.8\nUpdate review changed:\n"
                   "  codex-alpha · Codex rehearsal · alpha: its current turn is interrupted. Updating stops this agent\u2019s "
                   "current turn; after the update it carries on from where it stopped, where its conversation can\n"
                   "  chat-subagents · beta: its current turn and its 2 background tasks (\u201cA\u201d and \u201cB\u201d) stop; "
                   "background work will not resume automatically\n"
                   "[rehearsal prompt='Update now? [Y/n]' answer='']\n")
        self.assertEqual(list(interruptions_consented(changed)), ["chat-subagents", "codex-alpha"])

    def test_in_app_serving_error_handles_same_protocol_and_protocol_bump(self):
        from rehearse_update_run import in_app_serving_error

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            versions = root / "home/.local/share/cagents-install/versions"
            (versions / "0.2.15").mkdir(parents=True)
            (versions / "0.2.18").mkdir(parents=True)
            current = root / "home/.local/share/cagents-install/current"
            current.symlink_to("versions/0.2.18")

            kept_old = {"data": {"running": True, "daemon_version": "0.2.15", "cli_version": "0.2.18"}}
            replaced_new = {"data": {"running": True, "daemon_version": "0.2.18", "cli_version": "0.2.18"}}

            # Protocol bump strictly requires NEW daemon serving immediately.
            self.assertIsNone(in_app_serving_error(root, 0, replaced_new, "0.2.15", "0.2.18", same_protocol=False))
            self.assertIn(
                "NEW 0.2.18 is not serving",
                in_app_serving_error(root, 0, kept_old, "0.2.15", "0.2.18", same_protocol=False),
            )
            self.assertIn(
                "NEW 0.2.18 is not serving",
                in_app_serving_error(root, 1, replaced_new, "0.2.15", "0.2.18", same_protocol=False),
            )

            # Same-protocol update accepts either kept compatible OLD or replaced NEW daemon,
            # provided current and the active CLI both switched to NEW.
            self.assertIsNone(in_app_serving_error(root, 0, kept_old, "0.2.15", "0.2.18", same_protocol=True))
            self.assertIsNone(in_app_serving_error(root, 0, replaced_new, "0.2.15", "0.2.18", same_protocol=True))

            # Rejects stale CLI, unexpected daemon version, stopped daemon, or stale current link.
            stale_cli = {"data": {"running": True, "daemon_version": "0.2.15", "cli_version": "0.2.15"}}
            self.assertIn(
                "NEW CLI 0.2.18 is not active",
                in_app_serving_error(root, 0, stale_cli, "0.2.15", "0.2.18", same_protocol=True),
            )
            wrong_daemon = {"data": {"running": True, "daemon_version": "0.2.12", "cli_version": "0.2.18"}}
            self.assertIn(
                "unexpected daemon 0.2.12",
                in_app_serving_error(root, 0, wrong_daemon, "0.2.15", "0.2.18", same_protocol=True),
            )
            stopped = {"data": {"running": False, "daemon_version": "0.2.15", "cli_version": "0.2.18"}}
            self.assertIn(
                "NEW 0.2.18 is not serving",
                in_app_serving_error(root, 0, stopped, "0.2.15", "0.2.18", same_protocol=True),
            )
            current.unlink()
            current.symlink_to("versions/0.2.15")
            self.assertIn(
                "current points to 0.2.15, not 0.2.18",
                in_app_serving_error(root, 0, kept_old, "0.2.15", "0.2.18", same_protocol=True),
            )


class ChangesDuringUpdate(unittest.TestCase):
    """Work that ends, opens or closes while an update is under way."""

    def setUp(self):
        import rehearse_update_during as during
        self.during = during

    @staticmethod
    def phases(*names):
        return [{"time": time_, "phase": name} for time_, name in enumerate(names)]

    def judged(self, root, switch, evidence, phases, *, outcome=None, agents=(), shown=None):
        chosen = {name: name == switch for name in self.during.SWITCHES}
        rehearsal = SimpleNamespace(root=root, update_phases=phases, notes=[],
                                    listed_agents=lambda: [{"id": agent} for agent in agents],
                                    cli=lambda *_args, **_kwargs: (0, shown))
        if outcome:
            state = root / self.during.UPDATE
            state.mkdir(parents=True, exist_ok=True)
            (state / "status.json").write_text(json.dumps({"id": "job"}))
            (state / "job.recovery.json").write_text(json.dumps({"outcome": outcome}))
        changes = self.during.During(rehearsal, SimpleNamespace(**chosen))
        changes.evidence.update(evidence)
        return "\n".join(changes.finish()), rehearsal.notes

    def test_a_chat_closed_while_the_update_waits_must_not_withdraw_the_answer(self):
        evidence = {self.during.CLOSED: "closed", self.during.RENAMED: "renamed", "changes_made": 1.5}
        waited = self.phases("AwaitingConfirmation", "WaitingForIdle", "ClosingWindows", "Installing", "Complete")
        asked = self.phases("AwaitingConfirmation", "WaitingForIdle", "AwaitingConfirmation", "WaitingForIdle",
                            "ClosingWindows", "Complete")
        with tempfile.TemporaryDirectory(prefix="ru-during-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            judge = lambda *args, **kwargs: self.judged(root, "close_while_waiting", *args, **kwargs)[0]
            self.assertEqual(judge(evidence, waited, agents=["renamed"]), "")
            self.assertIn("withdrew the answer", judge(evidence, asked, agents=["renamed"]))
            self.assertIn("closed one is back", judge(evidence, waited, agents=["renamed", "closed"]))
            self.assertIn("case-invalid", judge({**evidence, "changes_made": 2.5}, waited, agents=["renamed"]))

    def test_an_update_confirmed_twice_must_have_asked_after_saving_its_inventory(self):
        once = self.phases("AwaitingConfirmation", "ClosingWindows", "Installing", "Complete")
        early = self.phases("AwaitingConfirmation", "WaitingForIdle", "AwaitingConfirmation", "ClosingWindows", "Complete")
        twice = self.phases("AwaitingConfirmation", "WaitingForIdle", "ClosingWindows", "AwaitingConfirmation",
                            "ClosingWindows", "Installing", "Complete")
        with tempfile.TemporaryDirectory(prefix="ru-during-", dir="/var/tmp") as temporary:
            for phases, passed in ((once, False), (early, False), (twice, True)):
                errors, _ = self.judged(Path(temporary), "confirm_twice", {}, phases)
                self.assertEqual("did not ask again" not in errors, passed, phases)

    def test_only_a_killed_holder_may_leave_the_update_unverified(self):
        phases = self.phases("ClosingWindows", "Installing", "Complete")
        usable = {"state": "usable"}
        unverified = {"state": "unverified", "missing": [], "changed": ["killed"], "detail": "differs"}
        ended = {"data": {"terminal": {"session": {"continuity": {
            "relaunch_available": {"last_exit": {"code": self.during.EXIT_CODE, "signal": None}}}}}}}
        opened = {"exiting_terminal": "ended", "opened_late": 1.5}
        with tempfile.TemporaryDirectory(prefix="ru-during-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            errors, notes = self.judged(root, "kill_holder_in_handover", {"killed_terminal": "killed"}, phases,
                                        outcome=unverified)
            self.assertEqual((errors, len(notes)), ("", 1))
            for outcome, terminal in ((usable, "killed"), (unverified, "another")):
                errors, _ = self.judged(root, "kill_holder_in_handover", {"killed_terminal": terminal}, phases,
                                        outcome=outcome)
                self.assertIn("was not reported", errors)
            judge = lambda *args, **kwargs: self.judged(root, "terminals_in_handover", *args, **kwargs)[0]
            self.assertEqual(judge(opened, phases, outcome=usable, shown=ended), "")
            self.assertIn("left the update unverified", judge(opened, phases, outcome=unverified, shown=ended))
            self.assertIn("no recorded exit", judge(opened, phases, outcome=usable, shown={}))
            self.assertIn("no terminal opened", judge({**opened, "opened_late": 3}, phases, outcome=usable, shown=ended))

    def test_preservation_returns_once_the_update_asks_again_or_ends(self):
        for phases in (self.phases("ClosingWindows", "AwaitingConfirmation"), self.phases("ClosingWindows", "Failed")):
            with self.subTest(phases=phases), \
                    tempfile.TemporaryDirectory(prefix="ru-during-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                holders = root / self.during.HOLDERS
                holders.mkdir(parents=True)
                (holders / "kept.json").write_text("{}")
                (root / self.during.UPDATE).mkdir(parents=True)
                (root / self.during.UPDATE / "job.census.json").write_text("{}")
                rehearsal = SimpleNamespace(root=root, update_phases=phases[:1], notes=[])
                changes = self.during.During(rehearsal, SimpleNamespace(
                    **{name: name == "confirm_twice" for name in self.during.SWITCHES}))
                changes.start()
                deadline = time.monotonic() + HANG_GUARD
                while not holders.is_file() and time.monotonic() < deadline:
                    time.sleep(.01)
                self.assertTrue(holders.is_file())
                rehearsal.update_phases = phases
                errors = changes.finish()
                self.assertTrue((holders / "kept.json").is_file())
                self.assertEqual(not errors, phases[-1]["phase"] == "AwaitingConfirmation", errors)

    def test_changes_need_an_update_that_can_show_them(self):
        import rehearse_update_run as scenario
        base = ['script', '/var/tmp/unused', str(SCRIPT), 'run', '--old-dir', 'old', '--old-version', 'old',
                '--old-installer', 'old/install.sh', '--new-dir', 'new', '--new-version', 'new',
                '--new-installer', 'new/install.sh']
        for flags, message in ((['--close-while-waiting'], '--wait-for-idle'),
                               (['--confirm-twice', '--yes'], 'without --feed or --yes'),
                               (['--terminals-in-handover', '--kill-holder-in-handover'], 'an unverified one'),
                               (['--terminals-in-handover', '--fail-new-daemon'], 'cannot be combined')):
            with self.subTest(flags=flags), patch.object(sys, 'argv', base + flags), \
                    patch('sys.stderr', new=io.StringIO()) as stderr:
                with self.assertRaises(SystemExit) as error:
                    scenario.main()
                self.assertEqual(error.exception.code, 2)
                self.assertIn(message, stderr.getvalue())


class DarwinRehearsalShell(unittest.TestCase):
    def test_darwin_feed_install_stop_and_desktop_refusal(self):
        with tempfile.TemporaryDirectory(prefix="ru-mac-", dir="/var/tmp") as temporary:
            base = Path(temporary)
            fake_bin = base / "fake-bin"
            fake_bin.mkdir()
            uname = fake_bin / "uname"
            uname.write_text("#!/bin/sh\necho Darwin\n")
            uname.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if k not in AUTHORITY}
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '/usr/bin:/bin')}"
            env["CAGENTS_PYTHON"] = sys.executable
            root = base / "r"

            def run_rehearse(*args):
                return subprocess.run(
                    [str(SCRIPT), "--root", str(root), *args],
                    env=env, capture_output=True, text=True, timeout=HANG_GUARD,
                )

            for cmd in (("desktop", "start"), ("wm", "msg"), ("drive", "observe")):
                res = run_rehearse(*cmd)
                self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
                self.assertIn("unsupported on macOS", res.stderr)

            res = run_rehearse("init")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

            feed = base / "feed"
            rel = feed / "download/v0.2.20"
            rel.mkdir(parents=True)
            (feed / "latest").mkdir()
            (feed / "latest/download").symlink_to("../download/v0.2.20")
            (rel / "release-metadata-2.json").write_text('{"version":"0.2.20"}\n')
            (rel / "cagents-0.2.20-aarch64-apple-darwin.tar.gz").write_bytes(b"archive")
            (rel / "SHA256SUMS-macos").write_text("0" * 64 + "  install-macos.sh\n")
            res = run_rehearse("feed", str(feed))
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

            installer = rel / "install-macos.sh"
            probe = base / "install-env.txt"
            installer.write_text(
                f'printf "ARCHIVE=%s\\nCHECKSUMS=%s\\nREPO=%s\\nPATH=%s\\n" '
                f'"$CAGENTS_ARCHIVE" "$CAGENTS_CHECKSUMS" "${{CAGENTS_REPOSITORY:-}}" "$PATH" > "{probe}"\n'
            )
            installer.chmod(0o755)
            res = run_rehearse("install", str(rel), "0.2.20", str(installer))
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            recorded = dict(line.split("=", 1) for line in probe.read_text().splitlines())
            self.assertTrue(recorded["ARCHIVE"].endswith("cagents-0.2.20-aarch64-apple-darwin.tar.gz"))
            self.assertTrue(recorded["CHECKSUMS"].endswith("SHA256SUMS-macos"))
            self.assertEqual(recorded["REPO"], "CarsonBurke/cagents")
            self.assertIn("/opt/homebrew/bin", recorded["PATH"].split(":"))

            res = run_rehearse("stop")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)


if __name__ == "__main__":
    unittest.main()
