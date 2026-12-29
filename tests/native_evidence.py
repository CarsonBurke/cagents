#!/usr/bin/env python3
"""Contract tests for scripts/native-evidence, with the compositor and Cargo stubbed."""

from __future__ import annotations

import contextlib
import fcntl
import hashlib
import io
import json
import os
import re
import select
import shlex
import signal
import shutil
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPOSITORY / "scripts"))

SCRIPT = REPOSITORY / "scripts" / "native-evidence"
AUTHORITY_NAMES = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")
# Bounds only a hang: every wait it guards returns as soon as its event happens.
HANG_GUARD = 60
# The clear and harness-stop timeout the wedge tests give the script (30 seconds by
# default), and what such a timeout takes with its 5-second kill.
WEDGED_CLEAR_SECONDS = 2
WEDGED_CLEAR = {"CAGENTS_EVIDENCE_CLEAR_SECONDS": str(WEDGED_CLEAR_SECONDS)}
WEDGED_STOP_SECONDS = WEDGED_CLEAR_SECONDS + 5
# The script's default --startup-timeout, how long it waits for the harness to show a window.
HARNESS_STARTUP_TIMEOUT = 180
# How long a harness told to wait never shows one: past the startup timeout, so only the
# script giving up on its own can end the wait sooner.
STUB_HARNESS_WAIT_SECONDS = HARNESS_STARTUP_TIMEOUT + 20
# A refusal is proven prompt by its run and the lock's release each returning within
# HANG_GUARD, which together must fall short of the harness's own startup timeout.
assert 2 * HANG_GUARD < HARNESS_STARTUP_TIMEOUT < STUB_HARNESS_WAIT_SECONDS
# Past every wait a test makes, so a UI stub no cleanup ends still cannot outlive a run by much.
STUB_UI_SECONDS = 10 * HANG_GUARD

STUBS = {
    "dbus-run-session": """
        #!/bin/sh
        shift
        exec "$@"
    """,
    # Runs its session command like kwin, and records what the session inherited.
    "kwin_wayland": """
        #!/bin/bash
        printf '%s\\n' "$*" >> "$STUB_LOG/kwin"
        ls -l /proc/self/fd > "$STUB_LOG/kwin-fds" 2>&1
        env > "$STUB_LOG/kwin-env"
        [ ! -f "$XDG_CONFIG_HOME/kwinrulesrc" ] || cp "$XDG_CONFIG_HOME/kwinrulesrc" "$STUB_LOG/kwinrules"
        while [ "$#" -gt 0 ]; do
            if [ "$1" = --exit-with-session ]; then session=$2; fi
            shift
        done
        export WAYLAND_DISPLAY=evidence DBUS_SESSION_BUS_ADDRESS=stub
        over_limit() {
            printf 'memory-capped: stopped the native evidence session because of the stub\\n' >&2
            exit 137
        }
        [ "${STUB_OVER_LIMIT:-}" != at-start ] || over_limit
        if [ "${STUB_OVER_LIMIT:-}" = later ]; then
            $session &
            until [ -e "$STUB_LOG/go-over" ]; do sleep 0.1; done
            over_limit
        fi
        $session
    """,
    "niri-harness": """
        #!/bin/bash
        printf '%s\\n' "$*" >> "$STUB_LOG/harness"
        printf '%s\\n' "$PATH" >> "$STUB_LOG/harness-path"
        ls -l /proc/self/fd >> "$STUB_LOG/harness-fds" 2>&1
        if [ -e "$STUB_LOG/stop-wedges" ] && [ "$1" = stop ]; then exec sleep 300; fi
        args=("$@")
        for ((i = 0; i < $#; i++)); do
            case ${args[i]} in
                --root) root=${args[i + 1]} ;;
                --portal) portal=${args[i + 1]} ;;
                --env) case ${args[i + 1]} in XDG_CONFIG_HOME=*) config_override=${args[i + 1]#*=} ;; esac ;;
                # Like `start`, everything after `--` is the program and its arguments.
                --) program=("${args[@]:i + 1}"); break ;;
                shot) shot=${args[i + 1]} ;;
                env)
                    # A start that failed leaves no session to ask about.
                    [ -z "${STUB_APP_FAILS:-}" ] || exit 1
                    printf 'export NESTED_MARKER=nested NIRI_SOCKET=stub-nested-niri\\n'; exit 0 ;;
                observe)
                    [ ! -e "$STUB_LOG/observe-error" ] || exit 1
                    if [ -e "$STUB_LOG/observe-malformed" ]; then printf 'invalid'; exit 0; fi
                    if [ -e "$STUB_LOG/ui-absent" ]; then printf 'nested session has no windows\\n' >&2; exit 1; fi
                    if [ -e "$STUB_LOG/cropped" ]; then
                        printf '{"window":{"size":[900,600]},"output":{"logical":{"width":900,"height":561}},"text":"'
                    else
                        printf '{"window":{"size":[900,600]},"output":{"logical":{"width":1500,"height":900}},"text":"'
                    fi
                    if [ -e "$STUB_LOG/observe-large" ]; then
                        head -c 1000000 /dev/zero | tr '\\0' x
                        [ "${PIPESTATUS[1]}" = 0 ] || exit 1
                    fi
                    printf '"}\\n'
                    exit 0
                    ;;
            esac
        done
        if [ "$1" = start ] && [ "${#program[@]}" -gt 0 ]; then
            [ -z "${STUB_APP_FAILS:-}" ] || exit 3
            # The last session's window is no window of this one.
            rm -f "$STUB_LOG/ui-ran"
            mkdir -p "$root"
            # Like the real harness, a portal session runs the app on its own bus.
            if [ -n "${portal:-}" ]; then
                export DBUS_SESSION_BUS_ADDRESS=stub-portal-bus XDG_CONFIG_HOME=${config_override:-$root/xdg-config}
            elif [ -n "${config_override:-}" ]; then
                export XDG_CONFIG_HOME=$config_override
            fi
            NIRI_SOCKET=stub-niri "${program[@]}" >>"$STUB_LOG/app-output" 2>&1 &
            # The real harness waits for a window that a failed runner never shows.
            [ ! -e "$STUB_LOG/harness-waits" ] || exec sleep STUB_HARNESS_WAIT_SECONDS
            # Nor does it report ready until the app is up, unless told not to wait.
            if [[ " $* " != *" --no-window-wait "* ]]; then
                for _ in {1..600}; do
                    [ ! -e "$STUB_LOG/ui-ran" ] || break
                    sleep 0.1
                done
                [ -e "$STUB_LOG/ui-ran" ] || exit 1
                [ -z "${STUB_DIRTY_AFTER_WINDOW:-}" ] || : > "$STUB_DIRTY_AFTER_WINDOW"
                # It looked between the notice's window and the app's.
                if [ -e "$STUB_LOG/notice-gone" ]; then printf 'nested session has no windows\\n' >&2; exit 1; fi
            fi
        fi
        if [ -n "${shot:-}" ]; then
            mkdir -p "$STUB_TASK/niri/shots"
            if [ -e "$STUB_LOG/shot-text" ]; then cp "$STUB_LOG/shot-text" "$STUB_TASK/niri/shots/$shot.png"
            else printf png > "$STUB_TASK/niri/shots/$shot.png"; fi
        fi
    """,
    "niri": """
        #!/bin/bash
        printf '%s\\n' "$*" >> "$STUB_LOG/niri"
        [ "${NESTED_MARKER:-}" = nested ] || exit 91
        [ "$*" = 'msg --json windows' ] || exit 92
        [ ! -e "$STUB_LOG/niri-error" ] || exit 1
        if [ -e "$STUB_LOG/niri-malformed" ]; then printf invalid; exit 0; fi
        if [ -e "$STUB_LOG/niri-object" ]; then printf '{"window":null}'; exit 0; fi
        if [ -e "$STUB_LOG/niri-scalar" ]; then printf false; exit 0; fi
        if [ -e "$STUB_LOG/niri-missing-app" ]; then printf '[{}]'; exit 0; fi
        if [ -e "$STUB_LOG/niri-scalar-record" ]; then printf '[true]'; exit 0; fi
        if [ -e "$STUB_LOG/niri-invalid-app" ]; then printf '[{"app_id":17}]'; exit 0; fi
        # What is shown before the app's own window, a line a look.
        if [ -s "$STUB_LOG/niri-first" ]; then head -n 1 "$STUB_LOG/niri-first"; sed -i 1d "$STUB_LOG/niri-first"; exit 0; fi
        if [ -e "$STUB_LOG/ui-absent" ]; then
            if [ -e "$STUB_LOG/other-window" ]; then
                printf '[{"id":2,"app_id":"example.Other"}]'
            else
                printf '[]'
            fi
        else
            printf '[{"id":1,"app_id":"dev.cagents.Cagents.Development"}'
            for peer in "$STUB_LOG"/ui-peer-window-*.pid; do
                [ -f "$peer" ] || continue
                id=${peer##*/ui-peer-window-}
                id=${id%.pid}
                if [ ! -e "$STUB_LOG/hide-window-$id" ] && kill -0 "$(cat "$peer")" 2>/dev/null; then
                    printf ',{"id":%s,"app_id":"dev.cagents.Cagents.Development"}' "$id"
                fi
            done
            printf ']'
        fi
    """,
    "magick": """
        #!/bin/bash
        if [ "$1" = identify ]; then printf '1500x900'; exit 0; fi
        # The privacy check's scaling for OCR, to its standard output.
        if [ "${@: -1}" = png:- ]; then exec cat "$1"; fi
        printf '%s\\n' "$*" >> "$STUB_LOG/magick"
        cp "$1" "${@: -1}"
    """,
    # Reads an image's bytes as its text, as OCR would read the words on it.
    "tesseract": """
        #!/bin/sh
        if [ "$1" = --list-langs ]; then printf 'List of available languages (1):\\neng\\n'; exit 0; fi
        exec cat
    """,
    "rustup": """
        #!/bin/sh
        printf '%s\\n' "$STUB_BIN/cargo"
    """,
    "cargo": """
        #!/bin/bash
        # The gate asks where the build directory is before it takes a slot.
        if [ "$1" = metadata ]; then
            printf '%s\\n' "$*" >> "$STUB_LOG/cargo-metadata"
            printf '{"target_directory":"/stub","workspace_root":"%s"}\\n' "$PWD"
            exit 0
        fi
        printf '%s\\n' "$*" >> "$STUB_LOG/cargo"
        ls -l /proc/self/fd >> "$STUB_LOG/cargo-fds" 2>&1
        [ -z "${STUB_CARGO_FAILS:-}" ] || exit 101
        printf '%s %s\\n' "$CARGO_TARGET_DIR" "$CARGO_BUILD_JOBS" >> "$STUB_LOG/cargo-env"
        printf '%s\\n' "${CAGENTS_BUILD_SEED:-unset}" >> "$STUB_LOG/cargo-seed"
        printf '%s\\n' "${CARGO_INCREMENTAL:-unset}" >> "$STUB_LOG/cargo-incremental"
        printf '%s\\n' "${CAGENTS_BUILD_REMOTE_LOOPBACK:-unset}" >> "$STUB_LOG/cargo-loopback"
        mkdir -p "$CARGO_TARGET_DIR/dev-runtime"
        for name in cagents cagentsd cagents-ui cagents-dictate cagents-browser; do
            cp "$STUB_BIN/fixture-cli" "$CARGO_TARGET_DIR/dev-runtime/$name"
        done
    """,
    "fixture-cli": """
        #!/bin/bash
        if [ "${0##*/}" = cagents-ui ]; then
            # Match the public UI option shape: primary has no arguments, or
            # only the recovery-window flag; a named window uses two separate
            # arguments. Unknown forms fail.
            arguments=("$@")
            slot=
            while [ "$#" -gt 0 ]; do
                case $1 in
                    --window)
                        [ "$#" -ge 2 ] && [ -n "$2" ] || { echo 'missing window name' >&2; exit 2; }
                        slot=$2; shift 2 ;;
                    --restore-existing-only) shift ;;
                    *) echo "unsupported UI argument: $1" >&2; exit 2 ;;
                esac
            done
            # Publish this launch's diagnostics before the harness can see its window.
            env > "$STUB_LOG/ui-env"
            printf '%s\\n' "${RUST_LOG:-unset}" > "$STUB_LOG/ui-rust-log"
            # Replace atomically: a polling reader must never see it empty.
            if [ -n "$slot" ]; then
                printf '%s\\n' "$$" > "$STUB_LOG/ui-peer-$slot.$$" && mv -f "$STUB_LOG/ui-peer-$slot.$$" "$STUB_LOG/ui-peer-$slot.pid"
            else
                printf '%s\\n' "$$" > "$STUB_LOG/ui-pid.$$" && mv -f "$STUB_LOG/ui-pid.$$" "$STUB_LOG/ui-pid"
            fi
            rm -f "$STUB_LOG/ui-absent"
            printf '%s\\n' "${arguments[*]}" > "$STUB_LOG/ui-ran"
            exec sleep STUB_UI_SECONDS
        fi
        printf '%s\\n' "$*" >> "$STUB_LOG/cli"
        if [ "$*" = 'daemon start' ]; then
            env > "$STUB_LOG/daemon-start-env"
            [ ! -e "$STUB_LOG/daemon-start-fails" ] || exit 7
        fi
        if [ "$*" = '--no-start daemon preflight' ]; then printf 'capability'; exit 0; fi
        if [ "${1:-}" = print-env ]; then env; fi
    """,
}
STUBS["niri-harness"] = STUBS["niri-harness"].replace("STUB_HARNESS_WAIT_SECONDS", str(STUB_HARNESS_WAIT_SECONDS))
STUBS["fixture-cli"] = STUBS["fixture-cli"].replace("STUB_UI_SECONDS", str(STUB_UI_SECONDS))


def write_executable(path: Path, body: str, logs: Path | None = None) -> None:
    # Fixture commands start from an empty environment, so their stubs cannot
    # find the log directory through it.
    text = textwrap.dedent(body).lstrip()
    if logs is not None:
        text = text.replace("$STUB_LOG", str(logs))
    path.write_text(text)
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def live_lock_held(path: Path) -> bool:
    with path.open("a") as probe:
        try:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        fcntl.flock(probe, fcntl.LOCK_UN)
    return False


class GitAncestry(unittest.TestCase):
    def test_git_ancestry_skips_placeholders_and_keeps_markers(self) -> None:
        with tempfile.TemporaryDirectory(prefix="git-ancestry-") as temporary:
            root = Path(temporary).resolve()
            inner = root / "inner" / ".git"
            outer = root / ".git"
            inner.mkdir(parents=True)
            outer.mkdir()

            def detect() -> subprocess.CompletedProcess:
                return subprocess.run(
                    ["/bin/bash", "-c",
                     'source "$1"; find_git_marker_in_ancestry "$2"',
                     "git-ancestry", str(REPOSITORY / "scripts/git-ancestry.sh"),
                     str(inner.parent / "absent")],
                    capture_output=True, text=True, timeout=HANG_GUARD,
                )

            def assert_marker(marker: Path) -> None:
                result = detect()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), str(marker))

            self.assertEqual(detect().returncode, 1)
            (inner / "objects").mkdir()
            head = outer / "HEAD"
            head.write_text("ref: refs/heads/main\n")
            assert_marker(outer)

            head.unlink()
            head.symlink_to("refs/heads/main")
            assert_marker(outer)

            head.unlink()
            outer.rmdir()
            outer.write_text("gitdir: /elsewhere/worktrees/outer\n")
            assert_marker(outer)

            outer.unlink()
            outer.symlink_to(root / "absent-target")
            assert_marker(outer)

            outer.unlink()
            inner.chmod(0o600)
            try:
                if not os.access(inner, os.X_OK):
                    assert_marker(inner)
            finally:
                inner.chmod(0o700)


class FixtureScopes(unittest.TestCase):
    """The scope check `stop` runs after the fixture's processes have exited,
    with the user manager, the cgroup tree and the clock stubbed."""

    @staticmethod
    def session_helper() -> dict:
        code = SCRIPT.read_text().split("session_processes() {", 1)[1]
        code = code.split("<<'PYTHON'\n", 1)[1].split("\naction,", 1)[0]
        helper = {"__name__": "native_evidence_scopes"}
        exec(compile(code, "native-evidence session helper", "exec"), helper)
        return helper

    def setUp(self) -> None:
        self.helper = self.session_helper()
        self.calls: list[tuple[str, ...]] = []
        self.loaded: set[str] = set()
        self.unanswered: set[str] = set()
        self.members: dict[str, set[int]] = {}
        self.marked: set[int] = set()
        self.starts: dict[int, int] = {}
        self.survives_stop: set[str] = set()
        self.unrunnable: set[str] = set()
        self.slow_stop: set[str] = set()
        self.timeouts: list[float] = []

        def systemctl(*arguments, timeout=20):
            self.calls.append(arguments)
            self.timeouts.append(timeout)
            unit = arguments[-1]
            if arguments[0] == "show":
                if unit in self.unrunnable:
                    raise OSError("systemctl could not run")
                if unit in self.unanswered:
                    # A query that gets no answer waits out its timeout.
                    Clock.now += timeout
                    raise subprocess.TimeoutExpired(["systemctl", *arguments], timeout)
                state = "loaded" if unit in self.loaded else "not-found"
                return subprocess.CompletedProcess(arguments, 0, f"{state}\n", "")
            if arguments[0] == "stop" and unit in self.slow_stop:
                raise subprocess.TimeoutExpired(["systemctl", *arguments], timeout)
            if arguments[0] == "stop" and unit not in self.survives_stop:
                self.loaded.discard(unit)
                self.unanswered.discard(unit)
            return subprocess.CompletedProcess(arguments, 0, "", "")

        class Clock:
            now = 0.0

            @classmethod
            def monotonic(cls):
                return cls.now

            @classmethod
            def sleep(cls, seconds):
                cls.now += seconds

        class Manager:
            """Only the user manager's private socket is asked about."""

            def __init__(self, path):
                self.path = path

            def exists(self):
                return self.path.endswith("/systemd/private")

        self.helper.update(
            systemctl=systemctl,
            scope_pids=lambda path: self.members.get(path, set()),
            fixture_processes=lambda task, excluded, candidates: (self.marked & candidates) - excluded,
            process_stat=lambda pid: (1, self.starts[pid]) if pid in self.starts else None,
            time=Clock,
            Path=Manager,
        )

    def settle(self, *units: str, foreign=frozenset(), identities=frozenset()) -> None:
        scopes = {(unit, f"/cgroup/{unit}") for unit in units}
        callers = {scope for scope in scopes if scope[0] in foreign}
        self.helper["settle_scopes"](scopes, callers, "/task", {99}, identities)

    def commands(self, verb: str) -> list[str]:
        return [call[-1] for call in self.calls if call[0] == verb]

    def test_a_scope_systemd_collected_needs_nothing(self) -> None:
        self.settle("run-gone.scope")
        self.assertEqual(self.commands("stop"), [])

    def test_an_empty_lingering_scope_is_stopped(self) -> None:
        self.loaded.add("run-empty.scope")
        self.settle("run-empty.scope")
        self.assertEqual(self.commands("stop"), ["run-empty.scope"])
        self.assertEqual(self.commands("reset-failed"), ["run-empty.scope"])

    def test_an_empty_scope_that_survives_stop_fails(self) -> None:
        self.loaded.add("run-stuck.scope")
        self.survives_stop.add("run-stuck.scope")
        with self.assertRaisesRegex(RuntimeError, "run-stuck.scope survived stop"):
            self.settle("run-stuck.scope")

    def test_a_shared_scope_with_only_unrelated_processes_is_left_running(self) -> None:
        unit = "app-launcher.scope"
        self.loaded.add(unit)
        self.members[f"/cgroup/{unit}"] = {41, 42}
        self.starts[42] = 200
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            # PID 42 has been recycled since the fixture was recorded.
            self.settle(unit, identities={(42, 100)})
        self.assertIn(f"leaving {unit} running for unrelated processes: 41 42", output.getvalue())
        self.assertEqual(self.commands("stop"), [])
        self.assertEqual(self.commands("reset-failed"), [])

    def test_a_scope_with_fixture_survivors_fails_without_being_stopped(self) -> None:
        unit = "app-launcher.scope"
        self.loaded.add(unit)
        self.members[f"/cgroup/{unit}"] = {41, 42, 43}
        self.marked.add(42)
        self.starts[43] = 300
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            with self.assertRaisesRegex(RuntimeError, rf"{unit} still runs fixture processes: 42, 43$"):
                self.settle(unit, identities={(43, 300)})
        self.assertIn(f"leaving {unit} running for unrelated processes: 41", output.getvalue())
        self.assertEqual(self.commands("stop"), [])
        self.assertEqual(self.commands("reset-failed"), [])

    def test_the_callers_own_scope_is_never_stopped(self) -> None:
        unit = "session-1.scope"
        self.loaded.add(unit)
        self.members[f"/cgroup/{unit}"] = {99}
        self.settle(unit, foreign={unit})
        self.assertEqual(self.calls, [])

        self.members[f"/cgroup/{unit}"].add(43)
        self.starts[43] = 300
        with self.assertRaisesRegex(RuntimeError, "still runs fixture processes: 43"):
            self.settle(unit, foreign={unit}, identities={(43, 300)})
        self.assertEqual(self.calls, [])

    def test_snapshot_records_fixture_descendants_in_their_own_scopes(self) -> None:
        helper = self.session_helper()
        # 13 is a sibling of the fixture root. 14 predates the occupant of
        # its recorded parent PID, which was recycled during the scan.
        processes = {10: (1, 100), 11: (10, 110), 12: (11, 120), 13: (1, 130), 14: (10, 90)}
        root_scope = ("app-launcher.scope", "/cgroup/app-launcher.scope")
        child_scope = ("run-child.scope", "/cgroup/run-child.scope")

        class Proc:
            def __init__(self, path):
                self.path = Path(path)

            def iterdir(self):
                return (self.path / str(pid) for pid in processes)

        helper.update(
            Path=Proc,
            fixture_processes=lambda *_args, **_kwargs: [10],
            process_stat=processes.get,
            user_scope={10: root_scope, 12: child_scope}.get,
        )
        self.assertEqual(helper["fixture_snapshot"]("/task", set()),
                         ({(10, 100), (11, 110), (12, 120)}, {root_scope, child_scope}))

    def test_settle_saves_newly_discovered_ancestry_before_signaling(self) -> None:
        helper = self.session_helper()
        with tempfile.TemporaryDirectory(prefix="fixture-snapshot-") as root:
            receipt = Path(root, "stop")
            receipt.write_text(helper["encode_snapshot"]({(10, 100)}, {("old.scope", "/old")}))

            def interrupted(*_args):
                self.assertEqual(json.loads(receipt.read_text()), [
                    [[10, 100], [11, 110]], [["new.scope", "/new"], ["old.scope", "/old"]],
                ])
                raise RuntimeError("interrupted cleanup")

            helper.update(
                fixture_snapshot=lambda *_: ({(11, 110)}, {("new.scope", "/new")}),
                settle_processes=interrupted,
            )
            with self.assertRaisesRegex(RuntimeError, "interrupted cleanup"):
                helper["settle"](root, set(), str(receipt))

    def test_a_process_is_placed_in_its_user_manager_scope(self) -> None:
        helper = self.session_helper()
        manager = f"user@{os.getuid()}.service"
        cgroups = {
            1: f"0::/user.slice/user-{os.getuid()}.slice/{manager}/app.slice/run-p1.scope/inner\n",
            2: f"0::/user.slice/user-{os.getuid()}.slice/session-4.scope\n",
        }

        class Proc:
            def __init__(self, path):
                self.path = path

            def read_text(self):
                pid = int(self.path.split("/")[2])
                if pid not in cgroups:
                    raise FileNotFoundError(self.path)
                return cgroups[pid]

        helper["Path"] = Proc
        self.assertEqual(
            helper["user_scope"](1),
            ("run-p1.scope",
             f"/sys/fs/cgroup/user.slice/user-{os.getuid()}.slice/{manager}/app.slice/run-p1.scope"),
        )
        self.assertIsNone(helper["user_scope"](2), "a login session is no user-manager scope")
        self.assertIsNone(helper["user_scope"](3), "a process that is gone has no scope")

    def test_scope_members_include_processes_in_nested_cgroups(self) -> None:
        members = self.session_helper()["scope_pids"]
        with tempfile.TemporaryDirectory(prefix="fixture-scope-") as scope:
            nested = Path(scope, "inner")
            nested.mkdir()
            Path(scope, "cgroup.procs").write_text("")
            (nested / "cgroup.procs").write_text("")
            self.assertEqual(members(scope), set())
            (Path(scope) / "cgroup.procs").write_text("4141\n")
            (nested / "cgroup.procs").write_text("4242\n")
            (nested / "disappearing").mkdir()
            self.assertEqual(members(scope), {4141, 4242})
            self.assertEqual(members(str(Path(scope, "absent"))), set())

    def test_a_stop_that_times_out_is_reported(self) -> None:
        self.loaded.update({"run-slow.scope", "run-empty.scope"})
        self.slow_stop.add("run-slow.scope")
        with self.assertRaisesRegex(RuntimeError, "run-slow.scope stop timed out") as raised:
            self.settle("run-slow.scope", "run-empty.scope")
        self.assertNotIn("run-empty.scope", str(raised.exception))
        self.assertEqual(self.commands("stop"), ["run-empty.scope", "run-slow.scope"])

    def test_a_query_systemctl_cannot_run_counts_as_loaded(self) -> None:
        self.unrunnable.add("run-unasked.scope")
        self.assertTrue(self.helper["loaded"]("run-unasked.scope"))
        with self.assertRaisesRegex(RuntimeError, "run-unasked.scope survived stop"):
            self.settle("run-unasked.scope")

    def test_the_wait_for_collection_ends_at_its_deadline(self) -> None:
        self.unanswered.update({"run-a.scope", "run-b.scope"})
        self.survives_stop.update({"run-a.scope", "run-b.scope"})
        with self.assertRaises(RuntimeError):
            self.settle("run-a.scope", "run-b.scope")
        # Neither scope answers, and each query waits out its timeout: the
        # wait still ends five seconds in, before either is stopped.
        first_stop = next(i for i, call in enumerate(self.calls) if call[0] == "stop")
        self.assertLessEqual(sum(self.timeouts[:first_stop]), 5)

    def test_an_unanswered_query_counts_as_loaded(self) -> None:
        self.unanswered.add("run-silent.scope")
        self.settle("run-silent.scope")
        self.assertEqual(self.commands("stop"), ["run-silent.scope"])
        self.unanswered.add("run-mute.scope")
        self.survives_stop.add("run-mute.scope")
        with self.assertRaisesRegex(RuntimeError, "run-mute.scope survived stop"):
            self.settle("run-mute.scope")


class EvidenceFixture(unittest.TestCase):
    """An evidence task over stand-ins for the compositor, the app and Cargo."""

    def setUp(self) -> None:
        # Keep fixture paths short even when the caller's isolated HOME is long;
        # the native runner's socket path limit remains part of the contract.
        self.root = Path(tempfile.mkdtemp(prefix="ne-", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.task = self.root / "task"
        self.logs = self.root / "logs"
        self.logs.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name, body in STUBS.items():
            write_executable(self.bin / name, body, self.logs)
        # Installed apart from Cargo: the runner puts this directory first on PATH.
        zig = self.root / "zig-install"
        zig.mkdir()
        write_executable(
            zig / "zig",
            """
            #!/bin/sh
            printf '{\\n  "zig_exe": "%s",\\n  "version": "0.15.2"\\n}\\n' "$0"
            """,
            self.logs,
        )
        self.native_lock = self.root / "native.lock"
        self.cargo_lock = self.root / "cargo.lock"
        self.env = {
            # Under this private HOME, a mise shim would re-execute itself forever.
            "PATH": os.pathsep.join([str(self.bin), str(zig), *(
                entry for entry in os.environ["PATH"].split(os.pathsep)
                if not entry.endswith("/mise/shims")
            )]),
            "HOME": str(self.root / "real-home"),
            "STUB_LOG": str(self.logs),
            # The shot-time identity check reads no real account registry.
            "CAGENTS_SCREENSHOT_CAGENTS": "/bin/false",
            "STUB_BIN": str(self.bin),
            "STUB_TASK": str(self.task),
            "CLAUDE_CONFIG_DIR": "/must/not/reach/the/fixture",
            "CAGENTS_EVIDENCE_NATIVE_LOCK": str(self.native_lock),
            # One slot, so the lock alone says whether a session runs; the
            # slot tests below raise it.
            "CAGENTS_EVIDENCE_NATIVE_SLOTS": "1",
            "CAGENTS_BUILD_LOCK": str(self.cargo_lock),
            "CAGENTS_BUILD_SLOTS": "1",
            # These fixtures exercise this host's queue; Rust never compiles.
            "CAGENTS_BUILD_REMOTE": "local",
            "CAGENTS_BUILD_INSTALLED_GATE": "",
            # Build in place: no systemd scope or shared jobserver.
            "CAGENTS_BUILD_SCOPE": "0",
            # The disk guard must not start the host's own pruner from a fixture.
            "CAGENTS_BUILD_FREE_FLOOR_GIB": "0",
            "CAGENTS_EVIDENCE_TASK": str(self.task),
            "GIT_CONFIG_GLOBAL": "/dev/null",
        }
        self.addCleanup(self.stop_quietly)

    def stop_quietly(self) -> None:
        self.run_tool("stop", check=False)

    def run_tool(self, *args: str, check: bool = True, extra=None,
                 cwd=None, timeout: float = HANG_GUARD) -> subprocess.CompletedProcess:
        env = {**self.env, **(extra or {})}
        result = subprocess.run(
            [str(SCRIPT), *args],
            env=env,
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if check and result.returncode:
            self.fail(f"{args} exited {result.returncode}:\n{result.stdout}\n{result.stderr}")
        return result

    def checkout(self, name: str = "after") -> Path:
        path = self.root / name
        (path / "scripts").mkdir(parents=True)
        (path / "Cargo.lock").write_text('[[package]]\nname = "cagents"\nversion = "0.1.0"\n')
        write_executable(
            path / "scripts" / "run-development",
            """
            #!/bin/bash
            printf '%s\\n' "$*" >> "$STUB_LOG/runner"
            # Whole, so a test that waits for the file never reads it half written.
            { cat "$STUB_LOG/runner-env" 2>/dev/null; env; } > "$STUB_LOG/runner-env.$$"
            mv "$STUB_LOG/runner-env.$$" "$STUB_LOG/runner-env"
            [ ! -e "$STUB_LOG/runner-checks" ] || cargo check --locked
            [ ! -e "$STUB_LOG/runner-exits" ] || exit 7
            common="--locked --profile dev-runtime --no-default-features --features"
            [ ! -e "$STUB_LOG/runner-other-features" ] || cargo build $common other --bin cagents-ui
            GATE_PLACEHOLDER build $common development --bin cagents
            GATE_PLACEHOLDER build $common development,host --bin cagentsd
            GATE_PLACEHOLDER build $common development,ui --bin cagents-ui
            while [ "$#" -gt 0 ] && [ "$1" != -- ]; do shift; done
            [ "$#" -eq 0 ] || shift
            exec cargo run --quiet $common development,ui --bin cagents-ui -- "$@"
            """,
            self.logs,
        )
        runner = path / "scripts" / "run-development"
        runner.write_text(runner.read_text().replace(
            "GATE_PLACEHOLDER", str(REPOSITORY / "scripts" / "cargo-gate")
        ))
        git = ["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run(["git", "init", "-q", str(path)], check=True, env=self.env)
        subprocess.run([*git, "add", "."], check=True, env=self.env)
        subprocess.run([*git, "commit", "-qm", name], check=True, env=self.env)
        return path

    def built(self, side: str = "after") -> Path:
        path = self.checkout(side)
        self.run_tool("build", side, str(path))
        return path

    def wait_for(self, condition, label: str, timeout: float = HANG_GUARD) -> None:
        deadline = time.monotonic() + timeout
        while not condition():
            if time.monotonic() >= deadline:
                self.fail(f"timed out waiting for {label}")
            time.sleep(0.05)

    def blocked_on(self, path: Path) -> bool:
        """Whether some process waits in the kernel's queue for the flock on `path`."""
        inode = str(path.stat().st_ino)
        return any("->" in line and "FLOCK" in line and line.split()[-3].rsplit(":", 1)[-1] == inode
                   for line in Path("/proc/locks").read_text().splitlines())

    def lock_is_free(self, path: Path) -> bool:
        with open(path, "a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            fcntl.flock(lock, fcntl.LOCK_UN)
            return True


class Evidence(EvidenceFixture):
    def test_cli_build_arguments_follow_the_source_checkout_layout(self):
        checkout = self.checkout()
        old = self.run_tool("__build-arguments", cwd=checkout).stdout.splitlines()
        self.assertEqual(old[0], "--locked --profile dev-runtime --no-default-features --features development --bin cagents")

        manifest = checkout / "crates/cagents-cli/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('[package]\nname = "cagents-cli"\n')
        new = self.run_tool("__build-arguments", cwd=checkout).stdout.splitlines()
        self.assertEqual(new[0], "--locked --profile dev-runtime --no-default-features -p cagents-cli --features development --bin cagents")
        self.assertEqual(new[1:], old[1:])

    def test_scoped_ui_waits_for_user_daemon_exit_before_restart(self) -> None:
        self.built()
        target = self.task / 'target-after/dev-runtime'
        original = target / 'cagents-original'
        original.write_bytes((target / 'cagents').read_bytes())
        original.chmod(0o755)
        write_executable(target / 'cagents', '''
            #!/bin/bash
            case "$*" in
                'daemon stop-for-rebuild --including-subagents')
                    [ -z "${CAGENTS_AGENT_AUTHORITY+x}" ] || exit 91
                    socket="$XDG_RUNTIME_DIR/cagents-development/cagentsd.sock"
                    mkdir -p "${socket%/*}"
                    : > "$socket"
                    (sleep 0.3; rm -f "$socket") </dev/null >/dev/null 2>&1 &
                    ;;
                'daemon start')
                    [ -z "${CAGENTS_AGENT_AUTHORITY+x}" ] || exit 92
                    if [ -e "$XDG_RUNTIME_DIR/cagents-development/cagentsd.sock" ]; then
                        echo 'old daemon still listening' >&2
                        exit 93
                    fi
                    printf 'started\\n' >> "$STUB_LOG/scoped-daemon"
                    ;;
                *) exec ORIGINAL "$@" ;;
            esac
            '''.replace('ORIGINAL', shlex.quote(str(original))), self.logs)
        self.run_tool('start', 'after', '--ui-scoped-fixture')
        self.assertEqual((self.logs / 'scoped-daemon').read_text(), 'started\n')
        self.assertNotIn('--fresh-daemon', (self.logs / 'runner').read_text())
        self.assertIn('CAGENTS_AGENT_AUTHORITY=native-evidence-invalid-session',
                      (self.logs / 'ui-env').read_text())
        self.run_tool('stop')

    def test_a_fixture_made_before_keeps_its_project_and_links_home_project_to_it(self):
        self.built("after")
        self.run_tool("start", "after")
        self.run_tool("stop")
        fixture = self.task / "fixture"
        (fixture / "project").unlink()
        shutil.move(fixture / "home" / "project", fixture / "project")
        # As a seed saved before restores it.
        self.run_tool("start", "after", "--keep-state")
        self.assertFalse((fixture / "project").is_symlink())
        self.assertEqual(os.readlink(fixture / "home" / "project"), "../project")
        self.assertTrue((fixture / "home" / "project" / ".git").is_dir())
        self.run_tool("stop")

    def test_narrow_viewport_keeps_its_explicit_height(self):
        self.built("after")
        self.run_tool("start", "after", "--width", "900", "--height", "800")
        rules = (self.logs / "kwinrules").read_text()
        self.assertIn("size=900,800", rules)
        self.assertIn("sizerule=2", rules)
        self.assertIn("--width 900 --height 800", (self.logs / "kwin").read_text())
        self.run_tool("stop")

    def test_notifications_are_waited_for_in_order_and_drawn_over_the_app(self) -> None:
        self.built()
        self.run_tool("start", "after", "--portal", "gtk")
        # The recorder starts with the app, on the app's bus.
        diagnostics = self.task / "logs/notifications-after.log"
        self.wait_for(diagnostics.exists, "the notification recorder to start")
        record = self.task / "logs/notifications-after.jsonl"

        def arrive(sequence: int, summary: str, body: str) -> None:
            with record.open("a") as output:
                output.write(json.dumps({
                    "sequence": sequence, "event": "notify", "id": sequence, "app": "cagents",
                    "summary": summary, "body": body,
                    "actions": [["default", ""], ["app.open-notification", "Open"]], "hints": {},
                }) + "\n")

        arrive(1, "Tidy the settings loader", "Claude finished")
        self.assertEqual(self.run_tool("notification", "wait").stdout,
                         "title: Tidy the settings loader\nbody: Claude finished\nfrom: cagents\nbuttons: Open\n")
        waited = self.run_tool("notification", "wait", "--timeout", "1", check=False)
        self.assertEqual(waited.returncode, 1)
        self.assertIn("no new notification within 1 seconds (1 arrived before)", waited.stderr)
        arrive(2, "Review the parser", "Claude needs your input")
        self.assertIn("title: Review the parser\n", self.run_tool("notification", "wait").stdout)
        refused = self.run_tool("notification", "wait", "--timeout", "601", check=False)
        self.assertEqual(refused.returncode, 2)

        if notification_drawing_unavailable():
            self.skipTest(notification_drawing_unavailable())
        (self.logs / "shot-text").write_bytes(plain_png(900, 600))
        self.run_tool("shot", "alert", "--notification")
        self.assertEqual(sorted(path.name for path in (self.task / "shots").iterdir()),
                         ["after-alert.webp", "manifest.tsv"])
        # The stub encoder copies its input, so the shot is the drawn capture.
        top_right, bottom_left = corner_pixels(self.task / "shots/after-alert.webp")
        self.assertNotEqual(top_right, bottom_left)
        self.run_tool("shot", "plain")
        self.assertEqual(len(set(corner_pixels(self.task / "shots/after-plain.webp"))), 1)
        self.run_tool("stop")

        # After stop, list still reads that session's notifications.
        listed = [json.loads(line) for line in self.run_tool("notification", "list").stdout.splitlines()]
        self.assertEqual([entry["summary"] for entry in listed], ["Tidy the settings loader", "Review the parser"])
        self.run_tool("start", "after", "--portal", "gtk")
        self.assertEqual(self.run_tool("notification", "list").stdout, "")
        waited = self.run_tool("notification", "wait", "--timeout", "1", check=False)
        self.assertIn("(0 arrived before)", waited.stderr)
        self.run_tool("stop")

    def test_shot_refuses_a_window_cropped_by_its_viewport(self):
        self.built("after")
        self.run_tool("start", "after", "--width", "900")
        (self.logs / "cropped").touch()
        result = self.run_tool("shot", "cropped", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("900x600 exceeds viewport 900x561", result.stderr)
        self.assertFalse((self.task / "shots/after-cropped.webp").exists())
        self.run_tool("stop")

    def test_a_session_has_a_memory_limit_made_before_its_private_environment(self):
        source = (REPOSITORY / "scripts/native-evidence").read_text()
        self.assertIn(
            """setpriv --pdeathsig TERM "$tool_root/scripts/memory-capped" --name 'the native evidence session' env -u DISPLAY""",
            source)

    def test_a_session_over_its_limit_at_start_says_so(self):
        self.built()
        result = self.run_tool("start", "after", check=False, extra={"STUB_OVER_LIMIT": "at-start"})
        self.assertEqual(result.returncode, 1)
        self.assertIn("memory-capped: stopped the native evidence session", result.stderr)
        self.assertNotIn("the compositor exited", result.stderr)

    def test_a_session_over_its_limit_later_says_so_to_whoever_comes_next(self):
        self.built()
        self.run_tool("start", "after", extra={"STUB_OVER_LIMIT": "later"})
        (self.logs / "go-over").touch()
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertTrue(self.lock_is_free(self.native_lock))
        notice = "memory-capped: stopped the native evidence session"
        self.assertIn(f"last session: {notice}", self.run_tool("status").stdout)
        driven = self.run_tool("drive", "observe", check=False)
        self.assertNotEqual(driven.returncode, 0)
        self.assertIn(notice, driven.stderr)
        # The next session starts clean.
        self.run_tool("start", "after")
        self.assertNotIn(notice, self.run_tool("status").stdout)
        self.run_tool("stop")

    def test_inherited_authority_is_refused_and_never_removed(self) -> None:
        for name in AUTHORITY_NAMES:
            for value in ("", "token"):
                with self.subTest(name=name, value=value):
                    result = self.run_tool("status", check=False, extra={name: value})
                    self.assertEqual(result.returncode, 77)
                    self.assertIn("genuine User shell", result.stderr)
                    self.assertFalse(self.task.exists())
        source = SCRIPT.read_text()
        for name in AUTHORITY_NAMES:
            self.assertNotRegex(source, rf"(unset|env -u|-u)\s+{name}")

    def test_task_directory_must_be_outside_git_ancestry(self) -> None:
        git = self.root / ".git"
        # The empty mount point a sandbox leaves is no repository to Git.
        git.mkdir()
        self.run_tool("status")
        (git / "HEAD").write_text("ref: refs/heads/main\n")
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("outside Git ancestry", result.stderr)
        # A linked worktree's gitfile is one too.
        (git / "HEAD").unlink()
        git.rmdir()
        git.write_text("gitdir: /elsewhere/.git/worktrees/x\n")
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("outside Git ancestry", result.stderr)

    def test_build_refuses_a_zig_other_than_the_checkouts_pin(self) -> None:
        checkout = self.checkout("pinned")
        (checkout / "mise.toml").write_text('[tools]\nzig = "0.0.1"\n')
        result = self.run_tool("build", "after", str(checkout), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pins Zig 0.0.1", result.stderr)

    def zig_behind_a_shim(self, checkout: Path) -> Path:
        """mise's layout, whose shim would loop under a moved HOME: this stand-in fails instead."""
        (checkout / "mise.toml").write_text('[tools]\nzig = "0.15.2"\n')
        data = self.root / "elsewhere" / "mise"
        (data / "shims").mkdir(parents=True)
        write_executable(data / "mise", "#!/bin/sh\nexit 99\n", self.logs)
        (data / "shims" / "zig").symlink_to(data / "mise")
        return data

    def test_build_goes_past_a_mise_shim_to_the_pinned_zig(self) -> None:
        checkout = self.checkout("shimmed")
        data = self.zig_behind_a_shim(checkout)
        install = data / "installs" / "zig" / "0.15.2"
        install.mkdir(parents=True)
        (install / "zig").symlink_to(self.root / "zig-install" / "zig")
        path = os.pathsep.join([str(data / "shims"), self.env["PATH"]])
        self.run_tool("build", "after", str(checkout), extra={"PATH": path})
        self.assertNotIn(str(data / "shims"),
                         (self.task / "target-after" / "evidence-source").read_text())

    def test_build_says_when_the_pinned_zig_is_not_installed(self) -> None:
        checkout = self.checkout("shimmed")
        data = self.zig_behind_a_shim(checkout)
        path = os.pathsep.join([str(data / "shims"), self.env["PATH"]])
        result = self.run_tool("build", "after", str(checkout), check=False, extra={"PATH": path})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pinned Zig 0.15.2 is not installed", result.stderr)

    def test_build_holds_only_a_build_slot_and_sets_a_private_target(self) -> None:
        self.built()
        target = self.task / "target-after"
        self.assertTrue(all(
            line.startswith(str(target))
            for line in (self.logs / "cargo-env").read_text().splitlines()
        ))
        # The gate would otherwise seed the build directory of whatever checkout it's run in.
        self.assertEqual(set((self.logs / "cargo-seed").read_text().split()), {"0"})
        self.assertTrue(self.lock_is_free(self.cargo_lock))
        self.assertFalse(self.native_lock.exists())
        # A build outlives nothing, but a compiler daemon must not keep the slot.
        self.assertNotIn(str(self.cargo_lock), (self.logs / "cargo-fds").read_text())

    def test_start_refuses_a_checkout_changed_since_its_build(self) -> None:
        checkout = self.built()
        (checkout / "edited").write_text("new")
        result = self.run_tool("start", "after", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("changed since its build", result.stderr)
        self.assertFalse((self.logs / "kwin").exists())
        (checkout / "edited").unlink()
        self.run_tool("start", "after")

    def test_start_notices_a_staged_edit(self) -> None:
        checkout = self.built()
        (checkout / "staged").write_text("one")
        subprocess.run(["git", "-C", str(checkout), "add", "staged"], check=True, env=self.env)
        self.run_tool("build", "after", str(checkout))
        (checkout / "staged").write_text("two")
        subprocess.run(["git", "-C", str(checkout), "add", "staged"], check=True, env=self.env)
        self.assertIn("changed since its build", self.run_tool("start", "after", check=False).stderr)

    def test_a_failed_build_leaves_no_record_from_its_last_build(self) -> None:
        after = self.checkout("after")
        failed = self.run_tool("build", "after", str(after), check=False,
                               extra={"STUB_CARGO_FAILS": "1"})
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("has not been built", self.run_tool("start", "after", check=False).stderr)
        self.run_tool("build", "after", str(after))
        (after / "changed").write_text("since")
        self.assertNotEqual(self.run_tool("build", "after", str(after), check=False,
                                          extra={"STUB_CARGO_FAILS": "1"}).returncode, 0)
        self.assertIn("has not been built", self.run_tool("start", "after", check=False).stderr)

    def main_build(self, checkout: Path, arguments: str | None = None) -> Path:
        """Executables the sentinel kept of CHECKOUT's commit."""
        builds = self.root / "real-home" / ".local" / "state" / "cagents-main-sentinel" / "builds"
        head = subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"], check=True,
                              env=self.env, capture_output=True, text=True).stdout.strip()
        directory = builds / head
        self.executables(directory, checkout)
        if arguments is not None:
            (directory / "arguments").write_text(arguments)
        (builds / ".lock").touch()
        return directory

    def executables(self, directory: Path, checkout: Path) -> None:
        """Executables as build would make them of CHECKOUT, and what it built them with."""
        directory.mkdir(parents=True)
        arguments = self.run_tool("__build-arguments", cwd=checkout).stdout
        # One executable per build, named last on its line: the runner's
        # three, and dictation's helper where the checkout's UI uses it.
        for line in arguments.splitlines():
            shutil.copy(self.bin / "fixture-cli", directory / line.split()[-1])
        (directory / "arguments").write_text(arguments)

    def test_a_main_commit_the_sentinel_built_is_taken_without_compiling(self) -> None:
        checkout = self.checkout()
        prebuilt = self.main_build(checkout)
        result = self.run_tool("build", "after", str(checkout))
        self.assertIn("from main's prebuilt executables", result.stdout)
        self.assertFalse((self.logs / "cargo").exists())
        # The sentinel's copy stays for the next task.
        self.assertTrue((prebuilt / "cagents-ui").exists())
        self.run_tool("start", "after")
        self.assertTrue((self.logs / "ui-ran").exists())

    def test_a_pair_reuses_its_sentinel_copy_after_cache_eviction(self) -> None:
        checkout = self.checkout()
        prebuilt = self.main_build(checkout)
        self.run_tool("build", "before", str(checkout))
        shutil.rmtree(prebuilt)
        result = self.run_tool("build", "before", str(checkout))
        self.assertIn("already built before", result.stdout)
        self.assertFalse((self.logs / "cargo").exists())

        (self.task / "target-before/dev-runtime/cagentsd").unlink()
        result = self.run_tool("build", "before", str(checkout))
        self.assertIn("built before", result.stdout)
        self.assertTrue((self.logs / "cargo").exists())

    def test_a_build_with_its_own_compiler_settings_skips_main_prebuilt(self) -> None:
        checkout = self.checkout()
        self.main_build(checkout)
        for setting in ({"CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL": "2"},
                        {"CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-Cdebug-assertions"},
                        {"GHOSTTY_VT_OPTIMIZE": "ReleaseSafe"}):
            result = self.run_tool("build", "after", str(checkout), extra=setting)
            self.assertNotIn("prebuilt", result.stdout, setting)
            self.assertTrue((self.logs / "cargo").exists(), setting)
            (self.logs / "cargo").unlink()

    def test_a_prebuilt_copy_that_fails_is_compiled_instead(self) -> None:
        checkout = self.checkout()
        (self.main_build(checkout) / "cagentsd").unlink()
        result = self.run_tool("build", "after", str(checkout))
        self.assertIn("has no cagentsd", result.stderr)
        self.assertTrue((self.logs / "cargo").exists())
        self.run_tool("start", "after")

    def test_a_changed_checkout_or_other_build_of_main_is_compiled(self) -> None:
        checkout = self.checkout()
        self.main_build(checkout, arguments="--features something-else\n")
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((self.logs / "cargo").exists())
        (self.logs / "cargo").unlink()
        other = self.checkout("before")
        self.main_build(other)
        (other / "edited").write_text("new")
        self.run_tool("build", "before", str(other))
        self.assertTrue((self.logs / "cargo").exists())

    def test_an_unchanged_side_is_not_built_again(self) -> None:
        checkout = self.built()
        (self.logs / "cargo").unlink()
        result = self.run_tool("build", "after", str(checkout))
        self.assertIn("already built after (browserless)", result.stdout)
        self.assertFalse((self.logs / "cargo").exists())
        self.run_tool("start", "after")
        self.run_tool("stop")
        # Anything that changes what it would build builds it again.
        (checkout / "edited").write_text("new")
        self.assertIn("built after", self.run_tool("build", "after", str(checkout)).stdout)
        self.assertTrue((self.logs / "cargo").exists())
        (self.logs / "cargo").unlink()
        measured = {"CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL": "2"}
        self.run_tool("build", "after", str(checkout), extra=measured)
        self.assertTrue((self.logs / "cargo").exists())
        (self.logs / "cargo").unlink()
        # Built with those settings, it is current for them alone.
        self.assertIn("already built", self.run_tool("build", "after", str(checkout), extra=measured).stdout)
        self.assertFalse((self.logs / "cargo").exists())
        self.assertIn("built after", self.run_tool("build", "after", str(checkout)).stdout)
        self.assertTrue((self.logs / "cargo").exists())
        (self.logs / "cargo").unlink()
        (self.task / "target-after" / "evidence-arguments").write_text("--other\n")
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((self.logs / "cargo").exists())

    def shared_checkout(self, name: str = "before", *, on_main: bool = True,
                        arguments: str | None = None) -> Path:
        """A clean checkout of a main commit, with the arguments its own tool
        lists, as a main commit has when the tool is run from a recent branch,
        where a sentinel keeps main's builds."""
        path = self.checkout(name)
        own = f"printf '%s\\n' {shlex.quote(arguments)}" if arguments is not None \
            else f"exec {shlex.quote(str(SCRIPT))} __build-arguments"
        write_executable(path / "scripts" / "native-evidence", f"#!/bin/bash\n{own}\n")
        git = ["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run([*git, "add", "."], check=True, env=self.env)
        subprocess.run([*git, "commit", "-qm", "tool"], check=True, env=self.env)
        if on_main:
            subprocess.run([*git, "update-ref", "refs/remotes/origin/main", "HEAD"], check=True, env=self.env)
        self.main_builds.mkdir(parents=True, exist_ok=True)
        (self.main_builds / ".lock").touch()
        return path

    def head(self, checkout: Path) -> str:
        return subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"], check=True,
                              env=self.env, capture_output=True, text=True).stdout.strip()

    @property
    def main_builds(self) -> Path:
        return self.root / "real-home" / ".local" / "state" / "cagents-main-sentinel" / "builds"

    def test_a_clean_before_build_is_kept_for_the_next_task(self) -> None:
        checkout = self.shared_checkout()
        result = self.run_tool("build", "before", str(checkout))
        self.assertIn("built before", result.stdout)
        self.assertIn("for other tasks", result.stdout)
        # Other tasks run it, so it never starts from a slot's incremental state.
        self.assertEqual(set((self.logs / "cargo-incremental").read_text().split()), {"0"})
        kept = self.main_builds / self.head(checkout)
        self.assertEqual((kept / "arguments").read_text(),
                         self.run_tool("__build-arguments", cwd=checkout).stdout)
        (self.logs / "cargo").unlink()
        other = {"CAGENTS_EVIDENCE_TASK": str(self.root / "other-task")}
        result = self.run_tool("build", "before", str(checkout), extra=other)
        self.assertIn("from main's prebuilt executables", result.stdout)
        self.assertFalse((self.logs / "cargo").exists())
        self.run_tool("start", "before", extra=other)
        self.assertTrue((self.logs / "ui-ran").exists())
        self.run_tool("stop", extra=other)

    def test_only_a_clean_main_before_side_with_its_own_build_arguments_is_kept(self) -> None:
        # The after side is the change under review.
        self.run_tool("build", "after", str(self.shared_checkout("after")))
        # It keeps the slot's incremental state.
        self.assertEqual(set((self.logs / "cargo-incremental").read_text().split()), {"unset"})
        dirty = self.shared_checkout("dirty")
        (dirty / "edited").write_text("new")
        self.run_tool("build", "before", str(dirty))
        # Another branch's commit, which would show its changes as main's.
        self.run_tool("build", "before", str(self.shared_checkout("branch", on_main=False)))
        # One its own tool builds otherwise, which the sentinel and other
        # tasks would then never take.
        self.run_tool("build", "before", str(self.shared_checkout("older", arguments="--other cagents")))
        self.assertEqual([p for p in self.main_builds.glob("*") if not p.name.startswith(".")], [])
        # A commit on main, as the caller says, is kept.
        branch = self.root / "branch"
        self.assertIn("for other tasks", self.run_tool("build", "before", str(branch), "--main", extra={
            "CAGENTS_EVIDENCE_TASK": str(self.root / "other-task")}).stdout)

    def test_a_build_is_kept_across_gate_and_lane_edits(self) -> None:
        # This tool's gate builds the commit, never the commit's own, which
        # here refuses to.
        checkout = self.shared_checkout()
        ran = self.root / "checkout-gate-ran"
        for script in ("cargo-lane", "cargo-gate"):
            write_executable(checkout / "scripts" / script, f"#!/bin/sh\ntouch {shlex.quote(str(ran))}\nexit 1\n")
        git = ["git", "-C", str(checkout), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run([*git, "add", "scripts"], check=True, env=self.env)
        subprocess.run([*git, "commit", "-qm", "gate"], check=True, env=self.env)
        subprocess.run([*git, "update-ref", "refs/remotes/origin/main", "HEAD"], check=True, env=self.env)
        self.assertIn("for other tasks", self.run_tool("build", "before", str(checkout)).stdout)
        self.assertTrue((self.main_builds / self.head(checkout)).is_dir())
        self.assertFalse(ran.exists())

    def test_without_a_sentinel_nothing_is_kept(self) -> None:
        checkout = self.shared_checkout()
        (self.main_builds / ".lock").unlink()
        self.assertNotIn("for other tasks", self.run_tool("build", "before", str(checkout)).stdout)
        self.assertEqual(list(self.main_builds.iterdir()), [])

    def test_kept_builds_stay_few(self) -> None:
        for number in range(3):
            checkout = self.shared_checkout(f"before-{number}")
            self.run_tool("build", "before", str(checkout), extra={
                "CAGENTS_EVIDENCE_TASK": str(self.root / f"task-{number}"),
                "CAGENTS_EVIDENCE_MAIN_BUILDS_KEPT": "2",
            })
            time.sleep(0.02)
        kept = sorted(p.name for p in self.main_builds.glob("*") if not p.name.startswith("."))
        self.assertEqual(len(kept), 2)
        self.assertNotIn(self.head(self.root / "before-0"), kept)

    def test_a_task_waits_for_another_tasks_build_of_the_same_commit(self) -> None:
        checkout = self.shared_checkout()
        flight = self.main_builds / ".building" / self.head(checkout)
        flight.parent.mkdir(parents=True)
        (self.main_builds / ".lock").touch()
        with open(flight, "w") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            waiting = subprocess.Popen(
                [str(SCRIPT), "build", "before", str(checkout)], env=self.env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.addCleanup(waiting.kill)
            self.wait_for(lambda: self.blocked_on(flight), "the build to wait its turn")
            # The other task finishes and keeps its build.
            self.main_build(checkout)
        stdout, stderr = waiting.communicate(timeout=HANG_GUARD)
        self.assertEqual(waiting.returncode, 0, stderr)
        self.assertIn("waiting for another task's build", stdout)
        self.assertIn("from main's prebuilt executables", stdout)
        self.assertFalse((self.logs / "cargo").exists())

    def test_executables_built_elsewhere_are_moved_into_the_target(self) -> None:
        checkout = self.checkout()
        sent = self.root / "sent"
        self.executables(sent, checkout)
        result = self.run_tool("build", "after", str(checkout), "--executables", str(sent))
        self.assertIn(f"from {sent}", result.stdout)
        self.assertFalse((self.logs / "cargo").exists())
        self.assertFalse(sent.exists())
        self.run_tool("start", "after")
        self.assertTrue((self.logs / "ui-ran").exists())

    def test_executables_built_otherwise_are_refused(self) -> None:
        checkout = self.checkout()
        sent = self.root / "sent"
        self.executables(sent, checkout)
        (sent / "arguments").write_text("--profile release\n")
        result = self.run_tool("build", "after", str(checkout), "--executables", str(sent), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("was not built as this native-evidence builds", result.stderr)
        self.assertFalse((self.logs / "cargo").exists())

    def test_executables_missing_one_are_refused(self) -> None:
        checkout = self.checkout()
        sent = self.root / "sent"
        self.executables(sent, checkout)
        (sent / "cagentsd").unlink()
        result = self.run_tool("build", "after", str(checkout), "--executables", str(sent), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("has no cagentsd", result.stderr)
        self.assertIn("has not been built", self.run_tool("start", "after", check=False).stderr)

    def test_another_evidence_tasks_exact_build_can_be_copied_and_started(self) -> None:
        checkout = self.built()
        producer = self.task / "target-after" / "dev-runtime"
        consumer = self.task.parent / "reuse"
        cargo_log = (self.logs / "cargo").read_text()
        original = {name: (producer / name).read_bytes()
                    for name in ("cagents", "cagentsd", "cagents-ui")}

        self.run_tool("--task", str(consumer), "build", "after", str(checkout),
                      "--executables", str(producer))
        for name, content in original.items():
            self.assertEqual((producer / name).read_bytes(), content)
            self.assertEqual((consumer / "target-after" / "dev-runtime" / name).read_bytes(), content)
        try:
            self.run_tool("--task", str(consumer), "start", "after")
            self.assertTrue((self.logs / "ui-ran").exists())
            self.assertEqual((self.logs / "cargo").read_text(), cargo_log)
        finally:
            self.run_tool("--task", str(consumer), "stop", check=False)

    def test_reuse_refuses_a_different_source_state_or_an_incomplete_build(self) -> None:
        checkout = self.built()
        producer = self.task / "target-after" / "dev-runtime"
        request = ("build", "before", str(checkout), "--executables", str(producer))
        other = self.checkout("other")
        refused = self.run_tool("build", "before", str(other), "--executables", str(producer), check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("different checkout state", refused.stderr)

        changed = checkout / "Cargo.lock"
        changed_text = changed.read_text()
        changed.write_text(changed_text + "# different checkout state\n")
        refused = self.run_tool(*request, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("different checkout state", refused.stderr)
        changed.write_text(changed_text)

        (producer / "cagentsd").unlink()
        refused = self.run_tool(*request, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("has no cagentsd", refused.stderr)
        self.assertFalse((self.task / "target-before" / "evidence-source").exists())
        self.assertTrue((producer / "cagents").is_file())

    def test_reuse_refuses_a_producer_that_rebuilds_during_the_copy(self) -> None:
        checkout = self.built()
        producer = self.task / "target-after"
        record = producer / "evidence-source"
        write_executable(
            self.bin / "cp",
            """
            #!/bin/bash
            if [[ ${STUB_BUILD_RECORD:-} && $* == *"${STUB_BUILD_RECORD%/evidence-source}/dev-runtime/cagents-ui"* ]]; then
                /bin/cp -- "$STUB_BUILD_RECORD" "$STUB_BUILD_RECORD.new"
                mv -f -- "$STUB_BUILD_RECORD.new" "$STUB_BUILD_RECORD"
            fi
            exec /bin/cp "$@"
            """,
            self.logs,
        )
        refused = self.run_tool("build", "before", str(checkout), "--executables",
                                str(producer / "dev-runtime"), check=False,
                                extra={"STUB_BUILD_RECORD": str(record)})
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("changed during copy", refused.stderr)
        self.assertFalse((self.task / "target-before" / "evidence-source").exists())

    def test_reuse_requires_a_completed_browserless_build_record(self) -> None:
        checkout = self.built()
        producer = self.task / "target-after"
        record = producer / "evidence-source"
        origin = record.read_text().removesuffix("lane browserless\n")
        for lane in ("", "lane integrated\n"):
            record.write_text(origin + lane)
            refused = self.run_tool("build", "before", str(checkout), "--executables",
                                    str(producer / "dev-runtime"), check=False)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("is not browserless", refused.stderr)
            self.assertFalse((self.task / "target-before" / "evidence-source").exists())

    def test_a_side_serializes_regular_builds_and_executable_imports(self) -> None:
        checkout = self.built()
        stage = self.root / "sent"
        self.executables(stage, checkout)
        record = self.task / "target-after" / "evidence-source"
        original = record.read_bytes()
        cargo = (self.logs / "cargo").read_text()
        with (self.task / "session" / "build-after.lock").open("a") as writer:
            fcntl.flock(writer, fcntl.LOCK_EX)
            for args in ((), ("--executables", str(stage))):
                refused = self.run_tool("build", "after", str(checkout), *args, check=False)
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn("another build is writing the after side", refused.stderr)
                self.assertEqual(record.read_bytes(), original)
        self.assertTrue((stage / "cagents-ui").exists())
        self.assertEqual((self.logs / "cargo").read_text(), cargo)

    def test_a_running_side_cannot_be_rebuilt_under_its_evidence(self) -> None:
        checkout = self.built()
        self.run_tool("start", "after")
        result = self.run_tool("build", "after", str(checkout), check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("is running", result.stderr)

    def test_an_edit_during_the_lock_wait_stops_the_runner(self) -> None:
        checkout = self.built()
        with open(self.native_lock, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            start = subprocess.Popen(
                [str(SCRIPT), "start", "after", "--wait-lock", "300"],
                env=self.env, stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            self.wait_for(lambda: self.blocked_on(self.native_lock), "the start to queue for the lock")
            (checkout / "edited-while-queued").write_text("new")
            fcntl.flock(lock, fcntl.LOCK_UN)
            _, stderr = start.communicate(timeout=HANG_GUARD)
        self.assertEqual(start.returncode, 1)
        self.assertIn("changed", stderr)
        self.assertFalse((self.logs / "runner").exists())

    def test_stop_ends_a_session_still_waiting_for_the_lock(self) -> None:
        self.built()
        with open(self.native_lock, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            start = subprocess.Popen(
                [str(SCRIPT), "start", "after", "--wait-lock", "300"],
                env=self.env, stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            self.wait_for(lambda: self.blocked_on(self.native_lock), "the start to queue for the lock")
            self.run_tool("stop")
            _, stderr = start.communicate(timeout=HANG_GUARD)
        self.assertEqual(start.returncode, 1)
        self.assertIn("stopped while waiting", stderr)
        self.assertFalse((self.logs / "kwin").exists())

    def assert_fails_promptly(self, message: str) -> None:
        # Its run and the lock's release each return within HANG_GUARD, so together
        # under the HARNESS_STARTUP_TIMEOUT the script would wait for a window.
        result = self.run_tool("start", "after", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn(message, result.stderr)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_a_session_missing_an_executable_refuses_to_compile_and_releases(self) -> None:
        self.built()
        (self.task / "target-after" / "dev-runtime" / "cagents-ui").unlink()
        (self.logs / "harness-waits").touch()
        self.assert_fails_promptly("refusing to compile cagents-ui while holding the native lock")

    def test_a_session_refuses_any_other_cargo_command_and_releases(self) -> None:
        self.built()
        (self.logs / "runner-checks").touch()
        (self.logs / "harness-waits").touch()
        self.assert_fails_promptly("refusing to run cargo check while holding the native lock")

    def test_a_session_refuses_features_that_build_did_not_compile(self) -> None:
        self.built()
        (self.logs / "runner-other-features").touch()
        (self.logs / "harness-waits").touch()
        self.assert_fails_promptly("build did not compile that")

    def test_builds_use_the_build_hosts_shared_slots(self) -> None:
        self.built()
        # These fixtures build locally; on the build host the gate leases a slot.
        self.assertEqual(set((self.logs / "cargo-loopback").read_text().split()), {"1"})
        # Nothing copies a seed into the task any more, and saying so is enough.
        before = self.checkout("before")
        result = self.run_tool("build", "before", str(before), "--seed-target",
                               str(self.task / "target-after"))
        self.assertIn("ignoring --seed-target", result.stderr)
        self.assertEqual(sorted(path.name for path in self.task.glob("target-*")),
                         ["target-after", "target-before"])
        self.assertFalse((self.task / "target-before/debug").exists())

    def test_a_build_with_too_little_disk_is_refused_before_it_starts(self) -> None:
        # Slot builds skip the gate's own disk guard, so the tool runs it.
        checkout = self.checkout()
        result = self.run_tool("build", "after", str(checkout), check=False, extra={
            "CAGENTS_BUILD_FREE_FLOOR_GIB": "999999999", "CAGENTS_BUILD_PRUNE": "true"})
        self.assertEqual(result.returncode, 2)
        self.assertIn("refusing to build", result.stderr)
        self.assertFalse((self.logs / "cargo").exists())

    def test_a_build_on_another_host_leaves_this_disk_to_the_gate(self) -> None:
        # Only its executables come back here, so a full disk here is no
        # reason to refuse it; the build host's own runs guard its disk.
        checkout = self.checkout()
        # run_tool's HANG_GUARD bounds the wait for the unreachable host.
        result = self.run_tool("build", "after", str(checkout), check=False, extra={
            "CAGENTS_BUILD_REMOTE": "build-host.invalid",
            "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "1",
            "CAGENTS_BUILD_FREE_FLOOR_GIB": "999999999", "CAGENTS_BUILD_PRUNE": "true"})
        self.assertNotIn("refusing to build", result.stderr)
        self.assertNotEqual(result.returncode, 0)

    def test_its_builds_and_sessions_keep_their_target_from_the_pruner(self) -> None:
        self.built()
        target = self.task / "target-after"
        marker = target / ".native-evidence-used"
        # A build holds the target open, but its Cargo does not: a compiler
        # daemon that outlived the build would keep it from the pruner forever.
        self.assertNotIn(str(target), (self.logs / "cargo-fds").read_text())
        started = time.time() - 1
        self.run_tool("start", "after")
        self.assertGreater(marker.stat().st_mtime, started)
        old = time.time() - 86400
        pid = (self.task / "session/pid").read_text().strip()
        self.assertIn(str(target), [os.readlink(f"/proc/{pid}/fd/{fd}")
                                    for fd in os.listdir(f"/proc/{pid}/fd")])
        # Its errors still reach the log that start names.
        self.assertEqual(os.readlink(f"/proc/{pid}/fd/2"), str(self.task / "logs/session-after.log"))
        # Only the supervisor holds it: a process the session leaves behind must not.
        self.assertNotIn(str(target), (self.logs / "kwin-fds").read_text())
        os.utime(marker, (old, old))
        self.run_tool("stop")
        # Unused from when the session ended.
        self.assertGreater(marker.stat().st_mtime, old)

    def test_a_target_pruned_before_its_session_starts_says_to_build_again(self) -> None:
        checkout = self.built()
        shutil.rmtree(self.task / "target-after")
        result = self.run_tool("start", "after", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("after has not been built, or its unused build was reclaimed; "
                      "run: build after CHECKOUT", result.stderr)
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")

    def test_a_reclaimed_task_says_so_once_and_builds_again(self) -> None:
        # As scripts/prune-build-dirs leaves a task nothing used for a week.
        (self.task / "shots").mkdir(parents=True)
        (self.task / ".native-evidence").touch()
        (self.task / "shots/after-home.webp").write_bytes(b"webp")
        (self.task / "reclaimed").write_text("Reclaimed by scripts/prune-build-dirs: its shots stay.\n")
        result = self.run_tool("status")
        self.assertIn("native-evidence: Reclaimed by scripts/prune-build-dirs: its shots stay.", result.stderr)
        self.assertNotIn("Reclaimed", self.run_tool("status").stderr)
        self.assertTrue((self.task / "shots/after-home.webp").exists())
        checkout = self.checkout()
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")

    def test_a_runner_that_exits_fails_at_once_and_releases(self) -> None:
        self.built()
        (self.logs / "runner-exits").touch()
        (self.logs / "harness-waits").touch()
        self.assert_fails_promptly("the runner exited with status 7")
        # Where its stderr went: the log the app writes may not exist yet.
        failure = next(self.task.rglob("failed")).read_text()
        self.assertIn(f"{self.task}/niri/session.log", failure)

    def test_a_session_runs_no_cargo_and_never_joins_the_shared_queue(self) -> None:
        self.built()
        before = (self.logs / "cargo").read_text()
        with self.cargo_lock.open("a") as shared:
            fcntl.flock(shared, fcntl.LOCK_EX)
            # The runner goes through the real gate while the shared slot is busy.
            self.run_tool("start", "after")
        env = (self.logs / "runner-env").read_text()
        lock = next(l.split("=", 1)[1] for l in env.splitlines() if l.startswith("CAGENTS_BUILD_LOCK="))
        self.assertTrue(lock.startswith(str(self.task)), lock)
        self.assertIn("CAGENTS_BUILD_SEED=0", env.splitlines())
        # Nor the build host's slice and shared jobserver.
        self.assertIn("CAGENTS_BUILD_SCOPE=0", env.splitlines())
        self.assertEqual((self.logs / "cargo").read_text(), before)
        # The stub runner execs this last, after its gated builds.
        self.wait_for(lambda: (self.logs / "ui-ran").exists(), '(self.logs / "ui-ran").exists()')
        self.assertTrue((self.logs / "ui-ran").exists(), "the recorded executable did not start")
        # After the window, cargo is real, so nothing in the app can end the session.
        session_cargo = next(self.task.rglob("session-bin/cargo"))
        probe = subprocess.run(
            [str(session_cargo), "--version"],
            capture_output=True,
            env={**self.env, "CARGO_TARGET_DIR": str(self.root / "probe-target")},
        )
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertIn("--version", (self.logs / "cargo").read_text())
        self.assertIn("session", self.run_tool("status").stdout)
        self.assertTrue(live_lock_held(self.native_lock))
        self.run_tool("stop")

    def test_named_instances_are_shared_by_the_runner_and_cli_and_stay_pinned(self) -> None:
        self.built()
        self.run_tool("start", "after", "--instance", "native-review")
        self.assertIn("--instance native-review --in-session", (self.logs / "runner").read_text())
        self.assertIn("--fresh-daemon", shlex.split((self.logs / "runner").read_text().splitlines()[-1]))
        instance = self.run_tool("env", "sh", "-c", 'printf %s "$CAGENTS_DEVELOPMENT_INSTANCE"')
        self.assertEqual(instance.stdout, "native-review")
        self.run_tool("stop")
        changed = self.run_tool("start", "after", "--instance", "other-review", check=False)
        self.assertEqual(changed.returncode, 2)
        self.assertIn("already selected another instance", changed.stderr)
        self.run_tool("start", "after")
        self.assertIn("--instance native-review --in-session", (self.logs / "runner").read_text())
        self.run_tool("stop")

    def test_the_session_cargo_replays_a_build_however_it_reports(self) -> None:
        self.built()
        self.run_tool("start", "after")
        self.wait_for(lambda: (self.logs / "ui-ran").exists(), '(self.logs / "ui-ran").exists()')
        session_cargo = next(self.task.rglob("session-bin/cargo"))
        state = session_cargo.parent.parent
        recorded = subprocess.run(
            ["bash", "-c", 'eval "$(grep ^recorded= "$1")" && printf %s "$recorded"', "_", str(session_cargo)],
            capture_output=True, text=True, check=True,
        ).stdout.splitlines()
        target = next(path for path in self.task.glob("target-after*") if path.is_dir())
        # As while the runner starts: replayed, not run.
        (state / "replaying").touch()
        try:
            def replay(*arguments: str) -> subprocess.CompletedProcess:
                return subprocess.run([str(session_cargo), "build", *arguments], capture_output=True, text=True,
                                      env={**self.env, "CARGO_TARGET_DIR": str(target)})
            # scripts/cargo-lane chooses how Cargo reports; that asks for no other build.
            for report in (["--message-format=json"], ["--message-format", "json"], ["--quiet"]):
                for request in recorded:
                    replayed = replay(*report, *request.split())
                    self.assertEqual(replayed.returncode, 0, (report, request, replayed.stderr))
            refused = replay("--message-format=json", "--profile", "dev-runtime", "--bin", "elsewhere")
            self.assertEqual(refused.returncode, 101)
            self.assertIn("build did not compile that", refused.stderr)
        finally:
            (state / "replaying").unlink(missing_ok=True)
            (state / "failed").unlink(missing_ok=True)
        self.run_tool("stop")

    def test_a_cef_side_needs_a_checkout_with_the_browser_host(self) -> None:
        checkout = self.checkout("before")
        result = self.run_tool("build", "before", str(checkout), "--cef", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("no CEF browser host", result.stderr)
        self.assertFalse((self.logs / "cargo").exists())

    def test_a_refusals_next_step_works_straight_away(self) -> None:
        path = self.built()
        (self.logs / "runner-checks").touch()
        (self.logs / "harness-waits").touch()
        self.assertEqual(self.run_tool("start", "after", check=False).returncode, 1)
        (self.logs / "runner-checks").unlink()
        (self.logs / "harness-waits").unlink()
        self.run_tool("build", "after", str(path))
        self.run_tool("start", "after")
        self.run_tool("stop")

    def test_a_checkout_that_changes_while_the_session_starts_is_refused(self) -> None:
        path = self.built()
        result = self.run_tool(
            "start", "after", check=False, extra={"STUB_DIRTY_AFTER_WINDOW": str(path / "edited")}
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("changed while the session was starting", result.stderr)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_a_session_is_ready_only_once_the_harness_saw_a_window(self) -> None:
        self.built()
        self.run_tool("start", "after")
        start = next(line for line in (self.logs / "harness").read_text().splitlines() if line.startswith("start "))
        self.assertNotIn("--no-window-wait", start)
        self.run_tool("stop")

    def test_a_session_is_ready_once_the_app_itself_shows_after_its_notice(self) -> None:
        self.built()
        # The notice's window has no app ID.
        notice = '[{"id":9,"app_id":""}]\n'
        first = self.logs / "niri-first"
        looked = lambda: (self.logs / "harness").read_text().count("observe --no-text")
        # The harness took the notice for the app, so what it checks last is
        # checked again once the app shows.
        first.write_text(notice * 2 + "[]\n")
        self.run_tool("start", "after")
        self.assertEqual(first.read_text(), "")
        self.assertEqual(looked(), 1)
        self.run_tool("stop")
        # Or it looked when the notice had closed.
        (self.logs / "notice-gone").touch()
        first.write_text("[]\n")
        self.run_tool("start", "after")
        self.assertEqual(first.read_text(), "")
        self.assertEqual(looked(), 2)
        self.run_tool("stop")
        # The app never showed.
        first.write_text(notice + "[]\n" * 1000)
        result = self.run_tool("start", "after", "--startup-timeout", "1", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("the app window did not appear", result.stderr)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), "the native lock")

    def test_startup_timeout_is_recorded_and_reaches_both_wait_bounds(self) -> None:
        self.built()
        real_timeout = shutil.which("timeout")
        self.assertIsNotNone(real_timeout)
        write_executable(
            self.bin / "timeout",
            """
            #!/bin/sh
            printf '%s\\n' "$*" >> "$STUB_LOG/timeouts"
            exec REAL_TIMEOUT "$@"
            """.replace("REAL_TIMEOUT", shlex.quote(real_timeout)),
            self.logs,
        )
        for options, seconds in (([], 180), (["--startup-timeout", "600"], 600),
                                 (["--startup-timeout", "3600"], 3600)):
            with self.subTest(seconds=seconds):
                (self.logs / "ui-ran").unlink(missing_ok=True)
                self.run_tool("start", "after", "--limit", "1234", *options)
                self.assertEqual((self.task / "session/startup-timeout").read_text(), f"{seconds}\n")
                harness = next(line for line in reversed((self.logs / "harness").read_text().splitlines())
                               if line.startswith("start "))
                args = shlex.split(harness)
                self.assertEqual(args[args.index("--timeout") + 1], str(seconds))
                self.assertNotIn("--no-window-wait", args)
                outer = next(line for line in reversed((self.logs / "timeouts").read_text().splitlines())
                             if "niri-harness start" in line)
                self.assertEqual(shlex.split(outer)[:4], ["-k", "5", str(seconds + 60), "niri-harness"])
                self.assertTrue((self.logs / "ui-ran").is_file())
                self.run_tool("stop")

    def test_diagnostics_are_scoped_to_the_session_that_enabled_them(self) -> None:
        self.built()
        workspace_filter = (
            "cagents=debug,cagentsd=debug,cagents::workspace_pipeline=debug,"
            "cagents::workspace_projection=trace,warn"
        )
        daemon_filter = "cagents_chat_host::chat::runtime=debug,warn"
        names = {"CAGENTS_UI_TRACE", "CAGENTS_UI_LAUNCH_HANDSHAKE", "CAGENTS_PROJECTION_ORACLE", "RUST_LOG"}
        cases = (
            ("default", [], {}),
            ("UI trace", ["--ui-trace"], {"CAGENTS_UI_TRACE": "1"}),
            ("launch handshake", ["--launch-handshake"], {"CAGENTS_UI_LAUNCH_HANDSHAKE": "1"}),
            ("projection oracle", ["--projection-oracle"], {"CAGENTS_PROJECTION_ORACLE": "1"}),
            ("daemon trace", ["--daemon-trace", daemon_filter], {"RUST_LOG": daemon_filter}),
            ("workspace trace", ["--workspace-trace"], {"RUST_LOG": workspace_filter}),
            ("reset", [], {}),
        )
        # Every launch verifies all these flags, including the previous
        # launch's flag even when the next launch enables another one.
        for mode, options, expected in cases:
            with self.subTest(mode=mode):
                (self.logs / "ui-ran").unlink(missing_ok=True)
                self.run_tool("start", "after", *options)
                lines = (self.logs / "ui-env").read_text().splitlines()
                actual = {name: value for name, _, value in (line.partition("=") for line in lines)
                          if name in names}
                self.assertEqual(actual, expected)
                arguments = shlex.split((self.logs / "runner").read_text().splitlines()[-1])
                if "--daemon-trace" in options:
                    log = str(self.task / "logs/daemon-after.log")
                    self.assertEqual(arguments[arguments.index("--daemon-log") + 1], log)
                else:
                    self.assertNotIn("--daemon-log", arguments)
                self.assertNotIn("RUST_LOG=", self.run_tool("cli", "print-env").stdout)
                self.run_tool("stop")

    def test_scoped_ui_fixture_leaves_daemon_env_and_cli_as_user_and_resets_on_next_start(self) -> None:
        self.built()
        token = "native-evidence-invalid-session"
        self.run_tool("start", "after", "--ui-scoped-fixture")
        self.assertIn(f"CAGENTS_AGENT_AUTHORITY={token}\n", (self.logs / "runner-env").read_text())
        self.assertIn(f"CAGENTS_AGENT_AUTHORITY={token}\n", (self.logs / "ui-env").read_text())
        daemon_environment = (self.logs / "daemon-start-env").read_text()
        fixture_environment = self.run_tool("env", "env").stdout
        cli_environment = self.run_tool("cli", "print-env").stdout
        for name in AUTHORITY_NAMES:
            for environment in (daemon_environment, fixture_environment, cli_environment):
                self.assertNotIn(f"{name}=", environment)
        self.assertNotIn(token, daemon_environment + fixture_environment + cli_environment)
        self.assertIn("daemon start", (self.logs / "cli").read_text().splitlines())
        self.run_tool("stop")
        (self.logs / "ui-ran").unlink()
        (self.logs / "runner-env").unlink()
        self.run_tool("start", "after")
        self.assertEqual((self.task / "session/ui-scoped-fixture").read_text(), "\n")
        for name in AUTHORITY_NAMES:
            self.assertNotIn(f"{name}=", (self.logs / "runner-env").read_text())
            self.assertNotIn(f"{name}=", (self.logs / "ui-env").read_text())
        self.run_tool("stop")

    def test_scoped_ui_fixture_still_refuses_inherited_authority_before_start(self) -> None:
        for name in AUTHORITY_NAMES:
            for value in ("", "inherited-caller-token"):
                with self.subTest(name=name, value=value):
                    result = self.run_tool("start", "after", "--ui-scoped-fixture", check=False,
                                           extra={name: value})
                    self.assertEqual(result.returncode, 77)
                    self.assertIn("genuine User shell", result.stderr)
                    self.assertFalse(self.task.exists())
        self.assertFalse((self.logs / "runner").exists())

    def test_scoped_ui_fixture_daemon_start_failure_never_launches_the_ui(self) -> None:
        self.built()
        (self.logs / "daemon-start-fails").touch()
        result = self.run_tool("start", "after", "--ui-scoped-fixture", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not start the User fixture daemon", result.stderr)
        self.assertFalse((self.logs / "runner").exists())
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_daemon_trace_requires_its_log_filter(self) -> None:
        missing = self.run_tool("start", "after", "--daemon-trace", check=False)
        self.assertEqual(missing.returncode, 2)
        self.assertIn("--daemon-trace needs a RUST_LOG filter", missing.stderr)

    def test_workspace_and_daemon_trace_share_a_filter(self) -> None:
        self.built()
        daemon_filter = "cagents_chat_host::chat::runtime=debug,warn"
        self.run_tool("start", "after", "--workspace-trace", "--daemon-trace", daemon_filter)
        self.assertEqual(
            (self.logs / "ui-rust-log").read_text(),
            "cagents=debug,cagentsd=debug,cagents::workspace_pipeline=debug,"
            f"cagents::workspace_projection=trace,warn,{daemon_filter}\n",
        )
        arguments = shlex.split((self.logs / "runner").read_text().splitlines()[-1])
        self.assertEqual(arguments[arguments.index("--daemon-log") + 1], str(self.task / "logs/daemon-after.log"))
        self.assertNotIn("RUST_LOG=", self.run_tool("cli", "print-env").stdout)
        self.run_tool("stop")

    def test_startup_timeout_rejects_invalid_or_missing_seconds_before_launch(self) -> None:
        for value in ("0", "-1", "+1", "01", "1.5", "3601", "10000", "99999999999999999999", "", "1+2", "1\n2"):
            with self.subTest(value=value):
                result = self.run_tool("start", "after", "--startup-timeout", value, check=False)
                self.assertEqual(result.returncode, 2)
                self.assertIn("startup timeout must be a whole number from 1 to 3600", result.stderr)
        missing = self.run_tool("start", "after", "--startup-timeout", check=False)
        self.assertEqual(missing.returncode, 2)
        self.assertIn("--startup-timeout needs seconds", missing.stderr)
        # The lower bound passes validation, then refuses the absent build.
        accepted = self.run_tool("start", "after", "--startup-timeout", "1", check=False)
        self.assertNotEqual(accepted.returncode, 2)
        self.assertNotIn("startup timeout", accepted.stderr)
        self.assertFalse((self.task / "session/startup-timeout").exists())
        self.assertFalse((self.logs / "kwin").exists())
        self.assertFalse((self.logs / "harness").exists())

    def test_shot_does_not_mistake_long_observe_output_for_no_window(self) -> None:
        self.built()
        (self.logs / "observe-large").touch()
        self.run_tool("start", "after")
        self.run_tool("shot", "large")
        self.assertIn("observe --no-text", (self.logs / "harness").read_text())
        self.run_tool("stop")

    def test_a_cargo_beside_zig_is_refused_before_it_can_shadow_the_session(self) -> None:
        path = self.checkout("after")
        write_executable(self.root / "zig-install" / "cargo", "#!/bin/sh\n", self.logs)
        result = self.run_tool("build", "after", str(path), check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("cargo beside it", result.stderr)
        self.assertFalse((self.logs / "cargo").exists())

    def test_the_callers_desktop_settings_do_not_reach_the_session(self) -> None:
        self.built()
        names = ("XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP", "XCURSOR_THEME", "XCURSOR_SIZE")
        self.run_tool("start", "after", extra=dict.fromkeys(names, "caller"))
        env = (self.logs / "runner-env").read_text()
        for name in names:
            self.assertNotIn(f"{name}=caller", env)
        self.run_tool("stop")

    def test_a_caller_can_ask_for_window_keepers(self) -> None:
        self.built()
        self.run_tool("start", "after", extra={"CAGENTS_KEEPER": "1"})
        self.assertIn("CAGENTS_KEEPER=1", (self.logs / "runner-env").read_text().splitlines())
        self.run_tool("stop")

    def test_a_tilde_left_by_fish_means_home(self) -> None:
        home = self.root / "h"
        home.mkdir()
        self.run_tool("status", extra={"CAGENTS_EVIDENCE_TASK": "~/t", "HOME": str(home)})
        self.assertTrue((home / "t").is_dir())

    def test_a_refused_task_path_leaves_nothing_behind(self) -> None:
        cwd = self.root / "cwd"
        cwd.mkdir()
        for task in ("~other/x", "./~x", "has space/x"):
            result = subprocess.run(
                [str(SCRIPT), "status"],
                env={**self.env, "CAGENTS_EVIDENCE_TASK": task},
                cwd=cwd,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 2, task)
        self.assertEqual(list(cwd.iterdir()), [])

    def test_a_clear_that_ends_on_the_timeout_says_it_timed_out(self) -> None:
        self.built()
        write_executable(
            self.bin / "rm",
            """
            #!/bin/bash
            [ "$1" = -rf ] || exec /usr/bin/rm "$@"
            exec sleep 300
            """,
            self.logs,
        )
        result = self.run_tool("start", "after", check=False, extra=WEDGED_CLEAR,
                               timeout=WEDGED_STOP_SECONDS + HANG_GUARD)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"still going after {WEDGED_CLEAR_SECONDS} seconds", result.stderr)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_a_wedged_clear_gives_up_and_does_not_hold_the_lock(self) -> None:
        self.built()
        write_executable(
            self.bin / "rm",
            """
            #!/bin/bash
            [ "$1" = -rf ] || exec /usr/bin/rm "$@"
            ls -l /proc/self/fd > "$STUB_LOG/rm-fds" 2>&1
            # Ignores TERM, so the clear's timeout has to kill it.
            trap '' TERM
            exec sleep 300
            """,
            self.logs,
        )
        write_executable(
            self.bin / "awk",
            """
            #!/bin/bash
            ls -l /proc/self/fd > "$STUB_LOG/awk-fds" 2>&1
            exec /usr/bin/awk "$@"
            """,
            self.logs,
        )
        # The mount scan runs only over a runtime left by an earlier session.
        (self.task / "rt").mkdir(exist_ok=True)
        result = self.run_tool("start", "after", check=False, extra=WEDGED_CLEAR,
                               timeout=WEDGED_STOP_SECONDS + HANG_GUARD)
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"still going after {WEDGED_CLEAR_SECONDS} seconds", result.stderr)
        self.assertNotIn(str(self.native_lock), (self.logs / "rm-fds").read_text())
        self.assertNotIn(str(self.native_lock), (self.logs / "awk-fds").read_text())
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_a_runtime_it_cannot_clear_fails_with_the_reason(self) -> None:
        self.built()
        stuck = self.task / "rt" / "stuck"
        stuck.mkdir(parents=True)
        (stuck / "file").touch()
        stuck.chmod(0o500)
        self.addCleanup(stuck.chmod, 0o700)
        result = self.run_tool("start", "after", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("could not clear the last session", result.stderr)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_a_build_queued_before_a_session_starts_does_not_run_under_it(self) -> None:
        self.built()
        before = (self.logs / "cargo").read_text()
        with self.cargo_lock.open("a") as shared:
            fcntl.flock(shared, fcntl.LOCK_EX)
            # Built with other compiler settings, so it has something to
            # compile once it gets a share.
            queued = subprocess.Popen(
                [str(SCRIPT), "build", "after", str(self.root / "after")],
                env={**self.env, "RUSTFLAGS": "-Cdebuginfo=0"}, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            )
            queue = Path(f"{self.cargo_lock}.queue")
            self.wait_for(lambda: queue.exists() and not self.lock_is_free(queue), "the build to queue for a share")
            self.run_tool("start", "after")
        output, _ = queued.communicate(timeout=HANG_GUARD)
        self.assertNotEqual(queued.returncode, 0)
        self.assertIn("after is running", output)
        self.assertEqual((self.logs / "cargo").read_text(), before)
        self.run_tool("stop")

    def test_the_clear_timeout_must_be_a_whole_number_of_seconds(self) -> None:
        for value in ("0", "1.5", "1000", "x"):
            with self.subTest(value=value):
                result = self.run_tool("status", check=False, extra={"CAGENTS_EVIDENCE_CLEAR_SECONDS": value})
                self.assertEqual(result.returncode, 2)
                self.assertIn("CAGENTS_EVIDENCE_CLEAR_SECONDS must be 1 to 999", result.stderr)

    def test_a_wedged_harness_stop_cannot_keep_the_lock(self) -> None:
        self.built()
        self.run_tool("start", "after", extra=WEDGED_CLEAR)
        (self.logs / "stop-wedges").touch()
        self.run_tool("stop", check=False)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), "the lock's release",
                      timeout=WEDGED_STOP_SECONDS + HANG_GUARD)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_the_harness_keeps_no_lock_and_avoids_mise_shims(self) -> None:
        self.built()
        shims = self.root / "mise" / "shims"
        shims.mkdir(parents=True)
        self.run_tool("start", "after", extra={"PATH": f"{shims}:{self.env['PATH']}"})
        self.run_tool("stop")
        self.assertNotIn(str(shims), (self.logs / "harness-path").read_text())
        self.assertNotIn(str(self.native_lock), (self.logs / "harness-fds").read_text())

    def test_a_directory_with_other_contents_is_not_adopted(self) -> None:
        self.task.mkdir()
        (self.task / "unrelated").write_text("keep")
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("not a native-evidence task", result.stderr)

    def test_compositor_and_fixture_do_not_share_the_callers_environment(self) -> None:
        self.built()
        extra = {
            "GH_TOKEN": "secret",
            "SSH_AUTH_SOCK": "/real/agent",
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/real/bus",
            "NIRI_SOCKET": "/real/niri",
        }
        self.env.update(extra)
        self.run_tool("start", "after")
        compositor = dict(
            line.split("=", 1) for line in (self.logs / "kwin-env").read_text().splitlines() if "=" in line
        )
        home = self.task / "compositor"
        self.assertEqual(compositor["HOME"], f"{home}/home")
        self.assertEqual(compositor["XDG_CONFIG_HOME"], f"{home}/config")
        self.assertEqual(compositor["XDG_DATA_HOME"], f"{home}/data")
        self.assertNotIn("NIRI_SOCKET", compositor)
        fixture = self.run_tool("cli", "print-env").stdout
        for name in (*extra, "STUB_LOG", "CAGENTS_EVIDENCE_TASK"):
            self.assertNotIn(f"{name}=", fixture)
        self.assertNotIn(str(self.root / "real-home") + "/.local", fixture)
        self.assertIn(f"CARGO_HOME={self.root}/real-home/.cargo", fixture)
        self.wait_for(lambda: (self.logs / "runner-env").exists(), '(self.logs / "runner-env").exists()')
        runner = (self.logs / "runner-env").read_text()
        self.assertIn("DBUS_SESSION_BUS_ADDRESS=stub\n", runner)
        self.assertIn("WAYLAND_DISPLAY=evidence\n", runner)
        self.assertIn(f"CARGO_HOME={self.root}/real-home/.cargo\n", runner)

    def test_a_session_shows_neither_this_machines_name_nor_its_load(self) -> None:
        self.built()
        self.run_tool("start", "after")
        name = ("import os, socket; print(socket.gethostname(), 'LD_PRELOAD' in os.environ, "
                "os.environ['CAGENTS_DEVELOPMENT_DEVICE_STATS'])")
        python = "/usr/bin/python3"
        self.assertEqual(self.run_tool("env", python, "-Ic", name).stdout,
                         "workstation True cpu=18,memory=42,disk=57\n")
        # The app's own programs drop the variable, which a provider would inherit.
        fixture = self.task / "fixture"
        (fixture / "bin/cagentsd").symlink_to(python)
        (fixture / "device-stats").write_text("cpu=1,memory=2,disk=3\n")
        self.assertEqual(self.run_tool("env", str(fixture / "bin/cagentsd"), "-Ic", name).stdout,
                         "workstation False cpu=1,memory=2,disk=3\n")

    def test_only_the_app_believes_the_computer_slept(self) -> None:
        self.built()
        self.run_tool("start", "after")
        fixture = self.task / "fixture"
        gap = ("import time; "
               "print(time.clock_gettime(time.CLOCK_BOOTTIME) - time.clock_gettime(time.CLOCK_MONOTONIC))")
        for name in ("cagents-ui", "cagentsd"):
            (fixture / "bin" / name).symlink_to("/usr/bin/python3")

        def slept(name: str) -> float:
            return float(self.run_tool("env", str(fixture / "bin" / name), "-Ic", gap).stdout)

        before = slept("cagents-ui")
        (fixture / "slept-seconds").write_text("3600\n")
        self.assertAlmostEqual(slept("cagents-ui") - before, 3600, delta=1)
        self.assertAlmostEqual(slept("cagentsd"), before, delta=1)

    def test_account_alias_key_is_private_and_matches_across_sides(self) -> None:
        self.built("before")
        self.built("after")
        self.env["CAGENTS_EVIDENCE_ACCOUNT_KEY"] = "caller-key"
        key_path = self.task / ".account-alias-key"

        for side in ("before", "after"):
            self.run_tool("start", side)
            self.wait_for(lambda: (self.logs / "runner-env").exists(), "runner environment")
            runner_env = (self.logs / "runner-env").read_text()
            key = key_path.read_text()
            self.assertRegex(key, r"^[0-9a-f]{64}$")
            self.assertEqual(stat.S_IMODE(key_path.stat().st_mode), 0o600)
            self.assertIn(f"CAGENTS_EVIDENCE_ACCOUNT_KEY={key}\n", runner_env)
            self.assertNotIn("caller-key", runner_env)
            self.assertNotIn("CAGENTS_EVIDENCE_ACCOUNT_KEY=", self.run_tool("cli", "print-env").stdout)
            if side == "before":
                before = key
            else:
                self.assertEqual(key, before)
            self.run_tool("stop")
            (self.logs / "runner-env").unlink()

    def test_ui_fixture_rejects_unsupported_window_arguments(self) -> None:
        self.built()
        executable = self.task / "target-after/dev-runtime/cagents-ui"
        for arguments in (("--window=window-2",), ("--window",), ("--unknown",)):
            with self.subTest(arguments=arguments):
                result = subprocess.run([str(executable), *arguments], env=self.env,
                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 2)
                self.assertFalse((self.logs / "ui-pid").exists())
                self.assertFalse(list(self.logs.glob("ui-peer-*.pid")))

    def test_open_window_uses_built_products_and_a_new_native_identity(self) -> None:
        self.assert_open_window_uses_built_products()

    def test_open_window_can_use_the_update_recovery_policy(self) -> None:
        self.assert_open_window_uses_built_products(recovery=True)

    def test_scoped_ui_fixture_applies_to_additional_windows(self) -> None:
        self.assert_open_window_uses_built_products(scoped=True)

    def test_additional_windows_stay_on_the_apps_bus(self) -> None:
        self.assert_open_window_uses_built_products(portal=True)

    def assert_open_window_uses_built_products(self, scoped=False, portal=False, recovery=False) -> None:
        self.built()
        self.run_tool("start", "after", "--workspace-trace", *(["--ui-scoped-fixture"] if scoped else []),
                      *(["--portal", "gtk"] if portal else []))
        primary = int((self.logs / "ui-pid").read_text())
        cargo_before = (self.logs / "cargo").read_text()
        receipt = self.task / "session/window-window-2"
        output = self.logs / "open-window-output"
        recovery_args = ["--restore-existing-only"] if recovery else []
        with output.open("w") as sink:
            process = subprocess.Popen(
                [str(SCRIPT), "open-window", "window-2", *recovery_args], env=self.env,
                stdin=subprocess.DEVNULL, stdout=sink, stderr=sink)
        try:
            deadline = time.monotonic() + HANG_GUARD
            while time.monotonic() < deadline:
                if receipt.exists():
                    break
                if process.poll() is not None:
                    self.fail(output.read_text())
                time.sleep(0.05)
            else:
                self.fail("secondary window did not map: " + output.read_text())
            self.assertEqual(receipt.read_text().strip(), "2")
            self.assertEqual((self.logs / "cargo").read_text(), cargo_before)
            arguments = shlex.split((self.logs / "runner").read_text().splitlines()[-1])
            self.assertEqual(arguments[arguments.index("--"):], ["--", "--window", "window-2", *recovery_args])
            self.assertNotIn("--fresh-daemon", arguments)
            self.assertIn("cagents::workspace_projection=trace", (self.logs / "ui-rust-log").read_text())
            if scoped:
                self.assertIn("CAGENTS_AGENT_AUTHORITY=native-evidence-invalid-session\n",
                              (self.logs / "ui-env").read_text())
                for name in AUTHORITY_NAMES:
                    self.assertNotIn(f"{name}=", (self.logs / "daemon-start-env").read_text())
                    self.assertNotIn(f"{name}=", self.run_tool("cli", "print-env").stdout)
            self.assertIn(str(self.task / "logs/ui-after-window-2.log"), (self.logs / "runner").read_text())
            if portal:
                # A relaunch after it, and nested, still join the app's bus.
                self.assertIn("DBUS_SESSION_BUS_ADDRESS=stub-portal-bus\n", (self.logs / "ui-env").read_text())
                self.assertIn("DBUS_SESSION_BUS_ADDRESS=stub-portal-bus\n", (self.task / "session/app-env").read_text())
            os.kill(primary, 0)
            self.assertFalse((self.task / "session/replaying").exists())
            self.assertFalse(self.lock_is_free(self.native_lock))
        finally:
            self.run_tool("stop", check=False)
            process.wait(timeout=HANG_GUARD)
            self.assertFalse(receipt.exists())

    def test_start_discards_previous_session_window_readiness(self) -> None:
        self.built()
        self.run_tool("start", "after")
        self.run_tool("stop")
        state = self.task / "session"
        for name in ("window-window-2", "window-window-2.new-1", "replaying"):
            (state / name).write_text("23\n")
        self.run_tool("start", "after")
        self.assertFalse(list(state.glob("window-*")))
        self.assertFalse((state / "replaying").exists())

    def test_mapped_secondary_allows_another_launch_before_it_exits(self) -> None:
        self.built()
        self.run_tool("start", "after")
        state = self.task / "session"
        children = []

        def launch(slot):
            log = self.logs / f"open-{slot}"
            with log.open("w") as output:
                child = subprocess.Popen([str(SCRIPT), "open-window", slot], env=self.env,
                                         stdin=subprocess.DEVNULL, stdout=output, stderr=output)
            children.append(child)
            return child, log

        try:
            first, first_log = launch("window-2")
            self.wait_for(lambda: "window window-2 ready" in first_log.read_text()
                          or first.poll() is not None, "window-2 readiness")
            self.assertIsNone(first.poll(), first_log.read_text())
            self.assertEqual((state / "window-window-2").read_text().strip(), "2")
            duplicate = self.run_tool("open-window", "window-2", check=False)
            self.assertNotEqual(duplicate.returncode, 0)

            hidden = self.logs / "hide-window-3"
            hidden.touch()
            third_pid = self.logs / "ui-peer-window-3.pid"
            third, third_log = launch("window-3")
            self.wait_for(lambda: third_pid.exists() or third.poll() is not None,
                          "window-3 to launch")
            self.assertIsNone(third.poll(), third_log.read_text())
            self.assertTrue((state / "replaying").exists())
            self.assertFalse((state / "window-window-3").exists())
            concurrent = self.run_tool("open-window", "window-4", check=False)
            self.assertIn("another window launch or relaunch is active", concurrent.stderr)

            # A new session clears public receipts even if an old launch
            # command has yet to run its EXIT trap.
            (state / "window-window-2").unlink()
            os.kill(int((self.logs / "ui-peer-window-2.pid").read_text()), signal.SIGTERM)
            first.wait(timeout=HANG_GUARD)
            self.assertFalse((state / "window-window-2").exists())
            self.assertTrue((state / "replaying").exists())

            hidden.unlink()
            self.wait_for(lambda: "window window-3 ready" in third_log.read_text()
                          or third.poll() is not None, "window-3 readiness")
            self.assertIsNone(third.poll(), third_log.read_text())
            self.assertEqual((state / "window-window-3").read_text().strip(), "3")
            self.assertFalse((state / "replaying").exists())
        finally:
            self.run_tool("stop", check=False)
            for child in children:
                child.wait(timeout=HANG_GUARD)

    def test_open_window_proceeds_with_a_shared_slot_observer(self) -> None:
        self.built()
        self.run_tool("start", "after")
        (self.logs / "runner-exits").touch()
        lease = self.task / "rt/cagents-development-ui.lock.window-2"
        with lease.open("w") as observed:
            fcntl.flock(observed, fcntl.LOCK_SH | fcntl.LOCK_NB)
            result = self.run_tool("open-window", "window-2", check=False)
        self.assertIn("before a new window appeared", result.stderr)
        arguments = shlex.split((self.logs / "runner").read_text().splitlines()[-1])
        self.assertEqual(arguments[-3:], ["--", "--window", "window-2"])

    def test_open_window_cannot_use_the_existing_primary_as_readiness(self) -> None:
        self.built()
        self.run_tool("start", "after")
        primary = int((self.logs / "ui-pid").read_text())
        (self.logs / "runner-exits").touch()
        result = self.run_tool("open-window", "window-2", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("before a new window appeared", result.stderr)
        self.assertFalse((self.task / "session/window-window-2").exists())
        self.assertFalse((self.task / "session/replaying").exists())
        os.kill(primary, 0)
        self.assertFalse(self.lock_is_free(self.native_lock))

    def test_open_window_rejects_duplicate_and_invalid_slots_before_launch(self) -> None:
        self.built()
        self.run_tool("start", "after")
        before = (self.logs / "runner").read_text()
        for slot in ("", "primary", "update", "device-peer", "../other", "a" * 41, "two words"):
            with self.subTest(slot=slot):
                self.assertEqual(self.run_tool("open-window", slot, check=False).returncode, 2)
        lease = self.task / "rt/cagents-development-ui.lock.window-2"
        with lease.open("w") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_tool("open-window", "window-2", check=False)
            self.assertIn("window window-2 is already open", result.stderr)
        self.assertEqual((self.logs / "runner").read_text(), before)
        self.assertFalse((self.task / "session/replaying").exists())

    def test_relaunch_refuses_an_unconfirmed_window_observation(self) -> None:
        self.built()
        self.run_tool("start", "after")
        os.kill(int((self.logs / "ui-pid").read_text()), 15)
        (self.task / "niri" / "session.rc").write_text("0")
        (self.logs / "ui-absent").touch()
        before = (self.logs / "runner").read_text()
        for marker in ("niri-error", "niri-malformed", "niri-object", "niri-scalar",
                       "niri-missing-app", "niri-scalar-record", "niri-invalid-app"):
            with self.subTest(marker=marker):
                failed = self.logs / marker
                failed.touch()
                try:
                    result = self.run_tool("relaunch", check=False)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("could not observe whether", result.stderr)
                    self.assertEqual((self.logs / "runner").read_text(), before)
                finally:
                    failed.unlink()
        self.run_tool("stop")

    def test_the_sessions_bus_outlives_its_first_window(self) -> None:
        self.built()
        self.run_tool("start", "after", "--portal", "gtk")

        def first_app() -> list[int]:
            found = []
            for entry in Path("/proc").iterdir():
                try:
                    arguments = (entry / "cmdline").read_bytes().split(b"\0")
                except (OSError, ValueError):
                    continue
                if b"__app" in arguments and os.fsencode(self.task) in arguments:
                    found.append(int(entry.name))
            return found

        os.kill(int((self.logs / "ui-pid").read_text()), 15)
        (self.logs / "ui-absent").touch()
        self.wait_for((self.task / "session/app-exited").exists, "the first app to report its exit")
        # The harness's program, which its private bus lasts as long as,
        # still runs, and relaunch needs no word from the harness.
        self.assertTrue(first_app())
        self.assertFalse((self.task / "niri" / "session.rc").exists())
        relaunched = subprocess.Popen([str(SCRIPT), "relaunch"], env=self.env, stdin=subprocess.DEVNULL,
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            self.wait_for(lambda: not (self.logs / "ui-absent").exists(), "the relaunched app")
            self.assertEqual(self.run_tool("nested", "sh", "-c", 'printf %s "$DBUS_SESSION_BUS_ADDRESS"').stdout,
                             "stub-portal-bus")
        finally:
            self.run_tool("stop")
            relaunched.wait(timeout=HANG_GUARD)
        self.assertEqual(first_app(), [])

    def test_relaunch_keeps_the_session_and_replays_only_the_built_products(self) -> None:
        self.assert_relaunch_keeps_built_products()

    def test_relaunch_ignores_unrelated_compositor_windows(self) -> None:
        (self.logs / "other-window").touch()
        self.assert_relaunch_keeps_built_products()

    def test_relaunch_preserves_workspace_trace(self) -> None:
        self.assert_relaunch_keeps_built_products(workspace_trace=True)

    def test_relaunch_preserves_scoped_ui_fixture(self) -> None:
        self.assert_relaunch_keeps_built_products(workspace_trace=True, scoped=True)

    def test_relaunch_opens_the_updates_recovery_window_on_request(self) -> None:
        self.assert_relaunch_keeps_built_products(recovery_window=True)

    def test_start_opens_only_its_first_window_as_the_recovery_window(self) -> None:
        self.built()
        self.run_tool("start", "after", "--restore-existing-only")
        self.wait_for(lambda: (self.logs / "runner").exists(), '(self.logs / "runner").exists()')
        first = shlex.split((self.logs / "runner").read_text().splitlines()[0])
        self.assertEqual(first[first.index("--"):], ["--", "--restore-existing-only"])
        # A recovery window never starts its daemon, so the session restarts
        # it first, as --fresh-daemon would, and the runner leaves it be.
        self.assertNotIn("--fresh-daemon", first)
        cli_lines = (self.logs / "cli").read_text().splitlines()
        reset = "daemon stop-for-rebuild --including-subagents"
        self.assertEqual(cli_lines.count(reset), 1)
        self.assertLess(cli_lines.index(reset), cli_lines.index("daemon start"))
        self.run_tool("stop")

    def assert_relaunch_keeps_built_products(self, workspace_trace=False, scoped=False,
                                             recovery_window=False) -> None:
        self.built()
        self.run_tool("start", "after", *(["--workspace-trace"] if workspace_trace else []),
                      *(["--ui-scoped-fixture"] if scoped else []))
        original_pid = int((self.logs / "ui-pid").read_text())
        # A previous runner receipt cannot establish that the current window closed.
        (self.task / "niri" / "session.rc").write_text("0")
        refused = self.run_tool("relaunch", check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("close the app window", refused.stderr)
        os.kill(original_pid, 15)
        (self.task / "niri" / "session.rc").write_text("0")
        (self.logs / "ui-absent").touch()
        self.wait_for((self.task / "session/app-exited").exists, "the first app to report its exit")
        cargo_before = (self.logs / "cargo").read_text()
        identity = (self.task / "fixture" / "home" / ".claude").stat().st_ino
        output = self.logs / "relaunch-output"
        with output.open("w") as sink:
            process = subprocess.Popen([str(SCRIPT), "relaunch", "--chat-stages",
                *(["--restore-existing-only"] if recovery_window else [])], env=self.env,
                stdin=subprocess.DEVNULL, stdout=sink, stderr=sink)
        try:
            deadline = time.monotonic() + HANG_GUARD
            while time.monotonic() < deadline:
                current = int((self.logs / "ui-pid").read_text())
                if current != original_pid and not (self.task / "session" / "replaying").exists():
                    break
                if process.poll() is not None:
                    self.fail(output.read_text())
                time.sleep(0.05)
            else:
                self.fail("relaunched UI did not appear: " + output.read_text())
            self.assertIn("msg --json windows", (self.logs / "niri").read_text())
            self.assertFalse(self.lock_is_free(self.native_lock))
            self.assertEqual((self.logs / "cargo").read_text(), cargo_before)
            self.assertEqual((self.task / "fixture" / "home" / ".claude").stat().st_ino, identity)
            runner_lines = (self.logs / "runner").read_text().splitlines()
            self.assertEqual(len(runner_lines), 2)
            if scoped:
                # The User CLI resets first; the scoped UI cannot restart it.
                self.assertNotIn("--fresh-daemon", shlex.split(runner_lines[0]))
                cli_lines = (self.logs / "cli").read_text().splitlines()
                reset = "daemon stop-for-rebuild --including-subagents"
                self.assertEqual(cli_lines.count(reset), 1)
                self.assertLess(cli_lines.index(reset), cli_lines.index("daemon start"))
            else:
                self.assertIn("--fresh-daemon", shlex.split(runner_lines[0]))
            self.assertNotIn("--fresh-daemon", shlex.split(runner_lines[1]))
            # Only the window asked for opens as the recovery window.
            self.assertNotIn("--restore-existing-only", shlex.split(runner_lines[0]))
            relaunched = shlex.split(runner_lines[1])
            if recovery_window:
                self.assertEqual(relaunched[relaunched.index("--"):], ["--", "--restore-existing-only"])
            else:
                self.assertNotIn("--", relaunched)
            if workspace_trace:
                self.assertIn("cagents::workspace_projection=trace", (self.logs / "ui-rust-log").read_text())
            if scoped:
                self.assertIn("CAGENTS_AGENT_AUTHORITY=native-evidence-invalid-session\n",
                              (self.logs / "ui-env").read_text())
                for name in AUTHORITY_NAMES:
                    self.assertNotIn(f"{name}=", (self.logs / "daemon-start-env").read_text())
                    self.assertNotIn(f"{name}=", self.run_tool("cli", "print-env").stdout)
            self.assertIn(f"CAGENTS_CHAT_STAGE_OUTPUT={self.task}/logs/chat-stages/after-", (self.logs / "runner-env").read_text())
            self.assertEqual(stat.S_IMODE((self.task / "logs" / "chat-stages").stat().st_mode), 0o700)
            self.run_tool("stop")
            process.wait(timeout=HANG_GUARD)
            self.assertTrue(self.lock_is_free(self.native_lock))
            self.assertFalse((self.task / "session" / "replaying").exists())
        finally:
            if process.poll() is None:
                self.run_tool("stop", check=False)
                process.terminate()
                process.wait(timeout=HANG_GUARD)

    def test_a_sessions_builds_never_start_the_pruner(self) -> None:
        # Its runner's builds replay what `build` made. Their disk guard would
        # otherwise start the account's pruner, under the fixture's HOME,
        # while the app is being captured.
        self.built()
        self.run_tool("start", "after", extra={"CAGENTS_BUILD_FREE_FLOOR_GIB": "7"})
        self.wait_for(lambda: (self.logs / "runner-env").exists(), '(self.logs / "runner-env").exists()')
        runner = (self.logs / "runner-env").read_text()
        self.assertIn("CAGENTS_BUILD_FREE_FLOOR_GIB=0\n", runner)
        # Only the runner's: the fixture's other commands keep their guard.
        self.assertNotIn("CAGENTS_BUILD_FREE_FLOOR_GIB=", self.run_tool("cli", "print-env").stdout)
        self.run_tool("stop")

    def killed_supervisor_processes(self, signal: int, extra: dict | None = None) -> None:
        self.built()
        self.run_tool("start", "after", extra=extra)
        self.wait_for(lambda: (self.logs / "runner").exists(), '(self.logs / "runner").exists()')
        os.kill(int((self.task / "session" / "pid").read_text()), signal)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertTrue(self.lock_is_free(self.native_lock))

    def fixture_process_count(self) -> int:
        runtime = f"XDG_RUNTIME_DIR={self.task}/rt".encode()
        count = 0
        for entry in Path("/proc").glob("[0-9]*/environ"):
            try:
                count += runtime in entry.read_bytes().split(b"\0")
            except OSError:
                pass
        return count

    def test_terminating_the_supervisor_ends_the_whole_session(self) -> None:
        self.killed_supervisor_processes(15)
        self.assertEqual(self.fixture_process_count(), 0)
        self.assertIn("none", self.run_tool("status").stdout)

    def test_a_killed_supervisor_takes_the_session_with_it_without_stop(self) -> None:
        # Nothing else enforces --limit once the supervisor is gone. This needs
        # the session's own scope, which an outer memory limit or no user manager
        # rules out.
        own_group = subprocess.run(
            [str(REPOSITORY / "scripts/memory-capped"), "cat", "/proc/self/cgroup"],
            env=self.env, capture_output=True, text=True, timeout=HANG_GUARD).stdout
        if "cagents-capped-" not in own_group:
            self.skipTest("a session can't have a scope of its own here")
        self.killed_supervisor_processes(9)
        self.wait_for(lambda: self.fixture_process_count() == 0, 'self.fixture_process_count() == 0')
        self.assertEqual(self.fixture_process_count(), 0)

    def test_stop_ends_what_a_killed_supervisor_left(self) -> None:
        # With a limit, the session's scope goes with its supervisor and leaves nothing.
        self.killed_supervisor_processes(9, extra={"CAGENTS_MEMORY_MAX": "0"})
        self.assertIn("lost", self.run_tool("status").stdout)
        self.assertIn("lost session", self.run_tool("stop").stdout)
        self.assertEqual(self.fixture_process_count(), 0)

    def test_stop_waits_for_the_detached_actor_and_provider_without_a_build_record(self) -> None:
        self.run_tool("status")
        fixture = self.task / "fixture"
        (fixture / "home" / ".claude").mkdir(parents=True)
        receipt = self.logs / "provider-pid"
        actor = subprocess.Popen(
            ["/usr/bin/python3", "-I", "-c", textwrap.dedent("""
                import signal, subprocess, sys
                from pathlib import Path

                signal.signal(signal.SIGTERM, signal.SIG_IGN)
                provider = subprocess.Popen(
                    ["/usr/bin/sleep", "infinity"],
                    env={"CLAUDE_CONFIG_DIR": sys.argv[1]},
                    start_new_session=True,
                )
                receipt = Path(sys.argv[2])
                temporary = receipt.with_suffix(".new")
                temporary.write_text(str(provider.pid))
                temporary.replace(receipt)
                provider.wait()
                signal.pause()
            """), str(fixture / "home" / ".claude"), str(receipt)],
            env={"XDG_RUNTIME_DIR": str(self.task / "rt" / "dev-fixture-device")},
            start_new_session=True,
        )
        self.addCleanup(actor.wait)
        self.addCleanup(lambda: actor.poll() is not None or actor.kill())
        self.wait_for(receipt.exists, "detached provider to start")
        actor_fd = os.pidfd_open(actor.pid)
        self.addCleanup(os.close, actor_fd)
        provider_fd = os.pidfd_open(int(receipt.read_text()))
        self.addCleanup(os.close, provider_fd)

        def kill_provider():
            try:
                signal.pidfd_send_signal(provider_fd, signal.SIGKILL)
            except ProcessLookupError:
                pass

        self.addCleanup(kill_provider)
        self.assertIn("session: lost", self.run_tool("status").stdout)
        refused = self.run_tool("save-seed", check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("processes of a lost session still use the fixture", refused.stderr)
        self.assertIn("lost session", self.run_tool("stop").stdout)
        poller = select.poll()
        for fd in (actor_fd, provider_fd):
            poller.register(fd, select.POLLIN)
        self.assertEqual({fd for fd, _ in poller.poll(0)}, {actor_fd, provider_fd})
        self.assertIn("session: none", self.run_tool("status").stdout)

    def test_an_empty_stop_marker_from_an_older_version_allows_start(self) -> None:
        self.built()
        stop = self.task / "session" / "stop"
        stop.touch()
        self.run_tool("start", "after")
        self.assertFalse(stop.exists())
        self.run_tool("stop")
        self.assertFalse(stop.exists())

    def test_start_waits_for_stop_to_settle_the_old_fixture(self) -> None:
        self.built()
        self.run_tool("start", "after")
        ready = self.logs / "old-process-ready"
        leftover = subprocess.Popen(
            ["/bin/bash", "-c", 'trap "" TERM; touch "$1"; exec /usr/bin/sleep infinity',
             "old-fixture", str(ready)],
            env={"XDG_RUNTIME_DIR": str(self.task / "rt")},
            start_new_session=True,
        )
        self.addCleanup(leftover.wait)
        self.addCleanup(lambda: leftover.poll() is not None or leftover.kill())
        self.wait_for(ready.exists, "the old fixture process to ignore TERM")
        stop = subprocess.Popen(
            [str(SCRIPT), "stop"], env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        self.addCleanup(stop.stdout.close)
        self.addCleanup(stop.wait)
        self.addCleanup(lambda: stop.poll() is not None or stop.kill())
        self.wait_for((self.task / "session" / "stop").exists, "stop to request teardown")
        self.assertFalse(self.lock_is_free(self.task / "session" / "fixture-lifecycle.lock"))
        self.run_tool("start", "after")
        output, _ = stop.communicate(timeout=HANG_GUARD)
        self.assertEqual(stop.returncode, 0, output)
        self.assertEqual(leftover.poll(), -signal.SIGKILL)
        self.assertIn("ready", self.run_tool("status").stdout)

    def test_a_portal_runs_inside_the_session_only_when_asked(self) -> None:
        self.built()
        self.run_tool("start", "after")
        self.run_tool("stop")
        self.run_tool("start", "after", "--portal", "gtk")
        self.run_tool("stop")
        starts = [line for line in (self.logs / "harness").read_text().splitlines()
                  if line.startswith("start ")]
        self.assertEqual(len(starts), 2, starts)
        self.assertNotIn("--portal", starts[0])
        self.assertIn("--portal gtk", starts[1])

    def test_nested_commands_reach_the_bus_the_app_is_on(self) -> None:
        self.built()
        show = ("printenv", "DBUS_SESSION_BUS_ADDRESS")
        self.run_tool("start", "after")
        self.assertEqual(self.run_tool("nested", *show).stdout, "stub\n")
        self.run_tool("stop")
        self.run_tool("start", "after", "--portal", "gtk")
        self.assertEqual(self.run_tool("nested", *show).stdout, "stub-portal-bus\n")
        self.run_tool("stop")

    def test_nested_commands_get_the_apps_home_and_state_and_never_the_accounts(self) -> None:
        # A cagents started through nested once used the account's development
        # state and its real provider accounts.
        self.built()
        self.run_tool("start", "after", "--instance", "own")
        caller = {"CLAUDE_CONFIG_DIR": "/account/.claude", "CODEX_HOME": "/account/.codex",
                  "XDG_DATA_HOME": "/account/data", "XDG_STATE_HOME": "/account/state",
                  "CAGENTS_DEVELOPMENT_INSTANCE": "account", "ACCOUNT_TOKEN": "secret"}

        def environment(command: str) -> dict[str, str]:
            printed = self.run_tool(command, "env", "-0", extra=caller).stdout
            return dict(entry.split("=", 1) for entry in printed.split("\0") if entry)

        nested, fixture = environment("nested"), environment("env")
        self.assertEqual(nested["HOME"], f"{self.task}/fixture/home")
        self.assertEqual(nested["CAGENTS_DEVELOPMENT_INSTANCE"], "own")
        # The compositor's tools may be installed in the account's home.
        self.assertTrue(nested["PATH"].startswith(fixture["PATH"] + ":"), nested["PATH"])
        session = {"WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "NIRI_SOCKET"}
        self.assertLessEqual({"NIRI_SOCKET", "DBUS_SESSION_BUS_ADDRESS"}, set(nested))
        for added in session | {"PATH"}:
            nested.pop(added, None)
            fixture.pop(added, None)
        self.assertEqual(nested, fixture)
        self.run_tool("stop")

    def test_a_signal_to_nested_reaches_its_command(self) -> None:
        self.built()
        self.run_tool("start", "after")
        nested = subprocess.Popen([str(SCRIPT), "nested", "sh", "-c", "echo $$; exec sleep 60"], env=self.env,
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        with nested:
            self.assertEqual(int(nested.stdout.readline()), nested.pid)
            nested.terminate()
        self.run_tool("stop")

    def test_drive_starts_no_program_in_the_accounts_home(self) -> None:
        self.built()
        self.run_tool("start", "after")
        for arguments in (("exec", "--", "env"), ("--json", "--window", "x", "exec", "env"), ("start", "env")):
            with self.subTest(arguments=arguments):
                refused = self.run_tool("drive", *arguments, check=False)
                self.assertEqual(refused.returncode, 2)
                self.assertIn("use: nested CMD", refused.stderr)
        # niri-harness takes shortened options, whose value must not pass for
        # the command.
        for arguments in (("--wind", "x", "exec", "--", "env"), ("--obs", "ocr", "start", "env"), ("--", "exec", "env")):
            with self.subTest(arguments=arguments):
                refused = self.run_tool("drive", *arguments, check=False)
                self.assertEqual(refused.returncode, 2)
                self.assertIn(f"does not know the option {arguments[0]};", refused.stderr)
        self.run_tool("drive", "--window=x", "--json", "observe", "--no-text")
        self.run_tool("drive", "type", "exec")
        driven = [line for line in (self.logs / "harness").read_text().splitlines() if "--session evidence" in line]
        self.assertTrue(driven[-1].endswith(" type exec"), driven)
        self.assertFalse([line for line in driven if line.endswith(" env") and "exec" in line], driven)
        self.run_tool("stop")

    @unittest.skipUnless(shutil.which("gio"), "needs GIO to resolve and launch desktop handlers")
    def test_the_desktop_web_handler_records_links_from_the_portals_environment(self) -> None:
        self.built()
        self.run_tool("start", "after", "--portal", "gtk")
        kwin_env = dict(line.split("=", 1) for line in (self.logs / "kwin-env").read_text().splitlines())
        bus_env = dict(line.split("=", 1) for line in (self.task / "session/app-env").read_text().splitlines())
        # Use the portal's configuration and data directories. Exclude system
        # applications so a missing fixture handler can't launch a browser.
        env = {key: kwin_env[key] for key in ("HOME", "PATH", "XDG_DATA_HOME", "XDG_RUNTIME_DIR")}
        env.update(XDG_CONFIG_HOME=bus_env["XDG_CONFIG_HOME"],
                   XDG_CONFIG_DIRS=str(self.root / "empty"), XDG_DATA_DIRS=str(self.root / "empty"))
        opened = self.task / "fixture/state/opened-urls"
        urls = []
        for scheme in ("http", "https"):
            default = subprocess.run(["gio", "mime", f"x-scheme-handler/{scheme}"],
                                     env=env, check=True, capture_output=True, text=True, timeout=HANG_GUARD)
            self.assertIn("cagents-evidence-url.desktop", default.stdout.splitlines()[0])
            url = f"{scheme}://example.invalid/path?one=1&two=2"
            subprocess.run(["gio", "open", url], env=env, check=True, timeout=HANG_GUARD)
            urls.append(url)
            self.wait_for(lambda: opened.exists() and opened.read_text().splitlines() == urls,
                          f"desktop handler recorded {url}")

    def test_an_unknown_portal_is_refused_before_the_lock(self) -> None:
        self.built()
        result = self.run_tool("start", "after", "--portal", "xdg", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown portal backend: xdg; use gtk, kde, gnome or cosmic", result.stderr)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_zero_wait_takes_a_free_lock_without_waiter_scheduling(self) -> None:
        self.built()
        real_flock = shutil.which("flock", path=self.env["PATH"])
        self.assertIsNotNone(real_flock)
        # Starting a helper is not instantaneous. A zero-wait request must
        # still try the idle lock before deciding its budget expired.
        write_executable(self.bin / "flock", f"""
            #!/bin/sh
            sleep 0.05
            exec {shlex.quote(real_flock)} "$@"
        """)
        self.run_tool("start", "after", "--wait-lock", "0")
        self.assertFalse(self.lock_is_free(self.native_lock))
        self.assertNotIn(str(self.native_lock), (self.logs / "kwin-fds").read_text())
        self.run_tool("stop")
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_start_reports_a_busy_lock_without_starting(self) -> None:
        self.built()
        with open(self.native_lock, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = self.run_tool("start", "after", "--wait-lock", "0", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("every native slot stayed busy for 0 seconds", result.stderr)
        self.assertIn(f"scripts/lock-holders {self.native_lock})", result.stderr)
        self.assertFalse((self.logs / "kwin").exists())

    def test_a_session_takes_a_free_slot_beside_a_busy_one(self) -> None:
        self.built()
        slots = {"CAGENTS_EVIDENCE_NATIVE_SLOTS": "2"}
        second = Path(f"{self.native_lock}.1")
        with open(self.native_lock, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.run_tool("start", "after", "--wait-lock", "0", extra=slots)
            self.assertFalse(self.lock_is_free(second))
            self.assertNotIn(str(second), (self.logs / "kwin-fds").read_text())
            status = self.run_tool("status", extra=slots).stdout
            self.assertIn("native slots: 0 free of 2; held: 0 1", status)
            self.assertIn("this session: slot 1", status)
            # Neither the queue nor the other slot stays open in the session.
            supervisor = (self.task / "session" / "pid").read_text().strip()
            opened = {os.readlink(entry) for entry in Path(f"/proc/{supervisor}/fd").iterdir()}
            self.assertIn(str(second), opened)
            self.assertNotIn(str(self.native_lock), opened)
            self.assertNotIn(f"{self.native_lock}.queue", opened)
            self.run_tool("stop", extra=slots)
        self.assertTrue(self.lock_is_free(second))
        self.assertIn("native slots: 2 free of 2", self.run_tool("status", extra=slots).stdout)

    def test_sessions_run_under_with_slot_share_its_slot(self) -> None:
        self.built()
        task = f"{SCRIPT} --task {self.task}"
        free = self.root / "between"
        script = (f"{task} start after && {task} stop && "
                  f"{{ flock -n {self.native_lock} true && echo free || echo held; }} > {free} && "
                  f"{task} start after && {task} status && {task} stop")
        result = self.run_tool("with-slot", "bash", "-c", script)
        self.assertEqual(free.read_text(), "held\n")
        self.assertIn("this session: slot 0", result.stdout)
        self.assertTrue(self.lock_is_free(self.native_lock))
        # A descriptor that holds no slot is refused, not run without one.
        with open(self.root / "other", "a") as other:
            os.set_inheritable(other.fileno(), True)
            refused = subprocess.run([str(SCRIPT), "--task", str(self.task), "start", "after"], close_fds=False,
                                     env={**self.env, "CAGENTS_EVIDENCE_SLOT_FD": str(other.fileno())},
                                     capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("the native slot this session was to share is not held", refused.stderr)

    def test_a_failed_drive_command_is_recorded_for_the_pair(self) -> None:
        self.built()
        self.run_tool("start", "after")
        write_executable(self.bin / "niri-harness", "#!/bin/bash\nexit 3\n", self.logs)
        failed = self.task / "session" / "failed-drive"
        self.assertEqual(self.run_tool("drive", "observe", check=False).returncode, 3)
        self.assertFalse(failed.exists())
        self.assertEqual(self.run_tool("drive", "click", "Undo discard", check=False).returncode, 3)
        self.assertEqual(failed.read_text(), "click Undo discard\n")
        # The steps went on from it, so it isn't where they stop.
        write_executable(self.bin / "niri-harness", "#!/bin/bash\nexit 0\n", self.logs)
        self.run_tool("drive", "click", "Undo")
        self.assertFalse(failed.exists())

    def test_text_found_before_the_whole_window_is_read_counts_as_found(self) -> None:
        self.built()
        self.run_tool("start", "after")
        (self.logs / "observe-large").touch()
        # Like `grep -q`, this stops reading long before the end.
        looked = subprocess.run(["bash", "-o", "pipefail", "-c", '"$@" drive observe | head -c 9', "look",
                                 str(SCRIPT), "--task", str(self.task)],
                                env=self.env, capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual((looked.returncode, looked.stdout, looked.stderr), (0, '{"window"', ""))
        self.run_tool("stop")

    def test_start_names_every_busy_slot(self) -> None:
        self.built()
        second = Path(f"{self.native_lock}.1")
        with open(self.native_lock, "a") as lock, open(second, "a") as other:
            fcntl.flock(lock, fcntl.LOCK_EX)
            fcntl.flock(other, fcntl.LOCK_EX)
            result = self.run_tool("start", "after", "--wait-lock", "0", check=False,
                                   extra={"CAGENTS_EVIDENCE_NATIVE_SLOTS": "2"})
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"every native slot stayed busy for 0 seconds (see scripts/lock-holders {self.native_lock} {second})",
                      result.stderr)
        self.assertFalse((self.logs / "kwin").exists())

    def test_a_session_cannot_ask_to_hold_its_slot_for_long(self) -> None:
        self.built()
        result = self.run_tool("start", "after", "--limit", "1801", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("at most 1800 seconds", result.stderr)
        self.assertFalse((self.task / "session" / "pid").exists())
        self.assertTrue(self.lock_is_free(self.native_lock))

    def test_session_lifecycle_holds_the_lock_isolates_state_and_ends_its_processes(self) -> None:
        checkout = self.built()
        self.run_tool("start", "after", "--width", "900")
        self.assertFalse(self.lock_is_free(self.native_lock))
        self.assertNotIn(str(self.native_lock), (self.logs / "kwin-fds").read_text())

        environment = self.run_tool("cli", "print-env").stdout
        fixture = self.task / "fixture"
        self.assertIn(f"HOME={fixture}/home\n", environment)
        self.assertIn(f"XDG_RUNTIME_DIR={self.task}/rt\n", environment)
        self.assertIn(f"CLAUDE_CONFIG_DIR={fixture}/home/.claude\n", environment)
        self.assertIn(f"CODEX_HOME={fixture}/home/.codex\n", environment)
        self.assertTrue((self.task / ".cagents-fixture-root").is_file())
        self.assertTrue((fixture / "bin" / "claude").is_file())
        self.assertFalse((fixture / "bin" / "claude").is_symlink())
        # The project is in the fixture's home, which the app shows as ~;
        # project links to it for older steps.
        self.assertTrue((fixture / "home" / "project" / ".git").is_dir())
        self.assertEqual(os.readlink(fixture / "project"), "home/project")
        self.assertEqual(
            subprocess.run(["git", "-C", str(fixture / "project"), "rev-list", "--count", "HEAD"],
                           capture_output=True, text=True, env=self.env).stdout.strip(),
            "1",
        )
        self.wait_for(lambda: (self.logs / "runner").exists(), '(self.logs / "runner").exists()')
        self.assertNotIn("--browser", (self.logs / "runner").read_text())
        self.assertNotIn("--cef", (self.logs / "runner").read_text())
        self.assertIn(f"XDG_DATA_HOME={fixture}/data", (self.logs / "runner-env").read_text())

        self.assertEqual(self.run_tool("nested", "printenv", "NIRI_SOCKET").stdout.strip(), "stub-nested-niri")
        self.run_tool("drive", "observe")
        self.assertIn("--session evidence observe", (self.logs / "harness").read_text())

        path = self.run_tool("shot", "empty-state").stdout.strip()
        self.assertEqual(path, str(self.task / "shots" / "after-empty-state.webp"))
        head = subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"],
                              capture_output=True, text=True, env=self.env).stdout.strip()
        manifest = (self.task / "shots" / "manifest.tsv").read_text().strip().split("\t")
        self.assertEqual(manifest[0], "after-empty-state.webp")
        self.assertEqual(manifest[1], head)
        self.assertEqual(manifest[3:], ["900", "1500x900"])
        self.assertEqual(self.run_tool("shot", "bad/name", check=False).returncode, 2)
        self.run_tool("shot", "empty-state")
        self.assertEqual(len((self.task / "shots" / "manifest.tsv").read_text().splitlines()), 1)
        self.assertEqual((self.task / "session" / "taken").read_text(), "after-empty-state.webp\n" * 2)
        self.assertIn("-quality 92", (self.logs / "magick").read_text().splitlines()[-1])
        self.run_tool("shot", "edges", "--lossless")
        self.assertIn("-define webp:lossless=true",
                      (self.logs / "magick").read_text().splitlines()[-1])
        self.assertIn("after-edges.webp", (self.task / "shots" / "manifest.tsv").read_text())
        # A shot edited here, as one with an address masked out is, outlives a
        # retake; the new capture waits in raw/.
        masked = self.task / "shots" / "after-empty-state.webp"
        masked.write_text("masked")
        (self.logs / "shot-text").write_text("Signed in as someone@example.com")
        retake = self.run_tool("shot", "empty-state", check=False)
        # The path it prints holds the edited shot, which its status says.
        self.assertEqual(retake.returncode, 4, retake.stderr)
        self.assertEqual(retake.stdout.strip(), str(masked))
        self.assertEqual(masked.read_text(), "masked")
        self.assertEqual((self.task / "raw" / "after-empty-state.webp").read_text(),
                         "Signed in as someone@example.com")
        self.assertIn(f"kept {masked}, which changed after it was delivered", retake.stderr)
        # This host's OCR gives early word of the address, masked in the report.
        self.assertIn("shows an email address (s…e@e…e.com)", retake.stderr)
        self.assertNotIn("someone@", retake.stderr)
        # An unedited shot follows its retake, and a fixture address is no identity.
        (self.logs / "shot-text").write_text("Signed in as fixture@example.test")
        retake = self.run_tool("shot", "edges", "--lossless")
        self.assertEqual((self.task / "shots" / "after-edges.webp").read_text(), "Signed in as fixture@example.test")
        self.assertNotIn("kept", retake.stderr)
        self.assertNotIn("shows", retake.stderr)
        self.assertEqual(self.run_tool("shot", "edges", "--lossy", check=False).returncode, 2)
        self.assertEqual(
            self.run_tool("shot", "edges", "--lossless", "extra", check=False).returncode, 2)

        second = self.run_tool("start", "after", check=False)
        self.assertEqual(second.returncode, 1)
        self.assertIn("already running", second.stderr)

        leftover = subprocess.Popen(
            ["sleep", "infinity"],
            env={**self.env, "XDG_RUNTIME_DIR": str(self.task / "rt")},
        )
        self.addCleanup(leftover.wait)
        self.addCleanup(lambda: leftover.poll() is not None or leftover.kill())
        unrelated = subprocess.Popen(
            ["sleep", "infinity"],
            env={**self.env, "XDG_RUNTIME_DIR": str(self.task / "rt-other")},
        )
        self.addCleanup(unrelated.wait)
        self.addCleanup(unrelated.kill)

        self.assertEqual(self.run_tool("stop").stdout.strip().splitlines()[-1], "stopped")
        self.assertTrue(self.lock_is_free(self.native_lock))
        self.assertEqual(leftover.wait(timeout=HANG_GUARD), -15)
        self.assertIsNone(unrelated.poll())
        self.assertIn("daemon stop --confirm capability", (self.logs / "cli").read_text())
        self.assertEqual(self.run_tool("cli", "print-env", check=False).returncode, 1)

    def test_fixture_symlink_cannot_mark_or_install_providers_into_another_home(self) -> None:
        self.built("after")
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "account.json").write_text("outside the fixture")
        fixture = self.task / "fixture"
        fixture.symlink_to(outside, target_is_directory=True)
        started = self.run_tool("start", "after", "--keep-state", check=False)
        self.assertNotEqual(started.returncode, 0)
        self.assertTrue(fixture.is_symlink())
        self.assertEqual(sorted(p.name for p in outside.iterdir()), ["account.json"])
        self.assertIn("fixture-home: refusing", (self.task / "logs/session-after.log").read_text())

    def test_fixture_cannot_create_device_home_in_another_marked_task(self) -> None:
        self.built()
        other = self.root / "other"
        other.mkdir()
        (other / ".cagents-fixture-root").touch()
        devices = self.task / "fixture/devices"
        devices.mkdir(parents=True)
        (devices / "fixture-device").symlink_to(other, target_is_directory=True)

        result = self.run_tool("start", "after", "--keep-state", check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("fixture path must stay under its task", (self.task / "logs/session-after.log").read_text())
        self.assertEqual(list(other.iterdir()), [other / ".cagents-fixture-root"])

    def test_seed_restores_identical_data_for_each_side(self) -> None:
        self.built("after")
        self.built("before")
        self.run_tool("start", "before")
        fixture = self.task / "fixture"
        (fixture / "home" / "seeded").write_text("data")
        self.assertEqual(self.run_tool("save-seed", check=False).returncode, 1)
        self.run_tool("stop")
        self.run_tool("save-seed")

        self.run_tool("start", "after")
        (fixture / "home" / "changed-during-after").write_text("data")
        self.run_tool("stop")

        self.run_tool("start", "before", "--keep-state")
        self.assertTrue((fixture / "home" / "changed-during-after").exists())
        self.run_tool("stop")

        self.run_tool("start", "before")
        self.assertTrue((fixture / "home" / "seeded").exists())
        self.assertFalse((fixture / "home" / "changed-during-after").exists())

    def test_a_seed_that_cannot_be_copied_leaves_the_last_one(self) -> None:
        self.built("before")
        self.run_tool("start", "before")
        (self.task / "fixture" / "home" / "seeded").write_text("data")
        self.run_tool("stop")
        self.run_tool("save-seed")
        # A disk that fills up partway.
        write_executable(self.bin / "cp", """
            #!/bin/sh
            for destination; do :; done
            mkdir -p "$destination"
            echo "cp: No space left on device" >&2
            exit 1
        """, self.logs)
        failed = self.run_tool("save-seed", check=False)
        self.assertEqual(failed.returncode, 1, failed.stderr)
        self.assertIn("any seed saved before is still there", failed.stderr)
        self.assertEqual((self.task / "fixture-seed" / "home" / "seeded").read_text(), "data")
        self.assertTrue((self.task / "fixture-seed.home").read_text().strip())
        self.assertFalse((self.task / "fixture-seed.new").exists())

    def test_seed_device_gives_one_device_a_workspace_and_keeps_the_rest(self) -> None:
        checkout = self.checkout("after")
        # The generator's arguments, and a history where the device's home is.
        write_executable(
            checkout / "scripts" / "fixture-workspace",
            """
            #!/bin/bash
            printf '%s\\n' "$*" >> "$STUB_LOG/fixture-workspace"
            root=${@: -1}
            mkdir -p "$root/home/.claude/projects/p"
            printf '{}\\n' > "$root/home/.claude/projects/p/s.jsonl"
            """,
            self.logs,
        )
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        self.run_tool("stop")
        fixture = self.task / "fixture"
        (fixture / "devices" / "fixture-device" / "home" / "stale").write_text("old")
        (fixture / "home" / "kept").write_text("data")
        refused = self.run_tool("seed-device", "../x", "--profile", "small", check=False)
        self.assertEqual(refused.returncode, 2)

        refused = self.run_tool("seed-device", "fixture-device", "--profile", "small", "--epoch", "now", check=False)
        self.assertEqual(refused.returncode, 2)

        self.run_tool("seed-device", "fixture-device", "--profile", "website", "--seed", "3", "--epoch", "1790000000")
        device = fixture / "devices" / "fixture-device"
        self.assertEqual((self.logs / "fixture-workspace").read_text().split(),
                         ["generate", "--profile", "website", "--seed", "3", "--epoch", "1790000000",
                          "--root", str(device)])
        self.assertTrue((device / "home" / ".claude" / "projects" / "p" / "s.jsonl").exists())
        self.assertFalse((device / "home" / "stale").exists())
        self.assertTrue((fixture / "home" / "kept").exists())
        # Saved as the seed, so every later start restores the device's histories.
        self.run_tool("start", "after")
        self.assertTrue((device / "home" / ".claude" / "projects" / "p" / "s.jsonl").exists())
        self.run_tool("stop")

    def test_a_seeded_chat_keeps_the_provider_home_it_recorded(self) -> None:
        # A chat records its provider home's device and inode and refuses to
        # reopen once that directory is replaced, so restoring a seed must
        # keep the directories, not recreate them.
        self.built("after")
        self.built("before")
        self.run_tool("start", "after")
        fixture = self.task / "fixture"
        provider_home = fixture / "home" / ".claude"
        recorded = provider_home.stat()
        (provider_home / "session.jsonl").write_text("seeded\n")
        self.run_tool("stop")
        self.run_tool("save-seed")
        session_file = (provider_home / "session.jsonl").stat().st_ino

        self.run_tool("start", "before")
        (provider_home / "session.jsonl").write_text("changed by before\n")
        (provider_home / "left-by-before").write_text("data")
        self.run_tool("stop")
        result = self.run_tool("start", "after")
        restored = provider_home.stat()
        self.assertEqual((restored.st_dev, restored.st_ino), (recorded.st_dev, recorded.st_ino))
        self.assertEqual((provider_home / "session.jsonl").read_text(), "seeded\n")
        self.assertFalse((provider_home / "left-by-before").exists())
        self.assertNotIn("will not reopen", result.stderr)
        self.run_tool("stop")

        # A transcript keeps its file, which its location records.
        self.assertEqual((provider_home / "session.jsonl").stat().st_ino, session_file)

        # Keep the old directory alive so the replacement cannot reuse its
        # inode. Every start warns until the seed is saved again.
        fixture.rename(self.task / "previous-fixture")
        for _ in range(2):
            result = self.run_tool("start", "before")
            self.assertFalse(os.path.samestat(recorded, provider_home.stat()))
            self.assertIn("the provider home is not the one the seed was saved from", result.stderr)
            self.assertEqual((provider_home / "session.jsonl").read_text(), "seeded\n")
            self.run_tool("stop")
        self.run_tool("save-seed")
        self.assertNotIn("will not reopen", self.run_tool("start", "after").stderr)

    @unittest.skipIf(os.geteuid() == 0, "root bypasses read-only file permissions")
    def test_seed_restores_read_only_files_in_place_without_following_symlinks(self) -> None:
        self.built("after")
        self.run_tool("start", "after")
        fixture = self.task / "fixture"
        provider_home = fixture / "home" / ".claude"
        transcript = provider_home / "session.jsonl"
        git_object = fixture / "project" / ".git" / "objects" / "aa" / ("0" * 38)
        git_object.parent.mkdir(parents=True, exist_ok=True)
        unchanged = fixture / "home" / "unchanged-read-only"
        files = {transcript: 0o400, git_object: 0o444, unchanged: 0o444}
        for path, mode in files.items():
            path.write_text("seeded\n")
            path.chmod(mode)
            os.utime(path, (1_700_000_000, 1_700_000_000))
        outside = self.root / "outside"
        outside.mkdir()
        outside_file = outside / "read-only"
        outside_file.write_text("outside the fixture\n")
        outside_file.chmod(0o444)
        (fixture / "home" / "file-link").symlink_to(outside_file)
        (fixture / "home" / "directory-link").symlink_to(outside, target_is_directory=True)
        recorded = {path: path.stat().st_ino for path in [provider_home, *files]}
        self.run_tool("stop")
        self.run_tool("save-seed")

        transcript.chmod(0o600)
        transcript.write_text("changed transcript\n")
        transcript.chmod(0o400)
        for path in (transcript, git_object):
            # A Git scene can recreate the same object with a different mtime.
            os.utime(path, (1_700_000_120, 1_700_000_120))
        self.run_tool("start", "after")
        self.assertEqual(recorded, {path: path.stat().st_ino for path in recorded})
        for path, mode in files.items():
            self.assertEqual(path.read_text(), "seeded\n")
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), mode)
            self.assertEqual(path.stat().st_mtime_ns, 1_700_000_000_000_000_000)
        self.assertTrue((fixture / "home" / "file-link").is_symlink())
        self.assertTrue((fixture / "home" / "directory-link").is_symlink())
        self.assertEqual(outside_file.read_text(), "outside the fixture\n")
        self.assertEqual(stat.S_IMODE(outside_file.stat().st_mode), 0o444)
        self.run_tool("stop")

        # If the transfer fails, permissions return to their pre-restore mode.
        git_object.chmod(0o400)
        os.utime(git_object, (1_700_000_240, 1_700_000_240))
        write_executable(self.bin / "rsync", "#!/bin/sh\nexit 23\n", self.logs)
        failed = self.run_tool("start", "after", check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("could not restore the seed", failed.stderr)
        self.assertEqual(git_object.stat().st_ino, recorded[git_object])
        self.assertEqual(stat.S_IMODE(git_object.stat().st_mode), 0o400)
        self.assertEqual(stat.S_IMODE(outside_file.stat().st_mode), 0o444)

    def test_a_seed_saved_before_its_home_was_recorded_is_said_not_to_reopen(self) -> None:
        self.built("after")
        self.run_tool("start", "after")
        self.run_tool("stop")
        self.run_tool("save-seed")
        (self.task / "fixture-seed.home").unlink()
        result = self.run_tool("start", "after")
        self.assertIn("chats in the seed will not reopen", result.stderr)

    def fixture_shell(self, script: str, check: bool = True) -> subprocess.CompletedProcess:
        """Runs a command as the app would, in the fixture's environment and project."""
        return self.run_tool("env", "sh", "-c", f'cd "$CAGENTS_EVIDENCE_FIXTURE/project" && {script}',
                             check=check)

    def switch_forge_on(self) -> Path:
        fixture = self.task / "fixture"
        # The fixture provides the directory, as a steps file's touch relies on.
        (fixture / "home" / ".config" / "fixture-forge").touch()
        return fixture

    def test_plain_and_offline_codex_sessions_install_only_the_requested_peer(self) -> None:
        self.built()
        self.run_tool("start", "after")
        fixture = self.task / "fixture"
        self.assertFalse((fixture / "bin" / "codex").exists())
        self.assertNotEqual(self.fixture_shell("command -v codex", check=False).returncode, 0)
        self.run_tool("stop")

        self.run_tool("start", "after", "--codex", "tool-rows")
        # What each peer checks before serving, with no step of the agent's own.
        self.assertEqual(fixture.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.fixture_shell("codex --version").stdout,
                         "codex-cli 0.162.0 (offline tool-rows fixture)\n")
        served = self.fixture_shell(
            'socket="$XDG_RUNTIME_DIR/codex-test.sock"; '
            'codex app-server --listen "unix://$socket" 2>"$XDG_RUNTIME_DIR/codex-test.log" & peer=$!; '
            'for _ in $(seq 600); do [ -S "$socket" ] && break; kill -0 "$peer" 2>/dev/null || break; sleep 0.1; done; '
            'if [ -S "$socket" ]; then echo listening; else cat "$XDG_RUNTIME_DIR/codex-test.log"; fi; '
            'kill "$peer" 2>/dev/null; wait "$peer" 2>/dev/null; :')
        self.assertEqual(served.stdout, "listening\n", served.stderr)
        self.assertTrue((fixture / "home" / ".codex").is_dir())
        self.run_tool("stop")

        # The other peers, and the plain fixture again: each start installs afresh.
        self.run_tool("start", "after", "--codex", "child-errors")
        self.assertIn("child", self.fixture_shell("codex --version").stdout)
        self.run_tool("stop")
        self.run_tool("start", "after", "--codex", "terminal-escape")
        self.assertIn("terminal", self.fixture_shell("codex --version").stdout)
        self.run_tool("stop")
        self.run_tool("start", "after", "--codex", "usage-resets")
        self.assertIn("usage-resets", self.fixture_shell("codex --version").stdout)
        self.assertTrue((fixture / "libexec/codex/usage-reset-fixture.py").is_file())
        self.run_tool("stop")
        self.run_tool("start", "after", "--codex", "permission-review")
        self.assertIn("permission-review", self.fixture_shell("codex --version").stdout)
        self.run_tool("stop")
        self.run_tool("start", "after")
        self.assertFalse((fixture / "bin" / "codex").exists())
        self.assertFalse((fixture / "libexec" / "codex").exists())

    def test_codex_peer_preserves_an_explicit_narrow_viewport(self) -> None:
        self.built()
        self.run_tool("start", "after", "--width", "900", "--height", "800",
                      "--codex", "tool-rows")
        self.assertIn("size=900,800", (self.logs / "kwinrules").read_text())
        self.assertIn("--width 900 --height 800", (self.logs / "kwin").read_text())
        self.assertEqual(self.fixture_shell("codex --version").stdout,
                         "codex-cli 0.162.0 (offline tool-rows fixture)\n")
        self.run_tool("stop")

    def test_an_unknown_codex_peer_is_refused_before_the_lock(self) -> None:
        self.built()
        result = self.run_tool("start", "after", "--codex", "codex", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown Codex peer: codex; use tool-rows, child-errors, terminal-escape, usage-resets or permission-review", result.stderr)
        self.assertTrue(self.lock_is_free(self.native_lock))

    def codex_elf(self, name: str = "real codex") -> Path:
        # false is an ELF that fails if executed. Validation only reads it;
        # these contracts never launch a real provider or compile a binary.
        source = self.root / name
        shutil.copyfile("/usr/bin/false", source)
        source.chmod(0o755)
        return source

    def test_real_codex_is_copied_without_credentials_or_privileged_metadata(self) -> None:
        self.built()
        source = self.codex_elf("codex '$(not-a-command)")
        source.chmod(0o6755)
        os.setxattr(source, "user.cagents-fixture", b"not copied")
        original = source.read_bytes()
        identity = source.stat()
        (source.parent / "auth.json").write_text("invented credential, not fixture data")
        self.run_tool("start", "after", "--width", "900", "--height", "750",
                      "--codex-executable", str(source))
        fixture = self.task / "fixture"
        installed = fixture / "libexec/codex/codex"
        self.assertEqual(installed.read_bytes(), original)
        self.assertEqual(installed.stat().st_mode & 0o7777, 0o755)
        self.assertNotIn("user.cagents-fixture", os.listxattr(installed))
        self.assertNotIn("security.capability", os.listxattr(installed))
        self.assertNotEqual(installed.stat().st_ino, identity.st_ino)
        self.assertEqual(source.stat().st_ino, identity.st_ino)
        self.assertEqual(source.stat().st_mode, identity.st_mode)
        self.assertEqual(source.read_bytes(), original)
        self.assertEqual((fixture / "bin/codex").resolve(), installed)
        self.assertFalse((fixture / "home/.codex/auth.json").exists())
        receipt = json.loads((self.task / "session/codex-executable-installed.json").read_text())
        self.assertEqual(receipt["source_path"], str(source))
        self.assertEqual(receipt["source_identity"]["inode"], identity.st_ino)
        self.assertEqual(receipt["sha256"], hashlib.sha256(original).hexdigest())
        self.assertEqual(receipt["installed_sha256"], receipt["sha256"])
        self.assertEqual(receipt["installed_identity"]["inode"], installed.stat().st_ino)
        self.assertEqual(receipt["installed_identity"]["mode"], 0o755)
        self.assertIn("size=900,750", (self.logs / "kwinrules").read_text())
        inherited = (self.logs / "runner-env").read_text()
        self.assertIn(f"HOME={fixture}/home\n", inherited)
        self.assertNotIn("/must/not/reach/the/fixture", inherited)
        self.run_tool("stop")

        # Neither a named peer nor a plain start inherits the real executable.
        self.run_tool("start", "after", "--codex", "tool-rows")
        self.assertIn("offline tool-rows fixture", self.fixture_shell("codex --version").stdout)
        self.assertFalse((self.task / "session/codex-executable-installed.json").exists())
        self.run_tool("stop")
        self.run_tool("start", "after")
        self.assertFalse((fixture / "bin/codex").exists())
        self.assertFalse((fixture / "libexec/codex").exists())

    def test_real_codex_and_a_named_instance_keep_the_same_private_environment(self) -> None:
        self.built()
        source = self.codex_elf()
        self.run_tool("start", "after", "--instance", "real-codex-review",
                      "--codex-executable", str(source))
        self.assertIn("--instance real-codex-review --in-session", (self.logs / "runner").read_text())
        instance = self.fixture_shell('printf %s "$CAGENTS_DEVELOPMENT_INSTANCE"')
        self.assertEqual(instance.stdout, "real-codex-review")
        installed = self.task / "fixture/libexec/codex/codex"
        self.assertEqual(installed.read_bytes(), source.read_bytes())
        receipt = json.loads((self.task / "session/codex-executable-installed.json").read_text())
        self.assertEqual(receipt["installed_sha256"], hashlib.sha256(source.read_bytes()).hexdigest())
        self.assertEqual((self.task / "fixture/bin/codex").resolve(), installed)
        self.run_tool("stop")

    def test_invalid_real_codex_is_refused_before_waiting_or_spawning(self) -> None:
        self.built()
        non_elf = self.root / "script"
        non_elf.write_text("#!/bin/sh\nexit 0\n")
        non_elf.chmod(0o755)
        not_executable = self.codex_elf("not-executable")
        not_executable.chmod(0o644)
        unreadable = self.codex_elf("unreadable")
        unreadable.chmod(0o111)
        fifo = self.root / "fifo"
        os.mkfifo(fifo)
        cases = [
            ("relative/codex", "absolute path"),
            (str(non_elf), "ELF executable"),
            (str(not_executable), "executable file"),
            (str(self.root), "regular file"),
            (str(fifo), "regular file"),
            (str(self.root / "missing"), "No such file"),
        ]
        if os.geteuid() != 0:
            cases.append((str(unreadable), "Permission denied"))
        with self.native_lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            for source, message in cases:
                with self.subTest(source=source):
                    result = self.run_tool("start", "after", "--wait-lock", "0",
                                           "--codex-executable", source, check=False)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn(message, result.stderr)
                    self.assertNotIn("waiting for the native session", result.stdout)
        self.assertFalse((self.logs / "kwin").exists())

    def test_real_codex_and_an_offline_peer_are_mutually_exclusive(self) -> None:
        self.built()
        source = self.codex_elf()
        for options in (("--codex", "tool-rows", "--codex-executable", str(source)),
                        ("--codex-executable", str(source), "--codex", "tool-rows")):
            with self.subTest(options=options):
                result = self.run_tool("start", "after", *options, check=False)
                self.assertEqual(result.returncode, 2)
                self.assertIn("mutually exclusive", result.stderr)
                self.assertNotIn("waiting for the native session", result.stdout)
        self.assertTrue(self.lock_is_free(self.native_lock))
        self.assertFalse((self.logs / "kwin").exists())

    def test_queued_real_codex_uses_the_validated_snapshot(self) -> None:
        self.built()
        source = self.codex_elf()
        original = source.read_bytes()
        with self.native_lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            child = subprocess.Popen(
                [str(SCRIPT), "start", "after", "--wait-lock", "300",
                 "--codex-executable", str(source)], env=self.env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            self.addCleanup(lambda: child.poll() is not None or child.terminate())
            snapshot = self.task / "session/codex-executable.json"
            self.wait_for(lambda: snapshot.exists() or child.poll() is not None, "the queued snapshot")
            self.assertTrue(snapshot.exists())
            self.assertFalse((self.logs / "kwin").exists())
            source.write_text("original path replaced while queued")
            fcntl.flock(held, fcntl.LOCK_UN)
        stdout, stderr = child.communicate(timeout=HANG_GUARD)
        self.assertEqual(child.returncode, 0, stdout + stderr)
        installed = self.task / "fixture/libexec/codex/codex"
        self.assertEqual(installed.read_bytes(), original)
        receipt = json.loads((self.task / "session/codex-executable-installed.json").read_text())
        self.assertEqual(receipt["installed_sha256"], hashlib.sha256(original).hexdigest())

    @unittest.skipIf(os.geteuid() == 0, "root bypasses owner execute permission")
    def test_real_codex_execute_permission_follows_the_opened_inode(self) -> None:
        denied = self.codex_elf("owner-cannot-execute")
        denied.chmod(0o645)  # Other execute bits do not grant the owner X_OK.
        self.assertFalse(os.access(denied, os.X_OK))
        allowed = self.codex_elf("executable-replacement")
        source = self.root / "selected-codex"
        source.symlink_to(denied)
        snapshot = self.task / "session/codex-executable"
        receipt = self.task / "session/codex-executable.json"
        # Exercise the real copy helper with a deterministic pathname race.
        # Only the symlink changes: the opened target's identity stays fixed.
        copy_code = SCRIPT.read_text().split("copy_codex_executable() {", 1)[1]
        copy_code = copy_code.split("<<'PY'\n", 1)[1].split("\nPY\n}", 1)[0]
        seam = """
from pathlib import Path
import os
import sys
code, source, allowed, destination, receipt = sys.argv[1:]
source, allowed = Path(source), Path(allowed)
real_access = os.access
def replaced_access(path, mode, *args, **kwargs):
    source.unlink()
    source.symlink_to(allowed)
    return real_access(path, mode, *args, **kwargs)
os.access = replaced_access
sys.argv = ["copy", str(source), destination, receipt]
exec(compile(code, "native-evidence copy helper", "exec"))
"""
        result = subprocess.run(
            ["/usr/bin/python3", "-c", seam, copy_code, str(source), str(allowed),
             str(snapshot), str(receipt)], capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("must name an executable file", result.stderr)
        self.assertEqual(source.resolve(), allowed)
        self.assertFalse(snapshot.exists())
        self.assertFalse(receipt.exists())

    def test_a_changed_queued_codex_snapshot_is_refused_before_the_compositor(self) -> None:
        self.built()
        source = self.codex_elf()
        with self.native_lock.open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            child = subprocess.Popen(
                [str(SCRIPT), "start", "after", "--wait-lock", "300",
                 "--codex-executable", str(source)], env=self.env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            self.addCleanup(lambda: child.poll() is not None or child.terminate())
            receipt = self.task / "session/codex-executable.json"
            self.wait_for(lambda: receipt.exists() or child.poll() is not None, "the queued receipt")
            self.assertTrue(receipt.exists())
            snapshot = self.task / "session/codex-executable"
            with snapshot.open("r+b") as changed:
                changed.seek(-1, os.SEEK_END)
                byte = changed.read(1)[0]
                changed.seek(-1, os.SEEK_END)
                changed.write(bytes([byte ^ 1]))
            fcntl.flock(held, fcntl.LOCK_UN)
        stdout, stderr = child.communicate(timeout=HANG_GUARD)
        self.assertNotEqual(child.returncode, 0, stdout + stderr)
        self.assertIn("Codex snapshot changed before installation",
                      (self.task / "logs/session-after.log").read_text())
        self.assertFalse((self.logs / "kwin").exists())
        self.assertFalse((self.task / "fixture/bin/codex").exists())
        self.assertFalse((self.task / "fixture/libexec/codex").exists())

    def test_a_malformed_queued_codex_receipt_cannot_disable_verification(self) -> None:
        self.built()
        source = self.codex_elf()
        for malformed in ({}, [], None,
                          {"snapshot_identity": [], "sha256": "0" * 64},
                          {"snapshot_identity": {}, "sha256": 64},
                          {"snapshot_identity": {}, "sha256": "g" * 64},
                          {"snapshot_identity": {}, "sha256": "0" * 63}):
            with self.subTest(receipt=malformed):
                with self.native_lock.open("a") as held:
                    fcntl.flock(held, fcntl.LOCK_EX)
                    child = subprocess.Popen(
                        [str(SCRIPT), "start", "after", "--wait-lock", "300",
                         "--codex-executable", str(source)], env=self.env,
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE, text=True,
                    )
                    self.addCleanup(lambda: child.poll() is not None or child.terminate())
                    receipt = self.task / "session/codex-executable.json"
                    self.wait_for(lambda: receipt.exists() or child.poll() is not None, "the queued receipt")
                    self.assertTrue(receipt.exists())
                    receipt.write_text(json.dumps(malformed))
                    fcntl.flock(held, fcntl.LOCK_UN)
                try:
                    stdout, stderr = child.communicate(timeout=HANG_GUARD)
                    self.assertNotEqual(child.returncode, 0, stdout + stderr)
                    self.assertIn("Codex snapshot receipt is invalid",
                                  (self.task / "logs/session-after.log").read_text())
                    self.assertFalse((self.logs / "kwin").exists())
                    self.assertFalse((self.task / "fixture/bin/codex").exists())
                    self.assertFalse((self.task / "fixture/libexec/codex").exists())
                finally:
                    self.run_tool("stop", check=False)
                    receipt.unlink(missing_ok=True)
                    (self.task / "logs/session-after.log").unlink(missing_ok=True)

    def test_the_fixture_has_no_forge_or_network_until_switched_on(self) -> None:
        self.built()
        self.run_tool("start", "after")
        for command in ("gh --version", "gh auth status --json hosts",
                        "gh repo view --json nameWithOwner,url"):
            refused = self.fixture_shell(command, check=False)
            self.assertEqual(refused.returncode, 1, command)
            self.assertEqual(refused.stderr, "gh: the fixture has no forge access\n")
        offline = self.fixture_shell("curl -q --url https://avatars.githubusercontent.com/octo", check=False)
        self.assertEqual(offline.returncode, 7)
        self.assertIn("no network access", offline.stderr)
        # A link the app opens is recorded rather than shown in a browser.
        self.fixture_shell("xdg-open https://github.com/octo-org/app/pull/7")
        self.assertEqual(self.fixture_shell('cat "$CAGENTS_EVIDENCE_FIXTURE/state/opened-urls"').stdout,
                         "https://github.com/octo-org/app/pull/7\n")
        # Nor can git: a project's github.com remote is only for the forge to name.
        fetch = self.fixture_shell("git ls-remote https://github.com/octo-org/app", check=False)
        self.assertNotEqual(fetch.returncode, 0)
        self.assertIn("transport 'https' not allowed", fetch.stderr)

        # Read on every call: a step can switch it on in a running session.
        self.switch_forge_on()
        self.assertRegex(self.fixture_shell("gh --version").stdout, r"^gh version \d+\.\d+\.\d+ ")
        hosts = json.loads(self.fixture_shell(
            "gh auth status --active --hostname github.com --json hosts").stdout)
        self.assertEqual(hosts, {"hosts": {"github.com": [{
            "state": "success", "active": True, "host": "github.com", "login": "fixture",
            "tokenSource": "keyring", "scopes": "gist, read:org, repo, workflow", "gitProtocol": "https",
        }]}})
        self.assertEqual(json.loads(self.fixture_shell("gh auth status --json hosts").stdout), hosts)
        # gh reports another host's absence in JSON, and succeeds.
        enterprise = self.fixture_shell("gh auth status --hostname ghe.example.invalid --json hosts")
        self.assertEqual(json.loads(enterprise.stdout), {"hosts": {}})

        selector = "-R github.com/octo-org/app"
        fields = "--json number,title,headRefName"
        for command in (f"gh pr list {selector} --state open --limit 30 {fields}",
                        f"gh pr list {selector} --state all --limit 100 {fields} --head main",
                        f"gh pr list {selector} --author @me --state open --search sort:updated-desc {fields}"):
            self.assertEqual(json.loads(self.fixture_shell(command).stdout), [], command)
        missing = self.fixture_shell(f"gh pr view 7 {selector} {fields}", check=False)
        self.assertEqual(missing.returncode, 1)
        self.assertIn("Could not resolve to a PullRequest with the number of 7.", missing.stderr)

        # The review-request poll, behind the headers --include asks for. Text
        # mode reads gh's CRLF header lines as LF.
        page = self.fixture_shell(
            "gh api graphql --include --hostname github.com "
            "-f 'query=query($owner:String!,$name:String!,$cursor:String){viewer{id login} "
            "repository(owner:$owner,name:$name){pullRequests(first:50,after:$cursor,states:OPEN)"
            "{nodes{number} pageInfo{hasNextPage endCursor}}}}' -f owner=octo-org -f name=app").stdout
        head, body = page.split("\n\n", 1)
        self.assertTrue(head.startswith("HTTP/2.0 200 OK\n"))
        self.assertNotIn("X-Ratelimit-Remaining: 0", head)
        data = json.loads(body)["data"]
        self.assertEqual(data["viewer"]["login"], "fixture")
        self.assertEqual(data["repository"]["pullRequests"],
                         {"nodes": [], "pageInfo": {"hasNextPage": False, "endCursor": None}})
        # The pull request browser and its search find nothing to list.
        browser = json.loads(self.fixture_shell(
            "gh api graphql --hostname github.com -f 'query=query($owner:String!,$name:String!,$cursor:String)"
            "{repository(owner:$owner,name:$name){pullRequests(first:50,after:$cursor,states:OPEN)"
            "{nodes{id} pageInfo{hasNextPage endCursor}}}}' -f owner=octo-org -f name=app").stdout)
        self.assertEqual(browser["data"], {"repository": {"pullRequests": data["repository"]["pullRequests"]}})
        search = json.loads(self.fixture_shell(
            "gh api graphql --hostname github.com -f 'query=query($searchText:String!,$cursor:String)"
            "{search(type:ISSUE,query:$searchText,first:50,after:$cursor){nodes{... on PullRequest{id}} "
            "pageInfo{hasNextPage endCursor}}}' "
            "-f 'searchText=repo:octo-org/app is:pr is:open sort:created-desc \"fix\" in:title'").stdout)
        self.assertEqual(search["data"]["search"]["nodes"], [])
        releases = self.fixture_shell(
            "gh api --hostname github.com --method GET repos/o/r/releases?per_page=100&page=1")
        self.assertEqual(json.loads(releases.stdout), [])
        absent = self.fixture_shell("gh api --include --hostname github.com repos/o/r/compare/a...b",
                                    check=False)
        self.assertEqual(absent.returncode, 1)
        self.assertIn("HTTP/2.0 404 Not Found\n", absent.stdout)
        self.assertEqual(absent.stderr, "gh: Not Found (HTTP 404)\n")
        write = self.fixture_shell("gh pr merge 1 -R github.com/o/r --squash", check=False)
        self.assertEqual(write.returncode, 1)
        self.assertIn("`gh pr merge`", write.stderr)
        dangling = self.fixture_shell("gh pr list --json", check=False)
        self.assertEqual((dangling.returncode, dangling.stderr), (1, "flag needs an argument: --json\n"))

    def test_the_forge_names_the_repository_of_a_github_remote(self) -> None:
        self.built()
        self.run_tool("start", "after")
        self.switch_forge_on()
        view = "gh repo view --json nameWithOwner,url"
        none = self.fixture_shell(view, check=False)
        self.assertEqual((none.returncode, none.stderr), (1, "no git remotes found\n"))
        self.fixture_shell("git remote add origin https://gitlab.example.invalid/octo-org/app.git")
        elsewhere = self.fixture_shell(view, check=False)
        self.assertEqual(elsewhere.returncode, 1)
        self.assertIn("point to a known GitHub host", elsewhere.stderr)

        for url in ("https://github.com/Octo-Org/my.app", "https://github.com/Octo-Org/my.app.git",
                    "git@github.com:Octo-Org/my.app.git", "ssh://git@github.com/Octo-Org/my.app/"):
            self.fixture_shell(f"git remote set-url origin {url}")
            self.assertEqual(json.loads(self.fixture_shell(view).stdout), {
                "nameWithOwner": "Octo-Org/my.app", "url": "https://github.com/Octo-Org/my.app",
            }, url)
        # As gh does, an upstream remote names the base repository over origin.
        self.fixture_shell("git remote add upstream https://github.com/upstream-org/app")
        self.assertEqual(json.loads(self.fixture_shell(view).stdout)["nameWithOwner"], "upstream-org/app")
        # And the remote `gh repo set-default` marked comes before both.
        self.fixture_shell("git config remote.origin.gh-resolved base")
        self.assertEqual(json.loads(self.fixture_shell(view).stdout)["nameWithOwner"], "Octo-Org/my.app")

    def test_the_forge_seeds_owner_avatars_into_the_apps_cache(self) -> None:
        self.built()
        self.run_tool("start", "after", "--instance", "avatar-evidence")
        fixture = self.switch_forge_on()
        seed = fixture / "avatars" / "Octo-Org.image"
        seed.write_bytes(b"\x89PNG\r\n\x1a\nseeded")
        old = time.time() - 30 * 24 * 60 * 60
        os.utime(seed, (old, old))
        self.fixture_shell("git remote add origin https://github.com/Octo-Org/app")
        viewed_from = time.time() - 1
        self.fixture_shell("gh repo view --json nameWithOwner,url")

        # The path avatar.rs reads under the development storage name, owner lower-cased.
        instance = self.fixture_shell('printf %s "$CAGENTS_DEVELOPMENT_INSTANCE"').stdout
        self.assertTrue(instance)
        cached = fixture / "cache" / f"cagents-development-{instance}" / "github-avatars" / "github.com-octo-org.image"
        self.assertEqual(cached.read_bytes(), seed.read_bytes())
        # Under its seven-day freshness, so the app does not try to download it.
        self.assertGreater(cached.stat().st_mtime, viewed_from)

        # A cache it can't write leaves the avatar out, not the repository.
        cached.unlink()
        cached.parent.chmod(0o555)
        try:
            seed.write_bytes(b"\x89PNG\r\n\x1a\nchanged")
            viewed = self.fixture_shell("gh repo view --json nameWithOwner,url")
            self.assertEqual(json.loads(viewed.stdout)["nameWithOwner"], "Octo-Org/app")
            self.assertEqual(viewed.stderr, "")
            self.assertEqual(list(cached.parent.iterdir()), [])
        finally:
            cached.parent.chmod(0o755)

    def test_the_forge_lists_seeded_pull_requests_of_each_repository(self) -> None:
        if shutil.which("jq") is None:
            self.skipTest("jq is not installed")
        self.built()
        self.run_tool("start", "after")
        fixture = self.switch_forge_on()
        pull = {"isDraft": False, "baseRefName": "main", "headRepository": {"name": "app"},
                "headRepositoryOwner": {"login": "octo-org"}, "updatedAt": "2026-11-01T00:00:00Z"}
        (fixture / "home" / ".config" / "fixture-forge-prs.json").write_text(json.dumps([
            {**pull, "number": 7, "title": "Open", "state": "OPEN", "headRefName": "feature",
             "author": {"login": "fixture"}, "url": "https://github.com/octo-org/app/pull/7",
             "fixtureReviewRequests": 2,
             "statusCheckRollup": [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                                    "conclusion": "SUCCESS", "workflowName": "CI"}]},
            {**pull, "number": 8, "title": "Merged", "state": "MERGED", "headRefName": "done",
             "author": {"login": "someone"}, "url": "https://github.com/octo-org/app/pull/8"},
            {**pull, "number": 9, "title": "Elsewhere", "state": "OPEN", "headRefName": "feature",
             "url": "https://github.com/other/app/pull/9"},
        ]))
        selector = "-R github.com/Octo-Org/app"

        def numbers(arguments: str) -> list[int]:
            listed = json.loads(self.fixture_shell(f"gh pr list {selector} {arguments}").stdout)
            return [entry["number"] for entry in listed]

        self.assertEqual(numbers("--state open --json number"), [7])
        self.assertEqual(numbers("--state closed --json number"), [8])
        self.assertEqual(numbers("--state all --json number"), [7, 8])
        self.assertEqual(numbers("--state all --limit 1 --json number"), [7])
        self.assertEqual(numbers("--state all --head done --json number"), [8])
        self.assertEqual(numbers("--state all --author @me --json number"), [7])
        self.assertEqual(numbers("--state=all --head=done --json=number"), [8])
        # The Work board's one document: both searches, the viewer, and each
        # check run's workflow where GraphQL puts it.
        authored = json.loads(self.fixture_shell(
            "gh api graphql --hostname github.com -f 'query=query CagentsAuthoredPullRequests"
            "($open:String!,$all:String!,$openLimit:Int!,$allLimit:Int!){viewer{login}}' "
            "-f 'open=repo:Octo-Org/app is:pr author:@me sort:updated-desc is:open' "
            "-f 'all=repo:Octo-Org/app is:pr author:@me sort:updated-desc' "
            "-F openLimit=50 -F allLimit=100").stdout)["data"]
        self.assertEqual(authored["viewer"], {"login": "fixture"})
        self.assertEqual([node["number"] for node in authored["all"]["nodes"]], [7])
        (opened,) = authored["open"]["nodes"]
        self.assertEqual(opened["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"],
                         [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                           "conclusion": "SUCCESS", "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}}}])
        # The pull request browser lists the open seeds with their check state;
        # the review-request poll sees a seed's request, and its history the
        # two requests that make it re-requested.
        page_query = ("query($owner:String!,$name:String!,$cursor:String){repository(owner:$owner,name:$name)"
                      "{pullRequests(first:50,after:$cursor,states:OPEN){nodes{number} "
                      "pageInfo{hasNextPage endCursor}}}}")
        browser = json.loads(self.fixture_shell(
            f"gh api graphql --hostname github.com -f 'query={page_query}' "
            "-f owner=Octo-Org -f name=app").stdout)["data"]["repository"]["pullRequests"]
        (listed,) = browser["nodes"]
        self.assertEqual((listed["number"], listed["headRepository"]["owner"], "fixtureReviewRequests" in listed),
                         (7, {"login": "octo-org"}, False))
        self.assertEqual(listed["commits"]["nodes"][0]["commit"]["statusCheckRollup"], {"state": "SUCCESS"})
        self.assertEqual(browser["pageInfo"], {"hasNextPage": False, "endCursor": None})
        search_query = ("query($searchText:String!,$cursor:String){search(type:ISSUE,query:$searchText,"
                        "first:50,after:$cursor){nodes{... on PullRequest{number}} pageInfo{hasNextPage endCursor}}}")
        search_scope = "repo:Octo-Org/app is:pr is:open sort:created-desc"

        def search(terms: str, cursor: str = "") -> dict:
            return json.loads(self.fixture_shell(
                f"gh api graphql -f 'query={search_query}' -f 'searchText={search_scope} {terms}' {cursor}"
            ).stdout)["data"]["search"]

        self.assertEqual(search('"open" in:title'), {"nodes": [listed], "pageInfo": browser["pageInfo"]})
        self.assertEqual(search("author:FIXTURE")["nodes"], [listed])
        self.assertEqual(search('"Merged" in:title')["nodes"], [])
        exact_query = ("query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name)"
                       "{pullRequest(number:$number){id number title state isDraft headRefName}}}")
        exact = json.loads(self.fixture_shell(
            f"gh api graphql -f 'query={exact_query}' -f owner=Octo-Org -f name=app -F number=7"
        ).stdout)["data"]["repository"]["pullRequest"]
        self.assertEqual(exact, listed)
        poll = json.loads(self.fixture_shell(
            f"gh api graphql --hostname github.com -f 'query=query CagentsReviewRequests{page_query[5:]}' "
            "-f owner=Octo-Org -f name=app").stdout)["data"]["repository"]["pullRequests"]["nodes"]
        self.assertEqual([(node["number"], node["viewerLatestReviewRequest"]["requestedReviewer"]["__typename"])
                          for node in poll], [(7, "User")])
        self.assertEqual([(node["author"]["login"], node["isDraft"]) for node in poll], [("fixture", False)])
        history = json.loads(self.fixture_shell(
            "gh api graphql --hostname github.com -f 'query=query CagentsReviewRequestHistory"
            "($owner:String!,$name:String!,$number:Int!){viewer{id}}' "
            "-f owner=Octo-Org -f name=app -F number=7").stdout)["data"]["repository"]["pullRequest"]
        self.assertEqual([event["createdAt"] for event in history["timelineItems"]["nodes"]],
                         ["2026-11-01T00:00:00Z", "2026-11-02T00:00:00Z"])
        # On-demand PR status (`cagents gh pr-status`): seeded open and merged
        # PRs answer with their head commit rollup, and a missing PR answers
        # with GitHub's NOT_FOUND GraphQL error.
        pr_status_query = ("query CagentsPrStatus($owner:String!,$name:String!,$number:Int!)"
                           "{rateLimit{cost} repository(owner:$owner,name:$name){pullRequest(number:$number){number}}}")
        status_open = self.fixture_shell(
            f"gh api graphql --include --hostname github.com -f 'query={pr_status_query}' "
            "-f owner=Octo-Org -f name=app -F number=7")
        status_head, status_body = status_open.stdout.split("\n\n", 1)
        self.assertTrue(status_head.startswith("HTTP/2.0 200 OK\n"))
        status_data = json.loads(status_body)["data"]
        self.assertEqual(status_data["rateLimit"], {"cost": 1})
        status_pr = status_data["repository"]["pullRequest"]
        self.assertEqual((status_pr["number"], status_pr["state"], status_pr["isDraft"],
                          status_pr["mergeable"], status_pr["mergeStateStatus"], status_pr["reviewDecision"]),
                         (7, "OPEN", False, "MERGEABLE", "CLEAN", None))
        status_commit = status_pr["commits"]["nodes"][0]["commit"]
        self.assertEqual(status_commit["oid"], status_pr["headRefOid"])
        self.assertEqual(status_commit["statusCheckRollup"]["state"], "SUCCESS")
        self.assertEqual(status_commit["statusCheckRollup"]["contexts"],
                         {"pageInfo": {"hasNextPage": False, "endCursor": None},
                          "nodes": [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                                     "conclusion": "SUCCESS",
                                     "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}}}]})
        status_merged = json.loads(self.fixture_shell(
            f"gh api graphql --hostname github.com -f 'query={pr_status_query}' "
            "-f owner=Octo-Org -f name=app -F number=8").stdout)["data"]["repository"]["pullRequest"]
        self.assertEqual((status_merged["number"], status_merged["state"], status_merged["mergeable"],
                          status_merged["mergeStateStatus"],
                          status_merged["commits"]["nodes"][0]["commit"]["statusCheckRollup"]),
                         (8, "MERGED", "UNKNOWN", "UNKNOWN", None))
        status_missing = self.fixture_shell(
            f"gh api graphql --include --hostname github.com -f 'query={pr_status_query}' "
            "-f owner=Octo-Org -f name=app -F number=99", check=False)
        self.assertEqual(status_missing.returncode, 1)
        self.assertIn("Could not resolve to a PullRequest with the number of 99.", status_missing.stderr)
        _, missing_body = status_missing.stdout.split("\n\n", 1)
        self.assertEqual(json.loads(missing_body)["errors"][0]["type"], "NOT_FOUND")
        # Its probe: the viewer's latest changes, free to ask again while unchanged,
        # dated by the forge's clock as GitHub dates its answers.
        probe = "gh api --include --hostname github.com --method GET " \
            "'repos/Octo-Org/app/issues?creator=fixture&state=all&sort=updated&direction=desc&per_page=20'"
        first = self.fixture_shell(probe)
        head, body = first.stdout.split("\n\n", 1)
        self.assertEqual([(row["number"], row["updated_at"], "pull_request" in row) for row in json.loads(body)],
                         [(7, "2026-11-01T00:00:00Z", True)])
        self.assertRegex(head, r"(?m)^Date: \w{3}, \d{2} \w{3} \d{4} \d{2}:\d{2}:\d{2} GMT$")
        # The sidebar's and review scan's: everyone's, as many as asked for.
        everyone = self.fixture_shell(
            "gh api --hostname github.com --method GET "
            "'repos/Octo-Org/app/issues?state=all&sort=updated&direction=desc&per_page=1'")
        self.assertEqual(len(json.loads(everyone.stdout)), 1)
        (etag,) = re.findall(r"^Etag: (.+)$", head, re.MULTILINE)
        again = self.fixture_shell(f"{probe} -H 'If-None-Match: {etag}'", check=False)
        self.assertEqual((again.returncode, again.stderr), (1, "gh: HTTP 304\n"))
        self.assertTrue(again.stdout.startswith("HTTP/2.0 304 Not Modified\n"))
        # Only the requested fields, as gh prints them.
        self.assertEqual(json.loads(self.fixture_shell(
            f"gh pr view 7 {selector} --json number,headRefName").stdout),
            {"number": 7, "headRefName": "feature"})
        checks = self.fixture_shell(f"gh pr checks 7 {selector} --json name", check=False)
        self.assertEqual((checks.returncode, checks.stderr), (1, "no checks reported on the 'feature' branch\n"))
        self.assertEqual(self.fixture_shell(f"gh pr view 9 {selector} --json number", check=False).returncode, 1)
        # Fifty a page: a 51st open seed is on the second, behind the first's cursor.
        (fixture / "home" / ".config" / "fixture-forge-prs.json").write_text(json.dumps([
            {**pull, "number": number, "title": f"Seed {number}", "state": "OPEN", "headRefName": "feature",
             "url": f"https://github.com/octo-org/app/pull/{number}"} for number in range(1, 52)]))
        first_page = json.loads(self.fixture_shell(
            f"gh api graphql --hostname github.com -f 'query={page_query}' "
            "-f owner=octo-org -f name=app").stdout)["data"]["repository"]["pullRequests"]
        self.assertEqual((len(first_page["nodes"]), first_page["pageInfo"]),
                         (50, {"hasNextPage": True, "endCursor": "50"}))
        second_page = json.loads(self.fixture_shell(
            f"gh api graphql --hostname github.com -f 'query={page_query}' "
            "-f owner=octo-org -f name=app -f cursor=50").stdout)["data"]["repository"]["pullRequests"]
        self.assertEqual(([node["number"] for node in second_page["nodes"]], second_page["pageInfo"]),
                         ([51], {"hasNextPage": False, "endCursor": None}))
        self.assertEqual(search('"Seed" in:title', "-f cursor=50"), second_page)
        outage = fixture / "home" / ".config" / "fixture-forge-browser-first-page-error"
        outage.write_text("gh: GitHub is unavailable\n")
        for args in (f"-f 'query={page_query}' -f owner=Octo-Org -f name=app",
                     f"-f 'query={search_query}' -f 'searchText={search_scope} \"Seed\" in:title'",
                     f"-f 'query={exact_query}' -f owner=Octo-Org -f name=app -F number=7"):
            failed = self.fixture_shell(f"gh api graphql {args}", check=False)
            self.assertEqual((failed.returncode, failed.stderr), (1, "gh: GitHub is unavailable\n"))
        self.assertEqual(search('"Seed" in:title', "-f cursor=50"), second_page)
        during_outage = json.loads(self.fixture_shell(
            f"gh api graphql -f 'query={page_query}' -f owner=Octo-Org -f name=app -f cursor=50"
        ).stdout)["data"]["repository"]["pullRequests"]
        self.assertEqual(during_outage, second_page)
        outage.unlink()
        self.assertEqual(search('"Seed" in:title'), first_page)
        # A malformed seed fails in gh, naming the file, rather than as bad JSON in the app.
        (fixture / "home" / ".config" / "fixture-forge-prs.json").write_text('{"number": 7}')
        malformed = self.fixture_shell(f"gh pr list {selector} --json number", check=False)
        self.assertEqual(malformed.returncode, 1)
        self.assertIn("fixture-forge-prs.json must be a JSON array", malformed.stderr)
        # So does one missing a field the app requires, or with a state gh never prints.
        complete = {**pull, "number": 7, "title": "Open", "state": "OPEN", "headRefName": "feature",
                    "url": "https://github.com/octo-org/app/pull/7"}
        for broken in ({k: v for k, v in complete.items() if k != "title"}, {**complete, "state": "open"},
                       {k: v for k, v in complete.items() if k != "headRepositoryOwner"}):
            (fixture / "home" / ".config" / "fixture-forge-prs.json").write_text(json.dumps([broken]))
            refused = self.fixture_shell(f"gh pr list {selector} --json number", check=False)
            self.assertEqual(refused.returncode, 1, broken)
            self.assertIn("title, state (OPEN, CLOSED or MERGED), headRefName, baseRefName, updatedAt, "
                          "headRepositoryOwner.login and headRepository.name", refused.stderr)

    def test_the_forge_creates_a_pull_request_as_the_app_asks(self) -> None:
        if shutil.which("jq") is None:
            self.skipTest("jq is not installed")
        self.built()
        self.run_tool("start", "after")
        self.switch_forge_on()
        selector = "-R github.com/octo-org/app"
        created = self.fixture_shell(
            f"printf 'Why\\n' | gh pr create {selector} --base main --head feat/x "
            "--title 'Add x' --body-file - --draft")
        self.assertEqual(created.stdout, "https://github.com/octo-org/app/pull/1\n")
        self.assertEqual(json.loads(self.fixture_shell(
            f"gh pr view 1 {selector} --json number,title,body,isDraft,headRefName,state").stdout),
            {"number": 1, "title": "Add x", "body": "Why", "isDraft": True,
             "headRefName": "feat/x", "state": "OPEN"})
        # A branch with an open one is refused, naming it, as gh refuses it.
        again = self.fixture_shell(
            f"gh pr create {selector} --base main --head feat/x --title Again --body-file - </dev/null",
            check=False)
        self.assertEqual(again.returncode, 1)
        self.assertIn("already exists:\nhttps://github.com/octo-org/app/pull/1", again.stderr)
        # gh's short flags, and a reviewer, which the forge doesn't record.
        titled = self.fixture_shell(
            f"gh pr create {selector} -B main -H feat/y -t 'Add y' -r octocat -F - </dev/null")
        self.assertEqual(titled.stdout, "https://github.com/octo-org/app/pull/2\n")
        # The app always names the repository; the forge doesn't guess it.
        unnamed = self.fixture_shell(
            "gh pr create --base main --head feat/z --title Z --body-file - </dev/null", check=False)
        self.assertEqual(unnamed.returncode, 1)
        self.assertIn("only with -R", unnamed.stderr)

    def test_the_forge_answers_late_while_its_delay_is_set(self) -> None:
        self.built()
        self.run_tool("start", "after")
        fixture = self.switch_forge_on()
        delay = fixture / "home" / ".config" / "fixture-forge-delay"
        # Read on every call: a step can slow a running session's GitHub.
        delay.write_text("0.6\n")
        started = time.monotonic()
        self.fixture_shell("gh --version")
        self.assertGreaterEqual(time.monotonic() - started, 0.6)
        delay.write_text("soon\n")
        refused = self.fixture_shell("gh --version", check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn('fixture-forge-delay must hold a number of seconds, such as 3 or 0.5, not "soon"',
                      refused.stderr)
        delay.unlink()
        self.assertEqual(self.fixture_shell("gh --version").returncode, 0)

    def test_a_forgotten_session_releases_the_lock_at_its_limit(self) -> None:
        self.built()
        self.run_tool("start", "after", "--limit", "1", "--startup-timeout", "600")
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertTrue(self.lock_is_free(self.native_lock))
        self.assertIn("none", self.run_tool("status").stdout)

    def test_a_session_left_for_a_while_ends_then(self) -> None:
        self.built()
        refused = self.run_tool("stop", "--after", "5", check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("no session is running", refused.stderr)
        self.run_tool("start", "after", "--startup-timeout", "600")
        for value in ("0", "1801", "soon"):
            self.assertEqual(self.run_tool("stop", "--after", value, check=False).returncode, 2, value)
        self.assertIn("ends by itself in at most 1 s", self.run_tool("stop", "--after", "1").stdout)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertIn("none", self.run_tool("status").stdout)

    def test_a_failed_app_start_reports_and_releases(self) -> None:
        self.built()
        result = self.run_tool("start", "after", check=False, extra={"STUB_APP_FAILS": "1"})
        self.assertEqual(result.returncode, 1)
        self.assertIn("app window did not appear", result.stderr)
        self.wait_for(lambda: self.lock_is_free(self.native_lock), 'self.lock_is_free(self.native_lock)')
        self.assertTrue(self.lock_is_free(self.native_lock))


REMOTE_SCRIPT = REPOSITORY / "scripts" / "native-evidence-remote"

# Stands in for ssh to the build host: a login there starts from its own
# environment, never this shell's, and runs the command its shell is given.
REMOTE_STUBS = {
    "ssh": """
        #!/bin/bash
        printf '%s\\n' "$*" >> "$STUB_LOG/ssh"
        while [ "$#" -gt 0 ]; do
            case $1 in
                -o | -p | -i | -l) shift 2 ;;
                -*) shift ;;
                *) break ;;
            esac
        done
        host=$1
        shift
        [ "$host" = buildhost ] || { echo "ssh: unknown host $host" >&2; exit 255; }
        # The host runs each command under its own sshd, which the host's
        # scripts find as their connection. Without one here they would look
        # further up, and where this suite itself runs over SSH, find that.
        login=("$(dirname -- "$0")/sshd-session" env -i HOME="$STUB_REMOTE_HOME" PATH="$PATH" STUB_LOG="$STUB_LOG"
               GIT_CONFIG_GLOBAL=/dev/null)
        # An rsync server speaks its protocol over this connection until the
        # client hangs up, which it does only once ssh has exited.
        case $1 in
            rsync) exec "${login[@]}" sh -c "$*" ;;
        esac
        # What travels to the host: its arguments, above, and its input.
        tee -a "$STUB_LOG/ssh-input" | "${login[@]}" sh -c "$*"
    """,
    # The connection as the host sees it: the parent of what it runs, never
    # replaced by it, alive while that is and gone once its client is, as an
    # sshd whose client hangs up. What it ran is left running, as there. It
    # passes its client's descriptors straight on rather than relaying them,
    # so the client sees their end only once what it ran ends.
    "sshd-session": """
        #!/usr/bin/python3 -I
        import os
        import select
        import subprocess
        import sys
        client = os.getppid()
        lost = os.pidfd_open(client)
        command = subprocess.Popen(sys.argv[1:])
        ended = os.pidfd_open(command.pid)
        if os.getppid() != client:
            sys.exit(255)
        watch = select.poll()
        watch.register(lost, select.POLLIN)
        watch.register(ended, select.POLLIN)
        ready = {descriptor for descriptor, _ in watch.poll()}
        if ended not in ready:
            sys.exit(255)
        status = command.wait()
        sys.exit(status if status >= 0 else 128 - status)
    """,
    # Only to say where a checkout's builds go, as Cargo would.
    "cargo": """
        #!/bin/bash
        [ "$1" = metadata ] || { echo "cargo: only metadata here" >&2; exit 101; }
        printf '{"target_directory":"%s"}\\n' "${CARGO_TARGET_DIR:-$PWD/target}"
    """,
}

# A checkout's own gate: each build writes a stand-in executable naming the
# checkout's state, and is recorded.
GATE_STUB = """
    #!/bin/bash
    if [ "$1 $2" = "exec --hold" ]; then
        printf '%s\\t%s\\n' "$PWD" "exec --hold" >> "$STUB_LOG/gate"
        shift 2
        exec "$@"
    fi
    printf '%s\\t%s\\n' "$PWD" "$*" >> "$STUB_LOG/gate"
    target=${CARGO_TARGET_DIR:-target}
    mkdir -p "$target/dev-runtime"
    executable=$target/dev-runtime/${*: -1}
    printf '%s %s\\n' "${*: -1}" "$(cat src.rs 2>/dev/null)" > "$executable"
    chmod +x "$executable"
"""

# The build host's native-evidence: records each command and what it ran with.
REMOTE_TOOL = """
    #!/bin/bash
    if [ "$1" = __build-arguments ]; then
        # The real one reads the layout of the checkout it is run in.
        pwd -P > "$STUB_LOG/build-arguments-from"
        printf -- '--profile dev-runtime --bin %s\\n' cagents cagentsd cagents-ui
        exit 0
    fi
    # The arguments and the compiler settings, which a side records.
    record() {
        printf -- '--profile dev-runtime --bin %s\\n' cagents cagentsd cagents-ui
        [ -z "${RUSTFLAGS+x}" ] || printf 'env RUSTFLAGS=%q\\n' "$RUSTFLAGS"
    }
    if [ "$1" = __build-record ]; then
        record
        exit 0
    fi
    [ "$1" = --task ] && task=$2 && shift 2
    calls=$*
    printf '%s\\t%s\\n' "$task" "${calls//$'\\n'/ }" >> "$STUB_LOG/remote-tool"
    env > "$STUB_LOG/remote-env"
    # As the real one: a task directory holds only its own files.
    if [ -d "$task" ] && [ ! -e "$task/.native-evidence" ] && [ -n "$(ls -A "$task")" ]; then
        echo "native-evidence: not a native-evidence task directory, and not empty: $task" >&2
        exit 2
    fi
    mkdir -p "$task/shots"
    : > "$task/.native-evidence"
    case $1 in
        start) printf '%s\\n' "$2" > "$task/side"; echo "session ready: $2"
               printf '%s %s\\n' "$2" "${CAGENTS_EVIDENCE_SLOT_FD:-own}" >> "$STUB_LOG/slots" ;;
        stop) [ ! -e "$task/stop-fails" ] || exit 1
              if [ "${2:-}" = --after ]; then echo "ends by itself within $3 seconds"; exit 0; fi
              rm -f "$task/side"; echo stopped ;;
        # More than one line, written apart, as the real status is: a reader
        # that stops at the first ends it with SIGPIPE.
        status) [ ! -e "$STUB_LOG/status-holds" ] || exec /usr/bin/python3 "$STUB_LOG/hold.py"
                [ -e "$task/side" ] && echo "session: $(cat "$task/side"), pid 1, ready" || echo 'session: none'
                sleep 0.2; echo "native slots: 3 free of 3" ;;
        shot) printf '%s\\n' "$*" > "$task/shot-arguments"
              printf 'webp' > "$task/shots/$(cat "$task/side")-$2.webp"
              printf '%s\\tREV\\n' "$(cat "$task/side")-$2.webp" >> "$task/shots/manifest.tsv"
              mkdir -p "$task/session"
              printf '%s\\n' "$(cat "$task/side")-$2.webp" >> "$task/session/taken" ;;
        build) [ ! -e "$task/build-fails" ] || exit 1
               if [ "$2" = before ] && [ -p "$STUB_LOG/hold-before" ]; then
                   echo 'before build ready'
                   read -r release < "$STUB_LOG/hold-before"
               fi
               printf '%s\\n' "$3" > "$task/built-$2"; ls "$3" > "$task/files-$2"
               mkdir -p "$task/target-$2"
               revision=$(git -C "$3" rev-parse HEAD)
               [ ! -f "$task/wrong-revision" ] || revision=$(cat "$task/wrong-revision")
               printf '%s\\n' "$3" zig cargo "$revision" tree "lane browserless" > "$task/target-$2/evidence-source"
               record > "$task/target-$2/evidence-arguments"
               if [ "${4:-}" = --executables ]; then
                   printf '%s\\n' "$5" > "$task/executables-$2"
                   case $5 in
                       # Another task's build is copied; a staged upload is moved.
                       */target-after/dev-runtime) ;;
                       *) cat "$5"/* > "$task/took-$2"; rm -r "$5" ;;
                   esac
               fi ;;
        cli) printf '%s\\n' "$*" > "$task/cli" ;;
        # The real one holds the slot on a descriptor its sessions share.
        with-slot) shift; [ "$1" != --wait-lock ] || shift 2
                   exec 40>> "$task/slot"
                   CAGENTS_EVIDENCE_SLOT_FD=40 exec "$@" ;;
        drive) mkdir -p "$task/session"
               case "$*" in *missing*) echo "${*:2}" > "$task/session/failed-drive"
                   echo "no control named ${*:3}" >&2; exit 1 ;; esac ;;
    esac
"""


class RemoteEvidence(unittest.TestCase):
    def setUp(self) -> None:
        # Remote task names also obey the native runner's socket path limit.
        self.root = Path(tempfile.mkdtemp(prefix="ner-", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.logs = self.root / "logs"
        self.logs.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name, body in REMOTE_STUBS.items():
            write_executable(self.bin / name, body, self.logs)
        self.remote_home = self.root / "remote-home"
        self.remote_home.mkdir()
        self.task = self.root / "local" / "mytask"
        self.env = {
            "PATH": os.pathsep.join([str(self.bin), os.environ["PATH"]]),
            "HOME": str(self.root / "home"),
            "STUB_LOG": str(self.logs),
            "STUB_REMOTE_HOME": str(self.remote_home),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            # As in a cagents session: none of it may reach the host.
            "CAGENTS_AGENT_AUTHORITY": "inherited-token",
        }
        self.remote_repository = self.repository("remote-repo", {"README": "remote\n"})
        self.tool = self.repository("tool", {"scripts/native-evidence": REMOTE_TOOL}, executable=True)
        self.env.update({
            "CAGENTS_EVIDENCE_REMOTE_REPOSITORY": str(self.remote_repository),
            "CAGENTS_EVIDENCE_REMOTE_TOOL": str(self.tool),
            "CAGENTS_BUILD_LOCAL_SYNC_LOCK": str(self.root / "sync.lock"),
            "CAGENTS_BUILD_LOCAL_SYNC_SLOTS": "1",
            "TMPDIR": str(self.root),
        })

    def git(self, path: Path, *args: str) -> str:
        return subprocess.run(
            ["git", "-C", str(path), "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
            check=True, env=self.env, capture_output=True, text=True,
        ).stdout.strip()

    def checkout(self, name: str, files: dict[str, str]) -> Path:
        """A checkout whose gate builds stand-in executables in its target,
        as `mise run dev` would build the real ones."""
        path = self.repository(name, {**files, "scripts/cargo-gate": GATE_STUB}, executable=True)
        (path / ".git/info/exclude").write_text("target/\n")
        return path

    def repository(self, name: str, files: dict[str, str], executable: bool = False) -> Path:
        path = self.root / name
        for relative, body in files.items():
            file = path / relative
            file.parent.mkdir(parents=True, exist_ok=True)
            if executable:
                write_executable(file, body, self.logs)
            else:
                file.write_text(body)
        subprocess.run(["git", "init", "-q", "--initial-branch=main", str(path)], check=True, env=self.env)
        self.git(path, "add", ".")
        self.git(path, "commit", "-qm", name)
        return path

    def run_tool(self, *args: str, check: bool = True, via: Path = SCRIPT,
                 remote: bool = True, extra=None, cwd=None) -> subprocess.CompletedProcess:
        prefix = ["--remote", "buildhost"] if remote else []
        result = subprocess.run(
            [str(via), *prefix, "--task", str(self.task), *args],
            env={**self.env, **(extra or {})}, stdin=subprocess.DEVNULL, cwd=cwd,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        if check and result.returncode:
            self.fail(f"{args} exited {result.returncode}:\n{result.stdout}\n{result.stderr}")
        return result

    @property
    def remote_task(self) -> Path:
        return self.remote_home / ".local" / "state" / "cev" / "mytask"

    def tool_calls(self) -> list[str]:
        return [line.split("\t", 1)[1] for line in (self.logs / "remote-tool").read_text().splitlines()]

    def test_a_hosted_shell_is_pointed_at_the_remote_route(self) -> None:
        result = self.run_tool("status", check=False, remote=False)
        self.assertEqual(result.returncode, 77)
        self.assertIn("--remote fw16", result.stderr)

    def test_a_task_inside_a_checkout_is_refused_before_anything_is_made(self) -> None:
        checkout = self.repository("work", {"README": "work\n"})
        for via in (SCRIPT, REMOTE_SCRIPT):
            with self.subTest(via=via.name):
                # A relative --task, given in the checkout's root.
                self.task = Path("evidence")
                result = self.run_tool("fetch", check=False, via=via, cwd=checkout)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(f"outside Git ancestry; found {checkout / '.git'}", result.stderr)
                self.assertFalse((checkout / "evidence").exists())
                self.assertFalse((self.logs / "ssh").exists())

    def test_where_names_the_task_on_the_host(self) -> None:
        result = self.run_tool("where")
        self.assertIn(f"task:     {self.remote_task}", result.stdout)

    def test_an_unknown_command_is_refused_before_anything_is_made(self) -> None:
        for via in (SCRIPT, REMOTE_SCRIPT):
            with self.subTest(via=via.name):
                result = self.run_tool("shoot", "channel-prs", check=False, via=via)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("Usage:", result.stderr)
                self.assertFalse(self.task.exists())
                self.assertFalse(self.task.parent.exists())
                self.assertFalse((self.logs / "ssh").exists())

    def test_a_hosted_shell_runs_it_on_the_host_without_its_authority(self) -> None:
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        self.run_tool("build", "after", str(checkout))
        environment = (self.logs / "remote-env").read_text()
        self.assertNotIn("CAGENTS_AGENT_AUTHORITY", environment)
        # Nor does anything sent carry it, which the stub's clean login
        # would otherwise hide.
        for sent in ("ssh", "ssh-input"):
            data = (self.logs / sent).read_bytes()
            self.assertNotIn(b"inherited-token", data, sent)
            self.assertNotIn(b"CAGENTS_AGENT_AUTHORITY", data, sent)
        self.assertNotIn("inherited-token", environment)
        built = (self.remote_task / "built-after").read_text().strip()
        self.assertEqual(built, str(self.remote_repository / ".worktrees" / "cev-mytask-after"))
        self.assertEqual(self.git(Path(built), "rev-parse", "HEAD"), self.git(checkout, "rev-parse", "HEAD"))
        # The host's login shell may not be Bash: every script travels on its
        # input. Git and rsync start their own servers, which take only words.
        commands = {line.split(" buildhost ", 1)[-1] for line in (self.logs / "ssh").read_text().splitlines()
                    if "receive-pack" not in line and " buildhost rsync --server " not in line}
        self.assertEqual(commands, {"bash -s"})
        # The host ends a connection's work when that connection's sshd goes,
        # which a user's multiplexing master would outlive.
        for invocation in (self.logs / "ssh").read_text().splitlines():
            self.assertIn("-o ControlMaster=no -o ControlPath=none", invocation)
            self.assertIn("-o ServerAliveInterval=15 -o ServerAliveCountMax=4", invocation)

    def test_cancelling_the_wrapper_alone_ends_and_reaps_each_connection(self) -> None:
        checkout = self.checkout("after", {"src.rs": "old\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        (self.logs / "block-ssh.py").write_text(textwrap.dedent("""\
            import os
            import signal
            import sys
            from pathlib import Path
            root = Path(os.environ["STUB_LOG"])
            def stop(number, _frame):
                (root / "ssh-signal").write_text(str(number))
                sys.exit(128 + number)
            for number in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
                signal.signal(number, stop)
            # Publish readiness only after the PID can be read in full.
            ready = root / "ssh-pid.ready"
            ready.write_text(str(os.getpid()))
            ready.replace(root / "ssh-pid")
            signal.pause()
        """))
        # Each connection the wrapper makes, held open where it is made, the
        # host's side of it left to the stand-in sshd and its lifetime watcher.
        intercept = """
        if { [ "${STUB_SSH_STAGE:-}" = transport ] && [[ $* = *git-receive-pack* ]]; } ||
            { [ "${STUB_SSH_STAGE:-}" = rsync ] && [[ $* = "rsync --server "* ]]; }; then
            exec "$STUB_PYTHON" "$STUB_LOG/block-ssh.py"
        fi
        if [ "$*" = "bash -s" ] && [ -n "${STUB_SSH_STAGE:-}" ]; then
            script=$(cat)
            block=false
            case $STUB_SSH_STAGE in
                claim) [[ $script = *'claim=true'* ]] && block=true ;;
                tool) [[ $script = *'worktree add'* && $script = *'remote_main tool '* ]] && block=true ;;
                upload) [[ $script = *'Made a task first'* ]] && block=true ;;
                checkout) [[ $script = *'worktree add'* && $script = *'remote_main before '* ]] && block=true ;;
                build | stopped | stopped-wrapper) [[ $script = *'remote_main build before '* ]] && block=true ;;
                status) [[ $script = *'remote_main status'* ]] && block=true ;;
            esac
            if $block; then exec "$STUB_PYTHON" "$STUB_LOG/block-ssh.py"; fi
            exec 0<<<"$script"
        fi
        """
        # Before the stand-in host serves rsync, and then before it runs a script.
        ssh = REMOTE_STUBS["ssh"].replace(
            "        login=(", textwrap.indent(textwrap.dedent(intercept), "        ") + "\n        login=(", 1)
        self.assertNotEqual(ssh, REMOTE_STUBS["ssh"])
        write_executable(self.bin / "ssh", ssh, self.logs)

        def state(pid: int) -> str:
            return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0]

        # The checkout's own gate, building locally, holds on too.
        gate = (checkout / "scripts/cargo-gate").read_text().replace(
            "#!/bin/bash\n", '#!/bin/bash\n[ "${STUB_SSH_STAGE:-}" != local-build ] || [ "$1" = exec ] || '
            'exec "$STUB_PYTHON" "$STUB_LOG/block-ssh.py"\n', 1)
        self.assertIn("local-build", gate)
        write_executable(checkout / "scripts/cargo-gate", gate, self.logs)
        stages = ("claim", "tool", "transport", "local-build", "upload", "rsync", "checkout", "build",
                  "status", "stopped", "stopped-wrapper")
        for stage in stages:
            for number in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
                with self.subTest(stage=stage, signal=number):
                    pid_file = self.logs / "ssh-pid"
                    signal_file = self.logs / "ssh-signal"
                    pid_file.unlink(missing_ok=True)
                    signal_file.unlink(missing_ok=True)
                    arguments = ["build", "before", str(checkout)]
                    if stage == "status":
                        arguments = ["shot", "home"]
                    elif stage in ("checkout", "build", "stopped", "stopped-wrapper"):
                        # These holds address a host build. Use the route that
                        # builds there without staging local executables first.
                        arguments.append("--integrated")
                    with (self.logs / "cancel-output").open("w") as output:
                        process = subprocess.Popen(
                            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), *arguments],
                            env={**self.env, "STUB_SSH_STAGE": stage, "STUB_PYTHON": sys.executable},
                            stdin=subprocess.DEVNULL,
                            stdout=output, stderr=output, start_new_session=True,
                        )
                    child = None
                    try:
                        deadline = time.monotonic() + HANG_GUARD
                        while not pid_file.exists() and process.poll() is None and time.monotonic() < deadline:
                            time.sleep(0.02)
                        self.assertTrue(pid_file.exists(), (self.logs / "cancel-output").read_text())
                        child = int(pid_file.read_text())
                        if stage.startswith("stopped"):
                            # A stopped connection, or a stopped wrapper shell
                            # under the supervisor, still ends.
                            stopped = child
                            if stage == "stopped-wrapper":
                                shells = Path(f"/proc/{process.pid}/task/{process.pid}/children").read_text().split()
                                self.assertEqual(len(shells), 1)
                                stopped = int(shells[0])
                            os.kill(stopped, signal.SIGSTOP)
                            deadline = time.monotonic() + HANG_GUARD
                            while state(stopped) != "T" and time.monotonic() < deadline:
                                time.sleep(0.01)
                            self.assertEqual(state(stopped), "T")
                        # The wrapper alone, as a worker cancelling its own tool
                        # does; never its caller's process group.
                        process.send_signal(number)
                        # Dying by the signal, so a calling shell stops as it would.
                        self.assertEqual(process.wait(timeout=HANG_GUARD), -number,
                                         (self.logs / "cancel-output").read_text())
                        self.assertFalse(Path(f"/proc/{child}").exists(), "the connection outlived the wrapper")
                        # rsync ends its own connection, with a signal of its choosing.
                        if stage != "rsync":
                            self.assertEqual(signal_file.read_text(), str(signal.SIGTERM))
                        child = None
                    finally:
                        if child is not None:
                            try:
                                os.kill(child, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        if process.poll() is None:
                            # Let the supervisor drain its connections even if
                            # an assertion failed before the PID was captured.
                            process.terminate()
                            try:
                                process.wait(timeout=HANG_GUARD)
                            except subprocess.TimeoutExpired:
                                process.kill()
                        process.wait(timeout=HANG_GUARD)

    def test_a_lost_connection_ends_what_it_started_on_the_host(self) -> None:
        # What the host runs for a connection, holding until a signal ends it,
        # and naming who sent that.
        (self.logs / "hold.py").write_text(textwrap.dedent("""\
            import os
            import signal
            from pathlib import Path
            root = Path(os.environ["STUB_LOG"])

            def publish(name, pid):
                receipt = root / name
                pending = receipt.with_suffix(".pending")
                pending.write_text(str(pid))
                pending.replace(receipt)

            signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})
            publish("held", os.getpid())
            sent = signal.sigwaitinfo({signal.SIGTERM})
            publish("held-ended", sent.si_pid)
            raise SystemExit(128 + signal.SIGTERM)
        """))
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        ssh_input = self.logs / "ssh-input"
        received = ssh_input.stat().st_size
        self.run_tool("status")
        script = ssh_input.read_bytes()[received:]
        (self.logs / "status-holds").touch()
        # Exercise the exact host script independently of client-side
        # supervision. The stand-in host shares the test's machine, so it
        # would otherwise be a descendant the client supervisor can kill.
        with (self.logs / "lost-output").open("w") as output:
            process = subprocess.Popen(
                [str(self.bin / "ssh"), "buildhost", "bash", "-s"],
                env=self.env, stdin=subprocess.PIPE, stdout=output, stderr=output, start_new_session=True,
            )
            with process.stdin:
                process.stdin.write(script)

        def wait_for(observe):
            deadline = time.monotonic() + HANG_GUARD
            while True:
                observed = observe()
                if observed or time.monotonic() >= deadline:
                    return observed
                time.sleep(0.02)

        held = None
        try:
            wait_for(lambda: (self.logs / "held").exists() or process.poll() is not None)
            self.assertTrue((self.logs / "held").exists(), (self.logs / "lost-output").read_text())
            held = int((self.logs / "held").read_text())

            def parent(pid: int) -> int:
                return int(Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[1])

            # The host script started its work in a process group of its own,
            # and beside it the watcher: the child pausing in a `sleep`. Until
            # then its other children may be its search for the connection.
            main = os.getpgid(held)
            host = parent(main)

            def children(pid: int) -> set[int]:
                try:
                    return set(map(int, Path(f"/proc/{pid}/task/{pid}/children").read_text().split()))
                except (FileNotFoundError, ProcessLookupError):
                    return set()

            def comm(pid: int) -> str:
                try:
                    return Path(f"/proc/{pid}/comm").read_text().strip()
                except (FileNotFoundError, ProcessLookupError):
                    return ""

            def watchers() -> list[int]:
                return [pid for pid in children(host) - {main}
                        if any(comm(nap) == "sleep" for nap in children(pid))]

            observed_watchers = wait_for(watchers)
            self.assertEqual(len(observed_watchers), 1, children(host))
            (watcher,) = observed_watchers
            # The connection is the stand-in sshd above it; its client, the
            # ssh this machine runs, goes as if the network had.
            connection = host
            while Path(f"/proc/{connection}/comm").read_text().strip() != "sshd-session":
                connection = parent(connection)
                self.assertGreater(connection, 1, "no stand-in sshd above the host's work")
            self.assertEqual(parent(connection), process.pid)
            connection_exit = os.pidfd_open(connection)
            try:
                watch = select.poll()
                watch.register(connection_exit, select.POLLIN)
                process.kill()
                self.assertNotEqual(process.wait(timeout=HANG_GUARD), 0)
                wait_for(lambda: (self.logs / "held-ended").exists())
                self.assertTrue((self.logs / "held-ended").exists(), "the host's work outlived its connection")
                # The recorded signal came from the watcher after the connection ended.
                self.assertEqual(int((self.logs / "held-ended").read_text()), watcher)
                self.assertTrue(watch.poll(0), "the watched connection did not exit")
            finally:
                os.close(connection_exit)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=HANG_GUARD)
            if held is not None and not (self.logs / "held-ended").exists():
                try:
                    os.kill(held, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_a_signal_its_caller_ignores_ends_nothing(self) -> None:
        # As under `nohup … &`, which a long pair or build is run with.
        checkout = self.checkout("after", {"src.rs": "old\n"})
        self.run_tool("build", "after", str(checkout))
        (self.logs / "block-ssh.py").write_text(textwrap.dedent("""\
            import os
            import signal
            from pathlib import Path
            root = Path(os.environ["STUB_LOG"])
            (root / "ssh-pid").write_text(str(os.getpid()))
            signal.pause()
        """))
        ssh = REMOTE_STUBS["ssh"].replace("        login=(", textwrap.indent(textwrap.dedent("""
            if [ "$*" = "bash -s" ] && [[ $(tee "$STUB_LOG/script") = *'remote_main build before '* ]]; then
                exec "$STUB_PYTHON" "$STUB_LOG/block-ssh.py"
            fi
            [ "$*" != "bash -s" ] || exec 0<"$STUB_LOG/script"
        """), "        ") + "\n        login=(", 1)
        write_executable(self.bin / "ssh", ssh, self.logs)
        process = subprocess.Popen(
            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), "build", "before", str(checkout)],
            env={**self.env, "STUB_PYTHON": sys.executable}, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
            preexec_fn=lambda: signal.signal(signal.SIGHUP, signal.SIG_IGN),
        )
        pid_file = self.logs / "ssh-pid"
        try:
            deadline = time.monotonic() + HANG_GUARD
            while not pid_file.exists() and process.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            child = int(pid_file.read_text())
            process.send_signal(signal.SIGHUP)
            time.sleep(0.5)
            self.assertIsNone(process.poll())
            # The connection keeps the ignore it inherited.
            ignored = next(int(line.split()[1], 16) for line in Path(f"/proc/{child}/status").read_text().splitlines()
                           if line.startswith("SigIgn:"))
            self.assertTrue(ignored & (1 << (signal.SIGHUP - 1)))
            process.terminate()
            self.assertEqual(process.wait(timeout=HANG_GUARD), -signal.SIGTERM)
            self.assertFalse(Path(f"/proc/{child}").exists())
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=HANG_GUARD)

    def test_a_failed_connection_keeps_its_exit_status(self) -> None:
        write_executable(self.bin / "ssh", "#!/bin/sh\nexit 37\n", self.logs)
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 37)

    def test_a_wedged_upload_is_reaped_before_its_one_retry(self) -> None:
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        intercept = """
            if [[ "$*" = *git-receive-pack* ]] && [ ! -e "$STUB_LOG/proxy-pid" ]; then
                # A different process cannot take the only local slot while Git uploads.
                if flock -xn "$CAGENTS_BUILD_LOCAL_SYNC_LOCK.0" true; then exit 23; fi
                sleep 600 &
                printf '%s\\n' "$!" > "$STUB_LOG/proxy-pid"
                wait
            fi
            if [ "$*" = "bash -s" ]; then
                script=$(cat)
                # The upload's slot is free again while the host does the build.
                if [[ $script = *'remote_main build after '* ]]; then
                    flock -xn "$CAGENTS_BUILD_LOCAL_SYNC_LOCK.0" true || exit 24
                fi
                exec 0<<<"$script"
            fi
        """
        ssh = REMOTE_STUBS["ssh"].replace(
            "        login=(", textwrap.indent(textwrap.dedent(intercept), "        ") + "\n        login=(", 1)
        write_executable(self.bin / "ssh", ssh, self.logs)
        # Every transfer gets this deadline, so it leaves the retry room on a
        # busy machine.
        result = self.run_tool("build", "after", str(checkout),
                               extra={"CAGENTS_BUILD_TRANSPORT_TIMEOUT_SECONDS": "10"})
        self.assertIn("transport deadline expired", result.stderr)
        self.assertEqual(result.stderr.count("source upload failed (status 124), retrying once"), 1)
        proxy = int((self.logs / "proxy-pid").read_text())
        self.assertFalse(Path(f"/proc/{proxy}").exists(), "timed-out transfer left its proxy alive")
        pushes = [line for line in (self.logs / "ssh").read_text().splitlines() if "git-receive-pack" in line]
        self.assertEqual(len(pushes), 3)  # The tool push, its retry, then the side push.
        self.assertIn("build after ", "\n".join(self.tool_calls()))

    def test_a_failed_status_retry_has_no_partial_answer(self) -> None:
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        self.run_tool("build", "after", str(checkout))
        intercept = """
            if [ "$*" = "bash -s" ] && [ ! -e "$STUB_LOG/partial-status" ]; then
                touch "$STUB_LOG/partial-status"
                sleep 600 </dev/null >/dev/null 2>&1 &
                printf '%s\n' "$!" > "$STUB_LOG/status-proxy"
                echo 'partial response'
                exit 255
            fi
        """
        ssh = REMOTE_STUBS["ssh"].replace(
            "        login=(", textwrap.indent(textwrap.dedent(intercept), "        ") + "\n        login=(", 1)
        write_executable(self.bin / "ssh", ssh, self.logs)
        result = self.run_tool("status")
        self.assertIn("status request failed (status 255), retrying once", result.stderr)
        self.assertNotIn("partial response", result.stdout)
        self.assertIn("session: none", result.stdout)
        proxy = int((self.logs / "status-proxy").read_text())
        self.assertFalse(Path(f"/proc/{proxy}").exists(), "failed SSH left its proxy alive")

    def test_invoking_shell_death_reaps_the_connection_and_its_proxy(self) -> None:
        pids_file = self.logs / "transport-pids"
        write_executable(self.bin / "ssh", """
            #!/bin/bash
            sleep 600 &
            printf '%s %s\\n' "$$" "$!" > "$STUB_LOG/transport-pids"
            wait
        """, self.logs)
        parent = subprocess.Popen(
            ["/bin/bash", "-c", '"$@" & wait', "native-evidence-caller",
             str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), "status"],
            env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        pids, processes = [], []
        try:
            deadline = time.monotonic() + HANG_GUARD
            while not pids and parent.poll() is None and time.monotonic() < deadline:
                if pids_file.exists():
                    pids = pids_file.read_text().split()
                if not pids:
                    time.sleep(0.02)
            self.assertEqual(len(pids), 2, "the connection never reached its proxy")
            for pid in pids:
                processes.append(os.pidfd_open(int(pid)))
            parent.kill()
            parent.wait(timeout=HANG_GUARD)
            deadline = time.monotonic() + HANG_GUARD
            while any(Path(f"/proc/{pid}").exists() for pid in pids) and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertFalse(any(Path(f"/proc/{pid}").exists() for pid in pids))
        finally:
            if parent.poll() is None:
                parent.kill()
                parent.wait(timeout=HANG_GUARD)
            for process in processes:
                try:
                    signal.pidfd_send_signal(process, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                finally:
                    os.close(process)

    def test_a_checkout_builds_through_its_own_gate_and_sends_what_it_built(self) -> None:
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        (checkout / "src.rs").write_text("fn main() { edited(); }\n")
        # From anywhere: what to build depends on the checkout's layout.
        self.run_tool("build", "after", str(checkout), cwd=self.root)
        self.assertEqual((self.logs / "build-arguments-from").read_text().strip(),
                         str(checkout.resolve()))
        gate = [line.split("\t") for line in (self.logs / "gate").read_text().splitlines()]
        self.assertEqual({directory for directory, _ in gate}, {str(checkout)})
        # In one slot, held for the three, as the tool says to build them.
        self.assertEqual([arguments for _, arguments in gate], [
            "exec --hold",
            *(f"build --message-format=json --profile dev-runtime --bin {name}" for name in ("cagents", "cagentsd", "cagents-ui")),
        ])
        # The host takes the executables built here, of the edited files, and
        # what they were built with.
        upload = Path((self.remote_task / "executables-after").read_text().strip())
        self.assertEqual(upload.parent, self.remote_task)
        self.assertTrue(upload.name.startswith("upload-after."), upload)
        took = (self.remote_task / "took-after").read_text()
        self.assertEqual(took.count("fn main() { edited(); }"), 3)
        self.assertIn("--profile dev-runtime --bin cagents-ui", took)
        # Nor does the checkout keep anything it did not have.
        self.assertEqual(self.git(checkout, "status", "--porcelain"), "M src.rs")

    def test_builds_are_taken_from_where_cargo_puts_them(self) -> None:
        checkout = self.checkout("after", {"src.rs": "moved\n"})
        elsewhere = self.root / "elsewhere"
        self.run_tool("build", "after", str(checkout), extra={"CARGO_TARGET_DIR": str(elsewhere)})
        self.assertEqual((self.remote_task / "took-after").read_text().count("moved"), 3)
        self.assertFalse((checkout / "target").exists())

    def test_what_was_sent_for_a_failed_build_does_not_stay(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        first_upload = (self.remote_task / "executables-after").read_text().strip()
        # Changed, so it is sent again rather than found already built.
        (checkout / "src.rs").write_text("changed\n")
        (self.remote_task / "build-fails").touch()
        result = self.run_tool("build", "after", str(checkout), check=False)
        self.assertNotEqual(result.returncode, 0)
        command = [call for call in self.tool_calls() if call.startswith("build after ")][-1]
        _, upload = command.split(" --executables ")
        self.assertTrue(upload.startswith(f"{self.remote_task}/upload-after."), command)
        self.assertNotEqual(upload, first_upload)
        self.assertFalse(Path(upload).exists(), result.stderr)

    def test_an_in_flight_build_excludes_other_task_operations_until_it_records_its_source(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        hold = self.logs / "hold-before"
        os.mkfifo(hold)
        with os.fdopen(os.open(hold, os.O_RDWR), "w") as release, subprocess.Popen(
            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), "build", "before", str(before)],
            env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        ) as build:
            try:
                self.assertTrue(select.select([build.stdout], [], [], HANG_GUARD)[0])
                self.assertEqual(build.stdout.readline().strip(), "before build ready")
                calls = (self.logs / "ssh").read_text()
                for command in (("build", "after", str(after)), ("start", "before"), ("clean",)):
                    result = self.run_tool(*command, check=False)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn("another build, pair, start or clean is using", result.stderr)
                self.assertEqual((self.logs / "ssh").read_text(), calls)
                self.assertFalse((self.task / "sources.tsv").exists())
            finally:
                release.write("continue\n")
                release.flush()
                try:
                    stdout, stderr = build.communicate(timeout=HANG_GUARD)
                except subprocess.TimeoutExpired:
                    build.terminate()
                    raise
        self.assertEqual(build.returncode, 0, stdout + stderr)
        self.run_tool("build", "after", str(after))
        self.assertEqual(
            {row.split("\t")[0]: row.split("\t")[3] for row in (self.task / "sources.tsv").read_text().splitlines()},
            {"before": self.git(before, "rev-parse", "HEAD"), "after": self.git(after, "rev-parse", "HEAD")},
        )

    def test_a_wrong_host_revision_is_neither_recorded_nor_started(self) -> None:
        first = self.checkout("first", {"src.rs": "old\n"})
        second = self.checkout("second", {"src.rs": "new\n"})
        self.run_tool("build", "after", str(first))
        sources = (self.task / "sources.tsv").read_text()
        first_revision = self.git(first, "rev-parse", "HEAD")
        second_revision = self.git(second, "rev-parse", "HEAD")
        bad_receipt = self.remote_task / "wrong-revision"
        bad_receipt.write_text(self.git(self.tool, "rev-parse", "HEAD") + "\n")
        build = self.run_tool("build", "after", str(second), check=False)
        self.assertEqual(build.returncode, 1, build.stderr)
        self.assertIn(f"expected {second_revision}. Run build after again.", build.stderr)
        self.assertEqual((self.task / "sources.tsv").read_text(), sources)

        start = self.run_tool("start", "after", check=False)
        self.assertEqual(start.returncode, 1, start.stderr)
        self.assertIn(f"expected {first_revision}. Run build after again.", start.stderr)
        self.assertNotIn("start after", self.tool_calls())
        bad_receipt.unlink()
        self.run_tool("build", "after", str(second))
        self.run_tool("start", "after")

    def test_a_retry_leaves_a_task_with_an_active_host_lock_alone(self) -> None:
        checkout = self.checkout("before", {"src.rs": "old\n"})
        self.run_tool("build", "before", str(checkout))
        remote_lock = self.remote_home / ".local/state/cev-locks/mytask"
        calls = self.tool_calls()
        with remote_lock.open("r+") as active_host:
            fcntl.flock(active_host, fcntl.LOCK_EX)
            for command in (("build", "after", str(checkout)), ("start", "before"), ("clean",)):
                result = self.run_tool(*command, check=False)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("task mytask is still in use on the host", result.stderr)
        self.assertEqual(self.tool_calls(), calls)
        self.run_tool("start", "before")

    def test_a_main_commit_the_host_has_built_is_not_built_again(self) -> None:
        checkout = self.checkout("before", {"src.rs": "fn main() {}\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        prebuilt = self.remote_home / ".local/state/cagents-main-sentinel/builds" / head
        prebuilt.mkdir(parents=True)
        (prebuilt / "arguments").write_text("as native-evidence builds\n")
        self.run_tool("build", "before", str(checkout))
        self.assertFalse((self.logs / "gate").exists())
        self.assertFalse((self.remote_task / "executables-before").exists())
        self.assertEqual((self.remote_task / "built-before").read_text().strip(),
                         str(self.remote_repository / ".worktrees" / "cev-mytask-before"))

    def test_a_main_commit_built_with_other_compiler_settings_is_built_here(self) -> None:
        checkout = self.checkout("before", {"src.rs": "fn main() {}\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        prebuilt = self.remote_home / ".local/state/cagents-main-sentinel/builds" / head
        prebuilt.mkdir(parents=True)
        (prebuilt / "arguments").write_text("as native-evidence builds\n")
        self.run_tool("build", "before", str(checkout),
                      extra={"RUSTFLAGS": "-C force-frame-pointers=yes"})
        self.assertTrue((self.logs / "gate").exists())
        self.assertTrue(any(call.startswith(f"build before {self.remote_repository}/.worktrees/cev-mytask-before "
                                            f"--executables {self.remote_task}/upload-before.")
                            for call in self.tool_calls()))

    def held_build(self, task: str, revision: str, settings: str = "") -> Path:
        """Another task on the host whose after side was built from REVISION."""
        arguments = "".join(f"--profile dev-runtime --bin {name}\n" for name in ("cagents", "cagentsd", "cagents-ui"))
        target = self.remote_home / ".local/state/cev" / task / "target-after"
        (target / "dev-runtime").mkdir(parents=True)
        (target / "evidence-source").write_text(
            "\n".join(["/checkout", "zig", "cargo", revision, "tree", "lane browserless"]) + "\n")
        (target / "evidence-arguments").write_text(arguments + settings)
        return target / "dev-runtime"

    def test_a_side_takes_another_tasks_build_of_its_commit(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        held = self.held_build("train", head)
        self.run_tool("build", "after", "HEAD", "--from", "train", cwd=checkout)
        self.assertFalse((self.logs / "gate").exists())
        built = self.remote_repository / ".worktrees" / "cev-mytask-after"
        self.assertEqual(self.tool_calls()[-1], f"build after {built} --executables {held}")
        self.assertIn(f"after\t{checkout}\t{head}\t{head}", (self.task / "sources.tsv").read_text())
        # A retry uses this task's copy, whatever the other task holds by then.
        for holding in (True, False):
            with self.subTest(holding=holding):
                if not holding:
                    shutil.rmtree(held.parent)
                self.run_tool("build", "after", "HEAD", "--from", "train", cwd=checkout)
                self.assertEqual(self.tool_calls()[-1], f"build after {built}")

    def test_a_build_of_another_commit_is_not_taken(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        self.held_build("train", "0" * 40)
        for task, holds in (("train", "0" * 40), ("missing", "nothing")):
            with self.subTest(task=task):
                result = self.run_tool("build", "after", str(checkout), "--from", task, check=False)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"{task} on buildhost holds {holds}, not a finished after build of {head}",
                              result.stderr)
        self.assertFalse((self.logs / "gate").exists())
        self.assertFalse((self.logs / "remote-tool").exists())

    def test_a_build_with_other_compiler_settings_is_neither_taken_nor_repeated(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        measured = {"RUSTFLAGS": "-Copt-level=1"}
        held = self.held_build("train", head, "env RUSTFLAGS=-Copt-level=1\n")
        for extra, status, message in (({}, 1, "other build arguments or compiler settings"),
                                       (measured, 2, "can't have your compiler settings")):
            with self.subTest(extra=extra):
                result = self.run_tool("build", "after", str(checkout), "--from", "train", check=False, extra=extra)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertIn(message, result.stderr)
        # Nor does this task's own measured build stand in for the plain one it
        # asks for: that one replaces it, and without it nothing is built.
        self.run_tool("build", "after", str(checkout), extra=measured)
        shutil.rmtree(held.parent)
        def builds() -> list[str]:
            return [call for call in self.tool_calls() if call.startswith("build ")]
        before = builds()
        result = self.run_tool("build", "after", str(checkout), "--from", "train", check=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("train on buildhost holds nothing", result.stderr)
        self.assertEqual(builds(), before)
        held = self.held_build("train", head)
        self.run_tool("build", "after", str(checkout), "--from", "train")
        self.assertTrue(self.tool_calls()[-1].endswith(f"--executables {held}"), self.tool_calls()[-1])

    def test_only_another_tasks_browserless_build_can_be_named(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        for arguments in (("--from",), ("--from", "../x"), ("--from", "mytask"),
                          ("--from", "train", "--integrated")):
            with self.subTest(arguments=arguments):
                result = self.run_tool("build", "after", str(checkout), *arguments, check=False)
                self.assertEqual(result.returncode, 2, result.stderr)
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot home\n")
        for arguments in (("--after-from",), ("--after-from", "train", "--integrated")):
            with self.subTest(arguments=arguments):
                result = self.run_tool("pair", "--before", str(checkout), "--after", str(checkout),
                                       "--steps", str(steps), *arguments, check=False)
                self.assertEqual(result.returncode, 2, result.stderr)
        self.assertFalse((self.logs / "ssh").exists())

    def test_a_pair_takes_only_its_after_side_from_another_task(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        held = self.held_build("train", self.git(after, "rev-parse", "HEAD"))
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot home\n")
        self.run_tool("pair", "--before", str(before), "--after", str(after), "--after-from", "train",
                      "--steps", str(steps))
        builds = [call for call in self.tool_calls() if call.startswith("build")]
        self.assertTrue(builds[0].endswith(f"cev-mytask-after --executables {held}"), builds)
        self.assertIn(f"cev-mytask-before --executables {self.remote_task}/upload-before.", builds[1])
        self.assertTrue((self.task / "shots" / "after-home.webp").exists())

    def test_sides_built_from_the_tool_keep_their_own_sources(self) -> None:
        (self.tool / "src.rs").write_text("before\n")
        self.run_tool("build", "before", str(self.tool), "--integrated")
        (self.tool / "src.rs").write_text("after\n")
        self.run_tool("build", "after", str(self.tool), "--integrated")
        for side in ("before", "after"):
            with self.subTest(side=side):
                checkout = self.remote_repository / ".worktrees" / f"cev-mytask-{side}"
                self.assertEqual((checkout / "src.rs").read_text(), f"{side}\n")
                self.assertEqual((self.remote_task / f"built-{side}").read_text().strip(), str(checkout))
                self.run_tool("start", side)
                self.run_tool("stop")

    def test_the_same_uncommitted_files_are_the_same_commit(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        (checkout / "new.rs").write_text("fn new() {}\n")
        self.run_tool("build", "after", str(checkout))
        first = (self.task / "sources.tsv").read_text().split()[3]
        self.run_tool("build", "after", str(checkout))
        self.assertEqual((self.task / "sources.tsv").read_text().split()[3], first)

    def test_a_side_the_host_already_holds_is_neither_built_nor_sent_again(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        (checkout / "new.rs").write_text("fn new() {}\n")
        self.run_tool("build", "after", str(checkout))
        (self.logs / "gate").unlink()
        result = self.run_tool("build", "after", str(checkout))
        self.assertIn("already built", result.stdout)
        self.assertFalse((self.logs / "gate").exists())
        # The host still checks its build, and records the source here.
        builds = [call for call in self.tool_calls() if call.startswith("build after")]
        self.assertEqual(builds[-1], "build after " + str(
            self.remote_repository / ".worktrees" / "cev-mytask-after"))
        # An edit is built and sent.
        (checkout / "new.rs").write_text("fn newer() {}\n")
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((self.logs / "gate").exists())
        (self.logs / "gate").unlink()
        # So is a build the host made with other arguments.
        self.run_tool("build", "after", str(checkout))
        self.assertFalse((self.logs / "gate").exists())
        (self.remote_task / "target-after" / "evidence-arguments").write_text("--other\n")
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((self.logs / "gate").exists())
        (self.logs / "gate").unlink()
        # And one made with other compiler settings, either way.
        measured = {"RUSTFLAGS": "-Copt-level=1"}
        self.run_tool("build", "after", str(checkout), extra=measured)
        self.assertTrue((self.logs / "gate").exists())
        (self.logs / "gate").unlink()
        self.assertIn("already built", self.run_tool("build", "after", str(checkout), extra=measured).stdout)
        self.assertFalse((self.logs / "gate").exists())
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((self.logs / "gate").exists())

    def test_a_before_side_on_main_is_built_for_every_task(self) -> None:
        on_main = self.checkout("before", {"src.rs": "\n"})
        subprocess.run(["git", "-C", str(on_main), "update-ref", "refs/remotes/origin/main", "HEAD"],
                       check=True, env=self.env)
        self.run_tool("build", "before", str(on_main))
        self.assertIn("--main", self.tool_calls()[-1])
        # A change under review is not main's.
        (on_main / "new.rs").write_text("fn new() {}\n")
        self.run_tool("build", "before", str(on_main))
        self.assertNotIn("--main", self.tool_calls()[-1])

    def test_a_legacy_session_running_from_the_tool_checkout_is_not_changed_under_it(self) -> None:
        self.run_tool("build", "after", str(self.tool), "--integrated")
        # Older builds used the tool checkout directly when it matched the side.
        tool_checkout = self.remote_repository / ".worktrees" / "cev-mytask-tool"
        receipt = self.remote_task / "target-after/evidence-source"
        fields = receipt.read_text().splitlines()
        fields[0] = str(tool_checkout)
        receipt.write_text("\n".join(fields) + "\n")
        self.run_tool("start", "after")
        before = self.checkout("before", {"src.rs": "\n"})
        # The tool unchanged, the other side builds.
        self.run_tool("build", "before", str(before))
        (self.tool / "edited").write_text("new\n")
        result = self.run_tool("build", "before", str(before), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("runs from this tool's checkout", result.stderr)
        self.assertFalse((self.remote_repository / ".worktrees" / "cev-mytask-tool" / "edited").exists())
        self.run_tool("stop")
        self.run_tool("build", "before", str(before))
        self.assertTrue((self.remote_repository / ".worktrees" / "cev-mytask-tool" / "edited").exists())

    def test_uncommitted_and_untracked_files_are_built_without_touching_the_checkout(self) -> None:
        checkout = self.checkout("after", {"src.rs": "fn main() {}\n"})
        head = self.git(checkout, "rev-parse", "HEAD")
        (checkout / "src.rs").write_text("fn main() { changed(); }\n")
        (checkout / "new.rs").write_text("fn new() {}\n")
        (checkout / ".gitignore").write_text("ignored\n")
        (checkout / "ignored").write_text("secret\n")
        status = self.git(checkout, "status", "--porcelain")
        result = self.run_tool("build", "after", str(checkout))
        # The copy of its index goes, and says nothing as it does.
        self.assertNotIn("unbound variable", result.stderr)
        remote = self.remote_repository / ".worktrees" / "cev-mytask-after"
        self.assertEqual((remote / "src.rs").read_text(), "fn main() { changed(); }\n")
        self.assertTrue((remote / "new.rs").exists())
        self.assertFalse((remote / "ignored").exists())
        self.assertEqual(self.git(checkout, "rev-parse", "HEAD"), head)
        self.assertEqual(self.git(checkout, "status", "--porcelain"), status)
        side, local, recorded_head, commit = (self.task / "sources.tsv").read_text().split()
        self.assertEqual((side, local, recorded_head), ("after", str(checkout), head))
        self.assertEqual(self.git(remote, "rev-parse", "HEAD"), commit)
        # A later copy removes files the earlier one had.
        (checkout / "new.rs").unlink()
        self.run_tool("build", "after", str(checkout))
        self.assertFalse((remote / "new.rs").exists())

    def test_a_revision_is_copied_as_it_is(self) -> None:
        self.git(self.tool, "tag", "base")
        self.run_tool("build", "before", "base", cwd=self.tool)
        remote = self.remote_repository / ".worktrees" / "cev-mytask-before"
        self.assertEqual(self.git(remote, "rev-parse", "HEAD"), self.git(self.tool, "rev-parse", "base"))

    def test_a_revision_the_host_compiles_gets_the_callers_compiler_settings(self) -> None:
        self.git(self.tool, "tag", "base")
        self.run_tool("build", "before", "base", cwd=self.tool,
                      extra={"RUSTFLAGS": "-C force-frame-pointers=yes",
                             "CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL": "2",
                             "CARGO_TARGET_DIR": "/not/forwarded"})
        remote_env = (self.logs / "remote-env").read_text().splitlines()
        self.assertIn("RUSTFLAGS=-C force-frame-pointers=yes", remote_env)
        self.assertIn("CARGO_PROFILE_DEV_RUNTIME_OPT_LEVEL=2", remote_env)
        self.assertFalse(any(line.startswith("CARGO_TARGET_DIR=") for line in remote_env))
        self.run_tool("build", "before", "base", cwd=self.tool)
        remote_env = (self.logs / "remote-env").read_text()
        self.assertNotIn("RUSTFLAGS", remote_env)

    def test_the_callers_slot_count_reaches_the_host_once_it_is_valid(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        name = "CAGENTS_EVIDENCE_NATIVE_SLOTS"
        for command in (("start", "after"), ("status",)):
            self.run_tool(*command, extra={name: "4", "CAGENTS_KEEPER": "1"})
            env = (self.logs / "remote-env").read_text().splitlines()
            self.assertIn(f"{name}=4", env)
            self.assertIn("CAGENTS_KEEPER=1", env)
            self.run_tool(*command)
            self.assertNotIn(name, (self.logs / "remote-env").read_text())
        refused = self.run_tool("status", extra={name: "9"}, check=False)
        self.assertEqual(refused.returncode, 2)
        self.assertIn(f"{name} must be a whole number from 1 to 8", refused.stderr)
        self.run_tool("stop", extra={name: "9"})

    def test_shots_come_back_with_their_manifest(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        result = self.run_tool("shot", "home")
        self.assertEqual(result.stdout.strip(), str(self.task / "shots" / "after-home.webp"))
        self.assertEqual((self.task / "shots" / "after-home.webp").read_text(), "webp")
        self.assertIn("after-home.webp", (self.task / "shots" / "manifest.tsv").read_text())
        # Options reach the host's native-evidence, which checks them.
        result = self.run_tool("shot", "edges", "--lossless")
        self.assertEqual(result.stdout.strip(), str(self.task / "shots" / "after-edges.webp"))
        self.assertEqual((self.remote_task / "shot-arguments").read_text().strip(),
                         "shot edges --lossless")

    def test_a_shot_edited_here_is_never_overwritten_by_a_later_fetch(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        self.run_tool("shot", "home")
        local = self.task / "shots" / "after-home.webp"
        self.assertEqual((self.task / "raw" / "after-home.webp").read_text(), "webp")
        # Masked here, as an account's address would be before publishing.
        local.write_text("masked")
        for fetch in (("shot", "other"), ("fetch",), ("stop",), ("fetch",)):
            result = self.run_tool(*fetch)
            self.assertEqual(local.read_text(), "masked", fetch)
            # Nothing new came for it, so there is nothing to say.
            self.assertNotIn("kept", result.stderr)
        self.assertEqual((self.task / "shots" / "after-other.webp").read_text(), "webp")
        # Retaken, the path printed holds the edited shot, which its status says.
        self.run_tool("start", "after")
        (self.remote_task / "shots" / "after-home.webp").unlink()
        retake = self.run_tool("shot", "home", check=False)
        self.assertEqual(retake.returncode, 4, retake.stderr)
        self.assertEqual(retake.stdout.strip(), str(local))
        self.assertEqual(local.read_text(), "masked")
        self.run_tool("stop")
        # A retake on the host waits in raw/ beside the edited shot.
        (self.remote_task / "shots" / "after-home.webp").write_text("retaken")
        result = self.run_tool("fetch")
        self.assertIn(f"kept {local}, which changed after it was delivered; the new capture is "
                      f"{self.task}/raw/after-home.webp", result.stderr)
        self.assertEqual(local.read_text(), "masked")
        self.assertEqual((self.task / "raw" / "after-home.webp").read_text(), "retaken")
        # One left as it was delivered follows its retake, as does the manifest.
        (self.remote_task / "shots" / "after-other.webp").write_text("retaken")
        self.run_tool("fetch")
        self.assertEqual((self.task / "shots" / "after-other.webp").read_text(), "retaken")
        self.assertEqual((self.task / "shots" / "manifest.tsv").read_text(),
                         (self.remote_task / "shots" / "manifest.tsv").read_text())
        # A shot from before originals were kept, unlike the host's, stays too.
        (self.task / "raw" / "after-other.webp").unlink()
        (self.task / "shots" / "after-other.webp").write_text("older")
        self.run_tool("fetch")
        self.assertEqual((self.task / "shots" / "after-other.webp").read_text(), "older")
        # And so does an edited one through a whole comparison.
        steps = self.root / "steps.sh"
        steps.write_text('evidence shot home\n')
        self.run_tool("pair", "--before", str(checkout), "--after", str(checkout), "--steps", str(steps))
        self.assertEqual(local.read_text(), "masked")
        self.assertEqual((self.task / "shots" / "before-home.webp").read_text(), "webp")

    def test_a_pair_says_which_pictures_it_did_not_take(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        steps = self.root / "steps.sh"
        shots = self.task / "shots"
        arguments = ("pair", "--before", str(checkout), "--after", str(checkout), "--steps", str(steps))
        steps.write_text("evidence shot menu\nevidence shot list\n")
        self.assertIn(f"shots in {shots}; taken by this run: after-list.webp, after-menu.webp, before-list.webp, "
                      "before-menu.webp\n", self.run_tool(*arguments).stdout)
        # The same picture taken again is this run's; one edited since is not.
        (shots / "before-list.webp").write_text("masked")
        steps.write_text("evidence shot list\n")
        self.assertIn(f"shots in {shots}; taken by this run: after-list.webp; from before it: after-menu.webp, "
                      "before-list.webp, before-menu.webp\n", self.run_tool(*arguments).stdout)
        self.assertEqual((shots / "before-list.webp").read_text(), "masked")
        self.assertTrue((shots / "after-menu.webp").exists(), "another steps file's shots stay")
        steps.write_text("exit 3\n")
        failed = self.run_tool(*arguments, check=False)
        self.assertEqual(failed.returncode, 3)
        self.assertIn(f"shots in {shots}; taken by this run: none; from before it: after-list.webp, after-menu.webp, "
                      "before-list.webp, before-menu.webp\n", failed.stderr)

    def test_cli_arguments_name_the_fixture_on_the_host(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("cli", "project", "open", "{fixture}/project", "it's quoted")
        self.assertEqual((self.remote_task / "cli").read_text().strip(),
                         f"cli project open {self.remote_task}/fixture/project it's quoted")

    def test_pair_runs_the_steps_on_both_sides_and_brings_back_every_shot(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text('evidence drive click "Open repository"\nevidence shot "home-$SIDE"\n')
        self.run_tool("pair", "--before", str(before), "--after", str(after),
                      "--steps", str(steps), "--width", "1200", "--height", "800", "--portal", "gtk",
                      "--codex", "tool-rows", "--startup-timeout", "900", "--ui-trace", "--workspace-trace", "--ui-scoped-fixture",
                      "--restore-existing-only", "--launch-handshake")
        self.assertTrue((self.task / "shots" / "before-home-before.webp").exists())
        self.assertTrue((self.task / "shots" / "after-home-after.webp").exists())
        calls = self.tool_calls()
        for side in ("before", "after"):
            self.assertIn(f"start {side} --width 1200 --height 800 --portal gtk --codex tool-rows --startup-timeout 900 --ui-trace --workspace-trace --ui-scoped-fixture"
                          " --restore-existing-only --launch-handshake", calls)
        self.assertIn("drive click Open repository", calls)
        self.assertEqual(calls.count("stop"), 2)

    def test_a_pair_together_runs_both_sides_in_one_slot_even_when_one_fails(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text(
            'evidence shot first\n'
            # Nothing the steps start may keep the slot.
            f'[ ! -e /dev/fd/40 ] || echo leaked >> {self.logs}/leaks\n'
            '[ -z "${CAGENTS_EVIDENCE_SLOT_FD:-}" ]\n'
            'if [ "$SIDE" = after ]; then evidence drive click "missing button"; fi\n'
            'evidence shot last\n')
        arguments = ("pair", "--together", "--before", str(before), "--after", str(after),
                     "--steps", str(steps), "--width", "1200")
        result = self.run_tool(*arguments, check=False)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("the after side stopped with status 1; the last command that failed: "
                      "evidence drive click missing button", result.stderr)
        calls = self.tool_calls()
        # Neither side holds the slot while the other builds.
        self.assertEqual([call.split()[1] for call in calls if call.startswith("build ")], ["after", "before"])
        self.assertLess(max(index for index, call in enumerate(calls) if call.startswith("build ")),
                        next(index for index, call in enumerate(calls) if call.startswith("with-slot ")))
        self.assertEqual([call for call in calls if call.startswith("start ")],
                         ["start after --width 1200 --limit 900", "start before --width 1200 --limit 900"])
        self.assertEqual((self.logs / "slots").read_text(), "after 40\nbefore 40\n")
        self.assertFalse((self.logs / "leaks").exists())
        self.assertEqual({path.name for path in (self.task / "shots").glob("*.webp")},
                         {"after-first.webp", "after-steps-stopped.webp", "before-first.webp", "before-last.webp"})
        self.assertEqual((self.task / "shots" / "steps.tsv").read_text(),
                         "after\t1\tclick missing button\nbefore\t0\t\n")
        # The next run reports only its own shots, and keeps one edited here,
        # which it says it didn't take.
        shots = self.task / "shots"
        (shots / "before-first.webp").write_text("masked")
        steps.write_text("evidence shot last\n")
        self.assertIn(f"shots in {shots}; taken by this run: after-last.webp, before-last.webp; "
                      "from before it: before-first.webp\n", self.run_tool(*arguments).stdout)
        self.assertEqual({path.name for path in shots.glob("*.webp")},
                         {"after-last.webp", "before-first.webp", "before-last.webp"})
        self.assertEqual((shots / "before-first.webp").read_text(), "masked")
        earlier, = (self.task / "earlier").iterdir()
        self.assertEqual({path.name for path in (earlier / "shots").glob("*.webp")},
                         {"after-first.webp", "after-steps-stopped.webp", "before-last.webp"})
        self.assertEqual((earlier / "raw" / "before-first.webp").read_text(), "webp")
        self.assertEqual((self.task / "shots" / "steps.tsv").read_text(), "after\t0\t\nbefore\t0\t\n")
        self.assertEqual((self.task / "shots" / "manifest.tsv").read_text(),
                         "after-last.webp\tREV\nbefore-last.webp\tREV\n")

    def test_sides_too_long_for_one_slot_each_take_their_own(self) -> None:
        checkout = self.checkout("before", {"src.rs": "old\n"})
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot home\n")
        self.run_tool("pair", "--together", "--before", str(checkout), "--after", str(checkout),
                      "--steps", str(steps), "--limit", "1700")
        self.assertEqual((self.logs / "slots").read_text(), "after own\nbefore own\n")
        self.assertFalse([call for call in self.tool_calls() if call.startswith("with-slot")])
        result = self.run_tool("pair", "--together", "--keep-on-failure", "60", "--before", str(checkout),
                               "--after", str(checkout), "--steps", str(steps), check=False)
        self.assertEqual(result.returncode, 2, result.stderr)

    def test_open_window_is_forwarded_to_the_owned_remote_task(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("open-window", "window-2")
        self.assertIn("open-window window-2", self.tool_calls())

    def test_seed_is_forwarded_to_the_owned_remote_task(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("seed", "--profile", "small", "--seed", "2")
        self.assertIn("seed --profile small --seed 2", self.tool_calls())

    def test_seed_device_is_forwarded_to_the_owned_remote_task(self) -> None:
        checkout = self.checkout("after", {"src.rs": "new\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("seed-device", "fixture-device", "--profile", "website", "--seed", "5")
        self.assertIn("seed-device fixture-device --profile website --seed 5", self.tool_calls())

    def cache_pair_build(self, revision: str) -> Path:
        builds = self.remote_home / ".local/state/cagents-main-sentinel/builds"
        directory = builds / revision
        directory.mkdir(parents=True)
        (builds / ".lock").touch()
        binaries = ("cagents", "cagentsd", "cagents-ui")
        (directory / "arguments").write_text("".join(f"--profile dev-runtime --bin {name}\n" for name in binaries))
        for name in binaries:
            (directory / name).touch(mode=0o755)
        return directory

    def test_pair_pins_the_nearest_safe_sentinel_build_and_keeps_it_on_retry(self) -> None:
        # A literal pathspec, so this covers a filename that Git could
        # otherwise interpret as a wildcard. The reverted edit still counts.
        patch_file = "panel[1].rs"
        checkout = self.checkout("pair", {patch_file: "base", "other": "base"})
        older = self.git(checkout, "rev-parse", "HEAD")

        def commit(path, value):
            (checkout / path).write_text(value)
            self.git(checkout, "add", "--", path)
            self.git(checkout, "commit", "-qm", value)
            return self.git(checkout, "rev-parse", "HEAD")

        safe = commit("other", "cached")
        commit(patch_file, "intervening edit")
        requested = commit(patch_file, "base")
        selected = commit("other", "cached descendant")
        farther = commit("other", "farther descendant")
        self.git(checkout, "branch", "baseline", requested)
        self.git(checkout, "checkout", "-qb", "feature", requested)
        after = commit(patch_file, "feature")

        for revision in (older, safe, farther):
            self.cache_pair_build(revision)
        evicted = self.cache_pair_build(selected)
        # The requested commit itself has a stale receipt that still names
        # existing executables. It is closer than either compatible build.
        incompatible = self.cache_pair_build(requested)
        with (incompatible / "arguments").open("a") as arguments:
            arguments.write("--bin cagents\n")
        steps = self.root / "steps.sh"
        steps.write_text("exit 23\n")
        args = ("pair", "--before", "baseline", "--after", "feature", "--steps", str(steps))
        first = self.run_tool(*args, cwd=checkout, check=False)
        self.assertEqual(first.returncode, 23, first.stderr)
        self.assertIn(f"before pinned to {selected}", first.stdout)
        sources = self.task / "sources.tsv"
        # The steps failed on the after side, so the before side never built.
        self.assertNotIn("before\t", sources.read_text())
        self.assertIn(f"after\t{checkout}\t{after}\t{after}", sources.read_text())

        self.git(checkout, "branch", "-f", "baseline", safe)
        shutil.rmtree(evicted)
        steps.write_text("evidence shot home\n")
        retried = self.run_tool(*args, cwd=checkout)
        self.assertIn(f"before pinned to {selected} (retry", retried.stdout)
        self.assertIn(f"before\t{checkout}\t{requested}\t{selected}", sources.read_text())

        after = commit("other", "new patch path")
        reconsidered = self.run_tool(*args, cwd=checkout)
        self.assertIn(f"before pinned to {safe} (baseline resolved to {safe})", reconsidered.stdout)
        self.assertIn(f"after\t{checkout}\t{after}\t{after}", sources.read_text())

    def test_pair_rejects_a_cached_baseline_across_a_reverted_patch_path(self) -> None:
        checkout = self.checkout("pair", {"panel.rs": "base"})
        cached = self.git(checkout, "rev-parse", "HEAD")
        for value in ("changed", "base"):
            (checkout / "panel.rs").write_text(value)
            self.git(checkout, "commit", "-qam", value)
        requested = self.git(checkout, "rev-parse", "HEAD")
        self.git(checkout, "branch", "baseline")
        (checkout / "panel.rs").write_text("feature")
        self.git(checkout, "commit", "-qam", "feature")
        self.cache_pair_build(cached)
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot home\n")
        result = self.run_tool("pair", "--before", "baseline", "--after", "HEAD", "--steps", str(steps),
                               cwd=checkout)
        self.assertIn(f"before pinned to {requested}", result.stdout)

    def test_pair_refuses_a_missing_startup_timeout_before_remote_work(self) -> None:
        result = self.run_tool("pair", "--startup-timeout", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertIn("--startup-timeout needs a value", result.stderr)
        self.assertFalse((self.logs / "ssh").exists())
        self.assertFalse((self.logs / "remote-tool").exists())

    def test_pair_forwards_a_real_codex_host_path_without_shell_evaluation(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text('evidence shot "real-$SIDE"\n')
        marker = self.root / "must-not-be-created"
        executable = f"/a path/codex '$(touch {marker})"
        self.run_tool("pair", "--before", str(before), "--after", str(after),
                      "--steps", str(steps), "--width", "900", "--height", "750",
                      "--codex-executable", executable, "--instance", "real-codex-review")
        calls = self.tool_calls()
        for side in ("before", "after"):
            self.assertIn(f"start {side} --width 900 --height 750 --codex-executable {executable}"
                          " --instance real-codex-review", calls)
        self.assertFalse(marker.exists())

    def test_steps_name_the_fixture_on_the_host(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        steps = self.root / "steps.sh"
        steps.write_text("evidence cli project open '{fixture}/project'\n")
        self.run_tool("pair", "--before", str(before), "--after", str(before), "--steps", str(steps))
        self.assertIn(f"cli project open {self.remote_task}/fixture/project", self.tool_calls())

    def test_a_running_side_is_not_rebuilt_under_its_session(self) -> None:
        checkout = self.checkout("after", {"src.rs": "one\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        (checkout / "src.rs").write_text("two\n")
        result = self.run_tool("build", "after", str(checkout), check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("the after side is running on buildhost; stop it", result.stderr)
        built = self.remote_repository / ".worktrees/cev-mytask-after/src.rs"
        self.assertEqual(built.read_text(), "one\n")

    def test_a_task_with_another_owner_on_the_host_is_left_alone(self) -> None:
        checkout = self.checkout("after", {"src.rs": "one\n"})
        self.run_tool("build", "after", str(checkout))
        owner = self.remote_home / ".local/state/cev-owners/mytask"
        self.assertTrue(owner.read_text().endswith(f":{self.task}\n"))
        # Another agent's task directory of the same name, elsewhere.
        tool_ref = self.git(self.remote_repository, "rev-parse", "refs/native-evidence/mytask/tool")
        other = self.task
        self.task = self.root / "elsewhere" / "mytask"
        # Its own tool, so a push would show.
        self.git(self.tool, "commit", "-q", "--allow-empty", "-m", "another tool")
        (checkout / "src.rs").write_text("two\n")
        for command in (["build", "after", str(checkout)], ["start", "after"], ["clean"], ["status"]):
            with self.subTest(command=command[0]):
                result = self.run_tool(*command, check=False)
                self.assertEqual(result.returncode, 3, result.stderr)
                self.assertIn(f"task mytask on {os.uname().nodename} belongs to {os.uname().nodename}:{other}; "
                              "give this task directory another name", result.stderr)
        self.assertEqual((self.remote_repository / ".worktrees/cev-mytask-after/src.rs").read_text(), "one\n")
        # Nothing was sent: the owner's refs are as they were.
        self.assertEqual(self.git(self.remote_repository, "rev-parse", "refs/native-evidence/mytask/tool"), tool_ref)
        self.assertTrue(self.remote_task.exists())

    def test_only_a_build_takes_a_name_on_the_host(self) -> None:
        self.run_tool("status", check=False)
        self.run_tool("fetch")
        self.assertFalse((self.remote_home / ".local/state/cev-owners/mytask").exists())

    def test_a_task_the_host_runs_directly_is_left_alone(self) -> None:
        # Someone on the host runs native-evidence with a task of this name.
        (self.remote_task / "shots").mkdir(parents=True)
        result = self.run_tool("clean", check=False)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("is not a task this route started; give this task directory another name", result.stderr)
        self.assertTrue((self.remote_task / "shots").exists())
        self.assertFalse((self.remote_home / ".local/state/cev-owners").exists())

    def test_a_task_an_earlier_route_started_is_claimed_as_the_refusal_says(self) -> None:
        # Before owner records, the route left a task and no record, and a
        # host with only such tasks has no record directory either.
        checkout = self.checkout("after", {"src.rs": "\n"})
        (self.remote_task / "shots").mkdir(parents=True)
        (self.remote_task / ".native-evidence").touch()
        refused = self.run_tool("build", "after", str(checkout), check=False)
        self.assertEqual(refused.returncode, 3, refused.stderr)
        self.assertFalse((self.remote_home / ".local/state/cev-owners").exists())
        claim = refused.stderr.rstrip("\n").split("claim it there with: ", 1)[1]
        # Run as printed, on the host, by the shell a person there would use.
        subprocess.run(["bash", "-c", claim], check=True, cwd=self.root)
        owner = f"{os.uname().nodename}:{self.task}"
        record = self.remote_home / ".local/state/cev-owners/mytask"
        self.assertEqual(record.read_text(), owner + "\n")
        self.run_tool("build", "after", str(checkout))
        self.run_tool("status")

    def test_the_hosts_own_task_directory_is_refused(self) -> None:
        self.task = self.remote_task
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("run scripts/native-evidence here without --remote", result.stderr)

    def test_clean_keeps_everything_when_the_session_does_not_stop(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        (self.remote_task / "stop-fails").touch()
        result = self.run_tool("clean", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the session did not stop, so nothing was removed", result.stderr)
        self.assertTrue((self.remote_repository / ".worktrees/cev-mytask-after").exists())
        self.assertTrue(self.remote_task.exists())

    def test_clean_removes_the_task_from_the_host_and_keeps_the_shots_here(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.run_tool("start", "after")
        self.run_tool("shot", "home")
        self.run_tool("clean")
        self.assertFalse(self.remote_task.exists())
        self.assertFalse((self.remote_home / ".local/state/cev-owners/mytask").exists())
        self.assertFalse((self.remote_repository / ".worktrees/cev-mytask-after").exists())
        self.assertFalse((self.remote_repository / ".worktrees/cev-mytask-tool").exists())
        self.assertEqual(self.git(self.remote_repository, "for-each-ref", "refs/native-evidence/"), "")
        self.assertTrue((self.task / "shots" / "after-home.webp").exists())

    def test_only_the_tasks_own_records_of_missing_checkouts_are_dropped(self) -> None:
        repository = self.remote_repository
        # Somebody's worktree whose folder is gone, with staged work: its
        # record holds the only trace of it.
        folder = repository / ".worktrees/theirs"
        self.git(repository, "worktree", "add", "-q", "--detach", str(folder))
        (folder / "staged").touch()
        self.git(folder, "add", "staged")
        shutil.rmtree(folder)
        theirs = repository / ".git/worktrees/theirs/index"
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        ours = repository / ".worktrees/cev-mytask-after"
        shutil.rmtree(ours)
        self.run_tool("build", "after", str(checkout))
        self.assertTrue((ours / "src.rs").exists())
        self.assertTrue(theirs.exists())
        shutil.rmtree(ours)
        self.run_tool("clean")
        self.assertNotIn("cev-mytask", self.git(repository, "worktree", "list"))
        self.assertTrue(theirs.exists())

    def test_clean_if_idle_leaves_a_running_session_and_cleans_once_it_stops(self) -> None:
        checkout = self.checkout("after", {"src.rs": "\n"})
        self.run_tool("build", "after", str(checkout))
        self.assertEqual((self.task / "host").read_text(), "buildhost\n")
        self.run_tool("start", "after")
        result = self.run_tool("clean", "--if-idle", check=False)
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertIn("has a session running", result.stderr)
        self.assertTrue((self.remote_repository / ".worktrees/cev-mytask-after").exists())
        self.assertTrue((self.remote_task / "side").exists())
        self.run_tool("stop")
        self.run_tool("clean", "--if-idle")
        self.assertFalse(self.remote_task.exists())
        self.assertFalse((self.remote_repository / ".worktrees/cev-mytask-after").exists())

    def test_a_failing_step_still_stops_its_session(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot first\nfalse\nevidence shot never\n")
        result = self.run_tool("pair", "--before", str(before), "--after", str(after),
                               "--steps", str(steps), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("steps failed on the after side", result.stderr)
        self.assertTrue((self.task / "shots" / "after-first.webp").exists())
        self.assertFalse((self.task / "shots" / "after-never.webp").exists())
        self.assertEqual(self.tool_calls()[-1], "stop")
        # The after side runs first, so steps that fail there cost neither a
        # build nor a session of the before side.
        self.assertIn("the before side was not built or run", result.stderr)
        self.assertFalse(any(call.startswith(("build before", "start before")) for call in self.tool_calls()))

    def test_a_pair_that_keeps_state_runs_the_before_side_first(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot first\n")
        self.run_tool("pair", "--before", str(before), "--after", str(after),
                      "--steps", str(steps), "--keep-state")
        starts = [call for call in self.tool_calls() if call.startswith("start ")]
        self.assertEqual(starts, ["start before --keep-state", "start after --keep-state"])

    def test_a_steps_file_that_does_not_parse_is_refused_before_anything_is_built(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        steps = self.root / "steps.sh"
        steps.write_text('evidence shot first\nif [ "$SIDE" = after ]; then\n  evidence shot other\n')
        result = self.run_tool("pair", "--before", str(before), "--after", str(before),
                               "--steps", str(steps), check=False)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("does not parse, so nothing was built or run", result.stderr)
        self.assertIn("syntax error", result.stderr)
        self.assertFalse((self.logs / "remote-tool").exists())

    def test_a_pair_can_leave_its_failed_session_open_until_the_next_pair(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        after = self.checkout("after", {"src.rs": "new\n"})
        steps = self.root / "steps.sh"
        steps.write_text("evidence shot first\nfalse\n")
        arguments = ("pair", "--before", str(before), "--after", str(after), "--steps", str(steps))
        result = self.run_tool(*arguments, "--keep-on-failure", "300", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the after session stays open as the steps left it, for at most 300 seconds", result.stderr)
        self.assertIn("drive observe", result.stderr)
        calls = self.tool_calls()
        self.assertEqual(calls[-1], "stop --after 300")
        self.assertIn("session: after", self.run_tool("status").stdout)
        # The next pair ends it before building, and then runs as usual.
        steps.write_text("evidence shot home\n")
        self.assertIn("shots in", self.run_tool(*arguments).stdout)
        calls = self.tool_calls()[len(calls) + 1:]
        self.assertLess(calls.index("stop"), calls.index("start after"))
        self.assertTrue((self.task / "shots" / "before-home.webp").exists())
        # A pair that keeps nothing still stops its failed session.
        steps.write_text("false\n")
        self.run_tool(*arguments, check=False)
        self.assertEqual(self.tool_calls()[-1], "stop")
        # Nor is a session said to stay that couldn't be kept.
        (self.remote_task / "stop-fails").touch()
        result = self.run_tool(*arguments, "--keep-on-failure", "300", check=False)
        self.assertNotIn("stays open", result.stderr)
        (self.remote_task / "stop-fails").unlink()
        # A session started by hand is not ended by a build.
        self.run_tool("stop")
        steps.write_text("false\n")
        self.run_tool(*arguments, "--keep-on-failure", "300", check=False)
        self.run_tool("stop")
        self.run_tool("start", "after")
        self.run_tool("build", "before", str(before))
        self.assertIn("session: after", self.run_tool("status").stdout)

    def test_a_pair_keeps_a_failed_session_for_a_bounded_time(self) -> None:
        for value in ("0", "1801", "soon"):
            result = self.run_tool("pair", "--keep-on-failure", value, check=False)
            self.assertEqual(result.returncode, 2, value)
            self.assertIn("--keep-on-failure takes 1 to 1800 seconds", result.stderr)
        self.assertFalse((self.logs / "ssh").exists())

    def test_a_lost_connection_still_stops_the_session(self) -> None:
        before = self.checkout("before", {"src.rs": "old\n"})
        steps = self.root / "steps.sh"
        # What the host's watcher sends once the connection has gone: TERM
        # to the work's process group, which the steps run in.
        steps.write_text("evidence shot first\n"
                         "kill -TERM -- \"-$(ps -o pgid= -p $$ | tr -d ' ')\"\n"
                         "sleep 5\nevidence shot never\n")
        result = self.run_tool("pair", "--before", str(before), "--after", str(before),
                               "--steps", str(steps), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.tool_calls()[-1], "stop")
        self.assertNotIn("shot never", self.tool_calls())

    def held_pair(self, steps_text: str = "") -> tuple[subprocess.Popen, Path, list[str]]:
        """A pair whose first side's steps wait for a release file."""
        before = self.checkout("before", {"src.rs": "old\n"})
        release = self.root / "release"
        steps = self.root / "steps.sh"
        steps.write_text(f"evidence shot first\nwhile [ ! -e {release} ]; do sleep 0.05; done\n{steps_text}")
        arguments = ["pair", "--before", str(before), "--after", str(before), "--steps", str(steps)]
        follower = subprocess.Popen(
            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), *arguments],
            env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, start_new_session=True)
        self.addCleanup(follower.communicate)
        self.addCleanup(lambda: follower.poll() is not None or follower.kill())
        self.addCleanup(release.touch)
        self.wait_for_call("shot first")
        return follower, release, arguments

    def wait_for_call(self, call: str) -> None:
        deadline = time.monotonic() + HANG_GUARD
        while not ((self.logs / "remote-tool").exists() and call in self.tool_calls()):
            self.assertLess(time.monotonic(), deadline, f"no {call}")
            time.sleep(0.05)

    def test_a_pair_outlives_the_command_that_started_it(self) -> None:
        follower, release, arguments = self.held_pair()
        # As a tool's timeout ends a command and everything it started.
        os.killpg(follower.pid, signal.SIGKILL)
        follower.wait(timeout=HANG_GUARD)
        waiting = self.run_tool("wait", "--timeout", "1", check=False)
        self.assertEqual(waiting.returncode, 75, waiting.stderr)
        self.assertIn("still running", waiting.stderr)
        # Both sides run the steps it was given, though the file changes.
        Path(arguments[-1]).write_text("evidence shot changed\n")
        # A wait that outlasts the pair ends with it, leaving nothing behind
        # that holds its output open.
        started = time.monotonic()
        waiting = subprocess.Popen(
            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), "wait", "--timeout", "120"],
            env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(lambda: waiting.poll() is not None or waiting.kill())
        release.touch()
        result, _ = waiting.communicate(timeout=HANG_GUARD)
        self.assertEqual(waiting.returncode, 0)
        self.assertLess(time.monotonic() - started, 60)
        self.assertIn("shots in", result)
        self.assertTrue((self.task / "shots" / "after-first.webp").exists())
        self.assertNotIn("shot changed", self.tool_calls())
        self.assertEqual(self.tool_calls()[-1], "stop")
        # Its output and status stay for a later wait, which finds its
        # process gone without saying so.
        again = self.run_tool("wait")
        self.assertIn("shots in", again.stdout)
        self.assertNotIn("No such file", again.stderr)

    def test_the_same_pair_asked_again_follows_the_running_one(self) -> None:
        follower, release, arguments = self.held_pair()
        other = self.root / "other-steps.sh"
        other.write_text("evidence shot other\n")
        refused = self.run_tool(*arguments[:-1], str(other), check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("another pair is running", refused.stderr)
        # As is the same pair of sources changed since.
        source = self.root / "before" / "src.rs"
        source.write_text("new\n")
        refused = self.run_tool(*arguments, check=False)
        self.assertIn("another pair is running", refused.stderr)
        source.write_text("old\n")
        # And the same pair compiled otherwise.
        refused = self.run_tool(*arguments, check=False, extra={"RUSTFLAGS": "-C force-frame-pointers=yes"})
        self.assertIn("another pair is running", refused.stderr)
        again = subprocess.Popen(
            [str(SCRIPT), "--remote", "buildhost", "--task", str(self.task), *arguments],
            env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(lambda: again.poll() is not None or again.kill())
        self.addCleanup(again.communicate)
        release.touch()
        stdout, stderr = again.communicate(timeout=HANG_GUARD)
        self.assertEqual(again.returncode, 0, stderr)
        self.assertIn("following the pair already running", stderr)
        self.assertIn("shots in", stdout)
        follower.communicate(timeout=HANG_GUARD)
        self.assertEqual(follower.returncode, 0)
        # One pair ran: each side started once.
        self.assertEqual(self.tool_calls().count("start before"), 1)

    def test_cancel_ends_a_running_pair(self) -> None:
        # Its connections end as a cancelled command's do; how the host then
        # stops the session is test_a_lost_connection_ends_what_it_started_on_the_host's.
        follower, release, _ = self.held_pair("evidence shot never\n")
        self.assertIn("cancelled the pair", self.run_tool("cancel").stdout)
        _, stderr = follower.communicate(timeout=HANG_GUARD)
        self.assertNotEqual(follower.returncode, 0)
        self.assertIn("the pair was cancelled", stderr)
        release.touch()
        time.sleep(1)
        self.assertNotIn("shot never", self.tool_calls())
        self.assertIn("no pair is running", self.run_tool("cancel").stdout)

    def test_an_unknown_host_fails_plainly(self) -> None:
        result = self.run_tool("status", check=False, extra={"CAGENTS_EVIDENCE_REMOTE": "elsewhere"},
                               remote=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotEqual(result.returncode, 77)

    def test_a_task_name_the_host_cannot_use_is_refused_before_anything_runs(self) -> None:
        self.task = self.root / "local" / "a-name-much-too-long-for-sockets"
        result = self.run_tool("status", check=False)
        self.assertEqual(result.returncode, 2)
        self.assertFalse((self.logs / "ssh").exists())


NOTIFIER = REPOSITORY / "tests" / "fixtures" / "notification-server.py"


def notification_drawing_unavailable() -> str | None:
    probe = subprocess.run(
        ["/usr/bin/python3", "-I", "-c",
         "import cairo, gi; gi.require_version('PangoCairo', '1.0'); from gi.repository import PangoCairo"],
        capture_output=True)
    return "the host has no cairo or PangoCairo for Python" if probe.returncode else None


def plain_png(width: int, height: int) -> bytes:
    script = ("import cairo, sys; s = cairo.ImageSurface(cairo.FORMAT_RGB24, int(sys.argv[1]), int(sys.argv[2])); "
              "c = cairo.Context(s); c.set_source_rgb(0.9, 0.9, 0.9); c.paint(); s.write_to_png(sys.stdout.buffer)")
    return subprocess.run(["/usr/bin/python3", "-I", "-c", script, str(width), str(height)],
                          check=True, capture_output=True).stdout


def corner_pixels(image: Path) -> tuple[bytes, bytes]:
    """The pixel where a desktop draws a notification, and one it never covers."""
    script = ("import cairo, sys; s = cairo.ImageSurface.create_from_png(sys.argv[1]); d = s.get_data(); "
              "w, h, r = s.get_width(), s.get_height(), s.get_stride(); "
              "at = lambda x, y: d[y * r + x * 4:y * r + x * 4 + 3].hex(); print(at(w - 60, 40), at(10, h - 10))")
    first, second = subprocess.run(["/usr/bin/python3", "-I", "-c", script, str(image)],
                                   check=True, capture_output=True, text=True).stdout.split()
    return bytes.fromhex(first), bytes.fromhex(second)


@unittest.skipUnless(shutil.which("dbus-run-session") and shutil.which("gdbus"), "needs dbus-run-session and gdbus")
class NotificationRecorder(unittest.TestCase):
    """The recorder on a real private bus, as the notification portal reaches it."""

    def setUp(self) -> None:
        probe = subprocess.run(["/usr/bin/python3", "-I", "-c", "from gi.repository import Gio"], capture_output=True)
        if probe.returncode:
            self.skipTest("the host has no PyGObject")
        self.root = Path(tempfile.mkdtemp(prefix="ne-notify-", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)

    def test_records_what_was_sent_and_leaves_a_second_recorder_idle(self) -> None:
        record, cursor = self.root / "notifications.jsonl", self.root / "seen"
        recorder = shlex.join(["/usr/bin/python3", "-I", str(NOTIFIER), "serve", str(record)])
        call = "gdbus call --session --dest org.freedesktop.Notifications --object-path /org/freedesktop/Notifications"
        session = textwrap.dedent(f"""
            {recorder} 2>"$ROOT/first.log" &
            for _ in $(seq 100); do
                gdbus introspect --session --dest org.freedesktop.Notifications --object-path / >/dev/null 2>&1 && break
                sleep 0.05
            done
            {recorder} 2>"$ROOT/second.log"; echo "second: $?"
            {call} --method org.freedesktop.Notifications.Notify -- cagents 0 '' 'Tidy the settings loader' \
                'Claude finished' "['default', '', 'app.open-notification', 'Open']" \
                "{{'desktop-entry': <'dev.cagents.Cagents.Development'>, 'image-data': <'large'>}}" -1
            {call} --method org.freedesktop.Notifications.CloseNotification 1
            {call} --method org.freedesktop.Notifications.GetServerInformation
        """)
        result = subprocess.run(["dbus-run-session", "--", "bash", "-c", session], env={**os.environ, "ROOT": str(self.root)},
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("second: 0", result.stdout)
        self.assertIn("(uint32 1,)", result.stdout)
        self.assertIn("evidence-notifications", result.stdout)
        self.assertIn("already being recorded", (self.root / "second.log").read_text())
        notify, close = [json.loads(line) for line in record.read_text().splitlines()]
        self.assertEqual((notify["event"], notify["summary"], notify["body"]),
                         ("notify", "Tidy the settings loader", "Claude finished"))
        self.assertEqual(notify["actions"], [["default", ""], ["app.open-notification", "Open"]])
        # Only small hints are kept.
        self.assertEqual(notify["hints"], {"desktop-entry": "dev.cagents.Cagents.Development"})
        self.assertEqual((close["event"], close["id"]), ("close", 1))
        waited = subprocess.run(["/usr/bin/python3", "-I", str(NOTIFIER), "wait", str(record), str(cursor), "--timeout", "1"],
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(waited.stdout, "title: Tidy the settings loader\nbody: Claude finished\nfrom: cagents\nbuttons: Open\n")
        if notification_drawing_unavailable():
            return
        image = self.root / "shot.png"
        image.write_bytes(plain_png(1200, 800))
        drawn = subprocess.run(["/usr/bin/python3", "-I", str(NOTIFIER), "draw", str(record), str(cursor), str(image),
                                "--output-width", "600"], capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(drawn.returncode, 0, drawn.stderr)
        # It was closed since, which a desktop would no longer show.
        self.assertIn("was withdrawn or replaced since", drawn.stderr)
        top_right, bottom_left = corner_pixels(image)
        self.assertNotEqual(top_right, bottom_left)


class SeedRestore(unittest.TestCase):
    def test_read_only_files_restore_bytes_modes_and_inodes(self):
        # Root bypasses read-only modes, so use an unprivileged child there.
        # Ordinary CI users exercise the same filesystem behavior directly.
        for changed, saved_mode in ((False, 0o444), (True, 0o444), (True, 0o640)):
            with self.subTest(changed=changed, saved_mode=saved_mode), tempfile.TemporaryDirectory(
                    prefix="native-seed-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                seed, fixture = root / "seed", root / "fixture"
                for parent in (seed, fixture):
                    parent.mkdir()
                    (parent / ".cagents-fixture-root").touch()
                relatives = ("project/.git/objects/4b/object", "home/.claude/session.jsonl")
                original = {}
                for relative in relatives:
                    for parent, content in ((seed, "saved"),
                                            (fixture, "changed" if changed else "saved")):
                        path = parent / relative
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_text(content)
                        path.chmod(saved_mode if parent == seed else 0o444)
                    target = fixture / relative
                    os.utime(target, (1, 1))
                    original[relative] = target.stat().st_ino
                # Both names of the transcript belong to the restored tree.
                alias = "state/session.jsonl"
                for parent in (seed, fixture):
                    (parent / alias).parent.mkdir()
                    (parent / alias).hardlink_to(parent / relatives[1])
                original[alias] = original[relatives[1]]
                provider = fixture / "home/.claude"
                provider_identity = (provider.stat().st_dev, provider.stat().st_ino)
                unrelated = root / "unrelated"
                unrelated.write_text("outside the fixture")
                unrelated.chmod(0o444)
                for parent in (seed, fixture):
                    (parent / "external").symlink_to(unrelated)
                helper = root / "restore.py"
                shutil.copyfile(REPOSITORY / "scripts/native-evidence-seed.py", helper)
                shutil.copyfile(REPOSITORY / "scripts/fixture_home.py", root / "fixture_home.py")
                credentials = {}
                if os.geteuid() == 0:
                    for directory, subdirs, files in os.walk(root):
                        for path in [Path(directory), *(Path(directory) / name for name in files)]:
                            os.chown(path, 65534, 65534, follow_symlinks=False)
                    credentials = {"user": 65534, "group": 65534, "extra_groups": []}
                result = subprocess.run(
                    ["/usr/bin/python3", "-I", str(helper), str(seed), str(fixture)],
                    env={"PATH": "/usr/bin:/bin", "HOME": str(root)},
                    capture_output=True, text=True, timeout=HANG_GUARD, **credentials)
                self.assertEqual(result.returncode, 0, result.stderr)
                for relative in original:
                    path = fixture / relative
                    self.assertEqual(path.read_text(), "saved")
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode), saved_mode)
                    self.assertEqual(path.stat().st_ino, original[relative])
                self.assertEqual((provider.stat().st_dev, provider.stat().st_ino), provider_identity)
                self.assertEqual(unrelated.read_text(), "outside the fixture")
                self.assertEqual(stat.S_IMODE(unrelated.stat().st_mode), 0o444)

    def test_external_hard_links_refuse_restore_before_changes(self):
        for mode in (0o444, 0o644):
            with self.subTest(mode=oct(mode)), tempfile.TemporaryDirectory(
                    prefix="native-seed-external-link-", dir="/var/tmp") as temporary:
                root = Path(temporary)
                seed, fixture = root / "seed", root / "fixture"
                for parent in (seed, fixture):
                    parent.mkdir()
                    (parent / ".cagents-fixture-root").touch()
                    (parent / "nested").mkdir()
                    (parent / "ordinary").write_text("saved" if parent == seed else "changed")
                # A root-first walk sees this chmod candidate before the linked files.
                ordinary = fixture / "ordinary"
                ordinary.chmod(0o444)
                outside = seed / "outside-fixture"
                outside.write_text("external bytes")
                outside.chmod(mode)
                (seed / "nested/shared").write_text("saved bytes")
                (fixture / "nested/shared").hardlink_to(outside)
                (fixture / "nested/alias").hardlink_to(outside)
                before = {path: (path.stat(), path.read_text()) for path in (ordinary, outside)}

                result = subprocess.run(
                    ["/usr/bin/python3", "-I", str(REPOSITORY / "scripts/native-evidence-seed.py"),
                     str(seed), str(fixture)],
                    env={"PATH": "/usr/bin:/bin", "HOME": str(root)},
                    capture_output=True, text=True, timeout=HANG_GUARD)

                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("hard links reach outside the fixture", result.stderr)
                self.assertIn(str(fixture), result.stderr)
                for path, (previous, contents) in before.items():
                    current = path.stat()
                    self.assertEqual(current.st_ctime_ns, previous.st_ctime_ns)
                    self.assertEqual(current.st_mode, previous.st_mode)
                    self.assertEqual(current.st_nlink, previous.st_nlink)
                    self.assertEqual(path.read_text(), contents)

    def test_failed_restore_returns_the_original_file_permissions(self):
        with tempfile.TemporaryDirectory(prefix="native-seed-failure-", dir="/var/tmp") as temporary:
            root = Path(temporary)
            seed, fixture, binaries = root / "seed", root / "fixture", root / "bin"
            for directory in (seed, fixture, binaries):
                directory.mkdir()
            for parent in (seed, fixture):
                (parent / ".cagents-fixture-root").touch()
            (seed / "file").write_text("saved")
            target = fixture / "file"
            target.write_text("changed")
            target.chmod(0o444)
            original_inode = target.stat().st_ino
            rsync = binaries / "rsync"
            rsync.write_text("#!/bin/sh\nexit 23\n")
            rsync.chmod(0o755)
            result = subprocess.run(
                ["/usr/bin/python3", "-I", str(REPOSITORY / "scripts/native-evidence-seed.py"),
                 str(seed), str(fixture)],
                env={"PATH": str(binaries), "HOME": str(root)},
                capture_output=True, text=True, timeout=HANG_GUARD)
            self.assertEqual(result.returncode, 23, result.stderr)
            self.assertEqual(target.read_text(), "changed")
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o444)
            self.assertEqual(target.stat().st_ino, original_inode)


if __name__ == "__main__":
    unittest.main()
