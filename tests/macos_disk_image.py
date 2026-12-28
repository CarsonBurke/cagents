"""Verify the macOS disk-image packaging and launcher contract on Linux."""

import hashlib
import json
import os
import plistlib
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
VERSION = "9.9.9"
ARCHIVE = f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz"
IMAGE = f"Cagents-{VERSION}-arm64.dmg"
ALIAS = "Cagents-arm64.dmg"
APP = "Cagents.app"
LAUNCHER = "Contents/MacOS/Cagents"
RESOURCES = "Contents/Resources"


def executable(path, body, interpreter="/bin/sh"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!{interpreter}\n{body}\n")
    path.chmod(0o755)


def checksum(path):
    return f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"


@unittest.skipUnless(sys.platform == "linux", "requires Linux stand-ins for Darwin tooling")
class MacosDiskImage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory(prefix="cagents-disk-image-", dir="/var/tmp")
        cls.addClassCleanup(directory.cleanup)
        root = Path(directory.name)
        cls.dist = root / "dist"
        cls.image = root / "image"
        tools = root / "tools"
        header = tools / "mach-o/dyld.h"
        header.parent.mkdir(parents=True)
        header.write_text('''
#include <stdint.h>
#include <unistd.h>
static int _NSGetExecutablePath(char *path, uint32_t *size)
{
    ssize_t result = readlink("/proc/self/exe", path, *size);
    if (result < 0 || (uint32_t)result >= *size) return -1;
    path[result] = '\\0';
    return 0;
}
''')
        executable(tools / "cc",
                   'shift 5; exec /usr/bin/cc -O2 -Wall -Wextra -Werror -I"${0%/*}" "$@"')
        executable(tools / "uname", 'case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; *) exit 1 ;; esac')
        executable(tools / "date", 'exec /usr/bin/date -u -d "@$3" "$4"')
        executable(tools / "otool", '''case "$*" in
    "-arch arm64 -l $TMPDIR/native/libghostty-vt.a")
        printf '%s\n' 'Load command 0' '      cmd LC_BUILD_VERSION' '    minos 13.0'
        printf '%s\n' 'Load command 1' '      cmd LC_BUILD_VERSION' "    minos $FIXTURE_GHOSTTY_MINIMUM"
        ;;
    "-arch arm64 -l "*)
        printf '%s\n' 'Load command 0' '      cmd LC_BUILD_VERSION' "    minos ${FIXTURE_BINARY_MINIMUM:-13.0}"
        ;;
    "-l "*) echo "sectname __info_plist" ;;
    *) exit 1 ;;
esac''')
        executable(tools / "cargo", '''
import json
import os
from pathlib import Path
import sys

assert os.environ["MACOSX_DEPLOYMENT_TARGET"] == "13.0"
root = Path(os.environ["TMPDIR"])
name = sys.argv[sys.argv.index("--bin") + 1]
if "--timings" in sys.argv:
    if "--" in sys.argv:
        assert sys.argv.index("--timings") < sys.argv.index("--"), sys.argv
    if "--target-dir" in sys.argv:
        target_dir = Path(sys.argv[sys.argv.index("--target-dir") + 1])
    else:
        target_dir = Path(os.environ.get("CARGO_TARGET_DIR", Path.cwd() / "target"))
    timings = target_dir / "cargo-timings"
    timings.mkdir(parents=True, exist_ok=True)
    (timings / "cargo-timing.html").write_text(f"<html>{name}</html>\\n")
if name == "cagentsd":
    print(json.dumps({"reason": "build-script-executed", "linked_libs": ["static=ghostty-vt"],
                      "linked_paths": [f"native={root / 'native'}"]}))
print(json.dumps({"reason": "compiler-artifact", "target": {"name": name, "kind": ["bin"]},
                  "executable": str(root / "bin" / name)}))
''', "/usr/bin/python3")
        (root / "native").mkdir()
        (root / "native/libghostty-vt.a").touch()
        executable(tools / "plutil", "exit 0")
        executable(tools / "shasum", '''set -eu
[ "$1" = -a ] && [ "$2" = 256 ] || exit 2
shift 2
exec /usr/bin/sha256sum -- "$@"''')
        executable(tools / "codesign", '''set -eu
for path do :; done
[ -e "$path" ]
case $1 in
    --force) if [ -d "$path" ]; then
        mkdir -p "$path/Contents/_CodeSignature"
        echo fixture > "$path/Contents/_CodeSignature/CodeResources"
    fi
    case $path in *.dmg) printf '\\n%s\\n' 'fixture image signature' >> "$path" ;; esac ;;
    --verify)
    [ ! -d "$path" ] || [ -f "$path/Contents/_CodeSignature/CodeResources" ]
    case $path in *.dmg) [ "$(tail -n 1 "$path")" = 'fixture image signature' ] ;; esac ;;
    *) exit 1 ;;
esac''')
        executable(tools / "tar", '''
import os, sys
args = iter(sys.argv[1:])
forward = []
for arg in args:
    if arg in ("--no-xattrs", "--no-acls", "--no-fflags", "--no-mac-metadata"):
        continue
    if arg in ("--uname", "--gname"):
        next(args)
    elif arg in ("--uid", "--gid"):
        forward.extend(("--owner" if arg == "--uid" else "--group", next(args)))
    else:
        forward.append(arg)
os.execv("/usr/bin/tar", ("tar", *forward))
''', "/usr/bin/python3")
        executable(tools / "hdiutil", '''set -eu
[ "$1" = create ] && [ "$2" = -srcfolder ] && [ "$4" = -volname ] && [ "$5" = Cagents ]
[ "$6" = -size ] && [ "$8" = -format ] && [ "$9" = UDZO ]
size=${7%k}
case $size in ''|*[!0-9]*) exit 1 ;; esac
[ "$size" -ge $(( $(du -sk "$3" | cut -f1) + 65536 )) ]
if [ -n "${FIXTURE_HDIUTIL_FAILURES:-}" ]; then
    [ ! -e "${10}" ] || { echo 'hdiutil: create failed - File exists' >&2; exit 1; }
    echo create >> "$FIXTURE_HDIUTIL_CALLS"
    if [ "$(wc -l < "$FIXTURE_HDIUTIL_CALLS")" -le "$FIXTURE_HDIUTIL_FAILURES" ]; then
        echo partial > "${10}"
        echo "hdiutil: create failed - $FIXTURE_HDIUTIL_ERROR" >&2
        exit 1
    fi
fi
cp -R "$3" "$FIXTURE_IMAGE"
/usr/bin/tar -cf "${10}" -C "$3" .
''')
        executable(tools / "sleep", 'echo "sleep $1" >> "$FIXTURE_SLEEPS"')
        for name in ("cagents", "cagents-ui", "cagentsd", "cagents-dictate"):
            executable(root / "bin" / name, f'''case "$*" in
    --version) echo "{name} {VERSION}" ;;
    "daemon protocol-version") echo 9 ;;
    *) exit 1 ;;
esac''')
        cls.package_env = {"PATH": f"{tools}:{os.defpath}", "VERSION": VERSION, "CAGENTS_SKIP_STRIP": "1",
                           "HOME": str(root), "TMPDIR": str(root), "FIXTURE_IMAGE": str(cls.image),
                           "SHERPA_ONNX_LIB_DIR": str(root), "FIXTURE_BINARY_MINIMUM": "13.0"}
        result = cls.package(cls.dist, "--prebuilt", str(root / "bin"), "--dmg")
        if result.returncode:
            raise AssertionError(result.stdout + result.stderr)

    @classmethod
    def package(cls, dist, *args, **env):
        return subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--output", str(dist), "--no-smoke", *args],
            env=cls.package_env | env, text=True, capture_output=True, timeout=30,
        )

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-first-launch-it's-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.home = Path(directory.name)
        self.prefix = self.home / "Library/Application Support/cagents-install"
        self.app = self.home / "Applications" / APP
        self.app.parent.mkdir()
        shutil.copytree(self.image / APP, self.app)
        self.resources = self.app / RESOURCES
        self.installer = self.resources / "install-macos.sh"
        self.launched = self.home / "installed"
        self.environment = {"HOME": str(self.home), "PATH": os.defpath}

    def simulate_install(self):
        launcher = self.prefix / APP / LAUNCHER
        ui = self.prefix / "current/bin/cagents-ui"
        executable(ui, 'printf "%s\\n" "$@"')
        # The archive contains the normal launcher, compiled without the DMG flavor.
        launcher.parent.mkdir(parents=True)
        with tarfile.open(self.dist / ARCHIVE) as archive:
            launcher.write_bytes(archive.extractfile(f"cagents-{VERSION}/{APP}/{LAUNCHER}").read())
        launcher.chmod(0o755)
        (self.prefix / ".cagents-install-root").write_text("cagents install root\n")
        (self.prefix / ".previous").touch()

    def set_installer(self, body):
        executable(self.installer, body)
        (self.resources / "SHA256SUMS-macos").write_text(
            checksum(self.resources / ARCHIVE) + checksum(self.installer)
        )

    def run_app(self, *args):
        return subprocess.run([str(self.app / LAUNCHER), *args], env=self.environment,
                              cwd=self.home, text=True, capture_output=True, timeout=30)

    def select_installed(self, version, cli="exit 1", folder=None):
        """An installation whose current selects versions/VERSION, as the installers make it,
        or the other FOLDER in which Cagents prepared that version itself."""
        self.simulate_install()
        (self.prefix / "versions").mkdir()
        tree = (self.prefix / "current").rename(self.prefix / "versions" / (folder or version))
        (self.prefix / "current").symlink_to(f"versions/{tree.name}")
        if folder:
            (tree / ".cagents-files.json").write_text(json.dumps(
                {"schema": 1, "product": "cagents", "version": version, "files": []}, separators=(",", ":")))
        executable(tree / "bin/cagents", cli)
        self.set_installer('touch "$HOME/installed"; exit 1')

    def desktop(self, session="Aqua", answer="", opens=True, window=False):
        """Stand-ins for launchctl, osascript, open and pgrep, which record what they were asked."""
        tools = self.home / "desktop"
        self.alerts = tools / "alerts"
        self.opened = tools / "opened"
        self.opens = tools / "opens"
        executable(tools / "launchctl", f'[ "$1" = managername ] && echo {session}')
        executable(tools / "osascript", f"""
import json, sys
arguments = sys.argv[1:]
while arguments[:1] == ["-e"]:
    arguments = arguments[2:]
with open({str(self.alerts)!r}, "a") as alerts:
    alerts.write(json.dumps(arguments) + "\\n")
print({answer!r})
""", "/usr/bin/python3")
        executable(tools / "open", f"""set -eu
printf '%s\\n' "$1" >> "$OPENS"
case $1 in *.command) cp "$1" "$OPENED" ;; esac
{"exit 0" if opens else "exit 1"}""")
        self.windows = tools / "windows"
        executable(tools / "pgrep", f'''[ "$1 $3" = "-U -f" ] || exit 2
printf '%s' "$4" > {str(self.windows)!r}
exit {0 if window else 1}''')
        self.environment.update(CAGENTS_TEST_DESKTOP_TOOLS=str(tools), TMPDIR=str(self.home),
                                OPENS=str(self.opens), OPENED=str(self.opened))

    def recorded_alerts(self):
        if not self.alerts.exists():
            return []
        return [json.loads(line) for line in self.alerts.read_text().splitlines()]

    def run_command(self):
        """Runs the Terminal command the update opened, as Terminal would."""
        self.opens.unlink()
        [directory] = self.home.glob("cagents-update.*")
        command = directory / "Update cagents.command"
        result = subprocess.run(["/bin/sh", str(command)], env=self.environment, cwd=self.home,
                                text=True, capture_output=True, timeout=30)
        self.assertFalse(directory.exists())
        return result

    def reset_installation(self):
        shutil.rmtree(self.prefix)
        shutil.rmtree(self.home / "desktop")

    def package_image(self, failures, error):
        """Packages with an hdiutil that fails FAILURES times first; gives the result, tries and pauses."""
        calls, sleeps = self.home / "hdiutil", self.home / "sleeps"
        result = self.package(
            self.home / "dist", "--prebuilt", str(self.dist.parent / "bin"), "--dmg",
            FIXTURE_IMAGE=str(self.home / "image"), FIXTURE_HDIUTIL_FAILURES=str(failures),
            FIXTURE_HDIUTIL_ERROR=error, FIXTURE_HDIUTIL_CALLS=str(calls), FIXTURE_SLEEPS=str(sleeps))
        pauses = sleeps.read_text().splitlines() if sleeps.exists() else []
        return result, len(calls.read_text().splitlines()), pauses

    def test_a_busy_volume_is_asked_for_again(self):
        result, tries, pauses = self.package_image(2, "Resource busy")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((tries, pauses), (3, ["sleep 10"] * 2))
        self.assertEqual(result.stderr.count("Resource busy"), 2)
        self.assertTrue((self.home / "dist" / IMAGE).is_file())

    def test_a_volume_that_stays_busy_fails(self):
        result, tries, pauses = self.package_image(9, "Resource busy")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((tries, len(pauses)), (5, 4))
        self.assertIn("could not create the disk image", result.stderr)
        self.assertFalse((self.home / "dist" / IMAGE).exists())

    def test_another_disk_image_failure_is_not_repeated(self):
        result, tries, pauses = self.package_image(1, "No space left on device")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((tries, pauses), (1, []))
        self.assertIn("No space left on device", result.stderr)

    def test_equal_bundled_release_opens_without_a_notice(self):
        self.select_installed(f"{VERSION}+local.build")
        self.desktop()
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--version\n")
        self.assertEqual(result.stderr, "")
        self.assertEqual(self.recorded_alerts(), [])
        self.assertFalse(self.launched.exists())

    def test_newer_bundled_release_offers_the_update_and_can_open_the_installed_one(self):
        for answer in ("Open 9.9.8", ""):  # chosen, or the alert timed out
            with self.subTest(answer=answer):
                self.select_installed("9.9.8")
                self.desktop(answer=answer)
                result = self.run_app("--version")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, "--version\n")
                [alert] = self.recorded_alerts()
                self.assertEqual(alert[0], f"Update cagents to {VERSION}?")
                self.assertIn(f"cagents 9.9.8 is installed. This copy of Cagents contains {VERSION}.", alert[1])
                self.assertIn(f"The update downloads cagents {VERSION}", alert[1])
                self.assertEqual(alert[2:], ["Open 9.9.8", f"Update to {VERSION}"])
                self.assertFalse(self.opens.exists())
                self.assertFalse(self.launched.exists())
                self.reset_installation()

    def test_update_runs_the_installed_updater_in_terminal_then_opens_the_new_release(self):
        record = 'printf "%s\\n" "$*" > "$HOME/upgrade"'
        self.select_installed("9.9.8+preview.1", cli=f"{record}; exit 0")
        self.desktop(answer=f"Update to {VERSION}")
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        # No window opens on the old release while its update is under review.
        self.assertEqual(result.stdout, "")
        self.assertFalse(self.launched.exists())
        self.assertNotIn("--yes", self.opened.read_text())
        command = self.run_command()
        self.assertEqual(command.returncode, 0, command.stderr)
        self.assertIn(f"Updating cagents 9.9.8+preview.1 to {VERSION}.", command.stdout)
        self.assertEqual((self.home / "upgrade").read_text(), f"daemon upgrade --version {VERSION}\n")
        self.assertEqual(self.opens.read_text(), f"{self.app}\n")
        # Only a window of this installation's releases keeps Cagents from opening.
        # The launcher runs a window from its real path.
        windows, prefix = re.compile(self.windows.read_text()), self.prefix.resolve()
        self.assertTrue(windows.search(f"{prefix}/versions/{VERSION}/bin/cagents-ui --window main"))
        self.assertTrue(windows.search(f"{prefix}/versions/9.9.8/bin/cagents-ui"))
        self.assertFalse(windows.search(f"{prefix}/versions/{VERSION}/bin/cagentsd"))
        self.assertFalse(windows.search(f"{self.home}/src/target/dev-runtime/cagents-ui"))

    def test_update_that_reopened_its_windows_opens_no_other(self):
        self.select_installed("9.9.8", cli="exit 0")
        self.desktop(answer=f"Update to {VERSION}", window=True)
        self.run_app()
        command = self.run_command()
        self.assertEqual(command.returncode, 0, command.stderr)
        self.assertFalse(self.opens.exists())

    def test_update_that_does_not_finish_says_the_installed_release_remains(self):
        self.select_installed("9.9.8", cli="exit 1")
        self.desktop(answer=f"Update to {VERSION}")
        self.run_app()
        command = self.run_command()
        self.assertEqual(command.returncode, 1)
        self.assertIn("The update did not finish, and cagents 9.9.8 is still installed.", command.stdout)
        self.assertFalse(self.opens.exists())

    def test_update_that_selected_the_release_but_reported_a_problem_says_so(self):
        self.select_installed("9.9.8", cli=f'ln -sfn versions/{VERSION} "$HOME/Library/Application Support/cagents-install/current"; exit 1')
        self.desktop(answer=f"Update to {VERSION}")
        self.run_app()
        command = self.run_command()
        self.assertEqual(command.returncode, 1)
        self.assertIn(f"cagents {VERSION} is installed, but the update reported a problem above.", command.stdout)
        self.assertNotIn("still installed", command.stdout)

    def test_a_version_cagents_prepared_itself_is_known_by_its_version(self):
        folder = "9.9.8-0123456789ab"
        self.select_installed("9.9.8", cli="exit 1", folder=folder)
        self.desktop(answer=f"Update to {VERSION}")
        self.run_app()
        [alert] = self.recorded_alerts()
        self.assertIn(f"cagents 9.9.8 is installed. This copy of Cagents contains {VERSION}.", alert[1])
        command = self.run_command()
        self.assertIn(f"Updating cagents 9.9.8 to {VERSION}.", command.stdout)
        self.assertIn("The update did not finish, and cagents 9.9.8 is still installed.", command.stdout)

        # The update selected a version prepared before, and reported a problem.
        self.run_app()
        (self.prefix / "current").unlink()
        (self.prefix / "current").symlink_to(f"versions/{VERSION}-ba9876543210")
        command = self.run_command()
        self.assertIn(f"cagents {VERSION} is installed, but the update reported a problem above.", command.stdout)
        self.reset_installation()

        self.select_installed(VERSION, folder=f"{VERSION}-0123456789ab")
        self.desktop()
        result = self.run_app("--version")
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "--version\n", ""))
        self.assertEqual(self.recorded_alerts(), [])

    def test_release_that_cannot_update_itself_runs_this_apps_installer(self):
        self.select_installed("0.2.4+preview.1")
        self.set_installer('''set -eu
printf '%s\\n' "$*" "$CAGENTS_ARCHIVE" "$CAGENTS_CHECKSUMS" > "$HOME/installed"''')
        self.desktop(answer=f"Update to {VERSION}")
        result = self.run_app()
        self.assertEqual(result.returncode, 0, result.stderr)
        [alert] = self.recorded_alerts()
        self.assertIn("cagents 0.2.4+preview.1 cannot update itself, so this app's installer runs", alert[1])
        command = self.run_command()
        self.assertEqual(command.returncode, 0, command.stderr)
        self.assertEqual(self.launched.read_text().splitlines(), [
            f"--version {VERSION} --prefix {self.prefix}",
            str(self.resources / ARCHIVE), str(self.resources / "SHA256SUMS-macos"),
        ])
        self.assertEqual(self.opens.read_text(), f"{self.app}\n")

    def test_installer_route_stops_the_running_daemon_first(self):
        running = '[ "$*" = "--no-start daemon status --json" ] && echo \'{"data":{"running": true,"daemon_present":true}}\' && exit 0'
        for stops in (True, False):
            with self.subTest(stops=stops):
                stop = f'[ "$*" = "--no-start daemon stop --require-empty" ] && echo stopped >> "$HOME/stops" && exit {0 if stops else 1}'
                self.select_installed("0.2.4", cli=f"{running}\n{stop}\nexit 2")
                self.set_installer('touch "$HOME/installed"')
                self.desktop(answer=f"Update to {VERSION}")
                self.run_app()
                command = self.run_command()
                self.assertEqual((self.home / "stops").read_text(), "stopped\n")
                self.assertIn("Stopping the cagents background service.", command.stdout)
                self.assertEqual(self.launched.exists(), stops)
                if stops:
                    self.assertEqual(command.returncode, 0, command.stderr)
                else:
                    self.assertEqual(command.returncode, 1)
                    self.assertIn("The background service is still running, so nothing was changed.", command.stdout)
                    self.assertIn("open Cagents again; it runs the installer for you.", command.stdout)
                    self.assertFalse(self.opens.exists())
                self.launched.unlink(missing_ok=True)
                (self.home / "stops").unlink()
                self.reset_installation()

    def test_changed_installer_is_not_offered_to_a_release_that_cannot_update_itself(self):
        self.select_installed("0.2.4")
        executable(self.installer, 'touch "$HOME/installed"')
        self.desktop(answer=f"Update to {VERSION}")
        result = self.run_app("--version")
        self.assertEqual(result.stdout, "--version\n")
        offer, explanation = self.recorded_alerts()
        self.assertIn("The installer in this copy of Cagents is incomplete or changed.", explanation[1])
        self.assertIn(f"curl -fsSL https://github.com/CarsonBurke/cagents/releases/download/v{VERSION}/", explanation[1])
        cli = str((self.prefix / "versions/0.2.4/bin/cagents").resolve()).replace("'", "'\\''")
        self.assertIn(f"'{cli}' --no-start daemon stop --require-empty\n", explanation[1])
        self.assertFalse(self.opens.exists())
        self.assertEqual(list(self.home.glob("cagents-update.*")), [])

    def test_update_that_cannot_start_says_why_and_opens_the_installed_release(self):
        self.select_installed("9.9.8")
        self.desktop(answer=f"Update to {VERSION}", opens=False)
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--version\n")
        offer, explanation = self.recorded_alerts()
        self.assertEqual(explanation[0], f"Cagents cannot update to {VERSION}")
        self.assertIn("Terminal did not open.", explanation[1])
        self.assertIn("on the About page in Settings", explanation[1])
        cli = str((self.prefix / "versions/9.9.8/bin/cagents").resolve()).replace("'", "'\\''")
        self.assertIn(f"'{cli}' daemon upgrade --version {VERSION}", explanation[1])
        self.assertEqual(explanation[2:], ["Open 9.9.8"])
        self.assertEqual(list(self.home.glob("cagents-update.*")), [])

    def test_newer_build_the_updater_refuses_is_only_announced(self):
        for installed, bundled in (("9.9.8-rc.1", VERSION), ("9.9.8", f"{VERSION}+local")):
            with self.subTest(installed=installed, bundled=bundled):
                self.select_installed(installed)
                (self.resources / "release-version").write_text(bundled + "\n")
                self.desktop(answer=f"Update to {bundled}")
                result = self.run_app("--version")
                self.assertEqual(result.stdout, "--version\n")
                [notice] = self.recorded_alerts()
                self.assertEqual(notice[0], f"Cagents opens {installed}")
                self.assertEqual(notice[2:], [f"Open {installed}"])
                self.assertFalse(self.opens.exists())
                self.reset_installation()
                (self.resources / "release-version").write_text(VERSION + "\n")

    def test_newer_bundled_release_in_a_headless_launch_logs_instead_of_asking(self):
        self.select_installed("9.9.8")
        self.desktop(session="Background", answer=f"Update to {VERSION}")
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--version\n")
        self.assertIn(f"contains cagents {VERSION}, but opens the installed 9.9.8. To update, run: ", result.stderr)
        self.assertIn(f"daemon upgrade --version {VERSION}", result.stderr)
        self.assertEqual(self.recorded_alerts(), [])
        self.assertFalse(self.opens.exists())

    def test_older_bundled_release_opens_the_newer_installed_one_without_a_notice(self):
        # Every update leaves the copy in Applications older than the installation.
        self.select_installed("10.0.0")
        self.desktop()
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--version\n")
        self.assertIn(f"this app contains cagents {VERSION}; opening the newer installed release 10.0.0", result.stderr)
        self.assertEqual(self.recorded_alerts(), [])
        self.assertFalse(self.launched.exists())

    def test_a_release_another_launch_installed_meanwhile_is_compared_too(self):
        # This launch found no installation, and another finished first with
        # an older release, so the bootstrap installer refuses to replace it.
        self.simulate_install()
        (self.prefix / ".previous").unlink()
        (self.prefix / "versions").mkdir()
        (self.prefix / "current").rename(self.prefix / "versions/9.9.8")
        executable(self.prefix / "versions/9.9.8/bin/cagents", "exit 1")
        self.set_installer('''set -eu
touch "$4/.previous"
ln -s versions/9.9.8 "$4/current"
exit 1''')
        self.desktop(answer="Open 9.9.8")
        result = self.run_app("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "--version\n")
        [alert] = self.recorded_alerts()
        self.assertEqual(alert[0], f"Update cagents to {VERSION}?")

    def test_releases_are_ordered_by_semver_precedence(self):
        script = (ROOT / "packaging/macos/first-launch").read_text()
        function = script[script.index("precedence() {"):script.index("\n}\n", script.index("precedence() {")) + 3]
        cases = [
            ("0.2.7", "0.2.6", "1"), ("0.2.6", "0.2.6+preview.1", "0"), ("0.2.6", "0.2.7", "-1"),
            ("0.10.0", "0.9.0", "1"), ("1.0.0-alpha", "1.0.0", "-1"),
            ("1.0.0-alpha.1", "1.0.0-alpha", "1"), ("1.0.0-alpha.beta", "1.0.0-alpha.1", "1"),
            ("1.0.0-beta.11", "1.0.0-beta.2", "1"), ("1.0.0-rc.1+local", "1.0.0-beta.11", "1"),
            ("0.2.7-rc.1", "0.2.6+local", "1"),
        ]
        for left, right, expected in cases:
            result = subprocess.run(["/bin/sh", "-c", f'{function}\nprecedence "$1" "$2"', "sh", left, right],
                                    text=True, capture_output=True)
            self.assertEqual((result.returncode, result.stdout), (0, expected + "\n"), (left, right))
        for invalid in ("01.2.3", "1.2", "1.2.3~local", "1.2.3-", "1.2.3+", "1.2.3-01"):
            result = subprocess.run(["/bin/sh", "-c", f'{function}\nprecedence "$1" 1.0.0', "sh", invalid],
                                    text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0, invalid)

    def test_disk_image_contains_offline_install_inputs_and_a_stable_alias(self):
        self.assertEqual((self.image / "Applications").readlink(), Path("/Applications"))
        self.assertEqual((self.dist / IMAGE).read_bytes(), (self.dist / ALIAS).read_bytes())
        self.assertTrue((self.dist / IMAGE).read_bytes().endswith(b"fixture image signature\n"))
        names = (ARCHIVE, "install-macos.sh", IMAGE, ALIAS)
        self.assertEqual((self.dist / "SHA256SUMS-macos").read_text(),
                         "".join(checksum(self.dist / name) for name in names))
        for name in names[:2]:
            self.assertEqual((self.resources / name).read_bytes(), (self.dist / name).read_bytes())
        self.assertEqual((self.resources / "SHA256SUMS-macos").read_text(),
                         "".join(checksum(self.dist / name) for name in names[:2]))
        with tarfile.open(self.dist / ARCHIVE) as archive:
            self.assertFalse(any(name.endswith("/first-launch") for name in archive.getnames()))

    def test_package_advertises_the_linked_ghostty_macos_floor(self):
        plist = f"{APP}/Contents/Info.plist"
        with tarfile.open(self.dist / ARCHIVE) as archive:
            with archive.extractfile(f"cagents-{VERSION}/{plist}") as info:
                self.assertEqual(plistlib.load(info)["LSMinimumSystemVersion"], "13.0")
        with (self.image / plist).open("rb") as info:
            self.assertEqual(plistlib.load(info)["LSMinimumSystemVersion"], "13.0")

    def test_source_package_rejects_any_ghostty_member_above_the_declared_floor(self):
        dist = self.home / "source-dist"
        result = self.package(dist, FIXTURE_GHOSTTY_MINIMUM="14.1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("libghostty-vt.a: requires macOS 14.1, package declares 13.0", result.stderr)
        self.assertFalse(dist.exists())
        result = self.package(dist, FIXTURE_GHOSTTY_MINIMUM="13.0.0")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((dist / ARCHIVE).is_file())

    def test_sharded_stage_only_builds_subsets_and_assembles_via_prebuilt(self):
        staged = self.home / "staged"
        ui_stage = staged / "ui"
        core_stage = staged / "core"
        # Leave SHERPA_ONNX_LIB_DIR unset to verify ui skips sherpa-onnx-libs
        # and core forwards CAGENTS_SHERPA_ONNX_CACHE_DIR to sherpa-onnx-libs.
        base_env = {k: v for k, v in self.package_env.items() if k != "SHERPA_ONNX_LIB_DIR"}
        sherpa_cache = self.home / "sherpa-cache"
        sherpa_script = (ROOT / "scripts/sherpa-onnx-libs").read_text()
        release_ver = re.search(r"(?m)^RELEASE=(\S+)$", sherpa_script).group(1)
        arm64_sha = re.search(r"Darwin/arm64\).*?SHA256=([0-9a-f]{64})", sherpa_script, re.S).group(1)
        cached_lib = sherpa_cache / arm64_sha / f"sherpa-onnx-{release_ver}-osx-arm64-static-lib" / "lib"
        cached_lib.mkdir(parents=True)
        env = dict(base_env, FIXTURE_GHOSTTY_MINIMUM="13.0.0",
                   FIXTURE_IMAGE=str(self.home / "sharded-image"),
                   CAGENTS_SHERPA_ONNX_CACHE_DIR=str(sherpa_cache))

        # ui shard must succeed without touching sherpa-onnx-libs (even with empty cache).
        ui = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--stage-only", str(ui_stage), "--subset", "ui"],
            env=dict(env, CAGENTS_SHERPA_ONNX_CACHE_DIR=str(self.home / "missing-sherpa")),
            text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(ui.returncode, 0, ui.stdout + ui.stderr)
        self.assertEqual(sorted(p.name for p in ui_stage.iterdir()), ["cagents-ui"])
        self.assertFalse((self.home / "missing-sherpa").exists())

        core = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--stage-only", str(core_stage), "--subset", "core"],
            env=env, text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(core.returncode, 0, core.stdout + core.stderr)
        self.assertEqual(sorted(p.name for p in core_stage.iterdir()),
                         ["cagents", "cagents-dictate", "cagentsd"])

        # Combine staged shards and assemble the full archive + DMG via --prebuilt.
        merged = self.home / "merged-prebuilt"
        merged.mkdir()
        for src in (*ui_stage.iterdir(), *core_stage.iterdir()):
            shutil.copy2(src, merged / src.name)
        dist = self.home / "sharded-dist"
        assemble = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--prebuilt", str(merged),
             "--dmg", "--no-smoke", "--output", str(dist)],
            env=env, text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(assemble.returncode, 0, assemble.stdout + assemble.stderr)
        self.assertTrue((dist / ARCHIVE).is_file())
        self.assertTrue((dist / IMAGE).is_file())

        # Ghostty floor failure still fails the core shard cleanly.
        bad_core = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--stage-only", str(self.home / "bad-core"),
             "--subset", "core"],
            env=dict(env, FIXTURE_GHOSTTY_MINIMUM="14.1"),
            text=True, capture_output=True, timeout=60,
        )
        self.assertNotEqual(bad_core.returncode, 0)
        self.assertIn("libghostty-vt.a: requires macOS 14.1", bad_core.stderr)

        # Reject invalid option combinations, symlinks, and existing regular files.
        symlink = self.home / "stage-link"
        symlink.symlink_to(merged)
        regular_file = self.home / "stage-file"
        regular_file.write_text("not a dir\n")
        for bad_args in (
            ["--stage-only", str(self.home / "x")],
            ["--subset", "ui"],
            ["--stage-only", str(self.home / "x"), "--subset", "bogus"],
            ["--stage-only", str(self.home / "x"), "--subset", "ui", "--dmg"],
            ["--stage-only", str(self.home / "x"), "--subset", "ui", "--prebuilt", str(merged)],
            ["--stage-only", str(self.home / "x"), "--subset", "ui", "--output", str(dist)],
            ["--stage-only", f"{symlink}/", "--subset", "ui"],
            ["--stage-only", str(regular_file), "--subset", "ui"],
        ):
            with self.subTest(bad_args=bad_args):
                bad = subprocess.run(
                    [str(ROOT / "scripts/package-macos"), *bad_args],
                    env=env, text=True, capture_output=True, timeout=60,
                )
                self.assertNotEqual(bad.returncode, 0)

        # CAGENTS_RELEASE_CARGO_TIMINGS_DIR captures per-executable Cargo timing HTML
        # strictly outside the staged shard directory, and rejects symlinks / regular files.
        timings_dir = self.home / "macos-timings"
        cargo_target = self.home / "cargo-target"
        ui_timed = self.home / "timed-ui"
        core_timed = self.home / "timed-core"
        timed_env = dict(
            env,
            CARGO_TARGET_DIR=str(cargo_target),
            CAGENTS_RELEASE_CARGO_TIMINGS_DIR=str(timings_dir),
        )
        for subset, stage in (("ui", ui_timed), ("core", core_timed)):
            res = subprocess.run(
                [str(ROOT / "scripts/package-macos"), "--stage-only", str(stage), "--subset", subset],
                env=timed_env, text=True, capture_output=True, timeout=60,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(
            {p.name: p.read_text().strip() for p in timings_dir.iterdir()},
            {
                "macos-cagents-ui.html": "<html>cagents-ui</html>",
                "macos-cagents.html": "<html>cagents</html>",
                "macos-cagentsd.html": "<html>cagentsd</html>",
                "macos-cagents-dictate.html": "<html>cagents-dictate</html>",
            },
        )
        self.assertEqual(sorted(p.name for p in ui_timed.iterdir()), ["cagents-ui"])
        self.assertEqual(sorted(p.name for p in core_timed.iterdir()), ["cagents", "cagents-dictate", "cagentsd"])
        # Embedded Info.plists live at content-hashed paths inside CARGO_TARGET_DIR so
        # unchanged builds keep their link argument and mtime while changed plist content
        # moves to a new path (forcing a relink) and cleans up stale files.
        plist_dir = cargo_target / "cagents-macos-plist"
        [ui_plist] = list(plist_dir.glob("dev.cagents.Cagents-*.plist"))
        [dictate_plist] = list(plist_dir.glob("dev.cagents.Cagents.Dictate-*.plist"))
        self.assertTrue(ui_plist.is_file())
        self.assertTrue(dictate_plist.is_file())
        ui_plist_mtime = ui_plist.stat().st_mtime_ns
        ui_timed_again = self.home / "timed-ui-again"
        again = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--stage-only", str(ui_timed_again), "--subset", "ui"],
            env=timed_env, text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(list(plist_dir.glob("dev.cagents.Cagents-*.plist")), [ui_plist])
        self.assertEqual(ui_plist.stat().st_mtime_ns, ui_plist_mtime)
        ui_timed_next = self.home / "timed-ui-next"
        next_ver = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--stage-only", str(ui_timed_next), "--subset", "ui"],
            env=dict(timed_env, VERSION="9.9.10"), text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(next_ver.returncode, 0, next_ver.stdout + next_ver.stderr)
        [ui_plist_next] = list(plist_dir.glob("dev.cagents.Cagents-*.plist"))
        self.assertNotEqual(ui_plist_next, ui_plist)
        self.assertFalse(ui_plist.exists())
        self.assertTrue(dictate_plist.exists())
        for bad_timings in (
            f"{symlink}/",
            str(regular_file),
            "/",
            "///",
            str(self.home / "bad-timings"),
            str(self.home / "bad-timings" / "nested"),
            str(self.home),
        ):
            with self.subTest(bad_timings=bad_timings):
                bad_stage = self.home / "bad-timings"
                bad = subprocess.run(
                    [str(ROOT / "scripts/package-macos"), "--stage-only", str(bad_stage),
                     "--subset", "ui"],
                    env=dict(timed_env, CAGENTS_RELEASE_CARGO_TIMINGS_DIR=bad_timings),
                    text=True, capture_output=True, timeout=60,
                )
                self.assertNotEqual(bad.returncode, 0)
                self.assertIn("invalid CAGENTS_RELEASE_CARGO_TIMINGS_DIR", bad.stderr)
                self.assertFalse(bad_stage.exists())

        # Monolithic packaging with timings writes all 4 reports outside --output,
        # rejects overlapping --output, and --prebuilt ignores CAGENTS_RELEASE_CARGO_TIMINGS_DIR.
        mono_timings = self.home / "mono-timings"
        mono_dist = self.home / "mono-dist"
        mono_bad = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--dmg", "--no-smoke", "--output", str(mono_dist)],
            env=dict(timed_env, CAGENTS_RELEASE_CARGO_TIMINGS_DIR=str(mono_dist / "timings")),
            text=True, capture_output=True, timeout=60,
        )
        self.assertNotEqual(mono_bad.returncode, 0)
        self.assertFalse(mono_dist.exists())

        mono_ok = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--dmg", "--no-smoke", "--output", str(mono_dist)],
            env=dict(timed_env, CAGENTS_RELEASE_CARGO_TIMINGS_DIR=str(mono_timings)),
            text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(mono_ok.returncode, 0, mono_ok.stdout + mono_ok.stderr)
        self.assertEqual(
            sorted(p.name for p in mono_timings.iterdir()),
            ["macos-cagents-dictate.html", "macos-cagents-ui.html", "macos-cagents.html", "macos-cagentsd.html"],
        )
        self.assertFalse(any(p.suffix == ".html" for p in mono_dist.iterdir()))

        prebuilt_timings = self.home / "prebuilt-timings"
        prebuilt_dist = self.home / "prebuilt-timed-dist"
        prebuilt_ok = subprocess.run(
            [str(ROOT / "scripts/package-macos"), "--prebuilt", str(merged),
             "--dmg", "--no-smoke", "--output", str(prebuilt_dist)],
            env=dict(timed_env, CAGENTS_RELEASE_CARGO_TIMINGS_DIR=str(prebuilt_timings)),
            text=True, capture_output=True, timeout=60,
        )
        self.assertEqual(prebuilt_ok.returncode, 0, prebuilt_ok.stdout + prebuilt_ok.stderr)
        self.assertFalse(prebuilt_timings.exists())

    def test_first_launch_runs_the_local_installer_before_executing_the_ui(self):
        self.simulate_install()
        (self.prefix / ".previous").unlink()
        self.set_installer(f'''set -eu
[ "$1" = --version ] && [ "$2" = "{VERSION}" ] && [ "$3" = --prefix ]
[ "$4" = "$HOME/Library/Application Support/cagents-install" ]
[ "$5" = --no-start ] && [ "$6" = --bootstrap ]
[ "$CAGENTS_ARCHIVE" = "${{0%/*}}/{ARCHIVE}" ]
[ "$CAGENTS_CHECKSUMS" = "${{0%/*}}/SHA256SUMS-macos" ]
touch "$4/.previous" "$HOME/installed"
''')
        result = self.run_app("-psn_0_1234", "--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.launched.is_file())
        self.assertEqual(result.stdout, "--version\n")

    def test_later_launch_uses_the_selected_version_without_reinstalling(self):
        self.simulate_install()
        (self.prefix / APP / LAUNCHER).unlink()
        (self.prefix / "current").rename(self.prefix / "updated")
        executable(self.prefix / "updated/bin/cagents-ui", 'echo updated')
        (self.prefix / "current").symlink_to("updated")
        self.set_installer('touch "$HOME/installed"; exit 1')
        result = self.run_app()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "updated\n")
        self.assertFalse(self.launched.exists())

    def test_a_failed_installation_shows_the_installers_first_reason(self):
        cases = (
            ("echo 'cagents-install: only Apple Silicon Macs are supported.' >&2\n"
             "echo 'cagents-install: rolled back' >&2\nexit 1",
             "The installer said: only Apple Silicon Macs are supported.\n\nOpen Cagents again to retry."),
            ("echo 'ditto: /x: No space left on device' >&2\n"
             "echo 'cagents-install: could not stage the release' >&2\nexit 1",
             "The disk is full. Free some space, then open Cagents again."),
            ("echo 'cagents-install: the background service is running.' >&2\n"
             "echo 'Quit cagents, then run:' >&2\necho '  cagents daemon stop' >&2\n"
             "echo 'cagents: installer failed (exit status: 1)' >&2\nexit 1",
             "The installer said: the background service is running.\n"
             "Quit cagents, then run:\n  cagents daemon stop\n\nThen open Cagents again."),
        )
        for installer, reason in cases:
            with self.subTest(reason=reason):
                self.set_installer(installer)
                self.desktop()
                result = self.run_app()
                self.assertEqual(result.returncode, 1)
                self.assertEqual(self.recorded_alerts(), [["Cagents could not be installed", reason]])
                # The whole of what the installer said is kept, and no second
                # alert follows the one that gave the reason.
                self.assertIn("cagents-install: ", result.stderr)
                self.assertNotIn("Cagents could not finish installation", result.stderr)
                self.alerts.unlink()

    def test_a_failed_installation_that_cannot_show_its_reason_leaves_it_to_the_launcher(self):
        fails = "echo 'cagents-install: refused' >&2; exit 1"
        for installer, session, broken in ((fails, "Background", False), (fails, "Aqua", True), ("exit 1", "Aqua", False)):
            with self.subTest(installer=installer, session=session, broken=broken):
                self.set_installer(installer)
                self.desktop(session=session)
                if broken:
                    executable(self.home / "desktop/osascript", "exit 1")
                result = self.run_app()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Cagents could not finish installation", result.stderr)
                self.assertEqual(self.recorded_alerts(), [])

    def test_a_reason_that_cannot_be_kept_does_not_stop_the_installation(self):
        self.simulate_install()
        (self.prefix / ".previous").unlink()
        self.set_installer('touch "$4/.previous"; echo "cagents-install: a note" >&2')
        self.desktop()
        self.environment["TMPDIR"] = str(self.home / "missing")
        result = self.run_app("--version")
        self.assertEqual((result.returncode, result.stdout), (0, "--version\n"), result.stderr)
        self.assertIn("cagents-install: a note", result.stderr)
        self.assertEqual(self.recorded_alerts(), [])

    def test_changed_embedded_installer_does_not_run(self):
        self.set_installer("exit 0")
        executable(self.installer, 'touch "$HOME/installed"')
        result = self.run_app()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Cagents could not finish installation", result.stderr)
        self.assertFalse(self.launched.exists())
        self.desktop()
        self.assertEqual(self.run_app().returncode, 1)
        self.assertEqual(self.recorded_alerts(), [["Cagents could not be installed", (
            "This copy of Cagents is incomplete or changed. Download it again, "
            "then replace the copy in Applications.")]])
        self.assertFalse(self.launched.exists())

    def test_launcher_outside_applications_does_not_install(self):
        self.set_installer('touch "$HOME/installed"')
        mounted = self.home / "mounted" / APP
        mounted.parent.mkdir()
        self.app.rename(mounted)
        self.app = mounted
        result = self.run_app()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Drag Cagents to Applications", result.stderr)
        self.assertFalse(self.launched.exists())

    def test_packaged_binaries_must_not_exceed_macos_deployment_floor(self):
        with tempfile.TemporaryDirectory(prefix="cagents-floor-", dir="/var/tmp") as tmp:
            dist = Path(tmp) / "dist"
            rejected = self.package(
                dist,
                "--prebuilt",
                str(Path(self.package_env["TMPDIR"]) / "bin"),
                FIXTURE_BINARY_MINIMUM="15.0",
            )
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn("requires macOS 15.0, package declares 13.0", rejected.stderr)
            ok = self.package(
                dist,
                "--prebuilt",
                str(Path(self.package_env["TMPDIR"]) / "bin"),
                FIXTURE_BINARY_MINIMUM="13.0",
            )
            self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)


if __name__ == "__main__":
    unittest.main()
