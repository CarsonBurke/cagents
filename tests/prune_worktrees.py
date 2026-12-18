#!/usr/bin/env python3
"""Contract tests for scripts/prune-worktrees."""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "prune-worktrees"


def git(cwd: Path, *args: str) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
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
        self._tmp = tempfile.TemporaryDirectory()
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
        # Eligible merged branch worktree
        merged_wt = self.add_worktree("merged-feature", "-b", "feat/merged", "origin/main")
        # Eligible detached worktree at origin/main
        detached_wt = self.add_worktree("old-detached", "--detach", "origin/main")
        # Dirty merged worktree (untracked file) -> must keep
        dirty_wt = self.add_worktree("dirty-feature", "-b", "feat/dirty", "origin/main")
        (dirty_wt / "notes.txt").write_text("wip\n")
        # Unmerged worktree -> must keep
        unmerged_wt = self.add_worktree("unmerged-feature", "-b", "feat/unmerged", "origin/main")
        (unmerged_wt / "work.txt").write_text("commit\n")
        git(unmerged_wt, "add", "work.txt")
        git(unmerged_wt, "commit", "-m", "unmerged work")
        # Locked merged worktree -> must keep
        locked_wt = self.add_worktree("locked-feature", "-b", "feat/locked", "origin/main")
        git(self.repo, "worktree", "lock", str(locked_wt))
        # Reserved infrastructure worktrees -> must keep
        sentinel_wt = self.add_worktree("main-build-sentinel-runner", "--detach", "origin/main")
        evidence_wt = self.add_worktree("cev-pr1-before", "--detach", "origin/main")
        install_wt = self.add_worktree(".install-local", "--detach", "origin/main")
        # Explicitly kept worktree -> must keep
        kept_wt = self.add_worktree("keep-me", "-b", "feat/keep-me", "origin/main")
        # Merged standalone branch (not checked out) -> must delete
        git(self.repo, "branch", "chore/merged-only", "origin/main")
        # Stale admin entry (directory manually deleted)
        vanished_wt = self.add_worktree("vanished", "--detach", "origin/main")
        shutil.rmtree(vanished_wt)

        # Dry run must change nothing and classify every entry accurately
        dry = run_prune(
            self.repo,
            "--json",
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
        self.assertEqual(wt_by_path[str(dirty_wt)], ("keep", "dirty"))
        self.assertEqual(wt_by_path[str(unmerged_wt)], ("keep", "unmerged"))
        self.assertEqual(wt_by_path[str(locked_wt)], ("keep", "locked"))
        self.assertEqual(wt_by_path[str(sentinel_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(evidence_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(install_wt)], ("keep", "reserved"))
        self.assertEqual(wt_by_path[str(kept_wt)], ("keep", "kept"))
        self.assertEqual(len(plan["prunable_admin"]), 1)

        br_by_name = {entry["branch"]: (entry["action"], entry["reason"]) for entry in plan["branches"]}
        self.assertEqual(br_by_name["main"], ("keep", "protected"))
        self.assertEqual(br_by_name["feat/merged"], ("delete", "merged into origin/main"))
        self.assertEqual(br_by_name["chore/merged-only"], ("delete", "merged into origin/main"))
        self.assertEqual(br_by_name["feat/dirty"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/unmerged"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/locked"], ("keep", "checked out"))
        self.assertEqual(br_by_name["feat/keep-me"], ("keep", "protected"))

        # Nothing removed yet on dry run
        self.assertTrue(merged_wt.exists())
        self.assertTrue(detached_wt.exists())

        # Apply removes only eligible worktrees/branches and stale admin records
        applied = run_prune(
            self.repo,
            "--apply",
            "--json",
            "--keep",
            str(kept_wt),
            "--keep-branch",
            "feat/keep-me",
        )
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertFalse(merged_wt.exists())
        self.assertFalse(detached_wt.exists())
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
        self.assertIn("feat/dirty", remaining_branches)
        self.assertIn("feat/unmerged", remaining_branches)
        self.assertIn("feat/locked", remaining_branches)
        self.assertIn("feat/keep-me", remaining_branches)

        # Second run finds nothing left to prune
        second = run_prune(self.repo, "--json", "--keep", str(kept_wt), "--keep-branch", "feat/keep-me")
        self.assertEqual(second.returncode, 0, second.stderr)
        second_plan = json.loads(second.stdout)
        self.assertEqual([w for w in second_plan["worktrees"] if w["action"] == "remove"], [])
        self.assertEqual([b for b in second_plan["branches"] if b["action"] == "delete"], [])
        self.assertEqual(second_plan["prunable_admin"], [])

    def test_current_worktree_is_never_removed(self) -> None:
        current_wt = self.add_worktree("inside-me", "-b", "feat/inside", "origin/main")
        result = run_prune(current_wt, "--apply", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(current_wt)], ("keep", "current"))
        self.assertTrue(current_wt.exists())

    def test_include_gone_prunes_squash_merged_remote_deleted_branches(self) -> None:
        squashed_wt = self.add_worktree("squashed-pr", "-b", "feat/squashed", "origin/main")
        (squashed_wt / "change.txt").write_text("hello\n")
        git(squashed_wt, "add", "change.txt")
        git(squashed_wt, "commit", "-m", "squash candidate")
        git(squashed_wt, "push", "-u", "origin", "feat/squashed")

        # Simulate GitHub squash merge deleting the remote branch without ancestry
        git(self.repo, "push", "origin", "--delete", "feat/squashed")
        git(self.repo, "fetch", "--prune", "origin")

        # Without --include-gone, unmerged branch is kept
        default_run = run_prune(self.repo, "--json")
        self.assertEqual(default_run.returncode, 0, default_run.stderr)
        plan = json.loads(default_run.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in plan["worktrees"]}
        self.assertEqual(wt_by_path[str(squashed_wt)], ("keep", "unmerged"))

        # With --include-gone, clean [gone] worktree and branch are pruned
        gone_run = run_prune(self.repo, "--include-gone", "--apply", "--json")
        self.assertEqual(gone_run.returncode, 0, gone_run.stderr)
        gone_plan = json.loads(gone_run.stdout)
        wt_by_path = {entry["path"]: (entry["action"], entry["reason"]) for entry in gone_plan["worktrees"]}
        self.assertEqual(wt_by_path[str(squashed_wt)], ("remove", "upstream gone"))
        self.assertFalse(squashed_wt.exists())
        branches = set(
            git(self.repo, "for-each-ref", "--format=%(refname:short)", "refs/heads").stdout.splitlines()
        )
        self.assertNotIn("feat/squashed", branches)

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
