#!/usr/bin/env python3
"""Contract tests for scripts/fixture-workspace: reproducibility, the shapes
each edge case promises, the realistic profile's targets, and how `apply`
drives the development executables (stubbed here; the Rust appliers have
their own round-trip tests)."""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from collections import Counter
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parent.parent
SCRIPT = REPOSITORY / "scripts" / "fixture-workspace"
sys.path.insert(0, str(REPOSITORY / "scripts"))

from fixture_workspace import apply, claude, codex, codex_check, content, profiles, scenes  # noqa: E402
from fixture_workspace.generate import OWNER, PLAN_FORMAT  # noqa: E402
from fixture_workspace.workspace import Planner  # noqa: E402

AUTHORITY_NAMES = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")


def run(*arguments, env=None, check=True):
    result = subprocess.run([str(SCRIPT), *arguments], capture_output=True, text=True, env=env)
    if check and result.returncode:
        raise AssertionError(f"{arguments} exited {result.returncode}:\n{result.stderr}{result.stdout}")
    return result


def tree_digest(root):
    """Every path and its content under root, and the modification times of
    the conversation history, which the resume picker orders by. Git's index
    is a stat cache of the checkout, so it is the one file left out."""
    digest = hashlib.sha256()
    history = (os.path.join(root, "home", ".claude") + os.sep, os.path.join(root, "home", ".codex") + os.sep)
    for directory, names, files in os.walk(root):
        names.sort()
        for name in sorted(files):
            path = os.path.join(directory, name)
            if name == "index" and f"{os.sep}.git" in path:
                continue
            digest.update(os.path.relpath(path, root).encode() + b"\0")
            if path.startswith(history):
                digest.update(str(os.lstat(path).st_mtime_ns).encode() + b"\0")
            with open(path, "rb") as file:
                digest.update(hashlib.sha256(file.read()).digest())
    return digest.hexdigest()


def records(path):
    """A transcript's lines, parsed where they are JSON, else the raw text."""
    with open(path) as file:
        text = file.read()
    parsed = []
    for line in text.split("\n"):
        if not line:
            continue
        try:
            parsed.append(json.loads(line))
        except json.JSONDecodeError:
            parsed.append(line)
    return text, parsed


class Generated(unittest.TestCase):
    """One small workspace with every edge case, shared by the shape tests."""

    @classmethod
    def setUpClass(cls):
        cls.scratch = tempfile.TemporaryDirectory(prefix="fixture-workspace-", dir="/var/tmp")
        cls.root = os.path.join(cls.scratch.name, "workspace")
        run("generate", "--profile", "small", "--edge-case", "all", "--root", cls.root)
        with open(os.path.join(cls.root, "plan.json")) as file:
            cls.plan = json.load(file)
        cls.home = cls.plan["home"]

    @classmethod
    def tearDownClass(cls):
        cls.scratch.cleanup()

    def claude_file(self, case):
        entry = self.plan["edge_cases"][case]
        return claude.transcript_path(self.home, entry["cwd"], entry["file_id"])

    def codex_file(self, thread_id):
        (entry,) = [c for c in self.plan["history"]["codex"] if c["thread_id"] == thread_id]
        return entry["file"]

    def test_plan_names_every_edge_case_but_the_explicit_ones(self):
        self.assertEqual(set(self.plan["edge_cases"]), set(profiles.EDGE_CASES) - profiles.EXPLICIT_ONLY)
        self.assertEqual(self.plan["format"], PLAN_FORMAT)

    def test_rust_reads_the_same_plan_format(self):
        source = (REPOSITORY / "crates/cagents-fixture-workspace/src/lib.rs").read_text()
        self.assertIn(f"pub const PLAN_FORMAT: u32 = {PLAN_FORMAT};", source)

    def test_everything_stays_under_the_root(self):
        root = os.path.realpath(self.root)
        self.assertTrue(Path(root, ".cagents-fixture-root").is_file())
        self.assertTrue(self.home.startswith(root + os.sep))
        for entry in self.plan["history"]["claude"] + self.plan["history"]["codex"]:
            self.assertTrue(entry["file"].startswith(root + os.sep), entry["file"])
        for variables in self.plan["environments"].values():
            for name in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
                value = variables.get(name)
                if value is not None:
                    self.assertTrue(value.startswith(root + os.sep), (name, value))

    def test_intact_claude_transcripts_are_one_session_of_json_records(self):
        damaged = {self.plan["edge_cases"][c]["session_id"] for c in
                   ("malformed-record", "truncated-record", "unfinished-line")}
        forks = {fork["session_id"] for fork in self.plan["edge_cases"]["forked"]}
        for entry in self.plan["history"]["claude"]:
            if entry["session_id"] in damaged | forks:
                continue
            text, parsed = records(entry["file"])
            self.assertTrue(text.endswith("\n"), entry["file"])
            self.assertTrue(all(isinstance(record, dict) for record in parsed), entry["file"])
            sessions = {r["sessionId"] for r in parsed if "sessionId" in r}
            self.assertEqual(sessions, {entry["session_id"]}, entry["file"])
            self.assertEqual(os.path.dirname(entry["file"]),
                             os.path.join(self.home, ".claude", "projects", claude.slug(entry["cwd"])))

    def test_malformed_record_sits_between_intact_ones(self):
        text, parsed = records(self.claude_file("malformed-record"))
        bad = [i for i, record in enumerate(parsed) if not isinstance(record, dict)]
        self.assertEqual(len(bad), 1)
        self.assertTrue(0 < bad[0] < len(parsed) - 1)
        self.assertTrue(text.endswith("\n"))

    def test_truncated_record_runs_into_the_next_message(self):
        entry = self.plan["edge_cases"]["truncated-record"]
        text, parsed = records(self.claude_file("truncated-record"))
        bad = [i for i, record in enumerate(parsed) if not isinstance(record, dict)]
        self.assertEqual(len(bad), 1)
        line = parsed[bad[0]]
        self.assertTrue(line.startswith("{"))
        self.assertTrue(isinstance(parsed[-1], dict))
        self.assertTrue(text.endswith("\n"))
        # The cut message's start, then the next message whole on the same line.
        start = line.index('{"parentUuid"', 1)
        joined = json.loads(line[start:])
        # The cut message's start names the parent the joined one took over.
        self.assertTrue(line.startswith(f'{{"parentUuid":"{joined["parentUuid"]}"'))
        self.assertEqual(joined["uuid"], entry["joined"])
        # It follows on from the message before the cut one, which is intact.
        before = [r["uuid"] for r in parsed[: bad[0]] if isinstance(r, dict) and r.get("type") in ("user", "assistant")]
        self.assertEqual(joined["parentUuid"], before[-1])
        self.assertFalse(any(isinstance(r, dict) and r.get("uuid") == entry["lost"] for r in parsed))

    def test_unfinished_line_is_last_and_has_no_newline(self):
        text, parsed = records(self.claude_file("unfinished-line"))
        self.assertFalse(text.endswith("\n"))
        self.assertIsInstance(parsed[-1], str)
        self.assertTrue(all(isinstance(record, dict) for record in parsed[:-1]))

    def test_renamed_file_keeps_its_session_id_inside(self):
        entry = self.plan["edge_cases"]["renamed-file"]
        self.assertNotEqual(entry["file_id"], entry["session_id"])
        _, parsed = records(self.claude_file("renamed-file"))
        self.assertEqual({r["sessionId"] for r in parsed if "sessionId" in r}, {entry["session_id"]})

    def test_sidechain_transcript_mixes_main_and_sidechain_records(self):
        _, parsed = records(self.claude_file("sidechain"))
        chains = Counter(r.get("isSidechain") for r in parsed if r.get("type") in ("user", "assistant"))
        self.assertGreater(chains[True], 0)
        self.assertGreater(chains[False], 0)

    def test_fork_copies_its_origin_under_its_own_session(self):
        forks = self.plan["edge_cases"]["forked"]
        self.assertTrue(forks)
        by_session = {e["session_id"]: e for e in self.plan["history"]["claude"]}
        for fork in forks:
            self.assertNotEqual(claude.slug(fork["cwd"]), claude.slug(fork["origin_cwd"]))
            _, parsed = records(by_session[fork["session_id"]]["file"])
            _, origin = records(by_session[fork["origin"]]["file"])
            self.assertEqual({r["sessionId"] for r in parsed if "sessionId" in r}, {fork["session_id"]})
            # The origin's messages first, with their uuids and cwd, only the
            # sessionId rewritten.
            messages = [r for r in origin if r.get("type") in ("user", "assistant") and "uuid" in r]
            self.assertEqual(parsed[: len(messages)],
                             [{**r, "sessionId": fork["session_id"]} for r in messages])
            # The fork's own turns follow on from the origin's last message.
            own = parsed[len(messages)]
            self.assertEqual(own["parentUuid"], messages[-1]["uuid"])
            self.assertEqual(own["cwd"], fork["cwd"])
            self.assertGreater(by_session[fork["session_id"]]["visible"], by_session[fork["origin"]]["visible"])

    def test_long_project_path_uses_a_hashed_prefix_folder(self):
        name = self.plan["edge_cases"]["long-project-path"]["project"]
        (project,) = [p for p in self.plan["projects"] if p["name"] == name]
        self.assertGreater(len(project["checkout"]), 200)
        folder = claude.slug(project["checkout"])
        self.assertTrue(folder.startswith(claude.slug(project["checkout"])[:200]))
        self.assertNotEqual(folder, "".join(c if c.isascii() and c.isalnum() else "-" for c in project["checkout"]))
        files = [e for e in self.plan["history"]["claude"] if e["cwd"] == project["checkout"]]
        for entry in files:
            self.assertEqual(os.path.basename(os.path.dirname(entry["file"])), folder)
        self.assertTrue(any(e["cwd"].startswith(project["checkout"]) for e in self.plan["history"]["claude"]))

    def test_removed_worktree_is_gone_but_still_planned(self):
        path = self.plan["edge_cases"]["removed-worktree"]["path"]
        self.assertFalse(os.path.exists(path))
        worktrees = [w for p in self.plan["projects"] for w in p["worktrees"] if w["path"] == path]
        self.assertEqual([w["removed"] for w in worktrees], [True])
        listed = subprocess.run(["git", "-C", os.path.dirname(os.path.dirname(path)), "worktree", "list"],
                                capture_output=True, text=True, check=True).stdout
        self.assertNotIn(path, listed)
        self.assertTrue(any(v["scope"].get("worktree", {}).get("path") == path for v in self.plan["views"]))

    def test_codex_turn_endings(self):
        _, parsed = records(self.codex_file(self.plan["edge_cases"]["codex-interrupted-turn"]["thread_id"]))
        events = [r["payload"]["type"] for r in parsed if r["type"] == "event_msg"]
        self.assertEqual(events[-1], "turn_aborted")
        self.assertEqual(parsed[-1]["payload"]["reason"], "interrupted")

        _, parsed = records(self.codex_file(self.plan["edge_cases"]["codex-usage-limit"]["thread_id"]))
        last = parsed[-1]["payload"]
        self.assertEqual(last["type"], "task_complete")
        self.assertIsNone(last["last_agent_message"])
        self.assertIn("usage_limit", json.dumps(last))

    def test_archived_codex_rollouts_are_moved(self):
        archived = self.plan["edge_cases"]["codex-archived"]
        self.assertTrue(archived)
        for thread_id in archived:
            self.assertIn(f"{os.sep}archived_sessions{os.sep}", self.codex_file(thread_id))

    def test_codex_rollouts_open_with_session_meta(self):
        for entry in self.plan["history"]["codex"]:
            text, parsed = records(entry["file"])
            self.assertTrue(text.endswith("\n"))
            self.assertTrue(all(isinstance(record, dict) for record in parsed), entry["file"])
            meta = parsed[0]
            self.assertEqual(meta["type"], "session_meta")
            self.assertEqual(meta["payload"]["id"], entry["thread_id"])
            starts = sum(r["type"] == "event_msg" and r["payload"]["type"] == "task_started" for r in parsed)
            self.assertEqual(starts, entry["turns"])
            if entry["subagent"]:
                spawn = meta["payload"]["source"]["subagent"]["thread_spawn"]
                self.assertEqual(spawn["depth"], 1)
                self.assertTrue(spawn["agent_path"].startswith("/root/"))
                self.assertEqual(spawn["agent_role"], "default")

    def test_session_index_names_only_top_level_threads(self):
        index = os.path.join(self.home, ".codex", "session_index.jsonl")
        _, parsed = records(index)
        subagents = {c["thread_id"] for c in self.plan["history"]["codex"] if c["subagent"]}
        self.assertTrue(parsed)
        self.assertFalse({r["id"] for r in parsed} & subagents)

    def test_cards_views_and_windows_agree(self):
        cards = {card["id"]: card for card in self.plan["cards"]}
        for view in self.plan["views"]:
            for pane in view["panes"]:
                self.assertIsNone(cards[pane]["closed_at_ms"])
            for retired in view["retired"]:
                self.assertIsNotNone(cards[retired]["closed_at_ms"])
            self.assertLessEqual(len(view["panes"]), 8)
        channel_cards = Counter(card for channel in self.plan["channels"] for card in channel["cards"])
        self.assertTrue(all(count == 1 for count in channel_cards.values()))
        for window in self.plan["windows"]:
            held = set(window["cards"])
            self.assertTrue(held <= set(cards))
            if window["focused"] is not None:
                self.assertIn(window["focused"], held)
                self.assertIsNone(cards[window["focused"]]["closed_at_ms"])
            for unread in window["unread"]:
                self.assertIsNone(cards[unread["card"]]["closed_at_ms"])
        sessions = {e["session_id"] for e in self.plan["history"]["claude"]}
        threads = {e["thread_id"] for e in self.plan["history"]["codex"] if not e["subagent"]}
        for card in cards.values():
            kind = card["kind"]
            if kind["type"] == "chat" and kind.get("session_id"):
                self.assertIn(kind["session_id"], sessions | threads)

    def test_avatars_are_pngs_for_github_projects(self):
        for project in self.plan["projects"]:
            if project["avatar"]:
                self.assertIn("github.com", project["remote"])
                with open(os.path.join(self.root, "avatars", f"{project['avatar']['owner']}.png"), "rb") as file:
                    self.assertEqual(file.read(8), b"\x89PNG\r\n\x1a\n")


class Reproducible(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="fixture-workspace-", dir="/var/tmp")
        self.addCleanup(self.scratch.cleanup)
        self.root = os.path.join(self.scratch.name, "workspace")

    def test_same_seed_writes_the_same_tree(self):
        run("generate", "--profile", "small", "--edge-case", "all", "--root", self.root)
        first = tree_digest(self.root)
        run("generate", "--profile", "small", "--edge-case", "all", "--root", self.root, "--replace")
        self.assertEqual(tree_digest(self.root), first)
        run("generate", "--profile", "small", "--edge-case", "all", "--seed", "2", "--root", self.root, "--replace")
        self.assertNotEqual(tree_digest(self.root), first)

    def test_repository_history_is_reproducible(self):
        run("generate", "--profile", "small", "--root", self.root)
        with open(os.path.join(self.root, "plan.json")) as file:
            checkout = json.load(file)["projects"][0]["checkout"]
        head = subprocess.run(["git", "-C", checkout, "rev-parse", "HEAD"], capture_output=True, text=True,
                              check=True).stdout
        run("generate", "--profile", "small", "--root", self.root, "--replace")
        self.assertEqual(subprocess.run(["git", "-C", checkout, "rev-parse", "HEAD"], capture_output=True,
                                        text=True, check=True).stdout, head)

    def test_epoch_moves_repository_history(self):
        def latest(epoch):
            run("generate", "--profile", "small", "--root", self.root, "--replace", "--epoch", str(epoch))
            with open(os.path.join(self.root, "plan.json")) as file:
                checkout = json.load(file)["projects"][0]["checkout"]
            return int(subprocess.run(["git", "-C", checkout, "log", "-1", "--format=%ct", "main"],
                                      capture_output=True, text=True, check=True).stdout)

        early, late = 1700000000, 1800000000
        self.assertLess(latest(early), early)
        self.assertEqual(latest(late) - latest(early), late - early)

    def test_large_record_is_one_intact_record_that_the_next_follows(self):
        run("generate", "--profile", "small", "--no-edge-cases", "--edge-case", "large-record", "--root", self.root)
        with open(os.path.join(self.root, "plan.json")) as file:
            plan = json.load(file)
        entry = plan["edge_cases"]["large-record"]
        (history,) = [h for h in plan["history"]["claude"] if h["session_id"] == entry["session_id"]]
        with open(history["file"]) as file:
            lines = file.read().splitlines()
        sizes = [len(line.encode()) for line in lines]
        (index,) = [i for i, size in enumerate(sizes) if size > 30 * 1024 * 1024]
        record = json.loads(lines[index])
        self.assertEqual(record["uuid"], entry["record"])
        self.assertEqual(record["message"]["content"][0]["type"], "tool_result")
        following = json.loads(lines[index + 1])
        self.assertEqual(following["parentUuid"], record["uuid"])
        self.assertEqual(following["type"], "assistant")

    def test_replace_refuses_a_directory_it_did_not_generate(self):
        os.makedirs(self.root)
        Path(self.root, "keep.txt").write_text("not ours")
        result = run("generate", "--root", self.root, "--replace", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(OWNER, result.stderr)
        self.assertTrue(Path(self.root, "keep.txt").exists())
        result = run("generate", "--root", self.root, check=False)
        self.assertIn("--replace", result.stderr)

    def test_no_edge_cases_writes_none(self):
        run("generate", "--profile", "small", "--no-edge-cases", "--root", self.root)
        with open(os.path.join(self.root, "plan.json")) as file:
            self.assertEqual(json.load(file)["edge_cases"], {})

    def test_unknown_names_are_refused_with_the_choices(self):
        result = run("generate", "--profile", "nope", "--root", self.root, check=False)
        self.assertIn("small", result.stderr)
        result = run("generate", "--edge-case", "nope", "--root", self.root, check=False)
        self.assertIn("malformed-record", result.stderr)


class Profiles(unittest.TestCase):
    """Plans the large profiles without writing them."""

    def plan(self, name, **changes):
        profile = profiles.resolve(name, **changes)
        return Planner(profile, 1, "/nonexistent/fixture").plan()

    def test_every_seeded_channel_survives_the_startup_sweep(self):
        for name in profiles.PROFILES:
            with self.subTest(profile=name):
                planner = self.plan(name)
                channel_views = {view["scope"]["channel"]: view for view in planner.views
                                 if "channel" in view["scope"]}
                for channel in planner.channels:
                    if not channel["cards"]:
                        with self.subTest(channel=channel["id"]):
                            self.assertEqual(channel["title_source"], "Manual")
                            self.assertTrue(channel["title"])
                            self.assertEqual(channel_views[channel["id"]]["panes"], [])

    def test_channels_with_cards_keep_their_drawn_title_source(self):
        planner = self.plan("realistic")
        sources = {channel["title_source"] for channel in planner.channels if channel["cards"]}
        self.assertNotEqual(sources, {"Manual"})
        self.assertIn("Prompt", sources)

    def test_each_edge_case_alone_is_the_only_one_planned(self):
        for case in profiles.EDGE_CASES:
            if case in profiles.EXPLICIT_ONLY:
                continue
            with self.subTest(case=case):
                planner = self.plan("small", add=[case], drop_all=True)
                self.assertEqual(set(planner.edge_cases), {case})

    def test_large_edge_cases_are_planned_only_when_named(self):
        everything = self.plan("small", add=["all"]).edge_cases
        for case, size in (("large-record", 30), ("large-transcripts", 200)):
            with self.subTest(case=case):
                self.assertNotIn(case, everything)
                planner = self.plan("small", add=[case], drop_all=True)
                specs = [s for s in planner.claude if s.get("edge") == case]
                self.assertEqual(len(specs), 1 if case == "large-record" else 2)
                for spec in specs:
                    self.assertGreater(spec.get("large_mib", spec.get("pad_mib")), size)
                    self.assertLess(spec.get("pad_mib", 0), 256)
        self.assertIn("large-record", profiles.PROFILES["realistic"].edge_cases)
        self.assertNotIn("large-transcripts", profiles.PROFILES["huge"].edge_cases)

    def test_oversized_transcript_is_only_planned_when_named(self):
        self.assertNotIn("oversized-transcript", self.plan("small", add=["all"]).edge_cases)
        for profile in profiles.PROFILES.values():
            self.assertNotIn("oversized-transcript", profile.edge_cases)
        planner = self.plan("small", add=["oversized-transcript"], drop_all=True)
        (spec,) = [s for s in planner.claude if s.get("edge") == "oversized-transcript"]
        self.assertGreater(spec["pad_mib"], 256)

    def test_realistic_matches_the_measured_workspace(self):
        planner = self.plan("realistic")
        self.assertEqual(len(planner.projects), 18)
        self.assertEqual(len(planner.channels), 76)
        scopes = Counter(next(iter(view["scope"])) for view in planner.views)
        self.assertEqual(scopes, {"channel": 76, "worktree": 1780})
        shown = [view for view in planner.views if view["panes"]]
        self.assertEqual(len(shown), 44)
        cards = {card["id"]: card for card in planner.cards}
        panes = Counter(cards[pane]["kind"]["type"] for view in shown for pane in view["panes"])
        self.assertEqual(panes, {"chat": 52, "terminal": 27, "repository": 4})
        self.assertLessEqual(max(len(view["panes"]) for view in shown), 8)
        retired = [len(view["retired"]) for view in planner.views if view["retired"]]
        self.assertEqual(len(retired), 89)
        self.assertEqual(max(retired), 63)
        edits = sorted((view["edits"] for view in planner.views), reverse=True)
        self.assertEqual(sum(edits), 45970)
        self.assertEqual(edits[:3], [36608, 5891, 1320])
        self.assertEqual(len(planner.cards), sum(profiles.PROFILES["realistic"].cards.values()))
        self.assertEqual(Counter(card["kind"]["type"] for card in planner.cards),
                         profiles.PROFILES["realistic"].cards)
        closed = sum(card["closed_at_ms"] is not None for card in planner.cards) / len(planner.cards)
        self.assertGreater(closed, 0.93)
        (_, second) = planner.windows
        self.assertEqual(len(second["cards"]), 1709)

    def test_sidebar_profile_has_its_static_states(self):
        planner = self.plan("sidebar")
        self.assertTrue(8 <= len(planner.projects) <= 12)
        self.assertTrue(any(p["avatar"] for p in planner.projects))
        self.assertTrue(any(not p["remote"] for p in planner.projects))
        self.assertTrue(any(p["dirty"] for p in planner.projects))
        unread = Counter()
        for entry in planner.windows[0]["unread"]:
            unread[json.dumps(entry["owner"])] += 1
        self.assertEqual(sorted(unread.values()), [1, 3, 9, 12, 120])

    def test_busy_checkout_profile_crowds_one_main_checkout(self):
        planner = self.plan("busy-checkout")
        busy = planner.projects[0]
        self.assertEqual(len(busy["worktrees"]), 256)
        self.assertEqual(len({w["branch"] for w in busy["worktrees"]}), 256)
        here = [c for c in planner.cards
                if c["closed_at_ms"] is None and c["kind"]["type"] == "chat" and c["scope"] == busy["checkout"]]
        self.assertGreaterEqual(len(here), 80)
        channels = [c for c in planner.channels if c["project"] == busy["id"] and c["cards"]]
        # A channel named only by the placeholder, and a channel holding a
        # second chat its provider never named.
        self.assertTrue(any(c["title"] == "Conversation" for c in channels))
        by_id = {c["id"]: c for c in planner.cards}
        self.assertTrue(any(len(c["cards"]) == 2 and by_id[c["cards"][1]]["title"].endswith(" chat")
                            for c in channels))
        self.assertTrue(any(c["title"].endswith("…") for c in channels))

    def test_profiles_place_projects_in_home_and_keep_root_symlink(self):
        for name in ("small", "sidebar", "website"):
            planner = self.plan(name)
            self.assertTrue(planner.projects, name)
            for project in planner.projects:
                self.assertTrue(
                    project["checkout"].startswith("/nonexistent/fixture/home/projects/"),
                    (name, project["checkout"]),
                )
        sidebar, website = self.plan("sidebar"), self.plan("website")
        self.assertEqual(
            [(p["name"], p["checkout"]) for p in website.projects],
            [(p["name"], p["checkout"]) for p in sidebar.projects],
        )

    def test_generated_workspace_symlinks_legacy_projects_directory(self):
        with tempfile.TemporaryDirectory(prefix="fixture-projects-home-", dir="/var/tmp") as root:
            run("generate", "--profile", "small", "--root", root)
            home_projects = Path(root) / "home" / "projects"
            legacy_projects = Path(root) / "projects"
            self.assertTrue(home_projects.is_dir())
            self.assertTrue(legacy_projects.is_symlink())
            self.assertEqual(os.readlink(legacy_projects), os.path.join("home", "projects"))
            self.assertEqual(legacy_projects.resolve(), home_projects.resolve())

    def test_each_main_checkouts_leading_chat_has_a_conversation(self):
        # The app names the main checkout's channel after that conversation;
        # the sidebar profile opens more chats than it has transcripts.
        for seed in (1, 4):
            planner = Planner(profiles.resolve("sidebar"), seed, "/nonexistent/fixture").plan()
            chats = {c["id"]: c for c in planner.cards if c["kind"]["type"] == "chat"}
            leading = [next(chats[p] for p in v["panes"] if p in chats) for v in planner.views
                       if v.get("worktree") is v["project"]["worktrees"][0]
                       and any(p in chats for p in v["panes"])]
            self.assertTrue(leading)
            for card in leading:
                self.assertTrue(card["kind"]["session_id"], card["title"])

    def test_titles_repeat_only_once_every_topic_is_used(self):
        planner = self.plan("sidebar")
        uses = Counter(card["title"] for card in planner.cards
                       if card["kind"]["type"] == "chat" and card["closed_at_ms"] is None
                       and card["kind"]["session_id"] and card["id"] not in planner.kept_titles)
        topics = len(content.TOPICS + content.MORE_TOPICS)
        self.assertGreater(len(uses), topics // 2)
        self.assertLessEqual(max(uses.values()), -(-uses.total() // topics))

    def test_scale_multiplies_counts_but_not_structure(self):
        base = profiles.resolve("small")
        doubled = profiles.resolve("small", scale=2)
        self.assertEqual(doubled.projects, base.projects)
        self.assertEqual(doubled.claude_transcripts, base.claude_transcripts * 2)


class Scenes(unittest.TestCase):
    """What the website's pictures show: tasks somebody would have, each
    named once and whole."""

    HOME = "/nonexistent/fixture/home"

    def plan(self, name, seed=4):
        return Planner(profiles.resolve(name), seed, "/nonexistent/fixture").plan()

    def assert_titles(self, titles):
        titles = list(titles)
        self.assertEqual([], [title for title, uses in Counter(titles).items() if uses > 1])
        for title in titles:
            with self.subTest(title=title):
                self.assertLessEqual(len(title), scenes.LONGEST_TITLE)
                self.assertRegex(title, r"^[A-Z]")
                self.assertRegex(title, r"[A-Za-z0-9?]$")
                self.assertIn(" ", title)

    def live_channels(self):
        """The channels website-scene.sh's `live` opens, as (project, title,
        worktree), read from the script."""
        script = (REPOSITORY / "tests/fixtures/website-scene.sh").read_text()
        live = script[script.index("\nlive)"):script.index("\nhero-prepare)")]
        found = re.findall(r"^ +\w+=\$\(open_channel (\S+) '([^']+)' (\S+)\)$", live, re.M)
        self.assertEqual(len(found), live.count("open_channel "))
        return found

    def test_the_longest_title_is_the_apps(self):
        rule = (REPOSITORY / "src/workspace_model/conversation_titles.rs").read_text()
        self.assertIn(f"SHORT_WHOLE: usize = {scenes.LONGEST_TITLE};", rule)

    def test_sidebar_titles_are_unique_and_whole(self):
        planner = self.plan("website")
        self.assert_titles([channel["title"] for channel in planner.channels]
                           + [title for _, title, _ in self.live_channels()])

    def test_board_titles_are_unique_and_whole(self):
        self.assert_titles(worktree.title for project in scenes.WEBSITE.values()
                           for worktree in project.worktrees.values())

    def test_conversation_titles_are_unique_and_whole(self):
        titles = []
        for name in ("website", "build-server"):
            planner = self.plan(name)
            chats = [card for card in planner.cards if card["kind"]["type"] == "chat"]
            titles += [card["title"] for card in chats]
            specs = {spec.get("session_id") or spec.get("thread_id"): spec for spec in planner.claude + planner.codex}
            for card in chats:
                self.assertEqual(specs.pop(card["kind"]["session_id"])["prompts"], [card["title"]])
            self.assertEqual(specs, {})
            (window,) = planner.windows
            self.assertEqual((window["user_titles"], window["drafts"]), ({}, {}))
        self.assert_titles(titles)

    def test_every_open_chat_works_in_a_worktree_the_board_describes(self):
        # An agent in a main checkout puts a card named after the default
        # branch on the board, and a worktree the board leaves out is named
        # after its own.
        planner = self.plan("website")
        described = {f"{self.HOME}/projects/{project}/.worktrees/{branch}"
                     for project, work in scenes.WEBSITE.items() for branch in work.worktrees}
        self.assertEqual({worktree["path"] for project in planner.projects for worktree in project["worktrees"]
                          if not worktree["main"]}, described)
        live = {f"{self.HOME}/projects/{project}/.worktrees/{branch}" for project, _, branch in self.live_channels()}
        opened = {card["scope"] for card in planner.cards
                  if card["kind"]["type"] == "chat" and card["closed_at_ms"] is None}
        self.assertLessEqual(live | opened, described)
        self.assertFalse(live & opened)

    def test_terminals_show_nothing_of_the_computer_they_run_on(self):
        # The pictures are published. A shell's prompt or a process list names
        # the person and the computer that took them.
        for name in ("website", "build-server"):
            for card in self.plan(name).cards:
                if card["kind"]["type"] == "terminal":
                    self.assertIn(card["kind"]["arguments"], [["-lc", "git log --oneline"]])

    def test_the_board_has_cards_in_every_column(self):
        columns = Counter()
        numbers = []
        for project, work in scenes.WEBSITE.items():
            for branch, worktree in work.worktrees.items():
                pull = worktree.pull_request
                if pull:
                    self.assertTrue(work.owner, f"{project} has a pull request and no remote")
                    numbers.append((project, pull.number))
                if pull and pull.merged:
                    self.assertFalse(worktree.dirty, f"{branch} would not count as landed")
                    columns["landed"] += 1
                elif worktree.age <= 3 * scenes.HOUR:
                    columns["active"] += 1
                elif worktree.age > 7 * scenes.DAY:
                    columns["stale"] += 1
                else:
                    columns["review" if pull and not pull.draft else "started"] += 1
        self.assertEqual(len(numbers), len(set(numbers)))
        self.assertGreaterEqual(min(columns[name] for name in ("active", "started", "review", "stale")), 2)
        self.assertGreaterEqual(columns["landed"], 1)

    def test_the_scene_dates_and_names_the_board(self):
        """website-scene.py on a generated workspace: every worktree gets its
        commit, and each planned pull request is on the offline forge."""
        with tempfile.TemporaryDirectory(prefix="fixture-website-", dir="/var/tmp") as root:
            run("generate", "--profile", "website", "--seed", "4", "--root", root)
            for step in ("homes", "code", "board", "busy"):
                subprocess.run([sys.executable, "-I", str(REPOSITORY / "tests/fixtures/website-scene.py"), step, root],
                               check=True)
            seeds = {pull["title"]: pull for pull in json.loads(
                Path(root, "home/.config/fixture-forge-prs.json").read_text())}
            for project, work in scenes.WEBSITE.items():
                for branch, planned in work.worktrees.items():
                    checkout = Path(root, "home/projects", project, ".worktrees", branch)
                    head, title = subprocess.run(
                        ["git", "-C", str(checkout), "log", "--format=%H %s", "main..HEAD"],
                        check=True, capture_output=True, text=True).stdout.strip().split(" ", 1)
                    self.assertEqual(title, planned.title)
                    pull = seeds.pop(title, None)
                    self.assertEqual(bool(pull), bool(planned.pull_request), title)
                    if pull:
                        self.assertEqual((pull["headRefOid"], pull["headRefName"], pull["number"]),
                                         (head, branch, planned.pull_request.number))
            self.assertEqual(seeds, {})


SCENE_TOOL = """\
#!/usr/bin/python3
import json, os, sys
state = os.environ["SCENE_STATE"]
calls = json.load(open(state)) if os.path.exists(state) else []
argv = sys.argv[1:]
calls.append(argv)
json.dump(calls, open(state, "w"))
argv = [word for word in argv if word not in ("cli", "--json")]
command = " ".join(argv[:2])
tries = sum(1 for call in calls if [word for word in call if word not in ("cli", "--json")] == argv)
if command == "channel list":
    made = [call[call.index("--title") + 1] for call in calls if "spawn" in call and "--title" in call]
    print(json.dumps({"data": {"channels": [{"id": "made-" + title, "title": title} for title in made
                                            if title == os.environ.get("SCENE_MADE")]}}))
    sys.exit()
if command == os.environ["SCENE_REFUSES"] and tries <= int(os.environ.get("SCENE_TIMES", "1")):
    print("a line that is not JSON", file=sys.stderr)
    print(json.dumps({"ok": False, "error": {"kind": "protocol", "message": "database is locked", "details": {
        "code": os.environ["SCENE_CODE"], "retryable": os.environ["SCENE_CODE"] == "store_busy",
        "message": "database is locked"}}}), file=sys.stderr)
    sys.exit(1)
number = os.environ.get("SCENE_ID", str(len(calls)))
if command == "account link":
    home = argv[-1].replace("~", os.environ["CAGENTS_EVIDENCE_TASK"] + "/fixture/home", 1)
    with open(os.environ["CAGENTS_EVIDENCE_TASK"] + "/fixture/config/cagents-development/accounts.toml", "a") as file:
        file.write(f'[[account]]\\nlinked_home = "{home}"\\n')
print(json.dumps({"account link": {"data": {"account": "claude/" + str(len(calls))}},
                  "account list": {"data": {"accounts": [{"id": "claude/work"}]}},
                  "channel spawn": {"data": {"channel": {"id": number}}},
                  "agent spawn": {"data": {"agent": {"id": number}}}}.get(command, {})))
"""


class SceneSteps(unittest.TestCase):
    """website-scene.sh, with native-evidence replaced by a tool that records
    what it is asked and refuses as the app does."""

    def setUp(self):
        self.task = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="fixture-scene-", dir="/var/tmp")))
        self.fixture = self.task / "fixture"
        run("generate", "--profile", "website", "--seed", "4", "--root", str(self.fixture))
        self.tool = self.task / "tool"
        self.tool.write_text(SCENE_TOOL)
        self.tool.chmod(0o700)
        # `prepare` or the app makes it.
        (self.fixture / "config/cagents-development").mkdir(parents=True)
        # Waiting between tries is the script's; this only shortens it.
        (self.task / "bin").mkdir()
        (self.task / "bin/sleep").symlink_to("/usr/bin/true")

    def step(self, step, refuses="", code="store_busy", **extra):
        state = self.task / "calls.json"
        state.unlink(missing_ok=True)
        result = subprocess.run(
            ["bash", str(REPOSITORY / "tests/fixtures/website-scene.sh"), step], capture_output=True, text=True,
            env={**os.environ, "PATH": f"{self.task / 'bin'}:{os.environ['PATH']}",
                 "CAGENTS_EVIDENCE_TASK": str(self.task), "CAGENTS_EVIDENCE_TOOL": str(self.tool),
                 "SCENE_STATE": str(state), "SCENE_REFUSES": refuses, "SCENE_CODE": code, **extra})
        return result, json.loads(state.read_text())

    def spawned(self, calls, kind):
        return [call for call in calls if call[2:4] == [kind, "spawn"]]

    def test_live_asks_again_while_the_store_is_busy(self):
        for refuses in ("account link", "channel spawn", "agent spawn"):
            with self.subTest(refuses=refuses):
                result, calls = self.step("live", refuses)
                self.assertEqual(result.returncode, 0, result.stderr)
                asked = [call for call in calls if call[2:4] == refuses.split()]
                self.assertEqual(asked[::2], asked[1::2], "each is asked for again, unchanged")
                agents = self.spawned(calls, "agent")
                keys = {call[call.index("--idempotency-key") + 1] for call in agents}
                self.assertEqual(len(keys), 6)
                self.assertTrue(all(call[call.index("--channel") + 1] for call in agents))

    def test_a_channel_made_before_the_refusal_is_not_made_twice(self):
        result, calls = self.step("live", "channel spawn", SCENE_MADE="Render invoices as PDF")
        self.assertEqual(result.returncode, 0, result.stderr)
        titles = Counter(call[call.index("--title") + 1] for call in self.spawned(calls, "channel"))
        self.assertEqual(titles["Render invoices as PDF"], 1)
        last = self.spawned(calls, "agent")[-1]
        self.assertEqual(last[last.index("--channel") + 1], "made-Render invoices as PDF")

    def test_live_stops_at_a_channel_it_cannot_make(self):
        for case, code, environment, tries in (("refused for good", "invalid_request", {"SCENE_TIMES": "99"}, 1),
                                               ("busy throughout", "store_busy", {"SCENE_TIMES": "99"}, 30)):
            with self.subTest(case=case):
                result, calls = self.step("live", "channel spawn", code, **environment)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("database is locked", result.stderr)
                self.assertEqual(len(self.spawned(calls, "channel")), tries)
                self.assertEqual(self.spawned(calls, "agent"), [])

    def test_steps_stop_at_an_empty_id(self):
        for step in ("live", "hero"):
            with self.subTest(step=step):
                result, calls = self.step(step, SCENE_ID="")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("a reply had no ID", result.stderr)
                self.assertEqual(len(self.spawned(calls, "channel")), 1)
                self.assertEqual(self.spawned(calls, "agent"), [])

    def test_hero_starts_its_nine_agents(self):
        result, calls = self.step("hero", "agent spawn")
        self.assertEqual(result.returncode, 0, result.stderr)
        agents = self.spawned(calls, "agent")
        self.assertEqual(agents[::2], agents[1::2])
        self.assertEqual(len(agents), 18)

    def test_preparing_writes_the_settings_the_pictures_use(self):
        known = (REPOSITORY / "src/settings.rs").read_text()
        for step in ("prepare", "hero-prepare"):
            with self.subTest(step=step):
                settings = self.fixture / "config/cagents-development/settings.toml"
                settings.unlink(missing_ok=True)
                result, calls = self.step(step)
                self.assertEqual(result.returncode, 0, result.stderr)
                written = tomllib.loads(settings.read_text())
                self.assertEqual(written, {"schema_version": 3, "app_theme": "dark", "account_usage_display": "left",
                                           "context_usage_display": "used"})
                self.assertIn(f"SETTINGS_SCHEMA_VERSION: u32 = {written.pop('schema_version')};", known)
                for name in written:
                    self.assertIn(f"pub {name}: ", known)
                self.assertEqual(calls[-1], ["save-seed"])


STUB = """\
#!/usr/bin/python3
import json, os, sys
log = os.environ["STUB_LOG"]
runtime = os.environ.get("XDG_RUNTIME_DIR")
with open(log, "a") as file:
    file.write(json.dumps({{"argv": [os.path.basename(sys.argv[0])] + sys.argv[1:],
                           "env": {{k: os.environ.get(k) for k in {names!r}}},
                           "runtime_mode": os.stat(runtime).st_mode & 0o777 if runtime else None}}) + "\\n")
if os.path.basename(sys.argv[0]) == "cagentsd":
    print(json.dumps({{"path": "/x/workspace-model.sqlite3", "identity": "6f9c2d0e-0000-4000-8000-000000000001",
                      "schema": 1, "projects": 3, "channels": 6, "views": 18, "panes": 9, "edits": 40,
                      "seconds": 0.1}}))
else:
    print(json.dumps({{"path": "/x/session.sqlite3", "slot": sys.argv[4], "schema": 13, "cards": 1, "open": 1,
                      "channels": 6, "projects": 3, "seconds": 0.1}}))
"""

WATCHED = ("HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR",
           "CAGENTS_DEVELOPMENT_INSTANCE") + AUTHORITY_NAMES


class Apply(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.scratch = tempfile.TemporaryDirectory(prefix="fixture-workspace-", dir="/var/tmp")
        cls.root = os.path.join(cls.scratch.name, "workspace")
        run("generate", "--profile", "small", "--root", cls.root)
        cls.caller = Path(cls.scratch.name) / "caller"
        cls.caller.mkdir()
        cls.caller_environment = {name: str(cls.caller / leaf) for name, leaf in (
            ("HOME", "home"), ("XDG_CONFIG_HOME", "config"), ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state"))}
        cls.bin = os.path.join(cls.scratch.name, "bin")
        os.makedirs(cls.bin)
        for name in ("cagentsd", "cagents-ui"):
            path = os.path.join(cls.bin, name)
            Path(path).write_text(STUB.format(names=WATCHED))
            os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)

    @classmethod
    def tearDownClass(cls):
        cls.scratch.cleanup()

    def apply(self, *arguments, extra=None):
        log = os.path.join(self.scratch.name, "log")
        if os.path.exists(log):
            os.remove(log)
        env = dict(os.environ, **self.caller_environment, STUB_LOG=log,
                   CAGENTS_DEVELOPMENT_INSTANCE="leaked", **(extra or {}))
        result = run("apply", "--root", self.root, "--bin-dir", self.bin, *arguments, env=env, check=False)
        calls = [json.loads(line) for line in Path(log).read_text().splitlines()] if os.path.exists(log) else []
        return result, calls

    def test_daemon_first_then_each_window_with_its_identity(self):
        result, calls = self.apply()
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = os.path.join(os.path.realpath(self.root), "plan.json")
        self.assertEqual(calls[0]["argv"], ["cagentsd", "--development-seed-workspace", plan])
        slots = [w["slot"] for w in json.loads(Path(plan).read_text())["windows"]]
        self.assertEqual([c["argv"] for c in calls[1:]],
                         [["cagents-ui", "--development-seed-workspace", plan, "--window", slot,
                           "--workspace-model-identity", "6f9c2d0e-0000-4000-8000-000000000001"] for slot in slots])

    def test_without_an_instance_every_store_is_inside_the_root(self):
        _, calls = self.apply()
        root = os.path.realpath(self.root)
        for call in calls:
            env = call["env"]
            self.assertIsNone(env["CAGENTS_DEVELOPMENT_INSTANCE"])
            for name in WATCHED[:6]:
                self.assertTrue(env[name].startswith(root + os.sep), (name, env[name]))
            self.assertEqual(call["runtime_mode"], 0o700)
        # Each seed's runtime directory is its own, gone once it finishes.
        self.assertEqual(len({call["env"]["XDG_RUNTIME_DIR"] for call in calls}), 1)
        self.assertFalse(os.path.exists(calls[0]["env"]["XDG_RUNTIME_DIR"]))

    def test_a_generated_workspace_from_before_the_shared_marker_can_still_be_applied(self):
        marker = Path(self.root, ".cagents-fixture-root")
        marker.unlink()
        self.addCleanup(marker.touch)
        result, calls = self.apply()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(marker.is_file())
        self.assertTrue(calls)

    def test_an_instance_keeps_the_callers_directories(self):
        _, calls = self.apply("--instance", "seeded")
        for call in calls:
            self.assertEqual(call["env"]["CAGENTS_DEVELOPMENT_INSTANCE"], "seeded")
            self.assertEqual(call["env"]["HOME"], self.caller_environment["HOME"])

    def test_the_unnamed_instance_is_refused(self):
        for name in ("", "../x", "a b", "a_b", "-a", "x" * 25):
            result, calls = self.apply("--instance", name)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls, [])

    def test_agent_authority_is_passed_through_unchanged(self):
        # The executables refuse to seed on their own terms; apply never strips
        # or invents an authority to get past them.
        _, calls = self.apply(extra={"CAGENTS_AGENT_AUTHORITY": "kept"})
        self.assertTrue(all(call["env"]["CAGENTS_AGENT_AUTHORITY"] == "kept" for call in calls))
        _, calls = self.apply()
        expected = os.environ.get("CAGENTS_AGENT_AUTHORITY")
        self.assertTrue(all(call["env"]["CAGENTS_AGENT_AUTHORITY"] == expected for call in calls))

    def test_a_failing_daemon_stops_before_any_window(self):
        failing = os.path.join(self.scratch.name, "failing")
        os.makedirs(failing, exist_ok=True)
        for name in ("cagentsd", "cagents-ui"):
            path = os.path.join(failing, name)
            Path(path).write_text(textwrap.dedent("""\
                #!/bin/sh
                echo "A cagents daemon is running for this instance" >&2
                exit 1
            """) if name == "cagentsd" else "#!/bin/sh\ntouch \"$STUB_LOG.window\"\n")
            os.chmod(path, 0o755)
        log = os.path.join(self.scratch.name, "failing-log")
        result = run("apply", "--root", self.root, "--bin-dir", failing, env=dict(os.environ, STUB_LOG=log),
                     check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("daemon is running", result.stderr)
        self.assertFalse(os.path.exists(log + ".window"))

    def test_a_plan_moved_from_where_it_was_generated_is_refused(self):
        moved = os.path.join(self.scratch.name, "moved")
        shutil.copytree(self.root, moved, symlinks=True)
        self.addCleanup(shutil.rmtree, moved)
        result = run("apply", "--root", moved, "--bin-dir", self.bin, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Generate it again", result.stderr)

    def test_missing_executables_name_the_fix(self):
        result = run("apply", "--root", self.root, "--bin-dir", self.scratch.name, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("dev-runtime", result.stderr)


class WriterLocks(unittest.TestCase):
    def test_held_locks_are_exclusive_flocks(self):
        import fcntl

        with tempfile.TemporaryDirectory(prefix="fixture-workspace-", dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            thread = "019e0000-0000-7000-8000-000000000001"
            held = codex.hold_writer_locks(home, [thread])
            try:
                with open(codex.lock_path(home, thread), "a") as other:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                for file in held:
                    file.close()


class CodexReadBack(unittest.TestCase):
    def test_an_answer_that_arrives_with_another_line_is_read(self):
        with tempfile.TemporaryDirectory(prefix="fixture-workspace-", dir="/var/tmp") as home:
            Path(home, ".cagents-fixture-root").touch()
            sessions = Path(home, ".codex/sessions/2026/01/01")
            sessions.mkdir(parents=True)
            name = "rollout-019e0000-0000-7000-8000-000000000001.jsonl"
            (sessions / name).write_text('{"type":"task_started"}\n')
            peer = Path(home, "codex")
            # Every answer comes in one write with a notification before it.
            peer.write_text(textwrap.dedent(f"""\
                #!{sys.executable}
                import json, os, sys
                if sys.argv[1:] == ["--version"]:
                    sys.exit(print("codex 0"))
                for line in sys.stdin:
                    request = json.loads(line)
                    if "id" in request:
                        answer = {{"id": request["id"], "result": {{"thread": {{"turns": [{{}}]}}}}}}
                        os.write(1, (json.dumps({{"method": "notice"}}) + "\\n" + json.dumps(answer) + "\\n").encode())
            """))
            peer.chmod(0o755)
            said = []
            self.assertEqual(codex_check.check(home, home, codex=str(peer), limit=2, log=said.append), [], said)


if __name__ == "__main__":
    unittest.main()
