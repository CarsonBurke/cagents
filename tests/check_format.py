#!/usr/bin/env python3
"""Check routing and rustfmt's include! gap without Cargo/application builds.

CHECK_FORMAT_CARGO_FIXTURE=1 also exercises Cargo in a dependency-free fixture.
"""

import json
import importlib.util
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
CHECKER = ROOT / "scripts/check-format"
CACHE_HELPER = ROOT / "scripts/check-format-cache.py"
# Isolated Python (-I) leaves this directory off sys.path.
_cargo_spec = importlib.util.spec_from_file_location("cargo_fixture", ROOT / "tests/cargo_fixture.py")
cargo_fixture = importlib.util.module_from_spec(_cargo_spec)
_cargo_spec.loader.exec_module(cargo_fixture)
# Bounds only a hang; a passing run returns as soon as the checker exits.
HANG_GUARD = 60
INCLUDED = (
    "src/modules.rs",
    "crates/cagents-ui/src/modules.rs",
    "crates/cagents-window-store/src/persistence/core.rs",
    "build/stated_version.rs",
    "crates/cagents-ui/src/app/repository_clone_lsp_ownership_tests.rs",
    "src/control/handshake_deadline_tests.rs",
    "crates/cagents-terminal-host/src/terminal/worker/bounded_input_tests.rs",
    "tests/support/iced_tree.rs",
)


class FormatCheck(unittest.TestCase):
    def setUp(self):
        # Keep inherited build-lane overrides out of temporary formatter fixtures.
        environment = mock.patch.dict(os.environ)
        environment.start()
        self.addCleanup(environment.stop)
        os.environ.pop("CARGO_TARGET_DIR", None)
        self.temporary = tempfile.TemporaryDirectory(prefix="cagents-format-check-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.write("scripts/check-format", CHECKER.read_text())
        self.write("scripts/check-format-cache.py", CACHE_HELPER.read_text())
        self.script = self.root / "scripts/check-format"
        self.script.chmod(0o755)

    def write(self, relative, text):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def run_checker(self, env=None):
        # Calling from outside the fixture verifies checkout-relative resolution.
        return subprocess.run(
            [str(self.script)], cwd=self.root.parent, env=env,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def mock_tools(self, cargo_status=0, rustfmt_status=0):
        log = self.root / "calls.jsonl"
        for tool, status in (("cargo", cargo_status), ("rustfmt", rustfmt_status)):
            self.write(f"tools/{tool}", f"""#!{shutil.which('python3')}
import json
from pathlib import Path
import sys
with Path({str(log)!r}).open("a") as output:
    output.write(json.dumps([Path.cwd().as_posix(), Path(sys.argv[0]).name, *sys.argv[1:]]) + "\\n")
print({tool + ' diagnostic'!r}, file=sys.stderr)
sys.exit({status})
""")
            (self.root / "tools" / tool).chmod(0o755)
        env = os.environ | {"PATH": str(self.root / "tools") + os.pathsep + os.environ["PATH"]}
        return log, env

    def cache_fixture(self):
        for name in ("src", "tests", "crates", "build"):
            (self.root / name).mkdir()
        for relative in INCLUDED:
            self.write(relative, "fn clean() {}\n")
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        subprocess.run(
            ["git", "-C", str(self.root), "-c", "user.name=Fixture",
             "-c", "user.email=fixture@example.invalid", "commit",
             "--allow-empty", "-qm", "base"], check=True,
        )
        spec = importlib.util.spec_from_file_location(
            "format_cache_fixture", self.root / "scripts/check-format-cache.py",
        )
        helper = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(helper)
        real_add_directory = helper.add_directory

        def fixture_directory(hasher, path):
            if path == self.root or self.root in path.parents:
                return real_add_directory(hasher, path)
            # Other workers constantly change /tmp and other shared ancestors.
            # Hold that unrelated input constant in these fixtures; directories
            # and file metadata inside this fixture retain the real ABA guard.
            if not stat.S_ISDIR(path.lstat().st_mode):
                raise helper.Uncacheable("special fixture ancestor")
            helper.add(hasher, str(path))
            helper.add(hasher, "fixed-external-fixture-directory")

        directory_patch = mock.patch.object(helper, "add_directory", side_effect=fixture_directory)
        directory_patch.start()
        self.addCleanup(directory_patch.stop)
        return helper, ["--edition", "2024", "--check", *INCLUDED]

    def test_without_the_python_it_runs_rustfmt_still_checks(self):
        # `python3` stays on PATH: the check is of the interpreter it would run.
        self.script.write_text(self.script.read_text().replace("/usr/bin/python3", "/nonexistent/python3"))
        log, env = self.mock_tools()
        result = self.run_checker(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        tools = [json.loads(line)[1] for line in log.read_text().splitlines()]
        self.assertEqual(tools, ["cargo", "rustfmt"])

    def test_checks_both_routes_and_preserves_failures_and_diagnostics(self):
        for cargo_status, rustfmt_status in ((0, 0), (0, 1), (7, 0), (7, 2)):
            with self.subTest(cargo=cargo_status, rustfmt=rustfmt_status):
                log, env = self.mock_tools(cargo_status, rustfmt_status)
                log.unlink(missing_ok=True)
                result = self.run_checker(env)
                self.assertEqual(result.returncode, cargo_status or rustfmt_status)
                self.assertEqual(
                    [json.loads(line) for line in log.read_text().splitlines()],
                    [
                        [str(self.root), "cargo", "fmt", "--check", "-p", "cagents", "-p", "cagents-cli", "-p", "cagents-chat-host", "-p", "cagents-terminal-host", "-p", "cagents-terminal-client", "-p", "cagents-work-client", "-p", "cagents-git-watch", "-p", "cagents-source-control", "-p", "cagents-conversation-history", "-p", "cagents-fixture-workspace", "-p", "cagents-window-store", "-p", "cagents-host", "-p", "cagents-ui", "-p", "cagents-ui-accounts", "-p", "cagents-ui-composer", "-p", "cagents-ui-kit", "-p", "cagents-ui-terminal", "-p", "cagents-ui-settings", "-p", "cagents-ui-transcript", "-p", "cagents-dictate", "-p", "cagents-browser", "-p", "cagents-browser-import"],
                        [str(self.root), "rustfmt", "--edition", "2024", "--check", *INCLUDED],
                    ],
                )
                self.assertIn("cargo diagnostic", result.stderr)
                self.assertIn("rustfmt diagnostic", result.stderr)

    def test_write_formats_both_routes_in_place_without_the_cache(self):
        # Python stays available, so only --write can explain the direct rustfmt call.
        for cargo_status, rustfmt_status in ((0, 0), (0, 3), (5, 0)):
            with self.subTest(cargo=cargo_status, rustfmt=rustfmt_status):
                log, env = self.mock_tools(cargo_status, rustfmt_status)
                log.unlink(missing_ok=True)
                result = subprocess.run(
                    [str(self.script), "--write"], cwd=self.root.parent, env=env,
                    capture_output=True, text=True, timeout=HANG_GUARD,
                )
                self.assertEqual(result.returncode, cargo_status or rustfmt_status)
                self.assertEqual(
                    [json.loads(line) for line in log.read_text().splitlines()],
                    [
                        [str(self.root), "cargo", "fmt", "-p", "cagents", "-p", "cagents-cli", "-p", "cagents-chat-host", "-p", "cagents-terminal-host", "-p", "cagents-terminal-client", "-p", "cagents-work-client", "-p", "cagents-git-watch", "-p", "cagents-source-control", "-p", "cagents-conversation-history", "-p", "cagents-fixture-workspace", "-p", "cagents-window-store", "-p", "cagents-host", "-p", "cagents-ui", "-p", "cagents-ui-accounts", "-p", "cagents-ui-composer", "-p", "cagents-ui-kit", "-p", "cagents-ui-terminal", "-p", "cagents-ui-settings", "-p", "cagents-ui-transcript", "-p", "cagents-dictate", "-p", "cagents-browser", "-p", "cagents-browser-import"],
                        [str(self.root), "rustfmt", "--edition", "2024", *INCLUDED],
                    ],
                )
        self.assertFalse((self.root / "target").exists())

    def test_unknown_arguments_are_refused_before_formatting(self):
        log, env = self.mock_tools()
        for arguments in (["--check"], ["--write", "--write"], ["src/main.rs"]):
            with self.subTest(arguments=arguments):
                result = subprocess.run(
                    [str(self.script), *arguments], cwd=self.root.parent, env=env,
                    capture_output=True, text=True, timeout=HANG_GUARD,
                )
                self.assertEqual(result.returncode, 2)
                self.assertFalse(log.exists())

    def test_absolute_cargo_target_keeps_formatter_cache_out_of_checkout(self):
        target = tempfile.TemporaryDirectory(prefix="cagents-format-target-")
        self.addCleanup(target.cleanup)
        _, env = self.mock_tools()
        env["CARGO_TARGET_DIR"] = target.name
        result = self.run_checker(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((Path(target.name) / ".check-format-cache").is_dir())
        self.assertFalse((self.root / "target").exists())

    def test_relative_cargo_target_uses_checker_checkout_directory(self):
        target = tempfile.TemporaryDirectory(prefix="cagents-format-target-")
        self.addCleanup(target.cleanup)
        _, env = self.mock_tools()
        env["CARGO_TARGET_DIR"] = os.path.relpath(target.name, self.root)
        result = self.run_checker(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((Path(target.name) / ".check-format-cache").is_dir())
        self.assertFalse((self.root / "target").exists())

    def test_unusable_cargo_target_preserves_formatter_failure_without_local_cache(self):
        occupied = self.root / "occupied-target"
        occupied.write_text("preserve this file")
        _, env = self.mock_tools(rustfmt_status=7)
        env["CARGO_TARGET_DIR"] = str(occupied)
        result = self.run_checker(env)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertIn("rustfmt diagnostic", result.stderr)
        self.assertEqual(occupied.read_text(), "preserve this file")
        self.assertFalse((self.root / "target").exists())

    def test_empty_cargo_target_retains_default_formatter_cache(self):
        _, env = self.mock_tools()
        env["CARGO_TARGET_DIR"] = ""
        result = self.run_checker(env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.root / "target" / ".check-format-cache").is_dir())

    def test_missing_byte_environment_preserves_ordinary_formatter_status(self):
        helper, args = self.cache_fixture()
        with mock.patch.object(helper.os, "environb", create=True):
            del helper.os.environb
            with mock.patch.object(helper, "run", return_value=7) as run:
                self.assertEqual(helper.main(args), 7)
                self.assertEqual(helper.main(args), 7)
                self.assertEqual(run.call_count, 2)

    def test_success_cache_reuses_only_identical_sources_and_environment(self):
        helper, args = self.cache_fixture()
        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)
            for relative, text in (
                ("src/modules.rs", "fn edited() {}\n"),
                ("src/added.rs", "fn added() {}\n"),
                ("rustfmt.toml", "max_width = 90\n"),
            ):
                self.write(relative, text)
                self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 4)
            (self.root / "src/added.rs").unlink()
            self.assertEqual(helper.main(args), 0)
            with mock.patch.dict(os.environ, {"FORMAT_ENV_PROBE": "changed"}):
                self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 6)

    def test_failure_and_mid_check_source_change_never_cache_success(self):
        helper, args = self.cache_fixture()
        with mock.patch.object(helper, "run", return_value=1) as run:
            self.assertEqual(helper.main(args), 1)
            self.assertEqual(helper.main(args), 1)
            self.assertEqual(run.call_count, 2)

        def mutate(_command):
            with (self.root / "src/modules.rs").open("a") as output:
                output.write("fn changed_during_check() {}\n")
            return 0

        with mock.patch.object(helper, "run", side_effect=mutate) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)
        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)

    def test_external_module_path_and_symlink_disable_cache(self):
        helper, args = self.cache_fixture()
        self.write("src/modules.rs", '#[path = "../outside.rs"]\nmod outside;\n')
        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 2)
            self.write("src/modules.rs", "fn clean() {}\n")
            (self.root / "src/linked.rs").symlink_to(self.root / "tests/support/iced_tree.rs")
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 4)

    def test_edit_and_restore_during_check_does_not_cache_success(self):
        helper, args = self.cache_fixture()
        path = self.root / "src/modules.rs"
        original = path.read_bytes()

        def mutate_and_restore(_command):
            path.write_bytes(b"fn temporary_source() {}\n")
            path.write_bytes(original)
            return 0

        with mock.patch.object(helper, "run", side_effect=mutate_and_restore) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)
        self.assertFalse(any(helper.CACHE.iterdir()))
        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)

    def test_past_edit_restore_and_directory_churn_reuse_known_good_content(self):
        helper, args = self.cache_fixture()
        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            path = self.root / "src/modules.rs"
            original = path.read_bytes()
            path.write_bytes(b"fn temporary_source() {}\n")
            path.write_bytes(original)
            for relative in ("src/transient.rs", "rustfmt.toml"):
                transient = self.root / relative
                transient.write_text("past temporary input\n")
                transient.unlink()
            self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 1)

    def test_transient_source_and_config_files_do_not_cache_success(self):
        helper, args = self.cache_fixture()
        for relative in ("src/transient.rs", "rustfmt.toml"):
            with self.subTest(relative=relative):
                path = self.root / relative

                def create_and_remove(_command):
                    path.write_text("temporary input\n")
                    path.unlink()
                    return 0

                with mock.patch.object(helper, "run", side_effect=create_and_remove):
                    self.assertEqual(helper.main(args), 0)
                self.assertFalse(any(helper.CACHE.iterdir()))

    def test_cache_hit_rechecks_the_current_metadata_guard(self):
        helper, args = self.cache_fixture()
        path = self.root / "src/modules.rs"
        original = path.read_bytes()
        real_cached = helper.cached

        def mutate_after_lookup(key):
            found = real_cached(key)
            path.write_bytes(b"fn temporary_source() {}\n")
            path.write_bytes(original)
            return found

        with mock.patch.object(helper, "run", return_value=0) as run:
            self.assertEqual(helper.main(args), 0)
            with mock.patch.object(helper, "cached", side_effect=mutate_after_lookup):
                self.assertEqual(helper.main(args), 0)
            self.assertEqual(run.call_count, 2)

    def test_commented_external_paths_are_checked_after_external_file_changes(self):
        helper, args = self.cache_fixture()
        self.write("outside.rs", "fn clean() {}\n")
        forms = (
            '#[path /* comment */ = "../outside.rs"]',
            '#/* comment */[path = "../outside.rs"]',
            '#[/* ] */ path = "../outside.rs"]',
            '#[cfg_attr(any(), path /* comment */ = "../outside.rs")]',
            '#[r#path = "../outside.rs"]',
            '#[r#cfg_attr(all(), path = "../outside.rs")]',
            '#[unsafe(path = "../outside.rs")]',
            '#[r#unsafe(path = "../outside.rs")]',
            '#[arbitrary_attr(path = "../outside.rs")]',
            '#[path = r###"../outside.rs"###]',
            """#[cfg_attr(all(), doc = '"', path = "../outside.rs")]""",
        )
        for attribute in forms:
            with self.subTest(attribute=attribute):
                self.write("src/modules.rs", attribute + "\nmod outside;\n")
                with mock.patch.object(helper, "run", side_effect=(0, 1)) as run:
                    self.assertEqual(helper.main(args), 0)
                    self.write("outside.rs", "fn   malformed( ) { }\n")
                    self.assertEqual(helper.main(args), 1)
                    self.assertEqual(run.call_count, 2)
                self.write("outside.rs", "fn clean() {}\n")

    @unittest.skipUnless(shutil.which("rustfmt"), "needs rustfmt")
    def test_real_rustfmt_rechecks_commented_external_module(self):
        helper, args = self.cache_fixture()
        self.write("src/outside.rs", "fn local_module() {}\n")
        def checked(command):
            return subprocess.run(
                ["rustfmt", *command], cwd=self.root, capture_output=True, timeout=HANG_GUARD,
            ).returncode

        for attribute in (
            '#[path /* comment */ = "../outside.rs"]',
            '#[unsafe(path = "../outside.rs")]',
            '#[arbitrary_attr(path = "../outside.rs")]',
            '#[doc(path = "../outside.rs")]',
            '#[cfg(path = "../outside.rs")]',
            '#[allow(path = "../outside.rs")]',
            """#[cfg_attr(all(), doc = '"', path = "../outside.rs")]""",
            '#[path\u0085= "../outside.rs"]',
            '#\u200e[path = "../outside.rs"]',
        ):
            with self.subTest(attribute=attribute):
                self.write("src/modules.rs", attribute + "\nmod outside;\n")
                self.write("outside.rs", "fn clean() {}\n")
                # Rustfmt normalizes Unicode spacing even with a clean child;
                # the helper must preserve that direct-check result as well.
                expected = checked(args)
                if attribute.isascii():
                    self.assertEqual(expected, 0)
                with mock.patch.object(helper, "run", side_effect=checked) as run:
                    self.assertEqual(helper.main(args), expected)
                    self.write("outside.rs", "fn   malformed( ) { }\n")
                    self.assertEqual(helper.main(args), 1)
                    self.assertEqual(run.call_count, 2)

    def test_non_rust_module_targets_cannot_hide_an_external_path_chain(self):
        helper, args = self.cache_fixture()
        self.write("src/modules.rs", '#[path = "child.txt"]\nmod child;\n')
        self.write("src/child.txt", '#[path = "../outside.rs"]\nmod outside;\n')
        self.write("outside.rs", "fn clean() {}\n")
        with mock.patch.object(helper, "run", side_effect=(0, 1)) as run:
            self.assertEqual(helper.main(args), 0)
            self.write("outside.rs", "fn   malformed( ) { }\n")
            self.assertEqual(helper.main(args), 1)
            self.assertEqual(run.call_count, 2)

    def test_xdg_config_contents_invalidate_without_environment_change(self):
        helper, args = self.cache_fixture()
        xdg = self.root / "external-config"
        with mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(xdg)}):
            with mock.patch.object(helper, "run", return_value=0) as run:
                self.assertEqual(helper.main(args), 0)
                self.write("external-config/rustfmt/rustfmt.toml", "max_width = 42\n")
                self.assertEqual(helper.main(args), 0)
                self.write("external-config/rustfmt/rustfmt.toml", "max_width = 43\n")
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(run.call_count, 3)

    def test_rustup_proxy_key_tracks_selected_binary_contents(self):
        helper, _args = self.cache_fixture()
        proxy = self.root / "fake/rustup"
        actual = self.root / "fake/toolchain/rustfmt"
        self.write("fake/rustup", "\x7fELFproxy")
        real_which = shutil.which

        def which(name):
            if name == "rustup":
                return str(proxy)
            return real_which(name)

        real_check_output = subprocess.check_output

        def check_output(command, **kwargs):
            if command[:2] == [str(proxy), "which"]:
                return (str(actual) + "\n").encode()
            return real_check_output(command, **kwargs)

        for kind in ("symlink", "hardlink"):
            with self.subTest(kind=kind):
                link = self.root / f"fake/rustfmt-{kind}"
                if kind == "symlink":
                    link.symlink_to(proxy)
                else:
                    os.link(proxy, link)
                self.write("fake/toolchain/rustfmt", "\x7fELFfirst formatter")
                with mock.patch.object(helper.shutil, "which", side_effect=which), \
                        mock.patch.object(helper.subprocess, "check_output", side_effect=check_output) as lookup, \
                        mock.patch.object(helper, "formatter_libraries"):
                    first = helper.InputHashes()
                    helper.rustfmt_binary(first, str(link))
                    self.write("fake/toolchain/rustfmt", "\x7fELFsecond formatter")
                    second = helper.InputHashes()
                    helper.rustfmt_binary(second, str(link))
                self.assertNotEqual(first.hexdigest(), second.hexdigest())
                self.assertEqual(lookup.call_count, 2)

    def test_unverified_hardlinked_formatter_disables_cache(self):
        helper, _args = self.cache_fixture()
        proxy = self.root / "fake/rustup"
        formatter = self.root / "fake/rustfmt"
        other = self.root / "fake/other-rustup"
        self.write("fake/rustup", "\x7fELFproxy")
        self.write("fake/other-rustup", "\x7fELFother")
        os.link(proxy, formatter)
        for discovered in (None, str(other)):
            with self.subTest(discovered=discovered):
                with mock.patch.object(helper.shutil, "which", return_value=discovered), \
                        mock.patch.object(helper.subprocess, "check_output") as lookup:
                    with self.assertRaises(helper.Uncacheable):
                        helper.rustfmt_binary(helper.InputHashes(), str(formatter))
                lookup.assert_not_called()
        with mock.patch.object(helper.shutil, "which", return_value=str(proxy)), \
                mock.patch.object(helper.subprocess, "check_output", return_value=(str(formatter) + "\n").encode()):
            with self.assertRaises(helper.Uncacheable):
                helper.rustfmt_binary(helper.InputHashes(), str(formatter))

    def test_formatter_library_contents_and_unverified_graphs(self):
        helper, _args = self.cache_fixture()
        library = self.root / "fake/libformatter.so"
        self.write("fake/libformatter.so", "first library")
        output = (f"\tlinux-vdso.so.1 (0x1234)\n"
                  f"\tlibformatter.so => {library} (0x1234)\n").encode()
        traced = subprocess.CompletedProcess([], 0, stdout=output, stderr=b"")
        with mock.patch.object(helper.subprocess, "run", return_value=traced):
            first = helper.InputHashes()
            helper.formatter_libraries(first, Path("/verified/rustfmt"))
            self.write("fake/libformatter.so", "second library")
            second = helper.InputHashes()
            helper.formatter_libraries(second, Path("/verified/rustfmt"))
        self.assertNotEqual(first.hexdigest(), second.hexdigest())
        for stdout, stderr in ((b"libformatter.so => not found\n", b""), (output, b"warning")):
            with self.subTest(stdout=stdout, stderr=stderr):
                traced = subprocess.CompletedProcess([], 0, stdout=stdout, stderr=stderr)
                with mock.patch.object(helper.subprocess, "run", return_value=traced):
                    with self.assertRaises(helper.Uncacheable):
                        helper.formatter_libraries(helper.InputHashes(), Path("/verified/rustfmt"))

    def test_tool_digests_reuse_only_unchanged_files_within_one_check(self):
        helper, _args = self.cache_fixture()
        tool = self.root / "fake/rustfmt"
        self.write("fake/rustfmt", "first formatter")
        real_open = Path.open
        reads = []

        def tracked_open(path, *args, **kwargs):
            source = real_open(path, *args, **kwargs)
            if path == tool:
                source.read = mock.Mock(wraps=source.read)
                reads.append(source.read)
            return source

        def snapshot(memo):
            hasher = helper.InputHashes(memo)
            helper.tool_file(hasher, tool)
            return hasher.hexdigest(), hasher.guard.hexdigest()

        memo = {}
        with mock.patch.object(Path, "open", tracked_open):
            first = snapshot(memo)
            self.assertEqual(snapshot(memo), first)
            self.assertTrue(reads[0].called)
            self.assertFalse(reads[1].called)

            # Same size and restored mtime must not hide an in-place edit.
            original = tool.stat()
            tool.write_text("other formatter")
            os.utime(tool, ns=(original.st_atime_ns, original.st_mtime_ns))
            changed = snapshot(memo)
            self.assertNotEqual(changed, first)
            self.assertTrue(reads[-1].called)

            # Replacing a file at the same path must also discard its digest.
            tool.unlink()
            tool.write_text("first formatter")
            os.utime(tool, ns=(original.st_atime_ns, original.st_mtime_ns))
            replaced = snapshot(memo)
            self.assertEqual(replaced[0], first[0])
            self.assertNotEqual(replaced[1], first[1])
            self.assertTrue(reads[-1].called)

            # A later check starts with no remembered bytes, even unchanged.
            self.assertEqual(snapshot({}), replaced)
            self.assertTrue(reads[-1].called)

            # The second metadata observation is mandatory on a memo hit too.
            before = tool.stat()
            tool.write_text("other formatter")
            after = tool.stat()
            with mock.patch.object(helper.os, "fstat", side_effect=(before, after)):
                with self.assertRaises(helper.Uncacheable):
                    snapshot(memo)
            self.assertFalse(reads[-1].called)

    def test_tool_edit_and_restore_during_check_cannot_record_success(self):
        helper, args = self.cache_fixture()
        tool = self.root / "fake/rustfmt"
        self.write("fake/rustfmt", "first formatter")

        def formatter(hasher, _executable):
            helper.tool_file(hasher, tool)

        def mutate_and_restore(_command):
            original = tool.stat()
            tool.write_text("other formatter")
            tool.write_text("first formatter")
            os.utime(tool, ns=(original.st_atime_ns, original.st_mtime_ns))
            return 0

        with mock.patch.object(helper, "rustfmt_binary", side_effect=formatter), \
                mock.patch.object(helper, "run", side_effect=mutate_and_restore):
            self.assertEqual(helper.main(args), 0)
        self.assertFalse(any(helper.CACHE.iterdir()))

    def test_external_license_templates_and_missing_toml_parser_disable_cache(self):
        helper, args = self.cache_fixture()
        for key in ("license_template_path", '"license_\\u0074emplate_path"'):
            with self.subTest(key=key):
                self.write("rustfmt.toml", f'{key} = "../external-license.txt"\n')
                with mock.patch.object(helper, "run", return_value=0) as run:
                    self.assertEqual(helper.main(args), 0)
                    self.assertEqual(helper.main(args), 0)
                    self.assertEqual(run.call_count, 2)
        self.write("rustfmt.toml", "max_width = 90\n")
        with mock.patch.object(helper, "tomllib", None):
            with mock.patch.object(helper, "run", return_value=0) as run:
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(run.call_count, 2)

    def test_nested_source_config_cannot_hide_an_external_license_template(self):
        helper, args = self.cache_fixture()
        self.write("tests/support/rustfmt.toml", 'license_template_path = "../../outside.txt"\n')
        self.write("outside.txt", "first template")
        with mock.patch.object(helper, "run", side_effect=(0, 1)) as run:
            self.assertEqual(helper.main(args), 0)
            self.write("outside.txt", "changed template")
            self.assertEqual(helper.main(args), 1)
            self.assertEqual(run.call_count, 2)

    def test_linked_configuration_parents_disable_cache(self):
        helper, args = self.cache_fixture()
        self.write("config-target/rustfmt/rustfmt.toml", "max_width = 90\n")
        (self.root / "config-link").symlink_to(self.root / "config-target", target_is_directory=True)
        with mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(self.root / "config-link")}):
            with mock.patch.object(helper, "run", return_value=0) as run:
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(helper.main(args), 0)
                self.assertEqual(run.call_count, 2)

    @unittest.skipUnless(shutil.which("rustfmt"), "needs rustfmt")
    def test_real_rustfmt_traversal_and_nested_fragments_without_rewrites(self):
        # Model Cargo's root rustfmt call, without executing Cargo or metadata.
        self.write("tools/cargo", '#!/bin/sh\nexec rustfmt --edition 2024 --check src/lib.rs\n')
        (self.root / "tools/cargo").chmod(0o755)
        env = os.environ | {"PATH": str(self.root / "tools") + os.pathsep + os.environ["PATH"]}
        self.exercise_included_sources(env)

    @unittest.skipUnless(
        os.environ.get("CHECK_FORMAT_CARGO_FIXTURE") == "1"
        and shutil.which("cargo") and shutil.which("rustfmt"),
        "opt in with CHECK_FORMAT_CARGO_FIXTURE=1 for the tiny Cargo fixture",
    )
    def test_actual_cargo_root_omission_and_explicit_include_checks(self):
        # Its own Cargo home, apart from the user's configuration and from the
        # package-cache lock the builds around it take.
        home = tempfile.TemporaryDirectory(prefix="cagents-format-cargo-home-", dir="/var/tmp")
        self.addCleanup(home.cleanup)
        env = cargo_fixture.private_cargo_environment(home.name)
        self.exercise_included_sources(env)

        # Workspace members outside the default set are checked by name.
        for member in ("crates/cagents-cli/src/lib.rs", "crates/cagents-chat-host/src/lib.rs", "crates/cagents-terminal-host/src/lib.rs", "crates/cagents-terminal-client/src/lib.rs", "crates/cagents-work-client/src/lib.rs", "crates/cagents-ui-terminal/src/lib.rs", "crates/cagents-git-watch/src/lib.rs", "crates/cagents-source-control/src/lib.rs", "crates/cagents-conversation-history/src/lib.rs", "crates/cagents-fixture-workspace/src/lib.rs", "crates/cagents-window-store/src/lib.rs", "crates/cagents-dictate/src/main.rs", "crates/cagents-browser/src/lib.rs", "crates/browser-import/src/lib.rs"):
            with self.subTest(member=member):
                original = (self.root / member).read_text()
                malformed = "fn   main( ) { }\n"
                self.write(member, malformed)
                checked = self.run_checker(env)
                self.assertNotEqual(checked.returncode, 0)
                self.assertIn(member, checked.stdout + checked.stderr)
                self.assertEqual((self.root / member).read_text(), malformed)
                self.write(member, original)

    def exercise_included_sources(self, env):
        self.write("Cargo.toml", """[workspace]
members = [".", "crates/cagents-cli", "crates/cagents-chat-host", "crates/cagents-terminal-host", "crates/cagents-terminal-client", "crates/cagents-work-client", "crates/cagents-git-watch", "crates/cagents-source-control", "crates/cagents-conversation-history", "crates/cagents-fixture-workspace", "crates/cagents-window-store", "crates/cagents-host", "crates/cagents-ui", "crates/cagents-ui-accounts", "crates/cagents-ui-composer", "crates/cagents-ui-kit", "crates/cagents-ui-terminal", "crates/cagents-ui-settings", "crates/cagents-ui-transcript", "crates/cagents-dictate", "crates/cagents-browser", "crates/browser-import"]
[package]
name = "cagents"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-cli/Cargo.toml", """[package]
name = "cagents-cli"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-cli/src/lib.rs", "pub fn cli() {}\n")
        self.write("crates/cagents-ui/Cargo.toml", """[package]
name = "cagents-ui"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-accounts/Cargo.toml", """[package]
name = "cagents-ui-accounts"
version = "0.1.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-accounts/src/lib.rs", "pub fn accounts() {}\n")
        self.write("crates/cagents-ui-composer/Cargo.toml", """[package]
name = "cagents-ui-composer"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-composer/src/lib.rs", "pub fn composer() {}\n")
        self.write("crates/cagents-ui-kit/Cargo.toml", """[package]
name = "cagents-ui-kit"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-settings/Cargo.toml", """[package]
name = "cagents-ui-settings"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-settings/src/lib.rs", "pub fn settings() {}\n")
        self.write("crates/cagents-ui-transcript/Cargo.toml", """[package]
name = "cagents-ui-transcript"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-transcript/src/lib.rs", "pub fn transcript() {}\n")
        self.write("crates/cagents-dictate/Cargo.toml", """[package]
name = "cagents-dictate"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-dictate/src/main.rs", "fn main() {}\n")
        self.write("crates/cagents-browser/Cargo.toml", """[package]
name = "cagents-browser"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-browser/src/lib.rs", "pub fn browser() {}\n")
        self.write("crates/browser-import/Cargo.toml", """[package]
name = "cagents-browser-import"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/browser-import/src/lib.rs", "pub fn import() {}\n")
        self.write("crates/cagents-ui-kit/src/lib.rs", "pub fn kit() {}\n")
        self.write("crates/cagents-host/Cargo.toml", """[package]
name = "cagents-host"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-host/src/lib.rs", "pub fn host() {}\n")
        self.write("crates/cagents-chat-host/Cargo.toml", """[package]
name = "cagents-chat-host"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-chat-host/src/lib.rs", "pub fn chat_host() {}\n")
        self.write("crates/cagents-terminal-host/Cargo.toml", """[package]
name = "cagents-terminal-host"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-terminal-host/src/lib.rs", "pub fn terminal_host() {}\n")
        self.write("crates/cagents-terminal-client/Cargo.toml", """[package]
name = "cagents-terminal-client"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-terminal-client/src/lib.rs", "pub fn terminal_client() {}\n")
        self.write("crates/cagents-work-client/Cargo.toml", """[package]
name = "cagents-work-client"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-work-client/src/lib.rs", "pub fn work_client() {}\n")
        self.write("crates/cagents-ui-terminal/Cargo.toml", """[package]
name = "cagents-ui-terminal"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-ui-terminal/src/lib.rs", "pub fn ui_terminal() {}\n")
        self.write("crates/cagents-git-watch/Cargo.toml", """[package]
name = "cagents-git-watch"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-git-watch/src/lib.rs", "pub fn git_watch() {}\n")
        self.write("crates/cagents-source-control/Cargo.toml", """[package]
name = "cagents-source-control"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-source-control/src/lib.rs", "pub fn source_control() {}\n")
        self.write("crates/cagents-conversation-history/Cargo.toml", """[package]
name = "cagents-conversation-history"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-conversation-history/src/lib.rs", "pub fn conversation_history() {}\n")
        self.write("crates/cagents-fixture-workspace/Cargo.toml", """[package]
name = "cagents-fixture-workspace"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-fixture-workspace/src/lib.rs", "pub fn fixture_workspace() {}\n")
        self.write("crates/cagents-window-store/Cargo.toml", """[package]
name = "cagents-window-store"
version = "0.0.0"
edition = "2024"
""")
        self.write("crates/cagents-window-store/src/lib.rs", "pub fn store() {}\n")
        self.write("src/lib.rs", 'include!("modules.rs");\n')
        self.write("crates/cagents-ui/src/lib.rs", 'include!("modules.rs");\n')
        self.write("src/modules.rs", '#[cfg(feature = "ui")]\nmod gated;\n')
        for relative in INCLUDED[1:]:
            self.write(relative, "fn included_fragment() {}\n")
        # Include fragments remain invisible even when encountered in a module
        # that rustfmt can traverse; direct checking must cover every one.
        self.write("src/gated.rs", """pub fn gated() {}
include!("terminal/worker/bounded_input_tests.rs");
include!("../tests/support/iced_tree.rs");
""")
        clean = self.run_checker(env)
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        for relative in ("src/gated.rs", *INCLUDED[1:]):
            with self.subTest(source=relative):
                path = self.root / relative
                original = path.read_text()
                path.write_text(original + "fn   malformed( ) { }\n")
                before = {path: path.read_bytes() for path in self.root.rglob("*.rs")}
                cargo = subprocess.run(
                    ["cargo", "fmt", "--check", "-p", "cagents", "-p", "cagents-cli", "-p", "cagents-chat-host", "-p", "cagents-terminal-host", "-p", "cagents-terminal-client", "-p", "cagents-work-client", "-p", "cagents-git-watch", "-p", "cagents-source-control", "-p", "cagents-conversation-history", "-p", "cagents-fixture-workspace", "-p", "cagents-window-store", "-p", "cagents-host", "-p", "cagents-ui", "-p", "cagents-ui-accounts", "-p", "cagents-ui-composer", "-p", "cagents-ui-kit", "-p", "cagents-ui-terminal", "-p", "cagents-ui-settings", "-p", "cagents-ui-transcript", "-p", "cagents-dictate", "-p", "cagents-browser", "-p", "cagents-browser-import"],
                    cwd=self.root, env=env,
                    capture_output=True, text=True, timeout=HANG_GUARD,
                )
                self.assertEqual(cargo.returncode, 0, cargo.stdout + cargo.stderr)
                checked = self.run_checker(env)
                self.assertNotEqual(checked.returncode, 0)
                self.assertIn(path.name, checked.stdout + checked.stderr)
                self.assertEqual(before, {path: path.read_bytes() for path in before})
                path.write_text(original)
                repaired = self.run_checker(env)
                self.assertEqual(repaired.returncode, 0, repaired.stdout + repaired.stderr)


if __name__ == "__main__":
    unittest.main()
