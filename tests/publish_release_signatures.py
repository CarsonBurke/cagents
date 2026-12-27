#!/usr/bin/env python3
"""Exercise the publisher's signature and bridge checks on real bundles in
--verify-only mode, with real ssh-keygen keys; artifact smoke is stubbed and
nothing reaches the network."""
import hashlib
import io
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


ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-unknown-linux-gnu"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 120
MANIFESTS = ("Cargo.toml", "crates/cagents-ui/Cargo.toml", "crates/ceditor/Cargo.toml")


def archive(path: Path, root: str, files: dict[str, bytes], executables: set[str], links: dict[str, str]):
    """A gzipped tar of ROOT/ holding FILES, EXECUTABLES and symbolic LINKS,
    with every parent directory as its own member."""
    directories = {""}
    for name in [*files, *links]:
        parts = name.split("/")[:-1]
        for depth in range(1, len(parts) + 1):
            directories.add("/".join(parts[:depth]))
    with tarfile.open(path, "w:gz", format=tarfile.GNU_FORMAT) as output:
        for directory in sorted(directories):
            info = tarfile.TarInfo(f"{root}/{directory}".rstrip("/"))
            info.type, info.mode = tarfile.DIRTYPE, 0o755
            output.addfile(info)
        for name, data in files.items():
            info = tarfile.TarInfo(f"{root}/{name}")
            info.size, info.mode = len(data), 0o755 if name in executables else 0o644
            output.addfile(info, io.BytesIO(data))
        for name, target in links.items():
            info = tarfile.TarInfo(f"{root}/{name}")
            info.type, info.linkname, info.mode = tarfile.SYMTYPE, target, 0o777
            output.addfile(info)


# The full archive's browser tree, from a source with packaging/cef-runtime-depends.
BROWSER_TREE = ("bin/browser/cagents-browser", "bin/browser/libcef.so", "bin/browser/libvulkan.so.1",
                "bin/browser/icudtl.dat", "bin/browser/v8_context_snapshot.bin",
                "bin/browser/resources.pak", "bin/browser/chrome_100_percent.pak",
                "bin/browser/chrome_200_percent.pak", "bin/browser/locales/en-US.pak",
                "share/doc/cagents/CEF-CREDITS.html")


def cagents_archive(path: Path, product: str, version: str, desktop: str, browser: bool = False):
    files = {name: b"x" for name in (
        "bin/cagents", "bin/cagents-ui", "bin/cagentsd", "bin/.cagents-ui-lease-v1",
        f"share/applications/{desktop}.desktop", f"share/autostart/{desktop}.Daemon.desktop",
        f"share/icons/hicolor/scalable/apps/{desktop}.svg",
        f"share/icons/hicolor/128x128/apps/{desktop}.png",
        f"share/metainfo/{desktop}.metainfo.xml", "share/doc/cagents/LICENSE")}
    executables = {"bin/cagents", "bin/cagents-ui", "bin/cagentsd"}
    links = {}
    if product == "cagents":
        files["bin/cagents-uninstall"] = b"x"
        executables.add("bin/cagents-uninstall")
        if browser:
            files.update(dict.fromkeys(BROWSER_TREE, b"x"))
            executables.add("bin/browser/cagents-browser")
    archive(path, f"{product}-{version}", files, executables, links)


def editor_archive(path: Path, version: str):
    release = f"lib/ceditor/releases/{version}/bin"
    files = {f"{release}/ceditor": b"x", f"{release}/cagents": b"x", f"{release}/cagentsd": b"x",
             f"{release}/.ceditor-companions": b"ceditor companions v1\n",
             "share/applications/io.github.cagents.ceditor.desktop": b"x",
             "share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg": b"x",
             "share/doc/ceditor/LICENSE": b"x"}
    executables = {f"{release}/ceditor", f"{release}/cagents", f"{release}/cagentsd"}
    links = {"bin/ceditor": "../lib/ceditor/current/bin/ceditor",
             "lib/ceditor/current": f"releases/{version}"}
    archive(path, f"ceditor-{version}", files, executables, links)


MACOS_FILES = ("bin/cagents", "bin/cagents-dictate", "bin/cagents-ui", "bin/cagentsd",
               "Cagents.app/Contents/Info.plist", "Cagents.app/Contents/MacOS/Cagents",
               "Cagents.app/Contents/PkgInfo", "Cagents.app/Contents/Resources/Cagents.icns",
               "Cagents.app/Contents/_CodeSignature/CodeResources",
               "share/doc/cagents/LICENSE", "share/doc/cagents/THIRD-PARTY-NOTICES")


def macos_archive(path: Path, version: str, links: dict[str, str] | None = None):
    """The Apple Silicon archive scripts/package-macos makes, with LINKS added."""
    executables = {name for name in MACOS_FILES if name.startswith("bin/") or "/MacOS/" in name}
    archive(path, f"cagents-{version}", {name: b"x" for name in MACOS_FILES}, executables, links or {})


# GitHub for publication: releases are directories under $FAKE_GITHUB, tags
# are the checkout's own, and every request is logged.
GH = r"""#!/usr/bin/python3 -I
import hashlib, json, os, shutil, subprocess, sys, zlib
from datetime import datetime, timezone
from pathlib import Path

state = Path(os.environ["FAKE_GITHUB"])
origin = os.environ["FAKE_ORIGIN"]
arguments = sys.argv[1:]
with open(state / "requests.log", "a") as log:
    log.write(" ".join(arguments) + "\n")

def option(name):
    return arguments[arguments.index(name) + 1] if name in arguments else None

def releases():
    found = [json.loads((path / "release.json").read_text()) for path in sorted(state.glob("releases/*"))]
    # An asset uploaded again gets a new id; ids.json holds those.
    ids = json.loads((state / "ids.json").read_text()) if (state / "ids.json").exists() else {}
    omitted = set((state / "omit-digest").read_text().splitlines()) if (state / "omit-digest").exists() else set()
    overrides = json.loads((state / "asset-overrides.json").read_text()) if (state / "asset-overrides.json").exists() else {}
    for release in found:
        release.setdefault("prerelease", False)
        assets = []
        for asset in sorted((state / "releases" / release["tag_name"] / "assets").iterdir()):
            key = f"{release['tag_name']}/{asset.name}"
            item = {
                "name": asset.name, "size": asset.stat().st_size,
                "id": ids.get(key, zlib.crc32(key.encode())),
                "updated_at": datetime.fromtimestamp(asset.stat().st_mtime, timezone.utc).isoformat(),
            }
            if key not in omitted and "*" not in omitted and release["tag_name"] not in omitted:
                item["digest"] = "sha256:" + hashlib.sha256(asset.read_bytes()).hexdigest()
            if key in overrides:
                item.update(overrides[key])
            assets.append(item)
        extra = overrides.get(f"{release['tag_name']}/__extra__")
        if extra:
            assets.extend(extra)
        release["assets"] = assets
    return found

def release(tag):
    return next(item for item in releases() if item["tag_name"] == tag)

def save(item):
    directory = state / "releases" / item["tag_name"]
    (directory / "assets").mkdir(parents=True, exist_ok=True)
    item = {key: value for key, value in item.items() if key != "assets"}
    (directory / "release.json").write_text(json.dumps(item))

# As GitHub's documentation has it: only a full release can be the latest, and
# becomes it unless make_latest says otherwise.
def patch(item, fields):
    for name in ("draft", "prerelease"):
        if name in fields:
            item[name] = {"true": True, "false": False}[fields[name]]
    latest = fields.get("make_latest", "true")
    if item["draft"] or item["prerelease"]:
        if fields.get("make_latest") == "true":
            raise SystemExit("HTTP 422: drafts and prereleases cannot be set as latest")
    elif latest == "true":
        (state / "latest").write_text(item["tag_name"])
    item["name"] = fields.get("name", item.get("name"))
    if "body" in fields:
        item["body"] = Path(fields["body"].removeprefix("@")).read_text()

def reply(value):
    text = json.dumps(value)
    if option("--jq"):
        text = subprocess.run(["jq", "-r", option("--jq")], input=text, text=True, capture_output=True,
                              check=True).stdout
    sys.stdout.write(text if text.endswith("\n") else text + "\n")

def git(*args):
    return subprocess.run(["git", "-C", origin, *args], text=True, capture_output=True, check=True).stdout.strip()

if arguments[:2] == ["release", "download"]:
    directory = Path(option("--dir"))
    directory.mkdir(parents=True, exist_ok=True)
    patterns = [arguments[index + 1] for index, value in enumerate(arguments) if value == "--pattern"]
    assets = state / "releases" / arguments[2] / "assets"
    matched = [asset for asset in assets.iterdir() if not patterns or asset.name in patterns]
    if not matched:
        raise SystemExit("no assets match")
    for asset in matched:
        shutil.copyfile(asset, directory / asset.name)
    # Once downloaded, an asset named in swap-after-download/TAG is uploaded
    # again with the same bytes.
    swap = state / "swap-after-download" / arguments[2]
    if swap.exists():
        ids = json.loads((state / "ids.json").read_text()) if (state / "ids.json").exists() else {}
        ids[f"{arguments[2]}/{swap.read_text().strip()}"] = 999
        (state / "ids.json").write_text(json.dumps(ids))
        swap.unlink()
    publish = state / "publish-after-download" / arguments[2]
    if publish.exists():
        predecessor = release(publish.read_text().strip())
        predecessor["draft"] = False
        save(predecessor)
        publish.unlink()
elif arguments[:2] == ["release", "upload"]:
    files = [value for value in arguments[3:] if value.startswith("/")]
    for path in files:
        shutil.copyfile(path, state / "releases" / arguments[2] / "assets" / Path(path).name)
elif arguments[0] == "api":
    path = next(value for value in arguments[1:] if value.startswith("repos/"))
    method = option("--method") or "GET"
    tail = path.split("/", 3)[3] if path.count("/") >= 3 else ""
    if tail == "":
        reply({"full_name": "CarsonBurke/cagents"})
    elif tail.startswith("git/ref/tags/"):
        tag = tail.removeprefix("git/ref/tags/")
        reply({"object": {"sha": git("rev-parse", f"refs/tags/{tag}"), "type": git("cat-file", "-t", f"refs/tags/{tag}")}})
    elif tail.startswith("git/tags/"):
        sha = tail.removeprefix("git/tags/")
        object_line, type_line, *_ = git("cat-file", "tag", sha).splitlines()
        reply({"object": {"sha": object_line.split()[1], "type": type_line.split()[1]}})
    elif tail.startswith("releases?"):
        if method == "POST":
            raise SystemExit("unexpected")
        reply(releases())
    elif tail == "releases" and method == "POST":
        fields = dict(value.split("=", 1) for value in arguments if "=" in value and not value.startswith("repos/"))
        item = {"id": 100 + len(releases()), "tag_name": fields["tag_name"], "name": fields["name"], "draft": True,
                "body": Path(fields["body"].removeprefix("@")).read_text()}
        save(item)
        reply(release(item["tag_name"]))
    elif tail.startswith("releases/"):
        number = int(tail.removeprefix("releases/"))
        item = next(item for item in releases() if item["id"] == number)
        if method == "PATCH":
            fields = dict(value.split("=", 1) for value in arguments if "=" in value and not value.startswith("repos/"))
            patch(item, fields)
            item["html_url"] = f"https://github.com/CarsonBurke/cagents/releases/tag/{item['tag_name']}"
            save(item)
        reply(item)
    else:
        raise SystemExit(f"unexpected gh api {path}")
else:
    raise SystemExit(f"unexpected gh {arguments}")
"""


class PublisherSignatures(unittest.TestCase):
    def setUp(self):
        for command in ("ssh-keygen", "git", "jq", "sha256sum"):
            if shutil.which(command) is None:
                self.skipTest(f"{command} is not installed")
        temporary = tempfile.TemporaryDirectory(prefix="publisher-signatures-")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.environment = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        self.environment.update(
            HOME=str(self.directory / "home"), GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
            GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
            GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid",
            TMPDIR=str(self.directory), GITHUB_ACTIONS="",
        )
        (self.directory / "home").mkdir()
        self.keys = {name: self.keygen(name) for name in ("old", "new", "next", "stranger")}
        self.checkout = self.directory / "checkout"
        # The release notes each bundle's metadata carries.
        self.notes = "### New\n- Share chats (#1)\n"
        scripts = self.checkout / "scripts"
        scripts.mkdir(parents=True)
        for name in ("publish-release", "release-github-tags.sh", "release-signatures.sh", "release-metadata",
                     "release-files", "script_loader.py", "package-android", "check-update-sources",
                     "protocol_contract_source.py"):
            shutil.copy2(ROOT / "scripts" / name, scripts / name)
        # Artifact smoke has its own suite; here it only must be reached.
        self.smoke_calls = self.directory / "smoke-calls"
        (scripts / "smoke-release-artifacts").write_text(
            f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{self.smoke_calls}'\n")
        (scripts / "smoke-release-artifacts").chmod(0o755)
        self.git("init", "-q")
        self.origin = self.directory / "origin.git"
        self.git("init", "-q", "--bare", str(self.origin))
        self.git("remote", "add", "origin", str(self.origin))
        self.release("0.2.3", ["old"], generation=1)
        self.release("0.2.4", ["old", "new"])
        self.release("0.2.5", ["old", "new"])

    def keygen(self, name: str) -> Path:
        key = self.directory / f"{name}-key"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(key)],
                       check=True, timeout=HANG_GUARD)
        return key

    def git(self, *args: str) -> str:
        return subprocess.run(["git", "-C", str(self.checkout), *args], check=True, text=True,
                              capture_output=True, env=self.environment, timeout=HANG_GUARD).stdout

    def release(self, version: str, trusted: list[str], generation: int = 2, *,
                protocol: int = 9, qualified: tuple[int, ...] = (), retired: tuple[int, ...] = (),
                browser_host: bool = False):
        """Commits and tags a source of VERSION that trusts the TRUSTED keys,
        of trust GENERATION, which sources before generations do not name."""
        feed = self.checkout / "src/update/feed.rs"
        feed.parent.mkdir(parents=True, exist_ok=True)
        feed.write_text(f"const GENERATION: usize = {generation};\n" if generation > 1 else "// no generations\n")
        for manifest in MANIFESTS:
            path = self.checkout / manifest
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f'[package]\nname = "{path.parent.name}"\nversion = "{version}"\n')
        ipc = self.checkout / "src/terminal/ipc.rs"
        ipc.parent.mkdir(parents=True, exist_ok=True)
        ipc.write_text(f"pub const PROTOCOL_VERSION: u16 = {protocol};\n")
        released_sources = "".join(
            f'    ReleasedSource {{ protocol: {value}, release: "fixture" }},\n' for value in qualified
        )
        retired_sources = "".join(f'    ({value}, "fixture"),\n' for value in retired)
        (feed.parent / "source.rs").write_text(
            "pub(crate) const RELEASED_SOURCES: &[ReleasedSource] = &[\n"
            + released_sources + "];\n"
            "pub(crate) const RETIRED_SOURCES: &[(u16, &str)] = &[\n"
            + retired_sources + "];\n"
        )
        if browser_host:
            table = self.checkout / "packaging/cef-runtime-depends"
            table.parent.mkdir(parents=True, exist_ok=True)
            table.write_text("libc.so.6 libc6\n")
            manifest = self.checkout / "crates/cagents-browser/Cargo.toml"
            manifest.parent.mkdir(parents=True, exist_ok=True)
            manifest.write_text(f'[package]\nname = "cagents-browser"\nversion = "{version}"\n')
        keys = self.checkout / "src/update/release-keys.pub"
        keys.parent.mkdir(parents=True, exist_ok=True)
        keys.write_text("# trusted\n" + "".join(
            Path(f"{self.keys[name]}.pub").read_text()
            for name in trusted))
        self.git("add", "-A")
        self.git("commit", "-q", "-m", f"release {version}")
        self.git("tag", "-a", f"v{version}", "-m", f"v{version}")

    def bundle(self, version: str, signers: list[str], variant: str = "", macos: bool = False,
               android: bool = False, appimage: bool = False, browser: bool = False) -> Path:
        """A complete bundle of VERSION, its metadata signed by SIGNERS in
        order; another VARIANT is another build of it. MACOS, ANDROID and
        APPIMAGE add their platform assets."""
        dist = Path(tempfile.mkdtemp(prefix=f"dist-{version}-", dir=self.directory))
        cagents_archive(dist / f"cagents-{version}-{TARGET}.tar.gz", "cagents", version, "dev.cagents.Cagents",
                        browser)
        editor_archive(dist / f"ceditor-{version}-{TARGET}.tar.gz", version)
        for name in (f"cagents_{version}_amd64.deb", f"cagents-{version}-sizes.txt"):
            (dist / name).write_text(name + variant)
        (dist / "install.sh").write_text("#!/bin/sh\nDEFAULT_REPOSITORY='CarsonBurke/cagents'\n")
        if appimage:
            for name in (f"cagents-{version}-x86_64.AppImage", "cagents-x86_64.AppImage"):
                (dist / name).write_bytes(b"offline AppImage fixture")

        def sums(manifest: str, names: list[str]):
            lines = subprocess.run(["sha256sum", "--", *names], cwd=dist, check=True, text=True,
                                   capture_output=True, timeout=HANG_GUARD).stdout
            (dist / manifest).write_text(lines)
        sums("SHA256SUMS-ceditor", [f"ceditor-{version}-{TARGET}.tar.gz"])
        sums("SHA256SUMS", sorted(path.name for path in dist.iterdir()))
        if macos:
            macos_archive(dist / f"cagents-{version}-aarch64-apple-darwin.tar.gz", version)
            (dist / "install-macos.sh").write_text("#!/bin/sh\nDEFAULT_REPOSITORY='CarsonBurke/cagents'\n")
            sums("SHA256SUMS-macos", [f"cagents-{version}-aarch64-apple-darwin.tar.gz", "install-macos.sh"])
        if android:
            apk_names = [f"cagents-android-{version}.apk", "cagents-android.apk"]
            for name in apk_names:
                (dist / name).write_bytes(b"fixture APK")
            sums("SHA256SUMS-android", apk_names)
        if tuple(map(int, version.split("."))) >= (0, 2, 20):
            commit, protocol = self.source(version)
            subprocess.run([sys.executable, "-I", str(self.checkout / "scripts/release-files"), "make",
                            "--source-commit", commit, "--protocol", protocol, "--output", str(dist),
                            *map(str, dist.glob("cagents-*.tar.gz"))],
                           check=True, capture_output=True, env=self.environment, timeout=HANG_GUARD)
        self.write_metadata(dist, version)
        self.sign(dist, signers)
        return dist

    def source(self, version: str) -> tuple[str, str]:
        """The commit of VERSION's tag and its daemon protocol."""
        commit = self.git("rev-parse", f"v{version}^{{commit}}").strip()
        ipc = self.git("show", f"{commit}:src/terminal/ipc.rs")
        for line in ipc.splitlines():
            if line.startswith("pub const PROTOCOL_VERSION: u16 = "):
                return commit, line.rsplit(" ", 1)[1].strip().removesuffix(";")
        return commit, ipc.rsplit(" ", 1)[1].strip().removesuffix(";")

    def write_metadata(self, dist: Path, version: str):
        """Writes DIST's metadata, with release notes as the release workflow makes them."""
        commit, protocol = self.source(version)
        notes = dist.parent / f"{dist.name}-notes.md"
        notes.write_text(self.notes)
        subprocess.run([sys.executable, "-I", str(self.checkout / "scripts/release-metadata"), "write",
                        "--dir", str(dist), "--version", version, "--source-commit", commit, "--protocol", protocol,
                        "--notes", str(notes)],
                       check=True, capture_output=True, timeout=HANG_GUARD)

    def sign(self, dist: Path, signers: list[str], namespace: str = "cagents-release"):
        # ssh-keygen would ask before it replaces one.
        (dist / "release-metadata.json.sig").unlink(missing_ok=True)
        signature = ""
        for signer in signers:
            subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-n", namespace, "-f", str(self.keys[signer]),
                            str(dist / "release-metadata.json")], check=True, capture_output=True,
                           timeout=HANG_GUARD)
            made = dist / "release-metadata.json.sig"
            signature += made.read_text()
            made.unlink()
        (dist / "release-metadata.json.sig").write_text(signature)

    def verify(self, version: str, dist: Path, *extra: str) -> subprocess.CompletedProcess:
        return subprocess.run([str(self.checkout / "scripts/publish-release"), "--version", version,
                               "--dist", str(dist), "--verify-only", *extra],
                              cwd=self.checkout, text=True, capture_output=True, env=self.environment,
                              timeout=HANG_GUARD)

    def bridges(self, **published: Path) -> Path:
        """A --bridge directory holding, under each published NAME, the
        signed metadata of the bundle given for it."""
        directory = Path(tempfile.mkdtemp(prefix="bridges-", dir=self.directory))
        for name, bundle in published.items():
            name = name.replace("_", "-") + ".json"
            shutil.copyfile(bundle / "release-metadata.json", directory / name)
            shutil.copyfile(bundle / "release-metadata.json.sig", directory / f"{name}.sig")
        return directory

    def published(self, version: str, bundle: Path, names: dict[str, str]):
        """Publishes BUNDLE's metadata as VERSION's release, under NAMES
        (published name: bundle name)."""
        github = self.directory / "github"
        assets = github / "releases" / f"v{version}" / "assets"
        assets.mkdir(parents=True)
        (assets.parent / "release.json").write_text(
            f'{{"id": {len(list(github.glob("releases/*")))}, "tag_name": "v{version}", "draft": false, "body": ""}}')
        (github / "latest").write_text(f"v{version}")
        for published, name in names.items():
            shutil.copyfile(bundle / name, assets / published)
        if self.git("tag", "--list", f"v{version}"):
            self.git("push", "-q", "origin", f"refs/tags/v{version}")

    def publish(self, version: str, dist: Path, *extra: str) -> subprocess.CompletedProcess:
        tools = self.directory / "tools"
        tools.mkdir(exist_ok=True)
        (tools / "gh").write_text(GH)
        (tools / "gh").chmod(0o755)
        (self.directory / "github").mkdir(exist_ok=True)
        if "--push-tag" not in extra:
            self.git("push", "-q", "origin", f"refs/tags/v{version}")
        environment = dict(self.environment, PATH=f"{tools}:{os.environ['PATH']}",
                           FAKE_GITHUB=str(self.directory / "github"), FAKE_ORIGIN=str(self.origin))
        return subprocess.run([str(self.checkout / "scripts/publish-release"), "--version", version,
                               "--dist", str(dist), *extra], cwd=self.checkout, text=True, capture_output=True,
                              env=environment, timeout=HANG_GUARD)

    def on_github(self, version: str, *arguments: str) -> subprocess.CompletedProcess:
        """Runs a step on VERSION's release as GitHub has it."""
        environment = dict(self.environment, PATH=f"{self.directory / 'tools'}:{os.environ['PATH']}",
                           FAKE_GITHUB=str(self.directory / "github"), FAKE_ORIGIN=str(self.origin))
        return subprocess.run([str(self.checkout / "scripts/publish-release"), "--version", version, *arguments],
                              cwd=self.checkout, text=True, capture_output=True, env=environment, timeout=HANG_GUARD)

    def promote(self, version: str, digest: str) -> subprocess.CompletedProcess:
        """Publishes VERSION's draft as rehearsed with metadata of DIGEST."""
        return self.on_github(version, "--promote", digest)

    def offer(self, version: str, digest: str, canaries=None) -> subprocess.CompletedProcess:
        """Offers VERSION's prerelease to everybody, with CANARIES, by default passing ones."""
        path = self.directory / "canaries.json"
        path.write_text(json.dumps(canaries or self.canaries(version, digest)))
        return self.on_github(version, "--offer", digest, "--canaries", str(path))

    def canaries(self, version: str, digest: str) -> dict:
        # The newest before it that everybody was offered, which isn't the latest after one was taken back.
        releases = (json.loads(path.read_text()) | {"version": path.parent.name[1:]}
                    for path in (self.directory / "github/releases").glob("v*/release.json"))
        number = lambda version: tuple(map(int, version.split(".")))
        source = max((release["version"] for release in releases
                      if not release["draft"] and not release.get("prerelease") and number(release["version"]) < number(version)),
                     key=number)
        return {"version": version, "metadata_sha256": digest,
                "canaries": [{"platform": platform, "from_version": source, "to_this": "passed", "from_this": "passed"}
                             for platform in (TARGET, "aarch64-apple-darwin")]}

    def state(self, version: str) -> str:
        """What VERSION's release on GitHub is now."""
        release = json.loads((self.directory / f"github/releases/v{version}/release.json").read_text())
        if release["draft"]:
            return "draft"
        if release.get("prerelease"):
            return "prerelease"
        return "latest" if self.latest() == f"v{version}" else "published"

    def latest(self) -> str:
        return (self.directory / "github/latest").read_text()

    def in_trial(self, version="0.2.20"):
        """VERSION published as a prerelease, and the digest of its metadata."""
        self.publish_draft_predecessors()
        self.release(version, ["old", "new"])
        release = self.leave_draft(version, self.desktop_bundle(version))
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote(version, digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state(version), self.latest()), ("prerelease", "v0.2.4"))
        return release, digest

    def historical_draft(self, *, android=False, appimage=False, disk_image=False):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        release = self.bundle("0.2.4", ["old"], macos=android or disk_image, android=android, appimage=appimage)
        if disk_image:
            self.add_disk_images(release, "0.2.4", ["old"])
        return self.leave_draft("0.2.4", release)

    def drafted(self):
        self.publish_draft_predecessors()
        return self.leave_draft("0.2.5", self.desktop_bundle())

    def leave_draft(self, version: str, release: Path):
        result = self.publish(version, release, "--draft")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"Verified v{version} as a draft", result.stdout)
        return release

    def assertRefused(self, result: subprocess.CompletedProcess, reason: str):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(reason, result.stderr)

    def publish_draft_predecessors(self):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        names = ("release-metadata.json", "release-metadata.json.sig")
        self.published("0.2.4", self.bundle("0.2.4", ["old"]), {name: name for name in names})

    def desktop_bundle(self, version="0.2.5", *, appimage=True, macos=True, dmg=True, variant="", signers=("new",)):
        dist = self.bundle(version, list(signers), variant=variant, macos=macos, appimage=appimage)
        if dmg:
            self.add_disk_images(dist, version, list(signers))
        return dist

    def test_modern_drafts_require_desktop_assets_even_from_a_pre_integration_source(self):
        # The tag in this fixture predates the combined workflow.
        self.publish_draft_predecessors()
        candidate = self.desktop_bundle()
        digest = hashlib.sha256((candidate / "release-metadata.json").read_bytes()).hexdigest()
        created = self.publish("0.2.5", candidate, "--draft", "--expect-metadata", digest)
        self.assertEqual(created.returncode, 0, created.stderr)
        draft = self.directory / "github/releases/v0.2.5"
        served = draft / "assets"
        original_assets = {path.name: path.read_bytes() for path in served.iterdir()}
        for name in ("Cagents-0.2.5-arm64.dmg", "Cagents-arm64.dmg", "cagents-0.2.5-x86_64.AppImage",
                     "cagents-x86_64.AppImage", "SHA256SUMS-macos", "SHA256SUMS"):
            self.assertEqual((served / name).read_bytes(), (candidate / name).read_bytes())
        self.assertEqual((served / "release-metadata-2.json.sig").read_bytes(),
                         (candidate / "release-metadata.json.sig").read_bytes())

        for omit, expected in (({"appimage": False}, "cagents-x86_64.AppImage"),
                               ({"dmg": False}, "Cagents-arm64.dmg"),
                               ({"macos": False, "dmg": False}, "SHA256SUMS-macos"),
                               ({"appimage": False, "macos": False, "dmg": False}, "missing assets")):
            with self.subTest(omission=expected):
                incomplete = self.desktop_bundle(**omit)
                incomplete_digest = hashlib.sha256((incomplete / "release-metadata.json").read_bytes()).hexdigest()
                refused = self.publish("0.2.5", incomplete, "--draft", "--expect-metadata", incomplete_digest)
                self.assertRefused(refused, expected)
                for path in served.iterdir():
                    if not path.name.startswith("release-metadata"):
                        path.unlink()
                for path in incomplete.iterdir():
                    name = path.name.replace("release-metadata.json", "release-metadata-2.json")
                    shutil.copyfile(path, served / name)
                self.assertRefused(self.promote("0.2.5", incomplete_digest), expected)
                self.assertTrue(json.loads((draft / "release.json").read_text())["draft"])

        for name, content in original_assets.items():
            (served / name).write_bytes(content)
        promoted = self.promote("0.2.5", digest)
        self.assertEqual(promoted.returncode, 0, promoted.stderr)
        self.assertEqual({path.name: path.read_bytes() for path in served.iterdir()}, original_assets)

    def test_actions_draft_rejects_a_different_signed_bundle_or_swapped_signature(self):
        self.publish_draft_predecessors()
        original = self.desktop_bundle()
        alternative = self.desktop_bundle(variant="another build of the same source")
        digest = hashlib.sha256((original / "release-metadata.json").read_bytes()).hexdigest()
        alternative_digest = hashlib.sha256((alternative / "release-metadata.json").read_bytes()).hexdigest()
        self.assertRefused(self.publish("0.2.5", alternative, "--draft", "--expect-metadata", digest),
                           "release metadata digest differs from the signed Actions bundle")

        shutil.copyfile(original / "release-metadata.json.sig", alternative / "release-metadata.json.sig")
        self.assertRefused(self.publish("0.2.5", alternative, "--draft", "--expect-metadata", alternative_digest),
                           "not a signature by a key the tagged source trusts")
        self.assertFalse((self.directory / "github/releases/v0.2.5").exists())

    def test_a_draft_of_files_the_workflow_installed_and_ran_is_not_installed_again(self):
        self.publish_draft_predecessors()
        candidate = self.desktop_bundle()
        digest = hashlib.sha256((candidate / "release-metadata.json").read_bytes()).hexdigest()
        self.assertRefused(self.publish("0.2.5", candidate, "--draft", "--smoke-tested"), "--expect-metadata")
        self.smoke_calls.unlink(missing_ok=True)
        tested = ("--draft", "--smoke-tested", "--expect-metadata", digest)
        changed = candidate / "cagents-x86_64.AppImage"
        content = changed.read_bytes()
        changed.write_bytes(content + b"changed")
        self.assertRefused(self.publish("0.2.5", candidate, *tested), "checksum verification failed: SHA256SUMS")
        self.assertFalse((self.directory / "github/releases/v0.2.5").exists())
        changed.write_bytes(content)
        created = self.publish("0.2.5", candidate, *tested)
        self.assertEqual(created.returncode, 0, created.stderr)
        self.assertFalse(self.smoke_calls.exists())

    def test_historical_linux_only_draft_can_still_be_promoted(self):
        release = self.historical_draft()
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.4", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        served = self.directory / "github/releases/v0.2.4/assets"
        self.assertCountEqual((path.name for path in served.iterdir()),
                              [path.name for path in release.iterdir()]
                              + ["release-metadata-2.json", "release-metadata-2.json.sig"])

    def test_the_bridge_release_is_signed_once_by_a_key_the_previous_release_trusts(self):
        result = self.verify("0.2.4", self.bundle("0.2.4", ["old"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Validated v0.2.4: 11 assets", result.stdout)
        # 0.2.3 reads exactly one signature, so a second one would strand it.
        self.assertRefused(self.verify("0.2.4", self.bundle("0.2.4", ["old", "new"])), "exactly one signature")
        # Signed by a key only 0.2.4 trusts, 0.2.3 could not install it.
        self.assertRefused(self.verify("0.2.4", self.bundle("0.2.4", ["new"])), "v0.2.3 trusts")

    def test_a_later_release_carries_the_bridge_and_may_hold_several_signatures(self):
        bridge = self.bundle("0.2.4", ["old"])
        self.assertEqual(self.verify("0.2.5", self.bundle("0.2.5", ["new"]), "--bridge", str(bridge)).returncode, 0)
        # One signature by a trusted key is enough; the stranger's is not needed.
        result = self.verify("0.2.5", self.bundle("0.2.5", ["stranger", "new"]), "--bridge", str(bridge))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRefused(self.verify("0.2.5", self.bundle("0.2.5", ["stranger"]), "--bridge", str(bridge)),
                           "not a signature by a key the tagged source trusts")
        # Offline verification cannot fetch the bridge, so it must be given.
        self.assertRefused(self.verify("0.2.5", self.bundle("0.2.5", ["new"])), "--bridge")

    def test_a_release_with_the_browser_host_must_ship_its_tree_and_smoke_it(self):
        bridge = ["--bridge", str(self.bundle("0.2.4", ["old"]))]
        self.smoke_calls.unlink(missing_ok=True)
        self.assertEqual(self.verify("0.2.5", self.bundle("0.2.5", ["new"]), *bridge).returncode, 0)
        self.assertIn("--without-browser-host", self.smoke_calls.read_text())
        # A source from before the host must not ship the tree.
        self.assertRefused(self.verify("0.2.5", self.bundle("0.2.5", ["new"], browser=True), *bridge),
                           "unexpected, missing, or duplicate archive members")
        self.release("0.2.6", ["old", "new"], browser_host=True)
        self.assertRefused(self.verify("0.2.6", self.bundle("0.2.6", ["new"]), *bridge),
                           "unexpected, missing, or duplicate archive members")
        self.smoke_calls.unlink()
        result = self.verify("0.2.6", self.bundle("0.2.6", ["new"], browser=True), *bridge)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("--without-browser-host", self.smoke_calls.read_text())

    def test_a_bridge_must_be_the_bridge_releases_metadata_signed_for_the_builds_before_it(self):
        release = self.bundle("0.2.5", ["new"])
        self.assertRefused(self.verify("0.2.5", release, "--bridge", str(self.bundle("0.2.4", ["new"]))),
                           "not signed by a key v0.2.3 trusts")
        self.assertRefused(self.verify("0.2.5", release, "--bridge", str(self.bundle("0.2.4", ["old", "old"]))),
                           "exactly one signature")
        self.release("0.2.6", ["old", "new"])
        self.assertRefused(self.verify("0.2.5", release, "--bridge", str(self.bundle("0.2.6", ["old"]))), "is not v0.2.4's")
        # A release that leads an older generation on itself answers to its keys.
        self.assertRefused(self.verify("0.2.5", release, "--bridge", str(release)), "not signed by a key v0.2.3 trusts")

    def test_every_build_of_a_generation_must_verify_its_later_releases(self):
        # 0.2.6 trusts only the next key; builds of 0.2.4 and 0.2.5 do not.
        self.release("0.2.6", ["next"])
        bridge = self.bridges(release_metadata=self.bundle("0.2.4", ["old"]))
        self.assertRefused(self.verify("0.2.6", self.bundle("0.2.6", ["next"]), "--bridge", str(bridge)),
                           "not signed by a key v0.2.4 trusts")

    def test_a_new_generation_recovers_from_a_withdrawn_key_without_stranding_anyone(self):
        # The Actions key ("new") leaked: 0.2.6 drops it for "next" and begins
        # generation 3, signed by the security key every generation 2 build trusts.
        self.release("0.2.6", ["old", "next"], generation=3)
        self.release("0.2.7", ["old", "next"], generation=3)
        legacy = self.bundle("0.2.4", ["old"])
        older = self.bridges(release_metadata=legacy)
        self.assertRefused(self.verify("0.2.6", self.bundle("0.2.6", ["next"]), "--bridge", str(older)),
                           "not signed by a key v0.2.4 trusts")
        recovery = self.bundle("0.2.6", ["old"])
        result = self.verify("0.2.6", recovery, "--bridge", str(older))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Validated v0.2.6: 13 assets", result.stdout)
        # Later releases need only the new key: generation 2 builds read
        # 0.2.6's metadata, which they trust, and generation 1 builds 0.2.4's.
        both = self.bridges(release_metadata=legacy, release_metadata_2=recovery)
        result = self.verify("0.2.7", self.bundle("0.2.7", ["next"]), "--bridge", str(both))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRefused(self.verify("0.2.7", self.bundle("0.2.7", ["new"]), "--bridge", str(both)),
                           "the tagged source trusts")
        self.assertRefused(self.verify("0.2.7", self.bundle("0.2.7", ["next"]), "--bridge", str(older)),
                           "release-metadata-2.json")
        wrong = self.bridges(release_metadata=legacy, release_metadata_2=self.bundle("0.2.5", ["new"]))
        self.assertRefused(self.verify("0.2.7", self.bundle("0.2.7", ["next"]), "--bridge", str(wrong)),
                           "is not v0.2.6's")

    def test_a_generation_follows_the_one_before_it(self):
        self.release("0.2.6", ["old", "new"], generation=4)
        self.assertRefused(self.verify("0.2.6", self.bundle("0.2.6", ["new"])), "follows the one before")
        self.release("0.2.7", ["old", "new"], generation=1)
        self.assertRefused(self.verify("0.2.7", self.bundle("0.2.7", ["new"])), "follows the one before")

    def test_a_new_generation_keeps_the_previous_generations_macos_build(self):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        bridge = self.bundle("0.2.4", ["old"])
        metadata = ("release-metadata.json", "release-metadata.json.sig")
        self.published("0.2.4", bridge, {name: name for name in metadata})
        macos = self.bundle("0.2.5", ["new"], macos=True)
        macos_assets = ("cagents-0.2.5-aarch64-apple-darwin.tar.gz", "install-macos.sh", "SHA256SUMS-macos")
        self.published("0.2.5", macos, {name: name for name in macos_assets})

        self.release("0.2.6", ["new"])
        ordinary = self.publish("0.2.6", self.bundle("0.2.6", ["new"]))
        self.assertEqual(ordinary.returncode, 0, ordinary.stderr)

        self.release("0.2.7", ["new", "next"], generation=3)
        candidate = self.bundle("0.2.7", ["new"])
        self.assertRefused(self.publish("0.2.7", candidate, "--draft"), "needs the Apple Silicon build")
        draft = self.directory / "github/releases/v0.2.7"
        self.assertFalse(draft.exists())
        candidate = self.desktop_bundle("0.2.7")
        accepted = self.publish("0.2.7", candidate, "--draft")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        carried = draft / "assets/release-metadata-2.json"
        self.assertEqual(carried.read_bytes(), (candidate / "release-metadata.json").read_bytes())

    def test_from_0_2_20_on_a_release_without_the_macos_build_is_not_published(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        for options in ([], ["--draft"], ["--push-tag"]):
            self.assertRefused(self.publish("0.2.20", self.bundle("0.2.20", ["old"]), *options),
                               "has no Apple Silicon build, and without one v0.2.20 could never be offered to everybody")
        self.assertFalse((self.directory / "github/releases/v0.2.20").exists())
        log = self.directory / "github/requests.log"
        self.assertNotIn("--method", log.read_text() if log.exists() else "")

    def test_a_macos_release_published_during_bridge_validation_keeps_the_draft(self):
        self.drafted()
        self.release("0.2.6", ["new", "next"], generation=3)
        pending = self.directory / "github/publish-after-download/v0.2.6"
        pending.parent.mkdir(parents=True)
        pending.write_text("v0.2.5\n")
        candidate = self.bundle("0.2.6", ["new"])
        self.assertRefused(self.publish("0.2.6", candidate), "the published release inventory changed")
        draft = self.directory / "github/releases/v0.2.6/release.json"
        self.assertIn('"draft": true', draft.read_text())
        self.assertRefused(self.publish("0.2.6", candidate), "needs the Apple Silicon build")

    def test_the_update_status_is_no_release_of_cagents_and_may_appear_meanwhile(self):
        self.publish_draft_predecessors()
        status = self.directory / "github/releases/update-status"
        (status / "assets").mkdir(parents=True)
        (status / "assets/cagents-update-status.json").write_text("{}")
        (status / "release.json").write_text('{"id": 99, "tag_name": "update-status", "draft": true, "body": ""}')
        pending = self.directory / "github/publish-after-download/v0.2.5"
        pending.parent.mkdir(parents=True)
        pending.write_text("update-status\n")
        self.leave_draft("0.2.5", self.desktop_bundle())
        self.assertIn('"draft": false', (status / "release.json").read_text())

    def test_publication_keeps_the_protocol_of_every_shipped_release(self):
        self.release("0.2.6", ["new"], generation=1, protocol=253)
        self.published("0.2.6", self.bundle("0.2.6", ["new"]), {
            "release-metadata.json": "release-metadata.json",
            "release-metadata.json.sig": "release-metadata.json.sig",
        })
        # One that never got beyond its canaries runs somewhere all the same.
        shipped = self.directory / "github/releases/v0.2.6/release.json"
        shipped.write_text(json.dumps(json.loads(shipped.read_text()) | {"prerelease": True}))
        (self.directory / "github/latest").write_text("v0.2.5")
        self.release("0.2.7", ["new"], generation=1, protocol=265, retired=(253,))
        self.release("0.2.8", ["new"], generation=1, protocol=266)
        self.release("0.2.9", ["new"], generation=1, protocol=267, qualified=(253,), retired=(265, 266))

        self.assertRefused(self.publish("0.2.7", self.bundle("0.2.7", ["new"])),
                           "v0.2.6 published protocol 253, which is retired")
        self.assertRefused(self.publish("0.2.8", self.bundle("0.2.8", ["new"])),
                           "v0.2.6 published protocol 253, which this release does not qualify")
        accepted = self.publish("0.2.9", self.bundle("0.2.9", ["new"]))
        self.assertEqual(accepted.returncode, 0, accepted.stderr)

    def test_publication_carries_the_bridge_as_the_bridge_release_serves_it(self):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        bridge = self.bundle("0.2.4", ["old"])
        self.published("0.2.4", bridge, {"release-metadata.json": "release-metadata.json",
                                         "release-metadata.json.sig": "release-metadata.json.sig"})
        release = self.bundle("0.2.5", ["new"])
        # A supplied copy that is not what 0.2.4 serves is refused.
        result = self.publish("0.2.5", release, "--bridge", str(self.bundle("0.2.4", ["new"])))
        self.assertRefused(result, "differs from what v0.2.4 publishes")
        result = self.publish("0.2.5", release)
        self.assertEqual(result.returncode, 0, result.stderr)
        served = self.directory / "github/releases/v0.2.5/assets"
        self.assertEqual((served / "release-metadata.json.sig").read_bytes(),
                         (bridge / "release-metadata.json.sig").read_bytes())
        self.assertEqual((served / "release-metadata-2.json").read_bytes(),
                         (release / "release-metadata.json").read_bytes())
        self.assertIn('"draft": false', (self.directory / "github/releases/v0.2.5/release.json").read_text())

    def test_a_draft_is_published_only_as_it_was_rehearsed(self):
        release = self.drafted()
        state = self.directory / "github/releases/v0.2.5"
        self.assertIn('"draft": true', (state / "release.json").read_text())
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        self.assertRefused(self.promote("0.2.5", "0" * 64), "is not what was rehearsed")
        self.assertRefused(self.promote("0.2.5", "rehearsed"), "SHA-256")
        self.assertIn('"draft": true', (state / "release.json").read_text())
        # The draft was smoke-tested before it was left; promotion runs none.
        smoke = self.checkout / "scripts/smoke-release-artifacts"
        smoke.write_text("#!/bin/sh\nexit 1\n")
        uploads = sum(line.startswith("release upload") for line in
                      (self.directory / "github/requests.log").read_text().splitlines())
        result = self.promote("0.2.5", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Published v0.2.5 from its verified, rehearsed draft", result.stdout)
        # Whoever names its version gets it; what everybody is offered stays.
        self.assertEqual((self.state("0.2.5"), self.latest()), ("prerelease", "v0.2.4"))
        # It publishes the draft as it was, uploading nothing.
        self.assertEqual(sum(line.startswith("release upload") for line in
                             (self.directory / "github/requests.log").read_text().splitlines()), uploads)
        self.assertRefused(self.promote("0.2.5", digest), "is published already, as a prerelease")

    def test_a_prerelease_is_offered_to_everybody_once_its_canaries_passed(self):
        release, digest = self.in_trial()
        before = json.loads((self.directory / "github/releases/v0.2.20/release.json").read_text())
        requests = self.directory / "github/requests.log"
        requests.write_text("")
        result = self.offer("0.2.20", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state("0.2.20"), self.latest()), ("latest", "v0.2.20"))
        # With GitHub digests on every asset, offer downloads only the small
        # metadata, signature, checksum, installer and file-list assets and
        # changes nothing else, in one request.
        log = requests.read_text().splitlines()
        downloads = [line for line in log if line.startswith("release download v0.2.20 ")]
        self.assertEqual(len(downloads), 1)
        self.assertIn("--pattern", downloads[0])
        for large in (
            f"cagents-0.2.20-{TARGET}.tar.gz",
            "cagents_0.2.20_amd64.deb",
            "cagents-0.2.20-x86_64.AppImage",
            "cagents-0.2.20-aarch64-apple-darwin.tar.gz",
            "Cagents-0.2.20-arm64.dmg",
            f"cagents-0.2.20-{TARGET}.pieces",
            "cagents-0.2.20-aarch64-apple-darwin.pieces",
        ):
            self.assertNotIn(large, downloads[0])
        self.assertFalse(any(line.startswith("release upload") for line in log))
        self.assertEqual(sum("--method" in line for line in log), 1)
        after = json.loads((self.directory / "github/releases/v0.2.20/release.json").read_text())
        self.assertEqual(before["name"], "cagents and ceditor v0.2.20 (nightly)")
        self.assertEqual(after, before | {"prerelease": False, "name": "cagents and ceditor v0.2.20",
                                          "body": before["body"] + "\n<!-- offered to everybody -->\n"})
        # A withdrawn release is a full one that isn't the latest, and isn't made it again.
        (self.directory / "github/latest").write_text("v0.2.4")
        self.assertRefused(self.offer("0.2.20", digest), "published already, and not as a prerelease")
        self.assertEqual(self.latest(), "v0.2.4")

    def test_a_release_is_offered_only_with_passing_canaries_of_that_build_on_both_platforms(self):
        _, digest = self.in_trial()
        passed = self.canaries("0.2.20", digest)
        linux, mac = passed["canaries"]
        for name, canaries in {
            "another version": passed | {"version": "0.2.19"},
            "another build": passed | {"metadata_sha256": "0" * 64},
            "no Mac": passed | {"canaries": [linux]},
            "one platform twice": passed | {"canaries": [linux, linux]},
            "another platform too": passed | {"canaries": [linux, mac, linux | {"platform": "x86_64-apple-darwin"}]},
            "did not update to it": passed | {"canaries": [linux | {"to_this": "failed"}, mac]},
            "nobody updated on from it": passed | {"canaries": [linux, mac | {"from_this": "failed"}]},
            "a step left out": passed | {"canaries": [linux, {key: value for key, value in mac.items() if key != "from_this"}]},
            "not from what everybody has": passed | {"canaries": [linux, mac | {"from_version": "0.2.3"}]},
            "a field nobody knows": passed | {"note": "the rest failed"},
            "no canaries": {"version": "0.2.20", "metadata_sha256": digest},
            "a list": [passed],
        }.items():
            with self.subTest(name):
                self.assertRefused(self.offer("0.2.20", digest, canaries), "so it is not offered to everybody")
        self.assertRefused(self.on_github("0.2.20", "--offer", digest), "needs the results of the canaries")
        self.assertRefused(self.on_github("0.2.20", "--offer", digest, "--canaries", "/nowhere"), "are not at /nowhere")
        self.assertRefused(self.on_github("0.2.20", "--promote", digest, "--canaries", "/nowhere"), "is for --offer")
        self.assertRefused(self.on_github("0.2.20", "--promote", digest, "--offer", digest), "two steps")
        self.assertRefused(self.offer("0.2.5", digest), "has no file lists")
        self.assertEqual((self.state("0.2.20"), self.latest()), ("prerelease", "v0.2.4"))
        # The way on from it is shown for its commit in the background: a missing proof stops nothing.
        unproven = passed | {"canaries": [canary | {"from_this": "not run"} for canary in (linux, mac)]}
        offered = self.offer("0.2.20", digest, unproven)
        self.assertEqual(offered.returncode, 0, offered.stderr)
        self.assertEqual(self.latest(), "v0.2.20")

    def test_a_prerelease_whose_description_was_edited_on_github_is_offered(self):
        _, digest = self.in_trial()
        state = self.directory / "github/releases/v0.2.20/release.json"
        release = json.loads(state.read_text())
        release["body"] = ("Please try this one.\n" + release["body"]).replace("\n", "\r\n")
        state.write_text(json.dumps(release))
        self.assertOffered("0.2.20", digest)
        self.assertIn("Please try this one.", self.body("0.2.20"))

    def test_a_prerelease_that_changed_is_not_offered(self):
        release, digest = self.in_trial()
        assets = self.directory / "github/releases/v0.2.20/assets"
        self.assertRefused(self.offer("0.2.20", "0" * 64), "is not what was rehearsed")
        for target in (TARGET, "aarch64-apple-darwin"):
            for kind in ("files.json", "pieces"):
                name = f"cagents-0.2.20-{target}.{kind}"
                (assets / name).unlink()
                self.assertRefused(self.offer("0.2.20", digest), f"v0.2.20 has no {name}")
                shutil.copyfile(release / name, assets / name)
        name = f"cagents-0.2.20-{TARGET}.pieces"
        (assets / name).write_bytes(b"something else")
        self.assertRefused(self.offer("0.2.20", digest), "release metadata does not match")
        shutil.copyfile(release / name, assets / name)
        # The same bytes uploaded again are still not what was verified.
        swap = self.directory / "github/swap-after-download/v0.2.20"
        swap.parent.mkdir(parents=True)
        swap.write_text(name)
        self.assertRefused(self.offer("0.2.20", digest), "the prerelease of v0.2.20 changed while it was verified")
        self.assertEqual((self.state("0.2.20"), self.latest()), ("prerelease", "v0.2.4"))
        result = self.offer("0.2.20", digest)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_release_that_failed_its_canaries_uses_up_its_number_and_still_updates(self):
        release, digest = self.in_trial()
        # Its number is above every release before the next one, and never below.
        self.release("0.2.21", ["old", "new"])
        following = self.desktop_bundle("0.2.21")
        self.leave_draft("0.2.21", following)
        following_digest = hashlib.sha256((following / "release-metadata.json").read_bytes()).hexdigest()
        self.assertRefused(self.offer("0.2.21", following_digest), "v0.2.21 is still a draft")
        result = self.promote("0.2.21", following_digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.offer("0.2.21", following_digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRefused(self.offer("0.2.20", digest), "everybody was offered 0.2.21 already")
        self.assertEqual((self.state("0.2.20"), self.latest()), ("prerelease", "v0.2.21"))

    def trial(self, version: str, generation: int, signer: str) -> str:
        """Publishes VERSION of GENERATION, signed by SIGNER, as a prerelease; the digest of its metadata."""
        if not self.git("tag", "--list", f"v{version}"):
            self.release(version, ["old", "next"], generation=generation)
        release = self.leave_draft(version, self.desktop_bundle(version, signers=[signer]))
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote(version, digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        return digest

    def assertOffered(self, version: str, digest: str):
        result = self.offer(version, digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.state(version), "latest")

    def leads_to(self, version: str) -> dict[int, str]:
        """The release that VERSION's release names to the builds of each trust generation."""
        names = (self.directory / f"github/releases/v{version}/assets").glob("release-metadata*.json")
        return {int(path.stem.removeprefix("release-metadata").removeprefix("-") or 1):
                json.loads(path.read_text())["version"] for path in names}

    def take_back(self, version: str, latest: str):
        """What an owner does to a release that was offered: another one is the latest, then VERSION a prerelease."""
        (self.directory / "github/latest").write_text(f"v{latest}")
        path = self.directory / f"github/releases/v{version}/release.json"
        path.write_text(json.dumps(json.loads(path.read_text()) | {"prerelease": True}))

    def test_older_generations_are_never_led_to_a_release_that_failed_its_canaries(self):
        self.publish_draft_predecessors()
        # 0.2.20 begins generation 3 and fails its canaries, so 0.2.21 begins it for everybody else.
        failed = self.trial("0.2.20", 3, "old")
        self.assertEqual(self.leads_to("0.2.20"), {1: "0.2.4", 2: "0.2.20", 3: "0.2.20"})
        self.release("0.2.21", ["old", "next"], generation=3)
        # Generation 2 doesn't know the key that generation 3 brought.
        self.assertRefused(self.publish("0.2.21", self.desktop_bundle("0.2.21", signers=["next"]), "--draft"),
                           "is not signed by a key v0.2.4 trusts")
        fixed = self.trial("0.2.21", 3, "old")
        self.assertEqual(self.leads_to("0.2.21"), {1: "0.2.4", 2: "0.2.21", 3: "0.2.21"})
        self.assertOffered("0.2.21", fixed)
        # From there on the new key is enough, and the failed one is nobody's way.
        self.assertOffered("0.2.22", self.trial("0.2.22", 3, "next"))
        self.assertEqual(self.leads_to("0.2.22"), {1: "0.2.4", 2: "0.2.21", 3: "0.2.22"})
        self.assertRefused(self.offer("0.2.20", failed), "refusing to offer v0.2.20: everybody was offered 0.2.22 already")

    def test_a_release_may_begin_several_generations_that_nobody_was_offered(self):
        self.publish_draft_predecessors()
        self.trial("0.2.20", 3, "old")
        # Going back would leave generation 3, which the canaries run, without a name of its own.
        self.release("0.2.21", ["old", "next"], generation=2)
        self.assertRefused(self.publish("0.2.21", self.desktop_bundle("0.2.21", signers=["old"]), "--draft"),
                           "is trust generation 2 after generation 3")
        # The canaries trust the next key, but generation 2 doesn't, and it has no other way on either.
        self.release("0.2.22", ["old", "next"], generation=4)
        self.assertRefused(self.publish("0.2.22", self.desktop_bundle("0.2.22", signers=["next"]), "--draft"),
                           "is not signed by a key v0.2.4 trusts")
        self.assertOffered("0.2.22", self.trial("0.2.22", 4, "old"))
        self.assertEqual(self.leads_to("0.2.22"), {1: "0.2.4", 2: "0.2.22", 3: "0.2.22", 4: "0.2.22"})
        self.assertOffered("0.2.23", self.trial("0.2.23", 4, "next"))
        self.assertEqual(self.leads_to("0.2.23"), {1: "0.2.4", 2: "0.2.22", 3: "0.2.22", 4: "0.2.23"})

    def test_older_generations_are_not_led_to_a_release_that_was_taken_back(self):
        self.publish_draft_predecessors()
        first = self.trial("0.2.20", 3, "old")
        self.assertOffered("0.2.20", first)
        self.assertOffered("0.2.21", self.trial("0.2.21", 3, "next"))
        waiting = self.trial("0.2.22", 3, "old")
        self.assertEqual(self.leads_to("0.2.22"), {1: "0.2.4", 2: "0.2.20", 3: "0.2.22"})
        self.take_back("0.2.20", latest="0.2.4")
        # One made before that still names it.
        self.assertRefused(self.offer("0.2.22", waiting),
                           "v0.2.22 leads builds of trust generation 2 to 0.2.20, not to 0.2.22 as the releases on "
                           "GitHub now ask; release the next version")
        self.assertRefused(self.offer("0.2.20", first), "v0.2.20 was offered to everybody before and taken back")
        # 0.2.21 names it too, so it is nobody's way either, and only a release that generation 2 can verify is.
        self.release("0.2.23", ["old", "next"], generation=3)
        self.assertRefused(self.publish("0.2.23", self.desktop_bundle("0.2.23", signers=["next"]), "--draft"),
                           "is not signed by a key v0.2.4 trusts")
        self.assertOffered("0.2.23", self.trial("0.2.23", 3, "old"))
        self.assertEqual(self.leads_to("0.2.23"), {1: "0.2.4", 2: "0.2.23", 3: "0.2.23"})
        self.assertOffered("0.2.24", self.trial("0.2.24", 3, "next"))
        self.assertEqual(self.leads_to("0.2.24"), {1: "0.2.4", 2: "0.2.23", 3: "0.2.24"})

    def test_a_nightly_is_offered_while_newer_nightlies_are_out(self):
        _, digest = self.in_trial()
        newer = self.trial("0.2.21", 2, "old")
        from_stable = self.canaries("0.2.21", newer)
        self.assertOffered("0.2.20", digest)
        self.assertEqual((self.state("0.2.21"), self.latest()), ("prerelease", "v0.2.20"))
        # Its canaries updated from what everybody was offered before that.
        self.assertRefused(self.offer("0.2.21", newer, from_stable), "both updated from 0.2.20, the newest release everybody was offered")
        self.assertOffered("0.2.21", newer)

    def test_a_release_that_was_taken_back_is_not_offered_again(self):
        _, digest = self.in_trial()
        self.assertOffered("0.2.20", digest)
        self.take_back("0.2.20", latest="0.2.4")
        self.assertRefused(self.offer("0.2.20", digest), "v0.2.20 was offered to everybody before and taken back")
        self.assertEqual((self.state("0.2.20"), self.latest()), ("prerelease", "v0.2.4"))

    def test_a_release_made_a_nightly_again_is_offered_again(self):
        _, digest = self.in_trial()
        path = self.directory / "github/releases/v0.2.20/release.json"
        nightly = json.loads(path.read_text())["body"]
        self.assertOffered("0.2.20", digest)
        # As scripts/release nightly leaves it, unlike one that is taken back: without what says it was offered.
        self.take_back("0.2.20", latest="0.2.4")
        release = json.loads(path.read_text())
        self.assertIn("<!-- offered to everybody -->", release["body"].splitlines())
        release["body"] = "\n".join(line for line in release["body"].split("\n") if line != "<!-- offered to everybody -->")
        self.assertEqual(release["body"].strip(), nightly.strip())
        path.write_text(json.dumps(release))
        self.assertOffered("0.2.20", digest)

    def test_the_tagged_source_checks_the_file_lists_it_made(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        release = self.leave_draft("0.2.20", self.desktop_bundle("0.2.20"))
        # Main writes them differently since. Force full download (missing digest)
        # so both promote and offer exercise release-files check from the tagged source.
        (self.directory / "github/omit-digest").write_text("v0.2.20\n")
        (self.checkout / "scripts/release-files").write_text("#!/bin/sh\necho 'not as I write it' >&2\nexit 1\n")
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        for step in (self.promote, self.offer):
            result = step("0.2.20", digest)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_digest_verification_rejects_same_size_tamper_swap_reupload_and_falls_back_without_digest(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        release = self.leave_draft("0.2.20", self.desktop_bundle("0.2.20"))
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        assets = self.directory / "github/releases/v0.2.20/assets"
        requests = self.directory / "github/requests.log"

        # 1. Changed byte with the exact same size on a large asset is refused without downloading it.
        archive_name = f"cagents-0.2.20-{TARGET}.tar.gz"
        original_archive = (assets / archive_name).read_bytes()
        tampered = bytearray(original_archive)
        tampered[0] ^= 0xFF
        self.assertEqual(len(tampered), len(original_archive))
        (assets / archive_name).write_bytes(bytes(tampered))
        requests.write_text("")
        self.assertRefused(self.promote("0.2.20", digest), "checksum verification failed: SHA256SUMS")
        self.assertNotIn(archive_name, requests.read_text())
        (assets / archive_name).write_bytes(original_archive)

        # Same-size single-byte tamper on .pieces (not in SHA256SUMS, bound by metadata and files.json).
        pieces_name = f"cagents-0.2.20-{TARGET}.pieces"
        original_pieces = (assets / pieces_name).read_bytes()
        tampered_pieces = bytearray(original_pieces)
        tampered_pieces[-1] ^= 0xFF
        self.assertEqual(len(tampered_pieces), len(original_pieces))
        (assets / pieces_name).write_bytes(bytes(tampered_pieces))
        self.assertRefused(self.promote("0.2.20", digest), "release metadata does not match")
        (assets / pieces_name).write_bytes(original_pieces)

        # 2. Swapped assets (two large payloads exchanging contents) are refused.
        deb_name = "cagents_0.2.20_amd64.deb"
        original_deb = (assets / deb_name).read_bytes()
        (assets / archive_name).write_bytes(original_deb)
        (assets / deb_name).write_bytes(original_archive)
        self.assertRefused(self.promote("0.2.20", digest), "checksum verification failed: SHA256SUMS")
        (assets / archive_name).write_bytes(original_archive)
        (assets / deb_name).write_bytes(original_deb)

        # 3. Re-uploaded asset (same bytes, new asset id) between reading and promoting is refused.
        swap = self.directory / "github/swap-after-download/v0.2.20"
        swap.parent.mkdir(parents=True, exist_ok=True)
        swap.write_text(archive_name)
        self.assertRefused(self.promote("0.2.20", digest), "the draft of v0.2.20 changed while it was verified")
        self.assertEqual(self.state("0.2.20"), "draft")

        # 4. Promote succeeds via digest path, downloading only small assets.
        requests.write_text("")
        promoted = self.promote("0.2.20", digest)
        self.assertEqual(promoted.returncode, 0, promoted.stderr)
        promote_downloads = [line for line in requests.read_text().splitlines() if line.startswith("release download v0.2.20 ")]
        self.assertEqual(len(promote_downloads), 1)
        self.assertIn("--pattern", promote_downloads[0])
        self.assertNotIn(archive_name, promote_downloads[0])
        self.assertNotIn(pieces_name, promote_downloads[0])

        # 5. Missing digest on any single asset forces fallback to full download on offer.
        (self.directory / "github/omit-digest").write_text(f"v0.2.20/{pieces_name}\n")
        requests.write_text("")
        offered = self.offer("0.2.20", digest)
        self.assertEqual(offered.returncode, 0, offered.stderr)
        offer_downloads = [line for line in requests.read_text().splitlines() if line.startswith("release download v0.2.20 ")]
        self.assertEqual(len(offer_downloads), 1)
        self.assertNotIn("--pattern", offer_downloads[0])

    def test_digest_verification_malformed_github_fields_and_oldest_protocol_file_lists(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        # Commit OLDEST_PROTOCOL in src/terminal/ipc.rs and re-tag v0.2.20 so
        # release-files includes oldest_protocol in *.files.json.
        ipc = self.checkout / "src/terminal/ipc.rs"
        ipc.write_text(ipc.read_text() + "pub const OLDEST_PROTOCOL: u16 = 5;\n")
        self.git("add", "src/terminal/ipc.rs")
        self.git("commit", "-q", "-m", "add oldest protocol")
        self.git("tag", "-f", "-a", "v0.2.20", "-m", "v0.2.20")
        self.git("push", "-q", "--force", "origin", "refs/tags/v0.2.20")
        release = self.leave_draft("0.2.20", self.desktop_bundle("0.2.20"))
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        pieces_name = f"cagents-0.2.20-{TARGET}.pieces"
        pieces_bytes = (release / pieces_name).read_bytes()
        overrides = self.directory / "github/asset-overrides.json"
        requests = self.directory / "github/requests.log"

        # Extra empty-named asset in GitHub API response is refused.
        overrides.write_text(json.dumps({
            "v0.2.20/__extra__": [{
                "name": "", "size": 5, "id": 99999,
                "updated_at": "2026-12-26T00:00:00+00:00",
                "digest": "sha256:" + "0" * 64,
            }],
        }))
        self.assertRefused(self.promote("0.2.20", digest), "must hold exactly the")
        overrides.unlink()

        # Downloaded small asset disagreeing with GitHub's stated digest is refused.
        overrides.write_text(json.dumps({
            "v0.2.20/install.sh": {"digest": "sha256:" + "0" * 64},
        }))
        self.assertRefused(self.promote("0.2.20", digest), "does not match the size and digest GitHub stated")
        overrides.unlink()

        # Malformed GitHub digests/sizes fall back to full download instead of hard-failing.
        for label, override in (
            ("null digest", {"digest": None}),
            ("non-sha256 digest", {"digest": "md5:" + "0" * 32}),
            ("uppercase hex", {"digest": "sha256:" + "A" * 64}),
            ("trailing newline", {"digest": "sha256:" + hashlib.sha256(pieces_bytes).hexdigest() + "\n"}),
            ("float size", {"size": float(len(pieces_bytes))}),
            ("zero size", {"size": 0}),
        ):
            with self.subTest(fallback=label):
                # Restore draft state before each fallback check.
                state_file = self.directory / "github/releases/v0.2.20/release.json"
                state_data = json.loads(state_file.read_text())
                state_data["draft"] = True
                state_data["prerelease"] = False
                state_file.write_text(json.dumps(state_data))
                overrides.write_text(json.dumps({f"v0.2.20/{pieces_name}": override}))
                requests.write_text("")
                res = self.promote("0.2.20", digest)
                self.assertEqual(res.returncode, 0, res.stderr)
                downloads = [l for l in requests.read_text().splitlines() if l.startswith("release download v0.2.20 ")]
                self.assertEqual(len(downloads), 1)
                self.assertNotIn("--pattern", downloads[0])
        overrides.unlink()

        # With valid digests and OLDEST_PROTOCOL present, digest-only offer succeeds.
        requests.write_text("")
        offered = self.offer("0.2.20", digest)
        self.assertEqual(offered.returncode, 0, offered.stderr)
        downloads = [l for l in requests.read_text().splitlines() if l.startswith("release download v0.2.20 ")]
        self.assertEqual(len(downloads), 1)
        self.assertIn("--pattern", downloads[0])

        # Corrupting *.files.json (re-signed metadata pointing at bad schema) fails in check_file_lists_from_digests.
        self.release("0.2.21", ["old", "new"])
        bad_bundle = self.desktop_bundle("0.2.21")
        list_path = bad_bundle / f"cagents-0.2.21-{TARGET}.files.json"
        # Draft rejects bad files.json, so leave a valid draft first, then test check_file_lists_from_digests
        # by mutating the served files.json and re-signing metadata on GitHub's side.
        valid_draft = self.leave_draft("0.2.21", bad_bundle)
        served_assets = self.directory / "github/releases/v0.2.21/assets"
        bad_list = json.loads((served_assets / list_path.name).read_text())
        bad_list["extra_field"] = "unexpected"
        (served_assets / list_path.name).write_text(json.dumps(bad_list))
        # Re-write metadata and signature over the mutated files.json so check_metadata passes
        # and check_file_lists_from_digests catches the unexpected top-level key.
        rebuilt = self.directory / "rebuilt-0.2.21"
        shutil.copytree(valid_draft, rebuilt)
        shutil.copyfile(served_assets / list_path.name, rebuilt / list_path.name)
        (rebuilt / "release-metadata.json").unlink()
        (rebuilt / "release-metadata.json.sig").unlink()
        self.write_metadata(rebuilt, "0.2.21")
        self.sign(rebuilt, ["new"])
        shutil.copyfile(rebuilt / "release-metadata.json", served_assets / "release-metadata-2.json")
        shutil.copyfile(rebuilt / "release-metadata.json.sig", served_assets / "release-metadata-2.json.sig")
        new_digest = hashlib.sha256((rebuilt / "release-metadata.json").read_bytes()).hexdigest()
        state_file = self.directory / "github/releases/v0.2.21/release.json"
        state_data = json.loads(state_file.read_text())
        old_digest = hashlib.sha256((valid_draft / "release-metadata.json").read_bytes()).hexdigest()
        state_data["body"] = state_data["body"].replace(old_digest, new_digest)
        state_file.write_text(json.dumps(state_data))
        self.assertRefused(self.promote("0.2.21", new_digest), f"the file list for {TARGET} does not match")

    def summaries(self, *entries) -> Path:
        path = self.checkout / "website/releases.json"
        path.parent.mkdir(exist_ok=True)
        path.write_text(json.dumps(list(entries)))
        return path

    def body(self, version: str) -> str:
        return json.loads((self.directory / f"github/releases/v{version}/release.json").read_text())["body"]

    def promote_with(self, release: Path, *arguments: str) -> subprocess.CompletedProcess:
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        return self.on_github("0.2.5", "--promote", digest, *arguments)

    def main_summaries(self, *entries) -> Path:
        path = self.directory / "main-releases.json"
        path.write_text(json.dumps(list(entries)))
        return path

    def test_the_release_body_leads_with_the_websites_summary(self):
        self.summaries({"tag": "v0.2.5", "date": "2026-11-29", "headline": "Share chats with @team.",
                        "new": ["Share a chat."], "fixed": ["Drafts survive a restart."]})
        self.drafted()
        body = self.body("0.2.5")
        markers, rest = body.split("\n\n", 1)
        self.assertIn("<!-- cagents-local-release -->", markers)
        summary, changes = rest.split("\n## Every change\n\n", 1)
        self.assertEqual(summary, "Share chats with `@team`\\.\n\n### New\n- Share a chat\\.\n\n"
                                  "### Fixed\n- Drafts survive a restart\\.\n\n"
                                  "[Release notes for v0.2.5 on the website](https://cagents.carsonburke.com/releases/#v0.2.5)\n")
        self.assertTrue(changes.startswith("### New\n- Share chats (#1)\n\n\n## Install\n"), changes)

    def test_notes_that_lead_with_the_tagged_summary_give_the_body_it_once(self):
        # As release-metadata notes signs them when the tagged source has a summary.
        tagged = {"tag": "v0.2.5", "date": "2026-11-29", "headline": "Share chats.", "new": ["Share a chat."]}
        lead = ("Share chats\\.\n\n### New\n- Share a chat\\.\n\n"
                "[Release notes for v0.2.5 on the website](https://cagents.carsonburke.com/releases/#v0.2.5)\n")
        self.notes = lead + "\n## Every change\n\n### Changed\n- Share chats (#1)\n"
        self.summaries(tagged)
        release = self.drafted()
        drafted = self.body("0.2.5")
        self.assertEqual(drafted.split("\n\n", 1)[1].split("\n\n\n## Install\n", 1)[0], self.notes.rstrip("\n"))
        # Main's newer wording replaces the tagged one rather than preceding it.
        result = self.promote_with(release, "--summaries", str(self.main_summaries({**tagged, "headline": "Share."})))
        self.assertEqual(result.returncode, 0, result.stderr)
        published = self.body("0.2.5").split("\n\n", 1)[1]
        self.assertTrue(published.startswith("Share\\.\n\n### New\n- Share a chat\\.\n\n[Release notes"), published)
        self.assertEqual(published.count("[Release notes for v0.2.5 on the website]"), 1)
        self.assertIn("\n## Every change\n\n### Changed\n- Share chats (#1)\n\n\n## Install\n", published)

    def test_the_body_leads_with_the_summaries_of_the_nightlies_its_notes_cover_too(self):
        lead = ("Search chats\\.\n\n### New\n- Search a chat\\.\n\n"
                "[Release notes for v0.2.5 on the website](https://cagents.carsonburke.com/releases/#v0.2.5)\n"
                "\n## From v0.2.4\n\n{}\\.\n\n### New\n- Share a chat\\.\n")
        changes = "\n## Every change\n\n### Changed\n- Search (#2)\n- Share chats (#1)\n"
        self.notes = lead.format("Share chats") + changes
        entries = [{"tag": f"v0.2.{patch}", "date": f"2026-11-2{patch}", "headline": headline, "new": [new]}
                   for patch, headline, new in ((5, "Search chats.", "Search a chat."), (4, "Share chats.", "Share a chat."),
                                                (3, "Older.", "Old."))]
        self.publish_draft_predecessors()
        release = self.desktop_bundle()
        self.git("tag", "-f", "-a", "v0.2.5", "-m", "v0.2.5", "-m", "Notes-since: v0.2.3", "v0.2.5^{commit}")
        self.summaries(*entries)
        self.leave_draft("0.2.5", release)
        self.assertIn("\n\n" + self.notes + "\n\n## Install\n", self.body("0.2.5"))
        # Main's newer wording of a nightly's summary replaces the tagged one.
        entries[1]["headline"] = "Share any chat."
        result = self.promote_with(release, "--summaries", str(self.main_summaries(*entries)))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("\n\n" + lead.format("Share any chat") + changes + "\n\n## Install\n", self.body("0.2.5"))

    def test_notes_with_a_summary_main_lacks_keep_it_in_the_body(self):
        self.notes = ("Share chats\\.\n\n"
                      "[Release notes for v0.2.5 on the website](https://cagents.carsonburke.com/releases/#v0.2.5)\n"
                      "\n## Every change\n\n### Changed\n- Share chats (#1)\n")
        self.drafted()
        self.assertIn("\n\n" + self.notes + "\n\n## Install\n", self.body("0.2.5"))

    def test_a_summary_without_commit_notes_has_no_every_change_heading(self):
        self.notes = ""
        self.summaries({"tag": "v0.2.5", "date": "2026-11-29", "headline": "Share chats.", "new": ["Share a chat."]})
        self.drafted()
        body = self.body("0.2.5")
        self.assertNotIn("Every change", body)
        self.assertIn("#v0.2.5)\n\n\n## Install\n", body)

    def test_a_release_without_a_summary_keeps_its_body_as_it_was(self):
        self.summaries({"tag": "v0.2.4", "date": "2026-11-28", "headline": "Older.", "new": ["Old."]})
        release = self.drafted()
        body = self.body("0.2.5")
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        commit = self.git("rev-parse", "v0.2.5^{commit}").strip()
        # As publish-release wrote it before release bodies carried summaries.
        self.assertTrue(body.startswith(
            "<!-- cagents-local-release -->\n"
            f"<!-- source_commit={commit} release-metadata.json={digest} -->\n\n"
            "### New\n- Share chats (#1)\n\n\n## Install\n\n"), body)
        self.assertTrue(body.endswith(
            f"\nBuilt and verified locally from `{commit}`.\n"
            "`release-metadata-2.json` lists every asset with its SHA-256 and is signed in\n"
            "`release-metadata-2.json.sig` (`ssh-keygen -Y verify -n cagents-release`).\n"), body)
        # Publication without a summary leaves the body as the draft had it.
        result = self.promote_with(release, "--summaries", str(self.main_summaries()))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.body("0.2.5"), body)

    def test_publication_sets_the_body_from_the_summary_landed_since_the_draft(self):
        # The release workflow leaves the draft; a release manager publishes it.
        self.environment.update(GITHUB_ACTIONS="true", GITHUB_RUN_ID="42")
        release = self.drafted()
        self.environment.update(GITHUB_ACTIONS="", GITHUB_RUN_ID="")
        drafted = self.body("0.2.5")
        self.assertIn("[GitHub Actions run 42]", drafted)
        self.assertNotIn("Every change", drafted)
        summaries = self.main_summaries({"tag": "v0.2.5", "date": "2026-11-29",
                                         "headline": "Share chats.", "new": ["Share a chat."]})
        result = self.promote_with(release, "--summaries", str(summaries))
        self.assertEqual(result.returncode, 0, result.stderr)
        published = self.body("0.2.5")
        self.assertTrue(published.split("\n\n", 1)[1].startswith("Share chats\\.\n\n### New\n- Share a chat\\.\n"))
        # Everything after the summary is the draft's, its account of the build included.
        self.assertEqual(published.split("\n## Every change\n\n", 1)[1], drafted.split("\n\n", 1)[1])
        self.assertEqual(published.split("\n", 2)[:2], drafted.split("\n", 2)[:2])

    def test_publication_refuses_a_draft_that_does_not_say_where_it_was_built(self):
        release = self.drafted()
        state = self.directory / "github/releases/v0.2.5/release.json"
        draft = json.loads(state.read_text())
        draft["body"] = "\n".join(line for line in draft["body"].split("\n") if not line.startswith("Built"))
        state.write_text(json.dumps(draft))
        self.assertRefused(self.promote_with(release, "--summaries", str(self.main_summaries())),
                           "does not say where it was built")
        self.assertTrue(json.loads(state.read_text())["draft"])

    def test_a_malformed_summary_list_leaves_the_summary_out_of_a_draft_and_stops_publication(self):
        self.summaries({"tag": "v0.2.5", "date": "2026-11-29", "headline": "", "new": ["Share a chat."]})
        release = self.drafted()
        self.assertNotIn("Share a chat", self.body("0.2.5"))
        malformed = self.main_summaries({"tag": "v0.2.5", "date": "2026-11-29", "headline": "", "new": ["A."]})
        self.assertRefused(self.promote_with(release, "--summaries", str(malformed)), "headline")
        self.assertTrue(json.loads((self.directory / "github/releases/v0.2.5/release.json").read_text())["draft"])

    def test_a_malformed_summary_list_stops_a_local_publication_before_anything_is_uploaded(self):
        self.publish_draft_predecessors()
        self.summaries({"tag": "v0.2.5", "date": "2026-11-29", "headline": "", "new": ["Share a chat."]})
        self.assertRefused(self.publish("0.2.5", self.desktop_bundle()), "headline")
        self.assertFalse((self.directory / "github/releases/v0.2.5").exists())

    def test_a_draft_changed_after_it_was_left_is_not_published(self):
        release = self.drafted()
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        assets = self.directory / "github/releases/v0.2.5/assets"
        archive = assets / "cagents-0.2.5-x86_64-unknown-linux-gnu.tar.gz"
        original = archive.read_bytes()
        archive.write_bytes(b"something else")
        self.assertRefused(self.promote("0.2.5", digest), "checksum verification failed")
        archive.write_bytes(original)
        # What generation 1 builds read must still be what 0.2.4 serves.
        shutil.copyfile(release / "release-metadata.json", assets / "release-metadata.json")
        self.assertRefused(self.promote("0.2.5", digest),
                           "leads builds of trust generation 1 to 0.2.5, not to 0.2.4 as the releases on GitHub now ask; "
                           "make and rehearse the draft again")
        bridge = json.loads((self.directory / "github/releases/v0.2.4/assets/release-metadata.json").read_text())
        (assets / "release-metadata.json").write_text(json.dumps(bridge))
        self.assertRefused(self.promote("0.2.5", digest), "GitHub served different bytes for release-metadata.json")
        self.assertIn('"draft": true', (self.directory / "github/releases/v0.2.5/release.json").read_text())

    def test_a_rehearsal_of_another_build_does_not_publish_the_draft(self):
        self.drafted()
        # A pass for a local cut of the same version is a pass for other bytes.
        local = self.bundle("0.2.5", ["new"], variant=" built locally")
        digest = hashlib.sha256((local / "release-metadata.json").read_bytes()).hexdigest()
        self.assertRefused(self.promote("0.2.5", digest), "is not what was rehearsed")
        self.assertIn('"draft": true', (self.directory / "github/releases/v0.2.5/release.json").read_text())

    def test_an_asset_uploaded_again_while_promoting_stops_it(self):
        release = self.drafted()
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        swap = self.directory / "github/swap-after-download/v0.2.5"
        swap.parent.mkdir(parents=True)
        swap.write_text("install.sh\n")
        # The same bytes under a new asset are still not the draft verified.
        self.assertRefused(self.promote("0.2.5", digest), "the draft of v0.2.5 changed while it was verified")
        self.assertIn('"draft": true', (self.directory / "github/releases/v0.2.5/release.json").read_text())
        result = self.promote("0.2.5", digest)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_asset_uploaded_again_while_publishing_keeps_the_draft(self):
        release = self.drafted()
        swap = self.directory / "github/swap-after-download/v0.2.5"
        swap.parent.mkdir(parents=True)
        swap.write_text("install.sh\n")
        state = self.directory / "github/releases/v0.2.5/release.json"
        self.assertRefused(self.publish("0.2.5", release), "the draft of v0.2.5 changed while it was verified")
        self.assertIn('"draft": true', state.read_text())
        result = self.publish("0.2.5", release)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.state("0.2.5"), self.latest()), ("prerelease", "v0.2.4"))

    def test_publication_never_puts_a_release_above_a_newer_one(self):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        bridge = self.bundle("0.2.4", ["old"])
        self.published("0.2.4", bridge, {"release-metadata.json": "release-metadata.json",
                                         "release-metadata.json.sig": "release-metadata.json.sig"})
        self.published("0.2.6", bridge, {})
        result = self.publish("0.2.5", self.bundle("0.2.5", ["new"]))
        self.assertRefused(result, "0.2.6 is published already")
        self.assertIn('"draft": true', (self.directory / "github/releases/v0.2.5/release.json").read_text())

    def test_publication_reads_the_published_releases_not_every_tag(self):
        # v0.2.4 was pushed but never published, so 0.2.5 begins generation 2:
        # it carries itself for 0.2.3, and 0.2.4's builds do not exist.
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        result = self.publish("0.2.5", self.bundle("0.2.5", ["old"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        served = self.directory / "github/releases/v0.2.5/assets"
        self.assertEqual((served / "release-metadata.json").read_bytes(),
                         (served / "release-metadata-2.json").read_bytes())

    def test_publication_refuses_when_published_releases_are_missing_here(self):
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        self.published("0.2.4", self.bundle("0.2.4", ["old"]), {})
        self.git("tag", "-d", "v0.2.4")
        self.assertRefused(self.publish("0.2.5", self.bundle("0.2.5", ["new"])),
                           "the published v0.2.4 is not in this checkout")
        # With no release before it found at all, nothing would check its
        # signature, so it is refused rather than taken to begin generation 2.
        self.git("tag", "-d", "v0.2.3")
        self.assertRefused(self.verify("0.2.5", self.bundle("0.2.5", ["new"])), "fetch the release tags")

    def maintenance_release(self, version: str):
        """Moves vVERSION to a maintenance commit off its tagged one, so it is
        no later release's ancestor, as 0.2.3 was cut from release/0.2.3."""
        tagged = self.git("rev-parse", f"v{version}^{{commit}}").strip()
        branch = self.git("commit-tree", f"{tagged}^{{tree}}", "-p", tagged, "-m", f"set version {version}").strip()
        self.git("tag", "-f", "-a", f"v{version}", "-m", f"v{version}", branch)

    def test_a_release_from_a_maintenance_branch_is_still_checked(self):
        self.maintenance_release("0.2.3")
        bundle = self.bundle("0.2.3", ["old"])
        self.published("0.2.3", bundle, {"release-metadata.json": "release-metadata.json",
                                         "release-metadata.json.sig": "release-metadata.json.sig"})
        # The published annotation and a lightweight local tag can point to
        # the same commit. Only the new release's own tag must match by object.
        self.git("tag", "-f", "v0.2.3", "v0.2.3^{commit}")
        # Its builds read 0.2.4 though it is not 0.2.4's ancestor, so the
        # bridge must still be signed once by a key it trusts.
        self.assertRefused(self.verify("0.2.4", self.bundle("0.2.4", ["new"])), "v0.2.3 trusts")
        self.assertRefused(self.publish("0.2.4", self.bundle("0.2.4", ["new"])), "v0.2.3 trusts")
        result = self.publish("0.2.4", self.bundle("0.2.4", ["old"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('"draft": false', (self.directory / "github/releases/v0.2.4/release.json").read_text())

    def test_publication_refuses_a_stale_local_tag_for_a_maintenance_release(self):
        self.maintenance_release("0.2.3")
        self.published("0.2.3", self.bundle("0.2.3", ["old"]), {})
        published = self.git("rev-parse", "v0.2.3^{commit}").strip()
        stale = self.git("rev-parse", f"{published}^").strip()
        self.git("tag", "-f", "v0.2.3", stale)
        candidate = self.bundle("0.2.4", ["old"])

        offline = self.verify("0.2.4", candidate)
        self.assertEqual(offline.returncode, 0, offline.stderr)
        result = self.publish("0.2.4", candidate, "--push-tag")
        self.assertRefused(result, f"the published v0.2.3 points to {published}, but the local tag points to {stale}")
        self.assertEqual(self.git("ls-remote", "--refs", "origin", "refs/tags/v0.2.4"), "")
        self.assertFalse((self.directory / "github/releases/v0.2.4").exists())

    def test_a_release_may_carry_the_macos_build_whole_and_checked(self):
        result = self.verify("0.2.4", self.bundle("0.2.4", ["old"], macos=True))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Validated v0.2.4: 14 assets", result.stdout)
        # Its checksums cover what they name, and a Linux release's are as before.
        dist = self.bundle("0.2.4", ["old"], macos=True)
        (dist / "install-macos.sh").write_text("#!/bin/sh\nDEFAULT_REPOSITORY='CarsonBurke/cagents'\nexit\n")
        self.assertRefused(self.verify("0.2.4", dist), "checksum verification failed: SHA256SUMS-macos")
        # The signed metadata names the macOS files; one missing is refused.
        dist = self.bundle("0.2.4", ["old"], macos=True)
        (dist / "SHA256SUMS-macos").unlink()
        self.assertRefused(self.verify("0.2.4", dist), "exactly the 12 expected assets")
        dist = self.bundle("0.2.4", ["old"])
        shutil.copyfile(self.bundle("0.2.4", ["old"], macos=True) / "install-macos.sh", dist / "install-macos.sh")
        self.assertRefused(self.verify("0.2.4", dist), "exactly the 12 expected assets")

    def test_the_macos_archive_holds_only_its_version_tree(self):
        dist = self.bundle("0.2.4", ["old"], macos=True)
        archive = dist / "cagents-0.2.4-aarch64-apple-darwin.tar.gz"
        macos_archive(archive, "0.2.4", links={"bin/cagents-ui-link": "cagents-ui"})
        self.restamp(dist, ["old"])
        self.assertRefused(self.verify("0.2.4", dist), "unexpected, missing, or duplicate archive members")
        dist = self.bundle("0.2.4", ["old"], macos=True)
        (dist / "install-macos.sh").write_text("#!/bin/sh\nDEFAULT_REPOSITORY='<OWNER>/<REPO>'\n")
        self.restamp(dist, ["old"])
        self.assertRefused(self.verify("0.2.4", dist), "macOS installer is not stamped")

    def test_macos_disk_image_names_are_published_together(self):
        dist = self.bundle("0.2.4", ["old"], macos=True)
        image, alias = self.add_disk_images(dist, "0.2.4", ["old"])
        accepted = self.verify("0.2.4", dist)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertIn("Validated v0.2.4: 16 assets", accepted.stdout)

        alias.unlink()
        self.assertRefused(self.verify("0.2.4", dist), "expected assets")
        alias.write_bytes(b"another disk image")
        self.assertRefused(self.verify("0.2.4", dist), "checksum verification failed: SHA256SUMS-macos")
        self.restamp(dist, ["old"], images=(image.name, alias.name))
        self.assertRefused(self.verify("0.2.4", dist), "stable macOS disk image differs")

    def test_a_draft_with_the_macos_build_is_promoted_whole(self):
        release = self.drafted()
        served = self.directory / "github/releases/v0.2.5/assets"
        self.assertTrue((served / "cagents-0.2.5-aarch64-apple-darwin.tar.gz").is_file())
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.5", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((served / "SHA256SUMS-macos").read_bytes(), (release / "SHA256SUMS-macos").read_bytes())

    def android_tools(self, version="0.2.5"):
        tools = self.directory / "android-tools"
        tools.mkdir()
        fingerprint = "a" * 64
        major, minor, patch = map(int, version.split("."))
        code = major * 1_000_000 + minor * 1_000 + patch
        aapt = f"#!/bin/sh\necho \"package: name='dev.cagents.mobile' versionCode='{code}' versionName='{version}'\"\n"
        apksigner = f"#!/bin/sh\necho 'Signer #1 certificate SHA-256 digest: {fingerprint}'\n"
        for name, script in (("aapt", aapt), ("apksigner", apksigner)):
            (tools / name).write_text(script)
            (tools / name).chmod(0o755)
        self.environment.update(CAGENTS_ANDROID_BUILD_TOOLS=str(tools), CAGENTS_ANDROID_SIGNER_SHA256=fingerprint)

    def test_verify_only_requires_the_trusted_android_signer_and_all_assets(self):
        self.android_tools()
        bridge = self.bridges(release_metadata=self.bundle("0.2.4", ["old"]))
        dist = self.bundle("0.2.5", ["new"], android=True)
        result = self.verify("0.2.5", dist, "--bridge", str(bridge))
        self.assertEqual(result.returncode, 0, result.stderr)
        del self.environment["CAGENTS_ANDROID_SIGNER_SHA256"]
        self.assertRefused(self.verify("0.2.5", dist, "--bridge", str(bridge)), "set CAGENTS_ANDROID_SIGNER_SHA256")
        (dist / "cagents-android.apk").unlink()
        self.assertRefused(self.verify("0.2.5", dist, "--bridge", str(bridge)), "expected assets")

    def test_a_draft_with_both_platforms_carries_the_stable_android_alias(self):
        self.android_tools("0.2.4")
        release = self.historical_draft(android=True)
        served = self.directory / "github/releases/v0.2.4/assets"
        names = ("cagents-android-0.2.4.apk", "cagents-android.apk", "SHA256SUMS-android")
        for name in names:
            self.assertEqual((served / name).read_bytes(), (release / name).read_bytes())
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.4", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((served / "cagents-android.apk").read_bytes(), b"fixture APK")

    def test_a_draft_with_macos_disk_images_retains_both_names_on_promotion(self):
        self.android_tools("0.2.4")
        release = self.historical_draft(disk_image=True, android=True, appimage=True)
        draft = self.directory / "github/releases/v0.2.4"
        image = "Cagents-0.2.4-arm64.dmg"
        alias = "Cagents-arm64.dmg"
        self.assertIn(f"/releases/download/v0.2.4/{image}", (draft / "release.json").read_text())
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.4", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in (image, alias, "SHA256SUMS-macos", "cagents-android.apk", "cagents-x86_64.AppImage"):
            self.assertEqual((draft / "assets" / name).read_bytes(), (release / name).read_bytes())

    def test_a_release_carries_file_lists_and_pieces_from_0_2_20_on(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        release = self.leave_draft("0.2.20", self.desktop_bundle("0.2.20"))
        names = [f"cagents-0.2.20-{target}.{kind}" for target in (TARGET, "aarch64-apple-darwin")
                 for kind in ("files.json", "pieces")]
        digest = hashlib.sha256((release / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.20", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in names:
            self.assertEqual((self.directory / "github/releases/v0.2.20/assets" / name).read_bytes(),
                             (release / name).read_bytes())

        bridge = str(self.bridges(release_metadata=self.bundle("0.2.4", ["old"])))
        for name in names:
            incomplete = self.desktop_bundle("0.2.20")
            (incomplete / name).unlink()
            self.assertRefused(self.verify("0.2.20", incomplete, "--bridge", bridge), "expected assets")
        earlier = self.desktop_bundle()
        shutil.copyfile(release / names[0], earlier / f"cagents-0.2.5-{TARGET}.files.json")
        self.restamp(earlier, ["new"], images=("Cagents-0.2.5-arm64.dmg", "Cagents-arm64.dmg"))
        self.assertRefused(self.verify("0.2.5", earlier, "--bridge", bridge), "expected assets")

    def test_pieces_that_do_not_give_the_archives_files_are_not_uploaded(self):
        self.publish_draft_predecessors()
        self.release("0.2.20", ["old", "new"])
        release = self.desktop_bundle("0.2.20")
        # The metadata is signed for them all the same.
        listed = release / "cagents-0.2.20-aarch64-apple-darwin.files.json"
        listed.write_text(listed.read_text().replace('"mode":493', '"mode":420', 1))
        self.restamp(release, ["new"], images=("Cagents-0.2.20-arm64.dmg", "Cagents-arm64.dmg"))
        self.assertRefused(self.publish("0.2.20", release, "--draft"),
                           "the file lists and pieces do not match the archives")
        self.assertFalse((self.directory / "github/releases/v0.2.20").exists())

    def test_macos_terminal_notes_stop_when_the_download_directory_exists(self):
        self.drafted()
        path = self.directory / "github/releases/v0.2.5/release.json"
        notes = json.loads(path.read_text())["body"].split("## macOS\n", 1)[1]
        snippet = notes.split("```sh\n", 1)[1].split("\n```", 1)[0]
        tools = self.directory / "macos-terminal-commands"
        tools.mkdir()
        curl = tools / "curl"
        curl.write_text("#!/bin/sh\nprintf '%s\\n' \"$1\"\nexit 1\n")
        curl.chmod(0o755)
        environment = {"PATH": f"{tools}:{os.defpath}"}

        for expected in ("--disable", ""):
            with self.subTest(first_download=bool(expected)):
                result = subprocess.run(["/bin/sh", "-c", snippet], cwd=self.directory,
                                        env=environment, text=True, capture_output=True, timeout=HANG_GUARD)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout.strip(), expected)

    def add_disk_images(self, dist: Path, version: str, signers: list[str]) -> tuple[Path, Path]:
        image = dist / f"Cagents-{version}-arm64.dmg"
        alias = dist / "Cagents-arm64.dmg"
        image.write_bytes(b"offline disk image fixture")
        alias.write_bytes(image.read_bytes())
        self.restamp(dist, signers, images=(image.name, alias.name))
        return image, alias

    def restamp(self, dist: Path, signers: list[str], images: tuple[str, ...] = ()):
        """Rewrites DIST's macOS checksums and metadata after a change, and signs it again."""
        version = dist.name.split("-")[1]
        payloads = [f"cagents-{version}-aarch64-apple-darwin.tar.gz", "install-macos.sh", *images]
        lines = subprocess.run(["sha256sum", "--", *payloads],
                               cwd=dist, check=True, text=True, capture_output=True, timeout=HANG_GUARD).stdout
        (dist / "SHA256SUMS-macos").write_text(lines)
        (dist / "release-metadata.json").unlink()
        (dist / "release-metadata.json.sig").unlink()
        self.write_metadata(dist, version)
        self.sign(dist, signers)

    def test_archive_validation_ignores_user_tar_options(self):
        bridge = self.bridges(release_metadata=self.bundle("0.2.4", ["old"]))
        candidate = self.bundle("0.2.5", ["new"])
        self.environment["TAR_OPTIONS"] = "--quoting-style=shell-always"
        result = self.verify("0.2.5", candidate, "--bridge", str(bridge))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_appimage_release_includes_both_names_in_linux_checksums(self):
        dist = self.bundle("0.2.4", ["old"], appimage=True)
        accepted = self.verify("0.2.4", dist)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertIn("Validated v0.2.4: 13 assets", accepted.stdout)

        manifest = dist / "SHA256SUMS"
        original = manifest.read_text()
        alias = "cagents-x86_64.AppImage"
        manifest.write_text("".join(line for line in original.splitlines(keepends=True)
                                    if not line.rstrip().endswith(f"  {alias}")))
        self.assertRefused(self.verify("0.2.4", dist), "SHA256SUMS has missing")

        manifest.write_text(original)
        (dist / alias).unlink()
        self.assertRefused(self.verify("0.2.4", dist), "expected assets")

    def test_the_appimage_draft_retains_both_names_on_promotion(self):
        bundle = self.drafted()
        draft = self.directory / "github/releases/v0.2.5"
        image = "cagents-0.2.5-x86_64.AppImage"
        alias = "cagents-x86_64.AppImage"
        self.assertIn(f"/releases/download/v0.2.5/{image}", (draft / "release.json").read_text())
        digest = hashlib.sha256((bundle / "release-metadata.json").read_bytes()).hexdigest()
        result = self.promote("0.2.5", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in (image, alias, "SHA256SUMS"):
            self.assertEqual((draft / "assets" / name).read_bytes(), (bundle / name).read_bytes())

    def test_terminal_install_notes_stop_when_checksums_fail(self):
        self.drafted()
        path = self.directory / "github/releases/v0.2.5/release.json"
        notes = json.loads(path.read_text())["body"]
        snippet = notes.split("```sh\n", 1)[1].split("\n```", 1)[0]
        tools = self.directory / "terminal-install-commands"
        tools.mkdir()
        for name, command in (("curl", "exit 0"), ("sha256sum", "exit 1"),
                              ("sh", "echo 'installer was invoked'")):
            path = tools / name
            path.write_text(f"#!/bin/sh\n{command}\n")
            path.chmod(0o755)
        result = subprocess.run(["/bin/sh", "-c", snippet], cwd=self.directory,
                                env={"PATH": f"{tools}:{os.defpath}"}, text=True,
                                capture_output=True, timeout=HANG_GUARD)
        self.assertNotIn("installer was invoked", result.stdout)
        self.assertEqual(result.returncode, 1, result.stderr)

    def test_terminal_install_notes_say_what_happens_to_a_running_cagents(self):
        self.historical_draft()
        notes = self.body("0.2.4")
        self.assertIn("sh ./install.sh --version 0.2.4\n", notes)
        self.assertNotIn("--restart-daemon", notes)
        self.assertIn("its windows close and open again", notes)

    def test_standalone_editor_notes_run_it_in_place_and_leave_the_home_alone(self):
        release = self.historical_draft()
        # A ~/.local/bin kept in a dotfiles folder, as GNU Stow links it.
        home = self.directory / "home"
        commands = home / "dotfiles/bin"
        commands.mkdir(parents=True)
        (commands / "mine").touch()
        (home / ".local").mkdir()
        (home / ".local/bin").symlink_to(commands)
        downloads = home / "Downloads"
        downloads.mkdir()
        shutil.copy2(release / f"ceditor-0.2.4-{TARGET}.tar.gz", downloads)

        notes = self.body("0.2.4")
        unpack = re.search(r"tar -xzf ceditor-[^`\n]+", notes)
        self.assertIsNotNone(unpack, notes)
        result = subprocess.run(["/bin/sh", "-c", unpack[0]], cwd=downloads,
                                env={"HOME": str(home), "PATH": os.defpath}, text=True,
                                capture_output=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((home / ".local/bin").is_symlink())
        self.assertEqual([path.name for path in commands.iterdir()], ["mine"])
        self.assertEqual([path.name for path in (home / ".local").iterdir()], ["bin"])
        self.assertIn(f"{unpack[0]}\n./ceditor-0.2.4/bin/ceditor\n", notes)
        self.assertTrue(os.access(downloads / "ceditor-0.2.4/bin/ceditor", os.X_OK))

    def test_terminal_install_notes_stop_after_the_first_failed_transfer(self):
        self.drafted()
        path = self.directory / "github/releases/v0.2.5/release.json"
        linux, macos = json.loads(path.read_text())["body"].split("## macOS\n", 1)
        for notes, manifest, installer in (
            (linux, "SHA256SUMS", "install.sh"),
            (macos, "SHA256SUMS-macos", "install-macos.sh"),
        ):
            with self.subTest(installer=installer):
                work = self.directory / installer
                downloads = work / "downloads"
                downloads.mkdir(parents=True)
                # The first URL (the archive) is absent. Real curl can still
                # fetch the remaining URLs successfully using local files.
                (downloads / manifest).write_text("fixture checksums\n")
                (downloads / installer).write_text("#!/bin/sh\nexit 0\n")
                snippet = notes.split("```sh\n", 1)[1].split("\n```", 1)[0]
                _, _, commands = snippet.partition("\n")
                result = subprocess.run(
                    ["/bin/sh", "-c", f"base={downloads.as_uri()}\n{commands}"],
                    cwd=work,
                    env={"PATH": os.defpath},
                    text=True,
                    capture_output=True,
                    timeout=HANG_GUARD,
                )
                self.assertEqual(result.returncode, 37, result.stderr)
                destination = work / "cagents-0.2.5"
                self.assertTrue(destination.is_dir())
                self.assertFalse((destination / manifest).exists(), result.stderr)
                self.assertFalse((destination / installer).exists(), result.stderr)

    def test_macos_terminal_notes_stop_at_the_first_failed_step(self):
        self.drafted()
        path = self.directory / "github/releases/v0.2.5/release.json"
        notes = json.loads(path.read_text())["body"].split("## macOS\n", 1)[1]
        snippet = notes.split("```sh\n", 1)[1].split("\n```", 1)[0]
        tools = self.directory / "macos-terminal-commands"
        tools.mkdir()
        for name, command in (("curl", "printf '%s\\n' \"$1\""),
                              ("shasum", "exit 1"),
                              ("sh", "echo 'installer was invoked'")):
            tool = tools / name
            tool.write_text(f"#!/bin/sh\n{command}\n")
            tool.chmod(0o755)
        environment = {"PATH": f"{tools}:{os.defpath}"}

        for expected in ("--disable", ""):
            with self.subTest(first_download=bool(expected)):
                result = subprocess.run(["/bin/sh", "-c", snippet], cwd=self.directory,
                                        env=environment, text=True, capture_output=True, timeout=HANG_GUARD)
                self.assertEqual(result.stdout.strip(), expected)
                self.assertEqual(result.returncode, 1, result.stderr)

    def test_what_vouches_for_update_statuses_vouches_for_no_release(self):
        dist = self.bundle("0.2.5", ["new"])
        bridge = self.bundle("0.2.4", ["old"])
        self.assertEqual(self.verify("0.2.5", dist, "--bridge", str(bridge)).returncode, 0)
        # The key of a statement that a release key signed, whatever it signs as.
        statement = self.checkout / "packaging/update-status-keys/202001010000.json"
        statement.parent.mkdir(parents=True)
        key = " ".join(Path(f"{self.keys['stranger']}.pub").read_text().split()[:2])
        text = json.dumps({"product": "cagents", "schema": 1, "turn": 202001010000, "key": key})
        signature = subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-n", "cagents-status-key", "-f", str(self.keys["new"])],
                                   input=text, text=True, check=True, capture_output=True, timeout=HANG_GUARD).stdout
        statement.write_text(json.dumps({"signed": text, "signatures": signature}))
        for signer, namespace in (("stranger", "cagents-release"), ("stranger", "cagents-status"),
                                  # And a release key, when it signed something else.
                                  ("new", "cagents-status"), ("new", "cagents-status-key")):
            with self.subTest(signer=signer, namespace=namespace):
                self.sign(dist, [signer], namespace)
                self.assertRefused(self.verify("0.2.5", dist, "--bridge", str(bridge)),
                                   "not a signature by a key the tagged source trusts")
        self.sign(dist, ["new"])
        for signer, namespace in (("stranger", "cagents-release"), ("old", "cagents-status-key")):
            with self.subTest(bridge=signer, namespace=namespace):
                self.sign(bridge, [signer], namespace)
                self.assertRefused(self.verify("0.2.5", dist, "--bridge", str(bridge)), "not signed by a key v0.2.3 trusts")

    def test_a_signature_file_holds_only_signatures(self):
        dist = self.bundle("0.2.5", ["new"])
        signature = (dist / "release-metadata.json.sig").read_text()
        bridge = self.bundle("0.2.4", ["old"])
        for damaged in (signature + "trailing text\n", signature * 5, signature[:-30]):
            (dist / "release-metadata.json.sig").write_text(damaged)
            self.assertNotEqual(self.verify("0.2.5", dist, "--bridge", str(bridge)).returncode, 0)


if __name__ == "__main__":
    unittest.main()
