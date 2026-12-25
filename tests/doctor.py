#!/usr/bin/env python3
"""scripts/doctor names each missing prerequisite and changes nothing."""

import os
import runpy
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
LIBRARIES = ("dbus-1", "egl", "fontconfig", "freetype2", "gbm", "gl", "libudev",
             "openssl", "wayland-client", "xkbcommon")


class Doctor(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-doctor-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "scripts").mkdir()
        shutil.copy(ROOT / "scripts/doctor", self.root / "scripts/doctor")
        (self.root / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.93.0"\n')
        (self.root / "mise.toml").write_text('[tools]\nzig = "0.15.2"\n')
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "calls.log"
        self.offload(0, "fw16")
        for name, text in {
            "git": "git version 2.43.0",
            "rustc": "rustc 1.93.0 (abcdef 2026-01-01)",
            "cargo": "cargo 1.93.0 (abcdef 2026-01-01)",
            "rustfmt": "rustfmt 1.8.0-stable (abcdef 2026-01-01)",
            "zig": "0.15.2",
            "rustup": "rustup 1.28.2",
            "ssh": "",
            "niri-harness": "",
            "bwrap": "",
        }.items():
            self.tool(name, f"echo '{text}'")
        for name in ("cc", "c++", "clang", "cmake", "ninja"):
            self.tool(name, "")
        self.tool("pkg-config", "exit 0")

    def tool(self, name, body):
        path = self.bin / name
        path.write_text(f'#!/bin/sh\necho "{name} $* auto=${{RUSTUP_AUTO_INSTALL-}}" >> "{self.log}"\n{body}\n')
        path.chmod(0o755)

    def offload(self, status, output=""):
        path = self.root / "scripts/cargo-offload"
        path.write_text(f"#!/bin/sh\nprintf '%s' '{output}'\nexit {status}\n")
        path.chmod(0o755)

    def doctor(self, *arguments, environment=None):
        # Only the fixture's tools: the doctor and the stubs name their interpreters absolutely.
        env = {"PATH": str(self.bin), "HOME": str(self.root), "WAYLAND_DISPLAY": "wayland-0"}
        env.update(environment or {})
        return subprocess.run([str(self.root / "scripts/doctor"), *arguments], cwd=self.root, env=env,
                              capture_output=True, text=True, timeout=60)

    def calls(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def test_a_ready_checkout_with_a_reachable_build_host_passes(self):
        result = self.doctor()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("ok   build host: fw16 answers over SSH", result.stdout)
        self.assertIn("ok   niri-harness: found", result.stdout)
        self.assertIn("ssh -o BatchMode=yes -o ConnectTimeout=10 fw16 true auto=", self.calls())
        # Rust is asked without permission to download a toolchain.
        self.assertTrue(any(call.startswith("rustc --version auto=0") for call in self.calls()))
        # With a remote build host, no native build library is required here.
        self.assertFalse(any(call.startswith("pkg-config") for call in self.calls()))

    def test_a_python_too_old_for_the_doctor_is_named(self):
        # Beside the doctor, so it is found first: Python 3.10, which has no tomllib.
        (self.root / "scripts/tomllib.py").write_text(
            "import sys\nsys.version_info = (3, 10, 12)\nraise ModuleNotFoundError(\"No module named 'tomllib'\")\n")
        result = self.doctor()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("FAIL Python: 3.10 is older than 3.11", result.stdout)
        self.assertIn("build host:", result.stdout)

    def test_an_unreachable_build_host_fails_with_the_way_out(self):
        self.tool("ssh", "exit 255")
        result = self.doctor()
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL build host: fw16 does not answer over SSH", result.stdout)
        self.assertIn("CAGENTS_BUILD_REMOTE=local", result.stdout)

    def test_a_loopback_build_host_needs_no_ssh(self):
        self.offload(0, "fw16\tloopback")
        result = self.doctor()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("fw16, through its own build slots", result.stdout)
        self.assertFalse(any(call.startswith("ssh") for call in self.calls()))

    def test_building_here_requires_the_native_libraries_and_names_the_missing_ones(self):
        self.offload(75)
        self.tool("pkg-config", 'case "$2" in gbm|xkbcommon) exit 1 ;; esac')
        (self.bin / "ninja").unlink()
        result = self.doctor()
        self.assertEqual(result.returncode, 1)
        self.assertIn("ok   build host: Rust compiles on this host", result.stdout)
        self.assertIn("FAIL build tools: missing ninja", result.stdout)
        self.assertIn("FAIL build libraries: pkg-config cannot find gbm, xkbcommon", result.stdout)
        self.assertEqual(sorted(call.split()[2] for call in self.calls() if call.startswith("pkg-config")),
                         sorted(LIBRARIES))

    def test_an_undecidable_build_host_fails(self):
        self.offload(2)
        result = self.doctor()
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL build host: cannot tell where Rust compiles", result.stdout)

    def test_wrong_or_missing_toolchains_fail(self):
        cases = {
            "rustc": ("echo 'rustc 1.94.0 (x 2026-03-01)'", "FAIL rust: 1.93.0 from rust-toolchain.toml"),
            "rustfmt": ("exit 1", "FAIL rust: 1.93.0 has no rustfmt"),
            "zig": ("echo 0.14.1", "FAIL zig: 0.14.1 does not match the mise.toml pin 0.15.2"),
            "git": ("echo 'git version 2.34.1'", "FAIL git: 2.34.1 is older than 2.36"),
        }
        for name, (body, message) in cases.items():
            with self.subTest(tool=name):
                original = (self.bin / name).read_text()
                self.tool(name, body)
                result = self.doctor()
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stdout)
                (self.bin / name).write_text(original)

    def test_an_explicit_zig_is_the_one_checked(self):
        explicit = self.root / "zig-explicit"
        explicit.write_text("#!/bin/sh\necho 0.15.2\n")
        explicit.chmod(0o755)
        (self.bin / "zig").unlink()
        result = self.doctor(environment={"CAGENTS_ZIG": str(explicit)})
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("ok   zig: 0.15.2", result.stdout)
        result = self.doctor(environment={"CAGENTS_ZIG": str(self.root / "missing")})
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL zig: CAGENTS_ZIG=", result.stdout)

    def test_a_missing_tool_is_named_rather_than_raised(self):
        for name, message in (("zig", "FAIL zig: not found"), ("rustup", "FAIL rust: rustup not found"),
                              ("git", "FAIL git: not found")):
            with self.subTest(tool=name):
                original = (self.bin / name).read_text()
                (self.bin / name).unlink()
                result = self.doctor()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(message, result.stdout)
                self.assertNotIn("Traceback", result.stderr)
                self.tool(name, "")
                (self.bin / name).write_text(original)

    def test_optional_prerequisites_only_warn(self):
        (self.bin / "niri-harness").unlink()
        (self.bin / "bwrap").unlink()
        result = self.doctor(environment={"WAYLAND_DISPLAY": ""})
        self.assertEqual(result.returncode, 0, result.stdout)
        for line in ("warn wayland:", "warn niri-harness: not found", "warn bwrap: not found"):
            self.assertIn(line, result.stdout)

    def test_an_outdated_niri_harness_is_named(self):
        self.tool("niri-harness", 'case "$1" in start) exit 2 ;; esac')
        result = self.doctor()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("warn niri-harness: found, but too old for --instance", result.stdout)

    def test_the_build_host_check_can_be_skipped(self):
        self.offload(2)
        result = self.doctor("--no-build-host")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("build host", result.stdout)


class CodexWatcher(unittest.TestCase):
    def test_a_file_at_the_system_directory_still_warns(self):
        doctor = runpy.run_path(str(ROOT / "scripts/doctor"))
        with tempfile.TemporaryDirectory(prefix="cagents-codex-doctor-") as temporary:
            path = Path(temporary) / "codex"
            path.write_text("existing configuration")
            report = mock.Mock()
            with mock.patch("sys.platform", "linux"), mock.patch("shutil.which", return_value="/usr/bin/codex"):
                doctor["check_codex_watcher"](report, path)
            report.warn.assert_called_once()
            name, detail = report.warn.call_args.args
            self.assertEqual(name, "codex")
            self.assertIn(f"{path} must be a directory", detail)
            report.fail.assert_not_called()
            self.assertEqual(path.read_text(), "existing configuration")

    def test_a_missing_system_directory_warns_only_with_codex_on_linux(self):
        doctor = runpy.run_path(str(ROOT / "scripts/doctor"))
        with tempfile.TemporaryDirectory(prefix="cagents-codex-doctor-") as temporary:
            directory = Path(temporary) / "codex"
            for platform, executable, exists, warning in (
                ("linux", "/usr/bin/codex", False, True),
                ("linux", None, False, False),
                ("darwin", "/usr/bin/codex", False, False),
                ("linux", "/usr/bin/codex", True, False),
            ):
                with self.subTest(platform=platform, executable=executable, exists=exists):
                    if exists:
                        directory.mkdir()
                    report = mock.Mock()
                    with mock.patch("sys.platform", platform), mock.patch("shutil.which", return_value=executable):
                        doctor["check_codex_watcher"](report, directory)
                    if warning:
                        report.warn.assert_called_once()
                        name, detail = report.warn.call_args.args
                        self.assertEqual(name, "codex")
                        self.assertIn(str(directory), detail)
                        self.assertIn("docs/performance.md#idle-codex-app-servers", detail)
                    else:
                        report.warn.assert_not_called()
                    report.fail.assert_not_called()
                    self.assertEqual(directory.exists(), exists)


class PrebuildStatus(unittest.TestCase):
    def test_doctor_warns_when_compiled_prebuild_or_latest_prebuild_failed(self):
        doctor = runpy.run_path(str(ROOT / "scripts/doctor"))
        with tempfile.TemporaryDirectory(prefix="cagents-prebuild-doctor-") as temporary:
            root = Path(temporary)
            store = root / "prebuilt"
            sentinel = root / "sentinel"
            # Absent store stays silent.
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_not_called()
            report.ok.assert_not_called()

            (store / "failures").mkdir(parents=True)
            (store / "bundles").mkdir(parents=True)
            sentinel.mkdir(parents=True)
            sha = "a" * 40
            (sentinel / "state.json").write_text(f'{{"compiled": "{sha}"}}\n')
            (store / "failures" / f"{sha}.json").write_text(
                f'{{"sha": "{sha}", "status": "build-release-linux exited with status 1", '
                f'"failed_at": 200, "log_tail": "build-release-linux: cache marker does not match"}}\n'
            )
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_called_once()
            name, detail = report.warn.call_args.args
            self.assertEqual(name, "prebuild")
            self.assertIn(sha[:12], detail)
            self.assertIn("cache marker does not match", detail)
            report.fail.assert_not_called()

            # Once a newer bundle exists for the compiled commit, it reports ok.
            bundle_dir = store / "bundles" / sha
            bundle_dir.mkdir()
            (bundle_dir / "bundle.json").write_text(
                f'{{"sha": "{sha}", "version": "0.2.15", "built_at": 300}}\n'
            )
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_not_called()
            report.ok.assert_called_once()
            self.assertEqual(report.ok.call_args.args[0], "prebuild")
            self.assertIn("0.2.15", report.ok.call_args.args[1])

            # An unrelated newer manual-request failure does not warn when compiled is bundled.
            other_sha = "b" * 40
            (store / "failures" / f"{other_sha}.json").write_text(
                f'{{"sha": "{other_sha}", "status": "build failed", "failed_at": 400}}\n'
            )
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_not_called()
            report.ok.assert_called_once()

    def test_prebuild_check_handles_malformed_json_dotfiles_symlinks_nan_and_empty_status(self):
        doctor = runpy.run_path(str(ROOT / "scripts/doctor"))
        self.assertEqual(doctor["failure_summary"]({"status": "", "log_tail": "detail line\n"}), "detail line")
        with tempfile.TemporaryDirectory(prefix="cagents-prebuild-doctor-edge-") as temporary:
            root = Path(temporary)
            store = root / "prebuilt"
            sentinel = root / "sentinel"
            (store / "failures").mkdir(parents=True)
            (store / "bundles").mkdir(parents=True)
            sentinel.mkdir(parents=True)

            # Non-dict state.json and empty dirs do not crash or warn.
            (sentinel / "state.json").write_text("[1, 2, 3]\n")
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_not_called()
            report.ok.assert_not_called()

            # Dotfile .partial bundle and NaN failed_at are ignored.
            sha = "c" * 40
            partial = store / "bundles" / f".{sha}.partial"
            partial.mkdir()
            (partial / "bundle.json").write_text(f'{{"sha": "{sha}", "version": "0.2.15", "built_at": 999}}\n')
            (store / "failures" / f"{sha}.json").write_text(
                f'{{"sha": "{sha}", "status": "err", "failed_at": NaN}}\n'
            )
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_not_called()
            report.ok.assert_not_called()

            # Real failure newer than no valid bundles warns (dotfile .partial did not mask it).
            (store / "failures" / f"{sha}.json").write_text(
                f'{{"sha": "{sha}", "status": "", "failed_at": 100, "log_tail": "cache mismatch"}}\n'
            )
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_called_once()
            self.assertIn("cache mismatch", report.warn.call_args.args[1])

            # Symlinked failure and symlinked bundle are ignored safely.
            outside = root / "outside.json"
            outside.write_text(f'{{"sha": "{sha}", "version": "0.2.15", "built_at": 500}}\n')
            (store / "bundles" / sha).mkdir()
            (store / "bundles" / sha / "bundle.json").symlink_to(outside)
            report = mock.Mock()
            doctor["check_prebuild"](report, store, sentinel)
            report.warn.assert_called_once()


if __name__ == "__main__":
    unittest.main(verbosity=2)
