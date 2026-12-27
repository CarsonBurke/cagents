#!/usr/bin/python3
"""HOST helper preparation contracts using fake Cargo; no compiler is launched."""
import json
import fcntl
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader
HELPER = "CAGENTS_TEST_RETAINED_ACTOR_HELPER"
# Bounds only a hang: every wait it guards returns as soon as what it waits for happens.
HANG_GUARD = 60


def compiled(events):
    """The fake Cargo's events other than `metadata`, which the gate and the
    helper both read."""
    return [event for event in events if event["args"][0] != "metadata"]


class HostTestHelper(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-host-helper-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "Cargo.toml").write_text("[package]\nname='cagents'\nversion='0.1.3'\n")
        self.product = self.root / "reported target with spaces" / "cagentsd"
        self.product.parent.mkdir()
        self.product.write_text("#!/bin/sh\nexit 97\n")
        self.product.chmod(0o700)
        self.cli = self.product.with_name("cagents")
        self.cli.write_text("#!/bin/sh\nexit 98\n")
        self.cli.chmod(0o700)
        self.events = self.root / "events.jsonl"
        self.cargo = self.root / "cargo"
        self.cargo.write_text("#!/usr/bin/python3\n" + '''
import json, os, sys
from pathlib import Path
root = Path(os.environ["FIXTURE_ROOT"])
arguments = sys.argv[1:]
if arguments and arguments[0].startswith("+"):
    arguments = arguments[1:]
with open(root / "events.jsonl", "a") as output:
    output.write(json.dumps({"args": sys.argv[1:], "helper": os.environ.get(
        "CAGENTS_TEST_RETAINED_ACTOR_HELPER")}) + "\\n")
auth = os.environ.get("MAKEFLAGS", "").partition("--jobserver-auth=")[2].split(" ")[0]
if auth:
    import stat
    def pipe(end):
        try:
            return stat.S_ISFIFO(os.fstat(int(end)).st_mode)
        except OSError:
            return False
    with open(root / "jobserver.jsonl", "a") as output:
        output.write(json.dumps([arguments[0], all(map(pipe, auth.split(",")))]) + "\\n")
if arguments[0] == "metadata":
    features = {"default": ["full"], "full": [], "host": [], "test-alias": ["host"], "test-support": []}
    layout = os.environ.get("FIXTURE_LAYOUT")
    if layout in ("split", "cli-split", "chat-split"):
        # The daemon in its own package beside the shared library's CLI.
        packages = [{"name": "cagents", "version": "0.1.3", "id": "cagents-id",
            "manifest_path": str(root / "Cargo.toml"), "targets": [{"name": "cagents",
            "kind": ["bin"]}, {"name": "cagents", "kind": ["lib"]}], "features": features},
            {"name": "cagents-host", "version": "0.1.3", "id": "cagents-host-id",
            "manifest_path": str(root / "crates/cagents-host/Cargo.toml"), "targets": [
            {"name": "cagentsd", "kind": ["bin"]}], "features": {"default": ["full"],
            "full": ["cagents/full"]}}]
    else:
        packages = [{"name": "cagents", "version": "0.1.3", "id": "cagents-id",
            "manifest_path": str(root / "Cargo.toml"), "targets": [{"name": "cagentsd",
            "kind": ["bin"]}], "features": features}]
    if layout == "chat-split":
        # The daemon's native chat, a library the daemon depends on by path,
        # plus external normal/dev dependencies covering forwarded features
        # (including renamed deps) and exclusions (path, dev-only, optional,
        # target-scoped, and mismatched rename).
        packages[1]["dependencies"] = [{"name": "cagents", "path": str(root)},
            {"name": "cagents-chat-host", "path": str(root / "crates/cagents-chat-host")},
            {"name": "cagents-chat-host", "kind": "dev", "path": str(root / "crates/cagents-chat-host"), "features": ["dev-extra", "test-support"]},
            {"name": "tokio", "kind": None, "features": ["rt-multi-thread"]},
            {"name": "tokio", "kind": "dev", "features": ["test-util"]},
            {"name": "dev-only", "kind": "dev", "features": ["extra"]},
            {"name": "tokio", "kind": "dev", "target": 'cfg(target_os = "linux")', "features": ["signal"]},
            {"name": "opt-dep", "kind": None, "optional": True, "features": []},
            {"name": "opt-dep", "kind": "dev", "features": ["opt-feat"]},
            {"name": "target-dep", "kind": None, "target": 'cfg(target_os = "linux")', "features": []},
            {"name": "target-dep", "kind": "dev", "features": ["target-feat"]},
            {"name": "real-pkg", "rename": "aliased-pkg", "kind": None, "features": []},
            {"name": "real-pkg", "rename": "aliased-pkg", "kind": "dev", "features": ["alias-feat"]},
            {"name": "other-pkg", "rename": "renamed-normal", "kind": None, "features": []},
            {"name": "other-pkg", "kind": "dev", "features": ["mismatched-feat"]}]
        packages.append({"name": "cagents-chat-host", "version": "0.0.0", "id": "cagents-chat-host-id",
            "manifest_path": str(root / "crates/cagents-chat-host/Cargo.toml"), "targets": [
            {"name": "cagents_chat_host", "kind": ["lib"]}], "features": {"test-support": ["cagents/test-support"]}})
        for name in ("cagents-terminal-host", "cagents-git-watch", "cagents-ui"):
            path = root / "crates" / name
            features = {}
            if name != "cagents-ui":
                packages[1]["dependencies"].append({"name": name, "path": str(path)})
                features["test-support"] = []
            # The daemon's tests use the fixtures of one of the two.
            if name == "cagents-terminal-host":
                packages[1]["dependencies"].append({"name": name, "kind": "dev", "path": str(path), "features": ["test-support"]})
            packages.append({"name": name, "version": "0.0.0", "id": f"{name}-id",
                "manifest_path": str(path / "Cargo.toml"), "targets": [
                {"name": name.replace("-", "_"), "kind": ["lib"]}], "features": features})
    default_members = ["cagents-id"]
    if layout == "cli-split":
        packages[0]["targets"].pop(0)
        packages.append({"name": "cagents-cli", "version": "0.1.3", "id": "cagents-cli-id",
            "manifest_path": str(root / "crates/cagents-cli/Cargo.toml"), "targets": [
            {"name": "cagents", "kind": ["bin"]}], "features": {
                "default": ["full"], "full": ["cagents/full"], "development": ["cagents/development"]}})
        default_members.append("cagents-cli-id")
    print(json.dumps({"workspace_root": str(root), "workspace_default_members": default_members,
        "packages": packages}))
elif arguments[0] == "build":
    mode = os.environ.get("FIXTURE_MODE")
    if mode == "blocking-build":
        import time
        (root / "build-pid").write_text(str(os.getpid()))
        # Ended by its gate's cancellation; longer than the test's hang guard,
        # this bounds only a test that never cancels it.
        time.sleep(600)
    if mode == "failure":
        # Malformed output must not hide Cargo's own failure status.
        print("[]")
        print("fixture helper build failed", file=sys.stderr)
        sys.exit(101)
    if mode == "diagnostics":
        for level in ("warning", "error", "note"):
            print(json.dumps({"reason": "compiler-message", "package_id": "cagents-id",
                "message": {"level": level, "message": level, "rendered": f"{level}: side build\\n"}}))
        print("plain wrapper line")
    if mode != "missing-artifact" and "cagentsd" in arguments:
        print(json.dumps({"reason": "compiler-artifact", "target": {"name": "cagentsd",
            "kind": ["bin"]}, "executable": os.environ["FIXTURE_PRODUCT"]}))
    if "cagents" in arguments and mode != "missing-cli":
        cli = Path(os.environ["FIXTURE_PRODUCT"]).with_name("cagents")
        if mode == "misplaced-cli":
            cli = Path(os.environ["FIXTURE_PRODUCT"])
        print(json.dumps({"reason": "compiler-artifact", "target": {"name": "cagents",
            "kind": ["bin"]}, "executable": str(cli)}))
elif arguments[0] in ("test", "t"):
    expected_helper = None if os.environ.get("FIXTURE_NO_HELPER") else os.environ["FIXTURE_PRODUCT"]
    if os.environ.get("CAGENTS_TEST_RETAINED_ACTOR_HELPER") != expected_helper:
        print("test did not receive the expected helper environment", file=sys.stderr)
        sys.exit(78)
    sys.exit(int(os.environ.get("FIXTURE_TEST_STATUS", "0")))
''')
        self.cargo.chmod(0o700)
        self.env = {name: value for name, value in os.environ.items()
                    if not name.startswith("CAGENTS_BUILD_") and name != HELPER}
        self.env.update(FIXTURE_ROOT=str(self.root), FIXTURE_PRODUCT=str(self.product), TMPDIR=str(self.root),
                        CAGENTS_BUILD_REMOTE="local", CAGENTS_BUILD_INSTALLED_GATE="",
                        CAGENTS_BUILD_INSTALL_SYNC="0", CAGENTS_BUILD_LOCK=str(self.root / "lock"),
                        CAGENTS_BUILD_SCOPE="0",
                        CAGENTS_BUILD_FREE_FLOOR_GIB="0", CAGENTS_BUILD_SEED="0",
                        CAGENTS_BUILD_CARGO=str(self.cargo), CAGENTS_MEMORY_MAX="0")

    def invoke(self, arguments, *, gate=False, extra=None):
        if gate:
            command = [str(ROOT / "scripts/cargo-gate"), *arguments]
        else:
            command = [sys.executable, "-I", str(ROOT / "scripts/cargo-host-test-helper.py"),
                       str(self.cargo), *arguments]
        result = subprocess.run(command, cwd=self.root, env=self.env | (extra or {}),
                                capture_output=True, text=True, timeout=HANG_GUARD)
        events = [json.loads(line) for line in self.events.read_text().splitlines()] \
            if self.events.exists() else []
        return result, events

    def test_plain_host_test_builds_exact_helper_then_runs_original_command(self):
        arguments = ["test", "--locked", "--no-default-features", "--features", "host",
                     "--all-targets", "filter", "--", "--test-threads=1"]
        result, events = self.invoke(arguments, gate=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        events = compiled(events)
        self.assertEqual([event["args"][0] for event in events], ["build", "test", "test"])
        self.assertEqual(events[0]["args"], ["build", "--locked", "--no-default-features",
            "--features", "host", "--profile", "test", "--package", "cagents-id", "--bin",
            "cagentsd", "--message-format=json-render-diagnostics"])
        # The gate's compile half, then the original command.
        self.assertEqual(events[1]["args"], ["test", "--no-run", *arguments[1:-2]])
        self.assertEqual(events[2], {"args": arguments, "helper": str(self.product)})
        self.assertEqual(result.stdout, "")

    def test_cargo_keeps_the_jobserver_descriptors_the_build_named(self):
        reader, writer = os.pipe()
        self.addCleanup(os.close, reader)
        self.addCleanup(os.close, writer)
        command = [sys.executable, "-I", str(ROOT / "scripts/cargo-host-test-helper.py"), str(self.cargo),
                   "test", "--no-default-features", "--features", "host"]
        environment = self.env | {"MAKEFLAGS": f"-j --jobserver-auth={reader},{writer}"}
        result = subprocess.run(command, cwd=self.root, env=environment, pass_fds=(reader, writer),
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        seen = [json.loads(line) for line in (self.root / "jobserver.jsonl").read_text().splitlines()]
        self.assertEqual(seen, [["metadata", True], ["build", True]])

    def test_profile_target_config_and_attached_options_are_preserved(self):
        arguments = ["+stable", "test", "--lib", "--profile=dev-runtime", "--target-dir", "elsewhere",
                     "--target=x86_64-unknown-linux-gnu", "--config", "build.jobs=2",
                     "-Fhost", "-pcagents", "--locked", "filter"]
        result, events = self.invoke(arguments)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, str(self.product) + "\n")
        self.assertEqual(events[1]["args"], ["+stable", "build", "--profile=dev-runtime",
            "--target-dir", "elsewhere", "--target=x86_64-unknown-linux-gnu", "--config",
            "build.jobs=2", "-Fhost", "--locked", "--package", "cagents-id", "--bin",
            "cagentsd", "--message-format=json-render-diagnostics"])

    def test_a_json_caller_gets_the_side_builds_errors_but_not_its_warnings_twice(self):
        # scripts/cargo-lane judges the warnings of what the tests compile.
        arguments = ["test", "--message-format=json", "--features", "host", "--lib"]
        result, events = self.invoke(arguments, extra={"FIXTURE_MODE": "diagnostics"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, str(self.product) + "\n")
        self.assertEqual(events[1]["args"][-1], "--message-format=json")
        self.assertIn("error: side build\n", result.stderr)
        self.assertIn("note: side build\n", result.stderr)
        self.assertIn("plain wrapper line\n", result.stderr)
        self.assertNotIn("warning: side build", result.stderr)

    def test_transitive_host_feature_is_detected(self):
        result, events = self.invoke(["test", "--features=test-alias"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, str(self.product) + "\n")
        self.assertEqual(events[-1]["args"][0], "build")

    def test_unrelated_lanes_packages_and_compile_only_commands_do_not_build_helper(self):
        for arguments in (["test"], ["test", "--features=ui"], ["check", "--features=host"],
                          ["test", "--features=host", "--no-run"],
                          ["test", "--features=host", "--doc"],
                          ["test", "--features=host", "--package=ceditor"],
                          ["test", "--all-features", "--workspace", "--exclude=cagents"]):
            with self.subTest(arguments=arguments):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(arguments)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertTrue(all(event["args"][0] == "metadata" for event in events))

    def test_ui_lanes_with_git_watch_do_not_build_the_daemon(self):
        for lane, selection in (
            ("ui", ["-p", "cagents", "--features", "cagents/ui"]),
            ("browser", ["--features", "cagents-ui/browser-protocol-fixture"]),
        ):
            with self.subTest(lane=lane):
                self.events.unlink(missing_ok=True)
                options = ["--no-default-features", "-p", "cagents-ui", "-p", "cagents-git-watch",
                           *selection, "--all-targets"]
                result, events = self.invoke(["test", *options], gate=True, extra={
                    "FIXTURE_LAYOUT": "chat-split", "FIXTURE_NO_HELPER": "1"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(compiled(events), [
                    {"args": ["test", "--no-run", *options], "helper": None},
                    {"args": ["test", *options], "helper": None},
                ])

    def test_split_daemon_package_builds_the_daemon_and_the_cli_it_runs(self):
        # The host lane selects the shared library and the daemon's package.
        arguments = ["test", "--locked", "--no-default-features", "-p", "cagents", "--package",
                     "cagents-host", "--features", "cagents/host", "--test", "host_contracts"]
        result, events = self.invoke(arguments, gate=True, extra={"FIXTURE_LAYOUT": "split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        events = compiled(events)
        self.assertEqual([event["args"][0] for event in events], ["build", "test", "test"])
        self.assertEqual(events[0]["args"], ["build", "--locked", "--no-default-features",
            "--features", "cagents/host", "--profile", "test", "--features", "cagents/test-support",
            "--package", "cagents-host-id", "--package", "cagents-id", "--bin", "cagentsd",
            "--bin", "cagents", "--message-format=json-render-diagnostics"])
        self.assertEqual(events[2], {"args": arguments, "helper": str(self.product)})

    def test_the_daemons_helper_has_test_support_in_the_crates_its_tests_do(self):
        # With it in another, such as cagents-git-watch here, Cargo would build the daemon a second time.
        arguments = ["test", "--locked", "--no-default-features", "-p", "cagents", "-p", "cagents-chat-host",
                     "-p", "cagents-host", "--features", "cagents/host", "--test", "account_default_contract"]
        result, events = self.invoke(arguments, gate=True, extra={"FIXTURE_LAYOUT": "chat-split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(compiled(events)[0]["args"], ["build", "--locked", "--no-default-features",
            "--features", "cagents/host", "--profile", "test", "--features", "cagents/test-support",
            "--features", "cagents-chat-host/test-support", "--features", "cagents-terminal-host/test-support",
            "--features", "aliased-pkg?/alias-feat",
            "--features", "tokio?/test-util",
            "--package", "cagents-host-id", "--package", "cagents-id", "--bin", "cagentsd",
            "--bin", "cagents", "--message-format=json-render-diagnostics"])

    def test_split_cli_is_built_beside_the_daemon_in_its_own_lane(self):
        arguments = ["test", "--locked", "--no-default-features", "-p", "cagents", "-p", "cagents-host",
                     "--features", "cagents/host,cagents-host/development", "--target-dir", str(self.product.parent),
                     "--profile", "dev-runtime", "--test", "host_contracts"]
        result, events = self.invoke(arguments, gate=True, extra={"FIXTURE_LAYOUT": "cli-split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        events = compiled(events)
        self.assertEqual([event["args"][0] for event in events], ["build", "build", "test", "test"])
        self.assertEqual(events[0]["args"], ["build", "--locked", "--no-default-features",
            "--features", "cagents/host,cagents-host/development", "--target-dir", str(self.product.parent),
            "--profile", "dev-runtime", "--features", "cagents/test-support",
            "--package", "cagents-host-id", "--package", "cagents-id", "--bin", "cagentsd",
            "--message-format=json-render-diagnostics"])
        self.assertEqual(events[1]["args"], ["build", "--locked", "--no-default-features",
            "--target-dir", str(self.product.parent), "--profile", "dev-runtime", "--features", "development",
            "--package", "cagents-cli-id", "--bin", "cagents", "--message-format=json-render-diagnostics"])
        self.assertEqual(events[3], {"args": arguments, "helper": str(self.product)})

    def test_split_cli_must_be_the_reported_companion_before_host_tests_run(self):
        for mode, diagnostic in (("missing-cli", "exactly one executable for cagents"),
                                 ("misplaced-cli", "outside the matched cagentsd layout")):
            with self.subTest(mode=mode):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(["test", "-p", "cagents-host", "--all-targets"], gate=True,
                                             extra={"FIXTURE_LAYOUT": "cli-split", "FIXTURE_MODE": mode})
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual([event["args"][0] for event in compiled(events)], ["build", "build"])

    def test_split_daemon_package_alone_or_by_manifest_still_gets_the_cli(self):
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text("[package]\nname='cagents-host'\nversion='0.1.3'\n")
        for arguments in (["test", "-pcagents-host", "--lib"],
                          ["test", "--manifest-path", str(manifest), "--lib"],
                          ["test", "--workspace", "--exclude", "ceditor"]):
            with self.subTest(arguments=arguments):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(arguments, extra={"FIXTURE_LAYOUT": "split"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, str(self.product) + "\n")
                build = compiled(events)[0]["args"]
                self.assertEqual(build[build.index("--bin"):-1], ["--bin", "cagentsd", "--bin", "cagents"])

    def test_shared_host_tests_before_the_chat_split_build_the_daemon_alone(self):
        # Older checkouts had native chat tests in the shared library even
        # after cagentsd moved into its own package.
        for arguments in (["test", "--no-default-features", "--features", "host", "--lib"],
                          ["test", "-p", "cagents", "--features", "cagents/host"]):
            with self.subTest(arguments=arguments):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(arguments, gate=True, extra={"FIXTURE_LAYOUT": "split"})
                self.assertEqual(result.returncode, 0, result.stderr)
                helper, compile_tests, run_tests = compiled(events)
                build = helper["args"]
                self.assertEqual(build[0], "build")
                self.assertNotIn("--features", build)
                self.assertNotIn("cagents-id", build)
                self.assertEqual(build[build.index("--package"):-1],
                                 ["--package", "cagents-host-id", "--bin", "cagentsd"])
                self.assertEqual("--no-default-features" in build, "--no-default-features" in arguments)
                self.assertEqual(compile_tests, {"args": ["test", "--no-run", *arguments[1:]],
                                                 "helper": str(self.product)})
                self.assertEqual(run_tests, {"args": arguments, "helper": str(self.product)})

    def test_shared_host_tests_after_the_chat_split_need_no_daemon(self):
        for options in (["--manifest-path", str(self.root / "Cargo.toml"), "--package", "cagents",
                         "--lib", "--features", "host"],
                        ["-p", "cagents", "--all-targets", "--features", "cagents/host"]):
            with self.subTest(options=options):
                self.events.unlink(missing_ok=True)
                options = ["--locked", "--no-default-features", *options]
                result, events = self.invoke(["test", *options], gate=True, extra={
                    "FIXTURE_LAYOUT": "chat-split", "FIXTURE_NO_HELPER": "1"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(compiled(events), [
                    {"args": ["test", "--no-run", *options], "helper": None},
                    {"args": ["test", *options], "helper": None},
                ])

    def test_the_daemons_native_chat_tests_build_the_daemon_alone(self):
        # `test-lib chat-host` runs that package's tests, whose retained
        # actors run cagentsd; they run no CLI.
        result, events = self.invoke(["test", "--no-default-features", "-p", "cagents-chat-host", "--lib"],
                                     extra={"FIXTURE_LAYOUT": "chat-split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, str(self.product) + "\n")
        build = compiled(events)[0]["args"]
        self.assertNotIn("--features", build)
        self.assertEqual(build[build.index("--package"):-1], ["--package", "cagents-host-id", "--bin", "cagentsd"])
        # Shared library tests without the host feature need no helper.
        self.events.unlink(missing_ok=True)
        result, events = self.invoke(["test", "-p", "cagents"], extra={"FIXTURE_LAYOUT": "chat-split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(compiled(events), [])

    def test_terminal_library_tests_do_not_build_the_daemon(self):
        result, events = self.invoke(["test", "-p", "cagents-terminal-host", "--lib"],
                                     extra={"FIXTURE_LAYOUT": "chat-split"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(compiled(events), [])

    def test_split_layout_without_the_daemon_or_host_builds_no_helper(self):
        for arguments in (["test", "--workspace", "--exclude", "cagents-host"],
                          ["test", "-p", "cagents"]):
            with self.subTest(arguments=arguments):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(arguments, extra={"FIXTURE_LAYOUT": "split"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertEqual(compiled(events), [])

    def test_explicit_helper_is_preserved_without_building(self):
        result, events = self.invoke(["test", "--features=host"], gate=True,
                                     extra={HELPER: str(self.product)})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(compiled(events), [
            {"args": ["test", "--no-run", "--features=host"], "helper": str(self.product)},
            {"args": ["test", "--features=host"], "helper": str(self.product)}])

    def test_a_caller_whose_library_tests_start_no_daemon_builds_none(self):
        result, events = self.invoke(["test", "--features=host", "--lib"], gate=True,
                                     extra={"CAGENTS_TEST_HELPER": "0", "FIXTURE_NO_HELPER": "1"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(compiled(events), [
            {"args": ["test", "--no-run", "--features=host", "--lib"], "helper": None},
            {"args": ["test", "--features=host", "--lib"], "helper": None}])

    def test_tests_beyond_the_library_get_their_programs_whatever_the_caller_says(self):
        # Integration tests run the `cagents` beside the daemon Cargo gives
        # them, and one left there by an earlier build would pass for it.
        for selection in ([], ["--test", "host_contracts"], ["--test=host_contracts"], ["--tests"],
                          ["--all-targets"], ["--lib", "--test", "host_contracts"], ["--lib", "--bins"]):
            with self.subTest(selection=selection):
                self.events.unlink(missing_ok=True)
                result, events = self.invoke(["test", "-p", "cagents-host", *selection], extra={
                    "CAGENTS_TEST_HELPER": "0", "FIXTURE_LAYOUT": "cli-split"})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual([event["args"][-1] for event in compiled(events) if event["args"][0] == "build"],
                                 ["--message-format=json-render-diagnostics"] * 2)
                self.assertEqual(result.stdout.strip(), str(self.product))

    def test_failed_or_missing_helper_stops_before_test_execution(self):
        for mode, status, diagnostic in (("failure", 101, "fixture helper build failed"),
                                        ("missing-artifact", 1, "exactly one executable for cagentsd"),
                                        ("directory", 1, "missing or not runnable")):
            with self.subTest(mode=mode):
                self.events.unlink(missing_ok=True)
                extra = {"FIXTURE_MODE": mode}
                if mode == "directory":
                    extra["FIXTURE_PRODUCT"] = str(self.root)
                result, events = self.invoke(["test", "--features=host"], gate=True, extra=extra)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual([event["args"][0] for event in compiled(events)], ["build"])

    def test_test_failure_status_is_preserved(self):
        result, _ = self.invoke(["test", "--features=host"], gate=True,
                                extra={"FIXTURE_TEST_STATUS": "103"})
        self.assertEqual(result.returncode, 103, result.stderr)

    def test_actual_gate_passes_helper_to_test_after_preparation(self):
        result, events = self.invoke(["test", "--features=host", "--lib"], gate=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        builds = [event for event in events if event["args"][0] == "build"]
        tests = [event for event in events if event["args"][0] == "test"]
        self.assertEqual(len(builds), 1)
        self.assertEqual(len(tests), 2)  # Gate's compile half, then execution.
        self.assertTrue(all(event["helper"] == str(self.product) for event in tests))

    def test_cancelling_original_gate_reaps_helper_build_before_releasing_slot(self):
        build_pid = self.root / "build-pid"
        child = subprocess.Popen([str(ROOT / "scripts/cargo-gate"), "test", "--features=host",
                                  "--lib"], cwd=self.root,
                                 env=self.env | {"FIXTURE_MODE": "blocking-build"},
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                 start_new_session=True)
        compiler = None
        try:
            deadline = time.monotonic() + HANG_GUARD
            while not build_pid.exists() or not build_pid.read_text():
                self.assertIsNone(child.poll(), "gate exited before helper compilation")
                self.assertLess(time.monotonic(), deadline, "helper build did not start")
                time.sleep(0.02)
            compiler = int(build_pid.read_text())
            child.send_signal(signal.SIGTERM)
            # The gate ends as the signal it was sent.
            self.assertEqual(child.wait(timeout=HANG_GUARD), -signal.SIGTERM)
            self.assertFalse(Path(f"/proc/{compiler}").exists(), "helper compiler outlived its gate")
            with open(self.root / "lock", "a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            events = [json.loads(line) for line in self.events.read_text().splitlines()]
            self.assertFalse(any(event["args"][0] == "test" for event in events))
            self.assertEqual(list(self.root.glob("cagents-test-helper.*")), [])
        finally:
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            if compiler is not None:
                try:
                    os.kill(compiler, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_actual_offload_agent_prepares_helper_inside_its_slot(self):
        offload = script_loader.load_repo_script(ROOT, "scripts/cargo-offload", name="offload", register=False)
        slot = self.root / "slot-0"
        slot.mkdir()
        (slot / "src").symlink_to(self.root, target_is_directory=True)
        (slot / "claim").write_text(json.dumps({"build": "", "key": ""}))
        temporary = self.root / "temporary"
        temporary.mkdir(mode=0o700)
        environment = self.env | {"CAGENTS_OFFLOAD_TEMPORARY_ROOT": str(temporary)}
        command = offload.remote_command(("run", slot, ".", self.cargo, "test", "--features=host"))
        child = subprocess.Popen([sys.executable, "-I", "-B", "-c", offload.BOOTSTRAP_CODE, command[-1]],
                                 cwd=self.root, env=environment, stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            tools = {name: (ROOT / "scripts" / name).read_text()
                     for name in ("build-host", "memory-capped", "cargo-host-test-helper.py",
                                  "cargo_artifacts.py")}
            child.stdin.write((json.dumps({"environment": {}, "tools": tools}) + "\n").encode())
            child.stdin.flush()
            # The agent cancels when its connection's stdin closes. Keep that
            # pipe open until the fake Cargo finishes, as a real offload does.
            status = child.wait(timeout=HANG_GUARD)
            output = child.stdout.read().decode()
            error = child.stderr.read().decode()
            self.assertEqual(status, 0, error)
            events = [json.loads(line) for line in self.events.read_text().splitlines()]
            self.assertEqual([event["args"][0] for event in events],
                             ["metadata", "build", "test", "test"])
            self.assertEqual(events[-1]["helper"], str(self.product))
            self.assertEqual(output, "")
        finally:
            child.stdin.close()
            if child.poll() is None:
                child.kill()
                child.wait()
            child.stdout.close()
            child.stderr.close()

    def test_installed_gate_can_prepare_helper_outside_the_repository(self):
        installed = self.root / "installed"
        installed.mkdir()
        result = subprocess.run([str(ROOT / "scripts/install-cargo-gate"), str(installed)],
                                cwd=self.root, env=self.env, capture_output=True, text=True,
                                timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((installed / "cargo_artifacts.py").is_file())
        result = subprocess.run([str(installed / "cagents-cargo-gate"), "test", "--features=host"],
                                cwd=self.root, env=self.env, capture_output=True, text=True,
                                timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [json.loads(line) for line in self.events.read_text().splitlines()]
        self.assertEqual([event["args"][0] for event in events if event["args"][0] != "metadata"],
                         ["build", "test", "test"])
        self.assertEqual(events[-1]["helper"], str(self.product))


if __name__ == "__main__":
    unittest.main()
