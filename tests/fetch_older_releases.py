#!/usr/bin/env python3
"""Exercise scripts/fetch-older-releases with real ssh-keygen keys against a
stand-in GitHub that keeps each release's assets in a directory."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
LINUX, DARWIN = "x86_64-unknown-linux-gnu", "aarch64-apple-darwin"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60

GH = r"""#!/usr/bin/python3 -I
import json, os, shutil, sys
from pathlib import Path

releases = Path(os.environ["FAKE_GITHUB"])
arguments = sys.argv[1:]
if arguments[0] == "api":
    # As --paginate prints them: one list for each page.
    for release in sorted(releases.iterdir()):
        states = {state: (release / state).exists() for state in ("draft", "prerelease")}
        print(json.dumps([{"tag_name": release.name, **states,
                           "assets": [{"name": path.name} for path in release.iterdir() if path.name not in states]}]))
else:
    assert arguments[:2] == ["release", "download"], arguments
    directory = arguments[arguments.index("--dir") + 1]
    for name in (value for flag, value in zip(arguments, arguments[1:]) if flag == "--pattern"):
        asset = releases / arguments[2] / name
        if not asset.exists():
            sys.exit(f"no assets match {name}")
        shutil.copy(asset, directory)
"""


class OlderReleases(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="older-releases-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.github = self.root / "github"
        self.output = self.root / "output"
        self.checkout = self.root / "checkout"
        tools = self.root / "tools"
        for directory in (self.github, self.output, tools, self.checkout / "scripts", self.checkout / "src/update"):
            directory.mkdir(parents=True)
        for name in ("fetch-older-releases", "release-signatures.sh"):
            shutil.copy2(ROOT / "scripts" / name, self.checkout / "scripts" / name)
        (tools / "gh").write_text(GH)
        (tools / "gh").chmod(0o755)
        for name in ("trusted", "stranger"):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(self.root / name)], check=True,
                           timeout=HANG_GUARD)
        shutil.copy(self.root / "trusted.pub", self.checkout / "src/update/release-keys.pub")
        self.environment = {"PATH": f"{tools}:/usr/bin:/bin", "FAKE_GITHUB": str(self.github),
                            "TMPDIR": str(self.root), "HOME": str(self.root)}

    def publish(self, version: str, key: str = "trusted", *, state: str = "",
                metadata: str = "release-metadata-2.json", names: str | None = None,
                namespace: str = "cagents-release") -> Path:
        """Publishes both archives of VERSION and signed METADATA, which NAMES a version."""
        release = self.github / f"v{version}"
        release.mkdir()
        assets = {}
        for target in (LINUX, DARWIN):
            path = release / f"cagents-{version}-{target}.tar.gz"
            path.write_bytes(f"{version} for {target}".encode())
            assets[path.name] = {"size": path.stat().st_size, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
        (release / metadata).write_text(json.dumps({"version": names or version, "assets": assets}))
        subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-n", namespace, "-f", str(self.root / key),
                        str(release / metadata)], check=True, capture_output=True, timeout=HANG_GUARD)
        if state:
            (release / state).touch()
        return release

    def fetch(self, version: str = "0.2.10", **environment: str) -> subprocess.CompletedProcess:
        return subprocess.run([str(self.checkout / "scripts/fetch-older-releases"), version, str(self.output)],
                              text=True, capture_output=True, env=self.environment | environment, timeout=HANG_GUARD)

    def fetched(self, warning: str = "", version: str = "0.2.10") -> set[str]:
        """What a run that must succeed leaves, saying WARNING if anything."""
        result = self.fetch(version)
        self.assertEqual(result.returncode, 0, result.stderr)
        if warning:
            self.assertIn(warning, result.stderr)
        else:
            self.assertEqual(result.stderr, "")
        names = {path.name for path in self.output.iterdir()}
        shutil.rmtree(self.output)
        self.output.mkdir()
        self.assertEqual([path for path in self.root.iterdir() if path.name.startswith("cagents-older")], [])
        return names

    def archives(self, *versions: str) -> set[str]:
        return {f"cagents-{version}-{target}.tar.gz" for version in versions for target in (LINUX, DARWIN)}

    def test_the_two_newest_published_releases_before_this_one(self):
        for version in ("0.2.7", "0.2.8", "0.2.9", "0.2.11"):
            self.publish(version)
        self.publish("0.2.10", state="draft")
        self.publish("0.2.6", metadata="release-metadata.json")
        # Published, but no release of cagents.
        (self.github / "update-status").mkdir()
        (self.github / "update-status/cagents-update-status.json").touch()
        self.assertEqual(self.fetched(), self.archives("0.2.9", "0.2.8"))
        # By number, not by text, and never what this one replaces.
        self.assertEqual(self.fetched(version="0.2.12"), self.archives("0.2.11", "0.2.9"))
        # A release before trust generations has one metadata file.
        self.assertEqual(self.fetched(version="0.2.8"), self.archives("0.2.7", "0.2.6"))
        self.assertEqual(self.fetched("no release before 0.2.6 was offered to everybody", version="0.2.6"), set())
        # Hardly anybody runs one that never got beyond its canaries.
        self.publish("0.2.12", state="prerelease")
        self.assertEqual(self.fetched(version="0.2.13"), self.archives("0.2.11", "0.2.9"))

    def test_an_archive_counts_only_as_its_releases_signed_metadata_names_it(self):
        self.publish("0.2.8")
        newest = self.publish("0.2.9")
        archive = newest / f"cagents-0.2.9-{LINUX}.tar.gz"
        archive.write_bytes(b"something else")
        self.assertEqual(self.fetched(f"{archive.name} is not what the signed metadata of v0.2.9 names"),
                         self.archives("0.2.8", "0.2.9") - {archive.name})
        archive.unlink()
        self.assertEqual(self.fetched(f"cannot download {archive.name} of v0.2.9"),
                         self.archives("0.2.8", "0.2.9") - {archive.name})

    def test_a_release_without_trusted_metadata_of_its_own_is_left_out(self):
        self.publish("0.2.8")
        unsigned = "v0.2.9 has no metadata of its own signed by a key this source trusts"
        for label, options, change, warning in (
            # Such as the one that signs update statuses.
            ("another key", {"key": "stranger"}, None, unsigned),
            ("a signature for a status", {"namespace": "cagents-status"}, None, unsigned),
            ("a signature for a status key", {"namespace": "cagents-status-key"}, None, unsigned),
            ("another version's metadata", {"names": "0.2.7"}, None, unsigned),
            ("changed metadata", {}, lambda path: path.write_text(path.read_text() + " "), unsigned),
            ("no signature", {}, lambda path: path.with_name(f"{path.name}.sig").unlink(), "cannot download"),
        ):
            with self.subTest(label):
                release = self.publish("0.2.9", **options)
                if change:
                    change(release / "release-metadata-2.json")
                self.assertEqual(self.fetched(warning), self.archives("0.2.8"))
                shutil.rmtree(release)

    def test_an_unreachable_github_leaves_a_release_without_patches(self):
        shutil.rmtree(self.github)
        self.assertEqual(self.fetched("cannot list the published releases, so 0.2.10 gets no patches"), set())
        result = self.fetch(GITHUB_ACTIONS="true")
        self.assertIn("::warning::cannot list the published releases", result.stdout)

    def test_a_mistaken_call_fails(self):
        self.assertIn("VERSION must be", self.fetch("v0.2.10").stderr)
        (self.output / "left-over").touch()
        result = self.fetch()
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not an empty directory", result.stderr)


if __name__ == "__main__":
    unittest.main()
