"""Contracts for scripts/script-contracts, the CI suite manifest and runner.

Synthetic suites and Git repositories live in private temporary roots; nothing
here executes another repository suite, Cargo or the network.
"""

import contextlib
import importlib.machinery
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
from pathlib import Path
import tempfile
import unittest
import unittest.mock

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/script-contracts"
loader = importlib.machinery.SourceFileLoader("script_contracts", str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
contracts = importlib.util.module_from_spec(spec)
loader.exec_module(contracts)
Job, Suite = contracts.Job, contracts.Suite

# A fixture that records how it was started, then exits with EXIT.
RECORDING_FIXTURE = """\
import json, os, sys
from pathlib import Path
with Path("calls.jsonl").open("a") as output:
    output.write(json.dumps({{"fixture": {name!r}, "arguments": sys.argv[1:], "isolated": sys.flags.isolated,
                             "bytecode": sys.flags.dont_write_bytecode, "marker": os.environ.get("MARKER")}}) + "\\n")
raise SystemExit({exit_code})
"""

# Seven tests over two classes, one inherited from a mixin, each recording its
# id and whether its class setup ran first.
SHARDED_FIXTURE = """\
import unittest
from pathlib import Path


def record(test):
    with Path("ran.txt").open("a") as output:
        output.write(f"{test.id()} {getattr(type(test), 'prepared', False)}\\n")


class Mixin:
    def test_inherited(self):
        record(self)


class First(Mixin, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.prepared = True

    def test_a(self): record(self)
    def test_b(self): record(self)
    def test_c(self): record(self)


class Second(unittest.TestCase):
    def test_d(self): record(self)
    def test_e(self): record(self)
    def test_f(self): record(self)


if __name__ == "__main__":
    unittest.main()
"""


# Bounds only a hang: a passing run returns long before it.
HANG_GUARD = 60


def kill_recorded(pid_file):
    """Kills the process whose pid PID_FILE records, if one has been recorded."""
    with contextlib.suppress(FileNotFoundError, ValueError, ProcessLookupError):
        os.kill(int(pid_file.read_text()), signal.SIGKILL)


@contextlib.contextmanager
def hang_guard(pid_file):
    """Kills the recorded process if the block outlasts HANG_GUARD.

    Yields an event set only if the guard had to end the process, so a block
    waiting on a process that never exits by itself proves, by finishing with
    the event clear, that something else ended or stopped waiting for it.
    """
    fired = threading.Event()

    def fire():
        fired.set()
        kill_recorded(pid_file)

    timer = threading.Timer(HANG_GUARD, fire)
    timer.start()
    try:
        yield fired
    finally:
        timer.cancel()


@contextlib.contextmanager
def quiet():
    """Send this process's and its children's output to a scratch file; yield a reader of it."""
    with tempfile.TemporaryFile() as scratch:
        saved = os.dup(1), os.dup(2)
        def read():
            sys.stdout.flush()
            sys.stderr.flush()
            scratch.seek(0)
            return scratch.read().decode()
        try:
            os.dup2(scratch.fileno(), 1)
            os.dup2(scratch.fileno(), 2)
            yield read
        finally:
            sys.stdout.flush()
            sys.stderr.flush()
            os.dup2(saved[0], 1)
            os.dup2(saved[1], 2)
            os.close(saved[0])
            os.close(saved[1])


class Tree(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="script-contracts-")
        self.addCleanup(temporary.cleanup)
        # Output and its defaults are those of a local run, here and on GitHub Actions.
        environment = unittest.mock.patch.dict(os.environ, {"GITHUB_ACTIONS": ""})
        environment.start()
        self.addCleanup(environment.stop)
        self.root = Path(temporary.name)

    def write(self, relative, text):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def recording(self, relative, name, exit_code=0):
        return self.write(relative, RECORDING_FIXTURE.format(name=name, exit_code=exit_code))

    def calls(self):
        path = self.root / "calls.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def run_job(self, jobs, name, verbose=False):
        with quiet():
            return contracts.run(self.root, name, jobs=jobs, verbose=verbose)

    def run_units(self, jobs, units, durations, verbose=False):
        with quiet():
            return contracts.run(self.root, jobs=jobs, verbose=verbose, units=units, durations=durations)

    def job_output(self, jobs, name, verbose=False):
        with quiet() as read:
            status = contracts.run(self.root, name, jobs=jobs, verbose=verbose)
            return status, read()

    def verify(self, jobs, **options):
        options.setdefault("unscheduled", ())
        options.setdefault("source_fixtures", ())
        options.setdefault("shell_syntax", ())
        options.setdefault("durations", {})
        return contracts.verify(self.root, jobs, **options)


def shards(count):
    """Recorded seconds that split a suite into COUNT shards."""
    return count * contracts.SHARD_SECONDS


class RepositoryManifest(unittest.TestCase):
    def test_the_repository_manifest_is_complete_and_consistent(self):
        self.assertEqual(contracts.verify(ROOT), [])

    def test_the_plan_covers_every_suite_shard_once_in_jobs_of_a_few_minutes(self):
        durations = contracts.recorded_durations()
        entries = contracts.plan()
        planned = sorted(tuple(unit) for entry in entries for unit in entry["units"])
        expected = sorted((suite.name, f"{index}/{count}") for job in contracts.JOBS for suite in job.suites
                          for count in [contracts.shard_count(suite, durations)] for index in range(1, count + 1))
        self.assertEqual(planned, expected)
        self.assertEqual(len({entry["label"] for entry in entries}), len(entries))
        self.assertLessEqual(len(entries), contracts.MAX_JOBS)
        # A job's unit never lasts longer than a shard, so the packing ends within one of the target.
        self.assertLessEqual(max(entry["seconds"] for entry in entries),
                             contracts.JOB_SECONDS + contracts.SHARD_SECONDS)

    def test_every_suite_has_a_recorded_duration(self):
        durations = contracts.recorded_durations()
        self.assertEqual([suite.name for job in contracts.JOBS for suite in job.suites
                          if suite.name not in durations], [])

    def test_the_workflow_tests_the_revision_it_was_defined_in(self):
        # A pull request's workflow comes from its merge result. Checking out
        # the head instead ran newer suite lists against older sources.
        workflow = (ROOT / ".github/workflows/script-contracts.yml").read_text()
        self.assertFalse(re.search(r"^\s*ref:", workflow, re.MULTILINE),
                         "every job must check out the event's own revision")
        for invocation in ("scripts/script-contracts verify", "scripts/script-contracts plan",
                           "scripts/script-contracts run"):
            self.assertTrue(invocation in workflow, f"the workflow must call {invocation}")

    def test_the_workflow_narrows_only_pull_requests_and_never_passes_vacuously(self):
        workflow = (ROOT / ".github/workflows/script-contracts.yml").read_text()
        self.assertIn('scripts/script-contracts plan --event "$GITHUB_EVENT_NAME"', workflow)
        self.assertIn('scripts/script-contracts run --units "$UNITS"', workflow)
        self.assertIn("UNITS: ${{ toJSON(matrix.units) }}", workflow)
        # GitHub refuses an empty matrix, so the suites job is skipped instead,
        # and the result accepts that skip only when the plan selected nothing.
        self.assertIn("if: needs.plan.outputs.matrix != '[]'", workflow)
        # The selection can skip this suite, so the planning job runs it first.
        plan_job = workflow[workflow.index("  plan:"):workflow.index("  source:")]
        self.assertLess(plan_job.index("run: python3 -I -B tests/script_contracts.py"),
                        plan_job.index("scripts/script-contracts plan"))

    def test_the_result_passes_only_when_every_job_passed_or_no_suite_was_selected(self):
        workflow = (ROOT / ".github/workflows/script-contracts.yml").read_text()
        step = workflow[workflow.index("- name: Require every contract job"):]
        lines = step[step.index("        run: |\n") + len("        run: |\n"):].splitlines()
        script = "\n".join(line[10:] for line in lines if line.startswith("          ") or not line.strip())
        selected, empty = '[{"label":"doctor","seconds":4,"units":[["doctor","1/1"]]}]', "[]"
        for plan, source, suites, matrix, passes in (
            ("success", "success", "success", selected, True),
            ("success", "success", "skipped", empty, True),
            ("success", "success", "skipped", selected, False),
            ("success", "success", "failure", selected, False),
            ("success", "success", "cancelled", selected, False),
            ("success", "failure", "success", selected, False),
            ("success", "cancelled", "skipped", empty, False),
            ("failure", "success", "skipped", empty, False),
            ("cancelled", "failure", "skipped", empty, False),
            ("cancelled", "success", "skipped", "", False),
        ):
            with self.subTest(plan=plan, source=source, suites=suites, matrix=matrix):
                # As GitHub runs a step: bash with errexit and pipefail.
                result = subprocess.run(["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", script],
                                        env={"PLAN": plan, "SOURCE": source, "SUITES": suites, "MATRIX": matrix,
                                             "PATH": os.environ["PATH"]}, capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)

    def test_a_rust_only_change_runs_the_suites_that_read_rust(self):
        def selected(*changed):
            jobs, _ = contracts.select(contracts.JOBS, list(changed))
            return {suite.name for job in jobs for suite in job.suites}

        fixture = selected("crates/cagents-fixture-workspace/src/lib.rs")
        self.assertTrue({"provider credential guard", "fixture workspace generator"} <= fixture)
        self.assertNotIn("cli-only library tests", fixture)
        self.assertIn("cli-only library tests", selected("src/modules.rs"))
        crates = selected("crates/cagents-ui/src/app.rs")
        self.assertIn("provider credential guard", crates)
        self.assertNotIn("cli-only library tests", crates)
        self.assertNotIn("native evidence", crates)
        self.assertEqual(selected("docs/installation.md"), {"macOS installer publication"})
        self.assertEqual(selected("docs/development.md", "README.md"), set())


class Verification(Tree):
    def suite(self, **options):
        return Suite("example", "tests/example.py", sources=("scripts/example",), **options)

    def complete(self):
        self.recording("tests/example.py", "example")
        self.write("scripts/example", "#!/bin/sh\nexit 79\n")

    def test_a_complete_suite_verifies_without_executing_anything(self):
        self.complete()
        jobs = (Job("job", (self.suite(syntax=(("sh", "scripts/example"),)),)),)
        self.assertEqual(self.verify(jobs), [])
        self.assertEqual(self.calls(), [])

    def test_every_missing_member_is_reported_together(self):
        jobs = (Job("job", (self.suite(),)),)
        problems = self.verify(jobs)
        self.assertEqual(problems, ["scripts/example: missing", "tests/example.py: missing"])

    def test_symlinked_dangling_and_nonregular_members_are_refused(self):
        for kind in ("symlink", "dangling", "directory", "parent symlink"):
            with self.subTest(kind=kind):
                for child in self.root.iterdir():
                    if child.is_symlink() or child.is_file():
                        child.unlink()
                    else:
                        shutil.rmtree(child)
                self.complete()
                source = self.root / "scripts/example"
                if kind == "symlink":
                    self.write("elsewhere", "#!/bin/sh\n")
                    source.unlink()
                    source.symlink_to(self.root / "elsewhere")
                elif kind == "dangling":
                    source.unlink()
                    source.symlink_to(self.root / "absent")
                elif kind == "directory":
                    source.unlink()
                    source.mkdir()
                else:
                    (self.root / "scripts").rename(self.root / "real-scripts")
                    (self.root / "scripts").symlink_to(self.root / "real-scripts", target_is_directory=True)
                problems = self.verify((Job("job", (self.suite(),)),))
                self.assertEqual(len(problems), 1, problems)
                self.assertIn("never a symlink", problems[0])
                self.assertEqual(self.calls(), [])

    def test_shell_syntax_errors_are_refused(self):
        self.complete()
        self.write("scripts/example", "#!/bin/sh\nif\n")
        problems = self.verify((Job("job", (self.suite(syntax=(("sh", "scripts/example"),)),)),))
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("scripts/example: sh syntax error", problems[0])

    def test_an_unlisted_unittest_suite_is_refused_until_scheduled_or_excluded(self):
        self.complete()
        self.write("tests/forgotten.py", "import unittest\nunittest.main(verbosity=2)\n")
        self.write("tests/qualification/also_forgotten.py", "from unittest import TestCase, main\nmain()\n")
        self.write("tests/fixtures/helper.py", "import unittest\nunittest.main()\n")
        self.write("tests/helper.py", "VALUE = 'mentions import unittest only in a string'\n")
        jobs = (Job("job", (self.suite(),)),)
        problems = self.verify(jobs)
        self.assertEqual(len(problems), 2, problems)
        self.assertIn("tests/forgotten.py: unlisted unittest suite", problems[0])
        self.assertIn("tests/qualification/also_forgotten.py: unlisted unittest suite", problems[1])
        unscheduled = ("tests/forgotten.py", "tests/qualification/also_forgotten.py")
        self.assertEqual(self.verify(jobs, unscheduled=unscheduled), [])

    def test_a_rust_read_that_matches_no_file_is_refused(self):
        self.complete()
        self.write("src/lib.rs", "")
        self.write("src/module/inner.rs", "")
        reading = self.suite(reads=("src/**.rs", "src/module/*.rs"))
        self.assertEqual(self.verify((Job("job", (reading,)),)), [])
        stale = self.suite(reads=("src/**.rs", "crates/**.rs", "src/*/missing.rs"))
        self.assertEqual(self.verify((Job("job", (stale,)),)),
                         ["example: reads crates/**.rs, which matches no file",
                          "example: reads src/*/missing.rs, which matches no file"])

    def test_inconsistent_manifests_are_refused(self):
        one = Suite("one", "tests/one.py")
        two = Suite("two", "tests/two.py")
        for jobs, expected in (
            ((Job("job", (one,)), Job("job", (two,))), "Duplicate job name: job"),
            ((Job("a", (one,)), Job("b", (Suite("one", "tests/two.py"),))), "Duplicate suite name: one"),
            ((Job("job", ()),), "Job job has no suites"),
        ):
            with self.subTest(expected=expected):
                self.assertIn(expected, contracts.manifest_problems(jobs))

    def test_a_duration_recorded_for_no_suite_is_refused(self):
        self.complete()
        jobs = (Job("job", (self.suite(),)),)
        self.assertEqual(self.verify(jobs, durations={"example": 3}), [])
        self.assertEqual(self.verify(jobs, durations={"example": 3, "renamed": 4}),
                         ["script-contracts-durations.json: records 'renamed', which is no suite"])

    def test_unreadable_or_malformed_durations_are_refused(self):
        path = self.root / "durations.json"
        for text in (None, "{", "[]", '{"a": 0}', '{"a": -1}', '{"a": "3"}', '{"a": true}', '{"a": null}',
                     '{"a": []}', '{"a": [3, 0]}', '{"a": [[3]]}'):
            with self.subTest(text=text):
                if text is not None:
                    path.write_text(text)
                with self.assertRaisesRegex(contracts.ContractError, "durations"):
                    contracts.recorded_durations(path)
        path.write_text('{"a": 3, "b": 0.5, "c": [80, 70.5]}')
        self.assertEqual(contracts.recorded_durations(path), {"a": 3, "b": 0.5, "c": [80, 70.5]})


class Running(Tree):
    def test_a_suite_runs_isolated_verbose_from_the_root_with_its_environment(self):
        self.recording("tests/strict.py", "strict")
        self.recording("tests/loose.py", "loose")
        jobs = (Job("job", (Suite("strict", "tests/strict.py", env=(("MARKER", "set"),)),
                            Suite("loose", "tests/loose.py", isolated=False))),)
        self.assertEqual(self.run_job(jobs, "job", verbose=True), 0)
        self.assertEqual(self.calls(), [
            {"fixture": "strict", "arguments": ["-v"], "isolated": 1, "bytecode": 1, "marker": "set"},
            {"fixture": "loose", "arguments": ["-v"], "isolated": 0, "bytecode": 1, "marker": None},
        ])
        self.assertEqual(self.run_job(jobs, "job"), 0)
        self.assertEqual([call["arguments"] for call in self.calls()[2:]], [[], []])

    def test_a_passing_suite_gets_one_line_and_a_failing_one_its_whole_output(self):
        self.write("tests/good.py", "import unittest\n\nclass Good(unittest.TestCase):\n"
                                    "    def test_one(self): print('chatter')\n"
                                    "    @unittest.skip('later')\n    def test_two(self): pass\n\nunittest.main()\n")
        self.write("tests/bad.py", "import unittest\n\nclass Bad(unittest.TestCase):\n"
                                   "    def test_broken(self): self.fail('the reason')\n\nunittest.main()\n")
        jobs = (Job("job", (Suite("good", "tests/good.py", sources=("tests/bad.py",)),
                            Suite("bad", "tests/bad.py"))),)
        status, output = self.job_output(jobs, "job")
        self.assertEqual(status, 1)
        lines = output.splitlines()
        self.assertRegex(lines[0], r"^good \.\.\. ok \(2 tests, 1 skipped, \d+\.\ds\)$")
        self.assertEqual(lines[1], "bad ... FAIL (exit 1)")
        self.assertIn("AssertionError: the reason", output)
        self.assertIn("FAILED (failures=1)", output)
        self.assertEqual(lines[-1], "Failed: bad (exit 1)")
        for absent in ("chatter", "test_one", "== good", "tests/bad.py\n"):
            self.assertNotIn(absent, output)
        status, output = self.job_output(jobs, "job", verbose=True)
        self.assertEqual(status, 1)
        self.assertIn("== good", output)
        self.assertIn("test_one (__main__.Good.test_one) ... ok", output)
        self.assertIn("chatter", output)
        self.assertRegex(output, r"[0-9a-f]{64}  tests/bad.py")

    def test_github_actions_runs_verbose_by_default(self):
        self.recording("tests/one.py", "one")
        jobs = (Job("job", (Suite("one", "tests/one.py"),)),)
        for value, arguments in (("true", ["-v"]), ("", [])):
            with self.subTest(GITHUB_ACTIONS=value), unittest.mock.patch.dict(os.environ, {"GITHUB_ACTIONS": value}):
                (self.root / "calls.jsonl").unlink(missing_ok=True)
                with quiet():
                    self.assertEqual(contracts.run(self.root, "job", jobs=jobs), 0)
                self.assertEqual(self.calls()[0]["arguments"], arguments)

    def test_a_process_left_behind_does_not_hold_a_compact_run_open(self):
        self.write("tests/leaky.py", "import subprocess, sys\nfrom pathlib import Path\n"
                                     "child = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'])\n"
                                     "Path('child.pid').write_text(str(child.pid))\n")
        jobs = (Job("job", (Suite("leaky", "tests/leaky.py"),)),)
        # The child never exits by itself, so returning before the guard ends it proves the run did not wait for it.
        pid = self.root / "child.pid"
        self.addCleanup(kill_recorded, pid)
        with hang_guard(pid) as fired:
            status, output = self.job_output(jobs, "job")
        self.assertFalse(fired.is_set(), "the run waited for the process left behind")
        self.assertEqual(status, 0)
        self.assertRegex(output, r"^leaky \.\.\. ok \(passed, \d+\.\ds\)\n$")

    def test_an_interrupted_suite_is_named_with_what_it_printed(self):
        self.write("tests/hung.py", "import os, signal\nfrom pathlib import Path\nprint('progress before hang')\n"
                                    "Path('hung.pid').write_text(str(os.getpid()))\nsignal.pause()\n")
        jobs = (Job("job", (Suite("hung", "tests/hung.py"),)),)
        pid = self.root / "hung.pid"
        done = threading.Event()

        def interrupt_once_hung():
            # Only once the suite has printed and hangs, however long it takes to start.
            while not done.wait(0.01):
                if pid.exists():
                    os.kill(os.getpid(), signal.SIGINT)
                    return

        interrupter = threading.Thread(target=interrupt_once_hung)
        # The suite never exits by itself, so returning before the guard ends it proves the interrupt ended it.
        with hang_guard(pid) as fired, quiet() as read:
            interrupter.start()
            try:
                with self.assertRaises(KeyboardInterrupt):
                    contracts.run(self.root, "job", jobs=jobs, verbose=False)
            finally:
                done.set()
                interrupter.join()
            output = read()
        self.assertFalse(fired.is_set(), "the interrupt did not end the suite")
        self.assertEqual(output, "hung ... INTERRUPTED\nprogress before hang\n")

    def test_a_failing_log_keeps_prints_and_tracebacks_in_order(self):
        self.write("tests/order.py", "import unittest\n\nclass Order(unittest.TestCase):\n"
                                     "    def test_a(self):\n        print('printed first')\n"
                                     "        self.fail('then failed')\n\nunittest.main()\n")
        status, output = self.job_output((Job("job", (Suite("order", "tests/order.py"),)),), "job")
        self.assertEqual(status, 1)
        self.assertLess(output.index("printed first"), output.index("AssertionError: then failed"))

    def test_every_suite_runs_and_the_first_failure_status_is_preserved(self):
        self.recording("tests/one.py", "one", exit_code=19)
        self.recording("tests/two.py", "two", exit_code=0)
        self.recording("tests/three.py", "three", exit_code=7)
        jobs = (Job("job", tuple(Suite(name, f"tests/{name}.py") for name in ("one", "two", "three"))),)
        self.assertEqual(self.run_job(jobs, "job"), 19)
        self.assertEqual([call["fixture"] for call in self.calls()], ["one", "two", "three"])

    def test_a_job_with_a_broken_suite_executes_nothing(self):
        self.recording("tests/one.py", "one")
        self.write("scripts/two", "#!/bin/sh\nif\n")
        self.recording("tests/two.py", "two")
        jobs = (Job("job", (Suite("one", "tests/one.py"),
                            Suite("two", "tests/two.py", syntax=(("sh", "scripts/two"),)))),)
        with self.assertRaisesRegex(contracts.ContractError, "scripts/two: sh syntax error"):
            self.run_job(jobs, "job")
        self.assertEqual(self.calls(), [])

    def test_every_job_runs_whole_past_failures_keeping_the_first_status(self):
        self.recording("tests/one.py", "one", exit_code=5)
        self.recording("tests/two.py", "two")
        self.recording("tests/three.py", "three", exit_code=9)
        jobs = (Job("first", (Suite("one", "tests/one.py"),)),
                Job("middle", (Suite("two", "tests/two.py"),)),
                Job("last", (Suite("three", "tests/three.py"),)))
        self.recording("tests/source.py", "source", exit_code=4)
        with quiet():
            self.assertEqual(contracts.run_all(self.root, jobs=jobs, source_fixtures=("tests/source.py",),
                                               verbose=True), 5)
        calls = self.calls()
        # The source job's suites, which CI runs beside the jobs, run last.
        self.assertEqual([call["fixture"] for call in calls], ["one", "two", "three", "source"])
        # Every suite ran whole, however CI shards it.
        self.assertEqual([call["arguments"] for call in calls], [["-v"]] * 4)

    def test_a_planned_job_runs_just_its_units_in_order_across_groups(self):
        for name in ("one", "two", "three"):
            self.recording(f"tests/{name}.py", name)
        jobs = (Job("a", (Suite("one", "tests/one.py"), Suite("two", "tests/two.py"))),
                Job("b", (Suite("three", "tests/three.py"),)))
        self.assertEqual(self.run_units(jobs, [["three", "1/1"], ["one", "1/1"]], {}), 0)
        # In the plan's order, longest first, whole.
        self.assertEqual([(call["fixture"], call["arguments"]) for call in self.calls()], [("three", []), ("one", [])])

    def test_units_the_plan_could_not_have_produced_are_refused(self):
        self.recording("tests/one.py", "one")
        self.recording("tests/two.py", "two")
        jobs = (Job("job", (Suite("one", "tests/one.py"), Suite("two", "tests/two.py"))),)
        durations = {"one": shards(3)}
        for units, message in (([["four", "1/1"]], "No suite is named 'four'"), ([], "at least one unit"),
                               ([["one", "2/2"]], "does not match its 3 recorded"),
                               ([["one", "4/3"]], "does not match"), ([["one", "0/3"]], "does not match"),
                               ([["one", "1/1"]], "does not match"), ([["two", "1/2"]], "does not match its 1"),
                               ([["one", "x"]], "must be I/N"),
                               ([["one", "1/3"], ["two", "1/1"], ["one", "1/3"]], "more than once: one 1/3")):
            with self.subTest(units=units):
                with self.assertRaisesRegex(contracts.ContractError, message):
                    self.run_units(jobs, units, durations)
        with self.assertRaisesRegex(contracts.ContractError, "Unknown group 'other'"):
            self.run_job(jobs, "other")
        self.assertEqual(self.calls(), [])


class Sharding(Tree):
    def ran(self):
        return (self.root / "ran.txt").read_text().splitlines()

    def test_shards_partition_the_suite_including_inherited_tests_and_class_setup(self):
        self.write("tests/many.py", SHARDED_FIXTURE)
        jobs = (Job("job", (Suite("many", "tests/many.py"),)),)
        for index in range(1, 4):
            before = len(self.ran()) if (self.root / "ran.txt").exists() else 0
            self.assertEqual(self.run_units(jobs, [["many", f"{index}/3"]], {"many": shards(3)}), 0)
            self.assertIn(len(self.ran()) - before, (2, 3))
        ran = self.ran()
        self.assertEqual(sorted(line.split()[0] for line in ran), [
            "__main__.First.test_a", "__main__.First.test_b", "__main__.First.test_c",
            "__main__.First.test_inherited",
            "__main__.Second.test_d", "__main__.Second.test_e", "__main__.Second.test_f",
        ])
        self.assertTrue(all(line.endswith(" True") for line in ran if ".First." in line), ran)

    def test_a_failing_test_fails_only_its_shard(self):
        self.write("tests/many.py", SHARDED_FIXTURE.replace("def test_d(self): record(self)",
                                                            "def test_d(self): self.fail('broken')"))
        jobs = (Job("job", (Suite("many", "tests/many.py"),)),)
        statuses = [self.run_units(jobs, [["many", f"{index}/2"]], {"many": shards(2)}) for index in (1, 2)]
        self.assertEqual(sorted(statuses), [0, 1])

    def test_an_empty_shard_fails_rather_than_passing_vacuously(self):
        self.write("tests/one.py", "import unittest\n\nclass One(unittest.TestCase):\n"
                                   "    def test_only(self): pass\n\nunittest.main()\n")
        jobs = (Job("job", (Suite("one", "tests/one.py"),)),)
        self.assertEqual(self.run_units(jobs, [["one", "1/2"]], {"one": shards(2)}), 0)
        self.assertEqual(self.run_units(jobs, [["one", "2/2"]], {"one": shards(2)}), 2)

    def test_a_fixture_without_unittest_main_cannot_be_sharded(self):
        jobs = (Job("job", (Suite("plain", "tests/plain.py"),)),)
        for source, status in (("print('no tests')\n", 2), ("raise SystemExit(0)\n", 2),
                               ("raise SystemExit(5)\n", 5)):
            with self.subTest(source=source):
                self.write("tests/plain.py", source)
                self.assertEqual(self.run_units(jobs, [["plain", "1/2"]], {"plain": shards(2)}), status)

    def test_sharded_and_whole_runs_see_the_same_file_and_import_path(self):
        self.write("tests/where.py", "import json, sys, unittest\nfrom pathlib import Path\n\n"
                                     "class Where(unittest.TestCase):\n"
                                     "    def test_where(self):\n"
                                     "        with Path('where.jsonl').open('a') as output:\n"
                                     "            output.write(json.dumps([__file__, sys.path[0]]) + '\\n')\n"
                                     "    def test_other(self): pass\n\nunittest.main()\n")
        for isolated in (True, False):
            with self.subTest(isolated=isolated):
                (self.root / "where.jsonl").unlink(missing_ok=True)
                suite = Suite("where", "tests/where.py", isolated=isolated)
                self.assertEqual(self.run_job((Job("whole", (suite,)),), "whole"), 0)
                for index in (1, 2):
                    self.assertEqual(self.run_units((Job("split", (suite,)),), [["where", f"{index}/2"]],
                                                    {"where": shards(2)}), 0)
                whole, sharded = [json.loads(line) for line in (self.root / "where.jsonl").read_text().splitlines()]
                self.assertEqual(sharded, whole)
                self.assertEqual(whole[0], str((self.root / "tests/where.py").resolve()))
                self.assertEqual(whole[1] == str((self.root / "tests").resolve()), not isolated)


class Selection(unittest.TestCase):
    def test_only_rust_sources_and_markdown_narrow_the_run(self):
        for path in ("src/lib.rs", "src/terminal/ipc.rs", "crates/cagents-ui/src/app.rs", "crates/x/build.rs",
                     "tests/cli.rs", "tests/support/mod.rs", "examples/demo.rs", "vendor/iced-widget/build.rs", "vendor/a/src/b.rs",
                     "README.md", "docs/development.md", "vendor/iced-wgpu/README.cagents.md"):
            with self.subTest(path=path):
                self.assertTrue(contracts.narrows(path))
        for path in ("tests/fixtures/protocol.rs", "tests/fixtures/a/b.rs", "build.rs", "build/stated_version.rs",
                     "src/lib.rs.orig", "src/data.json", "crates/x/Cargo.toml", "vendor/a/Cargo.toml",
                     "Cargo.lock", "scripts/check-format", "tests/script_contracts.py", "tests/fixtures/notes.md",
                     "docs/website.png", "srcx/lib.rs", "a/src/lib.rs", "README.md.orig"):
            with self.subTest(path=path):
                self.assertFalse(contracts.narrows(path))

    def test_globs_span_directories_only_with_a_double_star(self):
        pattern = contracts.glob_pattern
        self.assertTrue(pattern("src/*.rs").fullmatch("src/lib.rs"))
        self.assertFalse(pattern("src/*.rs").fullmatch("src/a/lib.rs"))
        self.assertTrue(pattern("src/**.rs").fullmatch("src/a/b/lib.rs"))
        self.assertTrue(pattern("src/**/mod.rs").fullmatch("src/mod.rs"))
        self.assertTrue(pattern("src/**/mod.rs").fullmatch("src/a/b/mod.rs"))
        self.assertFalse(pattern("src/**/mod.rs").fullmatch("src/a/xmod.rs"))
        self.assertTrue(pattern("src/?.rs").fullmatch("src/a.rs"))
        self.assertFalse(pattern("src/?.rs").fullmatch("src/ab.rs"))
        self.assertFalse(pattern("src/a.rs").fullmatch("src/axrs"))

    def jobs(self):
        return (
            Job("evidence", (Suite("evidence", "tests/evidence.py", sources=("scripts/evidence",)),)),
            Job("tooling", (
                Suite("scan", "tests/scan.py", sources=("scripts/scan",), reads=("src/**.rs", "crates/**.rs")),
                Suite("record", "tests/record.py", sources=("src/persistence.rs",)),
                Suite("vendor", "tests/vendor.py", sources=("vendor/hooks/build.rs",)),
                Suite("other", "tests/other.py", sources=("scripts/other",)),
                Suite("guide", "tests/guide.py", sources=("docs/guide.md",)),
            )),
        )

    def selected(self, changed):
        jobs, reason = contracts.select(self.jobs(), changed)
        return {job.name: [suite.name for suite in job.suites] for job in jobs}, reason

    def test_every_suite_runs_unless_only_rust_sources_or_markdown_changed(self):
        everything = {"evidence": ["evidence"], "tooling": ["scan", "record", "vendor", "other", "guide"]}
        for changed, why in ((None, "no pull request change"), ([], "no path changed"),
                             (["src/lib.rs", "scripts/other"], "scripts/other is neither"),
                             (["src/lib.rs", "tests/fixtures/x.rs"], "tests/fixtures/x.rs is neither"),
                             (["Cargo.lock"], "Cargo.lock is neither")):
            with self.subTest(changed=changed):
                selected, reason = self.selected(changed)
                self.assertEqual(selected, everything)
                self.assertIn(why, reason)

    def test_a_rust_only_change_runs_the_suites_that_test_or_read_a_changed_path(self):
        for changed, expected in (
            (["src/lib.rs"], {"tooling": ["scan"]}),
            (["src/persistence.rs"], {"tooling": ["scan", "record"]}),
            (["crates/ui/src/app.rs", "tests/cli.rs"], {"tooling": ["scan"]}),
            (["vendor/hooks/build.rs"], {"tooling": ["vendor"]}),
            (["docs/guide.md"], {"tooling": ["guide"]}),
            (["tests/cli.rs", "vendor/other/src/lib.rs", "README.md"], {}),
        ):
            with self.subTest(changed=changed):
                selected, reason = self.selected(changed)
                self.assertEqual(selected, expected)
                self.assertIn("only Rust sources or Markdown changed", reason)

    def test_a_selected_long_suite_keeps_every_shard_and_an_empty_selection_plans_nothing(self):
        jobs = (Job("evidence", (Suite("evidence", "tests/evidence.py", reads=("src/**.rs",)),)),)
        durations = {"evidence": shards(3)}
        selected, _ = contracts.select(jobs, ["src/lib.rs"])
        self.assertEqual(sorted(unit[1] for entry in contracts.plan(selected, durations) for unit in entry["units"]),
                         ["1/3", "2/3", "3/3"])
        self.assertEqual(contracts.plan(contracts.select(jobs, ["tests/cli.rs"])[0], durations), [])


class Packing(unittest.TestCase):
    def setUp(self):
        for name, value in (("JOB_SECONDS", 150), ("SHARD_SECONDS", 75)):
            patch = unittest.mock.patch.object(contracts, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def plan(self, durations, unrecorded=()):
        names = [*durations, *unrecorded]
        jobs = (Job("group", tuple(Suite(name, f"tests/{name}.py") for name in names)),)
        return contracts.plan(jobs, durations)

    def test_suites_pack_longest_first_into_the_least_loaded_job(self):
        entries = self.plan({"long": 70, "middle": 60, "short": 50, "shorter": 40, "tiny": 30, "tinier": 25,
                             "least": 25})
        # 300 seconds make two jobs of JOB_SECONDS, the most loaded listed first.
        self.assertEqual(entries, [
            {"label": "middle and 3 more", "seconds": 160,
             "units": [["middle", "1/1"], ["short", "1/1"], ["tinier", "1/1"], ["least", "1/1"]]},
            {"label": "long and 2 more", "seconds": 140,
             "units": [["long", "1/1"], ["shorter", "1/1"], ["tiny", "1/1"]]},
        ])

    def test_a_long_suite_splits_into_shards_that_pack_beside_others(self):
        entries = self.plan({"evidence": 4 * contracts.SHARD_SECONDS - 2, "doctor": 2})
        self.assertEqual(entries, [
            {"label": "evidence 1/4 and 2 more", "seconds": 151,
             "units": [["evidence", "1/4"], ["evidence", "3/4"], ["doctor", "1/1"]]},
            {"label": "evidence 2/4 and 1 more", "seconds": 149, "units": [["evidence", "2/4"], ["evidence", "4/4"]]},
        ])

    def test_recorded_shards_pack_by_their_own_durations_while_they_are_the_same_shards(self):
        # One slow test makes the first shard the longest; it gets a job to itself.
        entries = self.plan({"evidence": [140, 40, 40, 40], "doctor": 40})
        self.assertEqual([(entry["seconds"], entry["units"]) for entry in entries], [
            (160, [["evidence", "2/4"], ["evidence", "3/4"], ["evidence", "4/4"], ["doctor", "1/1"]]),
            (140, [["evidence", "1/4"]]),
        ])

    def test_recorded_shards_stay_while_they_still_fit(self):
        def shards(recorded):
            return [unit[1] for entry in self.plan({"evidence": recorded}) for unit in entry["units"]]

        # About SHARD_SECONDS each would be three, but the two recorded still fit a job.
        self.assertEqual(sorted(shards([100, 100])), ["1/2", "2/2"])
        # One no longer fits, or the total now calls for two more: they split it evenly.
        self.assertEqual(sorted(shards([160, 40])), ["1/3", "2/3", "3/3"])
        entries = self.plan({"evidence": [100] * 4})
        self.assertEqual(sorted(unit[1] for entry in entries for unit in entry["units"]),
                         [f"{index}/6" for index in range(1, 7)])
        self.assertEqual([entry["seconds"] for entry in entries], [133, 133, 133])

    def test_an_unrecorded_suite_counts_as_a_short_one(self):
        entries = self.plan({"known": 20}, unrecorded=("new",))
        self.assertEqual(entries, [{"label": "known and 1 more", "seconds": 20 + contracts.UNRECORDED_SECONDS,
                                    "units": [["known", "1/1"], ["new", "1/1"]]}])

    def test_a_full_run_takes_at_most_max_jobs(self):
        entries = self.plan({f"suite {index}": contracts.SHARD_SECONDS for index in range(100)})
        self.assertEqual(len(entries), contracts.MAX_JOBS)
        self.assertEqual(sum(len(entry["units"]) for entry in entries), 100)


class Durations(Tree):
    def test_a_verbose_run_logs_the_durations_a_recording_reads_back(self):
        self.recording("tests/one.py", "one")
        self.write("tests/many.py", SHARDED_FIXTURE)
        jobs = (Job("job", (Suite("one", "tests/one.py"), Suite("many", "tests/many.py"))),)
        durations = {"many": shards(2)}
        with quiet() as read:
            self.assertEqual(contracts.run(self.root, jobs=jobs, verbose=True, durations=durations,
                                           units=[["many", "2/2"], ["one", "1/1"], ["many", "1/2"]]), 0)
            output = read()
        self.assertIn("== many 2/2", output)
        # As `gh run view --log` prints it, each line behind its job, step and time.
        logged = contracts.logged_durations(f"Suites\tRun\t2026-11-29T01:04:24Z {line}" for line in output.splitlines())
        self.assertEqual(sorted(logged), ["many", "one"])
        self.assertIsInstance(logged["one"], int)
        self.assertEqual(len(logged["many"]), 2)
        self.assertTrue(all(isinstance(seconds, int) and seconds >= 1 for seconds in [logged["one"], *logged["many"]]))
        # A compact run logs no durations.
        with quiet() as read:
            contracts.run(self.root, "job", jobs=jobs, verbose=False)
            self.assertNotIn(contracts.DURATION_MARK, read())

    def test_a_suite_counts_each_shard_only_when_every_shard_logged(self):
        mark = contracts.DURATION_MARK

        def line(suite, shard, seconds):
            return mark + json.dumps({"suite": suite, "shard": shard, "seconds": seconds})

        self.assertEqual(contracts.logged_durations([
            line("whole", "1/1", 4.2), line("split", "1/2", 30.0), line("split", "2/2", 40.5),
            line("partial", "1/3", 9.0), line("partial", "3/3", 9.0),
            # Runs of the same shard average.
            line("rerun", "1/1", 50.0), line("rerun", "1/1", 10.0), line("quick", "1/1", 0.1),
            mark + "{broken", mark + '{"suite": "x"}', "unrelated line",
        ]), {"whole": 5, "split": [30, 41], "rerun": 30, "quick": 1})

    def test_recording_updates_the_logged_suites_and_keeps_the_rest_in_manifest_order(self):
        path = self.root / "durations.json"
        path.write_text(json.dumps({"two": 7, "one": 3, "gone": 9}))
        jobs = (Job("job", (Suite("one", "tests/one.py"), Suite("two", "tests/two.py"), Suite("three", "tests/three.py"))),)
        lines = [contracts.DURATION_MARK + json.dumps({"suite": name, "shard": "1/1", "seconds": seconds})
                 for name, seconds in (("three", 11.2), ("one", 4.0), ("stranger", 3.0))]
        self.assertEqual(contracts.record_durations(lines, jobs, path), {"three": 12, "one": 4})
        self.assertEqual(path.read_text(), json.dumps({"one": 4, "two": 7, "three": 12}, indent=2) + "\n")


class GitTree(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="script-contracts-git-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        environment = {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1",
                       "GIT_AUTHOR_NAME": "fixture", "GIT_AUTHOR_EMAIL": "fixture@invalid",
                       "GIT_COMMITTER_NAME": "fixture", "GIT_COMMITTER_EMAIL": "fixture@invalid"}
        patch = unittest.mock.patch.dict(os.environ, environment)
        patch.start()
        self.addCleanup(patch.stop)

    def git(self, repository, *arguments):
        return subprocess.run(["git", "-C", str(repository), *arguments], check=True,
                              capture_output=True, text=True).stdout.strip()

    def repository(self, name):
        repository = self.root / name
        repository.mkdir()
        self.git(repository, "init", "-q", "-b", "main")
        return repository

    def commit(self, repository, message):
        self.git(repository, "commit", "-q", "--allow-empty", "-m", message)
        return self.git(repository, "rev-parse", "HEAD")


class Changes(GitTree):
    def change(self, repository, message, files):
        """Commit FILES, a mapping of path to text; None deletes the file."""
        for relative, text in files.items():
            path = repository / relative
            if text is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text)
        self.git(repository, "add", "-A")
        return self.commit(repository, message)

    def diverged(self):
        """A topic that edits and renames Rust sources while main moves a script."""
        repository = self.repository("merge")
        self.change(repository, "root", {"src/lib.rs": "", "src/old.rs": "", "scripts/tool": ""})
        self.git(repository, "checkout", "-q", "-b", "topic")
        self.change(repository, "topic", {"src/lib.rs": "changed", "src/old.rs": None, "src/new.rs": ""})
        self.git(repository, "checkout", "-q", "main")
        self.change(repository, "main", {"scripts/tool": "changed on main"})
        return repository

    def pull_request(self):
        """The topic's merge result, as GitHub tests a pull request."""
        repository = self.diverged()
        self.git(repository, "merge", "-q", "--no-ff", "-m", "merge", "topic")
        return repository

    def test_a_pull_request_is_its_merge_result_against_the_base_parent(self):
        repository = self.pull_request()
        # The script main changed is not the pull request's; a rename is both paths.
        self.assertEqual(contracts.changes(repository, "pull_request"), ["src/lib.rs", "src/new.rs", "src/old.rs"])
        for event in ("push", "workflow_dispatch", None):
            with self.subTest(event=event):
                self.assertIsNone(contracts.changes(repository, event))

    def test_a_pull_request_that_is_not_a_merge_result_runs_everything(self):
        repository = self.repository("linear")
        self.change(repository, "root", {"src/lib.rs": ""})
        self.change(repository, "only", {"src/lib.rs": "changed"})
        self.assertIsNone(contracts.changes(repository, "pull_request"))

    def test_a_preview_compares_head_with_its_merge_base(self):
        repository = self.diverged()
        self.git(repository, "checkout", "-q", "topic")
        self.assertEqual(contracts.changes(repository, base="main"), ["src/lib.rs", "src/new.rs", "src/old.rs"])
        self.assertIsNone(contracts.changes(repository, base="no-such-revision"))

    def test_the_plan_command_reports_its_selection(self):
        repository = self.diverged()
        self.git(repository, "checkout", "-q", "topic")
        # The real manifest over a repository it does not describe: a Rust-only change selects
        # the suites that read src/**.rs; every one plans for a change it cannot narrow.
        result = subprocess.run([sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan",
                                 "--base", "main"], capture_output=True, text=True, check=True)
        names = {unit[0] for entry in json.loads(result.stdout) for unit in entry["units"]}
        self.assertIn("provider credential guard", names)
        self.assertNotIn("doctor", names)
        self.assertRegex(result.stderr, r"^Selected \d+ suites: only Rust sources or Markdown changed \(3 paths\)")
        result = subprocess.run([sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan"],
                                capture_output=True, text=True, check=True)
        self.assertEqual(json.loads(result.stdout), contracts.plan())


class ProtocolBase(GitTree):

    def test_a_pull_request_compares_its_merge_result_with_the_base_parent(self):
        repository = self.repository("merge")
        self.commit(repository, "root")
        self.git(repository, "checkout", "-q", "-b", "topic")
        self.commit(repository, "topic")
        self.git(repository, "checkout", "-q", "main")
        base = self.commit(repository, "main")
        self.git(repository, "merge", "-q", "--no-ff", "-m", "merge", "topic")
        self.assertEqual(contracts.protocol_base(repository, "pull_request"), base)
        self.git(repository, "checkout", "-q", "topic")
        with self.assertRaisesRegex(contracts.ContractError, "two-parent merge result"):
            contracts.protocol_base(repository, "pull_request")

    def test_a_push_requires_a_full_nonzero_object_name(self):
        repository = self.repository("push")
        before = self.commit(repository, "before")
        self.commit(repository, "after")
        self.assertEqual(contracts.protocol_base(repository, "push", before), before)
        for invalid in (None, "", "0" * 40, before[:12], before.upper(), before + "0"):
            with self.subTest(before=invalid):
                with self.assertRaisesRegex(contracts.ContractError, "trusted comparison base"):
                    contracts.protocol_base(repository, "push", invalid, fetch=False)
        with self.assertRaisesRegex(contracts.ContractError, "No protocol comparison base"):
            contracts.protocol_base(repository, "workflow_dispatch", before)

    def test_a_shallow_push_checkout_fetches_exactly_the_replaced_commit(self):
        origin = self.repository("origin")
        before = self.commit(origin, "before")
        self.commit(origin, "after")
        self.git(origin, "config", "uploadpack.allowAnySHA1InWant", "true")
        self.git(self.root, "clone", "-q", "--depth=1", f"file://{origin}", "clone")
        clone = self.root / "clone"
        self.assertEqual(contracts.protocol_base(clone, "push", before), before)
        self.git(clone, "cat-file", "-e", f"{before}^{{commit}}")
        with self.assertRaisesRegex(contracts.ContractError, "Cannot fetch"):
            contracts.protocol_base(clone, "push", "1" * 40)

if __name__ == "__main__":
    unittest.main()
