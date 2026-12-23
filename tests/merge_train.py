#!/usr/bin/python3
"""Offline contracts for scripts/merge-train: disposable Git history, a fake mise."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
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


# Judges each lane by the text of the tree it runs on, as a build would. In
# the `ui` lane, `BREAK x` fails the test x and `TARGET` adds a harness whose
# test fails; NOCOMPILE, NEEDS without PROVIDES, or `calls x` without `fn x` is
# refused by the compiler; WARN only fails the lane once its tests have run.
# Files in the fixture stand for what a tree can't: `flaky` fails a test in a
# lane's own run only, after which `crash` kills a harness and `cut` the run,
# and each line of `mute` ends one lane without a word.
JUDGING_MISE = r"""#!/bin/bash
[ "$1" != trust ] || exit 0
says() { grep -rqswE "$1" src; }
compile() {
    if says NOCOMPILE || { says NEEDS && ! says PROVIDES; }; then
        printf 'error[E0061]: wrong arguments\n --> %s:1:1\n' "$(grep -rlwE 'NOCOMPILE|NEEDS' src | head -1)"; exit 101
    fi
    while IFS=: read -r path line text; do
        ! says "fn ${text##* }\b" || continue
        printf 'error[E0425]: cannot find function `%s` in this scope\n --> %s:%s:1\n' "${text##* }" "$path" "$line"
        exit 101
    done < <(grep -rnE 'calls [a-z]+$' src)
}
failed=0
report() {
    [ "$#" -gt 1 ] || return 0
    printf '\nfailures:\n'; printf '    %s\n' "${@:2}"
    printf '\nerror: test failed, to rerun pass `-p app %s`\n' "$1"; failed=$((failed + 1))
}
finish() {
    ! says WARN || printf "cargo-lane: 1 warning from the workspace's crates; main's build check fails on them\n"
    [ "$failed" != 0 ] || { ! says WARN; exit; }
    printf 'error: %s target failed:\n' "$failed"; exit 101; }
if [ "$1" = exec ]; then
    tests=(); for word; do [ -z "$exact" ] || tests+=("$word"); [ "$word" != --exact ] || exact=1; done
    echo "rerun $(git rev-parse HEAD) $*" >>"$FIXTURE_ROOT/commands"
    if [[ " $* " = *" --test new_it "* ]] && ! says TARGET; then
        echo 'error: no test target named `new_it` in default-run packages'; exit 101
    fi
    compile
    [ -e "$FIXTURE_ROOT/renamed" ] || echo "running ${#tests[@]} tests"
    lib=() new=()
    for test in "${tests[@]}"; do
        if [ "$test" = fresh ]; then new+=(fresh); elif says "BREAK ${test##*::}"; then lib+=("$test"); fi
    done
    report --lib "${lib[@]}"; report "--test new_it" "${new[@]}"
    finish
fi
lane=${2#*:} what=$2
[[ " $* " != *" --no-run "* ]] || what=build:$lane
echo "$ON$what $(git rev-parse HEAD)" >>"$FIXTURE_ROOT/commands"
if [ -s "$FIXTURE_ROOT/mute" ]; then sed -i 1d "$FIXTURE_ROOT/mute"; exit 75; fi
[ "$what" != "$(cat "$FIXTURE_ROOT/hang" 2>/dev/null)" ] || exec sleep 60
[ "$lane" = ui ] || exit 0
compile
[ "$what" = test:ui ] || finish
lib=($(grep -rhosE 'BREAK [a-z]+' src | sort -u | sed 's/BREAK /a::tests::/'))
[ -z "$ON" ] || [ ! -e "$FIXTURE_ROOT/skips" ] || lib=("${lib[@]/a::tests::speaks/}") lib=(${lib[@]})
[ ! -e "$FIXTURE_ROOT/flaky" ] || lib+=(a::tests::sometimes)
report --lib "${lib[@]}"
[ ! -e "$FIXTURE_ROOT/cut" ] || exit 255
if [ -e "$FIXTURE_ROOT/crash" ]; then
    printf 'error: test failed, to rerun pass `-p app --test it`\n\nCaused by:\n'
    printf "  process didn't exit successfully: \`it\` (signal: 11, SIGSEGV: invalid memory reference)\n"
    failed=$((failed + 1))
fi
if says TARGET; then report "--test new_it" fresh; fi
finish
"""
# Squash-merges onto the fixture's origin, as the real one does on GitHub.
LAND = r"""#!/bin/bash
if [[ " $* " = *" --dry-run "* ]]; then
    echo "$1" >>"$FIXTURE_ROOT/checked"
    [ -s "$FIXTURE_ROOT/deny-$1" ] || { echo "land-pr: dry run: checks passed"; exit 0; }
    sed 1d "$FIXTURE_ROOT/deny-$1"; exit "$(head -1 "$FIXTURE_ROOT/deny-$1")"
fi
echo "$*" >>"$FIXTURE_ROOT/landings"
if [ -s "$FIXTURE_ROOT/refuse-$1" ]; then
    status=$(head -1 "$FIXTURE_ROOT/refuse-$1"); sed 1d "$FIXTURE_ROOT/refuse-$1"; rm "$FIXTURE_ROOT/refuse-$1"
    [ "$status" != merged ] || touch "$FIXTURE_ROOT/merged-$1"
    exit "${status/merged/5}"
fi
git fetch -q origin main && base=$(git rev-parse FETCH_HEAD) && tree=$(git merge-tree --write-tree "$base" "$3") &&
    git push -q origin "$(git commit-tree "$tree" -p "$base" -m "#$1"):refs/heads/main" || exit 1
echo "$1 $3" >>"$FIXTURE_ROOT/landed"
echo "land-pr: landed #$1"
"""
# GitHub's side of a lane: a run of its own for each request, which ends as the
# lane would here.
RUST_CI = r"""#!/bin/bash
echo "$*" >>"$FIXTURE_ROOT/hosted"
case $1 in
    request) [ ! -e "$FIXTURE_ROOT/offline" ] || { echo "rust-ci: no such workflow" >&2; exit 2; }
        sha=$(git ls-remote --exit-code origin "refs/heads/$2") || exit 3; sha=${sha%%[[:space:]]*}
        run=$(grep -s " $2 $sha" "$FIXTURE_ROOT/runs"); run=${run%% *}
        if [ -n "$run" ]; then
            printf "%s at $sha ($2): https://github.com/o/r/actions/runs/$run is already running or queued\n" ${4//,/ }
        else
            run=$(($(cat "$FIXTURE_ROOT/runs" 2>/dev/null | wc -l) + 1)); echo "$run $2 $sha $4" >>"$FIXTURE_ROOT/runs"
            echo "$4 at $sha ($2): https://github.com/o/r/actions/runs/$run"
        fi ;;
    await) [ "$5" = "$(git rev-parse HEAD)" ] || exit 4
        [ "$3" != "$(cat "$FIXTURE_ROOT/slow" 2>/dev/null)" ] || exec sleep 60
        echo "$2 $3" >>"$FIXTURE_ROOT/ended"
        [ ! -s "$FIXTURE_ROOT/unjudged" ] || { rm "$FIXTURE_ROOT/unjudged"; exit 75; }
        if [ "$3" = "$(cat "$FIXTURE_ROOT/older" 2>/dev/null)" ]; then
            echo "hosted-test:$3 $5" >>"$FIXTURE_ROOT/commands"
            printf 'error[E0658]: use of an unstable feature\n --> src/a.rs:1:1\n'; exit 101
        fi
        [ ! -e "$FIXTURE_ROOT/skips" ] || [ "$3" != ui ] || echo "rust-ci: skipped a::tests::speaks: skipped: no tool"
        exec env ON=hosted- mise run "test:$3" ;;
esac
"""
# What GitHub answers about those runs. One is over once each of its lanes is.
GH = r"""#!/usr/bin/python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ["FIXTURE_ROOT"])
def lines(name):
    return (root / name).read_text().splitlines() if (root / name).exists() else []
if (root / "unreachable").exists():
    sys.exit("HTTP 502")
path = sys.argv[-1]
if path.endswith("/cancel"):
    with open(root / "cancelled", "a") as file:
        print(path.split("/")[-2], file=file)
    sys.exit()
branch = path.split("branch=")[1].replace("%2F", "/")
runs = [line.split() for line in lines("runs")]
print("HTTP/2.0 200 OK\n\n" + json.dumps({"workflow_runs": [
    {"id": int(run), "head_branch": name, "status": "completed" if run in lines("cancelled") or all(
        f"{run} {lane}" in lines("ended") for lane in lanes.split(",")) else "in_progress"}
    for run, name, _, lanes in runs if name == branch]}))
"""


class Queue(Fixture):
    """`add` and `run`, with land-pr and GitHub's answers faked."""

    def setUp(self):
        super().setUp()
        self.output = ""
        self.closed, self.pushed = set(), {}
        (self.root / "bin/mise").write_text(JUDGING_MISE)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for path, text in ((scripts / "land-pr", LAND), (scripts / "rust-ci", RUST_CI),
                           (self.root / "bin/gh", GH)):
            path.write_text(text)
            path.chmod(0o755)
        self.commit("mise.toml", '[tasks."test:ui"]\nrun = ["... --all-targets --features app/fixture ;; esac"]\n')
        self.git("push", "-q", "origin", "main")
        self.main = self.git("rev-parse", "main")
        self.bodies, self.checks, self.runs, self.jobs = {}, {}, {}, []

        def lanes(root, base, head):
            return {"ui" if path.startswith("src/a") else "cli" if path.startswith("src/cli") else "host"
                    for path in self.git("diff", "--no-renames", "--name-only", base, head).splitlines()
                    if path.startswith("src/")}

        for name, value in (("SCRIPTS", str(scripts)), ("GATHER", 0), ("FOLLOW", 0.05), ("LAND_RETRY", 0.05),
                            ("STOPPING", 5), ("HOSTED_LANES", set())):
            self.patch(train, name, value)
        self.patch(train.lane_manifest, "lane_arguments", lambda *_: {"ui": ["--locked", "-p", "app"]})
        self.patch(train.land, "touched_lanes", lanes)
        self.patch(train.land, "origin_repository", lambda _: "o/r")
        self.patch(train.land, "read_pr", lambda _, number: self.pr(number))
        self.patch(train.land, "api", self.api)

    def patch(self, *arguments):
        patched = patch.object(*arguments)
        patched.start()
        self.addCleanup(patched.stop)

    def pr(self, number):
        return {"number": number, "head": {"sha": self.head(number), "ref": f"pr-{number}"},
                "body": self.bodies.get(number),
                "merged": (self.root / f"merged-{number}").exists()}

    def api(self, path):
        if "/pulls?state=open&" in path:
            numbers = [int(ref.split("/")[2]) for ref in
                       self.git("for-each-ref", "--format=%(refname)", "refs/pull", where=self.origin).splitlines()]
            page = int(path.split("&page=")[1]) - 1
            still = [self.pr(number) for number in numbers if number not in self.closed | {*self.landed()}]
            return still[page * train.PAGE:][:train.PAGE]
        if "/pulls/" in path:
            return self.pr(int(path.split("/")[-1]))
        if "/actions/jobs/" in path:
            return {"steps": [{"name": name, "conclusion": conclusion} for name, conclusion in
                              zip(("Set up job", *train.CI_STEPS), ("success", *self.jobs[int(path.split("/")[-1])]))]}
        if "/actions/runs?" in path:
            head = path.split("head_sha=")[1].split("&")[0]
            return {"workflow_runs": [{"conclusion": end, "head_branch": self.pushed.get(head)}
                                      for end in self.runs.get(head, ["success"])]}
        # Each check ends as its job did: `skip` is a lane its plan left out.
        ends = {"pass": ("success", "success", "success"), "skip": ("success", "skipped", "skipped"),
                "build": ("failure", "failure", "skipped"), "test": ("failure", "success", "failure"),
                "setup": ("failure", "skipped", "skipped"), "late": ("timed_out", "success", "cancelled"),
                "running": (None, None, None)}
        listed = []
        for name, end in self.checks.get(path.split("/")[4], {}).items():
            conclusion, *steps = ends[end]
            self.jobs.append(steps)
            listed.append({"id": len(self.jobs) - 1, "name": name, "conclusion": conclusion,
                           "status": "completed" if conclusion else "in_progress"})
        return {"total_count": len(listed), "check_runs": listed}

    def head(self, number):
        return self.git("rev-parse", f"refs/pull/{number}/head", where=self.origin)

    def onto_main(self, path, text):
        self.git("switch", "-q", "main")
        self.commit(path, text)
        self.git("push", "-q", "origin", "main")

    def queue(self, *numbers):
        """Queues each without following it, as an `add` that was killed leaves it."""
        for number in numbers:
            with contextlib.redirect_stdout(io.StringIO()), patch.object(train, "follow", lambda *_: {
                    "status": 0, "reason": "", "notes": []}):
                train.queue_main(self.repo, ["add", str(number), "--reviewed", self.head(number), "--by", "tester",
                                             "--nothing-visible", "a test"])

    def add(self, number, *options):
        return self.run_train("add", str(number), "--reviewed", self.head(number), "--nothing-visible", "a test",
                              *options)

    def ride(self, *numbers):
        self.queue(*numbers)
        self.assertEqual(self.run_train("run"), 0, self.output)

    def lines(self, name):
        path = self.root / name
        return path.read_text().splitlines() if path.exists() else []

    def landed(self):
        return [int(line.split()[0]) for line in self.lines("landed")]

    def commands(self):
        return [line.split()[0] for line in self.lines("commands")]

    def holds(self, commit, path):
        return bool(self.git("ls-tree", commit, "--", path))

    @property
    def directory(self):
        return train.train_directory(self.repo)

    def left(self, number):
        return train.look(self.directory)["left"][str(number)]

    def assertLeft(self, number, status, reason):
        self.assertEqual(self.left(number)["status"], status, self.output)
        self.assertIn(reason, self.left(number)["reason"])
        self.assertNotIn(number, self.landed())

    # ---- Lanes on GitHub

    def hosted(self):
        self.patch(train, "HOSTED_LANES", {"ui", "host"})

    def branches(self):
        return self.git("for-each-ref", "--format=%(refname:short)", "refs/heads", where=self.origin).split()

    def test_github_runs_its_lanes_on_the_union_and_keeps_no_branch(self):
        self.hosted()
        self.pull(3, "src/a_three.rs", "three\n")
        self.ride(1, 2, 3)
        ran = [line.split() for line in self.lines("commands")]
        self.assertEqual(sorted(name for name, _ in ran), ["hosted-test:host", "hosted-test:ui"])
        union, = {commit for _, commit in ran}
        self.assertTrue(self.holds(union, "src/c.rs") and self.holds(union, "src/a_three.rs"))
        self.assertEqual(self.lines("hosted")[0], f"request merge-train/queue-{union[:12]} --lanes host,ui")
        self.assertEqual(sorted(self.lines("hosted")[1:]),
                         [f"await 1 {lane} --sha {union}" for lane in ("host", "ui")])
        self.assertEqual((sorted(self.landed()), self.branches(), self.lines("cancelled")), ([1, 2, 3], ["main"], []))

    def test_what_github_skipped_runs_here_before_the_lane_has_passed(self):
        self.hosted()
        (self.root / "skips").touch()
        self.ride(1, 2)
        self.assertEqual(sorted(self.commands()), ["hosted-test:host", "hosted-test:ui", "rerun"])
        self.assertIn("--all-targets -- --exact a::tests::speaks", next(
            line for line in self.lines("commands") if line.startswith("rerun")))
        note = "ui: GitHub skipped a::tests::speaks (skipped: no tool), so it ran on the build host"
        self.assertEqual((self.left(1)["notes"], self.left(2)["notes"]), ([note], []))
        # One that fails here is traced like any other.
        self.pull(3, "src/a_break.rs", "BREAK speaks\n")
        self.pull(4, "src/a_four.rs", "four\n")
        self.ride(3, 4)
        self.assertLeft(3, train.FAILED, "a::tests::speaks fails with it and not without it")
        self.assertIn(4, self.landed())

    def test_skipped_tests_that_do_not_all_run_here_send_the_whole_lane_here(self):
        self.hosted()
        for name in ("skips", "renamed"):
            (self.root / name).touch()
        self.ride(1)
        self.assertEqual((self.commands(), self.landed()), (["hosted-test:ui", "rerun", "test:ui"], [1]))

    def test_what_only_github_cannot_compile_runs_here(self):
        self.hosted()
        (self.root / "older").write_text("ui")
        self.ride(1, 2)
        self.assertEqual(sorted(self.landed()), [1, 2])
        ran = [name for name in self.commands() if name != "hosted-test:host"]
        self.assertEqual(ran, ["hosted-test:ui", "build:ui", "test:ui"])
        note, = self.left(1)["notes"]
        self.assertIn("ui: it failed on GitHub, where it doesn't compile without warnings, and compiles on the", note)
        self.assertEqual(self.left(2)["notes"], [])
        self.assertIn("unstable", Path(re.search(r"\S+-github\.log", note)[0]).read_text())
        # Whoever leaves over what it does here is told of GitHub too.
        self.pull(3, "src/a_break.rs", "BREAK far\n")
        self.ride(3)
        self.assertLeft(3, train.FAILED, "a::tests::far fails with it and not without it")
        self.assertIn("it failed on GitHub", self.left(3)["reason"])

    def test_a_failure_on_github_is_traced_here(self):
        self.hosted()
        self.pull(3, "src/a_break.rs", "BREAK far\n")
        self.ride(1, 3)
        self.assertLeft(3, train.FAILED, "a::tests::far fails with it and not without it")
        self.assertEqual((self.landed(), self.commands()[0], self.commands()[-1]),
                         ([1], "hosted-test:ui", "hosted-test:ui"))
        self.assertEqual(set(self.commands()[1:-1]), {"rerun"})

    def test_what_does_not_compile_on_github_stops_the_other_lanes_there(self):
        self.hosted()
        self.clash()
        (self.root / "slow").write_text("host")
        self.queue(3, 4, 2)
        blame = train.Trial.blame

        def traced(trial, lane):
            self.assertEqual(self.lines("cancelled"), ["1"])
            (self.root / "slow").unlink()
            return blame(trial, lane)

        started = time.monotonic()
        with patch.object(train.Trial, "blame", traced):
            self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertLess(time.monotonic() - started, 30)
        self.assertLeft(4, train.FAILED, "may clash with #3")
        self.assertEqual(self.commands()[:3], ["hosted-test:ui", "build:ui", "build:ui"])
        self.assertEqual((sorted(self.landed()), self.branches()), ([2, 3], ["main"]))

    def test_a_lane_github_did_not_judge_or_cannot_run_runs_here(self):
        self.hosted()
        (self.root / "unjudged").write_text("once\n")
        self.ride(1)
        self.assertEqual((self.commands(), self.landed()), (["test:ui"], [1]))
        (self.root / "offline").touch()
        self.ride(2)
        self.assertEqual((self.commands()[1:], self.landed()), (["test:host"], [1, 2]))
        self.assertIn("no such workflow", self.output)
        self.assertEqual(self.branches(), ["main"])

    def test_a_train_that_takes_over_waits_for_the_same_run(self):
        self.hosted()
        self.queue(1)
        with patch.object(train, "run", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual([line.split()[0] for line in self.lines("hosted")], ["request", "await"])
        self.assertEqual((self.landed(), self.branches()), ([1], ["main"]))

    def cut_off(self, where, name):
        """A train killed as it calls NAME."""
        with patch.object(where, name, side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")

    def test_a_run_asked_for_by_a_train_cut_off_before_it_said_so_is_taken_up(self):
        self.hosted()
        self.queue(1)
        self.cut_off(train.re, "findall")
        self.assertNotIn("hosted", train.look(self.directory)["union"])
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual([line.split()[0] for line in self.lines("hosted")], ["request", "request", "await"])
        self.assertEqual((self.landed(), self.branches(), len(self.lines("runs"))), ([1], ["main"], 1))
        # Nor does it run on when nobody waits for that union any more.
        self.queue(2)
        self.cut_off(train.re, "findall")
        self.assertEqual(self.run_train("drop", "2"), 0, self.output)
        self.pull(3, "docs/three.md", "three\n")
        self.ride(3)
        self.assertEqual((self.lines("cancelled"), self.branches()), (["2"], ["main"]))

    def test_a_branch_a_train_could_not_delete_is_deleted_later(self):
        self.hosted()
        self.queue(1)
        clean = train.clean
        calls = []

        def cut(*arguments):
            calls.append(1)
            if len(calls) == 3:
                raise KeyboardInterrupt
            return clean(*arguments)

        with patch.object(train, "clean", cut), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")
        self.assertIsNone(train.look(self.directory)["union"])
        self.assertEqual(len(self.branches()), 2)
        (self.root / "unreachable").touch()
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((self.landed(), len(self.branches())), ([1], 2))
        self.assertIn("could not be deleted on GitHub, so the queue tries again later", self.output)
        (self.root / "unreachable").unlink()
        self.pull(3, "docs/three.md", "three\n")
        self.ride(3)
        self.assertEqual((self.branches(), train.look(self.directory)["branches"]), (["main"], []))

    def test_a_union_nobody_waits_for_is_stopped_on_github_too(self):
        self.hosted()
        self.queue(1)
        with patch.object(train, "run", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")
        self.assertEqual(self.run_train("drop", "1"), 0, self.output)
        self.pull(3, "docs/three.md", "three\n")
        self.assertEqual(self.add(3), 0, self.output)
        self.ride(2)
        self.assertEqual((self.lines("cancelled"), self.branches()), (["1"], ["main"]))

    # ---- What may land

    def test_queued_changes_share_a_union_and_land_at_their_reviewed_heads(self):
        self.queue(2)
        self.assertEqual(self.add(1), 0, self.output)
        self.assertEqual(sorted(self.commands()), ["test:host", "test:ui"])
        self.assertEqual(self.lines("landed"), [f"2 {self.two}", f"1 {self.one}"])
        self.assertIn(f"#1 at {self.one[:12]}: landed #1", self.output)
        # Its outcome is still there for an `add` that was killed before it.
        self.assertEqual(self.add(2), 0, self.output)
        self.assertEqual(len(self.landed()), 2)

    def test_a_crash_or_a_lost_host_is_no_pass_because_of_a_flaky_test_beside_it(self):
        for ending in ("crash", "cut"):
            with self.subTest(ending):
                for name in ("flaky", ending):
                    (self.root / name).touch()
                self.assertEqual(self.add(1, "--retry"), train.LEFT_QUEUE, self.output)
                self.assertLeft(1, train.LEFT_QUEUE, "ui ended without a result")
                (self.root / ending).unlink()

    def test_main_not_compiling_is_no_proof_that_a_test_fails_there(self):
        self.onto_main("src/a_main.rs", "NEEDS\n")
        self.pull(3, "src/a_fix.rs", "PROVIDES\n")
        self.pull(4, "src/a_break.rs", "BREAK adds\n")
        self.ride(3, 4)
        self.assertLeft(4, train.FAILED, "a::tests::adds fails with it and not without it")
        self.assertEqual(self.landed(), [3])

    def test_one_change_that_fixes_main_and_breaks_a_test_does_not_land(self):
        self.onto_main("src/a_main.rs", "NEEDS\n")
        self.pull(3, "src/a_fix.rs", "PROVIDES\nBREAK adds\n")
        self.ride(3)
        self.assertLeft(3, train.FAILED, "doesn't compile, so nothing shows whether it failed before")

    def test_a_dropped_change_never_lands(self):
        self.pull(3, "docs/three.md", "three\n")
        self.pull(4, "docs/four.md", "four\n")
        self.queue(3, 4)
        landing = train.attempt_landing

        def meanwhile(root, directory, entry, *options):
            if entry["number"] == 3:
                train.queue_main(root, ["drop", "4"])
                with self.assertRaisesRegex(train.Stop, "landing now"):
                    train.queue_main(root, ["drop", "3"])
            return landing(root, directory, entry, *options)

        self.patch(train, "attempt_landing", meanwhile)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(self.landed(), [3])
        self.assertLeft(4, train.LEFT_QUEUE, "dropped")

    def test_a_change_stays_claimed_until_how_its_landing_ended_is_recorded(self):
        self.pull(3, "docs/three.md", "three\n")
        self.queue(3)
        (self.root / "refuse-3").write_text("1\nland-pr: HTTP 502\n")
        real, tried = train.is_merged, []

        def is_merged(root, number, head):
            # Its land-pr has ended, and GitHub is slow to say what became of it.
            if not tried:
                tried.append(True)
                self.assertTrue(train.land_one(root, self.directory, number, head))
                self.assertEqual(len(self.lines("landings")), 1)
                with self.assertRaisesRegex(train.Stop, "landing now"):
                    train.queue_main(root, ["drop", "3"])
            return real(root, number, head)

        self.patch(train, "is_merged", is_merged)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((tried, self.landed()), ([True], [3]))

    def test_only_who_claimed_a_change_gives_the_claim_up(self):
        self.pull(3, "docs/three.md", "three\n")
        self.queue(3)
        other = subprocess.Popen(["sleep", "60"])
        self.addCleanup(other.wait)
        self.addCleanup(other.kill)
        claim = [[other.pid, train.started_at(other.pid)]]

        def taken(root, directory, entry, *options):
            with train.recorded(directory) as state:
                train.queued(state, 3)["landing"] = claim
            return False

        with patch.object(train, "attempt_landing", taken):
            train.land_one(self.repo, self.directory, 3, self.head(3))
        self.assertEqual(train.look(self.directory)["queue"][0]["landing"], claim)

    def test_a_merged_change_that_conflicts_by_now_has_landed(self):
        self.pull(3, "src/a.rs", "another\n")
        self.queue(3)
        self.onto_main("src/a.rs", "main\n")
        (self.root / "merged-3").touch()
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((self.left(3)["status"], self.left(3)["reason"]), (0, train.MERGED))

    def test_only_the_reviewed_pushed_head_rides(self):
        self.assertEqual(self.run_train("add", "1", "--reviewed", self.two), 2, self.output)
        self.assertIn("not the reviewed", self.output)
        self.queue(1, 1)
        self.assertEqual(len(train.look(self.directory)["queue"]), 1)
        self.git("push", "-q", "-f", "origin", f"{self.two}:refs/pull/1/head")
        self.assertEqual(self.run_train("add", "1", "--reviewed", self.one), train.LEFT_QUEUE, self.output)
        self.assertLeft(1, train.LEFT_QUEUE, f"its head is now {self.two[:12]}")
        self.assertEqual(self.commands(), [])

    def test_a_visible_change_lands_only_with_its_screenshots(self):
        self.pull(3, "mobile/a.kt", "three\n")
        for number in (1, 3):
            with self.subTest(number):
                words = ("add", str(number), "--reviewed", self.head(number))
                self.assertEqual(self.run_train(*words), train.LEFT_QUEUE, self.output)
                self.assertLeft(number, train.LEFT_QUEUE, "no before and after screenshots")
                self.assertEqual(self.commands(), [] if number == 1 else ["test:ui"])
                self.bodies[number] = "![](x/pr-screenshots/before-a.webp) ![](x/pr-screenshots/after-a.webp)"
                self.assertEqual(self.run_train(*words, "--retry"), 0, self.output)
                self.assertEqual(self.commands(), ["test:ui"])
        # Without them it takes no lane's time, and here only one had a lane.
        self.assertEqual(self.commands(), ["test:ui"])

    def test_what_cannot_be_read_does_not_land(self):
        self.pull(3, "docs/three.md", "three\n")
        self.patch(train, "ATTEMPTS", 2)
        self.patch(train, "Change", unittest.mock.Mock(side_effect=train.Stop(1, "GitHub is away")))
        self.assertEqual(self.add(3), 1, self.output)
        self.assertIn("#3 is still queued; add it again to go on", self.output)
        self.assertEqual(self.landed(), [])

    # ---- Without waiting for a lane

    def test_a_change_that_reaches_no_lane_lands_beside_a_running_train(self):
        self.pull(3, "docs/three.md", "three\n")
        with train.only_train(self.directory):
            self.assertEqual(self.add(3), 0, self.output)
        self.assertEqual((self.landed(), self.commands()), ([3], []))

    def test_ci_counts_for_a_lane_only_when_it_ran_its_tests(self):
        for number, end in enumerate(("pass", "skip", None, "test", "build", "setup", "late"), 3):
            with self.subTest(end):
                self.pull(number, f"src/cli_{number}.rs", "cli\n")
                self.checks[self.head(number)] = {"Rust cli": end} if end else {"Contracts": "pass"}
                (self.root / "commands").unlink(missing_ok=True)
                status = self.add(number)
                self.assertEqual(self.commands(), [])
                if end == "pass":
                    self.assertEqual(status, 0, self.output)
                elif end in ("skip", None):
                    self.assertLeft(number, train.LEFT_QUEUE, "CI has not run Rust cli, which it needs")
                elif end in ("test", "build"):
                    self.assertLeft(number, train.FAILED, "CI's check Rust cli failed")
                else:
                    self.assertLeft(number, train.LEFT_QUEUE, "CI's check Rust cli ended without judging it")

    def test_what_main_already_holds_needs_no_lane(self):
        # Made from #3, which main then got as another commit.
        self.git("switch", "-q", "--detach", self.pull(3, "src/cli_three.rs", "cli\n"))
        self.git("push", "-q", "origin", f"{self.commit('src/four.rs', 'four')}:refs/pull/4/head")
        self.closed = {3}
        self.onto_main("docs/main.md", "main\n")  # Or it would be the same commit.
        self.onto_main("src/cli_three.rs", "cli\n")
        self.checks[self.head(4)] = {"Rust cli": "skip"}
        self.assertEqual(self.add(4), 0, self.output)
        self.assertEqual((self.landed(), self.commands()), ([4], ["test:host"]))

    def test_what_main_already_holds_needs_no_screenshots(self):
        self.git("switch", "-q", "--detach", self.pull(3, "website/three.md", "three\n"))
        self.git("push", "-q", "origin", f"{self.commit('docs/four.md', 'four')}:refs/pull/4/head")
        self.closed = {3}
        self.onto_main("docs/main.md", "main\n")
        self.onto_main("website/three.md", "three\n")
        self.assertEqual(self.run_train("add", "4", "--reviewed", self.head(4)), 0, self.output)

    def test_a_skipped_lane_is_waited_for_once_its_run_starts_again(self):
        self.pull(3, "src/cli_three.rs", "cli\n")
        self.checks[self.head(3)], self.runs[self.head(3)] = {"Rust cli": "skip"}, ["success", None]
        self.assertEqual(train.ci_results(self.repo, self.head(3), {"cli"}), {"cli": None})

    # ---- Built on another pull request

    def onto(self, number, below, path, text):
        """A pull request made from another's head, as it is now."""
        self.git("switch", "-q", "--detach", self.head(below))
        self.pushed[self.head(below)] = f"pr-{below}"
        self.git("push", "-q", "--force", "origin", f"{self.commit(path, text)}:refs/pull/{number}/head")

    def test_one_built_on_another_waits_until_that_has_landed(self):
        self.pull(3, "docs/three.md", "three\n")
        self.onto(4, 3, "docs/four.md", "four\n")
        self.onto(5, 4, "docs/five.md", "five\n")
        self.patch(train, "PAGE", 2)
        self.assertEqual(self.add(5), train.land.REFUSED, self.output)
        self.assertIn("#5 contains commits of #3 and #4, which have to land first", self.output)
        self.assertEqual(train.look(self.directory)["queue"], [])
        for number in (3, 4, 5):
            self.assertEqual(self.add(number), 0, self.output)
        self.assertEqual(self.landed(), [3, 4, 5])

    def test_one_built_on_an_earlier_head_of_another_waits_too(self):
        self.pull(3, "docs/three.md", "three\n")
        self.onto(4, 3, "docs/four.md", "four\n")
        self.onto(3, 3, "docs/fixed.md", "fixed\n")
        self.assertEqual(self.add(4), train.land.REFUSED, self.output)
        self.assertIn("#4 contains commits of #3, which has to land first", self.output)
        self.assertEqual((self.add(3), self.add(4)), (0, 0), self.output)

    def test_one_is_not_held_up_by_another_first_pushed_at_its_head(self):
        self.pull(3, "docs/three.md", "three\n")
        self.onto(4, 3, "docs/four.md", "four\n")
        self.pushed[self.head(3)] = "pr-4"
        self.assertEqual(self.add(3), 0, self.output)

    def test_of_two_that_hold_each_other_s_earlier_heads_the_older_goes_first(self):
        first = self.pull(3, "docs/three.md", "three\n")
        self.pushed[first] = "pr-3"
        for number, below, path in ((4, 3, "docs/four.md"), (3, 3, "docs/more.md")):
            self.onto(number, below, path, "text\n")
        merged = {}
        for number, other in ((3, 4), (4, 3)):
            self.pushed[self.head(number)] = f"pr-{number}"
            self.git("switch", "-q", "--detach", self.head(number))
            self.git("merge", "-q", "--no-edit", self.head(other))
            merged[number] = self.commit(f"docs/own-{number}.md", "own\n")
        for number, head in merged.items():
            self.git("push", "-q", "--force", "origin", f"{head}:refs/pull/{number}/head")
        self.assertEqual(self.add(4), train.land.REFUSED, self.output)
        self.assertEqual((self.add(3), self.add(4)), (0, 0), self.output)

    def test_two_built_on_the_same_one_do_not_wait_for_each_other(self):
        self.pull(3, "docs/three.md", "three\n")
        self.onto(4, 3, "docs/four.md", "four\n")
        self.onto(5, 3, "docs/five.md", "five\n")
        self.closed = {3}
        self.assertEqual((self.add(4), self.add(5)), (0, 0), self.output)

    def test_of_two_at_the_same_head_the_older_goes_first(self):
        self.git("push", "-q", "origin", f"{self.pull(3, 'docs/three.md', 'three')}:refs/pull/4/head")
        self.assertEqual(self.add(4), train.land.REFUSED, self.output)
        self.assertEqual(self.add(3), 0, self.output)

    def test_one_found_to_be_built_on_another_does_not_land(self):
        # #3 is opened, for part of #4, only once #4 is queued.
        self.pull(3, "docs/three.md", "three\n")
        self.onto(4, 3, "docs/four.md", "four\n")
        self.closed = {3}
        self.queue(4)
        self.closed = set()
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertLeft(4, train.LEFT_QUEUE, "#4 contains commits of #3, which has to land first")
        self.assertEqual((self.landed(), self.lines("checked")), ([], []))

    def test_ci_still_names_its_checks_and_steps_as_they_are_read_here(self):
        workflow = (ROOT / ".github/workflows/rust.yml").read_text()
        self.assertIn("name: Rust ${{ matrix.lane }}\n", workflow)
        self.assertIn(f"lane: [{', '.join(sorted(train.CI_LANES))}]\n", workflow)
        for step in train.CI_STEPS:
            self.assertIn(f"- name: {step}\n", workflow)

    def test_a_lane_ci_has_yet_to_run_is_waited_for_and_not_run_here(self):
        cases = (({"Rust cli": "running"}, ["success"]), ({}, [None]), ({}, []),
                 ({"Rust cli": "late"}, ["cancelled", None]))
        for number, (checks, runs) in enumerate(cases, 3):
            with self.subTest(checks=checks, runs=runs):
                self.pull(number, f"src/cli_{number}.rs", "cli\n")
                self.checks[self.head(number)], self.runs[self.head(number)] = checks, runs
                self.queue(number)
                self.assertTrue(train.land_one(self.repo, self.directory, number, self.head(number)))
                train.assemble(self.repo, self.directory)
                self.assertIsNone(train.look(self.directory)["union"])
        self.assertEqual(self.landed(), [])

    def test_a_change_waiting_only_for_ci_does_not_run_others_lanes(self):
        landing, looks = train.attempt_landing, []

        def slow_ci(root, directory, entry, *options):
            if not looks:
                self.queue(late)  # Joins once a union has passed what the first needs,
                if entry["number"] == 3:
                    train.assemble(root, directory)  # or was left by a train that was killed.
            looks.append(entry["number"])
            return len(looks) < 4 or landing(root, directory, entry, *options)

        self.pull(3, "docs/three.md", "three\n")
        self.pull(4, "src/late.rs", "late\n")
        for number, late, ran in ((3, 2, []), (1, 4, ["test:ui"])):
            with self.subTest(number), patch.object(train, "attempt_landing", slow_ci):
                self.assertEqual(self.add(number), 0, self.output)
                self.assertEqual((self.landed()[-1], self.commands()), (number, ran))
            looks.clear()
            self.assertEqual(self.run_train("drop", str(late)), 0, self.output)

    def test_a_change_nobody_can_read_does_not_stop_the_rest(self):
        self.pull(3, "docs/three.md", "three\n")
        self.queue(3, 2)
        real = train.fetch_change

        def fetch_change(root, directory, number=None):
            if number == 3:
                raise train.Stop(2, "3 shares no history with main")
            return real(root, directory, number)

        self.patch(train, "fetch_change", fetch_change)
        self.assertEqual(self.add(1), 0, self.output)
        self.assertEqual(sorted(self.landed()), [1, 2])
        self.patch(train, "ATTEMPTS", 2)
        self.assertEqual(self.run_train("run"), 2, self.output)
        self.assertIsNotNone(train.queued(train.look(self.directory), 3))

    # ---- Changes that were tested together

    def passed(self, number, lane, *others):
        """Records a lane as passed on a union that also held OTHERS."""
        with train.recorded(self.directory) as state:
            train.queued(state, number)["passed"][lane] = {
                "on": "union", "with": [[other, self.head(other)] for other in others]}

    def test_a_new_head_cannot_replace_one_that_is_landing(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        real, refused = train.attempt_landing, []

        def attempt(root, directory, entry, *options):
            if not options and not refused:
                self.pull(3, "src/three.rs", "rewritten\n")
                with self.assertRaisesRegex(train.Stop, "#3 is landing now") as found:
                    self.queue(3)
                refused.append(found.exception.status)
            return real(root, directory, entry, *options)

        self.patch(train, "attempt_landing", attempt)
        self.run_train("run")
        self.assertEqual(refused, [2])

    def test_a_replaced_head_has_left_what_it_was_tested_with(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        self.passed(2, "host", 3)
        self.pull(3, "src/three.rs", "rewritten\n")
        with train.recorded(self.directory) as state:
            self.assertIn("host", train.passes(state, train.queued(state, 2)))
            train.leave(state, 2, self.two, 0, "landed")
        self.queue(3)
        self.assertIn("main now holds #2 without #3", self.left(2)["notes"][0])

    def test_nothing_lands_on_a_pass_that_ended_after_it_was_claimed(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        real = train.attempt_landing

        def attempt(root, directory, entry, *options):
            if not options:
                with train.recorded(directory) as state:
                    train.leave(state, 3, self.head(3), train.LEFT_QUEUE, "gone")
            return real(root, directory, entry, *options)

        self.passed(2, "host", 3)
        self.passed(3, "host", 2)
        with patch.object(train, "attempt_landing", attempt):
            for number in (3, 2):  # The first look says which lanes #3 reaches.
                train.land_one(self.repo, self.directory, number, self.head(number))
        self.assertEqual((self.lines("checked"), self.lines("landings")), (["2", "3"], []))

    def test_a_follower_looks_at_what_its_change_lands_with(self):
        # Nobody follows #3, whose CI ends only once the train has nothing left to run.
        self.pull(3, "src/cli_three.rs", "cli\n", also="src/three.rs")
        self.checks[self.head(3)] = {"Rust cli": "running"}
        self.queue(3)
        real, looks = train.ci_results, []

        def ci_results(root, head, lanes):
            if self.commands():
                looks.append(head)
                if len(looks) == 4:
                    self.checks[self.head(3)] = {"Rust cli": "pass"}
            return real(root, head, lanes)

        self.patch(train, "ci_results", ci_results)
        self.assertEqual(self.add(2), 0, self.output)
        self.assertEqual((sorted(self.landed()), self.commands()), ([2, 3], ["test:host"]))
        self.assertEqual(self.output.count("#2 waits for CI: Rust cli on #3"), 1)

    def test_a_follower_looks_at_one_it_lands_with_that_nobody_has_looked_at(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        self.passed(2, "host", 3)
        self.passed(3, "host", 2)
        self.assertEqual(self.add(2), 0, self.output)
        self.assertEqual((self.landed(), self.commands()), ([2, 3], []))

    def test_a_union_that_would_run_no_lane_is_not_made(self):
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.queue(2, 3)
        self.passed(2, "host", 3)
        self.passed(3, "host", 2)
        train.assemble(self.repo, self.directory, unreadable=(3,))
        self.assertIsNone(train.look(self.directory)["union"])
        train.assemble(self.repo, self.directory)
        union = train.look(self.directory)["union"]
        self.assertEqual(([change["number"] for change in union["changes"]], union["lanes"]), ([3, 2], {"ui": None}))

    def test_nothing_rides_without_what_it_lands_with_and_cannot_be_read(self):
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.pull(4, "src/a_four.rs", "four\n", also="src/four.rs")
        self.queue(1, 3, 4)
        self.passed(3, "host", 4)
        self.passed(4, "host", 3)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            train.assemble(self.repo, self.directory, unreadable=(4,))
        self.assertIn("#3 waits for the next union, because #4, which it lands with, could not be read", out.getvalue())
        union = train.look(self.directory)["union"]
        self.assertEqual([change["number"] for change in union["changes"]], [1])
        train.assemble(self.repo, self.directory)
        union = train.look(self.directory)["union"]
        self.assertEqual([change["number"] for change in union["changes"]], [1, 3, 4])

    def test_one_that_rides_along_waits_for_all_it_lands_with_too(self):
        # #2 lands with #3 and #4, and #3 with neither.
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.pull(4, "src/four.rs", "four\n")
        self.queue(2, 3, 4)
        self.passed(2, "host", 3, 4)
        self.passed(3, "host")
        train.assemble(self.repo, self.directory, unreadable=(4,))
        union = train.look(self.directory)["union"]
        self.assertEqual([change["number"] for change in union["changes"]], [3])

    def test_groups_that_conflict_take_turns(self):
        # Each group's finished change conflicts with what the other still has to test.
        self.pull(3, "src/one.rs", "three\n")
        self.pull(4, "src/two.rs", "four\n", also="src/a_four.rs")
        self.pull(5, "src/two.rs", "five\n")
        self.pull(6, "src/one.rs", "six\n", also="src/a_six.rs")
        self.queue(3, 5, 4, 6)
        for one, other in ((3, 4), (5, 6)):
            self.passed(one, "host", other)
            self.passed(other, "host", one)
        train.assemble(self.repo, self.directory)
        union = train.look(self.directory)["union"]
        self.assertEqual(([change["number"] for change in union["changes"]], union["lanes"]), ([4, 3], {"ui": None}))

    def test_a_lane_that_tests_a_moved_file_rests_on_who_edits_it(self):
        self.pull(3, "src/b.rs", "fn edited() {}\n")
        self.git("switch", "-q", "--detach", self.main)
        self.git("mv", "src/b.rs", "src/a_moved.rs")
        self.git("push", "-q", "origin", f"{self.commit('src/a_new.rs', 'four')}:refs/pull/4/head")
        # Sharing a file that is still where it was says nothing of the kind.
        self.pull(5, "src/five.rs", "five\n", also="shared.md")
        self.pull(6, "src/a_six.rs", "six\n", also="shared.md")
        self.queue(2, 3, 4, 5, 6)
        train.assemble(self.repo, self.directory)
        union = train.look(self.directory)["union"]
        self.assertIn("edited", self.git("show", f"{union['sha']}:src/a_moved.rs"))
        train.test_union(self.repo, self.directory)
        state = train.look(self.directory)
        self.assertEqual(train.passes(state, train.queued(state, 4))["ui"],
                         [[3, self.head(3)], [6, self.head(6)]])
        for number in (2, 5):
            self.assertNotIn("ui", train.passes(state, train.queued(state, number)))

    def moves(self, number, path="src/b.rs", to="src/a_moved.rs"):
        """A pull request that moves a file to where another lane builds it."""
        self.git("switch", "-q", "--detach", self.main)
        self.git("mv", path, to)
        self.git("commit", "-q", "-m", "move")
        self.git("push", "-q", "origin", f"HEAD:refs/pull/{number}/head")

    def settled(self, *lanes):
        """The recorded union as it is once only LANES have passed."""
        run = train.run

        def some(worktree, logs, commands, ended):
            if any(name.endswith("-build") for name in commands):
                return run(worktree, logs, commands, ended)
            run(worktree, logs, {lane: command for lane, command in commands.items() if lane in lanes}, ended)
            raise KeyboardInterrupt

        with patch.object(train, "run", some), self.assertRaises(KeyboardInterrupt):
            train.test_union(self.repo, self.directory)

    def test_one_that_edits_a_moved_file_waits_for_the_lane_that_now_builds_it(self):
        self.moves(4)
        self.pull(3, "src/b.rs", "fn edited() {}\n")
        for order in ((4, 3), (3, 4)):
            for kept in (False, True):
                with self.subTest(order=order, kept=kept):
                    (self.directory / "queue.json").unlink(missing_ok=True)
                    self.queue(*order)
                    self.passed(4, "ui")
                    if kept:
                        # Only what moved the file then says they were tested together.
                        self.pull(5, "src/five.rs", "five\n")
                        self.queue(5)
                        self.passed(3, "host", 5)
                    for number in order:
                        train.land_one(self.repo, self.directory, number, self.head(number))
                    train.assemble(self.repo, self.directory)
                    self.assertEqual(train.look(self.directory)["union"]["lanes"], {"host": None, "ui": None})
                    self.settled("host")
                    for number in order:
                        train.land_one(self.repo, self.directory, number, self.head(number))
                    self.assertEqual(self.landed(), [])
                    self.assertEqual(train.lacks(state := train.look(self.directory), train.queued(state, 3)), {"ui"})

    def test_a_crash_in_a_lane_only_a_moved_file_needs_lands_nothing(self):
        self.moves(4)
        self.pull(3, "src/b.rs", "fn edited() {}\n")
        self.queue(4, 3)
        self.passed(4, "ui")
        (self.root / "crash").touch()
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertLeft(3, train.LEFT_QUEUE, "ui ended without a result")
        self.assertEqual(self.landed(), [4])

    def test_a_lane_reached_only_beside_one_that_left_is_needed_no_more(self):
        # #4 has ui build what #3 edits, without touching a file of #3's.
        self.pull(3, "src/three.rs", "three\n")
        self.pull(4, "src/a_four.rs", "four\n")
        real = train.land.touched_lanes

        def lanes(root, base, head):
            found = real(root, base, head)
            wired = self.holds(base, "src/a_four.rs") and "src/three.rs" in self.git("diff", "--name-only", base, head)
            return found | {"ui"} if wired else found

        self.patch(train.land, "touched_lanes", lanes)
        self.pull(5, "src/five.rs", "five\n")
        self.queue(4, 3, 5)
        train.assemble(self.repo, self.directory)
        self.settled("host")
        self.assertEqual(train.lacks(state := train.look(self.directory), train.queued(state, 3)), {"ui"})
        with train.recorded(self.directory) as state:
            train.leave(state, 4, self.head(4), train.LEFT_QUEUE, "dropped")
            state["union"] = None
            # #5 was tested with #3 as #4 made it.
            self.assertEqual([train.passes(state, train.queued(state, number)) for number in (3, 5)], [{}, {}])
        train.assemble(self.repo, self.directory)
        self.assertEqual(train.look(self.directory)["union"]["lanes"], {"host": None})

    def test_a_union_whose_lanes_nobody_aboard_reaches_is_not_made(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(3)
        self.passed(3, "host")
        with train.recorded(self.directory) as state:
            train.queued(state, 3)["passed"]["host"]["reached"] = {"3": ["host", "ui"]}
        train.assemble(self.repo, self.directory)
        self.assertIsNone(train.look(self.directory)["union"])

    def test_a_pass_that_rests_on_what_has_landed_is_kept(self):
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.pull(4, "src/a_four.rs", "four\n")
        self.queue(1, 3)
        self.passed(3, "ui", 4)
        with train.recorded(self.directory) as state:
            state["left"]["4"] = {"head": self.head(4), "status": 0, "reason": "landed #4", "passed": {}, "notes": []}
        train.assemble(self.repo, self.directory)
        train.test_union(self.repo, self.directory)
        state = train.look(self.directory)
        self.assertEqual(train.passes(state, train.queued(state, 3))["ui"], [[4, self.head(4)]])

    def test_a_pass_that_still_counts_is_kept(self):
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.queue(1, 3)
        self.passed(3, "ui")
        train.assemble(self.repo, self.directory)
        train.test_union(self.repo, self.directory)
        state = train.look(self.directory)
        self.assertEqual(train.passes(state, train.queued(state, 3)), {"ui": [], "host": []})
        self.assertEqual(train.passes(state, train.queued(state, 1)), {"ui": [[3, self.head(3)]]})

    def test_a_pass_that_rests_on_something_else_gives_way_to_a_new_one(self):
        # Kept, it would tie #3 to #2, which its new pass has nothing to do with.
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.queue(1, 3, 2)
        self.passed(3, "ui", 2)
        train.assemble(self.repo, self.directory)
        train.test_union(self.repo, self.directory)
        state = train.look(self.directory)
        self.assertEqual(train.passes(state, train.queued(state, 3))["ui"], [[1, self.one]])

    def test_a_crash_sends_away_only_who_still_needs_the_lane(self):
        self.pull(3, "src/a_three.rs", "three\n", also="src/three.rs")
        self.queue(1, 3)
        self.passed(3, "ui")
        with contextlib.redirect_stdout(io.StringIO()):
            for number in (1, 3):  # As a train does first; it says which lanes each reaches.
                train.land_one(self.repo, self.directory, number, self.head(number))
            train.assemble(self.repo, self.directory)
            (self.root / "crash").touch()
            for _ in range(2):
                train.test_union(self.repo, self.directory)
        self.assertLeft(1, train.LEFT_QUEUE, "ui ended without a result")
        self.assertIsNotNone(train.queued(train.look(self.directory), 3))

    def test_a_follower_names_what_could_not_be_read(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        self.passed(2, "host", 3)
        self.passed(3, "host", 2)
        real = train.fetch_change

        def fetch_change(root, directory, number=None):
            if number == 3:
                raise train.Stop(1, "HTTP 502")
            return real(root, directory, number)

        self.patch(train, "fetch_change", fetch_change)
        self.patch(train, "ATTEMPTS", 2)
        self.assertEqual(self.add(2), 1, self.output)
        self.assertEqual(self.output.count("could not see whether #3 can land, which #2 lands with"), 2)
        self.assertNotIn("could not see whether #2", self.output)

    def test_a_group_cut_off_while_landing_is_pointed_out(self):
        self.pull(3, "src/three.rs", "three\n")
        self.pull(5, "docs/five.md", "five\n")
        self.queue(2, 3, 5)
        self.passed(2, "host", 3)
        self.passed(3, "host", 2)
        with train.recorded(self.directory) as state:
            train.leave(state, 2, self.two, 0, "landed")
        self.assertEqual(self.add(2), 0, self.output)
        self.assertIn("#3 was tested with it and is still queued", self.output)
        self.assertNotIn("#5", self.output)
        # Only those it was tested with hear what main holds without it.
        self.assertEqual(self.run_train("drop", "3"), 0)
        self.assertEqual((len(self.left(2)["notes"]), train.look(self.directory)["queue"][0]["notes"]), (1, []))

    # ---- What land-pr answers

    def test_a_landing_is_tried_again_for_what_passes_and_a_refusal_leaves(self):
        self.pull(3, "docs/three.md", "three\n")
        for answer in ("7\n", "1\nland-pr: HTTP 502\n", "5\nland-pr: another landing of #3 is running\n"):
            (self.root / "refuse-3").write_text(answer)
            self.assertEqual(self.add(3), 0, self.output)
            self.assertEqual(len(self.lines("landings")), 2)
            (self.root / "landings").unlink()
            with train.recorded(self.directory) as state:
                del state["left"]["3"]
            self.git("push", "-q", "-f", "origin", f"{self.main}:main")
        (self.root / "refuse-3").write_text("5\nland-pr: attribution; refusing:\n  the line\n")
        self.assertEqual(self.add(3), train.LEFT_QUEUE, self.output)
        self.assertEqual(self.left(3)["reason"], "attribution; refusing:\n  the line")
        self.assertEqual(self.add(3), train.LEFT_QUEUE, self.output)
        self.assertIn("--retry queues this head again", self.output)

    def test_a_change_merged_by_a_landing_that_was_cut_off_has_landed(self):
        self.pull(3, "docs/three.md", "three\n")
        (self.root / "refuse-3").write_text("merged\nland-pr: #3 is already merged\n")
        self.assertEqual(self.add(3, "--allow-red-main"), 0, self.output)
        self.assertIn("it is merged already", self.output)
        self.assertIn("--allow-red-main", self.lines("landings")[0])

    # ---- Whom a failure is due to

    def test_the_change_that_breaks_a_lane_leaves_and_the_rest_ride_again(self):
        self.pull(3, "src/a_new.rs", "// BREAK adds\nfn adds() {}\n")
        self.pull(4, "src/a_more.rs", "four\n")
        self.ride(4, 3, 2, 1)
        self.assertLeft(3, train.FAILED, "ui: a::tests::adds fails with it and not without it")
        self.assertEqual(sorted(self.landed()), [1, 2, 4])
        # Host passed the first time, so only ui runs for what is left.
        self.assertEqual(sorted(name for name in self.commands() if name.startswith("test:")),
                         ["test:host", "test:ui", "test:ui"])
        # On the union, then without #3; the file it edits says where to look.
        reruns = [line for line in self.lines("commands") if line.startswith("rerun")]
        self.assertEqual(len(reruns), 3)
        self.assertIn("scripts/cargo-lane test --locked -p app --features app/fixture --no-fail-fast --lib -- "
                      "--exact a::tests::adds", reruns[0])
        # Asked about again at the same head, it says so and queues nothing.
        before = len(self.commands())
        self.assertEqual(self.add(3), train.FAILED, self.output)
        self.assertEqual(len(self.commands()), before)

    def test_a_failure_no_file_explains_is_found_by_halving(self):
        for number in range(3, 9):
            self.pull(number, f"src/a{number}.rs", "// BREAK far\n" if number == 6 else "fine\n")
        self.ride(*range(3, 9))
        self.assertLeft(6, train.FAILED, "a::tests::far fails with it and not without it")
        self.assertEqual(sorted(self.landed()), [3, 4, 5, 7, 8])
        self.assertLessEqual(self.commands().count("rerun"), 4)

    def test_a_change_that_needs_another_is_not_blamed_for_a_third(self):
        self.pull(3, "src/a_user.rs", "NEEDS\n")
        self.pull(4, "src/a_api.rs", "PROVIDES\n")
        self.pull(5, "src/a_break.rs", "BREAK far\n")
        self.ride(3, 4, 5)
        self.assertLeft(5, train.FAILED, "fails with it and not without it")
        self.assertEqual(sorted(self.landed()), [3, 4])

    def test_changes_nothing_can_tell_apart_leave_together(self):
        self.pull(3, "src/a_user.rs", "NEEDS\nBREAK far\n")
        self.pull(4, "src/a_api.rs", "PROVIDES\n")
        self.ride(3, 4)
        for number in (3, 4):
            self.assertLeft(number, train.FAILED, "fails with #3 and #4 together and not without them")

    def test_a_failing_harness_that_a_change_adds_is_that_change_s(self):
        self.pull(3, "src/a_it.rs", "TARGET\n")
        self.pull(4, "src/a_more.rs", "four\n")
        self.ride(3, 4)
        self.assertLeft(3, train.FAILED, "ui: fresh fails with it and not without it")
        self.assertEqual(self.landed(), [4])

    def test_a_compiler_error_is_traced_by_building_what_the_lane_builds(self):
        self.pull(3, "src/a_bad.rs", "NOCOMPILE\n")
        self.ride(1, 3)
        self.assertLeft(3, train.FAILED, "ui: it doesn't compile without warnings with it and not without it")
        self.assertEqual(self.landed(), [1])
        self.assertEqual(self.commands(), ["test:ui", "build:ui", "build:ui", "test:ui"])

    def clash(self):
        """#3 calls what #4 renames, in another file, and each compiles alone.
        #2 reaches another lane."""
        self.onto_main("src/a_api.rs", "fn charge() {}\nfn other() {}\n")
        self.main = self.git("rev-parse", "main")
        self.pull(3, "src/a_user.rs", "// The user.\ncalls charge\n")
        self.pull(4, "src/a_api.rs", "fn bill() {}\nfn other() {}\n")

    def assertClash(self, last, first, *order):
        """Of two that don't compile together, LAST leaves and names FIRST."""
        self.clash()
        self.ride(*order)
        reason = self.left(last)["reason"]
        self.assertLeft(last, train.FAILED, f"may clash with #{first}. If it compiles without that, wait until")
        self.assertIn("src/a_user.rs:2: cannot find function `charge` in this scope (written by #3, `charge` changed "
                      "by #4)", reason)
        self.assertEqual(sorted(self.landed()), [2, first])
        # Built again as it is, and once without the one that leaves.
        self.assertEqual([name for name in self.commands() if name.startswith("build:")], ["build:ui", "build:ui"])

    def test_two_that_do_not_compile_together_stop_at_once_and_are_both_named(self):
        self.assertClash(4, 3, 3, 4, 2)

    def test_the_one_queued_later_leaves_whichever_wrote_what_does_not_compile(self):
        self.assertClash(3, 4, 4, 3, 2)

    def test_one_that_breaks_a_line_main_has_is_named_alone(self):
        self.clash()
        self.onto_main("src/a_main.rs", "calls charge\n")
        self.ride(4, 1, 2)
        self.assertLeft(4, train.FAILED, "src/a_main.rs:1: cannot find function `charge` in this scope (`charge` "
                        "changed by #4)")
        self.assertNotIn("clash with", self.left(4)["reason"])
        self.assertEqual(sorted(self.landed()), [1, 2])

    def test_one_that_clashes_with_main_is_told_so(self):
        self.clash()
        self.onto_main("src/a_api.rs", "fn bill() {}\nfn other() {}\n")
        self.ride(3, 1, 2)
        self.assertLeft(3, train.FAILED, "main may have changed what it uses: merge main into it")
        self.assertIn("(written by #3, `charge` changed by main since)", self.left(3)["reason"])
        self.assertEqual(sorted(self.landed()), [1, 2])

    def test_a_train_that_takes_over_traces_what_does_not_compile_first(self):
        self.clash()
        self.queue(3, 4, 2)
        (self.root / "hang").write_text("test:host")
        with patch.object(train.Trial, "blame", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")
        (self.root / "hang").unlink()
        self.assertEqual(train.look(self.directory)["union"]["lanes"], {"host": None, "ui": train.REFUSED})
        ran = len(self.commands())
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertLeft(4, train.FAILED, "may clash with #3")
        self.assertEqual(self.commands()[ran:ran + 2], ["build:ui", "build:ui"])
        self.assertEqual(sorted(self.commands()[ran + 2:]), ["test:host", "test:ui"])
        self.assertEqual(sorted(self.landed()), [2, 3])

    def test_the_compiler_s_messages_show_which_two_clash(self):
        self.clash()
        for number in (5, 6, 7):  # What many of them edit says little.
            self.pull(number, f"src/a_{number}.rs", "app and view\n")
        self.queue(3, 4, 5, 6, 7)
        train.assemble(self.repo, self.directory)
        trial = train.Trial(self.repo, self.directory, train.look(self.directory)["union"])
        for message in ("no method named `charge` found for `app::view`", "this takes 2 arguments but 1 was supplied"):
            with self.subTest(message):
                pair, said = trial.suspects(f"error[E0061]: {message}\n --> src/a_user.rs:2:1\n")
                self.assertEqual([change["number"] for change in pair], [3, 4])
                self.assertEqual(said, [f"src/a_user.rs:2: {message} (written by #3, `charge` changed by #4)"])
        noise = "".join(f"warning: unused `{word}`\n --> src/a_5.rs:1:1\n" for word in "abcdefghijklmnop")
        pair, said = trial.suspects(f"{noise}error[E0425]: no `charge`\n --> src/a_user.rs:2:1\n")
        self.assertEqual(([change["number"] for change in pair], said[0]),
                         ([3, 4], "src/a_user.rs:2: no `charge` (written by #3, `charge` changed by #4)"))

    def test_what_was_built_counts_only_where_the_order_kept_it(self):
        self.clash()
        self.queue(3, 4, 2)
        train.assemble(self.repo, self.directory)
        trial = train.Trial(self.repo, self.directory, train.look(self.directory)["union"])
        for point in (1, 3):
            trial.once(f"ui build at {point}", ["ui"], set)
        whole = trial.points[-1]
        trial.put_last(trial.union["changes"][1])
        union = train.look(self.directory)["union"]
        self.assertEqual([change["number"] for change in union["changes"]], [3, 2, 4])
        self.assertEqual(list(union["probes"]), ["ui build at 3"])
        self.assertEqual(self.git("diff", "--name-only", trial.points[-1], whole), "")
        self.assertFalse("bill" in self.git("show", f"{trial.points[2]}:src/a_api.rs"))

    def test_what_stops_several_lanes_is_traced_in_one(self):
        self.pull(3, "src/a_both.rs", "three\n", also="src/three.rs")
        self.queue(1, 2, 3)
        traced = []

        def blame(trial, lane):
            traced.append(lane)
            return {(3, self.head(3)): [f"{lane}: why"]}, []

        train.assemble(self.repo, self.directory)
        with train.recorded(self.directory) as state:
            state["union"]["lanes"] = {"host": train.REFUSED, "ui": train.REFUSED}
        with patch.object(train.Trial, "blame", blame):
            self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual(traced, ["host"])
        self.assertLeft(3, train.FAILED, "host: why")
        self.assertEqual((sorted(self.landed()), sorted(self.commands())), ([1, 2], ["test:host", "test:ui"]))

    def test_a_file_that_is_not_utf_8_holds_nothing_up(self):
        self.clash()
        self.git("switch", "-q", "--detach", self.head(4))
        (self.repo / "src/latin.txt").write_bytes(b"\xe9\n")
        self.git("push", "-q", "--force", "origin", f"{self.commit('docs/four.md', 'four')}:refs/pull/4/head")
        self.ride(3, 4, 2)
        self.assertLeft(4, train.FAILED, "may clash with #3")
        self.assertEqual(sorted(self.landed()), [2, 3])

    def test_what_passed_with_a_change_that_leaves_runs_again_without_it(self):
        # As when a branch failed only in ui, while the host lane it also
        # reaches had passed for everyone.
        self.pull(3, "src/a_break.rs", "BREAK far\n", also="src/host.rs")
        self.ride(2, 3)
        self.assertLeft(3, train.FAILED, "ui: a::tests::far fails with it and not without it")
        self.assertEqual(self.landed(), [2])
        hosts = [line.split()[1] for line in self.lines("commands") if line.startswith("test:host")]
        self.assertEqual([self.holds(union, "src/host.rs") for union in hosts], [True, False])
        self.assertTrue(all(self.holds(union, "src/c.rs") for union in hosts))

    def test_changes_tested_together_wait_for_each_other_and_ride_together(self):
        self.pull(3, "src/a_more.rs", "three\n", also="src/host.rs")
        self.pull(4, "src/a_break.rs", "BREAK far\n")
        self.queue(2, 3, 4)
        real, landed = train.Trial.blame, []

        def blame(trial, lane):
            # Host has passed for #2 and #3, and ui, which #3 needs too, hasn't.
            self.assertFalse(train.land_one(self.repo, self.directory, 2, self.two))
            landed.append(self.landed())
            return real(trial, lane)

        with patch.object(train.Trial, "blame", blame):
            self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((landed, sorted(self.landed())), ([[]], [2, 3]))
        self.assertLeft(4, train.FAILED, "fails with it and not without it")
        # #4 doesn't reach host, so that stands; #2 rides along as it lands with #3.
        tested = [line.split() for line in self.lines("commands") if line.startswith("test:")]
        self.assertEqual(sorted(name for name, _ in tested), ["test:host", "test:ui", "test:ui"])
        self.assertTrue(self.holds(tested[-1][1], "src/c.rs"))

    def test_none_of_a_group_lands_unless_all_of_it_would(self):
        self.pull(3, "src/three.rs", "three\n")
        (self.root / "deny-3").write_text(
            "6\nland-pr: dry run: CI on 123: Suites; would merge 123 as:\n\nthree (#3)\n\nIts body\n")
        self.ride(2, 3)
        self.assertLeft(3, train.LEFT_QUEUE, "CI on 123: Suites")
        self.assertNotIn("Its body", self.left(3)["reason"])
        self.assertEqual((self.landed(), self.commands()), ([2], ["test:host", "test:host"]))
        unions = [line.split()[1] for line in self.lines("commands")]
        self.assertEqual([self.holds(union, "src/three.rs") for union in unions], [True, False])
        self.assertNotIn("No lane has run on that combination", self.output)

    def test_a_landing_claims_all_it_was_tested_with(self):
        self.pull(3, "src/three.rs", "three\n")
        self.queue(2, 3)
        real, tried = train.attempt_landing, []

        def attempt(root, directory, entry, *options):
            for number in (2, 3):
                if train.queued(train.look(directory), number):
                    tried.append(number)
                    with self.assertRaisesRegex(train.Stop, "landing now"):
                        train.queue_main(root, ["drop", str(number)])
            return real(root, directory, entry, *options)

        self.patch(train, "attempt_landing", attempt)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((self.landed(), tried), ([2, 3], [2, 3, 2, 3, 2, 3, 3]))

    def test_a_group_waits_while_one_of_it_cannot_land_yet(self):
        self.pull(3, "src/three.rs", "three\n")
        denied = self.root / "deny-3"
        denied.write_text("7\nland-pr: dry run: waiting; would merge 123 as:\n")
        self.queue(2, 3)
        real, waited = train.attempt_landing, []

        def attempt(root, directory, entry, *options):
            again = real(root, directory, entry, *options)
            if again:
                waited.append(self.landed())
                if len(waited) == 2:
                    denied.unlink()
            return again

        self.patch(train, "attempt_landing", attempt)
        self.assertEqual(self.run_train("run"), 0, self.output)
        self.assertEqual((waited, self.landed(), self.commands()), ([[], []], [2, 3], ["test:host"]))

    def test_a_refusal_after_another_landed_says_what_main_holds(self):
        self.pull(3, "src/three.rs", "three\n")
        self.pull(4, "src/four.rs", "four\n")
        (self.root / "refuse-3").write_text("5\nland-pr: protocol 9 is taken\n")
        self.ride(2, 3, 4)
        self.assertLeft(3, train.LEFT_QUEUE, "protocol 9 is taken")
        note = "main now holds #2 without #3, which they were tested with. No lane has run on that combination"
        self.assertIn(note, self.output)
        for number in (2, 3, 4):
            self.assertEqual(self.left(number)["notes"], [note])
        # The one behind it doesn't follow until the lane has run on what main holds now.
        self.assertEqual((self.landed(), self.commands()), ([2, 4], ["test:host", "test:host"]))
        again = self.lines("commands")[1].split()[1]
        self.assertEqual([self.holds(again, path) for path in ("src/c.rs", "src/three.rs", "src/four.rs")],
                         [True, False, True])

    def test_tests_that_ran_beside_a_warning_still_count(self):
        self.pull(3, "src/a_warns.rs", "WARN\n")
        self.pull(4, "src/a_fine.rs", "four\n")
        self.pull(5, "src/a_break.rs", "BREAK far\n")
        (self.root / "flaky").touch()
        self.ride(3, 4, 5)
        self.assertLeft(5, train.FAILED, "a::tests::far fails with it and not without it")
        self.assertLeft(3, train.FAILED, "ui: it doesn't compile without warnings with it and not without it")
        self.assertEqual(self.landed(), [4])

    def test_a_lane_main_cannot_compile_passes_nobody(self):
        self.onto_main("src/b.rs", "NOCOMPILE\n")
        self.ride(1)
        self.assertLeft(1, train.LEFT_QUEUE, "doesn't compile without warnings on main")

    def test_a_rerun_that_runs_nothing_settles_nothing(self):
        for name in ("flaky", "renamed"):
            (self.root / name).touch()
        self.ride(1)
        self.assertLeft(1, train.LEFT_QUEUE, "only 0 of its 1 failing tests ran again")

    def test_nobody_is_blamed_for_what_fails_on_main_or_passes_again(self):
        self.onto_main("src/b.rs", "// BREAK mains\n")
        self.ride(1)
        self.assertIn("a::tests::mains fails on main at", self.output)
        self.assertEqual(self.landed(), [1])
        self.git("push", "-q", "-f", "origin", f"{self.main}:main")
        (self.root / "flaky").touch()
        self.pull(3, "src/a3.rs", "three\n")
        self.ride(3)
        self.assertEqual(self.landed(), [1, 3])
        # Its owner reads that too, whoever ran the train.
        self.assertEqual(self.add(3), 0)
        self.assertIn("a::tests::sometimes failed once and passed when run again", self.output)

    def test_a_lane_without_a_verdict_runs_once_more_and_then_blames_nobody(self):
        (self.root / "mute").write_text("once\n")
        self.ride(1)
        self.assertEqual((self.commands(), self.landed()), (["test:ui", "test:ui"], [1]))
        (self.root / "mute").write_text("once\ntwice\n")
        self.pull(3, "src/a3.rs", "three\n")
        self.ride(3)
        self.assertLeft(3, train.LEFT_QUEUE, "ended without a result")

    def test_a_verdict_needs_cargo_s_complete_account(self):
        failed = ("warning: unused import\n --> vendor/x/src/lib.rs:1:1\n\nfailures:\n    a::b - should panic\n\n"
                  "error: test failed, to rerun pass `-p app --test it`\n")
        ended = failed + "error: 1 target failed:\n    `-p app --test it`\n"
        crash = "  process didn't exit successfully: `it` (signal: 6, SIGABRT: process abort signal)\n"
        warning = "warning: unused import\n --> src/lib.rs:1:1\n"
        warned = warning + "cargo-lane: 1 warning from the workspace's crates (src/lib.rs:1); main's check fails\n"
        refused = "error[E0061]: wrong arguments\n --> src/lib.rs:1:1\n"
        killed = warned + "error: could not compile `app` (lib)\n\nCaused by:\n  (signal: 9, SIGKILL: kill)\n"
        nothing = (train.UNKNOWN, [], [])
        for expected, status, log in (
                ((train.BROKE, ["a::b"], [("--test", "it")]), 101, ended), (nothing, 255, ended),
                (nothing, 101, failed), (nothing, 101, ended + crash), (nothing, 101, "error: no space left\n"),
                ((train.REFUSED, [], []), 101, refused), (nothing, 1, refused), (nothing, 101, killed),
                ((train.WARNS, [], []), 1, warned), (nothing, 1, warning), ((train.PASSED, [], []), 0, warning)):
            with self.subTest(status=status, log=log):
                self.assertEqual(train.verdict(status, log), expected)

    # ---- Trains that end

    def test_another_takes_over_a_killed_train_without_repeating_finished_lanes(self):
        (self.root / "hang").write_text("test:ui")
        self.queue(1, 2)
        code = ("import sys; sys.path.insert(0, sys.argv[1]); import script_loader; from pathlib import Path\n"
                "train = script_loader.load_repo_script(sys.argv[2], 'scripts/merge-train', name='merge_train')\n"
                "train.GATHER = 0\n"
                "train.land.touched_lanes = lambda root, base, head: {'ui', 'host'}\n"
                "sys.exit(train.main(['run'], root=Path(sys.argv[3])))\n")
        running = subprocess.Popen([sys.executable, "-B", "-c", code, str(ROOT / "scripts"), str(ROOT), str(self.repo)],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 60
            while (((train.look(self.directory)["union"] or {"lanes": {}})["lanes"].get("host") is None
                    or "test:ui" not in self.commands()) and time.monotonic() < deadline):
                time.sleep(0.05)
            union = train.look(self.directory)["union"]
            self.assertEqual(union["lanes"], {"host": train.PASSED, "ui": None})
            with self.assertRaises(train.Busy), train.only_train(self.directory):
                pass
            leftover = json.loads((self.directory / "running.json").read_text())
            self.assertTrue(any(map(train.alive, leftover)))
        finally:
            running.kill()  # As a power cut would, with nothing cleaned up.
            running.wait(timeout=60)
        (self.root / "hang").unlink()
        self.assertEqual(self.add(1), 0, self.output)
        self.assertFalse(any(map(train.alive, leftover)))  # Nor does the old lane build on beside the new one.
        self.assertEqual(sorted(self.commands()), ["test:host", "test:ui", "test:ui"])
        self.assertEqual({line.split()[1] for line in self.lines("commands")}, {union["sha"]})
        self.assertEqual(sorted(self.landed()), [1, 2])

    def test_a_train_cut_off_while_changing_its_worktree_or_files_stops_nobody(self):
        self.ride(1)
        worktree = self.repo / ".worktrees/merge-train"
        lock = Path(self.git("rev-parse", "--path-format=absolute", "--git-path", "index.lock", where=worktree))
        for number, damage in ((3, lambda: (lock.touch(), (worktree / "src/a.rs").write_text("half\n"))),
                               (4, lambda: (worktree / ".git").unlink())):
            with self.subTest(number):
                damage()
                (self.directory / "changing-worktree").touch()
                (self.directory / "running.json").touch()  # Empty, as a power cut can leave a file.
                self.patch(train, "STOPPING", 0.1)
                self.pull(number, f"src/a{number}.rs", "new\n")
                self.assertEqual(self.add(number), 0, self.output)
        self.assertEqual(self.landed(), [1, 3, 4])

    def test_what_was_found_while_tracing_is_not_looked_for_again(self):
        self.pull(3, "src/a_new.rs", "BREAK far\n")
        self.queue(1, 3)
        blame = train.Trial.blame

        def cut_off(trial, lane):
            blame(trial, lane)
            raise KeyboardInterrupt

        with patch.object(train.Trial, "blame", cut_off), self.assertRaises(KeyboardInterrupt):
            self.run_train("run")
        before = self.commands()
        self.assertEqual(self.add(3), train.FAILED, self.output)
        self.assertEqual(self.commands(), before)

    def test_a_union_nobody_waits_for_is_dropped(self):
        self.queue(1)
        train.assemble(self.repo, self.directory)
        self.assertEqual(self.run_train("drop", "1"), 0)
        self.assertEqual(self.add(2), 0, self.output)
        self.assertEqual(self.commands(), ["test:host"])

    # ---- Conflicts and the rest

    def test_a_conflict_with_main_leaves_and_one_with_another_change_waits(self):
        self.pull(3, "src/a.rs", "another\n")
        self.onto_main("src/c.rs", "main\n")
        self.ride(1, 2, 3)
        self.assertLeft(2, train.LEFT_QUEUE, "conflicts with main in src/c.rs")
        self.assertIn("#3 waits for the next union", self.output)
        self.assertLeft(3, train.LEFT_QUEUE, "conflicts with main in src/a.rs")
        self.assertEqual(self.landed(), [1])

    def test_list_says_who_queued_what_and_drop_needs_it_queued(self):
        self.queue(1)
        self.assertEqual(self.run_train("list"), 0)
        self.assertIn(f"#1 {self.one} by tester, passed: nothing yet, nothing visible: a test", self.output)
        self.assertEqual(self.run_train("drop", "2"), 2)


if __name__ == "__main__":
    unittest.main()
