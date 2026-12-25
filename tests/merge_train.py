#!/usr/bin/python3
"""Offline contracts for scripts/merge-train: disposable Git history, a fake mise."""
import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

train = script_loader.load_repo_script(ROOT, "scripts/merge-train", name="merge_train")

# `mise trust`, or `mise run test:LANE`: prints what the fixture says that
# lane prints and fails if it says anything, and records what it ran on. The
# fixture can make it hang, with a child as a build has, or edit the worktree.
FAKE_MISE = r"""#!/bin/bash
[ "$1" = run ] || exit 0
lane=${2#test:}
if [ -e "$FIXTURE_ROOT/hang" ]; then
    hang() { trap 'echo "$1" >>"$FIXTURE_ROOT/stopped"; exit 143' TERM; for _ in {1..600}; do sleep 0.1; done; }
    hang child &
    printf '%s %s\n' "$lane" "$CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS" >>"$FIXTURE_ROOT/ran"
    hang "$lane"
fi
printf '%s %s\n' "$lane" "$(git rev-parse HEAD)" >>"$FIXTURE_ROOT/ran"
[ ! -e "$FIXTURE_ROOT/meddle" ] || . "$FIXTURE_ROOT/meddle"
[ ! -e "$FIXTURE_ROOT/$lane.out" ] || { cat "$FIXTURE_ROOT/$lane.out"; exit 101; }
"""

COMPILE_ERROR = """    Checking app v0.0.0
\x1b[1m\x1b[91merror[E0061]\x1b[0m: this function takes 5 arguments but 4 were supplied
   \x1b[94m--> \x1b[0msrc/a.rs:12:9
    |
error: could not compile `app` (lib test) due to 1 previous error
"""
TEST_FAILURE = """test a::tests::adds ... FAILED

failures:

---- a::tests::adds stdout ----
thread 'a::tests::adds' panicked at src/a.rs:3:5:

failures:
    a::tests::adds
    gone::nowhere

test result: FAILED. 10 passed; 2 failed
"""


class Fixture(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="merge-train-", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.origin, self.repo = self.root / "origin.git", self.root / "repo"
        (self.root / "bin").mkdir()
        mise = self.root / "bin/mise"
        mise.write_text(FAKE_MISE)
        mise.chmod(0o755)
        inherited = {name: value for name, value in os.environ.items()
                     if not name.startswith(("GIT_", "CAGENTS_"))}
        environ = patch.dict(os.environ, {
            **inherited, "PATH": f"{self.root}/bin:/usr/bin:/bin", "FIXTURE_ROOT": str(self.root),
            "HOME": str(self.root), "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.invalid"}, clear=True)
        environ.start()
        self.addCleanup(environ.stop)
        # Which lanes a change reaches is land-pr's to decide, and tested there.
        lanes = patch.object(train.land, "touched_lanes", lambda root, base, head: {
            "ui" if path.startswith("src/a") else "host" for path in self.git(
                "diff", "--name-only", base, head).splitlines() if path.startswith("src/")})
        lanes.start()
        self.addCleanup(lanes.stop)

        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.origin)], check=True)
        subprocess.run(["git", "clone", "-q", str(self.origin), str(self.repo)], check=True, capture_output=True)
        self.commit(".gitignore", "/.worktrees/\n")
        self.commit("src/a.rs", "one\n")
        self.commit("src/b.rs", "fn adds() {}\n")
        self.git("push", "-q", "origin", "main")
        self.main = self.git("rev-parse", "main")
        self.one = self.pull(1, "src/a.rs", "fn adds() {}\n")
        self.two = self.pull(2, "src/c.rs", "two\n")
        self.git("switch", "-q", "main")

    def git(self, *args, where=None):
        return subprocess.run(["git", "-C", str(where or self.repo), *args], check=True, capture_output=True,
                              text=True).stdout.strip()

    def commit(self, path, text):
        (self.repo / path).parent.mkdir(exist_ok=True)
        (self.repo / path).write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", path)
        return self.git("rev-parse", "HEAD")

    def pull(self, number, path, text, also=None):
        """A pull request from main as the fixture made it, known here only through origin."""
        self.git("switch", "-q", "--detach", self.main)
        if also:
            (self.repo / also).write_text("also\n")
        head = self.commit(path, text)
        self.git("push", "-q", "--force", "origin", f"{head}:refs/pull/{number}/head")
        return head

    def run_train(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            status = train.main(list(args), root=self.repo)
        self.output = out.getvalue()
        return status

    def ran(self):
        path = self.root / "ran"
        return dict(line.split() for line in path.read_text().splitlines()) if path.exists() else {}


class MergeTrain(Fixture):
    def test_every_lane_the_changes_reach_runs_once_on_their_union(self):
        self.assertEqual(self.run_train("1", "2"), 0, self.output)
        ran = self.ran()
        self.assertEqual(set(ran), {"ui", "host"})
        union, = set(ran.values())
        self.assertEqual(self.git("show", f"{union}:src/a.rs"), "fn adds() {}")
        self.assertEqual(self.git("show", f"{union}:src/c.rs"), "two")
        self.assertIn(f"#1 {self.one}: ui passed", self.output)
        self.assertIn(f"#2 {self.two}: host passed", self.output)
        # The caller's checkout and origin are as they were.
        self.assertEqual(self.git("symbolic-ref", "--short", "HEAD"), "main")
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertEqual(self.git("for-each-ref", "refs/heads", where=self.origin).count("\n"), 0)

    def test_the_union_starts_from_main_as_it_is_now(self):
        self.commit("landed", "since\n")
        self.git("push", "-q", "origin", "main")
        self.git("update-ref", "refs/remotes/origin/main", self.main)
        self.assertEqual(self.run_train("1"), 0, self.output)
        self.assertEqual(self.git("show", f"{self.ran()['ui']}:landed"), "since")

    def test_a_conflicting_change_is_left_out_and_the_rest_still_run(self):
        self.pull(3, "src/a.rs", "another\n")
        self.git("switch", "-q", "main")
        self.assertEqual(self.run_train("1", "3", "2"), train.LEFT_OUT, self.output)
        self.assertRegex(self.output, r"#3 \w+: LEFT OUT, conflicts in\n +src/a.rs \(edited by #1\)")
        self.assertIn(f"on main {self.main[:12]}", self.output)
        self.assertIn("2 of 3 changes", self.output)
        self.assertIn(f"#2 {self.two}: host passed", self.output)

    def test_a_conflict_with_main_alone_says_so(self):
        self.git("switch", "-q", "main")
        self.commit("src/ä.rs", "main\n")
        self.git("push", "-q", "origin", "main")
        self.pull(3, "src/ä.rs", "another\n")
        self.assertEqual(self.run_train("3"), train.LEFT_OUT, self.output)
        self.assertIn("src/ä.rs (edited by main since)", self.output)
        self.assertEqual(self.ran(), {})

    def test_a_change_reaches_the_lanes_of_where_main_moved_its_files(self):
        self.commit("src/b.rs", "".join(f"line {number}\n" for number in range(20)))
        self.git("push", "-q", "origin", "main")
        self.main = self.git("rev-parse", "main")
        edited = self.pull(3, "src/b.rs", "".join(f"line {number}\n" for number in range(19)) + "edited\n")
        self.git("switch", "-q", "main")
        self.git("mv", "src/b.rs", "src/a_moved.rs")
        self.git("commit", "-q", "-m", "move")
        self.git("push", "-q", "origin", "main")
        self.assertEqual(self.run_train("3"), 0, self.output)
        self.assertIn(f"#3 {edited}: host passed, ui passed", self.output)

    def test_no_lane_counts_if_the_worktree_changed_while_they_ran(self):
        for meddling in ("echo edited >src/a.rs", "git commit -q --allow-empty -m other"):
            with self.subTest(meddling=meddling):
                (self.root / "meddle").write_text(meddling + "\n")
                self.assertEqual(self.run_train("1"), 1, self.output)
                self.assertIn("none of them counts", self.output)
                self.assertNotIn(self.one, self.output)
                self.git("reset", "-q", "--hard", where=self.repo / ".worktrees/merge-train")

    def test_a_failure_names_errors_and_tests_and_who_edits_them(self):
        (self.root / "ui.out").write_text(COMPILE_ERROR)
        (self.root / "host.out").write_text(TEST_FAILURE)
        self.assertEqual(self.run_train("1", "2"), train.FAILED, self.output)
        self.assertIn(f"#1 {self.one}: ui FAILED", self.output)
        self.assertIn("src/a.rs:12: this function takes 5 arguments but 4 were supplied (edited by #1)", self.output)
        self.assertIn("test a::tests::adds (src/a.rs, edited by #1; src/b.rs, edited by none of them)", self.output)
        self.assertIn("test gone::nowhere (source not found)", self.output)
        # The compiler's summary line has no place to look.
        self.assertNotIn("could not compile", self.output)

    def test_a_local_branch_rides_at_its_own_head(self):
        self.git("branch", "unpushed", self.two)
        self.assertEqual(self.run_train("unpushed"), 0, self.output)
        self.assertIn(f"unpushed {self.two}: host passed", self.output)

    def test_named_lanes_replace_those_reached_and_the_report_says_what_did_not_run(self):
        self.assertEqual(self.run_train("1", "2", "--lanes", "host"), 0, self.output)
        self.assertEqual(set(self.ran()), {"host"})
        self.assertIn(f"#1 {self.one}: ui not run", self.output)

    def test_merge_only_builds_nothing(self):
        self.assertEqual(self.run_train("1", "2", "--merge-only"), 0, self.output)
        self.assertEqual(self.ran(), {})
        self.assertFalse((self.repo / ".worktrees").exists())

    def test_evidence_builds_the_union_and_its_failure_fails_the_train(self):
        self.git("switch", "-q", "--detach", self.main)
        tool = self.repo / "scripts/native-evidence"
        tool.parent.mkdir()
        tool.write_text('#!/bin/sh\necho "$*" >"$FIXTURE_ROOT/evidence"\nexit 1\n')
        tool.chmod(0o755)
        head = self.commit("src/a.rs", "tool\n")
        self.git("branch", "tooled", head)
        self.git("switch", "-q", "main")
        task = self.root / "task"
        self.assertEqual(self.run_train("tooled", "--evidence", str(task)), train.FAILED, self.output)
        self.assertEqual((self.root / "evidence").read_text().strip(),
                         f"--remote fw16 --task {task} build after {self.ran()['ui']}")
        self.assertIn(f"tooled {head}: ui passed", self.output)

    def test_its_worktree_is_reused_but_never_with_edits_in_it(self):
        self.assertEqual(self.run_train("1"), 0, self.output)
        self.assertEqual(self.run_train("2"), 0, self.output)
        worktree = self.repo / ".worktrees/merge-train"
        union = self.ran()["host"]
        self.assertEqual(self.git("show", f"{union}:src/c.rs"), "two")
        self.assertEqual(self.git("show", f"{union}:src/a.rs"), "one")
        (worktree / "src/a.rs").write_text("edited\n")
        self.assertEqual(self.run_train("1"), 2, self.output)
        self.assertIn("uncommitted changes", self.output)

    def test_a_deleted_worktree_is_made_again_and_a_leftover_folder_is_refused(self):
        self.assertEqual(self.run_train("1"), 0, self.output)
        worktree = self.repo / ".worktrees/merge-train"
        shutil.rmtree(worktree)
        self.assertEqual(self.run_train("1"), 0, self.output)
        shutil.rmtree(worktree)
        (worktree / "target").mkdir(parents=True)
        self.assertEqual(self.run_train("1"), 2, self.output)
        self.assertIn("is not a Git worktree", self.output)
        # Git run there would have acted on the caller's checkout.
        self.assertEqual(self.git("symbolic-ref", "--short", "HEAD"), "main")

    def test_repairing_its_worktree_keeps_the_records_of_other_missing_ones(self):
        self.assertEqual(self.run_train("1"), 0, self.output)
        theirs = self.repo / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(theirs))
        shutil.rmtree(theirs)
        # A train ended while it was changing its own, which was then deleted.
        (self.repo / ".git/merge-train/changing-worktree").touch()
        shutil.rmtree(self.repo / ".worktrees/merge-train")
        self.assertEqual(self.run_train("1"), 0, self.output)
        # Its record may hold the only trace of somebody's staged work.
        self.assertIn(str(theirs), self.git("worktree", "list"))

    def test_bad_requests_run_nothing(self):
        for arguments in (("missing",), ("1", "1"), ("1", "--lanes", "gui"), ("1", "--lanes", "")):
            with self.subTest(arguments=arguments):
                try:
                    status = self.run_train(*arguments)
                except SystemExit as stop:
                    status = stop.code
                self.assertEqual(status, 2)
        self.assertEqual(self.ran(), {})

    def test_stopping_it_stops_its_builds_and_a_second_train_waits_its_turn(self):
        (self.root / "hang").touch()
        # A caller that ignores HUP, as nohup does, keeps ignoring it.
        code = ("import sys; sys.path.insert(0, sys.argv[1]); import script_loader, signal; from pathlib import Path\n"
                "train = script_loader.load_repo_script(sys.argv[2], 'scripts/merge-train', name='merge_train')\n"
                "train.land.touched_lanes = lambda *_: {'ui'}\n"
                "signal.signal(signal.SIGHUP, signal.SIG_IGN)\n"
                "train.end_on_signals()\n"
                "sys.exit(train.main(['1'], root=Path(sys.argv[3])))\n")
        running = subprocess.Popen([sys.executable, "-B", "-c", code, str(ROOT / "scripts"), str(ROOT), str(self.repo)],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 60
            while not self.ran() and time.monotonic() < deadline:
                time.sleep(0.05)
            self.assertEqual(self.ran(), {"ui": train.BUILD_SECONDS})
            self.assertEqual(self.run_train("2"), 2, self.output)
            self.assertIn("another merge train is running", self.output)
            # Only the worktree is one train's at a time.
            self.assertEqual(self.run_train("2", "--merge-only"), 0, self.output)
            running.send_signal(signal.SIGHUP)
            with self.assertRaises(subprocess.TimeoutExpired):
                running.wait(timeout=0.5)
        finally:
            running.send_signal(signal.SIGTERM)
            status = running.wait(timeout=60)
        self.assertEqual(status, 128 + signal.SIGTERM)
        self.assertEqual(sorted((self.root / "stopped").read_text().split()), ["child", "ui"])

    def test_the_build_gate_tells_a_running_trains_builds_from_others(self):
        offload = script_loader.load_repo_script(ROOT, "scripts/cargo-offload", name="cargo_offload", register=False)
        with tempfile.TemporaryDirectory() as root:
            root = os.path.realpath(root)
            common, own = Path(root, ".git"), os.path.join(root, ".worktrees/merge-train")
            common.mkdir()
            os.makedirs(own)
            build = offload.Offload("stand-in", None, {})
            self.assertFalse(build.in_train(own))
            build.common_directory = str(common)
            self.assertFalse(build.in_train(own))
            with train.only_train(common / "merge-train"):
                self.assertTrue(build.in_train(own))
                self.assertFalse(build.in_train(root))
            self.assertFalse(build.in_train(own))

    def test_a_train_cut_off_midway_stops_no_later_one(self):
        self.assertEqual(self.run_train("1"), 0, self.output)
        directory, worktree = self.repo / ".git/merge-train", self.repo / ".worktrees/merge-train"
        lock = Path(self.git("rev-parse", "--path-format=absolute", "--git-path", "index.lock", where=worktree))
        for damage in (lambda: (lock.touch(), (worktree / "src/a.rs").write_text("half\n")),
                       lambda: (worktree / ".git").unlink()):
            damage()
            (directory / "changing-worktree").touch()
            (directory / "running.json").touch()  # Empty, as a power cut can leave a file.
            with patch.object(train, "STOPPING", 0.1):
                self.assertEqual(self.run_train("2"), 0, self.output)

    def test_a_lane_a_killed_train_left_running_is_stopped(self):
        left = subprocess.Popen(["sleep", "60"], start_new_session=True)
        self.addCleanup(left.wait)
        self.addCleanup(left.kill)
        directory = train.train_directory(self.repo)
        train.save(directory / "running.json", [(left.pid, train.started_at(left.pid))])
        with patch.object(train, "STOPPING", 5), train.only_train(directory), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(left.wait(timeout=10), -signal.SIGTERM)


if __name__ == "__main__":
    unittest.main()
