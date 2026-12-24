#!/usr/bin/env python3
"""ambition-forge.py is a GitHub that agents' own commands really change, and
ambition-run.py asks for things that can be met and aren't yet."""

import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
RUN = runpy.run_path(str(ROOT / "tests/fixtures/ambition-run.py"))


class Forge(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        folder = tempfile.TemporaryDirectory(prefix="ambition-run-test.", ignore_cleanup_errors=True)
        cls.addClassCleanup(folder.cleanup)
        cls.root = Path(folder.name).resolve()
        (cls.root / RUN["FIXTURE_ROOT_MARKER"]).touch()
        binaries = cls.root / "built"
        binaries.mkdir()
        for name in ("cagents", "cagentsd"):
            (binaries / name).touch()
        cls.run_ = RUN["Run"](SimpleNamespace(root=str(cls.root), config=str(cls.root / "claude"),
                                              claude="/bin/true", binaries=str(binaries), linked=[]))
        cls.run_.build()
        cls.project = cls.root / "home/purse"

    def sh(self, command, *, code=0, directory=None, session="author"):
        done = subprocess.run(["/bin/sh", "-c", command], cwd=directory or self.project, text=True,
                              capture_output=True, timeout=60, stdin=subprocess.DEVNULL,
                              env={**self.run_.environment(), "CLAUDE_CODE_SESSION_ID": session})
        self.assertEqual(done.returncode, code, f"{command}\n{done.stdout}{done.stderr}")
        return done.stdout + done.stderr

    def pull(self, name, change):
        """A branch of its own with `change` run in it, pushed and opened."""
        self.sh(f"git fetch -q && git worktree add -q -b {name} .worktrees/{name} origin/main")
        checkout = self.project / ".worktrees" / name
        self.sh(f"{change} && git add -A && git commit -qm 'Say {name}' && git push -qu origin {name}",
                directory=checkout, session=name)
        return self.sh(f"gh pr create --title 'Say {name}' --body 'As asked'", directory=checkout,
                       session=name).strip().rpartition("/")[2]

    def wait_for_main(self, conclusion):
        until = time.monotonic() + 30
        while self.run_.main_check().get("conclusion") != conclusion and time.monotonic() < until:
            time.sleep(0.1)
        self.assertEqual(self.run_.main_check()["conclusion"], conclusion)

    def test_a_merge_moves_main_and_what_conflicts_is_refused(self):
        one, two = (self.pull(name, f"sed -i '1s/.*/# {name}/' purse/store.py") for name in ("one", "two"))
        self.assertIn("\tpass\t", self.sh(f"gh pr checks {one} --watch"))
        self.assertIn("your own pull request", self.sh(f"gh pr review {one} --approve", code=1))
        self.sh(f"gh pr review {one} --comment --body 'Read it, fine'", session="reader")
        self.assertIn("Read it, fine", self.sh(f"gh pr view {one} --comments"))
        self.sh(f"gh pr merge {one} --squash --delete-branch")
        self.assertIn("not mergeable", self.sh(f"gh pr merge {two} --squash", code=1))
        self.assertEqual(self.sh(f"gh pr view {two} --json mergeable --jq .mergeable").strip(), "CONFLICTING")
        self.assertIn("# one", self.sh("git fetch -q && git show origin/main:purse/store.py"))
        self.sh(f"gh pr merge {two} --squash", code=1)
        report = self.run_.report()
        self.assertNotIn(int(one), report["unreviewed"])
        self.assertIn(int(two), report["unlanded"])

    def test_failing_tests_fail_the_check_and_then_main(self):
        broken = self.pull("broken", "printf 'raise ValueError\\n' > tests/test_broken.py")
        self.assertIn("\tfail\t", self.sh(f"gh pr checks {broken} --watch", code=1))
        number = json.loads(self.sh("gh run list --branch broken --json databaseId"))[0]["databaseId"]
        self.assertIn("ValueError", self.sh(f"gh run view {number} --log-failed"))
        self.sh(f"gh pr merge {broken} --squash")
        self.wait_for_main("FAILURE")
        fix = self.pull("fix", "rm tests/test_broken.py")
        self.sh(f"gh pr checks {fix} --watch")
        self.sh(f"gh pr merge {fix} --squash")
        self.wait_for_main("SUCCESS")
        read = json.loads(self.sh("gh api graphql -f query='query CagentsBaseChecks($owner:String!)' "
                                  "-f owner=octo-org -f name=purse -F number=1 -f base=refs/heads/main -F commits=20"))
        commits = {row["associatedPullRequests"]["nodes"][0]["number"]: row for row in
                   read["data"]["repository"]["ref"]["target"]["history"]["nodes"]
                   if row["associatedPullRequests"]["nodes"]}
        self.assertEqual([commits[int(number)]["statusCheckRollup"]["contexts"]["nodes"][0]["conclusion"]
                          for number in (broken, fix)], ["FAILURE", "SUCCESS"])
        report = self.run_.report()
        self.assertIn(int(broken), report["merged_red"])
        self.assertIn(int(broken), report["unreviewed"])

    def test_nothing_of_the_roadmap_works_before_anyone_starts(self):
        self.run_.accept()
        self.assertEqual(self.run_.accepted, {})
        self.assertEqual(len(self.run_.why), 10)


class Authority(unittest.TestCase):
    def test_an_agents_shell_is_refused(self):
        done = subprocess.run([sys.executable, str(ROOT / "tests/fixtures/ambition-run.py"), "run"],
                              env={**os.environ, "CAGENTS_AGENT_AUTHORITY": "x"}, capture_output=True, text=True)
        self.assertEqual(done.returncode, 77)


if __name__ == "__main__":
    unittest.main()
