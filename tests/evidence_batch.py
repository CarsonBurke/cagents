#!/usr/bin/python3
"""Contract tests for scripts/evidence-batch: which steps run, what is reported and what is kept."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parent.parent

# Runs the steps once for each side as `pair --together` does. A step is
# `shot NAME CONTENT`, or `drive ...`, which fails when it names Missing.
NATIVE_EVIDENCE = r"""#!/usr/bin/env bash
# The real one's `with-slot)` is what evidence-batch looks for.
printf '%s\n' "$*" >>"$STUB_LOG/native-evidence"
printf '%s\n' "${CAGENTS_EVIDENCE_REMOTE_TOOL_COMMIT:-}" >>"$STUB_LOG/tool"
while [ $# -gt 0 ]; do
    case $1 in
        --task) task=$2; shift ;;
        --before) before=$2; shift ;;
        --after) after=$2; shift ;;
        --steps) steps=$2; shift ;;
        cancel) exit 0 ;;
    esac
    shift
done
shots=$task/shots
mkdir -p "$shots"
[ ! -e "$STUB_LOG/unreachable" ] || { echo 'could not reach the host' >&2; exit 255; }
rm -f "$shots"/*
shot() { printf %s "$2" >"$shots/$side-$1.webp"; printf '%s\t%s\n' "$side-$1.webp" "$revision" >>"$shots/manifest.tsv"; }
drive() { case "$*" in *Missing*) echo "$*" >"$shots/failed"; exit 1 ;; esac; }
status=0
for side in after before; do
    revision=${!side}
    rm -f "$shots/failed"
    if (. "$steps"); then result=0; else result=1; status=1; shot steps-stopped "$side stopped"; fi
    printf '%s\t%s\t%s\n' "$side" "$result" "$(cat "$shots/failed" 2>/dev/null)" >>"$shots/steps.tsv"
done
rm -f "$shots/failed"
exit $status
"""

# A picture whose content says `login` shows one.
PR_SCREENSHOTS = r"""#!/usr/bin/env bash
status=0
for path; do
    case $path in
        *.webp) if grep -q login "$path"; then echo "$path shows the login name" >&2; status=1; fi ;;
    esac
done
exit $status
"""

# Pictures here are text: equal text is an equal picture, and a sheet is its arguments.
MAGICK = r"""#!/usr/bin/python3
import sys
from pathlib import Path
arguments = sys.argv[1:]
if "broken" in arguments[-1]:
    sys.exit("cannot read it")
if arguments[0] == "identify":
    print(arguments[2].replace("%w", "100").replace("%h", "80"), end="")
elif arguments[-1] == "info:":
    before, after = (Path(path).read_text() for path in arguments[:2])
    print("0|0x0+0+0" if before == after else "12|3x4+5+6" if "caret" in after else "5000|50x60+7+8", end="")
else:
    Path(arguments[-1]).write_text("\n".join(arguments[:-1]))
"""

COPY = """#!/usr/bin/env bash
printf '%s %s\\n' "${0##*/}" "$*" >>"$STUB_LOG/copied"
"""


class EvidenceBatch(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory(prefix="evidence-batch-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.repository, self.state, self.log = (self.root / name for name in ("repository", "state", "log"))
        self.log.mkdir()
        programs = self.root / "bin"
        self.executable(programs / "magick", MAGICK)
        for name in ("ssh", "scp"):
            self.executable(programs / name, COPY)
        self.env = {"PATH": f"{programs}:/usr/bin:/bin", "HOME": str(self.root), "STUB_LOG": str(self.log),
                    "CAGENTS_EVIDENCE_BATCH_STATE": str(self.state), "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_AUTHOR_NAME": "a", "GIT_AUTHOR_EMAIL": "a@example.invalid",
                    "GIT_COMMITTER_NAME": "a", "GIT_COMMITTER_EMAIL": "a@example.invalid"}
        self.executable(self.repository / "scripts/native-evidence", NATIVE_EVIDENCE)
        self.executable(self.repository / "scripts/pr-screenshots", PR_SCREENSHOTS)
        (self.repository / "scripts/evidence-batch").write_bytes((REPOSITORY / "scripts/evidence-batch").read_bytes())
        subprocess.run(["git", "init", "--quiet", "--bare", str(self.root / "origin")], env=self.env, check=True)
        self.git("init", "--quiet", "--initial-branch=main")
        self.git("remote", "add", "origin", str(self.root / "origin"))
        self.base = self.commit("base")
        self.git("push", "--quiet", "origin", "main")
        # The union a train builds: every change so far, on main.
        self.git("branch", "union")

    def executable(self, path: Path, body: str) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body)
        path.chmod(0o755)

    def git(self, *arguments: str) -> str:
        return subprocess.run(["git", *arguments], cwd=self.repository, env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, message: str) -> str:
        self.git("add", "--all")
        self.git("commit", "--quiet", "--allow-empty", "--message", message)
        return self.git("rev-parse", "HEAD")

    def change(self, number: str, files: dict[str, str], merged: bool = True) -> str:
        """A pull request with these files, which After contains if merged."""
        self.git("checkout", "--quiet", "-b", f"feat/{number}", "main")
        for name, body in files.items():
            path = self.repository / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(body)
        head = self.commit(f"change {number}")
        self.git("push", "--quiet", "origin", f"HEAD:refs/pull/{number}/head")
        if merged:
            self.git("checkout", "--quiet", "union")
            self.git("merge", "--quiet", "--no-edit", head)
        self.git("checkout", "--quiet", "main")
        return head

    def batch(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run([sys.executable, str(self.repository / "scripts/evidence-batch"), *arguments],
                              env=self.env, capture_output=True, text=True, timeout=120)

    def run_batch(self, *changes: str, status: int = 0, options: tuple[str, ...] = ()) -> str:
        done = self.batch("run", "b1", *changes, "--after", "union", *options)
        self.assertEqual(done.returncode, status, done.stdout + done.stderr)
        return done.stdout + done.stderr

    def captures(self) -> list[str]:
        path = self.log / "native-evidence"
        return path.read_text().splitlines() if path.exists() else []

    def sheet(self, name: str) -> str:
        return (self.state / "cev-batch/b1" / f"{name}.webp").read_text()

    def test_every_change_is_taken_from_its_own_steps_and_gets_a_sheet(self) -> None:
        self.change("11", {"scenes/a.sh": "# evidence options: --width 1200\nshot list $side\n",
                           "scenes/helper.sh": "echo not a scene\n"})
        self.change("12", {"scenes/b.sh": "# evidence options:\nshot pane $side\n"})
        union = self.git("rev-parse", "union")
        report = self.run_batch("11", "feat/12", options=("--after-from", "train1", "--host", "builder"))
        self.assertIn("#11: complete, 2 pictures", report)
        self.assertIn("feat/12: complete, 2 pictures", report)
        self.assertIn("every change is complete", report)
        first, second = sorted(self.captures())
        for capture, task in ((first, "b1-11"), (second, "b1-12-")):
            self.assertIn(f"--remote builder --task {self.state}/cev/{task}", capture)
            self.assertIn(f" pair --together --before {self.base} --after {union} --after-from train1", capture)
        self.assertTrue(first.endswith(" --width 1200"), first)
        self.assertEqual(set((self.log / "tool").read_text().split()), {union})
        sheet = self.sheet("b1-11")
        self.assertIn(f"#11   Before: {self.base[:10]}   After: {union[:10]}", sheet)
        self.assertLess(sheet.index("before-list.webp"), sheet.index("after-list.webp"))
        self.assertIn("b1-11.webp", (self.log / "copied").read_text())
        self.assertIn("builder:.local/state/cev-batch/b1/", (self.log / "copied").read_text())

    def test_a_stopped_side_keeps_its_other_pictures_and_names_the_control(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"
                                   "[ $side = after ] || drive click Missing button\nshot late $side\n"})
        self.change("12", {"b.sh": "# evidence options:\nshot pane $side\n"})
        report = self.run_batch("11", "12", status=1)
        self.assertIn("#11: NOT COMPLETE", report)
        self.assertIn("the before side stopped at: click Missing button", report)
        self.assertIn("before-late is missing", report)
        self.assertNotIn("before-list is missing", report)
        self.assertIn("#12: complete", report)
        self.assertIn("not complete: #11", report)
        sheet = self.sheet("b1-11")
        self.assertIn("MISSING", sheet)
        self.assertIn("before-steps-stopped.webp", sheet)

    def test_pictures_one_side_cannot_have_are_not_missing(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\n# evidence after-only: undone\n# evidence optional: hint\n"
                                   "[ $side = before ] || { shot undone x; shot hint x; }\nshot list $side\n"})
        report = self.run_batch("11")
        self.assertIn("before-hint was not taken", report)
        self.assertNotIn("missing", report)
        self.assertIn("After only", self.sheet("b1-11"))

    def test_an_expected_picture_neither_side_took_is_missing(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\n# evidence after-only: undone\nshot list $side\n"})
        self.assertIn("after-undone is missing", self.run_batch("11", status=1))

    def test_a_sheet_says_what_is_wrong_and_shows_what_was_never_taken(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\n# evidence both: list\ndrive click Missing button\n"
                                   "shot list $side\n"})
        report = self.run_batch("11", status=1)
        self.assertIn("before-list is missing", report)
        self.assertIn("after-list is missing", report)
        sheet = self.sheet("b1-11")
        self.assertIn("NOT COMPLETE", sheet)
        self.assertIn("the after side stopped at: click Missing button", sheet)
        self.assertEqual(sheet.count("MISSING"), 2)

    def test_a_pair_that_shows_no_difference_is_said_and_does_not_fail(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot same x\nshot blink \"caret $side\"\nshot list $side\n"})
        report = self.run_batch("11")
        self.assertIn("same is identical on both sides", report)
        self.assertIn("blink is almost identical: 12 pixels differ, at 3x4+5+6", report)
        self.assertNotIn("list is", report)

    def test_a_picture_that_may_show_an_identity_is_not_complete(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list \"login $side\"\n"})
        self.assertIn("after-list.webp may show the login name", self.run_batch("11", status=1))

    def test_a_capture_that_never_ran_says_why_and_forgets_older_pictures(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"})
        self.run_batch("11")
        (self.log / "unreachable").touch()
        report = self.run_batch("11", status=1, options=("--again",))
        self.assertIn("the capture failed with status 255: could not reach the host", report)
        self.assertIn("NOT COMPLETE, 0 pictures", report)
        self.assertIn("NOT COMPLETE", self.sheet("b1-11"))
        self.assertNotIn("before-list.webp", self.sheet("b1-11"))
        earlier, = (self.state / "cev/b1-11/earlier").iterdir()
        self.assertTrue((earlier / "shots/before-list.webp").exists())

    def test_steps_that_take_no_picture_are_not_complete(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\n:\n"})
        self.assertIn("its steps took no picture", self.run_batch("11", status=1))

    def test_one_change_that_cannot_be_judged_leaves_the_others_their_reports(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot broken $side\n"})
        self.change("12", {"b.sh": "# evidence options:\nshot pane $side\n"})
        report = self.run_batch("11", "12", status=1)
        self.assertIn("its pictures could not be judged: magick: cannot read it", report)
        self.assertIn("#12: complete, 2 pictures", report)
        self.assertIn("#12: complete", (self.state / "cev-batch/b1/b1-12.txt").read_text())

    def test_the_same_command_again_takes_only_what_was_not_complete(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"})
        self.change("12", {"b.sh": "# evidence options:\n[ -e \"$STUB_LOG/fixed\" ] || drive Missing\nshot pane $side\n"})
        self.run_batch("11", "12", status=1)
        (self.log / "fixed").touch()
        self.assertIn("#11: complete, 2 pictures", self.run_batch("11", "12"))
        tasks = [capture.split("/cev/")[1].split()[0] for capture in self.captures()]
        self.assertEqual(sorted(tasks), ["b1-11", "b1-12", "b1-12"])
        self.run_batch("11", "12", options=("--again",))
        self.assertEqual(len(self.captures()), 5)

    def test_registered_steps_replace_the_branchs_and_are_shared_by_changes(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot old $side\n"})
        self.change("12", {"readme": "x"})
        scene, second = self.root / "scene.sh", self.root / "second.sh"
        scene.write_text("# evidence options:\nshot new $side\n")
        second.write_text("# evidence options:\n# evidence before: feat/11\nshot second $side\n")
        self.assertEqual(self.batch("register", "11", str(scene), str(second)).returncode, 0)
        self.assertEqual(self.batch("register", "12", str(scene)).returncode, 0)
        report = self.run_batch("11", "12")
        self.assertIn("#11 #12: complete", report)
        self.assertEqual(len(self.captures()), 2)
        self.assertIn("new", self.sheet("b1-11"))
        second_task, = {path.stem for path in (self.state / "cev-batch/b1").glob("*.webp")} - {"b1-11"}
        self.assertIn(f"Before: {self.git('rev-parse', 'feat/11')[:10]}", self.sheet(second_task))

    def test_changes_with_like_names_keep_their_own_pictures_across_runs(self) -> None:
        names = ("fix/a-long-shared-start-one", "fix/a-long-shared-start-two", "feat/like", "fix/like")
        for number, name in enumerate(names, 11):
            self.change(str(number), {f"{number}.sh": f"# evidence options:\nshot list {name}$side\n"})
            self.git("branch", "-m", f"feat/{number}", name)
            self.run_batch(name)
        tasks = [path.name for path in (self.state / "cev").iterdir()]
        self.assertEqual(len(tasks), len(names))
        self.assertLessEqual(max(map(len, tasks)), 18)
        self.assertFalse(list((self.state / "cev").glob("*/earlier")))

    def test_nothing_runs_when_a_change_cannot(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"})
        self.change("12", {"b.sh": "shot list $side\n"})
        self.change("13", {"c.sh": "# evidence options:\n"}, merged=False)
        self.change("14", {"d.sh": "# evidence options:\n# evidence sides: x\n"})
        report = self.run_batch("11", "12", "13", "14", "nowhere", status=2)
        self.assertIn("#12 has no steps", report)
        self.assertRegex(report, r"#13 is at \w+, and After \(\w+\) has none of it")
        self.assertIn("unknown line `# evidence sides:`", report)
        self.assertIn("nowhere is neither", report)
        self.assertEqual(self.captures(), [])

    def test_a_head_that_moved_on_after_the_build_is_said(self) -> None:
        built = self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"})
        self.git("checkout", "--quiet", "feat/11")
        head = self.commit("a comment")
        self.git("push", "--quiet", "origin", "HEAD:refs/pull/11/head")
        self.assertIn(f"After lacks the last 1 commits of #11, at {head[:12]}, and has it up to {built[:12]} (change 11)",
                      self.run_batch("11"))

    def test_fixtures_without_the_shared_slot_are_refused(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n", "scripts/native-evidence": "#!/bin/sh\n"})
        self.git("checkout", "--quiet", "main")
        self.assertIn("--tool", self.run_batch("11", status=2))
        self.run_batch("11", options=("--tool", "main"))
        self.assertEqual((self.log / "tool").read_text().strip(), self.base)

    def test_cancel_reaches_every_pair_of_the_batch(self) -> None:
        self.change("11", {"a.sh": "# evidence options:\nshot list $side\n"})
        self.run_batch("11", options=("--host", "builder"))
        self.assertEqual(self.batch("cancel", "b1").returncode, 0)
        self.assertEqual(self.captures()[-1], f"--remote builder --task {self.state}/cev/b1-11 cancel")
        self.assertEqual(self.batch("cancel", "b2").returncode, 2)

    def test_cancel_starts_none_of_the_pairs_still_waiting(self) -> None:
        for number in ("11", "12"):
            self.change(number, {f"{number}.sh": f"# evidence options:\nshot list $side{number}\n"
                                 '[ $side = after ] || "$PYTHON" "$BATCH" cancel b1\n'})
        self.env |= {"PYTHON": sys.executable, "BATCH": str(self.repository / "scripts/evidence-batch")}
        report = self.run_batch("11", "12", status=1, options=("--at-once", "1"))
        self.assertIn("#11: complete", report)
        self.assertIn("#12: NOT COMPLETE", report)
        self.assertIn("cancelled before this was taken", report)
        self.assertFalse(any("b1-12 pair" in capture for capture in self.captures()))
        self.assertIn("#12: complete", self.run_batch("12"))
        self.assertIn("b1-11", (self.state / "cev-batch/b1/tasks").read_text())

    def test_stopping_starts_no_more(self) -> None:
        for number in ("11", "12"):
            self.change(number, {f"{number}.sh": f"# evidence options:\nshot list $side{number}\n"
                                 '[ $side = after ] || kill -INT "$(cat "$STUB_LOG/batch")"\nsleep 1\n'})
        with subprocess.Popen(["bash", "-c", 'echo $$ >"$STUB_LOG/batch"; exec "$@"', "-", sys.executable,
                               str(self.repository / "scripts/evidence-batch"), "run", "b1", "11", "12", "--after", "union",
                               "--at-once", "1"], env=self.env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, text=True) as running:
            self.assertIn("started no more", running.communicate(timeout=60)[1])
        self.assertEqual(running.returncode, 130)
        self.assertEqual(len(self.captures()), 1)

    @unittest.skipUnless(shutil.which("magick"), "needs ImageMagick")
    def test_a_real_tint_is_a_difference(self) -> None:
        os.unlink(self.root / "bin/magick")
        draw = ("shot() { magick -size 200x100 \"xc:$2\" \"$shots/$side-$1.webp\"; "
                "printf '%s\\t%s\\n' \"$side-$1.webp\" \"$revision\" >>\"$shots/manifest.tsv\"; }\n")
        self.change("11", {"a.sh": f"# evidence options:\n{draw}shot same white\n"
                                   "[ $side = before ] && c=white || c=#f4f4f4; shot tint $c\n"
                                   "[ $side = before ] && c=#1b1b1b || c=#1b1b2b; shot blue $c\n"})
        report = self.run_batch("11")
        self.assertIn("same is identical", report)
        self.assertNotIn("tint is", report)
        self.assertNotIn("blue is", report)

    @unittest.skipUnless(shutil.which("magick"), "needs ImageMagick")
    def test_a_real_sheet_puts_before_left_and_after_right(self) -> None:
        os.unlink(self.root / "bin/magick")
        self.change("11", {"a.sh": "# evidence options:\n"
                                   "shot() { local c=blue; [ $side = before ] && c=red; magick -size 200x100 xc:$c "
                                   "\"$shots/$side-$1.webp\"; "
                                   "printf '%s\\t%s\\n' \"$side-$1.webp\" \"$revision\" >>\"$shots/manifest.tsv\"; }\n"
                                   "shot 'odd name 100%'\n"})
        self.run_batch("11")
        sheet = self.state / "cev-batch/b1/b1-11.webp"
        size, left, right = subprocess.run(
            ["magick", str(sheet), "-format", "%wx%h %[pixel:p{100,150}] %[pixel:p{336,150}]", "info:"],
            capture_output=True, text=True, check=True).stdout.split(" ")
        self.assertEqual(size, "436x200")
        red, blue = ([int(float(part)) for part in colour[colour.index("(") + 1:-1].split(",")] for colour in (left, right))
        self.assertGreater(red[0], 200)
        self.assertGreater(blue[2], 200)


if __name__ == "__main__":
    unittest.main()
