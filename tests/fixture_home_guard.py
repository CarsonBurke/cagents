#!/usr/bin/python3
"""Offline fixture-home entry contracts; no native application is launched.

Every executable fixture is classified below. Provider stand-ins and seeders
are exercised with invented homes under /var/tmp. Scene acceptance is limited
to startup: a Bash DEBUG trap stops immediately after the real shared guard
returns, before any native-evidence command or scene action can run.
"""

from __future__ import annotations

from contextlib import chdir, contextmanager
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
from queue import Queue
import re
import select
import shutil
import sqlite3
import struct
import subprocess
import sys
import tarfile
import tempfile
from threading import Thread
import time
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests/fixtures"
MARKER = ".cagents-fixture-root"
SHELL_HELPER = FIXTURES / "lib/fixture-home.sh"
PYTHON_HELPER = ROOT / "scripts/fixture_home.py"
JS_HELPER = FIXTURES / "lib/fixture-home.js"


@dataclass(frozen=True)
class Case:
    filename: str
    variable: str
    mode: str = "stdio"
    installed: str | None = None
    name: str | None = None


# This is deliberately an explicit inventory: a new executable cannot silently
# inherit an exemption or escape the dynamic refusal contracts.
ACP_QUEUE_CUSTODY = Case("acp-queue-custody.py", "HOME", "acp-queue-custody")

CASES = (
    Case("automation-claude.sh", "CLAUDE_CONFIG_DIR"),
    Case("automation-establishment-claude.sh", "CLAUDE_CONFIG_DIR"),
    Case("chat-composer-claude.sh", "CLAUDE_CONFIG_DIR", "version"),
    Case("console-transcript-claude.sh", "CLAUDE_CONFIG_DIR"),
    Case("execution-console-claude.sh", "CLAUDE_CONFIG_DIR"),
    Case("exited-acp-queue.sh", "HOME"),
    Case("wait-outcomes-claude.sh", "CLAUDE_CONFIG_DIR"),
    Case("fixture-codex.sh", "CODEX_HOME", "login", "codex"),
    Case("rehearsal-codex.sh", "CODEX_HOME", "version", "codex"),
    Case("fixture-acp.sh", "HOME", "acp", "agy"),
    Case("fixture-omp.sh", "HOME", "stdio", "omp"),
    Case("fixture-gh.sh", "HOME", "forge", "gh"),
    Case("fixture-xdg-open.sh", "HOME", "open", "xdg-open"),
    Case("fixture-ssh.sh", "HOME", "ssh", "ssh"),
    Case("linear-curl.sh", "HOME", "linear", "curl"),
    Case("claude-unknown-frames.py", "CLAUDE_CONFIG_DIR", "version"),
    Case("claude-upgrade-continuity.py", "CLAUDE_CONFIG_DIR", "continuity"),
    Case("rehearsal-claude-no-init.py", "CLAUDE_CONFIG_DIR", "version"),
    Case("rehearsal-claude-exit-mid-turn.py", "CLAUDE_CONFIG_DIR", "version"),
    Case("codex-child-errors.py", "CODEX_HOME", "version"),
    Case("codex-tool-rows.py", "CODEX_HOME", "version"),
    Case("codex-usage-resets.py", "CODEX_HOME", "version"),
    Case("codex-permission-review.py", "CODEX_HOME", "version"),
    Case("rehearsal-codex.py", "CODEX_HOME", "version"),
    Case("terminal-escape-codex.py", "CODEX_HOME", "version"),
    Case("fake-acp-agent.py", "HOME"),
    ACP_QUEUE_CUSTODY,
    Case("omp-child-errors.py", "HOME"),
    Case("provider-stdout-noise.py", "HOME", "omp-pipe", name="stdout_noise_omp_home"),
    Case("provider-stdout-noise.py", "CODEX_HOME", "codex-pipe", name="stdout_noise_codex_config"),
    Case("factory-day.py", "CLAUDE_CONFIG_DIR", "day-work"),
    Case("browser-import-profiles.py", "HOME"),
    Case("claude-long-history.py", "HOME", "long-history"),
    Case("claude-damaged-history.py", "HOME", "damaged-history"),
    Case("claude-steered-history.py", "HOME", "steered-history"),
    Case("conversation-work.py", "HOME", "conversation"),
    Case("candidates-triage.py", "HOME", "candidates"),
    Case("live-agent-status-seed.py", "HOME", "status-seed"),
    Case("seed-refusal-registry.py", "HOME", "registry"),
    Case("unnamed-agent-thread.py", "HOME", "unnamed"),
    Case("claude-resume-history.py", "CLAUDE_CONFIG_DIR", "root-claude"),
    Case("codex-resume-history.py", "CODEX_HOME", "root-codex"),
    Case("usage-reset-fixture.py", "CLAUDE_CONFIG_DIR", "root-reset"),
    Case("native-account-registry.py", "HOME", "root-account"),
    Case("native-retired-ownership.py", "HOME", "root-retired"),
)

SCENES = (
    "account-continue-scene.sh",
    "account-forecast-scene.sh", "account-route-scene.sh", "accounts-pane-scene.sh",
    "activity-timeline-scene.sh", "agent-arrange-scene.sh", "agent-file-open-scene.sh",
    "account-switch-busy-scene.sh",
    "busy-workspace-scene.sh",
    "storage-scene.sh",
    "artifact-card-scene.sh",
    "chat-loop-scene.sh", "chat-names-scene.sh", "inspector-activity-scene.sh", "inspector-started-scene.sh",
    "automation-account-scene.sh", "automation-channel-scene.sh", "automation-missed-scene.sh",
    "automation-request-scene.sh", "account-usage-scene.sh", "courier-steer-scene.sh", "interrupt-scene.sh",
    "live-agent-status-scene.sh",
    "message-card-scene.sh", "mobile-scene.sh", "nested-agents-scene.sh", "owner-message-scene.sh",
    "plan-card-scene.sh", "plan-reopen-scene.sh", "queued-for-agent-scene.sh",
    "reasoning-row-scene.sh", "reboot-scene.sh", "result-in-chat-scene.sh",
    "seed-refusal-scene.sh", "sidebar-rail-scene.sh", "spawn-label-attention-scene.sh",
    "spawn-placement-scene.sh", "stranded-agent-scene.sh", "streaming-chats-scene.sh",
    "transcript-rhythm-scene.sh",
    "unnamed-agent-thread-scene.sh",
    "update-resume-scene.sh", "waiting-agent-scene.sh", "waiting-automation-scene.sh",
    "worked-fold-scene.sh",
)

NOT_APPLICABLE = {
    "app-memory-scene.sh": "runs published apps, each with HOME and XDG directories it creates under BENCH_DIR/run",
    "app-memory-scene/measure.py": "read-only census of /proc; writes no files",
    "app-memory-scene/work.sh": "prints lines and waits; reads and writes no files",
    "agent-browser-scene.sh": "all writes go through native-evidence env, behind the shared guard",
    "agent-browser-pages.py": "loopback page server; writes only in the directory the guarded scene gives it",
    "agent-browser-drive.py": "CDP client an agent runs; writes only the output path the guarded scene gives it",
    "chat-footer-scene.sh": "all writes go through native-evidence env/cli",
    "chat-terminal-roundtrip.sh": "all writes go through native-evidence env/cli",
    "ended-terminal-to-chat.sh": "all writes go through native-evidence env/cli",
    "codex-by-hand-to-chat.sh": "all writes go through native-evidence env/cli",
    "codex-terminal-roundtrip.sh": "all writes go through native-evidence env/cli",
    "declined-send-scene.sh": "all writes go through native-evidence env/cli",
    "delivery-notices-scene.sh": "all writes go through native-evidence env/cli",
    "inspector-summary-scene.sh": "all writes go through native-evidence env/cli",
    "worktree-base-scene.sh": "all writes go through native-evidence env/cli",
    "pending-terminal-save-scene.sh": "all writes go through native-evidence env/cli",
    "usage-reset-scene.sh": "all writes go through native-evidence env/cli",
    "saved-commands-scene.sh": "all writes go through native-evidence env",
    "model-picker-scene.sh": "all writes go through native-evidence env/cli",
    "composer-attachments-scene.sh": "all writes go through native-evidence env/nested",
    "file-drag-source.py": "window that offers the given URIs to a drag; reads and writes no files",
    "computers-ssh.py": "runs commands only as a marked private user beside its own root; see tests/computers_ssh.py",
    "neutral-host-name.c": "library that only answers the host name; opens no files",
    "slept-clock.c": "library that only reads the fixture's slept-seconds; writes no files",
    "storage-fault.c": "library that only reads its marker below HOME; the scene that preloads it is guarded",
    "notification-server.py": "notification recorder on the session bus; writes only the record, cursor and shot paths native-evidence gives it",
    "many-subagents-frames.py": "generates a static JSONL asset from an explicit output path",
    "activity-timeline-scene/frames.py": "writes only the frames path the guarded scene gives it",
    "busy-workspace-scene/summary.py": "read-only log summarizer; no provider or app state",
    "streaming-chats-scene/frames.py": "writes only the frames path the guarded scene gives it",
    "streaming-chats-scene/summary.py": "read-only log summarizer; no provider or app state",
    "worked-fold-scene/frames.py": "writes only the frames path the guarded scene gives it",
    "codex-transcript-benchmark.py": "creates JSONL assets in an explicit output directory",
    "check-claude-resume-history.py": "unittest harness creates invented fixture roots",
    "test_seed_refusal_registry.py": "unittest harness creates invented fixture roots",
    "reasoning-row-scene/locate.py": "read-only OCR parser; no provider or app state",
    "reasoning-row-scene/test_locate.py": "read-only OCR parser unittest harness",
    "lib/fixture-home.sh": "shared guard definition, not an executable provider",
    "lib/fixture-home.js": "shared guard definition for future JavaScript fixtures",
    "lib/fixture-link.py": "relay library loaded by the guarded fixture SSH entry point",
    "lib/palette.sh": "opens the command palette for the guarded scenes; writes nothing",
    "lib/scene-agents.sh": "agents the guarded scenes start; writes only the frames and turns paths they checked",
}

# Its C compilation and real bind/log startup contracts live in this suite;
# it is still covered by the inventory and must call its language's guard.
EXTERNAL_GUARDED = {
    "rehearsal-startup-bind.c": "tests/rehearse_update_retry_bind.py",
    "agy-terminal.c": "NewWriterContracts",
    "claude-terminal.js": "NewWriterContracts",
    "codex-terminal.js": "NewWriterContracts",
    "cleared-terminal-recovery.py": "NewWriterContracts",
    "courier-receipt-lock.py": "NewWriterContracts",
    "stale-chat-copy.py": "NewWriterContracts",
    "foreign-draft-identity.py": "NewWriterContracts",
    "pull-request-reference-scope.py": "NewWriterContracts",
    "pull-request-reference-table.py": "NewWriterContracts",
    "offline-review-cache.py": "NewWriterContracts and tests/offline_review_cache_fixture.py",
    "work-board-projects.py": "NewWriterContracts and tests/work_board_projects_fixture.py",
    "device-files-large.py": "NewWriterContracts",
    "account-history.py": "tests/account_history_fixture.py",
    "work-board.py": "NewWriterContracts",
    "image-gallery-scene.sh": "NewWriterContracts",
    "raw-id-scene.sh": "NewWriterContracts",
    "resumed-helper-scene.sh": "NewWriterContracts",
    "step-failures-scene.sh": "NewWriterContracts",
    "candidates-triage-scene.sh": "NewWriterContracts",
    "steward-queue-scene.sh": "NewWriterContracts",
    "work-board-scene.sh": "NewWriterContracts",
    "mobile-computers-scene.sh": "NewWriterContracts",
    "website-scene.py": "NewWriterContracts",
    "website-scene.sh": "NewWriterContracts",
}

OUTSIDE_GUARDED = {
    "scripts/native-evidence-seed.py": "StateWriterContracts",
    "scripts/rehearse_update_fault.py": "OutsideScriptContracts",
    "scripts/run-redraw-latency": "OutsideScriptContracts and tests/redraw_latency.py",
}


def snapshot(root):
    """Notice creation, deletion, replacement, contents, mode and timestamps."""
    found = {}
    for path in (root, *sorted(root.rglob("*"))):
        info = path.lstat()
        contents = (os.readlink(path) if path.is_symlink() else
                    hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None)
        found[str(path.relative_to(root))] = (info.st_mode, info.st_mtime_ns,
                                             info.st_ctime_ns, info.st_ino, contents)
    return found


def fixture_scripts(root):
    """Discover source scripts, including provider stand-ins without suffixes."""
    found = set()
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        with path.open("rb") as source:
            shebang = source.read(2) == b"#!"
        if path.suffix in (".sh", ".py", ".js", ".c") or shebang:
            found.add(str(path.relative_to(root)))
    return found


def node_executable():
    directories = [Path(os.path.realpath(entry)) for entry in os.get_exec_path()]
    node = shutil.which("node", path=os.pathsep.join(map(str, directories)))
    if node is None:
        return None

    data_dir = os.environ.get("MISE_DATA_DIR")
    configured_shims = Path(os.path.realpath(Path(data_dir) / "shims")) if data_dir else None

    def mise_shims(directory):
        return directory == configured_shims or directory.parts[-2:] == ("mise", "shims")

    if not mise_shims(Path(node).parent):
        return node

    # The fixture replaces HOME, so resolve the caller's selected tool before
    # starting it. A stale shim does not mean Node is available.
    if mise := shutil.which("mise"):
        result = subprocess.run([mise, "which", "node"], stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, check=False)
        if result.returncode == 0:
            resolved = Path(result.stdout.rstrip("\n"))
            directory = Path(os.path.realpath(resolved.parent))
            if resolved.is_absolute() and not mise_shims(directory) and shutil.which(resolved):
                return str(resolved)

    path = os.pathsep.join(str(directory) for directory in directories if not mise_shims(directory))
    return shutil.which("node", path=path) if path else None


class Home(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="fixture-home-contract-", dir="/var/tmp")
        self.addCleanup(self.scratch.cleanup)
        self.base = Path(self.scratch.name)
        self.task = self.base / "task"
        self.task.mkdir(mode=0o700)
        (self.task / ".native-evidence").touch(mode=0o600)
        self.home = self.task / "fixture"
        self.home.mkdir(mode=0o700)
        for name in ("bin", "home", "home/.claude", "home/.codex", "home/.config",
                     "runtime", "data", "config", "state", "logs", "project/.git", "acp/agy"):
            (self.home / name).mkdir(parents=True, exist_ok=True, mode=0o700)
        self.account = self.base / "account"
        self.account.mkdir(mode=0o700)
        (self.account / "credentials.json").write_text('{"invented":"keep exactly"}\n')
        (self.account / "sessions").mkdir(mode=0o700)
        (self.account / "sessions/keep.jsonl").write_text('{"invented":"history"}\n')
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(self.home / "home"),
            "CLAUDE_CONFIG_DIR": str(self.home / "home/.claude"),
            "CODEX_HOME": str(self.home / "home/.codex"),
            "XDG_RUNTIME_DIR": str(self.home / "runtime"),
            "XDG_DATA_HOME": str(self.home / "data"),
            "XDG_CONFIG_HOME": str(self.home / "config"),
            "XDG_CACHE_HOME": str(self.home / "home/.cache"),
            "FAKE_ACP_STATE": str(self.home / "acp/agy"),
            "CLAUDE_ESTABLISHMENT_FIXTURE_ROOT": str(self.home),
            "LINEAR_FIXTURE": str(self.home),
            "CAGENTS_EVIDENCE_FIXTURE": str(self.home),
            "CAGENTS_EVIDENCE_TASK": str(self.task),
            "CAGENTS_TOOL_ROWS_FIXTURE_ROOT": str(self.home),
            "CAGENTS_CHILD_ERROR_FIXTURE_ROOT": str(self.home),
            "CAGENTS_USAGE_RESETS_FIXTURE_ROOT": str(self.home),
            "CAGENTS_ESCAPE_FIXTURE_ROOT": str(self.home),
            "TMPDIR": str(self.base),
            "PYTHONDONTWRITEBYTECODE": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
        }

    def marked(self):
        (self.home / MARKER).touch(mode=0o600)

    def run_command(self, command, *, env=None, cwd=None, input=""):
        return subprocess.run(command, input=input, text=True, capture_output=True,
                              env=self.env if env is None else env,
                              cwd=self.home if cwd is None else cwd, timeout=15)

    def node(self):
        node = node_executable()
        if node is None:
            self.skipTest("Node.js is unavailable")
        return node

    def assert_refusal(self, result, variable, path):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        lines = result.stderr.splitlines()
        self.assertEqual(len(lines), 1, result.stderr)
        self.assertIn("fixture", lines[0].lower())
        self.assertIn("refus", lines[0].lower())
        self.assertIn(variable, lines[0])
        self.assertIn(str(path), lines[0])

    def install(self, case):
        target = self.home / "bin" / case.installed
        shutil.copy2(FIXTURES / case.filename, target)
        # Installed fixtures retain their usual native-evidence directory shape.
        for leaf in ("bin/lib", "libexec", "libexec/codex", "libexec/acp", "libexec/omp", "scripts", "tests/fixtures/lib"):
            (self.home / leaf).mkdir(parents=True, exist_ok=True)
        for leaf in ("libexec/fixture-home.sh", "libexec/fixture_home.py",
                     "libexec/codex/fixture_home.py", "libexec/acp/fixture_home.py",
                     "scripts/fixture_home.py"):
            shutil.copy2(PYTHON_HELPER if leaf.endswith(".py") else SHELL_HELPER,
                         self.home / leaf)
        shutil.copy2(SHELL_HELPER, self.home / "tests/fixtures/lib/fixture-home.sh")
        shutil.copy2(SHELL_HELPER, self.home / "bin/lib/fixture-home.sh")
        if case.installed == "ssh":
            shutil.copy2(FIXTURES / "lib/fixture-link.py", self.home / "bin/lib/fixture-link.py")
        for source in FIXTURES.glob("*.py"):
            shutil.copy2(source, self.home / "libexec/codex" / source.name)
        shutil.copy2(FIXTURES / "fake-acp-agent.py", self.home / "libexec/acp/fake-acp-agent.py")
        shutil.copy2(FIXTURES / "omp-child-errors.py", self.home / "libexec/omp/omp-child-errors.py")
        (self.home / "libexec/codex/peer").write_text("tool-rows\n")
        (self.home / "home/.config/fixture-forge").touch()
        (self.home / "read").write_text('{"data":{}}\n')
        return target

    def matched_caller(self):
        """A shell standing for a window, with its matched cagents beside it.

        The trailing exit keeps the shell from replacing itself with the
        script, which must see it as its parent."""
        products = self.base / "products"
        if not products.exists():
            products.mkdir(mode=0o700)
            shutil.copy2("/bin/sh", products / "sh")
            (products / "cagents").write_text("#!/bin/sh\n")
            (products / "cagents").chmod(0o700)
        return [str(products / "sh"), "-c", 'sh "$@"; exit $?', "caller"]

    def install_claude_continuity(self):
        root = self.base / "updater1513-contract"
        root.mkdir(mode=0o700)
        (root / MARKER).touch(mode=0o600)
        (root / "bin").mkdir()
        (root / "scripts").mkdir()
        shutil.copy2(PYTHON_HELPER, root / "scripts/fixture_home.py")
        provider = root / "bin/claude"
        shutil.copy2(FIXTURES / "claude-upgrade-continuity.py", provider)
        return provider

    def prepare_case(self, case):
        script = self.install(case) if case.installed else FIXTURES / case.filename
        command = (["sh", str(script)] if script.suffix == ".sh" or case.installed
                   else [sys.executable, "-I", "-B", str(script)])
        mode = case.mode
        if mode == "version":
            command.append("--version")
        elif mode == "login":
            command.extend(("login", "status"))
        elif mode == "candidates":
            # Files its candidates through a CLI that accepts everything.
            command.extend(("--cagents", "/bin/true"))
        elif mode == "acp":
            command.append("acp")
        elif mode == "omp-pipe":
            command.extend(("--mode", "rpc-ui"))
        elif mode == "codex-pipe":
            command.append("app-server")
        elif mode == "forge":
            command.extend(("auth", "status", "--json", "hosts"))
        elif mode == "open":
            command.append("https://example.invalid/fixture")
        elif mode == "ssh":
            (self.home / "devices/fixture-device/home").mkdir(parents=True)
            command = [*self.matched_caller(), str(script),
                       "-T", "-o", "BatchMode=yes", "--", "fixture-device", "true"]
        elif mode == "long-history":
            command.extend((str(self.home / "project"), "--turns", "129"))
        elif mode in ("damaged-history", "steered-history"):
            command.append(str(self.home / "project"))
        elif mode == "status-seed":
            command.append(str(self.home))
        elif mode == "root-claude" or mode == "root-codex":
            # These seeders deliberately require a fresh provider directory.
            shutil.rmtree(self.home / ("home/.claude" if mode == "root-claude" else "home/.codex"))
            command.extend((str(self.home), "--turns", "1"))
        elif mode == "root-reset":
            command.extend(("seed", str(self.home)))
        elif mode == "root-account":
            command.extend(("prepare", str(self.home)))
        elif mode == "root-retired":
            command.extend((str(self.home), "11111111-2222-4333-8444-555555555555"))
        elif mode == "registry" or mode == "unnamed":
            directory = self.home / "data/cagents-development"
            directory.mkdir()
            with sqlite3.connect(directory / "workspace-model.sqlite3") as database:
                database.execute("CREATE TABLE agents(id TEXT,record TEXT,closed INTEGER)")
                database.execute("CREATE TABLE agent_authorities(token TEXT,source TEXT,session_id TEXT)")
                database.execute("CREATE TABLE panes(id TEXT,kind TEXT,resource TEXT,descriptor TEXT,provider_session TEXT)")
                if mode == "unnamed":
                    record = {"session": {"Chat": {"id": "invented-chat",
                              "launch": {"provider": "Codex", "session_id": "invented-thread"}}}}
                    database.execute("INSERT INTO agents VALUES(?,?,0)", ("invented-agent", json.dumps(record)))
            command.append("status" if mode == "registry" else "forget")
        elif mode == "conversation":
            (self.home / "project/.git").rmdir()
            # The snapshot must see a quiet repository after fixture setup.
            for arguments in (("init", "--quiet", "--initial-branch=main"),
                              ("-c", "maintenance.auto=false", "-c", "user.name=Fixture",
                               "-c", "user.email=fixture@example.invalid",
                               "commit", "--quiet", "--allow-empty", "--message", "Fixture project")):
                result = self.run_command(["git", *arguments], cwd=self.home / "project")
                self.assertEqual(result.returncode, 0, result.stderr)
        elif mode == "day-work":
            # What each offline agent runs, before it was given a task.
            (self.home / "ledger.jsonl").touch()
            history = self.home / "conversation.jsonl"
            history.touch()
            command.extend(("work", str(history), "1", "1"))
        elif mode == "continuity":
            command = [sys.executable, "-I", "-B", str(self.install_claude_continuity()), "--version"]
        elif mode == "acp-queue-custody":
            scripts = self.home / "scripts"
            scripts.mkdir()
            shutil.copy2(PYTHON_HELPER, scripts)
            provider = shutil.copy2(script, self.home / "agy")
            command = [sys.executable, "-I", "-B", str(provider)]
            self.env.update(
                CAGENTS_ACP_QUEUE_CUSTODY_GATE=str(self.home / "gate"),
                CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS=str(self.home / "prompts.jsonl"),
            )
        return command


def fixture_contract(case, kind):
    def contract(self):
        command = self.prepare_case(case)
        explicit = case.mode.startswith("root-")
        if kind == "marked":
            self.marked()
        elif explicit:
            self.env.pop(case.variable, None)
        elif kind == "unmarked":
            # Other guards receive a valid fixture; the selected effective
            # config path alone points at an invented live-looking account.
            self.marked()
            self.env[case.variable] = str(self.account)
        else:
            self.env.pop(case.variable, None)
        before = snapshot(self.base)
        if kind == "marked" and case.mode == "root-retired":
            # Its normal mutation requires a retired native actor. Acceptance
            # here stops after the real guard, without opening a model. Its
            # model mutation is covered by tests/native_retired_ownership.py.
            wrapper = """import runpy,sys
target=sys.argv.pop(1)
def trace(frame,event,arg):
    if event=='return' and frame.f_code.co_name=='require_fixture_home':
        if arg is not None:
            print('fixture startup accepted')
            raise SystemExit(0)
    return trace
sys.settrace(trace)
runpy.run_path(target,run_name='__main__')
"""
            command = [sys.executable, "-I", "-B", "-c", wrapper, *command[3:]]
        result = self.run_command(command)
        if kind == "marked":
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("fixture-home: refusing", result.stderr)
        else:
            path = (self.home / "home" if case.variable == "HOME" else
                    self.home / "home" / (".codex" if case.variable == "CODEX_HOME" else ".claude"))
            expected = path.resolve() if explicit else self.account if kind == "unmarked" else "<unset>"
            # Installed Codex launchers supply their own fixture-home default;
            # it is refused when that installation has no positive marker.
            if kind == "unset" and case.installed == "codex":
                expected = (self.home / "home/.codex").resolve()
            self.assert_refusal(result, case.variable, expected)
            self.assertEqual(snapshot(self.base), before, "refusal changed fixture/account files")
    return contract


class FixtureEntryContracts(Home):
    def test_exited_acp_queue_refuses_unmarked_working_directory(self):
        self.marked()
        command = self.prepare_case(Case("exited-acp-queue.sh", "HOME"))
        before = snapshot(self.base)
        result = self.run_command(command, cwd=self.account)
        self.assert_refusal(result, "PWD", self.account)
        self.assertEqual(snapshot(self.base), before)

    def test_claude_continuity_publishes_a_complete_completion_marker(self):
        provider = self.install_claude_continuity().resolve()
        root = provider.parent.parent
        workload = root / "fixture-inputs/workload"
        for leaf in ("account-alpha", "account-beta", "project"):
            (workload / leaf).mkdir(parents=True, mode=0o700)
        (root / "home").mkdir(mode=0o700)
        env = {**self.env, "HOME": str(root / "home"),
               "CLAUDE_CONFIG_DIR": str(workload / "account-alpha")}
        marker = root / "provider-done"
        # A direct write can expose an empty marker before writing its contents.
        # Catch that open deterministically without racing a reader or a close.
        monitor = """\
import os
import runpy
import sys

provider, marker = sys.argv[1:]

def check(event, arguments):
    if event == "open" and arguments[0] == marker and arguments[2] & (os.O_WRONLY | os.O_RDWR):
        raise AssertionError("provider completion marker must not be opened for writing")

sys.addaudithook(check)
runpy.run_path(provider, run_name="__main__")
"""
        prompt = json.dumps({
            "type": "user", "uuid": "fixture-prompt", "message": {"content": "LIVE_WORK_1513"},
        })
        result = self.run_command([sys.executable, "-I", "-B", "-c", monitor, str(provider), str(marker)],
                                  env=env, cwd=workload / "project", input=prompt + "\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout.splitlines()[-1])["type"], "result")
        self.assertEqual(marker.read_text(), "done")

    def test_omp_starts_with_a_python_shim_on_the_caller_path(self):
        shim = self.base / "mise/shims/python3"
        shim.parent.mkdir(parents=True)
        shim.write_text("#!/bin/sh\nexit 78\n")
        shim.chmod(0o700)
        self.env["PATH"] = os.pathsep.join((str(shim.parent), "/usr/bin", "/bin"))
        self.marked()
        command = self.prepare_case(Case("fixture-omp.sh", "HOME", "stdio", "omp"))
        result = self.run_command(command)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {"type": "ready"})


class FixtureDevice(Home):
    """The fixture's ssh reaches only its own devices, as a fresh login."""

    def setUp(self):
        super().setUp()
        self.marked()
        self.ssh = self.install(Case("fixture-ssh.sh", "HOME", installed="ssh"))
        self.device = self.home / "devices/fixture-device"
        (self.device / "home").mkdir(parents=True)
        self.env["CAGENTS_AGENT_AUTHORITY"] = "invented-authority"

    def ssh_command(self, *arguments, caller=None):
        caller = self.matched_caller() if caller is None else caller
        return self.run_command([*caller, str(self.ssh), "-T", "-o", "BatchMode=yes", *arguments])

    def test_a_device_runs_the_command_in_its_own_login(self):
        result = self.ssh_command("--", "fixture-device", "env")
        self.assertEqual(result.returncode, 0, result.stderr)
        seen = dict(line.split("=", 1) for line in result.stdout.splitlines() if "=" in line)
        self.assertEqual(seen["HOME"], str(self.device / "home"))
        self.assertEqual(seen["XDG_DATA_HOME"], str(self.device / "data"))
        self.assertEqual(seen["XDG_RUNTIME_DIR"], str(self.home / "runtime/dev-fixture-device"))
        self.assertEqual(seen["CAGENTS_FIXTURE_DEVICE_OF"], str(self.home))
        self.assertEqual(seen["PATH"].split(":")[:2],
                         [str((self.base / "products").resolve()), str(self.home / "bin")])
        # Nothing of the window's session reaches the device, its authority least of all.
        for name in ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_EVIDENCE_TASK", "CLAUDE_ESTABLISHMENT_FIXTURE_ROOT"):
            self.assertNotIn(name, seen)
        self.assertEqual((self.home / "runtime/dev-fixture-device").stat().st_mode & 0o777, 0o700)

    def test_the_command_reads_as_one_remote_shell_line(self):
        result = self.ssh_command("fixture-device", "printf '%s|' a 'b c'")
        self.assertEqual((result.returncode, result.stdout), (0, "a|b c|"), result.stderr)

    def test_a_refused_login_says_only_what_ssh_would(self):
        said = "me@fixture-device: Permission denied (publickey,password).\n"
        (self.device / "refuses").write_text(said)
        result = self.ssh_command("fixture-device", "true")
        self.assertEqual((result.returncode, result.stdout, result.stderr), (255, "", said))

    def test_a_slow_link_paces_what_reaches_the_device(self):
        (self.device / "link-bytes-per-second").write_text("2000")
        sent = "x" * 1000
        started = time.monotonic()
        result = subprocess.run([*self.matched_caller(), str(self.ssh), "--", "fixture-device", "wc -c"],
                                input=sent, text=True, capture_output=True, env=self.env,
                                cwd=self.home, timeout=15)
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "1000"), result.stderr)
        self.assertGreaterEqual(time.monotonic() - started, 0.4)

    def test_link_delay_applies_in_both_directions_and_preserves_eof(self):
        (self.device / "link-delay-ms").write_text("250\n")
        started = time.monotonic()
        result = self.run_command(
            [*self.matched_caller(), str(self.ssh), "fixture-device", "cat"],
            input="echo after a round trip\n",
        )
        self.assertEqual((result.returncode, result.stdout), (0, "echo after a round trip\n"),
                         result.stderr)
        self.assertGreaterEqual(time.monotonic() - started, 0.5)

    def test_a_recorded_link_says_which_messages_it_carried(self):
        recordings = self.device / "link-recordings"
        recordings.mkdir()
        # The connection's greeting, then one stream that asks the same twice.
        frame = lambda kind, stream, body: bytes([kind]) + struct.pack(">II", stream, len(body)) + body
        ask = lambda request: b"\0\1" + bytes([request]) + b"\0\0\0\5probe" + b"body"
        message = lambda body: struct.pack(">I", len(body)) + body
        sent = (frame(1, 0, b"cagents-multiplex\1") + frame(2, 1, b"")
                + frame(5, 1, message(ask(1)) + message(ask(2))))
        link = self.open_link("cat")
        self.assertEqual(link.communicate(sent, timeout=5)[0], sent)
        read = subprocess.run([sys.executable, "-I", "-B", ROOT / "scripts/device-traffic", recordings],
                              capture_output=True, text=True, timeout=30, check=True).stdout
        self.assertIn(f"to the device: {len(sent)} bytes", read)
        self.assertRegex(read, r" 2 x probe \(largest 20, 1 distinct\)")

    def test_only_the_next_link_loses_replies_after_the_prefix(self):
        marker = self.device / "blackhole-next-after-bytes"
        marker.write_text("2\n")
        link = self.open_link("cat")
        try:
            link.stdin.write(b"ABCDEF")
            link.stdin.flush()
            self.assertEqual(select.select([link.stdout], [], [], 5)[0], [link.stdout])
            self.assertEqual(link.stdout.read(2), b"AB")
            self.assertEqual(select.select([link.stdout], [], [], 0.2)[0], [])
            self.assertIsNone(link.poll())
            self.assertFalse(marker.exists())
            result = self.ssh_command("fixture-device", "printf healthy")
            self.assertEqual((result.returncode, result.stdout), (0, "healthy"), result.stderr)
            link.stdin.close()
            self.assertEqual(link.wait(timeout=5), 0)
            self.assertEqual(link.stdout.read(), b"")
        finally:
            link.kill()
            link.wait()
            for stream in (link.stdin, link.stdout, link.stderr):
                stream.close()

    def test_an_unreachable_device_refuses_connections_until_it_returns(self):
        (self.device / "unreachable").touch()
        result = self.ssh_command("--", "fixture-device", "printf reached")
        self.assertEqual((result.returncode, result.stdout), (255, ""))
        self.assertIn("Connection refused", result.stderr)
        self.assertFalse((self.device / "data").exists())
        (self.device / "unreachable").unlink()
        result = self.ssh_command("--", "fixture-device", "printf reached")
        self.assertEqual((result.returncode, result.stdout), (0, "reached"), result.stderr)

    def open_link(self, command):
        return subprocess.Popen([*self.matched_caller(), str(self.ssh), "--", "fixture-device", command],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                env=self.env, cwd=self.home)

    def test_a_dropped_link_ends_open_sessions_and_refuses_new_ones(self):
        link = self.open_link("cat")
        try:
            link.stdin.write(b"before\n")
            link.stdin.flush()
            self.assertEqual(link.stdout.readline(), b"before\n")
            (self.device / "drop").touch()
            self.assertEqual(link.wait(timeout=5), 255)
            self.assertIn(b"closed by remote host", link.stderr.read())
            result = self.ssh_command("--", "fixture-device", "printf reached")
            self.assertEqual((result.returncode, result.stdout), (255, ""))
            (self.device / "drop").unlink()
            result = self.ssh_command("--", "fixture-device", "printf reached")
            self.assertEqual((result.returncode, result.stdout), (0, "reached"), result.stderr)
        finally:
            link.kill()
            link.wait()
            for stream in (link.stdin, link.stdout, link.stderr):
                stream.close()

    def test_a_frozen_link_carries_nothing_until_it_thaws(self):
        link = self.open_link("cat")
        try:
            (self.device / "freeze").touch()
            link.stdin.write(b"held\n")
            link.stdin.flush()
            ready, _, _ = select.select([link.stdout], [], [], 0.6)
            self.assertEqual(ready, [])
            (self.device / "freeze").unlink()
            self.assertEqual(link.stdout.readline(), b"held\n")
            link.stdin.close()
            self.assertEqual(link.wait(timeout=5), 0)
        finally:
            link.kill()
            link.wait()
            for stream in (link.stdin, link.stdout, link.stderr):
                stream.close()

    def test_a_silenced_link_never_answers_again_while_new_ones_do(self):
        # One written before a link opened doesn't touch it.
        silence = self.device / "silence-open"
        silence.touch()
        link = self.open_link("cat")
        try:
            link.stdin.write(b"before\n")
            link.stdin.flush()
            self.assertEqual(link.stdout.readline(), b"before\n")
            silence.touch()
            link.stdin.write(b"lost\n")
            link.stdin.flush()
            self.assertEqual(select.select([link.stdout], [], [], 0.6)[0], [])
            result = self.ssh_command("--", "fixture-device", "printf reached")
            self.assertEqual((result.returncode, result.stdout), (0, "reached"), result.stderr)
            silence.unlink()
            self.assertEqual(select.select([link.stdout], [], [], 0.6)[0], [])
            self.assertIsNone(link.poll())
        finally:
            link.kill()
            link.wait()
            for stream in (link.stdin, link.stdout, link.stderr):
                stream.close()

    def test_multiplexing_controls_succeed_without_running_anything(self):
        result = self.ssh_command("-O", "exit", "fixture-device")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.device / "data").exists())

    def test_a_caller_without_a_matched_cagents_reaches_no_device(self):
        bare = self.base / "bare"
        bare.mkdir(mode=0o700)
        shutil.copy2("/bin/sh", bare / "sh")
        result = self.ssh_command("--", "fixture-device", "true",
                                  caller=[str(bare / "sh"), "-c", 'sh "$@"; exit $?', "caller"])
        self.assertEqual(result.returncode, 255)
        self.assertIn("matched cagents", result.stderr)
        self.assertFalse((self.device / "data").exists())

    def test_redirected_login_paths_are_refused_before_creating_device_state(self):
        # A different fixture can be marked without belonging to this task.
        (self.account / MARKER).touch(mode=0o600)
        caller = self.matched_caller()
        for variable, path in (
            ("XDG_DATA_HOME", self.device / "data"),
            ("XDG_CONFIG_HOME", self.device / "config"),
            ("XDG_CACHE_HOME", self.device / "cache"),
            ("XDG_STATE_HOME", self.device / "state"),
            ("XDG_RUNTIME_DIR", self.home / "runtime/dev-fixture-device"),
            ("CLAUDE_CONFIG_DIR", self.device / "home/.claude"),
            ("CODEX_HOME", self.device / "home/.codex"),
        ):
            with self.subTest(variable=variable):
                path.symlink_to(self.account, target_is_directory=True)
                before = snapshot(self.base)
                result = self.ssh_command("--", "fixture-device", "printf 'command ran'",
                                          caller=caller)
                self.assert_refusal(result, variable, self.account)
                self.assertEqual(result.stdout, "")
                self.assertEqual(snapshot(self.base), before)
                path.unlink()

    def test_device_uses_the_validated_path_with_a_trailing_newline(self):
        data = self.device / "configured\n"
        data.mkdir()
        (self.device / "configured").symlink_to(self.account, target_is_directory=True)
        (self.device / "data").symlink_to(data, target_is_directory=True)
        result = self.ssh_command("--", "fixture-device", 'printf "%s." "$XDG_DATA_HOME"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, f"{data}.")

    def test_device_runtime_must_stay_under_the_session_runtime(self):
        data = self.home / "data"
        runtime = self.home / "runtime/dev-fixture-device"
        runtime.symlink_to(data, target_is_directory=True)
        before = snapshot(self.home)
        result = self.ssh_command("--", "fixture-device", "true")
        self.assert_refusal(result, "XDG_RUNTIME_DIR", data)
        self.assertEqual(snapshot(self.home), before)

    def test_any_other_host_does_not_resolve(self):
        for host in ("build-host", "../devices/fixture-device", "user@fixture-device"):
            with self.subTest(host=host):
                result = self.ssh_command("--", host, "true")
                self.assertEqual(result.returncode, 255)
                self.assertIn("Could not resolve hostname", result.stderr)


for _case in CASES:
    _name = _case.name or _case.filename.replace(".", "_").replace("-", "_")
    for _kind in ("unmarked", "unset", "marked"):
        setattr(FixtureEntryContracts, f"test_{_name}_{_kind}", fixture_contract(_case, _kind))


class SceneEntryContracts(Home):
    def scene(self, filename, marked, unset=False, *, refused_variable=None, refused_path=None, copied=False):
        if marked:
            self.marked()
        if unset:
            self.env.pop("CAGENTS_EVIDENCE_TASK", None)
            self.env.pop("HOME", None)
        script = FIXTURES / filename
        if copied:
            tools = self.task / "tools"
            tools.mkdir(exist_ok=True)
            script = Path(shutil.copy2(script, tools))
            (self.home / "bin/lib").mkdir(exist_ok=True)
            for helper in (SHELL_HELPER, FIXTURES / "lib/palette.sh"):
                shutil.copy2(helper, self.home / "bin/lib")
        # Tracing applies only to the real scene, not to sourced helper lines
        # or helper function bodies. The next scene line proves the real guard
        # returned successfully. No native-evidence invocation is permitted.
        callbacks = filename in ("spawn-label-attention-scene.sh", "spawn-placement-scene.sh", "update-resume-scene.sh")
        # These three scenes are sourced by native-evidence callbacks. Supply
        # only the read-only fixture-path response they need before the guard.
        runner = r'''set -T
fixture_contract_script=$1
shift
evidence() {
  if [[ $* == 'env sh -c printf %s "$CAGENTS_EVIDENCE_FIXTURE"' ]]; then
    printf '%s' "$CAGENTS_EVIDENCE_FIXTURE"
  else
    printf '%s\n' 'native commands are forbidden in startup-only contracts' >&2
    exit 99
  fi
}
fixture_contract_guard_seen=
trap 'if [[ ${BASH_SOURCE[0]:-} == "$fixture_contract_script" ]]; then
  case $BASH_COMMAND in
    require_fixture_home\ *) fixture_contract_guard_seen=1 ;;
    *) if [[ -n $fixture_contract_guard_seen ]]; then
         printf "%s\n" "fixture scene startup accepted"
         exit 0
       fi ;;
  esac
fi' DEBUG
source "$fixture_contract_script" "$@"
'''
        before = snapshot(self.base)
        result = self.run_command(["bash", "-c", runner, "fixture-scene-contract", str(script), "wide"])
        if marked and refused_variable is None:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "fixture scene startup accepted")
        else:
            expected = (refused_path if refused_variable else
                        "<unset>" if unset and not callbacks else (self.home / "home").resolve())
            self.assert_refusal(result, refused_variable or "HOME", expected)
        self.assertEqual(snapshot(self.base), before, "startup contract reached a scene write")

    def test_copied_scenes_find_the_installed_guard(self):
        for scene in ("seed-refusal", "unnamed-agent-thread", "sidebar-rail"):
            with self.subTest(scene=scene):
                self.scene(f"{scene}-scene.sh", True, copied=True)

    def test_authority_refusal_precedes_path_and_helper_lookup(self):
        self.env["CAGENTS_AGENT_AUTHORITY"] = "invented"
        self.env.pop("CAGENTS_EVIDENCE_TASK")
        for scene in ("seed-refusal", "unnamed-agent-thread"):
            with self.subTest(scene=scene):
                result = self.run_command(["bash", str(FIXTURES / f"{scene}-scene.sh")])
                self.assertEqual(result.returncode, 77, result.stderr)

    def test_marked_scene_refuses_symlinked_provider_config_before_native_commands(self):
        self.marked()
        config = self.home / "home/.claude"
        config.rmdir()
        config.symlink_to(self.account, target_is_directory=True)
        self.scene("nested-agents-scene.sh", True,
                   refused_variable="CLAUDE_CONFIG_DIR", refused_path=self.account)

    def test_account_switch_scene_refuses_unmarked_notes_before_creating_directory(self):
        self.marked()
        (self.task / MARKER).touch(mode=0o600)
        notes = self.account / "scene-notes"
        self.env["CAGENTS_EVIDENCE_NOTES"] = str(notes)
        # The actual wide scene reaches its notes guard before any native
        # command. Keep its command channel inert even if that ordering breaks.
        self.env["CAGENTS_EVIDENCE_COMMAND"] = "/usr/bin/false"
        before = snapshot(self.base)
        result = self.run_command(["bash", str(FIXTURES / "account-switch-busy-scene.sh"), "wide"])
        self.assert_refusal(result, "CAGENTS_EVIDENCE_NOTES", notes)
        self.assertEqual(snapshot(self.base), before)
        self.assertFalse(notes.exists())


for _scene in SCENES:
    for _kind in ("unmarked", "unset", "marked"):
        def _scene_contract(self, scene=_scene, kind=_kind):
            self.scene(scene, kind == "marked", kind == "unset")
        setattr(SceneEntryContracts, "test_" + _scene.replace(".", "_").replace("-", "_") + "_" + _kind,
                _scene_contract)


class Inventory(unittest.TestCase):
    def test_every_script_is_enumerated_and_provider_like_scripts_call_shared_guard(self):
        paths = fixture_scripts(FIXTURES)
        guarded = {case.filename for case in CASES} | set(SCENES) | set(EXTERNAL_GUARDED)
        self.assertEqual(paths, guarded | set(NOT_APPLICABLE),
                         "classify each new fixture and add its dynamic guard contracts")
        self.assertFalse(guarded & set(NOT_APPLICABLE))
        for filename in sorted(guarded):
            with self.subTest(fixture=filename):
                source = (FIXTURES / filename).read_text()
                if filename.endswith(".js"):
                    check = r"\brequireFixtureHome\b"
                elif filename.endswith(".py"):
                    check = r"\b(?:require_fixture_home|require_fixture_write_target)\b"
                else:
                    check = r"\brequire_fixture_home\b"
                self.assertRegex(source, check, "provider/app-state fixture must call the shared helper")
                helper = "fixture-home" if filename.endswith((".sh", ".js")) else "fixture_home"
                self.assertIn(helper, source)
        # Reference scanning also catches a provider fixture whose name does
        # not identify it. Exemptions above each explain why no guard applies.
        provider_reference = re.compile(r"CLAUDE_CONFIG_DIR|CODEX_HOME|\bHOME\b|\.claude|\.codex")
        for filename in sorted(paths - guarded):
            with self.subTest(unprotected=filename):
                if provider_reference.search((FIXTURES / filename).read_text()):
                    self.assertTrue(NOT_APPLICABLE[filename])

    def test_extensionless_and_new_language_provider_scripts_require_inventory_entries(self):
        with tempfile.TemporaryDirectory(prefix="fixture-inventory-contract-", dir="/var/tmp") as directory:
            root = Path(directory)
            (root / "nested").mkdir()
            (root / "claude").write_text('#!/bin/sh\nprintf "%s" "$CLAUDE_CONFIG_DIR"\n')
            (root / "nested/provider.rb").write_text('#!/usr/bin/env ruby\nputs ENV["CODEX_HOME"]\n')
            (root / "known.py").write_text("pass\n")
            (root / "transcript.jsonl").write_text('{"message":"invented data"}\n')
            discovered = fixture_scripts(root)
            self.assertEqual(discovered, {"claude", "nested/provider.rb", "known.py"})
            declared = {"known.py"}
            self.assertEqual(discovered - declared, {"claude", "nested/provider.rb"},
                             "shebang providers must reach the explicit inventory check")

    def test_standalone_fixture_writers_call_the_shared_helper(self):
        for filename, contract in OUTSIDE_GUARDED.items():
            with self.subTest(script=filename, contract=contract):
                source = (ROOT / filename).read_text()
                self.assertRegex(source, r"\brequire_fixture_home\s*\(?")
                self.assertIn("fixture-home.sh" if filename.endswith("run-redraw-latency")
                              else "fixture_home", source)
        redraw = (ROOT / "scripts/run-redraw-latency").read_text()
        self.assertRegex(redraw, r'>"\$output/\.cagents-fixture-root"')
        self.assertRegex(redraw, r'>"\$sandbox/\.cagents-fixture-root"')

    def test_workspace_state_boundaries_call_the_python_helper(self):
        guarded = ("apply.py", "claude.py", "codex.py", "codex_check.py", "repositories.py", "generate.py")
        not_applicable = {
            "__init__.py": "package marker",
            "cli.py": "dispatches to guarded generators and state writers",
            "content.py": "invented strings and in-memory content",
            "determinism.py": "in-memory deterministic random streams and formatting",
            "profiles.py": "in-memory workload definitions",
            "scenes.py": "invented projects and conversations, in memory",
            "workspace.py": "in-memory plan construction",
        }
        paths = {path.name for path in (ROOT / "scripts/fixture_workspace").glob("*.py")}
        self.assertEqual(paths, set(guarded) | set(not_applicable),
                         "classify new fixture_workspace modules and guard state writers")
        for filename in guarded:
            with self.subTest(module=filename):
                source = (ROOT / "scripts/fixture_workspace" / filename).read_text()
                self.assertRegex(source, r"from fixture_home import .*require_fixture_home")
                self.assertRegex(source, r"require_fixture_home\(")
        self.assertIn("FIXTURE_ROOT_MARKER", (ROOT / "scripts/fixture_workspace/generate.py").read_text())


class NodeLookupContracts(Home):
    def tool(self, directory, name, body):
        directory.mkdir(parents=True, exist_ok=True)
        executable = directory / name
        executable.write_text("#!/bin/sh\n" + body)
        executable.chmod(0o700)
        return executable

    def test_mise_selects_node_before_the_fixture_replaces_home(self):
        shim = self.tool(self.base / "mise/shims", "node", "exit 99\n")
        tools = self.base / "tools"
        self.tool(tools, "mise",
                  '[ "$*" = "which node" ] && [ "$HOME" = "$NODE_CALLER_HOME" ] || exit 1\n'
                  'printf "%s\\n" "$NODE_CALLER_EXECUTABLE"\n')
        selected = self.tool(self.base / "selected", "node", 'printf "%s\\n" "$HOME"\n')
        path = os.pathsep.join(map(str, (shim.parent, tools)))
        self.env["PATH"] = path
        with mock.patch.dict(os.environ, PATH=path, HOME=str(self.account),
                             NODE_CALLER_HOME=str(self.account), NODE_CALLER_EXECUTABLE=str(selected)):
            node = self.node()
            self.assertEqual(node, str(selected))
            result = self.run_command([node])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), self.env["HOME"])

    def test_a_stale_shim_falls_back_to_regular_node_or_skips(self):
        shim = self.tool(self.base / "mise/shims", "node", "exit 99\n")
        tools = self.base / "tools"
        self.tool(tools, "mise", "exit 1\n")
        system = self.tool(self.base / "bin", "node", "exit 0\n")
        with mock.patch.dict(os.environ, PATH=os.pathsep.join(map(str, (shim.parent, tools, system.parent)))):
            self.assertEqual(self.node(), str(system))
            system.unlink()
            with self.assertRaisesRegex(unittest.SkipTest, "Node.js is unavailable"):
                self.node()

    def test_a_relative_node_path_is_resolved_before_entering_the_fixture(self):
        system = self.tool(self.base / "bin", "node", "exit 0\n")
        with mock.patch.dict(os.environ, PATH=os.path.relpath(system.parent)):
            node = self.node()
        self.assertEqual(node, str(system))
        result = self.run_command([node])
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_mise_shims_are_recognized_from_relative_and_custom_paths(self):
        system = self.tool(self.base / "bin", "node", "exit 0\n")
        for name, custom in (("mise", False), ("custom-data", True)):
            with self.subTest(data_dir=name):
                data_dir = self.base / name
                self.tool(data_dir / "shims", "node", "exit 99\n")
                path = os.pathsep.join(("shims", str(system.parent)))
                with chdir(data_dir), mock.patch.dict(os.environ, PATH=path,
                                                      MISE_DATA_DIR=str(data_dir) if custom else ""):
                    self.assertEqual(self.node(), str(system))


class SharedHelperContracts(Home):
    def test_atomic_writer_preserves_an_existing_entry_on_failure(self):
        self.marked()
        target = self.home / "data/state.json"
        target.write_text("original state\n")
        script = """\
import sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from fixture_home import atomic_fixture_write

target = Path(sys.argv[2])
try:
    with atomic_fixture_write("test state", target) as pending:
        pending.write("partial state")
        assert target.read_text() == "original state\\n"
        raise ValueError("stop")
except ValueError as error:
    assert str(error) == "stop"
"""
        identity = target.stat().st_ino
        result = self.run_command([sys.executable, "-I", "-B", "-c", script,
                                   str(PYTHON_HELPER.parent), str(target)])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(target.stat().st_ino, identity)
        self.assertEqual(target.read_text(), "original state\n")
        self.assertEqual(list(target.parent.iterdir()), [target])

    def command(self, language, variable="CLAUDE_CONFIG_DIR", explicit=None):
        if language == "sh":
            script = '. "$1"; shift; require_fixture_home "$@"; printf "%s\\n" "$fixture_home_resolved"'
            return ["sh", "-c", script, "fixture-helper", str(SHELL_HELPER), variable,
                    *([] if explicit is None else [str(explicit)])]
        if language == "python":
            script = ("import sys;sys.path.insert(0,sys.argv[1]);"
                      "from fixture_home import require_fixture_home;"
                      "print(require_fixture_home(sys.argv[2],*sys.argv[3:]))")
            return [sys.executable, "-I", "-B", "-c", script, str(PYTHON_HELPER.parent), variable,
                    *([] if explicit is None else [str(explicit)])]
        script = ("const helper=require(process.argv[1]);"
                  "const requireHome=helper.requireFixtureHome || helper.require_fixture_home;"
                  "console.log(requireHome(process.argv[2], process.argv[3]));")
        return [self.node(), "-e", script, str(JS_HELPER), variable,
                *([] if explicit is None else [str(explicit)])]

    def helper(self, language, scenario):
        self.marked()
        config = self.home / "home/.claude"
        expected = config.resolve()
        explicit = None
        accepted = scenario in ("marked-ancestor", "marker-at-config", "symlink-in", "nonexistent-child", "explicit")
        if scenario == "unmarked":
            self.env["CLAUDE_CONFIG_DIR"] = str(self.account)
            expected = self.account
        elif scenario == "unset":
            self.env.pop("CLAUDE_CONFIG_DIR")
            expected = "<unset>"
        elif scenario == "empty":
            self.env["CLAUDE_CONFIG_DIR"] = ""
            expected = "<unset>"
        elif scenario == "marker-at-config":
            (self.home / MARKER).unlink()
            (config / MARKER).touch()
        elif scenario == "marker-directory":
            (self.home / MARKER).unlink()
            (self.home / MARKER).mkdir()
            accepted = False
        elif scenario == "marker-symlink":
            (self.home / MARKER).unlink()
            (self.home / MARKER).symlink_to(self.account / "credentials.json")
        elif scenario == "symlink-out":
            alias = self.home / "home/linked-account"
            alias.symlink_to(self.account, target_is_directory=True)
            self.env["CLAUDE_CONFIG_DIR"] = str(alias)
            expected = self.account
        elif scenario == "symlink-in":
            alias = self.account / "fixture-alias"
            alias.symlink_to(config, target_is_directory=True)
            self.env["CLAUDE_CONFIG_DIR"] = str(alias)
        elif scenario == "nonexistent-child":
            expected = config / "not-created/provider-home"
            self.env["CLAUDE_CONFIG_DIR"] = str(expected)
        elif scenario == "explicit":
            self.env.pop("CLAUDE_CONFIG_DIR")
            explicit = config
        elif scenario == "newline":
            expected = str(self.account / "line\nbreak").replace("\n", "\\n")
            self.env["CLAUDE_CONFIG_DIR"] = str(self.account / "line\nbreak")
        elif scenario == "newline-parent":
            # Command substitution must not trim a dirname's trailing newline
            # and accidentally inspect its marked, differently named sibling.
            unmarked = self.home.with_name(self.home.name + "\n")
            unmarked.mkdir(mode=0o700)
            config = unmarked / "provider-config"
            self.env["CLAUDE_CONFIG_DIR"] = str(config)
            expected = str(config).replace("\n", "\\n")
        elif scenario == "trailing-newline":
            # Reading a variable through command substitution must preserve
            # its final newline instead of authorizing a marked sibling.
            (self.account / MARKER).touch(mode=0o600)
            config = self.account.with_name(self.account.name + "\n")
            config.mkdir(mode=0o700)
            self.env["CLAUDE_CONFIG_DIR"] = str(config)
            expected = str(config).replace("\n", "\\n")
        before = snapshot(self.base)
        result = self.run_command(self.command(language, explicit=explicit))
        if accepted:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), str(expected))
        else:
            self.assert_refusal(result, "CLAUDE_CONFIG_DIR", expected)
        self.assertEqual(snapshot(self.base), before, "shared guard must never create or modify files")


for _language in ("sh", "python", "js"):
    for _scenario in ("unmarked", "unset", "empty", "marked-ancestor", "marker-at-config",
                      "marker-directory", "marker-symlink", "symlink-out", "symlink-in", "nonexistent-child", "explicit", "newline",
                      "newline-parent", "trailing-newline"):
        def _helper_contract(self, language=_language, scenario=_scenario):
            self.helper(language, scenario)
        setattr(SharedHelperContracts, "test_" + _language + "_" + _scenario.replace("-", "_"),
                _helper_contract)


class StateWriterContracts(Home):
    def test_native_seed_restore_refuses_both_unmarked_sources_and_destinations_before_changes(self):
        seed = self.task / "fixture-seed"
        (seed / "home").mkdir(parents=True)
        (seed / "home/seed.txt").write_text("invented seed\n")
        target = self.home / "home/seed.txt"
        target.write_text("keep the original\n")
        target.chmod(0o400)
        command = [sys.executable, "-I", "-B", str(ROOT / "scripts/native-evidence-seed.py"),
                   str(seed), str(self.home)]
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "HOME", seed)
        self.assertEqual(snapshot(self.base), before)
        (seed / MARKER).touch(mode=0o600)
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "HOME", self.home)
        self.assertEqual(snapshot(self.base), before)
        self.marked()
        accepted = self.run_command(command)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(target.read_text(), "invented seed\n")

    def test_native_seed_home_only_markers_do_not_authorize_sibling_state(self):
        seed = self.task / "fixture-seed"
        (seed / "home").mkdir(parents=True)
        for directory in (seed, self.home):
            (directory / "home" / MARKER).touch(mode=0o600)
            (directory / "data").mkdir(exist_ok=True)
            (directory / "data/keep").write_text("invented sibling state\n")
        before = snapshot(self.base)
        result = self.run_command([sys.executable, "-I", "-B",
                                  str(ROOT / "scripts/native-evidence-seed.py"), str(seed), str(self.home)])
        self.assert_refusal(result, "HOME", seed)
        self.assertEqual(snapshot(self.base), before)

    def workspace_writer(self, method, marked):
        config = self.home / "home/.codex" if marked else self.account
        if marked:
            self.marked()
        script = ("import sys;sys.path.insert(0,sys.argv[1]);"
                  "from fixture_workspace import codex;"
                  "home=sys.argv[2];"
                  + ("codex.write_index(home,[],1)" if method == "write_index" else
                     "[file.close() for file in codex.hold_writer_locks(home,['invented-thread'])]"))
        command = [sys.executable, "-I", "-B", "-c", script, str(ROOT / "scripts"), str(config)]
        before = snapshot(self.base)
        result = self.run_command(command)
        if marked:
            self.assertEqual(result.returncode, 0, result.stderr)
            filename = "session_index.jsonl" if method == "write_index" else "thread-writer-locks/invented-thread.lock"
            self.assertTrue((config / filename).is_file())
        else:
            self.assert_refusal(result, "CODEX_HOME", config)
            self.assertEqual(snapshot(self.base), before)

    def test_workspace_index_refuses_unmarked_home_without_changes(self):
        self.workspace_writer("write_index", False)

    def test_workspace_index_accepts_marked_home(self):
        self.workspace_writer("write_index", True)

    def test_workspace_writer_locks_refuse_unmarked_home_without_changes(self):
        self.workspace_writer("hold_writer_locks", False)

    def test_workspace_writer_locks_accept_marked_home(self):
        self.workspace_writer("hold_writer_locks", True)

    def test_workspace_lock_command_checks_all_destinations_before_opening_any(self):
        self.marked()
        (self.home / "plan.json").write_text(json.dumps({"home": self.env["HOME"]}))
        command = [str(ROOT / "scripts/fixture-workspace"), "hold-writer-locks", "--root", str(self.home),
                   "--thread", "first", "--thread", "second"]
        directory = Path(self.env["CODEX_HOME"]) / "thread-writer-locks"
        for redirect_parent in (True, False):
            with self.subTest(redirect_parent=redirect_parent):
                destination = self.account / "second.lock"
                if redirect_parent:
                    directory.symlink_to(self.account, target_is_directory=True)
                    destination = self.account / "first.lock"
                else:
                    directory.mkdir()
                    (directory / "second.lock").symlink_to(destination)
                before = snapshot(self.base)
                self.assert_refusal(self.run_command(command), "CODEX_HOME", destination)
                self.assertEqual(snapshot(self.base), before)
                if redirect_parent:
                    directory.unlink()

    def test_workspace_index_refuses_a_redirected_file(self):
        self.marked()
        destination = self.account / "credentials.json"
        (Path(self.env["CODEX_HOME"]) / "session_index.jsonl").symlink_to(destination)
        script = ("import sys;sys.path.insert(0,sys.argv[1]);"
                  "from fixture_workspace import codex;codex.write_index(sys.argv[2],[],1)")
        before = snapshot(self.base)
        result = self.run_command([sys.executable, "-I", "-B", "-c", script,
                                   str(ROOT / "scripts"), self.env["CODEX_HOME"]])
        self.assert_refusal(result, "CODEX_HOME", destination)
        self.assertEqual(snapshot(self.base), before)

    def test_workspace_index_refuses_to_truncate_a_shared_inode(self):
        self.marked()
        index = Path(self.env["CODEX_HOME"]) / "session_index.jsonl"
        os.link(self.account / "credentials.json", index)
        script = ("import sys;sys.path.insert(0,sys.argv[1]);"
                  "from fixture_workspace import codex;codex.write_index(sys.argv[2],[],1)")
        before = snapshot(self.base)
        result = self.run_command([sys.executable, "-I", "-B", "-c", script,
                                   str(ROOT / "scripts"), self.env["CODEX_HOME"]])
        self.assert_refusal(result, "CODEX_HOME", index)
        self.assertEqual(snapshot(self.base), before)

    def test_workspace_lock_batch_checks_for_shared_inodes_before_opening(self):
        self.marked()
        (self.home / "plan.json").write_text(json.dumps({"home": self.env["HOME"]}))
        command = [str(ROOT / "scripts/fixture-workspace"), "hold-writer-locks", "--root", str(self.home),
                   "--thread", "first", "--thread", "second"]
        directory = Path(self.env["CODEX_HOME"]) / "thread-writer-locks"
        directory.mkdir()
        lock = directory / "second.lock"
        os.link(self.account / "credentials.json", lock)
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "CODEX_HOME", lock)
        self.assertEqual(snapshot(self.base), before)


class ResolvedProviderWrites(Home):
    @contextmanager
    def running_acp(self, command):
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              cwd=self.home, env=self.env, text=True) as agent:
            try:
                agent.stdin.write(json.dumps({"id": 1, "method": "session/new", "params": {}}) + "\n")
                agent.stdin.flush()
                self.assertTrue(select.select([agent.stdout], [], [], 15)[0], "ACP never opened a session")
                session = json.loads(agent.stdout.readline())["result"]["sessionId"]
                yield agent, session
            finally:
                if agent.poll() is None:
                    agent.kill()

    def test_acp_fixture_settles_after_closing_its_prompt_pipe(self):
        self.marked()
        command = self.prepare_case(Case("fixture-acp.sh", "HOME", "acp", "agy"))
        with self.running_acp(command) as (agent, session):
            state = Path(self.env["FAKE_ACP_STATE"])
            hold_exit = state / "hold-broken-pipe-exit"
            hold_exit.touch()
            frames = Queue()

            def collect():
                for line in agent.stdout:
                    frames.put(json.loads(line))

            reader = Thread(target=collect, daemon=True)
            reader.start()
            prompt = [{"type": "text", "text": "Reproduce a broken ACP pipe."}]
            request = {"id": 2, "method": "session/prompt",
                       "params": {"sessionId": session, "prompt": prompt}}
            agent.stdin.write(json.dumps(request) + "\n")
            agent.stdin.flush()
            for _ in range(8):
                frame = frames.get(timeout=10)
                update = frame.get("params", {}).get("update", {})
                if update.get("content", {}).get("text") == "Ready for a queued follow-up.":
                    break
            else:
                self.fail("ACP never reached the broken-pipe gate")
            self.assertIsNone(agent.poll())

            (state / "release-broken-pipe").touch()
            for _ in range(8):
                reply = frames.get(timeout=10)
                if reply.get("id") == 2:
                    break
            else:
                self.fail("ACP never settled the first turn")
            self.assertEqual(reply["result"]["stopReason"], "end_turn")
            self.assertIsNone(agent.poll(), "the peer must still be running after it settles")
            with self.assertRaises(BrokenPipeError):
                os.write(agent.stdin.fileno(), b"queued follow-up\n")
            hold_exit.unlink()
            self.assertEqual(agent.wait(timeout=10), 0, agent.stderr.read())
            reader.join(timeout=10)

    def test_codex_peers_refuse_a_redirected_rollout_directory(self):
        self.marked()
        (self.home / ".cagents-reset-fixture").touch()
        home = Path(self.env["CODEX_HOME"])
        (home / "fixture-rollouts").touch()
        destination = self.account / "sessions"
        (home / "sessions").symlink_to(destination, target_is_directory=True)
        request = json.dumps({"id": 1, "method": "thread/start", "params": {}}) + "\n"
        for filename in ("codex-tool-rows.py", "codex-usage-resets.py", "rehearsal-codex.py"):
            with self.subTest(peer=filename):
                before = snapshot(self.account)
                result = self.run_command([sys.executable, "-I", "-B", str(FIXTURES / filename),
                                           "app-server"], input=request)
                self.assert_refusal(result, "CODEX_HOME", destination)
                self.assertEqual(snapshot(self.account), before)

    def test_acp_refuses_a_redirected_index(self):
        self.marked()
        state = Path(self.env["FAKE_ACP_STATE"])
        destination = self.account / "credentials.json"
        (state / "index.json").symlink_to(destination)
        request = json.dumps({"id": 1, "method": "session/new", "params": {}}) + "\n"
        before = snapshot(self.base)
        result = self.run_command([sys.executable, "-I", "-B", str(FIXTURES / "fake-acp-agent.py"),
                                   "acp"], input=request)
        self.assert_refusal(result, "FAKE_ACP_STATE", destination)
        self.assertEqual(snapshot(self.base), before)

    def test_acp_stages_each_index_replacement_in_a_new_file(self):
        self.marked()
        state = Path(self.env["FAKE_ACP_STATE"])
        index = state / "index.json"
        destination = self.account / "credentials.json"
        staging = state / "index.json.tmp"
        staging.symlink_to(destination)
        index.write_text("{}")
        with index.open() as previous:
            before = snapshot(self.account)
            request = json.dumps({"id": 1, "method": "session/new", "params": {}}) + "\n"
            result = self.run_command([sys.executable, "-I", "-B", str(FIXTURES / "fake-acp-agent.py"),
                                       "acp"], input=request)
            self.assertEqual(result.returncode, 0, result.stderr)
            session = json.loads(result.stdout.splitlines()[0])["result"]["sessionId"]
            self.assertIn(session, json.loads(index.read_text()))
            self.assertEqual(previous.read(), "{}")
            self.assertEqual(staging.readlink(), destination)
            self.assertCountEqual(state.iterdir(), [index, staging])
            self.assertEqual(snapshot(self.account), before)

    def test_running_acp_checks_its_transcript_destination_on_append(self):
        self.marked()
        command = self.prepare_case(Case("fixture-acp.sh", "HOME", "acp", "agy"))
        sessions = Path(self.env["FAKE_ACP_STATE"]) / "sessions"
        for redirect_parent in (True, False):
            with self.subTest(redirect_parent=redirect_parent), self.running_acp(command) as (agent, session):
                destination = self.account / "sessions" / f"{session}.jsonl"
                if redirect_parent:
                    sessions.symlink_to(destination.parent, target_is_directory=True)
                    link = sessions
                else:
                    sessions.mkdir()
                    link = sessions / f"{session}.jsonl"
                    link.symlink_to(destination)
                before = snapshot(self.account)
                params = {"sessionId": session, "prompt": [{"type": "text", "text": "Fixture prompt"}]}
                request = json.dumps({"id": 2, "method": "session/prompt", "params": params}) + "\n"
                stdout, stderr = agent.communicate(input=request, timeout=15)
                self.assert_refusal(subprocess.CompletedProcess(command, agent.returncode, stdout, stderr),
                                    "FAKE_ACP_STATE", destination)
                self.assertEqual(snapshot(self.account), before)
                link.unlink()

    def test_running_acp_checks_its_frame_log_destination_on_append(self):
        self.marked()
        command = self.prepare_case(Case("fixture-acp.sh", "HOME", "acp", "agy"))
        log = Path(self.env["FAKE_ACP_STATE"]) / "frames.log"
        destination = self.account / "credentials.json"
        with self.running_acp(command) as (agent, session):
            log.unlink()
            log.symlink_to(destination)
            before = snapshot(self.account)
            request = json.dumps({"id": 2, "method": "session/close", "params": {"sessionId": session}}) + "\n"
            stdout, stderr = agent.communicate(input=request, timeout=15)
            self.assert_refusal(subprocess.CompletedProcess(command, agent.returncode, stdout, stderr),
                                "FAKE_ACP_LOG", destination)
            self.assertEqual(snapshot(self.account), before)

    def test_running_acp_refuses_to_append_to_a_shared_inode(self):
        self.marked()
        command = self.prepare_case(Case("fixture-acp.sh", "HOME", "acp", "agy"))
        log = Path(self.env["FAKE_ACP_STATE"]) / "frames.log"
        with self.running_acp(command) as (agent, session):
            log.unlink()
            os.link(self.account / "credentials.json", log)
            before = snapshot(self.account)
            request = json.dumps({"id": 2, "method": "session/close", "params": {"sessionId": session}}) + "\n"
            stdout, stderr = agent.communicate(input=request, timeout=15)
            self.assert_refusal(subprocess.CompletedProcess(command, agent.returncode, stdout, stderr),
                                "FAKE_ACP_LOG", log)
            self.assertEqual(snapshot(self.account), before)

    def test_muse_login_checks_the_marker_after_the_sign_in_wait(self):
        self.marked()
        self.env["FAKE_ACP_SHAPE"] = "muse"
        state = Path(self.env["FAKE_ACP_STATE"])
        marker = self.account / "signed-out"
        marker.write_text("keep this marker\n")
        script = """\
import runpy
import sys
from pathlib import Path
from unittest.mock import patch

fixture, state, other = sys.argv[1:]
state = Path(state)
def reconfigure_state(seconds):
    state.rename(state.with_name("previous"))
    state.symlink_to(other, target_is_directory=True)

sys.argv = [fixture, "login"]
with patch("time.sleep", reconfigure_state):
    runpy.run_path(fixture, run_name="__main__")
"""
        before = snapshot(self.account)
        result = self.run_command([sys.executable, "-I", "-B", "-c", script,
                                   str(FIXTURES / "fake-acp-agent.py"), str(state), str(self.account)])
        self.assert_refusal(result, "FAKE_ACP_STATE", marker)
        self.assertEqual(snapshot(self.account), before)


class NewWriterContracts(Home):
    def assert_untouched(self, command, variable, path):
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), variable, path)
        self.assertEqual(snapshot(self.base), before)

    def test_courier_receipt_lock_checks_both_paths_before_opening_sqlite(self):
        self.marked()
        command = [sys.executable, "-I", "-B", str(FIXTURES / "courier-receipt-lock.py")]
        database = self.home / "data/frames.sqlite3"
        release = self.home / "home/.claude/fixture-release.steered"
        outside = self.account / "frames.sqlite3"
        for arguments, variable, destination in (
            ([outside, release], "courier receipt database", outside),
            ([database, outside], "Claude fixture echo gate", outside),
        ):
            with self.subTest(variable=variable):
                self.assert_untouched([*command, *map(str, arguments)], variable, destination)

    def test_terminal_agy_checks_its_home_and_root_before_anything_else(self):
        compiler = shutil.which("cc") or shutil.which("gcc")
        if compiler is None:
            self.skipTest("no C compiler")
        agy = self.home / "bin/agy"
        subprocess.run([compiler, "-O2", "-o", str(agy), str(FIXTURES / "agy-terminal.c")],
                       check=True, capture_output=True, timeout=60)
        forwarded = self.home / "bin/agy-acp"
        forwarded.write_text('printf "%s\\n" "$@"\n')
        # An unmarked fixture is refused even with the fixture's own HOME.
        self.assert_untouched([str(agy)], "HOME", self.home / "home")
        self.marked()
        self.env["HOME"] = str(self.account)
        self.assert_untouched([str(agy), "acp"], "HOME", self.account)
        # Inside a marked fixture, a launch with no terminal is the ACP agent's.
        self.env["HOME"] = str(self.home / "home")
        result = self.run_command([str(agy), "acp"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "acp\n")

    def test_terminal_claude_checks_its_effective_home_before_starting(self):
        self.marked()
        self.env["CLAUDE_CONFIG_DIR"] = str(self.account)
        command = [self.node(), str(FIXTURES / "claude-terminal.js")]
        self.assert_untouched(command, "CLAUDE_CONFIG_DIR", self.account)
        self.env["CLAUDE_CONFIG_DIR"] = str(self.home / "home/.claude")
        result = self.run_command(command)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stderr.strip(), "claude-terminal fixture: needs a terminal")

    def test_claude_wrapper_lists_the_interactive_session_without_a_tty(self):
        self.marked()
        self.node()
        wrapper = self.install(Case("chat-composer-claude.sh", "CLAUDE_CONFIG_DIR", installed="claude"))
        terminal = self.home / "libexec/claude-terminal"
        terminal.mkdir(parents=True)
        shutil.copyfile(FIXTURES / "claude-terminal.js", terminal / "claude")
        shutil.copyfile(JS_HELPER, terminal / "fixture-home.js")
        sessions = self.home / "home/.claude/sessions"
        sessions.mkdir()
        session = {
            "pid": os.getpid(),
            "sessionId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "cwd": str(self.home / "project"),
            "kind": "interactive",
            "status": "idle",
            "startedAt": 1000,
        }
        (sessions / f"{os.getpid()}.json").write_text(json.dumps(session))
        result = self.run_command([str(wrapper), "agents", "--json"], cwd=self.home / "project")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), [session])

    def test_terminal_codex_checks_its_effective_home_before_starting(self):
        self.marked()
        self.env["CODEX_HOME"] = str(self.account)
        command = [self.node(), str(FIXTURES / "codex-terminal.js")]
        self.assert_untouched(command, "CODEX_HOME", self.account)
        self.env["CODEX_HOME"] = str(self.home / "home/.codex")
        result = self.run_command(command)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stderr.strip(), "codex-terminal fixture: needs a terminal")

    def test_fixture_seeders_refuse_an_unmarked_fixture(self):
        for script in ("work-board.py", "work-board-projects.py", "offline-review-cache.py",
                       "device-files-large.py",
                       "stale-chat-copy.py", "foreign-draft-identity.py",
                       "pull-request-reference-scope.py",
                       "pull-request-reference-table.py"):
            with self.subTest(script=script):
                args = (["Example"] if script in ("stale-chat-copy.py", "foreign-draft-identity.py")
                        else [])
                self.assert_untouched([sys.executable, "-I", str(FIXTURES / script), *args],
                                      "CAGENTS_EVIDENCE_FIXTURE", self.home)

    def test_website_scene_steps_refuse_an_unmarked_fixture(self):
        scene = str(FIXTURES / "website-scene.py")
        for arguments, variable, path in (
            (["homes", str(self.home)], "HOME", self.home / "home"),
            (["regression-turn", str(self.home), str(self.home / "project")],
             "CODEX_HOME", self.home / "home/.codex"),
            (["board", str(self.home)], "fixture project", self.home / "home/projects/acme-api"),
            (["hero-projects", str(self.home)], "HOME", self.home / "home"),
            (["hero-homes", str(self.home)], "HOME", self.home / "home"),
        ):
            with self.subTest(step=arguments[0]):
                self.assert_untouched([sys.executable, "-I", scene, *arguments], variable, path)

    def test_history_writers_check_the_resolved_transcript_path(self):
        self.marked()
        config = self.home / "home/.claude"
        (config / "projects").symlink_to(self.account, target_is_directory=True)
        for script, arguments in (
            ("cleared-terminal-recovery", ["history", str(self.home)]),
            ("claude-long-history", [str(self.home / "project"), "--turns", "129"]),
            ("claude-damaged-history", [str(self.home / "project")]),
            ("claude-steered-history", [str(self.home / "project")]),
        ):
            with self.subTest(script=script):
                self.assert_untouched([sys.executable, "-I", str(FIXTURES / f"{script}.py"), *arguments],
                                      "CLAUDE_CONFIG_DIR", self.account)

    def test_scenes_refuse_before_creating_files(self):
        for script, args, variable, path in (
            ("raw-id", ["cli-send"], "CLAUDE_CONFIG_DIR", self.home / "home/.claude"),
            ("resumed-helper", [], "CLAUDE_CONFIG_DIR", self.home / "home/.claude/fixture-frames.jsonl"),
            ("step-failures", ["theme", "dark"], "HOME", self.home / "home"),
            ("candidates-triage", ["live"], "CLAUDE_CONFIG_DIR", self.home / "home/.claude/fixture-frames.jsonl"),
            ("steward-queue", ["queue"], "CLAUDE_CONFIG_DIR", self.home / "home/.claude/fixture-frames.jsonl"),
            ("work-board", ["live"], "CLAUDE_CONFIG_DIR", self.home / "home/.claude/fixture-frames.jsonl"),
            ("website", ["live"], "CLAUDE_CONFIG_DIR", self.home / "home/.claude"),
        ):
            with self.subTest(script=script):
                self.assert_untouched(["bash", str(FIXTURES / f"{script}-scene.sh"), *args], variable, path)

    def test_computers_scene_refuses_a_home_its_pairing_did_not_mark(self):
        scene = self.copy_of_computers_scene("exit 0")
        result = self.run_command(["bash", str(scene), "start", "unused"])
        self.assert_refusal(result, "CLAUDE_CONFIG_DIR", self.task / "computers/workstation/home/.claude")
        self.assertEqual(list((self.task / "computers").iterdir()), [])

    def test_computers_scene_accepts_the_home_its_pairing_marked(self):
        # The first seeding command stands for all: it runs once the guard let it.
        scene = self.copy_of_computers_scene(
            f'[ "$1" = start ] || exit 1; mkdir -p "$CAGENTS_PAIR_FIXTURE"; : >"$CAGENTS_PAIR_FIXTURE/{MARKER}"')
        result = self.run_command(["bash", str(scene), "start", "unused"])
        self.assertNotIn("refusing", result.stderr)
        self.assertTrue((self.task / "computers/workstation/home/journal/.git").is_dir(), result.stderr)

    def copy_of_computers_scene(self, pairing):
        """The scene in a checkout whose pairing fixture only runs `pairing`."""
        fixtures = self.task / "checkout/tests/fixtures"
        (fixtures / "lib").mkdir(parents=True)
        shutil.copy2(SHELL_HELPER, fixtures / "lib")
        scripts = self.task / "checkout/scripts"
        scripts.mkdir()
        pair = scripts / "mobile-pair-fixture"
        pair.write_text(f"#!/bin/bash\n{pairing}\n")
        pair.chmod(0o700)
        computers = self.task / "computers"
        computers.mkdir(mode=0o700)
        self.env["CAGENTS_COMPUTERS"] = str(computers)
        return Path(shutil.copy2(FIXTURES / "mobile-computers-scene.sh", fixtures))

    def test_image_scene_refuses_unmarked_output(self):
        self.marked()
        self.assert_untouched(["bash", str(FIXTURES / "image-gallery-scene.sh"), "open"],
                              "fixture images", self.task / "image-gallery-scene/frames.jsonl")

    def test_streaming_claude_validates_transcript_before_recording_launch(self):
        self.marked()
        config = self.home / "home/.claude"
        (config / "fixture-launches").touch()
        (config / "projects").symlink_to(self.account, target_is_directory=True)
        self.assert_untouched(["bash", str(FIXTURES / "chat-composer-claude.sh")],
                              "CLAUDE_CONFIG_DIR", self.account)

    def test_terminal_escape_refuses_an_unmarked_root_even_with_a_marked_codex_home(self):
        self.marked()
        self.env["CAGENTS_ESCAPE_FIXTURE_ROOT"] = str(self.task)
        self.assert_untouched([sys.executable, "-I", str(FIXTURES / "terminal-escape-codex.py")],
                              "CAGENTS_ESCAPE_FIXTURE_ROOT", self.task)

    def test_copied_registry_fixture_finds_the_installed_python_helper(self):
        self.marked()
        command = self.prepare_case(Case("seed-refusal-registry.py", "HOME", "registry"))
        tools = self.task / "tools"
        tools.mkdir()
        (self.home / "scripts").mkdir()
        shutil.copy2(PYTHON_HELPER, self.home / "scripts")
        command[3] = str(shutil.copy2(command[3], tools))
        accepted = self.run_command(command)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)

    def test_acp_login_checks_an_explicit_auth_file_before_signing_in(self):
        self.marked()
        self.env["FAKE_ACP_SHAPE"] = "muse"
        self.env["FAKE_ACP_AUTH_FILE"] = str(self.account / "credentials.json")
        self.assert_untouched([sys.executable, "-I", str(FIXTURES / "fake-acp-agent.py"), "login"],
                              "FAKE_ACP_AUTH_FILE", self.account / "credentials.json")


SECONDARY_CASES = (
    (Case("fake-acp-agent.py", "HOME"), "FAKE_ACP_STATE", False),
    (ACP_QUEUE_CUSTODY, "CAGENTS_ACP_QUEUE_CUSTODY_GATE", False),
    (ACP_QUEUE_CUSTODY, "CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS", False),
    (Case("fixture-acp.sh", "HOME", "acp", "agy"), "FAKE_ACP_STATE", True),
    (Case("linear-curl.sh", "HOME", "linear", "curl"), "LINEAR_FIXTURE", False),
    (Case("automation-establishment-claude.sh", "CLAUDE_CONFIG_DIR"),
     "CLAUDE_ESTABLISHMENT_FIXTURE_ROOT", False),
    (Case("automation-claude.sh", "CLAUDE_CONFIG_DIR"), "HOME", False),
    (Case("execution-console-claude.sh", "CLAUDE_CONFIG_DIR"), "HOME", False),
)


class SecondaryPathContracts(Home):
    def secondary(self, case, variable, provided_default, scenario):
        command = self.prepare_case(case)
        self.marked()
        if scenario == "unmarked":
            self.env[variable] = str(self.account)
        elif scenario == "unset":
            self.env.pop(variable, None)
        before = snapshot(self.base)
        result = self.run_command(command)
        if scenario == "marked" or scenario == "unset" and provided_default:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assert_refusal(result, variable, self.account if scenario == "unmarked" else "<unset>")
            self.assertEqual(snapshot(self.base), before)

    def test_fake_acp_log_refuses_unmarked_output_before_writes(self):
        self.marked()
        self.env["FAKE_ACP_LOG"] = str(self.account / "provider.log")
        command = self.prepare_case(Case("fake-acp-agent.py", "HOME"))
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "FAKE_ACP_LOG", self.account / "provider.log")
        self.assertEqual(snapshot(self.base), before)

    def logging_parent(self, filename):
        self.marked()
        # HOME itself has a marker, while the ../spawns and ../prompts output
        # directory is outside it and must not be authorized by that marker.
        (self.account / MARKER).touch(mode=0o600)
        self.env["HOME"] = str(self.account)
        command = self.prepare_case(Case(filename, "CLAUDE_CONFIG_DIR"))
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "HOME", self.base)
        self.assertEqual(snapshot(self.base), before)

    def test_automation_logging_refuses_unmarked_parent_of_marked_home(self):
        self.logging_parent("automation-claude.sh")

    def test_execution_logging_refuses_unmarked_parent_of_marked_home(self):
        self.logging_parent("execution-console-claude.sh")

    def symlinked_config(self, case):
        self.marked()
        command = self.prepare_case(case)
        config = self.home / "home/.claude"
        config.rmdir()
        config.symlink_to(self.account, target_is_directory=True)
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(command), "CLAUDE_CONFIG_DIR", self.account)
        self.assertEqual(snapshot(self.base), before)

    def test_shell_provider_refuses_symlinked_config_before_startup(self):
        self.symlinked_config(Case("chat-composer-claude.sh", "CLAUDE_CONFIG_DIR", "version"))

    def test_python_history_writer_refuses_symlinked_config_before_generation(self):
        self.symlinked_config(Case("claude-long-history.py", "HOME", "long-history"))


for _case, _variable, _provided_default in SECONDARY_CASES:
    for _scenario in ("unmarked", "unset", "marked"):
        def _secondary_contract(self, case=_case, variable=_variable,
                                provided_default=_provided_default, scenario=_scenario):
            self.secondary(case, variable, provided_default, scenario)
        setattr(SecondaryPathContracts,
                "test_" + _case.filename.replace(".", "_").replace("-", "_")
                + "_" + _variable.lower() + "_" + _scenario, _secondary_contract)


class OutsideScriptContracts(Home):
    """Standalone writers use invented files and harmless shell delegates only."""

    def test_work_polling_launch_preserves_fixture_paths_with_or_without_a_scope(self):
        source = (ROOT / "scripts/measure-work-polling").read_text()
        # Exercise the actual environment and launch blocks with external
        # stand-ins. No Git worktrees, daemon, or systemd scope are created.
        setup = source.split('mkdir -p "$root"/{home,data,config,cache,state,trace}\n', 1)[1]
        setup = setup.split("fixture_processes()", 1)[0]
        launch = source.split("if command -v systemd-run", 1)[1].split("daemon=", 1)[0]
        bin_dir = self.home / "bin"
        scope = bin_dir / "systemd-run"
        scope.write_text(
            '#!/bin/sh\n'
            '[ "$XDG_RUNTIME_DIR" = "$CALLER_RUNTIME" ] || exit 2\n'
            '[ "$1 $2 $3" = "--user --scope --quiet" ] || exit 2\n'
            'shift 3\n'
            'if [ "$1" = true ]; then exit "$SCOPE_PROBE_STATUS"; fi\n'
            '[ "$1 $2 $3" = "--collect -p IOAccounting=yes" ] || exit 2\n'
            'shift 3\n'
            'export SCOPED=yes\n'
            'exec "$@"\n'
        )
        cli = bin_dir / "cagents"
        cli.write_text(
            '#!/bin/sh\n'
            'printf "%s\\n" "${SCOPED:-no}" "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" '
            '"$XDG_RUNTIME_DIR" "${CAGENTS_SESSION_ID:-}" "$@" >&2\n'
        )
        for command in (scope, cli):
            command.chmod(0o700)

        runtime = self.home / "runtime"
        fixture_home = self.home / "home"
        project = self.home / "project"
        self.marked()
        script = 'root=$1 runtime=$2 bin=$3 project=$4\n' + setup + "if command -v systemd-run" + launch
        for status, scoped in (("0", "yes"), ("1", "no")):
            with self.subTest(scoped=scoped):
                env = self.env | {
                    "PATH": f"{bin_dir}:/usr/bin:/bin",
                    "HOME": str(self.account),
                    "CLAUDE_CONFIG_DIR": str(self.account),
                    "CODEX_HOME": str(self.account),
                    "XDG_RUNTIME_DIR": str(self.account),
                    "CALLER_RUNTIME": str(self.account),
                    "SCOPE_PROBE_STATUS": status,
                    "CAGENTS_SESSION_ID": "caller-session",
                }
                result = self.run_command(
                    ["bash", "-eu", "-c", script, "work-polling-launch", str(self.home),
                     str(runtime), str(bin_dir), str(project)],
                    env=env,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr.splitlines(), [
                    scoped, str(fixture_home), str(fixture_home / ".claude"),
                    str(fixture_home / ".codex"), str(runtime), "",
                    "project", "open", str(project),
                ])

    def prepare_fault(self, *, marked=False, legacy=True):
        self.fault_root = self.account
        if marked:
            (self.fault_root / MARKER).touch(mode=0o600)
        if legacy:
            (self.fault_root / ".rehearse-update").write_text(str(self.fault_root) + "\n")
        prefix = self.fault_root / "home/.local/share/cagents-install"
        self.candidate = prefix / "versions/contract"
        (self.candidate / "bin").mkdir(parents=True)
        (prefix / "current").symlink_to("versions/contract")
        (self.fault_root / "logs").mkdir()
        # A maintenance delegate only prints its environment. It cannot start
        # an application, daemon, provider, compositor or native runner.
        delegate = ('#!/bin/sh\nprintf "%s\\n" "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME" '
                    '"$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" '
                    '"$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"\n')
        for name in ("cagents", "cagentsd"):
            target = self.candidate / "bin" / name
            target.write_text(delegate)
            target.chmod(0o700)
        self.archive_input = self.base / "archive-input"
        self.archive_input.mkdir()
        name = "cagents-contract-x86_64-unknown-linux-gnu.tar.gz"
        self.source_archive = self.archive_input / name
        with tarfile.open(self.source_archive, "w:gz") as archive:
            archive.add(self.candidate, arcname="cagents-contract")
        digest = hashlib.sha256(self.source_archive.read_bytes()).hexdigest()
        (self.archive_input / "SHA256SUMS").write_text(f"{digest}  {name}\n")
        # Run a copied source/helper tree without -B. Refusal snapshots include
        # that tree, so importing the guard must not create __pycache__ files.
        self.fault_source = self.base / "source/scripts"
        self.fault_source.mkdir(parents=True)
        shutil.copy2(ROOT / "scripts/rehearse_update_fault.py", self.fault_source)
        shutil.copy2(PYTHON_HELPER, self.fault_source)
        shell = self.base / "source/tests/fixtures/lib"
        shell.mkdir(parents=True)
        shutil.copy2(SHELL_HELPER, shell)

    def fault_command(self, *, archive=False, version="contract"):
        script = self.fault_source / "rehearse_update_fault.py"
        bootstrap = ("import runpy,sys;sys.path.insert(0,sys.argv[1]);"
                     "script=sys.argv[2];sys.argv=sys.argv[2:];"
                     "runpy.run_path(script,run_name='__main__')")
        return [sys.executable, "-I", "-c", bootstrap, str(self.fault_source), str(script),
                str(self.fault_root), version,
                *(["--archive-dir", str(self.archive_input)] if archive else [])]

    def assert_fault_refusal(self, path, *, archive=False, variable="HOME"):
        before = snapshot(self.base)
        result = self.run_command(self.fault_command(archive=archive))
        self.assert_refusal(result, variable, path)
        self.assertEqual(snapshot(self.base), before,
                         "refusal must not mutate state or create source/helper bytecode")

    def install_fault(self):
        result = self.run_command(self.fault_command())
        self.assertEqual(result.returncode, 0, result.stderr)
        return self.candidate / "bin/cagentsd"

    def outside(self):
        path = self.base / "unmarked-output"
        path.mkdir()
        (path / "keep").write_text("invented account state\n")
        return path

    def test_fault_writer_refuses_bare_unmarked_root_without_bytecode_or_state_changes(self):
        self.prepare_fault(legacy=False)
        self.assert_fault_refusal(self.fault_root)

    def test_fault_writer_unset_home_does_not_adopt_unmarked_explicit_root(self):
        self.prepare_fault(legacy=False)
        for variable in ("HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"):
            self.env.pop(variable, None)
        self.assert_fault_refusal(self.fault_root)

    def test_fault_writer_accepts_marked_root_and_creates_guarded_wrapper(self):
        self.prepare_fault(marked=True)
        daemon = self.install_fault()
        self.assertIn("require_fixture_home HOME", daemon.read_text())
        self.assertTrue(daemon.with_name("cagentsd-rehearsal-real").is_file())
        result = self.run_command(["sh", str(daemon)])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stderr.strip(), "forced rehearsal daemon startup failure")
        self.assertTrue((self.fault_root / "logs/daemon-start-failure.txt").is_file())

    def test_fault_archive_refuses_unmarked_root_before_mutation(self):
        self.prepare_fault()
        self.assert_fault_refusal(self.fault_root, archive=True)

    def test_fault_archive_accepts_marked_root_with_read_only_unmarked_source(self):
        self.prepare_fault(marked=True)
        before = snapshot(self.archive_input)
        result = self.run_command(self.fault_command(archive=True))
        self.assertEqual(result.returncode, 0, result.stderr)
        destination = self.fault_root / "startup-fault-archive"
        self.assertEqual(result.stdout.strip(), str(destination))
        self.assertTrue((destination / self.source_archive.name).is_file())
        self.assertEqual(snapshot(self.archive_input), before)

    def test_fault_writer_preserves_stricter_legacy_root_and_version_checks(self):
        self.prepare_fault(marked=True, legacy=False)
        before = snapshot(self.base)
        result = self.run_command(self.fault_command())
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(".rehearse-update", result.stderr)
        self.assertEqual(snapshot(self.base), before)
        (self.fault_root / ".rehearse-update").write_text(str(self.fault_root) + "\n")
        before = snapshot(self.base)
        result = self.run_command(self.fault_command(version="../outside"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("single version name", result.stderr)
        self.assertEqual(snapshot(self.base), before)

    def test_fault_writer_refuses_symlinked_logs_before_candidate_mutation(self):
        self.prepare_fault(marked=True)
        outside = self.outside()
        (self.fault_root / "logs").rmdir()
        (self.fault_root / "logs").symlink_to(outside, target_is_directory=True)
        self.assert_fault_refusal(outside)

    def test_fault_writer_refuses_symlinked_failure_receipt(self):
        self.prepare_fault(marked=True)
        target = self.outside() / "receipt.txt"
        (self.fault_root / "logs/daemon-start-failure.txt").symlink_to(target)
        self.assert_fault_refusal(target)

    def test_fault_writer_refuses_symlinked_fault_log(self):
        self.prepare_fault(marked=True)
        target = self.outside() / "fault.txt"
        (self.fault_root / "logs/startup-fault.txt").symlink_to(target)
        self.assert_fault_refusal(target)

    def test_fault_archive_refuses_symlinked_output_before_creating_any_archive(self):
        self.prepare_fault(marked=True)
        outside = self.outside()
        (self.fault_root / "startup-fault-archive").symlink_to(outside, target_is_directory=True)
        self.assert_fault_refusal(outside, archive=True)

    def test_fault_writer_refuses_symlinked_candidate_before_mutation(self):
        self.prepare_fault(marked=True)
        outside = self.outside()
        shutil.rmtree(self.candidate)
        self.candidate.symlink_to(outside, target_is_directory=True)
        self.assert_fault_refusal(outside)

    def test_generated_fault_wrapper_refuses_removed_marker_before_startup(self):
        self.prepare_fault(marked=True)
        daemon = self.install_fault()
        (self.fault_root / MARKER).unlink()
        before = snapshot(self.base)
        self.assert_refusal(self.run_command(["sh", str(daemon)]), "HOME", self.fault_root)
        self.assertEqual(snapshot(self.base), before)

    def test_generated_fault_wrapper_maintenance_uses_only_marked_fixture_paths(self):
        self.prepare_fault(marked=True)
        daemon = self.install_fault()
        # The inherited caller paths are unmarked; the wrapper explicitly
        # supplies its own marked fixture paths before harmless delegation.
        before = snapshot(self.base)
        result = self.run_command(["sh", str(daemon), "--version"])
        self.assertEqual(result.returncode, 0, result.stderr)
        home = self.fault_root / "home"
        expected = [home, home / ".claude", home / ".codex", home / ".local/share",
                    home / ".config", home / ".cache", home / ".local/state", self.fault_root / "rt"]
        self.assertEqual(result.stdout.splitlines(), [str(path) for path in expected])
        self.assertEqual(snapshot(self.base), before)

    def test_generated_fault_wrapper_refuses_symlinked_provider_home_before_delegation(self):
        self.prepare_fault(marked=True)
        daemon = self.install_fault()
        outside = self.outside()
        (self.fault_root / "home/.claude").symlink_to(outside, target_is_directory=True)
        before = snapshot(self.base)
        result = self.run_command(["sh", str(daemon), "--version"])
        self.assert_refusal(result, "CLAUDE_CONFIG_DIR", outside)
        self.assertEqual(snapshot(self.base), before)

    def redraw_startup(self, *, marked=True, unset_caller=False, output="marked", symlink=None):
        # Execute the actual runner's environment/guard function in isolation.
        # Top-level build, UI, cleanup and workload commands are never loaded.
        source = (ROOT / "scripts/run-redraw-latency").read_text()
        match = re.search(r"(?ms)^in_sandbox\(\) \(\n.*?^\)\n", source)
        self.assertIsNotNone(match, "the runner must expose its guarded sandbox command boundary")
        sandbox = self.home / "redraw-sandbox"
        base = sandbox / "1"
        (base / "home").mkdir(parents=True)
        if marked:
            (sandbox / MARKER).touch(mode=0o600)
        if symlink:
            (base / "home" / symlink).symlink_to(self.account, target_is_directory=True)
        if unset_caller:
            for variable in ("HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"):
                self.env.pop(variable, None)
        output_path = sandbox / "result.json" if output == "marked" else self.account / "result.json"
        self.env["CAGENTS_LATENCY_OUTPUT"] = str(output_path)
        if output == "unset":
            self.env.pop("CAGENTS_LATENCY_OUTPUT")
        script = ('. "$1"\nsandbox=$2\nrun=1\nno_shims=$PATH\n' + match.group(0)
                  + '\nin_sandbox sh -c \'printf "%s\\n" "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME"\'\n')
        before = snapshot(self.base)
        result = self.run_command(["sh", "-c", script, "redraw-fixture-startup", str(SHELL_HELPER), str(sandbox)])
        if not marked:
            self.assert_refusal(result, "HOME", base / "home")
        elif symlink:
            self.assert_refusal(result, "CLAUDE_CONFIG_DIR" if symlink == ".claude" else "CODEX_HOME", self.account)
        elif output != "marked":
            self.assert_refusal(result, "CAGENTS_LATENCY_OUTPUT", "<unset>" if output == "unset" else output_path)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(),
                             [str(base / "home"), str(base / "home/.claude"), str(base / "home/.codex")])
        self.assertEqual(snapshot(self.base), before)

    def test_redraw_startup_refuses_unmarked_sandbox_before_command_execution(self):
        self.redraw_startup(marked=False)

    def test_redraw_startup_accepts_marked_sandbox_with_harmless_command(self):
        self.redraw_startup()

    def test_redraw_startup_supplies_marked_provider_paths_when_caller_variables_are_unset(self):
        self.redraw_startup(unset_caller=True)

    def test_redraw_startup_refuses_unmarked_output_before_command_execution(self):
        self.redraw_startup(output="unmarked")

    def test_redraw_startup_refuses_unset_output_before_command_execution(self):
        self.redraw_startup(output="unset")

    def test_redraw_startup_refuses_symlinked_claude_home(self):
        self.redraw_startup(symlink=".claude")

    def test_redraw_startup_refuses_symlinked_codex_home(self):
        self.redraw_startup(symlink=".codex")


if __name__ == "__main__":
    unittest.main()
