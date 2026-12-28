#!/usr/bin/env python3
"""The mise task interface: lanes stay feature-disjoint and arguments forward.

The structural cases read mise.toml. The behavioral cases run the real mise
against a copy of it whose scripts record how they were called, so no task
builds, tests or runs anything; they are skipped when mise is not installed.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import cargo_warnings  # noqa: E402
import script_loader  # noqa: E402
CONFIG = ROOT / "mise.toml"
SCRIPT = re.compile(r"\bscripts/[A-Za-z0-9_.-]+")
LANES = {"cli": set(), "host": {"host"}, "ui": {"ui"}, "editor": set(),
         "dictate": {"engine"}}
# The UI lane selects the application and its view packages. The CLI, host
# and UI lanes also select their shared library tests.
PACKAGES = {"cli": {"cagents", "cagents-build-meta", "cagents-os", "cagents-ids", "cagents-install", "cagents-repository", "cagents-project-trust", "cagents-cli", "cagents-terminal-client", "cagents-work-client", "cagents-mobile-api", "cagents-window-keeper"}, "host": {"cagents", "cagents-build-meta", "cagents-os", "cagents-ids", "cagents-install", "cagents-repository", "cagents-project-trust", "cagents-pull-request-signals", "cagents-daemon-process", "cagents-chat-host", "cagents-terminal-host", "cagents-stage", "cagents-git-watch", "cagents-source-control", "cagents-conversation-history", "cagents-fixture-workspace", "cagents-window-store", "cagents-host", "ghostty-vt", "ghostty-vt-sys"}, "ui": {"cagents", "cagents-build-meta", "cagents-os", "cagents-ids", "cagents-install", "cagents-repository", "cagents-project-trust", "cagents-pull-request-signals", "cagents-ui", "cagents-ui-accounts", "cagents-ui-automation", "cagents-ui-composer", "cagents-ui-kit", "cagents-ui-review", "cagents-terminal-client", "cagents-work-client", "cagents-ui-terminal", "cagents-ui-settings", "cagents-ui-transcript", "cagents-ui-work", "cagents-git-watch", "cagents-source-control", "cagents-conversation-history", "cagents-fixture-workspace", "cagents-window-store", "cagents-browser-import", "cagents-iced-contracts", "cagents-cosmic-text-contracts", "iced_wgpu"},
            "editor": {"ceditor"}, "dictate": {"cagents-dictate"}}


# Which lane task checks each lane of main's build check.
# The usage spec each lane task and each no-argument aggregate repeats.
ALL_TARGETS = ('arg "[cargo_args]..." var=#true double_dash="required" default="--all-targets" '
               'help="Cargo arguments, after --; they replace the default --all-targets"')
NO_ARGUMENTS = 'arg "[unexpected]..." var=#true hide=#true'
SENTINEL_LANES = {"daemon": "host", "ui": "ui", "transcript": "ui"}


# Workspace members no check or test lane need select, each with the reason.
# A member is otherwise in a lane of each kind, or Cargo neither lints nor
# tests it, and nothing gates a change confined to it.
UNLANED = {}


def load_sentinel():
    return script_loader.load_repo_script(ROOT, "scripts/main-build-sentinel", name="main_build_sentinel", register=False)


def load():
    return tomllib.loads(CONFIG.read_text())


def commands(task):
    run = task.get("run", [])
    return [run] if isinstance(run, str) else [entry for entry in run if isinstance(entry, str)]


def features(arguments):
    """The selected graph features, whichever package names them."""
    found = set()
    for flag, value in zip(arguments, arguments[1:]):
        if flag == "--features":
            found.update(feature.rpartition("/")[2] for feature in value.split(","))
    return found


def packages(arguments):
    return {value for flag, value in zip(arguments, arguments[1:]) if flag in {"-p", "--package"}}


class Structure(unittest.TestCase):
    def setUp(self):
        self.config = load()
        self.tasks = self.config["tasks"]

    def test_every_task_is_described_for_discovery(self):
        for name, task in self.tasks.items():
            with self.subTest(task=name):
                self.assertTrue(task.get("description", "").strip())

    def test_every_script_a_task_runs_exists_and_is_executable(self):
        for name, task in self.tasks.items():
            for command in commands(task):
                for script in SCRIPT.findall(command):
                    with self.subTest(task=name, script=script):
                        path = ROOT / script
                        self.assertTrue(path.is_file() and os.access(path, os.X_OK), script)

    def test_each_lane_selects_its_own_implementation_graph(self):
        variables = self.config["vars"]
        for lane, expected in LANES.items():
            with self.subTest(lane=lane):
                arguments = variables[lane].split()
                self.assertIn("--locked", arguments)
                self.assertEqual(features(arguments), expected)
                self.assertEqual(packages(arguments), PACKAGES[lane])
                if lane in {"cli", "host", "ui", "dictate"}:
                    self.assertIn("--no-default-features", arguments)

    def test_the_check_lanes_cover_every_lane_of_mains_build_check(self):
        # What main's build check compiles, an author's lane checks first.
        lanes = load_sentinel().LANES
        self.assertEqual(set(SENTINEL_LANES), set(lanes))
        variables = self.config["vars"]
        for sentinel, lane in SENTINEL_LANES.items():
            with self.subTest(sentinel=sentinel, lane=lane):
                arguments = variables[lane].split()
                # ceditor has no default features, so its lane may keep them,
                # as main's editor test lane does.
                if lane != "editor":
                    self.assertIn("--no-default-features", arguments)
                self.assertLessEqual(packages(lanes[sentinel]) or {"cagents"}, packages(arguments) or {"cagents"})
                self.assertLessEqual(features(lanes[sentinel]), features(arguments))
                task = self.tasks[f"check:{lane}"]

    def test_mains_test_lanes_run_every_lanes_tests(self):
        # The verdict a release requires runs at least what each lane task tests.
        lanes = load_sentinel().TEST_LANES
        variables = self.config["vars"]
        for lane in LANES:
            with self.subTest(lane=lane):
                arguments = variables[lane].split()
                selection = lanes[lane]
                self.assertEqual("--no-default-features" in selection, "--no-default-features" in arguments)
                self.assertLessEqual(packages(arguments) or {"cagents"}, packages(selection) or {"cagents"})
                self.assertLessEqual(features(arguments), features(selection))

    def test_every_workspace_member_is_checked_and_tested(self):
        # Cargo lints and tests only the packages a command selects.
        members = cargo_warnings.workspace_packages(ROOT, vendored=True)
        self.assertLessEqual(set(UNLANED), members, "UNLANED names a package the workspace no longer has")
        sentinel = load_sentinel()
        variables = self.config["vars"]

        def tasks(prefix):
            selected = set()
            for name, task in self.tasks.items():
                if name.startswith(prefix):
                    for command in commands(task):
                        expanded = re.sub(r"\{\{\s*vars\.(\w+)\s*\}\}", lambda m: variables[m.group(1)], command)
                        selected |= packages(expanded.split())
            return selected

        lanes = {
            "a check task": tasks("check:"),
            "a test task": tasks("test:"),
            # GitHub's Rust workflow lints its lanes as their check tasks do.
            "main's build check": set().union(*map(packages, sentinel.LANES.values()),
                                              *(packages(variables[lane].split()) for lane in sentinel.GITHUB_LANES)),
            "main's tests": set().union(*map(packages, sentinel.TEST_LANES.values())),
        }
        for where, selected in lanes.items():
            with self.subTest(lanes=where):
                self.assertEqual(sorted(members - set(UNLANED) - selected), [],
                                 f"workspace members in no lane of {where}; add each to the lane whose graph links it")
                self.assertEqual(sorted(set(UNLANED) & selected), [],
                                 f"UNLANED names a package {where} selects")

    def test_lane_and_aggregate_tasks_repeat_one_usage_spec(self):
        for name in ("check:cli", "check:host", "check:ui", "check:accounts", "check:automation", "check:composer", "check:settings", "check:work", "test:cli", "test:host", "test:ui"):
            with self.subTest(task=name):
                self.assertEqual(self.tasks[name].get("usage"), ALL_TARGETS)
        for name in ("check", "test", "ci"):
            with self.subTest(task=name):
                self.assertEqual(self.tasks[name].get("usage"), NO_ARGUMENTS)

    def test_no_usage_spec_names_a_var(self):
        # mise 2025.9.9 renders vars in `run` but passes `usage` verbatim, so
        # a templated spec fails to parse as soon as the task gets arguments.
        for name, task in self.tasks.items():
            with self.subTest(task=name):
                self.assertNotIn("{{", task.get("usage", ""))

    def test_no_task_reunifies_host_and_ui(self):
        variables = self.config["vars"]
        for name, task in self.tasks.items():
            for command in commands(task):
                expanded = re.sub(r"\{\{\s*vars\.(\w+)\s*\}\}", lambda m: variables[m.group(1)], command)
                with self.subTest(task=name):
                    # One lane, however often the command names it.
                    self.assertLessEqual(
                        len(set(re.findall(r"\{\{\s*vars\.(cli|host|ui|editor|dictate)\b", command))), 1)
                    selected = features(expanded.split())
                    self.assertFalse({"host", "ui"} <= selected, command)
                    self.assertFalse({"host", "browser-protocol-fixture"} <= selected, command)

    def test_every_compiling_task_goes_through_the_gate(self):
        for name, task in self.tasks.items():
            for command in commands(task):
                with self.subTest(task=name):
                    self.assertIsNone(re.search(r"(^|[;&|]\s*|\bexec\s+)cargo\s+(build|check|test|run)\b", command))

    def test_every_lane_holds_the_workspace_to_main_build_checks_warning_rule(self):
        # scripts/cargo-lane fails on the workspace's own warnings, as the
        # main build sentinel does, and runs the gate itself. A check lints:
        # Clippy type-checks as `cargo check` does and adds the workspace lints.
        for lane in LANES:
            for kind, subcommand in (("check", "clippy"), ("test", "test")):
                task = self.tasks.get(f"{kind}:{lane}")
                if task is None:
                    continue
                with self.subTest(task=f"{kind}:{lane}"):
                    self.assertRegex(commands(task)[0],
                                     rf"\bexec scripts/cargo-lane {subcommand} \{{\{{vars\.{lane}\}}\}}")
                    for command in commands(task):
                        # Each step execs it, so mise's TERM, sent to the step
                        # alone, reaches the gate; and stays in its own lane.
                        self.assertNotRegex(command, r"(?<!exec )scripts/cargo-lane")
                        self.assertEqual(set(re.findall(r"\bscripts/cargo-lane \w+ \{\{vars\.(\w+)\}\}", command)),
                                         {lane})

    def test_aggregates_cover_exactly_the_three_isolated_lanes(self):
        groups = [entry for entry in self.tasks["check"]["run"] if isinstance(entry, dict)]
        # Isolation first: it compiles nothing.
        self.assertEqual(groups, [{"task": "check:isolation"}, {"tasks": ["check:cli", "check:host", "check:ui"]}])
        self.assertEqual([entry["task"] for entry in self.tasks["test"]["run"] if isinstance(entry, dict)],
                         ["test:cli", "test:host", "test:ui"])

    def test_nothing_is_task_cached(self):
        # Cargo decides what is stale; native runs and mutable state are never artifacts.
        for name, task in self.tasks.items():
            with self.subTest(task=name):
                self.assertNotIn("sources", task)
                self.assertNotIn("outputs", task)

    def test_interactive_tasks_keep_the_terminal(self):
        for name in ("dev", "dev:browser", "install"):
            with self.subTest(task=name):
                self.assertIs(self.tasks[name].get("raw"), True)


# Python, so a task may also run a script through the interpreter.
RECORDER = """#!/usr/bin/python3
import json, os, sys
from pathlib import Path
with open(os.environ["MISE_TASKS_LOG"], "a") as log:
    log.write(json.dumps([Path(sys.argv[0]).name, *sys.argv[1:]]) + "\\n")
# A subcommand's own status, such as MISE_TASKS_STATUS_check, wins.
sys.exit(int(os.environ.get(f"MISE_TASKS_STATUS_{sys.argv[1] if len(sys.argv) > 1 else ''}",
                            os.environ.get("MISE_TASKS_STATUS", "0"))))
"""


@unittest.skipUnless(shutil.which("mise"), "mise is not installed")
class Behavior(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-mise-tasks-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        checkout = self.root / "checkout"
        (checkout / "scripts").mkdir(parents=True)
        shutil.copy(CONFIG, checkout / "mise.toml")
        shutil.copy(ROOT / "rust-toolchain.toml", checkout / "rust-toolchain.toml")
        scripts = {script for task in load()["tasks"].values() for command in commands(task)
                   for script in SCRIPT.findall(command)}
        for script in scripts:
            path = checkout / script
            path.write_text(RECORDER)
            path.chmod(0o755)
        # Tools a task runs by name record their calls too.
        tools = self.root / "bin"
        tools.mkdir()
        for name in ("rustup",):
            (tools / name).write_text(RECORDER)
            (tools / name).chmod(0o755)
        global_config = self.root / "global.toml"
        global_config.write_text("")
        self.checkout = checkout
        self.log = self.root / "calls.jsonl"
        # The real mise binary, not a shim, under private state that trusts only
        # this copy and installs nothing.
        found = shutil.which("mise")
        if found is None:
            self.skipTest("mise is not installed")
        self.mise = str(Path(found).resolve())
        self.environment = {
            key: value for key, value in os.environ.items() if not key.startswith("MISE_")
        } | {
            "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}",
            "MISE_TASKS_LOG": str(self.log),
            "MISE_GLOBAL_CONFIG_FILE": str(global_config),
            "MISE_TRUSTED_CONFIG_PATHS": str(checkout),
            "MISE_DATA_DIR": str(self.root / "data"),
            "MISE_STATE_DIR": str(self.root / "state"),
            "MISE_CACHE_DIR": str(self.root / "cache"),
            "MISE_CONFIG_DIR": str(self.root / "config"),
            "MISE_DISABLE_TOOLS": "zig",
            "MISE_AUTO_INSTALL": "0",
            "MISE_YES": "1",
        }
        self.git("init", "-q")

    def git(self, *arguments):
        subprocess.run(["git", "-C", str(self.checkout), "-c", "user.name=Fixture",
                        "-c", "user.email=fixture@example.invalid", *arguments],
                       check=True, capture_output=True)

    def mise_run(self, *arguments, status=0, **statuses):
        environment = self.environment | {"MISE_TASKS_STATUS": str(status)} | {
            f"MISE_TASKS_STATUS_{subcommand}": str(code) for subcommand, code in statuses.items()}
        return subprocess.run([self.mise, "run", *arguments], cwd=self.checkout, env=environment,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60)

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_tasks_are_discoverable(self):
        result = subprocess.run([self.mise, "tasks", "ls", "--json"], cwd=self.checkout, env=self.environment,
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual({task["name"] for task in json.loads(result.stdout)}, set(load()["tasks"]))

    def checked(self):
        """The recorded calls, without the second check a lane of all targets ends with."""
        return [[call[0], *call[3:]] if call[1:2] == ["--then"] else call for call in self.calls()]

    def test_a_lane_defaults_to_all_targets(self):
        result = self.mise_run("check:cli")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.checked(), [
            ["cargo-lane", "clippy", "--locked", "--no-default-features", "--package", "cagents", "--package", "cagents-build-meta", "--package", "cagents-os", "--package", "cagents-ids", "--package", "cagents-install", "--package", "cagents-repository", "--package", "cagents-project-trust", "--package", "cagents-cli", "--package", "cagents-terminal-client", "--package", "cagents-work-client",
             "--package", "cagents-mobile-api", "--package", "cagents-window-keeper", "--all-targets"],
        ])

    def test_a_lane_that_builds_tests_also_checks_its_executables_as_they_ship(self):
        # Test targets and examples turn on dev-dependencies' features for the
        # whole build. The daemon once used a `test-support` module this way.
        for lane in ("cli", "host", "ui", "settings", "accounts", "automation", "composer", "work"):
            words = load()["vars"][lane].split()
            with self.subTest(check=lane):
                self.log.unlink(missing_ok=True)
                self.assertEqual(self.mise_run(f"check:{lane}").returncode, 0)
                [call] = self.calls()
                self.assertEqual(call[:2], ["cargo-lane", "--then"])
                self.assertEqual(call[2].split(), ["clippy", *words, "--lib", "--bins"])
                self.assertEqual(call[3:4 + len(words)], ["clippy", *words])
                self.assertIn("--all-targets", call[4 + len(words):])
        for lane, targets in (("cli", ["--lib", "--bins"]), ("host", ["--lib", "--bins"]), ("ui", ["--lib", "--bins"]),
                              ("editor", ["--bins"])):
            for arguments in ((), ("--", "--lib")):
                with self.subTest(test=lane, arguments=arguments):
                    self.log.unlink(missing_ok=True)
                    self.assertEqual(self.mise_run(f"test:{lane}", *arguments).returncode, 0)
                    self.assertEqual(self.calls()[1:], [["cargo-lane", "clippy", *load()["vars"][lane].split(), *targets]])

    def test_settings_checks_only_its_own_targets(self):
        result = self.mise_run("check:settings")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.checked(), [
            ["cargo-lane", "clippy", "--locked", "--no-default-features", "--package",
             "cagents-ui-settings", "--all-targets"],
        ])

    def test_the_host_check_also_lints_the_opt_in_codex_qualification(self):
        # Only the default selection adds its feature, so a narrowed check
        # stays narrow.
        host = ["cargo-lane", "clippy", *load()["vars"]["host"].split()]
        result = self.mise_run("check:host")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.checked(), [[*host, "--all-targets", "--features", "cagents-host/qualification"]])
        self.log.unlink()
        result = self.mise_run("check:host", "--", "--bin", "cagentsd")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), [[*host, "--bin", "cagentsd"]])

    def test_accounts_check_selects_only_the_renderer_free_owner(self):
        result = self.mise_run("check:accounts", "--", "--lib")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), [
            ["cargo-lane", "clippy", "--locked", "--no-default-features",
             "--package", "cagents-ui-accounts", "--lib"],
        ])

    def test_the_ui_check_also_lints_the_opt_in_measurements(self):
        ui = ["cargo-lane", "clippy", *load()["vars"]["ui"].split()]
        result = self.mise_run("check:ui")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.checked(), [[*ui, "--all-targets", "--features", "cagents-ui/measurements,cagents-ui/browser-protocol-fixture"]])

    def test_forwarded_arguments_replace_the_target_selection_and_keep_quoting(self):
        result = self.mise_run("test:ui", "--", "--lib", "app::chat ui", "--", "--exact")
        self.assertEqual(result.returncode, 0, result.stderr)
        lane = ["--locked", "--no-default-features", "--package", "cagents", "--package", "cagents-build-meta", "--package", "cagents-os", "--package", "cagents-ids", "--package", "cagents-install", "--package", "cagents-repository", "--package", "cagents-project-trust", "--package", "cagents-pull-request-signals", "--package", "cagents-ui",
                "--package", "cagents-ui-accounts", "--package", "cagents-ui-automation", "--package", "cagents-ui-composer", "--package", "cagents-ui-kit", "--package", "cagents-ui-review", "--package", "cagents-terminal-client", "--package", "cagents-work-client", "--package", "cagents-ui-terminal", "--package", "cagents-ui-settings", "--package", "cagents-ui-transcript", "--package", "cagents-ui-work", "--package", "cagents-git-watch", "--package", "cagents-source-control", "--package", "cagents-conversation-history", "--package", "cagents-fixture-workspace", "--package", "cagents-window-store",
                "--package", "cagents-browser-import", "--package", "cagents-iced-contracts", "--package", "cagents-cosmic-text-contracts", "--package", "iced_wgpu", "--features", "cagents/ui"]
        self.assertEqual(self.calls(), [
            ["cargo-lane", "test", *lane, "--no-fail-fast", "--lib", "app::chat ui", "--", "--exact"],
            # Narrowed, it then lints what its tests' build may have hidden.
            ["cargo-lane", "clippy", *lane, "--lib", "--bins"],
        ])

    def test_a_narrowed_test_lane_checks_the_lanes_other_targets_once_its_tests_pass(self):
        # Built only under cfg(test), an item only tests use looks used; main's
        # build check, of every target, says otherwise.
        self.assertEqual(self.mise_run("test:host").returncode, 0)
        self.assertEqual(self.calls()[:1], [
            ["cargo-lane", "test", "--locked", "--no-default-features", "--package", "cagents", "--package", "cagents-build-meta", "--package", "cagents-os", "--package", "cagents-ids", "--package", "cagents-install", "--package", "cagents-repository", "--package", "cagents-project-trust", "--package", "cagents-pull-request-signals", "--package", "cagents-daemon-process", "--package", "cagents-chat-host", "--package", "cagents-terminal-host", "--package", "cagents-stage",
             "--package", "cagents-git-watch", "--package", "cagents-source-control", "--package", "cagents-conversation-history", "--package", "cagents-fixture-workspace", "--package", "cagents-window-store", "--package", "cagents-host", "--package", "ghostty-vt", "--package", "ghostty-vt-sys", "--features", "cagents/host", "--no-fail-fast", "--all-targets",
             "--features", "cagents-host/qualification"],
        ])
        self.log.unlink()
        # Failing tests are the news; the check waits for them.
        self.assertEqual(self.mise_run("test:cli", "--", "--lib", status=4).returncode, 4)
        self.assertEqual([call[1] for call in self.calls()], ["test"])
        self.log.unlink()
        self.assertEqual(self.mise_run("test:cli", "--", "--test", "cli", clippy=1).returncode, 1)
        self.assertEqual(self.calls(), [
            ["cargo-lane", "test", "--locked", "--no-default-features", "--package", "cagents", "--package", "cagents-build-meta", "--package", "cagents-os", "--package", "cagents-ids", "--package", "cagents-install", "--package", "cagents-repository", "--package", "cagents-project-trust", "--package", "cagents-cli", "--package", "cagents-terminal-client", "--package", "cagents-work-client", "--package", "cagents-mobile-api", "--package", "cagents-window-keeper",
             "--no-fail-fast", "--test", "cli"],
            ["cargo-lane", "clippy", "--locked", "--no-default-features", "--package", "cagents", "--package", "cagents-build-meta", "--package", "cagents-os", "--package", "cagents-ids", "--package", "cagents-install", "--package", "cagents-repository", "--package", "cagents-project-trust", "--package",
             "cagents-cli", "--package", "cagents-terminal-client", "--package", "cagents-work-client", "--package", "cagents-mobile-api", "--package", "cagents-window-keeper", "--lib", "--bins"],
        ])

    def test_a_test_lane_reports_every_failing_target_rather_than_the_first(self):
        # Cargo stops at the first failing test binary by default, hiding the
        # rest of a lane's failures behind another fw16 run.
        lane = ["cargo-lane", "test", *load()["vars"]["dictate"].split()]
        self.assertEqual(self.mise_run("test:dictate", "--", "--lib").returncode, 0)
        self.assertEqual(self.mise_run("test:dictate", "--", "--no-fail-fast", "--lib").returncode, 0)
        self.assertEqual([call for call in self.calls() if call[1] == "test"], [
            [*lane, "--no-fail-fast", "--lib"],
            [*lane, "--no-fail-fast", "--lib"],
        ])

    def test_lane_arguments_without_the_separator_are_refused_before_anything_runs(self):
        # Requiring `--` is what keeps a later `--` for the test harness intact.
        result = self.mise_run("test:host", "--lib")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_editor_checks_its_one_binary(self):
        self.assertEqual(self.mise_run("check:editor").returncode, 0)
        self.assertEqual(self.calls(), [
            ["cargo-lane", "clippy", "--locked", "--package", "ceditor", "--bin=ceditor"],
        ])

    def test_macos_sentinel_forwards_cargo_json_format_through_mise(self):
        sentinel = load_sentinel()
        (self.checkout / "Cargo.toml").write_text('[package]\nname = "cagents"\n')
        for script in ("check-macos", "cargo-lane", "cargo_tests.py", "cargo_warnings.py"):
            shutil.copy(ROOT / "scripts" / script, self.checkout / "scripts" / script)
        gate = self.checkout / "scripts/cargo-gate"
        gate.write_text(RECORDER)
        gate.chmod(0o755)
        self.git("add", ".")
        self.git("commit", "-qm", "macOS tasks fixture")

        with patch.dict(os.environ, self.environment, clear=True):
            statuses, warnings = sentinel.check_commit(self.checkout, self.root, "HEAD", sentinel.MACOS_CHECKS)
        self.assertEqual(statuses, dict.fromkeys(sentinel.MACOS_CHECKS, 0))
        self.assertEqual(warnings, statuses)
        calls = self.calls()
        self.assertEqual(len(calls), len(sentinel.MACOS_CHECKS))
        for call, (task, targets) in zip(calls, sentinel.MACOS_CHECKS.values()):
            self.assertEqual(call[:4], ["cargo-gate", "clippy", "--target", "aarch64-apple-darwin"])
            # The task's own package selection, then the lane's targets.
            lane = load()["vars"][task.removeprefix("check:macos:")].split()
            self.assertEqual(call[-len(lane) - len(targets) - 2:],
                             [*lane, *targets, "--message-format", "json"])
        # Both the shipped and the all-target checks of each lane.
        self.assertEqual(sorted(call[-3] for call in calls),
                         ["--all-targets"] * 3 + ["--bins"] * 3)
        # A compile error comes through the task as Cargo's status, which the
        # sentinel reports. The gate's refusal does too, and leaves the other lanes their turn.
        for status in (101, 2):
            with patch.dict(os.environ, self.environment | {"MISE_TASKS_STATUS": str(status)}, clear=True):
                statuses, _ = sentinel.check_commit(self.checkout, self.root, "HEAD", sentinel.MACOS_CHECKS)
            self.assertEqual(statuses, dict.fromkeys(sentinel.MACOS_CHECKS, status))

    def test_a_failure_keeps_its_exit_status(self):
        result = self.mise_run("check:cli", status=7)
        self.assertEqual(result.returncode, 7)

    def test_the_test_aggregate_runs_each_lane_in_order_and_stops_at_a_failure(self):
        self.assertEqual(self.mise_run("test").returncode, 0)
        self.assertEqual([sorted(features(call)) for call in self.calls() if call[1] == "test"], [[], ["host", "qualification"], ["browser-protocol-fixture", "measurements", "ui"]])
        self.log.unlink()
        self.assertEqual(self.mise_run("test", status=3).returncode, 3)
        self.assertEqual(len(self.calls()), 1)

    def test_the_check_aggregate_checks_isolation_then_every_lane_once(self):
        self.assertEqual(self.mise_run("check").returncode, 0)
        isolation, *builds = self.checked()
        self.assertEqual(isolation, ["check-lane-isolation"])
        lanes = sorted(tuple(sorted(features(call))) for call in builds)
        # The host and UI checks add their opt-in test code's features.
        self.assertEqual(lanes, [(), ("browser-protocol-fixture", "measurements", "ui"), ("host", "qualification")])
        self.assertTrue(all("--all-targets" in call for call in builds))
        self.log.unlink()
        # A leaked graph stops it before any build.
        self.assertEqual(self.mise_run("check", status=1).returncode, 1)
        self.assertEqual(self.calls(), [["check-lane-isolation"]])

    def test_runner_arguments_are_forwarded_after_the_lane(self):
        self.assertEqual(self.mise_run("dev", "--", "--dictation", "--debug", "--", "--ui-arg").returncode, 0)
        self.assertEqual(self.mise_run("dev:browser", "--", "--dictation", "--instance", "a b").returncode, 0)
        self.assertEqual(self.calls(), [
            ["run-development", "--dictation", "--debug", "--", "--ui-arg"],
            ["run-development", "--browser", "--dictation", "--instance", "a b"],
        ])

    def test_script_contracts_run_every_group_the_one_named_or_a_ci_jobs_units(self):
        units = '[["native evidence", "2/3"]]'
        self.assertEqual(self.mise_run("test:scripts").returncode, 0)
        self.assertEqual(self.mise_run("test:scripts", "native evidence").returncode, 0)
        self.assertEqual(self.mise_run("test:scripts", "--units", units).returncode, 0)
        self.assertEqual(self.mise_run("test:scripts", "--base", "origin/main").returncode, 0)
        recorded = [call[1:] for call in self.calls()]
        self.assertEqual(recorded, [["verify"], ["run"], ["verify"], ["run", "native evidence"],
                                    ["verify"], ["run", "--units", units],
                                    ["verify"], ["run", "--base", "origin/main"]])

    def test_aggregates_refuse_arguments_instead_of_running_every_lane_whole(self):
        for task in ("check", "test", "ci"):
            with self.subTest(task=task):
                result = self.mise_run(task, "--", "--lib", "x")
                self.assertEqual(result.returncode, 2)
                self.assertIn("takes no arguments", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_the_ci_aggregate_runs_formatting_protocol_and_every_suite(self):
        self.git("commit", "-q", "--allow-empty", "-m", "base")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        result = self.mise_run("ci")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sorted(call[0] for call in self.calls()), sorted([
            "check-format", "check-protocol-contract", "check-older-clients", "check-update-sources",
            "check-bundled-assets", "check-lane-isolation", "script-contracts", "script-contracts",
        ]))
        self.assertIn(["check-format", "--all"], self.calls())

    def test_setup_installs_the_toolchain_rust_toolchain_toml_names_then_runs_the_doctor(self):
        toolchain = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]
        result = self.mise_run("setup")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), [
            ["rustup", "toolchain", "install", "--no-self-update", toolchain["channel"],
             "--profile", toolchain["profile"], *(f"--component={c}" for c in toolchain["components"])],
            ["doctor"],
        ])

    def test_the_protocol_check_defaults_to_the_merge_base_and_refuses_without_one(self):
        result = self.mise_run("check:protocol")
        self.assertEqual(result.returncode, 2)
        self.assertIn("pass --base REF", result.stderr)
        self.assertEqual(self.calls(), [])
        self.git("commit", "-q", "--allow-empty", "-m", "base")
        base = subprocess.run(["git", "-C", str(self.checkout), "rev-parse", "HEAD"],
                              capture_output=True, text=True, check=True).stdout.strip()
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")
        self.git("commit", "-q", "--allow-empty", "-m", "change")
        result = self.mise_run("check:protocol")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls()[0], ["check-protocol-contract", "--base-ref", base])

    def test_the_protocol_check_compares_with_the_chosen_base(self):
        result = self.mise_run("check:protocol", "--base", "abc123")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls(), [
            ["check-protocol-contract", "--base-ref", "abc123"],
            ["check-older-clients"],
            ["check-update-sources"],
        ])


if __name__ == "__main__":
    unittest.main(verbosity=2)
