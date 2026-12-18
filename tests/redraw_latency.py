#!/usr/bin/env python3
"""Exercise the real redraw shell runner with fake builds and no app launches."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60


class RedrawArtifacts(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="redraw-artifacts-", dir="/var/tmp")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.calls = self.root / "calls.jsonl"
        self.write(".cagents-fixture-root", "Fixture provider and app state stays below this root.\n")
        for name in ("run-redraw-latency", "build-ceditor-product", "cargo_artifacts.py"):
            self.write("scripts/" + name, (ROOT / "scripts" / name).read_text())
        self.write("tests/fixtures/lib/fixture-home.sh",
                   (ROOT / "tests/fixtures/lib/fixture-home.sh").read_text())
        self.write("fixtures/redraw-scheduling.schema.json", "{}\n")
        self.write(".cargo/config.toml", '[build]\ntarget = "x86_64-unknown-linux-gnu"\n')
        self.target = self.root / "configured target"
        self.products = self.target / "x86_64-unknown-linux-gnu/release"
        # These executable sentinels must never be launched, including cleanup.
        for name in ("cagents", "cagentsd", "cagents-ui"):
            self.write(f"configured target/release/{name}", "#!/bin/sh\nexit 88\n", executable=True)
        self.tool("cargo", """
if sys.argv[1] == 'metadata':
    print(json.dumps({'target_directory': str(root / 'configured target')}))
    sys.exit(0)
assert sys.argv[1] == 'build', sys.argv
name = sys.argv[sys.argv.index('--bin') + 1]
if os.environ.get('FAIL_BUILD') == name:
    print('mock build diagnostic', file=sys.stderr)
    sys.exit(101)
product = root / 'configured target/x86_64-unknown-linux-gnu/release' / name
product.parent.mkdir(parents=True, exist_ok=True)
product.write_text('#!' + sys.executable + '\\n' +
    'import json,os,pathlib,sys\\n' +
    'with pathlib.Path(os.environ["MOCK_CALLS"]).open("a") as f: f.write(json.dumps(["product",sys.argv])+"\\\\n")\\n' +
    'with pathlib.Path(os.environ["MOCK_ROOT"], "product-environment").open("a") as f: f.write(json.dumps(dict(os.environ))+"\\\\n")\\n')
product.chmod(0o755)
message = {'reason': 'compiler-artifact', 'target': {'name': name, 'kind': ['bin']},
           'executable': str(product)}
if os.environ.get('MISSING_ARTIFACT') != name:
    print(json.dumps(message))
if os.environ.get('AMBIGUOUS_ARTIFACT') == name:
    other = product.with_name('another-' + name)
    other.write_bytes(product.read_bytes())
    other.chmod(0o755)
    print(json.dumps(dict(message, executable=str(other))))
""")
        self.tool("git", """
if sys.argv[1] == 'rev-parse': print('fixture-revision')
""")
        # Record the exact UI argument, but never execute the product.
        self.tool("timeout", """
assert sys.argv[1:5] == ['--signal=TERM', '--kill-after=5s', '120s',
    str(root / 'configured target/x86_64-unknown-linux-gnu/release/cagents-ui')], sys.argv
with (root / 'ui-environment').open('a') as output:
    output.write(json.dumps(dict(os.environ)) + '\\n')
if os.environ.get('FAIL_UI_RUN') == os.environ['CAGENTS_LATENCY_RUN']:
    sys.exit(1)
Path(os.environ['CAGENTS_LATENCY_OUTPUT']).write_text('{}\\n')
""")
        # jq is outside the artifact-routing contract; no performance acceptance
        # is inferred from these synthetic workload files.
        self.tool("jq", """
if sys.argv[1:3] == ['-er', '.target_directory']:
    print(json.load(sys.stdin)['target_directory'])
elif sys.argv[1] != '-e': print('{}')
with (root / 'jq-homes').open('a') as output:
    output.write(os.environ['HOME'] + '\\n')
""")
        self.environment = os.environ.copy()
        self.environment.pop("CARGO_BUILD_TARGET", None)
        self.environment.update(
            PATH=str(self.root / "tools") + os.pathsep + os.environ["PATH"],
            MOCK_ROOT=str(self.root), MOCK_CALLS=str(self.calls),
            XDG_RUNTIME_DIR=str(self.root / "desktop-runtime"),
            HOME=str(self.root / "home"),
        )

    def write(self, relative, text, executable=False):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        if executable:
            path.chmod(0o755)

    def tool(self, name, body):
        self.write("tools/" + name, f"#!{sys.executable}\n" + """
import json,os,sys
from pathlib import Path
root = Path(os.environ['MOCK_ROOT'])
with Path(os.environ['MOCK_CALLS']).open('a') as output:
    output.write(json.dumps([Path(sys.argv[0]).name, sys.argv[1:]]) + '\\n')
""" + body, executable=True)

    def run_runner(self, **overrides):
        return subprocess.run(
            ["sh", str(self.root / "scripts/run-redraw-latency"), str(self.root / "output")],
            cwd=self.root.parent, env=self.environment | overrides,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def recorded(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def builds(self):
        return [args for tool, args in self.recorded() if tool == "cargo" and args[0] == "build"]

    def environments(self, name):
        return [json.loads(line) for line in (self.root / name).read_text().splitlines()]

    def assert_in_sandbox(self, environment, run, shims=None):
        run_directory = Path(environment["HOME"]).parent
        self.assertEqual(run_directory.name, str(run))
        self.assertNotEqual(environment["HOME"], self.environment["HOME"])
        for key, name in (("XDG_RUNTIME_DIR", "runtime"), ("XDG_CONFIG_HOME", "config"),
                          ("XDG_DATA_HOME", "data"), ("XDG_CACHE_HOME", "cache"),
                          ("XDG_STATE_HOME", "state")):
            self.assertEqual(environment[key], str(run_directory / name))
        if shims:
            self.assertNotIn(str(shims), environment["PATH"].split(os.pathsep))
        return run_directory.parent

    def test_config_target_paths_and_matched_isolated_lanes(self):
        result = self.run_runner()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        expected = []
        for name, selection in (
                ("cagents", ["--no-default-features", "-p", "cagents-cli", "--features", "development"]),
                ("cagentsd", ["--no-default-features", "-p", "cagents-host", "--features", "development"]),
                ("cagents-ui", ["--no-default-features", "-p", "cagents-ui",
                                "--features", "development,latency-harness"])):
            expected.append(["build", "--locked", "--release", *selection, "--bin", name,
                             "--message-format=json-render-diagnostics"])
        self.assertEqual(self.builds(), expected)
        calls = self.recorded()
        self.assertFalse(any(tool == "cargo" and args[0] == "metadata" for tool, args in calls))
        self.assertEqual(sum(tool == "timeout" for tool, _ in calls), 5)
        cleanups = [args for tool, args in calls if tool == "product"]
        self.assertEqual(cleanups, [[str(self.products / "cagents"), "daemon", "stop-for-rebuild",
                                     "--including-subagents"]] * 5)

    def test_the_sandbox_reaches_the_product_without_mise_shims(self):
        shims = self.root / "data/mise/shims"
        shims.mkdir(parents=True)
        result = self.run_runner(PATH=f"{shims}:{self.environment['PATH']}")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        interfaces = self.environments("ui-environment")
        stops = self.environments("product-environment")
        self.assertEqual(len(interfaces), 5)
        self.assertEqual(len(stops), 5)
        bases = set()
        for run, (interface, stop) in enumerate(zip(interfaces, stops), 1):
            bases.add(self.assert_in_sandbox(interface, run, shims))
            # The stop is of this run's daemon: outside the sandbox it would reach the caller's.
            self.assert_in_sandbox(stop, run, shims)
        self.assertEqual(len(bases), 1)
        # Its own tools keep the caller's HOME, where a shim works.
        homes = set((self.root / "jq-homes").read_text().splitlines())
        self.assertEqual(homes, {self.environment["HOME"]})

    def test_a_failed_run_stops_the_daemon_in_its_own_sandbox(self):
        result = self.run_runner(FAIL_UI_RUN="3")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        stops = self.environments("product-environment")
        # Two finished runs stopped theirs; the cleanup stops the third's.
        self.assertEqual(len(stops), 3)
        self.assert_in_sandbox(stops[-1], 3)

    def test_each_build_failure_preserves_status_and_stops_before_launch(self):
        for index, name in enumerate(("cagents", "cagentsd", "cagents-ui"), 1):
            with self.subTest(name=name):
                self.calls.unlink(missing_ok=True)
                shutil.rmtree(self.root / "output", ignore_errors=True)
                result = self.run_runner(FAIL_BUILD=name)
                self.assertEqual(result.returncode, 101, result.stdout + result.stderr)
                self.assertIn("mock build diagnostic", result.stderr)
                self.assertEqual(len(self.builds()), index)
                self.assertFalse(any(tool in ("timeout", "product") for tool, _ in self.recorded()))

    def test_missing_or_ambiguous_artifact_rejects_before_launch(self):
        for variable in ("MISSING_ARTIFACT", "AMBIGUOUS_ARTIFACT"):
            for index, name in enumerate(("cagents", "cagentsd", "cagents-ui"), 1):
                with self.subTest(variable=variable, name=name):
                    self.calls.unlink(missing_ok=True)
                    shutil.rmtree(self.root / "output", ignore_errors=True)
                    result = self.run_runner(**{variable: name})
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("exactly one executable", result.stderr)
                    self.assertEqual(len(self.builds()), index)
                    self.assertFalse(any(tool in ("timeout", "product") for tool, _ in self.recorded()))


if __name__ == "__main__":
    unittest.main()
