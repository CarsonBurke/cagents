#!/usr/bin/env python3
"""The pinned CEF distribution's preparation, from a fixture archive served
over file:// so nothing is downloaded."""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
import unittest.mock
import urllib.error


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader
NAME = "cef_binary_fixture_linux64_minimal"
RUNTIME = {
    "Release/libcef.so": b"libcef",
    "Release/libvk_swiftshader.so": b"swiftshader",
    "Release/v8_context_snapshot.bin": b"snapshot",
    "Resources/icudtl.dat": b"icu",
    "Resources/resources.pak": b"resources",
    "Resources/locales/en-US.pak": b"english",
    "Resources/locales/de.pak": b"german",
    "include/cef_api_versions.h": b"#define CEF_API_VERSION_LAST CEF_API_VERSION_15800\n",
    "CREDITS.html": b"<html>credits</html>",
    "tests/ignored.txt": b"not kept",
}


def load():
    return script_loader.load_repo_script(ROOT, "scripts/cef-dist", name="cef_dist", register=False)


class CefDist(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cef-dist-", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.mirror = self.directory / "mirror"
        self.mirror.mkdir()
        self.root = self.directory / "cache"
        self.cef = load()
        self.cef.ARCHIVE = NAME + ".tar.bz2"
        self.cef.strip = lambda path: None
        self.downloads = 0
        download = self.cef.download

        def counted(name, into):
            self.downloads += 1
            return download(name, into)

        self.cef.download = counted
        self.environment = contextlib.ExitStack()
        self.addCleanup(self.environment.close)
        self.environment.enter_context(
            unittest.mock.patch.dict(os.environ, {"CEF_DOWNLOAD_URL": self.mirror.as_uri()})
        )
        self.serve()

    def serve(self, links=()):
        """Writes the fixture archive, with symlinks `links` (name, target),
        and pins its digest."""
        buffer = io.BytesIO()
        with tarfile.open(fileobj=buffer, mode="w:bz2") as archive:
            for member, content in RUNTIME.items():
                entry = tarfile.TarInfo(f"{NAME}/{member}")
                entry.size = len(content)
                archive.addfile(entry, io.BytesIO(content))
            for member, target in links:
                entry = tarfile.TarInfo(f"{NAME}/{member}")
                entry.type = tarfile.SYMTYPE
                entry.linkname = target
                archive.addfile(entry)
        (self.mirror / self.cef.ARCHIVE).write_bytes(buffer.getvalue())
        self.cef.SHA256 = {"linux64": hashlib.sha256(buffer.getvalue()).hexdigest()}

    def failure(self, function, *arguments):
        with contextlib.redirect_stderr(io.StringIO()) as error, self.assertRaises(SystemExit):
            function(*arguments)
        return error.getvalue()

    def test_prepares_a_flat_runtime_and_records_every_file(self):
        prepared = self.cef.ensure(self.root)
        self.assertEqual(prepared, self.cef.directory(self.root))
        self.assertEqual((prepared / "libcef.so").read_bytes(), b"libcef")
        self.assertEqual((prepared / "locales/de.pak").read_bytes(), b"german")
        self.assertTrue((prepared / "CREDITS.html").is_file())
        self.assertFalse((prepared / "tests").exists())
        marker = json.loads((prepared / "archive.json").read_text())
        self.assertEqual(marker["sha256"], self.cef.SHA256["linux64"])
        self.assertEqual(
            marker["files"]["locales/en-US.pak"],
            {"size": 7, "sha256": hashlib.sha256(b"english").hexdigest()},
        )
        self.assertNotIn("archive.json", marker["files"])
        self.cef.verify(prepared)
        # Prepared once: the next build links it as it is.
        self.assertEqual(self.cef.ensure(self.root), prepared)
        self.assertEqual(self.downloads, 1)

    def test_a_copy_that_lost_a_file_is_prepared_again(self):
        prepared = self.cef.ensure(self.root)
        (prepared / "locales/de.pak").unlink()
        self.assertFalse(self.cef.prepared(prepared))
        self.assertIn("not a prepared CEF distribution", self.failure(self.cef.verify, prepared))
        self.assertEqual(self.cef.ensure(self.root), prepared)
        self.assertEqual(self.downloads, 2)
        self.assertEqual((prepared / "locales/de.pak").read_bytes(), b"german")

    def test_a_copy_from_before_files_were_recorded_is_prepared_again(self):
        prepared = self.cef.ensure(self.root)
        marker = json.loads((prepared / "archive.json").read_text())
        del marker["files"]
        (prepared / "archive.json").write_text(json.dumps(marker))
        self.assertFalse(self.cef.prepared(prepared))
        self.cef.ensure(self.root)
        self.assertEqual(self.downloads, 2)
        self.assertTrue(self.cef.prepared(prepared))

    def test_verify_refuses_changed_added_or_linked_files(self):
        prepared = self.cef.ensure(self.root)
        with (prepared / "resources.pak").open("r+b") as file:
            file.write(b"R")
        # Same size, so a build still links it; a package must not carry it.
        self.assertTrue(self.cef.prepared(prepared))
        self.assertIn("differs from what was prepared: resources.pak",
                      self.failure(self.cef.verify, prepared))
        (prepared / "resources.pak").write_bytes(b"resources")
        self.cef.verify(prepared)
        (prepared / "locales/fr.pak").write_bytes(b"french")
        self.assertIn("locales/fr.pak", self.failure(self.cef.verify, prepared))
        (prepared / "locales/fr.pak").unlink()
        (prepared / "libEGL.so").symlink_to("libcef.so")
        self.assertIn("has a symlink, libEGL.so", self.failure(self.cef.verify, prepared))

    def test_an_archive_with_a_symlink_is_refused_and_leaves_nothing_prepared(self):
        self.serve(links=(("Release/libGLESv2.so", "libcef.so"),))
        self.assertIn("has a symlink, libGLESv2.so", self.failure(self.cef.ensure, self.root))
        destination = self.cef.directory(self.root)
        self.assertFalse(destination.exists())
        self.assertEqual([path.name for path in destination.parent.iterdir()], [])

    def test_a_download_the_server_refuses_for_a_moment_is_tried_again(self):
        def answers(*errors):
            left = list(errors)

            def urlopen(url, timeout):
                if left:
                    raise left.pop(0)
                return io.BytesIO(b"cef")

            waited = []
            with unittest.mock.patch.object(self.cef.urllib.request, "urlopen", urlopen), \
                    unittest.mock.patch.object(self.cef.time, "sleep", waited.append):
                try:
                    path, digest = self.cef.download("cef.tar.bz2", self.directory)
                except OSError as error:
                    return error, waited
            self.assertEqual(path.read_bytes(), b"cef")
            self.assertEqual(digest, hashlib.sha256(b"cef").hexdigest())
            return None, waited

        def status(code):
            return urllib.error.HTTPError("https://cef.example", code, "refused", {}, None)

        reset = urllib.error.URLError(ConnectionResetError())
        self.assertEqual(answers(status(502), reset, TimeoutError()), (None, [1, 2, 4]))
        gone = status(404)
        self.assertEqual(answers(gone), (gone, []))
        busy = [status(503) for _ in range(8)]
        self.assertEqual(answers(*busy), (busy[-1], [1, 2, 4, 8, 16, 32, 64]))

    def test_a_digest_other_than_the_pinned_one_is_refused(self):
        self.cef.SHA256 = {"linux64": "0" * 64}
        self.assertIn("is pinned", self.failure(self.cef.ensure, self.root))
        self.assertFalse(self.cef.directory(self.root).exists())


if __name__ == "__main__":
    unittest.main()
