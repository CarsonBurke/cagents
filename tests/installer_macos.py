"""Exercise guarded macOS installer publication with a private tree on Linux."""

import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install-macos.sh"
INSTALLATION_GUIDE = INSTALLER.parent / "docs/installation.md"
SMOKE = INSTALLER.parent / "packaging/macos/smoke"
VERSION = "9.9.9"
APP = "Cagents.app"
LAUNCHER = "Contents/MacOS/Cagents"
# The wrapper spools the installer through this heredoc and runs the copy.
SPOOLED = re.compile(r"^cat > \"\$installer_dir/install\.sh\" <<'CAGENTS_INSTALLER'\n(.*?)^CAGENTS_INSTALLER\n",
                     re.MULTILINE | re.DOTALL)


class SpooledInstaller(unittest.TestCase):
    def test_the_spooled_installer_parses(self):
        # `sh -n install-macos.sh` parses only the wrapper, and sh parses the
        # installer only as far as a run reaches, so check the whole of it.
        source = INSTALLER.read_text()
        spooled = list(SPOOLED.finditer(source))
        self.assertEqual(len(spooled), 1, "install-macos.sh no longer spools one CAGENTS_INSTALLER heredoc")
        # Blank lines in place of the wrapper's, so errors name install-macos.sh's lines.
        script = "\n" * source.count("\n", 0, spooled[0].start(1)) + spooled[0][1]
        result = subprocess.run(["/bin/sh", "-n"], input=script, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)


@unittest.skipUnless(sys.platform == "linux" and os.getuid() != 0, "requires GNU tools and an ordinary user")
class MacosInstaller(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-macos-install-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.home = self.root / "home"
        self.home.mkdir()
        tools = self.root / "tools"
        self.stage = self.root / "release"
        self.prefix = self.root / "install"
        self.tree = self.prefix / "versions" / VERSION
        self.app = self.prefix / APP
        self.installer = self.root / INSTALLER.name

        # Daemon status uses an absolute JXA command on macOS. The fixture's
        # status reader reports an absent daemon and never contacts the host.
        source = INSTALLER.read_text()
        self.assertIn("/usr/bin/osascript -l JavaScript", source)
        self.installer.write_text(source.replace("/usr/bin/osascript -l JavaScript", "osascript -l JavaScript"))
        for name in ("codesign", "osascript", "plutil"):
            self.executable(tools / name, "exit 0")
        # Publication checks for shasum but never downloads an archive.
        for name in ("dscl", "launchctl", "lsof", "shasum"):
            self.executable(tools / name, "exit 1")
        self.executable(tools / "uname", 'case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; *) exit 1 ;; esac')
        self.executable(tools / "sw_vers", 'echo "${FIXTURE_MACOS_VERSION:-13.0}"')
        self.executable(tools / "ditto", 'exec /usr/bin/cp -a -- "$@"')
        self.executable(tools / "mv", 'if [ "$1" = -fh ]; then shift; set -- -fT "$@"; fi\nexec /usr/bin/mv "$@"')
        self.executable(tools / "stat", '''[ "$1" = -f ] || exit 1
case "$2" in
    %u|%d:%i) exec /usr/bin/stat -c "$2" -- "$3" ;;
    *) exit 1 ;;
esac''')

        for program in ("cagents", "cagentsd", "cagents-ui", "cagents-dictate"):
            self.executable(self.stage / "bin" / program, f'''case "$*" in
    --version) echo "{program} {VERSION}" ;;
    "--no-start verify-install-guard --publish-only") exit 0 ;;
    "--no-start daemon status --json") echo '{{"data":{{"running":false,"daemon_present":false}}}}' ;;
    *) exit 1 ;;
esac''')
        self.executable(self.stage / APP / LAUNCHER, "exit 0")
        shutil.copytree(self.stage, self.tree)
        shutil.copytree(self.stage / APP, self.app)
        (self.prefix / "current").symlink_to(f"versions/{VERSION}")
        (self.prefix / ".cagents-install-root").write_text("cagents install root\n")
        self.environment = {
            "HOME": str(self.home), "PATH": str(tools) + os.pathsep + os.defpath,
            "TMPDIR": str(self.root),
        }

    @staticmethod
    def executable(path, body):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)

    def run_installer(self, *options, check=True):
        result = subprocess.run(
            ["/bin/sh", str(self.installer), "--prefix", str(self.prefix), *options],
            env=self.environment, cwd=self.root, text=True, capture_output=True, timeout=30,
        )
        if check:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def reinstall(self):
        self.run_installer("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                           "--publisher", str(self.stage / "bin/cagents"))

    def install_release(self, *options, **environment):
        """Run the outer installer on a release whose CLI only records its calls."""
        self.executable(self.root / "tools/shasum", 'exec /usr/bin/sha256sum -- "$3"')
        self.executable(self.root / "tools/stat", """[ "$1" = -f ] || exit 1
case "$2" in
    %u|%d:%i) exec /usr/bin/stat -c "$2" -- "$3" ;;
    %l) exec /usr/bin/stat -c %h -- "$3" ;;
    *) exit 1 ;;
esac""")
        self.executable(self.stage / "bin/cagents", f"""case "$*" in
    --version) echo "cagents {VERSION}" ;;
    "coordinate-install --help"|"verify-install-guard --help") echo --publish-only ;;
    "--no-start daemon settle-interrupted-update --help") exit "${{FIXTURE_WITHOUT_COMMAND:-0}}" ;;
    "--no-start daemon settle-interrupted-update "*)
        printf '%s\\n' "$*" >> "$FIXTURE_CALLS"
        [ "$FIXTURE_ANSWER" = set-aside ] || {{ echo 'cagents: Nothing was changed.' >&2; exit 1; }}
        echo set-aside ;;
    "--no-start coordinate-install "*) echo coordinate >> "$FIXTURE_CALLS"; exit "${{FIXTURE_PUBLICATION:-0}}" ;;
    *) exit 1 ;;
esac""")
        for member in ("Info.plist", "PkgInfo", "Resources/Cagents.icns", "_CodeSignature/CodeResources"):
            path = self.stage / APP / "Contents" / member
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture\n")
        licenses = self.stage / "share/doc/cagents"
        licenses.mkdir(parents=True)
        for name in ("LICENSE", "THIRD-PARTY-NOTICES"):
            (licenses / name).write_text("fixture\n")
        archive = self.root / f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz"
        with tarfile.open(archive, "w:gz") as release:
            release.add(self.stage, arcname=f"cagents-{VERSION}")
        checksums = self.root / "SHA256SUMS-macos"
        checksums.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        calls = self.root / "calls"
        self.environment.update(CAGENTS_REPOSITORY="fixture/fixture", CAGENTS_ARCHIVE=str(archive),
                                CAGENTS_CHECKSUMS=str(checksums), FIXTURE_CALLS=str(calls), **environment)
        result = self.run_installer("--no-start", *options, check=False)
        return result, calls.read_text().splitlines() if calls.exists() else []

    def test_an_interrupted_update_is_settled_before_publication(self):
        result, calls = self.install_release(FIXTURE_ANSWER="set-aside")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 2, calls)
        self.assertTrue(calls[0].endswith(f"settle-interrupted-update --prefix {self.prefix}"), calls[0])
        self.assertEqual(calls[1], "coordinate")
        self.assertNotIn("stays set aside", result.stderr)

    def test_the_options_answer_yes_to_an_interrupted_update(self):
        _, calls = self.install_release("--set-aside-interrupted-update", "--ignore-running-agents",
                                        FIXTURE_ANSWER="set-aside")
        self.assertTrue(calls[0].endswith(" --yes --ignore-running-agents"), calls[0])

    def test_removal_sets_no_interrupted_update_aside(self):
        for removal in ("--uninstall", "--purge"):
            for options in (["--set-aside-interrupted-update"],
                            ["--set-aside-interrupted-update", "--ignore-running-agents"]):
                result = self.run_installer(removal, *options, check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn("cannot be combined with removal", result.stderr)
                self.assertTrue(self.tree.is_dir())

    def test_an_interrupted_update_that_stays_ends_the_installation(self):
        result, calls = self.install_release(FIXTURE_ANSWER="refused")
        self.assertEqual(result.returncode, 1)
        self.assertIn("Nothing was changed", result.stderr)
        self.assertEqual(len(calls), 1, calls)

    def test_a_failed_publication_says_that_the_interrupted_update_stays_set_aside(self):
        result, calls = self.install_release(FIXTURE_ANSWER="set-aside", FIXTURE_PUBLICATION="7")
        self.assertEqual(result.returncode, 7)
        self.assertEqual(calls[-1], "coordinate")
        self.assertIn("stays set aside; your chats are kept", result.stderr)

    def test_a_release_without_the_command_installs_without_asking(self):
        result, calls = self.install_release(FIXTURE_WITHOUT_COMMAND="2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, ["coordinate"])

    def test_unsupported_macos_refuses_install_without_changing_the_prefix(self):
        self.environment["FIXTURE_MACOS_VERSION"] = "12.7.6"
        program = self.tree / "bin/cagents-ui"
        program.chmod(0o644)
        result = self.run_installer("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                                    "--publisher", str(self.stage / "bin/cagents"), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("macOS 13.0 or newer", result.stderr)
        self.assertFalse(os.access(program, os.X_OK))

    def test_unsupported_macos_can_remove_an_older_install(self):
        self.environment["FIXTURE_MACOS_VERSION"] = "12.7.6"
        self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse(self.prefix.exists())

    def test_reinstall_repairs_a_non_executable_program(self):
        program = self.tree / "bin/cagents-ui"
        program.chmod(0o644)
        self.reinstall()
        self.assertTrue(os.access(program, os.X_OK))

    def test_reinstall_repairs_a_non_executable_app_launcher(self):
        launcher = self.app / LAUNCHER
        launcher.chmod(0o644)
        self.reinstall()
        self.assertTrue(os.access(launcher, os.X_OK))

    def test_reinstall_keeps_healthy_trees(self):
        trees = (self.tree, self.app)
        before = [tree.stat().st_ino for tree in trees]
        self.reinstall()
        self.assertEqual([tree.stat().st_ino for tree in trees], before)

    def test_disk_image_bootstrap_leaves_a_different_selected_release_in_place(self):
        current = self.prefix / "current"
        current.unlink()
        current.symlink_to("versions/10.0.0")
        (self.prefix / ".previous").touch()
        result = self.run_installer("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                                    "--publisher", str(self.stage / "bin/cagents"), "--bootstrap", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the disk image cannot replace the selected release 10.0.0", result.stderr)
        self.assertEqual(current.readlink(), Path("versions/10.0.0"))

    def test_uninstall_can_reinstall_in_a_prefix_with_user_files(self):
        notes = self.prefix / "notes.txt"
        notes.write_text("user file\n")
        self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse(self.tree.exists())
        self.assertEqual(notes.read_text(), "user file\n")
        self.reinstall()
        self.assertTrue(self.tree.is_dir())
        self.assertEqual(notes.read_text(), "user file\n")

    def test_the_release_smoke_finds_the_step_of_a_repair_it_pauses_at(self):
        # Only a Mac that packages a release runs the smoke itself. Its other
        # pauses need a Mac's own tools.
        hook, = re.findall(r"^cat > \"\$ROOT/hooks/pause\" <<'EOF'\n(.*?)^EOF\n", SMOKE.read_text(),
                           re.MULTILINE | re.DOTALL)
        hooks = self.root / "hooks"
        self.executable(hooks / "mv", hook.removeprefix("#!/bin/sh\n"))
        label, = re.findall(r"^LABEL=(\S+)$", INSTALLER.read_text(), re.MULTILINE)
        self.environment |= {
            "PATH": f"{hooks}{os.pathsep}{self.environment['PATH']}", "SMOKE_PHASE": "repair",
            "SMOKE_ROOT": str(self.root), "SMOKE_PREFIX": str(self.prefix),
            "SMOKE_AGENT": str(self.home / f"Library/LaunchAgents/{label}.plist")}
        (self.root / "repair-release").touch()
        (self.tree / ".smoke-damaged-member").touch()
        self.reinstall()
        self.assertFalse((self.tree / ".smoke-damaged-member").exists())
        self.assertTrue((self.root / "repair-ready").exists(), "the smoke would never go on")

    def test_uninstall_leaves_a_folder_that_only_has_a_name_of_its_own_files(self):
        for name in ("next", ".next.new"):
            (self.prefix / name).mkdir()
        (self.prefix / "notes.new").touch()
        result = self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse((self.prefix / "versions").exists(), result.stderr)
        self.assertEqual({path.name for path in self.prefix.iterdir()},
                         {".cagents-install-root", "next", ".next.new", "notes.new"})

    def test_uninstall_removes_an_empty_prefix(self):
        self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse(self.prefix.exists())

    def test_removal_instructions_report_a_failed_download(self):
        guide = INSTALLATION_GUIDE.read_text().split("## Install on Apple Silicon macOS\n", 1)[1]
        removal = guide.split("**Removing.**", 1)[1]
        command = removal.split("```sh\n", 1)[1].split("\n```", 1)[0]
        self.executable(self.root / "tools/curl", "exit 22")
        result = subprocess.run(
            ["/bin/sh", "-c", command], env=self.environment, cwd=self.root,
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(result.returncode, 22, result.stderr)
        self.assertTrue(self.tree.is_dir())

    def test_uninstall_can_reinstall_with_a_file_added_during_prefix_removal(self):
        self.environment["FIXTURE_PREFIX"] = str(self.prefix)
        self.executable(self.root / "tools/rmdir", r'''
if [ "$1" = "$FIXTURE_PREFIX" ]; then
    printf 'late user file\n' > "$1/late.txt"
fi
exec /usr/bin/rmdir "$@"
''')
        self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse(self.tree.exists())
        self.reinstall()
        self.assertEqual((self.prefix / "late.txt").read_text(), "late user file\n")

    def test_uninstall_keeps_a_directory_added_at_the_marker_path(self):
        self.environment["FIXTURE_PREFIX"] = str(self.prefix)
        self.executable(self.root / "tools/rmdir", r'''
if [ "$1" = "$FIXTURE_PREFIX" ]; then
    mkdir "$1/.cagents-install-root"
    printf 'user file\n' > "$1/.cagents-install-root/sentinel"
fi
exec /usr/bin/rmdir "$@"
''')
        result = self.run_installer("--uninstall", "--publish-removal", check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not restore the installation marker", result.stderr)
        marker = self.prefix / ".cagents-install-root"
        self.assertEqual(list(marker.iterdir()), [marker / "sentinel"])
        self.assertEqual((marker / "sentinel").read_text(), "user file\n")

    def prepared_by_the_service(self, version, digest="0123456789ab"):
        """The folder of a version that Cagents prepared itself."""
        tree = self.prefix / "versions" / f"{version}-{digest}"
        shutil.copytree(self.stage, tree)
        for program in (tree / "bin").iterdir():
            program.write_text(program.read_text().replace(VERSION, version))
        (tree / ".cagents-files.json").write_text(json.dumps(
            {"schema": 1, "product": "cagents", "version": version, "files": []}, separators=(",", ":")))
        return tree

    def select(self, link, tree):
        (self.prefix / link).unlink(missing_ok=True)
        (self.prefix / link).symlink_to(f"versions/{tree.name}")

    def selected(self):
        """The folders that current, previous and next name."""
        return [(self.prefix / link).readlink().name if (self.prefix / link).is_symlink() else None
                for link in ("current", "previous", "next")]

    def older_beside(self):
        """An older version of each kind, which nothing runs from: the
        installer's, and one Cagents prepared itself. lsof can tell."""
        shutil.copytree(self.stage, self.prefix / "versions/9.9.1")
        self.prepared_by_the_service("9.9.2")
        self.executable(self.root / "tools/lsof", "echo n/bin/sh")

    def test_a_newer_version_replaces_one_cagents_prepared_itself(self):
        shutil.rmtree(self.tree)
        self.older_beside()
        before = self.prepared_by_the_service("9.9.8")
        previous = self.prepared_by_the_service("9.9.7")
        self.select("current", before)
        self.select("previous", previous)
        self.select("next", self.prepared_by_the_service("9.9.9-rc.1"))
        self.reinstall()
        # Going back leads to what ran before, and nothing older waits.
        self.assertEqual(self.selected(), [VERSION, None, None])
        self.assertEqual((self.prefix / ".previous").read_text(), f"{before.name}\n")
        self.assertEqual(sorted(tree.name for tree in (self.prefix / "versions").iterdir()),
                         sorted((VERSION, before.name, previous.name, "9.9.9-rc.1-0123456789ab",
                                 "9.9.2-0123456789ab")))

    def test_the_same_version_keeps_the_folder_cagents_prepared(self):
        shutil.rmtree(self.tree)
        self.older_beside()
        tree = self.prepared_by_the_service(VERSION)
        waiting = self.prepared_by_the_service("9.9.10")
        old = shutil.copytree(self.stage, self.prefix / "versions/9.9.8")
        self.select("current", tree)
        self.select("previous", old)
        self.select("next", waiting)
        before = tree.stat().st_ino
        self.reinstall()
        self.assertEqual(self.selected(), [tree.name, "9.9.8", waiting.name])
        self.assertEqual(tree.stat().st_ino, before)
        self.assertFalse(self.tree.exists())
        self.assertTrue(old.exists())
        self.assertFalse((self.prefix / "versions/9.9.1").exists())

    def test_a_damaged_version_that_cagents_prepared_gets_a_whole_one_beside_it(self):
        shutil.rmtree(self.tree)
        tree = self.prepared_by_the_service(VERSION)
        (tree / "bin/cagentsd").write_text("damaged\n")
        self.select("current", tree)
        self.reinstall()
        self.assertEqual(self.selected(), [VERSION, None, None])
        self.assertIn(VERSION, (self.tree / "bin/cagentsd").read_text())
        self.assertEqual((tree / "bin/cagentsd").read_text(), "damaged\n")

    def test_a_failed_install_selects_what_was_selected_again(self):
        shutil.rmtree(self.tree)
        trees = [self.prepared_by_the_service(version) for version in ("9.9.8", "9.9.7", "9.9.10")]
        for link, tree in zip(("current", "previous", "next"), trees):
            self.select(link, tree)
        shutil.rmtree(self.app)
        self.executable(self.root / "tools/ln", '''
case $3 in */Applications/Cagents.app) exit 1 ;; esac
exec /usr/bin/ln "$@"''')
        result = self.run_installer("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                                    "--publisher", str(self.stage / "bin/cagents"), check=False)
        self.assertIn("cannot link", result.stderr)
        self.assertEqual(self.selected(), [tree.name for tree in trees])
        self.assertFalse(self.tree.exists())

    def test_nothing_is_selected_or_removed_while_the_versions_are_locked(self):
        shutil.rmtree(self.tree)
        tree = self.prepared_by_the_service("9.9.8")
        self.select("current", tree)
        with open(self.prefix / ".stage.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for options in (("--uninstall", "--publish-removal"),
                            ("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                             "--publisher", str(self.stage / "bin/cagents"))):
                result = self.run_installer(*options, check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("something else is changing the installation", result.stderr)
                self.assertEqual(self.selected(), [tree.name, None, None])
        self.reinstall()
        self.assertEqual(self.selected(), [VERSION, None, None])
        self.run_installer("--uninstall", "--publish-removal")
        self.assertFalse(self.prefix.exists())

    def test_disk_image_accepts_the_same_version_cagents_prepared(self):
        shutil.rmtree(self.tree)
        for version, accepted in ((VERSION, True), ("9.9.8", False)):
            tree = self.prepared_by_the_service(version)
            self.select("current", tree)
            result = self.run_installer("--no-start", "--version", VERSION, "--publish-tree", str(self.stage),
                                        "--publisher", str(self.stage / "bin/cagents"), "--bootstrap", check=False)
            self.assertEqual(result.returncode == 0, accepted, result.stderr)
            self.assertEqual(self.selected(), [tree.name, None, None])
        self.assertIn("the disk image cannot replace the selected release 9.9.8\n", result.stderr)


if __name__ == "__main__":
    unittest.main()
