#!/usr/bin/python3
"""Exercise the watcher against real disposable Git history, with no Rust builds or API writes."""
import contextlib
import fcntl
import io
import json
import os
import re
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SOURCE = ROOT / "scripts/main-build-sentinel"
sentinel = script_loader.load_script("sentinel", SOURCE)


class SentinelTests(unittest.TestCase):
    # What the issue puts before the UI lane's command, to run it as it ran.
    UI_TEST_SETTINGS = f"RUST_TEST_THREADS=8 RUST_MIN_STACK={sentinel.lane_manifest.WINDOW_STACK}"

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="sentinel-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.origin = self.root / "origin"
        self.repo = self.root / "repository"
        self.state = self.root / "state"
        self.calls = self.root / "calls"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.command("git", "init", "-q", "-b", "main", str(self.origin))
        self.command("git", "-C", str(self.origin), "config", "user.email", "fixture@example.invalid")
        self.command("git", "-C", str(self.origin), "config", "user.name", "Fixture")
        scripts = self.origin / "scripts"
        scripts.mkdir()
        gate = scripts / "cargo-gate"
        gate.write_text('''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
if sys.argv[1] == 'test':
    assert sys.argv[2:5] == ['--locked', '--all-targets', '--no-fail-fast'], sys.argv
    selection = sys.argv[5:]
    lane = next(name for name, value in json.loads(os.environ['SENTINEL_TEST_LANES']).items()
                if value == selection)
    sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
    with open(os.environ['SENTINEL_TESTS'], 'a') as out:
        out.write(json.dumps([sha, lane, os.environ.get('CAGENTS_BUILD_REMOTE'),
                              os.environ.get('RUST_TEST_THREADS'),
                              os.environ.get('RUST_MIN_STACK'),
                              os.environ.get('CAGENTS_TEST_FIXTURE')]) + '\\n')
    if os.environ.get('CAGENTS_BUILD_YIELD') == '1' and os.environ.get('SENTINEL_YIELD_TEST') == lane:
        sys.exit(124)
    if Path('litter-' + lane).exists():
        Path('left-by-a-test').write_text('')
    if Path('refused-' + lane).exists():
        print('build-disk-guard: not enough space')
        sys.exit(2)
    failures = {}
    fixture_root_file = Path('fixture-root-' + lane)
    if fixture_root_file.exists():
        root = Path(fixture_root_file.read_text().strip())
        new_marker_file = Path('create-git-marker-' + lane)
        if new_marker_file.exists():
            Path(new_marker_file.read_text().strip()).mkdir(exist_ok=True)
        # Model validate_root's outermost-marker walk within the disposable tree.
        # An enclosing checkout on the runner must not change the fake refusal.
        fixture_tree = Path(os.environ['SENTINEL_TESTS']).parent
        ancestors = [path for path in reversed(root.parents) if path.is_relative_to(fixture_tree)]
        for ancestor in [*ancestors, root]:
            marker = ancestor / '.git'
            try:
                marker.lstat()
            except FileNotFoundError:
                continue
            refusal = (f'unsafe test fixture root {root}: enclosing Git marker {marker} exists; '
                       'set TMPDIR to an existing writable directory outside account HOME, '
                       'inherited HOME/CODEX_HOME, and Git checkouts, with no symlink components')
            failures['fixture_test'] = ('called `Result::unwrap()` on an `Err` value: '
                                        f'Custom {{ kind: Other, error: "{refusal}" }}')
            break
    if Path('failing-' + lane).exists():
        failures['lane_breaks'] = 'the reason it broke'
    print('     Running unittests src/lib.rs')
    print(f'running {400 + len(failures)} tests')
    for index in range(400):
        print(f'test passing_number_{index} ... ok')
    if failures:
        for name in failures:
            print(f'test {name} ... FAILED')
        print('')
        print('failures:')
        for name, error in failures.items():
            print('')
            print(f'---- {name} stdout ----')
            print('')
            print(f"thread '{name}' ({os.getpid()}) panicked at src/lib.rs:1:1:")
            print(error)
        print('')
        print('')
        print('failures:')
        for name in failures:
            print(f'    {name}')
        print('')
        print(f'test result: FAILED. 400 passed; {len(failures)} failed; '
              '0 ignored; 0 measured; 0 filtered out; finished in 0.00s')
        print('error: test failed, to rerun pass `--lib`')
        print('     Running tests/later.rs')
        for index in range(400):
            print(f'test later_number_{index} ... ok')
        print('error: 1 target failed:')
        print('    `--lib`')
        sys.exit(101)
    sys.exit(0)
assert sys.argv[-2:] == ['--message-format', 'json'], sys.argv
arguments = sys.argv[sys.argv.index('--no-default-features') + 1:-2]
targets = json.loads(os.environ['SENTINEL_LANE_TARGETS'])
lane = next(name for name, value in json.loads(os.environ['SENTINEL_LANES']).items()
            if arguments == [*targets.get(name, ['--all-targets']), *value])
sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
with open(os.environ['SENTINEL_CALLS'], 'a') as out:
    out.write(json.dumps([sha, lane, sys.argv[1:], os.environ.get('CAGENTS_BUILD_REMOTE')]) + '\\n')
if os.environ.get('SENTINEL_DEFER_CHECK') == lane or (
        os.environ.get('CAGENTS_BUILD_YIELD') == '1' and os.environ.get('SENTINEL_YIELD_CHECK') == lane):
    sys.exit(124)
stopped, _, how = os.environ.get('SENTINEL_STOP_CHECK', '').partition(':')
if stopped == lane:
    # A refusal by its status, or a kill by its signal, with another reason each time.
    print(f'build-disk-guard: refusing to build: {os.getpid()} KiB free', file=sys.stderr, flush=True)
    if how.startswith('-'):
        os.kill(os.getpid(), -int(how))
    sys.exit(int(how))
def diagnostic(package_id, level, text):
    print(json.dumps({'reason': 'compiler-message', 'package_id': package_id,
                      'message': {'level': level, 'message': text,
                                  'rendered': f'{level}: {text}\\n'}}))
print('Checking cagents', file=sys.stderr)
# A line on standard output that is not one of Cargo's messages is logged as is.
print(json.dumps({'note': 'not from Cargo'}))
print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': 'cagents'}}))
# Vendored path dependencies print warnings in every lane; they never count.
diagnostic('path+file:///src/vendor/libcosmic#1.0.0', 'warning', 'vendored unused import')
diagnostic('path+file:///src/vendor/iced-core#iced_core@0.14.0', 'warning', 'vendored dead code')
if Path('warning-' + lane).exists():
    diagnostic('path+file:///src/crates/cagents-ui#0.1.3', 'warning', 'function `lane_only` is never used')
    # Once for the library and once for its tests, as Cargo reports it.
    diagnostic('path+file:///src#cagents@0.1.3', 'warning', 'unused import: `Lane`')
    diagnostic('path+file:///src#cagents@0.1.3', 'warning', 'unused import: `Lane`')
if Path('broken-' + lane).exists():
    diagnostic('path+file:///src#cagents@0.1.3', 'error', 'deliberately incompatible merge')
    sys.exit(101)
''')
        gate.chmod(0o755)
        (self.origin / "Cargo.toml").write_text(
            '[workspace]\nmembers = [".", "crates/*"]\n\n[package]\nname = "cagents"\n')
        # Every package a lane selects, so none is left out as an older
        # commit's missing package would be.
        for package in ("cagents-ui", "cagents-ui-accounts", "cagents-ui-composer", "cagents-ui-kit",
                        "cagents-cli", "cagents-host", "ghostty-vt", "cagents-chat-host",
                        "cagents-terminal-host", "cagents-terminal-client", "cagents-work-client", "cagents-os",
                        "cagents-ids", "cagents-install", "cagents-repository", "cagents-ui-terminal", "cagents-dictate",
                        "cagents-browser", "ceditor", "cagents-ui-settings", "cagents-ui-transcript",
                        "cagents-git-watch", "cagents-source-control", "cagents-stage", "cagents-conversation-history",
                        "cagents-fixture-workspace", "cagents-window-store", "cagents-browser-import",
                        "cagents-iced-contracts", "cagents-cosmic-text-contracts", "cagents-mobile-api",
                        "cagents-window-keeper",
                        "ghostty-vt-sys", "iced_wgpu"):
            manifest = self.origin / "crates" / package / "Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(f'[package]\nname = "{package}"\n')
        self.first = self.commit("baseline")
        self.command("git", "clone", "-q", str(self.origin), str(self.repo))
        gh = self.bin / "gh"
        gh.write_text('''#!/usr/bin/python3
import json, os, re, sys
from urllib.parse import parse_qs, urlsplit
arguments = sys.argv[1:]
comments = os.environ['SENTINEL_CALLS'] + '.comments'
cut = os.environ.get('SENTINEL_CUT_SHORT') and 'GET' not in arguments
def record(*call):
    with open(os.environ['SENTINEL_CALLS'], 'a') as out:
        out.write(json.dumps(call) + '\\n')
def answer(status, body, **headers):
    print(f'HTTP/2.0 {status} Said', *(f"{name.replace('_', '-')}: {value}" for name, value in headers.items()), '', json.dumps(body)[:5 if cut else None], sep='\\r\\n')
    sys.exit(0 if status < 300 and not cut else 1)
if arguments[:3] == ['api', '--include', '--allow-escape-sequences']:
    # Recorded by what it does to an issue, as ['issue', 'comment', '42', '--body', ...].
    method, path = arguments[arguments.index('--method') + 1], arguments[-1]
    fields = json.load(sys.stdin) if '--input' in arguments else {}
    where = re.fullmatch('repos/fixture/repository/issues(?:/([0-9]+))?(/comments)?', path)
    if method == 'GET' and urlsplit(path).path == 'search/issues':
        does = 'list'
        record('issue', does, *parse_qs(urlsplit(path).query)['q'])
    elif method == 'GET' and re.fullmatch('repos/fixture/repository/issues/42/comments', urlsplit(path).path):
        since = parse_qs(urlsplit(path).query)['since'][0]
        record('comments since', since)
        posted = map(json.loads, open(comments)) if os.path.exists(comments) else ()
        answer(200, [{'body': said} for at, said in posted if at >= since])
    elif method == 'POST' and where and where[2]:
        does = 'comment'
        record('issue', does, where[1], '--body', fields['body'])
        if at := os.environ.get('SENTINEL_COMMENT_POSTED'):
            with open(comments, 'a') as out:
                out.write(json.dumps([at, fields['body']]) + '\\n')
            if not cut:
                sys.exit(1)
    elif method == 'POST' and where and not where[1]:
        does = 'create'
        record('issue', does, '--title', fields['title'], '--body', fields['body'])
    elif method == 'PATCH' and where and where[1]:
        does = 'edit'
        if 'body' in fields:
            record('issue', 'edit', where[1], '--body', fields['body'])
        if 'state' in fields:
            record('issue', {'open': 'reopen', 'closed': 'close'}[fields['state']], where[1])
    else:
        sys.exit(f'no such request: {method} {path}')
    if os.environ.get('SENTINEL_COMMENT_FAIL') and does == 'comment':
        sys.exit(1)
    if limit := os.environ.get('SENTINEL_RATE_LIMIT'):
        answer(403, {'message': 'API rate limit exceeded'}, **json.loads(limit))
    answer(201 if method == 'POST' else 200, {'items': []} if does == 'list' else {'number': 42})
record(*arguments)
# What a busy day leaves of the quota that `gh issue` spends.
if arguments[0] == 'issue':
    sys.exit('GraphQL: API rate limit already exceeded')
if arguments == ['api', 'rate_limit']:
    print(json.dumps({'resources': {'core': {'remaining': 4000, 'reset': 1}, 'graphql': {'remaining': 0, 'reset': 9999999999}}}))
if arguments[:2] == ['workflow', 'run'] and os.environ.get('SENTINEL_QUALIFY_FAIL'):
    print('HTTP 502: Bad Gateway', file=sys.stderr)
    sys.exit(1)
''')
        gh.chmod(0o755)
        # Records each start of the prebuild service with how many lanes were
        # tested by then; the host's own manager is never asked.
        systemctl = self.bin / "systemctl"
        systemctl.write_text('''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
tests = Path(os.environ['SENTINEL_TESTS'])
with open(os.environ['SENTINEL_SYSTEMCTL'], 'a') as out:
    out.write(json.dumps([sys.argv[1:], len(tests.read_text().splitlines()) if tests.exists() else 0]) + '\\n')
''')
        systemctl.chmod(0o755)
        self.environment = patch.dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}",
                                      SENTINEL_SYSTEMCTL=str(self.root / "systemctl"),
                                      SENTINEL_CALLS=str(self.calls),
                                      SENTINEL_LANES=json.dumps(sentinel.LANES),
                                      SENTINEL_LANE_TARGETS=json.dumps(sentinel.LANE_TARGETS),
                                      SENTINEL_TESTS=str(self.root / "tests"),
                                      SENTINEL_TEST_LANES=json.dumps(sentinel.TEST_LANES))
        self.environment.start()
        self.addCleanup(self.environment.stop)
        # Records each start of the build directory's pruner; none of the
        # host's own build output is ever searched.
        self.prunes = self.root / "prunes"
        pruner = self.bin / "prune-build-dirs"
        pruner.write_text(f'''#!/usr/bin/python3
import json, os, sys
with open({str(self.prunes)!r}, 'a') as out:
    out.write(json.dumps([sys.argv[1:], os.environ.get('CAGENTS_BUILD_PRUNE_ROOTS')]) + '\\n')
''')
        pruner.chmod(0o755)
        # Never the host's own bundles.
        prebuilt = patch.object(sentinel, "PREBUILD_STORE", self.root / "no-bundles")
        prebuilt.start()
        self.addCleanup(prebuilt.stop)
        # What GitHub says of its own runs, which most ticks here hear nothing of.
        self.github_runs = {}
        # GitHub has a run on each commit. The host tests every lane itself,
        # but where a test gives some of them to GitHub.
        self.rust_runs = None
        self.on_github = [self.first]
        rust = patch.object(sentinel.github_runs, "rust", side_effect=self.rust)
        rust.start()
        self.addCleanup(rust.stop)
        on_github = patch.object(sentinel, "GITHUB_LANES", ())
        on_github.start()
        self.addCleanup(on_github.stop)
        reading = patch.object(sentinel.github_runs, "read", side_effect=lambda *_: self.github_runs)
        self.reading = reading.start()
        self.addCleanup(reading.stop)
        self.pruner = patch.object(sentinel, "PRUNER", pruner)
        self.pruner.start()
        self.addCleanup(self.pruner.stop)
        self.now = 2000

    def command(self, *args):
        return subprocess.check_output(args, text=True, stderr=subprocess.PIPE).strip()

    def rust(self, *_):
        if self.rust_runs is not None:
            return self.rust_runs
        if self.origin.exists():
            self.on_github = self.command("git", "-C", str(self.origin), "rev-list", "main").splitlines()
        return {sha: {"number": 1, "result": "running"} for sha in self.on_github}

    def commit(self, message, broken=None, warning=None):
        if broken:
            (self.origin / f"broken-{broken}").touch()
        if warning:
            (self.origin / f"warning-{warning}").touch()
        self.command("git", "-C", str(self.origin), "add", ".")
        self.command("git", "-C", str(self.origin), "commit", "-q", "--allow-empty", "-m", message)
        return self.command("git", "-C", str(self.origin), "rev-parse", "HEAD")

    def tick(self):
        with patch.object(sentinel.time, "time", side_effect=lambda: self.now):
            sentinel.tick(self.repo, self.state, "fixture/repository")

    def slow_test_lanes(self):
        run = subprocess.run

        def run_lane(args, *parameters, **options):
            result = run(args, *parameters, **options)
            if Path(args[0]).name == "cargo-gate" and args[1] == "test":
                self.now += sentinel.MAIN_FETCH_INTERVAL
            return result

        return patch.object(sentinel.subprocess, "run", side_effect=run_lane)

    def recorded(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def enable_macos(self):
        """Commits the Darwin check tasks and stubs them: a lane fails or warns
        while the checked commit has a broken- or warning- file named for it.
        Returns a tick that runs them."""
        (self.origin / "scripts/check-macos").touch()
        self.commit("macOS tasks available")
        mise = self.bin / "mise"
        mise.write_text('''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
assert sys.argv[1:4] == ['run', '--output', 'interleave'], sys.argv
task = sys.argv[4]
assert task in (
    'check:macos:cli', 'check:macos:host', 'check:macos:ui'
), sys.argv
targets = sys.argv[5:]
assert targets in (['--', '--lib', '--bins', '--message-format', 'json'],
                   ['--', '--all-targets', '--message-format', 'json']), sys.argv
assert Path.cwd() == Path(os.environ['SENTINEL_WORKTREE'])
sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
lane = task.removeprefix('check:').replace(':', '-') + ('-tests' if '--all-targets' in targets else '')
with open(os.environ['SENTINEL_CALLS'], 'a') as out:
    out.write(json.dumps([sha, lane, sys.argv[1:], os.environ.get('CAGENTS_BUILD_REMOTE')]) + '\\n')
if Path('broken-' + lane).exists():
    print(json.dumps({'reason': 'compiler-message', 'package_id': 'path+file:///src#cagents@0.1.3',
                      'message': {'level': 'error', 'message': 'Apple Silicon type error',
                                  'rendered': 'error: Apple Silicon type error\\n'}}))
    sys.exit(101)
if Path('warning-' + lane).exists():
    print(json.dumps({'reason': 'compiler-message', 'package_id': 'path+file:///src#cagents@0.1.3',
                      'message': {'level': 'warning', 'message': 'unused on Apple Silicon',
                                  'rendered': 'warning: unused on Apple Silicon\\n'}}))
''')
        mise.chmod(0o755)

        def tick():
            with patch.dict(os.environ, SENTINEL_WORKTREE=str(self.repo / ".worktrees/main-build-sentinel")):
                self.now += 120
                self.tick()

        return tick

    def test_macos_checks_report_a_test_compile_failure_and_bisect_from_a_verified_baseline(self):
        self.tick()
        # A state from before the sentinel named its Darwin lanes says only
        # that all of them ran: the three shipped lanes, not the test lanes.
        state_path = self.state / "state.json"
        state = json.loads(state_path.read_text())
        self.assertEqual(state["last_good"], self.first)
        self.assertFalse(state.get("last_good_macos"))
        state["last_good_macos"] = True
        state_path.write_text(json.dumps(state))

        tick = self.enable_macos()
        (self.origin / "broken-macos-ui-tests").touch()
        broken = self.commit("Apple Silicon compile failure", broken="macos-ui")
        tick()
        macos = [entry for entry in self.recorded() if entry[0] == broken and entry[1].startswith("macos-")]
        self.assertEqual([(lane, remote) for _, lane, _, remote in macos],
                         [(lane, "fw16") for lane in ("macos-cli", "macos-host", "macos-ui", "macos-cli-tests",
                                                      "macos-host-tests", "macos-ui-tests")])
        body = (self.state / "issue.md").read_text()
        self.assertIn("macos-ui: exit 101", body)
        self.assertIn("macos-ui-tests: exit 101", body)
        self.assertIn("Apple Silicon type error", body)
        self.assertTrue(any(entry[:4] == ["issue", "create", "--title", sentinel.TITLE]
                            for entry in self.recorded()))
        # Only the lane the baseline passed is bisected.
        comments = [entry[4] for entry in self.recorded() if entry[:2] == ["issue", "comment"]]
        self.assertEqual(len(comments), 1)
        self.assertIn(f"- `{broken}` (Apple Silicon compile failure): macos-ui\n", comments[0])
        self.assertNotIn("macos-ui-tests", comments[0])
        self.assertEqual(json.loads(state_path.read_text())["compiled"], self.first)

        (self.origin / "broken-macos-ui").unlink()
        (self.origin / "broken-macos-ui-tests").unlink()
        fixed = self.commit("restore macOS compatibility")
        tick()
        state = json.loads(state_path.read_text())
        self.assertEqual(state["last_good"], fixed)
        self.assertEqual(state["last_good_macos"], list(sentinel.MACOS_CHECKS))
        self.commit("compatible merge")
        regression = self.commit("warn on macOS", warning="macos-ui-tests")
        self.commit("later merge")
        tick()
        body = (self.state / "issue.md").read_text()
        self.assertIn("macos-ui-tests: exit 0, 1 warning", body)
        self.assertIn("unused on Apple Silicon", body)
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"]
                            and f"- `{regression}` (warn on macOS): macos-ui-tests" in entry[4]
                            for entry in self.recorded()))

        # Darwin test code alone holds back nothing that waits for a compiled
        # commit, though the commit still fails.
        (self.origin / "warning-macos-ui-tests").unlink()
        test_only = self.commit("break a macOS test", broken="macos-host-tests")
        tick()
        state = json.loads(state_path.read_text())
        self.assertEqual(state["checked"], test_only)
        self.assertEqual(state["compiled"], test_only)
        self.assertNotEqual(state["last_good"], test_only)
        self.assertIn("macos-host-tests: exit 101", (self.state / "issue.md").read_text())

    def test_a_shipped_darwin_break_is_shown_and_bisected_once_for_both_its_lanes(self):
        self.tick()
        tick = self.enable_macos()
        tick()
        state_path = self.state / "state.json"
        self.assertEqual(json.loads(state_path.read_text())["last_good_macos"], list(sentinel.MACOS_CHECKS))
        compatible = self.commit("compatible merge")
        (self.origin / "broken-macos-cli-tests").touch()
        broken = self.commit("break shipped macOS code", broken="macos-cli")
        self.commit("later merge")
        tick()
        body = (self.state / "issue.md").read_text()
        self.assertIn("macos-cli diagnostics (tail", body)
        self.assertIn("\nmacos-cli-tests fails with macos-cli; complete log on fw16 at `", body)
        self.assertNotIn("macos-cli-tests diagnostics", body)
        # The search checks the shipped lane alone.
        searched = [entry[1] for entry in self.recorded()
                    if entry[0] in (compatible, broken) and entry[1].startswith("macos-")]
        self.assertEqual(searched, ["macos-cli", "macos-cli"])
        comments = [entry[4] for entry in self.recorded() if entry[:2] == ["issue", "comment"]]
        self.assertEqual(len(comments), 1)
        self.assertIn(f"- `{broken}` (break shipped macOS code): macos-cli\n", comments[0])
        self.assertIn("Not searched apart from the shipped lane that also fails: macos-cli-tests.", comments[0])

    def test_a_tests_lane_break_beside_a_shipped_warning_is_bisected_on_its_own(self):
        self.tick()
        tick = self.enable_macos()
        tick()
        compatible = self.commit("compatible merge")
        (self.origin / "warning-macos-cli").touch()
        broken = self.commit("warn and break a macOS test", broken="macos-cli-tests")
        self.commit("later merge")
        tick()
        searched = [entry[1] for entry in self.recorded()
                    if entry[0] in (compatible, broken) and entry[1].startswith("macos-")]
        self.assertEqual(sorted(searched), ["macos-cli", "macos-cli", "macos-cli-tests", "macos-cli-tests"])
        comments = [entry[4] for entry in self.recorded() if entry[:2] == ["issue", "comment"]]
        self.assertEqual(len(comments), 1)
        self.assertIn(f"- `{broken}` (warn and break a macOS test): macos-cli, macos-cli-tests\n", comments[0])
        self.assertNotIn("Not searched apart", comments[0])

    def test_a_non_rust_commit_inherits_only_the_darwin_lanes_its_baseline_passed(self):
        self.tick()
        state_path = self.state / "state.json"
        notes = self.origin / "docs/notes.md"
        notes.parent.mkdir(parents=True, exist_ok=True)
        shipped = ["macos-cli", "macos-host", "macos-ui"]
        for saved, inherited in ((True, shipped), (["macos-cli", "macos-cli-tests"], ["macos-cli", "macos-cli-tests"]),
                                 (None, [])):
            with self.subTest(saved=saved):
                state = json.loads(state_path.read_text())
                if saved is None:
                    state.pop("last_good_macos", None)
                else:
                    state["last_good_macos"] = saved
                state_path.write_text(json.dumps(state))
                notes.write_text(f"{saved}\n")
                docs = self.commit(f"docs after {saved}")
                self.now += 120
                with patch.object(sentinel, "check_commit", side_effect=AssertionError("should skip Rust checks")):
                    self.tick()
                state = json.loads(state_path.read_text())
                self.assertEqual(state["last_good"], docs)
                self.assertEqual(state["last_good_macos"], inherited)

    def report_body(self, statuses, logs, warnings=None):
        """The issue body report writes for the first commit, given each
        lane's status and its log (or warnings log, for a lane that warned)."""
        directory = self.state / "logs"
        directory.mkdir(parents=True, exist_ok=True)
        for name in directory.iterdir():
            name.unlink()
        for name, text in logs.items():
            (directory / f"{self.first}-{name}.log").write_text(text)
        bodies = []

        def github(path, state, method, where, /, **fields):
            if method == "GET":
                self.assertIn("author%3A%40me", where)
                return {"items": []}
            self.assertEqual((method, where), ("POST", "issues"))
            bodies.append(fields["body"])
            return {"number": 42}

        state = {"github_repository": "o/r",
                 "pending": {"sha": self.first, "lanes": statuses, "warnings": warnings or {}}}
        with patch.object(sentinel, "github", github):
            sentinel.report(self.origin, self.state, state)
        body, = bodies
        return body

    @staticmethod
    def shown_tail(body, lane):
        return body.split(f"\n{lane} diagnostics (tail", 1)[1].split("```text\n", 1)[1].split("\n```\n", 1)[0]

    def test_an_issue_body_with_every_lane_failing_stays_under_githubs_limit(self):
        # Little enough that every lane's longest excerpt doesn't fit.
        limit = patch.object(sentinel, "ISSUE_BODY_LIMIT", 28_000)
        limit.start()
        self.addCleanup(limit.stop)
        long = {lane: f"error: {lane} ```fenced```\n" * 2000 for lane in sentinel.CHECKS}
        failing = dict.fromkeys(sentinel.CHECKS, 101) | {sentinel.ISOLATION: 1}
        shipped_pass = failing | dict.fromkeys(sentinel.MACOS_TEST_LANES.values(), 0)
        for statuses in (failing, shipped_pass):
            with self.subTest(failing=[lane for lane, status in statuses.items() if status]):
                body = self.report_body(statuses, long)
                self.assertLessEqual(len(body), sentinel.ISSUE_BODY_LIMIT)
                for lane, status in statuses.items():
                    if not status:
                        self.assertNotIn(f"\n{lane} diagnostics", body)
                    elif statuses.get(sentinel.MACOS_TEST_LANES.get(lane)):
                        self.assertIn(f"\n{lane} fails with {sentinel.MACOS_TEST_LANES[lane]}; complete log", body)
                        self.assertNotIn(f"\n{lane} diagnostics", body)
                    else:
                        # Every other failing lane shows part of its own log.
                        self.assertIn(f"error: {lane} '''fenced'''", self.shown_tail(body, lane))
                self.assertNotIn("```fenced", body)

        # Short logs leave the room they don't use to the long ones.
        shown = [lane for lane in sentinel.CHECKS if lane not in sentinel.MACOS_TEST_LANES]
        short = shown[:len(shown) // 2]
        logs = {lane: f"error: {lane}\n" if lane in short else long[lane] for lane in sentinel.CHECKS}
        body = self.report_body(failing, logs)
        self.assertLessEqual(len(body), sentinel.ISSUE_BODY_LIMIT)
        even = sentinel.ISSUE_BODY_LIMIT // len(shown)
        for lane in shown:
            tail = self.shown_tail(body, lane)
            if lane in short:
                self.assertEqual(tail, f"error: {lane}\n")
            else:
                self.assertGreater(len(tail), even)
                self.assertEqual(len(tail), sentinel.DIAGNOSTICS_TAIL)

    def test_a_tests_lane_break_beside_a_shipped_warning_is_shown_on_its_own(self):
        statuses = {"macos-cli": 0, "macos-cli-tests": 101}
        body = self.report_body(statuses, {"macos-cli-warnings": "warning: unused on Apple Silicon\n",
                                           "macos-cli-tests": "error: Apple Silicon test error\n"},
                                warnings={"macos-cli": 1})
        self.assertNotIn("fails with", body)
        self.assertIn("warning: unused on Apple Silicon", self.shown_tail(body, "macos-cli"))
        self.assertIn("error: Apple Silicon test error", self.shown_tail(body, "macos-cli-tests"))

    def test_every_lane_of_the_newest_commit_without_noop_rebuilds(self):
        self.tick()
        self.commit("merge one")
        third = self.commit("merge two")
        self.now += 120
        self.tick()
        self.now += 120
        self.tick()
        records = self.recorded()
        # A passing tip vouches for the commits before it.
        self.assertEqual([(entry[0], entry[1]) for entry in records],
                         [(sha, lane) for sha in (self.first, third) for lane in sentinel.LANES])
        for entry in records:
            targets = sentinel.LANE_TARGETS.get(entry[1], ['--all-targets'])
            self.assertEqual(entry[2][:3 + len(targets)],
                             ['clippy', '--locked', '--no-default-features', *targets])
            self.assertEqual(entry[2][-2:], ['--message-format', 'json'])
            self.assertEqual(entry[3], 'fw16')

    def test_commit_before_the_transcript_crate_skips_only_its_lane(self):
        self.tick()
        self.command("git", "-C", str(self.origin), "rm", "-q", "crates/cagents-ui-transcript/Cargo.toml")
        earlier = self.commit("before the transcript crate")
        self.now += 120
        self.tick()
        self.assertEqual([entry[1] for entry in self.recorded() if entry[0] == earlier],
                         ["daemon", "ui"])

    def test_failure_is_reported_and_closed_issue_reopened_then_recovery_reported(self):
        self.tick()
        broken = self.commit("incompatible merge", broken="daemon")
        self.now += 120
        self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["checked"], broken)
        self.assertEqual(state["last_good"], self.first)
        self.assertEqual(state["issue"], 42)
        body = (self.state / "issue.md").read_text()
        self.assertIn(self.first, body)
        self.assertIn(broken, body)
        self.assertIn("daemon: exit 101", body)
        self.assertIn("deliberately incompatible merge", body)
        self.commit("another broken merge")
        self.now += 120
        self.tick()
        self.assertEqual(sum(entry[:2] == ["issue", "create"] for entry in self.recorded()), 1)
        self.assertTrue(any(entry[:3] == ["issue", "reopen", "42"] for entry in self.recorded()))
        (self.origin / "broken-daemon").unlink()
        fixed = self.commit("fix")
        self.now += 120
        self.tick()
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"] and fixed in str(entry)
                            for entry in self.recorded()))
        # An open issue reads as a broken main, so the recovered one closes
        # and stops describing the failure.
        self.assertTrue(any(entry[:3] == ["issue", "close", "42"] for entry in self.recorded()))
        self.assertEqual((self.state / "issue.md").read_text(),
                         f"Main builds at `{fixed}` on fw16 in every lane.\n")
        state = json.loads((self.state / "state.json").read_text())
        self.assertFalse(state["failing"])
        self.assertNotIn("build_recovery", state)

    def test_the_commits_that_changed_what_fails_come_first(self):
        self.tick()
        self.assertEqual(json.loads((self.state / "state.json").read_text())["lane_passed"],
                         dict.fromkeys([*sentinel.LANES], self.first))
        logs = self.state / "logs"
        for path in ("ui.rs", "host.rs"):
            (self.origin / path).write_text("one\n")
            self.commit(f"add {path}")
        later = self.commit("the daemon still passed here")
        (self.origin / "host.rs").write_text("two\n")
        self.command("git", "-C", str(self.origin), "add", ".")
        tip = self.commit("change host.rs")
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin")
        for name, text in (("daemon", "error: said\n --> host.rs:1:1\n"), ("ui-warnings", "warning: said\n --> ui.rs:1:1\n"),
                           ("ui", "warning: a dependency's\n --> host.rs:1:1\n")):
            (logs / f"{tip}-{name}.log").write_text(text)
        state = {"github_repository": "o/r", "issue": 42, "last_good": self.first, "lane_passed": {"daemon": later},
                 "pending": {"sha": tip, "lanes": {"daemon": 101, "ui": 0}, "warnings": {"ui": 1}}}

        def named():
            with patch.object(sentinel, "github", return_value=""):
                sentinel.report(self.repo, self.state, state)
            found = re.search(r"^Likely \(.*\):((?:\n  .*)+)", (self.state / "issue.md").read_text(), re.MULTILINE)
            return re.findall(r"^  \w+ (.+)$", found[1], re.MULTILINE) if found else []

        # Without a lane's own pass, the last commit every lane passed at.
        self.assertEqual(named(), ["change host.rs", "add ui.rs"])
        del state["lane_passed"]
        self.assertEqual(named(), ["change host.rs", "add host.rs", "add ui.rs"])

    def test_the_test_issue_names_the_commit_that_changed_a_failing_test(self):
        self.tick()
        (self.origin / "tests.rs").write_text("fn lane_breaks() {}\n")
        self.commit("add the test that breaks")
        (self.origin / "failing-host").touch()
        self.commit("break it")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        body = (self.state / "test-issue.md").read_text()
        self.assertRegex(body, r"(?m)^Likely \(.*\):\n  \w+ add the test that breaks$")
        # Its lanes are read up to the first code block.
        self.assertIn("- host: exit 101", body.partition("```")[0])
        passed = json.loads((self.state / "state.json").read_text())["tests_lane_passed"]
        self.assertEqual((passed["host"], passed["cli"] != self.first), (self.first, True))

    def test_build_recovery_closes_the_issue_once_across_a_failed_call(self):
        self.state.mkdir()
        state = {"failing": True, "issue": 42, "github_repository": "o/r",
                 "pending": {"sha": self.first, "lanes": {"daemon": 0, "ui": 0}}}
        calls = []

        def github(path, state, method, where, /, **fields):
            calls.append((method, where, fields.get("state")))
            if fields.get("state") == "closed" and len(calls) == 3:
                raise sentinel.GitHubNotificationError("HTTP 502")
            return {}

        with patch.object(sentinel, "github", github):
            with self.assertRaises(sentinel.GitHubNotificationError):
                sentinel.report("o/r", self.state, state)
            # The sentinel exits on the failed call; the next run starts from
            # what it saved, and closes it without a second comment.
            state = json.loads((self.state / "state.json").read_text())
            sentinel.report("o/r", self.state, state)
        self.assertEqual(calls, [("PATCH", "issues/42", None), ("POST", "issues/42/comments", None),
                                 ("PATCH", "issues/42", "closed"), ("PATCH", "issues/42", "closed")])
        self.assertFalse(state["failing"])
        self.assertNotIn("build_recovery", state)

    def test_a_failing_tip_is_bisected_to_the_first_failing_commit_in_its_failing_lanes(self):
        self.tick()
        commits = [self.commit("merge one"), self.commit("merge two"),
                   self.commit("incompatible merge", warning="ui"), self.commit("merge four"),
                   self.commit("merge five"), self.commit("merge six")]
        self.now += 120
        self.tick()
        records = self.recorded()
        checks = [(entry[0], entry[1]) for entry in records if len(entry) == 4]
        # The tip in every lane, then only the lane it fails, halving the range.
        self.assertEqual(checks[len(sentinel.LANES):2 * len(sentinel.LANES)],
                         [(commits[-1], lane) for lane in sentinel.LANES])
        bisected = checks[2 * len(sentinel.LANES):]
        self.assertEqual({lane for _, lane in bisected}, {"ui"})
        self.assertLessEqual(len(bisected), 3)
        comments = [entry for entry in records if entry[:3] == ["issue", "comment", "42"]]
        self.assertEqual(len(comments), 1)
        self.assertIn(f"after `{self.first}`", comments[0][4])
        self.assertIn(f"- `{commits[2]}` (incompatible merge): ui", comments[0][4])
        state = json.loads((self.state / "state.json").read_text())
        self.assertNotIn("bisect", state)
        self.assertEqual(state["checked"], commits[-1])
        self.assertEqual(state["last_good"], self.first)

    def test_lanes_that_broke_at_different_commits_are_each_bisected_to_their_own(self):
        self.tick()
        commits = [self.commit("merge one"), self.commit("daemon break", broken="daemon"),
                   self.commit("merge three"), self.commit("merge four"),
                   self.commit("ui warning", warning="ui"), self.commit("merge six")]
        self.now += 120
        self.tick()
        checks = [(entry[0], entry[1]) for entry in self.recorded() if len(entry) == 4]
        self.assertEqual({lane for _, lane in checks[2 * len(sentinel.LANES):]}, {"daemon", "ui"})
        [comment] = [entry for entry in self.recorded() if entry[:3] == ["issue", "comment", "42"]]
        self.assertIn(f"- `{commits[1]}` (daemon break): daemon", comment[4])
        self.assertIn(f"- `{commits[4]}` (ui warning): ui", comment[4])

    def test_evidence_returns_to_the_checked_tip_after_bisection(self):
        self.with_evidence_tool()
        self.tick()
        self.commit("merge one")
        warned = self.commit("lane-only helper", warning="daemon")
        self.commit("merge three")
        tip = self.commit("merge four")
        self.now += 120
        self.tick()
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"] for entry in self.recorded()))
        self.assertTrue((self.state / "builds" / tip).is_dir())
        self.assertFalse((self.state / "builds" / warned).exists())
        calls = self.recorded()
        bisection = next(index for index, call in enumerate(calls) if call[:2] == [warned, "daemon"])
        evidence = next(index for index, call in enumerate(calls) if call[:2] == [tip, "evidence"])
        self.assertLess(bisection, evidence)

    def test_a_tip_failing_since_an_earlier_failure_is_not_bisected(self):
        self.tick()
        self.commit("incompatible merge", broken="daemon")
        self.now += 120
        self.tick()
        before = len(self.recorded())
        self.commit("merge one")
        tip = self.commit("merge two")
        self.now += 120
        self.tick()
        checks = [entry[:2] for entry in self.recorded()[before:] if len(entry) == 4]
        self.assertEqual(checks, [[tip, lane] for lane in sentinel.LANES])
        self.assertFalse(any(entry[:2] == ["issue", "comment"] for entry in self.recorded()))

    def test_a_check_never_gives_way_to_other_builds(self):
        with patch.dict(os.environ, SENTINEL_YIELD_CHECK=next(iter(sentinel.LANES))):
            self.tick()
        self.assertEqual(self.saved()["last_good"], self.first)

    def test_a_release_s_tests_do_not_keep_github_unread(self):
        self.tick()
        asked = self.commit("release only")
        with patch.object(sentinel, "during_lanes") as reported:
            self.assertTrue(sentinel.require_tests(self.repo, self.state, asked)["passed"])
        self.assertTrue(reported.called)

    def test_a_report_that_cannot_be_made_beside_a_lane_costs_no_result(self):
        with (patch.object(sentinel, "during_lanes", side_effect=sentinel.GitHubNotificationError("offline")) as reported,
              contextlib.redirect_stderr(io.StringIO())):
            self.tick()
        self.assertTrue(reported.called)
        self.assertEqual(self.saved()["last_good"], self.first)

    def test_a_deferred_check_resumes_the_same_tip_without_checking_completed_lanes(self):
        with patch.dict(os.environ, SENTINEL_DEFER_CHECK="ui"):
            self.tick()
            self.now += 120
            self.tick()
        path = self.state / "state.json"
        state = json.loads(path.read_text())
        self.assertNotIn("checked", state)
        self.assertEqual(state["background_checks"]["lanes"], {"daemon": 0})
        self.assertFalse((self.state / "issue.md").exists())

        self.commit("another merge")
        self.now += 120
        self.tick()
        state = json.loads(path.read_text())
        self.assertEqual(state["last_good"], self.first)
        self.assertNotIn("background_checks", state)
        checks = [entry[:2] for entry in self.recorded() if len(entry) == 4]
        self.assertEqual(checks, [[self.first, "daemon"], [self.first, "ui"], [self.first, "ui"],
                                  *[[self.first, lane] for lane in list(sentinel.LANES)[1:]]])
        self.now += 120
        self.tick()
        self.assertNotEqual(json.loads(path.read_text())["checked"], self.first)

    def refused_tick(self, stop, wait=120):
        """A tick that a check stopped as STOP says, as LANE:STATUS, ends."""
        lane, _, status = stop.partition(":")
        self.now += wait
        with (patch.dict(os.environ, SENTINEL_STOP_CHECK=stop),
              self.assertRaisesRegex(RuntimeError, f"without an answer about main's code: {lane} with status {status}\\.")):
            self.tick()

    def issues(self):
        """The calls that opened, changed or closed an issue: each one's kind, and the title of a new one."""
        return [(entry[1], *(entry[3:4] if entry[1] == "create" else ())) for entry in self.recorded()
                if entry[0] == "issue" and entry[1] != "list"]

    def test_a_check_stopped_outside_the_code_blames_no_commit_and_is_checked_again(self):
        for _ in range(2):
            self.refused_tick("ui:2")
        state = self.saved()
        self.assertNotIn("checked", state)
        self.assertNotIn("pending", state)
        self.assertEqual(state["background_checks"]["lanes"], {lane: 0 for lane in sentinel.LANES if lane != "ui"})
        self.assertFalse((self.state / "issue.md").exists())
        self.assertEqual(self.recorded_tests(), [])
        # One issue, on the watcher, that a second refusal leaves as it is.
        self.assertEqual(self.issues(), [("create", sentinel.WATCHER_TITLE)])
        # Killed, which Python tells by a negative status and a shell by one over 128.
        for status in ("-9", "143"):
            self.refused_tick(f"ui:{status}")
        self.assertNotIn(sentinel.TITLE, str(self.recorded()))
        self.now += 120
        self.tick()
        self.assertEqual(self.saved()["last_good"], self.first)
        self.assertNotIn("background_checks", self.saved())
        self.assertEqual(self.issues()[-1], ("close",))
        checks = [entry[1] for entry in self.recorded() if len(entry) == 4 and entry[0] == self.first]
        self.assertEqual(checks, [*sentinel.LANES, *["ui"] * 4])

    def break_gate(self):
        """Commits a gate that refuses every build; returns what mends it, uncommitted."""
        gate = self.origin / "scripts/cargo-gate"
        whole = gate.read_text()
        gate.write_text("#!/bin/sh\nexit 2\n")
        self.broken_gate = self.commit("break the gate")
        return lambda: gate.write_text(whole)

    def test_a_commit_whose_own_scripts_stop_its_check_gives_way_to_a_later_one(self):
        self.tick()
        mend = self.break_gate()
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2, ui with status 2"):
            self.tick()
        mend()
        mended = self.commit("mend the gate")
        self.now += 120
        self.tick()
        self.assertEqual(self.saved()["last_good"], mended)

    def test_a_stopped_check_gives_way_while_a_test_verdict_waits_to_be_reported(self):
        self.tick()
        (self.origin / "failing-cli").touch()
        self.commit("break a test")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertTrue(self.saved()["tests_failing"])
        (self.origin / "failing-cli").unlink()
        passing = self.commit("mend the test")
        mend = self.break_gate()
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2"):
            self.tick()
        self.assertTrue(sentinel.require_tests(self.repo, self.state, passing)["passed"])
        self.assertEqual(self.saved()["tests_pending"], passing)
        mend()
        mended = self.commit("mend the gate")
        self.now += 120
        self.tick()
        self.assertEqual(self.saved()["last_good"], mended)
        self.assertFalse(self.saved()["tests_failing"])

    def test_a_lane_that_fails_is_reported_once_beside_one_that_gives_no_answer(self):
        self.tick()
        broken = self.commit("bad daemon merge", broken="daemon")
        before = len(self.recorded())
        for _ in range(2):
            self.refused_tick("transcript:2")
        checks = [entry[1] for entry in self.recorded()[before:] if len(entry) == 4 and entry[0] == broken]
        self.assertEqual(checks, [*sentinel.LANES, "transcript"])
        self.assertEqual(self.issues(), [("create", sentinel.TITLE), ("create", sentinel.WATCHER_TITLE)])
        body = (self.state / "issue.md").read_text()
        self.assertIn("- daemon: exit 101\n", body)
        self.assertIn("- transcript: exit 2, which says nothing about the code\n", body)
        self.assertIn("deliberately incompatible merge", body)
        self.assertNotIn("transcript diagnostics", body)
        self.assertEqual(self.saved()["checked"], self.first)
        # Its answer completes the check, whose failure stands.
        self.now += 120
        self.tick()
        self.assertEqual(self.saved()["checked"], broken)
        self.assertEqual(self.saved()["last_good"], self.first)
        self.assertIn("- transcript: exit 0\n", (self.state / "issue.md").read_text())

    def bisected(self):
        [comment] = [entry[4] for entry in self.recorded() if entry[:2] == ["issue", "comment"] and "Bisected" in entry[4]]
        return comment

    def test_a_bisection_passes_over_a_commit_that_gives_no_answer(self):
        self.tick()
        self.break_gate()()
        self.commit("mend the gate")
        bad = self.commit("bad daemon merge", broken="daemon")
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2"):
            self.tick()
        bounds = self.saved()["bisect"]["lanes"]["daemon"]
        self.assertEqual((bounds["good"], bounds["bad"]), (-1, 2))
        self.now += 120
        self.tick()
        self.assertNotIn("bisect", self.saved())
        self.assertIn(f"- `{bad}` (bad daemon merge): daemon\n", self.bisected())
        # The watcher's issue closes, and what follows the checks goes on.
        self.assertEqual(self.issues()[-1], ("close",))
        (self.origin / "broken-daemon").unlink()
        fixed = self.commit("mend the daemon")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertEqual(self.saved()["last_good"], fixed)
        self.assertTrue(sentinel.read_verdict(self.state, fixed)["passed"])

    def bisection_on_a_full_disk(self):
        """A search among three commits that the first tick leaves with its bounds as they were."""
        self.tick()
        commits = [self.commit("bad daemon merge", broken="daemon"), self.commit("merge two"), self.commit("merge three")]
        real = sentinel.check_commit

        def refused(repository, directory, sha, lanes, *args, **options):
            # The tip had its answers before the disk was full.
            with patch.dict(os.environ, SENTINEL_STOP_CHECK="daemon:2" if lanes == ["daemon"] else ""):
                return real(repository, directory, sha, lanes, *args, **options)

        def tick(wait=120):
            self.now += wait
            with (patch.object(sentinel, "check_commit", refused),
                  self.assertRaisesRegex(RuntimeError, "daemon with status 2")):
                self.tick()
            bounds = self.saved()["bisect"]["lanes"]["daemon"]
            self.assertEqual((bounds["good"], bounds["bad"]), (-1, 2))
            return bounds["skipped"]

        self.assertEqual(tick(), [])
        return commits, tick

    def test_a_bisection_waits_for_a_build_host_that_answers_for_no_commit(self):
        commits, tick = self.bisection_on_a_full_disk()
        for _ in range(4):
            self.assertEqual(tick(), [])
        self.now += 120
        self.tick()
        self.assertIn(f"- `{commits[0]}` (bad daemon merge): daemon\n", self.bisected())

    def test_a_bisection_waits_no_longer_than_its_limit(self):
        commits, tick = self.bisection_on_a_full_disk()
        self.assertEqual(tick(sentinel.BISECT_WAIT_LIMIT - 120), [])
        self.assertEqual(tick(), [0])
        self.assertEqual(tick(), [0, 1])
        self.now += 120
        self.tick()
        self.assertNotIn("bisect", self.saved())
        self.assertIn(f"- `{commits[2]}` (merge three): daemon; or a commit before it whose check gave no answer: "
                      f"`{commits[0]}`, `{commits[1]}`\n", self.bisected())

    def test_a_bisection_waits_once_for_all_its_lanes(self):
        self.tick()
        (self.origin / "broken-ui").touch()
        self.commit("merge one", broken="daemon")
        self.commit("merge two")
        real = sentinel.check_commit

        def refused(repository, directory, sha, lanes, *args, **options):
            with patch.dict(os.environ, SENTINEL_STOP_CHECK=f"{lanes[0]}:2" if len(lanes) == 1 else ""):
                return real(repository, directory, sha, lanes, *args, **options)

        def skipped(wait):
            self.now += wait
            with patch.object(sentinel, "check_commit", refused), self.assertRaisesRegex(RuntimeError, "with status 2"):
                self.tick()
            return [bounds.get("skipped", []) for bounds in self.saved()["bisect"]["lanes"].values()]

        self.assertEqual(len(skipped(120)), 2)
        self.assertEqual(skipped(sentinel.BISECT_WAIT_LIMIT), [[0], []])
        self.assertEqual(skipped(120), [[0], [0]])

    def stopped_bisection(self, control):
        """Runs a tick whose search stops at its first commit; CONTROL answers for the
        check of the one known to fail."""
        self.tick()
        self.commit("bad daemon merge", broken="daemon")
        tip = self.commit("merge two")
        real = sentinel.check_commit

        def check(repository, directory, sha, lanes, *args, **options):
            if lanes != ["daemon"]:
                return real(repository, directory, sha, lanes, *args, **options)
            return control(options) if sha == tip else ({"daemon": 2}, {"daemon": 0})

        self.now += 120
        with patch.object(sentinel, "check_commit", check):
            self.tick()

    def test_a_bisection_does_not_take_a_busy_build_host_for_a_stopped_one(self):
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2"):
            self.stopped_bisection(lambda options: ({"daemon": 124 if options.get("yielding", True) else 101}, {"daemon": 0}))
        search = self.saved()["bisect"]
        self.assertEqual(search["lanes"]["daemon"]["skipped"], [0])
        self.assertNotIn("stopped_since", search)

    def test_an_interrupted_bisection_keeps_how_long_it_has_waited(self):
        def interrupted(options):
            raise KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            self.stopped_bisection(interrupted)
        self.assertEqual(self.saved()["bisect"]["stopped_since"], self.now)

    def test_a_bisection_saved_before_lanes_shared_their_wait_goes_on(self):
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2"):
            self.stopped_bisection(lambda options: ({"daemon": 2}, {"daemon": 0}))
        path = self.state / "state.json"
        state = self.saved()
        state["bisect"]["lanes"]["daemon"]["stopped_since"] = state["bisect"].pop("stopped_since")
        path.write_text(json.dumps(state))
        self.now += 120
        self.tick()
        self.assertNotIn("bisect", self.saved())
        self.assertIn("(bad daemon merge): daemon\n", self.bisected())

    def test_a_bisection_that_gets_no_answer_ends_and_names_what_it_could_not_tell(self):
        self.tick()
        self.break_gate()()
        bad = self.commit("mend the gate, break the daemon", broken="daemon")
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, "daemon with status 2"):
            self.tick()
        self.now += 120
        self.tick()
        self.assertNotIn("bisect", self.saved())
        self.assertIn(f"- `{bad}` (mend the gate, break the daemon): daemon; or a commit before it whose check gave no "
                      f"answer: `{self.broken_gate}`\n", self.bisected())

    def test_an_automatic_test_pass_resumes_and_an_exact_request_runs_at_normal_priority(self):
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="host"):
            self.tick()
        path = self.state / "state.json"
        state = json.loads(path.read_text())
        self.assertEqual(set(state["background_tests"]["lanes"]), {"cli"})
        self.assertIsNone(sentinel.read_verdict(self.state, self.first))

        tip = self.commit("release wants this commit")
        self.now += 120
        self.tick()
        state = json.loads(path.read_text())
        self.assertEqual(state["checked"], tip)
        self.assertTrue(sentinel.read_verdict(self.state, self.first)["passed"])
        self.assertIsNone(sentinel.read_verdict(self.state, tip))
        self.assertEqual([entry[1] for entry in self.recorded_tests()],
                         ["cli", "host", *list(sentinel.TEST_LANES)[1:]])

        release = self.commit("release only")
        with patch.dict(os.environ, CAGENTS_BUILD_YIELD="1", SENTINEL_YIELD_TEST="host"):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, release)["passed"])

    def test_earlier_failed_test_lane_survives_yield_and_resumption(self):
        (self.origin / "failing-cli").touch()
        tip = self.commit("a test fails before a background yield")
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="host"):
            self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["background_tests"]["lanes"]["cli"]["status"], 101)
        self.now += 120
        self.tick()
        verdict = sentinel.read_verdict(self.state, tip)
        self.assertFalse(verdict["passed"])
        self.assertEqual(verdict["lanes"]["cli"]["status"], 101)
        self.assertEqual([entry[1] for entry in self.recorded_tests()].count("cli"), 1)

    def test_an_exact_request_can_complete_the_pass_already_in_progress(self):
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="host"):
            self.tick()
        self.assertIsNone(sentinel.read_verdict(self.state, self.first))
        with patch.dict(os.environ, CAGENTS_BUILD_YIELD="1", SENTINEL_YIELD_TEST="host"):
            verdict = sentinel.require_tests(self.repo, self.state, self.first)
        self.assertTrue(verdict["passed"])
        self.assertEqual(verdict["sha"], self.first)
        self.assertEqual(list(verdict["lanes"]), list(sentinel.TEST_LANES))
        recorded = [lane for _, lane in self.recorded_tests()]
        self.assertEqual(recorded[:2], ["cli", "host"])
        self.assertEqual(sorted(recorded[2:]), sorted(list(sentinel.TEST_LANES)[1:]))

    def test_bisection_defers_then_queues_under_sustained_contention(self):
        self.tick()
        first = self.commit("bad daemon merge", broken="daemon")
        tip = self.commit("still broken")
        path = self.state / "state.json"
        original = sentinel.check_commit

        def contended(repo, directory, sha, lanes, *args, **options):
            if lanes == ["daemon"] and options.get("yielding", True):
                return {"daemon": 124}, {"daemon": 0}
            return original(repo, directory, sha, lanes, *args, **options)

        with patch.object(sentinel, "check_commit", contended):
            for _ in range(sentinel.MAX_BUILD_DEFERRALS):
                self.now += 120
                self.tick()
                state = json.loads(path.read_text())
                self.assertEqual(state["checked"], tip)
                self.assertIn("bisect", state)
            self.now += 120
            self.tick()
        self.assertNotIn("bisect", json.loads(path.read_text()))
        comment = next(call for call in self.recorded() if call[:2] == ["issue", "comment"])
        self.assertIn(first, comment[4])

    def test_an_interrupted_bisection_resumes_without_checking_again_what_it_checked(self):
        self.tick()
        commits = [self.commit("merge one", broken="daemon"), *(self.commit(f"merge {n}") for n in range(2, 9))]
        checked = []
        real = sentinel.check_commit

        def interrupted(repository, directory, sha, lanes, **options):
            # The tip, one bisection step, then an interruption in the second.
            if len(checked) == 2:
                checked.append("interrupted")
                raise KeyboardInterrupt
            checked.append(sha)
            return real(repository, directory, sha, lanes, **options)
        self.now += 120
        with patch.object(sentinel, "check_commit", interrupted), self.assertRaises(KeyboardInterrupt):
            self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["bisect"]["commits"], commits)
        fetched = state["last_fetch"]
        self.now += 120
        with patch.object(sentinel, "check_commit", lambda *call: checked.append(call[2]) or real(*call)):
            self.tick()
        self.assertEqual(checked[:3], [commits[-1], commits[3], "interrupted"])
        # The first step's commit is not checked again, and nothing is fetched.
        self.assertNotIn(commits[3], checked[3:])
        self.assertEqual(json.loads((self.state / "state.json").read_text())["last_fetch"], fetched)
        comments = [entry for entry in self.recorded() if entry[:3] == ["issue", "comment", "42"]]
        self.assertIn(f"- `{commits[0]}` (merge one): daemon", comments[0][4])

    def test_a_queue_of_every_commit_an_earlier_sentinel_saved_checks_only_its_newest(self):
        self.tick()
        commits = [self.commit("merge one"), self.commit("merge two"), self.commit("merge three")]
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", "main")
        path = self.state / "state.json"
        state = json.loads(path.read_text())
        # A fetch rebuilds the queue; one behind a result still to report is kept.
        passed = {lane: 0 for lane in sentinel.LANES}
        path.write_text(json.dumps(state | {"queue": commits, "pending": {
            "sha": commits[0], "lanes": passed, "warnings": {}}}))
        before = len(self.recorded())
        self.now += 1
        self.tick()
        checks = [entry[:2] for entry in self.recorded()[before:] if len(entry) == 4]
        self.assertEqual(checks, [[commits[-1], lane] for lane in sentinel.LANES])
        self.assertEqual(json.loads(path.read_text())["checked"], commits[-1])

    def test_workspace_warnings_fail_the_check_but_vendored_ones_do_not(self):
        self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["last_good"], self.first)
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))
        log = (self.state / "logs" / f"{self.first}-ui.log").read_text()
        self.assertIn("warning: vendored unused import", log)
        self.assertIn("Checking cagents", log)
        self.assertIn('{"note": "not from Cargo"}\n', log)
        self.assertNotIn("compiler-artifact", log)
        warned = self.commit("lane-only helper", warning="transcript")
        self.now += 120
        self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["checked"], warned)
        self.assertEqual(state["last_good"], self.first)
        self.assertEqual(state["compiled"], warned)
        self.assertEqual(state["issue"], 42)
        body = (self.state / "issue.md").read_text()
        self.assertIn("- transcript: exit 0, 2 warnings\n", body)
        self.assertIn("- daemon: exit 0\n", body)
        self.assertIn("function `lane_only` is never used", body)
        self.assertNotIn("vendored", body)
        self.assertNotIn("daemon diagnostics", body)
        (self.origin / "warning-transcript").unlink()
        fixed = self.commit("gate the helper")
        self.now += 120
        self.tick()
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"] and fixed in str(entry)
                            for entry in self.recorded()))
        self.assertEqual(json.loads((self.state / "state.json").read_text())["last_good"], fixed)

    def test_an_unreadable_manifest_leaves_the_lanes_to_cargo(self):
        self.tick()
        (self.origin / "Cargo.toml").write_text("[workspace\n")
        broken = self.commit("malformed manifest", broken="ui", warning="daemon")
        self.now += 120
        self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["checked"], broken)
        body = (self.state / "issue.md").read_text()
        self.assertIn("- ui: exit 101\n", body)
        self.assertIn("- daemon: exit 0\n", body)
        self.assertIn("deliberately incompatible merge", body)

    def test_rate_limit_waits_for_reset_and_retries_report_without_rebuilding(self):
        self.commit("broken", broken="ui")
        with patch.dict(os.environ, SENTINEL_RATE_LIMIT=json.dumps({"X_RateLimit_Remaining": 0, "X_RateLimit_Reset": 9_999_999_999})):
            with self.assertRaisesRegex(RuntimeError, "rate limit"):
                self.tick()
        before = self.recorded()
        self.now += 120
        self.tick()
        self.assertEqual(self.recorded(), before)
        self.now = 10000000000
        self.tick()
        builds = [entry for entry in self.recorded() if len(entry) == 4 and entry[1] in sentinel.LANES]
        self.assertEqual(len(builds), len(sentinel.LANES))
        self.assertNotIn("pending", json.loads((self.state / "state.json").read_text()))

    def test_a_report_arrives_though_graphqls_quota_is_used_up(self):
        # `gh issue` fails here as it does then, in every test.
        self.commit("broken", broken="ui")
        self.tick()
        state = self.saved()
        self.assertEqual((state["issue"], state["failing"]), (42, True))
        self.assertNotIn("retry_after", state)
        self.assertEqual([call[1] for call in self.recorded() if call[0] == "issue"], ["list", "create"])
        [body] = [call[5] for call in self.recorded() if call[:2] == ["issue", "create"]]
        self.assertEqual(body, (self.state / "issue.md").read_text())

    def test_a_limited_report_waits_only_for_the_limit_it_met(self):
        self.commit("broken", broken="ui")
        for headers, wait in (({"X_RateLimit_Remaining": 0, "X_RateLimit_Reset": self.now + 900}, 900),
                              ({"Retry_After": 300}, 300),
                              ({"Retry_After": 5}, 120),
                              ({}, 120)):
            with self.subTest(headers=headers), patch.dict(os.environ, SENTINEL_RATE_LIMIT=json.dumps(headers)):
                (self.state / "state.json").unlink(missing_ok=True)
                with self.assertRaisesRegex(RuntimeError, "rate limit"):
                    self.tick()
                self.assertEqual(self.saved()["retry_after"], self.now + wait)

    def test_the_newest_issue_with_the_title_is_found_open_or_closed(self):
        self.state.mkdir()
        title = sentinel.TITLE
        found = {"items": [{"number": 9, "title": f"{title} again"}, {"number": 8, "title": title, "state": "closed"},
                           {"number": 3, "title": title, "state": "open"}]}
        with patch.object(sentinel.github_runs, "ask", return_value=(200, {}, json.dumps(found))) as ask:
            number = sentinel.issue_titled(self.state / "state.json", {"github_repository": "o/r"}, title)
        self.assertEqual(number, 8)
        self.assertNotIn("state%3A", ask.call_args.args[0])
        self.assertIn("sort=created&order=desc", ask.call_args.args[0])

    def test_notification_error_waits_before_retrying(self):
        self.commit("broken", broken="ui")
        with patch.object(sentinel, "report", side_effect=RuntimeError("network unavailable")):
            with self.assertRaisesRegex(RuntimeError, "network"):
                self.tick()
        before = self.recorded()
        self.tick()
        self.assertEqual(self.recorded(), before)
        self.now += 120
        self.tick()
        self.assertEqual(sum(entry[1] in sentinel.LANES for entry in self.recorded()), len(sentinel.LANES))

    def test_distinct_state_directories_cannot_rewrite_shared_checkout(self):
        worktrees = self.repo / ".worktrees"
        worktrees.mkdir()
        with (worktrees / ".main-build-sentinel.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.tick()
            self.assertFalse(self.state.exists())
            self.state = self.root / "another-state"
            self.tick()
            self.assertFalse(self.state.exists())
        self.tick()
        self.assertEqual(len(self.recorded()), len(sentinel.LANES))

    def test_rapid_invocations_do_not_fetch_or_build(self):
        self.tick()
        self.commit("next")
        with patch.object(sentinel, "git", side_effect=AssertionError("unexpected Git request")):
            self.tick()
        self.assertEqual(len(self.recorded()), len(sentinel.LANES))

    def test_retention_preserves_pending_reports_and_published_verdicts(self):
        logs = self.state / "logs"
        logs.mkdir(parents=True)
        verdicts = self.state / "verdicts"
        verdicts.mkdir()
        pending, tests_pending, bisecting, obsolete = (digit * 40 for digit in "1234")
        self.now = 2 * sentinel.LOG_RETENTION_SECONDS
        state = {"github_repository": "fixture/repository", "checked": self.first,
                 "pending": {"sha": pending}, "tests_pending": tests_pending,
                 "bisect": {"commits": [bisecting], "lanes": {"ui": 0}}, "retry_after": self.now + 1}
        (self.state / "state.json").write_text(json.dumps(state))
        fresh = self.now - sentinel.LOG_RETENTION_SECONDS
        expired = fresh - 1
        awaiting_report = logs / f"{pending}-cli-warnings.log"
        keep = [logs / f"{self.first}-evidence.log", awaiting_report,
                logs / f"{tests_pending}-test-ui.log", logs / f"{bisecting}-app.log",
                logs / f"{obsolete}-custom.log", verdicts / f"{obsolete}.json"]
        remove = [logs / f"{obsolete}-host.log", verdicts / f"{obsolete}.new"]
        for path in [*keep, *remove]:
            path.write_text("evidence")
            os.utime(path, (expired, expired))
        recent = logs / f"{obsolete}-test-cli.log"
        recent.touch()
        os.utime(recent, (fresh, fresh))
        symlink = logs / f"{obsolete}-app.log"
        symlink.symlink_to(keep[-1])
        hardlink = logs / f"{obsolete}-ui.log"
        hardlink.hardlink_to(keep[-1])
        self.tick()
        for path in [*keep, recent, symlink, hardlink]:
            self.assertTrue(path.exists(), path)
        for path in remove:
            self.assertFalse(path.exists(), path)

        state_path = self.state / "state.json"
        state = json.loads(state_path.read_text())
        del state["pending"]
        state["retry_after"] = self.now + 2 * sentinel.EVIDENCE_SWEEP_SECONDS
        state_path.write_text(json.dumps(state))
        self.now += sentinel.EVIDENCE_SWEEP_SECONDS - 1
        self.tick()
        self.assertTrue(awaiting_report.exists())
        self.now += 1
        self.tick()
        self.assertFalse(awaiting_report.exists())
        self.assertFalse(self.calls.exists())

    def test_retention_skips_a_redirected_log_directory(self):
        self.state.mkdir()
        outside = self.root / "other-logs"
        outside.mkdir()
        log = outside / f"{self.first}-cli.log"
        log.write_text("external evidence")
        os.utime(log, (0, 0))
        (self.state / "logs").symlink_to(outside, target_is_directory=True)
        self.now = 2 * sentinel.LOG_RETENTION_SECONDS
        (self.state / "state.json").write_text(json.dumps({"retry_after": self.now + 1}))
        self.tick()
        self.assertEqual(log.read_text(), "external evidence")

    def test_remembered_failure_can_be_reported_after_its_log_expires(self):
        self.state.mkdir()
        state = {"github_repository": "fixture/repository"}
        verdict = {"sha": self.first, "passed": False,
                   "lanes": {"cli": {"status": 101, "seconds": 5}}}
        sentinel.report_tests(self.state, state, verdict)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn("cli: exit 101 in 5 s", body)
        self.assertIn("log unavailable on fw16", body)
        self.assertTrue(state["tests_failing"])


    def test_recovery_clears_the_lanes_and_closes_the_test_issue_once(self):
        # scripts/land-pr refuses PRs into the lanes the issue's body lists.
        self.state.mkdir()
        state = {"tests_failing": True, "test_issue": 7, "github_repository": "o/r"}
        passed = {"sha": self.first, "passed": True, "lanes": {}}
        calls = []

        def github(path, state, method, where, /, **fields):
            calls.append((method, where, fields.get("state")))
            if fields.get("state") == "closed" and len(calls) == 3:
                raise sentinel.GitHubNotificationError("HTTP 502")
            return {}

        with patch.object(sentinel, "github", github):
            with self.assertRaises(sentinel.GitHubNotificationError):
                sentinel.report_tests(self.state, state, passed)
            # The sentinel exits on the failed call; the next run starts from
            # what it saved, and closes it without a second comment.
            state = json.loads((self.state / "state.json").read_text())
            sentinel.report_tests(self.state, state, passed)
        self.assertEqual(calls, [("PATCH", "issues/7", None), ("POST", "issues/7/comments", None),
                                 ("PATCH", "issues/7", "closed"), ("PATCH", "issues/7", "closed")])
        self.assertEqual((self.state / "test-issue.md").read_text(),
                         f"Main's tests pass at `{self.first}` in every lane.\n")
        self.assertFalse(state["tests_failing"])
        self.assertNotIn("test_recovery", state)

    def recorded_tests(self):
        path = self.root / "tests"
        return [json.loads(line)[:2] for line in path.read_text().splitlines()] if path.exists() else []

    def test_checks_continue_between_full_passes_and_tests_start_on_the_newest_tip(self):
        first_finished = self.now
        self.tick()
        earlier = self.commit("merge one")
        self.now += 120
        self.tick()
        state_file = self.state / "state.json"
        self.assertEqual(json.loads(state_file.read_text())["checked"], earlier)

        tip = self.commit("merge two")
        self.now = first_finished + sentinel.TEST_PASS_COOLDOWN - 120
        self.tick()
        self.assertEqual(json.loads(state_file.read_text())["checked"], tip)
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in sentinel.TEST_LANES])
        verdicts = self.state / "verdicts"
        self.assertFalse((verdicts / f"{earlier}.json").exists())
        self.assertFalse((verdicts / f"{tip}.json").exists())

        self.now += 120
        self.tick()
        self.now += 120
        self.tick()
        self.assertEqual(self.recorded_tests(), [[sha, lane] for sha in (self.first, tip) for lane in sentinel.TEST_LANES])
        verdict = json.loads((verdicts / f"{tip}.json").read_text())
        self.assertTrue(verdict["passed"])
        self.assertEqual(list(verdict["lanes"]), list(sentinel.TEST_LANES))
        self.assertEqual(json.loads(state_file.read_text())["tested"], tip)
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))

    def test_new_main_checks_can_run_between_slow_lanes_of_one_exact_test_pass(self):
        tested = self.with_evidence_tool()
        with self.slow_test_lanes():
            expected = []
            tips = [tested]
            built = [tested]
            for lane in sentinel.TEST_LANES:
                if expected:
                    self.assertIsNone(sentinel.read_verdict(self.state, tested))
                    tips.append(self.commit(f"merge while waiting for {lane}"))
                    if len(expected) == 2:
                        self.now += sentinel.EVIDENCE_INTERVAL
                        built.append(tips[-1])
                self.tick()
                expected.append([tested, lane])
                self.assertEqual(self.recorded_tests(), expected)
                state = json.loads((self.state / "state.json").read_text())
                self.assertEqual(state["checked"], tips[-1])
                # A checked tip is kept built without waiting for the pass in
                # progress, at most one each interval.
                self.assertEqual(self.evidence_builds(), built)
        verdict = sentinel.read_verdict(self.state, tested)
        self.assertTrue(verdict["passed"])
        self.assertEqual(list(verdict["lanes"]), list(sentinel.TEST_LANES))
        self.assertIsNone(sentinel.read_verdict(self.state, tips[-1]))
        self.assertNotIn("background_tests", state)

    def test_a_pass_that_has_given_way_too_long_finishes_in_one_tick(self):
        tested = self.with_evidence_tool()
        first, *rest = sentinel.TEST_LANES
        with self.slow_test_lanes():
            self.tick()
            self.assertEqual(self.recorded_tests(), [[tested, first]])
            self.now += sentinel.TEST_PASS_YIELD_LIMIT
            tip = self.commit("merge while the pass is overdue")
            self.tick()
        # The newer tip is still checked first; its evidence waits for the pass.
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], tip)
        self.assertEqual(self.recorded_tests(), [[tested, lane] for lane in [first, *rest]])
        self.assertTrue(sentinel.read_verdict(self.state, tested)["passed"])
        self.assertEqual(self.evidence_builds(), [tested])
        self.now += 120
        self.tick()
        self.assertEqual(self.evidence_builds(), [tested, tip])

    def test_a_pass_that_becomes_overdue_between_lanes_stops_yielding(self):
        with (self.slow_test_lanes(),
              patch.object(sentinel, "TEST_PASS_YIELD_LIMIT", 2 * sentinel.MAIN_FETCH_INTERVAL)):
            self.tick()
            self.assertEqual(len(self.recorded_tests()), 1)
            self.tick()
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in sentinel.TEST_LANES])

    def test_a_pass_that_becomes_overdue_during_a_lane_queues_for_the_next_one(self):
        _, second, *_ = sentinel.TEST_LANES
        with (self.slow_test_lanes(), patch.dict(os.environ, SENTINEL_YIELD_TEST=second),
              patch.object(sentinel, "TEST_PASS_YIELD_LIMIT", sentinel.MAIN_FETCH_INTERVAL)):
            self.tick()
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in sentinel.TEST_LANES])
        self.assertTrue(sentinel.read_verdict(self.state, self.first)["passed"])

    def stopping_at(self, lane, status=None):
        run = subprocess.run

        def stop(args, *parameters, **options):
            log = getattr(options.get("stdout"), "name", None)
            if str(log).endswith(f"-test-{lane}.log"):
                if status is None:
                    raise KeyboardInterrupt
                return subprocess.CompletedProcess(args, status)
            return run(args, *parameters, **options)

        return patch.object(sentinel.subprocess, "run", side_effect=stop)

    def test_an_overdue_pass_interrupted_in_its_tick_keeps_the_lanes_it_finished(self):
        interrupted = list(sentinel.TEST_LANES)[3]
        with self.slow_test_lanes():
            self.tick()
        self.now += sentinel.TEST_PASS_YIELD_LIMIT
        with self.stopping_at(interrupted), self.assertRaises(KeyboardInterrupt):
            self.tick()
        self.now += 120
        self.tick()
        # The interrupted lane never started, so each lane ran exactly once.
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in sentinel.TEST_LANES])
        self.assertTrue(sentinel.read_verdict(self.state, self.first)["passed"])

    def test_a_lane_that_a_restart_stopped_is_not_saved_as_finished(self):
        first, second, *_ = sentinel.TEST_LANES
        with self.stopping_at(first, status=128 + signal.SIGTERM):
            with self.stopping_at(second), self.assertRaises(KeyboardInterrupt):
                self.tick()
        progress = json.loads((self.state / "state.json").read_text())["background_tests"]
        self.assertEqual(progress["lanes"], {})

    def test_a_pass_interrupted_in_its_first_lane_keeps_its_age(self):
        first = next(iter(sentinel.TEST_LANES))
        started = self.now
        with self.stopping_at(first), self.assertRaises(KeyboardInterrupt):
            self.tick()
        self.now += 120
        self.commit("merge while the host restarts")
        with self.stopping_at(first), self.assertRaises(KeyboardInterrupt):
            self.tick()
        progress = json.loads((self.state / "state.json").read_text())["background_tests"]
        self.assertEqual(progress["since"], started)

    def test_a_deferred_pass_that_an_exact_request_overtakes_leaves_no_age(self):
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="cli"):
            self.tick()
        tip = self.commit("release")
        with patch.object(sentinel.time, "time", side_effect=lambda: self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, tip)["passed"])
        state = json.loads((self.state / "state.json").read_text())
        self.assertIn("background_tests", state)
        (self.state / "state.json").write_text(json.dumps({**state, "tested": tip}))
        self.now += 120
        self.tick()
        self.assertNotIn("background_tests", json.loads((self.state / "state.json").read_text()))

    def test_a_pass_deferred_onto_newer_tips_keeps_its_age_and_joins_the_queue(self):
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="cli"):
            self.tick()
            self.assertIsNone(sentinel.read_verdict(self.state, self.first))
            self.now += sentinel.TEST_PASS_YIELD_LIMIT
            tip = self.commit("merge during the deferral")
            # One deferral is below the limit that ends yielding on its own.
            self.tick()
        self.assertTrue(sentinel.read_verdict(self.state, tip)["passed"])

    def test_a_tip_is_kept_built_while_its_tests_wait_for_admission(self):
        tested = self.with_evidence_tool()
        with self.slow_test_lanes(), patch.dict(os.environ, SENTINEL_YIELD_TEST="cli"):
            self.tick()
        self.assertEqual(self.evidence_builds(), [tested])

        tip = self.commit("merge during an admission deferral")
        self.tick()
        self.assertEqual(self.recorded_tests(), [[tested, "cli"], *[[tip, lane] for lane in sentinel.TEST_LANES]])
        self.assertIsNone(sentinel.read_verdict(self.state, tested))
        self.assertTrue(sentinel.read_verdict(self.state, tip)["passed"])
        # Within the interval of the deferred pass's own build.
        self.assertEqual(self.evidence_builds(), [tested])
        self.now += sentinel.EVIDENCE_INTERVAL
        self.tick()
        self.assertEqual(self.evidence_builds(), [tested, tip])

    def test_infrastructure_results_yield_and_an_exact_request_retries_them(self):
        root, marker = self.stray_fixture_root()
        (self.origin / "refused-cli").touch()
        tested = self.commit("infrastructure refusals during tests")
        path = self.state / "state.json"
        with patch.dict(os.environ, TMPDIR=str(root)):
            with self.slow_test_lanes():
                self.tick()
                tip = self.commit("merge before the marker refusal")
                self.tick()
            state = json.loads(path.read_text())
            self.assertEqual(state["checked"], tip)
            self.assertIsNone(sentinel.read_verdict(self.state, tested))
            lanes = state["background_tests"]["lanes"]
            self.assertEqual(lanes["cli"]["status"], 2)
            self.assertEqual(lanes["host"]["stray_git_markers"], [str(marker)])
            self.assertEqual(self.recorded_tests(), [[tested, "cli"], [tested, "host"]])

            verdict = sentinel.require_tests(self.repo, self.state, tested)
            self.assertEqual(verdict["outside_code"], ["cli"])
            self.assertEqual(json.loads(path.read_text())["background_tests"]["lanes"], {})
            self.assertEqual(sorted(self.recorded_tests()[2:]),
                             sorted([[tested, lane] for lane in sentinel.TEST_LANES]))
            self.assertEqual(list(verdict["lanes"]), list(sentinel.TEST_LANES))

    def test_an_exact_request_uses_its_own_fixture_marker_baseline(self):
        root, marker = self.stray_fixture_root()
        tested = self.commit("release fixtures use a different temporary directory")
        with patch.dict(os.environ, SENTINEL_YIELD_TEST="host", TMPDIR=str(self.root)):
            self.tick()
        progress = json.loads((self.state / "state.json").read_text())["background_tests"]
        self.assertNotIn(str(marker), progress["markers_before"])

        with patch.dict(os.environ, TMPDIR=str(root)):
            verdict = sentinel.require_tests(self.repo, self.state, tested)
        self.assertEqual(verdict["outside_code"], ["host"])
        self.assertIsNone(sentinel.read_verdict(self.state, tested))
        self.assertEqual(self.recorded_tests().count([tested, "cli"]), 1)

    def test_the_prebuild_starts_before_the_tests_without_waiting_and_on_every_tick(self):
        self.tick()
        self.now += 1
        self.tick()
        calls = [json.loads(line) for line in (self.root / "systemctl").read_text().splitlines()]
        start = ["--user", "start", "--no-block", sentinel.PREBUILD_SERVICE]
        # Before the first lane's tests, after them, and on a tick with nothing to do.
        self.assertEqual(calls, [[start, 0], [start, len(self.recorded_tests())], [start, len(self.recorded_tests())]])

    def test_an_invalid_previous_verdict_does_not_delay_current_tests(self):
        self.now = float(self.now)
        self.tick()
        verdicts = self.state / "verdicts"
        previous = self.first
        for name, change in (("unreadable", None), ("wrong commit", {"sha": "0" * 40}),
                             ("large integer", {"finished": 10**400}), ("boolean", {"finished": True})):
            with self.subTest(name=name):
                path = verdicts / f"{previous}.json"
                path.write_text("{" if change is None else json.dumps(json.loads(path.read_text()) | change))
                tip = self.commit(f"merge after {name} verdict")
                self.now += 120
                self.tick()
                result = verdicts / f"{tip}.json"
                self.assertTrue(result.is_file(), "the invalid verdict delayed the new test run")
                self.assertTrue(json.loads(result.read_text())["passed"])
                previous = tip

    def prunes_started(self):
        return [json.loads(line) for line in self.prunes.read_text().splitlines()] \
            if self.prunes.exists() else []

    def test_the_sentinels_build_directory_is_trimmed_hourly_after_its_builds(self):
        self.tick()
        (arguments, roots), = self.prunes_started()
        checkout = self.repo / ".worktrees/main-build-sentinel"
        self.assertEqual(roots.split(":"), [str(checkout),
                                            f"/var/tmp/cargo-build{checkout.resolve()}"])
        self.assertIn("--apply", arguments)
        # A lock of its own: the host's pruner runs, which builds wait for, go on.
        self.assertEqual(arguments[arguments.index("--lock") + 1], str(self.state / "build-trim.lock"))
        self.assertEqual(arguments[arguments.index("--units") + 1], sentinel.BUILD_TRIM_UNITS)
        # After the commit's lanes, which a trim at their start would find
        # holding every lock.
        self.assertTrue(self.recorded_tests())
        self.now += sentinel.BUILD_TRIM_SECONDS - 1
        self.tick()
        self.assertEqual(len(self.prunes_started()), 1)
        self.now += 1
        self.tick()
        self.assertEqual(len(self.prunes_started()), 2)

    def test_a_host_without_the_prebuild_service_still_tests(self):
        (self.bin / "systemctl").write_text("#!/bin/sh\nexit 5\n")
        self.tick()
        self.assertTrue(json.loads((self.state / "verdicts" / f"{self.first}.json").read_text())["passed"])

    def test_a_commit_that_does_not_compile_is_not_tested(self):
        self.tick()
        broken = self.commit("incompatible merge", broken="daemon")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertNotIn(broken, [sha for sha, _ in self.recorded_tests()])
        self.assertFalse((self.state / "verdicts" / f"{broken}.json").exists())

    def test_failing_tests_are_reported_and_recovery_comments(self):
        self.tick()
        (self.origin / "failing-host").touch()
        failing = self.commit("break a test")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        verdict = json.loads((self.state / "verdicts" / f"{failing}.json").read_text())
        self.assertFalse(verdict["passed"])
        self.assertEqual(verdict["lanes"]["host"]["status"], 101)
        self.assertEqual(verdict["lanes"]["cli"]["status"], 0)
        [create] = [entry for entry in self.recorded() if entry[:2] == ["issue", "create"]]
        self.assertEqual(create[3], sentinel.TEST_TITLE)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn(failing, body)
        self.assertIn("- host: exit 101", body)
        self.assertIn("test lane_breaks ... FAILED", body)
        self.assertEqual(json.loads((self.state / "state.json").read_text())["tests_last_good"], self.first)
        (self.origin / "failing-host").unlink()
        fixed = self.commit("fix the test")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"] and fixed in str(entry)
                            for entry in self.recorded()))

    def test_a_failed_test_report_leaves_evidence_and_bisection_complete(self):
        self.with_evidence_tool()
        self.tick()
        warned = self.commit("break a check", warning="daemon")
        (self.origin / "failing-cli").touch()
        tip = self.commit("break a test too")
        self.now += sentinel.TEST_PASS_COOLDOWN
        with patch.object(sentinel, "report_tests", side_effect=RuntimeError("API rate limit exceeded")):
            with self.assertRaisesRegex(RuntimeError, "rate limit"):
                self.tick()
        self.assertTrue((self.state / "builds" / tip).is_dir())
        self.assertTrue(any(entry[:2] == [warned, "daemon"] for entry in self.recorded()))
        state = json.loads((self.state / "state.json").read_text())
        self.assertNotIn("bisect", state)
        self.assertEqual(state["tests_pending"], tip)
        before = self.recorded_tests()
        self.now += 120
        self.tick()
        self.assertEqual(self.recorded_tests(), before)
        self.assertTrue(any(entry[:4] == ["issue", "create", "--title", sentinel.TEST_TITLE]
                            for entry in self.recorded()))
        self.assertNotIn("tests_pending", json.loads((self.state / "state.json").read_text()))

    def test_a_busy_evidence_build_neither_skips_the_tests_nor_their_report(self):
        self.with_evidence_tool()
        self.tick()
        (self.origin / "failing-host").touch()
        (self.origin / "busy-evidence").touch()
        tip = self.commit("a failed test while all evidence build slots are busy")
        self.now += sentinel.TEST_PASS_COOLDOWN
        with patch.dict(os.environ):
            os.environ.pop("CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS", None)
            self.tick()
        calls = self.recorded()
        evidence = next(index for index, call in enumerate(calls) if call[:2] == [tip, "evidence"])
        report = next(index for index, call in enumerate(calls)
                      if call[:4] == ["issue", "create", "--title", sentinel.TEST_TITLE])
        # The tip's build waits in the queue like any other, before its tests.
        self.assertLess(evidence, report)
        self.assertIn([tip, "host"], self.recorded_tests())
        self.assertIsNone(calls[evidence][2]["admission_timeout"])
        self.assertIsNone(calls[evidence][2]["yield"])
        self.assertEqual(calls[evidence][2]["idle"], "queued")
        self.assertFalse((self.state / "builds" / tip).exists())
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["tested"], tip)
        self.assertNotIn("tests_pending", state)
        self.assertNotEqual(state.get("built"), tip)
        self.now += 120
        self.tick()
        self.assertEqual(sum(call[:2] == [tip, "evidence"] for call in self.recorded()), 2)

    def test_an_earlier_verdict_is_reported_before_the_next_evidence_build(self):
        self.with_evidence_tool()
        self.tick()
        (self.origin / "failing-cli").touch()
        (self.origin / "busy-evidence").touch()
        failed = self.commit("break a test while evidence slots are busy")
        self.now += sentinel.TEST_PASS_COOLDOWN
        with patch.object(sentinel, "report_tests", side_effect=RuntimeError("API rate limit exceeded")):
            with self.assertRaisesRegex(RuntimeError, "rate limit"):
                self.tick()
        self.assertEqual(json.loads((self.state / "state.json").read_text())["tests_pending"], failed)
        self.assertFalse((self.state / "builds" / failed).exists())
        (self.origin / "busy-evidence").unlink()
        before = len(self.recorded())
        self.now += 120
        self.tick()
        calls = self.recorded()[before:]
        report = next(index for index, call in enumerate(calls)
                      if call[:4] == ["issue", "create", "--title", sentinel.TEST_TITLE])
        evidence = next(index for index, call in enumerate(calls) if call[:2] == [failed, "evidence"])
        self.assertLess(report, evidence)

    def test_a_failing_evidence_build_leaves_the_tests_running(self):
        tested = self.with_evidence_tool()
        with patch.object(sentinel, "keep_main_build", side_effect=PermissionError("native-evidence")):
            self.tick()
        self.assertEqual([lane for sha, lane in self.recorded_tests() if sha == tested], list(sentinel.TEST_LANES))
        self.assertTrue(sentinel.read_verdict(self.state, tested)["passed"])

    def test_a_required_commit_is_tested_once_and_its_verdict_returned(self):
        self.tick()
        untested = self.commit("version bump")
        self.now += 120
        self.tick()
        self.assertFalse((self.state / "verdicts" / f"{untested}.json").exists())
        with patch.object(sentinel.time, "time", return_value=self.now):
            verdict = sentinel.require_tests(self.repo, self.state, untested)
        self.assertTrue(verdict["passed"])
        before = self.recorded_tests()
        self.assertEqual(sentinel.require_tests(self.repo, self.state, untested), verdict)
        self.assertEqual(self.recorded_tests(), before)
        (self.origin / "failing-ui").touch()
        failing = self.commit("break a test")
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", "main")
        self.assertFalse(sentinel.require_tests(self.repo, self.state, failing)["passed"])
        # The watcher then reports the tip without testing it again.
        self.now += 120
        self.tick()
        self.assertEqual(sum(sha == failing for sha, _ in self.recorded_tests()), len(sentinel.TEST_LANES))

    def test_passing_required_verdict_on_main_clears_open_test_failure_issue(self):
        self.tick()
        (self.origin / "failing-ui").touch()
        failing = self.commit("break a UI test")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        state_file = self.state / "state.json"
        self.assertTrue(json.loads(state_file.read_text())["tests_failing"])
        self.assertEqual(json.loads(state_file.read_text())["tested"], failing)

        # A passing requested verdict for an older commit must NOT clear the issue.
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, self.first)["passed"])
        self.assertNotIn("tests_pending", json.loads(state_file.read_text()))

        # A passing requested verdict for an unmerged side branch must NOT clear the issue.
        (self.origin / "failing-ui").unlink()
        self.command("git", "-C", str(self.origin), "checkout", "-q", "-b", "side-branch", failing)
        (self.origin / "side.txt").write_text("fix on side branch\n")
        self.command("git", "-C", str(self.origin), "add", "-A")
        self.command("git", "-C", str(self.origin), "commit", "-qm", "side branch fix")
        side_sha = self.command("git", "-C", str(self.origin), "rev-parse", "HEAD")
        self.command("git", "-C", str(self.origin), "checkout", "-q", "main")
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", "side-branch")
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, side_sha)["passed"])
        self.assertNotIn("tests_pending", json.loads(state_file.read_text()))

        # A passing requested verdict on main descending from the failing commit hands
        # off via tests_pending even when origin/main is stale locally, so the next
        # tick closes the issue without re-testing.
        (self.origin / "failing-ui").unlink()
        fixed = self.commit("fix the UI test on main")
        # Fetch the object without advancing origin/main so rev-parse succeeds on stale origin/main.
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", f"{fixed}:refs/tmp/fixed")
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, fixed)["passed"])
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], fixed)
        # Re-querying an already-cached passing verdict while tests_pending is cleared
        # (or already queued) still hands off cleanly when tests_failing is True.
        state = json.loads(state_file.read_text())
        state.pop("tests_pending")
        state["background_tests"] = {"sha": failing, "lanes": {"cli": {"status": 0, "seconds": 1}}}
        state_file.write_text(json.dumps(state))
        recorded = self.recorded_tests()
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, fixed)["passed"])
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], fixed)
        self.assertEqual(self.recorded_tests(), recorded)
        self.now += 120
        self.tick()
        after = json.loads(state_file.read_text())
        self.assertFalse(after["tests_failing"])
        self.assertEqual(after["tested"], fixed)
        self.assertEqual(after["tests_last_good"], fixed)
        self.assertNotIn("tests_pending", after)
        self.assertNotIn("background_tests", after)
        self.assertEqual(self.recorded_tests(), recorded)
        self.assertEqual((self.state / "test-issue.md").read_text(),
                         f"Main's tests pass at `{fixed}` in every lane.\n")
        self.assertIn(["issue", "close", str(after["test_issue"])],
                      self.recorded())

        # A newer commit after `fixed` is still tested normally once cooldown elapses.
        newer = self.commit("commit after recovery")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertEqual(json.loads(state_file.read_text())["tested"], newer)

    def test_exact_verdict_recovery_respects_pending_order(self):
        self.tick()
        state_file = self.state / "state.json"

        # Break main, report failure, then land fixed -> newer_failing -> newer_passing.
        (self.origin / "failing-ui").touch()
        failing1 = self.commit("break ui first")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        (self.origin / "failing-ui").unlink()
        fixed = self.commit("fix ui")
        (self.origin / "failing-ui").touch()
        failing2 = self.commit("break ui second")
        (self.origin / "failing-ui").unlink()
        newer_fixed = self.commit("fix ui second")
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", "main")

        # Seed verdicts for all three descending commits.
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertFalse(sentinel.require_tests(self.repo, self.state, failing2)["passed"])
            self.assertTrue(sentinel.require_tests(self.repo, self.state, newer_fixed)["passed"])
        # Newer passing pending must not be overwritten by older `fixed`.
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], newer_fixed)
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, fixed)["passed"])
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], newer_fixed)

        # Newer failing pending must also not be overwritten by older `fixed`.
        state = json.loads(state_file.read_text())
        state["tests_pending"] = failing2
        state_file.write_text(json.dumps(state))
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, fixed)["passed"])
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], failing2)

        # Unreported first failure (tests_failing=False, failing tests_pending) IS
        # superseded by a strictly newer passing commit so no stale issue opens.
        state = json.loads(state_file.read_text())
        state["tests_failing"] = False
        state["tested"] = self.first
        state["tests_pending"] = failing2
        state_file.write_text(json.dumps(state))
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, newer_fixed)["passed"])
        self.assertEqual(json.loads(state_file.read_text())["tests_pending"], newer_fixed)
        before_gh = len(self.recorded())
        self.now += 120
        self.tick()
        after = json.loads(state_file.read_text())
        self.assertFalse(after["tests_failing"])
        self.assertEqual(after["tested"], newer_fixed)
        self.assertEqual(after["tests_last_good"], newer_fixed)
        self.assertEqual(len(self.recorded()), before_gh)

    def test_an_exact_verdict_is_reported_during_infrastructure_backoff(self):
        self.tick()
        state_file = self.state / "state.json"
        state = json.loads(state_file.read_text())
        state["tests_retry_after"] = self.now + 1800
        state_file.write_text(json.dumps(state))
        tip = self.commit("version bump during retry backoff")
        self.now += 120
        self.tick()
        with patch.object(sentinel.time, "time", return_value=self.now):
            self.assertTrue(sentinel.require_tests(self.repo, self.state, tip)["passed"])
        recorded = self.recorded_tests()
        self.now += 120
        self.tick()
        self.assertEqual(json.loads(state_file.read_text())["tested"], tip)
        self.assertEqual(self.recorded_tests(), recorded)

    def test_the_issue_shows_each_failure_and_the_lane_command_without_passing_tests(self):
        self.tick()
        (self.origin / "failing-ui").touch()
        self.commit("break a UI test")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        body = (self.state / "test-issue.md").read_text()
        self.assertIn("test lane_breaks ... FAILED", body)
        self.assertIn("the reason it broke", body)
        self.assertIn("error: 1 target failed:", body)
        self.assertNotIn("passing_number_", body)
        self.assertNotIn("later_number_", body)
        self.assertIn(f"`{self.UI_TEST_SETTINGS} scripts/cargo-gate test --locked --all-targets --no-fail-fast "
                      + " ".join(sentinel.TEST_LANES["ui"]) + "`", body)

    def test_the_issue_keeps_child_stderr_after_a_nested_libtest_summary(self):
        self.state.mkdir(exist_ok=True)
        logs = self.state / "logs"
        logs.mkdir()
        log = logs / f"{self.first}-test-host.log"
        log.write_text(
            "     Running unittests src/lib.rs (target/deps/host-fixture)\n"
            "test coordinator ... FAILED\n"
            "test neighbor ... ok\n"
            "failures:\n"
            "---- coordinator stdout ----\n"
            "thread 'coordinator' panicked at src/fixture.rs:10:9:\n"
            "running 1 test\n"
            "test coordinator ... FAILED\n"
            "failures:\n"
            "    coordinator\n"
            "test result: FAILED. 0 passed; 1 failed; 0 ignored\n"
            "\n"
            "thread 'coordinator' panicked at src/fixture.rs:42:7:\n"
            "The fixture refused its expected successor\n"
            "failures:\n"
            "    coordinator\n"
            "test result: FAILED. 1 passed; 1 failed; 0 ignored\n"
            "error: test failed, to rerun pass `-p cagents --lib`\n"
            "     Running tests/next.rs (target/deps/next)\n"
            "test unrelated ... ok\n"
            "test result: ok. 1 passed; 0 failed; 0 ignored\n"
            "error: 1 target failed:\n"
            "    `-p cagents --lib`\n"
        )
        verdict = {
            "sha": self.first,
            "passed": False,
            "lanes": {"host": {"status": 101, "seconds": 1}},
        }
        with patch.object(sentinel, "github"):
            sentinel.report_tests(self.state, {"test_issue": 1}, verdict)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn("src/fixture.rs:42:7", body)
        self.assertIn("The fixture refused its expected successor", body)
        self.assertIn("error: 1 target failed:", body)
        self.assertNotIn("test neighbor ... ok", body)
        self.assertNotIn("test unrelated ... ok", body)

    def test_lanes_get_their_settings_and_none_of_the_callers_test_variables(self):
        with patch.dict(os.environ, RUST_TEST_THREADS="64", RUST_MIN_STACK="1", CAGENTS_TEST_FIXTURE="leaked"):
            self.tick()
        lanes = {lane: given for _, lane, *given
                 in (json.loads(line) for line in (self.root / "tests").read_text().splitlines())}
        self.assertEqual(lanes.pop("ui"), ["fw16", "8", str(sentinel.lane_manifest.WINDOW_STACK), None])
        self.assertTrue(lanes)
        for lane, given in lanes.items():
            self.assertEqual(given, ["fw16", None, None, None], lane)

    def test_a_ui_failure_reports_the_command_that_ran(self):
        command = ["scripts/cargo-gate", "test", "--locked", "--all-targets", "--no-fail-fast",
                   "--no-default-features", "-p", "cagents-ui", "--features",
                   "cagents/ui,cagents-ui/browser-protocol-fixture"]
        self.state.mkdir(exist_ok=True)
        verdict = {"sha": self.first, "passed": False,
                   "lanes": {"ui": {"status": 101, "seconds": 1, "command": command}}}
        with patch.object(sentinel, "github"):
            sentinel.report_tests(self.state, {"test_issue": 1}, verdict)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn(f"`{self.UI_TEST_SETTINGS} {' '.join(command)}`", body)

    def test_a_lane_stopped_outside_the_code_keeps_no_verdict_and_is_tested_again_later(self):
        self.tick()
        (self.origin / "refused-host").touch()
        refused = self.commit("merge while the build host is full")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        self.assertFalse((self.state / "verdicts" / f"{refused}.json").exists())
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))
        state = json.loads((self.state / "state.json").read_text())
        self.assertNotEqual(state.get("tested"), refused)
        before = self.recorded_tests()
        self.now += 120
        self.tick()
        self.assertEqual(self.recorded_tests(), before)
        self.now += 1800
        self.tick()
        self.assertGreater(len(self.recorded_tests()), len(before))
        # Required directly, it reports the stop as neither pass nor failure.
        verdict = sentinel.require_tests(self.repo, self.state, refused)
        self.assertEqual(verdict["outside_code"], ["host"])
        self.assertFalse((self.state / "verdicts" / f"{refused}.json").exists())

    def stray_fixture_root(self, marker_exists=True):
        root = self.root / "scratch-repo" / "tmp"
        root.mkdir(parents=True)
        marker = root.parent / ".git"
        if marker_exists:
            marker.symlink_to("missing-gitdir")
        (self.origin / "fixture-root-host").write_text(f"{root}\n")
        return root, marker

    def test_fixtures_refusing_a_preexisting_marker_above_tmpdir_defer_the_verdict(self):
        self.tick()
        root, marker = self.stray_fixture_root()
        refused = self.commit("merge while a stray marker exists")
        self.now += 120
        with patch.dict(os.environ, TMPDIR=str(root)):
            self.tick()
            verdict = sentinel.require_tests(self.repo, self.state, refused)
        self.assertEqual(verdict["outside_code"], ["host"])
        self.assertFalse((self.state / "verdicts" / f"{refused}.json").exists())
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))
        log = (self.state / "logs" / f"{refused}-test-host.log").read_text()
        self.assertIn(f"enclosing Git marker {marker} exists;", next(
            line for line in log.splitlines() if "unsafe test fixture root" in line))

    def test_a_fixture_inside_the_checkout_reports_the_outer_repository_marker_as_a_failure(self):
        checkout = self.repo / ".worktrees" / "main-build-sentinel"
        (self.origin / "fixture-root-host").write_text(f"{checkout}\n")
        failing = self.commit("a test that uses a checkout as its fixture root")
        with patch.dict(os.environ, TMPDIR=str(checkout)):
            verdict = sentinel.require_tests(self.repo, self.state, failing)
        self.assertNotIn("outside_code", verdict)
        self.assertFalse(verdict["passed"])
        log = (self.state / "logs" / f"{failing}-test-host.log").read_text()
        self.assertIn(f"enclosing Git marker {self.repo / '.git'} exists;", next(
            line for line in log.splitlines() if "unsafe test fixture root" in line))

    def test_a_marker_created_during_the_lane_stays_a_failure(self):
        root, marker = self.stray_fixture_root(marker_exists=False)
        (self.origin / "create-git-marker-host").write_text(f"{marker}\n")
        failing = self.commit("a test that creates a marker above TMPDIR")
        with patch.dict(os.environ, TMPDIR=str(root)):
            verdict = sentinel.require_tests(self.repo, self.state, failing)
        self.assertNotIn("outside_code", verdict)
        self.assertFalse(verdict["passed"])
        self.assertTrue(marker.is_dir())

    def test_an_environmental_refusal_alongside_another_test_failure_keeps_a_failed_verdict(self):
        root, marker = self.stray_fixture_root()
        (self.origin / "failing-host").touch()
        failing = self.commit("a test fails while a stray marker exists")
        with patch.dict(os.environ, TMPDIR=str(root)):
            self.tick()
        verdict = json.loads((self.state / "verdicts" / f"{failing}.json").read_text())
        self.assertFalse(verdict["passed"])
        self.assertNotIn("outside_code", verdict)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn(f"enclosing Git marker {marker} exists;", body)
        self.assertIn("test lane_breaks ... FAILED", body)
        self.assertIn("the reason it broke", body)

    def test_repeated_environmental_refusals_across_main_commits_keep_a_failed_verdict(self):
        root, marker = self.stray_fixture_root()
        verdicts = self.state / "verdicts"
        with patch.dict(os.environ, TMPDIR=str(root)):
            for attempt in range(3):
                deferred = self.commit(f"merge during stray marker deferral {attempt + 1}")
                self.tick()
                self.assertIn([deferred, "host"], self.recorded_tests())
                self.assertFalse((verdicts / f"{deferred}.json").exists())
                self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))
                self.now += 1800

            # An infrastructure stop with the same marker still present preserves the streak.
            stop = self.origin / "refused-host"
            stop.touch()
            refused = self.commit("merge while the build host is full")
            self.tick()
            self.assertIn([refused, "host"], self.recorded_tests())
            self.assertFalse((verdicts / f"{refused}.json").exists())
            self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))
            self.now += 1800

            stop.unlink()
            failing = self.commit("merge after the build host recovers")
            self.tick()
        verdict = json.loads((verdicts / f"{failing}.json").read_text())
        self.assertFalse(verdict["passed"])
        self.assertNotIn("outside_code", verdict)
        body = (self.state / "test-issue.md").read_text()
        self.assertIn(str(marker), body)
        self.assertRegex(body, r"(?i)stray \.git")

    def test_a_marker_only_lane_and_an_ordinary_failing_lane_keep_a_failed_verdict(self):
        root, marker = self.stray_fixture_root()
        deferred = self.commit("merge while a stray marker exists")
        failure = self.origin / "failing-ui"
        verdicts = self.state / "verdicts"
        with patch.dict(os.environ, TMPDIR=str(root)):
            # Leave one deferral in reserve so the mixed failure must record its own verdict.
            for _ in range(2):
                self.tick()
                self.assertFalse((verdicts / f"{deferred}.json").exists())
                self.now += 1800

            failure.touch()
            failing = self.commit("a UI test fails while host fixtures refuse the marker")
            self.tick()
            verdict = json.loads((verdicts / f"{failing}.json").read_text())
            self.assertFalse(verdict["passed"])
            self.assertNotIn("outside_code", verdict)
            self.assertEqual(verdict["lanes"]["host"]["stray_git_markers"], [str(marker)])
            self.assertEqual(verdict["lanes"]["ui"]["status"], sentinel.CODE_FAILURE)
            body = (self.state / "test-issue.md").read_text()
            self.assertIn(f"enclosing Git marker {marker} exists;", body)
            self.assertIn("the reason it broke", body)

            failure.unlink()
            recovered = self.commit("fix the UI test while the marker persists")
            self.now += sentinel.TEST_PASS_COOLDOWN
            for _ in range(3):
                self.tick()
                self.assertFalse((verdicts / f"{recovered}.json").exists())
                self.now += 1800
            self.assertEqual(self.recorded_tests().count([recovered, "host"]), 3)

    def test_replacing_a_marker_at_the_same_path_restarts_deferrals(self):
        root, marker = self.stray_fixture_root()
        failing = self.commit("merge while a stray marker exists")
        with patch.dict(os.environ, TMPDIR=str(root)):
            for _ in range(3):
                verdict = sentinel.require_tests(self.repo, self.state, failing)
                self.assertEqual(verdict["outside_code"], ["host"])
            replacement = marker.with_name(".git-replacement")
            replacement.symlink_to("different-missing-gitdir")
            replacement.replace(marker)
            verdict = sentinel.require_tests(self.repo, self.state, failing)
        self.assertEqual(verdict["outside_code"], ["host"])
        self.assertFalse((self.state / "verdicts" / f"{failing}.json").exists())

    def test_a_removed_verdict_is_tested_again_by_the_watcher(self):
        self.tick()
        tip = json.loads((self.state / "state.json").read_text())["tested"]
        before = len(self.recorded_tests())
        (self.state / "verdicts" / f"{tip}.json").unlink()
        self.now += 120
        self.tick()
        self.assertEqual(len(self.recorded_tests()), 2 * before)
        self.assertTrue((self.state / "verdicts" / f"{tip}.json").exists())

    def test_files_a_test_leaves_in_the_checkout_do_not_stop_later_checks(self):
        (self.origin / "litter-cli").touch()
        self.commit("a test that litters")
        self.tick()
        checkout = self.repo / ".worktrees" / "main-build-sentinel"
        self.assertFalse((checkout / "left-by-a-test").exists())
        merged = self.commit("merge after it")
        self.now += 120
        self.tick()
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], merged)

    def test_untracked_build_artifacts_are_cleaned_before_checking_the_next_commit(self):
        (self.origin / ".gitignore").write_text("/ignored-build-output\n")
        self.commit("ignore build output")
        self.tick()
        checkout = self.repo / ".worktrees/main-build-sentinel"
        artifact = checkout / "vendor/libsqlite3-sys/a.o"
        artifact.parent.mkdir(parents=True)
        artifact.touch()
        target = checkout / "target"
        target.mkdir()
        (target / "warm-cache").touch()
        ignored = checkout / "ignored-build-output"
        ignored.touch()

        merged = self.commit("merge after the compiler probe")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()

        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], merged)
        self.assertIn([merged, "daemon"], [entry[:2] for entry in self.recorded()])
        self.assertIn([merged, "cli"], self.recorded_tests())
        self.assertFalse(artifact.exists())
        self.assertTrue((target / "warm-cache").exists())
        self.assertTrue(ignored.exists())
        self.assertFalse(any(entry[0] == "issue" for entry in self.recorded()))

    def test_a_checkout_stopped_before_moving_head_is_finished_rather_than_reported(self):
        self.tick()
        (self.origin / "added-later").write_text("new\n")
        later = self.commit("a commit the checkout reaches")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()
        checkout = self.repo / ".worktrees/main-build-sentinel"
        # A checkout back to the first commit that wrote its files and index
        # but stopped before HEAD moved, as when Git cannot take HEAD's lock.
        self.command("git", "-C", str(checkout), "read-tree", "--reset", "-u", self.first)
        self.assertEqual(self.command("git", "-C", str(checkout), "rev-parse", "HEAD"), later)
        self.assertFalse((checkout / "added-later").exists())
        merged = self.commit("merge after the interrupted checkout")
        self.now += sentinel.TEST_PASS_COOLDOWN
        self.tick()

        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], merged)
        self.assertEqual(self.command("git", "-C", str(checkout), "status", "--porcelain"), "")
        self.assertFalse(any(entry[0] == "issue" for entry in self.recorded()))

    def test_a_staged_edit_that_matches_no_main_commit_still_stops_the_watcher(self):
        self.tick()
        checkout = self.repo / ".worktrees/main-build-sentinel"
        manifest = checkout / "Cargo.toml"
        changed = manifest.read_text() + "# retain this staged edit\n"
        manifest.write_text(changed)
        self.command("git", "-C", str(checkout), "add", "Cargo.toml")
        self.commit("merge while the watcher is blocked")
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, r"sentinel checkout is dirty[\s\S]*Cargo\.toml"):
            self.tick()
        self.assertEqual(manifest.read_text(), changed)

    def test_a_tracked_edit_stops_the_watcher_and_is_reported_once_until_recovery(self):
        self.tick()
        checkout = self.repo / ".worktrees/main-build-sentinel"
        manifest = checkout / "Cargo.toml"
        original = manifest.read_text()
        changed = original + "# retain this edit\n"
        manifest.write_text(changed)
        merged = self.commit("merge while the watcher is blocked")

        for _ in range(2):
            self.now += 120
            with self.assertRaisesRegex(RuntimeError, r"sentinel checkout is dirty[\s\S]*Cargo\.toml"):
                self.tick()
            # The fetch cooldown skips this tick even though the edit is still there.
            self.tick()
        self.assertEqual(manifest.read_text(), changed)
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], self.first)
        notifications = [entry for entry in self.recorded() if entry[0] == "issue"]
        self.assertEqual([entry[1] for entry in notifications], ["list", "create"])
        issue = notifications[-1]
        self.assertIn("Cargo.toml", issue[issue.index("--body") + 1])

        manifest.write_text(original)
        self.now += 120
        self.tick()
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], merged)
        notifications = [entry for entry in self.recorded() if entry[0] == "issue"]
        self.assertEqual([entry[1] for entry in notifications], ["list", "create", "edit", "comment", "close"])
        self.assertIn("recovered", notifications[2][4])
        self.assertEqual(notifications[3][2], "42")

    def test_watcher_recovery_closes_the_issue_once_across_a_failed_call(self):
        self.state.mkdir()
        calls = []
        failing = {"close"}

        def github(path, state, method, where, /, **fields):
            does = {("GET", None): "list", ("POST", None): "comment" if where.endswith("/comments") else "create",
                    ("PATCH", None): "edit", ("PATCH", "open"): "reopen", ("PATCH", "closed"): "close"}[
                        method, fields.get("state")]
            calls.append(does)
            if does in failing:
                raise sentinel.GitHubNotificationError("fixture outage")
            return {"items": [], "number": 42}

        def status(error=None):
            self.now += 120
            with patch.object(sentinel.time, "time", side_effect=lambda: self.now):
                sentinel.report_watcher_status(self.state, "fixture/repository", error)

        with patch.object(sentinel, "github", side_effect=github):
            status(RuntimeError("first"))
            status()
            self.assertEqual(calls, ["list", "create", "edit", "comment", "close"])
            # The same error returning before the close succeeded is reported again.
            calls.clear()
            status(RuntimeError("first"))
            self.assertEqual(calls, ["reopen"])
            calls.clear()
            status()
            failing.clear()
            status()
            status()
        self.assertEqual(calls, ["edit", "comment", "close", "close"])
        self.assertEqual(json.loads((self.state / "watcher-issue.json").read_text()),
                         {"github_repository": "fixture/repository", "issue": 42})

    def test_a_comment_posted_though_its_answer_was_lost_is_not_posted_again(self):
        self.state.mkdir()
        path = self.state / "watcher-issue.json"

        def status(error=None, **environment):
            """What a tick did to the issue, once it ended with ERROR or without one."""
            self.now += 3600
            before = len(self.recorded()) if self.calls.exists() else 0
            at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(self.now))
            with (patch.object(sentinel.time, "time", side_effect=lambda: self.now), contextlib.redirect_stderr(io.StringIO()),
                  patch.dict(os.environ, {name: value or at for name, value in environment.items()})):
                sentinel.report_watcher_status(self.state, "fixture/repository", error)
            return [entry[1] for entry in self.recorded()[before:] if entry[0] == "issue"]

        self.assertEqual(status(RuntimeError("first")), ["list", "create"])
        # Its connection ended before any answer, or within one.
        for lost in ({"SENTINEL_COMMENT_POSTED": ""}, {"SENTINEL_COMMENT_POSTED": "", "SENTINEL_CUT_SHORT": "1"}):
            with self.subTest(lost=lost):
                incident = json.loads(path.read_text()) | {"error": "RuntimeError: again", "reported": True}
                incident.pop("recovered", None)
                path.write_text(json.dumps(incident))
                if "SENTINEL_CUT_SHORT" in lost:
                    # The edit before it is answered.
                    sent = sentinel.github
                    with patch.object(sentinel, "github", side_effect=lambda *a, **k: {} if a[2] == "PATCH" else sent(*a, **k)):
                        self.assertEqual(status(**lost), ["comment"])
                else:
                    self.assertEqual(status(**lost), ["edit", "comment"])
                self.assertEqual(status(), ["edit", "close"])
                self.assertEqual(json.loads(path.read_text()), {"github_repository": "fixture/repository", "issue": 42})
        # One that says the same of an earlier recovery is not this one, which never arrived.
        status(RuntimeError("third"))
        self.assertEqual(status(SENTINEL_COMMENT_FAIL="1"), ["edit", "comment"])
        self.assertEqual(status(), ["edit", "comment", "close"])
        # Nor is one posted before the watcher stopped again, over the same error or another.
        for error in ("fourth", "fifth"):
            with self.subTest(error=error):
                status(RuntimeError("fourth"))
                self.assertEqual(status(SENTINEL_COMMENT_POSTED=""), ["edit", "comment"])
                status(RuntimeError(error))
                self.assertEqual(status(), ["edit", "comment", "close"])

    def test_an_answer_cut_short_is_a_report_that_failed(self):
        self.commit("broken", broken="ui")
        with patch.dict(os.environ, SENTINEL_CUT_SHORT="1"), \
                self.assertRaisesRegex(sentinel.GitHubNotificationError, "HTTP 201, but its answer was cut short"):
            self.tick()
        self.assertFalse((self.state / "watcher-issue.json").exists())
        self.assertIn("pending", self.saved())

    def test_release_bundles_that_stopped_coming_are_reported_until_they_resume(self):
        prebuilder = self.root / "prebuild-release"
        answer = self.root / "answer"
        prebuilder.write_text(f"""#!/bin/sh
echo "$CAGENTS_PREBUILD_HANDED_OVER $*" >> {self.root}/asked
cat {answer}
""")
        prebuilder.chmod(0o755)
        store = self.root / "prebuilt"
        self.tick()

        def issues(problem=None, healthy=True, after=sentinel.PREBUILD_CHECK_SECONDS, text=None):
            answer.write_text(text if text is not None else json.dumps(
                {"healthy": healthy if problem is None else False, "problem": problem}))
            before = len(self.recorded())
            self.now += after
            with patch.object(sentinel, "PREBUILDER", prebuilder), patch.object(sentinel, "PREBUILD_STORE", store):
                self.tick()
            return [entry for entry in self.recorded()[before:] if entry[0] == "issue"]

        # A host that makes no bundles is not asked for any.
        self.assertEqual(issues("nothing is built"), [])
        self.assertFalse((self.root / "asked").exists())
        store.mkdir()
        self.assertEqual(issues(), [])
        self.assertEqual((self.root / "asked").read_text(),
                         f"1 --repository {self.repo} --store {store} --sentinel-state {self.state} status --json\n")
        # Asked hourly, however often it ticks.
        self.assertEqual(issues("the cache is refused", after=120), [])
        opened = issues("the cache is refused")
        self.assertEqual([entry[1] for entry in opened], ["list", "create"])
        self.assertIn(sentinel.PREBUILD_TITLE, opened[1])
        self.assertIn("the cache is refused", opened[1][opened[1].index("--body") + 1])
        self.assertEqual(issues("the cache is refused"), [])
        self.assertEqual([entry[1] for entry in issues("another reason")], ["edit", "reopen"])
        self.assertEqual(issues(healthy=None), [])
        self.assertEqual([entry[1] for entry in issues()], ["edit", "comment", "close"])
        self.assertEqual(issues(), [])
        # A prebuilder that can't answer is a problem of its own.
        broken = issues(text="Traceback")
        self.assertEqual([entry[1] for entry in broken], ["edit", "reopen"])
        self.assertIn("status exited 0", broken[0][broken[0].index("--body") + 1])
        prebuilder.chmod(0o644)
        broken = issues()
        self.assertEqual([entry[1] for entry in broken], ["edit", "reopen"])
        self.assertIn("can't run: Permission denied", broken[0][broken[0].index("--body") + 1])

    def test_a_failed_github_run_has_an_issue_until_a_later_run_passes(self):
        rust, mobile = ".github/workflows/rust.yml", ".github/workflows/mobile.yml"

        def issues(said):
            self.github_runs = said
            before = len(self.recorded()) if self.calls.exists() else 0
            self.now += 120
            self.tick()
            return [entry for entry in self.recorded()[before:] if entry[0] == "issue"]

        passed = {"opening": "", "detail": None, "recovery": "GitHub's Rust run 8 passed."}
        self.assertEqual(issues({rust: passed}), [])
        failed = {"opening": "GitHub's Rust run 9 failed.", "detail": "Run 9\n\nRust cli: failed in Test"}
        opened = issues({rust: failed, mobile: passed})
        self.assertEqual([entry[1] for entry in opened], ["list", "create"])
        self.assertIn("Main GitHub sentinel: Rust failed", opened[1])
        body = opened[1][opened[1].index("--body") + 1]
        self.assertTrue(body.startswith("GitHub's Rust run 9 failed.\n\n```text\nRun 9\n"), body)
        self.assertEqual(issues({rust: failed}), [])
        self.assertEqual([entry[1] for entry in issues({rust: failed | {"detail": "Run 10"}})], ["edit", "reopen"])
        closed = issues({rust: passed})
        self.assertEqual([entry[1] for entry in closed], ["edit", "comment", "close"])
        self.assertIn("GitHub's Rust run 8 passed.", closed[1])
        self.assertEqual(issues({rust: passed}), [])

    def test_an_open_issue_gets_one_comment_on_each_new_failure(self):
        rust, state = ".github/workflows/rust.yml", self.state / "github-run-rust.json"

        def issues(number, *failing, known=True, at=self.first, **more):
            """The calls once run NUMBER failed with the tests FAILING, whether or not what is `known` says which."""
            found = {f"test {test}": {"says": f"test {test}", "search": ["-G", test, "--"], "passed": None, "sha": at,
                                      "run": f"Rust run {number}"} for test in failing}
            self.github_runs = {rust: {"opening": "Failed.", "detail": f"Run {number}"} | ({"found": found} if known else {}) | more}
            before = len(self.recorded()) if self.calls.exists() else 0
            self.now += 120
            with contextlib.redirect_stderr(io.StringIO()):
                self.tick()
            return [entry for entry in self.recorded()[before:] if entry[0] == "issue"]

        def said(calls):
            return [entry[1] for entry in calls]

        self.assertEqual(said(issues(1, "a", "b")), ["list", "create"])
        # A later run or a retry that fails with the same, in another order or in part.
        self.assertEqual(said(issues(2, "b", "a")), ["edit", "reopen"])
        self.assertEqual(said(issues(3, "a")), ["edit", "reopen"])
        self.assertEqual(said(issues(4, "a", "b")), ["edit", "reopen"])
        # A comment that fails is tried again, alone.
        with patch.dict(os.environ, SENTINEL_COMMENT_FAIL="1"):
            self.assertEqual(said(issues(5, "a", "c", "d")), ["edit", "reopen", "comment"])
        [comment] = issues(5, "a", "c", "d")
        self.assertEqual(comment[:3], ["issue", "comment", "42"])
        self.assertEqual(comment[comment.index("--body") + 1], "New in GitHub's Rust run 5:\n\n```text\ntest c\ntest d\n```")
        self.assertEqual(issues(5, "a", "c", "d"), [])
        # Once it closes, the next failure opens it anew with all it has to say.
        self.assertEqual(said(issues(6, detail=None, recovery="Passed.")), ["edit", "comment", "close"])
        self.assertNotIn("seen", json.loads(state.read_text()))
        self.assertEqual(said(issues(7, "e")), ["edit", "reopen"])
        self.assertEqual(said(issues(8, "a", "e")), ["edit", "reopen", "comment"])
        # What an earlier sentinel had posted is not news, nor is what it doesn't say.
        incident = json.loads(state.read_text())
        del incident["seen"]
        state.write_text(json.dumps(incident))
        self.assertEqual(issues(8, "a", known=False), [])
        self.assertEqual(issues(8, "a"), [])
        self.assertEqual(said(issues(9, "a", "f")), ["edit", "reopen", "comment"])
        # One that is back after its lane passed, while another lane kept the issue open, is told again, once.
        with patch.object(sentinel.github_runs, "returned", side_effect=lambda _, seen_at, entry: seen_at != entry["sha"]) as returned:
            self.assertEqual(said(issues(10, "a", at="b" * 40)), ["edit", "reopen", "comment"])
            self.assertEqual(issues(10, "a", at="b" * 40), [])
            self.assertEqual(json.loads(state.read_text())["seen"], {"test a": "b" * 40, "test f": self.first})
        self.assertEqual(returned.call_args.args[0], self.repo)

    def test_a_long_tick_reads_github_again_after_each_lane(self):
        failed = {".github/workflows/rust.yml": {"opening": "Failed.", "detail": "Run 9"}}
        # The run fails once the tick has begun and checked its first lane.
        self.reading.side_effect = lambda *_: failed if self.reading.call_count > 1 else {}
        self.tick()
        recorded = self.recorded()
        created = next(index for index, entry in enumerate(recorded) if entry[:2] == ["issue", "create"])
        lanes = [index for index, entry in enumerate(recorded) if entry[0] == self.first]
        # The issue is opened while the tick goes on, not once it ends.
        self.assertTrue(lanes[0] < created < lanes[1], recorded)
        self.assertGreater(self.reading.call_count, len(lanes))

    def test_github_that_cannot_be_read_does_not_stop_a_tick(self):
        self.reading.side_effect = ValueError("fixture")
        with contextlib.redirect_stderr(io.StringIO()) as said:
            self.tick()
        self.assertIn("could not be read: ValueError('fixture')", said.getvalue())
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], self.first)

    def test_checkout_cannot_overwrite_an_ignored_file_that_the_new_tip_tracks(self):
        filename = "ignored-build-output"
        (self.origin / ".gitignore").write_text(f"/{filename}\n")
        baseline = self.commit("ignore build output")
        self.tick()
        output = self.repo / ".worktrees/main-build-sentinel" / filename
        output.write_text("keep the existing output\n")
        (self.origin / filename).write_text("main tracks this file now\n")
        self.command("git", "-C", str(self.origin), "add", "-f", filename)
        self.commit("track a previously ignored path")

        self.now += 120
        with self.assertRaises(subprocess.CalledProcessError):
            self.tick()
        self.assertEqual(output.read_text(), "keep the existing output\n")
        self.assertEqual(json.loads((self.state / "state.json").read_text())["checked"], baseline)
        issue = next(entry for entry in self.recorded() if entry[:2] == ["issue", "create"])
        self.assertIn(filename, issue[issue.index("--body") + 1])

    def test_watcher_error_is_reported_with_unreadable_build_state(self):
        self.state.mkdir()
        state_path = self.state / "state.json"
        state_path.write_text("{")
        with self.assertRaises(json.JSONDecodeError):
            self.tick()
        issue = next(entry for entry in self.recorded() if entry[:2] == ["issue", "create"])
        self.assertIn("JSONDecodeError", issue[issue.index("--body") + 1])
        self.assertEqual(state_path.read_text(), "{")

    def test_an_unpublished_watcher_error_is_retried_after_recovery_and_rate_limit_reset(self):
        self.state.mkdir()
        state_path = self.state / "state.json"
        state_path.write_text("{")
        with patch.dict(os.environ, SENTINEL_RATE_LIMIT=json.dumps({"X_RateLimit_Remaining": 0, "X_RateLimit_Reset": 9_999_999_999})):
            with self.assertRaises(json.JSONDecodeError):
                self.tick()
        before = self.recorded()
        self.assertEqual(before[-1][:2], ["issue", "list"])
        self.assertEqual(state_path.read_text(), "{")

        state_path.unlink()
        self.now += 120
        self.tick()
        self.assertTrue(sentinel.read_verdict(self.state, self.first)["passed"])
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))

        self.now = 10_000_000_000
        self.tick()
        issue = next(entry for entry in self.recorded() if entry[:2] == ["issue", "create"])
        body = issue[issue.index("--body") + 1]
        self.assertIn("JSONDecodeError", body)
        self.assertIn("recovered", body)
        self.assertEqual([entry[1] for entry in self.recorded() if entry[0] == "issue"][-2:], ["create", "close"])

    def test_an_ordinary_directory_cannot_redirect_checkout_cleanup_to_the_parent(self):
        checkout = self.repo / ".worktrees/main-build-sentinel"
        checkout.mkdir(parents=True)
        local_file = self.repo / "local-file"
        local_file.touch()
        with self.assertRaisesRegex(RuntimeError, "not the sentinel worktree"):
            self.tick()
        self.assertTrue(local_file.exists())
        self.assertEqual(self.command("git", "-C", str(self.repo), "symbolic-ref", "--short", "HEAD"), "main")

    def test_a_required_commit_not_yet_fetched_is_fetched_and_the_checkout_returned(self):
        self.tick()
        checked = json.loads((self.state / "state.json").read_text())["checked"]
        unfetched = self.commit("version bump just pushed")
        verdict = sentinel.require_tests(self.repo, self.state, unfetched)
        self.assertTrue(verdict["passed"])
        self.assertEqual(verdict["sha"], unfetched)
        checkout = self.repo / ".worktrees" / "main-build-sentinel"
        self.assertEqual(self.command("git", "-C", str(checkout), "rev-parse", "HEAD"), checked)

    def test_a_kept_verdict_is_returned_while_a_tick_holds_the_locks(self):
        self.tick()
        tip = json.loads((self.state / "state.json").read_text())["tested"]
        with ((self.repo / ".worktrees" / ".main-build-sentinel.lock").open("a") as checkout_lock,
              (self.state / "lock").open("a") as lock):
            fcntl.flock(checkout_lock, fcntl.LOCK_EX)
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertTrue(sentinel.require_tests(self.repo, self.state, tip)["passed"])

    def test_a_new_verdict_is_returned_before_the_watcher_releases_its_locks(self):
        self.tick()
        tip = self.first
        verdict = self.state / "verdicts" / f"{tip}.json"
        saved = verdict.read_text()
        verdict.unlink()
        with ((self.repo / ".worktrees" / ".main-build-sentinel.lock").open("a") as checkout_lock,
              (self.state / "lock").open("a") as lock):
            fcntl.flock(checkout_lock, fcntl.LOCK_EX)
            fcntl.flock(lock, fcntl.LOCK_EX)

            def publish(seconds):
                self.assertEqual(seconds, 1)
                self.assertFalse(verdict.exists())
                verdict.write_text(saved)

            with patch.object(sentinel.time, "sleep", side_effect=publish) as sleep:
                self.assertTrue(sentinel.require_tests(self.repo, self.state, tip)["passed"])
                sleep.assert_called_once()

    def with_isolation_check(self):
        """Commits a lane-isolation check that records its runs and fails
        where the checkout has `leaky`, as when a lane resolves another's graph."""
        script = self.origin / "scripts/check-lane-isolation"
        script.write_text('''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
sha = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
with open(os.environ['SENTINEL_CALLS'], 'a') as out:
    out.write(json.dumps(['check-lane-isolation', sha]) + '\\n')
if Path('leaky').exists():
    print('check-lane-isolation: the ui lane resolves Ghostty (ghostty-vt-sys)', file=sys.stderr)
    sys.exit(1)
print('check-lane-isolation: 6 lanes resolve only their own graphs')
''')
        script.chmod(0o755)
        return self.commit("check lane isolation")

    def isolation_runs(self):
        return [entry for entry in self.recorded() if entry[0] == "check-lane-isolation"]

    def test_a_commit_with_the_isolation_check_runs_it_after_its_lanes(self):
        self.tick()
        # One from before the check has nothing to run.
        self.assertEqual(self.isolation_runs(), [])
        tip = self.with_isolation_check()
        self.now += 120
        self.tick()
        runs = [entry[:2] for entry in self.recorded() if tip in entry[:2]]
        self.assertEqual(runs, [[tip, lane] for lane in sentinel.LANES] + [["check-lane-isolation", tip]])
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["last_good"], tip)
        self.assertIn("6 lanes resolve only their own graphs",
                      (self.state / "logs" / f"{tip}-isolation.log").read_text())

    def test_a_commit_resolving_another_lanes_graph_fails_but_is_still_built_and_tested(self):
        self.tick()
        self.with_isolation_check()
        (self.origin / "leaky").touch()
        leaky = self.commit("ghostty in the ui")
        self.now += 120
        self.tick()
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual((state["checked"], state["compiled"], state["last_good"]), (leaky, leaky, self.first))
        body = (self.state / "issue.md").read_text()
        self.assertIn("- isolation: exit 1", body)
        self.assertIn("the ui lane resolves Ghostty", body)
        self.assertNotIn([leaky, "cli"], self.recorded_tests())
        # Isolation failure is reported during the cooldown. The commit
        # still compiled, so its tests run once eligible.
        self.now += sentinel.TEST_PASS_COOLDOWN - 120
        self.tick()
        self.assertIn([leaky, "cli"], self.recorded_tests())
        (self.origin / "leaky").unlink()
        fixed = self.commit("ghostty back in the host")
        self.now += 120
        self.tick()
        self.assertTrue(any(entry[:3] == ["issue", "comment", "42"] and f"Recovered at `{fixed}`" in entry[4]
                            for entry in self.recorded()))

    def test_a_killed_isolation_check_found_no_leak(self):
        self.tick()
        self.with_isolation_check()
        script = self.origin / "scripts/check-lane-isolation"
        finds = script.read_text()
        script.write_text("#!/bin/sh\nkill -KILL $$\n")
        self.commit("a check that is killed")
        self.now += 120
        with self.assertRaisesRegex(RuntimeError, "isolation with status -9"):
            self.tick()
        self.assertEqual(self.saved()["checked"], self.first)
        self.assertFalse((self.state / "issue.md").exists())
        script.write_text(finds)
        fixed = self.commit("a check that ends")
        self.now += 120
        self.tick()
        self.assertEqual(self.saved()["last_good"], fixed)

    def test_a_leak_is_bisected_like_a_lane_to_the_commit_that_made_it(self):
        self.tick()
        # A commit from before the check, between the passing one and the tip.
        before = self.commit("merge one")
        self.with_isolation_check()
        self.commit("merge three")
        (self.origin / "leaky").touch()
        leaky = self.commit("ghostty in the ui")
        self.commit("merge five")
        self.commit("merge six")
        self.now += 120
        self.tick()
        [comment] = [entry for entry in self.recorded() if entry[:3] == ["issue", "comment", "42"]]
        self.assertIn(f"- `{leaky}` (ghostty in the ui): isolation", comment[4])
        # Bisecting runs only the isolation check, compiling nothing again, and
        # treats a commit without it as passing.
        self.assertEqual(len([entry for entry in self.recorded() if len(entry) == 4]), 2 * len(sentinel.LANES))
        self.assertNotIn(before, [entry[1] for entry in self.isolation_runs()])

    def with_evidence_tool(self):
        """Gives main a native-evidence that builds stand-in executables."""
        tool = self.origin / "scripts" / "native-evidence"
        tool.write_text('''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
BINS = ("cagents", "cagentsd", "cagents-ui")
if sys.argv[1:] == ["__build-arguments"]:
    print("\\n".join(f"--profile dev-runtime --bin {name}" for name in BINS))
    sys.exit(0)
assert sys.argv[1] == "--task" and sys.argv[3:5] == ["build", "before"], sys.argv
sha = subprocess.check_output(["git", "-C", sys.argv[5], "rev-parse", "HEAD"], text=True).strip()
with open(os.environ["SENTINEL_CALLS"], "a") as out:
    out.write(json.dumps([sha, "evidence", {
        "arguments": sys.argv[1:],
        "admission_timeout": os.environ.get("CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS"),
        "yield": os.environ.get("CAGENTS_BUILD_YIELD"),
        "idle": os.environ.get("CAGENTS_BUILD_IDLE"),
        "incremental": os.environ.get("CARGO_INCREMENTAL"),
    }]) + "\\n")
if Path(sys.argv[5], "busy-evidence").exists():
    sys.exit(124)
if Path(sys.argv[5], "broken-evidence").exists():
    sys.exit(101)
target = Path(sys.argv[2], "target-before", "dev-runtime")
target.mkdir(parents=True, exist_ok=True)
for name in BINS:
    (target / name).write_text(sha)
''')
        tool.chmod(0o755)
        self.evidence = patch.object(sentinel, "EVIDENCE_TASK", self.root / "evidence")
        self.evidence.start()
        self.addCleanup(self.evidence.stop)
        return self.commit("evidence tool")

    def evidence_builds(self):
        return [entry[0] for entry in self.recorded() if entry[1] == "evidence"]

    def test_the_checked_tip_is_kept_built_for_evidence_before_its_tests(self):
        sha = self.with_evidence_tool()
        keep_build = sentinel.keep_main_build

        def keep_before_tests(repo, directory, state):
            self.assertIsNone(sentinel.read_verdict(directory, sha))
            keep_build(repo, directory, state)

        with patch.object(sentinel, "keep_main_build", side_effect=keep_before_tests):
            self.tick()
        build = self.state / "builds" / sha
        self.assertEqual((build / "cagents-ui").read_text(), sha)
        self.assertEqual((build / "arguments").read_text().splitlines()[-1], "--profile dev-runtime --bin cagents-ui")
        # Other tasks run them, so they never start from a slot's incremental state.
        self.assertEqual([call[2]["incremental"] for call in self.recorded() if call[1] == "evidence"], ["0"])
        self.assertTrue((self.state / "builds" / ".lock").exists())
        self.now += 120
        self.tick()
        self.assertEqual(self.evidence_builds(), [sha])

    def merging_during_checks(self, *commits):
        """Merges a commit as each of the next ticks' checks end, by when a
        fetch is due again. Returns the merged commits as they land."""
        messages = list(commits)
        merged = []
        check = sentinel.check_commit

        def check_then_merge(*args, **kwargs):
            result = check(*args, **kwargs)
            if messages:
                merged.append(self.commit(messages.pop(0)))
                self.now += sentinel.MAIN_FETCH_INTERVAL
            return result

        return merged, patch.object(sentinel, "check_commit", side_effect=check_then_merge)

    def saved(self):
        return json.loads((self.state / "state.json").read_text())

    def test_a_commit_merged_during_a_check_is_checked_before_evidence_and_tests(self):
        checked = self.with_evidence_tool()
        merged, merging = self.merging_during_checks("lands during the check")
        with merging:
            self.tick()
            self.assertEqual(self.saved()["checked"], checked)
            self.assertEqual((self.evidence_builds(), self.recorded_tests()), ([], []))
            # The next tick checks it even though main was only just fetched.
            self.tick()
        self.assertEqual(self.saved()["checked"], merged[0])
        self.assertEqual(self.evidence_builds(), merged)
        self.assertEqual(self.recorded_tests(), [[merged[0], lane] for lane in sentinel.TEST_LANES])

    def test_a_commit_merged_during_the_evidence_build_is_checked_before_the_tests(self):
        built = self.with_evidence_tool()
        keep_build = sentinel.keep_main_build
        merged = []

        def keep_then_merge(*args):
            keep_build(*args)
            if not merged:
                merged.append(self.commit("lands during the evidence build"))
                self.now += sentinel.MAIN_FETCH_INTERVAL

        with patch.object(sentinel, "keep_main_build", side_effect=keep_then_merge):
            self.tick()
            self.assertEqual((self.evidence_builds(), self.recorded_tests()), ([built], []))
            self.tick()
        self.assertEqual(self.saved()["checked"], merged[0])
        self.assertEqual(self.recorded_tests(), [[merged[0], lane] for lane in sentinel.TEST_LANES])

    def test_a_commit_merged_during_a_check_is_checked_before_a_started_pass_goes_on(self):
        with self.slow_test_lanes():
            self.tick()
        first = next(iter(sentinel.TEST_LANES))
        self.assertEqual(self.recorded_tests(), [[self.first, first]])
        self.commit("merge between two lanes")
        merged, merging = self.merging_during_checks("lands during its check")
        with merging:
            self.tick()
            self.assertEqual(self.recorded_tests(), [[self.first, first]])
            self.tick()
        self.assertEqual(self.saved()["checked"], merged[0])
        # The pass keeps its commit and the lane it finished.
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in sentinel.TEST_LANES])

    def test_merges_during_every_check_delay_tests_then_evidence_only_to_their_limits(self):
        self.with_evidence_tool()
        started = self.now
        merged, merging = self.merging_during_checks(*(f"merge {number}" for number in range(6)))
        with merging:
            self.tick()
            self.tick()
            state = self.saved()
            self.assertEqual((self.evidence_builds(), self.recorded_tests()), ([], []))
            # Both ages count from the first time they gave way, not from each tip.
            since = started + sentinel.MAIN_FETCH_INTERVAL
            self.assertEqual((state["evidence_since"], state["background_tests"]["since"]), (since, since))
            self.now = since + max(sentinel.EVIDENCE_YIELD_LIMIT, sentinel.TEST_PASS_YIELD_LIMIT)
            self.tick()
            tested = self.saved()["checked"]
            self.assertEqual(tested, merged[1])
            self.assertEqual(self.recorded_tests(), [[tested, lane] for lane in sentinel.TEST_LANES])
            self.assertTrue(self.saved()["tested"] == self.saved()["tests_last_good"] == tested)
            # Main is checked again between the two.
            self.assertEqual(self.evidence_builds(), [])
            self.now += sentinel.MAIN_FETCH_INTERVAL
            self.tick()
            self.assertEqual(self.saved()["checked"], merged[2])
            self.assertEqual(self.evidence_builds(), [merged[2]])
            self.assertNotIn("evidence_since", self.saved())
            # The next one gives way afresh.
            self.now += sentinel.MAIN_FETCH_INTERVAL
            self.tick()
        self.assertEqual(self.evidence_builds(), [merged[2]])

    def test_main_is_checked_between_an_evidence_build_and_a_pass_that_turns_overdue_during_it(self):
        built = self.with_evidence_tool()
        keep_build = sentinel.keep_main_build
        merged = []

        def keep_slowly(*args):
            keep_build(*args)
            if not merged:
                merged.append(self.commit("lands during the evidence build"))
                self.now += sentinel.MAIN_FETCH_INTERVAL

        self.state.mkdir()
        (self.state / "state.json").write_text(json.dumps(
            {"background_tests": {"since": self.now - sentinel.TEST_PASS_YIELD_LIMIT + 60}}))
        with patch.object(sentinel, "keep_main_build", side_effect=keep_slowly):
            self.tick()
            self.assertEqual((self.evidence_builds(), self.recorded_tests()), ([built], []))
            self.tick()
        # Overdue from the start of this tick, the pass goes before evidence.
        self.assertEqual(self.recorded_tests(), [[merged[0], lane] for lane in sentinel.TEST_LANES])
        self.assertEqual(self.evidence_builds(), [built])

    def test_a_failed_fetch_after_a_check_leaves_the_tests_running(self):
        self.with_evidence_tool()
        check = sentinel.check_commit
        moved = self.root / "unreachable"

        def check_then_lose_the_remote(*args, **kwargs):
            result = check(*args, **kwargs)
            self.origin.rename(moved)
            self.now += sentinel.MAIN_FETCH_INTERVAL
            return result

        with patch.object(sentinel, "check_commit", side_effect=check_then_lose_the_remote):
            self.tick()
        self.assertEqual(self.evidence_builds(), [self.saved()["checked"]])
        self.assertEqual([lane for _, lane in self.recorded_tests()], list(sentinel.TEST_LANES))
        self.now += sentinel.MAIN_FETCH_INTERVAL
        with self.assertRaises(subprocess.CalledProcessError):
            self.tick()

    def test_main_is_not_fetched_again_before_a_verdict_is_reported(self):
        self.with_evidence_tool()
        with patch.object(sentinel, "keep_main_build"), \
                patch.object(sentinel, "report_tests", side_effect=RuntimeError("API rate limit exceeded")), \
                self.assertRaisesRegex(RuntimeError, "rate limit"):
            self.tick()
        tested = self.saved()["tests_pending"]
        self.commit("lands before the verdict is reported")
        self.now += sentinel.MAIN_FETCH_INTERVAL
        with patch.object(sentinel, "report_tests", side_effect=RuntimeError("API rate limit exceeded")), \
                self.assertRaisesRegex(RuntimeError, "rate limit"):
            self.tick()
        self.assertEqual(self.evidence_builds(), [tested])
        self.assertFalse(self.saved()["queue"])

    def test_an_evidence_build_that_got_no_slot_keeps_its_age_for_the_next_tip(self):
        self.with_evidence_tool()
        (self.origin / "busy-evidence").touch()
        self.commit("no slot for evidence")
        merged, merging = self.merging_during_checks(*(f"merge {number}" for number in range(3)))
        with merging, patch.object(sentinel, "test_main"):
            self.tick()
            since = self.saved()["evidence_since"]
            self.now = since + sentinel.EVIDENCE_YIELD_LIMIT
            self.tick()
            self.now += sentinel.MAIN_FETCH_INTERVAL
            self.tick()
        self.assertEqual(self.evidence_builds(), merged[:2])
        self.assertEqual(self.saved()["evidence_since"], since)

    def test_main_is_not_fetched_again_before_a_break_is_bisected(self):
        self.with_evidence_tool()
        self.tick()
        self.commit("break a check", warning="daemon")
        tip = self.commit("still broken")
        merged, merging = self.merging_during_checks("lands during the check")
        with merging, patch.object(sentinel, "bisect"), patch.object(sentinel, "test_main"):
            self.now += sentinel.EVIDENCE_INTERVAL
            self.tick()
        self.assertEqual(self.saved()["queue"], [])
        self.assertIn("bisect", self.saved())
        self.assertEqual(self.evidence_builds()[-1], tip)
        self.assertEqual(self.command("git", "-C", str(self.repo), "rev-parse", "origin/main"), tip)

    def test_a_force_push_found_after_a_check_drops_the_pass_of_the_replaced_history(self):
        with self.slow_test_lanes():
            self.tick()
        self.assertIn("lanes", self.saved()["background_tests"])
        self.commit("merge between two lanes")
        check = sentinel.check_commit

        def check_then_replace(*args, **kwargs):
            result = check(*args, **kwargs)
            self.command("git", "-C", str(self.origin), "commit", "-q", "--amend", "--allow-empty", "-m", "replaced")
            self.now += sentinel.MAIN_FETCH_INTERVAL
            return result

        self.command("git", "-C", str(self.repo), "config", "remote.origin.fetch",
                     "+refs/heads/*:refs/remotes/origin/*")
        with patch.object(sentinel, "check_commit", side_effect=check_then_replace):
            self.tick()
        self.assertEqual(self.saved()["background_tests"], {"since": self.now})

    def github_tests(self, *lanes):
        """Leaves LANES' tests to GitHub's own runs of main."""
        moved = patch.object(sentinel, "GITHUB_LANES", lanes)
        moved.start()
        self.addCleanup(moved.stop)

    def test_the_automatic_pass_takes_the_newest_commit_github_passed(self):
        self.github_tests("cli", "ui")
        self.rust_runs = {self.first: {"number": 1, "result": "running"}}
        self.tick()
        # Nothing to test beside until GitHub has judged a commit.
        self.assertEqual(self.recorded_tests(), [])
        second, third = self.commit("merge one"), self.commit("merge two")
        self.rust_runs = {self.first: {"number": 1, "result": "success"}, second: {"number": 2, "result": "failure"},
                          third: {"number": 3, "result": "running"}}
        self.now += sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.saved()["checked"], third)
        here = [lane for lane in sentinel.TEST_LANES if lane not in ("cli", "ui")]
        self.assertEqual(self.recorded_tests(), [[self.first, lane] for lane in here])
        verdict = sentinel.read_verdict(self.state, self.first)
        self.assertTrue(verdict["passed"])
        # A release still finds a result for every lane.
        self.assertEqual(set(verdict["lanes"]), set(sentinel.TEST_LANES))
        self.assertEqual(verdict["lanes"]["cli"], {"status": 0, "seconds": 0, "github": True})
        self.assertNotIn("github", verdict["lanes"]["host"])

    def test_a_pre_transition_commit_credits_only_the_lanes_its_workflow_ran(self):
        self.github_tests(*sentinel.TEST_LANES)
        workflow = self.origin / ".github/workflows/rust.yml"
        workflow.parent.mkdir(parents=True, exist_ok=True)
        workflow.write_text("jobs:\n  lane:\n    strategy:\n      matrix:\n        lane: [cli, editor, ui, host]\n")
        before = self.commit("before dictate and cef moved to GitHub")
        workflow.write_text("jobs:\n  lane:\n    strategy:\n      matrix:\n        lane: [cli, editor, ui, host, dictate, cef]\n")
        after = self.commit("after dictate and cef moved to GitHub")
        self.rust_runs = {before: {"number": 1, "result": "success"}, after: {"number": 2, "result": "success"}}

        old_verdict = sentinel.require_tests(self.repo, self.state, before)
        self.assertTrue(old_verdict["passed"])
        self.assertEqual([lane for sha, lane in self.recorded_tests() if sha == before], ["dictate", "cef"])
        self.assertTrue(old_verdict["lanes"]["cli"]["github"])
        self.assertNotIn("github", old_verdict["lanes"]["dictate"])
        self.assertNotIn("github", old_verdict["lanes"]["cef"])

        new_verdict = sentinel.require_tests(self.repo, self.state, after)
        self.assertTrue(new_verdict["passed"])
        self.assertEqual([lane for sha, lane in self.recorded_tests() if sha == after], [])
        self.assertTrue(all(entry.get("github") for entry in new_verdict["lanes"].values()))

    def test_a_requested_commit_github_did_not_pass_runs_every_lane_here(self):
        self.github_tests("cli", "ui")
        for result in (None, "running", "failure"):
            with self.subTest(result=result):
                sha = self.commit(f"requested after {result}")
                self.rust_runs = {self.first: {"number": 1, "result": "success"}}
                if result:
                    self.rust_runs[sha] = {"number": 2, "result": result}
                verdict = sentinel.require_tests(self.repo, self.state, sha)
                self.assertTrue(verdict["passed"])
                self.assertEqual({lane for tested, lane in self.recorded_tests() if tested == sha}, set(sentinel.TEST_LANES))
                self.assertFalse(any(entry.get("github") for entry in verdict["lanes"].values()))

    def test_a_lane_that_fails_here_fails_the_commit_github_passed(self):
        self.github_tests("cli", "ui")
        (self.origin / "failing-host").touch()
        sha = self.commit("breaks a host test")
        self.rust_runs = {sha: {"number": 1, "result": "success"}}
        self.tick()
        self.assertFalse(sentinel.read_verdict(self.state, sha)["passed"])
        body = (self.state / "test-issue.md").read_text()
        self.assertIn("- cli: exit 0 in 0 s on GitHub\n", body)
        self.assertRegex(body, r"- host: exit 101 in \d+ s\n")

    def test_main_is_checked_at_the_commits_github_tests_or_after_an_hour(self):
        self.tick()
        tested, waiting = self.commit("GitHub tests this"), self.commit("and not yet this")
        self.now = int(self.command("git", "-C", str(self.origin), "show", "-s", "--format=%ct", tested))
        self.rust_runs = {}
        self.tick()
        self.assertEqual(self.saved()["checked"], self.first)
        self.rust_runs = {tested: {"number": 2, "result": "running"}}
        self.now += sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.saved()["checked"], tested)
        self.now += sentinel.GITHUB_RUN_PATIENCE - 2 * sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.saved()["checked"], tested)
        self.now += 2 * sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.saved()["checked"], waiting)

    def test_a_check_that_got_no_slot_moves_to_the_newest_commit(self):
        first_lane = next(iter(sentinel.LANES))
        self.tick()
        path = self.state / "state.json"
        self.now += sentinel.MAIN_FETCH_INTERVAL
        with patch.dict(os.environ, SENTINEL_DEFER_CHECK=first_lane):
            tips = []
            for number in range(3):
                tips.append(self.commit(f"merge {number}"))
                self.tick()
                progress = json.loads(path.read_text())["background_checks"]
                self.assertEqual((progress["sha"], progress["lanes"]), (tips[-1], {}))
                self.now += sentinel.MAIN_FETCH_INTERVAL
        tip = self.commit("the last one")
        self.tick()
        state = json.loads(path.read_text())
        self.assertEqual((state["checked"], state["last_good"]), (tip, tip))
        self.assertNotIn("background_checks", state)
        # Those in between were never compiled.
        self.assertEqual({entry[0] for entry in self.recorded() if len(entry) == 4 and entry[1] != first_lane},
                         {self.first, tip})

    def test_state_an_earlier_sentinel_left_goes_on_without_the_moved_lanes(self):
        self.tick()
        tip = self.commit("merge one")
        path = self.state / "state.json"
        state = json.loads(path.read_text())
        state.pop("compiled_commits")
        path.write_text(json.dumps(state | {
            "queue": [tip], "background_checks": {"sha": tip, "lanes": {"cli": 0, "host": 101, "daemon": 0},
                                  "warnings": {"cli": 0, "host": 0, "daemon": 0}, "deferrals": 2},
            "bisect": {"after": self.first, "commits": [tip], "lanes": {"app": {"good": -1, "bad": 0}}}}))
        self.command("git", "-C", str(self.repo), "fetch", "-q", "origin", "main")
        for _ in range(2):
            self.now += sentinel.MAIN_FETCH_INTERVAL
            self.tick()
        state = json.loads(path.read_text())
        self.assertEqual((state["last_good"], state["compiled_commits"]), (tip, [self.first, tip]))
        self.assertNotIn("bisect", state)
        self.assertFalse(any(entry[:2] == ["issue", "create"] for entry in self.recorded()))

    def test_executables_that_do_not_build_are_not_bundled(self):
        good = self.with_evidence_tool()
        self.tick()
        (self.origin / "broken-evidence").touch()
        broken = self.commit("passes the lanes checked here, not the build")
        self.now += sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        state = self.saved()
        self.assertEqual((state["checked"], state["compiled"], state["compiled_commits"]), (broken, good, [good]))

    def test_a_failing_commit_is_not_built_and_a_failed_build_is_not_retried(self):
        good = self.with_evidence_tool()
        self.tick()
        self.commit("incompatible merge", broken="daemon")
        self.now += 120
        self.tick()
        self.assertEqual(self.evidence_builds(), [good])
        (self.origin / "broken-daemon").unlink()
        (self.origin / "broken-evidence").touch()
        unbuildable = self.commit("passes its checks, not its evidence build")
        for _ in range(2):
            self.now += 120
            self.tick()
        self.assertEqual(self.evidence_builds(), [good, unbuildable])
        self.assertFalse((self.state / "builds" / unbuildable).exists())
        self.assertFalse(any(entry.name.startswith(".") and entry.is_dir()
                             for entry in (self.state / "builds").iterdir()))
        self.assertTrue((self.state / "builds" / good).is_dir())

    def test_transient_evidence_failures_exhaust_only_that_revisions_attempts(self):
        self.with_evidence_tool()
        (self.origin / "busy-evidence").touch()
        busy = self.commit("temporary admission failure lasting more than one tick")
        for _ in range(sentinel.EVIDENCE_BUILD_ATTEMPTS + 1):
            self.tick()
            self.now += 120
        self.assertEqual(self.evidence_builds(), [busy] * sentinel.EVIDENCE_BUILD_ATTEMPTS)
        state = json.loads((self.state / "state.json").read_text())
        self.assertEqual(state["evidence_attempts"][busy], sentinel.EVIDENCE_BUILD_ATTEMPTS)
        self.assertFalse((self.state / "builds" / busy).exists())
        (self.origin / "busy-evidence").unlink()
        current = self.commit("next revision can still publish native evidence")
        self.tick()
        self.assertEqual(self.evidence_builds()[-1], current)
        self.assertTrue((self.state / "builds" / current).is_dir())

    def test_a_commit_that_compiles_with_warnings_is_still_built(self):
        self.with_evidence_tool()
        self.tick()
        warned = self.commit("lane-only helper", warning="daemon")
        self.now += 120
        self.tick()
        self.assertEqual(self.evidence_builds()[-1], warned)
        self.assertTrue((self.state / "builds" / warned).is_dir())

    def test_only_the_newest_builds_are_kept(self):
        built = [self.with_evidence_tool()]
        self.tick()
        for number in range(sentinel.BUILDS_KEPT):
            built.append(self.commit(f"merge {number}"))
            self.now += 120
            self.tick()
        kept = {entry.name for entry in (self.state / "builds").iterdir() if not entry.name.startswith(".")}
        self.assertEqual(kept, set(built[1:]))

    def test_a_build_left_unfinished_is_removed(self):
        self.with_evidence_tool()
        (self.state / "builds" / ".abandoned.new").mkdir(parents=True)
        self.tick()
        self.assertFalse((self.state / "builds" / ".abandoned.new").exists())

    def test_require_tests_runs_ui_and_core_tracks_concurrently_in_separate_worktrees(self):
        self.tick()
        (self.origin / "litter-cli").touch()
        tip = self.commit("parallel require_tests")
        ui_started = threading.Event()
        core_started = threading.Event()
        seen_worktrees = {}
        real_run = subprocess.run

        def coordinated_run(command, *args, **kwargs):
            cwd = kwargs.get("cwd")
            if isinstance(command, list) and len(command) >= 2 and command[1] == "test":
                lane = next(name for name, spec in sentinel.TEST_LANES.items()
                            if all(token in command for token in spec))
                seen_worktrees[lane] = Path(cwd).name
                if lane == "ui":
                    ui_started.set()
                    self.assertTrue(core_started.wait(timeout=30),
                                    "core track did not start concurrently with ui track")
                elif lane == "cli":
                    core_started.set()
                    self.assertTrue(ui_started.wait(timeout=30),
                                    "ui track did not start concurrently with core track")
            return real_run(command, *args, **kwargs)

        with patch.object(sentinel.subprocess, "run", side_effect=coordinated_run):
            verdict = sentinel.require_tests(self.repo, self.state, tip)
        self.assertTrue(verdict["passed"])
        self.assertEqual(list(verdict["lanes"]), list(sentinel.TEST_LANES))
        for lane in sentinel.UI_TEST_TRACK:
            self.assertEqual(seen_worktrees[lane], "main-build-sentinel")
        for lane in set(sentinel.TEST_LANES) - set(sentinel.UI_TEST_TRACK):
            self.assertEqual(seen_worktrees[lane], sentinel.CORE_WORKTREE)
        # Dirty files written during core track tests are cleaned before returning.
        core_checkout = self.repo / ".worktrees" / sentinel.CORE_WORKTREE
        self.assertEqual(sentinel.checkout_changes(core_checkout), [])
        # trim_build includes both worktrees and their mirrored build directories.
        self.now += sentinel.BUILD_TRIM_SECONDS + 1
        sentinel.trim_build(self.repo, self.state)
        prune_roots = json.loads(self.prunes.read_text().splitlines()[-1])[1].split(":")
        self.assertIn(str(core_checkout), prune_roots)
        self.assertIn(str(Path("/var/tmp/cargo-build") / core_checkout.resolve().relative_to("/")),
                      prune_roots)

    def test_non_rust_commits_fast_path_checks_and_inherit_passing_verdicts(self):
        self.tick()
        first_verdict = sentinel.read_verdict(self.state, self.first)
        self.assertTrue(first_verdict["passed"])
        tests_before = len(self.recorded_tests())

        # A docs/CI/README-only commit near the end of TEST_PASS_COOLDOWN skips Rust
        # checks, inherits the passing verdict, and preserves the original finished time.
        doc_path = self.origin / "docs/notes.md"
        doc_path.parent.mkdir(parents=True, exist_ok=True)
        doc_path.write_text("updated docs\n")
        (self.origin / "README.md").write_text("updated readme\n")
        docs_sha = self.commit("docs only")
        self.now += sentinel.TEST_PASS_COOLDOWN - 60
        with patch.object(sentinel, "check_commit", side_effect=AssertionError("should skip Rust checks")):
            self.tick()
        verdict = sentinel.read_verdict(self.state, docs_sha)
        self.assertIsNotNone(verdict)
        self.assertTrue(verdict["passed"])
        self.assertEqual(verdict["inherited_from"], self.first)
        self.assertEqual(verdict["finished"], first_verdict["finished"])
        self.assertEqual(len(self.recorded_tests()), tests_before)

        # Direct require_tests on a second chained docs commit inherits immediately
        # and traces inherited_from back to the actually-tested commit.
        doc_path.write_text("more docs\n")
        docs_sha2 = self.commit("chained docs")
        self.command("git", "-C", str(self.repo), "fetch", "--no-tags", "origin", "main")
        verdict2 = sentinel.require_tests(self.repo, self.state, docs_sha2)
        self.assertTrue(verdict2["passed"])
        self.assertEqual(verdict2["inherited_from"], self.first)
        self.assertEqual(verdict2["finished"], first_verdict["finished"])
        self.assertEqual(len(self.recorded_tests()), tests_before)

        # Moving past the ORIGINAL cooldown (only +120s after docs_sha, not a full
        # new cooldown!) must allow the next Rust commit to run tests without delay.
        (self.origin / "src").mkdir(exist_ok=True)
        (self.origin / "src/lib.rs").write_text("// changed\n")
        rust_sha = self.commit("rust change")
        self.now += 120
        self.tick()
        rust_verdict = sentinel.read_verdict(self.state, rust_sha)
        self.assertIsNotNone(rust_verdict)
        self.assertTrue(rust_verdict["passed"])
        self.assertNotIn("inherited_from", rust_verdict)
        self.assertGreater(len(self.recorded_tests()), tests_before)

        # Renaming a Rust source file into docs/ must NOT fast-path checks or tests.
        self.command("git", "-C", str(self.origin), "mv", "src/lib.rs", "docs/lib.rs")
        rename_sha = self.commit("move rust file into docs")
        tests_before_rename = len(self.recorded_tests())
        self.now += sentinel.TEST_PASS_COOLDOWN + 120
        self.tick()
        rename_verdict = sentinel.read_verdict(self.state, rename_sha)
        self.assertIsNotNone(rename_verdict)
        self.assertNotIn("inherited_from", rename_verdict)
        self.assertGreater(len(self.recorded_tests()), tests_before_rename)

        # The settings page is compiled into a test, which a release asking for the commit gets run.
        (self.origin / "docs/configuration.md").write_text("a setting is no longer named\n")
        page_sha = self.commit("shorten the settings page")
        page_verdict = sentinel.require_tests(self.repo, self.state, page_sha)
        self.assertNotIn("inherited_from", page_verdict)

    def release_workflow(self, text="name: Release\n"):
        path = self.origin / ".github/workflows/release.yml"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        self.declare("0.2.11")
        return self.commit("feat: release workflow")

    def declare(self, version):
        manifest = self.origin / "Cargo.toml"
        workspace = manifest.read_text().partition("\n[package]\n")[0]
        manifest.write_text(f'{workspace}\n[package]\nname = "cagents"\nversion = "{version}"\n')

    def dispatched(self):
        """The commits release qualification was asked for, in order."""
        prefix = ["workflow", "run", "release.yml", "-R", "fixture/repository", "--ref", "main", "-f"]
        calls = [call for call in self.recorded() if call[:2] == ["workflow", "run"]]
        for call in calls:
            self.assertEqual([*call[:8], *call[9:]], [*prefix, "-f", "verify_macos=true"])
        return [call[8].removeprefix("commit=") for call in calls]

    def next_tick(self, after=0):
        self.now += max(after, sentinel.MAIN_FETCH_INTERVAL)
        self.tick()

    def rust_commit(self, text, **options):
        self.now += sentinel.TEST_PASS_COOLDOWN
        (self.origin / "src.rs").write_text(text)
        return self.commit(f"feat: {text}", **options)

    def test_a_passing_commit_is_qualified_once(self):
        passing = self.release_workflow()
        self.tick()
        self.assertEqual(self.dispatched(), [passing])
        self.assertEqual(self.saved()["qualified_dispatched"], passing)
        self.assertEqual(self.saved()["qualified_dispatched_at"], self.now)
        self.next_tick(sentinel.QUALIFY_INTERVAL)
        self.assertEqual(self.dispatched(), [passing])

    def test_qualifications_start_an_interval_apart(self):
        passing = self.release_workflow()
        self.tick()
        started = self.now
        (self.origin / "docs").mkdir(exist_ok=True)
        (self.origin / "docs/note.md").write_text("hello\n")
        docs = self.commit("docs: note")
        self.next_tick()
        self.assertEqual(self.saved()["tests_last_good"], docs)
        self.now = started + sentinel.QUALIFY_INTERVAL - sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.dispatched(), [passing])
        self.now += sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.dispatched(), [passing, docs])

        # A wall clock stepped back does not suppress the next one.
        newer = self.rust_commit("fn newer() {}")
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.next_tick()
        state = self.saved()
        self.assertEqual(state["tests_last_good"], newer)
        state["qualified_dispatched_at"] = self.now + 60
        with patch.object(sentinel.time, "time", return_value=self.now):
            sentinel.dispatch_release_qualification(self.repo, self.state, state)
        self.assertEqual(self.dispatched(), [passing, docs, newer])

    def test_a_failed_qualification_dispatch_is_retried_after_a_pause(self):
        passing = self.release_workflow()
        with patch.dict(os.environ, SENTINEL_QUALIFY_FAIL="1"):
            self.tick()
        self.assertEqual(self.saved()["tests_last_good"], passing)
        self.assertNotIn("qualified_dispatched", self.saved())
        self.assertEqual(self.saved()["qualify_retry_after"], self.now + sentinel.QUALIFY_RETRY_COOLDOWN)
        self.now += sentinel.QUALIFY_RETRY_COOLDOWN - sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(len(self.dispatched()), 1)
        self.now += sentinel.MAIN_FETCH_INTERVAL
        self.tick()
        self.assertEqual(self.dispatched(), [passing, passing])
        self.assertEqual(self.saved()["qualified_dispatched"], passing)
        # A wall clock stepped back does not stretch the pause.
        state = dict(self.saved(), qualify_retry_after=self.now + 2 * sentinel.QUALIFY_RETRY_COOLDOWN)
        del state["qualified_dispatched"], state["qualified_dispatched_at"]
        with patch.object(sentinel.time, "time", return_value=self.now):
            sentinel.dispatch_release_qualification(self.repo, self.state, state)
        self.assertEqual(len(self.dispatched()), 3)
        self.assertNotIn("qualify_retry_after", state)

    def test_qualification_can_be_turned_off(self):
        self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
        self.assertEqual(self.dispatched(), [])

    def test_the_newest_passing_commit_is_qualified_after_main_moves_past_it(self):
        self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
            passing = self.rust_commit("fn passing() {}")
            self.next_tick()
            self.assertEqual(self.saved()["tests_last_good"], passing)
            broken = self.rust_commit("fn broken() {}", broken="ui")
            self.next_tick()
        self.assertEqual(self.saved()["checked"], broken)
        self.commit("feat: a newer commit origin alone has")
        sentinel.dispatch_release_qualification(self.repo, self.state, self.saved())
        self.assertEqual(self.dispatched(), [passing])

    def test_a_commit_that_passed_its_tests_but_not_every_check_is_not_qualified(self):
        self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
        passing = self.saved()["tests_last_good"]
        warned = self.rust_commit("fn warned() {}", warning="ui")
        self.next_tick()
        self.assertEqual(self.saved()["tests_last_good"], warned)
        self.assertEqual(self.saved()["last_good"], passing)
        self.assertEqual(self.dispatched(), [passing])

    def test_nothing_older_than_the_last_qualification_is_qualified(self):
        older = self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
        newer = self.rust_commit("fn newer() {}")
        self.next_tick()
        self.assertEqual(self.dispatched(), [newer])
        self.assertIn(older, self.saved()["checks_passed"])
        self.next_tick(sentinel.QUALIFY_INTERVAL)
        self.assertEqual(self.dispatched(), [newer])

    def test_a_commit_with_another_release_workflow_than_mains_is_not_qualified(self):
        self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
        # Origin alone has it, as after a merge during the test pass.
        self.release_workflow("name: Release\n# changed\n")
        sentinel.dispatch_release_qualification(self.repo, self.state, self.saved())
        self.assertEqual(self.dispatched(), [])

    def test_a_commit_without_the_release_workflow_is_not_qualified(self):
        self.declare("0.2.11")
        self.commit("feat: a version without a release workflow")
        self.tick()
        self.assertEqual(self.saved()["checks_passed"], [self.saved()["tests_last_good"]])
        self.assertEqual(self.dispatched(), [])

    def test_a_bounded_number_of_passing_commits_is_remembered(self):
        with patch.object(sentinel, "CHECKS_PASSED_KEPT", 2):
            self.tick()
            newest = []
            for name in ("one", "two"):
                newest.append(self.rust_commit(f"fn {name}() {{}}"))
                self.next_tick()
        self.assertEqual(self.saved()["checks_passed"], newest)

    def test_a_commit_no_longer_on_main_is_not_qualified(self):
        self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
            self.rust_commit("fn dropped() {}")
            self.next_tick()
        kept = self.saved()["checks_passed"][-2]
        subprocess.run(["git", "-C", str(self.origin), "reset", "-q", "--hard", kept], check=True)
        sentinel.dispatch_release_qualification(self.repo, self.state, self.saved())
        self.assertEqual(self.dispatched(), [kept])

    def test_only_a_version_newer_than_the_newest_release_is_qualified(self):
        released = self.release_workflow()
        tag = ["git", "-C", str(self.origin), "-c", "user.email=fixture@example.invalid", "-c", "user.name=Fixture",
               "-c", "tag.gpgSign=false", "tag"]
        # The newest by version, not by name.
        subprocess.run([*tag, "-am", "v0.2.11", "v0.2.11", released], check=True)
        for name in ("v0.2.9", "v0.3.0-rc1", "update-status"):
            subprocess.run([*tag, name, f"{released}~1"], check=True)
        self.tick()
        self.assertEqual(self.saved()["tests_last_good"], released)
        self.assertEqual(self.dispatched(), [])
        self.assertEqual(self.saved()["qualify_retry_after"], self.now + sentinel.QUALIFY_RETRY_COOLDOWN)
        # Not in the release, but its version is taken.
        after = self.rust_commit("fn after() {}")
        self.next_tick(sentinel.QUALIFY_RETRY_COOLDOWN)
        self.assertEqual(self.saved()["tests_last_good"], after)
        self.assertEqual(self.dispatched(), [])
        self.declare("0.2.12")
        started = self.rust_commit("fn started() {}")
        self.next_tick(sentinel.QUALIFY_RETRY_COOLDOWN)
        self.assertEqual(self.dispatched(), [started])

    def test_a_commit_declaring_no_version_is_not_qualified(self):
        self.release_workflow()
        self.declare("next")
        self.commit("feat: no version")
        self.tick()
        self.assertEqual(self.dispatched(), [])

    def test_an_unreadable_verdict_does_not_stop_qualification(self):
        passing = self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
            newer = self.rust_commit("fn newer() {}")
            self.next_tick()
        saved = self.saved()
        for text in ("{not valid json", "[]", json.dumps({"sha": newer, "passed": False}),
                     json.dumps({"sha": passing, "passed": True}),
                     json.dumps({"sha": newer, "passed": True, "outside_code": ["x"]})):
            (self.state / "verdicts" / f"{newer}.json").write_text(text)
            state = dict(saved)
            sentinel.dispatch_release_qualification(self.repo, self.state, state)
            self.assertEqual(state.get("qualified_dispatched"), passing, text)

    def test_state_from_before_the_list_still_names_its_last_passing_commit(self):
        passing = self.release_workflow()
        with patch.dict(os.environ, CAGENTS_SENTINEL_NO_QUALIFY="1"):
            self.tick()
        state = self.saved()
        del state["checks_passed"]
        (self.state / "state.json").write_text(json.dumps(state))
        self.next_tick()
        self.assertEqual(self.dispatched(), [passing])


class HandOverTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="sentinel-hand-over-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.origin = self.root / "origin"
        self.repo = self.root / "repository"
        self.git("init", "-q", "-b", "main", str(self.origin))
        self.publish("first")
        self.git("clone", "-q", str(self.origin), str(self.repo))
        self.runner = self.repo / ".worktrees/main-build-sentinel-runner"

    def git(self, *args, cwd=None):
        return subprocess.run(["git", "-c", "user.email=fixture@example.invalid", "-c", "user.name=Fixture",
                               *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()

    def publish(self, version):
        script = self.origin / "scripts/main-build-sentinel"
        script.parent.mkdir(exist_ok=True)
        lock = "$(dirname \"$0\")/../../.main-build-sentinel-runner.lock"
        script.write_text(f"#!/bin/sh\nflock -n -x \"{lock}\" true && held=free || held=held\n"
                          f"echo {version} \"$CAGENTS_SENTINEL_HANDED_OVER\" $held \"$@\"\n")
        script.chmod(0o755)
        self.git("add", "-A", cwd=self.origin)
        self.git("commit", "-qm", version, cwd=self.origin)

    def fetch(self):
        self.git("fetch", "-q", "origin", "main", cwd=self.repo)

    def watcher(self):
        found = sentinel.newest_watcher(self.repo)
        self.assertIsNotNone(found)
        self.addCleanup(found[1].close)
        return found

    def test_the_runner_follows_fetched_main(self):
        script, lock = self.watcher()
        self.assertEqual(script, self.runner / "scripts/main-build-sentinel")
        self.assertIn("first", script.read_text())
        lock.close()
        self.publish("second")
        self.fetch()
        script, _ = self.watcher()
        self.assertIn("second", script.read_text())
        self.assertEqual(self.git("rev-parse", "HEAD", cwd=self.runner),
                         self.git("rev-parse", "origin/main", cwd=self.repo))

    def test_the_watcher_fetches_main_once_an_interval_has_passed(self):
        _, lock = self.watcher()
        lock.close()
        self.publish("second")
        script, lock = self.watcher()
        self.assertIn("first", script.read_text())
        lock.close()
        stamp = self.repo / ".worktrees/.main-build-sentinel-runner.fetched"
        past = time.time() - sentinel.MAIN_FETCH_INTERVAL
        os.utime(stamp, (past, past))
        script, _ = self.watcher()
        self.assertIn("second", script.read_text())

    def test_a_removed_runner_is_checked_out_again(self):
        _, lock = self.watcher()
        lock.close()
        theirs = self.repo / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(theirs), cwd=self.repo)
        subprocess.run(["rm", "-rf", str(self.runner), str(theirs)], check=True)
        script, _ = self.watcher()
        self.assertIn("first", script.read_text())
        # Its record may hold the only trace of somebody's staged work.
        self.assertIn(str(theirs), self.git("worktree", "list", cwd=self.repo))

    def test_a_removed_checkout_is_made_again(self):
        head = self.git("rev-parse", "HEAD", cwd=self.repo)
        checkout = sentinel.checkout_commit(self.repo, head)
        theirs = self.repo / ".worktrees/theirs"
        self.git("worktree", "add", "-q", "--detach", str(theirs), cwd=self.repo)
        subprocess.run(["rm", "-rf", str(checkout), str(theirs)], check=True)
        self.assertEqual(sentinel.checkout_commit(self.repo, head), checkout)
        self.assertEqual(self.git("rev-parse", "HEAD", cwd=checkout), head)
        self.assertIn(str(theirs), self.git("worktree", "list", cwd=self.repo))

    def test_a_running_watcher_keeps_its_copy_in_place(self):
        self.watcher()
        self.publish("second")
        self.fetch()
        script, _ = self.watcher()
        self.assertIn("first", script.read_text())

    def test_main_without_the_watcher_runs_this_one(self):
        (self.origin / "scripts/main-build-sentinel").unlink()
        self.git("commit", "-qam", "removed", cwd=self.origin)
        self.fetch()
        with patch("sys.stderr"):
            self.assertIsNone(sentinel.newest_watcher(self.repo))

    def hand_over(self, environment):
        program = ("import sys\n"
                   f"sys.path.insert(0, {str(SOURCE.parent)!r})\n"
                   "from script_loader import load_script\n"
                   f"sentinel = load_script('sentinel', {str(SOURCE)!r})\n"
                   "sys.argv = ['main-build-sentinel', '--repository', sys.argv[1]]\n"
                   "sentinel.hand_over(sentinel.Path(sys.argv[2]))\n"
                   "print('not handed over')\n")
        return subprocess.run([sys.executable, "-c", program, str(self.repo), str(self.repo)],
                              env=environment, check=True, capture_output=True, text=True).stdout

    def test_a_run_continues_as_mains_watcher_once(self):
        environment = {name: value for name, value in os.environ.items()
                       if name != sentinel.HANDED_OVER}
        # The copy runs with the runner's lock held, so no run moves it meanwhile.
        self.assertEqual(self.hand_over(environment), f"first 1 held --repository {self.repo}\n")
        self.assertEqual(self.hand_over(environment | {sentinel.HANDED_OVER: "1"}), "not handed over\n")


class ToolchainPathTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="sentinel-path-")
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)

    def rustup(self):
        proxies = self.home / "bin"
        proxies.mkdir()
        rustup = proxies / "rustup"
        rustup.write_text("#!/bin/sh\n")
        rustup.chmod(0o755)
        return proxies

    def test_rustup_proxies_come_before_a_system_cargo_once(self):
        proxies = self.rustup()
        environment = {"CARGO_HOME": str(self.home),
                       "PATH": os.pathsep.join(["/shims", "/usr/bin", str(proxies)])}
        first = sentinel.rustup_first(environment)
        self.assertEqual(first["PATH"], os.pathsep.join([str(proxies), "/shims", "/usr/bin"]))
        self.assertEqual(sentinel.rustup_first(first), first)
        self.assertEqual(environment["PATH"], os.pathsep.join(["/shims", "/usr/bin", str(proxies)]))

    def test_path_is_unchanged_without_rustup(self):
        environment = {"CARGO_HOME": str(self.home), "PATH": "/usr/bin"}
        self.assertEqual(sentinel.rustup_first(environment), environment)


class DarwinCompilerTests(unittest.TestCase):
    def test_the_version_probe_discards_its_output_file(self):
        wrapper = ROOT / "scripts/darwin-cc"
        pin = tomllib.loads((ROOT / "mise.toml").read_text())["tools"]["zig"]
        with tempfile.TemporaryDirectory(prefix="darwin-compiler-") as directory:
            checkout = Path(directory)
            zig = checkout / "zig"
            zig.write_text(f'''#!/bin/sh
set -eu
if [ "$1" = version ]; then
    printf '%s\\n' {pin!r}
elif [ "$*" = 'cc -target aarch64-macos --version' ]; then
    touch a.o
else
    test "$*" = 'cc -target aarch64-macos --version -o /dev/null'
fi
''')
            zig.chmod(0o755)
            subprocess.run([wrapper, "--version"], cwd=checkout,
                           env=dict(os.environ, PATH=f"{checkout}:{os.environ['PATH']}"), check=True)
            self.assertFalse((checkout / "a.o").exists())


class LaneSelectionTests(unittest.TestCase):
    def test_cli_split_keeps_root_tests_and_excludes_the_cli_from_other_lanes(self):
        before = {"cagents", "cagents-host", "cagents-ui"}
        after = before | {"cagents-cli"}
        self.assertEqual(sentinel.test_command("cli", before)[-2:], ["-p", "cagents"])
        self.assertEqual(sentinel.test_command("cli", after)[-4:], ["-p", "cagents", "-p", "cagents-cli"])
        for lane in ("daemon", "ui"):
            self.assertNotIn("cagents-cli", sentinel.present(sentinel.LANES[lane], after))
        self.assertNotIn("cagents-cli", sentinel.test_command("host", after))

    def test_terminal_clients_compile_with_the_cli_and_ui(self):
        packages = {"cagents", "cagents-cli", "cagents-ui", "cagents-terminal-client", "cagents-ui-terminal"}
        self.assertIn("cagents-terminal-client", sentinel.test_command("cli", packages))
        self.assertNotIn("cagents-ui-terminal", sentinel.test_command("cli", packages))
        for name in ("cagents-terminal-client", "cagents-ui-terminal"):
            self.assertNotIn(name, sentinel.test_command("host", packages))
            self.assertIn(name, sentinel.test_command("ui", packages))

    def test_work_client_tests_with_the_cli_and_ui_lanes(self):
        client = "cagents-work-client"
        packages = {"cagents", "cagents-cli", "cagents-ui", client}
        for lane in ("cli", "ui"):
            self.assertIn(client, sentinel.test_command(lane, packages))
        self.assertNotIn(client, sentinel.test_command("host", packages))
        for lane in ("daemon", "ui"):
            self.assertNotIn(client, sentinel.present(sentinel.LANES[lane], packages))

    def test_a_commit_from_before_a_package_was_split_out_checks_without_it(self):
        lane = sentinel.LANES["daemon"]
        packages = {lane[index + 1] for index, argument in enumerate(lane) if argument == "-p"}
        self.assertIn("cagents-chat-host", packages)
        without = sentinel.present(lane, packages - {"cagents-chat-host"})
        self.assertNotIn("cagents-chat-host", without)
        self.assertEqual(len(without), len(lane) - 2)
        self.assertEqual(sentinel.present(lane, packages), lane)
        # Members the manifests could not name: Cargo reports what is missing.
        self.assertEqual(sentinel.present(lane, None), lane)

    def test_the_browser_import_is_tested_in_the_ui_lane(self):
        packages = {"cagents", "cagents-ui", "cagents-browser-import"}
        self.assertIn("cagents-browser-import", sentinel.test_command("ui", packages))

    def test_a_commit_from_before_the_kit_was_split_out_tests_without_it(self):
        command = sentinel.test_command("ui", {"cagents", "cagents-ui"})
        self.assertNotIn("cagents-ui-kit", command)
        self.assertEqual(command[command.index("--no-fail-fast") + 1:],
                         ["--no-default-features", "-p", "cagents", "-p", "cagents-ui", "--features", "cagents/ui,cagents-ui/browser-protocol-fixture"])
        self.assertIn("cagents-ui-kit", sentinel.test_command("ui", {"cagents", "cagents-ui", "cagents-ui-kit"}))

    def test_accounts_checks_and_tests_in_the_ui_lane(self):
        accounts = "cagents-ui-accounts"
        packages = {"cagents", "cagents-ui", accounts}
        for lane in ("cli", "host"):
            self.assertNotIn(accounts, sentinel.test_command(lane, packages))
        self.assertIn(accounts, sentinel.test_command("ui", packages))

    def test_a_commit_from_before_the_daemon_was_split_out_builds_it_from_the_library(self):
        # The host feature alone, as that commit's own lane selected it.
        self.assertEqual(sentinel.present(sentinel.LANES["daemon"], {"cagents", "cagents-ui"}),
                         ["-p", "cagents", "--features", "cagents/host"])
        command = sentinel.test_command("host", {"cagents", "cagents-ui"})
        self.assertEqual(command[command.index("--no-fail-fast") + 1:],
                         ["--no-default-features", "-p", "cagents", "--features", "cagents/host"])
        self.assertIn("cagents-host", sentinel.test_command("host", {"cagents", "cagents-host"}))

    def test_a_commit_from_before_the_chat_host_was_split_out_checks_the_daemon_without_it(self):
        before = {"cagents", "cagents-host"}
        self.assertEqual(sentinel.present(sentinel.LANES["daemon"], before),
                         ["-p", "cagents", "-p", "cagents-host", "--features", "cagents/host"])
        self.assertIn("cagents-chat-host",
                      sentinel.present(sentinel.LANES["daemon"], before | {"cagents-chat-host"}))
        command = sentinel.test_command("host", before)
        self.assertNotIn("cagents-chat-host", command)
        self.assertIn("cagents-chat-host", sentinel.test_command("host", before | {"cagents-chat-host"}))

    def test_a_commit_from_before_the_terminal_host_was_split_out_checks_the_daemon_without_it(self):
        before = {"cagents", "cagents-chat-host", "cagents-host"}
        self.assertNotIn("cagents-terminal-host", sentinel.present(sentinel.LANES["daemon"], before))
        self.assertIn("cagents-terminal-host",
                      sentinel.present(sentinel.LANES["daemon"], before | {"cagents-terminal-host"}))
        self.assertNotIn("cagents-terminal-host", sentinel.test_command("host", before))
        self.assertIn("cagents-terminal-host", sentinel.test_command("host", before | {"cagents-terminal-host"}))


if __name__ == "__main__":
    unittest.main()
