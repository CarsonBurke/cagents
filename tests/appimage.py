#!/usr/bin/env python3
"""Exercise AppRun against a disposable installed tree."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class AppImageLaunch(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-appimage-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.home = self.root / "home"
        self.data = self.root / "data with spaces"
        self.prefix = self.data / "cagents-install"
        self.appdir = self.root / "AppDir"
        self.home.mkdir()
        self.appdir.mkdir()
        shutil.copy2(ROOT / "packaging/appimage/AppRun", self.appdir / "AppRun")
        self.log = self.root / "calls"
        self.environment = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(self.home),
            "XDG_DATA_HOME": str(self.data),
            "CALLS": str(self.log),
            "APPDIR": str(self.appdir),
            "APPIMAGE": "/private/download/cagents.AppImage",
        }
        self.executable(
            self.appdir / "install.sh",
            '''#!/bin/sh
set -eu
printf 'stage %s from %s\n' "$2" "$7" >>"$CALLS"
printf '%s %s\n' install "${CAGENTS_FROM_MENU-unmarked}" >>"$CALLS.menu"
[ "$1" = --version ] && [ "$3" = --prefix ] && [ "$5" = --stage-only ] && [ "$6" = --appimage-current ]
[ -f "$CAGENTS_ARCHIVE" ] && [ -f "$CAGENTS_CHECKSUMS" ]
mkdir -p "$4/versions/$2/bin"
printf 'cagents install root\n' > "$4/.cagents-install-root"
ln -sfn "versions/$2" "$4/current"
cat > "$4/current/bin/cagents" <<'EOF'
#!/bin/sh
set -eu
[ -z "${APPDIR+x}" ] && [ -z "${APPIMAGE+x}" ] && [ -z "${CAGENTS_ARCHIVE+x}" ]
printf 'open installed %s\n' "$1" >>"$CALLS"
printf '%s %s\n' window "${CAGENTS_FROM_MENU-unmarked}" >>"$CALLS.menu"
EOF
chmod 0755 "$4/current/bin/cagents"
''',
        )

    @staticmethod
    def executable(path, contents):
        path.write_text(contents)
        path.chmod(0o755)

    def installed(self, version, *, stage_help="  --stage-only  Stage the update\n"):
        binary = self.prefix / "versions" / version / "bin/cagents"
        binary.parent.mkdir(parents=True)
        (self.prefix / ".cagents-install-root").write_text("cagents install root\n")
        (self.prefix / "current").symlink_to(f"versions/{version}")
        stage_exit = 2 if stage_help is None else 0
        self.executable(binary, f'''#!/bin/sh
if [ "$*" = 'record-deferred-install --help' ]; then
    printf '%s' '{stage_help or ""}'
    exit {stage_exit}
fi
printf 'open existing %s\\n' "$1" >>"$CALLS"
printf '%s %s\\n' window "${{CAGENTS_FROM_MENU-unmarked}}" >>"$CALLS.menu"
''')

    def prepared_by_the_service(self, version, folder, window=True):
        """An installation whose current is a version that Cagents prepared itself."""
        self.installed(version)
        tree = (self.prefix / "versions" / version).rename(self.prefix / "versions" / folder)
        (tree / ".cagents-files.json").write_text(json.dumps(
            {"schema": 1, "product": "cagents", "version": version, "files": []}, separators=(",", ":")))
        if window:
            self.executable(tree / "bin/cagents-ui", "#!/bin/sh\n")
        (self.prefix / "current").unlink()
        (self.prefix / "current").symlink_to(f"versions/{folder}")

    def prepare(self, version):
        (self.appdir / "VERSION").write_text(version + "\n")
        (self.appdir / f"cagents-{version}-x86_64-unknown-linux-gnu.tar.gz").touch()
        (self.appdir / "SHA256SUMS").touch()

    def launch(self, version, **streams):
        self.prepare(version)
        streams = {"stdout": subprocess.PIPE, "stderr": subprocess.PIPE} | streams
        return subprocess.run(
            [self.appdir / "AppRun"], env=self.environment, text=True, timeout=10, **streams,
        )

    def marks(self):
        """What the installer and each window learned of the menu, then forgets it."""
        record = Path(f"{self.log}.menu")
        lines = record.read_text().splitlines()
        record.unlink()
        return lines

    def launch_twice(self, version):
        self.prepare(version)
        launches = [
            subprocess.Popen([self.appdir / "AppRun"], env=self.environment,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            for _ in range(2)
        ]
        results = []
        for launch in launches:
            _, stderr = launch.communicate(timeout=20)
            results.append((launch.returncode, stderr))
        return results

    def test_first_and_equal_launch_install_once_and_open_installed_cli(self):
        for _ in range(2):
            result = self.launch("9.10.0")
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [
            "stage 9.10.0 from -", "open installed ui", "open installed ui",
        ])

    def test_only_windows_opened_without_a_terminal_take_the_shells_path(self):
        # A first install, the same version again, then a newer one.
        for version, desktop, terminal in (
            ("9.9.10", ["install unmarked", "window 1"], None),
            ("9.9.10", ["window 1"], ["window unmarked"]),
            ("9.10.0", ["window 1", "install unmarked"], None),
        ):
            with self.subTest(version=version, expected=desktop):
                result = self.launch(version, stdin=subprocess.DEVNULL)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.marks(), desktop)
            binary = self.prefix / "current/bin/cagents"
            text = binary.read_text()
            if "--stage-only" not in text:
                binary.write_text(text.replace(
                    "set -eu\n", "set -eu\n[ \"${2:-}\" != --help ] || { echo ' --stage-only '; exit; }\n", 1))
            if terminal is None:
                continue
            for stream in ("stdin", "stdout", "stderr"):
                with self.subTest(terminal=stream):
                    controller, device = os.openpty()
                    self.addCleanup(os.close, controller)
                    self.addCleanup(os.close, device)
                    streams = {"stdin": subprocess.DEVNULL} | {stream: device}
                    self.assertEqual(self.launch(version, **streams).returncode, 0)
                    self.assertEqual(self.marks(), terminal)

    def desktop(self, *tools):
        """A session without a terminal whose dialog tools record their words."""
        stubs = self.root / "stubs"
        stubs.mkdir()
        for tool in ("zenity", "kdialog", "notify-send", "gdbus"):
            shown = f"printf '{tool} %s\\n' \"$*\" >>\"$CALLS\"" if tool in tools else "exit 5"
            self.executable(stubs / tool, f"#!/bin/sh\n{shown}\n")
        self.environment |= {"PATH": f"{stubs}:/usr/bin:/bin", "WAYLAND_DISPLAY": "wayland-test"}

    def test_first_install_says_so_and_hides_the_words_for_an_update(self):
        self.desktop("notify-send")
        installer = self.appdir / "install.sh"
        self.executable(installer, installer.read_text() + "echo 'Staged; existing windows were preserved'\n")
        result = self.launch("9.10.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "Installing cagents 9.10.0. It opens when that's done.\n")
        calls = self.log.read_text().splitlines()
        self.assertTrue(calls[0].startswith("notify-send "), calls)
        self.assertIn("Installing cagents 9.10.0", calls[0])
        self.assertEqual(calls[1:], ["stage 9.10.0 from -", "open installed ui"])

    def test_a_failed_install_is_shown_where_nobody_sees_a_terminal(self):
        self.desktop("zenity", "notify-send")
        self.executable(
            self.appdir / "install.sh",
            "#!/bin/sh\necho 'cagents-install: archive extraction failed' >&2\n"
            "echo 'cagents: installer failed (exit status: 1)' >&2\nexit 1\n",
        )
        result = self.launch("9.10.0")
        self.assertEqual(result.returncode, 1)
        self.assertIn("cagents: installer failed (exit status: 1)\n", result.stderr)
        self.assertRegex(self.log.read_text(), "zenity --error .*--text=archive extraction failed\n")

    def test_a_folder_it_cannot_write_to_is_shown_too(self):
        self.desktop("zenity")
        self.root.joinpath("data with spaces").write_text("a file, not a folder")
        self.assertEqual(self.launch("9.10.0").returncode, 1)
        self.assertRegex(self.log.read_text(), "zenity --error .*cannot use the folder .*data with spaces")

    def test_a_file_system_without_locks_still_installs_and_updates(self):
        self.desktop()
        self.executable(self.root / "stubs/flock", "#!/bin/sh\nexit 65\n")
        for version in ("9.9.10", "9.10.0"):
            result = self.launch(version)
            self.assertEqual(result.returncode, 0, result.stderr)
            # The stub install leaves no review support, which real ones have.
            binary = self.prefix / "current/bin/cagents"
            binary.write_text(binary.read_text().replace(
                "set -eu\n", "set -eu\n[ \"${2:-}\" != --help ] || { echo ' --stage-only '; exit; }\n", 1))
        self.assertEqual(
            [line for line in self.log.read_text().splitlines() if line.startswith("stage")],
            ["stage 9.9.10 from -", "stage 9.10.0 from versions/9.9.10"],
        )

    def test_opening_an_update_twice_adds_it_once_and_reports_no_failure(self):
        self.desktop("zenity")
        self.installed("9.9.10")
        installer = self.appdir / "install.sh"
        self.executable(installer, installer.read_text().replace("mkdir -p", "sleep 1\nmkdir -p", 1))
        self.assertEqual([code for code, _ in self.launch_twice("9.10.0")], [0, 0])
        self.assertEqual(sorted(self.log.read_text().splitlines()), [
            "open existing ui", "open existing ui", "stage 9.10.0 from versions/9.9.10",
        ])

    def test_a_failure_without_a_dialog_becomes_a_notification(self):
        self.desktop("notify-send")
        self.installed("9.9.10")
        self.prefix.chmod(0o775)
        self.assertEqual(self.launch("9.10.0").returncode, 1)
        self.assertRegex(self.log.read_text(), "^notify-send .*not privately owned")

    def test_a_second_double_click_waits_and_opens_the_same_install(self):
        installer = self.appdir / "install.sh"
        self.executable(installer, installer.read_text().replace("mkdir -p", "sleep 1\nmkdir -p", 1))
        for code, stderr in self.launch_twice("9.10.0"):
            self.assertEqual(code, 0, stderr)
        self.assertEqual(self.log.read_text().splitlines(), [
            "stage 9.10.0 from -", "open installed ui", "open installed ui",
        ])

    def test_older_or_same_stable_version_only_opens_the_existing_ui(self):
        self.installed("9.10.0+local.abcd")
        for version in ("9.9.10", "9.10.0"):
            result = self.launch(version)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), ["open existing ui", "open existing ui"])

    def test_newer_launch_opens_previous_ui_then_stages_with_exact_source(self):
        self.installed("9.9.10")
        result = self.launch("9.10.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [
            "open existing ui", "stage 9.10.0 from versions/9.9.10",
        ])

    def test_a_version_cagents_prepared_itself_is_compared_by_its_version(self):
        folder = "9.10.0-0123456789ab"
        self.prepared_by_the_service("9.10.0", folder)
        for version in ("9.9.10", "9.10.0"):
            result = self.launch(version)
            self.assertEqual(result.returncode, 0, result.stderr)
        result = self.launch("9.10.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [
            "open existing ui", "open existing ui",
            "open existing ui", f"stage 9.10.1 from versions/{folder}",
        ])

    def test_an_installation_without_a_window_says_how_to_add_it(self):
        self.prepared_by_the_service("9.10.0", "9.10.0-0123456789ab-base", window=False)
        for version in ("9.10.0", "9.10.1"):
            result = self.launch(version)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("cagents 9.10.0 is installed here without its window", result.stderr)
        self.assertFalse(self.log.exists())

    def assert_staging_refused(self, result, installed):
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cold installation", result.stderr)
        self.assertIn("docs/installation.md#cold-installation-for-older-linux-installs", result.stderr)
        self.assertFalse(self.log.exists(), "the old UI or installer was called")
        self.assertEqual((self.prefix / "current").readlink(), Path("versions") / installed)
        self.assertFalse((self.prefix / "versions/0.2.6").exists())

    def test_newer_launch_refuses_to_stage_for_an_install_that_cannot_review(self):
        installed = "0.1.3+local.old"
        self.installed(installed, stage_help="Options:\n")
        self.assert_staging_refused(self.launch("0.2.6"), installed)

    def test_newer_launch_refuses_to_stage_when_the_legacy_cli_lacks_the_command(self):
        installed = "0.1.3"
        self.installed(installed, stage_help=None)
        self.assert_staging_refused(self.launch("0.2.6"), installed)

    def test_newer_launch_stages_for_an_early_local_build_with_staging_support(self):
        self.installed("0.1.3+local.staged")

        result = self.launch("0.2.6")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), [
            "open existing ui", "stage 0.2.6 from versions/0.1.3+local.staged",
        ])

    def test_foreign_current_link_is_rejected_without_launching_or_installing(self):
        self.installed("9.9.10")
        (self.prefix / "current").unlink()
        (self.prefix / "current").symlink_to(self.root)
        result = self.launch("9.10.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.log.exists())

    def test_shared_writable_install_root_is_rejected_before_launch(self):
        self.installed("9.9.10")
        self.prefix.chmod(0o775)
        result = self.launch("9.10.0")
        self.assertIn("not privately owned", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.log.exists())


if __name__ == "__main__":
    unittest.main()
