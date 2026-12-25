"""Contracts for scripts/release-files."""

import gzip
import hashlib
import io
import json
import os
import random
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

SCRIPT = ROOT / "scripts/release-files"
release_files = script_loader.load_script("release_files", SCRIPT)

LINUX = "x86_64-unknown-linux-gnu"
VERSION = "0.2.21"
EXECUTABLE = ("bin/", "Cagents.app/Contents/MacOS/")


def program(seed: int, edits: int = 0) -> bytes:
    """Bytes zstd cannot shrink; versions with the same SEED differ in EDITS places."""
    data = bytearray(random.Random(seed).randbytes(60_000))
    for place in range(edits):
        data[1000 * (place + 1)] ^= 0xFF
    return bytes(data)


def member(name: str, **fields) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.mode = 0o644
    for field, value in fields.items():
        setattr(info, field, value)
    return info


def write_tar(path: Path, members: list[tuple[tarfile.TarInfo, bytes]]):
    with tarfile.open(path, "w:gz", format=tarfile.GNU_FORMAT) as output:
        for info, data in members:
            info.size = len(data)
            output.addfile(info, io.BytesIO(data))


def members_of(version: str, files: dict[str, bytes]) -> list[tuple[tarfile.TarInfo, bytes]]:
    """FILES as an archive holds them, each folder before what is in it."""
    root = f"cagents-{version}"
    folders = {root} | {f"{root}/{parent}" for name in files for parent in map(str, Path(name).parents) if parent != "."}
    return [*((member(folder, type=tarfile.DIRTYPE, mode=0o755), b"") for folder in sorted(folders)),
            *((member(f"{root}/{name}", mode=0o755 if name.startswith(EXECUTABLE) else 0o644), data)
              for name, data in files.items())]


def write_archive(directory: Path, version: str, files: dict[str, bytes], target: str = LINUX) -> Path:
    path = directory / f"cagents-{version}-{target}.tar.gz"
    write_tar(path, members_of(version, files))
    return path


OLDEST = {"bin/cagentsd": program(1), "bin/cagents-ui": program(2), "share/doc/cagents/LICENSE": b"license\n"}
OLDER = OLDEST | {"bin/cagentsd": program(1, 5), "bin/gone": b"gone"}
NEW = {
    "share/doc/cagents/LICENSE": b"license\n",
    "bin/cagentsd": program(1, 9),
    "bin/cagents-ui": program(3),
    "bin/cagents-copy": program(1, 9),
    "bin/browser/libcef.so": program(4),
    "share/doc/cagents/CEF-CREDITS.html": b"credits\n",
    "bin/.cagents-ui-lease-v1": b"",
}


class ReleaseFiles(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        """A checkout whose source has a protocol, and the script in it."""
        directory = tempfile.TemporaryDirectory(prefix="release-files-checkout-")
        cls.addClassCleanup(directory.cleanup)
        cls.checkout = Path(directory.name)
        (cls.checkout / "scripts").mkdir()
        for name in ("release-files", "release-metadata", "script_loader.py"):
            shutil.copy2(ROOT / "scripts" / name, cls.checkout / "scripts" / name)
        cls.git("init", "-q")
        cls.commit = cls.commit_protocols("pub const OLDEST_PROTOCOL: u16 = 331;")

    @classmethod
    def git(cls, *arguments: str) -> str:
        identity = {f"GIT_{role}_{field}": f"t{sign}" for role in ("AUTHOR", "COMMITTER")
                    for field, sign in (("NAME", ""), ("EMAIL", "@example.invalid"))}
        return subprocess.run(["git", "-C", str(cls.checkout), *arguments], check=True, text=True, capture_output=True,
                              env={"PATH": os.environ["PATH"], "HOME": str(cls.checkout), "GIT_CONFIG_NOSYSTEM": "1",
                                   "GIT_CONFIG_GLOBAL": os.devnull, **identity}).stdout.strip()

    @classmethod
    def commit_protocols(cls, oldest: str) -> str:
        """A commit of protocol 332 that has the line OLDEST beside it."""
        source = cls.checkout / "src/terminal/ipc.rs"
        source.parent.mkdir(parents=True, exist_ok=True)
        source.write_text(f"pub const PROTOCOL_VERSION: u16 = 332;\n{oldest}\n")
        cls.git("add", "src")
        cls.git("commit", "-q", "--allow-empty", "-m", "protocols")
        return cls.git("rev-parse", "HEAD")

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="release-files-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.older = self.root / "older"
        self.output = self.root / "output"
        for path in (self.older, self.output):
            path.mkdir()
        self.archive = write_archive(self.root, VERSION, NEW)

    def run_tool(self, command: str, *arguments: object) -> subprocess.CompletedProcess:
        script = self.checkout / "scripts/release-files"
        return subprocess.run([sys.executable, "-I", "-B", str(script), command, "--source-commit", self.commit,
                               "--protocol", "332", *map(str, arguments)], text=True, capture_output=True,
                              env={"PATH": "/usr/bin:/bin", "TMPDIR": str(self.root)}, timeout=120)

    def make(self, *archives: Path, output: Path | None = None, extra: tuple = ()) -> str:
        made = self.run_tool("make", "--older", self.older, "--output", output or self.output, *extra,
                             *(archives or (self.archive,)))
        self.assertEqual(made.returncode, 0, made.stderr)
        return made.stdout + made.stderr

    def make_with_patches(self):
        write_archive(self.older, "0.2.19", OLDEST)
        write_archive(self.older, "0.2.20", OLDER)
        self.make()

    def check(self, *options: object) -> subprocess.CompletedProcess:
        return self.run_tool("check", "--files", self.output, *(options or ("--older", self.older)), self.archive)

    def assertRefused(self, reason: str, result: subprocess.CompletedProcess | None = None):
        result = result or self.check()
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(reason, result.stderr)

    @property
    def list_path(self) -> Path:
        return self.output / f"cagents-{VERSION}-{LINUX}.files.json"

    @property
    def pieces_path(self) -> Path:
        return self.output / f"cagents-{VERSION}-{LINUX}.pieces"

    def listed(self) -> dict:
        return json.loads(self.list_path.read_bytes())

    def write_list(self, document: dict):
        self.list_path.write_bytes(release_files.encode(document))

    def replace_slice(self, place: dict, frame: bytes):
        """Puts FRAME where PLACE is, and moves and describes everything as
        a release that was made with it would."""
        document, pieces = self.listed(), self.pieces_path.read_bytes()
        start, size = place["offset"], place["size"]
        pieces = pieces[:start] + frame + pieces[start + size:]
        for entry in document["files"]:
            for part in (entry["piece"], *entry.get("patches", ())):
                if part["offset"] == start:
                    part.update(size=len(frame), sha256=hashlib.sha256(frame).hexdigest())
                elif part["offset"] > start:
                    part["offset"] += len(frame) - size
        document["pieces"].update(size=len(pieces), sha256=hashlib.sha256(pieces).hexdigest())
        self.pieces_path.write_bytes(pieces)
        self.write_list(document)

    def zstd(self, *arguments: object) -> bytes:
        return subprocess.run(["zstd", "-q", "-c", *map(str, arguments)], check=True, capture_output=True).stdout

    def test_the_list_describes_the_archive_and_every_piece_gives_its_file(self):
        self.make_with_patches()
        document, pieces = self.listed(), self.pieces_path.read_bytes()
        self.assertEqual({key: value for key, value in document.items() if key != "files"}, {
            "schema": 1, "product": "cagents", "version": VERSION, "target": LINUX, "source_commit": self.commit,
            "protocol": 332, "oldest_protocol": 331, "pieces": {
                "name": self.pieces_path.name, "size": len(pieces), "sha256": hashlib.sha256(pieces).hexdigest()}})
        files = {entry["path"]: entry for entry in document["files"]}
        olds = {hashlib.sha256(data).hexdigest(): data for old in (OLDEST, OLDER) for data in old.values()}
        self.assertEqual(list(files), sorted(NEW))
        self.assertEqual({path: (entry["mode"], entry["part"]) for path, entry in files.items()}, {
            "bin/.cagents-ui-lease-v1": (0o755, "desktop"), "bin/browser/libcef.so": (0o755, "browser"),
            "bin/cagents-copy": (0o755, "base"), "bin/cagents-ui": (0o755, "desktop"), "bin/cagentsd": (0o755, "base"),
            "share/doc/cagents/CEF-CREDITS.html": (0o644, "browser"), "share/doc/cagents/LICENSE": (0o644, "base")})
        for path, entry in files.items():
            data = NEW[path]
            self.assertEqual((entry["size"], entry["sha256"]), (len(data), hashlib.sha256(data).hexdigest()))
            frame = self.root / "frame"
            for part in (entry["piece"], *entry.get("patches", ())):
                frame.write_bytes(pieces[part["offset"]:part["offset"] + part["size"]])
                self.assertEqual(part["sha256"], hashlib.sha256(frame.read_bytes()).hexdigest())
                options = []
                if "from" in part:
                    (self.root / "old").write_bytes(olds[part["from"]])
                    options = [f"--patch-from={self.root / 'old'}"]
                self.assertEqual(self.zstd("-d", *options, frame), data)
        # Patches from both releases, the newest first; none where the file
        # is unchanged, new, or too different for one to be worth it.
        self.assertEqual([patch["from"] for patch in files["bin/cagentsd"]["patches"]],
                         [hashlib.sha256(old["bin/cagentsd"]).hexdigest() for old in (OLDER, OLDEST)])
        self.assertEqual([path for path, entry in files.items() if "patches" in entry], ["bin/cagents-copy", "bin/cagentsd"])
        # Equal files share their piece and patches.
        for field in ("sha256", "piece", "patches"):
            self.assertEqual(files["bin/cagents-copy"][field], files["bin/cagentsd"][field])
        checked = self.check()
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertIn("7 files, 6 pieces and 2 patches match", checked.stdout)

    def test_a_copy_of_the_script_reads_the_source_from_the_repository_it_is_given(self):
        # `release cut` and `publish-release` run the release's own copy, which they unpack.
        self.make()
        repository, self.checkout = self.checkout, self.root / "copy"
        shutil.copytree(repository / "scripts", self.checkout / "scripts")
        self.assertRefused(f"cannot read src/terminal/ipc.rs at {self.commit}")
        checked = self.check("--repository", repository)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_the_same_inputs_give_the_same_bytes(self):
        self.make_with_patches()
        again = self.root / "again"
        again.mkdir()
        self.make(output=again, extra=("--jobs", "1"))
        for path in (self.list_path, self.pieces_path):
            self.assertEqual((again / path.name).read_bytes(), path.read_bytes())

    def test_both_platforms_take_patches_from_their_own_older_archives(self):
        darwin = "aarch64-apple-darwin"
        names = ("bin/cagents-ui", "Cagents.app/Contents/MacOS/Cagents")
        write_archive(self.older, "0.2.20", dict.fromkeys(names, program(7)), darwin)
        write_archive(self.older, "0.2.20", OLDER)
        mac = write_archive(self.root, VERSION, dict.fromkeys(names, program(7, 2)), darwin)
        said = self.make(self.archive, mac)
        self.assertIn(f"{LINUX}: 7 files", said)
        self.assertIn(f"{darwin}: 2 files", said)
        document = json.loads((self.output / f"cagents-{VERSION}-{darwin}.files.json").read_bytes())
        self.assertEqual({entry["part"] for entry in document["files"]}, {"desktop"})
        self.assertEqual([[patch["from"] for patch in entry["patches"]] for entry in document["files"]],
                         [[hashlib.sha256(program(7)).hexdigest()]] * 2)
        checked = self.run_tool("check", "--files", self.output, "--older", self.older, self.archive, mac)
        self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_a_release_has_no_patches_unless_it_is_given_older_ones(self):
        made = self.run_tool("make", "--output", self.output, self.archive)
        self.assertEqual(made.returncode, 0, made.stderr)
        self.assertFalse(any("patches" in entry for entry in self.listed()["files"]))
        checked = self.run_tool("check", "--files", self.output, self.archive)
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertIn("7 files, 6 pieces and 0 patches match", checked.stdout)
        whole = {path.name: path.read_bytes() for path in self.output.iterdir()}
        for path in self.output.iterdir():
            path.unlink()
        # One that cannot be read is no reason to have no release.
        (self.older / f"cagents-0.2.20-{LINUX}.tar.gz").write_bytes(b"not an archive")
        self.assertIn(f"no patches from cagents-0.2.20-{LINUX}.tar.gz", self.make())
        self.assertEqual(self.check().returncode, 0)
        self.assertEqual({path.name: path.read_bytes() for path in self.output.iterdir()}, whole)

    def test_a_file_both_platforms_share_is_patched_only_from_each_ones_own_older_releases(self):
        darwin, notices = "aarch64-apple-darwin", "share/doc/cagents/THIRD-PARTY-NOTICES"
        write_archive(self.older, "0.2.19", {notices: program(7)})
        write_archive(self.older, "0.2.19", {notices: program(7)}, darwin)
        write_archive(self.older, "0.2.20", {notices: program(7, 2)})
        archives = [write_archive(self.root, VERSION, {notices: program(7, 4)}, target) for target in (LINUX, darwin)]
        self.make(*archives)
        checked = self.run_tool("check", "--files", self.output, "--older", self.older, *archives)
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertIn("1 pieces and 2 patches", checked.stdout.splitlines()[0])
        self.assertIn("1 pieces and 1 patches", checked.stdout.splitlines()[1])

    def test_patches_come_from_two_releases_before_this_one(self):
        def refused(reason: str):
            self.assertRefused(reason, self.run_tool("make", "--older", self.older, "--output", self.output, self.archive))
        write_archive(self.older, VERSION, NEW)
        refused(f"is not older than {VERSION}")
        (self.older / f"cagents-{VERSION}-{LINUX}.tar.gz").unlink()
        for version in ("0.2.18", "0.2.19", "0.2.20"):
            write_archive(self.older, version, OLDER)
        refused("patches are made from 2 older releases, not 3")

    def test_check_refuses_pieces_that_do_not_give_their_files(self):
        self.make_with_patches()
        whole = {path: path.read_bytes() for path in self.output.iterdir()}
        entries = {entry["path"]: entry for entry in self.listed()["files"]}
        piece = entries["bin/browser/libcef.so"]["piece"]
        (self.root / "other").write_bytes(program(9))
        other = self.zstd("-19", self.root / "other")
        original = whole[self.pieces_path][piece["offset"]:piece["offset"] + piece["size"]]
        damaged = bytearray(whole[self.pieces_path])
        damaged[piece["offset"] + 500] ^= 1
        # Each describes itself truthfully but the first, whose damage the
        # list's own hashes find.
        for label, change, reason in (
            ("a damaged piece", lambda: self.pieces_path.write_bytes(damaged), "has another SHA-256"),
            ("another file's piece", lambda: self.replace_slice(piece, other), "does not give the file"),
            ("two frames", lambda: self.replace_slice(piece, original + other), "is not exactly one zstd frame"),
            ("not a frame", lambda: self.replace_slice(piece, b"x" * 100), "is not a zstd frame"),
        ):
            with self.subTest(label):
                change()
                self.assertRefused(reason)
                for path, content in whole.items():
                    path.write_bytes(content)

    def test_check_refuses_a_patch_made_from_another_older_file(self):
        self.make_with_patches()
        document = self.listed()
        newest, oldest = (hashlib.sha256(old["bin/cagentsd"]).hexdigest() for old in (OLDER, OLDEST))
        patches = [patch for entry in document["files"] for patch in entry.get("patches", ())]
        for patch in patches:
            patch["from"] = {newest: oldest, oldest: newest}[patch["from"]]
        self.write_list(document)
        # zstd notices most of them itself, by the checksum in the frame.
        self.assertRefused(f"zstd cannot give {len(NEW['bin/cagentsd'])} bytes")
        for patch in patches:
            patch["from"] = "f" * 63 + str(patches.index(patch) % 2)
        self.write_list(document)
        self.assertRefused("has patches from files no older archive here holds")

    def test_check_refuses_a_patch_that_saves_too_little(self):
        self.make_with_patches()
        (self.root / "unrelated").write_bytes(program(8))
        (self.root / "new").write_bytes(NEW["bin/cagentsd"])
        patch = next(entry for entry in self.listed()["files"] if entry["path"] == "bin/cagentsd")["patches"][0]
        self.replace_slice(patch, self.zstd("-19", f"--patch-from={self.root / 'unrelated'}", self.root / "new"))
        self.assertRefused("has a patch that saves too little")

    def test_check_refuses_a_list_that_differs_from_the_archive_or_the_pieces(self):
        self.make_with_patches()
        original = self.list_path.read_bytes()

        def last(document):
            return max((entry for entry in document["files"]), key=lambda entry: entry["piece"]["offset"])

        for label, change, reason in (
            ("a missing file", lambda document: document["files"].pop(0), "missing assets (bin/.cagents-ui-lease-v1)"),
            ("an extra file", lambda document: document["files"].append(document["files"][-1] | {"path": "share/extra"}),
             "unexpected assets (share/extra)"),
            ("a file listed twice", lambda document: document["files"].append(document["files"][-1]), "does not describe"),
            ("another order", lambda document: document["files"].reverse(), "does not describe"),
            ("another mode", lambda document: document["files"][1].update(mode=0o644), "does not describe"),
            ("another size", lambda document: document["files"][1].update(size=1), "does not describe"),
            ("another part", lambda document: document["files"][1].update(part="base"), "does not describe"),
            ("another commit", lambda document: document.update(source_commit="b" * 40), "does not describe"),
            ("another protocol", lambda document: document.update(protocol=331), "does not describe"),
            ("another oldest protocol", lambda document: document.update(oldest_protocol=330), "does not describe"),
            ("a boolean for a number", lambda document: document.update(schema=True), "does not describe"),
            ("a piece out of place", lambda document: last(document)["piece"].update(
                offset=last(document)["piece"]["offset"] + 1), "has a gap, an overlap or an empty piece"),
            ("an unlisted piece", lambda document: last(document).update(piece=document["files"][0]["piece"]),
             "has bytes after its last piece"),
            ("a piece that is no object", lambda document: document["files"][0].update(piece=[]), "not a piece"),
            ("no files", lambda document: document.pop("files"), "is not a file list"),
        ):
            with self.subTest(label):
                document = json.loads(original)
                change(document)
                self.list_path.write_bytes(release_files.encode(document) if "files" in document
                                           else json.dumps(document).encode())
                self.assertRefused(reason)
        self.list_path.unlink()
        self.assertRefused(f"there is no regular {self.list_path.name}")

    def test_a_list_names_the_oldest_protocol_only_as_its_source_does(self):
        def made(commit: str) -> subprocess.CompletedProcess:
            self.commit = commit
            self.output = Path(tempfile.mkdtemp(dir=self.root))
            return self.run_tool("make", "--output", self.output, self.archive)

        for line, named in (("", {}), ("pub const OLDEST_PROTOCOL: u16 = 332;", {"oldest_protocol": 332})):
            with self.subTest(line):
                result = made(self.commit_protocols(line))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual({key: value for key, value in self.listed().items() if "protocol" in key},
                                 {"protocol": 332} | named)
        for line in ("pub const OLDEST_PROTOCOL: u16 = 333;", "pub const OLDEST_PROTOCOL: u16 = FIRST;"):
            with self.subTest(line):
                self.assertRefused("cannot read the oldest protocol", made(self.commit_protocols(line)))
        self.assertRefused("cannot read src/terminal/ipc.rs", made("a" * 40))

    def test_this_source_names_the_oldest_protocol(self):
        # Under another name it would be missing from the list, and the new
        # version would seem to answer nobody from before its own protocol.
        self.assertIn("oldest_protocol", release_files.describe_source(ROOT, "HEAD", 65535))

    def test_a_frame_states_its_size_and_a_window_updates_can_read(self):
        frame = self.root / "frame"

        def raw(window_log: int, stated: int, size: int = 300) -> bytes:
            block = (size << 3 | 1).to_bytes(3, "little") + b"x" * size
            return (0xFD2FB528.to_bytes(4, "little") + bytes([0x40, (window_log - 10) << 3])
                    + (stated - 256).to_bytes(2, "little") + block)
        for content, reason in ((raw(31, 300), "window above 2^30"), (raw(20, 301), "states 301 bytes, not 300"),
                                (raw(20, 300)[:-301], "ends inside")):
            frame.write_bytes(content)
            with self.assertRaisesRegex(release_files.Refused, reason.replace("^", r"\^")):
                release_files.check_frame(frame, 300)
        frame.write_bytes(raw(30, 300))
        release_files.check_frame(frame, 300)

    def test_archives_hold_only_plain_files_and_folders(self):
        root = f"cagents-{VERSION}"
        daemon = (member(f"{root}/bin/cagentsd", mode=0o755), b"daemon")
        plain = members_of(VERSION, {"bin/cagents": b"cli"})
        for label, added, reason in (
            ("a symbolic link", (member(f"{root}/bin/link", type=tarfile.SYMTYPE, linkname="cagents"), b""),
             "is not a plain file or folder"),
            ("a hard link", (member(f"{root}/bin/link", type=tarfile.LNKTYPE, linkname=f"{root}/bin/cagents"), b""),
             "is not a plain file or folder"),
            ("a device", (member(f"{root}/bin/null", type=tarfile.CHRTYPE, devmajor=1, devminor=3), b""),
             "is not a plain file or folder"),
            ("a pipe", (member(f"{root}/bin/pipe", type=tarfile.FIFOTYPE), b""), "is not a plain file or folder"),
            ("a set-user-ID program", (member(f"{root}/bin/cagentsd", mode=0o4755), b"x"), "has mode 4755"),
            ("a private file", (member(f"{root}/bin/cagentsd", mode=0o600), b"x"), "has mode 600"),
            ("a writable folder", (member(f"{root}/lib", type=tarfile.DIRTYPE, mode=0o777), b""), "has mode 777"),
            ("the parent folder", (member(f"{root}/bin/../../escape"), b"x"), "unsafe name"),
            ("an absolute path", (member("/etc/passwd"), b"x"), "unsafe name"),
            ("a line break", (member(f"{root}/bin/a\nb"), b"x"), "unsafe name"),
            ("another top folder", (member("cagents-0.2.20/bin/cagents"), b"x"), "unsafe name"),
            ("a second copy", (member(f"{root}/bin/cagents", mode=0o755), b"x"), "duplicate or reserved name"),
            ("a name that differs in case", (member(f"{root}/bin/CAGENTS", mode=0o755), b"x"), "duplicate or reserved"),
            ("the list an installation keeps", (member(f"{root}/.Cagents-files.json"), b"{}"), "duplicate or reserved"),
            ("a long name in a header of its own", (member(f"{root}/bin/{'a' * 100}"), b"x"), "is not a plain file or folder"),
            ("a file without its folder", (member(f"{root}/lib/a"), b"x"), "not in a folder"),
            ("a file below a file", (member(f"{root}/bin/cagents/a"), b"x"), "not in a folder"),
            ("an empty folder", (member(f"{root}/lib", type=tarfile.DIRTYPE, mode=0o755), b""), "folders without files: lib"),
        ):
            with self.subTest(label):
                write_tar(self.archive, [*plain, added, daemon] if added[0].name != daemon[0].name else [*plain, added])
                self.assertRefused(reason, self.run_tool("make", "--output", self.output, self.archive))
                self.assertEqual(list(self.output.iterdir()), [])
        self.assertEqual(sorted(path.name for path in self.root.iterdir()), sorted(["older", "output", self.archive.name]))

    def test_headers_that_programs_read_differently_are_refused(self):
        root = f"cagents-{VERSION}"

        def pax(name: str) -> bytes:
            return member(f"{root}/bin/unused", mode=0o755, size=1, pax_headers={"path": name}).tobuf(tarfile.PAX_FORMAT)

        def header(info: tarfile.TarInfo, at: int = 0, field: bytes = b"") -> bytes:
            """INFO's header with FIELD written at AT, and its checksum made right again."""
            block = bytearray(info.tobuf(tarfile.GNU_FORMAT))
            block[at:at + len(field)] = field
            block[148:156] = b" " * 8
            block[148:156] = b"%06o\0 " % sum(block)
            return bytes(block)
        content = b"x".ljust(512, b"\0")
        plain = member(f"{root}/bin/cagentsd", mode=0o755, size=1)
        start = gzip.decompress(self.archive.read_bytes())[:2 * 512]
        for label, added in (
            ("another name in an extension", pax(f"{root}/bin/cagentsd") + content),
            ("a name's prefix, which only some formats have", header(plain, 345, b"elsewhere") + content),
            ("a sparse file", header(plain, 156, b"S") + content),
            ("a folder with content", header(member(f"{root}/lib", type=tarfile.DIRTYPE, mode=0o755, size=1)) + content),
            ("a negative size", header(plain, 124, b"\xff" * 12)),
            ("a number only Python reads", header(plain, 100, b"00_0755") + content),
        ):
            with self.subTest(label):
                self.archive.write_bytes(gzip.compress(start + added + bytes(1024)))
                self.assertRefused("is not a plain file or folder",
                                   self.run_tool("make", "--output", self.output, self.archive))
        self.archive.write_bytes(gzip.compress(start + header(plain) + content + bytes(1024)))
        self.make()

    def test_a_damaged_archive_is_never_taken_for_a_shorter_one(self):
        whole = gzip.decompress(self.archive.read_bytes())
        # The last file is empty, so its header ends the archive's content.
        header = whole.rindex(f"cagents-{VERSION}/".encode())
        wrong_header = bytearray(whole)
        wrong_header[header + 5] ^= 1
        packed = self.archive.read_bytes()
        for label, content, reason in (
            ("a damaged header", gzip.compress(bytes(wrong_header)), "cannot read"),
            ("another archive after its end", gzip.compress(whole + whole), "has data after its end"),
            ("no end marker", gzip.compress(whole[:header + tarfile.BLOCKSIZE]), "ends early"),
            ("a cut file", gzip.compress(whole[:len(whole) // 2]), "cannot read"),
            ("a cut stream", packed[:-100], "cannot read"),
            ("a wrong checksum", packed[:-8] + bytes(4) + packed[-4:], "cannot read"),
        ):
            with self.subTest(label):
                self.archive.write_bytes(content)
                self.assertRefused(reason, self.run_tool("make", "--output", self.output, self.archive))


if __name__ == "__main__":
    unittest.main()
