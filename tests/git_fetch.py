#!/usr/bin/python3
"""Contracts for scripts/git_fetch.py and the scripts that fetch with it, on two real repositories.

What another worktree's fetch does during one here is placed by the program that
serves the fetch, so nothing depends on timing."""
import contextlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import git_fetch
import script_loader

land = script_loader.load_repo_script(ROOT, "scripts/land-pr", name="land_pr")
train = script_loader.load_repo_script(ROOT, "scripts/merge-train", name="merge_train")
sentinel = script_loader.load_repo_script(ROOT, "scripts/main-build-sentinel", name="main_build_sentinel")

# Serves one fetch, running $FIXTURE_ROOT/advertised once it has read what
# origin offers but before the client hears it, or $FIXTURE_ROOT/wanted once the
# client has chosen, and so has read the refs it is about to set.
SERVER = r"""#!/usr/bin/python3 -I
import os, subprocess, sys
root = os.environ["FIXTURE_ROOT"]

def meanwhile(moment):
    script = os.path.join(root, moment)
    if os.path.exists(script):
        os.rename(script, script + ".ran")
        subprocess.run(["bash", "-e", script + ".ran"], check=True, stdin=subprocess.DEVNULL, stdout=sys.stderr)

server = subprocess.Popen(["git-upload-pack", *sys.argv[1:]], stdout=subprocess.PIPE)
offer = b""
while not offer.endswith(b"0000"):
    size = server.stdout.read(4)
    offer += size + server.stdout.read(max(int(size, 16) - 4, 0))
meanwhile("advertised")
os.write(1, offer)
answer = server.stdout.read(1)
if answer:
    meanwhile("wanted")
while answer:
    os.write(1, answer)
    answer = server.stdout.read1(65536)
sys.exit(server.wait())
"""


class GitFetch(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="git-fetch-", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.origin, self.repo = self.root / "origin.git", self.root / "repo"
        inherited = {name: value for name, value in os.environ.items() if not name.startswith(("GIT_", "CAGENTS_"))}
        environ = patch.dict(os.environ, {
            **inherited, "FIXTURE_ROOT": str(self.root), "HOME": str(self.root),
            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.invalid"}, clear=True)
        environ.start()
        self.addCleanup(environ.stop)
        self.sleeps = []
        self.on_sleep = lambda: None
        sleeper = patch.object(git_fetch.time, "sleep", lambda seconds: (self.sleeps.append(seconds), self.on_sleep()))
        sleeper.start()
        self.addCleanup(sleeper.stop)

        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.origin)], check=True)
        self.old = self.commit("old")
        self.move("main", self.old)
        subprocess.run(["git", "clone", "-q", str(self.origin), str(self.repo)], check=True)
        # Origin has all of these, and this repository none of them yet.
        self.new = self.commit("new", self.old)
        self.newer = self.commit("newer", self.new)
        self.feature = self.commit("feature", self.old)
        self.move("main", self.new)
        self.move("feature", self.feature)
        server = self.root / "server"
        server.write_text(SERVER)
        server.chmod(0o755)
        self.git("config", "remote.origin.uploadpack", str(server))
        # The older protocol, in which origin speaks first.
        self.git("config", "protocol.version", "0")

    def git(self, *args, where=None):
        return subprocess.run(["git", "-C", str(where or self.repo), *args], check=True, capture_output=True,
                              text=True).stdout.strip()

    def commit(self, message, *parents):
        """A commit in origin alone, with a file of its own."""
        blob = subprocess.run(["git", "-C", str(self.origin), "hash-object", "-w", "--stdin"], input=message,
                              check=True, capture_output=True, text=True).stdout.strip()
        tree = subprocess.run(["git", "-C", str(self.origin), "mktree"], input=f"100644 blob {blob}\t{message}\n",
                              check=True, capture_output=True, text=True).stdout.strip()
        return self.git("commit-tree", tree, "-m", message, *(word for parent in parents for word in ("-p", parent)),
                        where=self.origin)

    def move(self, branch, commit):
        self.git("update-ref", f"refs/heads/{branch}", commit, where=self.origin)

    def during_fetch(self, moment, script):
        (self.root / moment).write_text(script)

    def another_fetch(self, moment):
        """At MOMENT of the next fetch, main moves on and another worktree fetches that."""
        self.during_fetch(moment, f"git -C '{self.origin}' update-ref refs/heads/main {self.newer}\n"
                          f"git -C '{self.repo}' fetch -q origin "
                          "+refs/heads/main:refs/remotes/origin/main\n")

    def shared(self, branch="main"):
        return self.git("rev-parse", f"refs/remotes/origin/{branch}")

    def assert_fetched_beside_another(self, moment):
        self.assertTrue((self.root / f"{moment}.ran").exists(), "nothing else fetched meanwhile")
        self.assertEqual(self.shared(), self.newer)
        self.assertEqual(self.git("for-each-ref", "refs/worktree"), "")

    def test_a_landing_goes_on_when_another_fetch_moves_main(self):
        self.another_fetch("wanted")
        land.fetch(self.repo, "feature", self.feature)
        self.assertEqual(self.shared("feature"), self.feature)
        self.assert_fetched_beside_another("wanted")

    def test_a_landing_never_puts_main_back_to_an_older_commit(self):
        self.another_fetch("advertised")
        self.assertEqual(land.fetch_main(self.repo), self.new)
        self.assert_fetched_beside_another("advertised")

    def test_a_merge_train_goes_on_when_another_fetch_moves_main(self):
        self.git("branch", "change", self.old)
        self.another_fetch("wanted")
        output = io.StringIO()
        with patch.object(train.land, "touched_lanes", return_value=set()), \
                contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            status = train.main(["change", "--merge-only"], root=self.repo)
        self.assertEqual(status, 0, output.getvalue())
        self.assertIn(f"on main {self.new[:12]}", output.getvalue())
        self.assert_fetched_beside_another("wanted")

    def test_the_sentinel_checks_the_newest_main_when_another_fetch_moves_it(self):
        self.another_fetch("wanted")
        state = {}
        sentinel.queue_tip(self.repo, self.root, state)
        self.assertEqual(state["queue"], [self.newer])
        self.assert_fetched_beside_another("wanted")

    def test_a_ref_another_fetch_has_locked_is_tried_again(self):
        lock = self.repo / ".git/refs/remotes/origin/main.lock"
        self.during_fetch("wanted", f"touch '{lock}'\n")
        self.on_sleep = lambda: len(self.sleeps) == 2 and lock.unlink()
        self.assertEqual(land.fetch_main(self.repo), self.new)
        self.assertEqual(self.shared(), self.new)
        self.assertEqual(len(self.sleeps), 2)

    def test_a_lock_nobody_releases_is_reported_after_a_few_tries(self):
        (self.repo / ".git/refs/remotes/origin/main.lock").touch()
        with self.assertRaisesRegex(land.Stop, "main.lock': File exists"):
            land.fetch_main(self.repo)
        self.assertEqual(len(self.sleeps), git_fetch.TRIES)
        self.assertEqual(self.git("for-each-ref", "refs/worktree"), "")

    def test_any_other_failure_is_reported_at_once(self):
        refs = self.repo / ".git/refs/remotes/origin"
        refs.chmod(0o500)
        self.addCleanup(refs.chmod, 0o700)
        with self.assertRaisesRegex(land.Stop, "Permission denied"):
            land.fetch_main(self.repo)
        with self.assertRaisesRegex(land.Stop, "couldn't find remote ref refs/heads/gone"):
            land.fetch(self.repo, "gone", self.feature)
        self.assertEqual(self.sleeps, [])

    def test_a_branch_set_back_on_origin_is_followed(self):
        land.fetch(self.repo, "feature", self.feature)
        self.move("feature", self.old)
        self.move("main", self.old)
        land.fetch(self.repo, "feature", self.old)
        self.assertEqual((self.shared("feature"), self.shared()), (self.old, self.old))


if __name__ == "__main__":
    unittest.main()
