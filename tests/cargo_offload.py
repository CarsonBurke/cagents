#!/usr/bin/env python3
"""Exercise build offloading with a stand-in build host on this machine.

The stand-in `ssh` runs each remote command here under a private home, so
the build slots, the copied sources and the copied-back executables are all
in a temporary directory. Cargo builds only a tiny private crate.
"""

import importlib.util
import ast
import base64
import contextlib
import fcntl
import hashlib
import io
import json
import marshal
import os
import pwd
import resource
import runpy
import select
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import textwrap
import time
import tomllib
from types import SimpleNamespace
import unittest
import zlib
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader
# Bounds only a hang: every wait it guards returns as soon as its event happens.
HANG_GUARD = 60
# The probes live outside the repository, beyond its rust-toolchain.toml.
TOOLCHAIN = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]


# Isolated Python (-I) leaves this directory off sys.path.
_custody_spec = importlib.util.spec_from_file_location("fixture_custody", ROOT / "tests/fixture_custody.py")
_custody = importlib.util.module_from_spec(_custody_spec)
_custody_spec.loader.exec_module(_custody)
FixtureDirectory = _custody.FixtureDirectory
# Isolated Python (-I) leaves this directory off sys.path.
_cargo_spec = importlib.util.spec_from_file_location("cargo_fixture", ROOT / "tests/cargo_fixture.py")
cargo_fixture = importlib.util.module_from_spec(_cargo_spec)
_cargo_spec.loader.exec_module(cargo_fixture)


def load_offload():
    return script_loader.load_repo_script(ROOT, "scripts/cargo-offload", name="cargo_offload", register=False)


offload = load_offload()
# What these tests build runs in place, never in a systemd scope or under the
# jobserver of the host running them.
os.environ["CAGENTS_BUILD_SCOPE"] = "0"


def local_agent_command(*arguments):
    # Use the same encoded argument as SSH, including its per-argument bound.
    return [sys.executable, "-I", "-B", "-c", offload.BOOTSTRAP_CODE, offload.remote_command(arguments)[-1]]


def remote_payload(encoded):
    """The agent and arguments that `remote_command` encoded."""
    return json.loads(zlib.decompress(base64.b64decode(encoded)))


def setUpModule():
    """Fails the suite if it leaves anything in the runtime directories'
    `cof`, where the build host's agent puts each slot's temporary files by
    default: the one this environment names, and the login session's, which
    the loopback gives the agent. A test's agent keeps them in its own
    directory through CAGENTS_OFFLOAD_TEMPORARY_ROOT."""
    roots = {Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}", "cof"),
             Path(f"/run/user/{os.getuid()}", "cof")}

    def names(root):
        with contextlib.suppress(FileNotFoundError):
            return {path.name for path in root.iterdir()}
        return set()

    def real_slots(root):
        """The names this host's own slots take there: a build using a slot
        for the first time while the suite runs adds one."""
        temporary_directory = agent_function("temporary_directory")
        with patch.dict(os.environ, {"CAGENTS_OFFLOAD_TEMPORARY_ROOT": str(root)}):
            return {os.path.basename(temporary_directory(str(slot), create=False)) for slot in
                    Path("~/.cache/cagents-offload").expanduser().glob("*/slot-*")}

    before = {root: names(root) for root in roots}

    def unchanged():
        left = {}
        for root, known in before.items():
            if new := names(root) - known:
                if new := new - real_slots(root):
                    left[str(root)] = sorted(new)
        if left:
            raise AssertionError(f"the tests left temporary directories outside their own: {left}")
    unittest.addModuleCleanup(unchanged)


class Parsing(unittest.TestCase):
    def test_a_missing_build_host_helper_refuses_before_admission(self):
        with patch.dict(os.environ, {"CAGENTS_BUILD_OFFLOAD_HOST": "fixture-host"}), \
                patch.object(Path, "read_text", side_effect=FileNotFoundError(2, "missing", "build-host")), \
                patch.object(offload, "say") as say:
            self.assertEqual(offload.main(["check"]), offload.REFUSED)
        self.assertIn("the build host needs build-host beside cargo-offload", say.call_args.args[0])

    def test_commands_that_compile_run_remotely(self):
        for arguments, subcommand in (
            (["build", "--locked", "--profile", "dev-runtime", "--bin", "cagents"], "build"),
            (["b", "--release"], "build"),
            (["check", "--locked", "--no-default-features", "--features", "ui"], "check"),
            (["clippy", "--all-targets", "--", "-D", "warnings"], "clippy"),
            (["test", "--locked", "--all-targets", "--", "--test-threads=1"], "test"),
            (["t", "-p", "cagents", "--", "/a/test/filter"], "test"),
            (["doc", "--no-deps"], "doc"),
            (["run", "--bin", "cagents"], "run"),
            (["bench"], "bench"),
            (["+nightly", "build"], "build"),
            (["fix", "--allow-dirty"], "fix"),
            (["test", "--no-run", "--message-format=json"], "test"),
        ):
            with self.subTest(arguments=arguments):
                self.assertEqual(offload.parse(arguments).subcommand, subcommand)

    def test_commands_that_compile_nothing_run_here(self):
        for arguments in (["metadata"], ["fmt"], ["tree"], ["clean"], ["+nightly", "fmt"],
                          ["--version"], []):
            with self.subTest(arguments=arguments):
                self.assertIsNone(offload.parse(arguments))

    def test_commands_that_may_compile_elsewhere_are_refused(self):
        for arguments in (["install", "ripgrep"], ["nextest", "run"], ["--locked", "build"],
                          ["doc", "--open", "--message-format=json"]):
            with self.subTest(arguments=arguments):
                with self.assertRaises(offload.Refusal) as refusal:
                    offload.parse(arguments)
                self.assertIn("CAGENTS_BUILD_REMOTE=local", str(refusal.exception))

    def test_run_passes_its_bare_and_trailing_arguments_to_the_program(self):
        plan = offload.parse(["run", "--bin", "x", "-p", "y", "first", "--flag", "--", "z"])
        self.assertEqual(plan.program, ["first", "--flag", "--", "z"])
        self.assertEqual(plan.arguments(lambda _o, v: v, []),
                         ["run", "--bin", "x", "-p", "y", "--message-format=json-render-diagnostics"])
        self.assertEqual(offload.parse(["run", "--", "a", "b"]).program, ["a", "b"])

    def test_paths_are_translated_and_test_arguments_kept(self):
        plan = offload.parse(["test", "--manifest-path=a/Cargo.toml", "--target-dir", "t",
                              "--config", "build.jobs=2", "--config", "c.toml", "--", "/x"])
        seen = []

        def translate(option, value):
            seen.append((option, value))
            return "R/" + value
        self.assertEqual(plan.arguments(translate, []),
                         ["test", "--manifest-path=R/a/Cargo.toml", "--target-dir", "R/t",
                          "--config", "R/build.jobs=2", "--config", "R/c.toml", "--", "/x"])
        self.assertIn(("--config", "build.jobs=2"), seen)

    def test_messages_this_side_reads_keep_the_callers_diagnostics(self):
        def words(*arguments):
            return offload.parse(list(arguments)).arguments(lambda _o, v: v, [])
        self.assertEqual(words("build"), ["build", "--message-format=json-render-diagnostics"])
        self.assertEqual(words("build", "--message-format", "short"),
                         ["build", "--message-format=json-render-diagnostics,json-diagnostic-short"])
        self.assertEqual(words("test", "--no-run", "--message-format=json"),
                         ["test", "--no-run", "--message-format=json"])
        self.assertEqual(words("check", "--message-format=short"),
                         ["check", "--message-format=short"])
        self.assertEqual(words("doc", "--open"), ["doc", "--message-format=json-render-diagnostics"])
        self.assertEqual(words("test", "--", "--nocapture"), ["test", "--", "--nocapture"])


class BuildIdentity(unittest.TestCase):
    def identity(self, *arguments, environment=None, directory="."):
        return offload.Offload("host", offload.parse(list(arguments)),
                               environment or {}).build_identity(directory)

    def test_a_build_is_the_same_whatever_tests_it_would_pick(self):
        self.assertEqual(self.identity("test", "--no-run", "--lib", "app::"),
                         self.identity("test", "--no-run", "--lib", "--", "chat::"))
        self.assertNotEqual(self.identity("test", "--no-run", "--lib"),
                            self.identity("test", "--no-run", "--lib", "--features", "ui"))
        self.assertNotEqual(self.identity("check"),
                            self.identity("check", environment={"RUSTFLAGS": "-Dwarnings"}))

    def test_a_build_is_the_same_however_it_is_named_or_reported(self):
        self.assertEqual(self.identity("b"), self.identity("build"))
        self.assertEqual(self.identity("check"),
                         self.identity("check", environment={"CARGO_TERM_COLOR": "always",
                                                             "RUST_BACKTRACE": "1",
                                                             "RUST_MIN_STACK": "8388608"}))

    def test_a_build_from_another_directory_of_the_checkout_is_another_build(self):
        self.assertNotEqual(self.identity("check", directory="crates/a"),
                            self.identity("check", directory="crates/b"))

    def test_a_command_that_runs_tests_there_is_no_build_to_wait_for(self):
        self.assertEqual(self.identity("test", "--lib"), "")


class Rewrite(unittest.TestCase):
    def test_the_build_hosts_paths_become_this_hosts(self):
        mappings = [("/h/slot-0/src/target", "/c/target"), ("/h/slot-0/src", "/c")]
        message = {"executable": "/h/slot-0/src/target/debug/x", "src_path": "/h/slot-0/src/src/main.rs",
                   "filenames": ["/h/slot-0/src-other/y"], "fresh": True, "n": 1}
        self.assertEqual(offload.rewrite(message, mappings), {
            "executable": "/c/target/debug/x", "src_path": "/c/src/main.rs",
            "filenames": ["/h/slot-0/src-other/y"], "fresh": True, "n": 1})

    def test_search_paths_from_build_scripts_name_this_hosts_directories(self):
        mappings = [("/h/slot-0/src/target", "/c/target")]
        self.assertEqual(offload.rewrite({"linked_paths": ["native=/h/slot-0/src/target/x", "/usr/lib"]},
                                         mappings),
                         {"linked_paths": ["native=/c/target/x", "/usr/lib"]})
        self.assertEqual(offload.rewrite("a=b", mappings), "a=b")

    def test_path_package_ids_name_this_hosts_checkout(self):
        mappings = [("/h/slot-0/src", "/c")]
        self.assertEqual(offload.rewrite("path+file:///h/slot-0/src/crates/x#x@0.1.0", mappings),
                         "path+file:///c/crates/x#x@0.1.0")
        self.assertEqual(offload.rewrite("registry+https://github.com/x#y@1", mappings),
                         "registry+https://github.com/x#y@1")


class Artifacts(unittest.TestCase):
    target = "/home/u/.cache/cagents-offload/r/slot-1/src/target"

    def message(self, executable, kind, reason="compiler-artifact"):
        return json.dumps({"reason": reason, "executable": executable, "target": {"kind": kind}})

    def test_reported_executables_are_listed_relative_to_the_target(self):
        messages = [
            self.message(None, ["lib"]),
            self.message(f"{self.target}/dev-runtime/build/x-1/build-script-build", ["custom-build"]),
            self.message(f"{self.target}/dev-runtime/cagents-ui", ["bin"]),
            self.message(f"{self.target}/dev-runtime/cagents-ui", ["bin"]),
            self.message(f"{self.target}/debug/examples/demo", ["example"]),
            self.message(f"{self.target}/debug/deps/probe-0123", ["test"]),
            self.message(f"{self.target}/debug/deps/cagents-4567", ["lib"]),
            self.message(f"{self.target}/dev-runtime/cagents", ["bin"], reason="build-finished"),
            "warning: not a message",
            "{not json",
        ]
        self.assertEqual(offload.artifacts(messages, [self.target]), {self.target: [
            "dev-runtime/cagents-ui", "debug/examples/demo", "debug/deps/probe-0123",
            "debug/deps/cagents-4567",
        ]})

    def test_test_harnesses_in_a_separate_build_directory_are_listed_by_it(self):
        build = "/var/tmp/cargo-build/home/u/.cache/cagents-offload/r/slot-1/src/target"
        messages = [self.message(f"{self.target}/debug/probe", ["bin"]),
                    self.message(f"{build}/debug/build/probe/0123/out/probe-0123", ["test"])]
        self.assertEqual(offload.artifacts(messages, [self.target, build, self.target]), {
            self.target: ["debug/probe"], build: ["debug/build/probe/0123/out/probe-0123"]})

    def test_executables_outside_the_target_are_not_copied(self):
        messages = [self.message("/usr/bin/true", ["bin"]),
                    self.message(f"{self.target}/../../escape", ["bin"]),
                    self.message(f"{self.target}-other/debug/x", ["bin"])]
        self.assertEqual(offload.artifacts(messages, [self.target]), {})


class RemoteCommand(unittest.TestCase):
    def test_the_agent_and_its_arguments_survive_any_login_shell(self):
        arguments = ["run", "it's", "a\\b", "$HOME", "x y", "\n"]
        words = offload.remote_command(arguments)
        # The encoded payload is base64, which no shell rewrites; the
        # bootstrap is single-quoted without backslashes or single quotes.
        self.assertRegex(words[-1], r"^[A-Za-z0-9+/=]+$")
        bootstrap = words[-2]
        self.assertTrue(bootstrap.startswith("'") and bootstrap.endswith("'"))
        self.assertNotIn("\\", bootstrap)
        self.assertNotIn("'", bootstrap[1:-1])
        echo = "import sys; print(repr(sys.argv[1:]))"
        command = " ".join(words).replace("REMOTE_AGENT", "")
        payload = remote_payload(words[-1])
        self.assertEqual(payload[1], arguments)
        # The kernel takes no single argument longer than 128 KiB; the agent
        # alone is near that, and a lease's arguments carry Cargo settings.
        lease = offload.remote_command(["lease", "~/base", 8, "host:" + "/x" * 200, 0, "s" * 4096])
        self.assertLess(len(" ".join(lease)), 2**17 // 2)
        for shell in ("sh", "bash", "fish"):
            if shutil.which(shell):
                with self.subTest(shell=shell):
                    probe = offload.remote_command(arguments)
                    probe[-1] = __import__("base64").b64encode(
                        zlib.compress(json.dumps([echo, arguments]).encode())).decode()
                    result = subprocess.run([shell, "-c", " ".join(probe)],
                                            capture_output=True, text=True, check=True)
                    self.assertEqual(result.stdout.strip(), repr(arguments))


def agent_function(name):
    """The build host's agent's top-level function `name`, on its own, with
    the modules its functions use."""
    import hashlib, stat
    tree = ast.parse(offload.REMOTE_AGENT)
    function = next(node for node in tree.body
                    if isinstance(node, ast.FunctionDef) and node.name == name)
    scope = {"os": os, "hashlib": hashlib, "shutil": shutil, "stat": stat, "sys": sys}
    exec(compile(ast.Module([function], []), "agent", "exec"), scope)
    return scope[name]


def offload_agent():
    """The build host agent's definitions, once."""
    global _AGENT
    if _AGENT is None:
        _AGENT = agent_scope()
    return _AGENT


_AGENT = None


def agent_scope():
    """The host agent's definitions, as its commands run them."""
    scope = {"__name__": "cargo-offload-agent"}
    with patch.object(sys, "argv", ["cargo-offload", "test", "~"]):
        exec(compile(offload.REMOTE_AGENT.split("\nif command == ")[0], "agent", "exec"), scope)
    return scope



# Sockets bind under these tests' directories, whose paths must stay short
# however long TMPDIR is.
SOCKET_ROOT = "/tmp"


class SharedConnection(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cof-", dir=SOCKET_ROOT)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.runtime = self.root / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.environment = {"XDG_RUNTIME_DIR": str(self.runtime)}

    def build(self, environment=None):
        return offload.Offload("host", offload.parse(["check"]), environment or self.environment)

    def test_one_builds_steps_share_a_private_connection_that_ends_with_it(self):
        build = self.build()
        build.share_connection()
        command = " ".join(build.remote("exists", "x"))
        path = command.split("ControlPath=")[1].split()[0]
        self.assertTrue(path.startswith(f"{self.runtime}/cof-ssh-{os.getpid()}-"))
        self.assertLessEqual(len(path) + 17, 107)
        self.assertIn("ControlMaster=no", command)
        self.assertIn("ProxyCommand=false", command)
        master = " ".join(build.remote("lease", "x"))
        self.assertIn(f"ControlMaster=yes -o ControlPath={path}", master)
        self.assertIn("ControlPersist=no", master)
        self.assertNotIn("ProxyCommand=false", master)
        other = self.build()
        other.share_connection()
        self.assertNotEqual(other.control, build.control)
        other.close_connection()
        directory = build.control
        build.close_connection()
        self.assertFalse(os.path.exists(directory))

    def test_a_runtime_directory_too_long_for_a_socket_is_passed_over(self):
        deep = self.runtime / ("d" * 90)
        deep.mkdir()
        build = self.build(self.environment | {"XDG_RUNTIME_DIR": str(deep)})
        build.share_connection()
        self.addCleanup(build.close_connection)
        self.assertIsNotNone(build.control)
        self.assertFalse(build.control.startswith(str(deep)))
        self.assertLessEqual(len(build.control), offload.CONTROL_PATH_LIMIT)
        self.assertEqual(list(deep.iterdir()), [])

    def test_without_a_short_enough_directory_each_step_connects_alone(self):
        limit = offload.CONTROL_PATH_LIMIT
        offload.CONTROL_PATH_LIMIT = 1
        self.addCleanup(setattr, offload, "CONTROL_PATH_LIMIT", limit)
        build = self.build()
        build.share_connection()
        self.assertIsNone(build.control)
        self.assertIn("ControlPath=none", " ".join(build.remote("exists", "x")))
        self.assertEqual(list(self.runtime.iterdir()), [])


class Transport(unittest.TestCase):
    def test_a_held_build_can_time_out_while_a_sibling_still_owns_the_slot(self):
        with FixtureDirectory() as scope:
            lock = str(Path(scope.name, "hold"))
            held = ("/host/slot", None, lock, None, "generation")
            build = offload.Offload("host", offload.parse(["check"]), {
                "CAGENTS_BUILD_ADMISSION_DEADLINE": str(time.monotonic_ns() + 250_000_000),
            })
            with open(lock + ".builds", "a") as owned:
                fcntl.flock(owned, fcntl.LOCK_EX)
                with patch.object(build, "run_build", side_effect=lambda: build.build_held(
                        held, "base", scope.name, scope.name, scope.name, {})), \
                        patch.object(offload, "say") as say:
                    self.assertEqual(build.run(), 124)
            say.assert_called_once_with("build admission timed out while waiting for another build in this hold")

    def test_a_lease_that_ended_at_its_limit_is_not_called_lost(self):
        for status, words in ((offload.EXPIRED, "the build slot lease on host ended after 5 seconds; "
                               "CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS sets the limit"),
                              (255, "lost the build slot lease on host")):
            with self.subTest(status):
                build = offload.Offload("host", offload.parse(["check"]),
                                        {"CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS": "5"})

                def lease_slot(*_):
                    build.lease = subprocess.Popen(["sh", "-c", f"exit {status}"], stdin=subprocess.PIPE)
                    build.lease.wait()
                    return None, "slot"

                with patch.object(build, "lease_slot", lease_slot), \
                        patch.object(build, "build", side_effect=lambda *_: build.transfer(["true"])), \
                        patch.object(offload, "say") as say:
                    self.assertEqual(build.build_leased("base", "top", "workspace", "cwd", {}), status)
                say.assert_called_once_with(words)
                # At its limit it would only be reached again.
                self.assertEqual(build.repeatable(), status == 255)

    def test_bad_local_admission_configuration_has_a_diagnostic(self):
        build = offload.Offload("host", offload.parse(["check"]), {"CAGENTS_BUILD_LOCAL_SYNC_SLOTS": "0"})
        with patch.object(build, "run_build", side_effect=lambda: build.local(lambda: 0)), \
                patch.object(offload, "say") as say:
            self.assertEqual(build.run(), 2)
        say.assert_called_once_with("CAGENTS_BUILD_LOCAL_SYNC_SLOTS must be a positive integer")

    def test_source_and_result_work_hold_local_admission_but_cargo_does_not(self):
        with FixtureDirectory() as scope:
            prefix = Path(scope.name, "sync.lock")
            build = offload.Offload("host", offload.parse(["check"]), {
                "CAGENTS_BUILD_LOCAL_SYNC_LOCK": str(prefix), "CAGENTS_BUILD_LOCAL_SYNC_SLOTS": "1",
            })
            phases = []

            def held(expected):
                with open(f"{prefix}.0") as lock:
                    if expected:
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    else:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

            def source(*_):
                held(True)
                phases.append("source")
                return {}, {}, None, 0

            def compile_on_host(*_):
                held(False)
                phases.append("cargo")
                return SimpleNamespace(stdin=io.BytesIO(), stdout=io.BytesIO(), wait=lambda: 0), 0

            def results(*_):
                held(True)
                phases.append("results")
                return 0

            with patch.object(build, "run_build", side_effect=lambda:
                              build.build("/host/slot", scope.name, scope.name, scope.name,
                                          {"target_directory": f"{scope.name}/target"})), \
                    patch.object(build, "sync_sources", side_effect=source), \
                    patch.object(build, "start_command", side_effect=compile_on_host), \
                    patch.object(build, "take_results", side_effect=results):
                self.assertEqual(build.run(), 0)
            self.assertEqual(phases, ["source", "cargo", "results"])

    def test_a_hung_transfer_reaps_its_proxy_and_retries_once(self):
        with FixtureDirectory() as scope:
            marker = Path(scope.name, "proxy")
            command = [sys.executable, "-c", textwrap.dedent(f"""
                from pathlib import Path
                import signal, subprocess, sys

                marker = Path({str(marker)!r})
                if marker.exists():
                    print('retry')
                    sys.exit(0)
                proxy = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'],
                                         start_new_session=True)
                marker.write_text(str(proxy.pid))
                signal.pause()
            """)]
            build = offload.Offload("host", offload.parse(["check"]),
                                    {"CAGENTS_BUILD_TRANSPORT_TIMEOUT_SECONDS": "1"})
            with patch.object(offload, "say") as say:
                result = build.transfer(command, stdout=subprocess.PIPE)
            self.assertEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"retry\n")
            self.assertFalse(Path(f"/proc/{marker.read_text()}").exists())
            say.assert_called_once_with("transfer with host failed (status 124); retrying once")

    def test_a_transfer_keeps_its_local_slot_while_its_dead_client_is_drained(self):
        self.check_cancelled_transfer(nested=False)

    def test_a_gate_lets_an_adopted_transfer_finish_its_slot_cleanup(self):
        self.check_cancelled_transfer(nested=True)

    def test_a_local_git_phase_keeps_its_slot_through_child_cleanup(self):
        self.check_cancelled_transfer(nested=False, method="local_command")

    def check_cancelled_transfer(self, *, nested, method="transfer"):
        with FixtureDirectory() as scope:
            prefix = Path(scope.name, "sync.lock")
            transfer = textwrap.dedent("""
                import os, signal
                # TERM can arrive as soon as the PID becomes readable. Wait
                # synchronously so the drain receipt cannot interrupt its write.
                termination = {signal.SIGTERM}
                signal.pthread_sigmask(signal.SIG_BLOCK, termination)
                print(os.getpid(), flush=True)
                while True:
                    signal.sigwait(termination)
                    print("draining", flush=True)
            """)
            client = textwrap.dedent("""
                import runpy, sys
                import signal
                offload = runpy.run_path(sys.argv[1])
                environment = {
                    "CAGENTS_BUILD_LOCAL_SYNC_LOCK": sys.argv[2],
                    "CAGENTS_BUILD_LOCAL_SYNC_SLOTS": "1",
                }
                build = offload["Offload"]("host", offload["parse"](["check"]), environment)
                def run_build():
                    if sys.argv[4] == "True":
                        # Force the gate to adopt the independent supervisor.
                        signal.signal(signal.SIGTERM, signal.SIG_IGN)
                    run = getattr(build, sys.argv[5])
                    return build.local(lambda: run([sys.executable, "-c", sys.argv[3]]).returncode)
                build.run_build = run_build
                sys.exit(build.run())
            """)
            environment = {
                "CAGENTS_BUILD_LOCAL_SYNC_LOCK": str(prefix),
                "CAGENTS_BUILD_LOCAL_SYNC_SLOTS": "1",
            }
            command = [sys.executable, "-I", "-c", client, str(ROOT / "scripts/cargo-offload"),
                       str(prefix), transfer, str(nested), method]
            if nested:
                command = [sys.executable, "-I", str(ROOT / "scripts/cargo-gate-command.py"),
                           "/dev/null", *command]
            with subprocess.Popen(command, stdout=subprocess.PIPE) as process:
                try:
                    self.assertTrue(select.select([process.stdout], [], [], HANG_GUARD)[0])
                    transfer_pid = int(process.stdout.readline())
                    if nested:
                        process.terminate()
                    else:
                        process.kill()
                        process.wait(timeout=HANG_GUARD)
                    self.assertTrue(select.select([process.stdout], [], [], HANG_GUARD)[0])
                    self.assertEqual(process.stdout.readline(), b"draining\n")
                    with open(f"{prefix}.0") as lock:
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    # The supervisor holds stdout open through reaping.
                    self.assertTrue(select.select([process.stdout], [], [], HANG_GUARD)[0])
                    self.assertEqual(process.stdout.read(), b"")
                    self.assertFalse(Path(f"/proc/{transfer_pid}").exists())
                    process.wait(timeout=HANG_GUARD)
                    with offload.offload_client.local_phase(
                        environment, deadline=time.monotonic() + HANG_GUARD
                    ):
                        pass
                finally:
                    if process.poll() is None:
                        process.kill()

    def test_rsync_holds_the_remote_slot_and_refuses_a_superseded_lease(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name)
            proof = slot / "lease-live"
            rsync = slot / "rsync"
            rsync.write_text("#!/bin/sh\nprintf 'ready\\n'\nread -r line\n")
            rsync.chmod(0o700)
            build = offload.Offload("host", offload.parse(["check"]), {})
            build.slot_generation = "first"
            command = shlex.split(build.rsync_path(str(slot), upload=True).removeprefix("--rsync-path="))
            environment = os.environ | {"PATH": f"{slot}:{os.environ['PATH']}"}
            with proof.open("w") as lease:
                fcntl.flock(lease, fcntl.LOCK_EX)
                lease.write("first")
                lease.flush()
                with subprocess.Popen(command, env=environment, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE) as transfer:
                    try:
                        self.assertTrue(select.select([transfer.stdout], [], [], HANG_GUARD)[0])
                        self.assertEqual(transfer.stdout.readline(), b"ready\n")
                        lease.close()
                        with open(slot / "running") as running:
                            with self.assertRaises(BlockingIOError):
                                fcntl.flock(running, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        transfer.stdin.write(b"done\n")
                        transfer.stdin.flush()
                        self.assertEqual(transfer.wait(timeout=HANG_GUARD), 0)
                    finally:
                        transfer.stdin.close()
                (slot / "sources-sealed").write_text("first ")
                sealed = subprocess.run(command, env=environment, capture_output=True,
                                        stdin=subprocess.DEVNULL, timeout=HANG_GUARD)
                self.assertEqual(sealed.returncode, 255)
            # Even before its successor starts, a finished lease cannot
            # admit another rsync through a delayed channel.
            result = subprocess.run(command, env=environment, capture_output=True,
                                    stdin=subprocess.DEVNULL, timeout=HANG_GUARD)
            self.assertEqual(result.returncode, 255)
            self.assertEqual(result.stdout, b"")
            with proof.open("w") as successor:
                fcntl.flock(successor, fcntl.LOCK_EX)
                successor.write("second")
                successor.flush()
                result = subprocess.run(command, env=environment, capture_output=True,
                                        stdin=subprocess.DEVNULL, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 255)
                self.assertEqual(result.stdout, b"")

    def test_only_a_lost_connection_keeps_a_build_its_place_and_repeats_it(self):
        lives = "import os\nwhile block := os.read(0, 99): os.write(1, block)"
        for ending, lease, said, lost in (
                (offload.offload_client.LocalSyncCancelled(), lives, ".", False),
                (offload.offload_client.LocalSyncTimeout("timed out"), lives, ".", False),
                (offload.LeaseLost(), "import sys; sys.exit(255)", "", True),
                (offload.LeaseLost(), f"import sys; sys.exit({offload.EXPIRED})", ".", False),
                # Its command was killed there, or its connection was lost.
                (255, lives, ".", False),
                (255, "import sys; sys.exit(255)", "", True),
                ("cancelled", lives, "..", False)):
            with self.subTest(ending=ending, lease=lease), FixtureDirectory() as scope:
                build = offload.Offload("host", offload.parse(["check"]), {}, loopback=True)
                build.cancel_reader, build.cancel_writer = os.pipe()
                said_there = Path(scope.name, "said")

                def lease_slot(*_):
                    # What the lease hears, even once it has ended.
                    with open(said_there, "w") as output:
                        build.lease = scope.popen([sys.executable, "-c", lease], stdin=subprocess.PIPE,
                                                  stdout=output, text=True)
                    build.children.append(build.lease)
                    build.slot_generation = "generation"
                    return None, "slot"

                def work(*_):
                    if lease is not lives:
                        build.lease.wait(timeout=HANG_GUARD)
                    if ending == "cancelled":
                        build.cancel(signal.SIGTERM, None)
                        # Told before the command has ended.
                        wait_until(lambda: said_there.read_text() == "." or build.lease.poll() is not None)
                        return 128 + build.cancelled
                    if isinstance(ending, Exception):
                        raise ending
                    return ending

                finish = build.finish_lease
                told = []
                try:
                    with patch.object(build, "lease_slot", lease_slot), \
                            patch.object(build, "build", work), \
                            patch.object(build, "finish_lease", lambda: (told.append("."), finish())), \
                            patch.object(offload, "LEASE_FOLLOWS", 0.5), patch.object(offload, "say"), \
                            contextlib.suppress(offload.offload_client.LocalSyncCancelled,
                                                offload.offload_client.LocalSyncTimeout):
                        build.build_leased("base", "top", "workspace", "cwd", {})
                    self.assertEqual("".join(told), said)
                    self.assertEqual(build.repeatable(), lost)
                    build.cancelled = signal.SIGTERM
                    self.assertFalse(build.repeatable())
                    if lease is lives:
                        self.assertEqual(said_there.read_text(), said)
                finally:
                    os.close(build.cancel_reader)
                    os.close(build.cancel_writer)

    def test_a_run_channel_retries_before_sending_a_cargo_request(self):
        with FixtureDirectory() as scope:
            marker = Path(scope.name, "attempted")
            transport = [sys.executable, "-c", textwrap.dedent(f"""
                from pathlib import Path
                import json, sys

                marker = Path({str(marker)!r})
                if not marker.exists():
                    marker.touch()
                    sys.exit(255)
                print({offload.RUN_READY.decode().rstrip()!r}, flush=True)
                print(json.loads(sys.stdin.readline())['environment']['PROBE'], flush=True)
            """)]
            build = offload.Offload("host", offload.parse(["check"]), {}, loopback=True)
            build.cancel_reader, writer = os.pipe()
            try:
                with patch.object(build, "remote", return_value=transport), \
                        patch.object(offload, "say") as say:
                    child, status = build.start_command("slot", ".", ["check"],
                                                        {"environment": {"PROBE": "ok"}})
                self.assertEqual(status, 0)
                self.assertEqual(child.stdout.readline(), b"ok\n")
                self.assertEqual(child.wait(timeout=HANG_GUARD), 0)
                child.stdout.close()
                child.stdin.close()
                say.assert_called_once_with("connection to host failed before starting Cargo; retrying once")
            finally:
                os.close(build.cancel_reader)
                os.close(writer)


class EnclosingCheckout(unittest.TestCase):
    def test_empty_directories_are_skipped_and_repository_markers_are_found(self):
        enclosing_checkout = agent_scope()["enclosing_checkout"]
        with tempfile.TemporaryDirectory() as root:
            deep = Path(root, "a", "b", "c")
            deep.mkdir(parents=True)
            marker = Path(root, "a", ".git")
            (deep.parent / ".git").mkdir()
            marker.mkdir()
            self.assertIsNone(enclosing_checkout(str(deep)))
            (marker / "HEAD").touch()
            self.assertEqual(enclosing_checkout(str(deep)), str(marker))
            (marker / "HEAD").unlink()
            marker.rmdir()
            marker.write_text("gitdir: x")
            self.assertEqual(enclosing_checkout(str(deep)), str(marker))
            marker.unlink()
            marker.symlink_to("missing")
            self.assertEqual(enclosing_checkout(str(deep)), str(marker))
            marker.unlink()
            # The directory itself is not its own ancestor.
            Path(deep, ".git").write_text("gitdir: x")
            self.assertIsNone(enclosing_checkout(str(deep)))

    def test_an_unreadable_ancestor_is_still_treated_as_a_marker(self):
        enclosing_checkout = agent_scope()["enclosing_checkout"]
        with patch.object(os, "lstat", side_effect=PermissionError):
            self.assertEqual(enclosing_checkout("/fixture/parent/temp"), "/fixture/parent/.git")


class Clear(unittest.TestCase):
    def test_directories_left_without_permissions_are_removed(self):
        clear = agent_function("clear")
        with tempfile.TemporaryDirectory() as root:
            locked = Path(root, "t", "a", "target")
            (locked / "deep").mkdir(parents=True)
            (locked / "deep" / "file").write_text("")
            nested = locked / "deep"
            nested.chmod(0)
            locked.chmod(0)
            Path(root, "t").chmod(0)
            Path(root).chmod(0o755)
            clear(str(Path(root, "t")))
            self.assertFalse(Path(root, "t").exists())
            # Outside the tree, nothing changed.
            self.assertEqual(Path(root).stat().st_mode & 0o777, 0o755)


class TemporaryDirectory(unittest.TestCase):
    def scope(self):
        return agent_function("temporary_directory")

    def test_the_base_stays_within_the_fixtures_budget(self):
        temporary_directory = self.scope()
        with tempfile.TemporaryDirectory(dir="/var/tmp") as root:
            short = Path(root, "c")
            os.environ["CAGENTS_OFFLOAD_TEMPORARY_ROOT"] = str(short)
            self.addCleanup(os.environ.pop, "CAGENTS_OFFLOAD_TEMPORARY_ROOT")
            self.assertEqual(temporary_directory("/h/.cache/cagents-offload/ab/slot-2"),
                             str(short / "ab-2"))
            long = temporary_directory("/h/.cache/cagents-offload/a-very-long-repository/slot-2")
            self.assertLessEqual(len(long), max(28, len(str(short)) + 9))
            self.assertRegex(long, r"/[0-9a-f]{6}-2$")
            self.assertEqual(os.stat(short).st_mode & 0o777, 0o700)

    def test_tests_refuse_a_runtime_inside_the_passwd_home_before_creation(self):
        temporary_directory = offload_agent()["temporary_directory"]
        with tempfile.TemporaryDirectory() as root:
            home = Path(root, "account")
            runtime = home / "run"
            runtime.mkdir(parents=True, mode=0o700)
            settings = {"HOME": str(Path(root, "changed-home")), "XDG_RUNTIME_DIR": str(runtime)}
            with patch.dict(os.environ, settings, clear=True), patch.object(
                pwd, "getpwuid", return_value=SimpleNamespace(pw_dir=str(home))
            ):
                with self.assertRaisesRegex(ValueError, "inside a protected home"):
                    temporary_directory("/cache/repo/slot-0", tests=True)
            self.assertFalse((runtime / "cof").exists())

    def test_another_users_directory_is_not_used(self):
        temporary_directory = self.scope()
        with tempfile.TemporaryDirectory() as root:
            shared = Path(root, "shared")
            shared.mkdir(mode=0o755)
            shared.chmod(0o755)
            os.environ["CAGENTS_OFFLOAD_TEMPORARY_ROOT"] = str(shared)
            self.addCleanup(os.environ.pop, "CAGENTS_OFFLOAD_TEMPORARY_ROOT")
            self.assertEqual(temporary_directory("/h/x/slot-0"), "/h/x/slot-0/tmp")


class Settings(unittest.TestCase):
    def test_only_build_affecting_settings_without_local_paths_are_forwarded(self):
        environment = {
            "RUST_BACKTRACE": "1", "RUSTFLAGS": "-Dwarnings", "CARGO_TERM_COLOR": "always",
            "CARGO_PROFILE_DEV_DEBUG": "0", "CAGENTS_LIVE_TESTS": "0",
            "GHOSTTY_VT_OPTIMIZE": "ReleaseSafe", "GHOSTTY_VT_ARCHIVE_DIR": "/home/u/archives",
            "CAGENTS_STATE_DIR": "/home/u/state", "CAGENTS_BUILD_SLOTS": "2", "CAGENTS_BUILD_YIELD": "1",
            "CARGO_HOME": "/home/u/.cargo", "CARGO_TARGET_DIR": "/t", "CARGO_BUILD_JOBS": "12",
            "HOME": "/home/u", "PATH": "/usr/bin", "CAGENTS_SESSION_TOKEN": "t",
            "CAGENTS_LINEAR_API_KEY_WORK": "k", "CAGENTS_AGENT_PASSWORD": "p",
        }
        self.assertEqual(offload.forwarded_environment(environment), {
            "RUST_BACKTRACE": "1", "RUSTFLAGS": "-Dwarnings", "CARGO_TERM_COLOR": "always",
            "CARGO_PROFILE_DEV_DEBUG": "0", "CAGENTS_LIVE_TESTS": "0",
            "GHOSTTY_VT_OPTIMIZE": "ReleaseSafe", "CAGENTS_BUILD_YIELD": "1",
        })

    def test_settings_naming_files_here_are_found_and_script_settings_are_not(self):
        self.assertEqual(offload.path_settings({
            "CAGENTS_TEST_RETAINED_ACTOR_HELPER": "/t/cagentsd", "CAGENTS_LIVE_TESTS": "0",
            "CAGENTS_BUILD_LOCK": "/var/tmp/l", "TMPDIR": "/tmp/x", "CAGENTS_ZIG": "/z/zig",
            "CAGENTS_DEVELOPMENT_HOSTED_BY": "/run/user/1/cagents\n/run/user/1/nh-a/cagents-development-a",
            "CAGENTS_FIXTURE": "~/f", "CAGENTS_API_KEY_FILE": "/k",
            "CAGENTS_EVIDENCE_TASK": "/home/u/.local/state/cev/task",
            "CAGENTS_EVIDENCE_NATIVE_LOCK": "/var/tmp/native.lock"}),
            ["CAGENTS_FIXTURE", "CAGENTS_TEST_RETAINED_ACTOR_HELPER"])


class Sweep(unittest.TestCase):
    def test_only_unused_directories_of_ended_builds_are_removed(self):
        ended = subprocess.Popen(["true"])
        ended.wait()
        with tempfile.TemporaryDirectory(prefix="cof-", dir=SOCKET_ROOT) as root:
            names = {
                # An older gate's names, judged by age.
                "old": "cof-ssh-old", "fresh": "cof-ssh-fresh",
                # A build that ended a while ago, and one still waiting for
                # the host, however long, which never connected.
                "ended": f"cof-ssh-{ended.pid}-abc", "waiting": f"cof-ssh-{os.getpid()}-abc",
                # One that looks ended but used its directory just now, as a
                # build in another PID namespace does while it waits.
                "renewed": f"cof-ssh-{ended.pid}-ghi",
                # A connection that outlives its ended build for a while.
                "listening": f"cof-ssh-{ended.pid}-def",
            }
            paths = {key: Path(root, name) for key, name in names.items()}
            for path in paths.values():
                path.mkdir()
            Path(root, "unrelated").mkdir()
            listener = socket.socket(socket.AF_UNIX)
            self.addCleanup(listener.close)
            listener.bind(str(paths["listening"] / "m"))
            listener.listen()
            ancient = time.time() - 3600
            for key in ("old", "ended", "waiting", "listening"):
                os.utime(paths[key], (ancient, ancient))
            offload.sweep_connections(root)
            self.assertEqual(sorted(path.name for path in Path(root).iterdir()),
                             sorted([names["fresh"], names["waiting"], names["renewed"],
                                     names["listening"], "unrelated"]))


class ThisHost(unittest.TestCase):
    def test_where_builds_go_is_a_status_failure_cannot_give(self):
        script = str(ROOT / "scripts/cargo-offload")
        here = subprocess.run([script, "--host"], capture_output=True, text=True,
                              env=os.environ | {"CAGENTS_BUILD_REMOTE": "local"})
        self.assertEqual(here.returncode, offload.FALL_BACK)
        self.assertNotIn(here.returncode, (0, 1))

    @unittest.skipIf(offload.is_this_host("fw16"), "this is the default build host")
    def test_an_empty_build_host_setting_is_the_default_host(self):
        script = str(ROOT / "scripts/cargo-offload")
        default = subprocess.run([script, "--host"], capture_output=True, text=True,
                                 env=os.environ | {"CAGENTS_BUILD_REMOTE": ""})
        self.assertEqual((default.returncode, default.stdout), (0, "fw16\n"))


    def test_the_build_host_builds_in_its_own_slots_only_when_asked(self):
        script = str(ROOT / "scripts/cargo-offload")
        this = socket.gethostname()
        def where(**settings):
            result = subprocess.run([script, "--host"], capture_output=True, text=True,
                                    env=os.environ | {"CAGENTS_BUILD_REMOTE": this} | settings)
            return result.returncode, result.stdout
        self.assertEqual(where(), (offload.FALL_BACK, ""))
        self.assertEqual(where(CAGENTS_BUILD_REMOTE_LOOPBACK="0"), (offload.FALL_BACK, ""))
        self.assertEqual(where(CAGENTS_BUILD_REMOTE_LOOPBACK="1"), (0, f"{this}\tloopback\n"))
        # `local` still means this checkout's own build directory.
        self.assertEqual(where(CAGENTS_BUILD_REMOTE="local", CAGENTS_BUILD_REMOTE_LOOPBACK="1"),
                         (offload.FALL_BACK, ""))
        # Another host is reached as ever.
        self.assertEqual(where(CAGENTS_BUILD_REMOTE="192.0.2.1", CAGENTS_BUILD_REMOTE_LOOPBACK="1"),
                         (0, "192.0.2.1\n"))

    def test_a_loopback_runs_commands_and_copies_as_sshd_would(self):
        build = offload.Offload("fw16", None, {}, loopback=True)
        self.assertEqual(build.remote("exists", "/x")[:3],
                         [sys.executable, str(ROOT / "scripts/cargo-offload"), "--loopback-shell"])
        # There is no connection to share, or to end.
        build.share_connection()
        self.assertIsNone(build.control)
        script = str(ROOT / "scripts/cargo-offload")
        account = pwd.getpwuid(os.getuid())
        # A plain shell, whose configuration cannot add anything.
        caller = os.environ | {"CARGO_TARGET_DIR": "/caller/target", "CAGENTS_BUILD_LOCK": "/x",
                               "CAGENTS_BUILD_REMOTE_LOOPBACK_SHELL": "/bin/sh"}
        result = subprocess.run(
            [script, "--loopback-shell", "-o", "BatchMode=yes", "-o", "ControlPath=/x/m", "fw16",
             "pwd;", "env"],
            capture_output=True, text=True, env=caller, cwd="/", timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(lines[0], account.pw_dir)
        self.assertIn(f"HOME={account.pw_dir}", lines)
        # Nothing of the caller's build reaches the slot.
        self.assertFalse([line for line in lines if line.startswith(("CARGO_TARGET_DIR=", "CAGENTS_BUILD_"))])
        # A control command acts on no connection, and runs nothing.
        ended = subprocess.run([script, "--loopback-shell", "-O", "exit", "fw16"],
                               capture_output=True, text=True, timeout=60)
        self.assertEqual((ended.returncode, ended.stdout), (0, ""))

    def test_a_loopback_that_is_killed_ends_its_command_as_a_dropped_connection_would(self):
        script = str(ROOT / "scripts/cargo-offload")
        with tempfile.TemporaryDirectory(prefix="cagents-loopback-") as root:
            started, ended = Path(root) / "started", Path(root) / "ended"
            # Like the build host's agent: it ends what it started once its
            # input closes. The shell waits for it rather than exec it, as fish does.
            command = (f"python3 -c 'import sys; open(sys.argv[1], \"w\"); sys.stdin.read(); "
                       f"open(sys.argv[2], \"w\")' {started} {ended}; true")
            loopback = subprocess.Popen(
                [script, "--loopback-shell", "fw16", command], stdin=subprocess.PIPE,
                env=os.environ | {"CAGENTS_BUILD_REMOTE_LOOPBACK_SHELL": "/bin/sh"})
            self.addCleanup(loopback.stdin.close)
            wait_until(started.exists)
            # Long enough for an input closed early to show; under load this
            # can only miss that, never fail a working loopback.
            time.sleep(0.5)
            self.assertFalse(ended.exists())
            # This process still holds the loopback's input open, as a caller
            # whose stand-in for ssh was killed does.
            loopback.kill()
            loopback.wait(timeout=HANG_GUARD)
            wait_until(ended.exists)

    def test_this_hosts_names_and_addresses_build_here(self):
        self.assertTrue(offload.is_this_host(socket.gethostname()))
        self.assertTrue(offload.is_this_host("localhost"))
        self.assertTrue(offload.is_this_host("127.0.0.1"))
        self.assertFalse(offload.is_this_host("192.0.2.1"))


    def test_profiles_are_kept_and_this_hosts_build_settings_are_not(self):
        with tempfile.NamedTemporaryFile("w", suffix=".toml") as config:
            config.write(textwrap.dedent("""
                [build]
                jobs = 12
                build-dir = "/var/tmp/cargo-build{workspace-root}/target"
                [profile.dev]
                debug = "line-tables-only"
                incremental = true
                [profile.dev.package."*"]
                debug = 0
            """))
            config.flush()
            text = offload.profile_config(config.name)
        self.assertNotIn("jobs", text)
        self.assertNotIn("build-dir", text)
        import tomllib
        self.assertEqual(tomllib.loads(text), {"profile": {"dev": {
            "debug": "line-tables-only", "incremental": True, "package": {"*": {"debug": 0}}}}})

    def test_profiles_come_from_the_cargo_home_cargo_reads(self):
        self.assertEqual(offload.user_cargo_config({"CARGO_HOME": "/elsewhere/cargo"}),
                         "/elsewhere/cargo/config.toml")
        self.assertEqual(offload.user_cargo_config({"HOME": "/home/u"}), "/home/u/.cargo/config.toml")
        self.assertEqual(offload.user_cargo_config({"HOME": "/home/u", "CARGO_HOME": ""}),
                         "/home/u/.cargo/config.toml")
        # Cargo reads the legacy file in preference to config.toml.
        with tempfile.TemporaryDirectory(prefix="cagents-cargo-home-", dir="/var/tmp") as home:
            Path(home, "config.toml").touch()
            self.assertEqual(offload.user_cargo_config({"CARGO_HOME": home}), f"{home}/config.toml")
            Path(home, "config").touch()
            self.assertEqual(offload.user_cargo_config({"CARGO_HOME": home}), f"{home}/config")

    def test_a_missing_config_gives_no_profiles(self):
        self.assertEqual(offload.profile_config("/nonexistent/config.toml"), "")


STAND_IN_SSH = """#!/bin/sh
# Runs the remote command here, as ssh would on the build host.
for argument do
    if [ "$argument" = -G ]; then
        # Where the host is: an address that is not this machine's.
        printf 'hostname 192.0.2.1\\n'
        exit 0
    fi
done
while [ "$#" -gt 0 ]; do
    case $1 in
        -O) exit 0 ;;
        -o) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
# What the build host was asked to do, one line each, for tests that count.
[ -z "${STAND_IN_LOG-}" ] || printf '%s\n' "$*" >>"$STAND_IN_LOG"
[ "$1" != unreachable ] || exit 255
[ "$1" != silent ] || exec sleep 600
[ "$1" != broken ] || exit 1
if [ "$1" = marked ]; then
    # A host with a stray Git marker above its temporary directory.
    shift
    cd "$HOME"
    exec env -i HOME="$HOME" PATH="$STAND_IN_HOST_PATH" CARGO_HOME="$HOME/.cargo" RUSTUP_HOME="$RUSTUP_HOME" \
        CAGENTS_BUILD_SCOPE=0 CAGENTS_BUILD_LOCK="$HOME/shares.lock" CAGENTS_BUILD_SLOTS="${STAND_IN_SHARES:-4}" \
        CAGENTS_OFFLOAD_TEMPORARY_ROOT="$HOME/stray/cof" \
        sh -c "mkdir -p '$HOME/stray/.git' && touch '$HOME/stray/.git/HEAD' && $*"
fi
shift
cd "$HOME"
# Like sshd, start from a clean environment, the host's own search path and a
# session's own open-file limit: nothing of this one reaches the build host
# except what the command carries.
ulimit -Sn 256
# Its Cargo normally keeps intermediates outside the slot, as a build-dir
# setting in its configuration would, and inside its private home. The
# builds take their memory shares there, without a systemd scope.
stand_in_build_dir="$HOME/build{workspace-root}/target"
exec env -i HOME="$HOME" PATH="$STAND_IN_HOST_PATH" CARGO_HOME="$HOME/.cargo" \
    RUSTUP_HOME="$RUSTUP_HOME" \
    CARGO_BUILD_BUILD_DIR="${STAND_IN_BUILD_DIR:-$stand_in_build_dir}" \
    CAGENTS_OFFLOAD_SLOT_DISK_BYTES="${STAND_IN_SLOT_DISK_BYTES-}" \
    CAGENTS_BUILD_SCOPE=0 CAGENTS_BUILD_LOCK="$HOME/shares.lock" CAGENTS_BUILD_SLOTS="${STAND_IN_SHARES:-4}" \
    XDG_RUNTIME_DIR="${STAND_IN_RUNTIME-}" \
    CAGENTS_OFFLOAD_TEMPORARY_ROOT="${STAND_IN_TEMPORARY_ROOT-}" sh -c "$*"
"""


@unittest.skipUnless(shutil.which("cargo") and shutil.which("rsync"), "needs cargo and rsync")
class StandInHost(unittest.TestCase):
    """A tiny crate built through the gate on a stand-in build host."""

    def setUp(self):
        # The stand-in build host selects its own short scratch root,
        # independently of the caller's TMPDIR, as a remote host does.
        scratch = FixtureDirectory(prefix="", dir="/var/tmp")
        self.addCleanup(scratch.close)
        self.host_temporary_root = Path(scratch.name).resolve()
        self.scope = FixtureDirectory(prefix="cagents-offload-")
        self.addCleanup(self.scope.close)
        self.root = Path(self.scope.name)
        tools = self.root / "tools"
        tools.mkdir()
        # HOME changes below, so caller Python shims (such as mise's) may
        # no longer resolve their interpreter. Keep the test's own Python
        # first without changing which Cargo or rustup each side finds.
        python_tools = self.root / "python"
        python_tools.mkdir()
        (python_tools / "python3").symlink_to(Path(sys.executable).resolve())
        for name in ("build-host", "cargo-gate", "cargo-gate-command.py", "cargo-gate-rustc-guard",
                     "cargo-incremental-retry.py", "cargo-offload", "offload_client.py", "native_slots.py",
                     "git_ancestry.py", "memory-capped", "cargo_build_layout.py", "cargo_lease_timing.py",
                     "cargo_unit_store.py"):
            shutil.copy2(ROOT / "scripts" / name, tools / name)
        (tools / "ssh").write_text(STAND_IN_SSH)
        (tools / "ssh").chmod(0o755)
        self.gate = tools / "cargo-gate"
        self.host_home = self.root / "host"
        self.host_home.mkdir()
        self.crate = self.root / "crate"
        (self.crate / "src").mkdir(parents=True)
        (self.crate / "Cargo.toml").write_text(textwrap.dedent("""
            [package]
            name = "probe"
            version = "0.1.0"
            edition = "2021"
            [workspace]
        """))
        (self.crate / "src/main.rs").write_text('fn main() { println!("probe"); }\n')
        (self.crate / ".gitignore").write_text("/target\n")
        # A host's default toolchain may predate CARGO_BUILD_BUILD_DIR. Only
        # its channel: the stand-in host's rustup would download a component
        # that is missing into the toolchain other tests are using.
        (self.crate / "rust-toolchain.toml").write_text(f'[toolchain]\nchannel = "{TOOLCHAIN}"\n')
        self.scope.run(["git", "init", "-q"], cwd=self.crate, check=True)
        home = Path.home()
        # rustup's proxies, which find the toolchains through RUSTUP_HOME.
        self.cargo_bin = cargo_fixture.user_cargo_home() / "bin"
        # This end has a private Cargo home, and the stand-in host one in its
        # own home: the user's would bring their configuration and make Cargo
        # wait on, and report, the package-cache lock that every other build
        # on this machine takes.
        self.env = cargo_fixture.private_cargo_environment(self.root / "cargo-home", {
            key: value for key, value in os.environ.items()
            if not key.startswith("CAGENTS_BUILD_")
        }) | {
            "PATH": os.pathsep.join([str(python_tools), str(tools), os.environ["PATH"]]),
            # A build host's `cargo` is rustup's, as fw16's is, rather than
            # whatever wraps it first on this host's PATH: mise's shim, for
            # one, raises the open-file limit the build is meant to keep.
            "STAND_IN_HOST_PATH": os.pathsep.join([
                str(python_tools),
                str(self.cargo_bin),
                os.environ["PATH"]]),
            "CAGENTS_BUILD_LOCK": str(self.root / "slot.lock"),
            "CAGENTS_BUILD_LOCAL_SYNC_LOCK": str(self.root / "sync.lock"),
            # Builds here run in place, never in a scope of this host's.
            "CAGENTS_BUILD_SCOPE": "0",
            "CAGENTS_BUILD_REMOTE": "stand-in",
            "STAND_IN_TEMPORARY_ROOT": str(self.host_temporary_root),
            "CAGENTS_BUILD_REMOTE_SLOTS": "2",
            "CAGENTS_BUILD_SEED": "0",
            "CAGENTS_BUILD_FREE_FLOOR_GIB": "0",
            "CAGENTS_BUILD_REMOTE_FREE_FLOOR_GIB": "1",
            "CAGENTS_BUILD_REMOTE_RETRY_SECONDS": "1",
            "CAGENTS_BUILD_INSTALLED_GATE": "",
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(home / ".rustup")),
            "CARGO_BUILD_BUILD_DIR": str(self.root / "local-build"),
            "XDG_RUNTIME_DIR": str(self.root / "runtime"),
        }

    def gate_run(self, *arguments, env, timeout=120):
        return self.scope.run([str(self.gate), *arguments], cwd=self.crate, env=env,
                              capture_output=True, text=True, timeout=timeout)

    def remote_env(self):
        # The stand-in host's home holds the slots and its Cargo home; rustup
        # keeps the toolchains the environment names.
        return self.env | {"HOME": str(self.host_home)}

    def test_a_build_runs_remotely_and_its_executable_comes_back(self):
        result = self.gate_run("build", "--bin", "probe", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("building here", result.stderr)
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0/src"
        self.assertTrue((slot / "src/main.rs").is_file())
        self.assertTrue((slot / "target/debug/probe").is_file())
        executable = self.crate / "target/debug/probe"
        self.assertEqual(self.scope.run([executable], capture_output=True, text=True).stdout, "probe\n")
        # Nothing was built here.
        self.assertFalse((self.root / "local-build").exists())

    def test_host_helper_and_artifact_reader_travel_to_a_workspace_without_scripts(self):
        for name in ("cargo-host-test-helper.py", "cargo_artifacts.py"):
            shutil.copy2(ROOT / "scripts" / name, self.gate.parent / name)
        (self.crate / "Cargo.toml").write_text(textwrap.dedent("""
            [package]
            name = "cagents"
            version = "0.1.0"
            edition = "2021"
            [workspace]
            [features]
            host = []
            [[bin]]
            name = "cagentsd"
            path = "src/main.rs"
        """))
        (self.crate / "src/lib.rs").write_text(textwrap.dedent('''
            #[test]
            fn matched_helper_was_prepared() {
                let helper = std::env::var("CAGENTS_TEST_RETAINED_ACTOR_HELPER").unwrap();
                assert!(std::path::Path::new(&helper).is_absolute());
                let output = std::process::Command::new(helper).output().unwrap();
                assert!(output.status.success());
                assert_eq!(output.stdout, b"probe\\n");
            }
        '''))
        result = self.gate_run("test", "--features", "host", "--lib", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("matched_helper_was_prepared ... ok", result.stdout)
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0"
        self.assertEqual((slot / "tools/cargo_artifacts.py").read_bytes(),
                         (ROOT / "scripts/cargo_artifacts.py").read_bytes())
        self.assertFalse((slot / "src/scripts").exists())
        self.assertFalse((self.root / "local-build").exists())

    def test_host_helper_builds_the_daemons_package_and_the_command_line_beside_it(self):
        # The daemon is its own package; its tests find the shared library's
        # `cagents` beside cagentsd, so the helper builds both in one command.
        for name in ("cargo-host-test-helper.py", "cargo_artifacts.py"):
            shutil.copy2(ROOT / "scripts" / name, self.gate.parent / name)
        (self.crate / "src/main.rs").rename(self.crate / "src/cli.rs")
        (self.crate / "Cargo.toml").write_text(textwrap.dedent("""
            [package]
            name = "cagents"
            version = "0.1.0"
            edition = "2021"
            [workspace]
            members = ["crates/cagents-host"]
            [features]
            host = []
            [[bin]]
            name = "cagents"
            path = "src/cli.rs"
        """))
        daemon = self.crate / "crates/cagents-host"
        (daemon / "src").mkdir(parents=True)
        (daemon / "Cargo.toml").write_text(textwrap.dedent("""
            [package]
            name = "cagents-host"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            cagents = { path = "../..", features = ["host"] }
            [[bin]]
            name = "cagentsd"
            path = "src/main.rs"
        """))
        (daemon / "src/main.rs").write_text('fn main() { println!("probe"); }\n')
        (daemon / "src/lib.rs").write_text(textwrap.dedent('''
            #[test]
            fn matched_helper_and_command_line_were_prepared() {
                let helper = std::env::var("CAGENTS_TEST_RETAINED_ACTOR_HELPER").unwrap();
                let helper = std::path::Path::new(&helper);
                assert!(helper.is_absolute());
                assert_eq!(helper.file_name().unwrap(), "cagentsd");
                let output = std::process::Command::new(helper).output().unwrap();
                assert_eq!(output.stdout, b"probe\\n");
                let cli = std::process::Command::new(helper.with_file_name("cagents")).output().unwrap();
                assert_eq!(cli.stdout, b"probe\\n");
            }
        '''))
        result = self.gate_run("test", "-p", "cagents-host", "--lib", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("building the matched cagentsd and its cagents helper", result.stderr)
        self.assertIn("matched_helper_and_command_line_were_prepared ... ok", result.stdout)

    def assert_test_memory_cap(self, env):
        # Prove a real scope is available, without compiling or allocating.
        cap = ROOT / "scripts/memory-capped"
        report = 'cat "/sys/fs/cgroup$(sed -n "s/^0:://p" /proc/self/cgroup)/memory.max"'
        probe = self.scope.run([str(cap), "sh", "-c", report], capture_output=True, text=True,
                               env=os.environ | {"CAGENTS_MEMORY_MAX": "128M"}, timeout=60)
        if probe.returncode or probe.stdout.strip() != str(128 * 2**20):
            self.skipTest("needs an unconstrained user manager with working memory scopes")
        (self.crate / "src/lib.rs").write_text(r'''#[test]
fn bounded_allocation() {
    let group = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let group = group.lines().find_map(|line| line.strip_prefix("0::")).unwrap();
    let limit = std::fs::read_to_string(format!("/sys/fs/cgroup{group}/memory.max")).unwrap();
    assert_eq!(limit.trim(), "134217728", "offloaded tests lost their cap");
    // Even a broken cap cannot allocate without bound: stop at 512 MiB.
    let chunks: Vec<_> = (0..64).map(|_| vec![1u8; 8 * 1024 * 1024]).collect();
    std::hint::black_box(chunks);
}
''')
        env = env | {"CAGENTS_MEMORY_MAX": "128M", "CAGENTS_MEMORY_SWAP_MAX": "0"}
        built = self.gate_run("test", "--lib", "--no-run", env=env)
        self.assertEqual(built.returncode, 0, built.stderr)
        result = self.gate_run("test", "--lib", env=env)
        self.assertEqual(result.returncode, 137, result.stdout + result.stderr)
        self.assertIn("went over the limit", result.stderr)
        self.assertNotIn("offloaded tests lost their cap", result.stdout)

    def test_offloaded_tests_enforce_the_memory_cap(self):
        self.assert_test_memory_cap(self.remote_env())

    def test_loopback_tests_enforce_the_memory_cap(self):
        self.assert_test_memory_cap(self.loopback_env())

    def loopback_env(self):
        # The host's login shell, standing in for this one's: its home holds
        # the slots, and its own search path finds Cargo.
        shell = self.root / "tools/host-shell"
        settings = {
            "HOME": self.host_home, "PATH": self.env["STAND_IN_HOST_PATH"],
            "CARGO_HOME": self.host_home / ".cargo", "RUSTUP_HOME": self.env["RUSTUP_HOME"],
            "CARGO_BUILD_BUILD_DIR": f"{self.host_home}/build{{workspace-root}}/target",
            "CAGENTS_BUILD_SCOPE": "0", "CAGENTS_BUILD_LOCK": self.host_home / "shares.lock",
            "CAGENTS_BUILD_SLOTS": "4", "CAGENTS_OFFLOAD_TEMPORARY_ROOT": self.host_temporary_root,
        }
        shell.write_text("#!/bin/sh\n"
                         f"cd {shlex.quote(str(self.host_home))}\n"
                         "exec env -i " + " ".join(f"{name}={shlex.quote(str(value))}"
                                                   for name, value in settings.items())
                         + ' sh "$@"\n')
        shell.chmod(0o755)
        # Nothing may reach the host through ssh.
        (self.root / "tools/ssh").unlink()
        env = self.env | {"CAGENTS_BUILD_REMOTE": socket.gethostname(),
                          "CAGENTS_BUILD_REMOTE_LOOPBACK": "1",
                          "CAGENTS_BUILD_REMOTE_LOOPBACK_SHELL": str(shell),
                          "CARGO_TARGET_DIR": str(self.root / "evidence/target-after")}
        return env

    def test_the_build_host_builds_in_its_own_slots_through_a_loopback(self):
        env = self.loopback_env()
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0/src"
        result = self.gate_run("build", "--bin", "probe", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((slot / "target/debug/probe").is_file())
        # As native-evidence builds: one slot held for a script of builds.
        result = self.gate_run("exec", "--hold", "sh", "-c", "cargo build --release --bin probe",
                               env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((slot / "target/release/probe").is_file())
        for profile in ("debug", "release"):
            executable = self.root / "evidence/target-after" / profile / "probe"
            self.assertEqual(self.scope.run([executable], capture_output=True, text=True).stdout,
                             "probe\n")
        # Only the executables came back; the build output stays in the slot.
        self.assertEqual(sorted(path.name for path in (self.root / "evidence/target-after").rglob("*")
                                if path.is_file()), ["probe", "probe"])
        self.assertFalse((self.root / "local-build").exists())

    def test_a_worktree_builds_its_own_sources_in_a_slot_another_built_newer_ones_in(self):
        # Two worktrees of one repository share the slot. The second's copy
        # of a patched path dependency is older than the first's build there,
        # as a checkout made before the other's edit is: Cargo, judging path
        # dependencies by modification time, must still see it changed.
        def worktree(path, value, mtime=None):
            (path / "vendor/dep/src").mkdir(parents=True, exist_ok=True)
            (path / "src").mkdir(exist_ok=True)
            (path / "Cargo.toml").write_text(textwrap.dedent("""
                [package]
                name = "probe"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                dep = { path = "vendor/dep" }
                [workspace]
            """))
            (path / "vendor/dep/Cargo.toml").write_text(
                '[package]\nname = "dep"\nversion = "0.1.0"\nedition = "2021"\n')
            library = path / "vendor/dep/src/lib.rs"
            library.write_text(f"pub fn value() -> u32 {{ {value} }}\n")
            if mtime is not None:
                os.utime(library, (mtime, mtime))
            (path / "src/main.rs").write_text('fn main() { println!("{}", dep::value()); }\n')
            (path / ".gitignore").write_text("/target\n")
            if not (path / ".git").exists():
                self.scope.run(["git", "init", "-q"], cwd=path, check=True)

        worktree(self.crate, 11)
        other = self.root / "elsewhere" / "crate"
        other.mkdir(parents=True)
        worktree(other, 22, mtime=time.time() - 3600)
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1"}
        for path, expected in ((self.crate, "11\n"), (other, "22\n"), (self.crate, "11\n")):
            result = self.scope.run([str(self.gate), "run", "--quiet"], cwd=path, env=env,
                                    capture_output=True, text=True, timeout=120)
            self.assertEqual((result.returncode, result.stdout), (0, expected), result.stderr)
        # An unchanged worktree's next build there compiles nothing.
        result = self.scope.run([str(self.gate), "build"], cwd=self.crate, env=env,
                                capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("Compiling", result.stderr)

    def test_only_the_sources_that_changed_are_sent_again(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1", "CAGENTS_BUILD_TRACE": "1"}

        def sent():
            result = self.gate_run("build", env=env)
            self.assertEqual(result.returncode, 0, result.stderr)
            return [line.rpartition(": ")[2] for line in result.stderr.splitlines()
                    if "compared the sources" in line]

        # What was sent is compared again, which finds the copy whole.
        self.assertEqual(sent(), ["4 to send", "0 to send"])
        self.assertEqual(sent(), ["0 to send"])
        (self.crate / "src/main.rs").write_text('fn main() { println!("edited"); }\n')
        self.assertEqual(sent(), ["1 to send", "0 to send"])
        # A copy changed on the host, as a test writing in the checkout
        # there would, is sent again.
        (self.host_home / ".cache/cagents-offload/crate/slot-0/src/Cargo.toml").write_text("")
        self.assertEqual(sent(), ["1 to send", "0 to send"])
        # A directory there that is a file here is replaced.
        (self.host_home / ".cache/cagents-offload/crate/slot-0/src/notes").mkdir()
        (self.host_home / ".cache/cagents-offload/crate/slot-0/src/notes/old").write_text("")
        (self.crate / "notes").write_text("now a file\n")
        self.assertEqual(sent(), ["1 to send", "0 to send"])
        result = self.gate_run("run", "--quiet", env=env)
        self.assertEqual((result.returncode, result.stdout), (0, "edited\n"), result.stderr)

    def test_a_slot_records_what_it_built_from_which_sources(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1", "CAGENTS_BUILD_TRACE": "1"}
        (self.crate / "Cargo.lock").write_text(
            'version = 4\n\n[[package]]\nname = "probe"\nversion = "0.1.0"\n')

        def build(*arguments, status=0):
            result = self.gate_run(*arguments, env=env)
            self.assertEqual(result.returncode, status, result.stderr)
            distances = [line.rpartition(" at distance ")[2] for line in result.stderr.splitlines()
                         if " at distance " in line]
            return distances, "Compiling probe" in result.stderr

        # A new slot has built nothing; then it has built this command from
        # these sources, and Cargo agrees there is nothing to compile.
        self.assertEqual(build("build"), (["None"], True))
        self.assertEqual(build("build"), (["0"], False))
        # Another command it has not built counts as such until it has.
        self.assertEqual(build("test", "--no-run"), ([str(offload_agent()["UNBUILT"])], True))
        self.assertEqual(build("test", "--no-run"), (["0"], False))
        main = self.crate / "src/main.rs"
        main.write_text('fn main() { println!("edited"); }\n')
        self.assertEqual(build("build"), ([str(offload.group_weight("src:"))], True))
        # A build that failed stands for nothing built: the same sources'
        # library is still to build.
        main.write_text("fn main() { broken }\n")
        build("build", status=101)
        self.assertEqual(build("build", status=101), ([str(offload.group_weight("src:"))], True))
        main.write_text('fn main() { println!("edited"); }\n')
        build("build")
        self.assertEqual(build("build"), (["0"], False))

    def test_a_slot_synced_by_modification_time_rebuilds_its_sources_once(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1"}
        main = self.crate / "src/main.rs"
        original = main.read_text()
        main.write_text('fn main() { println!("other"); }\n')
        self.assertEqual(self.gate_run("build", env=env).returncode, 0)
        # A slot copied the old way: its copy now matches this checkout, with
        # this checkout's older time, but its build is of the other sources.
        # A gate from before copied this checkout's file with its own older
        # time into the slot and built nothing new; its lease wrote the
        # owner.
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0"
        self.assertTrue((slot / "synced-by-content").is_file())
        (slot / "owner").write_text("older-gate\n")
        old = time.time() - 3600
        for copy in (main, slot / "src/src/main.rs"):
            copy.write_text(original)
            os.utime(copy, (old, old))
        result = self.gate_run("run", "--quiet", env=env)
        self.assertEqual((result.returncode, result.stdout), (0, "probe\n"), result.stderr)
        result = self.gate_run("build", env=env)
        self.assertNotIn("Compiling", result.stderr)

    def test_the_program_inherits_none_of_the_builds_processes(self):
        (self.crate / "src/main.rs").write_text(
            'fn main() { let id = std::process::id(); print!("[{}]", std::fs::read_to_string('
            'format!("/proc/{id}/task/{id}/children")).unwrap().trim()); }\n')
        result = self.gate_run("run", "--quiet", env=self.remote_env())
        self.assertEqual((result.returncode, result.stdout), (0, "[]"), result.stderr)

    def test_a_programs_own_status_is_never_taken_for_building_here(self):
        # 75 is EX_TEMPFAIL, and also how cargo-offload says this host builds.
        (self.crate / "src/main.rs").write_text("fn main() { std::process::exit(75); }\n")
        result = self.gate_run("run", "--quiet", env=self.remote_env())
        self.assertEqual(result.returncode, 75, result.stderr)
        self.assertFalse((self.root / "local-build").exists())
        self.assertEqual(list(Path(self.env["XDG_RUNTIME_DIR"]).glob("cof-ssh-*")), [])

    def test_the_build_goes_where_the_gate_found_it_should(self):
        # cargo-offload would decide afresh that this host builds, as a slow
        # name lookup can, and exit 75 having built nothing.
        tools = self.root / "tools"
        (tools / "cargo-offload").rename(tools / "cargo-offload.real")
        (tools / "cargo-offload").write_text(textwrap.dedent(f"""\
            #!/bin/sh
            [ "$1" != --host ] || {{ echo stand-in; exit 0; }}
            CAGENTS_BUILD_REMOTE=local exec '{tools / "cargo-offload.real"}' "$@"
        """))
        (tools / "cargo-offload").chmod(0o755)
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?}", std::env::var("CAGENTS_BUILD_OFFLOAD_HOST").ok()); }\n')
        result = self.gate_run("run", "--quiet", env=self.remote_env())
        self.assertEqual((result.returncode, result.stdout), (0, "None\n"), result.stderr)
        self.assertTrue((self.host_home / ".cache/cagents-offload/crate/slot-0/src/target").is_dir())
        self.assertFalse((self.root / "local-build").exists())

    def commit(self, message):
        self.scope.run(["git", "add", "-A"], cwd=self.crate, check=True)
        self.scope.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "commit", "-qm", message], cwd=self.crate, check=True)
        return self.scope.run(["git", "rev-parse", "--short", "HEAD"], cwd=self.crate,
                              capture_output=True, text=True, check=True).stdout.strip()

    def stamp_of_a_build(self, env):
        result = self.gate_run("run", "--quiet", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_each_commit_restamps_the_executable_here_and_there(self):
        # The stamp reaches Cargo with its marker, which tells build.rs that
        # the checkout need not be read, wherever the build runs.
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?} {:?}", option_env!("CAGENTS_BUILD_METADATA"), '
            'option_env!("CAGENTS_BUILD_METADATA_SUPPLIED")); }\n')
        first = self.commit("first")
        for name, env in (("there", self.remote_env()),
                          ("here", self.env | {"CAGENTS_BUILD_REMOTE": "local"})):
            with self.subTest(name):
                self.assertEqual(self.stamp_of_a_build(env), f'Some("local.{first}") Some("1")')
        (self.crate / "README").write_text("second\n")
        second = self.commit("second")
        (self.crate / "README").write_text("edited\n")
        for name, env in (("there", self.remote_env()),
                          ("here", self.env | {"CAGENTS_BUILD_REMOTE": "local"})):
            with self.subTest(name):
                self.assertEqual(self.stamp_of_a_build(env),
                                 f'Some("local.{second}.dirty") Some("1")')

    def test_a_stamp_a_gate_left_behind_is_worked_out_again(self):
        # A program a gated `run` started inherits that build's stamp, and a
        # build it starts must not keep it; a stamp the caller chose is kept.
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?}", option_env!("CAGENTS_BUILD_METADATA")); }\n')
        sha = self.commit("first")
        inherited = {"CAGENTS_BUILD_METADATA": "local.stale", "CAGENTS_BUILD_METADATA_SUPPLIED": "1"}
        chosen = {"CAGENTS_BUILD_METADATA": "local.chosen"}
        for name, env in (("there", self.remote_env()),
                          ("here", self.env | {"CAGENTS_BUILD_REMOTE": "local"})):
            with self.subTest(name):
                self.assertEqual(self.stamp_of_a_build(env | inherited), f'Some("local.{sha}")')
                self.assertEqual(self.stamp_of_a_build(env | chosen), 'Some("local.chosen")')

    def test_the_program_a_gate_runs_keeps_the_callers_stamp_not_the_gates(self):
        # Else a bare Cargo the program starts would build with this stamp
        # after the checkout has moved on.
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?} {:?}", std::env::var("CAGENTS_BUILD_METADATA").ok(), '
            'std::env::var("CAGENTS_BUILD_METADATA_SUPPLIED").ok()); }\n')
        self.commit("first")
        here = self.env | {"CAGENTS_BUILD_REMOTE": "local"}
        for name, env, expected in (
                ("there", self.remote_env(), "None None"),
                ("here", here, "None None"),
                ("here, chosen", here | {"CAGENTS_BUILD_METADATA": "local.chosen"},
                 'Some("local.chosen") None'),
                ("here, in a slot", here, "None None")):
            with self.subTest(name):
                arguments = (["exec", "cargo", "run", "--quiet"] if name.endswith("slot")
                             else ["run", "--quiet"])
                result = self.gate_run(*arguments, env=env)
                self.assertEqual((result.returncode, result.stdout.strip()), (0, expected),
                                 result.stderr)

    def test_a_runner_of_the_callers_own_is_left_alone(self):
        # Two `cfg(..)` runners would fail the command.
        (self.crate / "src/main.rs").write_text('fn main() { println!("ran"); }\n')
        (self.crate / ".cargo").mkdir()
        (self.crate / ".cargo/config.toml").write_text(
            "[target.'cfg(all())']\nrunner = [\"env\", \"OWN_RUNNER=1\"]\n")
        self.commit("first")
        result = self.gate_run("run", "--quiet", env=self.env | {"CAGENTS_BUILD_REMOTE": "local"})
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "ran"), result.stderr)

    def test_cargo_in_an_exec_command_here_is_stamped_too(self):
        # Otherwise a build directory used by both would flip build.rs
        # between reading the checkout and not, recompiling the library.
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?}", option_env!("CAGENTS_BUILD_METADATA")); }\n')
        sha = self.commit("first")
        env = self.env | {"CAGENTS_BUILD_REMOTE": "local"}
        for command in (["sh", "-c", "cargo run --quiet"],
                        ["sh", "-c", f"'{self.gate}' exec cargo run --quiet"]):
            with self.subTest(command=command):
                result = self.gate_run("exec", *command, env=env)
                self.assertEqual((result.returncode, result.stdout.strip()),
                                 (0, f'Some("local.{sha}")'), result.stderr)

    def test_a_stamp_here_is_the_built_workspaces_not_the_current_directorys(self):
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?}", option_env!("CAGENTS_BUILD_METADATA")); }\n')
        sha = self.commit("first")
        other = self.root / "other"
        other.mkdir()
        self.scope.run(["git", "init", "-q"], cwd=other, check=True)
        self.scope.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "commit", "-q", "--allow-empty", "-m", "other"], cwd=other, check=True)
        result = self.scope.run(
            [str(self.gate), "run", "--quiet", "--manifest-path", str(self.crate / "Cargo.toml")],
            cwd=other, env=self.env | {"CAGENTS_BUILD_REMOTE": "local"},
            capture_output=True, text=True, timeout=120)
        self.assertEqual((result.returncode, result.stdout.strip()),
                         (0, f'Some("local.{sha}")'), result.stderr)

    def test_an_inherited_stamp_is_dropped_where_none_can_be_worked_out(self):
        (self.crate / "src/main.rs").write_text(
            'fn main() { println!("{:?} {:?}", option_env!("CAGENTS_BUILD_METADATA"), '
            'option_env!("CAGENTS_BUILD_METADATA_SUPPLIED")); }\n')
        shutil.rmtree(self.crate / ".git")
        inherited = {"CAGENTS_BUILD_METADATA": "local.stale", "CAGENTS_BUILD_METADATA_SUPPLIED": "1"}
        result = self.gate_run("run", "--quiet",
                               env=self.env | {"CAGENTS_BUILD_REMOTE": "local"} | inherited)
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "None None"),
                         result.stderr)

    def test_a_gate_without_its_offload_helper_does_not_build_here(self):
        (self.root / "tools/cargo-offload").unlink()
        result = self.gate_run("build", env=self.remote_env())
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("cargo-offload is missing", result.stderr)
        self.assertIn("CAGENTS_BUILD_REMOTE=local", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_run_builds_there_and_runs_the_program_here(self):
        (self.crate / "src/main.rs").write_text(textwrap.dedent("""
            fn main() {
                let arguments: Vec<String> = std::env::args().skip(1).collect();
                println!("{} {} {}", arguments.join(","), env!("CARGO_PKG_NAME"),
                         std::env::var("CARGO_MANIFEST_DIR").unwrap());
                println!("{}", std::fs::read_to_string("/proc/self/exe").is_ok());
                std::process::exit(3);
            }
        """))
        result = self.gate_run("run", "--bin", "probe", "--", "a", "b c", env=self.remote_env())
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertEqual(result.stdout.splitlines()[0], f"a,b c probe {self.crate.resolve()}")
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertFalse((self.root / "local-build").exists())

    def test_test_executables_and_their_messages_come_back_with_this_hosts_paths(self):
        (self.crate / "src/main.rs").write_text(
            'fn main() {}\n#[test]\nfn passes() { assert_eq!(1 + 1, 2); }\n')
        result = self.gate_run("test", "--no-run", "--message-format=json", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        messages = [json.loads(line) for line in result.stdout.splitlines()]
        executables = [message["executable"] for message in messages
                       if message.get("reason") == "compiler-artifact" and message.get("executable")]
        self.assertEqual(len(executables), 1, executables)
        # The harness is where Cargo here would have put it: in this host's
        # build directory, wherever the build host's Cargo keeps its own.
        self.assertTrue(executables[0].startswith(str(self.root / "local-build") + "/"),
                        executables[0])
        self.assertNotIn(str(self.host_home), result.stdout)
        self.assertTrue((self.host_home / "build").is_dir())
        run = self.scope.run([executables[0]], capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stdout)
        self.assertIn("test passes ... ok", run.stdout)

    def test_timing_reports_come_back(self):
        result = self.gate_run("build", "--timings", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.crate / "target/cargo-timings/cargo-timing.html").is_file())

    def test_path_options_in_the_checkout_are_translated(self):
        result = self.gate_run("build", "--manifest-path", "./Cargo.toml", "--target-dir",
                               "target/alternate", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.crate / "target/alternate/debug/probe").is_file())
        result = self.gate_run("check", f"--target-dir={self.root}/elsewhere", env=self.remote_env())
        self.assertEqual(result.returncode, 78, result.stderr)
        self.assertIn("is outside this checkout", result.stderr)
        self.assertFalse((self.root / "elsewhere").exists())

    def test_a_file_a_setting_names_in_the_target_reaches_the_tests(self):
        (self.crate / "src/main.rs").write_text(textwrap.dedent("""
            fn main() {}
            #[test]
            fn helper() {
                let helper = std::env::var("CAGENTS_PROBE_HELPER").unwrap();
                let output = std::process::Command::new(&helper).output().unwrap();
                assert_eq!(String::from_utf8_lossy(&output.stdout), "helper\\n", "{helper}");
            }
        """))
        helper = self.crate / "target/debug/helper"
        helper.parent.mkdir(parents=True)
        helper.write_text("#!/bin/sh\necho helper\n")
        helper.chmod(0o755)
        env = self.remote_env() | {"CAGENTS_PROBE_HELPER": str(helper)}
        result = self.gate_run("test", env=env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("test helper ... ok", result.stdout)
        result = self.gate_run("test", env=env | {"CAGENTS_PROBE_HELPER": "/bin/true"})
        self.assertEqual(result.returncode, 78, result.stderr)
        self.assertIn("CAGENTS_PROBE_HELPER names /bin/true, outside this checkout", result.stderr)

    def test_fixes_made_there_are_applied_here(self):
        main = self.crate / "src/main.rs"
        main.write_text('fn main() {\n    let mut value = 1;\n    println!("{value}");\n}\n')
        git = ["git", "-c", "user.name=t", "-c", "user.email=t@t"]
        self.scope.run(git + ["add", "-A"], cwd=self.crate, check=True)
        self.scope.run(git + ["commit", "-qm", "probe"], cwd=self.crate, check=True)
        main.write_text(main.read_text() + "// uncommitted\n")
        result = self.gate_run("fix", "--bin", "probe", env=self.remote_env())
        self.assertEqual(result.returncode, 78, result.stderr)
        self.assertIn("uncommitted changes", result.stderr)
        self.scope.run(["git", "checkout", "--", "src/main.rs"], cwd=self.crate, check=True)
        result = self.gate_run("fix", "--bin", "probe", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("    let value = 1;", main.read_text())
        self.assertIn("took back what the command wrote here: ", result.stderr)
        self.assertIn("src/main.rs", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_what_a_test_writes_in_the_checkout_there_comes_back(self):
        # As a recording test writes its fixture into the checkout it ran in.
        # The test also stands in for edits here while it runs: this host is
        # the stand-in build host, so it can write the checkout here directly.
        here = json.dumps(str(self.crate))
        (self.crate / "src/main.rs").write_text(textwrap.dedent("""
            fn main() {}
            #[test]
            fn records() {
                use std::os::unix::ffi::OsStrExt;
                if std::env::var_os("CAGENTS_PROBE_RECORD").is_none() {
                    return;
                }
                let there = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                // Rewritten in place at its old size and time, as a copy keeping them is.
                let kept = there.join("kept-time.txt");
                let time = std::fs::metadata(&kept).unwrap().modified().unwrap();
                std::fs::write(&kept, "modified\\n").unwrap();
                std::fs::File::options().write(true).open(&kept).unwrap().set_modified(time).unwrap();
                let odd = std::ffi::OsStr::from_bytes(b"odd\\xffname\\nline.txt");
                std::fs::create_dir_all(there.join("fixtures")).unwrap();
                std::fs::write(there.join("fixtures").join(odd), "odd\\n").unwrap();
                let here = std::path::Path::new(HERE);
                std::fs::create_dir_all(there.join("fixtures/wire")).unwrap();
                std::fs::write(there.join("fixtures/wire/129.json"), "recorded\\n").unwrap();
                std::fs::write(there.join("notes.txt"), "updated\\n").unwrap();
                std::fs::write(there.join("scratch.log"), "ignored\\n").unwrap();
                std::fs::write(there.join("edited.txt"), "there\\n").unwrap();
                std::fs::write(here.join("edited.txt"), "edited here\\n").unwrap();
                std::fs::write(there.join("raced.txt"), "there\\n").unwrap();
                std::fs::write(here.join("raced.txt"), "made here\\n").unwrap();
                assert!(std::env::var_os("CAGENTS_PROBE_FAIL").is_none(), "failing as asked");
            }
        """).replace("HERE", here))
        (self.crate / ".gitignore").write_text("/target\n*.log\n")
        (self.crate / "notes.txt").write_text("original\n")
        (self.crate / "edited.txt").write_text("original\n")
        (self.crate / "kept-time.txt").write_text("original\n")
        # Cargo writes the lockfile it makes, as it would here.
        result = self.gate_run("test", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("took back what the command wrote here: Cargo.lock\n", result.stderr)
        self.assertIn("[[package]]", (self.crate / "Cargo.lock").read_text())
        # This host's configured build directory is outside the slot.
        self.assertFalse(list(self.host_home.rglob("test-running")))
        # A command that writes nothing brings nothing back.
        result = self.gate_run("test", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("took back", result.stderr)
        self.assertFalse((self.crate / "fixtures").exists())
        self.assertEqual((self.crate / "notes.txt").read_text(), "original\n")

        for failing in (False, True):
            with self.subTest(failing=failing):
                for name in ("fixtures", "scratch.log", "raced.txt"):
                    shutil.rmtree(self.crate / name, ignore_errors=True)
                    with contextlib.suppress(FileNotFoundError):
                        (self.crate / name).unlink()
                (self.crate / "notes.txt").write_text("original\n")
                (self.crate / "edited.txt").write_text("original\n")
                (self.crate / "kept-time.txt").write_text("original\n")
                env = self.remote_env() | {"CAGENTS_PROBE_RECORD": "1"}
                if failing:
                    env["CAGENTS_PROBE_FAIL"] = "1"
                # Build output in the checkout, which this checkout does not ignore.
                result = self.gate_run("test", "--target-dir", "build-out", env=env)
                self.assertEqual(result.returncode, 101 if failing else 0,
                                 result.stdout + result.stderr)
                self.assertEqual((self.crate / "fixtures/wire/129.json").read_text(), "recorded\n")
                self.assertEqual((self.crate / "notes.txt").read_text(), "updated\n")
                self.assertEqual((self.crate / "kept-time.txt").read_text(), "modified\n")
                odd = os.path.join(os.fsencode(self.crate), b"fixtures", b"odd\xffname\nline.txt")
                with open(odd, "rb") as file:
                    self.assertEqual(file.read(), b"odd\n")
                self.assertFalse((self.crate / "build-out").exists())
                self.assertEqual([path.name for path in self.crate.iterdir()
                                  if path.name.startswith(".cagents-offload-")], [])
                self.assertIn("took back what the command wrote here", result.stderr)
                # Ignored here, so left there.
                self.assertFalse((self.crate / "scratch.log").exists())
                # What changed or appeared here meanwhile is newer.
                self.assertEqual((self.crate / "edited.txt").read_text(), "edited here\n")
                self.assertEqual((self.crate / "raced.txt").read_text(), "made here\n")
                self.assertIn("not taking edited.txt", result.stderr)
                self.assertIn("not taking raced.txt", result.stderr)
                self.assertFalse((self.root / "local-build").exists())

    def test_commands_that_compile_nothing_run_here_and_others_are_refused(self):
        result = self.gate_run("metadata", "--format-version", "1", "--no-deps", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["packages"][0]["name"], "probe")
        self.assertFalse((self.host_home / ".cache").exists())
        result = self.gate_run("install", "--path", ".", env=self.remote_env())
        self.assertEqual(result.returncode, 78, result.stderr)
        self.assertIn("`cargo install` may compile", result.stderr)

    def test_a_build_on_a_host_with_shims_names_their_data_directory(self):
        # A test there may move HOME, and a shim would then re-execute forever.
        shims = self.host_home / ".local/share/mise/shims"
        shims.mkdir(parents=True)
        main = self.crate / "src/main.rs"
        main.write_text('fn main() { println!("{}", env!("MISE_DATA_DIR")); }\n')
        result = self.gate_run("build", "--bin", "probe", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        printed = self.scope.run([self.crate / "target/debug/probe"], capture_output=True, text=True).stdout
        self.assertEqual(printed.strip(), str(shims.parent))

    def test_cargo_in_an_exec_command_builds_there(self):
        result = self.gate_run(
            "exec", "sh", "-ec",
            "cargo build --bin probe; cargo metadata --format-version 1 >/dev/null; "
            "cargo --help | grep -q 'Rust.s package manager'; command -v cargo",
            env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.strip().endswith("/cargo"))
        self.assertNotIn(os.path.dirname(shutil.which("cargo")), result.stdout)
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertTrue((self.host_home / ".cache/cagents-offload/crate/slot-0/src/target/debug/probe")
                        .is_file())
        self.assertFalse((self.root / "local-build").exists())
        # Its shim is gone afterwards.
        self.assertFalse(Path(result.stdout.strip()).exists())

    def leases(self, log):
        """How many slots the build host was asked to lease."""
        if not log.exists():
            return 0
        requests = [remote_payload(shlex.split(line)[-1])[1]
                    for line in log.read_text().splitlines() if "cargo-offload" in line]
        return sum(1 for request in requests if request[:1] == ["lease"])

    def test_a_caller_hears_that_its_place_is_kept_when_it_did_not_compile(self):
        main = self.crate / "src/main.rs"
        works = main.read_text()
        kept = "this failed before any test ran, so this checkout's next build within 15 minutes takes its place"
        main.write_text("fn main() { missing(); }\n")
        for command in (["check"], ["exec", "--hold", "cargo", "check"]):
            result = self.gate_run(*command, env=self.remote_env())
            self.assertEqual(result.returncode, 101, result.stderr)
            self.assertIn(kept, result.stderr)
        self.assertIn("if that one fails too, its place is given up", result.stderr)
        main.write_text(works + "#[test]\nfn fails() { panic!() }\n")
        result = self.gate_run("test", "--bin", "probe", env=self.remote_env())
        self.assertEqual(result.returncode, 101, result.stderr)
        self.assertNotIn(kept, result.stderr)

    def test_a_lanes_checks_are_quick_and_keep_their_place_on_a_warning(self):
        tools = self.gate.parent
        for name in ("cargo-lane", "cargo_tests.py", "cargo_warnings.py"):
            shutil.copy2(ROOT / "scripts" / name, tools / name)
        with open(self.crate / "src/main.rs", "a") as main:
            main.write("fn unused() {}\n")
        kept = "takes its place"
        # As `check:*` runs it without arguments.
        result = self.scope.run([str(tools / "cargo-lane"), "--then", "check --bins", "check", "--all-targets"],
                                cwd=self.crate, env=self.remote_env(), capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("1 warning from the workspace's crates", result.stderr)
        self.assertIn(kept, result.stderr)
        # As the development runner builds, whose later step failed.
        result = self.gate_run("exec", "--hold", "sh", "-c", "cargo check && exit 1", "build-products",
                               str(tools / "cargo-lane"), env=self.remote_env())
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertNotIn(kept, result.stderr)
        log = self.host_home / ".cache/cagents-offload/crate/leases.log"
        self.assertEqual([(lease["kind"], lease["quick"], lease["returned"])
                          for lease in map(json.loads, log.read_text().splitlines())],
                         [(offload.CHECKS, True, False), ("hold:cargo-lane", False, True)])

    def test_only_one_build_takes_the_place_of_a_lost_hold(self):
        lock = self.root / "lock"
        lock.touch()
        held = json.dumps({"host": "stand-in", "base": "base", "lock": str(lock), "since": 5})
        builds = [offload.Offload("stand-in", None, {offload.HELD: held}) for _ in range(2)]
        self.assertEqual([build.held("base") for build in builds], [None, None])
        self.assertEqual([build.since for build in builds], [5, None])

    def test_a_build_that_cannot_mark_a_lost_hold_gets_a_new_place(self):
        runtime = self.root / "read-only"
        runtime.mkdir()
        lock = runtime / "lock"
        lock.touch()
        runtime.chmod(0o500)
        self.addCleanup(runtime.chmod, 0o700)
        held = json.dumps({"host": "stand-in", "base": "base", "lock": str(lock), "since": 5})
        build = offload.Offload("stand-in", None, {offload.HELD: held})
        self.assertIsNone(build.held("base"))
        self.assertIsNone(build.since)

    def test_a_held_exec_builds_all_its_cargo_commands_in_one_lease(self):
        log = self.root / "requests"
        env = self.remote_env() | {"STAND_IN_LOG": str(log)}
        result = self.gate_run(
            "exec", "--hold", "sh", "-ec",
            "cargo build --bin probe; cargo build --release --bin probe; "
            "cargo metadata --format-version 1 >/dev/null; exit 7",
            env=env)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(self.leases(log), 1, log.read_text())
        self.assertNotIn("waiting", result.stderr)
        self.assertNotIn("this command", result.stderr)  # as when a hold ended early
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertTrue((self.crate / "target/release/probe").is_file())
        slots = self.host_home / ".cache/cagents-offload/crate"
        self.assertTrue((slots / "slot-0/src/target/release/probe").is_file())
        self.assertFalse((slots / "slot-1").exists())
        self.assertFalse((self.root / "local-build").exists())
        # The slot is free again, and nothing of the hold is left here.
        self.assertFalse(list((self.root / "runtime").glob("cagents-hold-*")))
        log.unlink()
        result = self.gate_run("build", "--bin", "probe", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.leases(log), 1)
        self.assertFalse((slots / "slot-1").exists())

    def test_a_hold_frees_its_slot_once_its_limit_is_up_while_its_command_goes_on(self):
        lock = self.host_home / ".cache/cagents-offload/crate/slot-0/lock"
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS": "3"}
        wait = ("import fcntl, json, os, sys\n"
                # Free there, and then known to be here.
                "for lock in sys.argv[1], json.loads(os.environ['CAGENTS_BUILD_OFFLOAD_HELD'])['lock']:\n"
                "    fcntl.flock(open(lock, 'a'), fcntl.LOCK_EX)\n"
                "print('freed')")
        result = self.gate_run("exec", "--hold", "python3", "-c", wait, str(lock), env=env)
        self.assertEqual((result.returncode, result.stdout), (0, "freed\n"), result.stderr)
        self.assertEqual(result.stderr.count("the hold of a build slot on stand-in ended after 3 seconds"), 1,
                         result.stderr)
        self.assertNotIn("lost the connection", result.stderr)

    def test_a_waiting_build_shows_it_is_there_and_lines_up_again_if_it_could_not(self):
        script = self.gate.parent / "cargo-offload"
        source = script.read_text()
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0"
        slot.mkdir(parents=True)
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1",
                                   "CAGENTS_BUILD_REMOTE_RETRY_SECONDS": "1"}
        for sign, outcome in ((0.5, "waiting for a build slot"), (60, "had not heard from this build")):
            with self.subTest(sign=sign), open(slot / "lock", "a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                script.write_text(source.replace("CALLER_SILENCE = 180\nCALLER_SIGN = 30\n",
                                                 f"CALLER_SILENCE = 4\nCALLER_SIGN = {sign}\n"))
                self.assertNotEqual(script.read_text(), source)
                build = self.scope.popen([str(self.gate), "check"], cwd=self.crate, env=env,
                                         stderr=subprocess.PIPE, text=True)
                waiting = offload.Lines(build.stderr)
                said = []
                while outcome not in "\n".join(said):
                    said.append(waiting.next(HANG_GUARD))
                if sign < 4:
                    # Long enough to have been taken for gone.
                    with self.assertRaises(TimeoutError):
                        waiting.next(7)
                    self.assertIsNone(build.poll())
                fcntl.flock(lock, fcntl.LOCK_UN)
                self.assertEqual(build.wait(timeout=120), 0, said)
                grants = (slot.parent / "leases.log").read_text().splitlines()
                self.assertEqual(json.loads(grants[-1])["returned"], sign > 4)

    def test_a_build_that_can_wait_says_so_and_who_is_ahead_now(self):
        script = self.gate.parent / "cargo-offload"
        source = script.read_text()
        script.write_text(source.replace("LINE_TOLD = 5 * 60\n", "LINE_TOLD = 0.5\n"))
        self.assertNotEqual(script.read_text(), source)
        base = self.host_home / ".cache/cagents-offload/crate"
        slot = base / "slot-0"
        slot.mkdir(parents=True)
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1", "CAGENTS_BUILD_IDLE": "queued"}
        place = RemoteRun.places(self)
        with open(slot / "lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            first, later = place(base, "first"), place(base, "later")
            first.enter()
            build = self.scope.popen([str(self.gate), "check"], cwd=self.crate, env=env,
                                     stderr=subprocess.PIPE, text=True)
            waiting = offload.Lines(build.stderr)
            def said(*words):
                while (line := waiting.next(HANG_GUARD)) is not None:
                    if all(word in line for word in words):
                        return
                self.fail(f"the build ended before it said {words}")
            said("behind 1 other build;", "CAGENTS_BUILD_IDLE=queued", "2 hours")
            first.step_out()
            said("still waiting", "next in line")
            later.enter()
            said("still waiting", "behind 1 other build")
            later.step_out()
        self.assertEqual(build.wait(timeout=120), 0)

    def losing_ssh(self, unnoticed=0):
        """Has every connection of the moment be lost once the file it returns is there, which the build host
        notices `unnoticed` seconds later."""
        ssh = self.gate.parent / "ssh"
        ssh.rename(self.gate.parent / "ssh-there")
        drop = self.root / "drop"
        ssh.write_text(textwrap.dedent(f"""\
            #!/usr/bin/python3
            import os, select, subprocess, sys
            drop = {str(drop)!r}
            later = os.path.exists(drop)
            there = subprocess.Popen([{str(self.gate.parent / "ssh-there")!r}, *sys.argv[1:]],
                                     stdin=subprocess.PIPE)
            incoming = [0]
            while there.poll() is None:
                if not later and os.path.exists(drop):
                    subprocess.Popen(["sleep", "{unnoticed}"], pass_fds=[there.stdin.fileno()], stdin=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    there.stdin.close()
                    sys.exit(255)
                if select.select(incoming, [], [], 0.05)[0]:
                    block = os.read(0, 65536)
                    try:
                        if block:
                            there.stdin.write(block)
                            there.stdin.flush()
                        else:
                            incoming = []
                            there.stdin.close()
                    except OSError:
                        incoming = []
            sys.exit(there.returncode if there.returncode >= 0 else 1)
        """))
        ssh.chmod(0o755)
        return drop

    def test_a_lost_connection_repeats_only_what_compiles_and_gave_no_output(self):
        drop = self.losing_ssh()
        log = self.host_home / ".cache/cagents-offload/crate/leases.log"
        # Clippy isn't installed for this toolchain everywhere, so a plain build stands for what repeats.
        for command, tries in ((["build"], 2), (["test"], 1),
                               (["check", "--message-format=json"], 1)):
            with self.subTest(command=command):
                drop.unlink(missing_ok=True)
                runs = self.root / f"runs-{command[0]}"
                # Its first run goes on until it is ended.
                (self.crate / "build.rs").write_text(textwrap.dedent(f"""
                    use std::io::Write;
                    fn main() {{
                        let runs = {json.dumps(str(runs))};
                        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(runs).unwrap();
                        file.write_all(b"run\\n").unwrap();
                        if std::fs::read(runs).unwrap().len() == 4 {{
                            std::thread::sleep(std::time::Duration::from_secs(120));
                        }}
                    }}
                """))
                granted = len(log.read_text().splitlines()) if log.exists() else 0
                build = self.scope.popen([str(self.gate), *command], cwd=self.crate, env=self.remote_env(),
                                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                wait_until(lambda: runs.exists() or build.poll() is not None, timeout=120)
                drop.touch()
                _, said = build.communicate(timeout=120)
                self.assertEqual(build.returncode, 0 if tries == 2 else 255, said)
                self.assertEqual(runs.read_text(), "run\n" * tries, said)
                self.assertEqual(said.count("so it runs again"), tries - 1, said)
                grants = [json.loads(line)["returned"] for line in log.read_text().splitlines()[granted:]]
                self.assertEqual(len(grants), tries)
                self.assertEqual(grants[1:], [True] * (tries - 1))

    def test_the_build_after_a_hold_lost_its_connection_has_its_place(self):
        drop = self.losing_ssh(unnoticed=15)
        log = self.host_home / ".cache/cagents-offload/crate/leases.log"
        result = self.gate_run("exec", "--hold", "sh", "-c", f"cargo check && touch {drop} && sleep 1 && cargo check",
                               env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([json.loads(line)["returned"] for line in log.read_text().splitlines()], [False, True],
                         result.stderr)
        self.assertEqual(result.stderr.count("lost the connection to stand-in, and with it the build slot"), 1,
                         result.stderr)

    def test_a_hold_whose_last_build_lost_the_connection_says_so(self):
        drop = self.losing_ssh()
        result = self.gate_run("exec", "--hold", "sh", "-c", f"cargo check && touch {drop} && exit 255",
                               env=self.remote_env())
        self.assertEqual(result.returncode, 255, result.stderr)
        self.assertIn("lost the connection to stand-in, and with it the build slot", result.stderr)

    def test_a_build_whose_hold_ends_before_cargo_ran_leases_its_own_slot(self):
        lock = self.root / "lock"
        held = json.dumps({"host": "stand-in", "base": "base", "lock": str(lock), "since": 5,
                           "slot": "/home/someone/slot-1", "generation": "1"})
        for fails, asked, ends, status in (
                ("begin", False, True, None), ("sync", False, True, None),
                # Cargo was asked to run, or the hold goes on.
                ("sync", True, True, 255), ("begin", False, False, 255)):
            with self.subTest(fails=fails, asked=asked, ends=ends), open(lock, "w") as holder:
                lock.with_name("lock.reclaimed").unlink(missing_ok=True)
                fcntl.flock(holder, fcntl.LOCK_EX)
                build = offload.Offload("stand-in", offload.parse(["test"]), {offload.HELD: held}, loopback=True)
                build.cancel_reader, writer = os.pipe()
                self.addCleanup(os.close, build.cancel_reader)
                self.addCleanup(os.close, writer)

                # As its holder does, a moment after the build noticed.
                end = threading.Timer(0.3, fcntl.flock, (holder, fcntl.LOCK_UN))

                def fail():
                    if asked:
                        build.command = "asked"
                    if ends:
                        end.start()
                    return 255

                def transfer(*_, **__):
                    return subprocess.CompletedProcess([], fail() if fails == "begin" else 0)

                with patch.object(build, "transfer", transfer), \
                        patch.object(build, "build", lambda *_: fail()), \
                        patch.object(offload, "LEASE_FOLLOWS", 1 if not ends else HANG_GUARD):
                    self.assertEqual(build.build_held(build.held("base"), "base", "top", "workspace", "cwd", {}),
                                     status)
                if ends:
                    end.join()
                self.assertEqual(build.since, 5 if status is None else None)

    def build_under_hold(self, held, *changed):
        """A gated build inside a hold whose lock is `held` and whose record
        has `changed` applied; returns its result and how many leases it took."""
        log = self.root / "requests"
        log.unlink(missing_ok=True)
        lock = self.root / "runtime" / "cagents-hold-held" / "lock"
        lock.parent.mkdir(parents=True, exist_ok=True)
        base = "~/.cache/cagents-offload/crate"
        record = {"host": "stand-in", "base": base, "top": str(self.crate.resolve()),
                  "slot": f"{self.host_home}/.cache/cagents-offload/crate/slot-1", "marker": None,
                  "generation": "1", "lock": str(lock)} | dict(changed)
        env = self.remote_env() | {"STAND_IN_LOG": str(log),
                                   "CAGENTS_BUILD_OFFLOAD_HELD": json.dumps(record)}
        with open(lock, "w") as holder:
            if held:
                fcntl.flock(holder, fcntl.LOCK_EX)
            result = self.gate_run("build", "--bin", "probe", env=env)
        return result, self.leases(log) if log.exists() else 0

    def test_a_build_leases_its_own_slot_once_a_hold_has_ended(self):
        result, leases = self.build_under_hold(False)
        self.assertEqual((result.returncode, leases), (0, 1), result.stderr)
        self.assertFalse((self.host_home / ".cache/cagents-offload/crate/slot-1").exists())

    def test_a_build_its_hold_cannot_serve_is_refused_and_never_waits(self):
        for changed, reason in (
                (("base", "~/.cache/cagents-offload/other"), "for the repository other"),
                (("host", "elsewhere"), "holds a build slot on elsewhere"),
                (("generation", None), "predates lease fencing"),
                *((("slot", slot), "does not name it") for slot in (
                    "/home/someone/slot-1/../other", "/home/someone/../slot-1",
                    "/home/someone/slot-1/src", "~/.cache/cagents-offload/crate/slot-1", "slot-1"))):
            with self.subTest(changed=changed):
                result, leases = self.build_under_hold(True, changed)
                self.assertEqual((result.returncode, leases), (78, 0), result.stderr)
                self.assertIn(reason, result.stderr)
                if "fencing" not in reason:
                    self.assertIn("`cargo-gate exec` without --hold", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_a_build_that_cannot_take_its_turn_in_a_hold_is_refused(self):
        directory = self.root / "runtime" / "cagents-hold-held"
        (directory / "lock.builds").mkdir(parents=True)
        result, leases = self.build_under_hold(True)
        self.assertEqual((result.returncode, leases), (78, 0), result.stderr)
        self.assertIn("could not take a turn in the build slot", result.stderr)
        self.assertIn("`cargo-gate exec` without --hold", result.stderr)

    def test_a_lease_asks_for_the_workspaces_the_host_is_to_keep(self):
        log = self.root / "requests"
        env = self.remote_env() | {"STAND_IN_LOG": str(log), "CAGENTS_BUILD_REMOTE_WORKSPACES": "7"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        requests = [remote_payload(shlex.split(line)[-1])[1]
                    for line in log.read_text().splitlines() if "cargo-offload" in line]
        # The agent reads it as its fifteenth argument.
        self.assertEqual([request[14] for request in requests if request[:1] == ["lease"]], ["7"])

    def test_a_hold_builds_another_checkout_in_its_slot(self):
        # On a host of one slot, a lease for the other checkout would wait
        # for the hold around it.
        other = self.root / "elsewhere" / "crate"
        (other / "src").mkdir(parents=True)
        for name in ("Cargo.toml", ".gitignore"):
            (other / name).write_text((self.crate / name).read_text())
        (other / "src/main.rs").write_text('fn main() { println!("other"); }\n')
        self.scope.run(["git", "init", "-q"], cwd=other, check=True)
        log = self.root / "requests"
        env = self.remote_env() | {"STAND_IN_LOG": str(log), "CAGENTS_BUILD_REMOTE_SLOTS": "1",
                                   "CAGENTS_BUILD_REMOTE_RETRY_SECONDS": "1"}
        result = self.gate_run(
            "exec", "--hold", "sh", "-ec",
            'cargo build; cd "$1"; cargo build; "$2" exec --hold cargo test; cargo run --quiet; '
            'cd "$3"; cargo run --quiet', "sh", str(other), str(self.gate), str(self.crate),
            env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines()[-2:], ["other", "probe"])
        self.assertEqual(self.leases(log), 1, log.read_text())
        self.assertNotIn("waiting", result.stderr)
        # Each checkout has its own executable.
        for checkout, said in ((self.crate, "probe\n"), (other, "other\n")):
            executable = checkout / "target/debug/probe"
            self.assertEqual(self.scope.run([executable], capture_output=True, text=True).stdout, said)

    def test_tests_in_a_hold_run_in_its_slot(self):
        # On a host of one slot, tests leasing a slot of their own would wait
        # for the hold around them.
        log = self.root / "requests"
        env = self.remote_env() | {"STAND_IN_LOG": str(log), "CAGENTS_BUILD_REMOTE_SLOTS": "1",
                                   "STAND_IN_BUILD_DIR": "{workspace-root}/target/build"}
        result = self.gate_run(
            "exec", "--hold", "sh", "-ec",
            "cargo build --bin probe; cargo test; cargo build --bin probe",
            env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.leases(log), 1, log.read_text())
        self.assertFalse(list(self.host_home.rglob("test-running")))

    def test_tests_in_a_hold_stop_under_a_stray_git_marker_and_builds_do_not(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "marked"}
        result = self.gate_run("exec", "--hold", "sh", "-c",
                               "cargo build --bin probe || exit 1; cargo test; echo \"tests $?\"",
                               env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("tests 78", result.stdout)
        self.assertIn(f"cargo-gate: {self.host_home}/stray/.git on marked puts the tests inside a Git checkout;",
                      result.stderr)
        self.assertTrue((self.crate / "target/debug/probe").is_file())

    def test_cargo_in_an_exec_command_reaches_cargo_through_a_wrapper(self):
        # Like mise's shim, the wrapper runs the next `cargo` on PATH after its
        # own directory, which inside the command is the gate's shim.
        wrappers = self.root / "wrappers"
        wrappers.mkdir()
        (wrappers / "cargo").write_text(textwrap.dedent("""\
            #!/bin/sh
            here=$(dirname "$0")
            IFS=:
            for entry in $PATH; do
                [ "$entry" != "$here" ] && [ -x "$entry/cargo" ] && exec "$entry/cargo" "$@"
            done
            exit 127
        """))
        (wrappers / "cargo").chmod(0o755)
        env = self.remote_env()
        # Rustup's Cargo follows the wrapper, ahead of any wrapper of this
        # host's own, which would look for the next `cargo` the same way.
        env["PATH"] = os.pathsep.join(
            [str(wrappers), str(self.cargo_bin), env["PATH"]])
        result = self.gate_run("exec", "sh", "-ec", "cargo build --bin probe",
                               env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertFalse((self.root / "local-build").exists())

    def test_cargo_in_an_exec_command_reached_by_path_does_not_compile_here(self):
        cargo = str(self.cargo_bin / "cargo")
        for command in (f"'{cargo}' build --bin probe", '"$CARGO_PATH" build --bin probe',
                        # A print rustc makes while linking does not stop it compiling.
                        f"RUSTFLAGS=--print=native-static-libs '{cargo}' build --bin probe"):
            with self.subTest(command=command):
                result = self.gate_run("exec", "sh", "-ec", command,
                                       env=self.remote_env() | {"CARGO_PATH": cargo}, timeout=60)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("would compile on this host", result.stderr)
                # Cargo made its directories here, and compiled nothing.
                self.assertEqual([path for path in self.root.rglob("probe*")
                                  if path.is_file() and "host" not in path.parts], [])
        # Cargo's own queries of rustc still answer.
        result = self.gate_run("exec", "sh", "-ec", f"'{cargo}' metadata --format-version 1 "
                               ">/dev/null && printf ok", env=self.remote_env(), timeout=60)
        self.assertEqual((result.returncode, result.stdout), (0, "ok"), result.stderr)

    def test_a_compiler_run_directly_in_an_exec_command_does_not_compile_here(self):
        env = self.remote_env()
        env["PATH"] = os.pathsep.join([str(self.cargo_bin), env["PATH"]])
        before = sorted(self.crate.iterdir())
        for command in ("rustc src/main.rs", "rustc --crate-name probe --edition=2021 src/main.rs",
                        "rustdoc src/main.rs"):
            with self.subTest(command=command):
                result = self.gate_run("exec", "sh", "-ec", command, env=env, timeout=60)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("would compile on this host", result.stderr)
                # Neither `main` nor `doc` was made.
                self.assertEqual(sorted(self.crate.iterdir()), before)
        # Cargo reached by path documents through the `rustdoc` on PATH,
        # which no RUSTC_WRAPPER covers: rustup's own, were it beside the
        # guard's `rustc`, would have Cargo run the toolchain's by path.
        cargo = str(self.cargo_bin / "cargo")
        result = self.gate_run("exec", "sh", "-ec", f"PATH=\"$PATH:{self.cargo_bin}\" '{cargo}' doc --no-deps",
                               env=self.remote_env(), timeout=60)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn("`rustdoc` run directly inside `cargo-gate exec` would compile on this host", result.stderr)
        self.assertEqual(list(self.root.rglob("probe/index.html")), [])
        # What only asks the compiler something still answers, from the
        # compiler that would have run.
        result = self.gate_run("exec", "sh", "-ec", "rustc -vV; rustdoc --version; rustc --print sysroot",
                               env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("host: ", result.stdout)
        self.assertIn("rustdoc ", result.stdout)

    def shell_program(self):
        # Exercise Offload.launch with a real Cargo-built program, which runs
        # the commands after the remote lease and its children have ended.
        (self.crate / "src/main.rs").write_text(textwrap.dedent("""
            fn main() {
                let status = std::process::Command::new("sh")
                    .args(std::env::args().skip(1)).status().unwrap();
                std::process::exit(status.code().unwrap_or(127));
            }
        """))

    def test_a_program_run_inside_exec_reenters_the_gate_for_named_cargo(self):
        self.shell_program()
        result = self.gate_run(
            "exec", "cargo", "run", "--quiet", "--", "-ec",
            "cargo build --bin probe; cargo metadata --format-version 1 >/dev/null",
            env=self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def logging_rustc_wrapper(self):
        wrapper = self.root / "rustc-wrapper"
        wrapper.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >>"$WRAPPER_LOG"\nexec "$@"\n')
        wrapper.chmod(0o755)
        return {"RUSTC_WRAPPER": str(wrapper), "PROBE_WRAPPER": str(wrapper),
                "WRAPPER_LOG": str(self.root / "wrapper-log")}

    def test_a_program_run_inside_exec_cannot_compile_through_absolute_cargo(self):
        self.shell_program()
        # The program's $CARGO is the first `cargo` on this host's PATH. A
        # shim such as mise's, outside a directory where it manages Rust,
        # looks `cargo` up on PATH again, finds the gate's and builds on the
        # build host, so nothing reaches the guard. rustup's Cargo, first
        # here as on the build host, compiles here.
        cargo = str(self.cargo_bin / "cargo")
        env = self.remote_env() | self.logging_rustc_wrapper()
        env["PATH"] = os.pathsep.join([os.path.dirname(cargo), env["PATH"]])
        result = self.gate_run(
            "exec", "cargo", "run", "--quiet", "--", "-ec",
            '"$RUSTC_WRAPPER" rustc -vV >/dev/null; printf %s "$CARGO"; "$CARGO" build --bin probe',
            env=env)
        self.assertEqual(result.stdout, cargo, result.stderr)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn("would compile on this host", result.stderr)
        self.assertEqual([path for path in (self.root / "local-build").rglob("probe*")
                          if path.is_file()], [])
        # The guard still hands queries to the caller's saved wrapper.
        queries = (self.root / "wrapper-log").read_text()
        self.assertIn("-vV", queries)
        self.assertNotIn("--crate-name probe ", queries)

    def test_a_program_run_inside_exec_cannot_run_a_compiler_directly(self):
        self.shell_program()
        env = self.remote_env()
        env["PATH"] = os.pathsep.join([str(self.cargo_bin), env["PATH"]])
        result = self.gate_run("exec", "cargo", "run", "--quiet", "--", "-ec",
                               "rustc -vV >/dev/null; rustc src/main.rs -o built-here", env=env)
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn("`rustc` run directly inside `cargo-gate exec` would compile on this host",
                      result.stderr)
        self.assertFalse((self.crate / "built-here").exists())

    def test_a_program_run_outside_exec_keeps_the_callers_environment(self):
        self.shell_program()
        result = self.gate_run(
            "run", "--quiet", "--", "-ec",
            'test "$RUSTC_WRAPPER" = "$PROBE_WRAPPER"; '
            'test -z "${CAGENTS_BUILD_EXEC_SHIMS-}"; '
            '"$RUSTC_WRAPPER" rustc -vV >/dev/null',
            env=self.remote_env() | self.logging_rustc_wrapper())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("-vV", (self.root / "wrapper-log").read_text())

    def test_documentation_opens_here(self):
        (self.crate / "src/lib.rs").write_text("//! Probe documentation.\n")
        opened = self.root / "opened"
        browser = self.root / "browser"
        browser.write_text(f"#!/bin/sh\nprintf '%s' \"$1\" >{opened}\n")
        browser.chmod(0o755)
        result = self.gate_run("doc", "--no-deps", "--open",
                               env=self.remote_env() | {"BROWSER": str(browser)})
        self.assertEqual(result.returncode, 0, result.stderr)
        deadline = time.monotonic() + HANG_GUARD
        while not opened.exists():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.1)
        page = Path(opened.read_text())
        self.assertTrue(page.is_file(), page)
        self.assertTrue(str(page).startswith(str(self.crate.resolve())), page)

    def test_documentation_comes_back(self):
        (self.crate / "src/lib.rs").write_text("//! Probe documentation.\n")
        result = self.gate_run("doc", "--no-deps", env=self.remote_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.crate / "target/doc/probe/index.html").is_file())

    def test_credentials_stay_here(self):
        (self.crate / "build.rs").write_text(textwrap.dedent("""
            fn main() {
                println!("cargo:rerun-if-env-changed=CAGENTS_SESSION_TOKEN");
                if std::env::var_os("CAGENTS_SESSION_TOKEN").is_some() {
                    panic!("a credential reached the build host");
                }
            }
        """))
        env = self.remote_env() | {"CAGENTS_SESSION_TOKEN": "secret-value"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("building here", result.stderr)

    def test_removed_sources_leave_the_slot_and_build_output_stays(self):
        extra = self.crate / "src/extra.rs"
        extra.write_text("// untracked, not ignored\n")
        self.assertEqual(self.gate_run("check", env=self.remote_env()).returncode, 0)
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0/src"
        self.assertTrue((slot / "src/extra.rs").exists())
        extra.unlink()
        self.assertEqual(self.gate_run("check", env=self.remote_env()).returncode, 0)
        self.assertFalse((slot / "src/extra.rs").exists())
        self.assertTrue((slot / "target").is_dir())

    def test_unavailable_runtime_refuses_tests_before_using_the_in_home_slot(self):
        runtime = self.host_temporary_root / "absent"
        env = self.remote_env() | {
            "STAND_IN_RUNTIME": str(runtime),
            "STAND_IN_TEMPORARY_ROOT": "",
        }
        slot = self.host_home / ".cache/cagents-offload/crate/slot-0"
        result = self.gate_run("test", env=env)
        self.assertEqual(result.returncode, 78, result.stdout + result.stderr)
        self.assertIn("no safe temporary directory for offloaded tests", result.stderr)
        self.assertIn("XDG_RUNTIME_DIR on the build host", result.stderr)
        self.assertIn(str(runtime / "cof"), result.stderr)
        self.assertIn("No such file or directory", result.stderr)
        self.assertTrue(slot.is_dir())
        self.assertFalse((slot / "tmp").exists())

        for arguments in [("check",), ("test", "--no-run")]:
            with self.subTest(arguments=arguments):
                result = self.gate_run(*arguments, env=env)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((slot / "tmp").is_dir())

    def test_temporary_files_go_in_the_slot_and_do_not_outlive_the_next_command(self):
        tmp = self.host_temporary_root
        (self.crate / "build.rs").write_text(textwrap.dedent(f"""
            fn main() {{
                let dir = std::env::temp_dir();
                assert_eq!(dir.parent(), Some(std::path::Path::new({json.dumps(str(tmp))})));
                assert!(dir.to_str().unwrap().ends_with("-0"), "{{}}", dir.display());
                std::fs::write(dir.join("left-behind"), "").unwrap();
                println!("cargo:rerun-if-changed=build.rs");
            }}
        """))
        env = self.remote_env()
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        [slot_tmp] = tmp.iterdir()
        self.assertTrue((slot_tmp / "left-behind").exists())
        (self.crate / "src/main.rs").write_text('fn main() { println!("changed"); }\n')
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((slot_tmp / "left-behind").exists())

    def test_the_build_may_open_as_many_files_as_the_host_allows(self):
        # However low the caller's soft limit, and the stand-in session's
        # 256, the build gets the hard limit.
        (self.crate / "build.rs").write_text(textwrap.dedent("""
            fn main() {
                let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
                let line = limits.lines().find(|l| l.starts_with("Max open files")).unwrap();
                let fields: Vec<_> = line.split_whitespace().collect();
                assert_eq!(fields[3], fields[4], "{line}");
                println!("cargo:rerun-if-changed=build.rs");
            }
        """))
        hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
        result = self.scope.run(
            [str(self.gate), "check"], cwd=self.crate, env=self.remote_env(),
            capture_output=True, text=True, timeout=120,
            preexec_fn=lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (512, hard)))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("building here", result.stderr)

    def test_a_failing_build_keeps_cargos_exit_status(self):
        (self.crate / "src/main.rs").write_text("fn main() { missing(); }\n")
        result = self.gate_run("check", env=self.remote_env())
        self.assertEqual(result.returncode, 101)
        self.assertIn("missing", result.stderr)

    def test_an_unreachable_host_is_waited_for_within_the_admission_budget(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "unreachable",
                                   "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "3"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertEqual(result.stderr.count("unreachable is unreachable; waiting for it"), 1,
                         result.stderr)
        self.assertIn("set CAGENTS_BUILD_REMOTE=local to build here instead", result.stderr)
        self.assertIn("build admission timed out: unreachable is unreachable", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_a_host_that_comes_back_takes_the_build(self):
        # Unreachable for the first two tries.
        tries = self.root / "tries"
        ssh = self.root / "tools/ssh"
        ssh.write_text(ssh.read_text().replace(
            '[ "$1" != unreachable ] || exit 255',
            '[ "$1" != unreachable ] || exit 255\n'
            f'[ "$1" != flaky ] || {{ echo >>{tries}; [ $(wc -l <{tries}) -gt 2 ] || exit 255; }}'))
        result = self.gate_run("build", env=self.remote_env() | {"CAGENTS_BUILD_REMOTE": "flaky"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("flaky is unreachable; waiting for it", result.stderr)
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertFalse((self.root / "local-build").exists())

    def test_a_host_that_does_not_answer_is_waited_for(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "silent",
                                   "CAGENTS_BUILD_REMOTE_ANSWER_SECONDS": "1",
                                   "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "4"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("silent did not answer within 1s; waiting for it", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_a_lease_that_fails_on_the_host_fails_the_command(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "broken"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 69, result.stderr)
        self.assertIn("broken could not lease a build slot (status 1); set CAGENTS_BUILD_REMOTE=local",
                      result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_tests_stop_under_a_stray_git_marker_and_other_commands_do_not(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "marked"}
        # Every slot is busy: the refusal must not wait for one.
        slots = self.host_home / ".cache/cagents-offload/crate"
        held = []
        for index in range(2):
            (slots / f"slot-{index}").mkdir(parents=True)
            held.append(open(slots / f"slot-{index}/lock", "a"))
            fcntl.flock(held[-1], fcntl.LOCK_EX)
        result = self.gate_run("test", env=env, timeout=HANG_GUARD)
        for lock in held:
            lock.close()
        self.assertEqual(result.returncode, 78, result.stderr)
        self.assertIn(f"cargo-gate: {self.host_home}/stray/.git on marked puts the tests inside a Git checkout;",
                      result.stderr)
        self.assertNotIn("waiting", result.stderr)
        self.assertFalse((self.root / "local-build").exists())
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_local_builds_here_silently(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": "local"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "local-build").exists())

    def test_a_host_below_its_disk_floor_is_waited_for(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_FREE_FLOOR_GIB": str(10**7),
                                   "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "3"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertRegex(result.stderr, r"stand-in has \d+ GiB free, below its 10000000 GiB floor; waiting")
        self.assertFalse((self.root / "local-build").exists())

    def test_the_build_host_itself_builds_here(self):
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE": socket.gethostname()}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "local-build").exists())

    def test_a_build_gets_admission_while_tests_keep_their_workspace(self):
        def worktree(path, text):
            (path / "src").mkdir(parents=True, exist_ok=True)
            for name in ("Cargo.toml", ".gitignore", "src/main.rs"):
                (path / name).write_text((self.crate / name).read_text())
            (path / "fixture.txt").write_text(text)
            if not (path / ".git").exists():
                self.scope.run(["git", "init", "-q"], cwd=path, check=True)
        worktree(self.crate, "first")
        other = self.root / "elsewhere" / "crate"
        worktree(other, "second")
        (self.crate / "tests").mkdir()
        (self.crate / "tests/slow.rs").write_text(textwrap.dedent("""
            #[test]
            fn slow() {
                let exe = std::env::current_exe().unwrap();
                let bytes = std::fs::read(&exe).unwrap();
                let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                let scratch = std::env::temp_dir().join("test-scratch");
                std::fs::write(&scratch, "first").unwrap();
                std::fs::write(exe.with_file_name("started"), "").unwrap();
                let finish = exe.with_file_name("finish");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                while !finish.exists() {
                    assert!(std::time::Instant::now() < deadline, "never told to finish");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                assert_eq!(std::fs::read(&exe).unwrap(), bytes);
                assert_eq!(std::fs::read_to_string(scratch).unwrap(), "first");
                assert_eq!(std::fs::read_to_string(root.join("fixture.txt")).unwrap(), "first");
                std::fs::write(root.join("recorded.txt"), "first").unwrap();
            }
        """))
        env = self.remote_env() | {"CAGENTS_BUILD_REMOTE_SLOTS": "1",
                                   "STAND_IN_BUILD_DIR": "{workspace-root}/target/build",
                                   "STAND_IN_SLOT_DISK_BYTES": "0"}
        testing = self.scope.popen([str(self.gate), "test", "--test", "slow"], cwd=self.crate,
                                   env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        base = self.host_home / ".cache/cagents-offload/crate"
        deadline = time.monotonic() + 120
        while not (started := next((base / "slot-0").rglob("started"), None)):
            self.assertIsNone(testing.poll(), "the tests ended before they were seen running")
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.1)
        try:
            # The next build completes under the one-slot limit while the
            # first test still holds its sources, outputs, and scratch files.
            building = self.scope.run([str(self.gate), "build", "--bin", "probe"],
                                      cwd=other, env=env, capture_output=True, text=True, timeout=60)
            self.assertEqual(building.returncode, 0, building.stderr)
            self.assertIsNone(testing.poll(), "the test ended before the next build")
            self.assertEqual((base / "slot-1/src/fixture.txt").read_text(), "second")
            self.assertFalse((self.crate / "recorded.txt").exists())
        finally:
            started.with_name("finish").touch()
        out, err = testing.communicate(timeout=60)
        self.assertEqual(testing.returncode, 0, out + err)
        self.assertEqual((self.crate / "recorded.txt").read_text(), "first")
        self.assertFalse((other / "recorded.txt").exists())
        holds = [json.loads(row) for row in (base / "holds.log").read_text().splitlines()]
        self.assertEqual([row["kind"] for row in holds], ["build:1", "test:1:run"])
        timing = holds[-1]
        self.assertLess(timing["build_slot_held_ms"], timing["held"] * 1000)
        self.assertGreater(timing["phases"]["run_ms"], 0)

    def test_a_worktree_returns_to_the_slot_it_used_last(self):
        env = self.remote_env()
        slots = self.host_home / ".cache/cagents-offload/crate"
        self.assertEqual(self.gate_run("check", env=env).returncode, 0)
        (slots / "slot-0/owner").write_text("another checkout\n")
        (slots / "slot-1").mkdir(parents=True, exist_ok=True)
        (slots / "slot-1/owner").write_text(f"{os.uname().nodename}:{self.crate.resolve()}\n")
        self.assertEqual(self.gate_run("check", env=env).returncode, 0)
        self.assertTrue((slots / "slot-1/src/src/main.rs").exists())

    def test_a_build_of_a_running_train_says_so_to_the_build_host(self):
        for command in (["add", "--all"],
                        ["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "crate"],
                        ["worktree", "add", "-q", "--detach", ".worktrees/merge-train"]):
            self.scope.run(["git", *command], cwd=self.crate, check=True)
        # As a running train does; tests/merge_train.py checks that with the train's own lock.
        held = self.crate / ".git/merge-train/lock"
        held.parent.mkdir()
        with open(held, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for checkout in (self.crate / ".worktrees/merge-train", self.crate):
                result = self.scope.run([str(self.gate), "check"], cwd=checkout, env=self.remote_env(),
                                        capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 0, result.stderr)
        leases = (self.host_home / ".cache/cagents-offload/crate/leases.log").read_text().splitlines()
        self.assertEqual([json.loads(lease)["train"] for lease in leases], [True, False])

    def test_a_linked_worktree_lists_the_executables_brought_back_for_the_pruner(self):
        # A pruner beside the gate, which says how it was started.
        started = self.root / "started"
        os.mkfifo(started)
        reader = os.open(started, os.O_RDONLY | os.O_NONBLOCK)
        self.addCleanup(os.close, reader)
        (self.gate.parent / "prune-build-dirs").write_text(
            f"import json, sys\nopen({str(started)!r}, 'w').write(json.dumps(sys.argv[1:]))\n")
        (self.crate / ".gitignore").write_text("target\n.worktrees\n")
        common = self.crate.resolve() / ".git"
        admin = common / "worktrees/lane"
        # No pruner can take the worktree's lock while the host builds.
        (self.crate / "build.rs").write_text(textwrap.dedent(f"""
            fn main() {{
                println!("cargo:rerun-if-changed=src");
                let lane = std::path::Path::new({json.dumps(str(admin))});
                let free = !lane.exists()
                    || std::process::Command::new("flock").arg("-n").arg(lane).arg("true").status().unwrap().success();
                println!("cargo:rustc-env=LANE_FREE={{free}}");
            }}
        """))
        (self.crate / "src/main.rs").write_text('fn main() { println!("{}", env!("LANE_FREE")); }\n')
        for command in (["add", "--all"],
                        ["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "crate"]):
            self.scope.run(["git", *command], cwd=self.crate, check=True)

        def build(checkout):
            result = self.scope.run([str(self.gate), "build", "--bin", "probe"], cwd=checkout,
                                    env=self.remote_env(), capture_output=True, text=True, timeout=120)
            self.assertEqual(result.returncode, 0, result.stderr)

        build(self.crate)
        self.assertTrue((self.crate / "target/debug/probe").is_file())
        self.assertEqual(list(common.rglob("cagents-offloaded.json")), [])
        self.assertTrue(select.select([reader], [], [], 60)[0])
        arguments = json.loads(os.read(reader, 65536))
        self.assertEqual(arguments[:3], ["--apply", "--offloaded", str(common)])

        self.scope.run(["git", "worktree", "add", "-q", "--detach", ".worktrees/lane"], cwd=self.crate, check=True)
        lane = self.crate / ".worktrees/lane"
        # As a format check leaves in a target nothing was built in.
        (lane / "target").mkdir()
        (lane / "target/.check-format-cache").write_text("{}")
        schedule = common / "cagents-offloaded/started"
        # Its own source, so the slot runs the build script again rather than keep the first checkout's answer.
        with open(lane / "src/main.rs", "a") as source:
            source.write("// The worktree's own.\n")
        first = schedule.stat().st_mtime_ns
        build(lane)
        executable = lane / "target/debug/probe"
        self.assertEqual(self.scope.run([executable], capture_output=True, text=True).stdout, "false\n")
        status = executable.stat()
        listed = {"debug/probe": [status.st_size, status.st_mtime_ns, status.st_ctime_ns, status.st_ino]}
        path = admin / "cagents-offloaded.json"
        self.assertEqual(json.loads(path.read_text()), listed)
        # A build that brings back what is here already is a use of it too.
        os.utime(path, (1, 1))
        build(lane)
        self.assertGreater(path.stat().st_mtime, 1)
        self.assertEqual(json.loads(path.read_text()), listed)
        # Within the interval, neither started the pruner again.
        self.assertEqual(schedule.stat().st_mtime_ns, first)

    def test_the_admission_budget_bounds_the_wait_for_a_build_host_slot(self):
        slots = self.host_home / ".cache/cagents-offload/crate"
        held = []
        for index in range(2):
            (slots / f"slot-{index}").mkdir(parents=True)
            lock = open(slots / f"slot-{index}/lock", "a")
            self.addCleanup(lock.close)
            fcntl.flock(lock, fcntl.LOCK_EX)
            held.append(lock)
        # The budget also covers the gate's setup, so it leaves a slow start room
        # to reach the wait it bounds.
        # The limit on what runs in a slot does not count the wait for one.
        env = self.remote_env() | {"CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "10",
                                   "CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS": "1"}
        # The slots stay held and without a budget the gate waits for ever, so
        # returning at all, timed out, shows the budget ended the wait.
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("waiting for a build slot on stand-in", result.stderr)
        self.assertIn("cargo-gate: build admission timed out", result.stderr)
        self.assertFalse((self.root / "local-build").exists())

    def test_the_build_host_admits_a_build_by_its_memory_shares_there(self):
        # The host has a single share, which a build started there holds.
        # The caller's own share settings do not reach the host.
        shares = open(self.host_home / "shares.lock", "a")
        self.addCleanup(shares.close)
        fcntl.flock(shares, fcntl.LOCK_EX)
        env = self.remote_env() | {"STAND_IN_SHARES": "1", "CAGENTS_BUILD_SLOTS": "8",
                                   "CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "10"}
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.assertIn("waiting for 1 of the 1 build memory shares on", result.stderr)
        self.assertIn("cargo-gate: build admission timed out", result.stderr)
        fcntl.flock(shares, fcntl.LOCK_UN)
        result = self.gate_run("check", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("waiting", result.stderr)

    def test_an_invalid_share_count_is_refused_before_the_build_host_is_asked(self):
        log = self.root / "requests"
        env = self.remote_env() | {"STAND_IN_LOG": str(log), "CAGENTS_BUILD_SHARES": "two"}
        result = self.gate_run("check", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CAGENTS_BUILD_SHARES must be a positive integer", result.stderr)
        self.assertFalse(log.exists(), log.read_text() if log.exists() else "")

    def test_remote_commands_leave_no_core_dumps_unless_asked(self):
        (self.crate / "src/main.rs").write_text(textwrap.dedent("""
            fn main() {}
            #[test]
            fn limit() {
                let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
                let line = limits.lines().find(|line| line.starts_with("Max core file size")).unwrap();
                println!("core={}", line.split_whitespace().nth(4).unwrap());
            }
        """))
        soft, hard = resource.getrlimit(resource.RLIMIT_CORE)
        if hard == 0:
            self.skipTest("core dumps are disabled outright here")

        def allow_cores():
            resource.setrlimit(resource.RLIMIT_CORE, (hard, hard))

        for env, expected in ((self.remote_env(), "core=0"),
                              (self.remote_env() | {"CAGENTS_BUILD_REMOTE_CORE_DUMPS": "1"},
                               "core=" + ("unlimited" if hard == resource.RLIM_INFINITY else str(hard)))):
            result = self.scope.run([str(self.gate), "test", "--", "--nocapture"], cwd=self.crate,
                                    env=env, capture_output=True, text=True, timeout=120,
                                    preexec_fn=allow_cores)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(expected, result.stdout)

    def test_the_admission_budget_does_not_time_the_build(self):
        started, release, deadline_file = (self.root / name for name in
                                           ("build-started", "release-build", "admission-deadline"))
        self.addCleanup(release.touch)
        (self.crate / "build.rs").write_text(textwrap.dedent(f"""
            fn main() {{
                std::fs::write({json.dumps(str(started) + '.tmp')}, "ready").unwrap();
                std::fs::rename({json.dumps(str(started) + '.tmp')}, {json.dumps(str(started))}).unwrap();
                while !std::path::Path::new({json.dumps(str(release))}).exists() {{
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }}
            }}
        """))
        # Capture the gate's actual deadline during metadata, before admission.
        # The generous startup budget is not the assertion: the barrier proves
        # that an admitted build stays alive across that exact deadline.
        wrapper = self.root / "record-cargo"
        cargo = str(self.cargo_bin / "cargo")
        wrapper.write_text(
            "#!/usr/bin/python3\nimport os,pathlib,sys\n"
            "deadline = os.environ.get('CAGENTS_BUILD_ADMISSION_DEADLINE')\n"
            f"path = pathlib.Path({str(deadline_file)!r})\n"
            "if deadline:\n"
            "    temporary = path.with_suffix('.tmp')\n"
            "    temporary.write_text(deadline)\n"
            "    temporary.replace(path)\n"
            f"os.execv({cargo!r}, [{cargo!r}, *sys.argv[1:]])\n"
        )
        wrapper.chmod(0o755)
        env = self.remote_env() | {"CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS": "30",
                                  "CAGENTS_BUILD_CARGO": str(wrapper)}
        client = self.scope.popen([str(self.gate), "check"], cwd=self.crate, env=env,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(client.stdout.close)
        self.addCleanup(client.stderr.close)
        try:
            wait_until(lambda: started.exists() or client.poll() is not None, timeout=120)
            self.assertTrue(started.exists(), client.communicate(timeout=HANG_GUARD) if client.poll() is not None else "build never started")
            deadline = int(deadline_file.read_text())
            while time.monotonic_ns() <= deadline:
                self.assertIsNone(client.poll(), "admitted build ended before release")
                time.sleep(0.05)
            self.assertIsNone(client.poll(), "admission deadline also timed the build")
        finally:
            release.touch()
        stdout, stderr = client.communicate(timeout=120)
        self.assertEqual(client.returncode, 0, stdout + stderr)
        self.assertNotIn("timed out", stderr)

    def test_a_command_stopped_at_its_limit_names_the_setting(self):
        (self.crate / "build.rs").write_text(
            f"fn main() {{ std::thread::sleep(std::time::Duration::from_secs({HANG_GUARD})); }}\n")
        result = self.gate_run("check", env=self.remote_env() | {"CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS": "3"})
        self.assertEqual(result.returncode, offload.EXPIRED, result.stderr)
        self.assertIn("stopped the command on stand-in after 3 seconds, its wait for memory there included; "
                      "CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS sets the limit", result.stderr)
        self.assertNotIn("transport deadline", result.stderr)

    def test_cancelling_the_gate_ends_the_remote_command(self):
        marker = self.root / "running"
        (self.crate / "build.rs").write_text(textwrap.dedent(f"""
            fn main() {{
                std::fs::write({json.dumps(str(marker))}, std::process::id().to_string()).unwrap();
                std::thread::sleep(std::time::Duration::from_secs(120));
            }}
        """))
        gate = self.scope.popen([str(self.gate), "check"], cwd=self.crate, env=self.remote_env(),
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 120
        while not marker.exists() or not marker.read_text():
            self.assertLess(time.monotonic(), deadline, "build script never started")
            self.assertIsNone(gate.poll())
            time.sleep(0.1)
        script = int(marker.read_text())
        gate.send_signal(signal.SIGTERM)
        self.assertEqual(gate.wait(timeout=HANG_GUARD), 128 + signal.SIGTERM)
        deadline = time.monotonic() + HANG_GUARD
        while Path(f"/proc/{script}").exists():
            state = Path(f"/proc/{script}/stat").read_text().rsplit(")", 1)[1].split()[0]
            if state == "Z":
                break
            self.assertLess(time.monotonic(), deadline, "the remote build script outlived the gate")
            time.sleep(0.1)


class StandInHostPython(unittest.TestCase):
    """Interpreter selection needs no Cargo build or real SSH connection."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-python-shim-")
        self.addCleanup(temporary.cleanup)
        caller_tools = Path(temporary.name)
        self.shim_calls = caller_tools / "invocations"
        shim = caller_tools / "python3"
        # Fail promptly instead of reproducing a shim's recursive exec loop.
        shim.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "${0%/*}/invocations"\nexit 86\n')
        shim.chmod(0o755)
        with patch.dict(os.environ, {"PATH": f"{caller_tools}:{os.environ['PATH']}"}):
            self.host = StandInHost()
            self.addCleanup(self.host.doCleanups)
            self.host.setUp()
        self.environment = self.host.remote_env() | {"CAGENTS_FIXTURE_CALLER_ONLY": "present"}
        self.probe = (
            "import json, os, pathlib, sys; "
            "print(json.dumps({'executable': str(pathlib.Path(sys.executable).resolve()), "
            "'home': os.environ['HOME'], "
            "'caller': os.environ.get('CAGENTS_FIXTURE_CALLER_ONLY')}))"
        )

    def assert_interpreter(self, result, *, caller):
        self.assertFalse(self.shim_calls.exists(), "the caller's python3 shim ran")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {
            "executable": str(Path(sys.executable).resolve()),
            "home": str(self.host.host_home),
            "caller": caller,
        })

    def test_copied_gate_ignores_callers_python_shim(self):
        result = self.host.gate_run("exec", "python3", "-c", self.probe,
                                    env=self.environment, timeout=HANG_GUARD)
        self.assert_interpreter(result, caller="present")

    def test_clean_stand_in_host_ignores_callers_python_shim(self):
        result = self.host.scope.run(["ssh", "stand-in", "python3", "-c", shlex.quote(self.probe)],
                                cwd=self.host.crate, env=self.environment,
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assert_interpreter(result, caller=None)


def base36(number):
    """`number` in base 36, as rustc writes a session's start time."""
    digits = "0123456789abcdefghijklmnopqrstuvwxyz"
    text = ""
    while True:
        number, digit = divmod(number, 36)
        text = digits[digit] + text
        if not number:
            return text


def incremental_session(slot, crate, *, age, size=64 * 1024, profile="debug"):
    """A crate's incremental directory in the slot's target, as rustc leaves
    it: a finalized session of `size` bytes and its lock file, last written
    `age` seconds ago."""
    directory = Path(slot, "src", "target", profile, "incremental", crate)
    session = directory / f"s-{crate}-0-0"
    session.mkdir(parents=True)
    (session / "query-cache.bin").write_bytes(os.urandom(size))
    (directory / f"s-{crate}-0.lock").touch()
    then = time.time() - age
    for path in (session / "query-cache.bin", session, directory / f"s-{crate}-0.lock"):
        os.utime(path, (then, then))
    return directory


# What a gate sends the build host to run each command with.
TOOLS = {name: (ROOT / "scripts" / name).read_text()
         for name in offload.TOOLS}


def wait_until(condition, timeout=HANG_GUARD):
    deadline = time.monotonic() + timeout
    while not condition():
        if time.monotonic() > deadline:
            raise AssertionError("timed out")
        time.sleep(0.05)


class RemoteRun(unittest.TestCase):
    """The build host's end of a command: it ends what it started when the
    connection to this host closes, outside any supervisor here."""

    def agent(self, scope, *arguments, env=None, prelude="", **options):
        """Starts the build host's agent in `scope`, as ssh would there. Its
        temporary directories and build shares stay in the scope, apart
        from the host's own builds."""
        # As remote_command starts it, so it can start itself.
        encoded = base64.b64encode(zlib.compress(json.dumps(
            [prelude + offload.REMOTE_AGENT, [str(argument) for argument in arguments]]).encode())).decode()
        return scope.popen(
            [sys.executable, "-c", offload.BOOTSTRAP_CODE, encoded],
            env=os.environ | {"CAGENTS_OFFLOAD_TEMPORARY_ROOT": str(Path(scope.name, "cof")),
                              "CAGENTS_BUILD_LOCK": str(Path(scope.name, "shares.lock")),
                              "CAGENTS_BUILD_SLOTS": "4", "CAGENTS_BUILD_SCOPE": "0"}
            | (env or {}), **options)

    @staticmethod
    def group_signal_guard(*, finishing):
        # waitid fails once the supervisor has been reaped, even if its old
        # group still exists. Check before sending any real group signal.
        return f"finishing = {finishing!r}\n" + textwrap.dedent("""
            import os, signal, sys, time

            def fail(message):
                print(message, file=sys.stderr, flush=True)
                os._exit(99)

            killpg = os.killpg
            first_signal = True
            def signal_owned_group(group, number):
                global first_signal
                try:
                    exited = os.waitid(os.P_PID, group, os.WEXITED | os.WNOWAIT | os.WNOHANG)
                except ChildProcessError:
                    fail("group leader was already reaped")
                if finishing and exited is None:
                    fail("cleanup started before the build exited")
                if not finishing and first_signal and (exited is not None or number != signal.SIGINT):
                    fail("cancellation did not interrupt the running supervisor")
                first_signal = False
                killpg(group, number)

            def unexpected_sleep(seconds):
                fail("post-build cleanup waited for its own group to disappear")

            os.killpg = signal_owned_group
            if finishing:
                time.sleep = unexpected_sleep
        """)

    def test_build_cleanup_signals_before_reaping_and_preserves_status(self):
        leftover = textwrap.dedent("""
            import os, signal
            reader, writer = os.pipe()
            if os.fork() == 0:
                os.close(reader)
                os.close(2)
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
                print("descendant holds stdout", flush=True)
                os.write(writer, b"1")
                signal.pause()
            os.close(writer)
            assert os.read(reader, 1) == b"1"
        """)
        for status, host, output in (
            (0, "", b""),
            (37, leftover + "\nos._exit(37)", b"descendant holds stdout\n"),
            (128 + signal.SIGTERM, "import os, signal; os.kill(os.getpid(), signal.SIGTERM)", b""),
        ):
            with self.subTest(status=status), FixtureDirectory() as scope:
                slot = Path(scope.name, "slot-0")
                (slot / "src").mkdir(parents=True)
                agent = self.agent(scope, "run-client", str(slot), ".", "cargo", "check",
                                   prelude=self.group_signal_guard(finishing=True), stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                request = {"environment": {}, "tools": {"build-host": host}}
                agent.stdin.write(json.dumps(request).encode() + b"\n")
                agent.stdin.flush()
                # Keep the request channel open so only normal completion
                # can stop the descendant and close the output streams.
                self.assertEqual(agent.wait(timeout=HANG_GUARD), status, agent.stderr.read().decode())
                stdout, _ = agent.communicate(timeout=HANG_GUARD)
                self.assertEqual(stdout, offload.RUN_READY + output)

    def test_a_build_repairs_interrupted_state_before_cargo_runs(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name, "slot-0")
            target = slot / "src/target"
            build = target / "intermediates"
            (build / "local/incremental").mkdir(parents=True)
            (build / ".cagents-incremental-verified").write_text("epoch\n")
            package = {"id": "probe", "manifest_path": str(slot / "src/Cargo.toml")}
            metadata = {"target_directory": str(target), "build_directory": str(build),
                        "workspace_members": ["probe"], "packages": [package]}
            cargo = slot / "cargo"
            cargo.write_text(f"#!/bin/sh\ntest \"$1\" = metadata\nprintf '%s\\n' '{json.dumps(metadata)}'\n")
            cargo.chmod(0o755)
            for previous in ("checkout-a", "checkout-b"):
                with self.subTest(previous=previous):
                    # The next command may come from another worktree or be
                    # another command within the same hold, with no new trim.
                    owner = slot / "owner"
                    owner.write_text(previous + "\n")
                    (slot / "incremental-epoch").write_text(f"{owner.stat().st_mtime_ns} epoch\n")
                    crate = build / "local/incremental/probe-1"
                    finalized = crate / "s-a-0-finished"
                    finalized.mkdir(parents=True)
                    index = finalized / "work-products.bin"
                    index.touch()
                    os.utime(index, (1, 1))
                    working = crate / "s-b-0-working"
                    working.mkdir()
                    bitcode = finalized / "probe.pre-lto.bc"
                    bitcode.write_bytes(b"previous build")
                    linked = working / bitcode.name
                    os.link(bitcode, linked)
                    linked.write_bytes(b"interrupted build")
                    healthy = build / "local/incremental/healthy-1/s-a-0-finished"
                    healthy.mkdir(parents=True, exist_ok=True)
                    host = ("import os\n"
                            f"assert not os.path.exists({str(crate)!r})\n"
                            f"assert os.path.isdir({str(healthy)!r})\n"
                            f"assert os.environ['CAGENTS_BUILD_OFFLOAD_BUILD_DIR'] == {str(build)!r}\n")
                    agent = self.agent(scope, "run", str(slot), ".", str(cargo), "check",
                                       stdin=subprocess.PIPE, stderr=subprocess.PIPE)
                    request = {"environment": {}, "tools": {"build-host": host},
                               "metadata": [[], []]}
                    agent.stdin.write(json.dumps(request).encode() + b"\n")
                    agent.stdin.flush()
                    self.assertEqual(agent.wait(timeout=HANG_GUARD), 0, agent.stderr.read().decode())
                    agent.stdin.close()
                    self.assertFalse(crate.exists())

    def test_what_cargo_says_of_the_workspace_is_kept_until_a_manifest_changes(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name, "slot-0")
            target = slot / "src/target"
            (slot / "src/crate").mkdir(parents=True)
            manifest = slot / "src/Cargo.toml"
            manifest.write_text("[workspace]\n")
            described = slot / "described"
            package = {"id": "probe", "manifest_path": str(slot / "src/Cargo.toml")}
            metadata = {"target_directory": str(target), "build_directory": str(target),
                        "workspace_members": ["probe"], "packages": [package]}
            cargo = slot / "cargo"
            cargo.write_text(f"#!/bin/sh\ntest \"$1\" = metadata\necho >>'{described}'\n"
                             f"printf '%s\\n' '{json.dumps(metadata)}'\n")
            cargo.chmod(0o755)
            # The description depends on these homes, which others change.
            homes = {"HOME": scope.name, "CARGO_HOME": str(Path(scope.name, "cargo-home")),
                     "RUSTUP_HOME": str(Path(scope.name, "rustup-home"))}
            host = ("import json, os\n"
                    f"assert os.environ['CAGENTS_BUILD_OFFLOAD_BUILD_DIR'] == {str(target)!r}\n"
                    "assert json.loads(os.environ['CAGENTS_BUILD_OFFLOAD_WORKSPACE_DIRS']) == "
                    f"[{os.path.realpath(slot / 'src')!r}]\n")

            def run(manifests, environment=None):
                agent = self.agent(scope, "run", str(slot), ".", str(cargo), "check",
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                request = {"environment": homes | (environment or {}), "tools": {"build-host": host},
                           "metadata": [[], []], "manifests": manifests, "report_directories": True}
                agent.stdin.write(json.dumps(request).encode() + b"\n")
                agent.stdin.flush()
                # The request channel stays open while it runs, as a build's does.
                self.assertEqual(agent.wait(timeout=HANG_GUARD), 0, agent.stderr.read().decode())
                agent.stdin.close()
                stdout = agent.stdout.read()
                agent.stdout.close()
                agent.stderr.close()
                self.assertEqual(json.loads(stdout.decode().removeprefix(offload.DIRECTORIES_MARKER)),
                                 {"target": str(target), "build": str(target)})
                return len(described.read_text().splitlines())

            self.assertEqual(run(["Cargo.toml"]), 1)
            self.assertEqual(run(["Cargo.toml"]), 1)
            # Rewritten, even as it was.
            manifest.write_text("[workspace]\n")
            self.assertEqual(run(["Cargo.toml"]), 2)
            # A member it did not have, as a workspace's pattern finds one.
            (slot / "src/crate/Cargo.toml").write_text("[package]\n")
            self.assertEqual(run(["Cargo.toml", "crate/Cargo.toml"]), 3)
            self.assertEqual(run(["Cargo.toml", "crate/Cargo.toml"]), 3)
            # Settings that move Cargo's directories, and their files.
            self.assertEqual(run(["Cargo.toml", "crate/Cargo.toml"], {"CARGO_TARGET_DIR": str(target)}), 4)
            (slot / ".cargo").mkdir()
            (slot / ".cargo/config.toml").write_text("[build]\n")
            self.assertEqual(run(["Cargo.toml", "crate/Cargo.toml"]), 5)
            # Without the caller's names, Cargo is asked each time.
            self.assertEqual(run(None), 6)
            self.assertEqual(run(None), 7)

    def test_a_run_channel_closed_while_waiting_cannot_start_cargo(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name, "slot-0")
            (slot / "src").mkdir(parents=True)
            marker = slot / "launched"
            host = f"from pathlib import Path\nPath({str(marker)!r}).touch()\n"
            with (slot / "lease-live").open("w") as lease, (slot / "running").open("a") as running:
                fcntl.flock(lease, fcntl.LOCK_EX)
                lease.write("still-held")
                lease.flush()
                fcntl.flock(running, fcntl.LOCK_EX)
                agent = self.agent(scope, "run-client", str(slot), ".", "cargo", "check",
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE)
                self.assertTrue(select.select([agent.stdout], [], [], HANG_GUARD)[0])
                self.assertEqual(agent.stdout.readline(), offload.RUN_READY)
                request = {"environment": {}, "generation": "still-held", "tools": {"build-host": host}}
                agent.stdin.write(json.dumps(request).encode() + b"\n")
                agent.stdin.close()
                self.assertEqual(agent.wait(timeout=HANG_GUARD), 130)
            self.assertFalse(marker.exists())

    def test_late_prune_cannot_remove_the_next_held_builds_sources(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name, "slot-0")
            source = slot / "src"
            source.mkdir(parents=True)
            with (slot / "lease-live").open("w") as lease:
                fcntl.flock(lease, fcntl.LOCK_EX)
                lease.write("still-held")
                lease.flush()

                def begin(operation):
                    agent = self.agent(scope, "begin", str(slot), "still-held", operation)
                    return agent.wait(timeout=HANG_GUARD)

                self.assertEqual(begin("1"), 0)
                self.assertEqual(begin("2"), 0)
                added = source / "new-source"
                added.touch()
                self.assertEqual(begin("1"), 255)
                old = self.agent(scope, "prune", str(slot), "1", "still-held", "1",
                                 stdin=subprocess.PIPE)
                old.communicate(b"\0", timeout=HANG_GUARD)
                self.assertEqual(old.returncode, 255)
                self.assertTrue(added.is_file())
                listing = b"new-source\0"
                current = self.agent(scope, "prune", str(slot), str(len(listing)), "still-held", "2",
                                     stdin=subprocess.PIPE)
                current.communicate(listing, timeout=HANG_GUARD)
                self.assertEqual(current.returncode, 0)
                duplicate = self.agent(scope, "prune", str(slot), "1", "still-held", "2",
                                       stdin=subprocess.PIPE)
                duplicate.communicate(b"\0", timeout=HANG_GUARD)
                self.assertEqual(duplicate.returncode, 255)
                self.assertTrue(added.is_file())

    def test_the_build_host_uses_the_fixtures_private_gate(self):
        for override in (False, True):
            with self.subTest(override=override), FixtureDirectory() as scope:
                base = Path(scope.name, "slot-0")
                (base / "src").mkdir(parents=True)
                lock = Path(scope.name, "override.lock" if override else "shares.lock")
                slots = 2 if override else 4
                environment = {"CAGENTS_BUILD_LOCK": str(lock), "CAGENTS_BUILD_SLOTS": str(slots),
                               "CAGENTS_BUILD_SCOPE": "0"} if override else None
                probe = textwrap.dedent(f"""\
                    import json, os, runpy, sys
                    from pathlib import Path
                    host = runpy.run_path(str(Path(__file__).with_name("observed-build-host")))
                    lock = os.path.realpath(host["lock_path"]())
                    print(json.dumps({{"lock": lock, "environment": os.environ.get("CAGENTS_BUILD_LOCK"),
                                      "slots": host["share_count"](),
                                      "scope": os.environ.get("CAGENTS_BUILD_SCOPE")}}), flush=True)
                    # Refuse a non-fixture path before acquiring any share.
                    if lock != {str(lock.resolve())!r}:
                        sys.exit(1)
                    sys.exit(host["main"](sys.argv[1:]))
                """)
                agent = self.agent(scope, "run", str(base), ".", "true", env=environment,
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE)
                request = {"environment": {}, "tools": TOOLS | {
                    "build-host": probe, "observed-build-host": TOOLS["build-host"]}}
                agent.stdin.write(json.dumps(request).encode() + b"\n")
                agent.stdin.flush()
                status = agent.wait(timeout=HANG_GUARD)
                self.assertEqual(json.loads(agent.stdout.read()), {
                    "lock": str(lock.resolve()), "environment": str(lock), "slots": slots, "scope": "0"})
                self.assertEqual(status, 0)
                self.assertTrue(lock.is_file())
                self.assertTrue(Path(f"{lock}.queue").is_file())

    def test_cargo_starts_only_once_the_leases_trim_has_ended(self):
        with FixtureDirectory() as scope:
            base = Path(scope.name, "slot-0")
            (base / "src").mkdir(parents=True)
            trimming = open(base / "trimming", "a")
            self.addCleanup(trimming.close)
            fcntl.flock(trimming, fcntl.LOCK_EX)
            child = self.agent(scope, "run", str(base), ".", "cargo", "check",
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            child.stdin.write(json.dumps({"environment": {}, "tools": {
                "build-host": "print('started', flush=True)", "memory-capped": ""}}).encode() + b"\n")
            child.stdin.flush()
            with self.assertRaises(subprocess.TimeoutExpired):
                child.wait(timeout=1.5)
            fcntl.flock(trimming, fcntl.LOCK_UN)
            self.assertEqual(child.stdout.read().decode().strip(), "started")
            self.assertEqual(child.wait(timeout=HANG_GUARD), 0)

    def test_the_remote_launch_runs_the_build_host_it_was_sent(self):
        with FixtureDirectory() as scope:
            base = Path(scope.name, "slot-0")
            (base / "src").mkdir(parents=True)
            stand_in = ("import os, sys; print(os.environ['PROBE'], sys.argv[1:], "
                        "sorted(os.listdir(os.path.dirname(sys.argv[0])))); sys.exit(37)")
            # A helper an earlier command left there is not run again.
            (base / "tools").mkdir()
            (base / "tools/cargo-host-test-helper.py").write_text("stale")
            child = self.agent(scope, "run", str(base), ".", "cargo", "check",
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            child.stdin.write(json.dumps({"environment": {"PROBE": "x"},
                                          "tools": {"build-host": stand_in, "memory-capped": ""},
                                          "shares": 2, "admission_seconds": 30}).encode() + b"\n")
            child.stdin.flush()
            self.assertEqual(child.stdout.read().decode().strip(),
                             "x ['cargo', '--shares', '2', '--wait-seconds', '30', '--', 'cargo', 'check'] "
                             "['build-host', 'memory-capped']")
            self.assertEqual(child.wait(timeout=HANG_GUARD), 37)
            child.stdin.close()
            child.stdout.close()

    def test_a_helper_named_as_a_path_is_refused(self):
        with FixtureDirectory() as scope:
            base = Path(scope.name, "slot-0")
            (base / "src").mkdir(parents=True)
            child = self.agent(scope, "run", str(base), ".", "true",
                               stdin=subprocess.PIPE, stderr=subprocess.PIPE)
            child.stdin.write(json.dumps({"environment": {},
                                          "tools": {"../build-host": ""}}).encode() + b"\n")
            child.stdin.flush()
            self.assertNotEqual(child.wait(timeout=HANG_GUARD), 0)
            self.assertIn(b"may not be named", child.stderr.read())
            self.assertFalse(Path(scope.name, "slot-0/build-host").exists())
            child.stdin.close()
            child.stderr.close()

    def test_a_released_slot_waits_for_its_command_to_end(self):
        # A cancelled build closes the lease and the command's connections
        # together; the next build must not start in the slot while the
        # command's process group is still being ended.
        with FixtureDirectory() as scope:
            base = scope.name
            lease = self.agent(scope, "lease", base, "1", "key", "0", "",
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            self.assertRegex(offload.Lines(lease.stdout).next(HANG_GUARD), r'^slot \{"index": 0, ')
            with open(Path(base, "slot-0", "running"), "a") as running:
                fcntl.flock(running, fcntl.LOCK_EX)
                lease.stdin.close()
                with self.assertRaises(subprocess.TimeoutExpired):
                    lease.wait(timeout=1)
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_pruning_waits_for_the_slots_command_to_end(self):
        with FixtureDirectory() as scope:
            base = scope.name
            Path(base, "src").mkdir()
            stale = Path(base, "src", "stale.rs")
            stale.write_text("")
            with open(Path(base, "running"), "a") as running:
                fcntl.flock(running, fcntl.LOCK_EX)
                prune = self.agent(scope, "prune", base, "0", stdin=subprocess.PIPE)
                prune.stdin.close()
                with self.assertRaises(subprocess.TimeoutExpired):
                    prune.wait(timeout=1)
                self.assertTrue(stale.exists())
            self.assertEqual(prune.wait(timeout=HANG_GUARD), 0)
            self.assertFalse(stale.exists())

    def test_a_slot_is_handed_out_only_after_a_lingering_command_ends(self):
        # The previous lease's connection dropped while its command's did not.
        with FixtureDirectory() as scope:
            base = scope.name
            Path(base, "slot-0").mkdir()
            with open(Path(base, "slot-0", "running"), "a") as running:
                fcntl.flock(running, fcntl.LOCK_EX)
                lease = self.agent(scope, "lease", base, "1", "key", "0", "",
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                lines = offload.Lines(lease.stdout)
                # It says it is waiting, so a long wait is not taken for a
                # host that does not answer.
                self.assertEqual(lines.next(HANG_GUARD), "wait")
                with self.assertRaises(TimeoutError):
                    lines.next(1)
            line = lines.next(HANG_GUARD)
            leased = json.loads(line.removeprefix("slot "))
            self.assertEqual(leased["index"], 0)
            self.assertEqual(leased["path"], os.path.realpath(Path(base, "slot-0")))
            self.assertRegex(leased["generation"], r"^[0-9a-f]{32}$")
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    @contextlib.contextmanager
    def slots(self):
        """Settle leases and their descendants before removing the slots."""
        with FixtureDirectory() as scope:
            self.scope = scope
            yield scope.name

    def lease(self, base, *, slots=2, build="", slot_disk=0, floor=0, budget="", compiles="",
              tree=None, kind="", alongside=None, prelude="", place="key", limit=3600, train=False,
              yields=False, workspaces=0):
        encoded = "" if tree is None else base64.b64encode(zlib.compress(json.dumps(tree).encode())).decode()
        lease = self.agent(
            self.scope, "lease", base, str(slots), "key", str(floor), "", build, str(budget), kind,
            compiles, encoded, place, str(limit), "train" if train else "yields" if yields else "", str(workspaces),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, prelude=prelude,
            env={"CAGENTS_OFFLOAD_SLOT_DISK_BYTES": str(slot_disk)}
            | ({} if alongside is None else {"CAGENTS_OFFLOAD_TRIM_ALONGSIDE_BYTES": str(alongside)}))
        return lease, offload.Lines(lease.stdout)

    def hold(self, base, index, claim=None):
        """Leases slot `index` as another build would."""
        slot = Path(base, f"slot-{index}")
        (slot / "src").mkdir(parents=True, exist_ok=True)
        (slot / "owner").write_text("key\n")
        if claim is not None:
            (slot / "claim").write_text(json.dumps(claim))
        lock = open(slot / "lock", "a")
        self.addCleanup(lock.close)
        fcntl.flock(lock, fcntl.LOCK_EX)
        return lock

    def test_a_slots_epochs_last_until_an_older_gate_leases_it(self):
        with self.slots() as base:
            slot = Path(base, "slot-0")

            def epochs():
                lease, lines = self.lease(base, slots=1)
                lines.next(HANG_GUARD)
                read = agent_scope()["lease_epoch"]
                found = [read(str(slot), name) for name in ("incremental-epoch", "unit-store-epoch")]
                # Each holds for this lease, rather than being made up on reading.
                self.assertEqual(found, [read(str(slot), name) for name in ("incremental-epoch", "unit-store-epoch")])
                lease.stdin.close()
                self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
                return found

            first = epochs()
            self.assertEqual(epochs(), first)
            # It writes the owner, and knows of neither file.
            (slot / "owner").write_text("older-gate\n")
            later = epochs()
            self.assertTrue(all(old != new for old, new in zip(first, later)), (first, later))
            self.assertEqual(epochs(), later)

    def test_test_lease_records_the_build_and_run_phases_on_release(self):
        for kind, subcommand, expected in (("test:2:run", "test", True),
                                           ("clippy:2", "clippy", True),
                                           ("hold:lanes.sh", "clippy", True),
                                           ("doc:2", "doc", False)):
            with self.subTest(kind=kind), self.slots() as base:
                lease, lines = self.lease(base, slots=1, kind=kind)
                slot = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
                command = self.agent(self.scope, "run-client", slot["path"], ".", "/bin/true",
                                     subcommand, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                self.assertEqual(offload.Lines(command.stdout).next(HANG_GUARD), "cargo-offload-ready")
                phase_path = agent_scope()["timing"].path_for(slot["path"], slot["generation"])
                self.assertEqual(phase_path.exists(), expected)
                request = {"environment": {}, "tools": {name: body for name, body in TOOLS.items()
                                                          if name != "memory-capped"},
                           "generation": slot["generation"], "shares": 2, "phase_sync_ms": 123}
                command.stdin.write(json.dumps(request) + "\n")
                command.stdin.flush()
                self.assertEqual(command.wait(timeout=HANG_GUARD), 0)
                command.stdin.close()
                self.assertFalse(Path(base, "holds.log").exists())
                lease.stdin.close()
                self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
                row = json.loads(Path(base, "holds.log").read_text())
                self.assertEqual(row["kind"], kind)
                self.assertFalse(phase_path.exists())
                if expected:
                    phases = row["phases"]
                    self.assertEqual((phases["version"], phases["sync_ms"], phases["status"]), (1, 123, 0))
                    self.assertEqual(phases["lanes"], ["cli"])
                    fields = ["prepare_ms", "share_wait_ms", "build_ms"]
                    if subcommand == "test":
                        fields.append("run_ms")
                    for name in fields:
                        self.assertGreaterEqual(phases[name], 0)
                else:
                    self.assertNotIn("phases", row)

    def test_a_lease_trims_its_slot_before_the_build_and_keeps_what_a_rustc_holds(self):
        with self.slots() as base:
            slot = Path(base, "slot-0")
            (slot / "owner").parent.mkdir(parents=True)
            (slot / "owner").write_text("key\n")
            stale = incremental_session(slot, "stale-1", age=3600)
            compiling = incremental_session(slot, "compiling-2", age=7200)
            with open(next(compiling.glob("s-*.lock")), "rb") as rustc:
                fcntl.flock(rustc, fcntl.LOCK_EX)
                lease, lines = self.lease(base, budget=0)
                self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
                # It trims while the sources are sent; a command waits for it
                # to end before Cargo starts, as here.
                with open(slot / "trimming", "a") as trimming:
                    fcntl.flock(trimming, fcntl.LOCK_SH)
            self.assertFalse(stale.exists())
            self.assertTrue(compiling.exists())
            # What it moved out goes in the background.
            wait_until(lambda: not any((slot / "evicted").iterdir()))
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_only_near_the_floor_a_lease_trims_before_it_hands_out_the_slot(self):
        for near in (True, False):
            with self.subTest(near=near), self.slots() as base:
                slot = Path(base, "slot-0")
                (slot / "owner").parent.mkdir(parents=True)
                (slot / "owner").write_text("key\n")
                stale = incremental_session(slot, "stale-1", age=3600)
                # The slot's trim ends only once `ended` exists.
                ended = Path(base, "ended")
                prelude = (f"import fcntl as _fcntl, os as _os, time as _time\n"
                           f"_flock = _fcntl.flock\n"
                           f"def _held(file, operation):\n"
                           f"    if operation == _fcntl.LOCK_UN and file.name.endswith('/trimming'):\n"
                           f"        while not _os.path.exists({str(ended)!r}):\n"
                           f"            _time.sleep(0.01)\n"
                           f"    return _flock(file, operation)\n"
                           f"_fcntl.flock = _held\n")
                lease, lines = self.lease(base, slots=1, budget=0, prelude=prelude,
                                          alongside=2**62 if near else 0)
                if near:
                    with self.assertRaises(TimeoutError):
                        lines.next(1)
                    ended.touch()
                    self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
                else:
                    # Handed out while its trim goes on.
                    self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
                    with open(slot / "trimming", "a") as trimming:
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(trimming, fcntl.LOCK_SH | fcntl.LOCK_NB)
                    ended.touch()
                    with open(slot / "trimming", "a") as trimming:
                        fcntl.flock(trimming, fcntl.LOCK_SH)
                self.assertFalse(stale.exists())
                lease.stdin.close()
                self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_below_twice_the_floor_a_lease_trims_the_slots_no_lease_holds(self):
        free = shutil.disk_usage(tempfile.gettempdir()).free // 2**30
        if free < 4:
            self.skipTest("too little free space to place a floor below it")
        # Between the floor and twice it, and with room.
        roomy = shutil.disk_usage(tempfile.gettempdir()).free >= \
            agent_scope()["pressure_floor"](tempfile.gettempdir(), 0)
        for floor, pressed, alongside in ((free * 2 // 3, True, 0), (free * 2 // 3, True, 2**62),
                                          (0, False, 0)):
            if not pressed and not roomy:
                continue
            with self.subTest(pressed=pressed, alongside=not alongside), self.slots() as base:
                idle = incremental_session(Path(base, "slot-0"), "idle-1", age=60)
                Path(base, "slot-0", "owner").write_text("other\n")
                mine = incremental_session(Path(base, "slot-1"), "mine-1", age=60)
                Path(base, "slot-1", "owner").write_text("key\n")
                lock = self.hold(base, 2)
                Path(base, "slot-2", "owner").write_text("other\n")
                leased = incremental_session(Path(base, "slot-2"), "leased-1", age=60)
                lease, lines = self.lease(base, slots=3, floor=floor, budget=0, alongside=alongside)
                self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
                # Cargo waits for the slot's own trim.
                with open(Path(base, "slot-1", "trimming"), "a") as trimming:
                    fcntl.flock(trimming, fcntl.LOCK_SH)
                self.assertFalse(mine.exists())
                # The other slots' trim alongside the build outlasts a lease
                # that ends first, and what it moved out is removed.
                lease.stdin.close()
                self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
                if pressed:
                    wait_until(lambda: not idle.exists()
                               and not any(Path(base, "slot-0", "evicted").iterdir()))
                self.assertEqual(idle.exists(), not pressed)
                self.assertTrue(leased.exists())
                wait_until(lambda: not any(Path(base, "slot-1", "evicted").iterdir()))
                lock.close()

    def slot_leased(self, base, index, owner, age, built=True):
        slot = Path(base, f"slot-{index}")
        (slot / "src" / ("target" if built else "")).mkdir(parents=True, exist_ok=True)
        (slot / "owner").write_text(f"{owner}\n")
        leased = time.time() - age
        os.utime(slot / "owner", (leased, leased))

    def leased_slot(self, base, slots, **options):
        lease, lines = self.lease(base, slots=slots, **options)
        index = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"]
        lease.stdin.close()
        self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
        return index

    def test_without_its_own_slot_a_lease_takes_the_one_leased_least_lately(self):
        with self.slots() as base:
            # Slot 1 was leased longest ago, by a checkout gone quiet.
            for index, age in ((0, 600), (1, 3600), (2, 10)):
                self.slot_leased(base, index, f"checkout-{index}", age)
            self.assertEqual(self.leased_slot(base, 3), 1)
            # The checkout then comes back to it, and each lease is recorded.
            self.assertEqual(self.leased_slot(base, 3), 1)
            records = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertEqual([(record["slot"], record["own"], record["previous"]) for record in records],
                             [(1, False, "checkout-1"), (1, True, "key")])

    def slot_synced(self, base, index, tree, built=None, compiles="check"):
        """Records slot `index`'s sources as groups `tree`, each written two
        hours ago, and that it started a build of `compiles` that finished
        `built` seconds ago."""
        slot = Path(base, f"slot-{index}")
        written = time.time() - 7200.0
        with open(slot / "synced-tree", "wb") as file:
            marshal.dump({group: (digest, written) for group, digest in tree.items()}, file)
        if built is not None:
            (slot / "src/target/.cagents-offload-built").write_text("token")
            content = {group: digest for group, digest in tree.items()
                       if group.partition(":")[0] in offload.BY_CONTENT}
            with open(slot / "built-at", "wb") as file:
                marshal.dump({"target": "token",
                              "built": {compiles: (time.time() - built, content)}}, file)

    def test_a_foreign_slot_is_chosen_by_lease_age_and_only_its_distance_is_read(self):
        mine = {"src:": "ours"}
        with self.slots() as base:
            self.slot_leased(base, 0, "other-0", 3600)
            self.slot_synced(base, 0, {"src:": "old"}, built=60)
            self.slot_leased(base, 1, "other-1", 1800)
            self.slot_synced(base, 1, mine, built=60)
            self.slot_leased(base, 2, "other-2", 7200, built=False)

            # The closest slot's records should never be opened.
            forbidden = os.path.join(base, "slot-1", "synced-tree")
            prelude = f"forbidden = {forbidden!r}\n" + textwrap.dedent("""
                import builtins, os
                real_open = builtins.open

                def checked_open(path, *args, **kwargs):
                    if path == forbidden:
                        os._exit(99)
                    return real_open(path, *args, **kwargs)

                builtins.open = checked_open
            """)
            lease, lines = self.lease(base, slots=3, compiles="check", tree=mine, prelude=prelude)
            selected = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            self.assertEqual((selected["index"], selected["distance"]), (0, offload.group_weight("src:")))
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            row = json.loads(Path(base, "leases.log").read_text())
            self.assertEqual((row["slot"], row["own"], row["distance"]), (0, False, selected["distance"]))

            # With the own slot busy, the next built slot happens to match.
            busy = self.hold(base, 0)
            lease, lines = self.lease(base, slots=3, compiles="check", tree=mine)
            selected = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            self.assertEqual((selected["index"], selected["distance"]), (1, 0))
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            busy.close()
            for name in ("leases.log", "holds.log"):
                row = json.loads(Path(base, name).read_text().splitlines()[-1])
                self.assertTrue(row["warm_route"])

    def test_a_hold_records_its_build_from_when_its_sources_were_last_sealed(self):
        with self.slots() as base:
            # Only a hold whose last build, of the sources last sealed, succeeded.
            # Nor without the slot's sources known, whose manifests it built.
            for kind, ended, known, recorded in (
                    ("hold:test-lib", "3 0", True, True), ("test:1", "3 0", True, False),
                    ("hold:test-lib", "3 101", True, False), ("hold:test-lib", "2 0", True, False),
                    ("hold:test-lib", "3 0", False, False)):
                with self.subTest(kind=kind, ended=ended, known=known):
                    lease, lines = self.lease(base, slots=1, compiles="held", kind=kind)
                    leased = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
                    slot = Path(base, "slot-0")
                    (slot / "src/target").mkdir(exist_ok=True)
                    (slot / "sources-sealed").write_text(f"{leased['generation']} 3")
                    (slot / "last-build").write_text(f"{leased['generation']} {ended}")
                    (slot / "src/Cargo.toml").write_text("[package]\n")
                    if known:
                        (slot / "synced-files").write_bytes(marshal.dumps({b"Cargo.toml": "m"}))
                    else:
                        (slot / "synced-files").unlink(missing_ok=True)
                    sealed = time.time() - 30
                    os.utime(slot / "sources-sealed", (sealed, sealed))
                    lease.stdin.close()
                    self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
                    built = agent_scope()["built_record"](str(slot))
                    self.assertEqual("held" in built, recorded)
                    if recorded:
                        self.assertAlmostEqual(built["held"][0], sealed, delta=1)
                        self.assertEqual(set(built["held"][1]), {"manifest:"})
                    (slot / "built-at").unlink(missing_ok=True)

    def test_of_its_own_slots_a_checkout_takes_the_one_it_used_last(self):
        with self.slots() as base:
            self.slot_leased(base, 0, "key", 3600)
            self.slot_leased(base, 1, "key", 10)
            self.slot_leased(base, 2, "checkout-2", 7200)
            self.assertEqual(self.leased_slot(base, 3), 1)

    def test_a_closer_foreign_slot_does_not_supersede_the_own_slot(self):
        mine = {"toolchain": "ours", "src:": "ours"}
        for sources in (mine, {**mine, "src:": "nearby"}):
            with self.subTest(sources=sources), self.slots() as base:
                self.slot_leased(base, 0, "key", 60)
                self.slot_synced(base, 0, {**mine, "toolchain": "old"}, built=60)
                self.slot_leased(base, 1, "elsewhere", 3600)
                self.slot_synced(base, 1, sources, built=60)
                lease, lines = self.lease(base, slots=2, compiles="check", tree=mine)
                selected = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
                self.assertEqual((selected["index"], selected["distance"]), (0, offload.group_weight("toolchain")))
                lease.stdin.close()
                self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_an_empty_slot_is_taken_before_a_new_one_is_made(self):
        with self.slots() as base:
            self.slot_leased(base, 0, "checkout-0", 10)
            self.hold(base, 0)
            # Emptied, as below the disk floor, with its owner left behind.
            self.slot_leased(base, 1, "checkout-1", 10, built=False)
            self.assertEqual(self.leased_slot(base, 3), 1)
            self.assertFalse(Path(base, "slot-2").exists())
            # It fills from now on, so its room is reserved.
            self.assertTrue(Path(base, "slot-1/made").exists())

    def test_a_checkout_without_a_slot_gets_a_further_one_rather_than_anothers(self):
        with self.slots() as base:
            for index in range(2):
                self.slot_leased(base, index, f"checkout-{index}", 60 - index)
            # One build at a time, and still each checkout keeps its slot.
            self.assertEqual(self.leased_slot(base, 1, workspaces=3), 2)
            (Path(base, "slot-2") / "src/target").mkdir()
            self.assertEqual(self.leased_slot(base, 1, workspaces=4), 2)
            # A slot left empty comes before a new one.
            Path(base, "slot-0/src/target").rmdir()
            Path(base, "slot-2/owner").write_text("checkout-2\n")
            self.assertEqual(self.leased_slot(base, 1, workspaces=4), 0)

    def test_no_slot_is_added_beyond_the_workspaces_or_when_the_disk_is_short(self):
        for workspaces, slot_disk in ((2, 0), (3, 2**62)):
            with self.subTest(workspaces=workspaces), self.slots() as base:
                for index in range(2):
                    self.slot_leased(base, index, f"checkout-{index}", 60 - index)
                self.assertEqual(self.leased_slot(base, 1, workspaces=workspaces, slot_disk=slot_disk), 0)
                self.assertFalse(Path(base, "slot-2").exists())

    def test_a_slot_is_added_only_beyond_twice_the_floor_and_what_new_ones_will_take(self):
        with self.slots() as base:
            free = shutil.disk_usage(base).free
            above = free - agent_scope()["pressure_floor"](base, 0)
            if above < 2**32:
                self.skipTest("too little free space to place a floor below it")
            for floor, share, filling, added in (
                    (0, 0.6, False, True), (0, 0.6, True, False), (free * 2 // 3 // 2**30, 0, False, False)):
                with self.subTest(floor=floor, filling=filling), self.slots() as base:
                    for index in range(2):
                        self.slot_leased(base, index, f"checkout-{index}", 60 - index)
                    if filling:
                        Path(base, "slot-1/made").touch()
                    self.leased_slot(base, 1, workspaces=3, slot_disk=int(above * share), floor=floor)
                    self.assertEqual(Path(base, "slot-2").exists(), added)

    def test_more_workspaces_do_not_let_more_builds_run_at_once(self):
        with self.slots() as base:
            lock = self.hold(base, 0)
            lease, lines = self.lease(base, slots=1, workspaces=8)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            with self.assertRaises(TimeoutError):
                lines.next(1.5)
            self.assertFalse(Path(base, "slot-1").exists())
            fcntl.flock(lock, fcntl.LOCK_UN)
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_a_short_disk_empties_the_slot_away_longest_and_never_a_held_one(self):
        agent = agent_scope()
        with self.slots() as base:
            for index in range(4):
                self.slot_leased(base, index, f"checkout-{index}", 60 - index)
                Path(base, f"slot-{index}/made").touch()
            slots = [os.path.join(base, f"slot-{index}") for index in range(4)]
            for index, name in ((0, "lock"), (1, "running")):
                held = open(os.path.join(slots[index], name), "a")
                self.addCleanup(held.close)
                fcntl.flock(held, fcntl.LOCK_EX)
            output = lambda: [os.path.isdir(os.path.join(slot, "src/target")) for slot in slots]
            self.assertIsNone(agent["retire"](base, 4, None))
            self.assertEqual(agent["retire"](base, 2, None), slots[2])
            self.assertEqual(output(), [True, True, False, True])
            # It is no checkout's now, and no longer counts as filling.
            self.assertFalse(Path(slots[2], "owner").exists())
            self.assertFalse(Path(slots[2], "made").exists())
            # Until its space is back, no other is emptied for the same need.
            self.assertEqual(agent["retire"](base, 2, None), slots[2])
            self.assertEqual(output(), [True, True, False, True])
            shutil.rmtree(os.path.join(slots[2], "evicted"))
            # Nor is the slot of the lease that asks.
            self.assertIsNone(agent["retire"](base, 2, slots[3]))
            self.assertEqual(agent["retire"](base, 2, None), slots[3])
            self.assertEqual(output(), [True, True, False, False])

    def test_what_cannot_be_deleted_stops_neither_other_removals_nor_emptying_for_good(self):
        agent = agent_scope()
        with self.slots() as base:
            for index in range(3):
                self.slot_leased(base, index, f"checkout-{index}", 60 - index)
            slots = [os.path.join(base, f"slot-{index}") for index in range(3)]
            Path(slots[0], "src/target/kept").mkdir()
            Path(slots[0], "src/target/kept/file").touch()
            Path(slots[0], "src/target/kept").chmod(0o500)
            self.assertEqual(agent["retire"](base, 1, None), slots[0])
            stuck, = Path(slots[0], "evicted").iterdir()
            self.addCleanup(lambda: [path.chmod(0o700) for path in Path(base).glob("slot-0/evicted/*/kept")])
            for wait in (True, False):
                Path(slots[1], "evicted/1-1-target").mkdir(parents=True)
                agent["remove_evicted"](slots, wait=wait)
                wait_until(lambda: not list(Path(slots[1], "evicted").iterdir()))
                self.assertTrue(stuck.exists())
            self.assertEqual(agent["retire"](base, 1, None), slots[0])
            # Moved out longer ago than any removal takes.
            stuck = stuck.rename(stuck.with_name(
                f"{time.time_ns() - 2 * agent['SLOT_EMPTIES'] * 10**9}-1-target"))
            self.assertEqual(agent["retire"](base, 1, None), slots[1])
            (stuck / "kept").chmod(0o700)

    def test_a_remover_ends_past_an_entry_it_cannot_even_examine(self):
        # As a damaged file system answers for it.
        damaged = textwrap.dedent("""
            import errno, os
            def failing(call):
                def called(path, *arguments, **options):
                    if os.path.basename(os.fspath(path)) == "1-1-damaged":
                        raise OSError(errno.EIO, "damaged")
                    return call(path, *arguments, **options)
                return called
            os.stat, os.lstat, os.unlink = map(failing, (os.stat, os.lstat, os.unlink))
        """)
        for turn in ("wait", "idle"):
            with self.subTest(turn=turn), self.slots() as base:
                slots = [Path(base, f"slot-{index}") for index in range(2)]
                for slot, name in zip(slots, ("1-1-damaged", "1-1-target")):
                    (slot / "evicted" / name).mkdir(parents=True)
                subprocess.run([sys.executable, "-c", damaged + agent_scope()["REMOVER"], turn, *map(str, slots)],
                               check=True, timeout=HANG_GUARD)
                self.assertEqual([len(list((slot / "evicted").iterdir())) for slot in slots], [1, 0])

    def test_a_checkout_whose_slot_was_emptied_takes_a_warm_one_on_a_short_disk(self):
        with self.slots() as base:
            for index, owner in enumerate(("key", "checkout-1", "checkout-2")):
                self.slot_leased(base, index, owner, 60 - index)
            emptied = agent_scope()["retire"](base, 2, None)
            self.assertEqual(emptied, os.path.join(base, "slot-0"))
            self.assertEqual(self.leased_slot(base, 1, workspaces=3, slot_disk=2**62), 1)

    def test_a_short_disk_empties_no_slot_down_to_half_more_than_build_at_once(self):
        free = shutil.disk_usage(tempfile.gettempdir()).free // 2**30
        if free < 4:
            self.skipTest("too little free space to place a floor below it")
        for filled, emptied in ((3, 0), (4, 1)):
            with self.subTest(filled=filled), self.slots() as base:
                for index in range(filled):
                    self.slot_leased(base, index, "key" if index == filled - 1 else f"checkout-{index}", 60 - index)
                self.leased_slot(base, 2, floor=free * 2 // 3, alongside=0)
                self.assertEqual(len(list(Path(base).glob("slot-*/src/target"))), filled - emptied)
                # What it emptied is removed after.
                wait_until(lambda: not list(Path(base).glob("slot-*/evicted/*")))

    def test_a_lease_on_a_short_disk_trims_others_only_when_emptying_one_is_too_little(self):
        free = shutil.disk_usage(tempfile.gettempdir()).free // 2**30
        if free < 4:
            self.skipTest("too little free space to place a floor below it")
        # What a lease starts in a session of its own is done before it goes on.
        prelude = textwrap.dedent("""
            import subprocess
            class Popen(subprocess.Popen):
                def __init__(self, *arguments, **options):
                    super().__init__(*arguments, **options)
                    if options.get("start_new_session") and options.get("stdout") == subprocess.DEVNULL:
                        self.wait()
            subprocess.Popen = Popen
        """)
        for alongside, enough in ((0, True), (2**62, False)):
            with self.subTest(enough=enough), self.slots() as base:
                sessions = []
                for index in range(3):
                    sessions.append(incremental_session(Path(base, f"slot-{index}"), "one-1", age=60))
                    self.slot_leased(base, index, "key" if index == 2 else f"checkout-{index}", 60 - index)
                self.assertEqual(self.leased_slot(
                    base, 1, floor=free * 2 // 3, budget=0, alongside=alongside, prelude=prelude), 2)
                self.assertFalse(Path(base, "slot-0/src/target").exists())
                self.assertEqual(sessions[1].exists(), enough)

    def test_a_further_slot_is_made_while_the_disk_holds_one(self):
        with self.slots() as base:
            self.hold(base, 0, None)
            lease, lines = self.lease(base)
            leased = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            self.assertEqual(leased["index"], 1)
            self.assertEqual(leased["path"], os.path.realpath(Path(base, "slot-1")))
            self.assertRegex(leased["generation"], r"^[0-9a-f]{32}$")

    def test_no_further_slot_is_made_without_disk_for_one_or_beyond_the_most(self):
        for slots, slot_disk in ((2, 2**62), (1, 0)):
            with self.subTest(slots=slots, slot_disk=slot_disk), \
                    self.slots() as base:
                lock = self.hold(base, 0, None)
                lease, lines = self.lease(base, slots=slots, slot_disk=slot_disk)
                self.assertEqual(lines.next(HANG_GUARD), "wait")
                with self.assertRaises(TimeoutError):
                    lines.next(1.5)
                self.assertFalse(Path(base, "slot-1").exists())
                fcntl.flock(lock, fcntl.LOCK_UN)
                self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)

    def test_only_a_live_test_can_free_admission_and_its_workspace_stays_locked(self):
        with self.slots() as base:
            running_test, lines = self.lease(base, slots=1, kind="test:1:run")
            testing = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            marker = Path(testing["path"], "test-running")
            lease, lines = self.lease(base, slots=1)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            marker.write_text(f"{testing['generation']} {time.monotonic_ns()}\n")
            building = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            self.assertEqual(building["index"], 1)
            (Path(testing["path"]) / "src/target").mkdir()
            agent = agent_scope()
            self.assertTrue(agent["leased"](testing["path"]))
            with patch.dict(agent, {"trim": unittest.mock.Mock()}):
                agent["trim_free"](base, 0, 0)
                agent["trim"].assert_not_called()
            # Even with a spare workspace, a build still uses the only
            # admission place until it has released its lease.
            running_test.stdin.close()
            self.assertEqual(running_test.wait(timeout=HANG_GUARD), 0)
            other, lines = self.lease(base, slots=1)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            # A delayed marker from the previous generation cannot release
            # this new lease, including when the old process died abruptly.
            self.assertIsNone(agent["test_started"](testing["path"]))
            other.stdin.close()
            self.assertEqual(other.wait(timeout=HANG_GUARD), 0)

    def test_a_running_test_cannot_force_a_spare_when_disk_is_low(self):
        with self.slots() as base:
            running_test, lines = self.lease(base, slots=1, kind="test:1:run")
            testing = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
            Path(testing["path"], "test-running").write_text(
                f"{testing['generation']} {time.monotonic_ns()}\n")
            lease, lines = self.lease(base, slots=1, slot_disk=2**62)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            self.assertFalse(Path(base, "slot-1").exists())
            running_test.stdin.close()
            self.assertEqual(running_test.wait(timeout=HANG_GUARD), 0)
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_slots_made_lately_count_as_full_until_they_fill(self):
        with self.slots() as base:
            stat = os.statvfs(base)
            slot_disk = int(stat.f_bavail * stat.f_frsize * 0.6)
            self.hold(base, 0, None)
            first, lines = self.lease(base, slots=8, slot_disk=slot_disk)
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
            # Slot 1 holds nothing yet, but will.
            second, lines = self.lease(base, slots=8, slot_disk=slot_disk)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            with self.assertRaises(TimeoutError):
                lines.next(1.5)
            self.assertFalse(Path(base, "slot-2").exists())

    def test_the_same_build_waits_for_its_slot_rather_than_build_again_elsewhere(self):
        with self.slots() as base:
            lock = self.hold(base, 0, {"build": "same", "key": "key"})
            lease, lines = self.lease(base, build="same")
            self.assertEqual(lines.next(HANG_GUARD), "wait same")
            with self.assertRaises(TimeoutError):
                lines.next(1.5)
            self.assertFalse(Path(base, "slot-1").exists())
            # Another build goes ahead of it, into a further slot.
            other, others = self.lease(base, build="other")
            self.assertEqual(json.loads(others.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
            fcntl.flock(lock, fcntl.LOCK_UN)
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            grants = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            granted = next(grant for grant in grants if grant["slot"] == 0)
            held = json.loads(Path(base, "holds.log").read_text())
            self.assertEqual(held["slot"], 0)
            self.assertEqual(granted["waited"], 0)
            self.assertIsInstance(granted["queue_ms"], int)
            self.assertGreaterEqual(granted["queue_ms"], 1500)
            self.assertEqual(held["queue_ms"], granted["queue_ms"])

    def test_a_build_that_waited_for_the_same_one_gets_back_in_line(self):
        with self.slots() as base:
            lock = self.hold(base, 0, {"build": "same", "key": "key"})
            waiter, waits = self.lease(base, slots=1, build="same")
            self.assertEqual(waits.next(HANG_GUARD), "wait same")
            # The head of the line meanwhile, as another build would be.
            line = open(Path(base, "queue"), "a")
            self.addCleanup(line.close)
            fcntl.flock(line, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(lock, fcntl.LOCK_UN)
            # The slot is free, and it still takes its turn.
            self.assertEqual(waits.next(HANG_GUARD), "wait")
            with self.assertRaises(TimeoutError):
                waits.next(1.5)
            line.close()
            self.assertEqual(json.loads(waits.next(HANG_GUARD).removeprefix("slot "))["index"], 0)

    def in_line(self, base, *checkouts):
        """A held slot, and the line of builds that wait for it."""
        lock = self.hold(base, 0)
        waiting = []
        for ahead, checkout in enumerate(checkouts):
            lease, lines = self.lease(base, slots=1, place=checkout, kind="check:1")
            self.assertEqual(lines.next(HANG_GUARD), f"wait line {ahead}" if ahead else "wait")
            waiting.append((lease, lines))
        return lock, waiting

    def leave(self, lease):
        """Ends a lease as a build that ended does, or was cancelled in line."""
        os.write(lease.stdin.fileno(), offload.LEASE_DONE)
        self.lose(lease)

    def lose(self, lease):
        """Ends a lease as a lost connection does."""
        lease.stdin.close()
        self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def assert_granted(self, lines):
        self.assertTrue(lines.next(HANG_GUARD).startswith("slot "))

    def test_a_checkout_that_comes_back_takes_its_place_in_line_again(self):
        with self.slots() as base:
            lock, [first, second, third] = self.in_line(base, "first", "second", "third")
            self.leave(second[0])
            again, lines = self.lease(base, slots=1, place="second")
            self.assertEqual(lines.next(HANG_GUARD), "wait line 1")
            lock.close()
            self.assert_granted(first[1])
            self.leave(first[0])
            self.assert_granted(lines)
            with self.assertRaises(TimeoutError):
                third[1].next(1)
            self.leave(again)
            self.assert_granted(third[1])
            self.leave(third[0])
            grants = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertEqual([grant["returned"] for grant in grants], [False, True, False])
            # Each place ends with the lease it waited for.
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_a_build_whose_connection_was_lost_leaves_its_place_and_an_ended_one_none(self):
        for end, ahead, order in (
                (self.lose, "wait", ["first", "second", "third", "again", "fourth"]),
                (self.leave, "wait line 2", ["first", "second", "third", "fourth", "again"])):
            with self.subTest(end=end.__name__), self.slots() as base:
                lock, line = self.in_line(base, "first", "second", "third", "fourth")
                builds = dict(zip(("first", "second", "third", "fourth"), line))
                lock.close()
                self.assert_granted(builds["first"][1])
                end(builds["first"][0])
                self.assert_granted(builds["second"][1])
                # The third is at the head of the line, which it keeps.
                builds["again"] = self.lease(base, slots=1, place="first")
                self.assertEqual(builds["again"][1].next(HANG_GUARD), ahead)
                self.leave(builds["second"][0])
                for name, after in zip(order[2:], [*order[3:], None]):
                    self.assert_granted(builds[name][1])
                    if after is not None:
                        with self.assertRaises(TimeoutError):
                            builds[after][1].next(1)
                    self.leave(builds[name][0])
                self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def fail_build(self, lease, lines, *events):
        """Ends a granted lease as a build that failed does, once its commands
        recorded `events`. What the lease says to it."""
        slot = json.loads(lines.next(HANG_GUARD).removeprefix("slot "))
        journal = Path(slot["path"], f"lease-phases-{slot['generation']}.jsonl")
        with open(journal, "a") as file:
            file.writelines(json.dumps(event) + "\n" for event in events)
        os.write(lease.stdin.fileno(), offload.LEASE_FAILED)
        self.lose(lease)
        return lines.next(HANG_GUARD)

    def test_a_build_that_does_not_compile_leaves_its_place_but_not_forever(self):
        with self.slots() as base:
            lock, [broken, following] = self.in_line(base, "broken", "other")
            lock.close()
            for more in (1, 0):
                self.assertEqual(self.fail_build(*broken, ("status", 101)), f"kept {more}")
                self.assert_granted(following[1])
                # Before it is back, others come. The first is at the head of
                # the line, which it keeps.
                head = self.lease(base, slots=1, place="head")
                self.assertEqual(head[1].next(HANG_GUARD), "wait")
                passed = self.lease(base, slots=1, place="passed")
                self.assertEqual(passed[1].next(HANG_GUARD), "wait line 1")
                broken = self.lease(base, slots=1, place="broken", kind="check:1")
                self.assertEqual(broken[1].next(HANG_GUARD), "wait")
                self.leave(following[0])
                self.assert_granted(head[1])
                self.leave(head[0])
                following = passed
            self.assertIsNone(self.fail_build(*broken, ("status", 101)))
            self.assert_granted(following[1])
            self.leave(following[0])
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_only_a_build_that_failed_before_its_tests_leaves_its_place(self):
        ran = ("run_started_ns", 5), ("run_finished_ns", 9)
        for kind, events, kept in (
                ("test:1:run", [("status", 101)], True),
                (offload.CHECKS, [("status", 0)], True),  # its warnings failed it
                ("hold:cargo-lane", [("status", 0)], False),  # the development runner's
                ("hold:test-lib", [("status", 0), *ran, ("status", 101)], False),
                ("test:1:run", [*ran, ("status", 101)], False),
                ("hold:sh", [], False),  # no Cargo command ran
                ("hold:sh", [("status", 0), ("status", 101)], True),
                ("hold:sh", [("status", 0)], False),  # what failed came after its build
                (offload.CHECKS, [("status", 0), ("status", 137)], False),  # killed, as for its memory
                ("test:1", [("combined_ms", 5), ("status", 101)], False),  # documentation tests
                ("run:1", [("status", 101)], False)):  # not known what ran
            with self.subTest(kind=kind, events=events), self.slots() as base:
                self.assertEqual(self.fail_build(*self.lease(base, kind=kind), *events), "kept 1" if kept else None)

    def test_a_place_counts_the_failures_that_older_gates_pass_over(self):
        older = runpy.run_path(str(ROOT / "tests/fixtures/cargo-offload-place-90.py"))["Place"]
        place = self.places()
        with self.slots() as base:
            for yields in (False, True):
                first = place(base, "same", "yields" if yields else "")
                first.enter()
                first.hold()
                self.assertTrue(first.fail())
                # A stop between two failures doesn't start the count anew.
                again = place(base, "same", "yields" if yields else "")
                again.enter()
                self.assertEqual((again.since, again.failures), (first.since, 1))
                again.leave()
                again = place(base, "same", "yields" if yields else "")
                again.enter()
                again.hold()
                self.assertTrue(again.fail())
                back = older(base, "same")
                back.enter()
                self.assertTrue(back.returned)
                back.leave()
                last = place(base, "same")
                last.enter()
                last.step_out()
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_a_lost_builds_place_is_found_before_its_lease_learns_of_the_loss(self):
        place = self.places()
        with self.slots() as base:
            for found in ("named", "silent"):
                with self.subTest(found=found):
                    lost = place(base, "same")
                    lost.enter()
                    lost.hold()
                    # A build beside one whose caller is there gets its own.
                    beside = place(base, "same")
                    beside.enter()
                    self.assertFalse(beside.returned)
                    beside.step_out()
                    if found == "silent":
                        quiet = time.time() - offload.CALLER_SILENCE - 1
                        os.utime(lost.path, (quiet, quiet))
                    again = place(base, "same")
                    again.enter(lost.since if found == "named" else None)
                    self.assertEqual((again.returned, again.since), (True, lost.since))
                    # The place is taken: the lease has none left to leave.
                    lost.heard()
                    lost.leave()
                    self.assertEqual(sorted(os.listdir(Path(base, "waiting"))),
                                     [".lock", os.path.basename(again.path)])
                    again.step_out()

    def test_a_place_in_line_is_not_kept_for_long_or_for_a_build_that_gives_way(self):
        for checkout, away in (("second", offload.PLACE_KEPT + 1), ("", 0)):
            with self.subTest(checkout=checkout), self.slots() as base:
                lock, [first, second, third] = self.in_line(base, "first", checkout, "third")
                self.leave(second[0])
                left = time.time() - away
                for place in Path(base, "waiting").iterdir():
                    if place.name != ".lock":
                        os.utime(place, (left, left))
                again, lines = self.lease(base, slots=1, place=checkout)
                self.assertEqual(lines.next(HANG_GUARD), "wait line 2")
                for lease, _ in (first, third):
                    self.leave(lease)
                self.leave(again)
                lock.close()

    def test_two_builds_of_a_checkout_each_have_their_place(self):
        with self.slots() as base:
            lock, waiting = self.in_line(base, "same", "same", "other")
            for lease, _ in waiting[:2]:
                self.leave(lease)
            for ahead in (0, 1):
                lease, lines = self.lease(base, slots=1, place="same")
                self.assertEqual(lines.next(HANG_GUARD), f"wait line {ahead}" if ahead else "wait")
            lock.close()

    def test_a_place_is_kept_after_the_checkouts_earlier_build_was_granted(self):
        with self.slots() as base:
            lock, [first, other, second, last] = self.in_line(base, "same", "other", "same", "last")
            lock.close()
            self.assert_granted(first[1])
            self.leave(second[0])
            again, lines = self.lease(base, slots=1, place="same")
            self.assertEqual(lines.next(HANG_GUARD), "wait line 1")
            self.leave(first[0])
            self.assert_granted(other[1])
            self.leave(other[0])
            self.assert_granted(lines)
            self.leave(again)
            self.assert_granted(last[1])

    def test_a_trains_build_goes_ahead_of_those_that_wait(self):
        with self.slots() as base:
            lock, [first, second] = self.in_line(base, "first", "second")
            train, lines = self.lease(base, slots=1, place="train", train=True)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            lock.close()
            # The head of the line keeps the slot it is already waiting for.
            self.assert_granted(first[1])
            self.leave(first[0])
            self.assert_granted(lines)
            with self.assertRaises(TimeoutError):
                second[1].next(1)
            self.leave(train)
            self.assert_granted(second[1])
            self.leave(second[0])
            grants = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertEqual([grant["train"] for grant in grants], [False, True, False])

    def test_a_trains_build_passes_only_those_that_came_within_its_lead(self):
        place = self.places()
        with self.slots() as base:
            long, short = place(base, "long"), place(base, "short")
            long.since = time.time_ns() - (offload.TRAIN_LEAD + 60) * 10**9
            short.since = time.time_ns() - (offload.TRAIN_LEAD - 60) * 10**9
            train = place(base, "train", "train")
            for one in (long, short, train):
                one.enter()
            line = [path for since, path, _ in sorted((since, path, waiting) for path, since, waiting
                                                      in train.places())]
            self.assertEqual(line, [long.path, train.path, short.path])
            # Coming back to a place it left, it gains nothing more.
            train.leave()
            again = place(base, "train", "train")
            again.enter()
            self.assertEqual((again.returned, again.since), (True, train.since))
            again.step_out()
            # An ordinary build of its checkout left a later one.
            ordinary = place(base, "train")
            ordinary.enter()
            ordinary.leave()
            train = place(base, "train", "train")
            train.enter()
            self.assertLess(train.since, short.since)
            for one in (long, short, train):
                one.step_out()

    def test_a_quick_build_passes_longer_ones_that_came_lately(self):
        def log(base, **kinds):
            with open(Path(base, "holds.log"), "w") as record:
                record.writelines(json.dumps({"own": True, "held": held, "kind": kind}) + "\n"
                                  for kind, times in kinds.items() for held in times)
        few = offload.QUICK_NEEDED - 1
        for times, standing, first in (
                ([9999] * few + [offload.QUICK - 1] * (few + 1), {}, True),
                ([offload.QUICK] * 9, {}, False),
                ([1] * few, {}, False),  # too few to tell
                ([1] * 9, {"yields": True}, False)):
            with self.subTest(times=times, standing=standing), self.slots() as base:
                log(base, clippy=times)
                lock, [head, long] = self.in_line(base, "head", "long")
                short, lines = self.lease(base, slots=1, place="short", kind="clippy", **standing)
                self.assertIn(lines.next(HANG_GUARD), ("wait", "wait line 0") if first else ("wait line 2",))
                lock.close()
                self.assert_granted(head[1])
                self.leave(head[0])
                order = [(short, lines), long] if first else [long, (short, lines)]
                self.assert_granted(order[0][1])
                with self.assertRaises(TimeoutError):
                    order[1][1].next(1)
                self.leave(order[0][0])
                self.assert_granted(order[1][1])
                self.leave(order[1][0])
                grants = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
                self.assertEqual([grant["quick"] for grant in grants], [False, first, False])

    def test_a_quick_build_passes_none_that_waited_longer_than_its_lead(self):
        place = self.places()
        with self.slots() as base:
            long, short, quick = place(base, "long"), place(base, "short"), place(base, "quick", "quick")
            long.since = time.time_ns() - (offload.QUICK_LEAD + 60) * 10**9
            short.since = time.time_ns() - (offload.QUICK_LEAD - 60) * 10**9
            for one in (long, short, quick):
                one.enter()
            self.assertEqual([path for _, path in quick.ahead()], [long.path])
            self.assertEqual([path for _, path in short.ahead()], [long.path, quick.path])
            # Its place gives a longer command no lead.
            quick.leave()
            again = place(base, "quick")
            again.enter()
            self.assertEqual((again.returned, again.since), (True, quick.since + offload.QUICK_LEAD * 10**9))
            for one in (long, short, again):
                one.step_out()

    def test_a_waiting_build_hears_why_others_went_ahead(self):
        place = self.places()
        with self.slots() as base:
            back = place(base, "back")
            back.enter()
            back.leave()
            before, mine = place(base, "before", "quick"), place(base, "mine")
            before.enter()
            mine.enter()
            back, quick, train = place(base, "back"), place(base, "quick", "quick"), place(base, "train", "train")
            for one in (back, quick, train):
                time.sleep(0.01)
                one.enter()
            self.assertEqual(len(mine.ahead()), 4)
            passed = mine.passed_by(mine.ahead())
            # Not the one that was there before.
            self.assertEqual(passed, ["back=1", "quick=1", "train=1"])
            self.assertEqual(offload.went_ahead(passed),
                             "; went ahead of this one: 1 quick, which usually take a few minutes, "
                             "1 back in the place it had, 1 testing several pull requests at once")
            self.assertEqual(offload.went_ahead([]), "")
            for one in (before, mine, back, quick, train):
                one.step_out()

    def test_a_build_that_can_wait_lets_the_others_in_line_go_first(self):
        with self.slots() as base:
            lock, [first] = self.in_line(base, "first")
            patient, patient_lines = self.lease(base, slots=1, place="patient", yields=True)
            self.assertEqual(patient_lines.next(HANG_GUARD), "wait line 1")
            # An older gate's build says nothing of how it stands.
            later, later_lines = self.lease(base, slots=1, place="later")
            self.assertEqual(later_lines.next(HANG_GUARD), "wait line 1")
            lock.close()
            self.assert_granted(first[1])
            self.leave(first[0])
            self.assert_granted(later_lines)
            with self.assertRaises(TimeoutError):
                patient_lines.next(1)
            self.leave(later)
            self.assert_granted(patient_lines)
            self.leave(patient)
            grants = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertEqual([grant["yields"] for grant in grants], [False, False, True])
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_a_build_that_can_wait_steps_back_from_the_head_of_the_line(self):
        with self.slots() as base:
            lock = self.hold(base, 0)
            patient, patient_lines = self.lease(base, slots=1, place="patient", yields=True)
            self.assertEqual(patient_lines.next(HANG_GUARD), "wait")
            later, later_lines = self.lease(base, slots=1, place="later")
            # It may find the head still holding the queue.
            wait_until(lambda: self.head(base) == "later")
            lock.close()
            while (line := later_lines.next(HANG_GUARD)).startswith("wait"):
                pass
            self.assertTrue(line.startswith("slot "))
            with self.assertRaises(TimeoutError):
                patient_lines.next(1)
            self.leave(later)
            self.assert_granted(patient_lines)
            self.leave(patient)

    def head(self, base):
        """Which of the two checkouts above is first in line."""
        waiting = sorted((since, os.path.basename(path)) for path, since, live
                         in self.places()(base, "").places() if live)
        names = {hashlib.sha256(name.encode()).hexdigest()[:24]: name for name in ("patient", "later")}
        return names[waiting[0][1][:24]] if waiting else None

    def test_a_build_that_can_wait_gives_way_only_so_long(self):
        place = self.places()
        with self.slots() as base:
            patient = place(base, "patient", "yields")
            patient.enter()
            within, after = place(base, "within"), place(base, "after")
            within.since = patient.since - 60 * 10**9
            after.since = patient.since + 60 * 10**9
            for one in (within, after):
                one.enter()
            self.assertAlmostEqual(patient.since / 1e9, time.time() + offload.GIVES_WAY, delta=HANG_GUARD)
            self.assertEqual([path for _, path in patient.ahead()], [within.path])
            self.assertEqual([path for _, path in after.ahead()], [within.path, patient.path])
            for one in (patient, within, after):
                one.step_out()

    def test_a_build_that_can_wait_or_runs_in_the_background_gives_way(self):
        for idle, train, standing in ((None, False, ""), ("0", False, ""), ("queued", False, "yields"),
                                      ("1", False, "yields"), ("queued", True, "train")):
            with self.subTest(idle=idle, train=train):
                environment = {} if idle is None else {"CAGENTS_BUILD_IDLE": idle}
                build = SimpleNamespace(environment=environment, in_train=lambda top, train=train: train)
                self.assertEqual(offload.Offload.standing(build, "/checkout"), standing)

    def test_builds_of_older_gates_and_ones_that_can_wait_share_a_line(self):
        older = runpy.run_path(str(ROOT / "tests/fixtures/cargo-offload-place-90.py"))["Place"]
        place = self.places()
        def order(base):
            """The line as each gate's builds see it."""
            seen = [[os.path.basename(path) for _, path in
                     sorted((since, path) for path, since, waiting in kind(base, "").places() if waiting)]
                    for kind in (older, place)]
            self.assertEqual(*seen)
            return seen[0]
        def name(one):
            return os.path.basename(one.path)
        with self.slots() as base:
            before, patient, after = older(base, "before"), place(base, "patient", "yields"), older(base, "after")
            train, new = older(base, "train", offload.TRAIN_LEAD), place(base, "new")
            for one in (before, patient, after, train, new):
                one.enter()
            self.assertEqual(order(base), [name(one) for one in (train, before, after, new, patient)])
            # The older gate's build waits for none that can wait.
            for one in (train, before):
                one.step_out()
            after.wait(lambda ahead: self.fail(f"{ahead} ahead"))
            # Each gate's build takes over the place the other's left.
            for left, back in ((after, place(base, "after")), (new, older(base, "new"))):
                left.leave()
                back.enter()
                self.assertEqual((back.returned, back.since), (True, left.since))
                back.step_out()
            # An older gate doesn't know when one that can wait came, so its
            # build gets in line as one that comes now.
            patient.leave()
            back = older(base, "patient")
            back.enter()
            self.assertTrue(back.returned)
            self.assertAlmostEqual(back.since / 1e9, time.time(), delta=HANG_GUARD)
            back.step_out()
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_a_place_goes_by_when_it_was_taken_whether_or_not_the_build_can_wait(self):
        place = self.places()
        gives_way = offload.GIVES_WAY * 10**9
        with self.slots() as base:
            for before, now in ((True, True), (True, False), (False, True)):
                for end in ("leave", "lost"):
                    with self.subTest(before=before, now=now, end=end):
                        first = place(base, "same", "yields" if before else "")
                        first.enter()
                        if end == "lost":
                            first.hold()
                        else:
                            first.leave()
                        again = place(base, "same", "yields" if now else "")
                        again.enter(first.since if end == "lost" else None)
                        self.assertTrue(again.returned)
                        self.assertEqual(again.since - now * gives_way, first.since - before * gives_way)
                        again.step_out()
            self.assertEqual(os.listdir(Path(base, "waiting")), [".lock"])

    def test_a_waiting_build_hears_how_many_are_ahead_of_it_now(self):
        often = offload.REMOTE_AGENT.replace(f"GIVES_WAY, LINE_TOLD = {offload.GIVES_WAY}, {offload.LINE_TOLD}\n",
                                             f"GIVES_WAY, LINE_TOLD = {offload.GIVES_WAY}, 0.2\n")
        self.assertNotEqual(often, offload.REMOTE_AGENT)
        with self.slots() as base:
            lock, [first, second, third] = self.in_line(base, "first", "second", "third")
            with patch.object(offload, "REMOTE_AGENT", often):
                last, lines = self.lease(base, slots=1, place="last")
                self.assertEqual(lines.next(HANG_GUARD), "wait line 3")
                # Not the one just before it, whose end it waits for.
                self.leave(second[0])
                self.assertEqual(lines.next(HANG_GUARD), "wait line 2")
                with self.assertRaises(TimeoutError):
                    lines.next(1)
                self.leave(first[0])
                self.leave(third[0])
                while (line := lines.next(HANG_GUARD)) != "wait line 0":
                    # A lease that ends may still have the end of the line.
                    self.assertIn(line, ("wait", "wait line 1"))
                lock.close()
                self.assert_granted(lines)
                with self.assertRaises(TimeoutError):
                    lines.next(1)
                self.leave(last)

    def places(self):
        """The agent's Place."""
        agent = {"__name__": "agent"}
        source = offload.REMOTE_AGENT
        source = source[source.index("class Place:"):source.index("def repair_incremental(")]
        exec("import contextlib, fcntl, hashlib, os, re, time\n"
             f"PLACE_KEPT, CALLER_SILENCE = {offload.PLACE_KEPT}, {offload.CALLER_SILENCE}\n"
             f"FAILURES_FORGIVEN = {offload.FAILURES_FORGIVEN}\n"
             f"GIVES_WAY, TRAIN_LEAD = {offload.GIVES_WAY}, {offload.TRAIN_LEAD}\n"
             f"QUICK_LEAD = {offload.QUICK_LEAD}\n" + source, agent)
        return agent["Place"]

    def test_a_place_outlasts_a_wait_outside_the_line(self):
        place = self.places()
        with self.slots() as base:
            aside, other = place(base, "aside"), place(base, "other")
            aside.enter()
            other.enter()
            aside.step_out()
            # A build of the same checkout meanwhile has a place of its own.
            sibling = place(base, "aside")
            sibling.enter()
            self.assertFalse(sibling.returned)
            self.assertGreater(sibling.since, other.since)
            sibling.step_out()
            aside.leave()
            again = place(base, "aside")
            again.enter()
            self.assertEqual((again.returned, again.since), (True, aside.since))
            again.step_out()
            other.step_out()

    def test_a_wait_for_a_build_that_was_granted_does_not_become_one_for_its_checkouts_next(self):
        """Between reading the line and waiting for the build ahead, that one
        may get its slot and its checkout's next build line up."""
        with self.slots() as base:
            lock, [first] = self.in_line(base, "first")
            paused = Path(base, "paused")
            go = Path(base, "go")
            waiter, lines = self.lease(base, slots=1, place="second", prelude=textwrap.dedent(f"""
                import builtins, os, time
                def open(path, *arguments, _open=builtins.open, **options):
                    # It looks at the build ahead as it gets in line, to
                    # count who is ahead, and then to wait for it.
                    if "/waiting/" in str(path) and not os.path.basename(path).startswith("."):
                        open.looks[path] = open.looks.get(path, 0) + 1
                        if open.looks[path] == 3:
                            _open({str(paused)!r}, "w").close()
                            while not os.path.exists({str(go)!r}):
                                time.sleep(0.05)
                    return _open(path, *arguments, **options)
                open.looks = dict()
                """))
            self.assertEqual(lines.next(HANG_GUARD), "wait line 1")
            wait_until(paused.exists)
            lock.close()
            self.assert_granted(first[1])
            after, after_lines = self.lease(base, slots=1, place="first")
            self.assertEqual(after_lines.next(HANG_GUARD), "wait line 1")
            go.touch()
            self.leave(first[0])
            while (line := lines.next(HANG_GUARD)).startswith("wait"):
                pass
            self.assertTrue(line.startswith("slot "))
            self.leave(waiter)
            self.assert_granted(after_lines)

    def test_a_lease_ends_at_its_limit_however_its_caller_does(self):
        with self.slots() as base:
            lock = self.hold(base, 0)
            lease, lines = self.lease(base, slots=1, limit=3)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            # The wait for the slot does not count.
            with self.assertRaises(subprocess.TimeoutExpired):
                lease.wait(timeout=5)
            lock.close()
            self.assert_granted(lines)
            self.assertEqual(lease.wait(timeout=HANG_GUARD), offload.EXPIRED)

    def test_a_build_whose_caller_is_gone_leaves_the_line(self):
        silent = offload.REMOTE_AGENT.replace(f", {offload.PLACE_KEPT}, {offload.CALLER_SILENCE}\n",
                                              f", {offload.PLACE_KEPT}, 5\n")
        with self.slots() as base:
            lock, [first] = self.in_line(base, "first")
            with patch.object(offload, "REMOTE_AGENT", silent), patch.object(offload, "CALLER_SIGN", 0.5):
                # Its connection stays open, as when its host lost power.
                gone, line = self.lease(base, slots=1, place="gone")
                self.assertEqual(line.next(HANG_GUARD), "wait line 1")
                calling, lines = self.lease(base, slots=1, place="calling")
                threading.Thread(target=offload.Offload.show_signs, args=(calling,), daemon=True).start()
                self.assertEqual(gone.wait(timeout=HANG_GUARD), 0)
                self.leave(first[0])
                lock.close()
                # It may find the first one's end of the line still closing.
                while (line := lines.next(HANG_GUARD)).startswith("wait"):
                    pass
                self.assertTrue(line.startswith("slot "))
            # A lease is not a wait: it lasts while its connection does.
            with self.assertRaises(subprocess.TimeoutExpired):
                calling.wait(timeout=7)
            self.leave(calling)

    def test_without_places_builds_wait_in_the_order_they_arrive(self):
        with self.slots() as base:
            Path(base, "waiting").write_text("not a directory")
            lock = self.hold(base, 0)
            waiting = [self.lease(base, slots=1) for _ in range(2)]
            for _, lines in waiting:
                self.assertEqual(lines.next(HANG_GUARD), "wait")
            lock.close()
            for lease, lines in waiting:
                self.leave(lease)

    def recorded_holds(self, base, moved, stayed, count=20):
        """A record of leases held for `moved` seconds in another checkout's
        slot and `stayed` in their own, `count` of each."""
        with open(Path(base, "holds.log"), "w") as record:
            for held, own in [(moved, False), (stayed, True)] * count:
                record.write(json.dumps({"time": 0, "slot": 0, "key": "k", "own": own,
                                         "held": held}) + "\n")

    def test_a_checkout_waits_for_its_own_busy_slot_while_that_is_worth_it(self):
        with self.slots() as base:
            # Moving costs some four minutes; its own slot's command, a
            # moment old, is expected to end well before.
            self.recorded_holds(base, moved=300, stayed=40)
            lock = self.hold(base, 0, {"build": "", "key": "key", "own": True})
            self.slot_leased(base, 1, "checkout-1", 600)
            lease, lines = self.lease(base)
            self.assertEqual(lines.next(HANG_GUARD), "wait own")
            with self.assertRaises(TimeoutError):
                lines.next(1.5)
            # Out of the queue meanwhile: another checkout's build goes on.
            queue = open(Path(base, "queue"), "a")
            self.addCleanup(queue.close)
            fcntl.flock(queue, fcntl.LOCK_EX | fcntl.LOCK_NB)
            lock.close()
            # Even a warm workspace must wait its turn for build admission.
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            with self.assertRaises(TimeoutError):
                lines.next(1)
            queue.close()
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            records = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertTrue(records[-1]["own"])
            self.assertGreater(records[-1]["waited"], 1)
            # Its release records how long it held the slot, in its own.
            held = json.loads(Path(base, "holds.log").read_text().splitlines()[-1])
            self.assertEqual((held["slot"], held["key"], held["own"]), (0, "key", True))
            self.assertGreaterEqual(held["held"], 0)

    def test_a_checkout_does_not_wait_for_its_own_slot_when_that_is_not_worth_it(self):
        cases = {
            # Nothing recorded yet.
            "unmeasured": None,
            # Moving costs nothing.
            "no gain": (40, 40),
            # Its own slot's command has gone on longer than any recorded.
            "overdue": (300, 40),
        }
        for case, holds in cases.items():
            with self.subTest(case=case), self.slots() as base:
                if holds:
                    self.recorded_holds(base, *holds)
                self.hold(base, 0)
                if case == "overdue":
                    old = time.time() - 3600
                    os.utime(Path(base, "slot-0", "owner"), (old, old))
                self.slot_leased(base, 1, "checkout-1", 600)
                self.assertEqual(self.leased_slot(base, 2), 1)
                records = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
                self.assertEqual((records[-1]["own"], records[-1]["waited"]), (False, 0))

    def test_the_wait_for_a_checkouts_own_slot_ends_when_it_is_no_longer_worth_it(self):
        with self.slots() as base:
            # Moving costs two seconds, and its own slot's command is
            # expected to end in one; then it has gone on longer than any.
            self.recorded_holds(base, moved=42, stayed=40)
            self.hold(base, 0, {"build": "", "key": "key", "own": True})
            old = time.time() - 39
            os.utime(Path(base, "slot-0", "owner"), (old, old))
            self.slot_leased(base, 1, "checkout-1", 600)
            lease, lines = self.lease(base)
            self.assertEqual(lines.next(HANG_GUARD), "wait own")
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            records = [json.loads(line) for line in Path(base, "leases.log").read_text().splitlines()]
            self.assertFalse(records[-1]["own"])
            self.assertGreaterEqual(records[-1]["waited"], 0.5)

    def test_a_checkout_waiting_for_its_own_slot_moves_on_once_another_takes_it(self):
        with self.slots() as base:
            self.recorded_holds(base, moved=300, stayed=40)
            lock = self.hold(base, 0, {"build": "", "key": "key", "own": True})
            self.slot_leased(base, 1, "checkout-1", 600)
            lease, lines = self.lease(base)
            self.assertEqual(lines.next(HANG_GUARD), "wait own")
            # Another checkout's lease takes it as it frees.
            Path(base, "slot-0", "owner").write_text("checkout-0\n")
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            lock.close()

    def test_a_wait_for_its_own_slot_ends_in_line_even_with_every_slot_busy(self):
        with self.slots() as base:
            self.recorded_holds(base, moved=42, stayed=40)
            self.hold(base, 0, {"build": "", "key": "key", "own": True})
            old = time.time() - 39
            os.utime(Path(base, "slot-0", "owner"), (old, old))
            self.slot_leased(base, 1, "checkout-1", 600)
            lease, lines = self.lease(base)
            self.assertEqual(lines.next(HANG_GUARD), "wait own")
            # Taken meanwhile, so nothing is free once the wait ends.
            other = open(Path(base, "slot-1", "lock"), "a")
            self.addCleanup(other.close)
            fcntl.flock(other, fcntl.LOCK_EX)
            queue = open(Path(base, "queue"), "a")
            self.addCleanup(queue.close)

            def in_line():
                try:
                    fcntl.flock(queue, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
                fcntl.flock(queue, fcntl.LOCK_UN)
                return False
            wait_until(in_line)
            other.close()
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)

    def test_with_every_slot_busy_a_checkout_keeps_its_place_in_line(self):
        with self.slots() as base:
            self.recorded_holds(base, moved=300, stayed=40)
            own = self.hold(base, 0, {"build": "", "key": "key", "own": True})
            other = self.hold(base, 1)
            Path(base, "slot-1", "owner").write_text("checkout-1\n")
            Path(base, "slot-1", "src", "target").mkdir()
            lease, lines = self.lease(base)
            self.assertEqual(lines.next(HANG_GUARD), "wait")
            # Still at the head of the line, where a lease waits its turn.
            queue = open(Path(base, "queue"), "a")
            self.addCleanup(queue.close)
            with self.assertRaises(BlockingIOError):
                fcntl.flock(queue, fcntl.LOCK_EX | fcntl.LOCK_NB)
            own.close()
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 0)
            lease.stdin.close()
            self.assertEqual(lease.wait(timeout=HANG_GUARD), 0)
            other.close()

    def test_how_long_a_lease_is_expected_to_last_is_judged_by_those_like_it(self):
        agent = agent_scope()
        holds = [(30.0, True, "check:1")] * 10 + [(600.0, True, "test:2:run")] * 10 + \
                [(400.0, False, "check:1")] * 10 + [(1000.0, False, "test:2:run")] * 10
        self.assertEqual(agent["expected_rest"](holds, 10, "check:1", True), 20)
        self.assertEqual(agent["expected_rest"](holds, 10, "test:2:run", True), 590)
        self.assertEqual(agent["expected_rest"](holds, 10, "check:1", False), 390)
        # Too few of its kind: those as much in their own slot as it.
        self.assertEqual(agent["expected_rest"](holds[:15], 10, "test:2:run", True), 20)
        self.assertIsNone(agent["expected_rest"](holds, 2000, "check:1", True))
        self.assertEqual(agent["worth_waiting"](holds, "check:1"), 370)
        # Too few of its kind: every kind's.
        self.assertEqual(agent["worth_waiting"](holds, "build:2"), 1000 - 600)
        self.assertIsNone(agent["worth_waiting"](holds[:15], "check:1"))

    def test_what_cargo_says_is_kept_by_the_files_the_command_names(self):
        agent = agent_scope()
        with FixtureDirectory() as scope:
            slot = Path(scope.name)
            (slot / "src").mkdir()
            settings = slot / "src" / "settings.toml"
            settings.write_text("[build]\n")
            command = ["cargo", "metadata", "--config", str(settings)]
            key = lambda: agent["metadata_key"](str(slot), str(slot / "src"), command, {}, [])
            first = key()
            self.assertEqual(key(), first)
            settings.write_text("[build]\ntarget-dir = 'elsewhere'\n")
            self.assertNotEqual(key(), first)
            self.assertIsNone(agent["metadata_key"](str(slot), str(slot / "src"), command, {}, None))

    def test_the_same_build_from_another_checkout_is_not_waited_for(self):
        with self.slots() as base:
            self.hold(base, 0, {"build": "same", "key": "elsewhere"})
            lease, lines = self.lease(base, build="same")
            self.assertEqual(json.loads(lines.next(HANG_GUARD).removeprefix("slot "))["index"], 1)

    def test_closing_the_connection_ends_the_command_and_its_children(self):
        self.assert_connection_cleanup(capped=False)

    def test_closing_the_connection_ends_a_memory_capped_command_and_its_children(self):
        self.assert_connection_cleanup(capped=True)

    def assert_connection_cleanup(self, *, capped):
        with FixtureDirectory() as scope:
            base = scope.name
            Path(base, "src").mkdir()
            marker = Path(base, "pid")
            command = ["sh", "-c", f"sleep 120 & echo $! >{marker}; wait"]
            if capped:
                # Tests run under the memory limit once their build is done.
                cargo = Path(base, "cargo")
                cargo.write_text('#!/bin/sh\ncase " $* " in *" --no-run "*) exit 0 ;; esac\n'
                                 f"sleep 120 & echo $! >{marker}; wait\n")
                cargo.chmod(0o755)
                command = [str(cargo), "test"]
            agent = self.agent(scope, "run", base, ".", *command,
                               prelude=self.group_signal_guard(finishing=False), stdin=subprocess.PIPE)
            request = {"environment": {"CAGENTS_MEMORY_MAX": "128M", "CAGENTS_MEMORY_SWAP_MAX": "0"},
                       "tools": TOOLS}
            agent.stdin.write(json.dumps(request).encode() + b"\n")
            agent.stdin.flush()
            deadline = time.monotonic() + HANG_GUARD
            while not marker.exists() or not marker.read_text().strip():
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)
            sleeper = int(marker.read_text())
            agent.stdin.close()
            self.assertEqual(agent.wait(timeout=HANG_GUARD), 130)
            deadline = time.monotonic() + HANG_GUARD
            with contextlib.suppress(FileNotFoundError):
                while Path(f"/proc/{sleeper}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z":
                    self.assertLess(time.monotonic(), deadline, "the command's child outlived it")
                    time.sleep(0.05)

    def test_a_finished_command_keeps_its_status(self):
        with FixtureDirectory() as scope:
            base = scope.name
            Path(base, "src").mkdir()
            # The connection stays open, as it does while the gate waits.
            agent = self.agent(scope, "run", base, ".", "sh", "-c", 'test "$PROBE" = x && exit 7',
                               stdin=subprocess.PIPE)
            agent.stdin.write(json.dumps({"environment": {"PROBE": "x"}, "tools": TOOLS}).encode() + b"\n")
            agent.stdin.flush()
            self.assertEqual(agent.wait(timeout=HANG_GUARD), 7)

    def test_the_command_may_open_as_many_files_as_the_host_allows(self):
        hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
        # An older gate's request still names a limit, which no longer
        # lowers it.
        for request in ({"environment": {}, "tools": TOOLS},
                        {"environment": {}, "tools": TOOLS, "open_files": 64}):
            with self.subTest(request=request), FixtureDirectory() as scope:
                base = scope.name
                Path(base, "src").mkdir()
                # The agent starts low, as an ssh session's 1024 does.
                agent = self.agent(
                    scope, "run", base, ".", "sh", "-c", "ulimit -Sn",
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                    preexec_fn=lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (32, hard)))
                # The connection stays open, as it does while the gate waits.
                agent.stdin.write(json.dumps(request).encode() + b"\n")
                agent.stdin.flush()
                self.assertEqual(agent.wait(timeout=HANG_GUARD), 0)
                reported = agent.stdout.read().decode().strip()
                self.assertEqual(reported, "unlimited" if hard == resource.RLIM_INFINITY
                                 else str(hard))


class Trim(unittest.TestCase):
    """The bound on a slot's build output, which its lease, or the guard for
    a slot no lease holds, applies under the slot's locks."""

    def setUp(self):
        self.agent = agent_scope()
        directory = tempfile.TemporaryDirectory(prefix="cagents-trim-")
        self.addCleanup(directory.cleanup)
        self.slot = Path(directory.name, "slot-0")
        self.slot.mkdir()
        self.removed = []

    def repair_incremental(self, build, epoch="epoch"):
        # Exercise the rename without launching an idle remover in this process.
        repair = self.agent["repair_incremental"]
        with patch.dict(repair.__globals__, {"remove_evicted": lambda _slots: None}):
            return repair(str(self.slot), str(build), epoch)

    def share_units(self, build, epoch="epoch", **environment):
        share = self.agent["share_units"]
        with patch.dict(share.__globals__, {"remove_evicted": self.removed.append}):
            share(str(self.slot), str(build), environment, epoch)

    def trim(self, budget, pressed=False):
        return self.agent["trim"](str(self.slot), budget, pressed)

    def test_incremental_repair_evicts_legacy_state_once_but_keeps_compiled_outputs(self):
        build = self.slot / "src/target"
        output = build / "debug/deps/libcached.rlib"
        output.parent.mkdir(parents=True)
        output.write_bytes(b"compiled")
        legacy = incremental_session(self.slot, "legacy-1", age=60)
        self.assertTrue(self.repair_incremental(build))
        self.assertFalse(legacy.exists())
        fresh = incremental_session(self.slot, "fresh-2", age=10)
        self.assertTrue(self.repair_incremental(build))
        self.assertTrue(fresh.exists())
        self.assertEqual(output.read_bytes(), b"compiled")
        # A lease from an older gate cannot attest to what it built.
        self.assertTrue(self.repair_incremental(build, "new epoch"))
        self.assertFalse(fresh.exists())
        self.assertEqual(output.read_bytes(), b"compiled")

    def test_a_slot_takes_up_the_unit_store_once(self):
        build = self.slot / "src/target"
        output = build / "debug/deps/libcached.rlib"
        fingerprint = build / "debug/.fingerprint/cached-1"
        leftover = build / ".cagents-units/1-libcached.rlib"
        for path in (output.parent, fingerprint, leftover.parent, build / "debug/incremental/cached-1"):
            path.mkdir(parents=True)
        output.write_bytes(b"compiled")
        built = self.slot / "built-at"
        other = build / "native/build/kept"
        other.mkdir(parents=True)
        for path in (leftover, built):
            path.touch()
        self.share_units(build)
        self.assertEqual(self.removed, [[str(self.slot)]])
        self.assertTrue(other.is_dir())
        # Cargo asks for the unit again.
        self.assertEqual([path for path in (output, fingerprint, leftover, built) if path.exists()], [])
        self.assertTrue((build / "debug/incremental/cached-1").is_dir())
        fingerprint.mkdir(parents=True)
        built.touch()
        self.share_units(build)
        self.assertTrue(fingerprint.exists() and built.exists())

    def test_a_slot_takes_the_unit_store_up_anew_after_a_command_without_it(self):
        build = self.slot / "src/target"
        fingerprint = build / "debug/.fingerprint/cached-1"
        off = self.slot.parent / "unit-store/off"
        off.parent.mkdir()
        def share(epoch="epoch", **environment):
            fingerprint.mkdir(parents=True, exist_ok=True)
            library = build / "debug/deps/libcached-1.rmeta"
            library.parent.mkdir(exist_ok=True)
            library.touch()
            self.share_units(build, epoch, **environment)
            return fingerprint.exists()
        # Another epoch: an older gate leased the slot meanwhile.
        self.assertEqual([share(), share(), share("later"), share("later")], [False, True, False, True])
        self.assertFalse(share())
        self.assertEqual([share(CAGENTS_UNIT_STORE="0"), share(), share()], [True, False, True])
        off.touch()
        self.assertTrue(share())
        off.unlink()
        self.assertFalse(share())

    def test_a_profile_the_unit_store_can_still_trace_stays_after_an_older_gate(self):
        build = self.slot / "src/target"
        self.share_units(build)
        kept, lost, macro = (build / name for name in ("debug", "dev-runtime", "release"))
        for profile in (kept, lost, macro):
            (profile / ".fingerprint").mkdir(parents=True)
            (profile / "deps").mkdir()
            for name in ("liba-1.rmeta", "libb-2.rmeta"):
                (profile / "deps" / name).touch()
                os.setxattr(profile / "deps" / name, "user.cagents.below", b"digest")
            (profile / "deps/libm-3.so").touch()
            if profile != macro:
                os.setxattr(profile / "deps/libm-3.so", "user.cagents.origin", b"origin")
        os.removexattr(lost / "deps/libb-2.rmeta", "user.cagents.below")
        self.share_units(build, "later")
        self.assertEqual([(profile / ".fingerprint").exists() for profile in (kept, lost, macro)],
                         [True, False, False])

    def test_the_attribute_a_slot_looks_for_is_the_one_the_unit_store_leaves(self):
        store = (ROOT / "scripts/cargo_unit_store.py").read_text()
        self.assertIn('BELOW_ATTRIBUTE = "user.cagents.below"', store)
        self.assertIn('ORIGIN_ATTRIBUTE = "user.cagents.origin"', store)

    def test_a_slot_that_cannot_take_up_the_unit_store_still_builds(self):
        build = self.slot / "src/target"
        (build / "debug/.fingerprint").mkdir(parents=True)
        (self.slot / "evicted").write_text("in the way")
        with contextlib.redirect_stderr(io.StringIO()) as said:
            self.share_units(build)
        self.assertIn("does not share compiled units yet", said.getvalue())
        self.assertFalse((build / ".cagents-unit-store").exists())

    def test_incremental_repair_keeps_the_cache_after_a_compile_error(self):
        build = self.slot / "src/target"
        self.assertTrue(self.repair_incremental(build))
        crate = build / "debug/incremental/checked-1"
        finalized = crate / "s-a-0-finished"
        finalized.mkdir(parents=True)
        keys = finalized / "thin-lto-past-keys.bin"
        keys.write_bytes(b"previous build")
        os.utime(keys, (1, 1))
        index = finalized / "work-products.bin"
        index.touch()
        # rustc links the previous cache before compiling, and an error can
        # leave the working session behind without overwriting these files.
        working = crate / "s-b-0-working"
        working.mkdir()
        os.link(keys, working / keys.name)
        os.link(index, working / index.name)

        self.assertTrue(self.repair_incremental(build))
        self.assertEqual(keys.read_bytes(), b"previous build")
        self.assertTrue(working.is_dir())

    def test_incremental_repair_evicts_the_crate_with_an_overwritten_finalized_session(self):
        build = self.slot / "src/target"
        self.assertTrue(self.repair_incremental(build))
        clean = incremental_session(self.slot, "clean-1", age=60)
        completed = clean / "s-b-0-finished"
        next(path for path in clean.iterdir() if path.is_dir()).rename(completed)
        keys = completed / "thin-lto-past-keys.bin"
        keys.touch()
        os.utime(keys, (1, 1))
        (completed / "work-products.bin").touch()
        (clean / "s-a-0-working").mkdir()
        for artifact in ("thin-lto-past-keys.bin", "codegen-unit.pre-lto.bc"):
            with self.subTest(artifact=artifact):
                crate = incremental_session(self.slot, "damaged-2", age=60,
                                            profile="build-triple/local")
                finalized = crate / "s-a-0-finished"
                next(path for path in crate.iterdir() if path.is_dir()).rename(finalized)
                index = finalized / "work-products.bin"
                index.touch()
                working = crate / "s-zzzzzzzz-0-working"
                working.mkdir()
                saved = finalized / artifact
                saved.write_bytes(b"previous build")
                linked = working / artifact
                os.link(saved, linked)
                linked.write_bytes(b"interrupted build")
                # The check also handles an orphan that was already cleaned.
                shutil.rmtree(working)
                os.utime(index, (1, 1))
                self.assertEqual(saved.read_bytes(), b"interrupted build")
                self.assertTrue(self.repair_incremental(build))
                self.assertFalse(crate.exists())
                self.assertTrue(clean.exists())

    def session_size(self, crate):
        """What trim counts for `crate`: what its sessions hold, not the
        directories' own blocks, which some file systems give a size."""
        return sum(self.agent["tree_size"](str(session), set())
                   for session in crate.iterdir() if session.is_dir())

    def test_the_crates_compiled_most_recently_stay_within_the_budget(self):
        oldest = incremental_session(self.slot, "oldest-1", age=3 * 3600)
        older = incremental_session(self.slot, "older-1", age=2 * 3600, profile="dev-runtime")
        newer = incremental_session(self.slot, "newer-1", age=3600,
                                    profile="x86_64-unknown-linux-gnu/local")
        newest = incremental_session(self.slot, "newest-1", age=60)
        size = self.session_size(newest)
        moved = self.trim(2 * size)
        self.assertEqual([crate.exists() for crate in (oldest, older, newer, newest)],
                         [False, False, True, True])
        self.assertGreaterEqual(moved, 2 * size)
        # Moved out whole, in one rename each, then removed.
        self.assertEqual(len(list((self.slot / "evicted").iterdir())), 2)
        self.agent["remove_evicted"]([str(self.slot)], wait=True)
        self.assertEqual(list((self.slot / "evicted").iterdir()), [])
        # Under the budget, nothing goes.
        self.assertEqual(self.trim(2 * size), 0)
        self.assertTrue(newer.exists() and newest.exists())

    def test_below_twice_the_floor_a_quarter_of_the_budget_stays(self):
        crates = [incremental_session(self.slot, f"crate-{age}", age=age) for age in (10, 20, 30, 40)]
        size = self.session_size(crates[0])
        self.trim(4 * size, pressed=True)
        self.assertEqual([crate.exists() for crate in crates], [True, False, False, False])

    def test_a_crate_a_rustc_compiles_stays_whatever_the_budget(self):
        compiling = incremental_session(self.slot, "compiling-1", age=7200)
        idle = incremental_session(self.slot, "idle-1", age=60)
        with open(next(compiling.glob("s-*.lock")), "rb") as rustc:
            fcntl.flock(rustc, fcntl.LOCK_EX)
            self.trim(0)
        self.assertTrue(compiling.exists())
        self.assertFalse(idle.exists())

    def test_incremental_trim_skips_an_unsafe_profile_and_trims_its_siblings(self):
        idle = incremental_session(self.slot, "idle-1", age=60)
        outside = incremental_session(self.slot / "outside", "keep-1", age=60)
        build = self.slot / "src/target"
        release = build / "release"
        release.mkdir()
        (release / "incremental").symlink_to(outside.parent, target_is_directory=True)

        # Repair needs a complete inventory before attesting to the cache.
        self.assertFalse(self.repair_incremental(build))
        self.assertTrue(idle.is_dir())
        self.assertFalse((build / ".cagents-incremental-verified").exists())

        self.assertGreater(self.trim(0), 0)
        self.assertFalse(idle.exists())
        self.assertTrue(outside.is_dir())

    def test_incremental_trim_keeps_an_unreadable_cache_and_trims_its_siblings(self):
        idle = incremental_session(self.slot, "idle-1", age=60)
        unreadable_crate = incremental_session(self.slot, "keep-1", age=60)
        unreadable_profile = incremental_session(self.slot, "keep-2", age=60, profile="release")
        scandir = os.scandir

        def scan(path):
            if Path(path) in (unreadable_crate, unreadable_profile.parent):
                raise PermissionError(path)
            return scandir(path)

        with patch.object(os, "scandir", side_effect=scan):
            self.assertGreater(self.trim(0), 0)
        self.assertFalse(idle.exists())
        self.assertTrue(unreadable_crate.is_dir())
        self.assertTrue(unreadable_profile.is_dir())

    def test_unsafe_profile_marker_does_not_turn_example_outputs_into_a_profile(self):
        idle = incremental_session(self.slot, "idle-1", age=60, profile="dev-runtime")
        examples = incremental_session(self.slot, "keep-1", age=60, profile="debug/examples")
        build = self.slot / "src/target"
        fingerprint = build / "debug/examples/.fingerprint/example-1a/lib-example"
        fingerprint.parent.mkdir(parents=True)
        fingerprint.write_text("example")
        os.utime(fingerprint, (100, 100))
        (build / "debug/incremental").symlink_to(examples.parent, target_is_directory=True)

        self.assertGreater(self.trim(0), 0)
        self.assertFalse(idle.exists())
        self.assertTrue(examples.is_dir())
        self.assertEqual(self.agent["sweep_dependencies"](str(self.slot), 200), 0)
        self.assertTrue(fingerprint.is_file())

    def test_the_large_session_compiled_last_stays_though_it_crosses_the_budget(self):
        small = incremental_session(self.slot, "small-1", age=3600)
        large = incremental_session(self.slot, "large-1", age=60, size=256 * 1024)
        self.trim(self.session_size(small))
        self.assertEqual((large.exists(), small.exists()), (True, False))

    def test_each_finalized_session_is_measured_once(self):
        crate = incremental_session(self.slot, "crate-1", age=60)
        older = incremental_session(self.slot, "older-1", age=3600)
        size = self.session_size(crate)
        self.trim(2 * size - 1)
        self.assertTrue(older.exists())
        # Rustc never changes a finalized session; one it is writing is
        # measured again each time.
        session = next(path for path in crate.iterdir() if path.is_dir())
        (session / "more.o").write_bytes(os.urandom(64 * 1024))
        self.trim(2 * size - 1)
        self.assertTrue(older.exists())
        session.rename(crate / f"{session.name}-working")
        self.trim(2 * size - 1)
        self.assertTrue(crate.exists())
        self.assertFalse(older.exists())

    def sessions(self, crate, *started, size=64 * 1024):
        """Finalized sessions of `crate`, named as rustc names them, each
        with its lock file: one started at each of `started`, in seconds
        since the epoch."""
        directory = self.slot / "src/target/debug/incremental" / crate
        directory.mkdir(parents=True, exist_ok=True)
        made = []
        for when in started:
            stem = f"s-{base36(int(when * 1e6))}-0abc"
            session = directory / f"{stem}-1svh"
            session.mkdir()
            (session / "query-cache.bin").write_bytes(os.urandom(size))
            lock = directory / f"{stem}.lock"
            lock.touch()
            # Trim orders crates by the newest entry, lock files included.
            for path in (session, lock):
                os.utime(path, (when, when))
            made.append(session)
        return made

    def test_a_session_a_newer_one_supersedes_goes_whatever_the_budget(self):
        now = time.time()
        # Rustc started its second compile from the first session and left it.
        first, second = self.sessions("cagents-1a", now - 600, now - 60)
        moved = self.trim(2**40)
        self.assertEqual((first.exists(), second.exists()), (False, True))
        self.assertGreaterEqual(moved, 64 * 1024)
        self.assertEqual(sorted(path.name for path in second.parent.iterdir()),
                         sorted([second.name, second.name.rsplit("-", 1)[0] + ".lock"]))

    def test_the_budget_counts_only_the_sessions_a_compile_starts_from(self):
        now = time.time()
        recent = self.sessions("recent-2b", now - 600, now - 60)
        [earlier] = self.sessions("earlier-3c", now - 3600)
        size = self.session_size(earlier.parent)
        # The newer session of each crate fits; counting the superseded one
        # too would have filled the budget and moved the earlier crate out.
        self.trim(2 * size)
        self.assertEqual([path.exists() for path in (*recent, earlier)], [False, True, True])

    def test_a_crate_a_rustc_compiles_keeps_every_session(self):
        now = time.time()
        sessions = self.sessions("compiling-4d", now - 600, now - 60)
        with open(next(sessions[0].parent.glob("s-*.lock")), "rb") as rustc:
            fcntl.flock(rustc, fcntl.LOCK_EX)
            self.trim(2**40)
        self.assertTrue(all(session.exists() for session in sessions))

    def test_a_session_being_written_supersedes_nothing(self):
        now = time.time()
        [finalized] = self.sessions("crate-5e", now - 600)
        working = finalized.parent / f"s-{base36(int(now * 1e6))}-0def-working"
        working.mkdir()
        self.trim(2**40)
        self.assertTrue(finalized.exists() and working.exists())

    def test_an_unreadable_record_of_sizes_is_measured_again(self):
        crate = incremental_session(self.slot, "crate-1", age=60)
        older = incremental_session(self.slot, "older-1", age=3600)
        for record in ("not json", "[]", '{"src/target/debug/incremental/crate-1/s-crate-1-0-0": "x"}'):
            with self.subTest(record=record):
                (self.slot / "incremental-sizes").write_text(record)
                self.trim(self.session_size(crate) + 1)
                self.assertTrue(older.exists())

    def test_units_no_build_looked_at_for_days_go_every_few_hours_or_at_once_when_pressed(self):
        if os.statvfs(self.slot).f_flag & os.ST_NOATIME:
            self.skipTest("this file system keeps no access times")
        profile = self.slot / "src/target/debug"
        def written(path, days):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"output")
            then = time.time() - days * 86400
            os.utime(path, (then, then))
            return path
        def unit(package, crate, unit_hash, *, looked, built=4):
            """A unit laid out as Cargo leaves it; a build reads its
            fingerprint `looked` days ago, its outputs only when it is built."""
            written(profile / f".fingerprint/{package}-{unit_hash}/lib-{crate}", looked)
            return [profile / f".fingerprint/{package}-{unit_hash}",
                    written(profile / f"deps/lib{crate}-{unit_hash}.rlib", built),
                    written(profile / f"deps/{crate}-{unit_hash}.d", built),
                    written(profile / f"build/{package}-{unit_hash}/build-script-build",
                            built).parent]
        stale = unit("old-crate", "old_crate", "1a", looked=4)
        # A build dependency and a compiled build script: every build looks
        # at their fingerprints, though none reads them until they change.
        needed = unit("build-helper", "build_helper", "2b", looked=1)
        # Nothing dates what no fingerprint names.
        unnamed = written(profile / "deps/libloose-3c.rlib", 4)
        self.trim(2**40)
        self.assertEqual([path.exists() for path in stale], [False] * 4)
        self.assertEqual([path.exists() for path in needed], [True] * 4)
        self.assertTrue(unnamed.exists())
        # Not again for hours, unless the disk is low.
        later = unit("later-crate", "later_crate", "4d", looked=4)
        self.trim(2**40)
        self.assertTrue(all(path.exists() for path in later))
        self.trim(2**40, pressed=True)
        self.assertFalse(any(path.exists() for path in later))

    def test_a_killed_rustcs_scratch_directory_neither_hides_the_profile_nor_stays(self):
        """Rustc writes metadata through deps/rmetaXXXXXX and leaves it when
        it is killed; every profile on the build host held one, and with it
        no unit of theirs went."""
        profile = self.slot / "src/target/debug"
        def written(path, days):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"output")
            then = time.time() - days * 86400
            os.utime(path, (then, then))
            return path
        stale = written(profile / ".fingerprint/old-crate-1a/lib-old_crate", 4).parent
        library = written(profile / "deps/libold_crate-1a.rlib", 4)
        abandoned = written(profile / "deps/rmetaAb12Cd/full.rmeta", 4).parent
        os.utime(abandoned, (time.time() - 4 * 86400,) * 2)
        recent = written(profile / "deps/rmetaZz98Yx/full.rmeta", 0).parent
        # An old directory a rustc writes in now.
        writing = written(profile / "deps/rmetaQq55Rr/full.rmeta", 0).parent
        os.utime(writing, (time.time() - 4 * 86400,) * 2)
        # The same for the directory rustc assembles an archive in.
        archive = written(profile / "deps/.tmpAb12Cd.temp-archive/lib.rmeta", 4).parent
        os.utime(archive, (time.time() - 4 * 86400,) * 2)
        archiving = written(profile / "deps/.tmpQq55Rr.temp-archive/lib.rmeta", 0).parent
        os.utime(archiving, (time.time() - 4 * 86400,) * 2)
        moved = self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400)
        self.assertGreater(moved, 0)
        self.assertEqual([path.exists() for path in (stale, library, abandoned, recent, writing,
                                                     archive, archiving)],
                         [False, False, False, True, True, False, True])

    def test_what_a_killed_test_left_does_not_hide_the_profile_and_goes_once_idle(self):
        profile = self.slot / "src/target/debug"
        stale = profile / ".fingerprint/old-crate-1a/lib-old_crate"
        stale.parent.mkdir(parents=True)
        stale.write_bytes(b"output")
        left = profile / "switch-contract-rDIE3J"
        running = profile / "switch-contract-MHWWzj"
        for installation in (left, running):
            (installation / "versions/one/bin").mkdir(parents=True)
            (installation / "versions/one/bin/cagents").write_text("")
        for path in (stale, left / "versions/one/bin/cagents", left):
            os.utime(path, (time.time() - 4 * 86400,) * 2)
        self.assertGreaterEqual(self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400), 0)
        self.assertEqual([path.exists() for path in (stale, left, running)], [False, False, True])
        self.assertFalse((self.slot / self.agent["UNREADABLE_PROFILES"]).exists())

    def test_an_empty_stray_directory_does_not_hide_the_profile_and_an_unreadable_one_is_named(self):
        profile = self.slot / "src/target/debug"
        stale = profile / ".fingerprint/old-crate-1a/lib-old_crate"
        library = profile / "deps/libold_crate-1a.rlib"
        archive = profile / "deps/.tmp7vnekn.temp-archive/lib.rmeta"
        for path in (stale, library, archive):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"output")
            os.utime(path, (time.time() - 4 * 86400,) * 2)
        os.utime(archive.parent, (time.time() - 4 * 86400,) * 2)
        (profile / "extensions").mkdir()
        # Another tool's directory in target/ is no profile to report.
        (self.slot / "src/target/cargo-timings").mkdir()
        (self.slot / "src/target/cargo-timings/cargo-timing.html").write_text("")
        record = self.slot / self.agent["UNREADABLE_PROFILES"]
        # Something in it that this does not know hides it, and says so.
        (profile / "extensions/manifest.json").write_text("{}")
        self.assertEqual(self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400), 0)
        self.assertTrue(stale.exists())
        self.assertEqual(record.read_text(), f"{profile.resolve()}\n")
        (profile / "extensions/manifest.json").unlink()
        self.assertGreater(self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400), 0)
        self.assertEqual([path.exists() for path in (stale, library, archive.parent)], [False] * 3)
        self.assertTrue((profile / "extensions").is_dir())
        self.assertFalse(record.exists())

    def test_a_workspace_members_unit_goes_after_two_days_unread(self):
        profile = self.slot / "src/target/debug"
        def written(path, days, text="output"):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            then = time.time() - days * 86400
            os.utime(path, (then, then))
            return path
        def unit(crate, unit_hash, source, *, looked):
            """A legacy unit whose dependency list names `source` first, or
            that has none."""
            written(profile / f".fingerprint/{crate}-{unit_hash}/lib-{crate}", looked)
            listed = source and written(profile / f"deps/{crate}-{unit_hash}.d", looked,
                                        f"{profile}/deps/lib{crate}-{unit_hash}.rlib: {source} other.rs\n")
            written(profile / f"deps/lib{crate}-{unit_hash}.rlib", looked)
            return profile / f".fingerprint/{crate}-{unit_hash}", listed
        idle = self.agent["WORKSPACE_IDLE"] / 86400
        member = unit("member", "1a", "crates/member/src/lib.rs", looked=idle + 0.5)
        recent = unit("recent", "2b", "src/lib.rs", looked=idle - 0.5)
        dependency = unit("dependency", "3c", "/registry/dependency/src/lib.rs", looked=idle + 0.5)
        vendored = unit("vendored", "4d", "vendor/vendored/src/lib.rs", looked=idle + 0.5)
        unlisted = unit("unlisted", "5e", None, looked=idle + 0.5)
        read = os.stat(dependency[1]).st_atime
        now = time.time()
        moved = self.agent["sweep_dependencies"](str(self.slot), now - 3 * 86400,
                                                 now - self.agent["WORKSPACE_IDLE"])
        self.assertGreater(moved, 0)
        self.assertEqual([fingerprint.exists() for fingerprint, _ in (member, recent, dependency, vendored, unlisted)],
                         [False, True, True, True, True])
        # Telling which a unit is leaves it as unread as it was, where the
        # file system would mark a read.
        self.assertEqual(os.stat(dependency[1]).st_atime, read)

    def test_workspace_units_used_last_stay_within_the_budget_over_all_profiles(self):
        target = self.slot / "src/target"
        def unit(profile, crate, source, hours):
            """A unit of 1 MiB that a build used `hours` ago."""
            listed = target / profile / f"deps/{crate}-{hours}a.d"
            files = {target / profile / f".fingerprint/{crate}-{hours}a/lib-{crate}": b"fingerprint",
                     listed: f"lib{crate}-{hours}a.rlib: {source}\n".encode(),
                     target / profile / f"deps/lib{crate}-{hours}a.rlib": os.urandom(1 << 20)}
            for path, content in files.items():
                path.parent.mkdir(parents=True, exist_ok=True)
                with open(path, "wb") as file:
                    file.write(content)
                    file.flush()
                    os.fsync(file.fileno())  # Btrfs counts no blocks before.
                os.utime(path, (time.time() - hours * 3600,) * 2)
            return target / profile / f".fingerprint/{crate}-{hours}a/lib-{crate}"
        newest = unit("debug", "newest", "src/lib.rs", 1)
        crossing = unit("dev-runtime", "crossing", "src/lib.rs", 2)
        older = unit("debug", "older", "crates/older/src/lib.rs", 3)
        oldest = unit("dev-runtime", "oldest", "src/lib.rs", 4)
        dependency = unit("debug", "dependency", "/registry/dependency/src/lib.rs", 5)
        before = {path: os.stat(path) for path in (newest, crossing, dependency)}
        now = time.time()
        sweep = self.agent["sweep_dependencies"]
        self.assertEqual(sweep(str(self.slot), now - 3 * 86400, now - 2 * 86400), 0)
        moved = sweep(str(self.slot), now - 3 * 86400, now - 2 * 86400, 3 << 19)
        self.assertGreaterEqual(moved, 2 << 20)
        self.assertEqual([path.exists() for path in (newest, crossing, older, oldest, dependency)],
                         [True, True, False, False, True])
        self.assertFalse((target / "debug/deps/libolder-3a.rlib").exists())
        # What stays keeps its times, which Cargo and the next sweep compare.
        for path, status in before.items():
            after = os.stat(path)
            self.assertEqual((after.st_atime_ns, after.st_mtime_ns), (status.st_atime_ns, status.st_mtime_ns))

    def test_a_kept_units_next_read_is_dated(self):
        """Also under relatime, which leaves the access time of a file read
        after its last change alone for a day."""
        if os.statvfs(self.slot).f_flag & os.ST_NOATIME:
            self.skipTest("this file system keeps no access times")
        fingerprint = self.slot / "src/target/debug/.fingerprint/member-1a/lib-member"
        listed = self.slot / "src/target/debug/deps/member-1a.d"
        for path, content in ((fingerprint, "fingerprint"), (listed, "libmember-1a.rlib: src/lib.rs\n")):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
            os.utime(path, (time.time() - 7200, time.time() - 10800))
        # The build that compiled the next crate read it, which the file
        # system dates; under relatime no later read is for a day.
        fingerprint.read_text()
        read = os.stat(fingerprint).st_atime_ns
        time.sleep(0.05)
        now = time.time()
        self.agent["sweep_dependencies"](str(self.slot), now - 3 * 86400, now - 2 * 86400, 1 << 30)
        fingerprint.read_text()
        self.assertGreater(os.stat(fingerprint).st_atime_ns, read)

    def test_a_stale_examples_executable_goes_with_its_unit(self):
        profile = self.slot / "src/target/debug"
        def written(path, days):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"output")
            then = time.time() - days * 86400
            os.utime(path, (then, then))
            return path
        unit_hash = "0123456789abcdef"
        fingerprint = written(profile / f".fingerprint/some-crate-{unit_hash}/example-demo", 4).parent
        executable = written(profile / f"examples/demo-{unit_hash}", 4)
        uplifted = profile / "examples/demo"
        os.link(executable, uplifted)
        # Of a unit an earlier sweep moved out, or that a build reads now.
        unclaimed = written(profile / "examples/gone-fedcba9876543210", 4)
        running = written(profile / "examples/kept-0011223344556677", 0)
        self.assertGreater(self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400), 0)
        self.assertEqual([path.exists() for path in (fingerprint, executable, uplifted, unclaimed, running)],
                         [False, False, True, False, True])

    def test_from_cargo_1_100_a_stale_unit_directory_goes_whole(self):
        """Cargo 1.100 keeps each unit in <profile>/build/<package>/<hash>,
        its fingerprint beside its outputs, with no .fingerprint or deps."""
        profile = self.slot / "src/target/debug"
        def written(path, days):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"output")
            then = time.time() - days * 86400
            os.utime(path, (then, then))
            return path
        def unit(package, unit_hash, fingerprint, outputs, *, looked, built=4):
            """A unit whose fingerprint a build read `looked` days ago."""
            directory = profile / "build" / package / unit_hash
            if fingerprint:
                written(directory / "fingerprint" / fingerprint, looked)
            for output in outputs:
                written(directory / output, built)
            return directory
        library = ["out/libold_crate-1a1a1a1a1a1a1a1a.rlib", "out/old_crate-1a1a1a1a1a1a1a1a.d"]
        stale = unit("old-crate", "1a1a1a1a1a1a1a1a", "lib-old_crate", library, looked=4)
        # A build script's run: its OUT_DIR and what it printed.
        ran = unit("old-crate", "2b2b2b2b2b2b2b2b", "run-build-script-build-script-build",
                   ["out/generated.rs", "run/stdout"], looked=4)
        # Every build looks at a build dependency's fingerprint, though none
        # reads its rlib until it changes.
        needed = unit("build-helper", "3c3c3c3c3c3c3c3c", "lib-build_helper",
                      ["out/libbuild_helper-3c3c3c3c3c3c3c3c.rlib"], looked=1)
        # An output a build wrote since keeps its unit.
        rebuilt = unit("rebuilt", "4d4d4d4d4d4d4d4d", "lib-rebuilt",
                       ["out/librebuilt-4d4d4d4d4d4d4d4d.rlib"], looked=4, built=1)
        # Nothing dates what no fingerprint names, and a build script
        # directory of Cargo up to 1.99 is no unit, whatever its OUT_DIR holds.
        unnamed = unit("loose", "5e5e5e5e5e5e5e5e", None, ["out/libloose-5e5e5e5e5e5e5e5e.rlib"], looked=4)
        older = written(profile / "build/older-6f6f6f6f6f6f6f6f/out/fingerprint/generated", 4).parents[1]
        moved = self.agent["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400)
        self.assertEqual([path.exists() for path in (stale, ran, needed, rebuilt, unnamed, older)],
                         [False, False, True, True, True, True])
        # Each went in one rename, whole.
        evicted = list((self.slot / "evicted").iterdir())
        self.assertEqual(sorted(path.name.rpartition("-")[2] for path in evicted),
                         ["1a1a1a1a1a1a1a1a", "2b2b2b2b2b2b2b2b"])
        self.assertTrue(all((path / "fingerprint").is_dir() for path in evicted))
        self.assertGreater(moved, 0)

    def test_unknown_profile_and_failed_fingerprint_rename_keep_outputs(self):
        sweep = self.agent["sweep_dependencies"]
        profile = self.slot / "src/target/debug"
        fingerprint = profile / ".fingerprint/old-1a"
        fingerprint.mkdir(parents=True)
        output = profile / "deps/libold-1a.rlib"
        output.parent.mkdir()
        output.write_text("old")
        os.utime(output, (100, 100))

        # A directory this does not know that holds anything; an empty one
        # is passed over.
        unsupported = profile / "unknown-units"
        unsupported.mkdir()
        (unsupported / "unit").write_text("")
        self.assertEqual(sweep(str(self.slot), 200), 0)
        self.assertTrue(fingerprint.is_dir())
        self.assertTrue(output.is_file())
        shutil.rmtree(unsupported)

        with patch.dict(sweep.__globals__, {"evict": unittest.mock.Mock(side_effect=OSError)}):
            self.assertEqual(sweep(str(self.slot), 200), 0)
            sweep.__globals__["evict"].assert_called_once_with(str(self.slot), fingerprint)
        self.assertTrue(fingerprint.is_dir())
        self.assertTrue(output.is_file())

    def test_dependency_sweep_skips_an_unsafe_profile_and_sweeps_its_siblings(self):
        build = self.slot / "src/target"
        outside = self.slot / "outside"
        for profile in (build / "debug", outside):
            fingerprint = profile / ".fingerprint/old-1a/lib-old"
            fingerprint.parent.mkdir(parents=True)
            fingerprint.write_text("old")
            os.utime(fingerprint, (100, 100))
        (build / "release").symlink_to(outside, target_is_directory=True)

        self.assertGreater(self.agent["sweep_dependencies"](str(self.slot), 200), 0)
        self.assertFalse((build / "debug/.fingerprint/old-1a").exists())
        self.assertTrue((outside / ".fingerprint/old-1a/lib-old").is_file())

    def test_a_removal_a_build_waits_for_does_not_wait_behind_an_idle_one(self):
        evicted = self.slot / "evicted"
        (evicted / "1-1-crate-1" / "s-1").mkdir(parents=True)
        (evicted / "1-1-crate-1" / "s-1" / "query-cache.bin").write_bytes(b"x" * 4096)
        (evicted / "2-1-libold-1.rlib").write_bytes(b"rlib")
        with open(self.slot / "evicted.lock", "a") as idle:
            fcntl.flock(idle, fcntl.LOCK_EX)
            # Another idle one passes over a slot whose remover is at work.
            self.agent["remove_evicted"]([str(self.slot)])
            time.sleep(0.5)
            self.assertEqual(len(list(evicted.iterdir())), 2)
            self.agent["remove_evicted"]([str(self.slot)], wait=True)
            self.assertEqual(list(evicted.iterdir()), [])

    def test_a_slot_held_shared_by_a_trim_is_not_taken_for_a_running_build(self):
        lock = self.slot / "lock"
        with open(lock, "a") as trimming:
            fcntl.flock(trimming, fcntl.LOCK_SH)
            self.assertFalse(self.agent["leased"](str(self.slot)))
        with open(lock, "a") as leasing:
            fcntl.flock(leasing, fcntl.LOCK_EX)
            self.assertTrue(self.agent["leased"](str(self.slot)))

    def test_the_guard_trims_only_the_slots_no_lease_holds(self):
        root = self.slot.parent / "offload"
        idle, leased = (root / "repository" / f"slot-{index}" for index in (0, 1))
        crates = [incremental_session(slot, "crate-1", age=60) for slot in (idle, leased)]
        offloading = [sys.executable, str(ROOT / "scripts/cargo-offload"), "--trim-slots"]
        environment = os.environ | {"CAGENTS_BUILD_OFFLOAD_SLOTS": str(root),
                                    "CAGENTS_BUILD_REMOTE_INCREMENTAL_GIB": "0"}
        with open(leased / "lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = subprocess.run([*offloading, "0", "--wait"], env=environment,
                                    capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([crate.exists() for crate in crates], [False, True])
        self.assertIn("out of 1 idle build slots", result.stdout)
        # It waited for the removal.
        self.assertEqual(list((idle / "evicted").iterdir()), [])
        # A profile a sweep could not read is named in each trim's report,
        # in one line however many there are.
        unknown = idle / "src/target/debug/unknown-units"
        unknown.mkdir(parents=True)
        (unknown / "unit").write_text("")
        (idle / "src/target/debug/.fingerprint").mkdir()
        self.agent["sweep_dependencies"](str(idle), 0)
        (leased / "unreadable-profiles").write_text(f"{leased}/src/target/release\n")
        result = subprocess.run([*offloading, "0"], env=environment,
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertIn(f"cannot read the build layout of {(idle / 'src/target/debug').resolve()} and 1 more, "
                      "so their unused compiled units stay", result.stdout)
        for arguments in ([], ["x"], ["0", "--later"]):
            with self.subTest(arguments=arguments):
                result = subprocess.run([*offloading, *arguments], env=environment,
                                        capture_output=True, text=True, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 2)
                self.assertIn("usage", result.stderr)
        result = subprocess.run([*offloading, "0"], capture_output=True, text=True, timeout=HANG_GUARD,
                                env=environment | {"CAGENTS_BUILD_REMOTE_INCREMENTAL_GIB": "-1"})
        self.assertEqual(result.returncode, 2)
        self.assertIn("must be a nonnegative integer", result.stderr)


class SweptUnderCargo(unittest.TestCase):
    """Real Cargo: a unit the sweep moves out is built again, and one whose
    fingerprint a build looked at keeps its outputs."""

    toolchain = TOOLCHAIN
    # The pinned toolchain's Cargo, which may be rustup's proxy or not.
    command = ("cargo",)

    def setUp(self):
        if shutil.which(self.command[0]) is None:
            self.skipTest(f"no {self.command[0]}")
        # On disk: /tmp is often RAM-backed.
        temporary = tempfile.TemporaryDirectory(prefix="cagents-sweep-", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name).resolve()
        self.slot = root / "slot-0"
        self.checkout = self.slot / "src"
        files = {
            "Cargo.toml": """
                [package]
                name = "probe"
                version = "0.1.0"
                edition = "2021"
                build = "build.rs"
                [dependencies]
                vendored = { path = "vendored" }
                [workspace]
            """,
            "build.rs": 'fn main() { println!("cargo:rerun-if-changed=build.rs"); }\n',
            "src/main.rs": 'fn main() { println!("{}", vendored::NAME); }\n',
            "vendored/Cargo.toml": """
                [package]
                name = "vendored"
                version = "0.1.0"
                edition = "2021"
            """,
            "vendored/src/lib.rs": 'pub const NAME: &str = "vendored";\n',
        }
        for name, text in files.items():
            path = self.checkout / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(textwrap.dedent(text))
        # A private Cargo home, without the user's `build-dir`; no registry.
        self.env = cargo_fixture.private_cargo_environment(root / "cargo-home", {
            key: value for key, value in os.environ.items() if not key.startswith("CAGENTS_BUILD_")})
        self.env["RUSTUP_TOOLCHAIN"] = self.toolchain
        self.cargo()
        self.profile = self.checkout / "target/debug"

    def cargo(self):
        return subprocess.run([*self.command, "build"], cwd=self.checkout, env=self.env, capture_output=True,
                              text=True, timeout=240, check=True).stderr

    def test_a_stale_unit_is_built_again_and_a_looked_at_one_is_kept(self):
        then = time.time() - 4 * 86400
        for path in self.profile.rglob("*"):
            if path.is_file() and not path.is_symlink():
                os.utime(path, (then, then))
        # A build has since looked at the dependency's fingerprint, wherever
        # this Cargo keeps it, but read none of its outputs.
        looked = [*self.profile.glob(".fingerprint/vendored-*/*"),
                  *self.profile.glob("build/vendored/*/fingerprint/*")]
        self.assertTrue(looked)
        for path in looked:
            os.utime(path)
        moved = agent_scope()["sweep_dependencies"](str(self.slot), time.time() - 3 * 86400)
        self.assertGreater(moved, 0)
        rebuilt = self.cargo()
        self.assertIn("Compiling probe", rebuilt)
        self.assertNotIn("Compiling vendored", rebuilt)
        ran = subprocess.run([self.profile / "probe"], capture_output=True, text=True, check=True)
        self.assertEqual(ran.stdout, "vendored\n")


class SweptUnderCargo1100(SweptUnderCargo):
    """The same under Cargo 1.100, the first to keep each unit in its own
    <profile>/build/<package>/<hash>, while the pinned toolchain is older.
    Runs where that toolchain is installed; it is never installed for this."""

    toolchain = "1.100.0"
    # Through rustup, whatever Cargo comes first on PATH.
    command = ("rustup", "run", toolchain, "cargo")

    def setUp(self):
        if TOOLCHAIN == self.toolchain:
            self.skipTest("the pinned toolchain is this one")
        if not cargo_fixture.toolchain_installed(self.toolchain):
            self.skipTest(f"Rust {self.toolchain} is not installed")
        super().setUp()
        self.assertFalse((self.profile / ".fingerprint").exists(), "this Cargo keeps the older layout")


class WrittenInTheCheckout(unittest.TestCase):
    """What a command writes in the slot's checkout, as the build host finds
    it, and how each file is installed here."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-written-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.agent = agent_scope()

    def written(self, slot):
        return {(base64.b64decode(name), new) for name, new in self.agent["written_since"](str(slot))}

    def test_writes_are_found_by_bytes_outside_the_build_output(self):
        slot = self.root / "slot"
        source = slot / "src"
        for name in ("src/main.rs", "kept.txt", "target/debug/old", "out/old", "Cargo.lock"):
            (source / name).parent.mkdir(parents=True, exist_ok=True)
            (source / name).write_text("before\n")
        (source / "link").symlink_to("kept.txt")
        self.agent["record_checkout"](str(slot), [str(source / "target"), str(source / "out")])
        self.assertEqual(self.written(slot), set())
        # Same size and modification time, as a copy that keeps them writes.
        kept = source / "kept.txt"
        status = kept.stat()
        kept.write_text("after!\n")
        os.utime(kept, ns=(status.st_atime_ns, status.st_mtime_ns))
        odd = os.path.join(os.fsencode(source), b"odd\xffname\nline.txt")
        with open(odd, "wb") as file:
            file.write(b"new\n")
        # Build output, which never comes back as written.
        for name in ("target/debug/new", "out/new", "out/old"):
            (source / name).write_text("built\n")
        (source / "link").unlink()
        (source / "link").symlink_to("src/main.rs")
        self.assertEqual(self.written(slot), {
            (b"kept.txt", False), (b"odd\xffname\nline.txt", True), (b"link", False)})

    def test_nothing_is_written_without_a_record(self):
        (self.root / "slot/src").mkdir(parents=True)
        self.assertEqual(self.written(self.root / "slot"), set())

    def staged(self, content):
        staged = self.root / "staged"
        staged.write_text(content)
        return os.fsencode(staged)

    def leftovers(self, directory):
        return [path.name for path in Path(directory).iterdir()
                if path.name.startswith(".cagents-offload-")]

    def test_a_new_file_never_replaces_one_that_appeared_here(self):
        checkout = self.root / "checkout"
        target = checkout / "fixtures/new.json"
        self.assertEqual(offload.install(self.staged("there\n"), os.fsencode(target), None), "taken")
        self.assertEqual(target.read_text(), "there\n")
        # Appearing after the caller looked: the install itself refuses.
        target.write_text("made here\n")
        self.assertEqual(offload.install(self.staged("there\n"), os.fsencode(target), None),
                         "appeared")
        self.assertEqual(target.read_text(), "made here\n")
        self.assertEqual(self.leftovers(target.parent), [])

    def test_an_existing_file_is_replaced_only_while_it_is_as_sent(self):
        target = self.root / "notes.txt"
        target.write_text("original\n")
        sent = offload.file_state(os.fsencode(target))
        self.assertEqual(offload.install(self.staged("original\n"), os.fsencode(target), sent), "same")
        # Edited here at the same size and time: still a change here.
        status = target.stat()
        target.write_text("edited!!\n")
        os.utime(target, ns=(status.st_atime_ns, status.st_mtime_ns))
        self.assertEqual(offload.install(self.staged("there\n"), os.fsencode(target), sent), "changed")
        self.assertEqual(target.read_text(), "edited!!\n")
        sent = offload.file_state(os.fsencode(target))
        self.assertEqual(offload.install(self.staged("there\n"), os.fsencode(target), sent), "taken")
        self.assertEqual(target.read_text(), "there\n")
        self.assertEqual(self.leftovers(self.root), [])

    def test_links_are_installed_as_links(self):
        staged = self.root / "staged-link"
        staged.symlink_to("elsewhere")
        target = self.root / "checkout/link"
        self.assertEqual(offload.install(os.fsencode(staged), os.fsencode(target), None), "taken")
        self.assertEqual(os.readlink(target), "elsewhere")


class Prune(unittest.TestCase):
    """The build host's removal of sources the checkout no longer has."""

    def test_files_not_listed_go_and_the_target_directory_stays(self):
        with FixtureDirectory() as scope:
            base = scope.name
            source = Path(base, "src")
            for name in ("keep.rs", "a/keep.rs", "a/gone.rs", "b/gone.rs", "target/debug/x"):
                Path(source, name).parent.mkdir(parents=True, exist_ok=True)
                Path(source, name).write_text("")
            Path(source, "link").symlink_to("keep.rs")
            listing = b"keep.rs\0a/keep.rs\0"
            scope.run(local_agent_command("prune", base, len(listing)),
                      input=listing, check=True, timeout=HANG_GUARD)
            left = sorted(str(path.relative_to(source)) for path in source.rglob("*"))
            self.assertEqual(left, ["a", "a/keep.rs", "keep.rs", "target", "target/debug",
                                    "target/debug/x"])

    def test_a_truncated_source_listing_leaves_the_checkout_intact(self):
        with FixtureDirectory() as scope:
            source = Path(scope.name, "src")
            source.mkdir()
            (source / "keep.rs").touch()
            result = scope.run(local_agent_command("prune", scope.name, 8),
                               input=b"keep", timeout=HANG_GUARD)
            self.assertEqual(result.returncode, 255)
            self.assertTrue((source / "keep.rs").is_file())


def offer(digests):
    """The `sources` command's input for these names and digests."""
    import zlib
    return zlib.compress(b"".join(name + b"\0" + digest.encode() + b"\0"
                                  for name, digest in digests.items()))


class Sources(unittest.TestCase):
    """How the build host's copy of the checkout is compared with this one's:
    by digests of content and permissions that each side keeps by a file's
    status, so that only what differs is sent and nothing unchanged is read
    again."""

    def sources(self, base, digests, *generation):
        data = offer(digests)
        return subprocess.run(local_agent_command("sources", base, len(data), *generation),
                              input=data, capture_output=True,
                              timeout=HANG_GUARD)

    @staticmethod
    def write(path, text, mode=0o644, age=3600):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(mode)
        then = time.time() - age
        os.utime(path, (then, then))

    def local_digests(self, root, names):
        root = os.fsencode(root)
        return offload.source_digests(root, names, {})[0]

    def test_only_what_differs_is_named_and_an_equal_copy_is_pruned_at_once(self):
        with FixtureDirectory() as scope:
            here, slot = Path(scope.name, "here"), Path(scope.name, "slot")
            for name, text in (("same.rs", "same"), ("edited.rs", "new"), ("added.rs", "new"),
                               ("script", "run")):
                self.write(here / name, text, 0o755 if name == "script" else 0o644)
            (here / "link").symlink_to("same.rs")
            for name, text in (("same.rs", "same"), ("edited.rs", "old"), ("script", "run"),
                               ("stale.rs", "gone"), ("target/debug/x", "built")):
                self.write(slot / "src" / name, text)
            (slot / "src/link").symlink_to("same.rs")
            names = [b"same.rs", b"edited.rs", b"added.rs", b"script", b"link"]
            digests = self.local_digests(here, names)
            result = self.sources(slot, digests)
            self.assertEqual(result.returncode, 0, result.stderr)
            # The script differs only in its permissions.
            self.assertEqual(result.stdout, b"needed\nedited.rs\0added.rs\0script\0")
            # Nothing is pruned or sealed while files are still to come.
            self.assertTrue((slot / "src/stale.rs").exists())
            for name in ("edited.rs", "added.rs", "script"):
                shutil.copy2(here / name, slot / "src" / name)
            result = self.sources(slot, digests)
            self.assertEqual((result.returncode, result.stdout), (0, b"sealed\n"), result.stderr)
            left = sorted(str(path.relative_to(slot / "src")) for path in (slot / "src").rglob("*"))
            self.assertEqual(left, ["added.rs", "edited.rs", "link", "same.rs", "script", "target",
                                    "target/debug", "target/debug/x"])

    def test_files_group_by_what_a_change_in_them_builds_again(self):
        packages = {b"", b"crates/x", b"vendor/y", b"vendor/y/inner"}
        for name, group in ((b"rust-toolchain.toml", "toolchain"), (b"Cargo.lock", "lockfile"),
                            (b".cargo/config.toml", "settings"), (b"Cargo.toml", "manifest:"),
                            (b"src/lib.rs", "src:"), (b"build.rs", "src:"),
                            (b"tests/contracts/main.rs", "tests:"), (b"docs/a.md", "other:"),
                            (b"tests", "other:"), (b"crates/x/src/main.rs", "src:crates/x"),
                            (b"crates/x/benches/a.rs", "benches:crates/x"),
                            (b"vendor/y/inner/src/lib.rs", "src:vendor/y/inner"),
                            (b"vendor/y/README.md", "other:vendor/y")):
            with self.subTest(name=name):
                self.assertEqual(offload.source_group(name, packages), group)
        self.assertEqual(offload.source_group(b"lib.rs", set()), "other:")
        # The shared packages weigh more than a crate's, and a crate's
        # library more than every test.
        weights = [offload.group_weight(group) for group in
                   ("toolchain", "lockfile", "src:vendor/y", "src:crates/x", "tests:", "other:")]
        self.assertEqual(weights, sorted(weights, reverse=True))
        groups = offload.source_groups({b"Cargo.toml": "m", b"src/a.rs": "1", b"src/b.rs": "2",
                                        b"gone.rs": None})
        self.assertEqual(set(groups), {"manifest:", "src:"})
        self.assertNotEqual(groups["src:"], offload.source_groups(
            {b"Cargo.toml": "m", b"src/a.rs": "1", b"src/b.rs": "3"})["src:"])

    def test_the_slot_records_its_sources_groups_and_when_each_was_written(self):
        with FixtureDirectory() as scope:
            here, slot = Path(scope.name, "here"), Path(scope.name, "slot")
            for name in ("Cargo.toml", "Cargo.lock", "src/lib.rs", "tests/a/main.rs"):
                self.write(here / name, name)
                self.write(slot / "src" / name, name)
            names = [b"Cargo.toml", b"Cargo.lock", b"src/lib.rs", b"tests/a/main.rs"]
            agent = offload_agent()
            (slot / "owner").write_text("key\n")
            os.utime(slot / "owner", (time.time() - 60,) * 2)
            self.assertEqual(self.sources(slot, self.local_digests(here, names)).stdout, b"sealed\n")
            first = agent["synced_tree"](str(slot))
            self.assertEqual(set(first), {"manifest:", "lockfile", "src:", "tests:"})
            # What was sent is written as it arrives, after the slot built.
            built = time.time()
            self.write(here / "src/lib.rs", "edited", age=0)
            self.assertEqual(self.sources(slot, self.local_digests(here, names)).stdout,
                             b"needed\nsrc/lib.rs\0")
            # Until the copy is whole, the slot's sources are unknown.
            self.assertIsNone(agent["synced_tree"](str(slot)))
            shutil.copy2(here / "src/lib.rs", slot / "src/src/lib.rs")
            self.assertEqual(self.sources(slot, self.local_digests(here, names)).stdout, b"sealed\n")
            second = agent["synced_tree"](str(slot))
            self.assertEqual(second["tests:"], first["tests:"])
            mine = {group: entry[0] for group, entry in second.items()}
            content = {group: mine[group] for group in ("manifest:", "lockfile")}
            self.assertEqual(offload.tree_distance(mine, second, (built, content)),
                             offload.group_weight("src:"))
            self.assertEqual(offload.tree_distance(mine, second, (time.time(), content)), 0)
            # A group Cargo judges by content counts by what the build had,
            # whatever the slot's copy says now, as after another command's sync.
            self.assertEqual(offload.tree_distance(mine, second, (time.time(), {**content, "lockfile": "old"})),
                             offload.group_weight("lockfile"))
            self.assertEqual(offload.tree_distance(mine, second, (time.time(), {"manifest:": content["manifest:"]})),
                             offload.group_weight("lockfile"))
            self.assertEqual(offload.tree_distance(mine, second, None), agent["UNBUILT"])
            rebuilt = time.time()
            # The lockfile goes by what it says, as Cargo judges it: a
            # command that rewrites it, as Cargo may, leaves it as built.
            self.write(slot / "src/Cargo.lock", "updated", age=0)
            agent["refresh_synced"](str(slot), [b"Cargo.lock", b"added.rs"])
            third = agent["synced_tree"](str(slot))
            self.assertNotEqual(third["lockfile"], second["lockfile"])
            self.assertEqual(set(third), set(second))
            mine["lockfile"] = third["lockfile"][0]
            self.assertEqual(offload.tree_distance(mine, third, (rebuilt, {**content, "lockfile": mine["lockfile"]})), 0)
            # A lease since that no gate keeping the record followed leaves
            # the slot's sources unknown.
            os.utime(slot / "owner", (time.time() + 1,) * 2)
            self.assertIsNone(agent["synced_tree"](str(slot)))

    def test_a_kept_digest_is_not_trusted_once_the_file_is_written_again(self):
        with FixtureDirectory() as scope:
            here, slot = Path(scope.name, "here"), Path(scope.name, "slot")
            self.write(here / "lib.rs", "one")
            self.write(slot / "src/lib.rs", "one")
            digests = self.local_digests(here, [b"lib.rs"])
            self.assertEqual(self.sources(slot, digests).stdout, b"sealed\n")
            self.assertTrue((slot / "source-digests").is_file())
            # The same size and modification time, as a test restoring a
            # fixture's time might leave it; the change time still moves.
            before = (slot / "src/lib.rs").stat()
            (slot / "src/lib.rs").write_text("two")
            os.utime(slot / "src/lib.rs", ns=(before.st_atime_ns, before.st_mtime_ns))
            self.assertEqual(self.sources(slot, digests).stdout, b"needed\nlib.rs\0")

    def test_a_file_reached_through_a_link_on_the_host_is_sent(self):
        with FixtureDirectory() as scope:
            here, slot = Path(scope.name, "here"), Path(scope.name, "slot")
            self.write(here / "module/lib.rs", "same")
            self.write(slot / "elsewhere/lib.rs", "same")
            (slot / "src").mkdir()
            (slot / "src/module").symlink_to(slot / "elsewhere")
            digests = self.local_digests(here, [b"module/lib.rs"])
            self.assertEqual(self.sources(slot, digests).stdout, b"needed\nmodule/lib.rs\0")

    def test_a_retry_finishes_this_builds_pruning_and_a_late_one_leaves_its_writes(self):
        with FixtureDirectory() as scope:
            here, slot = Path(scope.name, "here"), Path(scope.name, "slot")
            self.write(here / "lib.rs", "same")
            self.write(slot / "src/lib.rs", "same")
            self.write(slot / "src/stale.rs", "gone")
            # The first attempt sealed and was cut off while it pruned.
            (slot / "sources-sealed").write_text("held 1")
            with (slot / "lease-live").open("w") as lease:
                fcntl.flock(lease, fcntl.LOCK_EX)
                lease.write("held")
                lease.flush()
                (slot / "operation").write_text("held 1")
                digests = self.local_digests(here, [b"lib.rs"])
                result = self.sources(slot, digests, "held", "1")
                self.assertEqual((result.returncode, result.stdout), (0, b"sealed\n"), result.stderr)
                self.assertFalse((slot / "src/stale.rs").exists())
                # The command then runs and writes in the checkout; neither a
                # late comparison nor a late prune of this build removes it.
                self.write(slot / "src/recorded.snap", "written")
                result = self.sources(slot, digests, "held", "1")
                self.assertEqual((result.returncode, result.stdout), (0, b"sealed\n"), result.stderr)
                listing = b"lib.rs\0"
                late = subprocess.run(local_agent_command("prune", slot, len(listing), "held", "1"), input=listing,
                                      capture_output=True, timeout=HANG_GUARD)
                self.assertEqual(late.returncode, 255)
                self.assertTrue((slot / "src/recorded.snap").exists())

    def test_a_file_still_differing_after_it_was_sent_is_pruned_around_and_a_vanished_one_not_offered(self):
        with FixtureDirectory() as scope:
            top = Path(scope.name, "checkout")
            self.write(top / "lib.rs", "edited while sent")
            self.write(top / "gone.rs", "removed after listing")
            scope.run(["git", "init", "-q"], cwd=top, check=True)
            build = offload.Offload("host", offload.parse(["check"]), {})
            calls = []
            real_digests = offload.source_digests

            def listed_then_removed(root, names, known):
                (top / "gone.rs").unlink()
                return real_digests(root, names, known)

            def transfer(command, *, data=None, **_options):
                kind = "rsync" if command[0] == "rsync" else remote_payload(command[-1])[1][0]
                calls.append((kind, data))
                stdout = b"needed\nlib.rs\0" if kind == "sources" else b""
                return subprocess.CompletedProcess(command, 0, stdout, b"")

            with patch.object(build, "transfer", side_effect=transfer), \
                    patch.object(offload, "source_digests", side_effect=listed_then_removed):
                _sent, _inputs, status = build.send_sources("/slot", str(top), str(top / "target"),
                                                            "/slot/src/target", "ssh")
            self.assertEqual(status, 0)
            self.assertEqual([kind for kind, _ in calls], ["sources", "rsync", "sources", "prune"])
            self.assertEqual(calls[1][1], b"lib.rs\0")
            self.assertEqual(calls[3][1], b"lib.rs\0")

    def test_a_damaged_offer_changes_nothing(self):
        with FixtureDirectory() as scope:
            slot = Path(scope.name, "slot")
            self.write(slot / "src/stale.rs", "kept")
            for data in (b"not compressed", offer({b"lib.rs": "x"})[:-2]):
                result = subprocess.run(local_agent_command("sources", slot, len(data)), input=data,
                                        capture_output=True, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 255)
                self.assertTrue((slot / "src/stale.rs").exists())

    def test_a_digest_is_kept_only_for_a_file_written_well_before_it_was_read(self):
        with FixtureDirectory() as scope:
            root = Path(scope.name)
            # A change time cannot be set, so "well before" is shortened here.
            self.write(root / "old.rs", "old")
            time.sleep(0.5)
            (root / "new.rs").write_text("new")
            names = [b"old.rs", b"new.rs", b"missing.rs"]
            with patch.object(offload, "SETTLED_NS", 250_000_000):
                digests, keep = offload.source_digests(os.fsencode(root), names, {})
            self.assertIsNone(digests[b"missing.rs"])
            self.assertEqual(set(keep), {b"old.rs"})
            # A kept digest stands for the file while its status does; the
            # file is not read again.
            with patch.object(offload, "source_digest", side_effect=AssertionError("read")):
                again, _ = offload.source_digests(os.fsencode(root), [b"old.rs"], keep)
            self.assertEqual(again[b"old.rs"], digests[b"old.rs"])
            # Its record survives a round trip, and a damaged one is no record.
            record = str(root / "digests")
            offload.save_digests(record, keep)
            self.assertEqual(offload.load_digests(record), keep)
            Path(record).write_bytes(b"\xff damaged")
            self.assertEqual(offload.load_digests(record), {})


if __name__ == "__main__":
    unittest.main()
