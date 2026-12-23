#!/usr/bin/python3
"""Contracts for scripts/rust-ci and the workflow that runs it; nothing here compiles Rust."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402

ci = script_loader.load_repo_script(ROOT, "scripts/rust-ci", name="rust_ci", register=False)
WORKFLOW = (ROOT / ".github/workflows/rust.yml").read_text()
SHA = "a" * 40


class Planning(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name)
        for path, text in {
                "Cargo.toml": '[package]\nname = "cagents"\n[workspace]\nmembers = ["crates/*"]\n',
                "src/lib.rs": "", "docs/guide.md": "", ".github/workflows/rust.yml": "",
                "crates/cagents-cli/Cargo.toml": '[package]\nname = "cagents-cli"\n', "crates/cagents-cli/src/lib.rs": "",
                "crates/cagents-cli/tests/install.rs": 'root.join("scripts/install-ceditor")\n',
                **{f"scripts/{name}": "" for name in ("cargo-lane", "install-ceditor", "release", "rust-ci",
                                                      "script_reads.py")},
                "crates/cagents-ui/Cargo.toml": '[package]\nname = "cagents-ui"\n', "crates/cagents-ui/src/lib.rs": "",
                "crates/ceditor/Cargo.toml": '[package]\nname = "ceditor"\n[dependencies]\ncagents = "0"\n',
                "crates/ceditor/src/lib.rs": "", "Cargo.lock": "version = 4\n"}.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text)
        self.git("init", "-q", "-b", "main")
        self.commit("base")

    def git(self, *arguments):
        subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def needed(self, event, lanes="", sha="", **environment):
        return [lane for lane in ci.LANES if ci.needed(self.repo, lane, event, lanes, sha, environment)]

    def lanes(self, *changed):
        """The lanes a pull request changing CHANGED needs, judged from its merge result."""
        self.git("checkout", "-q", "-B", "change", "main")
        for path in changed:
            (self.repo / path).write_text("changed = 1\n" if path.endswith(".lock") else "// changed\n")
        self.commit("change")
        self.git("checkout", "-q", "-B", "merge", "main")
        self.git("merge", "-q", "--no-ff", "-m", "merge", "change")
        return self.needed("pull_request")

    def test_a_pull_request_gets_the_lanes_its_change_reaches(self):
        self.assertEqual(self.lanes("crates/cagents-cli/src/lib.rs"), ["cli"])
        self.assertEqual(self.lanes("crates/ceditor/src/lib.rs"), ["editor"])
        self.assertEqual(self.lanes("src/lib.rs"), ["cli", "editor"])
        self.assertEqual(self.lanes("Cargo.lock"), ["cli", "editor"])

    def test_a_change_no_covered_lane_builds_plans_nothing(self):
        self.assertEqual(self.lanes("docs/guide.md"), [])
        # The UI's own lane runs only when asked for.
        self.assertEqual(self.lanes("crates/cagents-ui/src/lib.rs"), [])

    def test_a_change_to_how_the_lanes_run_runs_them_all(self):
        for path in (".github/workflows/rust.yml", "scripts/rust-ci", "scripts/script_reads.py", "scripts/cargo-lane"):
            with self.subTest(path=path):
                self.assertEqual(self.lanes(path), list(ci.PULL_REQUEST_LANES))

    def test_a_script_runs_only_the_lanes_of_the_rust_that_uses_it(self):
        self.assertEqual(self.lanes("scripts/release"), [])
        self.assertEqual(self.lanes("scripts/install-ceditor"), ["cli"])

    def test_only_scripts_the_lane_is_known_to_use_stay_in_its_checkout(self):
        self.assertEqual(ci.hide_scripts(self.repo, "editor"), ["scripts/install-ceditor", "scripts/release"])
        self.git("sparse-checkout", "disable")
        self.assertEqual(ci.hide_scripts(self.repo, "cli"), ["scripts/release"])
        self.assertEqual({path.name for path in (self.repo / "scripts").iterdir()},
                         {"cargo-lane", "install-ceditor", "rust-ci", "script_reads.py"})
        self.assertTrue((self.repo / "src/lib.rs").is_file())
        # The workflow ends by checking that the source did not change.
        self.git("diff", "--exit-code")
        self.git("diff", "--cached", "--exit-code")

    def dispatch(self, lanes="cli,editor", sha=SHA, ref="refs/heads/merge-train/1", at=SHA):
        return self.needed("workflow_dispatch", lanes, sha, GITHUB_REF=ref, GITHUB_SHA=at)

    def test_a_dispatch_runs_the_named_lanes_at_the_named_head_of_a_branch(self):
        self.assertEqual(self.dispatch("editor, cli"), ["cli", "editor"])
        self.assertEqual(self.dispatch("cli"), ["cli"])
        self.assertEqual(self.dispatch("ui", ref="refs/heads/fix/a-pull-request"), ["ui"])
        for refused in ({"lanes": "dictate"}, {"lanes": "cli,cef"}, {"lanes": ""}, {"sha": "b" * 40}, {"sha": ""},
                        {"sha": SHA[:12]}, {"ref": "refs/tags/merge-train/1"}):
            with self.subTest(**refused), self.assertRaises(ci.Refused):
                self.dispatch(**refused)

    def test_the_plan_prints_only_its_answer(self):
        for wanted, printed in ((True, "true\n"), (False, "false\n")):
            with self.subTest(wanted=wanted), mock.patch.object(ci, "needed", return_value=wanted) as asked, \
                    contextlib.redirect_stdout(io.StringIO()) as shown:
                self.assertEqual(ci.main(["plan", "cli", "--event", "e", "--lanes", "l", "--sha", SHA]), 0)
                self.assertEqual(shown.getvalue(), printed)
                asked.assert_called_once_with(ci.ROOT, "cli", "e", "l", SHA, os.environ)
        with mock.patch.object(ci, "needed", side_effect=ci.Refused("no")), \
                contextlib.redirect_stdout(io.StringIO()) as shown, contextlib.redirect_stderr(io.StringIO()):
            self.assertNotEqual(ci.main(["plan", "cli", "--event", "e"]), 0)
            self.assertEqual(shown.getvalue(), "")

    def request(self, *arguments, repository="CarsonBurke/cagents"):
        """The dispatch `request` sends for a pull request at SHA, what it prints and its status."""
        calls = []

        def gh(command, **_):
            calls.append(command)
            answer = {"head": {"ref": "fix/it", "repo": {"full_name": repository}}} if "/pulls/" in command[-1] \
                else {"object": {"sha": SHA}}
            return subprocess.CompletedProcess(command, 0, "https://run\nhint: advice\n" if "workflow" in command else json.dumps(answer), "")

        with mock.patch.object(ci.subprocess, "run", gh), contextlib.redirect_stdout(io.StringIO()) as shown, \
                contextlib.redirect_stderr(io.StringIO()) as error:
            status = ci.main(["request", *arguments])
        return [call for call in calls if "workflow" in call], shown.getvalue() + error.getvalue(), status

    def test_a_request_dispatches_the_lanes_at_the_pull_requests_head(self):
        dispatched, shown, status = self.request("7")
        self.assertEqual(status, 0)
        self.assertEqual(dispatched, [["gh", "workflow", "run", "rust.yml", "-R", "CarsonBurke/cagents", "--ref", "fix/it",
                                       "-f", "lanes=ui,host", "-f", f"sha={SHA}"]])
        self.assertEqual(shown, f"ui,host at {SHA} (fix/it): https://run\n")
        dispatched, _, _ = self.request("merge-train/9", "--lanes", "cli,editor,ui")
        self.assertIn("merge-train/9", dispatched[0])
        self.assertIn("lanes=cli,editor,ui", dispatched[0])

    def test_a_request_asks_github_about_the_branch_it_names_and_no_other(self):
        asked = []
        with mock.patch.object(ci.subprocess, "run", side_effect=lambda command, **_: (
                asked.append(command[-1]), subprocess.CompletedProcess(command, 1, "", "Not Found"))[1]):
            with self.assertRaises(ci.Refused):
                ci.request(ROOT, "fix/it#7?", "ui")
        self.assertEqual(asked, ["repos/CarsonBurke/cagents/git/ref/heads/fix/it%237%3F"])

    def test_a_request_that_cannot_run_dispatches_nothing(self):
        for arguments, options in ((["7"], {"repository": "someone/cagents"}), (["7", "--lanes", "cef"], {}),
                                   (["7", "--lanes", ""], {})):
            with self.subTest(arguments=arguments, **options):
                dispatched, shown, status = self.request(*arguments, **options)
                self.assertEqual((dispatched, status), ([], 2), shown)

    def test_any_other_event_is_refused(self):
        for event in ("push", "pull_request_target"):
            with self.subTest(event=event), self.assertRaises(ci.Refused):
                self.needed(event)


class Running(unittest.TestCase):
    def test_a_lane_runs_what_its_mise_task_runs(self):
        tasks = tomllib.loads((ROOT / "mise.toml").read_text())
        for lane in ci.LANES:
            with self.subTest(lane=lane):
                task = tasks["tasks"][f"test:{lane}"]
                self.assertIn('default="--all-targets"', task["usage"])
                features = ["--features", ci.FEATURES[lane]] if lane in ci.FEATURES else []
                more = f'case " $* " in *" --all-targets "*) set -- "$@" {" ".join(features)} ;; esac; ' if features else ""
                self.assertEqual(task["run"][0],
                                 f'eval "set -- $usage_cargo_args"; {more}case " $* " in *" --no-fail-fast "*) ;; '
                                 '*) set -- --no-fail-fast "$@" ;; esac; '
                                 f'exec scripts/cargo-lane test {{{{vars.{lane}}}}} "$@"')
                self.assertEqual(ci.lane_command(ROOT, lane)[1:],
                                 ["--gate", "cargo", "test", "--no-fail-fast", *tasks["vars"][lane].split(), "--all-targets",
                                  *features])

    def test_the_build_leaves_warnings_to_the_test_step_which_fails_on_them(self):
        commands = []
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, \
                mock.patch.dict(os.environ, {"RUST_CI_OUT": out}), mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                mock.patch.object(ci, "run", lambda command, log, environment: commands.append((log.name, command)) or 7), \
                mock.patch.object(ci, "side_by_side", lambda *asked: ci.run(*asked)):
            self.assertEqual([ci.main([step, "cli"]) for step in ("build", "test")], [7, 7])
        (build_log, build), (test_log, test) = commands
        self.assertEqual((build_log, test_log), ("build.log", "test.log"))
        self.assertEqual(test[-2:], ["--", "--show-output"])
        test = test[:-2]
        self.assertEqual(test, ci.lane_command(ROOT, "cli"))
        self.assertEqual([word for word in build if word not in ("--allow-warnings", "--no-run")], test)
        self.assertLess(build.index("--allow-warnings"), build.index("test"))
        self.assertEqual(build[-1], "--no-run")

    def test_the_host_tests_get_the_daemon_built_for_them(self):
        runs = []
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home:
            out = Path(home, "out")

            def run(command, log, environment, answer=None):
                runs.append((command, log.name, environment.get(ci.HOST_HELPER)))
                if answer:
                    answer.write_text(f"{sys.executable}\n")
                return 0

            with mock.patch.dict(os.environ, {"RUST_CI_OUT": str(out)}), mock.patch.object(ci, "run", run), \
                    mock.patch.object(ci, "side_by_side", run), \
                    mock.patch.object(ci, "lane_environment", lambda lane: {}), \
                    contextlib.redirect_stderr(io.StringIO()) as error:
                self.assertEqual([ci.main([step, "host"]) for step in ("build", "test")], [0, 0])
                tests = ci.lane_command(ROOT, "host")
                self.assertEqual(runs[1], ([sys.executable, "-B", str(ROOT / "scripts/cargo-host-test-helper.py"),
                                            *tests[tests.index("cargo"):]], "build.log", None))
                self.assertEqual(runs[2], ([*tests, "--", "--show-output"], "test.log", sys.executable))
                # Without it those tests would start whatever daemon they find.
                (out / "host-helper").write_text("")
                self.assertEqual((ci.main(["test", "host"]), len(runs)), (2, 3))
                self.assertIn("no daemon for the tests to start", error.getvalue())

    def test_test_programs_run_side_by_side_and_report_as_cargo_would_have(self):
        # A Cargo that runs three programs through its runner, each from its own folder.
        cargo = """
import os, shlex, subprocess, sys
for name in ("waits", "fails", "crashes"):
    print("Running", name, flush=True)
    status = subprocess.run([*shlex.split(os.environ[RUNNER]), HERE + "/" + name, "--show-output"],
                            cwd=HERE + "/in", env={**os.environ, "CARGO_PKG_NAME": name}).returncode
    print("ended", status, flush=True)
"""
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home, mock.patch.object(ci, "USER_SCOPE", ()), \
                contextlib.redirect_stdout(mock.Mock(buffer=io.BytesIO())):
            Path(home, "in").mkdir()
            Path(home, "cargo").write_text(f"#!{sys.executable}\nRUNNER, HERE = {ci.RUNNER!r}, {home!r}{cargo}")
            # `waits` ends only once the others have started.
            for name, does in (("waits", 'until [ -e fails ] && [ -e crashes ]; do sleep 0.1; done'),
                               ("fails", ": > fails; exit 101"), ("crashes", ": > crashes; kill -ABRT $$")):
                Path(home, name).write_text(f'#!/bin/sh\n{does}\n'.replace("; exit", '; echo "$CARGO_PKG_NAME $1 ${%s-none}"; exit'
                                                                             % ci.RUNNER))
            for name in ("cargo", "waits", "fails", "crashes"):
                Path(home, name).chmod(0o755)
            log = Path(home, "test.log")
            status = ci.side_by_side([f"{home}/cargo", "test"], log, dict(os.environ))
            self.assertEqual((status, log.read_text()), (0, "Running waits\nended 0\nRunning fails\nfails --show-output none\n"
                                                            "ended 101\nRunning crashes\nended -6\n"))
            self.assertFalse(Path(home, "programs").exists())

    def test_a_command_that_answers_adds_the_rest_to_the_log(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out, mock.patch.object(sys, "stdout", mock.Mock()):
            log, answer = Path(out, "build.log"), Path(out, "answer")
            log.write_text("before\n")
            self.assertEqual(ci.run(["sh", "-c", "echo it; echo progress >&2; exit 3"], log, dict(os.environ), answer), 3)
            self.assertEqual((answer.read_text(), log.read_text()), ("it\n", "before\nprogress\n"))
            self.assertEqual(ci.ended(Path(out), "build"), 3)

    def test_a_step_ends_as_its_command_did_and_keeps_its_output(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as out:
            log = Path(out, "build.log")
            for status in (0, 1, 101):
                with mock.patch.object(sys, "stdout", mock.Mock()) as shown:
                    self.assertEqual(ci.run(["sh", "-c", f"echo out; echo err >&2; exit {status}"], log, dict(os.environ)), status)
                self.assertEqual(shown.buffer.write.call_count, 2)
                self.assertEqual(log.read_text(), "out\nerr\n")
                self.assertEqual(ci.ended(Path(out), "build"), status)

    def test_the_workspace_compiles_through_clippy_or_not_at_all(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as home:
            Path(home, "bin").mkdir()
            Path(home, "rustc").write_text(f"#!/bin/sh\necho {home}\n")
            Path(home, "rustc").chmod(0o755)
            with mock.patch.dict(os.environ, {"PATH": f"{home}:{os.environ['PATH']}"}):
                with self.assertRaises(ci.Refused):
                    ci.lane_environment("cli")
                driver = Path(home, "bin/clippy-driver")
                driver.write_text("")
                driver.chmod(0o755)
                environment = ci.lane_environment("cli")
                self.assertEqual(ci.lane_environment("ui")["CARGO_PROFILE_TEST_DEBUG"], "0")
                self.assertLessEqual(int(ci.lane_environment("ui")["CARGO_BUILD_JOBS"]), 3)
                self.assertEqual(environment["RUSTC_WORKSPACE_WRAPPER"], str(driver))
                self.assertEqual(environment["CARGO_NET_OFFLINE"], "true")

    def test_a_lane_only_the_build_host_runs_is_refused(self):
        with self.assertRaises(ci.Refused):
            ci.lane_command(ROOT, "cef")


# What two failing harnesses and their Cargo print, as the log keeps it.
FAILED = """\
     Running unittests src/lib.rs (target/debug/deps/cagents-0a1b)
test a::one ... FAILED
test a::two ... ok

failures:

---- a::one stdout ----
thread 'a::one' panicked at src/a.rs:3:5:
failures:
    not::a_test

failures:
    a::one

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

failures:

---- contract stdout ----

failures:
    contract
    other::contract - should panic

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

error: 2 targets failed:
    `-p cagents --lib`
    `-p cagents-cli --test cli_contracts`
"""
CRASHED = FAILED.replace("error: 2 targets failed:\n", "error: 3 targets failed:\n    `-p cagents-os --lib`\n")
# As many harnesses as results, though the crashed one gave none.
MISLEADING = """\
error: test failed, to rerun pass `-p cagents-os --lib`

Caused by:
  process didn't exit successfully: `cagents_os-0a1b` (signal: 11, SIGSEGV: invalid memory reference)
""" + CRASHED.replace("test result: FAILED. 0", "test result: FAILED. 0 passed\n\nfailures:\n    fake::test\n\ntest result: FAILED. 0")
BROKEN = """\
\x1b[1m\x1b[31merror[E0308]\x1b[0m: mismatched types
   --> src/a.rs:7:9
    |
error: could not compile `cagents` (lib) due to 1 previous error
"""
WARNED = "warning: unused variable: `x`\n --> src/a.rs:7:9\n"
CLOSING = "cargo-lane: 1 warning from the workspace's crates (src/a.rs:7); main's build check fails on them\n"


class Verdicts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rust-ci-")
        self.addCleanup(temporary.cleanup)
        self.out = Path(temporary.name)

    def verdict(self, build, test, build_log="", test_log=""):
        """The verdict on steps that ended with these statuses, None for one that did not end."""
        for name, status, log in (("build", build, build_log), ("test", test, test_log)):
            (self.out / f"{name}.log").write_text(log)
            (self.out / f"{name}.exit").unlink(missing_ok=True)
            if status is not None:
                (self.out / f"{name}.exit").write_text(f"{status}\n")
        found = ci.verdict(SHA, "cli", self.out)
        self.assertEqual((found["sha"], found["lane"]), (SHA, "cli"))
        self.assertIn(f"cli: {found['result']}", ci.summary(found))
        return found

    def judged(self, *steps):
        found = self.verdict(*steps)
        return found["result"], found["step"]

    def test_a_lane_passes_only_when_both_steps_did(self):
        for build in (0, 1, 2, 101, 137, None):
            for test in (0, 1, 2, 101, 137, None):
                with self.subTest(build=build, test=test):
                    self.assertEqual(self.judged(build, test) == ("passed", None), build == test == 0)

    def test_a_lane_that_was_not_judged_has_no_result(self):
        self.assertEqual(ci.verdict(SHA, "cli", self.out / "missing")["step"], "setup")
        killed = BROKEN + "  process didn't exit successfully: `clippy-driver` (signal: 9, SIGKILL: kill)\n"
        driver = "error: linking with `cc` failed: signal: 9 (SIGKILL)\n"
        linker = "  = note: collect2: fatal error: ld terminated with signal 9 [Killed]\n"
        disk = "error: failed to write target/debug/a.rlib: No space left on device (os error 28)\n"
        for steps, step in (((None, None), "setup"), ((None, None, "   Compiling cagents"), "build"), ((2, None), "build"),
                            ((101, None, killed), "build"), ((101, None, driver), "build"), ((101, None, linker), "build"),
                            ((101, None, disk), "build"),
                            ((0, None), "tests"), ((0, 2, WARNED, CLOSING), "tests"), ((0, 1, WARNED), "tests")):
            with self.subTest(steps=steps):
                self.assertEqual(self.judged(*steps), ("none", step))

    def test_a_lane_that_does_not_compile_names_the_errors(self):
        self.assertEqual(self.judged(101, None, BROKEN), ("failed", "build"))
        for quoted in ("No space left on device", "signal: 9"):
            for sign in "|~+-":
                self.assertEqual(self.judged(101, None, BROKEN + f'7 {sign}     fail("{quoted}");\n'), ("failed", "build"))
        self.assertEqual(self.verdict(101, None, BROKEN)["diagnostics"],
                         [{"level": "error", "message": "mismatched types", "path": "src/a.rs", "line": 7}])

    def test_failed_tests_are_named_with_their_harness(self):
        found = self.verdict(0, 101, WARNED, FAILED)
        self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
        self.assertEqual([(entry["target"], entry["test"]) for entry in found["failed_tests"]],
                         [("-p cagents --lib", "a::one"), ("-p cagents-cli --test cli_contracts", "contract"),
                          ("-p cagents-cli --test cli_contracts", "other::contract - should panic")])

    def test_a_crashed_harness_is_named_and_leaves_the_others_unpaired(self):
        for log in (CRASHED, MISLEADING):
            found = self.verdict(0, 101, "", log)
            self.assertEqual((found["result"], found["step"]), ("failed", "tests"))
            self.assertEqual({entry["target"] for entry in found["failed_tests"]}, {None})
            self.assertEqual(found["failed_targets"],
                             ["-p cagents-os --lib", "-p cagents --lib", "-p cagents-cli --test cli_contracts"])
            self.assertIn("harness `-p cagents-os --lib`", ci.summary(found))

    def test_a_passing_test_that_skipped_what_it_is_for_is_named(self):
        log = ("running 3 tests\ntest a::skipped ... ok\ntest a::real ... ok\ntest b::scope ... ok\n\nsuccesses:\n\n"
               "---- a::real stdout ----\ntest a::skipped ... ok\nran it all\n\n"
               "---- a::skipped stdout ----\nsetting up\nskipped: keyring is not installed\nskipping the rest\n\n"
               "---- b::scope stdout ----\nscope isolation unqualified: no user scope\n\n"
               "successes:\n    a::real\n    a::skipped\n    b::scope\n\ntest result: ok. 3 passed; 0 failed; 0 ignored\n")
        found = self.verdict(0, 0, test_log=log)
        self.assertEqual(found["result"], "passed")
        self.assertEqual(found["skipped_tests"], [
            {"test": "a::skipped", "says": "skipped: keyring is not installed"},
            {"test": "b::scope", "says": "scope isolation unqualified: no user scope"}])
        self.assertIn("- skipped `a::skipped`, which still needs the build host: skipped: keyring", ci.summary(found))

    def test_a_failed_lane_says_which_script_it_lacked(self):
        def missed(tests, line):
            (self.out / "hidden-scripts").write_text("scripts/release\nscripts/helper.py\n")
            return self.verdict(0, tests, test_log=line + "\n")

        for line, script in (("sh: 1: /home/x/scripts/release: not found", "scripts/release"),
                             ("ModuleNotFoundError: No module named 'helper'", "scripts/helper.py")):
            with self.subTest(line=line):
                found = missed(101, line)
                self.assertEqual(found["hidden_scripts"], [script])
                self.assertIn(f"the log names `{script}`", ci.summary(found))
        self.assertEqual(missed(101, "scripts/release-metadata: failed")["hidden_scripts"], [])
        self.assertEqual(missed(0, "ran scripts/release")["hidden_scripts"], [])

    def test_a_lane_only_warnings_fail_says_so(self):
        self.assertIn("from the workspace's crates\"", (ROOT / "scripts/cargo-lane").read_text())
        # Whether or not the warning is one whose place can be read.
        for warning in (WARNED, "warning: two\nlines\n"):
            self.assertEqual(self.judged(0, 1, warning, "test result: ok. 3 passed; 0 failed\n" + CLOSING), ("failed", "lint"))


def steps():
    """The workflow's steps, by name: each one's text."""
    return dict(re.findall(r"^      - name: (.+)\n((?:(?!      - name: ).*\n)*)", WORKFLOW, re.MULTILINE))


def step_script(name):
    """What GitHub runs for a step, with its lane expanded."""
    lines = steps()[name].split("        run: |\n")[1].splitlines()
    return "\n".join(line[10:] for line in lines if line.startswith(" " * 10)).replace("${{ matrix.lane }}", "cli")


class Workflow(unittest.TestCase):
    def test_it_runs_for_pull_requests_and_dispatches_with_nothing_to_steal(self):
        triggers = WORKFLOW[WORKFLOW.index("\non:"):WORKFLOW.index("\npermissions:")]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.MULTILINE), ["pull_request", "workflow_dispatch"])
        # A filter would leave some heads without a run, which land-pr refuses.
        self.assertRegex(triggers, r"(?m)^  pull_request:\n(?:  #.*\n)*  workflow_dispatch:\n")
        self.assertEqual(re.findall(r"permissions:\n((?:  +.+\n)+)", WORKFLOW), ["  contents: read\n"])
        self.assertNotIn("secrets.", WORKFLOW)
        self.assertNotIn("actions/cache", WORKFLOW)
        checkouts = WORKFLOW.count("uses: actions/checkout@")
        self.assertEqual(WORKFLOW.count("persist-credentials: false"), checkouts)
        for action in re.findall(r"uses: (\S+)", WORKFLOW):
            self.assertRegex(action, r"@[0-9a-f]{40}$")

    def test_every_job_tests_the_events_own_commit(self):
        self.assertIsNone(re.search(r"^\s*ref:", WORKFLOW, re.MULTILINE))

    def test_no_run_step_expands_what_a_caller_wrote(self):
        for step in steps().values():
            for expression in re.findall(r"\$\{\{\s*(.+?)\s*\}\}", step.partition("        run: ")[2]):
                self.assertRegex(expression, r"^matrix\.lane$")

    def test_every_covered_lane_has_a_job(self):
        self.assertEqual(re.findall(r"^  (\w+):\n    name:", WORKFLOW, re.MULTILINE), ["lane"])
        self.assertIn("    strategy:\n      fail-fast: false\n      matrix:\n"
                      f"        lane: [{', '.join(ci.PULL_REQUEST_LANES)}]\n"
                      "        # A dispatch has", WORKFLOW)
        dispatched = WORKFLOW[WORKFLOW.index("        exclude:\n"):WORKFLOW.index("    steps:\n")]
        for lane in ci.PULL_REQUEST_LANES:
            self.assertIn(f"          - lane: ${{{{ inputs.lanes && !contains(inputs.lanes, '{lane}') && '{lane}' || 'none' }}}}\n",
                          dispatched)
        # The first of these whose lanes are all named holds, so more lanes come before fewer.
        choices = [(set(re.findall(r"contains\(inputs\.lanes, '(\w+)'\)", names)), {entry["lane"] for entry in json.loads(jobs)})
                   for names, jobs in re.findall(r"^          (contains.+) && '(\[.*?\])'", dispatched, re.MULTILINE)]
        self.assertTrue(all(named == given for named, given in choices), choices)
        self.assertEqual([named for named, _ in choices], [{"ui", "host"}, {"ui"}, {"host"}])
        self.assertEqual({"ui", "host"}, set(ci.REQUESTED_LANES))
        self.assertIn("    name: Rust ${{ matrix.lane }}\n    runs-on: ", WORKFLOW)

    def test_the_host_lane_gets_the_zig_the_repository_pins(self):
        pinned = tomllib.loads((ROOT / "mise.toml").read_text())["tools"]["zig"]
        script = step_script("Install the pinned Zig")
        self.assertEqual(set(re.findall(r"\d+\.\d+\.\d+", script)), {pinned})
        self.assertRegex(script, r'"[0-9a-f]{64}  \$RUNNER_TEMP/zig\.tar\.xz" \| sha256sum --check --strict\n')

    def test_a_missing_font_fails_the_ui_lane_by_name(self):
        check = "fc-cache -f\n" + step_script("Install the fonts the UI's tests lay text out in").split("fc-cache -f\n")[1]
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            (Path(scratch) / "fc-cache").write_text("#!/bin/sh\n")
            for sans, status in (("Noto Sans", 0), ("DejaVu Sans", 1)):
                (Path(scratch) / "fc-match").write_text(
                    '#!/bin/sh\ncase $3 in sans-serif) echo "%s" ;; monospace) echo "Noto Sans Mono" ;; *) echo "$3" ;; esac\n'
                    % sans)
                for name in ("fc-cache", "fc-match"):
                    (Path(scratch) / name).chmod(0o755)
                result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c", check], capture_output=True, text=True,
                                        env={"PATH": f"{scratch}:{os.environ['PATH']}"})
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual("need Noto Sans for sans-serif, and this machine has DejaVu Sans" in result.stdout, status == 1)

    def test_the_scripts_a_lane_does_not_use_are_gone_before_it_builds(self):
        names = list(steps())
        hide = "Take away the scripts the lane is not known to use"
        self.assertIn("rust-ci hide-scripts ${{ matrix.lane }}\n", steps()[hide])
        self.assertLess(names.index("Decide whether the lane has to run"), names.index(hide))
        self.assertLess(names.index(hide), names.index("Build and lint"))

    def test_a_failed_step_fails_its_lane(self):
        for step, command in (("Build and lint", "build"), ("Test", "test")):
            self.assertEqual(steps()[step], "        if: steps.plan.outputs.needed == 'true'\n"
                             f"        run: python3 -I -B scripts/rust-ci {command} ${{{{ matrix.lane }}}}\n\n")
        # Only the upload of the logs may fail without failing the lane.
        self.assertEqual(WORKFLOW.count("continue-on-error"), 1)
        self.assertIn("continue-on-error: true", steps()["Keep the verdict and logs"])
        self.assertNotIn("|| true", WORKFLOW)
        # GitHub's own shell stops a step at its first failed command.
        self.assertNotIn("shell:", WORKFLOW)

    def test_only_the_plan_can_excuse_a_lane_from_running(self):
        needed = "steps.plan.outputs.needed == 'true'"
        conditions = {name: re.findall(r"^        if: (.+)$", text, re.MULTILINE) for name, text in steps().items()}
        self.assertEqual(conditions.pop("Check out the tested revision"), [])
        self.assertEqual(conditions.pop("Decide whether the lane has to run"), [])
        self.assertIn("        id: plan\n", steps()["Decide whether the lane has to run"])
        for name in ("Record the verdict", "Keep the verdict and logs"):
            self.assertEqual(conditions.pop(name), [f"always() && {needed}"])
        self.assertEqual(conditions.pop("Install the fonts the UI's tests lay text out in"),
                         [f"{needed} && matrix.lane == 'ui'"])
        for name in ("Install the pinned Zig", "Download Ghostty's release"):
            self.assertEqual(conditions.pop(name), [f"{needed} && matrix.lane == 'host'"])
        self.assertEqual({condition for found in conditions.values() for condition in found}, {needed})
        self.assertTrue(all(len(found) == 1 for found in conditions.values()), conditions)
        self.assertEqual(re.findall(r"^    if:", WORKFLOW, re.MULTILINE), [])

    def test_the_plan_step_passes_on_the_answer_or_fails(self):
        with tempfile.TemporaryDirectory(prefix="rust-ci-") as scratch:
            fake, output = Path(scratch, "python3"), Path(scratch, "output")
            environment = {"PATH": f"{scratch}:{os.environ['PATH']}", "GITHUB_OUTPUT": str(output), "LANES": "cli; x",
                           "GITHUB_EVENT_NAME": "workflow_dispatch", "SHA": SHA}
            for answer, status in (("true", 0), ("false", 0), ("", 2), ("true", 2), ("", 0), ("yes", 0), ("false x", 0)):
                with self.subTest(answer=answer, status=status):
                    fake.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > {scratch}/called\necho {answer}\nexit {status}\n')
                    fake.chmod(0o755)
                    output.write_text("")
                    result = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-c",
                                             step_script("Decide whether the lane has to run")],
                                            env=environment, cwd=ROOT, capture_output=True, text=True)
                    accepted = status == 0 and answer in ("true", "false")
                    self.assertEqual(result.returncode == 0, accepted, result.stderr)
                    self.assertEqual(output.read_text(), f"needed={answer}\n" if accepted else "")
                    self.assertEqual(Path(scratch, "called").read_text().splitlines(),
                                     ["-I", "-B", "scripts/rust-ci", "plan", "cli", "--event", "workflow_dispatch",
                                      "--lanes", "cli; x", "--sha", SHA])

    def test_a_dispatch_is_planned_with_the_commit_and_lanes_its_caller_named(self):
        self.assertIn("          LANES: ${{ inputs.lanes }}\n          SHA: ${{ inputs.sha }}\n",
                      steps()["Decide whether the lane has to run"])

    def test_a_push_supersedes_the_older_run(self):
        self.assertIn("  group: rust-${{ github.event_name == 'pull_request' && github.ref || github.run_id }}\n", WORKFLOW)
        self.assertIn("  cancel-in-progress: ${{ github.event_name == 'pull_request' }}\n", WORKFLOW)

    def test_a_job_waits_only_for_a_runner(self):
        # A group for the jobs would have them wait for one another first.
        self.assertEqual(re.findall(r"^( *)concurrency:", WORKFLOW, re.MULTILINE), [""])


if __name__ == "__main__":
    unittest.main()
