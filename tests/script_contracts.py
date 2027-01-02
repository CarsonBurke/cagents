"""Contracts for scripts/script-contracts, the CI suite manifest and runner.

Synthetic suites and Git repositories live in private temporary roots; nothing
here executes another repository suite, Cargo or the network.
"""

import contextlib
import io
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
import tempfile
import unittest
import unittest.mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SCRIPT = ROOT / "scripts/script-contracts"
contracts = script_loader.load_script("script_contracts", SCRIPT)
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

    def run_job(self, jobs, name, verbose=False, workers=1):
        with quiet():
            return contracts.run(self.root, name, jobs=jobs, verbose=verbose, workers=workers)

    def run_units(self, jobs, units, durations, verbose=False):
        with quiet():
            return contracts.run(self.root, jobs=jobs, verbose=verbose, units=units, durations=durations)

    def job_output(self, jobs, name, verbose=False, workers=1):
        with quiet() as read:
            status = contracts.run(self.root, name, jobs=jobs, verbose=verbose, workers=workers)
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

    def test_the_plan_covers_every_suite_shard_once_in_a_few_even_jobs(self):
        durations = contracts.recorded_durations()
        entries = contracts.plan()
        planned = sorted(tuple(unit) for entry in entries for unit in entry["units"])
        expected = sorted((suite.name, f"{index}/{count}") for job in contracts.JOBS for suite in job.suites
                          for count in [contracts.shard_count(suite, durations)] for index in range(1, count + 1))
        self.assertEqual(planned, expected)
        self.assertLessEqual(len(entries), contracts.MAX_JOBS)
        # The jobs end within one shard of each other, so none waits long for the slowest.
        seconds = [entry["seconds"] for entry in entries]
        self.assertLessEqual(max(seconds) - min(seconds), contracts.SHARD_SECONDS)

    def workflow(self):
        """The text of each of the workflow's two jobs, and its steps by name or by what each uses."""
        jobs = re.split(r"(?m)^  (?=[\w-]+:$)", (ROOT / contracts.WORKFLOW).read_text().partition("\njobs:\n")[2])[1:]
        self.assertEqual([job.partition(":")[0] for job in jobs], ["contracts", "more"])
        return [(job, {re.match(r"(?:name|uses): (.*?)(?: # .*)?$", step, re.MULTILINE)[1]: step
                       for step in re.split(r"(?m)^      - ", job)[1:]}) for job in jobs]

    def test_the_workflow_tests_the_revision_it_was_defined_in(self):
        text = (ROOT / contracts.WORKFLOW).read_text()
        self.assertFalse(re.search(r"^\s*ref:", text, re.MULTILINE), "every job must check out the event's own revision")
        self.assertIn("on:\n  push:\n    branches:\n      - main\n  workflow_call:\n\n", text, "only main runs it")

    def test_the_workflow_runs_every_planned_job(self):
        first, more = self.workflow()
        self.assertIn("    name: Script contracts 1\n", first[0])
        self.assertIn("    outputs:\n      more: ${{ steps.plan.outputs.more }}\n", first[0])
        self.assertIn('scripts/script-contracts plan --outputs ${SINCE:+"$SINCE"} >> "$GITHUB_OUTPUT"\n', first[1]["Plan the suites"])
        self.assertIn("    name: Script contracts ${{ matrix.job }}\n    needs: contracts\n", more[0])
        self.assertIn("        include: ${{ fromJSON(needs.contracts.outputs.more) }}\n", more[0])
        for (_, steps), units in ((first, "steps.plan.outputs.units"), (more, "matrix.units")):
            run = steps["Run this job's suites"]
            # A signal reaches only the step's own process, which must be the one that stops the suites.
            self.assertIn('        run: exec python3 -I -B scripts/script-contracts run --units "$UNITS"\n', run)
            self.assertIn(f"          UNITS: ${{{{ {units} }}}}\n", run)

    def test_only_a_push_leaves_out_suites(self):
        (_, first), _ = self.workflow()
        self.assertIn("SINCE: ${{ github.event_name == 'push' && '--since-passed' || '' }}\n", first["Plan the suites"])
        # It learns the commit that passed with the run's own token.
        self.assertIn("GH_TOKEN: ${{ github.token }}\n", first["Plan the suites"])
        daily = (ROOT / ".github/workflows/script-contracts-daily.yml").read_text()
        self.assertIn(f"    uses: ./{contracts.WORKFLOW}\n", daily)
        for text in ((ROOT / contracts.WORKFLOW).read_text(), daily):
            self.assertRegex(text, r"(?m)^permissions:\n  contents: read\n(?:  #.*\n)?  actions: read\n$")

    def test_nothing_runs_on_a_branch(self):
        """Only main is built and tested. What a person can start refuses any branch but main."""
        # GitHub runs *.yaml too, which nothing here reads.
        self.assertEqual([path.name for path in (ROOT / ".github/workflows").iterdir() if path.suffix != ".yml"], [], "name it *.yml")
        for path in sorted((ROOT / ".github/workflows").glob("*.yml")):
            with self.subTest(path.name):
                head, _, jobs = path.read_text().partition("\njobs:\n")
                triggers = {name: body for name, body in re.findall(r"^  (\w+):.*\n((?:(?:    .*|  #.*)?\n)*)", re.search(
                    r"^on:\n((?:(?: .*)?\n)+)", head, re.MULTILINE)[1], re.MULTILINE)}
                self.assertLessEqual(set(triggers), {"push", "schedule", "release", "workflow_call", "workflow_dispatch", "workflow_run"})
                for name in {"push", "workflow_run"} & set(triggers):
                    self.assertRegex(triggers[name], r"(?m)^    branches:\n      - main\n(?!      - )|^    tags:\n      - \"v")
                for job in re.split(r"(?m)^  (?=[\w-]+:$)", jobs)[1:] if "workflow_dispatch" in triggers else ():
                    condition = (re.search(r"^    if: (.*)$", job, re.MULTILINE) or [None, ""])[1]
                    # One that needs another is skipped with it, unless its condition says otherwise.
                    follows = re.search(r"^    needs:", job, re.MULTILINE) and (
                        not re.search(r"always\(\)|cancelled\(\)", condition) or ".result == 'success'" in condition)
                    self.assertTrue(follows or "github.ref == 'refs/heads/main'" in condition
                                    or condition in ("github.event_name == 'push'", "github.event_name == 'release'"),
                                    f"{job.partition(':')[0]} would run on a branch: {condition}")
                    if "refs/tags/" in condition:
                        # Its name could be any that starts so. The job's first use of the tag is to check it.
                        self.assertRegex(job, r"uses: actions/checkout@.*\n(?:        .*\n)*\n?      - name: .*\n        env:\n"
                                              r"          GH_TOKEN: .*\n        run: \.github/require-release-ref\n")

    @staticmethod
    def dispatch_inputs(text):
        """The inputs a workflow takes when started by hand, by indentation: hosted Pythons may have no YAML parser.
        Down to them it refuses any line that is not a plain key alone."""
        above, found, down = [], set(), ["on", "workflow_dispatch", "inputs"]
        triggers = False
        for line in text.splitlines():
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            indent = len(line) - len(line.lstrip())
            while above and above[-1][0] >= indent:
                above.pop()
            key = re.fullmatch(r"""(['"]?)([\w-]+)\1:(\s.*)?""", line.strip())
            parents = [name for _, name in above]
            path = [*parents, key[2] if key else None]
            above.append((indent, path[-1]))
            if parents == down[:len(parents)] and not key or path == down[:len(path)] and (key[3] or "").partition(" #")[0].strip():
                raise AssertionError(f"write it as a plain key on its own line: {line}")
            triggers = triggers or path == ["on"]
            if parents == down:
                found.add(path[-1])
        if not triggers:
            raise AssertionError("nothing says what it runs on")
        return found

    def test_the_inputs_of_a_workflow_are_found_however_they_are_written(self):
        text = ("on:\n  push:\n  workflow_dispatch: # by hand\n    # Why.\n\n    inputs:\n  # Out of line.\n      source-commit:\n"
                "        description: >-\n          commit: of what\n        default: x\n      'quoted':\n        type: string\n"
                "  workflow_call:\n    inputs:\n      other:\n        type: string\njobs:\n  inputs:\n    name: x\n")
        self.assertEqual(self.dispatch_inputs(text), {"source-commit", "quoted"})
        plain = "name: x\non:\n  workflow_dispatch:\n    inputs:\n      commit:\n        type: string\n"
        self.assertEqual(self.dispatch_inputs(plain), {"commit"})
        for key in ("on", "workflow_dispatch", "inputs", "commit"):
            other = plain.replace(f"{key}:", f"{key} :")
            with self.subTest(other), self.assertRaisesRegex(AssertionError, "a plain key"):
                self.dispatch_inputs(other)
        for other in ("on: {workflow_dispatch: {inputs: {commit: {}}}}\n", "on:\n  workflow_dispatch: {inputs: {commit: {}}}\n",
                      "on:\n  workflow_dispatch:\n    inputs: {commit: {}}\n", "on:\n  {workflow_dispatch: {inputs: {commit: {}}}}\n",
                      "on:\n  workflow_dispatch:\n    {inputs: {commit: {}}}\n", "on:\n  workflow_dispatch:\n    inputs:\n      {commit: {}}\n",
                      "{on: {workflow_dispatch: {inputs: {commit: {}}}}}\n", "on:\n  workflow_dispatch: *shared\n",
                      "on:\n  workflow_dispatch:\n    <<: *shared\n", "on:\n  ? workflow_dispatch\n", '"\\x6fn":\n  workflow_dispatch:\n'):
            with self.subTest(other), self.assertRaisesRegex(AssertionError, "a plain key"):
                self.dispatch_inputs(other)
        with self.assertRaisesRegex(AssertionError, "nothing says what it runs on"):
            self.dispatch_inputs("name: x\njobs:\n  on:\n    name: x\n")

    def test_a_run_on_main_builds_no_commit_of_a_branch(self):
        """An input could name one, and later builds start from what a run on main leaves."""
        refusals = {
            ("release.yml", "commit"): 'scripts/release-actions require-qualifiable "$COMMIT"\n',
            ("release-macos.yml", "commit"): '"repos/$GITHUB_REPOSITORY/compare/$COMMIT...$GITHUB_SHA"',
            ("macos-update-proof.yml", "from_tag"): 'git merge-base --is-ancestor "refs/tags/$FROM_TAG" HEAD',
        }
        # What these name is published already, or is no revision.
        others = {("release-canary.yml", "version"), ("release-canary.yml", "from_version"), ("release-canary.yml", "wait_minutes"),
                  ("release-macos.yml", "qualification"), ("release.yml", "verify_macos"), ("release.yml", "automatic"),
                  ("release-signing-key.yml", "command"),
                  *(("release-status.yml", name) for name in ("withdraw", "reason", "platform", "restore", "latest", "sha256")),
                  *(("macos.yml", name) for name in ("step", "suite", "filter")),
                  *(("macos-update-proof.yml", name) for name in ("profile", "cargo_profile"))}
        found = set()
        for path in (ROOT / ".github/workflows").glob("*.yml"):
            found |= {(path.name, name) for name in self.dispatch_inputs(path.read_text())}
        self.assertEqual(found, set(refusals) | others, "a new input that names a commit must refuse one that is not on main")
        for (name, _), refusal in refusals.items():
            self.assertEqual((ROOT / ".github/workflows" / name).read_text().count(refusal), 1, name)

    def test_no_workflow_has_a_colon_that_ends_its_value_early(self):
        # GitHub refuses the whole file for one, and says so only in a run of it.
        for path in sorted((ROOT / ".github/workflows").glob("*.yml")):
            for line in re.findall(r"^ *(?:- )?(?:run-name|name|if|description|group): .*$", path.read_text(), re.MULTILINE):
                value = line.partition(": ")[2]
                self.assertFalse(": " in value and value[0] not in "\"'|>", f"{path.name}: quote {line.strip()}")

    def conditions(self, steps):
        found = {name: re.search(r"^        if: (.*)$", step, re.MULTILINE) for name, step in steps.items()}
        return {name: condition[1] for name, condition in found.items() if condition}

    def test_a_job_skips_its_suites_only_when_the_plan_gave_it_none(self):
        (_, first), (text, more) = self.workflow()
        # Suites run even after a source check failed. Every source check runs on every push.
        self.assertEqual(self.conditions(first),
                         {"Check selected IPC source contract": "github.event_name == 'push'",
                          "Run this job's suites": "${{ !cancelled() && steps.setup.outcome == 'success' && steps.plan.outputs.units != '[]' }}"})
        self.assertIn("    if: ${{ !cancelled() && needs.contracts.outputs.more != '' && needs.contracts.outputs.more != '[]' }}\n", text)
        self.assertEqual(self.conditions(more), {})
        for fixture in contracts.SOURCE_FIXTURES:
            self.assertTrue(any(f"{fixture} -v" in step for step in first.values()), fixture)

    def selected(self, *changed):
        jobs, _ = contracts.select(contracts.JOBS, list(changed))
        return {suite.name for job in jobs for suite in job.suites}

    def test_a_change_runs_the_suites_that_read_it(self):
        fixture = self.selected("crates/cagents-fixture-workspace/src/lib.rs")
        text = {"provider credential guard", "lane reads", "scripts Rust uses"}
        self.assertEqual(fixture, {*text, "fixture workspace generator", "cli-only library tests"})
        self.assertIn("cli-only library tests", self.selected("src/modules.rs"))
        self.assertEqual(self.selected("crates/cagents-ui/src/app.rs"), {*text, "update proof controls"})
        self.assertEqual(self.selected("docs/installation.md"), {"macOS installer publication", "docs links"})
        self.assertEqual(self.selected("docs/development.md"), {"docs links"})
        self.assertEqual(self.selected("README.md", "website/index.html"), set())
        self.assertEqual(self.selected("tests/doctor.py"), {"doctor", "script loader", "provider credential guard"})
        self.assertIn("native evidence", self.selected("scripts/cargo-gate"))
        self.assertNotIn("native evidence", self.selected("scripts/publish-release"))

    def test_a_change_to_what_runs_the_suites_runs_them_all(self):
        everything = {suite.name for job in contracts.JOBS for suite in job.suites}
        for path in (contracts.RUNNER[0], ".github/workflows/script-contracts.yml",
                     ".github/actions/script-contracts-setup/action.yml", "scripts/new-tool"):
            with self.subTest(path=path):
                self.assertEqual(self.selected(path), everything)
        # No suite runs these, and only ones that scan scripts are selected.
        for path in contracts.UNTESTED:
            with self.subTest(path=path):
                self.assertTrue((ROOT / path).is_file())
                self.assertFalse(any(contracts.declares(suite, path) for job in contracts.JOBS for suite in job.suites))
                self.assertLessEqual(self.selected(path), {"script loader", "provider credential guard", "scripts Rust uses",
                                                           "pull request landing", "lane reads"})
        # What the first job runs on every run, or only packs the plan, selects nothing itself.
        for path in ("tests/protocol_contract.py", "scripts/script-contracts-durations.json"):
            with self.subTest(path=path):
                self.assertLessEqual(self.selected(path), {"script loader", "provider credential guard",
                                                             "scripts Rust uses", "lane reads", "pull request landing"})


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

    def undeclared(self, fixture, sources=(), **options):
        """The [script: by what it is loaded] that verify says the suite FIXTURE doesn't declare."""
        self.write("tests/example.py", fixture)
        problems = self.verify((Job("job", (Suite("example", "tests/example.py", sources=sources, **options),)),))
        found = [re.fullmatch(r"example: (\S+) loads (\S+), which the suite doesn't declare; add it to the "
                              r"suite's `sources`", problem) for problem in problems if "Python can't read it" not in problem]
        self.assertTrue(all(found), problems)
        self.assertEqual(self.calls(), [])
        return {match[2]: match[1] for match in found}

    def test_a_script_loaded_undeclared_is_named_with_what_loads_it(self):
        self.write("scripts/script_loader.py", "")
        self.write("scripts/tool", "#!/usr/bin/python3\nimport json\nimport helper\n")
        self.write("scripts/helper.py", "from pack import part\n")
        self.write("scripts/pack/__init__.py", "")
        self.write("scripts/pack/part.py", "from . import other\nfrom .. import absent\n")
        self.write("scripts/pack/other.py", "")
        self.write("scripts/pack/unused.py", "")
        fixture = """
import json, sys
from pathlib import Path
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader
tool = script_loader.load_repo_script(ROOT, "scripts/tool", name="tool")
"""
        everything = {"scripts/script_loader.py": "tests/example.py", "scripts/tool": "tests/example.py",
                      "scripts/helper.py": "scripts/tool", "scripts/pack/__init__.py": "scripts/helper.py",
                      "scripts/pack/part.py": "scripts/helper.py", "scripts/pack/other.py": "scripts/pack/part.py"}
        self.assertEqual(self.undeclared(fixture), everything)
        declared = ("scripts/script_loader.py", "scripts/tool", "scripts/pack/part.py")
        self.assertEqual(self.undeclared(fixture, declared),
                         {path: by for path, by in everything.items() if path not in declared})
        # Any way of declaring a file that running the suite accepts will do.
        self.assertEqual(self.undeclared(fixture, declared, reads=("scripts/helper.py",), scans=("scripts/pack/o*",),
                                         unaffected_by=("scripts/pack/__init__.py",)), {})

    def test_the_ways_a_suite_spells_out_a_path_are_followed(self):
        self.write("scripts/tool", "")
        self.write("tests/fixtures/peer.py", "")
        here = "from pathlib import Path\nimport runpy, importlib.util, script_loader\nROOT = Path(__file__).parent.parent\n"
        tool, peer = {"scripts/tool": "tests/example.py"}, {"tests/fixtures/peer.py": "tests/example.py"}
        for source, expected in (
            ("SCRIPT = ROOT / 'scripts/tool'\nscript_loader.load_script('tool', SCRIPT)\n", tool),
            ("class A:\n    def test(self):\n        script_loader.load_script('tool', path=LATE)\n"
             "LATE: Path = ROOT.joinpath('scripts', 'tool')\n", tool),
            ("def load(name, file):\n    return script_loader.load_repo_script(ROOT, f'scripts/{file}', name=name)\n\n\n"
             "class A:\n    def test(self):\n        load('tool', file='tool')\n", tool),
            ("script_loader.load_sibling(ROOT / 'scripts/other', 'tool', 'tool')\n", tool),
            ("runpy.run_path(str(Path(__file__).with_name('fixtures') / 'peer.py'))\n", peer),
            ("importlib.util.spec_from_file_location('peer', Path(__file__).resolve().parent / 'fixtures/peer.py')\n", peer),
            # Where the source doesn't say, or names a file elsewhere, nothing is claimed.
            ("def load(root):\n    return script_loader.load_repo_script(root, 'scripts/tool')\n", {}),
            ("import sys\nscript_loader.load_script('tool', sys.argv[1])\n", {}),
            ("script_loader.load_script('tool', '/usr/bin/tool')\nscript_loader.load_repo_script(ROOT, 'scripts/gone')\n", {}),
            # A path that grows with every call is left alone, not followed for ever.
            ("def longer(path):\n    import tool\n    return longer(f'{path}x')\n\n\n"
             "script_loader.load_script('tool', longer('scripts/'))\n", {}),
            ("SOURCE = 'import tool; load_script(\"tool\", \"scripts/tool\")'\n", {}),
        ):
            with self.subTest(source=source):
                self.assertEqual(self.undeclared(here + source), expected)

    def test_only_what_loading_a_script_runs_counts_in_it(self):
        for name in ("early", "called", "late", "command", "typing_only", "method", "suite_main"):
            self.write(f"scripts/{name}.py", "")
        self.write("scripts/tool.py", """
from typing import TYPE_CHECKING
if TYPE_CHECKING:
    import typing_only
try:
    import early
except ImportError:
    early = None


def at_once():
    import called


def for_one_command():
    import late


class Tool:
    def run(self):
        import method


at_once()
if __name__ == "__main__":
    import command
    for_one_command()
""")
        expected = {"scripts/early.py": "scripts/tool.py", "scripts/called.py": "scripts/tool.py"}
        self.assertEqual(self.undeclared("import tool\n", ("scripts/tool.py",)), expected)
        # Declared for another use, such as reading its text, it isn't loaded.
        self.assertEqual(self.undeclared("import json\n", ("scripts/tool.py",)), {})
        # The suite's own functions and main block do run.
        self.assertEqual(self.undeclared("class A:\n    def test(self):\n        import late\n\n\n"
                                         "if __name__ == '__main__':\n    import suite_main\n"),
                         {"scripts/late.py": "tests/example.py", "scripts/suite_main.py": "tests/example.py"})

    def test_a_package_without_an_init_file_counts_its_modules(self):
        self.write("scripts/plain/part.py", "from . import other\n")
        self.write("scripts/plain/other.py", "")
        self.assertEqual(self.undeclared("from plain import part, absent\n"),
                         {"scripts/plain/part.py": "tests/example.py", "scripts/plain/other.py": "scripts/plain/part.py"})

    def test_standard_modules_and_the_suites_own_name_are_no_scripts(self):
        self.write("scripts/json.py", "")
        self.write("scripts/example.py", "import example\nimport broken\n")
        self.write("scripts/broken.py", "def (\n")
        self.assertEqual(self.undeclared("import json\nimport example\n"),
                         {"scripts/example.py": "tests/example.py", "scripts/broken.py": "scripts/example.py"})

    def test_what_verify_names_is_what_running_the_suite_refuses(self):
        self.write("scripts/helper.py", "import inner\n")
        self.write("scripts/inner.py", "")
        self.write("tests/example.py", "import sys\nsys.path.insert(0, 'scripts')\nimport helper\n")
        for arguments in (("init", "-q"), ("add", ".")):
            subprocess.run(["git", "-C", str(self.root), *arguments], check=True)
        suite = Suite("example", "tests/example.py")
        status, output = self.job_output((Job("job", (suite,)),), "job")
        self.assertEqual(status, contracts.UNDECLARED)
        self.assertIn("example reads scripts/helper.py, scripts/inner.py, which its entry", output)
        self.assertEqual(len(contracts.undeclared_imports(self.root, [suite])), 2)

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


class Names(Tree):
    def test_a_name_that_nothing_defines_is_found_where_it_is_used(self):
        for source, expected in (
            ("import os\ndef go():\n    return io.StringIO()\n", [("io", "go")]),
            ("print(missing)\n", [("missing", "")]),
            ("class A:\n    x = 1\n    def f(self):\n        return x\n", [("x", "A.f")]),
            # Another function's own name is not this one's, nor is a marked use of it this one's excuse.
            ("def f():\n    io = 1\n    return io\ndef g():\n    return io\n", [("io", "g")]),
            ("def f():\n    return io  # noqa: F821\ndef g():\n    return io\n", [("io", "g")]),
            # := defines a name of the module only where the module itself runs it.
            ("def f():\n    return [io for x in () if (io := x)]\ndef g():\n    return io\n", [("io", "g")]),
            ("[0 for x in () if (y := x)]\nprint(y, z)\n", [("z", "")]),
        ):
            with self.subTest(source=source):
                self.assertEqual(contracts.undefined_names(source), expected)

    def test_names_that_python_or_the_file_defines_are_not(self):
        for source in (
            "print(__file__, __name__, len([]))\n",
            "def f():\n    return later\nlater = 1\n",
            "def f():\n    global made\n    made = 1\ndef g():\n    return made\n",
            "def f(a, *b, c=1, **d):\n    return [a + e for e in b if (g := e)], c, d, g\n",
            "def f():\n    import io as text\n    return lambda: text\n",
            "class A:\n    def f(self):\n        return super().f(), __class__\n",
            "try:\n    import tomllib\nexcept ImportError as error:\n    print(error)\nprint(tomllib)\n",
            "for a, (b, *c) in ():\n    print(a, b, c)\nwith open('x') as d:\n    print(d)\n",
            "match []:\n    case [first, *rest]:\n        print(first, rest)\n",
            "[0 for x in (1,) if (y := x)]\nprint(y)\ndef f():\n    return y\n",
            "if {x: 0 for x in (1,) if [y := x]} and {0 for x in (1,) if (z := x)}:\n    print(y, z)\n",
            "def f():\n    global y\n    return [0 for x in (1,) if (y := x)]\ndef g():\n    return y\n",
            "from os.path import *\nprint(join('a'))\n",
            "exec('made = 1')\nprint(made)  # noqa: F821\n",
            "exec('made = 1')\nprint(made)  # Above. # noqa: E501, F821\n",
        ):
            with self.subTest(source=source):
                self.assertEqual(contracts.undefined_names(source), [])

    def test_verify_reads_every_python_script_and_nothing_else(self):
        self.write("scripts/tool", "#!/usr/bin/python3\nprint(missing)\n")
        self.write("scripts/run", "#!/bin/sh\nmissing\n")
        self.write("tests/fixtures/peer.py", "print(missing)\n")
        self.write("packaging/broken.py", "def\n")
        self.write("src/tool.py", "print(missing)\n")
        named = "uses `missing`, which nothing defines or imports; if code run by exec does, mark the line `# noqa: F821`"
        problems = self.verify(())
        self.assertEqual(problems[:2], [f"scripts/tool: {named}", f"tests/fixtures/peer.py: {named}"])
        self.assertRegex(problems[2], r"^packaging/broken\.py: Python can't read it: ")
        self.assertEqual(len(problems), 3)


class Running(Tree):
    def test_a_suite_runs_isolated_verbose_from_the_root_with_its_environment(self):
        self.recording("tests/strict.py", "strict")
        self.recording("tests/loose.py", "loose")
        jobs = (Job("job", (Suite("strict", "tests/strict.py", env=(("MARKER", "set"),)),
                            Suite("loose", "tests/loose.py", isolated=False))),)
        self.assertEqual(self.run_job(jobs, "job", verbose=True), 0)
        self.assertEqual(self.calls(), [
            {"fixture": "strict", "arguments": [*contracts.VERBOSE], "isolated": 1, "bytecode": 1, "marker": "set"},
            {"fixture": "loose", "arguments": [*contracts.VERBOSE], "isolated": 0, "bytecode": 1, "marker": None},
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
        self.assertIn("test_one (__main__.Good.test_one) ... chatter\nok\n", output)
        self.assertRegex(output, r"[0-9a-f]{64}  tests/bad.py")

    def test_github_actions_runs_verbose_by_default(self):
        self.recording("tests/one.py", "one")
        jobs = (Job("job", (Suite("one", "tests/one.py"),)),)
        for value, arguments in (("true", [*contracts.VERBOSE]), ("", [])):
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

    def test_workers_run_that_many_suites_at_once_and_report_each_whole(self):
        # Each suite passes only once the other has started, so both must run together.
        meeting = ("import time\nfrom pathlib import Path\nprint('{name} waits')\nPath('{name}.started').touch()\n"
                   "deadline = time.monotonic() + {guard}\n"
                   "while not Path('{other}.started').exists():\n"
                   "    assert time.monotonic() < deadline, '{other} never started'\n    time.sleep(0.01)\n"
                   "print('{name} met')\n")
        for name, other in (("one", "two"), ("two", "one")):
            self.write(f"tests/{name}.py", meeting.format(name=name, other=other, guard=HANG_GUARD))
        self.recording("tests/last.py", "last", exit_code=3)
        jobs = (Job("job", tuple(Suite(name, f"tests/{name}.py") for name in ("one", "two", "last"))),)
        status, output = self.job_output(jobs, "job", workers=2)
        self.assertEqual(status, 3)
        self.assertEqual(sorted(re.sub(r"\d+\.\d", "N", line) for line in output.splitlines()),
                         ["Failed: last (exit 3)", "last ... FAIL (exit 3)", "one ... ok (passed, Ns)",
                          "two ... ok (passed, Ns)"])
        for name in ("one", "two"):
            (self.root / f"{name}.started").unlink()
        status, output = self.job_output(jobs, "job", verbose=True, workers=2)
        self.assertEqual(status, 3)
        for name in ("one", "two"):
            self.assertIn(f"{name} waits\n{name} met\n{contracts.DURATION_MARK}", output)
        self.assertIn("\nlast: FAIL (exit 3)\n", output)

    def test_the_first_listed_failure_sets_the_status_however_the_suites_end(self):
        self.write("tests/slow.py", "import time\nfrom pathlib import Path\n"
                                    "while not Path('calls.jsonl').exists():\n    time.sleep(0.01)\nraise SystemExit(5)\n")
        self.recording("tests/quick.py", "quick", exit_code=7)
        jobs = (Job("job", (Suite("slow", "tests/slow.py"), Suite("quick", "tests/quick.py"))),)
        self.assertEqual(self.run_job(jobs, "job", workers=2), 5)

    def test_an_interrupted_run_stops_and_reports_every_running_suite(self):
        for name in ("one", "two"):
            self.write(f"tests/{name}.py", f"import os, signal\nfrom pathlib import Path\nprint('{name} printed')\n"
                                           f"Path('{name}.part').write_text(str(os.getpid()))\n"
                                           f"Path('{name}.part').rename('{name}.pid')\nsignal.pause()\n")
        self.recording("tests/waiting.py", "waiting")
        jobs = (Job("job", tuple(Suite(name, f"tests/{name}.py") for name in ("one", "two", "waiting"))),)
        pids = [self.root / f"{name}.pid" for name in ("one", "two")]
        for verbose in (False, True):
            with self.subTest(verbose=verbose):
                for pid in pids:
                    pid.unlink(missing_ok=True)
                done = threading.Event()

                def interrupt_once_both_hang():
                    while not done.wait(0.01):
                        if all(pid.exists() for pid in pids):
                            os.kill(os.getpid(), signal.SIGINT)
                            return

                interrupter = threading.Thread(target=interrupt_once_both_hang)
                with hang_guard(pids[0]) as first, hang_guard(pids[1]) as second, quiet() as read:
                    interrupter.start()
                    try:
                        with self.assertRaises(KeyboardInterrupt):
                            contracts.run(self.root, "job", jobs=jobs, verbose=verbose, workers=2)
                    finally:
                        done.set()
                        interrupter.join()
                    output = read()
                self.assertFalse(first.is_set() or second.is_set(), "the interrupt did not end the suites")
                if verbose:
                    self.assertTrue(output.startswith("Started one\nStarted two\n== one\n"), output)
                    for name in ("one", "two"):
                        self.assertRegex(output, rf"tests/{name}\.py\nINTERRUPTED\n{name} printed\n")
                else:
                    self.assertEqual(output, "one ... INTERRUPTED\none printed\ntwo ... INTERRUPTED\ntwo printed\n")
                self.assertEqual(self.calls(), [])
                for pid in pids:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(pid.read_text()), 0)

    def test_a_suite_that_ended_before_an_interruption_keeps_its_verdict(self):
        self.recording("tests/broken.py", "broken", exit_code=9)
        jobs = (Job("job", (Suite("quick", "tests/broken.py"), Suite("broken", "tests/broken.py"))),)
        reported = contracts.RunningUnit.finished

        def interrupted_report(unit, returncode, seconds):
            # The first report is interrupted once the other suite has ended too.
            if unit.name == "quick" or not reports:
                reports.append(unit.name)
                deadline = time.monotonic() + HANG_GUARD
                while len(self.calls()) < 2 or any(thread.name == "watch" for thread in threading.enumerate()):
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                reported(unit, returncode, seconds)
                raise KeyboardInterrupt
            reported(unit, returncode, seconds)

        reports = []
        with unittest.mock.patch.object(contracts.RunningUnit, "finished", interrupted_report), quiet() as read:
            with self.assertRaises(KeyboardInterrupt):
                contracts.run(self.root, "job", jobs=jobs, verbose=False, workers=2)
            output = read()
        self.assertEqual(sorted(output.splitlines()), ["broken ... FAIL (exit 9)", "quick ... FAIL (exit 9)"])

    def test_a_report_that_cannot_be_written_still_stops_every_suite(self):
        self.recording("tests/ends.py", "ends")
        self.write("tests/hangs.py", "import os, signal\nfrom pathlib import Path\n"
                                     "Path('hangs.part').write_text(str(os.getpid()))\n"
                                     "Path('hangs.part').rename('hangs.pid')\nsignal.pause()\n")
        pid = self.root / "hangs.pid"
        jobs = (Job("job", (Suite("hangs", "tests/hangs.py"), Suite("one", "tests/ends.py"),
                            Suite("two", "tests/ends.py"))),)

        def closed(unit, returncode, seconds):
            # The first report fails once the other suite has ended too and awaits its own.
            deadline = time.monotonic() + HANG_GUARD
            while not pid.exists() or sum(thread.name == "watch" for thread in threading.enumerate()) > 1:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.01)
            raise BrokenPipeError

        with unittest.mock.patch.object(contracts.RunningUnit, "finished", closed), hang_guard(pid) as fired, quiet():
            with self.assertRaises(BrokenPipeError):
                contracts.run(self.root, "job", jobs=jobs, verbose=False, workers=3)
        self.assertFalse(fired.is_set(), "the suite was left running")
        with self.assertRaises(ProcessLookupError):
            os.kill(int(pid.read_text()), 0)

    def test_the_command_line_runs_several_at_once_only_on_github_actions_or_when_asked(self):
        for environment, arguments, workers in (("true", [], contracts.WORKERS), ("", [], 1), ("", ["--workers", "3"], 3)):
            with self.subTest(environment=environment, arguments=arguments), \
                    unittest.mock.patch.dict(os.environ, {"GITHUB_ACTIONS": environment}), \
                    unittest.mock.patch.object(sys, "argv", ["script-contracts", "run", "tooling", *arguments]), \
                    unittest.mock.patch.object(contracts.signal, "signal"), \
                    unittest.mock.patch.object(contracts, "run", return_value=0) as run:
                self.assertEqual(contracts.main(), 0)
                self.assertEqual(run.call_args.kwargs["workers"], workers)
        with unittest.mock.patch.object(sys, "argv", ["script-contracts", "run", "--workers", "0"]), quiet(), \
                self.assertRaises(SystemExit):
            contracts.main()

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
        # The source checks' suites, which CI's first job runs as steps, run last.
        self.assertEqual([call["fixture"] for call in calls], ["one", "two", "three", "source"])
        # Every suite ran whole, however CI shards it.
        self.assertEqual([call["arguments"] for call in calls], [[*contracts.VERBOSE]] * 4)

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


class Reads(Tree):
    """A suite that passes still fails when it read a checked-out file that it does not declare."""

    def setUp(self):
        super().setUp()
        self.write("scripts/helper.py", "VALUE = 1\n")
        self.write("scripts/tool", "#!/bin/sh\n. scripts/sourced\n")
        self.write("scripts/sourced", "")
        self.write("data/one.txt", "")
        self.write("data/untracked.txt", "")
        self.write("data/linked.txt", "")
        self.write("notes.txt", "")
        self.write("tests/reads.py", """\
import os, pathlib, subprocess, sys, tempfile, unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import helper


class Reads(unittest.TestCase):
    def test_reads(self):
        (ROOT / "data/one.txt").read_text()
        (ROOT / "data/untracked.txt").read_text()
        with tempfile.TemporaryDirectory() as directory:
            os.symlink(ROOT / "data/linked.txt", pathlib.Path(directory, "link"))
            # Of another file's name, and opened by that when the tree is removed.
            pathlib.Path(directory, "notes.txt").mkdir()

    def test_runs(self):
        subprocess.run(["sh", "scripts/tool"], cwd=os.fsencode(ROOT), check=True)
        # Other files, of the same names.
        subprocess.run(["sh", "-c", ":", "scripts/sourced"], cwd=ROOT, check=True)
        subprocess.run(["git", "--git-dir", "/nonexistent", "add", "scripts/sourced"], capture_output=True)


unittest.main()
""")
        git = ["git", "-C", str(self.root)]
        subprocess.run([*git, "init", "-q"], check=True)
        subprocess.run([*git, "add", "scripts", "tests", "notes.txt", "data/one.txt", "data/linked.txt"], check=True)

    def run_suite(self, suite, **options):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            status = contracts.run(self.root, jobs=(Job("job", (suite,)),), verbose=False, **options)
        return status, output.getvalue()

    def test_an_undeclared_import_read_or_run_script_fails_the_suite(self):
        status, output = self.run_suite(Suite("reads", "tests/reads.py"), job_name="job")
        self.assertEqual(status, contracts.UNDECLARED, output)
        self.assertIn("OK\n", output)
        # The script it runs reads another, which only that process sees.
        self.assertIn("reads reads data/linked.txt, data/one.txt, scripts/helper.py, scripts/tool, which its entry", output)
        self.assertNotIn("sourced", output)
        self.assertNotIn("untracked", output)

    def test_what_it_declares_scans_or_is_checked_elsewhere_passes(self):
        for declared in ({"sources": ("scripts/helper.py", "scripts/tool", "data/one.txt", "data/linked.txt")},
                         {"sources": ("scripts/tool",), "reads": ("scripts/*.py",), "scans": ("data/**",)},
                         {"reads": ("scripts/*",), "unaffected_by": ("data/*",)}):
            with self.subTest(declared=declared):
                status, output = self.run_suite(Suite("reads", "tests/reads.py", **declared), job_name="job")
                self.assertEqual(status, 0, output)

    def test_a_shard_answers_for_its_own_reads(self):
        suite = Suite("reads", "tests/reads.py", sources=("scripts/helper.py", "scripts/tool"))
        durations = {"reads": shards(2)}
        reading, running = (self.run_suite(suite, units=[["reads", unit]], durations=durations) for unit in ("1/2", "2/2"))
        self.assertEqual((reading[0], running[0]), (contracts.UNDECLARED, 0), (reading, running))

    def test_a_failing_suite_keeps_its_own_status(self):
        self.write("tests/reads.py", "raise SystemExit(7)\n")
        self.assertEqual(self.run_suite(Suite("reads", "tests/reads.py"), job_name="job")[0], 7)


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
            Job("evidence", (Suite("evidence", "tests/evidence.py", sources=("scripts/evidence", "scripts/shared")),)),
            Job("tooling", (
                Suite("scan", "tests/scan.py", sources=("scripts/scan",), reads=("src/**.rs", "crates/**.rs"),
                      scans=("scripts/**",)),
                Suite("record", "tests/record.py", sources=("src/persistence.rs",)),
                Suite("vendor", "tests/vendor.py", sources=("vendor/hooks/build.rs",)),
                Suite("other", "tests/other.py", sources=("scripts/other", "scripts/shared")),
                Suite("guide", "tests/guide.py", sources=("docs/guide.md",)),
            )),
        )

    def selected(self, changed):
        jobs, reason = contracts.select(self.jobs(), changed, unselected=("tests/unscheduled.py",))
        return {job.name: [suite.name for suite in job.suites] for job in jobs}, reason

    def test_every_suite_runs_when_nothing_says_what_a_change_affects(self):
        everything = {"evidence": ["evidence"], "tooling": ["scan", "record", "vendor", "other", "guide"]}
        for changed, why in ((None, "no change to select by"), ([], "no path changed"),
                             (["src/lib.rs", "Cargo.lock"], "no suite declares Cargo.lock"),
                             (["src/lib.rs", "tests/helper.py"], "no suite declares tests/helper.py"),
                             # A scan of every script does not say which suite needs this one.
                             (["scripts/other", "scripts/new"], "no suite declares scripts/new"),
                             (["scripts/script-contracts"], "scripts/script-contracts runs the suites")):
            with self.subTest(changed=changed):
                selected, reason = self.selected(changed)
                self.assertEqual(selected, everything)
                self.assertIn(why, reason)

    def test_a_change_runs_the_suites_that_test_read_or_scan_a_changed_path(self):
        for changed, expected in (
            (["src/lib.rs"], {"tooling": ["scan"]}),
            (["src/persistence.rs"], {"tooling": ["scan", "record"]}),
            (["crates/ui/src/app.rs", "tests/cli.rs"], {"tooling": ["scan"]}),
            (["vendor/hooks/build.rs"], {"tooling": ["vendor"]}),
            (["docs/guide.md"], {"tooling": ["guide"]}),
            (["scripts/other"], {"tooling": ["scan", "other"]}),
            (["scripts/shared"], {"evidence": ["evidence"], "tooling": ["scan", "other"]}),
            (["tests/evidence.py"], {"evidence": ["evidence"]}),
            (["tests/unscheduled.py"], {}),
            (["tests/cli.rs", "tests/fixtures/x.json", "vendor/other/Cargo.toml", "website/a.js", "README.md"], {}),
        ):
            with self.subTest(changed=changed):
                selected, reason = self.selected(changed)
                self.assertEqual(selected, expected)
                self.assertRegex(reason, rf"^{sum(map(len, expected.values()))} of 6 suites test or read ")

    def test_an_edit_to_entries_alone_runs_those_and_what_reads_the_script(self):
        jobs, reason = contracts.select(self.jobs(), ["scripts/script-contracts", "scripts/other"],
                                        entries=frozenset({"guide"}))
        self.assertEqual({job.name: [suite.name for suite in job.suites] for job in jobs},
                         {"tooling": ["scan", "other", "guide"]})
        self.assertIn("3 of 6 suites test or read one or have a new entry", reason)
        for path in ("scripts/new", contracts.WORKFLOW):
            jobs, _ = contracts.select(self.jobs(), ["scripts/script-contracts", path], entries=frozenset())
            self.assertEqual(jobs, self.jobs())

    def test_a_selected_long_suite_keeps_every_shard_and_an_empty_selection_plans_no_unit(self):
        jobs = (Job("evidence", (Suite("evidence", "tests/evidence.py", reads=("src/**.rs",)),)),)
        durations = {"evidence": shards(3)}
        selected, _ = contracts.select(jobs, ["src/lib.rs"])
        self.assertEqual(sorted(unit[1] for entry in contracts.plan(selected, durations) for unit in entry["units"]),
                         ["1/3", "2/3", "3/3"])
        # Nothing selected still leaves the first job, for the source checks.
        self.assertEqual(contracts.plan(contracts.select(jobs, ["tests/cli.rs"])[0], durations),
                         [{"seconds": contracts.SOURCE_SECONDS, "units": []}])


class Packing(unittest.TestCase):
    def setUp(self):
        for name, value in (("WORKERS", 2), ("MAX_JOBS", 3), ("JOB_SECONDS", 150), ("SHARD_SECONDS", 75),
                            ("SOURCE_SECONDS", 20)):
            patch = unittest.mock.patch.object(contracts, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def plan(self, durations, unrecorded=()):
        names = [*durations, *unrecorded]
        jobs = (Job("group", tuple(Suite(name, f"tests/{name}.py") for name in names)),)
        return contracts.plan(jobs, durations)

    def test_a_job_takes_as_long_as_its_busiest_worker(self):
        self.assertEqual(contracts.makespan([70, 60, 50, 40], workers=2), 110)
        self.assertEqual(contracts.makespan([70, 10, 10, 10], workers=2), 70)
        self.assertEqual(contracts.makespan([70, 10, 10, 10], workers=1), 100)
        self.assertEqual(contracts.makespan([], workers=2), 0)

    def test_a_small_selection_takes_one_job_after_the_source_checks(self):
        self.assertEqual(self.plan({"short": 50, "long": 70, "middle": 60}),
                         [{"seconds": 20 + 110, "units": [["long", "1/1"], ["middle", "1/1"], ["short", "1/1"]]}])
        self.assertEqual(self.plan({}), [{"seconds": 20, "units": []}])

    def test_suites_pack_longest_first_into_the_job_with_the_least_work(self):
        entries = self.plan({"long": 70, "middle": 60, "short": 50, "shorter": 40, "tiny": 30, "tinier": 25,
                             "least": 25})
        # With the source checks, 340 seconds of work make two jobs of two workers.
        self.assertEqual(entries, [
            {"seconds": 20 + 65, "units": [["middle", "1/1"], ["shorter", "1/1"], ["tinier", "1/1"]]},
            {"seconds": 95, "units": [["long", "1/1"], ["short", "1/1"], ["tiny", "1/1"], ["least", "1/1"]]},
        ])

    def test_a_long_suite_splits_into_shards_that_pack_beside_others(self):
        entries = self.plan({"evidence": 4 * contracts.SHARD_SECONDS - 4, "doctor": 2})
        self.assertEqual([entry["units"] for entry in entries],
                         [[["evidence", "2/4"], ["evidence", "4/4"]],
                          [["evidence", "1/4"], ["evidence", "3/4"], ["doctor", "1/1"]]])

    def shards(self, recorded):
        return sorted(unit[1] for entry in self.plan({"evidence": recorded}) for unit in entry["units"])

    def test_recorded_shards_pack_by_their_own_durations_while_they_are_the_same_shards(self):
        # One slow test makes the first shard the longest; it gets a worker to itself.
        entries = self.plan({"evidence": [140, 40, 40, 40], "doctor": 40})
        self.assertEqual([entry["units"] for entry in entries],
                         [[["evidence", "2/4"], ["evidence", "3/4"], ["evidence", "4/4"]],
                          [["evidence", "1/4"], ["doctor", "1/1"]]])

    def test_recorded_shards_stay_while_they_still_fit(self):
        # About SHARD_SECONDS each would be three, but the two recorded still fit a job.
        self.assertEqual(self.shards([100, 100]), ["1/2", "2/2"])
        # One no longer fits, or the total now calls for two more: they split it evenly.
        self.assertEqual(self.shards([160, 40]), ["1/3", "2/3", "3/3"])
        self.assertEqual(self.shards([100] * 4), [f"{index}/6" for index in range(1, 7)])

    def test_an_unrecorded_suite_counts_as_a_short_one(self):
        self.assertEqual(self.plan({"known": 10}, unrecorded=("new",)),
                         [{"seconds": 20 + contracts.UNRECORDED_SECONDS, "units": [["new", "1/1"], ["known", "1/1"]]}])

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

    def test_only_edited_entries_count_when_nothing_else_in_the_script_changes(self):
        repository = self.repository("entries")
        text = '''"""A runner."""
SHARED = ("scripts/a",)
WORKERS = 5
JOBS = (Job("group", (
    Suite("one", "tests/one.py", sources=SHARED),
    Suite("two", "tests/two.py", sources=("scripts/b",)),
    Suite("three", "tests/three.py"),
)),)
SOURCE_FIXTURES = UNSCHEDULED = ()
def run(): return WORKERS
'''
        base = self.change(repository, "root", {contracts.RUNNER[0]: text})
        for edits, expected in (
            ({'"tests/two.py"': '"tests/second.py"'}, {"two"}),
            ({'("scripts/a",)': '("scripts/a", "scripts/c")'}, {"one"}),  # Named by an entry.
            ({'    Suite("three", "tests/three.py"),\n': '    Suite("four", "tests/four.py"),  # New.\n'}, {"four"}),
            ({'    Suite("three", "tests/three.py"),\n': ""}, set()),
            ({'"tests/three.py"': '"tests/three.py", reads=("src/**",)', "def run()": "# Said.\ndef run()"}, {"three"}),
            ({"WORKERS = 5": "WORKERS = 6"}, None),
            ({'"tests/two.py"': '"tests/second.py"', "return WORKERS": "return 1"}, None),
            ({'"tests/two.py"': '"tests/second.py"', '"scripts/b"': "WORKERS"}, None),
            ({'"tests/two.py"': 'MISSING'}, None),
            ({"JOBS = (": "JOBS = (("}, None),
        ):
            with self.subTest(edits=edits):
                changed = text
                for old, new in edits.items():
                    self.assertIn(old, changed)
                    changed = changed.replace(old, new, 1)
                self.git(repository, "checkout", "-q", "-B", "topic", base)
                self.change(repository, "edit", {contracts.RUNNER[0]: changed})
                self.assertEqual(contracts.redeclared(repository, base), expected)
        # A statement that binds a second name, which the code may use, is no declaration.
        for binding in ("CODEX = WORKERS = 5", "CODEX = (WORKERS := 5)"):
            with self.subTest(binding=binding):
                aliased = text.replace("WORKERS = 5", binding).replace('("scripts/b",)', "(str(CODEX),)")
                self.git(repository, "checkout", "-q", "-B", "topic", base)
                before = self.change(repository, "alias", {contracts.RUNNER[0]: aliased})
                self.change(repository, "edit", {contracts.RUNNER[0]: aliased.replace("5", "6")})
                self.assertIsNone(contracts.redeclared(repository, before))
        # A name that an entry shares with the code is code.
        shared = text.replace('"scripts/b"', "WORKERS")
        self.git(repository, "checkout", "-q", "-B", "topic", base)
        before = self.change(repository, "share", {contracts.RUNNER[0]: shared})
        self.change(repository, "edit", {contracts.RUNNER[0]: shared.replace("WORKERS = 5", "WORKERS = 6")})
        self.assertIsNone(contracts.redeclared(repository, before))
        self.assertIsNone(contracts.redeclared(repository, "no-such-revision"))
        self.assertIsNone(contracts.redeclared(repository, None))

    def test_the_plan_command_runs_the_edited_entries_of_a_branch(self):
        script, text = contracts.RUNNER[0], SCRIPT.read_text()
        entry, imported = 'Suite("doctor", "tests/', "import argparse\n"
        self.assertEqual((text.count(entry), text.count(imported)), (1, 1))
        edited = text.replace(entry, entry + "moved/")
        suites = {suite.name: suite for job in contracts.JOBS for suite in job.suites}
        readers = {name for name, suite in suites.items() if contracts.affects(suite, script)}
        self.assertNotIn("doctor", readers)
        for change, topic, expected in (("entry", edited, readers | {"doctor"}),
                                        ("code", edited + "EXTRA = 1\n", set(suites))):
            repository = self.repository(change)
            self.change(repository, "root", {script: text})
            self.git(repository, "checkout", "-q", "-b", "topic")
            self.change(repository, "topic", {script: topic})
            # What main changed in the script meanwhile is not the branch's.
            self.git(repository, "checkout", "-q", "main")
            self.change(repository, "main", {script: text.replace(imported, imported + "MOVED = 1\n")})
            self.git(repository, "checkout", "-q", "topic")
            with self.subTest(change=change):
                result = subprocess.run([sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan",
                                         "--base", "main"], capture_output=True, text=True, check=True)
                self.assertEqual({unit[0] for job in json.loads(result.stdout) for unit in job["units"]}, expected)

    def test_a_preview_compares_head_with_its_merge_base(self):
        repository = self.diverged()
        self.git(repository, "checkout", "-q", "topic")
        # The script main changed is not the topic's; a rename is both paths.
        self.assertEqual(contracts.changed_paths(repository, contracts.merge_base(repository, "main")),
                         ["src/lib.rs", "src/new.rs", "src/old.rs"])
        self.assertIsNone(contracts.merge_base(repository, "no-such-revision"))
        self.assertIsNone(contracts.changed_paths(repository, "no-such-revision"))

    def test_the_plan_command_reports_its_selection(self):
        repository = self.diverged()
        self.git(repository, "checkout", "-q", "topic")
        # The real manifest over a repository it does not describe: a change to Rust selects
        # the suites that read src/**.rs; without a change to select by, every one is planned.
        result = subprocess.run([sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan",
                                 "--base", "main"], capture_output=True, text=True, check=True)
        names = {unit[0] for entry in json.loads(result.stdout) for unit in entry["units"]}
        self.assertIn("provider credential guard", names)
        self.assertNotIn("doctor", names)
        base = contracts.merge_base(repository, "main")
        self.assertRegex(result.stderr, rf"^Selected (\d+) suites since {base}: \1 of \d+ suites test or read one \(3 changed paths\)")
        whole = contracts.plan()
        command = [sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan"]
        result = subprocess.run(command, capture_output=True, text=True, check=True)
        self.assertEqual(json.loads(result.stdout), whole)
        # The workflow gets the first job's units, and the others as its matrix, each with the units as text.
        for arguments, jobs in (([], whole), (["--base", "main"], whole[:1])):
            result = subprocess.run([*command, "--outputs", *arguments], capture_output=True, text=True, check=True)
            units, more = (line.partition("=") for line in result.stdout.splitlines())
            self.assertEqual((units[0], more[0]), ("units", "more"))
            if not arguments:
                self.assertEqual(json.loads(units[2]), whole[0]["units"])
            self.assertEqual([(job["job"], json.loads(job["units"])) for job in json.loads(more[2])],
                             [(number, job["units"]) for number, job in enumerate(jobs[1:], 2)])

    def test_the_plan_names_the_suites_another_commit_affects(self):
        repository = self.diverged()
        plan = [sys.executable, "-I", "-B", str(SCRIPT), "--root", str(repository), "plan", "--base", "main"]
        # Main is checked out, and has nothing of its own to test.
        result = subprocess.run([*plan, "--head", "topic", "--names"], capture_output=True, text=True, check=True)
        named = json.loads(result.stdout)
        self.assertIn("provider credential guard", named["suites"])
        self.assertNotIn("doctor", named["suites"])
        durations = contracts.recorded_durations()
        self.assertEqual(named["seconds"], round(sum(contracts.total_seconds(suite, durations) for job in contracts.JOBS
                                                     for suite in job.suites if suite.name in named["suites"])))

    def test_the_plan_names_the_suites_with_tests_that_no_agents_session_can_run(self):
        repository = self.repository("persons")
        self.change(repository, "root", {"tests/one.py": "", "tests/two.py": "", "scripts/a": ""})
        self.git(repository, "checkout", "-q", "-b", "topic")
        self.change(repository, "skip", {
            "tests/one.py": f"self.assertIn('{contracts.PERSONS_SHELL}', refusal)\n",
            "tests/two.py": f"self.skipTest('needs a {contracts.PERSONS_SHELL}')\n"})
        self.git(repository, "checkout", "-q", "main")
        suites = [Suite("one", "tests/one.py"), Suite("two", "tests/two.py")]
        self.assertEqual(contracts.persons_suites(repository, suites, "topic"), ["two"])
        self.assertEqual(contracts.persons_suites(repository, suites, "main"), [])
        self.assertEqual(contracts.persons_suites(repository, [], "topic"), [])

    def test_a_skip_for_an_agents_authority_has_to_say_so(self):
        marked = f'@unittest.skipIf(any(n in os.environ for n in AUTHORITY), "needs a {contracts.PERSONS_SHELL}")\ndef test(): pass\n'
        for text, lines in ((marked, []), (marked.replace(contracts.PERSONS_SHELL, "terminal"), [1]),
                            ('\nself.skipTest("no CAGENTS_AGENT_AUTHORITY here")\n', [2]),
                            ('AUTHORITY = 1\nself.skipTest("no compiler")\n', []),
                            ('raise unittest.SkipTest("CAGENTS_AGENT_AUTHORITY")\n', [1])):
            with self.subTest(text=text):
                self.assertEqual(contracts.unmarked_skips(text), lines)

    def test_tests_kept_out_of_an_agents_session_do_not_look_passed(self):
        repository = self.repository("kept-out")
        skip = "    @unittest.skip({!r})\n    def test_{}(self): pass\n"
        self.change(repository, "root", {
            "tests/some.py": "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n"
                             + skip.format(f"in a {contracts.PERSONS_SHELL}", "b") + skip.format("no compiler", "c") + "unittest.main()\n",
            "tests/all.py": "import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n" + skip.format("no compiler", "c")
                            + "unittest.main()\n"})
        jobs = (Job("group", (Suite("some", "tests/some.py"), Suite("all", "tests/all.py"))),)
        for call in (lambda: contracts.run(repository, "group", jobs=jobs, verbose=False),
                     lambda: contracts.run_all(repository, jobs, (), verbose=False)):
            printed, errors = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(printed), contextlib.redirect_stderr(errors):
                self.assertEqual(call(), 0)
            self.assertRegex(printed.getvalue(), r"some \.\.\. NOT ALL RUN \(3 tests, 2 skipped, .*\)\nall \.\.\. ok \(2 tests, 1 skipped, ")
            self.assertEqual(errors.getvalue().count("Not run, so not passed: 1 of some. "), 1)

    def test_a_branchs_run_has_the_suites_it_affects_and_the_source_checks_that_load_its_change(self):
        repository = self.repository("branch")
        passing = "import unittest\nimport {}\nunittest.main()\n"
        files = {f"tests/{name}.py": passing.format(loads) for name, loads in
                 (("one", "os"), ("two", "os"), ("guard", "checked"), ("other", "os"))}
        self.change(repository, "root", {**files, "scripts/a": "", "scripts/b": "", "scripts/checked.py": ""})
        self.git(repository, "checkout", "-q", "-b", "topic")
        jobs = (Job("group", (Suite("one", "tests/one.py", sources=("scripts/a", "scripts/checked.py")),
                              Suite("two", "tests/two.py", sources=("scripts/b",)))),)
        with unittest.mock.patch.multiple(contracts, JOBS=jobs, SOURCE_FIXTURES=("tests/guard.py", "tests/other.py")), \
                unittest.mock.patch.object(contracts, "run", return_value=0) as run:
            for change, expected in (({"scripts/b": "changed"}, ["two"]),
                                     ({"scripts/checked.py": "x = 1\n"}, ["one", "two", "guard"])):
                with self.subTest(change=change), quiet():
                    run.reset_mock()
                    self.change(repository, "change", change)
                    self.assertEqual(contracts.run_since(repository, "main"), 0)
                    self.assertEqual([suite.name for call in run.call_args_list for job in call.kwargs["jobs"]
                                      for suite in job.suites], expected)
            with self.assertRaises(contracts.ContractError):
                contracts.run_since(repository, "no-such-revision")

    def test_a_branchs_run_has_the_suites_that_uncommitted_changes_affect(self):
        repository = self.repository("uncommitted")
        passing = "import unittest\nunittest.main()\n"
        names = ("one", "two", "three", "four", "scan", "guard")
        self.change(repository, "root", {**{f"tests/{name}.py": passing for name in names}, ".gitignore": "scripts/ignored\n",
                                         "scripts/a": "", "scripts/b": "", "scripts/c": ""})
        self.git(repository, "checkout", "-q", "-b", "topic")
        sources = {"one": ("scripts/a",), "two": ("scripts/b", "scripts/ignored"), "three": ("scripts/c",), "four": ("scripts/new",)}
        scan = Suite("scan", "tests/scan.py", scans=("scripts/logs/**", "src/**"))
        jobs = (Job("group", (*(Suite(name, f"tests/{name}.py", sources=paths) for name, paths in sources.items()), scan)),)
        with unittest.mock.patch.multiple(contracts, JOBS=jobs, SOURCE_FIXTURES=("tests/guard.py",)), \
                unittest.mock.patch.object(contracts, "run", return_value=0) as run:
            def selected():
                run.reset_mock()
                with quiet() as printed:
                    self.assertEqual(contracts.run_since(repository, "main"), 0)
                    said = printed()
                return [suite.name for call in run.call_args_list for job in call.kwargs["jobs"] for suite in job.suites], said

            # Before the first commit too, and whether or not it is staged.
            (repository / "scripts/a").write_text("edited")
            self.assertEqual(selected(), (["one"], "1 of 5 suites test or read it (1 changed path)\n"))
            self.git(repository, "add", "scripts/a")
            self.assertEqual(selected()[0], ["one"])
            self.change(repository, "first", {})
            (repository / "scripts/b").unlink()
            self.assertEqual(selected()[0], ["one", "two"])
            # One that is taken back is no change.
            (repository / "scripts/a").write_text("")
            (repository / "scripts/b").write_text("")
            (repository / "scripts/new").write_text("")
            (repository / "scripts/ignored").write_text("")
            (repository / "notes.txt").write_text("")
            self.assertEqual(selected()[0], ["four"])
            # Nor does a log run every suite where one only looks through its directory.
            for new in ("scripts/logs/out.txt", "src/new.rs"):
                (repository / new).parent.mkdir()
                (repository / new).write_text("")
                self.assertEqual(selected()[0], ["four"] if new.endswith(".txt") else ["four", "scan"])

    def test_an_uncommitted_entry_is_what_a_branchs_run_goes_by(self):
        repository, script = self.repository("uncommitted entry"), contracts.RUNNER[0]
        text = 'JOBS = (Job("group", (Suite("one", "tests/one.py"), Suite("two", "tests/two.py"))),)\n'
        base = self.change(repository, "root", {script: text})
        for edited, expected in ((text.replace("tests/two.py", "tests/second.py"), {"two"}), (text + "WORKERS = 5\n", None)):
            with self.subTest(edited=edited):
                (repository / script).write_text(edited)
                self.assertEqual(contracts.redeclared(repository, base, None), expected)
                self.assertEqual(contracts.redeclared(repository, base), frozenset())
        (repository / script).unlink()
        self.assertIsNone(contracts.redeclared(repository, base, None))

    def test_a_push_runs_what_changed_since_the_commit_that_last_passed(self):
        origin = self.repository("origin")
        passed = self.change(origin, "passed", {"src/lib.rs": "", "scripts/doctor": ""})
        self.change(origin, "landed", {"src/lib.rs": "changed"})
        self.change(origin, "landed too", {"docs/guide.md": "changed"})
        self.git(origin, "config", "uploadpack.allowAnySHA1InWant", "true")
        answers = self.root / "bin"
        answers.mkdir()
        gh = answers / "gh"
        command = [sys.executable, "-I", "-B", str(SCRIPT), "--root", "ROOT", "plan", "--since-passed"]
        for number, (answer, since) in enumerate(((f"echo {passed}", passed), ("true", None), ("echo refused >&2; exit 1", None),
                                                  (f"echo {'1' * 40}", None), ("echo main", None))):
            with self.subTest(answer=answer):
                # As a run checks it out, without the commit that passed.
                clone = self.root / f"clone {number}"
                self.git(self.root, "clone", "-q", "--depth=2", f"file://{origin}", str(clone))
                gh.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" > "{self.root}/asked"\n{answer}\n')
                gh.chmod(0o755)
                result = subprocess.run([str(clone) if part == "ROOT" else part for part in command], capture_output=True,
                                        text=True, check=True, env=os.environ | {"PATH": f"{answers}:{os.environ['PATH']}"})
                self.assertIn("/actions/workflows/script-contracts.yml/runs?branch=main&event=push&status=success&per_page=1",
                              (self.root / "asked").read_text())
                names = {unit[0] for job in json.loads(result.stdout) for unit in job["units"]}
                if since:
                    self.assertIn(f"suites since {since}: ", result.stderr)
                    self.assertIn("(2 changed paths)", result.stderr)
                    self.assertIn("provider credential guard", names)
                    self.assertNotIn("doctor", names)
                else:
                    self.assertIn("no change to select by, so every suite runs", result.stderr)
                    self.assertIn("doctor", names)


class ProtocolBase(GitTree):

    def test_a_push_requires_a_full_nonzero_object_name(self):
        repository = self.repository("push")
        before = self.commit(repository, "before")
        self.commit(repository, "after")
        self.assertEqual(contracts.protocol_base(repository, "push", before), before)
        for invalid in (None, "", "0" * 40, before[:12], before.upper(), before + "0"):
            with self.subTest(before=invalid):
                with self.assertRaisesRegex(contracts.ContractError, "trusted comparison base"):
                    contracts.protocol_base(repository, "push", invalid)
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
