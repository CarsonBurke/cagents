"""Contracts for scripts/release-metadata."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SCRIPT = ROOT / "scripts" / "release-metadata"
metadata = script_loader.load_script("release_metadata", SCRIPT)

VERSION = "1.2.3"
COMMIT = "a" * 40
ARCHIVE = f"cagents-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"


def run(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["python3", "-I", str(SCRIPT), *args], check=check, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )


class ReleaseMetadata(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.release = self.root / "release"
        self.release.mkdir()
        for name, content in ((ARCHIVE, b"archive"), ("install.sh", b"#!/bin/sh\n"), ("SHA256SUMS", b"sums\n")):
            (self.release / name).write_bytes(content)

    def write(self, *extra: str, check: bool = True) -> subprocess.CompletedProcess:
        return run("write", "--dir", str(self.release), "--version", VERSION,
                   "--source-commit", COMMIT, "--protocol", "196", *extra, check=check)

    def test_written_metadata_lists_every_file_and_checks(self):
        notes = self.root / "notes.md"
        notes.write_text("### New\n- Updates install with one click\n")
        printed = self.write("--notes", str(notes)).stdout.strip()
        raw = (self.release / "release-metadata.json").read_bytes()
        self.assertEqual(printed, hashlib.sha256(raw).hexdigest())
        written = json.loads(raw)
        self.assertEqual(written["schema_version"], 2)
        self.assertEqual(written["protocol"], 196)
        self.assertEqual(written["notes"], notes.read_text())
        self.assertEqual(written["assets"]["install.sh"],
                         {"size": 10, "sha256": hashlib.sha256(b"#!/bin/sh\n").hexdigest()})
        self.assertEqual(sorted(written["assets"]), sorted(["SHA256SUMS", ARCHIVE, "install.sh"]))
        self.assertEqual(written["targets"][0]["products"],
                         {"cagents": {"archive": ARCHIVE, "installer": "install.sh", "checksums": "SHA256SUMS"}})
        self.assertEqual(run("check", "--dir", str(self.release), "--version", VERSION,
                             "--source-commit", COMMIT).stdout.strip(), printed)

        compact = json.dumps(written, separators=(",", ":")).encode()
        (self.release / "release-metadata.json").write_bytes(compact)
        self.assertEqual(run("check", "--dir", str(self.release)).stdout.strip(),
                         hashlib.sha256(compact).hexdigest())

    def test_check_enforces_the_installed_updaters_byte_limit(self):
        self.write()
        path = self.release / "release-metadata.json"
        raw = path.read_bytes().ljust(4 * 1024 * 1024)
        path.write_bytes(raw)
        self.assertEqual(run("check", "--dir", str(self.release)).stdout.strip(),
                         hashlib.sha256(raw).hexdigest())

        path.write_bytes(raw + b" ")
        refused = run("check", "--dir", str(self.release), check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("release-metadata.json exceeds 4194304 bytes", refused.stderr)

    def test_a_published_release_lists_every_product(self):
        for name in (f"cagents_{VERSION}_amd64.deb", f"cagents-browserless-{VERSION}-x86_64-unknown-linux-gnu.tar.gz",
                     "SHA256SUMS-browserless", f"ceditor-{VERSION}-x86_64-unknown-linux-gnu.tar.gz",
                     "SHA256SUMS-ceditor"):
            (self.release / name).write_bytes(b"payload")
        self.write()
        products = json.loads((self.release / "release-metadata.json").read_bytes())["targets"][0]["products"]
        self.assertEqual(sorted(products), ["cagents", "cagents-browserless", "ceditor"])
        self.assertEqual(products["cagents"]["deb"], f"cagents_{VERSION}_amd64.deb")
        self.assertNotIn("deb", products["cagents-browserless"])

    def assert_archive_requires_checksums(self, product, checksums):
        (self.release / f"{product}-{VERSION}-x86_64-unknown-linux-gnu.tar.gz").write_bytes(b"archive")
        path = self.release / "release-metadata.json"
        refused = self.write(check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn(checksums, refused.stderr)
        self.assertFalse(path.exists())

        manifest = self.release / checksums
        manifest.write_bytes(b"checksums")
        self.write()
        stale = json.loads(path.read_bytes())
        del stale["assets"][checksums]
        path.write_text(json.dumps(stale))
        manifest.unlink()
        refused = run("check", "--dir", str(self.release), check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn(checksums, refused.stderr)

    def test_a_browserless_archive_requires_its_checksum_file(self):
        self.assert_archive_requires_checksums("cagents-browserless", "SHA256SUMS-browserless")

    def test_a_ceditor_archive_requires_its_checksum_file(self):
        self.assert_archive_requires_checksums("ceditor", "SHA256SUMS-ceditor")

    def test_a_linux_release_names_no_macos_target(self):
        self.write()
        targets = json.loads((self.release / "release-metadata.json").read_bytes())["targets"]
        self.assertEqual([target["target"] for target in targets], ["x86_64-unknown-linux-gnu"])

    def test_a_release_with_the_macos_archive_names_its_target(self):
        darwin = f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz"
        for name in (darwin, "install-macos.sh", "SHA256SUMS-macos"):
            (self.release / name).write_bytes(b"payload")
        self.write()
        written = json.loads((self.release / "release-metadata.json").read_bytes())
        linux, macos = written["targets"]
        self.assertEqual(linux["products"]["cagents"]["archive"], ARCHIVE)
        self.assertEqual(macos, {
            "target": "aarch64-apple-darwin", "os": "macos", "architecture": "aarch64",
            "products": {"cagents": {"archive": darwin, "installer": "install-macos.sh",
                                     "checksums": "SHA256SUMS-macos"}},
        })
        self.assertIn(darwin, written["assets"])
        self.assertEqual(run("check", "--dir", str(self.release)).returncode, 0)

    def test_a_partial_macos_release_is_refused(self):
        (self.release / f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz").write_bytes(b"payload")
        refused = self.write(check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("install-macos.sh", refused.stderr)
        self.assertFalse((self.release / "release-metadata.json").exists())

    def test_a_macos_only_release_writes_checks_and_builds_a_feed(self):
        macos = self.root / "macos-only"
        macos.mkdir()
        darwin = f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz"
        for name in (darwin, "install-macos.sh", "SHA256SUMS-macos"):
            (macos / name).write_bytes(b"payload")
        written_hash = run("write", "--dir", str(macos), "--version", VERSION,
                           "--source-commit", COMMIT, "--protocol", "332").stdout.strip()
        written = json.loads((macos / "release-metadata.json").read_bytes())
        self.assertEqual(written["targets"], [{
            "target": "aarch64-apple-darwin", "os": "macos", "architecture": "aarch64",
            "products": {"cagents": {"archive": darwin, "installer": "install-macos.sh",
                                     "checksums": "SHA256SUMS-macos"}},
        }])
        self.assertEqual(run("check", "--dir", str(macos), "--version", VERSION,
                             "--source-commit", COMMIT).stdout.strip(), written_hash)
        # Strict Actions inventories still refuse macOS-only bundles.
        for profile in ("linux", "desktop"):
            refused = run("check", "--dir", str(macos), "--require-assets", profile, check=False)
            self.assertEqual(refused.returncode, 1)
        # A signed macOS-only bundle can lay out a file feed.
        (macos / "release-metadata.json.sig").write_text("macos-signature")
        feed = self.root / "macos-feed"
        self.assertIn(f"now offers {VERSION}", run("feed", "--dir", str(macos), "--feed", str(feed)).stdout)
        self.assertEqual((feed / f"download/v{VERSION}" / darwin).read_bytes(), b"payload")
        self.assertEqual(json.loads((feed / "latest/download/release-metadata-2.json").read_bytes())["version"],
                         VERSION)
        # A stray partial Linux file alongside macOS files is still refused.
        (macos / "release-metadata.json").unlink()
        (macos / "release-metadata.json.sig").unlink()
        (macos / "install.sh").write_bytes(b"#!/bin/sh\n")
        refused = run("write", "--dir", str(macos), "--version", VERSION,
                      "--source-commit", COMMIT, "--protocol", "332", check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("SHA256SUMS", refused.stderr)

    def test_android_assets_include_both_names_and_the_checksums(self):
        apk, alias = f"cagents-android-{VERSION}.apk", "cagents-android.apk"
        for name in (apk, alias):
            (self.release / name).write_bytes(b"fixture APK")
        sha = hashlib.sha256(b"fixture APK").hexdigest()
        checksums = self.release / "SHA256SUMS-android"
        checksums.write_text(f"{sha}  {apk}\n{sha}  {alias}\n")
        self.write()
        assets = json.loads((self.release / "release-metadata.json").read_bytes())["assets"]
        self.assertEqual(assets[apk], assets[alias])
        self.assertEqual(assets[apk]["sha256"], sha)
        self.assertIn(checksums.name, assets)
        run("check", "--dir", str(self.release))

    def test_android_assets_refuse_a_partial_wrong_version_or_mismatched_set(self):
        apk, alias = f"cagents-android-{VERSION}.apk", "cagents-android.apk"
        (self.release / alias).write_bytes(b"wrong alias")
        self.assertIn(apk, self.write(check=False).stderr)
        (self.release / f"cagents-android-1.2.2.apk").write_bytes(b"wrong version")
        self.assertIn(apk, self.write(check=False).stderr)
        (self.release / "cagents-android-1.2.2.apk").unlink()
        (self.release / apk).write_bytes(b"fixture APK")
        (self.release / "SHA256SUMS-android").write_text("invalid\n")
        self.assertIn("differs from", self.write(check=False).stderr)
        (self.release / alias).write_bytes(b"fixture APK")
        self.assertIn("does not match the two APKs", self.write(check=False).stderr)
        self.assertFalse((self.release / "release-metadata.json").exists())

    def test_a_linux_appimage_needs_its_identical_versioned_and_stable_names(self):
        image = self.release / f"cagents-{VERSION}-x86_64.AppImage"
        alias = self.release / "cagents-x86_64.AppImage"
        image.write_bytes(b"AppImage fixture")
        refused = self.write(check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn(alias.name, refused.stderr)

        alias.write_bytes(b"another image")
        refused = self.write(check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("differs from the versioned AppImage", refused.stderr)

        alias.write_bytes(image.read_bytes())
        self.write()
        written = json.loads((self.release / "release-metadata.json").read_bytes())
        self.assertEqual(written["assets"][image.name], written["assets"][alias.name])
        self.assertEqual(written["targets"][0]["products"]["cagents"]["archive"], ARCHIVE)
        self.assertEqual(run("check", "--dir", str(self.release)).returncode, 0)

    def desktop_inputs(self, version: str) -> tuple[Path, Path, Path]:
        """What the Actions build jobs hand over to be signed as VERSION."""
        linux, macos, files = (self.root / version / name for name in ("linux", "macos", "files"))
        for directory in (linux, macos, files):
            directory.mkdir(parents=True)

        def fill(directory: Path, checksums: str, names: set[str]):
            for name in names:
                (directory / name).write_bytes(b"payload")
            sha256 = hashlib.sha256(b"payload").hexdigest()
            (directory / checksums).write_text("".join(f"{sha256}  {name}\n" for name in sorted(names)))
        editor = f"ceditor-{version}-{metadata.TARGET}.tar.gz"
        fill(linux, "SHA256SUMS-ceditor", {editor})
        editor_sums = (linux / "SHA256SUMS-ceditor").read_text()
        fill(linux, "SHA256SUMS", {editor, f"cagents-{version}-{metadata.TARGET}.tar.gz", f"cagents_{version}_amd64.deb",
                                   f"cagents-{version}-sizes.txt", "install.sh", *metadata.appimage_names(version)})
        with (linux / "SHA256SUMS").open("a") as sums:
            sums.write(f"{hashlib.sha256(editor_sums.encode()).hexdigest()}  SHA256SUMS-ceditor\n")
        fill(macos, "SHA256SUMS-macos", metadata.macos_checksum_members(version))
        run("write", "--dir", str(linux), "--version", version, "--source-commit", COMMIT, "--protocol", "332")
        return linux, macos, files

    def test_a_complete_release_has_file_lists_and_pieces_from_0_2_20_on(self):
        for version in ("0.2.19", "0.2.20", "0.3.0"):
            linux, macos, files = self.desktop_inputs(version)
            output = self.root / version / "release"

            def assemble(check: bool = True, lists: tuple[str, ...] = ("--files", str(files))):
                return run("assemble", "--linux", str(linux), "--macos", str(macos), *lists, "--output", str(output),
                           "--version", version, "--source-commit", COMMIT, check=check)
            names = [f"cagents-{version}-{target}.{kind}" for target in ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin")
                     for kind in ("files.json", "pieces")]
            for name in names:
                (files / name).write_bytes(name.encode())
            with self.subTest(version=version):
                if version == "0.2.19":
                    self.assertIn("unexpected assets (cagents-0.2.19-", assemble(check=False).stderr)
                    assemble(lists=())
                    (output / names[0]).write_bytes(b"list")
                    (output / "release-metadata.json").unlink()
                    run("write", "--dir", str(output), "--version", version, "--source-commit", COMMIT, "--protocol", "332")
                    refused = run("check", "--dir", str(output), "--require-assets", "desktop", check=False)
                    self.assertIn(f"unexpected assets ({names[0]})", refused.stderr)
                    continue
                self.assertIn(f"missing assets ({', '.join(sorted(names))})", assemble(check=False, lists=()).stderr)
                (files / names[1]).unlink()
                self.assertIn(f"missing assets ({names[1]})", assemble(check=False).stderr)
                self.assertFalse(output.exists())
                (files / names[1]).write_bytes(b"pieces")
                assemble()
                run("check", "--dir", str(output), "--require-assets", "desktop")
                assets = json.loads((output / "release-metadata.json").read_bytes())["assets"]
                self.assertEqual(assets[names[1]], {"size": 6, "sha256": hashlib.sha256(b"pieces").hexdigest()})
                # What an older updater looks up by name is as it was.
                self.assertNotIn(names[0], (output / "SHA256SUMS").read_text())

    def test_the_metadata_of_a_complete_bundle_gets_its_final_notes_without_the_bundle(self):
        version = "0.2.20"
        linux, macos, files = self.desktop_inputs(version)
        for target in ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin"):
            for kind in ("files.json", "pieces"):
                (files / f"cagents-{version}-{target}.{kind}").write_bytes(b"made of the archive")
        bundle, alone = self.root / "complete", self.root / "release-metadata.json"
        run("assemble", "--linux", str(linux), "--macos", str(macos), "--files", str(files), "--output", str(bundle),
            "--version", version, "--source-commit", COMMIT)
        original = (bundle / "release-metadata.json").read_bytes()
        alone.write_bytes(original)
        exact = ("--metadata", str(alone), "--version", version, "--source-commit", COMMIT)
        self.assertEqual(run("check-listed", *exact).stdout.strip(), hashlib.sha256(original).hexdigest())
        notes = self.root / "notes.md"
        notes.write_text("- Final notes\n")
        digest = run("renote", *exact, "--notes", str(notes)).stdout.strip()
        self.assertEqual(digest, hashlib.sha256(alone.read_bytes()).hexdigest())
        self.assertEqual(json.loads(alone.read_bytes()), json.loads(original) | {"notes": "- Final notes\n"})
        # Beside the bundle's own files it is their metadata, compared with each.
        shutil.copyfile(alone, bundle / "release-metadata.json")
        whole = ("check", "--dir", str(bundle), "--version", version, "--source-commit", COMMIT, "--require-assets", "desktop")
        self.assertEqual(run(*whole).stdout.strip(), digest)
        (bundle / "install.sh").write_bytes(b"another")
        self.assertIn("does not match", run(*whole, check=False).stderr)

        listed = json.loads(alone.read_bytes())
        for change, message in (
            (listed | {"version": "0.2.21"}, "0.2.21"),
            (listed | {"source_commit": "b" * 40}, "another source commit"),
            (listed | {"assets": {name: asset for name, asset in listed["assets"].items() if name != "install.sh"}},
             "missing assets (install.sh)"),
            (listed | {"assets": listed["assets"] | {"extra": {"size": 1, "sha256": "0" * 64}}}, "unexpected assets (extra)"),
            (listed | {"assets": listed["assets"] | {"install.sh": {"size": 1, "sha256": "short"}}}, "install.sh without"),
            (listed | {"assets": listed["assets"] | {"Cagents-arm64.dmg": {"size": 1, "sha256": "0" * 64}}},
             "Cagents-arm64.dmg differs"),
            (listed | {"protocol": 0}, "protocol must be"),
            (listed | {"notes": "x" * (64 * 1024 + 1)}, "release notes exceed"),
            (listed | {"targets": []}, "not the metadata of the files"),
            (listed | {"repository": "somebody/else"}, "not the metadata of the files"),
            (listed | {"extra": True}, "not the metadata of the files"),
        ):
            with self.subTest(message=message):
                alone.write_bytes(metadata.encode(change))
                for command in (("check-listed", *exact), ("renote", *exact, "--notes", str(notes))):
                    refused = run(*command, check=False)
                    self.assertEqual(refused.returncode, 1)
                    self.assertIn(message, refused.stderr)
        alone.write_text(json.dumps(listed, indent=7))
        self.assertIn("not the metadata of the files it lists", run("check-listed", *exact, check=False).stderr)

    def test_check_refuses_a_changed_added_or_removed_file(self):
        self.write()
        for change, message in (
            (lambda: (self.release / "install.sh").write_bytes(b"#!/bin/sh\nevil\n"), "does not match"),
            (lambda: (self.release / "extra.txt").write_bytes(b"extra"), "extra.txt"),
            (lambda: (self.release / "SHA256SUMS").unlink(), "needs"),
        ):
            with self.subTest(message=message):
                saved = {path.name: path.read_bytes() for path in self.release.iterdir()}
                change()
                result = run("check", "--dir", str(self.release), check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stderr)
                for path in self.release.iterdir():
                    path.unlink()
                for name, content in saved.items():
                    (self.release / name).write_bytes(content)

    def test_check_refuses_another_version_commit_or_schema(self):
        self.write()
        self.assertIn("names version", run("check", "--dir", str(self.release), "--version", "1.2.4",
                                           check=False).stderr)
        self.assertIn("another source commit", run("check", "--dir", str(self.release), "--source-commit",
                                                   "b" * 40, check=False).stderr)
        path = self.release / "release-metadata.json"
        old = json.loads(path.read_bytes())
        old["schema_version"] = 1
        path.write_text(json.dumps(old))
        self.assertIn("not schema 2", run("check", "--dir", str(self.release), check=False).stderr)

    def test_check_rejects_float_and_boolean_encodings_for_integer_fields(self):
        (self.release / ARCHIVE).write_bytes(b"x")
        self.write()
        path = self.release / "release-metadata.json"
        raw = path.read_bytes()
        for field, value in (("schema_version", 2.0), ("size", 1.0), ("size", True)):
            with self.subTest(field=field, value=value):
                metadata = json.loads(raw)
                target = metadata if field == "schema_version" else metadata["assets"][ARCHIVE]
                target[field] = value
                path.write_text(json.dumps(metadata))
                result = run("check", "--dir", str(self.release), check=False)
                self.assertEqual(result.returncode, 1)

    def test_check_rejects_duplicate_json_fields(self):
        self.write()
        path = self.release / "release-metadata.json"
        raw = path.read_text()
        duplicate = raw.replace('"schema_version": 2,', '"schema_version": 2,\n  "schema_version": 2,', 1)
        self.assertNotEqual(duplicate, raw)
        path.write_text(duplicate)
        result = run("check", "--dir", str(self.release), check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("duplicate JSON field", result.stderr)

    def test_check_requires_utf8_json_without_a_byte_order_mark(self):
        self.write()
        path = self.release / "release-metadata.json"
        raw = path.read_text(encoding="utf-8")
        for encoding in ("utf-8-sig", "utf-16", "utf-32"):
            with self.subTest(encoding=encoding):
                path.write_bytes(raw.encode(encoding))
                result = run("check", "--dir", str(self.release), check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn("not UTF-8 JSON", result.stderr)

    def test_write_refuses_bad_input(self):
        cases = (
            (("--version", "v1.2.3"), "stable semantic version"),
            (("--version", "1.2.3-rc.1"), "stable semantic version"),
            (("--version", "1.2.3\n"), "stable semantic version"),
            (("--version", "18446744073709551616.2.3"), "stable semantic version"),
            (("--source-commit", "abc"), "full lowercase SHA-1"),
            (("--source-commit", COMMIT + "\n"), "full lowercase SHA-1"),
            (("--protocol", "0"), "protocol"),
        )
        for override, message in cases:
            with self.subTest(message=message, override=override):
                arguments = {"--version": VERSION, "--source-commit": COMMIT, "--protocol": "196"}
                arguments[override[0]] = override[1]
                flat = [item for pair in arguments.items() for item in pair]
                result = run("write", "--dir", str(self.release), *flat, check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stderr)
        (self.release / "empty").write_bytes(b"")
        result = self.write(check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("release file is empty: empty", result.stderr)

    def test_write_refuses_newlines_in_payload_and_metadata_names(self):
        for name in ("payload\n", "release-metadata-2.json\n"):
            with self.subTest(name=name):
                path = self.release / name
                path.write_bytes(b"fixture payload")
                result = self.write(check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn("release file is not a plainly named regular file", result.stderr)
                self.assertFalse((self.release / "release-metadata.json").exists())
                path.unlink()

    def test_write_and_check_use_the_updaters_stable_version_range(self):
        version = "18446744073709551615.18446744073709551615.18446744073709551615"
        (self.release / ARCHIVE).rename(self.release / ARCHIVE.replace(VERSION, version))
        self.write("--version", version)
        result = run("check", "--dir", str(self.release), "--version", version)
        self.assertEqual(result.returncode, 0)

        path = self.release / "release-metadata.json"
        written = json.loads(path.read_bytes())
        for invalid in ("18446744073709551616.2.3", version + "\n", 123):
            with self.subTest(version=invalid):
                written["version"] = invalid
                path.write_text(json.dumps(written))
                result = run("check", "--dir", str(self.release), check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn("stable semantic version", result.stderr)
                self.assertNotIn("Traceback", result.stderr)

    def test_write_never_replaces_metadata(self):
        self.write()
        result = self.write(check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("already exists", result.stderr)

    def repository(self):
        """An empty Git repository, and a function that runs Git in it."""
        repository = self.root / "repository"
        environment = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
                       "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid"}

        def git(*args):
            subprocess.run(["git", "-C", str(repository), *args], check=True, env=environment,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        repository.mkdir()
        git("init", "-q")
        return repository, git

    def commit(self, git, repository, subject, *paths, content="change"):
        """Commits SUBJECT changing PATHS, or nothing without them."""
        for path in paths:
            (repository / path).parent.mkdir(parents=True, exist_ok=True)
            (repository / path).write_text(content + subject)
            git("add", "--", path)
        git("commit", "-q", "--allow-empty", "-m", subject)

    def test_notes_group_features_fixes_and_speedups(self):
        repository, git = self.repository()
        git("commit", "-q", "--allow-empty", "-m", "feat: the previous release")
        git("tag", "v1.2.10")
        for subject in ("chore: bump", "fix(chat): keep drafts across a restart (#2)",
                        "feat(update)!: update from the app (#1)", "perf: draw less (#3)", "docs: explain"):
            git("commit", "-q", "--allow-empty", "-m", subject)
        for tag in ("v1.2.9", "v1.2.12", "v1.2.11-rc1", "update-status"):
            git("tag", tag)
        git("tag", "-a", "v1.2.11", "-m", "v1.2.11", "-m", "Notes-since: v1.2.10")
        expected = ("### New\n- Update from the app (#1)\n\n### Fixed\n"
                    "- Keep drafts across a restart (#2)\n\n### Faster\n- Draw less (#3)\n")
        for options in (("--from", "v1.2.10"), ("--version", "1.2.11")):
            with self.subTest(options=options):
                printed = run("notes", "--repository", str(repository), "--to", "HEAD", *options).stdout
                self.assertEqual(printed, expected)

    def test_notes_list_plain_subjects_and_leave_out_what_no_one_installs(self):
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        git("tag", "v1.0.0")
        for subject, *paths in (
            ("fix(ui): keep a draft (#9)", "crates/ui/src/draft.rs"),
            ("Attach any file to a chat (#8)", "crates/ui/src/attach.rs", "tests/fixtures/attach.json"),
            ("test(ui): count widgets (#7)", "crates/ui/src/tests.rs"),
            ("fix(release): refuse a stale cut (#6)", "scripts/release"),
            ("Summarize the 0.9.9 release for the website (#5)", "website/releases.json"),
            ("Keep v0.9.8 eligible for live updates (#4)", "Cargo.toml"),
            ("Give the terminal tests a readable colour (#3)", "crates/host/src/colour_tests.rs"),
            ("Configure and test phone alerts from the CLI (#12)", "src/control/mobile_notify.rs"),
            ("Restore live updates from the published v0.2.4 protocol (#11)", "src/update.rs"),
            ("Change the bundled skill (#13)", "assets/skills/cagents/SKILL.md"),
            ("Wait for each login probe in the recovery test (#14)", "src/login.rs"),
            ("Lint tests while building them (#15)", "src/lint.rs"),
            ("Fix a startup crash after updating from v0.2.9 (#16)", "src/main.rs"),
            ("Let the fixture device borrow a user manager (#17)", "src/device.rs"),
            ("Update two chat tests for the picker (#2)", "crates/ui/src/chat/tests.rs", "crates/ui/src/view_tests.rs"),
            ("Explain fixtures in the guide (#1)", "docs/guide.md", "README.md"),
            ("Pace every frame to the display (#0)", "vendor/winit/src/pace.rs"),
            ("perf(diff): diff large files faster (#10)", "crates/ui/src/diff.rs"),
        ):
            self.commit(git, repository, subject, *paths)
        printed = run("notes", "--repository", str(repository), "--to", "HEAD", "--version", "1.0.1").stdout
        self.assertEqual(printed, "### Fixed\n- Keep a draft (#9)\n\n### Changed\n- Pace every frame to the display (#0)\n"
                         "- Let the fixture device borrow a user manager (#17)\n"
                         "- Fix a startup crash after updating from v0.2.9 (#16)\n"
                         "- Change the bundled skill (#13)\n- Restore live updates from the published v0.2.4 protocol (#11)\n"
                         "- Configure and test phone alerts from the CLI (#12)\n- Attach any file to a chat (#8)\n\n"
                         "### Faster\n- Diff large files faster (#10)\n")

    def test_notes_lead_with_the_released_sources_curated_summary(self):
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        git("tag", "v1.0.0")
        entry = {"tag": "v1.0.1", "date": "2026-01-02", "headline": "Attach files.", "new": ["Attach any file."],
                 "fixed": ["Drafts stay."], "install": ["An AppImage."]}
        (repository / "website").mkdir()
        (repository / "website/releases.json").write_text(json.dumps([entry]))
        git("add", "website/releases.json")
        git("commit", "-q", "-m", "Summarize the release for the website (#2)")
        self.commit(git, repository, "Attach any file to a chat (#3)", "src/attach.rs")
        git("tag", "-a", "v1.0.1", "-m", "v1.0.1", "-m", "Notes-since: v1.0.0")
        # Main may have moved on, or lost the entry: the tagged source decides.
        (repository / "website/releases.json").write_text("[]")
        git("commit", "-q", "-am", "Drop the summary")
        summary = (self.summaries([entry]), "1.0.1")
        lead = run("summary", "--releases", str(summary[0]), "--version", summary[1]).stdout
        self.assertTrue(lead.startswith("Attach files\\.\n\n### New\n- Attach any file\\.\n\n### Fixed\n"), lead)
        self.assertIn("### Install\n- An AppImage\\.\n", lead)
        printed = run("notes", "--repository", str(repository), "--to", "v1.0.1", "--version", "1.0.1").stdout
        self.assertEqual(printed, lead + "\n## Every change\n\n### Changed\n- Attach any file to a chat (#3)\n")
        self.assertLessEqual(len(printed.encode()), metadata.NOTES_LIMIT)
        # The release body, which leads with main's summary, keeps only the changes.
        self.assertEqual(metadata.commit_notes(printed, "1.0.1"), "### Changed\n- Attach any file to a chat (#3)\n")
        self.assertEqual(metadata.commit_notes("### New\n- Old notes\n", "1.0.1"), "### New\n- Old notes\n")
        # Without a version there is no summary to look for: the changes alone.
        self.assertEqual(run("notes", "--repository", str(repository), "--to", "v1.0.1", "--from", "v1.0.0").stdout,
                         "### Changed\n- Attach any file to a chat (#3)\n")
        # A summary with no changes to follow it stands alone.
        with patch.object(metadata, "changes", return_value=[]):
            self.assertEqual(metadata.notes(repository, "v1.0.0", "v1.0.1", "1.0.1"), lead)

    def test_notes_take_the_summaries_from_the_commit_that_is_named_for_them(self):
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        git("tag", "v1.0.0")
        self.commit(git, repository, "Attach any file to a chat (#3)", "src/attach.rs")
        git("tag", "-a", "v1.0.1", "-m", "v1.0.1", "-m", "Notes-since: v1.0.0")
        git("branch", "-M", "main")
        # Main corrected the summary after the commit was built, and went on with the next version.
        entry = {"tag": "v1.0.1", "date": "2026-01-02", "headline": "Attach files.", "new": ["Attach any file."]}
        self.curated(repository).write_text(json.dumps(
            [{"tag": "v1.0.2", "date": "2026-01-03", "headline": "Search chats.", "new": ["Search."]}, entry]))
        git("add", "website/releases.json")
        self.commit(git, repository, "Search chats (#4)", "src/search.rs")
        changes = "### Changed\n- Attach any file to a chat (#3)\n"
        lead = run("summary", "--releases", str(self.summaries([entry])), "--version", "1.0.1").stdout
        options = ("notes", "--repository", str(repository), "--to", "v1.0.1")
        self.assertEqual(run(*options, "--version", "1.0.1").stdout, changes)
        self.assertEqual(run(*options, "--version", "1.0.1", "--summaries-at", "main").stdout,
                         f"{lead}\n## Every change\n\n{changes}")
        # They need a version to look for.
        self.assertNotEqual(run(*options, "--from", "v1.0.0", "--summaries-at", "main", check=False).returncode, 0)

    def test_notes_without_a_valid_summary_warn_and_list_the_changes(self):
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        git("tag", "v1.0.0")
        (repository / "website").mkdir()
        (repository / "website/releases.json").write_text(json.dumps([{"tag": "v1.0.1", "headline": "No date."}]))
        git("add", "website/releases.json")
        self.commit(git, repository, "Attach any file to a chat (#3)", "src/attach.rs")
        for actions, prefix in (("", "release-metadata: "), ("true", "::warning::")):
            with self.subTest(actions=actions):
                result = subprocess.run(
                    ["python3", "-I", str(SCRIPT), "notes", "--repository", str(repository), "--to", "HEAD",
                     "--version", "1.0.1"], text=True, capture_output=True, check=True,
                    env={**os.environ, "GITHUB_ACTIONS": actions})
                self.assertEqual(result.stdout, "### Changed\n- Attach any file to a chat (#3)\n")
                self.assertIn(f"\n{prefix}the notes leave out the curated summary of v1.0.1: "
                              "v1.0.1 needs a YYYY-MM-DD date\n", "\n" + result.stderr)

    def test_a_summary_nobody_can_read_or_sign_neither_breaks_the_notes_nor_commands_the_runner(self):
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        path = self.curated(repository)
        for text, warned in ((b'[{"tag": "\xff"}]', "can't decode byte 0xff"),
                             (json.dumps([{"tag": "v1\n::error::100%"}]).encode(), "v1%0A::error::100%25 is not a stable")):
            path.write_bytes(text)
            git("add", "website/releases.json")
            self.commit(git, repository, "Attach any file to a chat (#3)", "src/attach.rs")
            result = subprocess.run(
                ["python3", "-I", str(SCRIPT), "notes", "--repository", str(repository), "--to", "HEAD", "--version", "1.0.1"],
                text=True, capture_output=True, check=True, env={**os.environ, "GITHUB_ACTIONS": "true"})
            self.assertIn("- Attach any file to a chat (#3)\n", result.stdout)
            self.assertIn(warned, result.stderr)
            self.assertEqual([line for line in result.stderr.splitlines() if line.startswith("::")], result.stderr.splitlines())
            self.assertEqual(len(result.stderr.splitlines()), 1)
            strict = run("notes", "--repository", str(repository), "--to", "HEAD", "--version", "1.0.1", "--strict", check=False)
            self.assertEqual((strict.returncode != 0, strict.stdout), (True, ""))
            self.assertIn("cannot have their curated summary", strict.stderr)
            # The publish job reads the list by itself, and prints why it can't.
            alone = subprocess.run(
                ["python3", "-I", str(SCRIPT), "summary", "--releases", str(path), "--version", "1.0.1"],
                text=True, capture_output=True, check=False, env={**os.environ, "GITHUB_ACTIONS": "true"})
            self.assertEqual((alone.returncode, alone.stdout), (1, ""))
            self.assertEqual(len(alone.stderr.splitlines()), 1, alone.stderr)
        # One that leaves no room for the changes is refused before anything is tagged.
        path.write_text(json.dumps([{"tag": "v1.0.1", "date": "2026-01-02", "headline": "x" * metadata.NOTES_LIMIT, "new": ["One."]}]))
        git("add", "website/releases.json")
        self.commit(git, repository, "Search chats (#4)", "src/search.rs")
        refused = run("notes", "--repository", str(repository), "--to", "HEAD", "--version", "1.0.1", check=False)
        self.assertEqual((refused.returncode != 0, refused.stdout), (True, ""))
        self.assertIn("the curated summary of v1.0.1 is too long", refused.stderr)

    def test_notes_stay_within_the_limit_the_installed_updater_accepts(self):
        # A short change after a long one that no longer fits is left out too:
        # the list stops where the limit falls, so it has no gaps.
        found = ([("feat", f"Feature {index}") for index in range(3)]
                 + [("other", f"A change {index} " + "x" * (200 if index % 2 else 20)) for index in range(600)]
                 + [("perf", f"Faster {index}") for index in range(3)])
        comparison = "https://github.com/CarsonBurke/cagents/compare/a...b"
        printed = metadata.render_changes(found, metadata.NOTES_LIMIT, comparison)
        self.assertLessEqual(len(printed.encode()), metadata.NOTES_LIMIT)
        self.assertTrue(printed.startswith("### New\n- Feature 0\n- Feature 1\n- Feature 2\n\n### Changed\n- A change 0 "))
        entries = [line for line in printed.splitlines() if line.startswith("- ")]
        changed = [int(line.split()[3]) for line in entries if line.startswith("- A change ")]
        self.assertEqual(changed, list(range(len(changed))))
        self.assertNotIn("### Faster", printed)
        self.assertTrue(printed.endswith(
            f"\n\n{len(found) - len(entries)} more changes are not listed here; "
            f"see [the commits on GitHub]({comparison}).\n"), printed[-300:])
        self.assertTrue(metadata.render_changes(found, 4096, None).endswith(" more changes are not listed here.\n"))
        self.assertEqual(metadata.render_changes(found[:3], metadata.NOTES_LIMIT, None),
                         "### New\n- Feature 0\n- Feature 1\n- Feature 2\n")
        # With a summary in front, the whole still fits.
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        with patch.object(metadata, "changes", return_value=found), \
                patch.object(metadata, "source_summary", return_value="A summary.\n" * 400):
            combined = metadata.notes(repository, "HEAD", "HEAD", "1.0.1")
        self.assertLessEqual(len(combined.encode()), metadata.NOTES_LIMIT)
        self.assertTrue(combined.startswith("A summary.\n" * 400 + "\n## Every change\n\n### New\n"))
        head = subprocess.run(["git", "-C", str(repository), "rev-parse", "HEAD"], check=True,
                              capture_output=True, text=True).stdout.strip()
        self.assertIn(f"(https://github.com/CarsonBurke/cagents/compare/{head}...{head}).\n", combined)

    def nightlies(self):
        """A repository where v1.0.1 and v1.0.2 came after v1.0.0, and v1.0.3 is
        released next, with its curated summaries; and what runs Git in it."""
        repository, git = self.repository()
        self.commit(git, repository, "Start", "src/main.rs")
        git("tag", "-a", "v1.0.0", "-m", "v1.0.0")
        for patch_number, headline in ((1, "Attach files."), (2, "Search chats."), (3, "Share chats.")):
            entries = json.loads(self.curated(repository).read_text()) if patch_number > 1 else []
            self.curated(repository).write_text(json.dumps([
                {"tag": f"v1.0.{patch_number}", "date": f"2026-01-0{patch_number}", "headline": headline,
                 "new": [f"New in {patch_number}."]}, *entries]))
            git("add", "website/releases.json")
            self.commit(git, repository, f"Change {patch_number} (#{patch_number})", f"src/{patch_number}.rs")
            if patch_number < 3:
                git("tag", "-a", f"v1.0.{patch_number}", "-m", "a nightly", "-m", "Notes-since: v1.0.0")
        return repository, git

    @staticmethod
    def curated(repository) -> Path:
        (repository / "website").mkdir(exist_ok=True)
        return repository / "website/releases.json"

    def notes_of(self, repository, *options, version="1.0.3", check=True):
        return run("notes", "--repository", str(repository), "--to", "HEAD", "--version", version, *options, check=check)

    def test_notes_start_at_the_release_that_the_tag_names(self):
        repository, git = self.nightlies()
        every = "### Changed\n- Change 3 (#3)\n- Change 2 (#2)\n- Change 1 (#1)\n"
        summaries = ("Share chats\\.\n\n### New\n- New in 3\\.\n\n"
                     f"[Release notes for v1.0.3 on the website]({metadata.SITE_RELEASES}#v1.0.3)\n"
                     "\n## From v1.0.2\n\nSearch chats\\.\n\n### New\n- New in 2\\.\n"
                     "\n## From v1.0.1\n\nAttach files\\.\n\n### New\n- New in 1\\.\n")
        # The preview before the tag is made, and everything after it, agree.
        preview = self.notes_of(repository, "--since", "v1.0.0").stdout
        self.assertEqual(preview, f"{summaries}\n## Every change\n\n{every}")
        git("tag", "-a", "v1.0.3", "-m", "v1.0.3", "-m", "Notes-since: v1.0.0")
        self.assertEqual(self.notes_of(repository).stdout, preview)
        # The release body leads with the same summaries, from main's list.
        self.assertEqual(run("summary", "--releases", str(self.curated(repository)), "--version", "1.0.3",
                             "--repository", str(repository)).stdout, summaries)
        self.assertEqual(metadata.commit_notes(preview, "1.0.3"), every)
        # Without a summary of its own, or a change, they still come apart.
        self.assertEqual(metadata.commit_notes(preview[preview.index("## From v1.0.2"):], "1.0.3"), every)
        self.assertEqual(metadata.commit_notes(summaries[summaries.index("## From v1.0.2"):], "1.0.3"), "")
        # What somebody wrote themselves is kept, though it has the same heading.
        for opening in ("Read this first.\n", "## From us\n\nThanks.\n"):
            self.assertEqual(metadata.commit_notes(f"{opening}\n## Every change\n\n{every}", "1.0.3"),
                             f"{opening}\n## Every change\n\n{every}")
        # A nightly offered to everybody before the tag is made is the start.
        newer = self.notes_of(repository, "--since", "v1.0.2").stdout
        self.assertNotIn("Search chats", newer)
        self.assertTrue(newer.endswith("## Every change\n\n### Changed\n- Change 3 (#3)\n"), newer)

    def test_notes_of_the_first_release_start_at_the_beginning(self):
        repository, git = self.nightlies()
        git("tag", "-a", "v1.0.3", "-m", "v1.0.3", "-m", "Notes-since: none")
        printed = self.notes_of(repository).stdout
        self.assertTrue(printed.startswith("Share chats"), printed)
        self.assertNotIn("## From", printed)
        self.assertIn("- Change 1 (#1)\n- Start\n", printed)

    def test_notes_refuse_a_tag_that_does_not_say_where_they_start(self):
        repository, git = self.nightlies()
        for message, reason in (
            (None, "doesn't say which release its notes start after"),
            ("v1.0.3", "doesn't say which release its notes start after"),
            ("Notes-since: v1.0.1\nNotes-since: v1.0.0", "names more than one release"),
            ("Notes-since: v1.0.3", "cannot start after 'v1.0.3'"),
            ("Notes-since: main", "cannot start after 'main'"),
            ("Notes-since: v0.9.0", "start after v0.9.0, which is not among the tags here"),
        ):
            with self.subTest(message):
                git("tag", "-f", *(("-a", "-m", message) if message else ()), "v1.0.3")
                refused = self.notes_of(repository, check=False)
                self.assertNotEqual(refused.returncode, 0)
                self.assertEqual(refused.stdout, "")
                self.assertIn(reason, refused.stderr)
        # What is told where they start doesn't need the tag.
        git("tag", "-f", "v1.0.3")
        self.assertIn("## From v1.0.2", self.notes_of(repository, "--since", "v1.0.0").stdout)

    def test_a_tag_from_before_0_2_22_has_notes_since_the_tag_before_it(self):
        repository, git = self.repository()
        for version in ("0.2.2", "0.2.3", "0.2.21", "0.2.22"):
            git("commit", "-q", "--allow-empty", "-m", f"feat: what {version} brings")
            git("tag", "-a", f"v{version}", "-m", f"v{version}")
        for version, before in (("0.2.3", "0.2.2"), ("0.2.21", "0.2.3")):
            with self.subTest(version):
                options = ("--repository", str(repository), "--to", f"v{version}", "--version", version)
                self.assertEqual(run("notes", *options).stdout, f"### New\n- What {version} brings\n")
                self.assertEqual(run("notes-since", *options).stdout, f"v{before}\n")
        refused = self.notes_of(repository, version="0.2.22", check=False)
        self.assertIn("the tag v0.2.22 doesn't say which release its notes start after", refused.stderr)

    def test_the_summaries_of_many_nightlies_leave_room_for_the_changes(self):
        entries = [{"tag": f"v1.0.{number}", "date": "2026-01-02", "headline": f"Headline {number}.",
                    "new": ["A long item " + "x" * 250 + "."] * 5} for number in range(60, 0, -1)]
        text = metadata.render_summary(metadata.checked_summaries(json.dumps(entries), "here"), "1.0.60", "v1.0.0")
        self.assertLess(len(text.encode()), metadata.SUMMARIES_LIMIT + 200)
        self.assertGreater(len(text.encode()), metadata.SUMMARIES_LIMIT - 2000)
        headings = [line for line in text.splitlines() if line.startswith("## ")]
        self.assertEqual(headings[0], "## From v1.0.59")
        self.assertRegex(headings[-1], r"^## From v1\.0\.\d+ and before$")
        self.assertTrue(text.endswith(f"\n\n[Release notes on the website]({metadata.SITE_RELEASES})\n"), text[-200:])

    def test_notes_skip_a_tag_that_was_never_published(self):
        repository, git = self.repository()
        git("commit", "-q", "--allow-empty", "-m", "feat: the published release")
        git("tag", "v0.2.4")
        git("commit", "-q", "--allow-empty", "-m", "feat: share chats (#1)")
        git("tag", "v0.2.5")
        git("commit", "-q", "--allow-empty", "-m", "fix: start on every x86-64 CPU (#2)")
        expected = "### New\n- Share chats (#1)\n\n### Fixed\n- Start on every x86-64 CPU (#2)\n"
        printed = run("notes", "--repository", str(repository), "--to", "HEAD", "--version", "0.2.6").stdout
        self.assertEqual(printed, expected)
        advertised = subprocess.run(["git", "-C", str(repository), "for-each-ref",
                                     "--format=%(objectname)%09%(refname)", "refs/tags"],
                                    check=True, capture_output=True, text=True).stdout
        printed = subprocess.run([str(SCRIPT), "notes", "--repository", str(repository), "--to", "HEAD",
                                  "--version", "0.2.6", "--tags-from-stdin"], input=advertised,
                                 check=True, capture_output=True, text=True).stdout
        self.assertEqual(printed, expected)

    def test_notes_after_an_abandoned_tag_start_at_the_last_published_release(self):
        repository, git = self.repository()
        self.commit(git, repository, "Ship 0.2.12", "src/main.rs")
        git("tag", "v0.2.12")
        self.commit(git, repository, "Attach any file to a chat (#1)", "src/attach.rs")
        git("tag", "v0.2.13")
        self.commit(git, repository, "Show edits as cards (#2)", "src/cards.rs")
        self.assertIn("v0.2.13", metadata.ABANDONED_TAGS)
        self.assertIn("v0.2.14", metadata.ABANDONED_TAGS)
        self.assertIn("v0.2.16", metadata.ABANDONED_TAGS)
        self.assertIn("v0.2.17", metadata.ABANDONED_TAGS)
        printed = run("notes", "--repository", str(repository), "--to", "HEAD", "--version", "0.2.14").stdout
        self.assertEqual(printed, "### Changed\n- Show edits as cards (#2)\n- Attach any file to a chat (#1)\n")

    def test_an_abandoned_version_is_listed_and_its_summary_goes_to_the_next(self):
        entry = {"tag": "v0.9.1", "date": "2026-12-26", "headline": "One.", "new": ["A.", "B.", "C.", "D."]}
        following = {"tag": "v0.9.2", "date": "2026-12-27", "headline": "Two.", "new": ["E.", "F."], "fixed": ["G."]}
        for name, before, after in (
            ("alone", [entry], [entry | {"tag": "v0.9.2"}]),
            ("beside the next one's", [following, entry], [following | {"new": ["E.", "F.", "A.", "B.", "C."]}]),
            ("without one", [], []),
        ):
            with self.subTest(name), tempfile.TemporaryDirectory(dir=self.root) as directory:
                repository = Path(directory)
                (repository / "scripts").mkdir()
                (repository / "website").mkdir()
                script = repository / "scripts/release-metadata"
                shutil.copy2(SCRIPT, script)
                releases = repository / "website/releases.json"
                releases.write_text(json.dumps(before))
                give_up = ("abandon", "--repository", str(repository), "--version", "0.9.1", "--next", "0.9.2",
                           "--reason", "a canary could not update to it " * 5)
                for _ in range(2):
                    self.assertEqual(run(*give_up).returncode, 0)
                    self.assertEqual(json.loads(releases.read_text()), after)
                    listed = script_loader.load_script("abandoned_release_metadata", script).ABANDONED_TAGS
                    self.assertEqual(listed, metadata.ABANDONED_TAGS | {"v0.9.1"})

    def summaries(self, entries) -> Path:
        path = self.root / "releases.json"
        path.write_text(json.dumps(entries))
        return path

    def test_summary_prints_a_curated_release_as_the_website_lists_it(self):
        path = self.summaries([
            {"tag": "v1.2.3", "date": "2026-01-02", "headline": "Share *chats* <now>.",
             "new": ["Share a chat.", "Ask @someone to look."], "install": ["Linux: an AppImage."]},
            {"tag": "v1.2.2", "date": "2026-01-01", "headline": "Older.", "new": ["Old."], "fixed": ["Fixed."]},
        ])
        printed = run("summary", "--releases", str(path), "--version", "1.2.3").stdout
        self.assertEqual(printed, "Share \\*chats\\* \\<now\\>\\.\n\n### New\n- Share a chat\\.\n- Ask `@someone` to look\\.\n\n"
                         "### Install\n- Linux\\: an AppImage\\.\n\n"
                         "[Release notes for v1.2.3 on the website](https://cagents.carsonburke.com/releases/#v1.2.3)\n")
        self.assertIn("### Fixed\n- Fixed\\.\n", run("summary", "--releases", str(path), "--version", "1.2.2").stdout)
        self.assertEqual(run("summary", "--releases", str(path), "--version", "1.2.4").stdout, "")

    def test_summary_sentences_render_as_written(self):
        for sentence, rendered in (
            ("1. Not a list", "1\\. Not a list"), ("- Not nested", "\\- Not nested"),
            ("Tom &amp; Jerry", "Tom \\&amp\\; Jerry"), ("Set $HOME/$USER", "Set \\$HOME\\/\\$USER"),
            ("Thanks @foo_bar (@x-y) a@b", "Thanks `@foo_bar` \\(`@x-y`\\) a@b"), ("# Not a heading", "\\# Not a heading"),
        ):
            with self.subTest(sentence=sentence):
                path = self.summaries([{"tag": "v1.0.0", "date": "2026-01-02", "headline": sentence, "new": [sentence]}])
                printed = run("summary", "--releases", str(path), "--version", "1.0.0").stdout
                self.assertTrue(printed.startswith(f"{rendered}\n\n### New\n- {rendered}\n"), printed)

    def test_summary_refuses_what_the_website_would_refuse(self):
        good = {"tag": "v1.0.0", "date": "2026-01-02", "headline": "A release.", "new": ["A thing."]}
        cases = [
            ({"tag": "v1.0"}, "stable"), ({"tag": "1.0.0"}, "stable"), ({"date": "2026-02-30"}, "date"),
            ({"headline": " "}, "headline"), ({"new": []}, "New"), ({"new": ["1"] * 6}, "New"),
            ({"fixed": ["1"] * 5}, "Fixed"), ({"install": "Linux"}, "Install"), ({"install": [""]}, "Install"),
        ]
        for change, message in cases:
            with self.subTest(change=change):
                path = self.summaries([{**good, **change}])
                result = run("summary", "--releases", str(path), "--version", "1.0.0", check=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stderr)
                self.assertNotIn("Traceback", result.stderr)
        for content in ("{", '{"tag": "v1.0.0"}', json.dumps([good, good])):
            with self.subTest(content=content):
                (self.root / "releases.json").write_text(content)
                result = run("summary", "--releases", str(self.root / "releases.json"), "--version", "1.0.0", check=False)
                self.assertEqual(result.returncode, 1)
                self.assertNotIn("Traceback", result.stderr)

    def test_every_website_summary_renders(self):
        releases = SCRIPT.parent.parent / "website/releases.json"
        for entry in json.loads(releases.read_text()):
            with self.subTest(tag=entry["tag"]):
                printed = run("summary", "--releases", str(releases), "--version", entry["tag"][1:]).stdout
                self.assertTrue(printed.startswith(entry["headline"].split()[0]))
                self.assertEqual(printed.count("\n- "), sum(len(entry.get(key, [])) for key in ("new", "fixed", "install")))

    def test_feed_offers_the_newest_signed_release(self):
        self.write()
        (self.release / "release-metadata.json.sig").write_text("signature")
        feed = self.root / "feed"
        (feed / "download/v18446744073709551616.0.0").mkdir(parents=True)
        self.assertIn("now offers 1.2.3", run("feed", "--dir", str(self.release), "--feed", str(feed)).stdout)
        latest = feed / "latest/download"
        for name in ("release-metadata.json", "release-metadata-2.json"):
            self.assertEqual((latest / name).read_bytes(),
                             (self.release / "release-metadata.json").read_bytes())
            self.assertEqual((feed / "download/v1.2.3" / name).read_bytes(),
                             (self.release / "release-metadata.json").read_bytes())
        self.assertEqual((latest / "release-metadata-2.json.sig").read_text(), "signature")
        self.assertEqual((feed / "download/v1.2.3" / ARCHIVE).read_bytes(), b"archive")
        self.assertIn("never replaces", run("feed", "--dir", str(self.release), "--feed", str(feed),
                                            check=False).stderr)
        # A mirror can store a published tag outside the downloads directory.
        tagged = feed / f"download/v{VERSION}"
        stored = self.root / "stored-release"
        tagged.rename(stored)
        tagged.symlink_to(stored, target_is_directory=True)
        self.assertEqual((latest / metadata.METADATA).read_bytes(),
                         (self.release / metadata.METADATA).read_bytes())

        # An older release joins the feed without replacing the linked tag.
        older = self.root / "older"
        older.mkdir()
        old_archive = ARCHIVE.replace(VERSION, "1.2.0")
        for name in (old_archive, "install.sh", "SHA256SUMS"):
            (older / name).write_bytes(b"old")
        run("write", "--dir", str(older), "--version", "1.2.0", "--source-commit", COMMIT, "--protocol", "190")
        (older / "release-metadata.json.sig").write_text("signature")
        self.assertIn("now offers 1.2.3", run("feed", "--dir", str(older), "--feed", str(feed)).stdout)
        self.assertEqual(json.loads((latest / "release-metadata.json").read_bytes())["version"], VERSION)
        self.assertTrue((feed / "download/v1.2.0" / old_archive).is_file())
        self.assertEqual(tagged.readlink(), stored)

    def test_feed_after_the_bridge_release_keeps_its_metadata_under_the_old_names(self):
        bridge = self.root / "bridge"
        bridge.mkdir()
        bridge_archive = ARCHIVE.replace(VERSION, "1.2.0")
        for name in (bridge_archive, "install.sh", "SHA256SUMS"):
            (bridge / name).write_bytes(b"bridge")
        run("write", "--dir", str(bridge), "--version", "1.2.0", "--source-commit", COMMIT, "--protocol", "190")
        (bridge / "release-metadata.json.sig").write_text("old key")
        self.write()
        (self.release / "release-metadata.json.sig").write_text("new key")
        feed = self.root / "feed"
        run("feed", "--dir", str(self.release), "--feed", str(feed), "--bridge", str(bridge))
        for directory in (feed / "latest/download", feed / "download/v1.2.3"):
            self.assertEqual(json.loads((directory / "release-metadata-2.json").read_bytes())["version"], VERSION)
            self.assertEqual((directory / "release-metadata-2.json.sig").read_text(), "new key")
            self.assertEqual((directory / "release-metadata.json").read_bytes(),
                             (bridge / "release-metadata.json").read_bytes())
            self.assertEqual((directory / "release-metadata.json.sig").read_text(), "old key")
        # A bridge is always older than the release that carries it.
        result = run("feed", "--dir", str(bridge), "--feed", str(self.root / "other"),
                     "--bridge", str(self.release), check=False)
        self.assertIn("not older than", result.stderr)

        # An invalid minor component would sort below the release by major version.
        bridge_metadata = bridge / "release-metadata.json"
        value = json.loads(bridge_metadata.read_bytes())
        value["version"] = "0.18446744073709551616.0"
        bridge_metadata.write_text(json.dumps(value))
        destination = self.root / "invalid-bridge-feed"
        refused = run("feed", "--dir", str(self.release), "--feed", str(destination),
                      "--bridge", str(bridge), check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("not a supported stable version", refused.stderr)
        self.assertFalse(destination.exists())

    def test_feed_retry_advances_latest_without_replacing_the_tagged_release(self):
        older = self.root / "older"
        older.mkdir()
        for name in (ARCHIVE.replace(VERSION, "1.2.2"), "install.sh", "SHA256SUMS"):
            (older / name).write_bytes(b"old")
        run("write", "--dir", str(older), "--version", "1.2.2", "--source-commit", COMMIT, "--protocol", "196")
        (older / metadata.SIGNATURE).write_text("old signature")
        self.write()
        (self.release / metadata.SIGNATURE).write_text("new signature")
        for legacy in (False, True):
            with self.subTest(legacy=legacy):
                feed = self.root / str(legacy)
                run("feed", "--dir", str(older), "--feed", str(feed))
                latest = feed / "latest/download"
                if legacy and latest.is_symlink():
                    tagged_old = latest.resolve()
                    latest.unlink()
                    latest.mkdir()
                    for path in tagged_old.glob("release-metadata*"):
                        shutil.copyfile(path, latest / path.name)
                tagged = feed / f"download/v{VERSION}"
                fail_next_move = True

                def fail_before_selection(move):
                    def interrupted(source, destination):
                        nonlocal fail_next_move
                        if fail_next_move and destination == latest:
                            fail_next_move = False
                            raise OSError("fixture interrupted latest selection")
                        return move(source, destination)
                    return interrupted

                with (patch.object(Path, "rename", fail_before_selection(Path.rename)),
                      patch.object(Path, "replace", fail_before_selection(Path.replace)),
                      self.assertRaisesRegex(OSError, "interrupted latest")):
                    metadata.feed(self.release, feed, 2, None)

                inode = tagged.stat().st_ino
                self.assertEqual((tagged / ARCHIVE).read_bytes(), b"archive")
                old_latest = (latest / metadata.METADATA).read_bytes() if latest.is_dir() else None
                result = run("feed", "--dir", str(self.release), "--feed", str(feed), check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(tagged.stat().st_ino, inode)
                self.assertEqual(old_latest, (older / metadata.METADATA).read_bytes())
                self.assertEqual((latest / metadata.METADATA).read_bytes(),
                                 (self.release / metadata.METADATA).read_bytes())

    def test_feed_retry_repairs_missing_latest_only_for_a_matching_tagged_release(self):
        self.write()
        (self.release / metadata.SIGNATURE).write_text("signature")
        feed = self.root / "feed"
        run("feed", "--dir", str(self.release), "--feed", str(feed))
        latest = feed / "latest/download"
        if latest.is_symlink():
            latest.unlink()
        else:
            shutil.rmtree(latest)
        tagged_archive = feed / f"download/v{VERSION}" / ARCHIVE
        tagged_archive.write_bytes(b"different archive")
        refused = run("feed", "--dir", str(self.release), "--feed", str(feed), check=False)
        self.assertIn("never replaces", refused.stderr)
        self.assertEqual(tagged_archive.read_bytes(), b"different archive")
        self.assertFalse(latest.exists())
        tagged_archive.write_bytes(b"archive")
        run("feed", "--dir", str(self.release), "--feed", str(feed))
        self.assertEqual((latest / metadata.METADATA).read_bytes(), (self.release / metadata.METADATA).read_bytes())

    def test_feed_supports_a_latest_directory_reached_by_symlink(self):
        self.write()
        (self.release / metadata.SIGNATURE).write_text("signature")
        feed = self.root / "feed"
        feed.mkdir()
        latest = self.root / "elsewhere/latest"
        latest.mkdir(parents=True)
        (feed / "latest").symlink_to(latest, target_is_directory=True)
        run("feed", "--dir", str(self.release), "--feed", str(feed))
        self.assertEqual((latest / "download" / metadata.METADATA).read_bytes(),
                         (self.release / metadata.METADATA).read_bytes())

    def test_check_with_digests_verifies_stated_assets_and_local_small_files(self):
        expected = self.write().stdout.strip()
        document = json.loads((self.release / metadata.METADATA).read_text())
        digests_file = self.root / "digests.json"
        digests_file.write_text(json.dumps(document["assets"]))

        # Remove the large archive locally and verify via --digests.
        (self.release / ARCHIVE).unlink()
        checked = run("check", "--dir", str(self.release), "--digests", str(digests_file),
                      "--version", VERSION, "--source-commit", COMMIT)
        self.assertEqual(checked.stdout.strip(), expected)

        # A local small file disagreeing with --digests is refused.
        original_installer = (self.release / "install.sh").read_bytes()
        (self.release / "install.sh").write_bytes(b"tampered installer")
        refused = run("check", "--dir", str(self.release), "--digests", str(digests_file),
                      "--version", VERSION, "--source-commit", COMMIT, check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("differs from the digest stated", refused.stderr)
        (self.release / "install.sh").write_bytes(original_installer)

        # A changed stated digest (same size) is refused.
        bad_assets = json.loads(digests_file.read_text())
        bad_assets[ARCHIVE] = {"size": bad_assets[ARCHIVE]["size"], "sha256": "0" * 64}
        digests_file.write_text(json.dumps(bad_assets))
        refused = run("check", "--dir", str(self.release), "--digests", str(digests_file),
                      "--version", VERSION, "--source-commit", COMMIT, check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn("does not match the release files it lists", refused.stderr)

        # Symlinked digests file, duplicate JSON keys, bad sizes/digests, and invalid asset names are refused.
        link_digests = self.root / "digests-link.json"
        link_digests.symlink_to(digests_file)
        self.assertEqual(run("check", "--dir", str(self.release), "--digests", str(link_digests), check=False).returncode, 1)
        dup_digests = self.root / "dup.json"
        dup_digests.write_text('{"a": {"size": 1, "sha256": "' + "0" * 64 + '"}, "a": {"size": 1, "sha256": "' + "0" * 64 + '"}}')
        dup_res = run("check", "--dir", str(self.release), "--digests", str(dup_digests), check=False)
        self.assertEqual(dup_res.returncode, 1)
        self.assertIn("dup.json contains a duplicate JSON field", dup_res.stderr)
        for bad_entry in (
            {ARCHIVE: {"size": True, "sha256": "0" * 64}},
            {ARCHIVE: {"size": 0, "sha256": "0" * 64}},
            {ARCHIVE: {"size": 1.5, "sha256": "0" * 64}},
            {ARCHIVE: {"size": 10, "sha256": "A" * 64}},
            {"..": {"size": 10, "sha256": "0" * 64}},
            {"release-metadata-2.json": {"size": 10, "sha256": "0" * 64}},
        ):
            with self.subTest(bad_entry=bad_entry):
                digests_file.write_text(json.dumps(bad_entry))
                res = run("check", "--dir", str(self.release), "--digests", str(digests_file), check=False)
                self.assertEqual(res.returncode, 1)
                self.assertIn("invalid asset entry", res.stderr)

        # Missing SHA256SUMS-android raises Refused cleanly instead of FileNotFoundError.
        apk = f"cagents-android-{VERSION}.apk"
        android_assets = dict(document["assets"])
        android_assets[apk] = {"size": 10, "sha256": "a" * 64}
        android_assets["cagents-android.apk"] = {"size": 10, "sha256": "a" * 64}
        android_assets["SHA256SUMS-android"] = {"size": 10, "sha256": "b" * 64}
        digests_file.write_text(json.dumps(android_assets))
        missing_android = run("check", "--dir", str(self.release), "--digests", str(digests_file), check=False)
        self.assertEqual(missing_android.returncode, 1)
        self.assertIn("has no regular SHA256SUMS-android", missing_android.stderr)

        # DMG alias mismatch in --digests is refused.
        dmg_assets = dict(document["assets"])
        dmg_assets[f"Cagents-{VERSION}-arm64.dmg"] = {"size": 10, "sha256": "a" * 64}
        dmg_assets["Cagents-arm64.dmg"] = {"size": 10, "sha256": "b" * 64}
        digests_file.write_text(json.dumps(dmg_assets))
        bad_dmg = run("check", "--dir", str(self.release), "--digests", str(digests_file), check=False)
        self.assertEqual(bad_dmg.returncode, 1)
        self.assertIn("differs from", bad_dmg.stderr)

        # Under --require-assets linux with --digests: missing SHA256SUMS raises Refused (no traceback),
        # and unexpected release-metadata-2.json or release-metadata.json.sig is refused.
        linux_dir = self.root / "linux-require"
        linux_dir.mkdir()
        appimage_name, appimage_alias = metadata.appimage_names(VERSION)
        editor_name = f"ceditor-{VERSION}-{metadata.TARGET}.tar.gz"
        deb_name = f"cagents_{VERSION}_amd64.deb"
        sizes_name = f"cagents-{VERSION}-sizes.txt"
        for fname, content in (
            (ARCHIVE, b"archive"),
            (deb_name, b"deb"),
            (sizes_name, b"sizes"),
            ("install.sh", b"installer"),
            (editor_name, b"editor"),
            (appimage_name, b"appimage"),
            (appimage_alias, b"appimage"),
        ):
            (linux_dir / fname).write_bytes(content)
        sha_of = lambda name: hashlib.sha256((linux_dir / name).read_bytes()).hexdigest()
        (linux_dir / "SHA256SUMS-ceditor").write_text(f"{sha_of(editor_name)}  {editor_name}\n")
        linux_members = [ARCHIVE, deb_name, sizes_name, "install.sh", editor_name, "SHA256SUMS-ceditor", appimage_name, appimage_alias]
        (linux_dir / "SHA256SUMS").write_text("".join(f"{sha_of(m)}  {m}\n" for m in sorted(linux_members)))
        run("write", "--dir", str(linux_dir), "--version", VERSION, "--source-commit", COMMIT,
            "--protocol", str(document["protocol"]))
        linux_doc = json.loads((linux_dir / metadata.METADATA).read_text())
        linux_digests = self.root / "linux-digests.json"
        linux_digests.write_text(json.dumps(linux_doc["assets"]))
        for large in (ARCHIVE, deb_name, editor_name, appimage_name, appimage_alias):
            (linux_dir / large).unlink()
        # Clean --require-assets linux with --digests passes.
        ok = run("check", "--dir", str(linux_dir), "--digests", str(linux_digests), "--require-assets", "linux")
        self.assertEqual(len(ok.stdout.strip()), 64)
        # Unexpected release-metadata-2.json is refused.
        (linux_dir / "release-metadata-2.json").write_text("{}\n")
        extra = run("check", "--dir", str(linux_dir), "--digests", str(linux_digests), "--require-assets", "linux", check=False)
        self.assertEqual(extra.returncode, 1)
        self.assertIn("unexpected assets (release-metadata-2.json)", extra.stderr)
        (linux_dir / "release-metadata-2.json").unlink()
        # release-metadata.json.sig under --require-assets linux is refused.
        (linux_dir / metadata.SIGNATURE).write_text("sig\n")
        sig_linux = run("check", "--dir", str(linux_dir), "--digests", str(linux_digests), "--require-assets", "linux", check=False)
        self.assertEqual(sig_linux.returncode, 1)
        self.assertIn(metadata.SIGNATURE, sig_linux.stderr)
        (linux_dir / metadata.SIGNATURE).unlink()
        # Missing SHA256SUMS raises Refused cleanly (no uncaught FileNotFoundError).
        (linux_dir / "SHA256SUMS").unlink()
        missing_sums = run("check", "--dir", str(linux_dir), "--digests", str(linux_digests), "--require-assets", "linux", check=False)
        self.assertEqual(missing_sums.returncode, 1)
        self.assertIn("has no regular SHA256SUMS", missing_sums.stderr)
        self.assertNotIn("Traceback", missing_sums.stderr)

    def test_feed_refuses_unsigned_metadata(self):
        self.write()
        result = run("feed", "--dir", str(self.release), "--feed", str(self.root / "feed"), check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("sign the metadata first", result.stderr)


if __name__ == "__main__":
    unittest.main()
