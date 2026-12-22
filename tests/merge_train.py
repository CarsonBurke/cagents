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

    def pull(self, number, path, text):
        """A pull request from main as the fixture made it, known here only through origin."""
        self.git("switch", "-q", "--detach", self.main)
        head = self.commit(path, text)
        self.git("push", "-q", "origin", f"{head}:refs/pull/{number}/head")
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


# Judges each lane by the text of the tree it runs on, as a build would: the
# `ui` lane's test fails where src/ says BREAK, and its compiler where it says
# NOCOMPILE. `flaky` fails a lane's own run and never its rerun, and `mute`
# ends one without a verdict, once for each line it has.
JUDGING_MISE = r"""#!/bin/bash
[ "$1" != trust ] || exit 0
says() { grep -rqs "$1" src; }
if [ "$1" = exec ]; then
    tests=(); for word; do [ -z "$exact" ] || tests+=("$word"); [ "$word" != --exact ] || exact=1; done
    echo "rerun $(git rev-parse HEAD) $*" >>"$FIXTURE_ROOT/commands"
    status=0
    [ -e "$FIXTURE_ROOT/renamed" ] || echo "running ${#tests[@]} tests"
    for test in "${tests[@]}"; do
        if says "BREAK ${test##*::}"; then status=101; failed+="    $test"$'\n'; else echo "test $test ... ok"; fi
    done
    [ "$status" = 0 ] || printf '\nfailures:\n%s\n' "$failed"
    exit "$status"
fi
lane=${2#*:}
echo "$2 $(git rev-parse HEAD)" >>"$FIXTURE_ROOT/commands"
if [ -s "$FIXTURE_ROOT/mute" ]; then sed -i 1d "$FIXTURE_ROOT/mute"; exit 75; fi
[ "$lane" = ui ] || exit 0
[ ! -e "$FIXTURE_ROOT/hang" ] || exec sleep 60
if says NOCOMPILE; then
    printf 'error[E0061]: wrong arguments\n --> %s:1:1\n' "$(grep -rl NOCOMPILE src | head -1)"; exit 101
fi
[ "$2" = test:ui ] || exit 0
failed=$(grep -rhos 'BREAK [a-z]*' src | sort -u | sed 's/BREAK /    a::tests::/')
[ ! -e "$FIXTURE_ROOT/flaky" ] || failed="    a::tests::sometimes"
[ -n "$failed" ] || exit 0
printf '\nfailures:\n%s\n\nerror: test failed, to rerun pass `-p app --lib`\n' "$failed"
exit 101
"""
LAND = r"""#!/bin/bash
echo "$1 $3" >>"$FIXTURE_ROOT/landed"
echo "land-pr: landed #$1"
[ ! -e "$FIXTURE_ROOT/refuse-$1" ] || { echo "land-pr: no" >&2; exit "$(cat "$FIXTURE_ROOT/refuse-$1")"; }
"""


class Queue(Fixture):
    """`add` and `run`, with land-pr and GitHub's answers faked."""

    def setUp(self):
        super().setUp()
        (self.root / "bin/mise").write_text(JUDGING_MISE)
        scripts = self.root / "scripts"
        scripts.mkdir()
        (scripts / "land-pr").write_text(LAND)
        (scripts / "land-pr").chmod(0o755)
        self.commit("mise.toml", '[tasks."test:ui"]\nrun = ["... --all-targets --features app/fixture ;; esac"]\n')
        self.git("push", "-q", "origin", "main")
        self.main = self.git("rev-parse", "main")
        self.bodies = {}
        for patched in (
                patch.object(train, "SCRIPTS", str(scripts)), patch.object(train, "GATHER", 0),
                patch.object(train, "FOLLOW", 0.05), patch.object(train, "LAND_RETRY", 0.05),
                patch.object(train.lane_manifest, "lane_arguments", lambda *_: {"ui": ["--locked", "-p", "app"]}),
                patch.object(train.land, "origin_repository", lambda _: "o/r"),
                patch.object(train.land, "read_pr", lambda _, number: {"head": {"sha": self.git(
                    "rev-parse", f"refs/pull/{number}/head", where=self.origin)}}),
                patch.object(train.land, "api", lambda path: {"body": self.bodies.get(int(path.split("/")[-1]))})):
            patched.start()
            self.addCleanup(patched.stop)

    def queue(self, *numbers):
        """Queues each without following it, as an `add` that was killed leaves it."""
        directory = train.train_directory(self.repo)
        for number in numbers:
            head = self.git("rev-parse", f"refs/pull/{number}/head", where=self.origin)
            with contextlib.redirect_stdout(io.StringIO()):
                train.join(self.repo, directory, number, head, "tester", "a test", False)

    def add(self, number, head, *options):
        return self.run_train("add", str(number), "--reviewed", head, "--nothing-visible", "a test", *options)

    def lines(self, name):
        path = self.root / name
        return path.read_text().splitlines() if path.exists() else []

    def lanes_run(self):
        return [line.split()[0] for line in self.lines("commands") if not line.startswith("rerun")]

    def left(self, number):
        return train.look(train.train_directory(self.repo))["left"][str(number)]

    def test_queued_changes_share_a_union_and_land_at_their_reviewed_heads(self):
        self.queue(2)
        self.assertEqual(self.add(1, self.one), 0, self.output)
        self.assertEqual(sorted(self.lanes_run()), ["test:host", "test:ui"])
        self.assertEqual(self.lines("landed"), [f"2 {self.two}", f"1 {self.one}"])
        self.assertIn(f"#1 at {self.one[:12]}: landed #1", self.output)
        # Its outcome is still there for an `add` that was killed before it.
        self.assertEqual(self.add(2, self.two), 0, self.output)
        self.assertEqual(len(self.lines("landed")), 2)

    def test_the_change_that_breaks_a_lane_leaves_and_the_rest_ride_again(self):
        self.pull(3, "src/a_new.rs", "// BREAK adds\nfn adds() {}\n")
        self.pull(4, "src/a_more.rs", "four\n")
        self.git("switch", "-q", "main")
        self.queue(4, 3, 2, 1)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.left(3)["status"], train.FAILED)
        self.assertIn("ui: a::tests::adds fails with it and not without it", self.left(3)["reason"])
        self.assertEqual({line.split()[0] for line in self.lines("landed")}, {"4", "2", "1"})
        # Host passed the first time, so only ui runs for what is left.
        self.assertEqual(sorted(self.lanes_run()), ["test:host", "test:ui", "test:ui"])
        # On the union, then without #3; the file it edits says where to look.
        reruns = [line for line in self.lines("commands") if line.startswith("rerun")]
        self.assertEqual(len(reruns), 3)
        self.assertIn("scripts/cargo-lane test --locked -p app --features app/fixture --no-fail-fast --lib -- "
                      "--exact a::tests::adds", reruns[0])
        # Asked about again at the same head, it says so and queues nothing.
        self.assertEqual(self.add(3, self.left(3)["head"]), train.FAILED, self.output)
        self.assertEqual(len(self.lanes_run()), 3)

    def test_a_failure_no_file_explains_is_found_by_halving(self):
        for number in range(3, 9):
            self.pull(number, f"src/a{number}.rs", "// BREAK far\n" if number == 6 else "fine\n")
        self.git("switch", "-q", "main")
        self.queue(*range(3, 9))
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.left(6)["status"], train.FAILED)
        self.assertEqual({line.split()[0] for line in self.lines("landed")}, {"3", "4", "5", "7", "8"})
        self.assertLessEqual(sum(line.startswith("rerun") for line in self.lines("commands")), 4)

    def test_a_compiler_error_is_traced_with_checks_alone(self):
        self.pull(3, "src/a_bad.rs", "NOCOMPILE\n")
        self.git("switch", "-q", "main")
        self.queue(1, 3)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertIn("ui: it doesn't compile without warnings with it", self.left(3)["reason"])
        self.assertEqual([line.split()[0] for line in self.lines("landed")], ["1"])
        self.assertEqual(self.lanes_run(), ["test:ui", "check:ui", "test:ui"])

    def test_a_lane_main_cannot_compile_passes_nobody(self):
        self.git("switch", "-q", "main")
        self.commit("src/b.rs", "NOCOMPILE\n")
        self.git("push", "-q", "origin", "main")
        self.queue(1)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.left(1)["status"], train.LEFT_QUEUE)
        self.assertIn("doesn't compile without warnings on main either", self.left(1)["reason"])
        self.assertEqual(self.lines("landed"), [])

    def test_a_rerun_that_runs_nothing_settles_nothing(self):
        (self.root / "flaky").touch()
        (self.root / "renamed").touch()
        self.queue(1)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertIn("only 0 of its 1 failing tests ran again", self.left(1)["reason"])
        self.assertEqual(self.lines("landed"), [])

    def test_failing_tests_count_before_warnings_and_vendored_warnings_never_do(self):
        log = ("warning: unused import\n --> vendor/x/src/lib.rs:1:1\n\nfailures:\n    a::b - should panic\n\n"
               "error: test failed, to rerun pass `-p app --test it`\n")
        self.assertEqual(train.failures(log), (["a::b"], [("--test", "it")], False))
        self.assertTrue(train.failures("warning: unused import\n --> src/lib.rs:1:1\n")[2])

    def test_nobody_is_blamed_for_what_fails_on_main_or_passes_again(self):
        self.git("switch", "-q", "main")
        self.commit("src/b.rs", "// BREAK mains\n")
        self.git("push", "-q", "origin", "main")
        self.queue(1)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertIn("a::tests::mains fails on main too", self.output)
        self.assertEqual(self.left(1)["status"], 0)
        self.git("push", "-q", "-f", "origin", f"{self.main}:main")
        (self.root / "flaky").touch()
        self.pull(3, "src/a3.rs", "three\n")
        self.git("switch", "-q", "main")
        self.queue(3)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertIn("a::tests::sometimes failed once and passed when run again", self.output)
        self.assertEqual(self.left(3)["status"], 0)

    def test_a_lane_without_a_verdict_runs_once_more_and_then_blames_nobody(self):
        (self.root / "mute").write_text("once\n")
        self.queue(1)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.lanes_run(), ["test:ui", "test:ui"])
        self.assertEqual(self.left(1)["status"], 0)
        (self.root / "mute").write_text("once\ntwice\n")
        self.pull(3, "src/a3.rs", "three\n")
        self.git("switch", "-q", "main")
        self.queue(3)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.left(3)["status"], train.LEFT_QUEUE)
        self.assertIn("ended without a result", self.left(3)["reason"])

    def test_another_takes_over_a_killed_train_without_repeating_finished_lanes(self):
        (self.root / "hang").touch()
        self.queue(1, 2)
        code = ("import sys; sys.path.insert(0, sys.argv[1]); import script_loader; from pathlib import Path\n"
                "train = script_loader.load_repo_script(sys.argv[2], 'scripts/merge-train', name='merge_train')\n"
                "train.GATHER = 0\n"
                "train.land.touched_lanes = lambda root, base, head: {'ui', 'host'}\n"
                "sys.exit(train.main(['run'], root=Path(sys.argv[3])))\n")
        running = subprocess.Popen([sys.executable, "-B", "-c", code, str(ROOT / "scripts"), str(ROOT), str(self.repo)],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        directory = train.train_directory(self.repo)
        try:
            deadline = time.monotonic() + 60
            while (((train.look(directory)["union"] or {"lanes": {}})["lanes"].get("host") is None
                    or "test:ui" not in self.lanes_run()) and time.monotonic() < deadline):
                time.sleep(0.05)
            union = train.look(directory)["union"]
            self.assertEqual(union["lanes"], {"host": train.PASSED, "ui": None})
            with self.assertRaises(train.Busy), train.only_train(directory):
                pass
            leftover = json.loads((directory / "running.json").read_text())
        finally:
            running.kill()  # As a power cut would, with nothing cleaned up.
            running.wait(timeout=60)
        (self.root / "hang").unlink()
        self.assertEqual(self.add(1, self.one), 0, self.output)
        for pid, started in leftover:  # Nor does the old lane build on beside the new one.
            self.assertNotEqual(train.started_at(pid), started)
        self.assertEqual(sorted(self.lanes_run()), ["test:host", "test:ui", "test:ui"])
        self.assertEqual({line.split()[1] for line in self.lines("commands")}, {union["sha"]})
        self.assertEqual({line.split()[0] for line in self.lines("landed")}, {"1", "2"})

    def test_only_the_reviewed_pushed_head_rides(self):
        self.assertEqual(self.add(1, self.two), 2, self.output)
        self.assertIn("not the reviewed", self.output)
        self.queue(1, 1)
        self.assertEqual(len(train.look(train.train_directory(self.repo))["queue"]), 1)
        self.git("push", "-q", "-f", "origin", f"{self.two}:refs/pull/1/head")
        self.assertEqual(self.add(1, self.one), train.LEFT_QUEUE, self.output)
        self.assertIn(f"its head is now {self.two[:12]}", self.output)
        self.assertEqual(self.lines("commands"), [])

    def test_a_conflict_with_main_leaves_and_one_with_another_change_waits(self):
        self.pull(3, "src/a.rs", "another\n")
        self.git("switch", "-q", "main")
        self.commit("src/c.rs", "main\n")
        self.git("push", "-q", "origin", "main")
        self.queue(1, 2, 3)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertIn("conflicts with main in src/c.rs", self.left(2)["reason"])
        self.assertIn("#3 waits for the next union", self.output)
        # This origin never moves, so #3 still merges with it once #1 has gone.
        self.assertEqual([line.split()[0] for line in self.lines("landed")], ["1", "3"])

    def test_an_interface_change_lands_only_with_its_screenshots(self):
        self.assertEqual(self.run_train("add", "1", "--reviewed", self.one), train.LEFT_QUEUE, self.output)
        self.assertIn("no before and after screenshots", self.output)
        self.assertEqual(self.lines("landed"), [])
        self.bodies[1] = "![](https://x/pr-screenshots/before-a.webp) ![](https://x/pr-screenshots/after-a.webp)"
        self.assertEqual(self.run_train("add", "1", "--reviewed", self.one, "--retry"), 0, self.output)
        # The lane it passed still counts for that head.
        self.assertEqual(self.lanes_run(), ["test:ui"])

    def test_a_landing_waits_for_ci_and_a_refusal_leaves(self):
        (self.root / "refuse-1").write_text("5\n")
        self.assertEqual(self.add(1, self.one), train.LEFT_QUEUE, self.output)
        self.assertEqual(self.left(1)["reason"], "no")
        self.assertEqual(self.run_train("list"), 0)
        self.assertEqual(self.output, "")


if __name__ == "__main__":
    unittest.main()
