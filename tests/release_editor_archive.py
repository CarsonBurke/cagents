#!/usr/bin/env python3
"""Exercise the publisher's actual archive validator without publication."""
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
VERSION = "1.2.3"
TEMP_BASE = os.environ.get("TMPDIR") or "/var/tmp"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60
# Run the production function unchanged, with only its caller inputs.
ARCHIVE_VALIDATOR = (ROOT / "scripts/publish-release").read_text().split(
    "check_archive() {", 1
)[1].split("\n}\n", 1)[0]


class EditorArchive(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=TEMP_BASE, prefix="ceditor-archive-contract-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.validator = self.work / "validate"
        self.validator.write_text(
            '#!/usr/bin/env bash\nset -euo pipefail\nexport LC_ALL=C\n'
            'VERSION=$1\nWORK_DIR=$2\nfail() { printf "%s\\n" "$*" >&2; exit 1; }\n'
            'check_archive() {' + ARCHIVE_VALIDATOR + '\n}\n'
            'check_archive "$3" "$4" ceditor io.github.cagents.ceditor\n'
        )
        self.root = self.work / f"ceditor-{VERSION}"
        self.binaries = self.root / f"lib/ceditor/releases/{VERSION}/bin"
        self.binaries.mkdir(parents=True)
        (self.root / "bin").mkdir()
        for name in ("ceditor", "cagents", "cagentsd"):
            path = self.binaries / name
            path.write_text("fixture executable; never run\n")
            path.chmod(0o755)
        marker = self.binaries / ".ceditor-companions"
        marker.write_text("ceditor companions v1\n")
        marker.chmod(0o644)
        (self.root / "bin/ceditor").symlink_to("../lib/ceditor/current/bin/ceditor")
        (self.root / "lib/ceditor/current").symlink_to(f"releases/{VERSION}")
        for relative in (
            "share/applications/io.github.cagents.ceditor.desktop",
            "share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg",
            "share/doc/ceditor/LICENSE",
        ):
            path = self.root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture metadata\n")
            path.chmod(0o644)

    def validate(self, duplicate=None):
        archive = self.work / "editor.tar.gz"
        with tarfile.open(archive, "w:gz", format=tarfile.GNU_FORMAT) as output:
            output.add(self.root, arcname=self.root.name)
            if duplicate is not None:
                output.add(self.root / duplicate, arcname=f"{self.root.name}/{duplicate}")
        return subprocess.run(
            ["bash", str(self.validator), VERSION, str(self.work), str(self.work), archive.name],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def test_exact_private_companion_layout_is_accepted(self):
        result = self.validate()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_public_and_current_links_cannot_redirect(self):
        for relative, destination in (
            ("bin/ceditor", "/usr/bin/ceditor"),
            ("bin/ceditor", "../../outside/ceditor"),
            ("lib/ceditor/current", "releases/other"),
            ("lib/ceditor/current", "/outside/release"),
        ):
            with self.subTest(relative=relative):
                path = self.root / relative
                original = os.readlink(path)
                path.unlink()
                path.symlink_to(destination)
                self.assertNotEqual(self.validate().returncode, 0)
                path.unlink()
                path.symlink_to(original)

    def test_companions_must_be_present_regular_and_executable(self):
        path = self.binaries / "cagentsd"
        original = path.read_bytes()
        path.unlink()
        self.assertNotEqual(self.validate().returncode, 0)
        path.symlink_to("cagents")
        self.assertNotEqual(self.validate().returncode, 0)
        path.unlink()
        path.write_bytes(original)
        path.chmod(0o644)
        self.assertNotEqual(self.validate().returncode, 0)

    def test_unexpected_members_and_link_markers_are_rejected(self):
        extra = self.binaries / "unexpected"
        extra.write_text("not shipped\n")
        self.assertNotEqual(self.validate().returncode, 0)
        extra.unlink()
        marker = self.binaries / ".ceditor-companions"
        marker.unlink()
        marker.symlink_to("cagents")
        self.assertNotEqual(self.validate().returncode, 0)

    def test_marker_requires_exact_bytes_and_mode(self):
        marker = self.binaries / ".ceditor-companions"
        for content in (b"wrong marker", b"ceditor companions v1\0", b"ceditor companions v1\n\n"):
            with self.subTest(content=content):
                marker.write_bytes(content)
                self.assertNotEqual(self.validate().returncode, 0)
        marker.write_bytes(b"ceditor companions v1\n")
        marker.chmod(0o666)
        self.assertNotEqual(self.validate().returncode, 0)

    def test_duplicate_archive_members_are_rejected(self):
        self.assertNotEqual(
            self.validate(f"lib/ceditor/releases/{VERSION}/bin/cagents").returncode, 0
        )



class CagentsArchive(unittest.TestCase):
    """Cagents full archives use the layout expected from the tagged source."""

    editor_members = (
        "bin/ceditor",
        "share/applications/io.github.cagents.ceditor.desktop",
        "share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg",
    )

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=TEMP_BASE, prefix="cagents-archive-contract-")
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name)
        self.validator = self.work / "validate"
        self.validator.write_text(
            '#!/usr/bin/env bash\nset -euo pipefail\nexport LC_ALL=C\n'
            'VERSION=$1\nWORK_DIR=$2\nDICTATE=$5\nBUNDLED_EDITOR=$6\nBROWSER_HOST=$7\n'
            'fail() { printf "%s\\n" "$*" >&2; exit 1; }\n'
            'check_archive() {' + ARCHIVE_VALIDATOR + '\n}\n'
            'check_archive "$3" "$4" cagents dev.cagents.Cagents\n'
        )
        self.root = self.work / f"cagents-{VERSION}"
        for name in ("cagents", "cagents-ui", "cagentsd", "cagents-uninstall", "cagents-dictate", "ceditor"):
            self.write(f"bin/{name}", 0o755)
        self.write("bin/.cagents-ui-lease-v1", 0o644, "")
        for relative in (
            "share/applications/dev.cagents.Cagents.desktop",
            "share/autostart/dev.cagents.Cagents.Daemon.desktop",
            "share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg",
            "share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png",
            "share/metainfo/dev.cagents.Cagents.metainfo.xml",
            "share/doc/cagents/LICENSE",
            "share/doc/cagents/THIRD-PARTY-NOTICES",
            *self.editor_members[1:],
        ):
            self.write(relative, 0o644)

    def write(self, relative, mode, text="fixture; never run\n"):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(mode)

    def validate(self, dictate, bundled_editor=True, browser_host=False):
        archive = self.work / "cagents.tar.gz"
        with tarfile.open(archive, "w:gz", format=tarfile.GNU_FORMAT) as output:
            output.add(self.root, arcname=self.root.name)
        return subprocess.run(
            ["bash", str(self.validator), VERSION, str(self.work), str(self.work), archive.name,
             str(int(dictate)), str(int(bundled_editor)), str(int(browser_host))],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def test_a_release_with_the_helper_must_ship_it_and_its_notices(self):
        result = self.validate(dictate=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        for member in ("bin/cagents-dictate", "share/doc/cagents/THIRD-PARTY-NOTICES"):
            with self.subTest(missing=member):
                original = (self.root / member).stat().st_mode
                (self.root / member).unlink()
                self.assertIn("missing", self.validate(dictate=True).stderr)
                self.write(member, original & 0o777)

    def test_the_helper_must_be_a_nonempty_executable(self):
        (self.root / "bin/cagents-dictate").chmod(0o644)
        self.assertIn("missing executable permissions", self.validate(dictate=True).stderr)
        self.write("bin/cagents-dictate", 0o755, "")
        self.assertIn("empty binary", self.validate(dictate=True).stderr)

    def test_a_release_from_before_the_helper_has_neither(self):
        self.assertIn("unexpected", self.validate(dictate=False).stderr)
        (self.root / "bin/cagents-dictate").unlink()
        (self.root / "share/doc/cagents/THIRD-PARTY-NOTICES").unlink()
        result = self.validate(dictate=False)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_release_from_before_bundling_the_editor_has_no_editor_members(self):
        self.assertIn("unexpected", self.validate(dictate=True, bundled_editor=False).stderr)
        for member in self.editor_members:
            (self.root / member).unlink()
        result = self.validate(dictate=True, bundled_editor=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("missing", self.validate(dictate=True).stderr)

    def test_full_release_requires_a_regular_executable_editor(self):
        editor = self.root / "bin/ceditor"
        editor.unlink()
        self.assertIn("missing", self.validate(dictate=True).stderr)
        editor.symlink_to("cagents-ui")
        self.assertIn("non-regular file member", self.validate(dictate=True).stderr)
        editor.unlink()
        self.write("bin/ceditor", 0o644)
        self.assertIn("missing executable permissions", self.validate(dictate=True).stderr)

    browser_runtime = (
        "libcef.so", "icudtl.dat", "v8_context_snapshot.bin", "resources.pak",
        "chrome_100_percent.pak", "chrome_200_percent.pak", "locales/en-US.pak",
    )

    def write_browser_tree(self):
        self.write("bin/browser/cagents-browser", 0o755)
        for name in (*self.browser_runtime, "libvulkan.so.1", "vk_swiftshader_icd.json",
                     "locales/de.pak"):
            self.write(f"bin/browser/{name}", 0o644)
        self.write("share/doc/cagents/CEF-CREDITS.html", 0o644)

    def test_a_release_with_the_browser_host_ships_its_runtime_by_plain_names(self):
        self.write_browser_tree()
        result = self.validate(dictate=True, browser_host=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        # A release from before the host must not carry it.
        self.assertIn("unexpected", self.validate(dictate=True).stderr)
        for relative in ("bin/browser/cagents-browser", "share/doc/cagents/CEF-CREDITS.html",
                         *(f"bin/browser/{name}" for name in self.browser_runtime)):
            with self.subTest(missing=relative):
                path = self.root / relative
                text, mode = path.read_text(), path.stat().st_mode & 0o777
                path.unlink()
                self.assertIn("missing", self.validate(dictate=True, browser_host=True).stderr)
                self.write(relative, mode, text)
        self.assertEqual(self.validate(dictate=True, browser_host=True).returncode, 0)

    def test_the_browser_tree_admits_only_plain_files_with_their_modes(self):
        self.write_browser_tree()
        for change, message in (
            (lambda: self.write("bin/browser/.hidden", 0o644), "unexpected"),
            (lambda: self.write("bin/browser/swiftshader/libvk.so", 0o644), "unexpected"),
            (lambda: self.write("bin/browser/locales/fr/x.pak", 0o644), "unexpected"),
            (lambda: self.write("bin/browser/chrome-sandbox", 0o644), "must not ship chrome-sandbox"),
            (lambda: self.write("bin/browser/CREDITS.html", 0o644), "must not ship CREDITS.html"),
            (lambda: self.write("bin/browser/archive.json", 0o644), "must not ship archive.json"),
            (lambda: self.write("bin/browser/include/cef_app.h", 0o644), "unexpected"),
            (lambda: (self.root / "bin/browser/cagents-browser").chmod(0o644), "invalid browser host"),
            (lambda: (self.root / "bin/browser/libcef.so").chmod(0o755), "invalid browser runtime member"),
            (lambda: (self.root / "bin/browser/libextra.so").symlink_to("libcef.so"),
             "invalid browser runtime member"),
        ):
            with self.subTest(message=message):
                saved = self.work / "saved"
                shutil.copytree(self.root, saved, symlinks=True)
                try:
                    change()
                    result = self.validate(dictate=True, browser_host=True)
                finally:
                    shutil.rmtree(self.root)
                    saved.rename(self.root)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
        self.assertEqual(self.validate(dictate=True, browser_host=True).returncode, 0)


if __name__ == "__main__":
    unittest.main()
