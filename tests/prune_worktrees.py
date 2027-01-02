#!/usr/bin/env python3
"""Contract tests for scripts/prune-worktrees."""
from __future__ import annotations

import io
import json
import os
import pty
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "prune-worktrees"


def git(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
        errors="surrogateescape",
        stdin=subprocess.DEVNULL,
    )
    if result.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed in {cwd}:\n{result.stdout}\n{result.stderr}")
    return result


def run_prune(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(SCRIPT), *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
    )


class PruneWorktreesTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="cagents-prune-worktrees-test-", dir="/var/tmp")
        self.tmp = Path(self._tmp.name)
        self.origin = self.tmp / "origin.git"
        self.repo = self.tmp / "repo"
        git(self.tmp, "init", "--bare", "--initial-branch=main", str(self.origin))
        git(self.tmp, "clone", str(self.origin), str(self.repo))
        git(self.repo, "config", "user.name", "Test User")
        git(self.repo, "config", "user.email", "test@example.com")
        (self.repo / "README.md").write_text("base\n")
        git(self.repo, "add", "README.md")
        git(self.repo, "commit", "-m", "initial")
        git(self.repo, "push", "-u", "origin", "main")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def add_worktree(self, rel: str, *extra: str) -> Path:
        path = self.repo / ".worktrees" / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        *flags, commitish = extra
        git(self.repo, "worktree", "add", *flags, str(path), commitish)
        return Path(os.path.realpath(path))

    def test_dry_run_and_apply_preserve_unsafe_and_reserved_worktrees(self) -> None:
        # Advance main after creating a genuinely merged branch so the merged
        # worktree is strictly behind origin/main (not a fresh worktree at tip).
        merged_wt = self.add_worktree("merged-feature", "-b", "feat/merged", "origin/main")
        (merged_wt / "merged.txt").write_text("shipped\n")
        git(merged_wt, "add", "merged.txt")
        git(merged_wt, "commit", "-m", "feature work")
        git(self.repo, "merge", "--ff-only", "feat/merged")
        (self.repo / "later.txt").write_text("later\n")
        git(self.repo, "add", "later.txt")
        git(self.repo, "commit", "-m", "later main commit")
        git(self.repo, "push", "origin", "main")

        # Eligible old detached worktree strictly behind origin/main
        detached_wt = self.add_worktree("old-detached", "--detach", "HEAD~1")
        # Brand-new worktree at origin/main tip with no commits -> must keep
        fresh_wt = self.add_worktree("fresh-feature", "-b", "feat/fresh", "origin/main")
        # Dirty merged worktree (untracked file) -> must keep
        dirty_wt = self.add_worktree("dirty-feature", "-b", "feat/dirty", "HEAD~1")
        (dirty_wt / "notes.txt").write_text("wip\n")
        # Unmerged worktree -> must keep
        unmerged_wt = self.add_worktree("unmerged-feature", "-b", "feat/unmerged", "origin/main")
        (unmerged_wt / "work.txt").write_text("commit\n")
        git(unmerged_wt, "add", "work.txt")
        git(unmerged_wt, "commit", "-m", "unmerged work")
        # Locked merged worktree -> must keep
        locked_wt = self.add_worktree("locked-feature", "-b", "feat/locked", "HEAD~1")
        git(self.repo, "worktree", "lock", str(locked_wt))
        # Reserved infrastructure worktrees -> must keep
        sentinel_wt = self.add_worktree("main-build-sentinel-runner", "--detach", "HEAD~1")
        evidence_wt = self.add_worktree("cev-pr1-before", "--detach", "HEAD~1")
        install_wt = self.add_worktree(".install-local", "--detach", "HEAD~1")
        # Explicitly kept worktree -> must keep
        kept_wt = self.add_worktree("keep-me", "-b", "feat/keep-me", "HEAD~1")
        # Merged standalone branch (had its own commit that was merged into main) -> must delete
        git(self.repo, "checkout", "-b", "chore/merged-only", "HEAD~1")
        (self.repo / "chore.txt").write_text("chore\n")
        git(self.repo, "add", "chore.txt")
        git(self.repo, "commit", "-m", "chore commit")
        git(self.repo, "checkout", "main")
        git(self.repo, "merge", "--no-ff", "-m", "merge chore", "chore/merged-only")
        git(self.repo, "push", "origin", "main")
        # Default min-age-seconds keeps freshly created worktrees as "recent"
        default_dry = run_prune(self.repo, "--json")
        self.assertEqual(default_dry.returncode, 0, default_dry.stderr)
        default_plan = json.loads(default_dry.stdout)
        default_wt = {entry["path"]: (entry["action"], entry["reason"]) for entry in default_plan["worktrees"]}
        self.assertEqual(default_wt[str(merged_wt)], ("keep", "recent"))
        self.assertEqual(default_wt[str(fresh_wt)], ("keep", "recent"))
        default_br = {entry["branch"]: (entry["action"], entry["reason"]) for entry in default_plan["branches"]}
        self.assertEqual(default_br["chore/merged-only"], ("keep", "recent"))

        # With --min-age-seconds 0, dry run removes genuinely merged stale worktrees
        # while still preserving fresh worktrees with no commits even after main moved on.
        dry = run_prune(
            self.repo,
            "--json",
            "--min-age-seconds",
            "0",
            "--keep",
            str(kept_wt),
            "--keep-branch",
            "feat/keep-me",
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        plan = json.loads(dry.stdout)
        self.assertFalse(plan["applied"])
        self.assertEqual(plan["base"], "origin/main")

        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(Path(os.path.realpath(self.repo)))], ("keep", "primary"))
        self.assertEqual(wt_by_path[str(merged_wt)], ("remove", "merged into origin/main"))
        self.assertEqual(wt_by_path[str(detached_wt)], ("remove", "merged into origin/main"))
        self.assertEqual(wt_by_path[str(fresh_wt)], ("keep", "fresh (no own commits)"))
        self.assertEqual(wt_by_path[str(dirty_wt)], ("keep", "dirty"))
        self.assertEqual(wt_by_path[str(unmerged_wt)], ("keep", "unmerged"))
        self.assertEqual(wt_by_path[str(locked_wt)], ("keep", "locked"))
        self.assertEqual(wt_by_path[str(sentinel_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(evidence_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(install_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(kept_wt)], ("keep", "kept"))

        br_by_name = {entry["branch"]: (entry["action"], entry["reason"]) for entry in plan["branches"]}
        self.assertEqual(br_by_name["main"], ("keep", "protected"))
        self.assertEqual(br_by_name["feat/merged"], ("delete", "merged into origin/main"))
        self.assertEqual(br_by_name["chore/merged-only"], ("delete", "merged into origin/main"))
        self.assertEqual(br_by_name["feat/fresh"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/dirty"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/unmerged"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/locked"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/keep-me"], ("keep", "protected"))

        # Nothing removed yet on dry run
        self.assertTrue(merged_wt.exists())
        self.assertTrue(detached_wt.exists())

        # Apply removes only eligible worktrees/branches
        applied = run_prune(
            self.repo,
            "--apply",
            "--json",
            "--min-age-seconds",
            "0",
            "--keep",
            str(kept_wt),
            "--keep-branch",
            "feat/keep-me",
        )
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertFalse(merged_wt.exists())
        self.assertFalse(detached_wt.exists())
        self.assertTrue(fresh_wt.exists())
        self.assertTrue(dirty_wt.exists())
        self.assertTrue(unmerged_wt.exists())
        self.assertTrue(locked_wt.exists())
        self.assertTrue(sentinel_wt.exists())
        self.assertTrue(evidence_wt.exists())
        self.assertTrue(install_wt.exists())
        self.assertTrue(kept_wt.exists())

        remaining_branches = set(
            git(self.repo, "for-each-ref", "--format=%(refname:short)", "refs/heads").stdout.splitlines()
        )
        self.assertNotIn("feat/merged", remaining_branches)
        self.assertNotIn("chore/merged-only", remaining_branches)
        self.assertIn("main", remaining_branches)
        self.assertIn("feat/fresh", remaining_branches)
        self.assertIn("feat/dirty", remaining_branches)
        self.assertIn("feat/unmerged", remaining_branches)
        self.assertIn("feat/locked", remaining_branches)
        self.assertIn("feat/keep-me", remaining_branches)

        # Second run finds nothing left to prune
        second = run_prune(
            self.repo,
            "--json",
            "--min-age-seconds",
            "0",
            "--keep",
            str(kept_wt),
            "--keep-branch",
            "feat/keep-me",
        )
        self.assertEqual(second.returncode, 0, second.stderr)
        second_plan = json.loads(second.stdout)
        self.assertEqual([w for w in second_plan["worktrees"] if w["action"] == "remove"], [])
        self.assertEqual([b for b in second_plan["branches"] if b["action"] == "delete"], [])

    def merged_worktree(self, name: str) -> Path:
        """A worktree whose one commit is on main, which has moved on since."""
        path = self.add_worktree(name, "-b", f"feat/{name}", "origin/main")
        (path / f"{name}.txt").write_text("shipped\n")
        git(path, "add", f"{name}.txt")
        git(path, "commit", "-m", name)
        git(self.repo, "merge", "--no-ff", "-m", f"merge {name}", f"feat/{name}")
        git(self.repo, "push", "origin", "main")
        git(self.repo, "fetch", "origin")
        return path

    def ignore(self, *patterns: str) -> None:
        with (self.repo / ".git" / "info" / "exclude").open("a") as exclude:
            exclude.write("".join(f"{pattern}\n" for pattern in patterns))

    def decisions(self, *args: str) -> dict[str, tuple[str, str]]:
        result = run_prune(self.repo, "--json", *args)
        self.assertEqual(result.returncode, 0, result.stderr)
        return {
            entry["path"]: (entry["action"], entry["reason"]) for entry in json.loads(result.stdout)["worktrees"]
        }

    def test_ignored_files_keep_a_worktree_unless_tools_recreate_them(self) -> None:
        self.ignore(".env", "target", "/secrets/", "notes-*")
        built = self.merged_worktree("built")
        (built / "target" / "debug").mkdir(parents=True)
        (built / "target" / "debug" / "app").write_text("binary\n")
        env = self.merged_worktree("env")
        (env / ".env").write_text("TOKEN=1\n")
        # A file by a build directory's name is not one.
        named = self.merged_worktree("named")
        (named / "target").write_text("mine\n")
        # Nor is a directory by such a name that no pattern ignores, whether or
        # not Git tracks anything in it.
        inside = self.merged_worktree("inside")
        (inside / "build").mkdir()
        (inside / "build" / ".env").write_text("TOKEN=1\n")
        many = self.merged_worktree("many")
        (many / "secrets").mkdir()
        (many / "secrets" / "key").write_text("key\n")
        for name in (b"notes-1", b"notes-2\n", b"notes-3", b"notes-\xff"):
            Path(os.fsdecode(os.path.join(os.fsencode(many), name))).write_text("mine\n")

        expected = {
            str(built): ("remove", "merged into origin/main"),
            str(env): ("keep", "ignored files (.env)"),
            str(named): ("keep", "ignored files (target)"),
            str(inside): ("keep", "ignored files (build/.env)"),
            str(many): ("keep", "ignored files (notes-1, 'notes-2\\n', notes-3 and 2 more)"),
        }
        planned = self.decisions("--min-age-seconds", "0")
        self.assertEqual({path: planned[path] for path in expected}, expected)
        applied = self.decisions("--min-age-seconds", "0", "--apply")
        self.assertEqual({path: applied[path] for path in expected}, expected)
        self.assertFalse(built.exists())
        for path in (env, named, inside, many):
            self.assertTrue(path.exists(), path)
        self.assertEqual((env / ".env").read_text(), "TOKEN=1\n")
        self.assertIn("feat/env", git(self.repo, "branch", "--list", "feat/env").stdout)

    def test_ignored_files_keep_a_squash_merged_worktree(self) -> None:
        self.ignore(".env")
        squashed = self.add_worktree("squashed", "-b", "feat/squashed", "origin/main")
        (squashed / "change.txt").write_text("hello\n")
        git(squashed, "add", "change.txt")
        git(squashed, "commit", "-m", "squash candidate")
        git(squashed, "push", "-u", "origin", "feat/squashed")
        (self.repo / "change.txt").write_text("hello\n")
        git(self.repo, "add", "change.txt")
        git(self.repo, "commit", "-m", "squash candidate (#1)")
        git(self.repo, "push", "origin", "main")
        git(self.repo, "push", "origin", "--delete", "feat/squashed")
        git(self.repo, "fetch", "--prune", "origin")
        arguments = ("--include-gone", "--min-age-seconds", "0")
        self.assertEqual(self.decisions(*arguments)[str(squashed)], ("remove", "upstream gone (squashed)"))
        (squashed / ".env").write_text("TOKEN=1\n")
        self.assertEqual(self.decisions(*arguments)[str(squashed)], ("keep", "ignored files (.env)"))

    def test_work_that_status_leaves_out_keeps_a_worktree(self) -> None:
        self.ignore("target/")
        nested = self.merged_worktree("nested")
        git(self.tmp, "init", str(nested / "target" / "debug" / "clone"))
        assumed = self.merged_worktree("assumed")
        git(assumed, "update-index", "--assume-unchanged", "README.md")
        (assumed / "README.md").write_text("mine\n")
        skipped = self.merged_worktree("skipped")
        git(skipped, "update-index", "--skip-worktree", "README.md")
        (skipped / "README.md").write_text("mine\n")
        # What a sparse checkout leaves out has nothing to lose.
        sparse = self.merged_worktree("sparse")
        git(sparse, "update-index", "--skip-worktree", "README.md")
        (sparse / "README.md").unlink()
        saved = self.merged_worktree("saved")
        git(saved, "update-ref", "refs/worktree/saved", "HEAD")
        paused = self.merged_worktree("paused")
        (Path(git(paused, "rev-parse", "--absolute-git-dir").stdout.strip()) / "sequencer").mkdir()

        expected = {
            str(nested): ("keep", "a repository inside (target/debug/clone)"),
            str(assumed): ("keep", "files its status may hide edits to (README.md)"),
            str(skipped): ("keep", "files its status may hide edits to (README.md)"),
            str(sparse): ("remove", "merged into origin/main"),
            str(saved): ("keep", "refs of its own (refs/worktree/saved)"),
            str(paused): ("keep", "in-progress"),
        }
        applied = self.decisions("--min-age-seconds", "0", "--apply")
        self.assertEqual({path: applied[path] for path in expected}, expected)
        self.assertEqual([path for path in expected if not Path(path).exists()], [str(sparse)])

    def commit(self, path: Path, name: str) -> str:
        (path / name).write_text(f"{name}\n")
        git(path, "add", name)
        git(path, "commit", "-m", name)
        return git(path, "rev-parse", "HEAD").stdout.strip()

    def test_a_commit_only_the_reflog_reaches_keeps_a_worktree(self) -> None:
        reset = self.merged_worktree("reset")
        lost_to_reset = self.commit(reset, "dropped.txt")
        git(reset, "reset", "--hard", "HEAD~1")
        left = self.merged_worktree("left")
        git(left, "checkout", "--detach")
        lost_when_left = self.commit(left, "aside.txt")
        git(left, "checkout", "feat/left")
        damaged = self.merged_worktree("damaged")
        log = Path(git(damaged, "rev-parse", "--absolute-git-dir").stdout.strip()) / "logs" / "HEAD"
        log.write_text("damaged\n")
        # Something else holds this one,
        held = self.merged_worktree("held")
        self.commit(held, "elsewhere.txt")
        git(held, "branch", "elsewhere")
        git(held, "reset", "--hard", "HEAD~1")
        # and the changes of this one, whose commit a rebase replaced, landed.
        rebased = self.add_worktree("rebased", "-b", "feat/rebased", "origin/main")
        before = self.commit(rebased, "rebased.txt")
        self.commit(self.repo, "meanwhile.txt")
        git(rebased, "rebase", "main")
        self.assertNotEqual(git(rebased, "rev-parse", "HEAD").stdout.strip(), before)
        git(self.repo, "merge", "--no-ff", "-m", "merge rebased", "feat/rebased")
        git(self.repo, "push", "origin", "main")

        merged = ("remove", "merged into origin/main")
        expected = {
            str(reset): ("keep", f"a commit only its reflog reaches ({lost_to_reset[:12]})"),
            str(left): ("keep", f"a commit only its reflog reaches ({lost_when_left[:12]})"),
            str(damaged): ("keep", "reflog unreadable"),
            str(held): merged,
            str(rebased): merged,
        }
        planned = self.decisions("--min-age-seconds", "0")
        self.assertEqual({path: planned[path] for path in expected}, expected)
        applied = self.decisions("--min-age-seconds", "0", "--apply")
        self.assertEqual({path: applied[path] for path in expected}, expected)
        self.assertEqual([path for path in expected if Path(path).exists()], [str(reset), str(left), str(damaged)])
        self.assertIn(lost_to_reset, git(reset, "reflog", "--format=%H").stdout)

        # A branch for it is all it takes.
        git(reset, "branch", "saved", lost_to_reset)
        self.assertEqual(self.decisions("--min-age-seconds", "0")[str(reset)], merged)

    def test_another_empty_commit_does_not_hold_ones_message(self) -> None:
        notes = self.merged_worktree("notes")
        git(notes, "commit", "--allow-empty", "-m", "trigger the checks")
        git(self.repo, "merge", "--no-ff", "-m", "merge notes", "feat/notes")
        git(self.repo, "push", "origin", "main")
        git(notes, "checkout", "--detach", "HEAD~1")
        git(notes, "commit", "--allow-empty", "-m", "what was found out")
        found = git(notes, "rev-parse", "HEAD").stdout.strip()
        git(notes, "checkout", "feat/notes")

        self.assertEqual(
            self.decisions("--min-age-seconds", "0", "--apply")[str(notes)],
            ("keep", f"a commit only its reflog reaches ({found[:12]})"),
        )
        self.assertTrue(notes.exists())

    def test_another_worktrees_head_holds_no_commit(self) -> None:
        left = self.merged_worktree("left")
        git(left, "checkout", "--detach")
        aside = self.commit(left, "aside.txt")
        git(left, "checkout", "feat/left")
        gone = self.add_worktree("gone", "--detach", aside)
        shutil.rmtree(gone)
        self.assertEqual(
            self.decisions("--min-age-seconds", "0")[str(left)],
            ("keep", f"a commit only its reflog reaches ({aside[:12]})"),
        )

    def test_the_commit_before_the_oldest_reflog_entry_keeps_a_worktree(self) -> None:
        path = self.merged_worktree("expired")
        dropped = self.commit(path, "dropped.txt")
        git(path, "reset", "--hard", "HEAD~1")
        directory = Path(git(path, "rev-parse", "--absolute-git-dir").stdout.strip())
        (directory / "ORIG_HEAD").unlink()
        log = directory / "logs" / "HEAD"
        last = log.read_text().splitlines(keepends=True)[-1]
        self.assertTrue(last.startswith(dropped))
        log.write_text(last)
        self.assertEqual(
            self.decisions("--min-age-seconds", "0")[str(path)],
            ("keep", f"a commit only its reflog reaches ({dropped[:12]})"),
        )
        # Git may have collected it, and then there is nothing to lose.
        log.write_text(last.replace(dropped, "1" * 40, 1))
        self.assertEqual(self.decisions("--min-age-seconds", "0")[str(path)], ("remove", "merged into origin/main"))

    def test_commits_reworked_before_they_landed_do_not_keep_a_worktree(self) -> None:
        def start(name: str) -> Path:
            path = self.add_worktree(name, "-b", f"feat/{name}", "origin/main")
            git(path, "push", "-u", "origin", f"feat/{name}")
            self.commit(path, f"{name}-1.txt")
            self.commit(path, f"{name}-2.txt")
            return path

        def rewritten(path: Path) -> None:
            # Every case has to leave a commit behind for the check to judge.
            unheld = git(path, "rev-list", "--reflog", "--not", "--branches", "--remotes").stdout.split()
            self.assertTrue(unheld, path)

        def fixup(path: Path) -> None:
            (path / f"{path.name}-1.txt").write_text("fixed\n")
            git(path, "commit", "-am", f"fixup! {path.name}-1.txt")

        rebased, went_on, fixed, fixed_onto, soft, amended, dropped = map(
            start, ("rebased", "went-on", "fixed", "fixed-onto", "soft", "amended", "dropped")
        )
        sequence = ["-c", "sequence.editor=true", "rebase", "-i", "--autosquash"]
        fixup(fixed)
        git(fixed, *sequence, "HEAD~3")
        git(soft, "reset", "--soft", "HEAD~2")
        git(soft, "commit", "-m", "both")
        # The first version is only in the reflog, and nowhere as it was.
        first = git(amended, "rev-parse", "HEAD").stdout.strip()
        (amended / "amended-2.txt").write_text("amended-2.txt\nand more\n")
        git(amended, "commit", "-a", "--amend", "-m", "more")
        # Undone by dropping it, not by a later commit of the line that landed.
        aside = self.commit(dropped, "aside.txt")
        git(dropped, "reset", "--hard", "HEAD~1")

        self.commit(self.repo, "meanwhile.txt")
        git(rebased, "rebase", "main")
        git(went_on, "rebase", "main")
        self.commit(went_on, "went-on-3.txt")
        fixup(fixed_onto)
        git(fixed_onto, *sequence, "main")

        paths = (rebased, went_on, fixed, fixed_onto, soft, amended, dropped)
        for path in paths:
            rewritten(path)
            git(self.repo, "merge", "--squash", f"feat/{path.name}")
            git(self.repo, "commit", "-m", f"{path.name} (#1)")
            git(self.repo, "push", "origin", "--delete", f"feat/{path.name}")
        git(self.repo, "push", "origin", "main")
        git(self.repo, "fetch", "--prune", "origin")

        landed = ("remove", "upstream gone (squashed)")
        expected = {str(path): landed for path in paths[:5]}
        expected[str(amended)] = ("keep", f"a commit only its reflog reaches ({first[:12]})")
        expected[str(dropped)] = ("keep", f"a commit only its reflog reaches ({aside[:12]})")
        applied = self.decisions("--min-age-seconds", "0", "--include-gone", "--apply")
        self.assertEqual({path: applied[path] for path in expected}, expected)
        self.assertEqual([path for path in expected if Path(path).exists()], [str(amended), str(dropped)])

    def test_apply_refuses_if_a_detached_head_commits_during_the_last_checks(self) -> None:
        mod = self.script()
        paths = [self.merged_worktree("early"), self.merged_worktree("late")]
        for path in paths:
            git(path, "checkout", "--detach")
        self.commit(self.repo, "later.txt")
        git(self.repo, "push", "origin", "main")
        worktrees, branches = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=self.repo,
            keep_paths=set(),
            keep_branches={"feat/early", "feat/late"},
            include_gone=False,
            min_age_seconds=0,
            use=mod.ProcessUse(),
        )
        self.assertEqual([item.path for item in worktrees if item.action == "remove"], [str(path) for path in paths])
        early, late = paths
        made = {}
        clean, lost = mod.is_clean_worktree, mod.lost_with_worktree

        def then_commits(path: Path) -> bool:
            answer = clean(path)
            if path == early:
                made[path] = self.commit(path, "early-aside.txt")
            return answer

        def commits_then(repo: Path, path: Path, *args: object) -> str | None:
            answer = lost(repo, path, *args)
            if path == late:
                made[path] = self.commit(path, "late-aside.txt")
            return answer

        with patch.object(mod, "is_clean_worktree", then_commits), patch.object(mod, "lost_with_worktree", commits_then):
            refused = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        self.assertEqual(set(made), set(paths))
        self.assertEqual(
            refused,
            [
                f"kept worktree {early}: changed after planning: "
                f"a commit only its reflog reaches ({made[early][:12]})",
                f"kept worktree {late}: HEAD moved after planning",
            ],
        )
        self.assertTrue(early.exists() and late.exists())

    def test_apply_refuses_if_a_commit_is_dropped_after_planning(self) -> None:
        mod = self.script()
        path = self.merged_worktree("late")
        worktrees, branches = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=self.repo,
            keep_paths=set(),
            keep_branches=set(),
            include_gone=False,
            min_age_seconds=0,
            use=mod.ProcessUse(),
        )
        self.assertEqual([item.path for item in worktrees if item.action == "remove"], [str(path)])
        dropped = self.commit(path, "dropped.txt")
        git(path, "reset", "--hard", "HEAD~1")
        refused = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        reason = f"changed after planning: a commit only its reflog reaches ({dropped[:12]})"
        self.assertEqual(refused, [f"kept worktree {path}: {reason}"])
        self.assertTrue(path.exists())

    def test_a_path_that_is_no_utf8_is_reported_as_it_is(self) -> None:
        path = self.merged_worktree("caf\udce9")
        report = subprocess.run(
            [str(SCRIPT), "--apply", "--min-age-seconds", "0"], cwd=self.repo, capture_output=True, check=True
        )
        self.assertIn(b"Removed worktree: " + os.fsencode(path), report.stdout)
        self.assertFalse(path.exists())

    def test_the_clones_own_list_says_which_ignored_directories_go(self) -> None:
        self.ignore("cache/", "target/")
        cached = self.merged_worktree("cached")
        (cached / "cache").mkdir()
        (cached / "cache" / "entry").write_text("cached\n")
        self.assertEqual(self.decisions("--min-age-seconds", "0")[str(cached)], ("keep", "ignored files (cache/)"))
        git(self.repo, "config", "cagents.cleanupDisposableDirectories", '["cache"]')
        self.assertEqual(self.decisions("--min-age-seconds", "0")[str(cached)][0], "remove")
        # The setting replaces the default list.
        (cached / "target").mkdir()
        (cached / "target" / "app").write_text("binary\n")
        self.assertEqual(self.decisions("--min-age-seconds", "0")[str(cached)], ("keep", "ignored files (target/)"))
        for invalid in ("cache", '"cache"', '["a/b"]', '[".."]', "[1]"):
            git(self.repo, "config", "cagents.cleanupDisposableDirectories", invalid)
            refused = run_prune(self.repo, "--apply", "--min-age-seconds", "0")
            self.assertEqual(refused.returncode, 1, invalid)
            self.assertIn("cagents.cleanupDisposableDirectories", refused.stderr)
            self.assertTrue(cached.exists())

    def test_a_persons_files_in_a_build_directory_keep_a_worktree(self) -> None:
        self.ignore("build/", "coverage/", "dist/", "target/")
        directories = {
            # A tool left its mark.
            "bundled": ["dist/index.html", "dist/assets/index-BX3k9f2a.js"],
            "covered": ["coverage/index.html", "coverage/lcov.info"],
            "compiled": ["app/build/classes/App.class", "app/build/reports/notes.txt"],
            "empty": ["build/"],
            "offloaded": ["target/debug/app"],
            # Nothing did, or a file is of a kind that people write.
            "drawn": ["build/poster.png"],
            "noted": ["dist/index-BX3k9f2a.js", "dist/notes.md"],
            "secret": ["app/dist/app.js.map", "app/dist/.env.local"],
            "nested": ["coverage/2026/interviews.md"],
            "installed": ["dist/poster.png", "dist/node_modules/left-pad/index.d.ts"],
        }
        paths = {}
        for name, files in directories.items():
            paths[name] = self.merged_worktree(name)
            for file in files:
                target = paths[name] / file
                target.parent.mkdir(parents=True, exist_ok=True)
                target.mkdir() if file.endswith("/") else target.write_text("content\n")

        merged = ("remove", "merged into origin/main")
        expected = {
            "bundled": merged,
            "covered": merged,
            "compiled": merged,
            "empty": merged,
            "offloaded": merged,
            "drawn": ("keep", "files that nothing shows a tool made (build/)"),
            "noted": ("keep", "a file somebody may have written (dist/notes.md)"),
            "secret": ("keep", "a file somebody may have written (app/dist/.env.local)"),
            "nested": ("keep", "files that nothing shows a tool made (coverage/)"),
            "installed": ("keep", "files that nothing shows a tool made (dist/)"),
        }
        applied = self.decisions("--min-age-seconds", "0", "--apply")
        self.assertEqual({name: applied[str(path)] for name, path in paths.items()}, expected)
        for name, (action, _) in expected.items():
            self.assertEqual(paths[name].exists(), action == "keep", name)
        self.assertEqual((paths["noted"] / "dist" / "notes.md").read_text(), "content\n")

        # Whoever lists the names has said that nothing of theirs is there.
        git(self.repo, "config", "cagents.cleanupDisposableDirectories", '["build", "coverage", "dist"]')
        listed = self.decisions("--min-age-seconds", "0")
        self.assertEqual({listed[str(path)] for path in paths.values() if path.exists()}, {merged})

    def test_a_file_written_into_a_build_directory_after_planning_keeps_it(self) -> None:
        mod = self.script()
        self.ignore("dist/")
        path = self.merged_worktree("late")
        (path / "dist").mkdir()
        (path / "dist" / "app.js.map").write_text("{}\n")
        worktrees, branches = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=self.repo,
            keep_paths=set(),
            keep_branches=set(),
            include_gone=False,
            min_age_seconds=0,
            use=mod.ProcessUse(),
        )
        self.assertEqual([item.path for item in worktrees if item.action == "remove"], [str(path)])
        (path / "dist" / "notes.md").write_text("mine\n")
        refused = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        reason = "changed after planning: a file somebody may have written (dist/notes.md)"
        self.assertEqual(refused, [f"kept worktree {path}: {reason}"])
        self.assertEqual((path / "dist" / "notes.md").read_text(), "mine\n")

    def test_what_a_tool_made_is_told_as_the_app_tells_it(self) -> None:
        mod = self.script()
        cases = (
            (["CACHEDIR.TAG", "debug/app"], None),
            (["CMakeCache.txt", "config.h", "install_manifest.txt", "app"], None),
            (["index.html", "main.8f3a1b2c.css", "robots.txt"], None),
            (["index.js", "index.d.ts"], None),
            (["index.js", "index.js.map"], None),
            (["app-1.0-py3-none-any.whl", "app-1.0.tar.gz"], None),
            (["lib/app/main.py", "bdist.linux-x86_64/wheel/x"], None),
            (["builder-debug.yml", "latest.yml", "latest-mac.yml", "win/a.o"], None),
            (["config.yaml", "checksums.txt", "app_1.0_checksums.txt", "a.o"], None),
            (["index.html", "app.js"], "build/"),
            (["world.map"], "build/"),
            (["chapter-20260101.js", "photo-background.css"], "build/"),
            (["deep/er/notes.md"], "build/"),
            (["latest-mac.yml", "config.yaml", "metadata.json"], "build/"),
            (["CACHEDIR.TAG", "app.o", "deploy.SH"], "build/deploy.SH"),
            (["CACHEDIR.TAG", "app.o", "main.ts"], "build/main.ts"),
        )
        for index, (files, doubt) in enumerate(cases):
            root = self.tmp / f"made-{index}"
            for file in files:
                (root / "build" / file).parent.mkdir(parents=True, exist_ok=True)
                (root / "build" / file).write_text("content\n")
            told = mod.maybe_handmade(root, "build/")
            self.assertEqual(told and told[told.index("(") + 1 : -1], doubt, files)
        mod.MADE_LIMIT = 1
        self.assertIn("too many files", mod.maybe_handmade(self.tmp / "made-0", "build/"))

        source = (ROOT / "crates/cagents-host/src/host/work/removal/generated.rs").read_text()
        for name in ("MADE_FILES", "MADE_KINDS", "WRITTEN_KINDS", "MADE_ANYWAY"):
            values = source.split(f"const {name}: ", 1)[1].split("= [", 1)[1].split("];", 1)[0]
            self.assertEqual(tuple(re.findall(r'"([^"]+)"', values)), getattr(mod, name), name)

    def test_the_default_list_is_the_apps(self) -> None:
        source = (ROOT / "src" / "repository" / "ignored_worktree_files.rs").read_text()
        function = source.split("pub fn default_disposable_ignored_directories()", 1)[1].split("]", 1)[0]
        self.assertEqual(tuple(re.findall(r'"([^"]+)"', function)), self.script().DISPOSABLE_DIRECTORIES)

    @unittest.skipIf(os.geteuid() == 0, "root reads every directory")
    def test_ignored_files_git_cannot_list_keep_a_worktree(self) -> None:
        self.ignore("target/")
        unreadable = self.merged_worktree("unreadable")
        private = unreadable / "target"
        private.mkdir()
        (private / "key").write_text("key\n")
        private.chmod(0o300)
        try:
            decision = self.decisions("--min-age-seconds", "0")[str(unreadable)]
        finally:
            private.chmod(0o700)
        self.assertEqual(decision, ("keep", "ignored files unreadable"))

    def test_a_finished_rebase_and_a_refreshed_index_are_not_work(self) -> None:
        path = self.merged_worktree("quiet")
        git_dir = Path(git(path, "rev-parse", "--absolute-git-dir").stdout.strip())
        common = self.repo / ".git"
        # Git leaves this behind once a rebase has finished.
        (git_dir / "REBASE_HEAD").write_text(git(path, "rev-parse", "HEAD").stdout)
        long_ago = time.time() - 86_400
        for worked in (path, git_dir / "HEAD", git_dir / "logs" / "HEAD", common / "logs/refs/heads/feat/quiet"):
            os.utime(worked, (long_ago, long_ago))
        # As any program's `git status` does.
        (git_dir / "index.lock").touch()
        (git_dir / "index.lock").unlink()
        os.utime(git_dir / "index")
        self.assertEqual(self.decisions()[str(path)], ("remove", "merged into origin/main"))
        # A commit or checkout there is work.
        os.utime(git_dir / "logs" / "HEAD")
        self.assertEqual(self.decisions()[str(path)], ("keep", "recent"))
        # So is a rebase that has stopped.
        (git_dir / "rebase-merge").mkdir()
        self.assertEqual(self.decisions()[str(path)], ("keep", "in-progress"))

    def test_current_worktree_is_never_removed(self) -> None:
        current_wt = self.add_worktree("inside-me", "-b", "feat/inside", "origin/main")
        result = run_prune(current_wt, "--apply", "--json", "--min-age-seconds", "0", "--include-fresh")
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(current_wt)], ("keep", "current"))
        self.assertTrue(current_wt.exists())

    def test_worktree_in_use_by_another_process_is_never_removed(self) -> None:
        if not Path("/proc").is_dir():
            self.skipTest("/proc is required for live process cwd detection")
        in_use_wt = self.add_worktree("active-agent", "-b", "feat/active-agent", "origin/main")
        holder = subprocess.Popen(
            ["python3", "-c", "import time; time.sleep(30)"],
            cwd=str(in_use_wt),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            result = run_prune(
                self.repo,
                "--apply",
                "--json",
                "--min-age-seconds",
                "0",
                "--include-fresh",
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            plan = json.loads(result.stdout)
            wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
            self.assertEqual(wt_by_path[str(in_use_wt)], ("keep", "in-use"))
            self.assertTrue(in_use_wt.exists())
        finally:
            holder.terminate()
            holder.wait(timeout=5)

    def test_a_worktree_a_process_works_in_from_elsewhere_is_never_removed(self) -> None:
        if not Path("/proc").is_dir():
            self.skipTest("/proc is required for live process detection")
        made = {name: self.merged_worktree(name) for name in (
            "edited", "linked", "localhost", "reading", "running", "run", "gone", "relative", "through", "encodé", "told")}
        (self.tmp / "link").symlink_to(made["through"].parent)
        (made["running"] / "target").mkdir()
        program = made["running"] / "target/program"
        shutil.copy2(shutil.which("sleep"), program)
        wait = "import sys; print(flush=True); sys.stdin.read()"
        held = open(made["reading"] / "README.md")
        self.addCleanup(held.close)
        holders = [
            # An editor started on it, and one that names it within an argument.
            # Neither names "run", whose name only begins another's.
            subprocess.Popen([sys.executable, "-c", wait, str(made["edited"])], cwd="/",
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE),
            subprocess.Popen([sys.executable, "-c", wait, f"--folder-uri=file://{made['linked']}/src",
                              f"--folder-uri=file://localhost{made['localhost']}"], cwd="/",
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE),
            # One that was given other spellings of a path, and one told of it in words.
            subprocess.Popen([sys.executable, "-c", wait, os.path.relpath(made["relative"] / "README.md", self.tmp),
                              f"--add-dir={self.tmp / 'link' / 'through'}",
                              f"--folder-uri={made['encodé'].as_uri()}", f"Look in {made['told']}."], cwd=self.tmp,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE),
            subprocess.Popen([str(program), "600"], cwd="/"),
        ]
        try:
            for holder in holders[:3]:
                holder.stdout.readline()
            result = run_prune(self.repo, "--apply", "--json", "--min-age-seconds", "0")
        finally:
            for holder in holders:
                holder.kill()
                holder.communicate()
        self.assertEqual(result.returncode, 0, result.stderr)
        decided = {entry["path"]: (entry["action"], entry["reason"]) for entry in json.loads(result.stdout)["worktrees"]}
        for name, path in made.items():
            with self.subTest(name=name):
                if name in ("run", "gone"):
                    self.assertEqual(decided[str(path)][0], "remove")
                    self.assertFalse(path.exists())
                else:
                    self.assertEqual(decided[str(path)], ("keep", "in-use"))
                    self.assertTrue(path.exists())

    def test_no_worktree_goes_where_live_processes_cannot_be_seen(self) -> None:
        mod = self.script()
        here = str(os.getpid())
        (self.tmp / "broken-proc").symlink_to(self.tmp / "missing-proc")
        for name, entries in (("none", None), ("empty", ()), ("another's", ("1", "self", "\u00b2"))):
            proc = self.tmp / name
            if entries is not None:
                proc.mkdir()
                for entry in entries:
                    (proc / entry).mkdir()
            self.assertFalse(mod.process_use(proc).seen, name)
        self.assertFalse(mod.process_use(self.tmp / "broken-proc").seen, "broken symlink")
        (self.tmp / "empty" / here).mkdir()
        self.assertEqual(mod.process_use(self.tmp / "empty"), mod.ProcessUse())

        landed = self.merged_worktree("landed")
        unlanded = self.add_worktree("unlanded", "-b", "feat/unlanded", "origin/main")
        self.commit(unlanded, "unlanded.txt")
        git(self.repo, "branch", "chore/landed", "feat/landed")
        out = io.StringIO()
        with patch.object(mod, "process_use", lambda: mod.ProcessUse(seen=False)), redirect_stdout(out):
            plan = dict(
                repo=self.repo, base_ref="origin/main", cwd=self.repo, keep_paths=set(), keep_branches=set(),
                include_gone=False, min_age_seconds=0, include_fresh=True,
            )
            worktrees, branches = mod.plan_prune(**plan)
            # Nor one planned while they could be.
            planned, _ = mod.plan_prune(**plan, use=mod.ProcessUse())
            [refused] = mod.apply_prune(self.repo, planned, [], base_ref="origin/main")
            args = mod.build_parser().parse_args([])
            mod.print_report(args, "origin/main", worktrees, branches, [], [])
        self.assertEqual(
            {Path(item.path): (item.action, item.reason) for item in worktrees[1:]},
            {
                landed: ("keep", f"merged into origin/main, but {mod.UNSEEN}"),
                unlanded: ("keep", "unmerged"),
            },
        )
        self.assertEqual(refused, f"kept worktree {landed}: {mod.UNSEEN}")
        self.assertTrue(landed.exists())
        decided = {item.branch: item.action for item in branches}
        self.assertEqual((decided["feat/landed"], decided["chore/landed"]), ("keep", "delete"))
        self.assertIn(f"Keep worktree: {landed} (feat/landed) [merged into", out.getvalue())
        self.assertNotIn(str(unlanded), out.getvalue())

        # End-to-end CLI with --apply when /proc is unseen exits 0, keeps landed worktree & its branch,
        # and still deletes unattached landed branches.
        out_file = self.tmp / "unseen.json"
        with out_file.open("w+") as json_out, patch.object(
            mod, "process_use", lambda: mod.ProcessUse(seen=False)
        ), redirect_stdout(json_out):
            code = mod.main(
                ["--repository", str(self.repo), "--apply", "--json", "--min-age-seconds", "0", "--include-fresh"]
            )
        self.assertEqual(code, 0)
        payload = json.loads(out_file.read_text())
        wt_map = {item["path"]: (item["action"], item["reason"]) for item in payload["worktrees"]}
        self.assertEqual(wt_map[str(landed)], ("keep", f"merged into origin/main, but {mod.UNSEEN}"))
        self.assertTrue(landed.exists())
        br_map = {item["branch"]: item["action"] for item in payload["branches"]}
        self.assertEqual((br_map["feat/landed"], br_map["chore/landed"]), ("keep", "delete"))

    def test_process_use_resolves_symlinks_maps_and_tolerates_proc_races(self) -> None:
        mod = self.script()
        via_link = self.tmp / "via-link"
        via_link.symlink_to(self.repo)
        wt_exe = self.merged_worktree("exe-link")
        wt_fd = self.merged_worktree("fd-link")
        wt_map = self.merged_worktree("mapped")
        wt_kept = self.merged_worktree("kept-via-link")
        wt_cur = self.merged_worktree("cur-via-link")

        proc = self.tmp / "proc"
        proc.mkdir()
        # Self pid and non-ASCII digit directory must not trigger or crash.
        (proc / "999").mkdir()
        (proc / "999" / "cmdline").write_bytes(b"ignored-self\0")
        (proc / "\u00b2").mkdir()

        # Process 100: broken cwd symlink, symlinked exe, symlinked fd, mapped file (deleted).
        p100 = proc / "100"
        (p100 / "fd").mkdir(parents=True)
        (p100 / "cwd").symlink_to(self.tmp / "vanished-cwd")
        (p100 / "exe").symlink_to(via_link / ".worktrees" / "exe-link" / "tool")
        (p100 / "fd" / "3").symlink_to(via_link / ".worktrees" / "fd-link" / "README.md")
        (p100 / "fd" / "4").symlink_to("pipe:[12345]")
        (p100 / "fd" / "5").symlink_to(self.tmp / "raced-fd")
        (p100 / "maps").write_text(
            f"7f00-7f01 r-xp 00000000 08:01 123   {via_link / '.worktrees' / 'mapped' / 'lib.so'} (deleted)\n"
            "7f01-7f02 rw-p 00000000 00:00 0     [heap]\n"
        )
        # Process 101: unreadable fd directory / missing cmdline (e.g. another user / exited mid-scan).
        p101 = proc / "101"
        (p101 / "fd").mkdir(parents=True)
        (p101 / "fd").chmod(0o000)
        proc_link = self.tmp / "proc-link"
        proc_link.symlink_to(proc)
        try:
            use = mod.process_use(proc_link, self_pid=999)
        finally:
            (p101 / "fd").chmod(0o755)
        for wt in (wt_exe, wt_fd, wt_map):
            self.assertTrue(mod.path_is_in_use(wt, use), wt)

        # Symlinked cwd and keep_paths passed directly to plan_prune still match realpaths.
        worktrees, _ = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=via_link / ".worktrees" / "cur-via-link",
            keep_paths={via_link / ".worktrees" / "kept-via-link"},
            keep_branches=set(),
            include_gone=False,
            min_age_seconds=0,
            use=use,
        )
        decided = {item.path: (item.action, item.reason) for item in worktrees}
        self.assertEqual(decided[str(wt_cur)], ("keep", "current"))
        self.assertEqual(decided[str(wt_kept)], ("keep", "kept"))
        self.assertEqual(decided[str(wt_exe)], ("keep", "in-use"))
        self.assertEqual(decided[str(wt_fd)], ("keep", "in-use"))
        self.assertEqual(decided[str(wt_map)], ("keep", "in-use"))
    def test_include_gone_prunes_squash_merged_but_preserves_unpushed_commits(self) -> None:
        # Branch A: genuinely squash-merged into main, then remote branch deleted
        squashed_wt = self.add_worktree("squashed-pr", "-b", "feat/squashed", "origin/main")
        (squashed_wt / "change.txt").write_text("hello\n")
        git(squashed_wt, "add", "change.txt")
        git(squashed_wt, "commit", "-m", "squash candidate")
        git(squashed_wt, "push", "-u", "origin", "feat/squashed")

        # Simulate GitHub squash merge into main + remote branch deletion
        (self.repo / "change.txt").write_text("hello\n")
        git(self.repo, "add", "change.txt")
        git(self.repo, "commit", "-m", "squash candidate (#1)")
        git(self.repo, "push", "origin", "main")
        git(self.repo, "push", "origin", "--delete", "feat/squashed")

        # Branch B: remote branch deleted WITHOUT merging its local commit (or
        # extra local commit added after remote deletion) -> must NEVER be dropped!
        unpushed_wt = self.add_worktree("unpushed-pr", "-b", "feat/unpushed", "origin/main")
        (unpushed_wt / "wip.txt").write_text("do not lose me\n")
        git(unpushed_wt, "add", "wip.txt")
        git(unpushed_wt, "commit", "-m", "local commit")
        git(unpushed_wt, "push", "-u", "origin", "feat/unpushed")
        (unpushed_wt / "wip2.txt").write_text("extra unpushed commit\n")
        git(unpushed_wt, "add", "wip2.txt")
        git(unpushed_wt, "commit", "-m", "extra unpushed commit")
        git(self.repo, "push", "origin", "--delete", "feat/unpushed")

        git(self.repo, "fetch", "--prune", "origin")

        # Without --include-gone, both non-ancestor branches are kept
        default_run = run_prune(self.repo, "--json", "--min-age-seconds", "0")
        self.assertEqual(default_run.returncode, 0, default_run.stderr)
        plan = json.loads(default_run.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(squashed_wt)], ("keep", "unmerged"))
        self.assertEqual(wt_by_path[str(unpushed_wt)], ("keep", "unmerged"))

        # With --include-gone, only the verified squash-merged worktree/branch is pruned;
        # the [gone] branch with unmerged commits is preserved.
        gone_run = run_prune(self.repo, "--include-gone", "--apply", "--json", "--min-age-seconds", "0")
        self.assertEqual(gone_run.returncode, 0, gone_run.stderr)
        gone_plan = json.loads(gone_run.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in gone_plan["worktrees"]}
        self.assertEqual(wt_by_path[str(squashed_wt)], ("remove", "upstream gone (squashed)"))
        self.assertEqual(wt_by_path[str(unpushed_wt)], ("keep", "upstream gone (unmerged changes)"))
        self.assertFalse(squashed_wt.exists())
        self.assertTrue(unpushed_wt.exists())
        branches = set(
            git(self.repo, "for-each-ref", "--format=%(refname:short)", "refs/heads").stdout.splitlines()
        )
        self.assertNotIn("feat/squashed", branches)
        self.assertIn("feat/unpushed", branches)

    def test_include_gone_preserves_merge_commit_edits_and_empty_commits(self) -> None:
        # Branch with a merge commit that carries an extra edit not in main -> must keep
        merge_wt = self.add_worktree("merge-edits", "-b", "feat/merge-edits", "origin/main")
        (merge_wt / "from-branch.txt").write_text("base-change\n")
        git(merge_wt, "add", "from-branch.txt")
        git(merge_wt, "commit", "-m", "branch commit")
        # Cherry-pick that commit onto main so `git cherry` sees `- <branch commit>`
        branch_commit = git(merge_wt, "rev-parse", "HEAD").stdout.strip()
        git(self.repo, "cherry-pick", branch_commit)
        (self.repo / "main-only.txt").write_text("main\n")
        git(self.repo, "add", "main-only.txt")
        git(self.repo, "commit", "-m", "advance main")
        git(self.repo, "push", "origin", "main")
        git(merge_wt, "fetch", "origin")
        # Merge origin/main into branch AND add an unmerged file inside the merge commit
        git(merge_wt, "merge", "--no-commit", "--no-ff", "origin/main")
        (merge_wt / "conflict-resolution.txt").write_text("manual resolution\n")
        git(merge_wt, "add", "conflict-resolution.txt")
        git(merge_wt, "commit", "-m", "merge main with resolution")
        git(merge_wt, "push", "-u", "origin", "feat/merge-edits")
        git(self.repo, "push", "origin", "--delete", "feat/merge-edits")

        # Branch with an --allow-empty commit -> must keep
        empty_wt = self.add_worktree("empty-commit", "-b", "feat/empty", "origin/main")
        git(empty_wt, "commit", "--allow-empty", "-m", "marker commit")
        git(empty_wt, "push", "-u", "origin", "feat/empty")
        git(self.repo, "push", "origin", "--delete", "feat/empty")

        git(self.repo, "fetch", "--prune", "origin")

        gone_run = run_prune(self.repo, "--include-gone", "--apply", "--json", "--min-age-seconds", "0")
        self.assertEqual(gone_run.returncode, 0, gone_run.stderr)
        plan = json.loads(gone_run.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(merge_wt)], ("keep", "upstream gone (unmerged changes)"))
        self.assertEqual(wt_by_path[str(empty_wt)], ("keep", "upstream gone (unmerged changes)"))
        self.assertTrue(merge_wt.exists())
        self.assertTrue(empty_wt.exists())

    def script(self):
        scripts_dir = str(ROOT / "scripts")
        if scripts_dir not in sys.path:
            sys.path.insert(0, scripts_dir)
        import script_loader

        return script_loader.load_script("prune_worktrees_mod", SCRIPT)

    def test_the_record_of_a_missing_worktree_stays_with_what_was_staged_there(self) -> None:
        removed, theirs, locked, bare = (self.merged_worktree(name) for name in ("done", "it's", "locked", "bare"))
        (theirs / "staged.txt").write_text("the only copy\n")
        git(theirs, "add", "staged.txt")
        # As a Git told not to quote such characters gives them.
        git(self.repo, "config", "core.quotePath", "false")
        git(self.repo, "worktree", "lock", "--reason", "the disk is\u2028away\u009b2J", str(locked))
        shutil.rmtree(theirs)
        shutil.rmtree(locked)
        (bare / ".git").unlink()
        for apply in ([], ["--apply"]):
            result = run_prune(self.repo, *apply, "--min-age-seconds", "0")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f"Keep worktree: {theirs} (feat/it's) [its folder is gone; "
                          f"`git worktree remove --force {shlex.quote(str(theirs))}` drops", result.stdout)
            self.assertIn("[its folder is gone and it is locked: the disk is?away?2J]\n", result.stdout)
            self.assertIn("[its .git file is gone; `git worktree repair` makes it again]", result.stdout)
        self.assertFalse(removed.exists())
        self.assertIn("staged.txt", git(self.repo, "--git-dir", str(self.repo / ".git/worktrees/it's"),
                                        "ls-files").stdout)
        self.assertIn("feat/it's", git(self.repo, "branch", "--list", "feat/it's").stdout)
        # Each command named does what it says.
        reasons = {item["path"]: item["reason"] for item in json.loads(run_prune(self.repo, "--json").stdout)["worktrees"]}
        for path in (theirs, bare):
            subprocess.run(reasons[str(path)].split("`")[1], shell=True, cwd=self.repo, check=True, capture_output=True)
        listed = git(self.repo, "worktree", "list", "--porcelain").stdout
        self.assertNotIn(str(theirs), listed)
        self.assertIn(str(locked), listed)
        self.assertTrue((bare / ".git").exists())

    def test_a_worktree_deleted_by_hand_after_planning_is_not_called_removed(self) -> None:
        mod = self.script()
        path = self.merged_worktree("late")
        worktrees, branches = mod.plan_prune(
            repo=self.repo, base_ref="origin/main", cwd=self.repo, keep_paths=set(), keep_branches=set(),
            include_gone=False, min_age_seconds=0, use=mod.ProcessUse(),
        )
        shutil.rmtree(path)
        [refused] = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        self.assertIn(f"kept worktree {path}: its folder is gone; ", refused)
        self.assertIn("feat/late", git(self.repo, "branch", "--list", "feat/late").stdout)

    def test_apply_refuses_if_an_ignored_file_appears_after_planning(self) -> None:
        mod = self.script()
        self.ignore(".env")
        path = self.merged_worktree("late")
        worktrees, branches = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=self.repo,
            keep_paths=set(),
            keep_branches=set(),
            include_gone=False,
            min_age_seconds=0,
            use=mod.ProcessUse(),
        )
        self.assertEqual([item.path for item in worktrees if item.action == "remove"], [str(path)])
        (path / ".env").write_text("TOKEN=1\n")
        refused = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        reason = "changed after planning: ignored files (.env)"
        self.assertEqual(refused, [f"kept worktree {path}: {reason}"])
        self.assertIn((str(path), "keep", reason), [(item.path, item.action, item.reason) for item in worktrees])
        self.assertTrue((path / ".env").exists())

    def test_apply_goes_on_after_a_refusal_and_reports_what_it_removed(self) -> None:
        mod = self.script()
        plan = mod.plan_prune
        for output in ("--json", "--verbose"):
            with self.subTest(output):
                first, busy, last = (self.merged_worktree(f"{name}{output}") for name in ("a", "b", "c"))

                def plan_then_change(**arguments):
                    planned = plan(**arguments)
                    (busy / "notes.txt").write_text("someone started here\n")
                    return planned

                out, err = (io.TextIOWrapper(io.BytesIO(), encoding="utf-8") for _ in range(2))
                with patch.object(mod, "plan_prune", plan_then_change), redirect_stdout(out), redirect_stderr(err):
                    status = mod.main(["--repository", str(self.repo), "--apply", output, "--min-age-seconds", "0"])
                for stream in (out, err):
                    stream.seek(0)
                said, refusal = out.read(), err.read()
                self.assertEqual(status, 1)
                reason = "worktree became dirty before removal"
                self.assertEqual(refusal, f"prune-worktrees: kept worktree {busy}: {reason}\n")
                self.assertFalse(first.exists())
                self.assertFalse(last.exists())
                self.assertTrue((busy / "notes.txt").exists())
                branch = git(busy, "branch", "--show-current").stdout.strip()
                if output == "--json":
                    result = json.loads(said)
                    actions = {item["path"]: (item["action"], item["reason"]) for item in result["worktrees"]}
                    self.assertEqual(actions[str(busy)], ("keep", reason))
                    self.assertEqual({actions[str(path)][0] for path in (first, last)}, {"remove"})
                    self.assertIn((branch, "keep", "checked out"),
                                  [(item["branch"], item["action"], item["reason"]) for item in result["branches"]])
                else:
                    self.assertIn(f"Removed worktree: {first} ", said)
                    self.assertNotIn(f"Removed worktree: {busy}", said)
                    self.assertIn(f"Keep branch: {branch} [checked out]", said)
                (busy / "notes.txt").unlink()
                git(self.repo, "worktree", "remove", str(busy))

    @unittest.skipIf(os.geteuid() == 0, "root removes files from a read-only directory")
    def test_a_worktree_git_removed_only_in_part_is_not_called_kept(self) -> None:
        self.ignore("target/")
        path = self.merged_worktree("stuck")
        built = path / "target" / "debug"
        built.mkdir(parents=True)
        (built / "app").write_text("binary\n")
        built.chmod(0o555)

        result = run_prune(self.repo, "--apply", "--json", "--min-age-seconds", "0")

        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertTrue((built / "app").exists())
        self.assertNotIn(str(path), git(self.repo, "worktree", "list").stdout)
        self.assertIn(f"partly removed worktree {path}, which Git no longer lists", result.stderr)
        actions = {item["path"]: item["action"] for item in json.loads(result.stdout)["worktrees"]}
        self.assertEqual(actions[str(path)], "partly removed")

    def test_an_interrupted_apply_reports_what_it_removed(self) -> None:
        first, last = self.merged_worktree("a"), self.merged_worktree("b")
        # Interrupts the script's process group, as Ctrl-C does, while Git removes the first.
        # Dash takes the "--" only after "-s".
        shim = self.tmp / "bin" / "git"
        shim.parent.mkdir()
        shim.write_text(f'''#!/bin/sh
case "$*" in *"worktree remove"*) kill -s INT -- "-$PPID" ;; esac
exec {shutil.which("git")} "$@"
''')
        shim.chmod(0o755)
        result = subprocess.run(
            [str(SCRIPT), "--apply", "--verbose", "--min-age-seconds", "0"],
            cwd=self.repo,
            env={**os.environ, "PATH": f"{shim.parent}:{os.environ['PATH']}"},
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.assertEqual(result.returncode, 128 + signal.SIGINT, result.stderr)
        self.assertFalse(first.exists())
        self.assertTrue((last / "a.txt").exists())
        self.assertIn(f"Removed worktree: {first} ", result.stdout)
        self.assertIn(f"Keep worktree: {last} (feat/b) [interrupted before its turn]", result.stdout)
        self.assertNotIn("Deleted branch", result.stdout)
        self.assertIn("feat/a", git(self.repo, "branch", "--list", "feat/a").stdout)

    def test_a_terminal_that_closes_ends_no_removal_halfway(self) -> None:
        # Hangs up as Git removes the first, a second time as its shell does too.
        shim = self.tmp / "bin" / "git"
        shim.parent.mkdir()
        shim.write_text(f'''#!/bin/sh
case "$*" in *"worktree remove"*) kill -HUP "$PPID"; kill -HUP "$PPID" ;; esac
exec {shutil.which("git")} "$@"
''')
        shim.chmod(0o755)
        for name, report_lost in (("a", False), ("c", True)):
            with self.subTest(report_lost=report_lost):
                first, last = self.merged_worktree(name), self.merged_worktree(f"{name}2")
                master, terminal = pty.openpty()
                self.addCleanup(os.close, terminal)
                os.close(master)
                result = subprocess.run(
                    [str(SCRIPT), "--apply", "--verbose", "--min-age-seconds", "0"],
                    cwd=self.repo,
                    env={**os.environ, "PATH": f"{shim.parent}:{os.environ['PATH']}"},
                    stdin=subprocess.DEVNULL,
                    stdout=terminal if report_lost else subprocess.PIPE,
                    stderr=terminal,
                    text=True,
                    start_new_session=True,
                )
                self.assertEqual(result.returncode, 128 + signal.SIGHUP)
                self.assertFalse(first.exists())
                self.assertTrue((last / f"{name}2.txt").exists())
                if not report_lost:
                    self.assertIn(f"Removed worktree: {first} ", result.stdout)
                    self.assertIn(f"Keep worktree: {last} (feat/a2) [interrupted before its turn]", result.stdout)
                git(self.repo, "worktree", "remove", str(last))

    def test_apply_refuses_if_worktree_or_branch_advances_after_planning(self) -> None:
        mod = self.script()

        wt = self.add_worktree("toctou", "-b", "feat/toctou", "origin/main")
        (wt / "shipped.txt").write_text("v1\n")
        git(wt, "add", "shipped.txt")
        git(wt, "commit", "-m", "v1")
        git(self.repo, "merge", "--ff-only", "feat/toctou")
        git(self.repo, "push", "origin", "main")

        worktrees, branches = mod.plan_prune(
            repo=self.repo,
            base_ref="origin/main",
            cwd=self.repo,
            keep_paths=set(),
            keep_branches=set(),
            include_gone=False,
            min_age_seconds=0,
            use=mod.ProcessUse(),
        )
        # Concurrent commit lands after planning, before apply
        (wt / "new-work.txt").write_text("do not drop\n")
        git(wt, "add", "new-work.txt")
        git(wt, "commit", "-m", "concurrent commit")

        refused = mod.apply_prune(self.repo, worktrees, branches, base_ref="origin/main")
        self.assertEqual(refused, [f"kept worktree {wt}: HEAD moved after planning"])
        self.assertTrue(wt.exists())

    def test_prunes_only_empty_untracked_stray_shots_wrappers(self) -> None:
        stray = self.repo / "pr9999"
        (stray / "shots").mkdir(parents=True)

        non_empty = self.repo / "keep-shots"
        (non_empty / "shots").mkdir(parents=True)
        (non_empty / "shots" / "before.webp").write_bytes(b"RIFF")

        with_sibling = self.repo / "keep-sibling"
        (with_sibling / "shots").mkdir(parents=True)
        (with_sibling / "notes.txt").write_text("keep\n")

        dry = run_prune(self.repo, "--json")
        self.assertEqual(dry.returncode, 0, dry.stderr)
        dry_plan = json.loads(dry.stdout)
        self.assertEqual(dry_plan["stray_shots"], [str(stray)])
        self.assertTrue(stray.exists())

        applied = run_prune(self.repo, "--apply", "--json")
        self.assertEqual(applied.returncode, 0, applied.stderr)
        applied_plan = json.loads(applied.stdout)
        self.assertEqual(applied_plan["stray_shots"], [str(stray)])
        self.assertFalse(stray.exists())
        self.assertTrue(non_empty.exists())
        self.assertTrue(with_sibling.exists())


if __name__ == "__main__":
    unittest.main()
